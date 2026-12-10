//! A Claude Code round with its stdin held, against the real CLI
//! (`WORKFORCE_CLAUDE_BIN`), through the hub's own spawn path. Its model is a
//! stand-in Messages API on loopback and its config a scratch
//! `CLAUDE_CONFIG_DIR`, so it needs no login and spends no tokens. Skipped
//! where no CLI is given, unless `WORKFORCE_CLAUDE_REQUIRED=1` says it must
//! run (CI). What the CLI wraps a mid-turn message in differs between its
//! versions, so only the message's own words are looked for.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::response::{IntoResponse, Response};
use serde_json::{json, Value};
use tokio::sync::Notify;
use workforce_agent::runner::{ProgressEvent, StreamDiscardReason};
use workforce_agent::tools::{Tool, ToolResult};

use super::*;
use crate::cli_input::EXIT_GRACE;
use crate::mcp_turn::{ClientTimeout, McpExposure, RoundTools};

/// The CLI under test: none where it isn't given and needn't be.
fn claude_bin() -> Option<PathBuf> {
    let bin = std::env::var_os("WORKFORCE_CLAUDE_BIN").map(PathBuf::from);
    assert!(
        bin.is_some() || std::env::var("WORKFORCE_CLAUDE_REQUIRED").as_deref() != Ok("1"),
        "WORKFORCE_CLAUDE_REQUIRED=1 but WORKFORCE_CLAUDE_BIN isn't set"
    );
    bin
}

/// The tool the stand-in model calls, as the CLI names it.
const SLOW: &str = "mcp__workforce__slow_wait";

/// How long the slow tool takes once it starts.
const TOOL_TIME: Duration = Duration::from_secs(3);

/// How long the stand-in holds a reply it was told to stream slowly.
const SLOW_REPLY: Duration = Duration::from_secs(3);

/// A hub tool that takes [`TOOL_TIME`], saying when it starts.
struct SlowTool {
    started: Arc<Notify>,
}

#[async_trait::async_trait]
impl Tool for SlowTool {
    fn name(&self) -> &str {
        "slow.wait"
    }
    fn description(&self) -> &str {
        "waits a while"
    }
    fn input_schema(&self) -> Value {
        json!({ "type": "object" })
    }
    async fn execute(&self, _input: Value) -> eyre::Result<ToolResult> {
        self.started.notify_one();
        tokio::time::sleep(TOOL_TIME).await;
        Ok(ToolResult::success(json!({ "waited": true }), 0))
    }
}

/// What the stand-in answers a request with.
enum Reply {
    /// A call of the slow tool.
    Tool,
    /// Text, streamed slowly when `slow`.
    Text { text: String, slow: bool },
    /// The API refusing the request.
    Refused,
}

/// Every request body the stand-in was sent.
type Heard = Arc<parking_lot::Mutex<Vec<Value>>>;

/// The stand-in Messages API: each request the CLI makes for its round (one
/// offering tools) is answered by `answer`, told what the user side said
/// since the model last spoke and whether a tool's result is among it; the
/// CLI's side calls get a word.
struct Model {
    url: String,
    heard: Heard,
    asked: Arc<Notify>,
}

impl Model {
    async fn start(answer: fn(&str, bool) -> Reply) -> Self {
        let heard = Heard::default();
        let asked = Arc::new(Notify::new());
        let app = axum::Router::new()
            .route(
                "/v1/messages/count_tokens",
                axum::routing::post(|| async { axum::Json(json!({ "input_tokens": 42 })) }),
            )
            .route(
                "/v1/messages",
                axum::routing::post({
                    let heard = heard.clone();
                    let asked = asked.clone();
                    move |body: Bytes| async move {
                        let body: Value = serde_json::from_slice(&body).unwrap_or_default();
                        let round = body["tools"].as_array().is_some_and(|t| !t.is_empty());
                        let (said, results) = latest(&body);
                        let streams = body["stream"].as_bool().unwrap_or(false);
                        let reply = match round {
                            true => {
                                heard.lock().push(body);
                                asked.notify_one();
                                answer(&said, results)
                            }
                            false => Reply::Text {
                                text: "side".into(),
                                slow: false,
                            },
                        };
                        respond(reply, streams)
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        Self { url, heard, asked }
    }

    /// The round's requests so far.
    fn heard(&self) -> Vec<Value> {
        self.heard.lock().clone()
    }
}

/// What a request's user side said since the model last spoke, its texts
/// joined, and whether a tool's result is among it. Claude Code puts a
/// message written mid-turn beside the tool's result or in a message after
/// it, by version.
fn latest(body: &Value) -> (String, bool) {
    let messages = body["messages"].as_array().cloned().unwrap_or_default();
    let since = messages
        .iter()
        .rposition(|message| message["role"] == "assistant")
        .map_or(0, |at| at + 1);
    let blocks: Vec<Value> = messages[since..]
        .iter()
        .flat_map(|message| match &message["content"] {
            Value::String(text) => vec![json!({ "type": "text", "text": text })],
            content => content.as_array().cloned().unwrap_or_default(),
        })
        .collect();
    let said = blocks
        .iter()
        .filter_map(|block| block["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let results = blocks.iter().any(|block| block["type"] == "tool_result");
    (said, results)
}

/// Everything a request's messages say, as one text.
fn said_in(body: &Value) -> String {
    body["messages"].to_string()
}

fn respond(reply: Reply, streams: bool) -> Response {
    let (content, stop) = match &reply {
        Reply::Refused => {
            return (
                axum::http::StatusCode::BAD_REQUEST,
                axum::Json(json!({
                    "type": "error",
                    "error": { "type": "invalid_request_error", "message": "stand-in refusal" },
                })),
            )
                .into_response()
        }
        Reply::Tool => (
            json!({ "type": "tool_use", "id": "toolu_slow", "name": SLOW, "input": {} }),
            "tool_use",
        ),
        Reply::Text { text, .. } => (json!({ "type": "text", "text": text }), "end_turn"),
    };
    let usage = json!({ "input_tokens": 10, "output_tokens": 5 });
    if !streams {
        return axum::Json(json!({
            "id": "msg_standin", "type": "message", "role": "assistant", "model": "stand-in",
            "content": [content], "stop_reason": stop, "stop_sequence": null, "usage": usage,
        }))
        .into_response();
    }
    let event = |data: Value| {
        format!(
            "event: {}\ndata: {data}\n\n",
            data["type"].as_str().unwrap()
        )
    };
    let (start, delta) = match &content["type"] {
        t if t == "tool_use" => (
            json!({ "type": "tool_use", "id": "toolu_slow", "name": SLOW, "input": {} }),
            json!({ "type": "input_json_delta", "partial_json": "{}" }),
        ),
        _ => (
            json!({ "type": "text", "text": "" }),
            json!({ "type": "text_delta", "text": content["text"] }),
        ),
    };
    let opening = [
        event(json!({ "type": "message_start", "message": {
            "id": format!("msg_{}", uuid::Uuid::new_v4().simple()), "type": "message",
            "role": "assistant", "model": "stand-in", "content": [], "stop_reason": null,
            "stop_sequence": null, "usage": { "input_tokens": 10, "output_tokens": 1 },
        }})),
        event(json!({ "type": "content_block_start", "index": 0, "content_block": start })),
        event(json!({ "type": "content_block_delta", "index": 0, "delta": delta })),
    ]
    .concat();
    let closing = [
        event(json!({ "type": "content_block_stop", "index": 0 })),
        event(
            json!({ "type": "message_delta", "delta": { "stop_reason": stop,
            "stop_sequence": null }, "usage": { "output_tokens": 5 } }),
        ),
        event(json!({ "type": "message_stop" })),
    ]
    .concat();
    let hold = match reply {
        Reply::Text { slow: true, .. } => SLOW_REPLY,
        _ => Duration::ZERO,
    };
    let body = futures::stream::iter([Ok::<_, std::convert::Infallible>(Bytes::from(opening))])
        .chain(futures::stream::once(async move {
            tokio::time::sleep(hold).await;
            Ok(Bytes::from(closing))
        }));
    Response::builder()
        .header("content-type", "text/event-stream")
        .body(Body::from_stream(body))
        .unwrap()
}

use futures::StreamExt as _;

/// The longest any one run of the CLI is let take: a test that hangs
/// fails here instead of holding up the job.
const RUN_LIMIT: Duration = Duration::from_secs(90);

/// `run`, failing the test past [`RUN_LIMIT`].
async fn within<T>(run: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(RUN_LIMIT, run)
        .await
        .expect("the CLI's run ended within its limit")
}

/// A scratch home for the CLI: its config, the round's workspace and system
/// prompt, and the `claude` the hub runs, which points the real one at the
/// stand-in and counts its runs.
struct Bench {
    dir: tempfile::TempDir,
    program: PathBuf,
}

impl Bench {
    fn new(bin: &Path, model: &Model) -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("work")).unwrap();
        std::fs::create_dir_all(dir.path().join("config")).unwrap();
        std::fs::write(dir.path().join("prompt.md"), "You are a test agent.").unwrap();
        let quote = |path: &Path| format!("'{}'", path.display());
        let script = format!(
            "#!/bin/sh\n\
             echo run >> {runs}\n\
             unset CLAUDE_CODE_OAUTH_TOKEN\n\
             export ANTHROPIC_BASE_URL='{url}' ANTHROPIC_API_KEY=sk-ant-standin \
             CLAUDE_CONFIG_DIR={config} CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1\n\
             exec {bin} \"$@\"\n",
            runs = quote(&dir.path().join("runs")),
            url = model.url,
            config = quote(&dir.path().join("config")),
            bin = quote(bin),
        );
        let program = dir.path().join("claude");
        workforce_common::executable::write(&program, script).unwrap();
        Self { dir, program }
    }

    /// How many times the CLI was started.
    fn runs(&self) -> usize {
        std::fs::read_to_string(self.dir.path().join("runs"))
            .unwrap_or_default()
            .lines()
            .count()
    }

    /// A contained round on `tools`, sent `prompt`, continuing `session`.
    fn config(
        &self,
        tools: &RoundTools,
        prompt: &str,
        session: Uuid,
        resume: bool,
    ) -> ClaudeCodeConfig {
        ClaudeCodeConfig {
            max_turns: Some(10),
            allowed_tools: tools.allowed_tools(),
            mcp: Some(tools.clone()),
            session_id: Some(session),
            resume,
            persist_session: true,
            ..ClaudeCodeConfig::contained(
                self.dir.path().join("work"),
                crate::subscription::test_support::claude_login("sk-ant-oat01-standin"),
                Contained {
                    tools: vec!["ToolSearch".to_string()],
                    system_prompt_file: self.dir.path().join("prompt.md"),
                    input: vec![json!({ "type": "text", "text": prompt })],
                    tool_timeout: None,
                    exclude_dynamic: true,
                },
                "haiku".into(),
                Duration::from_secs(120),
            )
        }
    }

    /// Run `config` with its stdin held for what `feed` writes, gathering
    /// its progress.
    async fn run(
        &self,
        config: &ClaudeCodeConfig,
        intake: Intake,
    ) -> (ClaudeCodeResult, Vec<ProgressEvent>) {
        let (progress, mut events) = tokio::sync::mpsc::channel(256);
        let gathered = tokio::spawn(async move {
            let mut seen = Vec::new();
            while let Some(event) = events.recv().await {
                seen.push(event);
            }
            seen
        });
        let result = within(tests::CLAUDE.scope(
            self.program.clone(),
            run_fed(config, intake, None, Some(progress)),
        ))
        .await
        .unwrap();
        (result, gathered.await.unwrap())
    }
}

/// The hub's tools for a round: the slow tool alone, and when it starts.
async fn slow_tools() -> (RoundTools, Arc<Notify>) {
    let service = crate::mcp_turn::testing::service().await;
    let started = Arc::new(Notify::new());
    service.tools.register(Arc::new(SlowTool {
        started: started.clone(),
    }));
    let tools = RoundTools::bind(
        &service,
        "alice",
        McpExposure::Patterns(vec!["slow.*".to_string()].into()),
        None,
        ClientTimeout::CLAUDE_CODE,
    )
    .unwrap();
    (tools, started)
}

/// Asked to work, the stand-in calls the slow tool, then says what the
/// follow-up asked for once it hears it; asked with `FAIL`, it refuses.
fn working(said: &str, results: bool) -> Reply {
    match (results, said) {
        (_, said) if said.contains("FAIL") => Reply::Refused,
        (false, said) if said.contains("WORK") => Reply::Tool,
        (_, said) if said.contains("BANANA") => Reply::Text {
            text: "Done, with BANANA.".into(),
            slow: false,
        },
        _ => Reply::Text {
            text: "Done.".into(),
            slow: false,
        },
    }
}

/// The stand-in answers the first prompt slowly, and a follow-up at once.
fn slowly(said: &str, _results: bool) -> Reply {
    match said.contains("KIWI") {
        true => Reply::Text {
            text: "Here is KIWI.".into(),
            slow: false,
        },
        false => Reply::Text {
            text: "A slow first answer.".into(),
            slow: true,
        },
    }
}

fn text(text: &str) -> Vec<Value> {
    vec![json!({ "type": "text", "text": text })]
}

fn superseded(events: &[ProgressEvent]) -> usize {
    events
        .iter()
        .filter(|event| {
            matches!(
                event,
                ProgressEvent::StreamDiscard {
                    reason: StreamDiscardReason::Superseded
                }
            )
        })
        .count()
}

/// The CLI is written a follow-up while the round's MCP tool runs: it takes
/// it into the same turn, beside the tool's result, and the run ends with
/// that turn's one result.
async fn follow_up_while_a_tool_runs(resume: Option<Uuid>) {
    let Some(bin) = claude_bin() else { return };
    let model = Model::start(working).await;
    let bench = Bench::new(&bin, &model);
    let (tools, started) = slow_tools().await;
    let session = match resume {
        Some(session) => session,
        None => Uuid::new_v4(),
    };
    if resume.is_some() {
        let (feed, intake) = feed();
        let (first, _) = bench
            .run(&bench.config(&tools, "Say hello.", session, false), intake)
            .await;
        drop(feed);
        assert_eq!(first.completion, Completion::Success, "{}", first.text);
    }
    let asked_before = model.heard().len();
    let (feed, intake) = feed();
    let config = bench.config(&tools, "WORK please.", session, resume.is_some());
    let writer = tokio::spawn(async move {
        started.notified().await;
        assert!(feed.send(&text("Also: end with BANANA.")));
        feed
    });

    let (result, events) = bench.run(&config, intake).await;
    drop(writer.await.unwrap());

    assert_eq!(result.completion, Completion::Success, "{}", result.text);
    assert_eq!(result.answered_follow_ups, vec![true]);
    assert!(result.text.contains("BANANA"), "{}", result.text);
    assert_eq!(superseded(&events), 0, "one turn took both");
    assert_eq!(bench.runs(), 1 + usize::from(resume.is_some()));
    let heard = &model.heard()[asked_before..];
    let after_tool = heard
        .iter()
        .find(|body| latest(body).1)
        .expect("the CLI sent the tool's result");
    assert!(
        latest(after_tool).0.contains("end with BANANA"),
        "the follow-up went with the tool's result: {after_tool}"
    );
    if resume.is_some() {
        assert!(
            said_in(&heard[0]).contains("Say hello."),
            "the resumed round carried its earlier turn"
        );
    }
}

#[tokio::test]
async fn a_follow_up_written_while_an_mcp_tool_runs_joins_its_turn() {
    follow_up_while_a_tool_runs(None).await;
}

#[tokio::test]
async fn a_resumed_round_takes_a_follow_up_while_its_tool_runs() {
    follow_up_while_a_tool_runs(Some(Uuid::new_v4())).await;
}

/// A follow-up written while the model writes its last reply is a turn of
/// its own in the same process: the hub waits for its result before it lets
/// the CLI go, and sums both turns.
#[tokio::test]
async fn a_follow_up_after_the_last_step_is_answered_in_a_second_turn_of_the_same_run() {
    let Some(bin) = claude_bin() else { return };
    let model = Model::start(slowly).await;
    let bench = Bench::new(&bin, &model);
    let (tools, _started) = slow_tools().await;
    let (feed, intake) = feed();
    let config = bench.config(&tools, "Answer slowly.", Uuid::new_v4(), false);
    let asked = model.asked.clone();
    let writer = tokio::spawn(async move {
        asked.notified().await;
        assert!(feed.send(&text("Also say KIWI.")));
        feed
    });

    let (result, events) = bench.run(&config, intake).await;
    drop(writer.await.unwrap());

    assert_eq!(result.completion, Completion::Success, "{}", result.text);
    assert_eq!(result.answered_follow_ups, vec![true]);
    assert!(result.text.contains("KIWI"), "{}", result.text);
    assert_eq!(superseded(&events), 1, "a second turn replaced the first");
    assert!(result.num_turns >= 2, "both turns are counted");
    assert_eq!(bench.runs(), 1, "one process ran both turns");
}

/// With nothing more written, the CLI is let go at its result and exits on
/// its own, well before the hub would end it.
#[tokio::test]
async fn a_held_stdin_closes_at_the_result_and_the_cli_exits_on_its_own() {
    let Some(bin) = claude_bin() else { return };
    let model = Model::start(working).await;
    let bench = Bench::new(&bin, &model);
    let (tools, _started) = slow_tools().await;
    let (feed, intake) = feed();
    let config = bench.config(&tools, "Just answer.", Uuid::new_v4(), false);
    let first = config.contained.as_ref().unwrap().user_line();

    let started = std::time::Instant::now();
    let run = within(tests::CLAUDE.scope(bench.program.clone(), async {
        let mut cmd = command(
            &config,
            &ResolvedAuth::Subscription("sk-ant-oat01-standin".into()),
            None,
            None,
            None,
        );
        cmd.arg("--replay-user-messages");
        run_cli(
            CliInvocation {
                command: cmd,
                stdin: Stdin::Held { first, intake },
                timeout: Duration::from_secs(120),
                remote: None,
                mcp: None,
                codex_mcp_config: None,
                job: None,
            },
            StreamCapture {
                shape: ProgressShape::Turn,
                ..StreamCapture::default()
            },
            None,
            None,
        )
        .await
    }))
    .await
    .unwrap();

    assert_eq!(run.ended, Ended::Exited);
    assert_eq!(run.exit_code, Some(0));
    assert!(started.elapsed() < EXIT_GRACE, "{:?}", started.elapsed());
    assert!(!feed.send(&text("too late")), "stdin was closed");
}

/// The API refuses the request that carries the follow-up: the turn that
/// took it failed, so it is reported unanswered, for the round to give it
/// again.
#[tokio::test]
async fn a_follow_up_taken_by_a_failed_turn_is_reported_unanswered() {
    let Some(bin) = claude_bin() else { return };
    let model = Model::start(working).await;
    let bench = Bench::new(&bin, &model);
    let (tools, started) = slow_tools().await;
    let (feed, intake) = feed();
    let config = bench.config(&tools, "WORK please.", Uuid::new_v4(), false);
    let writer = tokio::spawn(async move {
        started.notified().await;
        assert!(feed.send(&text("FAIL on this one.")));
        feed
    });

    let (result, _) = bench.run(&config, intake).await;
    drop(writer.await.unwrap());

    assert_eq!(result.completion, Completion::Failed, "{}", result.text);
    assert_eq!(result.answered_follow_ups, vec![false]);
}

/// Stop: an interrupt while the tool runs ends the turn, and the hub lets
/// the CLI go without waiting out the tool.
#[tokio::test]
async fn an_interrupt_while_a_tool_runs_ends_the_turn() {
    let Some(bin) = claude_bin() else { return };
    let model = Model::start(working).await;
    let bench = Bench::new(&bin, &model);
    let (tools, started) = slow_tools().await;
    let (feed, intake) = feed();
    let config = bench.config(&tools, "WORK please.", Uuid::new_v4(), false);
    let writer = tokio::spawn(async move {
        started.notified().await;
        assert!(feed.interrupt());
        feed
    });

    let (result, _) = bench.run(&config, intake).await;
    drop(writer.await.unwrap());

    assert!(
        !result.completion.is_usable(),
        "the interrupted turn reports it did not finish: {:?}",
        result.completion
    );
    assert!(
        !model.heard().iter().any(|body| latest(body).1),
        "the model never saw the tool through"
    );
}
