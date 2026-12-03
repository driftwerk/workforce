//! Desk against the real Codex CLI 0.166 (`WORKFORCE_CODEX_BIN`) in its
//! pty, with a stand-in Responses API for its model in a scratch
//! `CODEX_HOME`. Skipped where no CLI is given, unless
//! `WORKFORCE_CODEX_REQUIRED=1` says it must run (CI).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::response::IntoResponse;
use serde_json::{json, Value};
use tokio::sync::broadcast::{self, error::RecvError};
use tokio_util::sync::CancellationToken;
use workforce_postgres::test_support::with_test_pool;

use super::codex_asks_tests::codex_session;
use super::tests::options;
use super::Desk;
use crate::crew::By;
use crate::model::{Decision, DeskEvent, Engine, SessionState};
use crate::store::{build_pool, DeskStore};

/// The CLI under test: none where it isn't given and needn't be.
fn codex_bin() -> Option<PathBuf> {
    let bin = std::env::var_os("WORKFORCE_CODEX_BIN").map(PathBuf::from);
    assert!(
        bin.is_some() || std::env::var("WORKFORCE_CODEX_REQUIRED").as_deref() != Ok("1"),
        "WORKFORCE_CODEX_REQUIRED=1 but WORKFORCE_CODEX_BIN isn't set"
    );
    bin
}

/// The stand-in's reply: SSE events, as the Responses API streams them.
fn sse(events: &[Value]) -> String {
    events
        .iter()
        .map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap()))
        .collect()
}

fn reply(id: &str, item: Value) -> String {
    sse(&[
        json!({"type": "response.created", "response": {"id": id}}),
        json!({"type": "response.output_item.done", "item": item}),
        json!({"type": "response.completed", "response": {"id": id, "usage": {
            "input_tokens": 0, "input_tokens_details": null, "output_tokens": 0,
            "output_tokens_details": null, "total_tokens": 0}}}),
    ])
}

/// What the stand-in model was sent, each request's body.
type Heard = Arc<parking_lot::Mutex<Vec<Value>>>;

/// The stand-in model, by what it was sent last: asked to make the file, it runs `touch` past the
/// sandbox; asked for more room, it asks for a folder beside the
/// workspace; asked to look, it runs `echo` in it; asked to hit the limit,
/// it refuses with a usage limit; given what came of it, it says it is
/// done; else it says ok.
async fn model(dir: &Path) -> (String, Heard) {
    let heard = Heard::default();
    let cmd = format!("touch {}", dir.join("made.txt").display());
    let which = format!("command -v gh > {}", dir.join("gh.txt").display());
    let app = axum::Router::new().route(
        "/v1/responses",
        axum::routing::post({
            let heard = heard.clone();
            move |body: Bytes| async move {
                let body: Value = serde_json::from_slice(&body).unwrap_or_default();
                // What it answers is what it was sent last: the
                // conversation before is resent with every turn.
                let text = body["input"]
                    .as_array()
                    .and_then(|input| input.last())
                    .map(Value::to_string)
                    .unwrap_or_default();
                heard.lock().push(body);
                let out = if text.contains("function_call_output") {
                    reply(
                        "r2",
                        json!({"type": "message", "role": "assistant", "id": "m2",
                        "content": [{"type": "output_text", "text": "done"}]}),
                    )
                } else if text.contains("ask for more room") {
                    let args = json!({"reason": "Write beside the workspace",
                        "permissions": {"file_system": {"write": ["../shared"]}}});
                    reply(
                        "r3",
                        json!({"type": "function_call", "call_id": "c3",
                        "name": "request_permissions", "arguments": args.to_string()}),
                    )
                } else if text.contains("hit the limit") {
                    let limit = json!({"error": {"type": "usage_limit_reached",
                        "message": "The usage limit has been reached", "resets_in_seconds": 3600}});
                    return (
                        axum::http::StatusCode::TOO_MANY_REQUESTS,
                        [("content-type", "application/json")],
                        limit.to_string(),
                    )
                        .into_response();
                } else if text.contains("look inside") {
                    let args = json!({"cmd": "echo seen-inside"});
                    reply(
                        "r5",
                        json!({"type": "function_call", "call_id": "c5",
                        "name": "exec_command", "arguments": args.to_string()}),
                    )
                } else if text.contains("say which gh") {
                    let args = json!({"cmd": which, "sandbox_permissions": "require_escalated",
                        "justification": "say which gh"});
                    reply(
                        "r4",
                        json!({"type": "function_call", "call_id": "c4",
                        "name": "exec_command", "arguments": args.to_string()}),
                    )
                } else if text.contains("make the file") {
                    let args = json!({"cmd": cmd, "sandbox_permissions": "require_escalated",
                        "justification": "make the file"});
                    reply(
                        "r1",
                        json!({"type": "function_call", "call_id": "c1",
                        "name": "exec_command", "arguments": args.to_string()}),
                    )
                } else {
                    reply(
                        "r0",
                        json!({"type": "message", "role": "assistant", "id": "m0",
                        "content": [{"type": "output_text", "text": "ok"}]}),
                    )
                };
                ([("content-type", "text/event-stream")], out).into_response()
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await });
    (url, heard)
}

/// A scratch `CODEX_HOME` on the stand-in, `dir` trusted.
fn codex_home(home: &Path, url: &str, dir: &Path) {
    std::fs::create_dir_all(home).unwrap();
    std::fs::write(
        home.join("config.toml"),
        format!(
            "model = \"mock-model\"\napproval_policy = \"on-request\"\n\
             sandbox_mode = \"workspace-write\"\nmodel_provider = \"mock\"\n\
             check_for_update_on_startup = false\n\n\
             [features]\nunified_exec = true\nshell_snapshot = false\n\
             request_permissions_tool = true\n\n\
             [model_providers.mock]\nname = \"mock\"\nbase_url = \"{url}\"\n\
             wire_api = \"responses\"\nrequest_max_retries = 0\nstream_max_retries = 0\n\
             supports_websockets = false\n\n\
             [projects.\"{}\"]\ntrust_level = \"trusted\"\n",
            dir.display()
        ),
    )
    .unwrap();
}

async fn until(what: &str, within: Duration, mut ok: impl FnMut() -> bool) {
    let end = tokio::time::Instant::now() + within;
    while !ok() {
        assert!(tokio::time::Instant::now() < end, "not in time: {what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// A Desk on the real Codex `bin`, in `dir`: its sessions' workspace
/// (`work`), trusted, and the stand-in its model.
async fn on_real_codex(
    pool: workforce_postgres::PostgresPool,
    dir: &Path,
    bin: PathBuf,
) -> (Desk, PathBuf, Heard) {
    on_real_codex_on(pool, dir, bin, std::env::var("PATH").unwrap_or_default()).await
}

/// [`on_real_codex`], its sessions' `PATH` as `path` says.
async fn on_real_codex_on(
    pool: workforce_postgres::PostgresPool,
    dir: &Path,
    bin: PathBuf,
    path: String,
) -> (Desk, PathBuf, Heard) {
    let work = dir.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let (url, heard) = model(&work).await;
    // Where Codex keeps its rollouts by default, under the session's
    // home: where Desk reads them.
    let home = dir.join(".codex");
    codex_home(&home, &url, &work);
    let mut opts = options(dir).with_program(Engine::Codex, bin);
    opts.env = std::collections::BTreeMap::from([
        ("PATH".into(), path),
        ("HOME".into(), dir.to_string_lossy().into_owned()),
        ("CODEX_HOME".into(), home.to_string_lossy().into_owned()),
        (super::LOGIN_ENV_READ.into(), "1".into()),
        ("OPENAI_API_KEY".into(), "sk-test-not-real".into()),
        ("TERM".into(), "xterm-256color".into()),
    ]);
    DeskStore::migrate(&pool).await.unwrap();
    let floor = super::Floor {
        redactor: Some(super::sight::redactor_for_tests()),
        ..Default::default()
    };
    let d = Desk::start(
        DeskStore::from_pool(pool),
        opts,
        floor,
        CancellationToken::new(),
    )
    .await
    .unwrap();
    (d, work, heard)
}

/// Whether the turn of the session `v` shows is over: done with it, and
/// nothing it waits on.
fn over(v: &crate::model::SessionView) -> bool {
    v.pending.is_none() && matches!(v.state, SessionState::Done | SessionState::Idle)
}

/// Whether `id`'s turn is over ([`over`]).
fn ended(d: &Desk, id: uuid::Uuid) -> bool {
    over(&d.view(id).unwrap())
}

/// The real Codex asks Desk to go past its sandbox: it shows Blocked with
/// its command, the person's answer runs it within seconds, and Codex runs
/// its thread in what Desk asked. A boss taking it on between turns starts
/// it again in place, its conversation kept, under the boss.
#[tokio::test(flavor = "multi_thread")]
async fn the_real_codex_asks_desk_and_runs_what_it_allowed() {
    let Some(bin) = codex_bin() else {
        return;
    };
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path().canonicalize().unwrap();
        let (d, work, heard) = on_real_codex(pool, &dir, bin).await;
        // Asked: Blocked on its command, answerable from Desk.
        let asks = async |d: &Desk, prompt: &str, tool: &str| {
            let mut new = codex_session(&work, false);
            new.prompt = Some(prompt.into());
            let s = d.create(new, None).await.unwrap();
            until("its request", Duration::from_secs(60), || {
                d.view(s.id).unwrap().pending.is_some_and(|p| p.answerable)
            })
            .await;
            let v = d.view(s.id).unwrap();
            let p = v.pending.clone().unwrap();
            assert_eq!(v.state, SessionState::Blocked);
            assert_eq!(p.tool, tool, "{p:?}");
            (s, p)
        };

        // Its permissions request denied: granted nothing, Codex goes on to
        // the end of its turn.
        let (denied, p) = asks(&d, "ask for more room", "Permissions").await;
        assert_eq!(p.choices, [Decision::Allow, Decision::Deny]);
        d.decide(denied.id, p.id, Decision::Deny, Some(By::you()))
            .unwrap();
        until("its turn's end", Duration::from_secs(30), || {
            ended(&d, denied.id)
        })
        .await;
        assert!(d.view(denied.id).unwrap().failure.is_none());
        assert!(heard
            .lock()
            .iter()
            .any(|b| b.to_string().contains("function_call_output")));
        heard.lock().clear();

        let (s, p) = asks(&d, "make the file", "Bash").await;
        assert!(p.detail.contains("touch"), "{p:?}");
        // Allowed: it runs within seconds, and the turn ends.
        d.decide(s.id, p.id, Decision::Allow, Some(By::you()))
            .unwrap();
        until("what it allowed to run", Duration::from_secs(5), || {
            work.join("made.txt").exists()
        })
        .await;
        until("its turn's end", Duration::from_secs(30), || {
            ended(&d, s.id)
        })
        .await;
        assert!(heard
            .lock()
            .iter()
            .any(|b| b.to_string().contains("function_call_output")));
        let thread = d.record(s.id).unwrap().cli_session_id.expect("its thread");

        // Taken on by a boss between turns: started again in place, in
        // the same thread, under the boss's permissions.
        d.set_full(std::collections::HashMap::from([(
            "crew".to_string(),
            crate::charge::FullGrant {
                anywhere: true,
                ..Default::default()
            },
        )]));
        d.take_on(
            s.id,
            &crate::crew::Party::manager("crew", "Crew"),
            crate::charge::How::Handed,
            &Default::default(),
            &By::you(),
        )
        .await
        .unwrap();
        let said = async |what: &str| {
            d.activity(crate::crew::Filter::All, None, 200)
                .await
                .unwrap()
                .events
                .into_iter()
                .filter(|e| e.text.contains(what))
                .count()
        };
        let end = tokio::time::Instant::now() + Duration::from_secs(60);
        while said("again in place in the permissions it now runs in").await == 0 {
            assert!(
                tokio::time::Instant::now() < end,
                "not started again in place"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        until("it runs again", Duration::from_secs(60), || {
            d.view(s.id).unwrap().live
        })
        .await;
        assert_eq!(d.record(s.id).unwrap().cli_session_id, Some(thread.clone()));
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(said("other permissions than Desk asked").await, 0);

        // Started again by its boss in what it runs in: the same thread, its
        // conversation kept, and the same permissions.
        until("between turns", Duration::from_secs(30), || ended(&d, s.id)).await;
        d.restart(
            s.id,
            Some("say ok".into()),
            By::manager("crew", "Crew", "it should go on"),
        )
        .await
        .unwrap();
        until("its next turn", Duration::from_secs(60), || {
            heard.lock().iter().any(|b| {
                let b = b.to_string();
                b.contains("say ok") && b.contains("make the file")
            })
        })
        .await;
        until("its turn's end", Duration::from_secs(30), || {
            ended(&d, s.id)
        })
        .await;
        assert_eq!(d.record(s.id).unwrap().cli_session_id, Some(thread));
        assert_eq!(said("other permissions than Desk asked").await, 0);
    })
    .await;
}

/// Desk's events from `since` on: a turn asked after it is followed on
/// them ([`turn_over`]).
struct Watch {
    seen: broadcast::Receiver<DeskEvent>,
    since: chrono::DateTime<chrono::Utc>,
}

fn watch(d: &Desk) -> Watch {
    Watch {
        seen: d.events(),
        since: chrono::Utc::now(),
    }
}

/// Whether `id` came to the state it is in at or after `since`.
fn moved_since(d: &Desk, id: uuid::Uuid, since: chrono::DateTime<chrono::Utc>) -> bool {
    d.state_since(id).is_some_and(|at| at >= since)
}

/// What a turn asking to run past its sandbox gets.
#[derive(Clone, Copy)]
enum Asks {
    Allowed,
    Never,
}

/// Waits, on `w` (taken before its turn was asked), for `id`'s turn to be
/// at work and then over, its asks answered as `asks` says.
async fn turn_over(d: &Desk, id: uuid::Uuid, w: &mut Watch, asks: Asks) {
    let over = async {
        let mut working = false;
        loop {
            let v = match w.seen.recv().await {
                Ok(DeskEvent::Session { session }) if session.id == id => *session,
                Ok(_) => continue,
                // Its states missed: one it came to since is its turn's.
                Err(RecvError::Lagged(_)) => {
                    working |= moved_since(d, id, w.since);
                    d.view(id).unwrap()
                }
                Err(RecvError::Closed) => panic!("Desk ended"),
            };
            if let Some(p) = v.pending.as_ref().filter(|p| p.answerable) {
                match asks {
                    Asks::Allowed => {
                        let _ = d.decide(id, p.id, Decision::Allow, Some(By::you()));
                    }
                    Asks::Never => panic!("it asked: {p:?}"),
                }
            }
            working |= matches!(v.state, SessionState::Working | SessionState::Blocked);
            if working && over(&v) {
                return;
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(60), over)
        .await
        .expect("not in time: its turn's end");
}

/// Types `text` into `id`'s terminal and sends it, as the person would, and
/// waits for the turn it starts to end.
async fn typed(d: &Desk, id: uuid::Uuid, text: &str) {
    let pty = d.0.state.lock().live[&id].pty.clone();
    let mut w = watch(d);
    pty.write(text.as_bytes()).unwrap();
    // Apart from the words, so its TUI reads Enter as a send, not a paste.
    tokio::time::sleep(Duration::from_millis(800)).await;
    pty.write(b"\r").unwrap();
    turn_over(d, id, &mut w, Asks::Never).await;
}

/// What its rollout says its last turn ran in.
fn turn_context(d: &Desk, id: uuid::Uuid) -> Value {
    let rollout = d.record(id).unwrap().transcript.expect("its rollout");
    std::fs::read_to_string(rollout)
        .unwrap()
        .lines()
        .rev()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .find(|l| l["type"] == "turn_context")
        .expect("a turn's context")["payload"]
        .clone()
}

/// Its last turn ran with `reviewer` reviewing, on-request in a
/// workspace-write sandbox, its network the person's own (off here).
fn ran_in(d: &Desk, id: uuid::Uuid, reviewer: &str) {
    let c = turn_context(d, id);
    assert_eq!(c["approval_policy"], "on-request", "{c}");
    // Unsaid, Codex's default: the user.
    let said = c["approvals_reviewer"].as_str().unwrap_or("user");
    assert_eq!(said, reviewer, "{c}");
    assert_eq!(c["sandbox_policy"]["type"], "workspace-write", "{c}");
    assert_ne!(c["sandbox_policy"]["network_access"], true, "{c}");
}

/// Each turn typed in its terminal runs in what Desk set: with Approve
/// for me, Codex's own reviewer; under a boss taken on between turns
/// (started again in place), the boss's; back once it is released; and
/// the same after each way it is resumed (restored, and brought back once
/// ended and removed), its thread and conversation kept each time.
#[tokio::test(flavor = "multi_thread")]
async fn the_real_codex_runs_each_typed_turn_in_what_desk_set() {
    let Some(bin) = codex_bin() else {
        return;
    };
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path().canonicalize().unwrap();
        let (d, work, heard) = on_real_codex(pool, &dir, bin).await;
        let mut new = codex_session(&work, true);
        new.prompt = Some("say hello".into());
        let mut w = watch(&d);
        let s = d.create(new, None).await.unwrap();
        turn_over(&d, s.id, &mut w, Asks::Never).await;
        // Up again since `since`, between turns.
        let up = |d: &Desk, since| {
            let v = d.view(s.id).unwrap();
            v.live && over(&v) && moved_since(d, s.id, since)
        };
        let said = async |what: &str| {
            d.activity(crate::crew::Filter::All, None, 200)
                .await
                .unwrap()
                .events
                .into_iter()
                .filter(|e| e.text.contains(what))
                .count()
        };
        const AGAIN: &str = "again in place in the permissions it now runs in";
        let again_in_place = async |before: usize, since| {
            let end = tokio::time::Instant::now() + Duration::from_secs(60);
            while said(AGAIN).await == before {
                assert!(
                    tokio::time::Instant::now() < end,
                    "not started again in place"
                );
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            until("it runs again", Duration::from_secs(60), || up(&d, since)).await;
        };
        typed(&d, s.id, "say ok").await;
        ran_in(&d, s.id, "auto_review");
        assert_eq!(
            d.view(s.id).unwrap().network,
            Some(false),
            "its own network"
        );

        // Taken on between turns: its boss's, every escalation asked.
        let (before, since) = (said(AGAIN).await, chrono::Utc::now());
        d.take_on(
            s.id,
            &crate::crew::Party::manager("crew", "Crew"),
            crate::charge::How::Handed,
            &Default::default(),
            &By::you(),
        )
        .await
        .unwrap();
        again_in_place(before, since).await;
        typed(&d, s.id, "say ok").await;
        ran_in(&d, s.id, "user");

        // Released: Approve for me's again.
        let (before, since) = (said(AGAIN).await, chrono::Utc::now());
        d.release(s.id, &By::manager("crew", "Crew", "it's done"))
            .await
            .unwrap();
        again_in_place(before, since).await;
        typed(&d, s.id, "say ok").await;
        ran_in(&d, s.id, "auto_review");

        // Restored, as after Desk's restart: the same thread and the same.
        let thread = d.record(s.id).unwrap().cli_session_id;
        d.stop(s.id, Some(By::you())).unwrap();
        until("it stops", Duration::from_secs(30), || {
            !d.view(s.id).unwrap().live
        })
        .await;
        let since = chrono::Utc::now();
        assert_eq!(d.restore(&[s.id], Some(By::you())).await.len(), 1);
        until("it runs again", Duration::from_secs(60), || up(&d, since)).await;
        typed(&d, s.id, "say ok").await;
        assert!(heard
            .lock()
            .last()
            .unwrap()
            .to_string()
            .contains("say hello"));
        ran_in(&d, s.id, "auto_review");

        // Ended, removed, and brought back: the same.
        d.end(s.id, Some(By::you())).await.unwrap();
        until("it is closed", Duration::from_secs(30), || {
            let v = d.view(s.id).unwrap();
            !v.live && v.state == SessionState::Closed
        })
        .await;
        let kept = d.remove_closed(s.id).await.unwrap().expect("kept");
        d.restore_removed(&kept).await.unwrap();
        let since = chrono::Utc::now();
        d.resume(s.id, None, Some(By::you())).await.unwrap();
        until("it runs again", Duration::from_secs(60), || up(&d, since)).await;
        typed(&d, s.id, "say ok").await;
        assert!(heard
            .lock()
            .last()
            .unwrap()
            .to_string()
            .contains("say hello"));
        ran_in(&d, s.id, "auto_review");
        assert_eq!(d.record(s.id).unwrap().cli_session_id, thread);
        assert_eq!(said("other permissions than Desk asked").await, 0);
    })
    .await;
}

/// A command a real Codex session a boss starts runs finds Desk's `gh`
/// first, whatever the person's profiles put ahead of it on `PATH` and
/// however Codex is set to snapshot its shell; the person's own session
/// runs its commands in their login shell, their profiles' `gh` first.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn the_real_codex_a_boss_starts_runs_desks_gh_whatever_the_profile_puts_first() {
    use std::os::unix::fs::PermissionsExt;
    let Some(bin) = codex_bin() else {
        return;
    };
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path().canonicalize().unwrap();
        let gh_in = |folder: &str| {
            let at = dir.join(folder);
            std::fs::create_dir_all(&at).unwrap();
            let gh = at.join("gh");
            std::fs::write(&gh, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
            at
        };
        let installed = gh_in("installed");
        let profiled = gh_in("profiled");
        let ahead = format!("export PATH=\"{}:$PATH\"\n", profiled.display());
        for profile in [
            ".profile",
            ".bash_profile",
            ".bash_login",
            ".zprofile",
            ".zlogin",
        ] {
            std::fs::write(dir.join(profile), &ahead).unwrap();
        }
        let path = format!(
            "{}:{}",
            installed.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let (d, work, heard) = on_real_codex_on(pool, &dir, bin, path).await;
        let config = dir.join(".codex/config.toml");
        let snapshots = std::fs::read_to_string(&config)
            .unwrap()
            .replace("shell_snapshot = false", "shell_snapshot = true");
        std::fs::write(&config, snapshots).unwrap();

        let new = || {
            let mut new = codex_session(&work, false);
            new.prompt = Some("say which gh".into());
            new
        };
        let which_gh = async |id: uuid::Uuid| {
            until("its command asked", Duration::from_secs(60), || {
                d.view(id).unwrap().pending.is_some_and(|p| p.answerable)
            })
            .await;
            let p = d.view(id).unwrap().pending.unwrap();
            d.decide(id, p.id, Decision::Allow, Some(By::you()))
                .unwrap();
            until("its turn's end", Duration::from_secs(30), || ended(&d, id)).await;
            let gh = std::fs::read_to_string(work.join("gh.txt")).unwrap_or_else(|e| {
                let said: Vec<String> = heard
                    .lock()
                    .iter()
                    .flat_map(|b| b["input"].as_array().cloned().unwrap_or_default())
                    .filter(|i| i["type"] == "function_call_output")
                    .map(|i| i["output"].to_string())
                    .collect();
                panic!("{e}: {said:?}")
            });
            std::fs::remove_file(work.join("gh.txt")).unwrap();
            gh.trim().to_string()
        };
        let crew = crate::crew::Party::manager("crew", "Crew");
        let s = d
            .create_for(new(), &crew, By::manager("crew", "Crew", "it should say"))
            .await
            .unwrap();
        let gh = which_gh(s.id).await;
        assert!(gh.ends_with(&format!("{}-bin/gh", s.id.simple())), "{gh}");

        let own = d.create(new(), None).await.unwrap();
        let gh = which_gh(own.id).await;
        assert!(gh.ends_with("profiled/gh"), "the person's own: {gh}");
    })
    .await;
}

/// What the real Codex did is read from its rollout, as the boss reads it
/// (crew.history, crew.inside): the prompt, the command it ran and its
/// reply. A turn its model refuses on a usage limit ends done, stopped on
/// its plan's usage limit, and the next turn's start leaves that behind.
#[tokio::test(flavor = "multi_thread")]
async fn the_real_codex_is_seen_inside_and_its_failed_turn_says_how() {
    let Some(bin) = codex_bin() else {
        return;
    };
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path().canonicalize().unwrap();
        let (d, work, _) = on_real_codex(pool, &dir, bin).await;
        let mut new = codex_session(&work, false);
        new.prompt = Some("look inside".into());
        let mut w = watch(&d);
        let s = d.create(new, None).await.unwrap();
        // Where its sandbox can't run it, Codex asks to run it outside.
        turn_over(&d, s.id, &mut w, Asks::Allowed).await;
        let page = d.transcript_page(s.id, Default::default()).await.unwrap();
        let turn = page.exchanges.first().expect("its turn").to_string();
        for said in ["look inside", "echo seen-inside", "done"] {
            assert!(turn.contains(said), "{said}: {turn}");
        }
        assert_eq!(d.view(s.id).unwrap().failure, None);

        typed(&d, s.id, "hit the limit").await;
        // Its status says it failed before its turn's end says why.
        until("its limit", Duration::from_secs(10), || {
            d.view(s.id)
                .unwrap()
                .failure
                .is_some_and(|f| f.limit().is_some())
        })
        .await;
        let v = d.view(s.id).unwrap();
        assert_eq!(v.state, SessionState::Done);
        assert_eq!(
            v.failed.as_deref(),
            Some("It stopped on its plan's usage limit")
        );

        typed(&d, s.id, "say ok").await;
        assert_eq!(d.view(s.id).unwrap().failure, None);
    })
    .await;
}
