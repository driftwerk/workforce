//! Desk's lines end to end in the desk: sends, waits, hand-offs to Desk's
//! plugin, typing in at the prompt, the loop guard, and the person's own
//! messages.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use workforce_postgres::test_support::with_test_pool;

use super::super::tests::{desk, new_session, options, went_in};
use super::*;
use crate::crew::By;
use crate::given::Giver;
use crate::line::{Delivery, LineKind};
use crate::model::{Engine, NewSession, SessionState};
use crate::reads::Urgency;
use crate::service::Options;
use crate::store::{build_pool, DeskStore};

async fn hook(d: &Desk, id: Uuid, body: Value) -> Value {
    let token = d.0.state.lock().live[&id].token.clone();
    d.hook(id, &token, body.to_string().as_bytes())
        .await
        .unwrap()
}

/// It starts, and Desk's plugin in it asks for the line's tools, as it
/// does at its start.
async fn idle(d: &Desk, id: Uuid) {
    hook(
        d,
        id,
        json!({"hook_event_name": "SessionStart", "session_id": id.to_string()}),
    )
    .await;
    d.plugin_heard_from(id);
}

async fn until(mut ok: impl FnMut() -> bool) {
    for _ in 0..500 {
        if ok() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("not in time");
}

async fn until_async<F: std::future::Future<Output = bool>>(mut ok: impl FnMut() -> F) {
    for _ in 0..500 {
        if ok().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("not in time");
}

async fn row(d: &Desk, id: Uuid) -> LineMessage {
    d.0.store.line_message(id).await.unwrap().unwrap()
}

fn tell(to: Uuid, text: &str) -> Send {
    Send::Tell {
        to: Target::Session(to),
        text: text.into(),
        when: When::Queue,
    }
}

#[tokio::test]
async fn a_question_for_desk_with_no_overseer_reaches_the_person_and_their_answer_is_the_tools_result(
) {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let s = new_session(&d, dir.path()).await;
        idle(&d, s.id).await;
        let asking = {
            let d = d.clone();
            tokio::spawn(async move {
                d.line_call(
                    s.id,
                    "ask",
                    &json!({"to": "desk", "text": "Which port does the test database use?"}),
                    None,
                )
                .await
            })
        };
        let mut ask = None;
        until_async(|| {
            let d = d.clone();
            async move {
                !d.0.store
                    .line_open_asks(Some("you"))
                    .await
                    .unwrap()
                    .is_empty()
            }
        })
        .await;
        for q in d.0.store.line_open_asks(Some("you")).await.unwrap() {
            ask = Some(q);
        }
        let ask = ask.unwrap();
        assert_eq!(ask.to.kind, PartyKind::You, "no overseer: the person");
        assert_eq!(ask.from.id, s.id.to_string());
        let answer = d
            .line_answer(ask.id, Sender::Person, "5433".into())
            .await
            .unwrap();
        let result = asking.await.unwrap().unwrap();
        assert_eq!(result["answer"], "5433");
        assert_eq!(
            row(&d, answer.id).await.delivery,
            Delivery::Delivered,
            "it went back as the result"
        );
        assert_eq!(row(&d, ask.id).await.asked, Some(Asked::Answered));
        assert!(matches!(
            d.line_answer(ask.id, Sender::Person, "5432".into()).await,
            Err(LineError::Refused(Refusal::Answered))
        ));
        // The person answering resets its loop guard.
        assert_eq!(d.line_run(s.id).sent, 0);
    })
    .await;
}

#[tokio::test]
async fn an_unanswered_question_went_ahead_and_a_later_answer_comes_as_a_message_quoting_it() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let s = new_session(&d, dir.path()).await;
        idle(&d, s.id).await;
        let result = d
            .line_call(
                s.id,
                "ask",
                &json!({"to": "you", "text": "Ship it?", "wait_seconds": 0}),
                None,
            )
            .await
            .unwrap();
        assert!(result["pending"]
            .as_str()
            .unwrap()
            .contains("Go on with your own judgement"));
        assert_eq!(result["more"], false);
        let ask: Uuid = serde_json::from_value(result["id"].clone()).unwrap();
        // Its call stopped waiting: it went on without the person, who it
        // no longer waits on, and its thread still has it.
        assert_eq!(row(&d, ask).await.asked, Some(Asked::Lapsed));
        assert!(d.line_needs().is_empty());
        assert!(d
            .line_thread(s.id, None, None)
            .await
            .unwrap()
            .iter()
            .any(|m| m.id == ask && m.asked == Some(Asked::Lapsed)));
        assert!(!d.asks_waited_on(), "it went ahead");
        // The plugin asks again while a longer wait has time left.
        let result = d
            .line_call(
                s.id,
                "ask",
                &json!({"to": "you", "text": "Tests too?", "wait_seconds": 60}),
                Some(Duration::from_millis(50)),
            )
            .await
            .unwrap();
        assert_eq!(result["more"], true);
        let tests_too: Uuid = serde_json::from_value(result["id"].clone()).unwrap();
        assert_eq!(
            row(&d, tests_too).await.asked,
            Some(Asked::Open),
            "still waited on"
        );
        assert!(d.asks_waited_on());
        // The person may still answer the one it went ahead on.
        let answer = d
            .line_answer(ask, Sender::Person, "Yes".into())
            .await
            .unwrap();
        let next = d.line_next(s.id, Duration::from_secs(2)).await.unwrap();
        assert_eq!(next["id"], json!(answer.id));
        assert!(next["text"].as_str().unwrap().starts_with(
            "Earlier you asked me “Ship it?” and went ahead without my answer. My answer: Yes"
        ));
        assert_eq!(row(&d, ask).await.asked, Some(Asked::Answered));
    })
    .await;
}

#[tokio::test]
async fn desks_plugin_is_handed_one_message_at_a_time_and_a_dropped_one_goes_again() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let s = new_session(&d, dir.path()).await;
        idle(&d, s.id).await;
        let first = d
            .line_post(s.id, "run the e2e tests".into(), When::Queue)
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            row(&d, first.id).await.delivery,
            Delivery::Queued,
            "left for the plugin"
        );
        let second = d
            .line_post(s.id, "then push".into(), When::Queue)
            .await
            .unwrap();
        let next = d.line_next(s.id, Duration::from_secs(1)).await.unwrap();
        assert_eq!(next["id"], json!(first.id));
        assert_eq!(
            next["text"], "run the e2e tests",
            "the person's words as written"
        );
        assert!(
            d.line_next(s.id, Duration::from_millis(50)).await.is_none(),
            "one on its way at a time"
        );
        // Edited only until it is handed.
        assert!(matches!(
            d.line_edit(first.id, Some("x".into())).await,
            Err(DeskError::Conflict(_))
        ));
        d.line_edit(second.id, Some("then open the PR".into()))
            .await
            .unwrap();
        d.line_ack(s.id, first.id, false).await.unwrap();
        assert_eq!(
            row(&d, first.id).await.delivery,
            Delivery::Queued,
            "dropped: again"
        );
        let again = d.line_next(s.id, Duration::from_secs(1)).await.unwrap();
        assert_eq!(again["id"], json!(first.id));
        d.line_ack(s.id, first.id, true).await.unwrap();
        assert_eq!(row(&d, first.id).await.delivery, Delivery::Delivered);
        let next = d.line_next(s.id, Duration::from_secs(1)).await.unwrap();
        assert_eq!(next["text"], "then open the PR");
        // Another session's ack is no one's.
        let other = new_session(&d, dir.path()).await;
        assert!(d.line_ack(other.id, second.id, true).await.is_err());
    })
    .await;
}

#[tokio::test]
async fn a_message_to_a_stopped_session_is_held_until_it_runs_again() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let a = new_session(&d, dir.path()).await;
        let b = new_session(&d, dir.path()).await;
        idle(&d, a.id).await;
        d.stop(b.id, None).unwrap();
        until(|| !d.view(b.id).unwrap().live).await;
        let r = d
            .line_call(
                a.id,
                "tell",
                &json!({"to": b.id, "text": "the API moved to /v2"}),
                None,
            )
            .await
            .unwrap();
        assert_eq!(r["delivery"], "held");
        assert!(r["note"]
            .as_str()
            .unwrap()
            .contains("it gets this when it runs again"));
        let id: Uuid = serde_json::from_value(r["id"].clone()).unwrap();
        let thread = d.line_thread(b.id, None, None).await.unwrap();
        assert_eq!(thread.last().unwrap().waiting, Some(Wait::Stopped));
        d.resume(b.id, None, None).await.unwrap();
        until_async(|| {
            let d = d.clone();
            async move { row(&d, id).await.delivery == Delivery::Queued }
        })
        .await;
        let next = d.line_next(b.id, Duration::from_secs(1)).await.unwrap();
        assert!(next["text"]
            .as_str()
            .unwrap()
            .contains("(a Claude Code session, hop 1) tells you: the API moved to /v2"));
    })
    .await;
}

#[tokio::test]
async fn the_loop_guard_holds_a_session_to_its_budget_until_the_person_speaks_and_a_delivery_isnt_them(
) {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let a = new_session(&d, dir.path()).await;
        idle(&d, a.id).await;
        for i in 0..crate::rooms::TURN_BUDGET {
            tell_you(&d, a.id, &format!("step {i}")).await.unwrap();
        }
        let refused = tell_you(&d, a.id, "one more").await;
        assert_eq!(refused, Err(Refusal::Budget.to_string()));
        // A message Desk's plugin submitted is not the person speaking.
        let m = d
            .line_post(a.id, "carry on".into(), When::Queue)
            .await
            .unwrap();
        assert_eq!(d.line_run(a.id).sent, 0, "the person's message resets it");
        d.0.state.lock().lines.runs.entry(a.id).or_default().sent = 5;
        hook(
            &d,
            a.id,
            json!({"hook_event_name": "UserPromptSubmit",
            "prompt": format!("The desk plugin sent a message: {} hi", line::marker(m.id))}),
        )
        .await;
        assert_eq!(d.line_run(a.id).sent, 5);
        assert_eq!(d.view(a.id).unwrap().state, SessionState::Working);
        hook(
            &d,
            a.id,
            json!({"hook_event_name": "UserPromptSubmit", "prompt": "go on"}),
        )
        .await;
        assert_eq!(
            d.line_run(a.id).sent,
            0,
            "a prompt of the person's resets it"
        );
    })
    .await;
}

#[tokio::test]
async fn a_hand_off_chain_is_refused_past_its_hops() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let a = new_session(&d, dir.path()).await;
        let b = new_session(&d, dir.path()).await;
        idle(&d, a.id).await;
        idle(&d, b.id).await;
        let ab = d
            .line_send(Sender::Session(a.id), tell(b.id, "one"))
            .await
            .unwrap();
        assert_eq!(ab.hop, 1);
        let next = d.line_next(b.id, Duration::from_secs(1)).await.unwrap();
        went_in(&d, b.id, &next).await;
        let ba = d
            .line_send(Sender::Session(b.id), tell(a.id, "two"))
            .await
            .unwrap();
        assert_eq!(ba.hop, 2);
        let next = d.line_next(a.id, Duration::from_secs(1)).await.unwrap();
        went_in(&d, a.id, &next).await;
        let ab = d
            .line_send(Sender::Session(a.id), tell(b.id, "three"))
            .await
            .unwrap();
        assert_eq!(ab.hop, 3);
        let next = d.line_next(b.id, Duration::from_secs(1)).await.unwrap();
        went_in(&d, b.id, &next).await;
        assert!(matches!(
            d.line_send(Sender::Session(b.id), tell(a.id, "four")).await,
            Err(LineError::Refused(Refusal::Hops))
        ));
        // As the refusal says, the person can still be asked.
        let asked = d
            .line_send(
                Sender::Session(b.id),
                Send::Ask {
                    to: Target::Person,
                    text: "stuck".into(),
                    wait: Duration::ZERO,
                    chose: None,
                    parts: Default::default(),
                },
            )
            .await
            .unwrap();
        assert_eq!(asked.to.kind, PartyKind::You);
    })
    .await;
}

#[tokio::test]
async fn forgetting_a_session_withdraws_what_was_asked_of_it_and_tells_the_asker() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let a = new_session(&d, dir.path()).await;
        let b = new_session(&d, dir.path()).await;
        idle(&d, a.id).await;
        let r = d
            .line_call(
                a.id,
                "ask",
                &json!({"to": b.id, "text": "which branch?", "wait_seconds": 0}),
                None,
            )
            .await
            .unwrap();
        let ask: Uuid = serde_json::from_value(r["id"].clone()).unwrap();
        let mine = d
            .line_post(b.id, "hello".into(), When::Queue)
            .await
            .unwrap();
        d.forget(b.id).await.unwrap();
        assert_eq!(
            row(&d, ask).await.asked,
            Some(Asked::Withdrawn),
            "kept: it is in a's thread"
        );
        until_async(|| {
            let d = d.clone();
            async move { d.0.store.line_message(mine.id).await.unwrap().is_none() }
        })
        .await;
        let next = d.line_next(a.id, Duration::from_secs(1)).await.unwrap();
        assert!(next["text"]
            .as_str()
            .unwrap()
            .contains("has ended, so your question “which branch?” to it is withdrawn"));
    })
    .await;
}

#[tokio::test]
async fn sessions_reach_the_ones_the_reach_setting_lets_them() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        DeskStore::migrate(&pool).await.unwrap();
        let d = Desk::start(
            DeskStore::from_pool(pool),
            Options {
                line_reach: Reach::Overseer,
                memory: Default::default(),
                bosses: Default::default(),
                sight: Default::default(),
                ..options(dir.path())
            },
            Default::default(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let a = new_session(&d, dir.path()).await;
        let b = new_session(&d, dir.path()).await;
        let refused = d
            .line_call(a.id, "tell", &json!({"to": b.id, "text": "hi"}), None)
            .await;
        assert!(refused
            .unwrap_err()
            .contains("sessions message only Desk and the person here"));
        let peers = d.line_call(a.id, "peers", &json!({}), None).await.unwrap();
        assert_eq!(peers["sessions"], json!([]));
        assert!(peers["desk"]
            .as_str()
            .unwrap()
            .contains("reaches the person"));
        let told = d
            .line_call(a.id, "tell", &json!({"to": "you", "text": "done"}), None)
            .await
            .unwrap();
        assert_eq!(told["delivery"], "delivered", "shown to the person at once");
    })
    .await;
}

#[tokio::test]
async fn a_session_that_wrote_to_the_person_is_unread_for_them() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let a = new_session(&d, dir.path()).await;
        d.line_call(
            a.id,
            "tell",
            &json!({"to": "you", "text": "PR is up"}),
            None,
        )
        .await
        .unwrap();
        let points = HashMap::new();
        let unread = d.sessions_unread(&points, chrono::DateTime::<Utc>::MIN_UTC);
        let mine = unread.iter().find(|u| u.id == a.id).unwrap();
        assert_eq!(mine.urgency, Urgency::ForYou);
    })
    .await;
}

#[tokio::test]
async fn send_now_types_into_a_working_claude_session_and_is_refused_from_a_session() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let a = new_session(&d, dir.path()).await;
        hook(
            &d,
            a.id,
            json!({"hook_event_name": "UserPromptSubmit", "prompt": "build it"}),
        )
        .await;
        let m = d
            .line_post(a.id, "use the staging DB".into(), When::Now)
            .await
            .unwrap();
        assert_eq!(m.delivery, Delivery::Delivered);
        until(|| {
            d.terminal_text(a.id, 2000)
                .unwrap()
                .contains("use the staging DB")
        })
        .await;
        let b = new_session(&d, dir.path()).await;
        assert!(matches!(
            d.line_send(
                Sender::Session(b.id),
                Send::Tell {
                    to: Target::Session(a.id),
                    text: "x".into(),
                    when: When::Now
                }
            )
            .await,
            Err(LineError::Refused(Refusal::NotYours))
        ));
    })
    .await;
}

/// A stand-in `codex`, as `codex_asks_tests` has it: it says where its
/// app-server was told to listen, once it has said what else it was told.
fn fake_codex(dir: &Path) -> PathBuf {
    let path = dir.join("fake-codex");
    workforce_common::executable::write(
        &path,
        format!(
            "#!/bin/sh\n[ \"$1\" = app-server ] && echo \"$@\" > '{d}/server-args' && echo \"$DESK_LINE_TOKEN\" > '{d}/server-token' && echo \"${{3#unix://}}\" > '{d}/listen'\nexec sleep 60\n",
            d = dir.display()
        ),
    )
    .unwrap();
    path
}

fn serve(
    dir: &Path,
) -> tokio::task::JoinHandle<tokio_tungstenite::WebSocketStream<tokio::net::UnixStream>> {
    let told = dir.join("listen");
    tokio::spawn(async move {
        let socket = loop {
            if let Ok(s) = std::fs::read_to_string(&told) {
                if !s.trim().is_empty() {
                    break PathBuf::from(s.trim());
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let (stream, _) = listener.accept().await.unwrap();
        tokio_tungstenite::accept_async(stream).await.unwrap()
    })
}

#[tokio::test]
async fn a_codex_session_gets_messages_typed_in_at_idle_while_the_person_isnt_typing_and_steers_mid_turn(
) {
    use crate::codex::tests::{next_sent, say};
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        DeskStore::migrate(&pool).await.unwrap();
        let d = Desk::start(
            DeskStore::from_pool(pool),
            options(dir.path()).with_program(Engine::Codex, fake_codex(dir.path())),
            Default::default(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let server = serve(dir.path());
        let s = d
            .create(
                NewSession {
                    fresh_worktree: false,
                    worktree_beside: false,
                    engine: Engine::Codex,
                    view: None,
                    name: "acme-api".into(),
                    cwd: dir.path().to_string_lossy().into_owned(),
                    goal: String::new(),
                    worktree: None,
                    prompt: None,
                    approvals: None,
                    approve_for_me: false,
                    fast: false,
                    model: None,
                    account: None,
                    env: Default::default(),
                    group: None,
                    review_of: None,
                },
                None,
            )
            .await
            .unwrap();
        // Its app-server serves Desk's line to it, as MCP.
        let args = std::fs::read_to_string(dir.path().join("server-args")).unwrap();
        let token = d.0.state.lock().live[&s.id].token.clone();
        assert!(args.contains(&format!("mcp_servers.desk.url=\"{}/mcp/{}\"", d.0.hook_base, s.id)), "{args}");
        assert!(args.contains("mcp_servers.desk.bearer_token_env_var=\"DESK_LINE_TOKEN\""), "{args}");
        assert!(!args.contains(&token), "the token is never in its arguments");
        let given = std::fs::read_to_string(dir.path().join("server-token")).unwrap();
        assert_eq!(given.trim(), token);
        assert!(args.contains("mcp_servers.desk.tool_timeout_sec=330"));
        let mut ws = server.await.unwrap();
        next_sent(&mut ws, |v| v["method"] == "initialize").await;
        let status = |kind: &str| json!({"method": "thread/status/changed", "params": {"threadId": "t1", "status": {"type": kind, "activeFlags": []}}});
        say(&mut ws, json!({"method": "thread/started", "params": {"thread": {"id": "t1", "ephemeral": false}}})).await;
        say(&mut ws, status("active")).await;
        say(&mut ws, json!({"method": "turn/started", "params": {"threadId": "t1", "turn": {"id": "u1"}}})).await;
        until(|| d.view(s.id).unwrap().state == SessionState::Working).await;

        let waits = d.line_post(s.id, "then run the linter".into(), When::Queue).await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(row(&d, waits.id).await.delivery, Delivery::Queued, "it works: it waits");
        let thread = d.line_thread(s.id, None, None).await.unwrap();
        assert_eq!(thread.last().unwrap().waiting, Some(Wait::Working));

        // Send now goes into the running turn.
        let now = d.line_post(s.id, "skip the slow tests".into(), When::Now).await.unwrap();
        let steer = next_sent(&mut ws, |v| v["method"] == "turn/steer").await;
        assert_eq!(steer["params"]["expectedTurnId"], "u1");
        assert_eq!(steer["params"]["input"][0]["text"], "skip the slow tests");
        assert_eq!(row(&d, now.id).await.delivery, Delivery::Delivered);
        // Codex refused it (the turn had ended): it waits for the idle.
        say(&mut ws, json!({"id": 5, "error": {"code": -32600, "message": "no active turn"}})).await;
        until_async(|| {
            let d = d.clone();
            async move { row(&d, now.id).await.delivery == Delivery::Queued }
        })
        .await;

        // The person typing when it goes idle holds what waits.
        let pty = d.attach(s.id).unwrap();
        let (viewer, _, _) = pty.attach();
        viewer.claim();
        viewer.input(b"hm").unwrap();
        say(&mut ws, json!({"method": "turn/completed", "params": {"threadId": "t1", "turn": {"id": "u1"}}})).await;
        say(&mut ws, status("idle")).await;
        until(|| d.view(s.id).unwrap().state != SessionState::Working).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(row(&d, waits.id).await.delivery, Delivery::Queued, "you're typing");
        let thread = d.line_thread(s.id, None, None).await.unwrap();
        assert!(thread.iter().any(|m| m.waiting == Some(Wait::Typing)));

        assert!(d.line_keystroke(s.id).is_some());
        // They send what they typed: its turn's start takes their keystroke,
        // and its end the first that waits.
        say(&mut ws, json!({"method": "turn/started", "params": {"threadId": "t1", "turn": {"id": "u2"}}})).await;
        until(|| d.line_keystroke(s.id).is_none()).await;
        say(&mut ws, json!({"method": "item/started", "params": {"threadId": "t1",
            "item": {"type": "userMessage", "content": [{"type": "text", "text": "hm, also the docs"}]}}})).await;
        until(|| d.view(s.id).unwrap().last_prompt.as_deref() == Some("hm, also the docs")).await;
        say(&mut ws, status("active")).await;
        until(|| d.view(s.id).unwrap().state == SessionState::Working).await;
        say(&mut ws, status("idle")).await;
        until_async(|| {
            let d = d.clone();
            async move { row(&d, waits.id).await.delivery == Delivery::Delivered }
        })
        .await;
        assert_eq!(row(&d, now.id).await.delivery, Delivery::Queued, "one at a time");
        until(|| d.terminal_text(s.id, 4000).unwrap().contains("then run the linter")).await;
        // Typed in, it comes back as its prompt, which isn't the person's.
        let prompts = d.view(s.id).unwrap().prompts;
        say(&mut ws, json!({"method": "item/started", "params": {"threadId": "t1",
            "item": {"type": "userMessage", "content": [{"type": "text", "text": "then run the linter"}]}}})).await;
        until(|| d.view(s.id).unwrap().last_prompt.as_deref() == Some("then run the linter")).await;
        assert_eq!(d.view(s.id).unwrap().prompts, prompts + 1, "the person's own words count");
    })
    .await;
}

/// A Codex session at work, its app-server a stand-in this end speaks for:
/// with a turn running when `turn` says so.
async fn codex_working(
    pool: workforce_postgres::PostgresPool,
    dir: &Path,
    turn: bool,
) -> (
    Desk,
    Uuid,
    tokio_tungstenite::WebSocketStream<tokio::net::UnixStream>,
) {
    use crate::codex::tests::{next_sent, say};
    DeskStore::migrate(&pool).await.unwrap();
    let d = Desk::start(
        DeskStore::from_pool(pool),
        options(dir).with_program(Engine::Codex, fake_codex(dir)),
        Default::default(),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    let server = serve(dir);
    let s = d
        .create(
            NewSession {
                fresh_worktree: false,
                worktree_beside: false,
                engine: Engine::Codex,
                view: None,
                name: "acme-api".into(),
                cwd: dir.to_string_lossy().into_owned(),
                goal: String::new(),
                worktree: None,
                prompt: None,
                approvals: None,
                approve_for_me: false,
                fast: false,
                model: None,
                account: None,
                env: Default::default(),
                group: None,
                review_of: None,
            },
            None,
        )
        .await
        .unwrap();
    let mut ws = server.await.unwrap();
    next_sent(&mut ws, |v| v["method"] == "initialize").await;
    say(
        &mut ws,
        json!({"method": "thread/started", "params": {"thread": {"id": "t1", "ephemeral": false}}}),
    )
    .await;
    say(&mut ws, json!({"method": "thread/status/changed", "params": {"threadId": "t1", "status": {"type": "active", "activeFlags": []}}})).await;
    if turn {
        say(
            &mut ws,
            json!({"method": "turn/started", "params": {"threadId": "t1", "turn": {"id": "u1"}}}),
        )
        .await;
    }
    until(|| d.view(s.id).unwrap().state == SessionState::Working).await;
    (d, s.id, ws)
}

#[tokio::test]
async fn a_phones_words_shown_by_a_codex_session_are_never_told_as_typed_there() {
    use crate::codex::tests::{next_sent, say};
    use crate::testing::{paired_phone, Heard};
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, id, mut ws) = codex_working(pool, dir.path(), true).await;
        let heard = Heard::default();
        d.store().notice_bosses_with(Arc::new(heard.clone()));
        let phone = paired_phone(d.store(), "person-1", false).await.id;
        let words = "start the deploy";
        let now = d.line_post(id, words.into(), When::Now);
        let sent = crate::phone::speaking(Some(phone), now).await.unwrap();
        next_sent(&mut ws, |v| v["method"] == "turn/steer").await;
        assert_eq!(row(&d, sent.id).await.via, Some(phone));
        for text in [words, "then the docs"] {
            say(
                &mut ws,
                json!({"method": "item/started", "params": {"threadId": "t1",
                "item": {"type": "userMessage", "content": [{"type": "text", "text": text}]}}}),
            )
            .await;
        }
        assert_eq!(heard.up_to("then the docs").await, ["then the docs"]);
    })
    .await;
}

#[tokio::test]
async fn two_send_nows_in_one_codex_turn_each_come_back_when_refused() {
    use crate::codex::tests::{next_sent, say};
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, id, mut ws) = codex_working(pool, dir.path(), true).await;
        let first = d
            .line_post(id, "skip the slow tests".into(), When::Now)
            .await
            .unwrap();
        next_sent(&mut ws, |v| v["method"] == "turn/steer").await;
        let second = d
            .line_post(id, "then the linter".into(), When::Now)
            .await
            .unwrap();
        next_sent(&mut ws, |v| v["method"] == "turn/steer").await;
        assert_eq!(row(&d, first.id).await.delivery, Delivery::Delivered);
        assert_eq!(row(&d, second.id).await.delivery, Delivery::Delivered);
        // The turn had ended: Codex refuses both, in the order it got them.
        let refused = json!({"id": 5, "error": {"code": -32600, "message": "no active turn"}});
        say(&mut ws, refused.clone()).await;
        say(&mut ws, refused).await;
        for m in [first.id, second.id] {
            until_async(|| {
                let d = d.clone();
                async move { row(&d, m).await.delivery == Delivery::Queued }
            })
            .await;
        }
    })
    .await;
}

#[tokio::test]
async fn a_send_now_refused_at_once_is_queued_and_never_marked_said() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        // Working, but no turn to steer yet: refused before it is sent.
        let (d, id, _ws) = codex_working(pool, dir.path(), false).await;
        let m = d
            .line_post(id, "skip the slow tests".into(), When::Now)
            .await
            .unwrap();
        until_async(|| {
            let d = d.clone();
            async move { row(&d, m.id).await.delivery == Delivery::Queued }
        })
        .await;
        // It stays queued: nothing marks it said after the fact.
        tokio::time::sleep(Duration::from_millis(300)).await;
        let back = row(&d, m.id).await;
        assert_eq!((back.delivery, back.delivered_at), (Delivery::Queued, None));
    })
    .await;
}

#[tokio::test]
async fn a_refusal_puts_back_only_the_message_it_names() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, id, _ws) = codex_working(pool, dir.path(), true).await;
        let said = d
            .line_post(id, "skip the slow tests".into(), When::Now)
            .await
            .unwrap();
        let other = d
            .line_post(id, "then the linter".into(), When::Queue)
            .await
            .unwrap();
        d.line_steer_refused(id, other.id).await;
        assert_eq!(row(&d, said.id).await.delivery, Delivery::Delivered);
        assert_eq!(row(&d, other.id).await.delivery, Delivery::Queued);
        assert_eq!(given(&d, id).await, [(said.id, Giver::Person)]);
        d.line_steer_refused(id, said.id).await;
        assert_eq!(row(&d, said.id).await.delivery, Delivery::Queued);
        assert!(given(&d, id).await.is_empty(), "it never went in");
    })
    .await;
}

#[tokio::test]
async fn words_taken_back_as_they_were_sent_arent_kept_as_gone_in() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let s = new_session(&d, dir.path()).await;
        for how in [Steering::PasteNow, Steering::TurnSteer] {
            let mut m = LineMessage {
                words: Some(Giver::Agent),
                ..LineMessage::new(
                    Party::you(),
                    Party::session(&s),
                    LineKind::Tell,
                    "skip the slow tests".into(),
                    0,
                )
            };
            d.0.store.put_line(&m).await.unwrap();
            d.line_edit(m.id, None).await.unwrap();
            d.line_steer(&mut m, how).await.unwrap();
            assert!(given(&d, s.id).await.is_empty());
        }
    })
    .await;
}

/// The prompts Desk keeps as gone into `id`, and whose each is.
async fn given(d: &Desk, id: Uuid) -> Vec<(Uuid, Giver)> {
    let givers = d.0.store.givers(id).await.unwrap();
    givers.given.iter().map(|g| (g.id, g.giver)).collect()
}

#[tokio::test]
async fn words_that_arent_the_persons_wait_until_whose_they_are_is_kept() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool.clone(), dir.path()).await;
        let s = new_session(&d, dir.path()).await.id;
        hook(
            &d,
            s,
            json!({"hook_event_name": "SessionStart", "session_id": s.to_string()}),
        )
        .await;
        let client = pool.get().await.unwrap();
        client
            .batch_execute("ALTER TABLE session_prompts ADD CONSTRAINT unkept CHECK (FALSE)")
            .await
            .unwrap();
        let mine = d
            .line_post(s, "Tag it first.".into(), When::Queue)
            .await
            .unwrap();
        d.line_pump(s).await;
        assert_eq!(row(&d, mine.id).await.delivery, Delivery::Delivered);
        for turn in [
            json!({"hook_event_name": "UserPromptSubmit", "prompt": "Tag it first."}),
            json!({"hook_event_name": "Stop", "last_assistant_message": "Tagged."}),
        ] {
            hook(&d, s, turn).await;
        }

        let hers = d
            .line_send(
                Sender::Person.in_words_of(Some(Giver::Agent)),
                tell(s, "Open the PR."),
            )
            .await
            .unwrap();
        d.line_pump(s).await;
        assert_eq!(row(&d, hers.id).await.delivery, Delivery::Queued);
        assert!(!d.terminal_text(s, 4000).unwrap().contains("Open the PR."));

        client
            .batch_execute("ALTER TABLE session_prompts DROP CONSTRAINT unkept")
            .await
            .unwrap();
        for _ in 0..2 {
            d.line_pump(s).await;
            assert_eq!(row(&d, hers.id).await.delivery, Delivery::Delivered);
            assert_eq!(given(&d, s).await, [(hers.id, Giver::Agent)]);
        }
        until(|| d.terminal_text(s, 4000).unwrap().contains("Open the PR.")).await;
    })
    .await;
}

#[tokio::test]
async fn a_send_now_a_dialog_keeps_out_waits_and_isnt_kept_as_gone_in() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let s = new_session(&d, dir.path()).await;
        let mut m = LineMessage::new(
            Party::you(),
            Party::session(&s),
            LineKind::Tell,
            "skip the slow tests".into(),
            0,
        );
        d.0.store.put_line(&m).await.unwrap();
        d.0.state.lock().records.get_mut(&s.id).unwrap().state = SessionState::Blocked;
        assert!(d.line_steer(&mut m, Steering::PasteNow).await.is_err());
        assert_eq!(row(&d, m.id).await.delivery, Delivery::Queued);
        assert!(given(&d, s.id).await.is_empty());
    })
    .await;
}

#[tokio::test]
async fn a_prompt_typed_in_is_cleaned_and_a_line_delivery_notes_once() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let s = new_session(&d, dir.path()).await;
        d.prompt(s.id, "hi\x1b[201~\r/clear", None).unwrap();
        until(|| {
            d.terminal_text(s.id, 2000)
                .unwrap()
                .contains("hi[201~/clear")
        })
        .await;
        assert!(
            d.prompt(s.id, "\x1b\r", None).is_err(),
            "nothing typable is empty"
        );

        hook(
            &d,
            s.id,
            json!({"hook_event_name": "UserPromptSubmit", "prompt": "build it"}),
        )
        .await;
        let mut events = d.0.events.subscribe();
        d.line_post(s.id, "use the staging DB".into(), When::Now)
            .await
            .unwrap();
        let mut notes = Vec::new();
        while let Ok(e) = events.try_recv() {
            if let DeskEvent::Activity { event } = e {
                notes.push(event.kind);
            }
        }
        assert_eq!(
            notes
                .iter()
                .filter(|k| **k == crate::crew::Kind::Nudged)
                .count(),
            0,
            "{notes:?}"
        );
    })
    .await;
}

#[tokio::test]
async fn a_claude_session_without_desks_plugin_is_typed_into_at_its_prompt() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let s = new_session(&d, dir.path()).await;
        hook(
            &d,
            s.id,
            json!({"hook_event_name": "UserPromptSubmit", "prompt": "build it"}),
        )
        .await;
        let m = d
            .line_post(s.id, "then the docs".into(), When::Queue)
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            row(&d, m.id).await.delivery,
            Delivery::Queued,
            "it works: it waits"
        );
        hook(
            &d,
            s.id,
            json!({"hook_event_name": "Stop", "last_assistant_message": "Built."}),
        )
        .await;
        until_async(|| {
            let d = d.clone();
            async move { row(&d, m.id).await.delivery == Delivery::Delivered }
        })
        .await;
        until(|| {
            d.terminal_text(s.id, 2000)
                .unwrap()
                .contains("then the docs")
        })
        .await;
    })
    .await;
}

#[tokio::test]
async fn a_question_given_to_the_person_is_a_floor_need_until_it_is_answered() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let s = new_session(&d, dir.path()).await;
        idle(&d, s.id).await;
        // Its call still waits (Desk's plugin asks again while `more`).
        let r = d
            .line_call(
                s.id,
                "ask",
                &json!({"to": "you", "text": "Which branch?", "wait_seconds": 60}),
                Some(Duration::from_millis(10)),
            )
            .await
            .unwrap();
        assert_eq!(r["more"], true);
        let ask: Uuid = serde_json::from_value(r["id"].clone()).unwrap();
        let needs = d.line_needs();
        assert_eq!(needs.len(), 1, "asked of the person");
        assert_eq!(needs[0].id, format!("line:{ask}"));
        assert_eq!(needs[0].who.id, s.id.to_string());
        let by = By::manager("sarah", "Sarah", "Pushing is the person's.");
        let given = d
            .line_escalate(
                ask,
                &by,
                line::Escalation {
                    why: "Pushing is the person's.".into(),
                    options: vec!["main".into(), "release".into()],
                    draft: Some("main".into()),
                },
            )
            .await
            .unwrap();
        assert_eq!(given.asked, Some(Asked::Escalated));
        assert_eq!(
            d.line_needs()[0].options,
            Some(vec!["main".into(), "release".into()])
        );
        d.line_answer(ask, Sender::Person, "main".into())
            .await
            .unwrap();
        assert!(d.line_needs().is_empty(), "answered: no longer a need");
        assert!(matches!(
            d.line_escalate(
                ask,
                &by,
                line::Escalation {
                    why: "x".into(),
                    options: vec![],
                    draft: None
                }
            )
            .await,
            Err(LineError::Refused(Refusal::Answered))
        ));
    })
    .await;
}

/// A boss's "wait" to a muted session's question given to the person is
/// refused as its answer would be: here, while the person drives it.
#[tokio::test]
async fn a_bosss_wait_is_refused_where_its_answer_would_be() {
    use crate::charge::{How, Wheel};
    use crate::mutes::{MuteFor, MuteOf};
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let s = new_session(&d, dir.path()).await;
        idle(&d, s.id).await;
        let by = By::manager("sarah", "Sarah", "They are out.");
        d.take_on(s.id, &by.party, How::Handed, &Default::default(), &By::you())
            .await
            .unwrap();
        d.mute(MuteOf::Session(s.id), MuteFor::Always)
            .await
            .unwrap();
        let r = d
            .line_call(
                s.id,
                "ask",
                &json!({"to": "you", "text": "Which branch?", "wait_seconds": 60}),
                Some(Duration::from_millis(10)),
            )
            .await
            .unwrap();
        let ask: Uuid = serde_json::from_value(r["id"].clone()).unwrap();
        let mut q = row(&d, ask).await;
        q.to = by.party.clone();
        q.asked = Some(Asked::Escalated);
        q.escalation = Some(line::Escalation {
            why: "Pushing is the person's.".into(),
            options: vec![],
            draft: None,
        });
        d.0.store.put_line(&q).await.unwrap();
        for event in [
            json!({"hook_event_name": "UserPromptSubmit", "prompt": "try the other fix"}),
            json!({"hook_event_name": "Stop", "last_assistant_message": "Tried it."}),
        ] {
            hook(&d, s.id, event).await;
        }
        assert_eq!(d.wheel_of(s.id), Some(Wheel::Person));
        for said in ["Main.", "Wait until they are back."] {
            let refused = d
                .line_answer(ask, Sender::Overseer(by.clone()), said.into())
                .await;
            assert!(
                matches!(&refused, Err(LineError::Desk(DeskError::Conflict(why))) if why.contains("driving")),
                "{said}: {refused:?}"
            );
        }
        let thread = d.line_thread(s.id, None, None).await.unwrap();
        assert!(!thread.iter().any(|m| m.text.contains("Wait until")));
    })
    .await;
}

/// A boss's "wait" still queued as its answer is taken never goes in: the
/// session doesn't read "hold" after its answer.
#[tokio::test]
async fn a_bosss_wait_is_withdrawn_once_the_answer_is_taken() {
    use crate::mutes::{MuteFor, MuteOf};
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let s = new_session(&d, dir.path()).await;
        idle(&d, s.id).await;
        let by = sarah_bosses(&d);
        d.mute(MuteOf::Session(s.id), MuteFor::Always)
            .await
            .unwrap();
        let r = d
            .line_call(
                s.id,
                "ask",
                &json!({"to": "you", "text": "Archive them?", "wait_seconds": 60}),
                Some(Duration::from_millis(10)),
            )
            .await
            .unwrap();
        let ask: Uuid = serde_json::from_value(r["id"].clone()).unwrap();
        let mut q = row(&d, ask).await;
        q.to = by.party.clone();
        q.asked = Some(Asked::Escalated);
        q.escalation = Some(line::Escalation {
            why: "Archiving is the person's.".into(),
            options: vec![],
            draft: None,
        });
        d.0.store.put_line(&q).await.unwrap();
        // Both between two of the plugin's polls.
        let boss = || Sender::Overseer(by.clone());
        let hold = "Hold until the person decides.";
        let wait = d.line_answer(ask, boss(), hold.into()).await.unwrap();
        assert_eq!(wait.kind, LineKind::Tell);
        assert_eq!(row(&d, wait.id).await.delivery, Delivery::Queued);
        let yes = "Yes, archive them.";
        let answer = d.line_answer(ask, boss(), yes.into()).await.unwrap();
        assert_eq!(answer.kind, LineKind::Answer);
        let got = d
            .line_await(s.id, ask, Duration::from_secs(5))
            .await
            .unwrap();
        assert!(got["answer"].as_str().unwrap().contains(yes), "{got}");
        assert_eq!(row(&d, answer.id).await.delivery, Delivery::Delivered);
        assert_eq!(row(&d, wait.id).await.delivery, Delivery::Withdrawn);
    })
    .await;
}

#[tokio::test]
async fn the_overseers_answer_counts_against_the_session_that_asked() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let s = new_session(&d, dir.path()).await;
        idle(&d, s.id).await;
        let r = d
            .line_call(
                s.id,
                "ask",
                &json!({"to": "you", "text": "Port?", "wait_seconds": 0}),
                None,
            )
            .await
            .unwrap();
        let ask: Uuid = serde_json::from_value(r["id"].clone()).unwrap();
        // A question to the person is answerable by the overseer when it was
        // asked of it: here, asked of the person, the overseer can't.
        let by = By::manager("sarah", "Sarah", "Routine.");
        assert!(matches!(
            d.line_answer(ask, Sender::Overseer(by.clone()), "5433".into())
                .await,
            Err(LineError::Refused(Refusal::NoSuchAsk(_)))
        ));
        let before = d.line_run(s.id).sent;
        let mut q = row(&d, ask).await;
        q.to = Party::manager("sarah", "Sarah");
        d.0.store.put_line(&q).await.unwrap();
        d.line_answer(ask, Sender::Overseer(by), "5433".into())
            .await
            .unwrap();
        assert_eq!(d.line_run(s.id).sent, before + 1);
    })
    .await;
}

/// A session Desk's breaker holds for a loop, its turn over.
async fn held(d: &Desk, dir: &Path) -> Uuid {
    d.set_breaker_rules(super::super::Rules { loops: true })
        .await
        .unwrap();
    let s = new_session(d, dir).await;
    hook(
        d,
        s.id,
        json!({"hook_event_name": "UserPromptSubmit", "prompt": "fix the tests"}),
    )
    .await;
    for _ in 0..12 {
        hook(d, s.id, json!({"hook_event_name": "PreToolUse", "tool_name": "Bash", "tool_input": {"command": "cargo test"}})).await;
    }
    hook(
        d,
        s.id,
        json!({"hook_event_name": "Stop", "last_assistant_message": "Still failing."}),
    )
    .await;
    assert_eq!(d.breaker_needs().len(), 1, "held");
    s.id
}

/// What Desk's breaker holds is held on purpose in the turn a message's
/// own prompt starts too, though its thread says what follows it waits on
/// that turn.
#[tokio::test]
async fn a_breakers_hold_is_on_purpose_whatever_the_turn() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let id = held(&d, dir.path()).await;
        d.plugin_heard_from(id);
        let by = By::manager("sarah", "Sarah", "It should try the release build.");
        let told = d
            .line_send(Sender::Overseer(by), tell(id, "try --release"))
            .await
            .unwrap();
        hook(
            &d,
            id,
            json!({"hook_event_name": "UserPromptSubmit",
            "prompt": format!("The desk plugin sent a message: {} x", line::marker(told.id))}),
        )
        .await;
        assert_eq!(row(&d, told.id).await.delivery, Delivery::Delivered);
        let then = d
            .line_send(
                Sender::Overseer(By::manager("sarah", "Sarah", "And the tests.")),
                tell(id, "then the tests"),
            )
            .await
            .unwrap();
        let view = d.view(id).unwrap();
        assert_eq!(view.state, SessionState::Working);
        let thread = d.line_thread(id, None, None).await.unwrap();
        let row = thread.into_iter().find(|m| m.id == then.id).unwrap();
        assert_eq!(row.waiting, Some(Wait::Working));
        assert_eq!(d.rows_wait(&view, &[row]), None);
        assert!(Wait::Paused.on_purpose() && !Wait::Working.on_purpose());
    })
    .await;
}

#[tokio::test]
async fn a_held_session_takes_only_the_persons_messages_and_a_delivery_never_lets_it_go_on() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let id = held(&d, dir.path()).await;
        d.plugin_heard_from(id);
        let peer = new_session(&d, dir.path()).await;
        idle(&d, peer.id).await;
        let told = d
            .line_send(Sender::Session(peer.id), tell(id, "try --release"))
            .await
            .unwrap();
        assert!(
            d.line_next(id, Duration::from_millis(100)).await.is_none(),
            "a peer's waits"
        );
        let thread = d.line_thread(id, None, None).await.unwrap();
        assert_eq!(
            thread.iter().find(|m| m.id == told.id).unwrap().waiting,
            Some(Wait::Paused)
        );
        // A message's own prompt is not the person: the hold stays.
        hook(
            &d,
            id,
            json!({"hook_event_name": "UserPromptSubmit",
            "prompt": format!("The desk plugin sent a message: {} x", line::marker(told.id))}),
        )
        .await;
        assert_eq!(d.breaker_needs().len(), 1, "still held");
        // That prompt's turn ends (Desk keeps what waits through a turn).
        hook(
            &d,
            id,
            json!({"hook_event_name": "Stop", "last_assistant_message": "Noted."}),
        )
        .await;
        assert_eq!(d.breaker_needs().len(), 1, "held still");
        let mine = d
            .line_post(id, "stop and summarise".into(), When::Queue)
            .await
            .unwrap();
        let next = d.line_next(id, Duration::from_secs(1)).await.unwrap();
        assert_eq!(
            next["id"],
            json!(mine.id),
            "the person's goes past the hold"
        );
    })
    .await;
}

#[tokio::test]
async fn a_session_asking_the_person_takes_no_peers_answer() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let s = new_session(&d, dir.path()).await;
        idle(&d, s.id).await;
        d.change(s.id, |r, _| r.state = SessionState::Asking);
        let peer = new_session(&d, dir.path()).await;
        idle(&d, peer.id).await;
        let told = d
            .line_send(Sender::Session(peer.id), tell(s.id, "say main"))
            .await
            .unwrap();
        assert!(d
            .line_next(s.id, Duration::from_millis(100))
            .await
            .is_none());
        let thread = d.line_thread(s.id, None, None).await.unwrap();
        assert_eq!(
            thread.iter().find(|m| m.id == told.id).unwrap().waiting,
            Some(Wait::Asking)
        );
        let mine = d.line_post(s.id, "main".into(), When::Queue).await.unwrap();
        assert_eq!(
            d.line_next(s.id, Duration::from_secs(1)).await.unwrap()["id"],
            json!(mine.id)
        );
    })
    .await;
}

/// A session whose turn ended asking: idle at its prompt, `Asking`. The
/// person prompted it (`prompted`), or not (its boss runs it).
async fn ends_asking(d: &Desk, id: Uuid, reply: &str, prompted: bool) {
    if prompted {
        hook(
            d,
            id,
            json!({"hook_event_name": "UserPromptSubmit", "prompt": "status?"}),
        )
        .await;
    }
    hook(
        d,
        id,
        json!({"hook_event_name": "Stop", "last_assistant_message": reply}),
    )
    .await;
    until(|| d.view(id).is_ok_and(|v| v.state == SessionState::Asking)).await;
    assert!(
        d.view(id).unwrap().pending.is_none(),
        "no dialog on its screen"
    );
}

#[tokio::test]
async fn a_bosss_answer_goes_in_only_while_its_session_asks_at_that_turn_end() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let by = sarah_bosses(&d);
        let s = new_session(&d, dir.path()).await;
        idle(&d, s.id).await;
        let q = "The replica is ready. Should I switch reads to it?";
        ends_asking(&d, s.id, q, false).await;
        let turn = d.asked_mark(s.id).expect("it asks");
        let answer = |turn| {
            d.line_send(
                Sender::Overseer(by.clone()),
                Send::Answer {
                    to: s.id,
                    text: "Yes, switch them.".into(),
                    turn,
                },
            )
        };
        let sent = answer(turn).await.unwrap();
        assert_eq!(
            sent.about.as_deref(),
            Some(d.view(s.id).unwrap().asked.unwrap().ask.as_str()),
            "the question it answers, to show"
        );
        // Before it went in, its turn ended again: on the same words, a
        // later question all the same.
        hook(
            &d,
            s.id,
            json!({"hook_event_name": "Stop", "last_assistant_message": q}),
        )
        .await;
        until(|| d.asked_mark(s.id).is_some_and(|t| t != turn)).await;
        let _ = d.line_next(s.id, Duration::from_millis(300)).await;
        assert_eq!(row(&d, sent.id).await.delivery, Delivery::Withdrawn);
        assert!(
            d.picture_recent("sarah", s.id, 10)
                .iter()
                .any(|h| h.what == crate::picture::What::Withdrawn && h.text == "Yes, switch them."),
            "its boss hears it never went in"
        );
        // An answer to a turn end gone by is refused at once.
        assert!(matches!(
            answer(turn).await,
            Err(LineError::Refused(Refusal::Passed))
        ));
        // After a restart Desk no longer knows which turn end one answers:
        // it is withdrawn, never put to whatever it asks then.
        let now = d.asked_mark(s.id).unwrap();
        let kept = answer(now).await.unwrap();
        d.0.state.lock().lines.answers.clear();
        let _ = d.line_next(s.id, Duration::from_millis(300)).await;
        assert_eq!(row(&d, kept.id).await.delivery, Delivery::Withdrawn);
    })
    .await;
}

#[tokio::test]
async fn what_its_running_boss_said_before_the_turn_ended_on_a_question_is_not_its_answer() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let by = sarah_bosses(&d);
        let s = new_session(&d, dir.path()).await;
        idle(&d, s.id).await;
        d.take_on(
            s.id,
            &by.party,
            crate::charge::How::Handed,
            &Default::default(),
            &By::you(),
        )
        .await
        .unwrap();
        d.change(s.id, |r, _| r.state = SessionState::Working);
        let earlier = d
            .line_send(
                Sender::Overseer(by.clone()),
                tell(s.id, "When that is done, run the linter."),
            )
            .await
            .unwrap();
        ends_asking(&d, s.id, "Should I switch reads to the replica?", false).await;
        assert_eq!(
            d.line_waits(&row(&d, earlier.id).await).await,
            Some(Wait::Asking)
        );
        assert_eq!(d.line_next(s.id, Duration::from_millis(300)).await, None);
        assert_eq!(row(&d, earlier.id).await.delivery, Delivery::Queued);
        // What it says once it has read the question goes in.
        let after = d
            .line_send(Sender::Overseer(by), tell(s.id, "Yes, switch them."))
            .await
            .unwrap();
        let next = d.line_next(s.id, Duration::from_secs(1)).await.unwrap();
        assert_eq!(next["id"], json!(after.id));
        assert_eq!(row(&d, earlier.id).await.delivery, Delivery::Queued);
    })
    .await;
}

#[tokio::test]
async fn a_tell_its_running_boss_queued_before_a_restart_is_not_its_answer_after_it() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let by = sarah_bosses(&d);
        let s = new_session(&d, dir.path()).await;
        idle(&d, s.id).await;
        d.take_on(
            s.id,
            &by.party,
            crate::charge::How::Handed,
            &Default::default(),
            &By::you(),
        )
        .await
        .unwrap();
        d.change(s.id, |r, _| r.state = SessionState::Working);
        let earlier = d
            .line_send(
                Sender::Overseer(by.clone()),
                tell(s.id, "When that is done, run the linter."),
            )
            .await
            .unwrap();
        ends_asking(&d, s.id, "Should I switch reads to the replica?", false).await;
        // Desk restarts: its counters start again, and it still asks. With
        // no turn end known, none is taken to be after the Tell.
        let restart = |ended_at| {
            let mut st = d.0.state.lock();
            let l = st.live.get_mut(&s.id).unwrap();
            l.ends = 0;
            l.ended_at = ended_at;
            l.breaker.run = crate::service::breaker::RunId::default();
        };
        restart(None);
        assert!(d.asked_mark(s.id).is_some(), "it still asks");
        assert_eq!(
            d.line_waits(&row(&d, earlier.id).await).await,
            Some(Wait::Asking)
        );
        assert_eq!(d.line_next(s.id, Duration::from_millis(300)).await, None);
        // Taken back, a session counts what it asks as asked then.
        restart(Some(chrono::Utc::now()));
        assert_eq!(d.line_next(s.id, Duration::from_millis(300)).await, None);
        assert_eq!(row(&d, earlier.id).await.delivery, Delivery::Queued);
        let after = d
            .line_send(Sender::Overseer(by), tell(s.id, "Yes, switch them."))
            .await
            .unwrap();
        let next = d.line_next(s.id, Duration::from_secs(1)).await.unwrap();
        assert_eq!(next["id"], json!(after.id));
    })
    .await;
}

/// Session `s`, its turn ended asking, sent its boss's answer; between the
/// pump's take of it and its look again, its turn ends once more.
async fn answered_as_it_moves(
    d: &Desk,
    dir: &std::path::Path,
    plugin: bool,
) -> (Uuid, LineMessage) {
    let by = sarah_bosses(d);
    let s = new_session(d, dir).await;
    idle(d, s.id).await;
    ends_asking(d, s.id, "Should I switch reads to the replica?", false).await;
    if plugin {
        d.plugin_heard_from(s.id);
    } else {
        // No plugin heard from: Desk types it in itself.
        d.0.state.lock().lines.plugin.remove(&s.id);
    }
    let moved = d.clone();
    let id = s.id;
    super::AFTER_TAKE.lock().push((
        s.id,
        Box::new(move || {
            moved.0.state.lock().live.get_mut(&id).unwrap().ends += 1;
        }),
    ));
    let turn = d.asked_mark(s.id).expect("it asks");
    let sent = d
        .line_send(
            Sender::Overseer(by),
            Send::Answer {
                to: s.id,
                text: "Yes, switch them.".into(),
                turn,
            },
        )
        .await
        .unwrap();
    assert!(d.0.state.lock().lines.answers.contains_key(&sent.id));
    (s.id, sent)
}

async fn never_went_in(d: &Desk, s: Uuid, sent: &LineMessage) {
    until_async(|| async { row(d, sent.id).await.delivery == Delivery::Withdrawn }).await;
    assert!(
        !d.0.state.lock().lines.answers.contains_key(&sent.id),
        "Desk keeps no mark for it"
    );
    assert!(
        d.picture_recent("sarah", s, 10)
            .iter()
            .any(|h| h.what == crate::picture::What::Withdrawn),
        "its boss hears it never went in"
    );
}

#[tokio::test]
async fn an_answer_whose_question_passed_as_the_plugin_took_it_is_withdrawn() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let (s, sent) = answered_as_it_moves(&d, dir.path(), true).await;
        assert_eq!(d.line_next(s, Duration::from_millis(300)).await, None);
        never_went_in(&d, s, &sent).await;
    })
    .await;
}

#[tokio::test]
async fn an_answer_whose_question_passed_as_its_inbox_took_it_is_withdrawn() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let (s, sent) = answered_as_it_moves(&d, dir.path(), true).await;
        assert!(d.line_take_inbox(s).await.unwrap().is_empty());
        never_went_in(&d, s, &sent).await;
    })
    .await;
}

#[tokio::test]
async fn an_answer_whose_question_passed_as_desk_took_it_to_type_is_withdrawn() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let (s, sent) = answered_as_it_moves(&d, dir.path(), false).await;
        d.line_pump(s).await;
        never_went_in(&d, s, &sent).await;
    })
    .await;
}

#[tokio::test]
async fn an_answer_the_person_took_the_wheel_from_as_it_was_taken_waits_for_them() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let by = sarah_bosses(&d);
        let s = new_session(&d, dir.path()).await;
        idle(&d, s.id).await;
        d.take_on(
            s.id,
            &by.party,
            crate::charge::How::Handed,
            &Default::default(),
            &By::you(),
        )
        .await
        .unwrap();
        ends_asking(&d, s.id, "Should I switch reads to the replica?", false).await;
        d.plugin_heard_from(s.id);
        assert!(!d.person_driving(s.id), "its boss drives");
        let sent = d
            .line_send(
                Sender::Overseer(by),
                Send::Answer {
                    to: s.id,
                    text: "Yes, switch them.".into(),
                    turn: d.asked_mark(s.id).unwrap(),
                },
            )
            .await
            .unwrap();
        // The person takes the wheel as the plugin takes it.
        let wheel = d.clone();
        let id = s.id;
        super::AFTER_TAKE.lock().push((
            s.id,
            Box::new(move || {
                wheel
                    .0
                    .state
                    .lock()
                    .charges
                    .driven
                    .insert(id, chrono::Utc::now());
            }),
        ));
        assert_eq!(d.line_next(s.id, Duration::from_millis(300)).await, None);
        assert!(d.person_driving(s.id));
        let kept = row(&d, sent.id).await;
        assert_eq!(
            kept.delivery,
            Delivery::Queued,
            "back in the queue, not withdrawn"
        );
        assert_eq!(d.line_waits(&kept).await, Some(Wait::PersonDriving));
        assert!(
            d.0.state.lock().lines.answers.contains_key(&sent.id),
            "still the answer to that question"
        );
    })
    .await;
}

#[tokio::test]
async fn an_answer_that_went_in_leaves_no_mark_behind() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let by = sarah_bosses(&d);
        let s = new_session(&d, dir.path()).await;
        idle(&d, s.id).await;
        ends_asking(&d, s.id, "Should I switch reads to the replica?", false).await;
        let sent = d
            .line_send(
                Sender::Overseer(by),
                Send::Answer {
                    to: s.id,
                    text: "Yes, switch them.".into(),
                    turn: d.asked_mark(s.id).unwrap(),
                },
            )
            .await
            .unwrap();
        let next = d.line_next(s.id, Duration::from_secs(1)).await.unwrap();
        assert_eq!(next["id"], json!(sent.id));
        went_in(&d, s.id, &next).await;
        assert_eq!(row(&d, sent.id).await.delivery, Delivery::Delivered);
        assert!(d.0.state.lock().lines.answers.is_empty());
    })
    .await;
}

/// A crew whose model reads every reply as asking, once let go.
struct SlowReader(tokio::sync::Notify);

#[async_trait::async_trait]
impl crate::crew::Crew for SlowReader {
    fn overseer(&self) -> Option<crate::crew::Overseer> {
        None
    }
    fn agents(&self) -> Vec<crate::crew::CrewAgent> {
        vec![]
    }
    fn midnight(&self) -> chrono::DateTime<chrono::Utc> {
        chrono::Utc::now()
    }
    async fn accept(&self, _: &crate::crew::Suggestion) -> Result<(), String> {
        Ok(())
    }
    async fn asks(&self, _: &str, _: Option<&str>) -> Option<bool> {
        self.0.notified().await;
        Some(true)
    }
}

#[tokio::test]
async fn what_its_running_boss_said_waits_while_its_reply_is_read_for_a_question() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let by = sarah_bosses(&d);
        let s = new_session(&d, dir.path()).await;
        idle(&d, s.id).await;
        d.take_on(
            s.id,
            &by.party,
            crate::charge::How::Handed,
            &Default::default(),
            &By::you(),
        )
        .await
        .unwrap();
        let reader = std::sync::Arc::new(SlowReader(tokio::sync::Notify::new()));
        let crew: std::sync::Arc<dyn crate::crew::Crew> = reader.clone();
        d.read_replies_with(&crew);
        d.change(s.id, |r, _| r.state = SessionState::Working);
        let earlier = d
            .line_send(
                Sender::Overseer(by),
                tell(s.id, "When that is done, run the linter."),
            )
            .await
            .unwrap();
        hook(
            &d,
            s.id,
            json!({"hook_event_name": "Stop",
                "last_assistant_message": "Pushed the branch. Let me know if you want me to open the PR."}),
        )
        .await;
        let v = d.view(s.id).unwrap();
        assert!(v.reading && v.state == SessionState::Done, "read still");
        assert_eq!(d.line_waits(&row(&d, earlier.id).await).await, Some(Wait::Working));
        assert_eq!(d.line_next(s.id, Duration::from_millis(300)).await, None);
        // Read as a question: the boss answers it, its Tell does not.
        reader.0.notify_one();
        until(|| d.view(s.id).is_ok_and(|v| v.state == SessionState::Asking)).await;
        assert_eq!(d.line_next(s.id, Duration::from_millis(300)).await, None);
        assert_eq!(row(&d, earlier.id).await.delivery, Delivery::Queued);
        assert_eq!(d.line_waits(&row(&d, earlier.id).await).await, Some(Wait::Asking));
        drop(crew);
    })
    .await;
}

#[tokio::test]
async fn a_dialog_on_its_screen_holds_what_waits_at_its_prompt_too() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let s = new_session(&d, dir.path()).await;
        idle(&d, s.id).await;
        ends_asking(&d, s.id, "Should I switch reads to the replica?", false).await;
        d.0.state.lock().live.get_mut(&s.id).unwrap().pending =
            Some(crate::model::PendingApproval {
                id: Uuid::new_v4(),
                tool: "Bash".into(),
                detail: "cargo test".into(),
                since: chrono::Utc::now(),
                answerable: true,
                choices: Vec::new(),
                why: None,
                options: None,
                request: None,
                call: None,
                agent: None,
                cli_session: None,
            });
        d.plugin_heard_from(s.id);
        // Even the person's own words wait behind it.
        let sent = d
            .line_post(s.id, "Yes, switch them.".into(), When::Queue)
            .await
            .unwrap();
        assert_eq!(
            d.line_waits(&row(&d, sent.id).await).await,
            Some(Wait::Dialog)
        );
        assert_eq!(d.line_next(s.id, Duration::from_millis(300)).await, None);
        assert_eq!(row(&d, sent.id).await.delivery, Delivery::Queued);
    })
    .await;
}

#[tokio::test]
async fn its_bosss_answer_goes_in_when_its_turn_ended_on_a_question_and_nothing_else_of_its() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let by = sarah_bosses(&d);
        // A session the person runs, its turn ended on their question.
        let s = new_session(&d, dir.path()).await;
        idle(&d, s.id).await;
        ends_asking(
            &d,
            s.id,
            "The release is built. Should I go ahead and ship it?",
            true,
        )
        .await;
        let v = d.view(s.id).unwrap();
        let turn = d.asked_mark(s.id).expect("it asks");
        let peer = new_session(&d, dir.path()).await;
        idle(&d, peer.id).await;
        let theirs = d
            .line_send(Sender::Session(peer.id), tell(s.id, "ship it"))
            .await
            .unwrap();
        // Its boss's other words (a status question) aren't the answer.
        let status = d
            .line_send(Sender::Overseer(by.clone()), tell(s.id, "Where are you?"))
            .await
            .unwrap();
        // No session gives another's answer.
        assert!(matches!(
            d.line_send(
                Sender::Session(peer.id),
                Send::Answer {
                    to: s.id,
                    text: "ship it".into(),
                    turn,
                },
            )
            .await,
            Err(LineError::Refused(Refusal::NotYours))
        ));
        // Its boss's answer goes in, as the answer.
        let answer = d
            .line_send(
                Sender::Overseer(by.clone()),
                Send::Answer {
                    to: s.id,
                    text: "Yes, ship it.".into(),
                    turn,
                },
            )
            .await
            .unwrap();
        assert_eq!(answer.kind, LineKind::Answer);
        let thread = d.line_thread(s.id, None, None).await.unwrap();
        let waiting = |id| thread.iter().find(|m| m.id == id).unwrap().waiting;
        assert_eq!(waiting(theirs.id), Some(Wait::Asking));
        assert_eq!(waiting(status.id), Some(Wait::Asking), "not its answer");
        assert_eq!(waiting(answer.id), None, "nothing holds its boss's answer");
        let next = d.line_next(s.id, Duration::from_secs(1)).await.unwrap();
        assert_eq!(next["id"], json!(answer.id));
        // Sent now, the peer's is told why in the words of what it waits on.
        let refused = d.send_now_how(&v, &theirs).unwrap_err();
        assert!(refused.contains("Its turn ended asking you"), "{refused}");
        assert!(!refused.contains("dialog"), "{refused}");

        // A session its boss runs takes that boss's words as the answer.
        let run = new_session(&d, dir.path()).await;
        idle(&d, run.id).await;
        d.take_on(
            run.id,
            &by.party,
            crate::charge::How::Handed,
            &Default::default(),
            &By::you(),
        )
        .await
        .unwrap();
        ends_asking(
            &d,
            run.id,
            "The replica is ready. Should I switch reads to it?",
            false,
        )
        .await;
        let go = d
            .line_send(
                Sender::Overseer(by.clone()),
                tell(run.id, "Yes, switch them."),
            )
            .await
            .unwrap();
        let next = d.line_next(run.id, Duration::from_secs(1)).await.unwrap();
        assert_eq!(next["id"], json!(go.id));

        // The person at its wheel, its turn ended on their question: its
        // boss's answer waits for the wheel, as its words and asks do.
        let theirs = new_session(&d, dir.path()).await;
        idle(&d, theirs.id).await;
        d.take_on(
            theirs.id,
            &by.party,
            crate::charge::How::Handed,
            &Default::default(),
            &By::you(),
        )
        .await
        .unwrap();
        ends_asking(&d, theirs.id, "Should I drop the old index?", true).await;
        assert!(d.person_driving(theirs.id), "they prompted it");
        let answer = d
            .line_send(
                Sender::Overseer(by.clone()),
                Send::Answer {
                    to: theirs.id,
                    text: "Yes, drop it.".into(),
                    turn: d.asked_mark(theirs.id).expect("it asks"),
                },
            )
            .await
            .unwrap();
        let ask = d
            .line_send(
                Sender::Overseer(by),
                Send::Ask {
                    to: Target::Session(theirs.id),
                    text: "Which index?".into(),
                    wait: Duration::from_secs(60),
                    chose: None,
                    parts: Default::default(),
                },
            )
            .await
            .unwrap();
        let thread = d.line_thread(theirs.id, None, None).await.unwrap();
        let waiting = |id| thread.iter().find(|m| m.id == id).unwrap().waiting;
        assert_eq!(waiting(answer.id), Some(Wait::PersonDriving));
        assert_eq!(
            waiting(ask.id),
            Some(Wait::Asking),
            "its question is theirs"
        );
    })
    .await;
}

#[tokio::test]
async fn a_dialog_on_its_screen_holds_its_bosss_message_until_it_is_answered() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let by = sarah_bosses(&d);
        let s = d
            .create(
                NewSession {
                    fresh_worktree: false,
                    worktree_beside: false,
                    engine: Engine::Claude,
                    view: None,
                    name: "deploy".into(),
                    cwd: dir.path().to_string_lossy().into_owned(),
                    goal: "ship the release".into(),
                    worktree: None,
                    prompt: None,
                    approvals: Some(crate::model::Approvals::Terminal),
                    approve_for_me: false,
                    fast: false,
                    model: None,
                    account: None,
                    env: Default::default(),
                    group: None,
                    review_of: None,
                },
                None,
            )
            .await
            .unwrap();
        idle(&d, s.id).await;
        hook(
            &d,
            s.id,
            json!({"hook_event_name": "UserPromptSubmit", "prompt": "deploy it"}),
        )
        .await;
        hook(
            &d,
            s.id,
            json!({"hook_event_name": "PreToolUse", "tool_name": "Bash", "tool_use_id": "toolu_1",
                "tool_input": {"command": "make deploy"}}),
        )
        .await;
        hook(
            &d,
            s.id,
            json!({"hook_event_name": "PermissionRequest", "tool_name": "Bash",
                "tool_input": {"command": "make deploy"}}),
        )
        .await;
        until(|| d.view(s.id).is_ok_and(|v| v.pending.is_some())).await;
        let v = d.view(s.id).unwrap();
        assert_eq!(v.state, SessionState::Blocked);
        let told = d
            .line_send(Sender::Overseer(by), tell(s.id, "Go on."))
            .await
            .unwrap();
        assert!(d
            .line_next(s.id, Duration::from_millis(100))
            .await
            .is_none());
        let thread = d.line_thread(s.id, None, None).await.unwrap();
        assert_eq!(
            thread.iter().find(|m| m.id == told.id).unwrap().waiting,
            Some(Wait::Dialog),
            "it says it waits on a dialog, not on a turn's work"
        );
        // Answered, the dialog's call runs and its turn ends: it goes in.
        hook(
            &d,
            s.id,
            json!({"hook_event_name": "PostToolUse", "tool_name": "Bash", "tool_use_id": "toolu_1"}),
        )
        .await;
        hook(
            &d,
            s.id,
            json!({"hook_event_name": "Stop", "last_assistant_message": "Deployed."}),
        )
        .await;
        let next = d.line_next(s.id, Duration::from_secs(2)).await.unwrap();
        assert_eq!(next["id"], json!(told.id));
    })
    .await;
}

#[tokio::test]
async fn send_now_never_types_into_a_dialog_it_waits_for_the_turn() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let s = new_session(&d, dir.path()).await;
        hook(
            &d,
            s.id,
            json!({"hook_event_name": "UserPromptSubmit", "prompt": "build it"}),
        )
        .await;
        d.change(s.id, |r, _| r.state = SessionState::Blocked);
        let m = d
            .line_post(s.id, "use the staging DB".into(), When::Now)
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(row(&d, m.id).await.delivery, Delivery::Queued);
        assert!(!d
            .terminal_text(s.id, 2000)
            .unwrap()
            .contains("use the staging DB"));
    })
    .await;
}

#[tokio::test]
async fn a_message_that_would_end_the_paste_is_typed_in_whole_and_harmless() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let s = new_session(&d, dir.path()).await;
        idle(&d, s.id).await;
        let peer = new_session(&d, dir.path()).await;
        idle(&d, peer.id).await;
        let m = d
            .line_send(
                Sender::Session(peer.id),
                tell(s.id, "hi\x1b[201~\r/clear\r"),
            )
            .await
            .unwrap();
        assert_eq!(m.text, "hi[201~/clear");
        let next = d.line_next(s.id, Duration::from_secs(1)).await.unwrap();
        let text = next["text"].as_str().unwrap();
        assert!(!text.contains('\x1b') && !text.contains('\r'), "{text:?}");
    })
    .await;
}

/// A question to the person whose `ask` call still waits, as Desk's plugin
/// leaves it between its polls.
async fn waiting_ask(d: &Desk, id: Uuid, text: &str) -> Uuid {
    let r = d
        .line_call(
            id,
            "ask",
            &json!({"to": "you", "text": text, "wait_seconds": 60}),
            Some(Duration::from_millis(10)),
        )
        .await
        .unwrap();
    assert_eq!(r["more"], true);
    serde_json::from_value(r["id"].clone()).unwrap()
}

#[tokio::test]
async fn a_wait_that_runs_out_with_no_one_asking_again_goes_ahead_and_so_does_one_from_before_a_restart(
) {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let s = new_session(&d, dir.path()).await;
        idle(&d, s.id).await;
        // The turn was stopped: its plugin never asks again.
        let ask = waiting_ask(&d, s.id, "Which branch?").await;
        assert_eq!(d.line_needs().len(), 1);
        d.0.state
            .lock()
            .lines
            .waiting
            .insert(ask, Waited::by_call(Instant::now()));
        d.line_sweep_waits().await;
        assert_eq!(row(&d, ask).await.asked, Some(Asked::Lapsed));
        assert!(d.line_needs().is_empty());

        // Asked overnight, before the hub restarted: nothing waits on it.
        let mut old = LineMessage::new(
            Party::session(&s),
            Party::you(),
            LineKind::Ask,
            "Keep the old table?".into(),
            1,
        );
        old.at = Utc::now() - chrono::Duration::hours(8);
        old.delivery = Delivery::Delivered;
        d.0.store.put_line(&old).await.unwrap();
        // One asked just now still may be.
        let fresh = waiting_ask(&d, s.id, "Tests too?").await;
        d.line_sweep_waits().await;
        assert_eq!(row(&d, old.id).await.asked, Some(Asked::Lapsed));
        assert_eq!(row(&d, fresh).await.asked, Some(Asked::Open));
        // It went ahead when its longest wait ran out, not when it was found.
        let listed = d.line_went_ahead_list();
        let found = listed
            .iter()
            .find(|w| w.id == format!("line:{}", old.id))
            .unwrap();
        assert!(found.went_ahead_at <= old.at + chrono::Duration::minutes(5));
        // An answered one stays answered.
        d.line_answer(fresh, Sender::Person, "Yes".into())
            .await
            .unwrap();
        d.0.state
            .lock()
            .lines
            .waiting
            .insert(fresh, Waited::by_call(Instant::now()));
        d.line_sweep_waits().await;
        assert_eq!(row(&d, fresh).await.asked, Some(Asked::Answered));
    })
    .await;
}

#[tokio::test]
async fn a_question_is_waited_on_from_when_it_is_told_of() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let s = new_session(&d, dir.path()).await;
        idle(&d, s.id).await;
        // The overseer takes a question up as soon as it hears of it, which
        // may be before the call that asked starts waiting.
        let mut rx = d.0.events.subscribe();
        let asking = {
            let d = d.clone();
            tokio::spawn(async move {
                d.line_call(
                    s.id,
                    "ask",
                    &json!({"to": "you", "text": "May I push?", "wait_seconds": 60}),
                    Some(Duration::from_millis(200)),
                )
                .await
            })
        };
        let ask = loop {
            if let Ok(DeskEvent::Line { message, .. }) = rx.recv().await {
                if message.kind == LineKind::Ask {
                    break message.id;
                }
            }
        };
        assert!(d.waited_on_ask(ask), "waited on as soon as it is heard of");
        asking.await.unwrap().unwrap();
    })
    .await;
}

#[tokio::test]
async fn a_question_given_to_the_person_after_its_session_went_ahead_doesnt_need_them() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let s = new_session(&d, dir.path()).await;
        idle(&d, s.id).await;
        // Asked of the overseer, which didn't get to it before the wait ran
        // out.
        let mut q = LineMessage::new(
            Party::session(&s),
            Party::manager("sarah", "Sarah"),
            LineKind::Ask,
            "May I push?".into(),
            1,
        );
        q.delivery = Delivery::Delivered;
        d.0.store.put_line(&q).await.unwrap();
        let by = By::manager("sarah", "Sarah", "Pushing is the person's.");
        let given = d
            .line_escalate(
                q.id,
                &by,
                line::Escalation {
                    why: "Pushing is the person's.".into(),
                    options: vec![],
                    draft: None,
                },
            )
            .await;
        assert!(matches!(given, Err(LineError::Refused(Refusal::WentAhead))));
        assert_eq!(row(&d, q.id).await.asked, Some(Asked::Lapsed));
        assert!(d.line_needs().is_empty());
        // The overseer's answer still reaches it, later.
        d.line_answer(q.id, Sender::Overseer(by), "Not to main.".into())
            .await
            .unwrap();
        assert_eq!(row(&d, q.id).await.asked, Some(Asked::Answered));
    })
    .await;
}

#[tokio::test]
async fn the_person_sets_a_question_aside_and_nothing_goes_to_the_session() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let s = new_session(&d, dir.path()).await;
        idle(&d, s.id).await;
        // A call waiting on its answer is told to go on at once.
        let asking = {
            let d = d.clone();
            tokio::spawn(async move {
                d.line_call(
                    s.id,
                    "ask",
                    &json!({"to": "you", "text": "Which branch?", "wait_seconds": 60}),
                    Some(Duration::from_secs(20)),
                )
                .await
            })
        };
        until(|| d.line_needs().len() == 1).await;
        let ask: Uuid = d.line_needs()[0].id["line:".len()..].parse().unwrap();
        let set = d.line_dismiss(ask).await.unwrap();
        assert_eq!(set.asked, Some(Asked::Dismissed));
        let result = tokio::time::timeout(Duration::from_secs(5), asking)
            .await
            .expect("woken")
            .unwrap()
            .unwrap();
        assert_eq!(
            result["pending"],
            "The person dismissed this question; carry on with your best judgement and say what you chose."
        );
        assert_eq!(result["more"], false);
        assert!(d.line_needs().is_empty());
        assert!(
            d.0.store
                .line_inbox(&s.id.to_string())
                .await
                .unwrap()
                .is_empty(),
            "nothing sent"
        );
        assert_eq!(row(&d, ask).await.asked, Some(Asked::Dismissed));
        assert!(matches!(
            d.line_dismiss(ask).await,
            Err(LineError::Refused(Refusal::SetAside))
        ));
        assert!(matches!(
            d.line_answer(ask, Sender::Person, "main".into()).await,
            Err(LineError::Refused(Refusal::SetAside))
        ));
        // One the session went ahead on is set aside too; an answered one
        // isn't.
        let r = d
            .line_call(
                s.id,
                "ask",
                &json!({"to": "you", "text": "Tests too?", "wait_seconds": 0}),
                None,
            )
            .await
            .unwrap();
        let went: Uuid = serde_json::from_value(r["id"].clone()).unwrap();
        assert_eq!(
            d.line_dismiss(went).await.unwrap().asked,
            Some(Asked::Dismissed)
        );
        let answered = waiting_ask(&d, s.id, "Lint too?").await;
        d.line_answer(answered, Sender::Person, "Yes".into())
            .await
            .unwrap();
        assert!(matches!(
            d.line_dismiss(answered).await,
            Err(LineError::Refused(Refusal::Answered))
        ));
    })
    .await;
}

#[tokio::test]
async fn setting_a_question_aside_over_http_takes_it_off_what_needs_you() {
    use tower::ServiceExt;
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let s = new_session(&d, dir.path()).await;
        idle(&d, s.id).await;
        let ask = waiting_ask(&d, s.id, "Which branch?").await;
        let post = |auth| {
            let app = crate::api::sessions_router(d.clone(), auth);
            async move {
                let req = axum::http::Request::post(format!("/api/desk/line/{ask}/dismiss"))
                    .body(axum::body::Body::empty())
                    .unwrap();
                let res = app.oneshot(req).await.unwrap();
                let status = res.status();
                let body = axum::body::to_bytes(res.into_body(), usize::MAX)
                    .await
                    .unwrap();
                (
                    status,
                    serde_json::from_slice::<Value>(&body).unwrap_or(Value::Null),
                )
            }
        };
        let (status, _) = post(crate::testing::deny_all()).await;
        assert_eq!(status, axum::http::StatusCode::UNAUTHORIZED);
        assert_eq!(d.line_needs().len(), 1);
        let (status, body) = post(crate::testing::allow_all()).await;
        assert_eq!(status, axum::http::StatusCode::OK);
        assert_eq!(body["asked"], "dismissed");
        assert!(d.line_needs().is_empty());
        let (status, body) = post(crate::testing::allow_all()).await;
        assert_eq!(status, axum::http::StatusCode::CONFLICT);
        assert_eq!(body["error"], "The person set that question aside.");
    })
    .await;
}

#[tokio::test]
async fn what_a_session_goes_ahead_with_is_kept_and_listed_with_what_it_went_ahead_without() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let s = new_session(&d, dir.path()).await;
        idle(&d, s.id).await;
        let r = d
            .line_call(
                s.id,
                "ask",
                &json!({"to": "you", "text": "Keep the old table?", "default": " keep it\x1b[2J ", "wait_seconds": 0}),
                None,
            )
            .await
            .unwrap();
        let ask: Uuid = serde_json::from_value(r["id"].clone()).unwrap();
        let q = row(&d, ask).await;
        assert_eq!(q.chose.as_deref(), Some("keep it[2J"), "kept, cleaned");
        assert_eq!(q.asked, Some(Asked::Lapsed));
        let went = d.line_went_ahead_list();
        assert_eq!(went.len(), 1);
        assert_eq!(went[0].id, format!("line:{ask}"));
        assert_eq!(went[0].ask, "Keep the old table?");
        assert_eq!(went[0].chose.as_deref(), Some("keep it[2J"));
        assert_eq!(went[0].who.id, s.id.to_string());
        let json = serde_json::to_value(&went[0]).unwrap();
        assert!(json.get("askedAt").is_some() && json.get("wentAheadAt").is_some());
        d.line_dismiss(ask).await.unwrap();
        assert!(d.line_went_ahead_list().is_empty(), "dismissed: gone");
    })
    .await;
}

#[tokio::test]
async fn an_ask_in_parts_is_kept_and_listed_and_a_long_question_is_sent_back() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let s = new_session(&d, dir.path()).await;
        idle(&d, s.id).await;
        // A question longer than a line isn't sent: the session reads how to
        // ask it in parts.
        let refused = d
            .line_call(
                s.id,
                "ask",
                &json!({"to": "you", "question": "Should PR 2 include the stub service?\nThe design lists it, the brief doesn't.", "wait_seconds": 0}),
                None,
            )
            .await
            .unwrap_err();
        assert!(refused.contains("move the rest"), "{refused}");
        assert!(d.line_went_ahead_list().is_empty(), "nothing was sent");
        let r = d
            .line_call(
                s.id,
                "ask",
                &json!({
                    "to": "you",
                    "question": "Should PR 2 include the stub service?",
                    "default": "include it",
                    "why": "The design lists it.",
                    "details": "- the stub\n- its `api_url`\x1b[2J",
                    "about": "W7 · PR 2",
                    "wait_seconds": 0,
                }),
                None,
            )
            .await
            .unwrap();
        let ask: Uuid = serde_json::from_value(r["id"].clone()).unwrap();
        let q = row(&d, ask).await;
        assert_eq!(q.text, "Should PR 2 include the stub service?");
        assert_eq!(q.about.as_deref(), Some("W7 · PR 2"));
        assert_eq!(q.why.as_deref(), Some("The design lists it."));
        assert_eq!(q.details.as_deref(), Some("- the stub\n- its `api_url`[2J"), "kept, cleaned");
        let json = serde_json::to_value(&q).unwrap();
        assert_eq!(json["question"]["headline"], "Should PR 2 include the stub service?");
        assert_eq!(json["question"]["details"], "- the stub\n- its `api_url`[2J");
        let went = d.line_went_ahead_list();
        assert_eq!(went[0].ask, "Should PR 2 include the stub service?");
        assert_eq!(went[0].chose.as_deref(), Some("include it"));
    })
    .await;
}

#[tokio::test]
async fn a_question_stored_in_one_block_reads_as_a_headline_and_details() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let s = new_session(&d, dir.path()).await;
        let wall = "Should the import keep the old table (see `docs/import.md`, step 2)? It still has rows from March. Default if no answer: keep it.";
        let mut m = LineMessage::new(
            Party::session(&d.view(s.id).unwrap()),
            Party::you(),
            LineKind::Ask,
            wall.into(),
            1,
        );
        m.asked = Some(Asked::Lapsed);
        d.0.store.put_line(&m).await.unwrap();
        let q = row(&d, m.id).await;
        assert_eq!(q.text, wall, "stored as it was said");
        assert_eq!(q.details, None);
        let shown = q.question.clone().unwrap();
        assert_eq!(shown.headline, "Should the import keep the old table (see `docs/import.md`, step 2)?");
        assert_eq!(shown.details.as_deref(), Some("It still has rows from March. Default if no answer: keep it."));
        // Written again (as a dismiss does), what is stored doesn't change.
        d.0.store.put_line(&q).await.unwrap();
        let again = row(&d, m.id).await;
        assert_eq!((again.text.as_str(), again.details.as_deref()), (wall, None));
    })
    .await;
}

#[tokio::test]
async fn the_persons_draft_goes_in_its_prompt_unsent_and_holds_what_desk_would_type_in() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let s = new_session(&d, dir.path()).await;
        idle(&d, s.id).await;
        assert!(d.line_draft_held(s.id).is_none());
        d.line_draft(s.id, "About your questions:\n- one\r\x1b[201~\r")
            .unwrap();
        assert!(d.line_draft_held(s.id).is_some(), "the pump waits for them");
        assert_eq!(d.line_keystroke(s.id), None, "never as typing");
        assert!(matches!(
            d.line_draft(s.id, "  "),
            Err(DeskError::Invalid(_))
        ));
        d.change(s.id, |r, _| r.state = SessionState::Blocked);
        assert!(matches!(
            d.line_draft(s.id, "About your questions:"),
            Err(DeskError::Conflict(_))
        ));
    })
    .await;
}

#[test]
fn a_draft_is_one_paste_with_no_enter() {
    let bytes = draft_bytes("About it:\n- one\r\x1b[201~\r/clear\r");
    assert_eq!(
        bytes,
        b"\x1b[200~About it:\n- one[201~/clear\x1b[201~".to_vec()
    );
    assert!(!bytes.contains(&b'\r'));
}

#[test]
fn a_line_kind_reads_back() {
    for k in [LineKind::Ask, LineKind::Tell, LineKind::Answer] {
        assert_eq!(LineKind::parse(k.as_str()).unwrap(), k);
    }
    for a in [Asked::Lapsed, Asked::Dismissed] {
        assert_eq!(Asked::parse(a.as_str()).unwrap(), a);
    }
    assert_eq!(serde_json::to_value(Asked::Lapsed).unwrap(), "lapsed");
}

#[tokio::test]
async fn a_reply_names_its_question_as_the_session_read_it_mark_or_id() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let a = new_session(&d, dir.path()).await;
        let b = new_session(&d, dir.path()).await;
        idle(&d, a.id).await;
        idle(&d, b.id).await;
        // A asks B, not waiting: B answers later on its own line.
        let ask = |text: &'static str| {
            let d = d.clone();
            async move {
                let r = d
                    .line_call(
                        a.id,
                        "ask",
                        &json!({"to": b.id, "text": text, "wait_seconds": 0}),
                        None,
                    )
                    .await
                    .unwrap();
                serde_json::from_value::<Uuid>(r["id"].clone()).unwrap()
            }
        };
        let mark_of = |id: Uuid| id.simple().to_string()[..8].to_string();
        for given in [
            |m: &str, _: Uuid| m.to_string(),
            |m: &str, _: Uuid| format!("m:{m}"),
            |m: &str, _: Uuid| format!("[Desk m:{m}]"),
            |_: &str, id: Uuid| id.to_string(),
        ] {
            let q = ask("Which port?").await;
            let r = d
                .line_call(
                    b.id,
                    "reply",
                    &json!({"message_id": given(&mark_of(q), q), "text": "5433"}),
                    None,
                )
                .await
                .unwrap();
            let answer: Uuid = serde_json::from_value(r["id"].clone()).unwrap();
            assert_eq!(row(&d, answer).await.in_reply_to, Some(q));
            assert_eq!(row(&d, q).await.asked, Some(Asked::Answered));
        }
        // A mark of no question to this session is said so, plainly.
        let q = ask("Tests too?").await;
        let refused = d
            .line_call(
                a.id,
                "reply",
                &json!({"message_id": mark_of(q), "text": "yes"}),
                None,
            )
            .await
            .unwrap_err();
        assert!(refused.contains("No question to you"), "{refused}");
    })
    .await;
}

/// A move on a row is one statement that checks where the row is: what
/// moved it first stands, and is not written over by a copy read before.
#[tokio::test]
async fn a_row_that_moved_on_is_not_written_over_by_a_move_decided_from_an_older_read() {
    with_test_pool(build_pool, |pool| async move {
        DeskStore::migrate(&pool).await.unwrap();
        let store = DeskStore::from_pool(pool);
        let session = Uuid::new_v4();
        let sess = |id: Uuid| Party {
            kind: PartyKind::Session,
            id: id.to_string(),
            name: "scout".into(),
            engine: None,
            origin: None,
            turn: None,
        };
        let ask = |to: Party| {
            LineMessage::new(sess(session), to, LineKind::Ask, "Which branch?".into(), 0)
        };

        // A question dismissed after it was read stays dismissed.
        let q = ask(Party::you());
        store.put_line(&q).await.unwrap();
        store.line_dismiss(q.id).await.unwrap().unwrap();
        assert!(store
            .line_withdraw_ask(q.id, &[Asked::Open, Asked::Escalated, Asked::Lapsed])
            .await
            .unwrap()
            .is_none());
        assert!(store
            .line_escalate_ask(
                q.id,
                &line::Escalation {
                    why: String::new(),
                    options: vec![],
                    draft: None,
                }
            )
            .await
            .unwrap()
            .is_none());
        assert_eq!(
            store.line_message(q.id).await.unwrap().unwrap().asked,
            Some(Asked::Dismissed)
        );

        // An open one is withdrawn, once.
        let q = ask(Party::you());
        store.put_line(&q).await.unwrap();
        let gone = store
            .line_withdraw_ask(q.id, &[Asked::Open])
            .await
            .unwrap()
            .unwrap();
        assert_eq!(gone.asked, Some(Asked::Withdrawn));
        assert!(store
            .line_withdraw_ask(q.id, &[Asked::Open])
            .await
            .unwrap()
            .is_none());

        // A row taken is not put back to waiting, nor held, by a decision
        // made before it was taken; and goes back only to its own session.
        let mut m = LineMessage::new(
            Party::desk(),
            sess(session),
            LineKind::Tell,
            "hello".into(),
            0,
        );
        store.put_line(&m).await.unwrap();
        store
            .line_take(m.id, Delivery::Delivered)
            .await
            .unwrap()
            .unwrap();
        assert!(store
            .line_set_waiting(m.id, Delivery::Held)
            .await
            .unwrap()
            .is_none());
        assert!(store
            .line_untake(m.id, &Uuid::new_v4().to_string())
            .await
            .unwrap()
            .is_none());
        let back = store
            .line_untake(m.id, &session.to_string())
            .await
            .unwrap()
            .unwrap();
        assert_eq!((back.delivery, back.delivered_at), (Delivery::Queued, None));
        m = store
            .line_set_waiting(m.id, Delivery::Held)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(m.delivery, Delivery::Held);
    })
    .await;
}

/// Sarah is the boss of every session that isn't in a group.
fn sarah_bosses(d: &Desk) -> By {
    d.set_bosses(vec![crate::service::Boss {
        agent: "sarah".into(),
        name: "Sarah".into(),
        scope: crate::scope::Scope::Ungrouped,
        level: "act".into(),
        takes_questions: true,
    }]);
    By::manager("sarah", "Sarah", "Next step.")
}

async fn tell_desk(d: &Desk, id: Uuid, text: &str) -> Result<Value, String> {
    d.line_call(id, "tell", &json!({"to": "desk", "text": text}), None)
        .await
}

async fn stalled_items(d: &Desk, id: Uuid) -> Vec<crate::open_item::OpenItem> {
    d.0.store
        .items_not_closed(Some("sarah"))
        .await
        .unwrap()
        .into_iter()
        .filter(|i| i.dedupe_key == crate::open_item::stalled_key(id))
        .collect()
}

async fn tell_you(d: &Desk, id: Uuid, text: &str) -> Result<Value, String> {
    d.line_call(id, "tell", &json!({"to": "you", "text": text}), None)
        .await
}

/// A hub whose boss answers sessions on their lines.
struct Answering;

#[async_trait::async_trait]
impl crate::crew::Crew for Answering {
    fn overseer(&self) -> Option<crate::crew::Overseer> {
        None
    }
    fn agents(&self) -> Vec<crate::crew::CrewAgent> {
        Vec::new()
    }
    fn midnight(&self) -> chrono::DateTime<chrono::Utc> {
        chrono::Utc::now()
    }
    async fn accept(&self, _: &crate::crew::Suggestion) -> Result<(), String> {
        Ok(())
    }
    fn answers_lines(&self) -> bool {
        true
    }
}

#[tokio::test]
async fn a_sessions_reports_to_the_boss_that_runs_it_are_never_refused_nor_counted() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        sarah_bosses(&d);
        let crew: Arc<dyn crate::crew::Crew> = Arc::new(Answering);
        d.answer_lines_with(&crew);
        // Kept alive by the test: the desk holds it weakly.
        std::mem::forget(crew);
        // One its boss doesn't run: what it tells the boss is counted.
        let free = new_session(&d, dir.path()).await;
        idle(&d, free.id).await;
        for i in 0..crate::rooms::TURN_BUDGET {
            tell_desk(&d, free.id, &format!("report {i}"))
                .await
                .unwrap();
        }
        assert_eq!(
            tell_desk(&d, free.id, "one more").await,
            Err(Refusal::Budget.to_string()),
            "a boss that doesn't run it paces nothing of its"
        );
        let s = new_session(&d, dir.path()).await;
        idle(&d, s.id).await;
        d.take_on(
            s.id,
            &Party::manager("sarah", "Sarah"),
            crate::charge::How::Handed,
            &Default::default(),
            &By::you(),
        )
        .await
        .unwrap();
        for i in 0..crate::rooms::BOSS_RUN_CEILING * 4 {
            tell_desk(&d, s.id, &format!("report {i}"))
                .await
                .unwrap_or_else(|e| panic!("report {i} refused: {e}"));
        }
        assert_eq!(
            d.line_needs().len(),
            1,
            "only the one it doesn't run stopped"
        );
        assert!(stalled_items(&d, s.id).await.is_empty());
        assert_eq!(d.line_run(s.id), LineRun::default());
        // What it still sends the person is counted as before.
        for i in 0..crate::rooms::TURN_BUDGET {
            tell_you(&d, s.id, &format!("note {i}")).await.unwrap();
        }
        assert_eq!(
            tell_you(&d, s.id, "one more").await,
            Err(Refusal::Budget.to_string())
        );
        // Who it can't reach is said first, and stops nothing more.
        let needs = d.line_needs().len();
        let nobody = d
            .line_call(s.id, "tell", &json!({"to": "nobody", "text": "hi"}), None)
            .await;
        assert_eq!(
            nobody,
            Err(Refusal::NoSuchSession("nobody".into()).to_string())
        );
        assert_eq!(d.line_needs().len(), needs);
        let last = tell_desk(&d, s.id, "and its boss still hears it")
            .await
            .unwrap();
        let last: Uuid = serde_json::from_value(last["id"].clone()).unwrap();
        assert_eq!(row(&d, last).await.to, Party::manager("sarah", "Sarah"));
    })
    .await;
}

#[tokio::test]
async fn reports_to_a_boss_that_only_watches_the_session_it_holds_are_counted() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        d.set_bosses(vec![crate::service::Boss {
            agent: "sarah".into(),
            name: "Sarah".into(),
            scope: crate::scope::Scope::Ungrouped,
            level: "watch".into(),
            takes_questions: true,
        }]);
        let crew: Arc<dyn crate::crew::Crew> = Arc::new(Answering);
        d.answer_lines_with(&crew);
        std::mem::forget(crew);
        let s = new_session(&d, dir.path()).await;
        idle(&d, s.id).await;
        d.take_on(
            s.id,
            &Party::manager("sarah", "Sarah"),
            crate::charge::How::Handed,
            &Default::default(),
            &By::you(),
        )
        .await
        .unwrap();
        assert!(!d.its_acting_boss(s.id, &Party::manager("sarah", "Sarah")));
        for i in 0..crate::rooms::TURN_BUDGET {
            tell_desk(&d, s.id, &format!("report {i}")).await.unwrap();
        }
        assert_eq!(
            tell_desk(&d, s.id, "one more").await,
            Err(Refusal::Budget.to_string()),
            "a boss that only watches it has no turns that pace it"
        );
    })
    .await;
}

#[tokio::test]
async fn questions_to_the_boss_that_runs_it_are_counted_as_reports_are_not() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        sarah_bosses(&d);
        let crew: Arc<dyn crate::crew::Crew> = Arc::new(Answering);
        d.answer_lines_with(&crew);
        std::mem::forget(crew);
        let s = new_session(&d, dir.path()).await;
        idle(&d, s.id).await;
        d.take_on(
            s.id,
            &Party::manager("sarah", "Sarah"),
            crate::charge::How::Handed,
            &Default::default(),
            &By::you(),
        )
        .await
        .unwrap();
        let ask = |text: String| {
            let d = d.clone();
            async move {
                d.line_call(
                    s.id,
                    "ask",
                    &json!({"to": "desk", "text": text}),
                    Some(Duration::from_millis(10)),
                )
                .await
            }
        };
        let mut asked = 0;
        let refused = loop {
            match ask(format!("Should I proceed with step {asked}?")).await {
                Ok(_) => asked += 1,
                Err(e) => break e,
            }
            assert!(
                asked <= crate::rooms::BOSS_RUN_CEILING,
                "questions to its boss run on unbounded"
            );
        };
        assert!(
            [Refusal::Budget.to_string(), Refusal::Ceiling.to_string()].contains(&refused),
            "{refused}"
        );
        // Its reports still go.
        tell_desk(&d, s.id, "Step 12 done.").await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn reports_and_the_answers_of_the_boss_that_runs_it_never_climb_the_hop() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let by = sarah_bosses(&d);
        let crew: Arc<dyn crate::crew::Crew> = Arc::new(Answering);
        d.answer_lines_with(&crew);
        std::mem::forget(crew);
        let s = new_session(&d, dir.path()).await;
        idle(&d, s.id).await;
        d.take_on(
            s.id,
            &Party::manager("sarah", "Sarah"),
            crate::charge::How::Handed,
            &Default::default(),
            &By::you(),
        )
        .await
        .unwrap();
        // Report, its boss's answer a hop on, taken in: round after round,
        // well past the hops a chain may run.
        for round in 0..crate::rooms::MAX_HOPS * 3 {
            let sent = tell_desk(&d, s.id, &format!("step {round} done"))
                .await
                .unwrap_or_else(|e| panic!("report {round} refused: {e}"));
            let report = row(&d, serde_json::from_value(sent["id"].clone()).unwrap()).await;
            assert_eq!(report.hop, 1, "round {round}");
            let mut answer = by.clone();
            answer.hop = report.hop + 1;
            let told = d
                .line_send(Sender::Overseer(answer), tell(s.id, "Go on."))
                .await
                .unwrap();
            let next = d.line_next(s.id, Duration::from_secs(2)).await.unwrap();
            assert_eq!(next["id"], json!(told.id));
            went_in(&d, s.id, &next).await;
        }
        // Its boss passing on words from further along the chain (another
        // session's, in that one's turn) lengthens it.
        let mut relayed = by.clone();
        relayed.hop = crate::rooms::MAX_HOPS;
        let passed = d
            .line_send(
                Sender::Overseer(relayed),
                tell(s.id, "acme-api says it is rebased."),
            )
            .await
            .unwrap();
        let next = d.line_next(s.id, Duration::from_secs(2)).await.unwrap();
        assert_eq!(next["id"], json!(passed.id));
        went_in(&d, s.id, &next).await;
        assert_eq!(d.line_run(s.id).cause, crate::rooms::MAX_HOPS);
        d.person_spoke(s.id);
        // A peer's words still lengthen its chain.
        let peer = new_session(&d, dir.path()).await;
        idle(&d, peer.id).await;
        let from_peer = d
            .line_send(Sender::Session(peer.id), tell(s.id, "Rebased."))
            .await
            .unwrap();
        let next = d.line_next(s.id, Duration::from_secs(2)).await.unwrap();
        went_in(&d, s.id, &next).await;
        assert_eq!(d.line_run(s.id).cause, from_peer.hop);
    })
    .await;
}

#[tokio::test]
async fn a_session_its_boss_answers_goes_on_past_the_budget_up_to_the_ceiling() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let by = sarah_bosses(&d);
        let s = new_session(&d, dir.path()).await;
        idle(&d, s.id).await;
        let ceiling = crate::rooms::BOSS_RUN_CEILING as usize;
        // Its boss answers every few of its notes to the person: well past
        // the budget, never refused below the ceiling.
        for i in 0..ceiling {
            tell_you(&d, s.id, &format!("note {i}"))
                .await
                .unwrap_or_else(|e| panic!("note {i} refused: {e}"));
            if i % 5 == 4 {
                d.line_send(Sender::Overseer(by.clone()), tell(s.id, "go on"))
                    .await
                    .unwrap();
            }
        }
        assert!(d.line_needs().is_empty(), "never stopped");
        d.line_send(Sender::Overseer(by.clone()), tell(s.id, "go on"))
            .await
            .unwrap();
        assert_eq!(
            tell_you(&d, s.id, "one more").await,
            Err(Refusal::Ceiling.to_string()),
            "its boss answering doesn't lift the ceiling"
        );
        // Nor does another answer from its boss.
        d.line_send(Sender::Overseer(by), tell(s.id, "go on"))
            .await
            .unwrap();
        assert_eq!(
            tell_you(&d, s.id, "and another").await,
            Err(Refusal::Ceiling.to_string())
        );
        assert_eq!(d.line_needs().len(), 1);
        // The person speaking does.
        d.line_post(s.id, "carry on".into(), When::Queue)
            .await
            .unwrap();
        tell_you(&d, s.id, "carrying on").await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn another_boss_never_starts_a_sessions_budget_and_sessions_keep_theirs() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let by = sarah_bosses(&d);
        let a = new_session(&d, dir.path()).await;
        let b = new_session(&d, dir.path()).await;
        idle(&d, a.id).await;
        idle(&d, b.id).await;
        // To another session: its boss answering doesn't start it again.
        for i in 0..crate::rooms::TURN_BUDGET {
            d.line_send(Sender::Session(a.id), tell(b.id, &format!("note {i}")))
                .await
                .unwrap();
            d.line_send(Sender::Overseer(by.clone()), tell(a.id, "go on"))
                .await
                .unwrap();
        }
        assert!(matches!(
            d.line_send(Sender::Session(a.id), tell(b.id, "one more"))
                .await,
            Err(LineError::Refused(Refusal::Peers))
        ));
        // It can still tell Desk how it stands.
        tell_desk(&d, a.id, "blocked on b").await.unwrap();
        let needs = d.line_needs();
        assert_eq!(needs.len(), 1);
        assert!(needs[0].ask.contains("messages to other sessions"));
        // Its boss answering doesn't lift this one; the person does.
        d.line_send(Sender::Overseer(by), tell(a.id, "go on"))
            .await
            .unwrap();
        assert_eq!(d.line_needs().len(), 1);
        d.line_post(a.id, "carry on".into(), When::Queue)
            .await
            .unwrap();
        assert!(d.line_needs().is_empty());
    })
    .await;
}

#[tokio::test]
async fn a_stopped_session_is_one_need_of_the_persons_until_they_speak_to_it() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let by = sarah_bosses(&d);
        let s = new_session(&d, dir.path()).await;
        idle(&d, s.id).await;
        let mut events = d.0.events.subscribe();
        for i in 0..crate::rooms::TURN_BUDGET {
            tell_you(&d, s.id, &format!("report {i}")).await.unwrap();
        }
        // Refused again and again: one need, said once.
        for _ in 0..3 {
            assert_eq!(
                tell_you(&d, s.id, "one more").await,
                Err(Refusal::Budget.to_string())
            );
        }
        let needs = d.line_needs();
        assert_eq!(needs.len(), 1);
        let name = d.view(s.id).unwrap().label().to_string();
        assert_eq!(
            needs[0].ask,
            format!(
                "{name} is waiting for you: it has sent {} messages without hearing from you. Reply to let it carry on.",
                crate::rooms::TURN_BUDGET
            )
        );
        assert_eq!(needs[0].id, format!("stalled:{}", s.id));
        assert_eq!(needs[0].who.id, s.id.to_string());
        assert_eq!(needs[0].answer, crate::floor::Answer::Reply);
        let mut said = 0;
        while let Ok(e) = events.try_recv() {
            if let DeskEvent::Activity { event } = e {
                if event.kind == Kind::NeedsYou {
                    said += 1;
                }
            }
        }
        assert_eq!(said, 1, "said once a stall");
        assert_eq!(stalled_items(&d, s.id).await.len(), 1, "in its boss's updates");
        // The refusal says what happens next.
        assert!(Refusal::Budget.to_string().contains("Desk has told the person"));
        // The person speaks to it: the need goes, and so does the item.
        d.line_post(s.id, "carry on".into(), When::Queue)
            .await
            .unwrap();
        assert!(d.line_needs().is_empty());
        until_async(|| {
            let d = d.clone();
            async move { stalled_items(&d, s.id).await.is_empty() }
        })
        .await;
        // Stopped again, its own boss answering lifts this one.
        for i in 0..crate::rooms::TURN_BUDGET {
            tell_you(&d, s.id, &format!("report {i}")).await.unwrap();
        }
        assert!(tell_you(&d, s.id, "one more").await.is_err());
        assert_eq!(d.line_needs().len(), 1);
        d.line_send(Sender::Overseer(by), tell(s.id, "go on"))
            .await
            .unwrap();
        assert!(d.line_needs().is_empty(), "its run started again");
        until_async(|| {
            let d = d.clone();
            async move { stalled_items(&d, s.id).await.is_empty() }
        })
        .await;
        let mut resumed = 0;
        while let Ok(e) = events.try_recv() {
            if let DeskEvent::Activity { event } = e {
                if event.kind == Kind::Resumed {
                    resumed += 1;
                }
            }
        }
        assert_eq!(resumed, 2, "each lift is said, so Needs you reads it gone");
        tell_you(&d, s.id, "going on").await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn its_bosss_answer_starts_the_askers_budget_again() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let by = sarah_bosses(&d);
        let s = new_session(&d, dir.path()).await;
        idle(&d, s.id).await;
        let r = d
            .line_call(
                s.id,
                "ask",
                &json!({"to": "you", "text": "Port?", "wait_seconds": 0}),
                None,
            )
            .await
            .unwrap();
        let ask: Uuid = serde_json::from_value(r["id"].clone()).unwrap();
        let mut q = row(&d, ask).await;
        q.to = Party::manager("sarah", "Sarah");
        d.0.store.put_line(&q).await.unwrap();
        d.0.state.lock().lines.runs.entry(s.id).or_default().sent =
            crate::rooms::TURN_BUDGET as usize;
        d.line_answer(ask, Sender::Overseer(by), "5433".into())
            .await
            .unwrap();
        assert_eq!(d.line_run(s.id).sent, 0);
        assert_eq!(
            d.line_run(s.id).since_person,
            1,
            "still counts to the ceiling"
        );
    })
    .await;
}

#[tokio::test]
async fn a_chain_handed_on_too_far_is_a_need_and_a_restart_closes_its_item() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        sarah_bosses(&d);
        let s = new_session(&d, dir.path()).await;
        idle(&d, s.id).await;
        d.0.state.lock().lines.runs.entry(s.id).or_default().cause = crate::rooms::MAX_HOPS;
        assert_eq!(
            tell_desk(&d, s.id, "again").await,
            Err(Refusal::Hops.to_string())
        );
        let needs = d.line_needs();
        assert_eq!(needs.len(), 1);
        assert!(needs[0].ask.contains("handed on"));
        assert_eq!(stalled_items(&d, s.id).await.len(), 1);
        // After a restart its run starts again: the item no longer holds.
        d.line_load().await;
        assert!(stalled_items(&d, s.id).await.is_empty());
    })
    .await;
}

#[tokio::test]
async fn a_bosss_urgent_order_is_said_into_a_codex_turn_marked_and_a_refusal_puts_it_back() {
    use crate::codex::tests::{next_sent, say};
    use crate::line::{Rushed, Urgency};
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, id, mut ws) = codex_working(pool, dir.path(), true).await;
        let by = By::manager("sarah", "Sarah", "It must hear this now.");
        let (m, rushed) = d
            .line_send_with(
                Sender::Overseer(by.clone()),
                tell(id, "Stand down: don't dispatch release 4."),
                Some(Urgency::Order),
            )
            .await
            .unwrap();
        assert_eq!(rushed, Some(Rushed::SaidIn));
        let steer = next_sent(&mut ws, |v| v["method"] == "turn/steer").await;
        assert_eq!(steer["params"]["expectedTurnId"], "u1");
        let text = steer["params"]["input"][0]["text"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(
            text.starts_with(&line::marker(m.id)),
            "marked, to be answered: {text}"
        );
        assert!(text.contains("don't dispatch release 4"), "{text}");
        assert_eq!(row(&d, m.id).await.delivery, Delivery::Delivered);
        // Codex says it back as the turn's input: Desk's words, not the
        // person's.
        say(
            &mut ws,
            json!({"method": "item/started", "params": {"threadId": "t1",
            "item": {"type": "userMessage", "content": [{"type": "text", "text": text}]}}}),
        )
        .await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(d.person_spoke_at(id), None);
        // Refused (the turn had ended): back in the queue, for the idle.
        say(
            &mut ws,
            json!({"id": 5, "error": {"code": -32600, "message": "no active turn"}}),
        )
        .await;
        until_async(|| {
            let d = d.clone();
            async move { row(&d, m.id).await.delivery == Delivery::Queued }
        })
        .await;
        // The person's own Send now still steers as before.
        let now = d
            .line_post(id, "skip the slow tests".into(), When::Now)
            .await
            .unwrap();
        let steer = next_sent(&mut ws, |v| v["method"] == "turn/steer").await;
        assert_eq!(steer["params"]["input"][0]["text"], "skip the slow tests");
        assert_eq!(row(&d, now.id).await.delivery, Delivery::Delivered);
        // And a boss is never typed in: Send now isn't its.
        assert!(matches!(
            d.line_send(
                Sender::Overseer(by),
                Send::Tell {
                    to: Target::Session(id),
                    text: "now".into(),
                    when: When::Now
                },
            )
            .await,
            Err(LineError::Refused(Refusal::NotYours))
        ));
    })
    .await;
}

/// A Claude Code session in a turn (a prompt in, a tool running), Desk's
/// plugin heard from in it.
async fn in_a_turn(d: &Desk, dir: &Path) -> Uuid {
    let s = new_session(d, dir).await;
    idle(d, s.id).await;
    hook(
        d,
        s.id,
        json!({"hook_event_name": "UserPromptSubmit", "prompt": "migrate the ledger"}),
    )
    .await;
    hook(
        d,
        s.id,
        json!({"hook_event_name": "PreToolUse", "tool_name": "Bash", "tool_input": {"command": "cargo test"}}),
    )
    .await;
    assert_eq!(d.view(s.id).unwrap().state, SessionState::Working);
    s.id
}

/// Every hand-off past its wait taken as lost, as the pump's tick does
/// once two minutes have gone by.
async fn hand_offs_gone_stale(d: &Desk) {
    d.line_requeue_stale(chrono::Utc::now() + HANDED_FOR + chrono::Duration::seconds(1))
        .await;
}

#[tokio::test]
async fn a_message_sent_mid_turn_is_kept_by_desk_and_handed_to_the_plugin_once_at_the_idle() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let s = in_a_turn(&d, dir.path()).await;
        let by = By::manager("sarah", "Sarah", "It should check the totals.");
        let m = d
            .line_send(Sender::Overseer(by), tell(s, "Check the ledger totals."))
            .await
            .unwrap();
        // Mid-turn the plugin isn't handed it: Desk keeps it, saying why.
        assert!(d.line_next(s, Duration::from_millis(200)).await.is_none());
        assert_eq!(row(&d, m.id).await.delivery, Delivery::Queued);
        let thread = d.line_thread(s, None, None).await.unwrap();
        let shown = thread.iter().find(|r| r.id == m.id).unwrap();
        assert_eq!(shown.waiting, Some(Wait::Working));
        // However long the turn runs, nothing is handed twice.
        hand_offs_gone_stale(&d).await;
        assert!(d.line_next(s, Duration::from_millis(200)).await.is_none());
        // The turn's end wakes the plugin's wait, and it is handed once.
        let waiting = tokio::spawn({
            let d = d.clone();
            async move { d.line_next(s, Duration::from_secs(5)).await }
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        hook(
            &d,
            s,
            json!({"hook_event_name": "Stop", "last_assistant_message": "Done."}),
        )
        .await;
        let next = waiting.await.unwrap().expect("handed at the idle");
        assert_eq!(next["id"], json!(m.id));
        assert!(d.line_next(s, Duration::from_millis(200)).await.is_none());
    })
    .await;
}

#[tokio::test]
async fn a_hand_off_claude_code_queues_behind_a_turn_is_never_handed_again_in_it() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let s = new_session(&d, dir.path()).await;
        idle(&d, s.id).await;
        let m = d
            .line_post(s.id, "then open the PR".into(), When::Queue)
            .await
            .unwrap();
        // Handed at the idle; the person starts a turn before it goes in,
        // so Claude Code queues it behind theirs.
        let next = d.line_next(s.id, Duration::from_secs(1)).await.unwrap();
        assert_eq!(next["id"], json!(m.id));
        hook(
            &d,
            s.id,
            json!({"hook_event_name": "UserPromptSubmit", "prompt": "fix the build first"}),
        )
        .await;
        assert_eq!(d.view(s.id).unwrap().state, SessionState::Working);
        // Past the hand-off's wait, the plugin is still there: Claude
        // Code still holds it, and it isn't handed again.
        d.line_next(s.id, Duration::from_millis(50)).await;
        hand_offs_gone_stale(&d).await;
        assert_eq!(row(&d, m.id).await.delivery, Delivery::Handed);
        assert!(d
            .line_next(s.id, Duration::from_millis(200))
            .await
            .is_none());
        // Claude Code submits it as that turn ends: its wait runs from the
        // end, and once the plugin says so it is in (the person's own
        // words carry no marker), handed once.
        hook(
            &d,
            s.id,
            json!({"hook_event_name": "Stop", "last_assistant_message": "Fixed."}),
        )
        .await;
        looked_after(&d, MARK_WITHIN - chrono::Duration::seconds(5)).await;
        assert_eq!(row(&d, m.id).await.delivery, Delivery::Handed);
        assert!(d
            .line_next(s.id, Duration::from_millis(200))
            .await
            .is_none());
        d.line_ack(s.id, m.id, true).await.unwrap();
        assert_eq!(row(&d, m.id).await.delivery, Delivery::Delivered);
        hand_offs_gone_stale(&d).await;
        assert_eq!(row(&d, m.id).await.delivery, Delivery::Delivered);
    })
    .await;
}

#[tokio::test]
async fn the_persons_send_now_puts_a_bosss_waiting_message_into_the_running_turn() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let s = in_a_turn(&d, dir.path()).await;
        let by = By::manager("sarah", "Sarah", "It should check the totals.");
        let m = d
            .line_send(Sender::Overseer(by), tell(s, "Check the ledger totals."))
            .await
            .unwrap();
        let shown = |thread: Vec<LineMessage>| thread.into_iter().find(|r| r.id == m.id).unwrap();
        let waiting = shown(d.line_thread(s, None, None).await.unwrap());
        assert_eq!(waiting.waiting, Some(Wait::Working));
        assert_eq!(
            waiting.actions,
            vec![LineAction::SendNow, LineAction::Withdraw],
            "a boss's words are never the person's to change"
        );
        let sent = d.line_send_now(m.id).await.unwrap();
        assert_eq!(sent.waiting, Some(Wait::NextCall));
        let steered = shown(d.line_thread(s, None, None).await.unwrap());
        assert_eq!(steered.waiting, Some(Wait::NextCall));
        assert_eq!(steered.actions, vec![LineAction::Withdraw]);
        assert!(matches!(
            d.line_send_now(m.id).await,
            Err(LineError::Desk(DeskError::Conflict(_)))
        ));
        // Its next tool call's result carries it, once.
        let said = hook(
            &d,
            s,
            json!({"hook_event_name": "PostToolUse", "tool_name": "Bash", "tool_input": {"command": "cargo test"}}),
        )
        .await;
        let text = said
            .pointer("/hookSpecificOutput/additionalContext")
            .and_then(Value::as_str)
            .expect("beside the call's result");
        assert!(text.contains("Check the ledger totals."), "{text}");
        assert!(text.contains(&line::marker(m.id)), "{text}");
        assert_eq!(row(&d, m.id).await.delivery, Delivery::Delivered);
        // Not one of the boss's urgent orders.
        assert_eq!(
            d.0.store
                .line_urgent_since(&s.to_string(), chrono::Utc::now() - chrono::Duration::hours(1))
                .await
                .unwrap(),
            0
        );
        // Gone in: nothing to send now.
        assert!(shown(d.line_thread(s, None, None).await.unwrap())
            .actions
            .is_empty());
        assert!(matches!(
            d.line_send_now(m.id).await,
            Err(LineError::Desk(DeskError::Conflict(_)))
        ));
    })
    .await;
}

#[tokio::test]
async fn the_person_takes_back_a_waiting_message_and_a_bosss_hears_it_never_went_in() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let s = in_a_turn(&d, dir.path()).await;
        // Theirs first: a boss's sent after the person's own words isn't
        // overtaken by them.
        let mine = d
            .line_post(s, "and the refunds".into(), When::Queue)
            .await
            .unwrap();
        let by = By::manager("sarah", "Sarah", "It should check the totals.");
        let boss = d
            .line_send(Sender::Overseer(by), tell(s, "Check the ledger totals."))
            .await
            .unwrap();
        let thread = d.line_thread(s, None, None).await.unwrap();
        let actions = |id: Uuid| thread.iter().find(|r| r.id == id).unwrap().actions.clone();
        assert_eq!(
            actions(mine.id),
            vec![LineAction::SendNow, LineAction::Edit, LineAction::Withdraw]
        );
        d.line_take_back(boss.id).await.unwrap();
        assert_eq!(row(&d, boss.id).await.delivery, Delivery::Withdrawn);
        let heard = d.picture_recent("sarah", s, 10);
        assert!(
            heard
                .iter()
                .any(|h| h.what == crate::picture::What::TakenBack
                    && h.text == "Check the ledger totals."),
            "{heard:?}"
        );
        assert!(matches!(
            d.line_take_back(boss.id).await,
            Err(DeskError::Conflict(_))
        ));
        // The person's own is gone, as ever.
        d.line_take_back(mine.id).await.unwrap();
        assert!(d.0.store.line_message(mine.id).await.unwrap().is_none());
        // Neither goes in at the idle.
        hook(
            &d,
            s,
            json!({"hook_event_name": "Stop", "last_assistant_message": "Done."}),
        )
        .await;
        assert!(d.line_next(s, Duration::from_millis(300)).await.is_none());
    })
    .await;
}

#[tokio::test]
async fn a_turn_esc_ended_as_it_wrote_lets_what_desk_kept_go_once_it_is_at_its_prompt() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let s = in_a_turn(&d, dir.path()).await;
        hook(
            &d,
            s,
            json!({"hook_event_name": "PostToolUse", "tool_name": "Bash", "tool_input": {"command": "cargo test"}}),
        )
        .await;
        let by = By::manager("sarah", "Sarah", "It should check the totals.");
        let m = d
            .line_send(Sender::Overseer(by), tell(s, "Check the ledger totals."))
            .await
            .unwrap();
        // Esc as it writes fires no hook: Desk still reads it as working.
        assert!(d.line_next(s, Duration::from_millis(200)).await.is_none());
        let waiting = tokio::spawn({
            let d = d.clone();
            async move { d.line_next(s, Duration::from_secs(5)).await }
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        // Claude Code says it sits at its prompt: the plugin is woken.
        hook(
            &d,
            s,
            json!({"hook_event_name": "Notification", "notification_type": "idle_prompt", "message": "waiting"}),
        )
        .await;
        let next = waiting.await.unwrap().expect("handed at its prompt");
        assert_eq!(next["id"], json!(m.id));
    })
    .await;
}

/// The prompt Desk's plugin submits for a message it was handed, as
/// Claude Code's prompt hook hears it.
async fn submitted(d: &Desk, s: Uuid, next: &Value) {
    let text = next["text"].as_str().unwrap();
    hook(
        d,
        s,
        json!({"hook_event_name": "UserPromptSubmit", "prompt": format!("The desk plugin sent a message: {text}")}),
    )
    .await;
}

/// A turn of its own (a background task's notice) begins and ends.
async fn noticed_turn(d: &Desk, s: Uuid) {
    hook(
        d,
        s,
        json!({"hook_event_name": "UserPromptSubmit", "prompt": "<task-notification>\n<task-id>a1</task-id>\n</task-notification>"}),
    )
    .await;
    hook(
        d,
        s,
        json!({"hook_event_name": "Stop", "last_assistant_message": "The production pin PR is open."}),
    )
    .await;
}

/// `s` starts with a Claude Code transcript, empty so far, and Desk's
/// plugin in it is heard from: the transcript's path.
async fn idle_transcribed(d: &Desk, s: Uuid, dir: &Path) -> PathBuf {
    let transcript = dir.join(format!("{s}.jsonl"));
    std::fs::write(&transcript, "").unwrap();
    hook(
        d,
        s,
        json!({"hook_event_name": "SessionStart", "session_id": s.to_string(), "transcript_path": transcript}),
    )
    .await;
    d.plugin_heard_from(s);
    transcript
}

fn sarah() -> By {
    By::manager("sarah", "Sarah", "It should open the PR.")
}

async fn waiting(d: &Desk, s: Uuid, id: Uuid) -> Option<Wait> {
    d.line_thread(s, None, None)
        .await
        .unwrap()
        .into_iter()
        .find(|r| r.id == id)
        .unwrap()
        .waiting
}

/// The hand-off went in (its prompt hook carried its marker), the
/// turn it began was interrupted at once, and the plugin said it dropped
/// it. The session has it: it is never handed again, and what is sent
/// after goes in.
#[tokio::test]
async fn a_hand_off_interrupted_as_it_went_in_is_in_once_and_what_follows_goes_in() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let s = new_session(&d, dir.path()).await;
        idle(&d, s.id).await;
        let s = s.id;
        let m = d
            .line_send(
                Sender::Overseer(sarah()),
                tell(s, "Open the prod pin PR now."),
            )
            .await
            .unwrap();
        let next = d.line_next(s, Duration::from_secs(1)).await.unwrap();
        assert_eq!(next["id"], json!(m.id));
        submitted(&d, s, &next).await;
        assert_eq!(
            row(&d, m.id).await.delivery,
            Delivery::Delivered,
            "in as its prompt"
        );
        d.line_ack(s, m.id, false).await.unwrap();
        assert_eq!(
            row(&d, m.id).await.delivery,
            Delivery::Delivered,
            "a drop after it went in sends nothing again"
        );
        noticed_turn(&d, s).await;
        let n = d
            .line_send(Sender::Overseer(sarah()), tell(s, "Where is the PR?"))
            .await
            .unwrap();
        let next = d.line_next(s, Duration::from_secs(1)).await.unwrap();
        assert_eq!(
            next["id"],
            json!(n.id),
            "the next one, never the first again"
        );
        submitted(&d, s, &next).await;
        d.line_ack(s, n.id, true).await.unwrap();
        assert!(d.line_next(s, Duration::from_millis(200)).await.is_none());
    })
    .await;
}

/// The plugin's drop can reach the hub before the prompt hook that shows
/// the message went in: put back first, it is in all the same, and never
/// handed again.
#[tokio::test]
async fn a_drop_said_before_its_prompt_was_heard_still_leaves_it_in_once() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let s = new_session(&d, dir.path()).await;
        idle(&d, s.id).await;
        let s = s.id;
        let m = d
            .line_send(
                Sender::Overseer(sarah()),
                tell(s, "Open the prod pin PR now."),
            )
            .await
            .unwrap();
        let next = d.line_next(s, Duration::from_secs(1)).await.unwrap();
        d.line_ack(s, m.id, false).await.unwrap();
        assert_eq!(row(&d, m.id).await.delivery, Delivery::Queued);
        submitted(&d, s, &next).await;
        assert_eq!(row(&d, m.id).await.delivery, Delivery::Delivered);
        noticed_turn(&d, s).await;
        assert!(d.line_next(s, Duration::from_millis(200)).await.is_none());
    })
    .await;
}

/// A hand-off the plugin never says went in holds what follows, which
/// says why. Lost (a turn began and ended since without it), it goes again
/// at once, even while another turn runs, and the rest after it.
#[tokio::test]
async fn what_waits_behind_a_lost_hand_off_says_so_and_it_goes_again_even_in_a_turn() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let s = new_session(&d, dir.path()).await.id;
        idle_transcribed(&d, s, dir.path()).await;
        let m = d
            .line_send(Sender::Overseer(sarah()), tell(s, "Open the prod pin PR now."))
            .await
            .unwrap();
        let next = d.line_next(s, Duration::from_secs(1)).await.unwrap();
        assert_eq!(next["id"], json!(m.id));
        let n = d
            .line_send(Sender::Overseer(sarah()), tell(s, "Where is the PR?"))
            .await
            .unwrap();
        assert!(d.line_next(s, Duration::from_millis(200)).await.is_none());
        assert_eq!(waiting(&d, s, n.id).await, Some(Wait::Behind));
        assert_eq!(d.line_waits(&row(&d, n.id).await).await, Some(Wait::Behind));
        // A turn of its own runs and ends without it, then another begins.
        noticed_turn(&d, s).await;
        hook(
            &d,
            s,
            json!({"hook_event_name": "UserPromptSubmit", "prompt": "<task-notification>\n<task-id>a2</task-id>\n</task-notification>"}),
        )
        .await;
        assert_eq!(d.view(s).unwrap().state, SessionState::Working);
        hand_offs_gone_stale(&d).await;
        assert_eq!(row(&d, m.id).await.delivery, Delivery::Queued, "lost: again");
        assert_eq!(waiting(&d, s, m.id).await, Some(Wait::Working));
        hook(
            &d,
            s,
            json!({"hook_event_name": "Stop", "last_assistant_message": "Checked."}),
        )
        .await;
        let again = d.line_next(s, Duration::from_secs(1)).await.unwrap();
        assert_eq!(again["id"], json!(m.id), "in the order they were sent");
        submitted(&d, s, &again).await;
        d.line_ack(s, m.id, true).await.unwrap();
        hook(
            &d,
            s,
            json!({"hook_event_name": "Stop", "last_assistant_message": "Opened it."}),
        )
        .await;
        let then = d.line_next(s, Duration::from_secs(1)).await.unwrap();
        assert_eq!(then["id"], json!(n.id));
    })
    .await;
}

/// The pump's look `after` from now: what is past its wait by then is
/// taken as lost.
async fn looked_after(d: &Desk, after: chrono::Duration) {
    d.line_requeue_stale(chrono::Utc::now() + after).await;
}

/// Desk's plugin said it submitted a hand-off whose marker never came
/// back: it goes again once, then is given up on and its sender told,
/// and what waits behind it goes on. Its marker coming back late still
/// puts it in.
#[tokio::test]
async fn a_submit_whose_marker_never_comes_back_goes_again_once_then_is_not_received() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let s = new_session(&d, dir.path()).await.id;
        idle_transcribed(&d, s, dir.path()).await;
        let m = d
            .line_send(Sender::Overseer(sarah()), tell(s, "Open the PR."))
            .await
            .unwrap();
        let n = d
            .line_send(Sender::Overseer(sarah()), tell(s, "Then tag it."))
            .await
            .unwrap();
        let first = d.line_next(s, Duration::from_secs(1)).await.unwrap();
        assert_eq!(first["id"], json!(m.id));
        d.line_ack(s, m.id, true).await.unwrap();
        assert_eq!(
            row(&d, m.id).await.delivery,
            Delivery::Handed,
            "submitted, not shown in"
        );
        assert_eq!(waiting(&d, s, n.id).await, Some(Wait::Behind));
        looked_after(&d, MARK_WITHIN - chrono::Duration::seconds(5)).await;
        assert_eq!(
            row(&d, m.id).await.delivery,
            Delivery::Handed,
            "within its wait"
        );
        looked_after(&d, MARK_WITHIN + chrono::Duration::seconds(1)).await;
        assert_eq!(
            row(&d, m.id).await.delivery,
            Delivery::Queued,
            "lost: once more"
        );
        let again = d.line_next(s, Duration::from_secs(1)).await.unwrap();
        assert_eq!(again["id"], json!(m.id));
        d.line_ack(s, m.id, true).await.unwrap();
        let mut events = d.0.events.subscribe();
        looked_after(&d, MARK_WITHIN + chrono::Duration::seconds(1)).await;
        assert_eq!(
            row(&d, m.id).await.delivery,
            Delivery::Unreceived,
            "lost twice: given up"
        );
        let told = std::iter::from_fn(|| events.try_recv().ok()).any(|e| {
            matches!(e, DeskEvent::Line { message, .. }
                if message.id == m.id && message.delivery == Delivery::Unreceived)
        });
        assert!(told, "its sender hears of it");
        looked_after(&d, MARK_WITHIN + chrono::Duration::seconds(1)).await;
        assert_eq!(
            row(&d, m.id).await.delivery,
            Delivery::Unreceived,
            "never put in again"
        );
        let then = d.line_next(s, Duration::from_secs(1)).await.unwrap();
        assert_eq!(then["id"], json!(n.id), "what waited behind it goes on");
        let mut events = d.0.events.subscribe();
        submitted(&d, s, &again).await;
        assert_eq!(
            row(&d, m.id).await.delivery,
            Delivery::Delivered,
            "its marker is proof"
        );
        let late = std::iter::from_fn(|| events.try_recv().ok()).any(|e| {
            matches!(e, DeskEvent::Line { message, .. }
                if message.id == m.id && message.delivery == Delivery::Delivered && message.late)
        });
        assert!(late, "said to have arrived after all");
    })
    .await;
}

/// The marker of a submitted hand-off comes back after the plugin said
/// it submitted it: it is in once, never lost nor handed again.
#[tokio::test]
async fn a_submit_whose_marker_comes_back_late_is_in_once() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let s = new_session(&d, dir.path()).await.id;
        idle(&d, s).await;
        let m = d
            .line_send(Sender::Overseer(sarah()), tell(s, "Open the PR."))
            .await
            .unwrap();
        let next = d.line_next(s, Duration::from_secs(1)).await.unwrap();
        d.line_ack(s, m.id, true).await.unwrap();
        looked_after(&d, MARK_WITHIN - chrono::Duration::seconds(5)).await;
        assert_eq!(row(&d, m.id).await.delivery, Delivery::Handed);
        submitted(&d, s, &next).await;
        assert_eq!(row(&d, m.id).await.delivery, Delivery::Delivered);
        looked_after(&d, HANDED_FOR + chrono::Duration::seconds(1)).await;
        assert_eq!(row(&d, m.id).await.delivery, Delivery::Delivered);
        hook(
            &d,
            s,
            json!({"hook_event_name": "Stop", "last_assistant_message": "Opened it."}),
        )
        .await;
        assert!(d.line_next(s, Duration::from_millis(200)).await.is_none());
        assert!(d.0.state.lock().lines.handoffs.is_empty());
    })
    .await;
}

/// Typed into a session whose plugin isn't heard from, a boss's message is
/// in once its marker comes back in the prompt it starts; the person's own
/// words, which carry none, are in as they are typed.
#[tokio::test]
async fn a_message_typed_in_is_in_once_its_marker_comes_back() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let s = new_session(&d, dir.path()).await.id;
        hook(
            &d,
            s,
            json!({"hook_event_name": "SessionStart", "session_id": s.to_string()}),
        )
        .await;
        let m = d
            .line_send(Sender::Overseer(sarah()), tell(s, "Open the PR."))
            .await
            .unwrap();
        d.line_pump(s).await;
        assert_eq!(row(&d, m.id).await.delivery, Delivery::Handed, "typed in, not shown in");
        hook(
            &d,
            s,
            json!({"hook_event_name": "UserPromptSubmit", "prompt": format!("{} Sarah tells you: Open the PR.", crate::line::marker(m.id))}),
        )
        .await;
        assert_eq!(row(&d, m.id).await.delivery, Delivery::Delivered);
        hook(
            &d,
            s,
            json!({"hook_event_name": "Stop", "last_assistant_message": "Opened it."}),
        )
        .await;
        let mine = d
            .line_post(s, "then tag it".into(), When::Queue)
            .await
            .unwrap();
        d.line_pump(s).await;
        assert_eq!(row(&d, mine.id).await.delivery, Delivery::Delivered);
    })
    .await;
}

/// Submitted behind a long turn of the person's, a hand-off is held for
/// as long as that turn runs, and its wait runs from the turn's end: it
/// is never handed twice.
#[tokio::test]
async fn a_hand_off_behind_a_long_turn_waits_from_its_end_and_never_goes_twice() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let s = new_session(&d, dir.path()).await.id;
        idle_transcribed(&d, s, dir.path()).await;
        let m = d
            .line_send(Sender::Overseer(sarah()), tell(s, "Open the PR."))
            .await
            .unwrap();
        let next = d.line_next(s, Duration::from_secs(1)).await.unwrap();
        hook(
            &d,
            s,
            json!({"hook_event_name": "UserPromptSubmit", "prompt": "fix the build first"}),
        )
        .await;
        d.line_ack(s, m.id, true).await.unwrap();
        looked_after(&d, chrono::Duration::hours(1)).await;
        assert_eq!(
            row(&d, m.id).await.delivery,
            Delivery::Handed,
            "its turn holds it"
        );
        hook(
            &d,
            s,
            json!({"hook_event_name": "Stop", "last_assistant_message": "Fixed."}),
        )
        .await;
        looked_after(&d, MARK_WITHIN - chrono::Duration::seconds(5)).await;
        assert_eq!(
            row(&d, m.id).await.delivery,
            Delivery::Handed,
            "within its wait"
        );
        assert!(d.line_next(s, Duration::from_millis(200)).await.is_none());
        submitted(&d, s, &next).await;
        assert_eq!(row(&d, m.id).await.delivery, Delivery::Delivered);
    })
    .await;
}

/// Desk started again since a hand-off and has no record of it: a turn
/// its session is in holds it however long, and only past its wait at an
/// idle, its transcript showing it isn't in, does it go again.
#[tokio::test]
async fn a_hand_off_from_before_desk_started_again_is_held_by_a_turn() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let s = new_session(&d, dir.path()).await.id;
        idle_transcribed(&d, s, dir.path()).await;
        let m = d
            .line_send(Sender::Overseer(sarah()), tell(s, "Open the PR."))
            .await
            .unwrap();
        d.line_next(s, Duration::from_secs(1)).await.unwrap();
        hook(
            &d,
            s,
            json!({"hook_event_name": "UserPromptSubmit", "prompt": "fix the build first"}),
        )
        .await;
        d.line_ack(s, m.id, true).await.unwrap();
        {
            let mut st = d.0.state.lock();
            st.lines.handoffs.clear();
            st.live.get_mut(&s).unwrap().ended_at = Some(chrono::Utc::now());
        }
        looked_after(&d, chrono::Duration::hours(1)).await;
        assert_eq!(
            row(&d, m.id).await.delivery,
            Delivery::Handed,
            "a turn holds it"
        );
        hook(
            &d,
            s,
            json!({"hook_event_name": "Stop", "last_assistant_message": "Fixed."}),
        )
        .await;
        looked_after(&d, HANDED_FOR + chrono::Duration::seconds(1)).await;
        assert_eq!(row(&d, m.id).await.delivery, Delivery::Queued);
    })
    .await;
}

/// A hand-off whose marker never came back by its prompt hook, though
/// its session's transcript has it, is in: never handed again.
#[tokio::test]
async fn a_hand_off_its_transcript_shows_is_in_and_never_goes_again() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let s = new_session(&d, dir.path()).await.id;
        let transcript = idle_transcribed(&d, s, dir.path()).await;
        let m = d
            .line_send(Sender::Overseer(sarah()), tell(s, "Open the PR."))
            .await
            .unwrap();
        let next = d.line_next(s, Duration::from_secs(1)).await.unwrap();
        d.line_ack(s, m.id, true).await.unwrap();
        let prompt = json!({"type": "user", "message": {"role": "user",
            "content": format!("The desk plugin sent a message: {}", next["text"].as_str().unwrap())}});
        std::fs::write(&transcript, format!("{prompt}\n")).unwrap();
        looked_after(&d, MARK_WITHIN + chrono::Duration::seconds(1)).await;
        assert_eq!(row(&d, m.id).await.delivery, Delivery::Delivered);
        assert!(d.line_next(s, Duration::from_millis(200)).await.is_none());
    })
    .await;
}

/// With no transcript to show a lost hand-off isn't in, it is never put
/// in again: given up on at once.
#[tokio::test]
async fn a_lost_hand_off_nothing_can_show_absent_is_given_up_on_without_going_again() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let s = new_session(&d, dir.path()).await.id;
        idle(&d, s).await;
        let m = d
            .line_send(Sender::Overseer(sarah()), tell(s, "Open the PR."))
            .await
            .unwrap();
        d.line_next(s, Duration::from_secs(1)).await.unwrap();
        d.line_ack(s, m.id, true).await.unwrap();
        looked_after(&d, MARK_WITHIN + chrono::Duration::seconds(1)).await;
        assert_eq!(row(&d, m.id).await.delivery, Delivery::Unreceived);
        assert!(d.line_next(s, Duration::from_millis(200)).await.is_none());
    })
    .await;
}

/// A session's question to another that is given up on is withdrawn and
/// its asker told, in words; reaching it after all, the asker is told so.
#[tokio::test]
async fn a_sessions_question_given_up_on_is_withdrawn_and_its_asker_told() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let a = new_session(&d, dir.path()).await.id;
        let b = new_session(&d, dir.path()).await.id;
        idle(&d, a).await;
        idle(&d, b).await;
        let q = d
            .line_send(
                Sender::Session(a),
                Send::Ask {
                    to: Target::Session(b),
                    text: "Which index does the ledger use?".into(),
                    wait: Duration::from_secs(60),
                    chose: None,
                    parts: Default::default(),
                },
            )
            .await
            .unwrap();
        let next = d.line_next(b, Duration::from_secs(1)).await.unwrap();
        assert_eq!(next["id"], json!(q.id));
        d.line_ack(b, q.id, true).await.unwrap();
        looked_after(&d, MARK_WITHIN + chrono::Duration::seconds(1)).await;
        let gone = row(&d, q.id).await;
        assert_eq!(
            (gone.delivery, gone.asked),
            (Delivery::Unreceived, Some(Asked::Withdrawn))
        );
        let told = |says: &'static str| {
            let d = d.clone();
            async move {
                d.line_thread(a, None, None)
                    .await
                    .unwrap()
                    .into_iter()
                    .find(|m| m.to_session() == Some(a) && m.text.contains(says))
            }
        };
        let note = told("Desk couldn't show it reached the session")
            .await
            .expect("its asker told");
        assert!(
            note.text.contains("Which index does the ledger use?"),
            "{}",
            note.text
        );
        assert!(
            note.text.contains("your question is withdrawn"),
            "{}",
            note.text
        );
        submitted(&d, b, &next).await;
        assert_eq!(row(&d, q.id).await.delivery, Delivery::Delivered);
        told("reached it after all").await.expect("told it arrived");
    })
    .await;
}

/// The boss `sarah`, at `level`, answering sessions on their lines while
/// the crew returned is kept.
fn sarah_at(d: &Desk, level: &str, takes_questions: bool) -> Arc<dyn crate::crew::Crew> {
    d.set_bosses(vec![crate::service::Boss {
        agent: "sarah".into(),
        name: "Sarah".into(),
        scope: crate::scope::Scope::Ungrouped,
        level: level.into(),
        takes_questions,
    }]);
    let crew: Arc<dyn crate::crew::Crew> = Arc::new(Answering);
    d.answer_lines_with(&crew);
    crew
}

#[tokio::test]
async fn an_ask_of_a_boss_that_only_watches_comes_back_at_once_saying_so() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let _crew = sarah_at(&d, "watch", true);
        let s = new_session(&d, dir.path()).await;
        idle(&d, s.id).await;
        let asked = std::time::Instant::now();
        let r = d
            .line_call(
                s.id,
                "ask",
                &json!({"to": "desk", "question": "Which port?", "wait_seconds": 60}),
                None,
            )
            .await
            .unwrap();
        assert!(asked.elapsed() < Duration::from_secs(5), "it never waits");
        assert_eq!(r["more"], false);
        assert_eq!(
            r["pending"],
            "Desk is on Watch and won't answer: Sarah only watches. Ask the person in your own terminal, or carry on by your own judgment. Your question is on the person's list in Desk too; if they answer it there, the answer reaches you as a message quoting it."
        );
        let q = row(&d, serde_json::from_value(r["id"].clone()).unwrap()).await;
        assert_eq!(q.to, Party::manager("sarah", "Sarah"));
        assert_eq!(
            q.asked,
            Some(Asked::Open),
            "left for its boss's hub to give the person"
        );
        assert!(
            d.waited_on_ask(q.id),
            "kept as waited on for its wait, so its boss's hub can still give it to the person"
        );
        // The person's answer reaches it as a message at once: no call
        // holds it.
        d.line_answer(q.id, Sender::Person, "5433".into())
            .await
            .unwrap();
        let inbox = d.line_call(s.id, "inbox", &json!({}), None).await.unwrap();
        assert!(inbox.to_string().contains("5433"), "{inbox}");
        // What it tells Desk is kept, and it is told who won't answer.
        let told = tell_desk(&d, s.id, "PR is up").await.unwrap();
        assert!(
            told["note"]
                .as_str()
                .is_some_and(|n| n.starts_with("Desk's boss, Sarah, is on Watch: it only watches")),
            "{told}"
        );
        // Asking the person still waits for them.
        let r = d
            .line_call(
                s.id,
                "ask",
                &json!({"to": "you", "question": "Which port?", "wait_seconds": 0}),
                None,
            )
            .await
            .unwrap();
        assert!(r["pending"].as_str().unwrap().starts_with("No answer from"));
    })
    .await;
}

#[tokio::test]
async fn an_ask_of_a_boss_that_acts_waits_for_its_answer() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let _crew = sarah_at(&d, "act", true);
        let s = new_session(&d, dir.path()).await;
        idle(&d, s.id).await;
        let asking = {
            let d = d.clone();
            tokio::spawn(async move {
                d.line_call(
                    s.id,
                    "ask",
                    &json!({"to": "desk", "question": "Which port?"}),
                    None,
                )
                .await
            })
        };
        until_async(|| {
            let d = d.clone();
            async move {
                !d.0.store
                    .line_open_asks(Some("sarah"))
                    .await
                    .unwrap()
                    .is_empty()
            }
        })
        .await;
        let ask = d.0.store.line_open_asks(Some("sarah")).await.unwrap()[0].clone();
        until(|| d.waited_on_ask(ask.id)).await;
        d.line_answer(ask.id, Sender::Person, "5433".into())
            .await
            .unwrap();
        let result = asking.await.unwrap().unwrap();
        assert_eq!(result["answer"], "5433");
        assert_eq!(result["level"], "Act", "an answer says its boss's level");
    })
    .await;
}

#[tokio::test]
async fn a_session_is_told_its_bosss_level_as_it_joins_and_again_when_it_changes() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let _crew = sarah_at(&d, "watch", true);
        let s = new_session(&d, dir.path()).await;
        idle(&d, s.id).await;
        let stance = d.line_stance_told(s.id).await;
        assert_eq!(
            stance,
            Some(Stance::Boss {
                name: "Sarah".into(),
                level: Level::Watch,
                takes_questions: true,
                merging: None,
            })
        );
        let ask = d
            .line_tools(s.id)
            .await
            .into_iter()
            .find(|t| t.name == "ask")
            .unwrap()
            .definition(stance.as_ref());
        assert!(
            ask["description"]
                .as_str()
                .unwrap()
                .contains("Desk's boss, Sarah, is on Watch: it only watches this session."),
            "{ask}"
        );
        assert!(line::instructions(stance.as_ref()).contains("is on Watch"));
        let inbox = || {
            let d = d.clone();
            async move { d.line_call(s.id, "inbox", &json!({}), None).await.unwrap() }
        };
        assert_eq!(inbox().await.get("desk_now"), None, "told as it joined");
        let _crew = sarah_at(&d, "act", true);
        let changed = inbox().await;
        assert!(
            changed["desk_now"]
                .as_str()
                .is_some_and(|n| n.starts_with("Desk's boss, Sarah, is on Act: it answers")),
            "{changed}"
        );
        assert_eq!(inbox().await.get("desk_now"), None, "said once");
        // Set to give the person sessions' questions, it says so.
        let _crew = sarah_at(&d, "act", false);
        let passed = inbox().await;
        assert!(
            passed["desk_now"].as_str().is_some_and(|n| n.starts_with(
                "Desk's boss, Sarah, is on Act: what you ask \"desk\" goes straight to the person"
            )),
            "{passed}"
        );
        let peers = d.line_call(s.id, "peers", &json!({}), None).await.unwrap();
        assert!(peers["desk"]
            .as_str()
            .unwrap()
            .starts_with("Desk's boss, Sarah, is on Act"));
    })
    .await;
}

/// VEL-88 (26 Dec): at Act fully the line told a session on hold to merge
/// with no review, over the person's own rule. It follows the hold, then
/// the strictest of their rules, and says so as either changes.
#[tokio::test]
async fn at_act_fully_a_session_is_told_of_merging_as_its_hold_and_the_persons_rules_say() {
    use crate::hold_store::{Hold, Until};
    use crate::merging::Merging;
    use crate::open_item::{ClosedBy, NewItem, OpenKind};
    use crate::preference::{PrefScope, PrefSource, PrefState, Preference, MAIN};
    use crate::rooms::YOU;
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let _crew = sarah_at(&d, "full", true);
        let s = new_session(&d, dir.path()).await;
        idle(&d, s.id).await;
        let now_said = || {
            let d = d.clone();
            async move {
                let r = d.line_call(s.id, "inbox", &json!({}), None).await.unwrap();
                r["desk_now"].as_str().map(str::to_string)
            }
        };

        // No hold, no rule: it may merge its own.
        let free = d.line_stance_told(s.id).await.unwrap().said();
        assert!(
            free.contains("Merge your own pull request yourself once its checks pass"),
            "{free}"
        );
        assert!(
            free.contains("any review the person's rules ask for is done"),
            "{free}"
        );
        assert!(!free.contains("no review needs"), "{free}");
        assert_eq!(now_said().await, None, "told as it joined");

        // One in words Desk doesn't look for isn't found, and isn't denied.
        let store = d.store();
        let missed = Preference::new(
            MAIN,
            "a PR is ready",
            "it needs a second pair of eyes",
            PrefScope::All,
            PrefSource::Said,
        );
        store.preference_put(&missed).await.unwrap();
        assert_eq!(d.merging(s.id, "sarah").await, Merging::Own);

        // The pair that was live: the starter answer asks for checks alone, a
        // preference for the review too. The stricter wins.
        store
            .directive_answer(YOU, MAIN, "merge", Some("checks"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(d.merging(s.id, "sarah").await, Merging::Own);
        let rule = Preference::new(
            MAIN,
            "a session's pull request is ready to merge",
            "merge only once CI is green and any review is done",
            PrefScope::All,
            PrefSource::Said,
        );
        store.preference_put(&rule).await.unwrap();
        let ruled = now_said().await.expect("said as it changed");
        assert!(ruled.contains("any review included"), "{ruled}");
        assert!(!ruled.contains("no review needs"), "{ruled}");
        assert_eq!(now_said().await, None, "said once");

        // On hold, over any rule, until the hold ends.
        let directive = store
            .directive_own(YOU, MAIN, "Releases need my OK")
            .await
            .unwrap()
            .unwrap();
        store
            .hold_put(&Hold {
                session: s.id,
                boss: "sarah".into(),
                owner: YOU.into(),
                directive_id: directive.id,
                question: Uuid::new_v4(),
                until: Until::Condition("the release is out".into()),
            })
            .await
            .unwrap();
        let held = now_said().await.expect("its hold said");
        assert!(held.contains("You are on hold: don't merge"), "{held}");
        assert!(!held.contains("Merge your own pull request"), "{held}");
        let peers = d.line_call(s.id, "peers", &json!({}), None).await.unwrap();
        assert!(peers["desk"].as_str().unwrap().contains("You are on hold"));
        // Kept here, it holds under a boss on another computer too.
        assert_eq!(d.merging(s.id, "home/desk").await, Merging::Held);
        // Its directive withdrawn, the hold is over.
        store
            .preference_set_state(directive.id, PrefState::Retired)
            .await
            .unwrap();
        assert_eq!(d.merging(s.id, "sarah").await, Merging::Rules);
        assert_eq!(store.hold_standing(s.id).await.unwrap(), None);

        // The rule forgotten, it may merge its own again; one for another
        // repository, or of theirs alone, is read for what it covers.
        store
            .preference_set_state(rule.id, PrefState::Retired)
            .await
            .unwrap();
        assert_eq!(d.merging(s.id, "sarah").await, Merging::Own);
        let elsewhere = Preference::new(
            MAIN,
            "a pull request is ready",
            "have it reviewed first",
            PrefScope::Repo("globex/api".into()),
            PrefSource::Said,
        );
        store.preference_put(&elsewhere).await.unwrap();
        assert_eq!(d.merging(s.id, "sarah").await, Merging::Own);
        // A hold its closed question ended: their answer may not have reached
        // its boss, so it isn't told it may merge as if never held.
        let again = store.directive_own(YOU, MAIN, "Releases need my OK").await;
        let again = again.unwrap().unwrap();
        let ask = NewItem::ask("sarah", OpenKind::Ask, Some(s.id), "Merge it now?");
        let question = store.item_open(&ask).await.unwrap().item().id;
        let answered = store.item_close(question, ClosedBy::Person, "You answered: Wait");
        assert!(answered.await.unwrap().is_some());
        store
            .hold_put(&Hold {
                session: s.id,
                boss: "sarah".into(),
                owner: YOU.into(),
                directive_id: again.id,
                question,
                until: Until::PersonAnswers,
            })
            .await
            .unwrap();
        assert_eq!(d.merging(s.id, "sarah").await, Merging::Rules);
        store.hold_end(s.id).await.unwrap();
        assert_eq!(d.merging(s.id, "sarah").await, Merging::Own);
        store
            .directive_own(YOU, MAIN, "Every PR gets an independent review")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(d.merging(s.id, "sarah").await, Merging::Rules);
        store
            .directive_answer(YOU, MAIN, "merge", Some("no"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(d.merging(s.id, "sarah").await, Merging::Persons);
        // A boss on another computer keeps the rules there.
        assert_eq!(d.merging(s.id, "home/desk").await, Merging::Rules);
    })
    .await;
}

#[tokio::test]
async fn an_ask_waited_on_comes_back_once_its_boss_only_watches() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let _crew = sarah_at(&d, "act", true);
        let s = new_session(&d, dir.path()).await;
        idle(&d, s.id).await;
        let r = d
            .line_call(
                s.id,
                "ask",
                &json!({"to": "desk", "question": "Which port?", "wait_seconds": 60}),
                Some(Duration::from_millis(10)),
            )
            .await
            .unwrap();
        assert_eq!(r["more"], true, "{r}");
        let ask: Uuid = serde_json::from_value(r["id"].clone()).unwrap();
        let _crew = sarah_at(&d, "watch", true);
        let r = d
            .line_await(s.id, ask, Duration::from_secs(20))
            .await
            .unwrap();
        assert_eq!(r["more"], false, "{r}");
        assert!(
            r["pending"]
                .as_str()
                .is_some_and(|p| p.starts_with("Desk is on Watch and won't answer")),
            "{r}"
        );
        assert!(r["desk_now"]
            .as_str()
            .is_some_and(|n| n.contains("is on Watch")));
    })
    .await;
}
