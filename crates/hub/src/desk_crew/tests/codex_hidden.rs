//! A Codex question held for its boss while one of Codex's approvals shows in
//! front of it (VEL-302): against a stand-in app-server on a socket of its
//! own, its boss deciding at Act fully.

use std::sync::atomic::Ordering;

use futures::{SinkExt, StreamExt};
use tokio::net::UnixStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::WebSocketStream;

use super::decides_at_once::{calls_about, decides, THEIRS};
use super::*;
use workforce_desk::model::SessionView;

type Server = WebSocketStream<UnixStream>;

/// [`THEIRS`] without `take_on = "all"`. A boss that takes a session on changes
/// the permissions Codex should run it in, and Desk then starts it again once
/// it is between turns: the question in front of it goes with the process, and
/// the stand-in app-server takes only one connection. The boss answers its
/// questions for its level, charge or none.
fn oversight() -> String {
    let all = "[oversight.work]\ntake_on = \"all\"\n";
    assert!(THEIRS.contains(all), "what is taken out is there");
    THEIRS.replace(all, "")
}

/// What the session asks.
const QUESTION: &str = "Deploy main or the release branch?";
const ANSWER: &str = "ANSWER: {\"where\": \"release\"}\nWHY: it is what was tested";

/// A stand-in `codex`: as `app-server --listen unix://…` it says where it was
/// told to listen; as the TUI it waits.
fn fake_codex(dir: &Path) -> PathBuf {
    let path = dir.join("fake-codex");
    workforce_common::executable::write(
        &path,
        format!(
            "#!/bin/sh\ncase \"$1\" in app-server|--remote|resume) ;; *) exit 0 ;; esac\n\
             [ \"$1\" = app-server ] && echo \"${{3#unix://}}\" > '{d}/listen'\nexec sleep 60\n",
            d = dir.display()
        ),
    )
    .unwrap();
    path
}

async fn say(ws: &mut Server, v: Value) {
    ws.send(Message::text(v.to_string())).await.unwrap();
}

/// The next message Desk sends that is `what`, skipping the rest.
async fn next_sent(ws: &mut Server, what: impl Fn(&Value) -> bool) -> Value {
    loop {
        let msg = tokio::time::timeout(Duration::from_secs(20), ws.next())
            .await
            .expect("in time")
            .expect("open")
            .unwrap();
        if let Message::Text(t) = msg {
            let v: Value = serde_json::from_str(&t).unwrap();
            if what(&v) {
                return v;
            }
        }
    }
}

/// A Codex session of `d`'s, followed on the connection returned.
async fn codex_session(d: &Desk, dir: &Path) -> (uuid::Uuid, Server) {
    let told = dir.join("listen");
    let server = tokio::spawn(async move {
        // A plain loop: `eventually`'s closure, held across an await in a
        // spawned task, isn't `Send` as the compiler sees it.
        let mut tries = 0;
        let socket = loop {
            match std::fs::read_to_string(&told) {
                Ok(s) if !s.trim().is_empty() => break s,
                _ => tries += 1,
            }
            assert!(tries < 400, "Codex told where to listen never happened");
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        let listener = tokio::net::UnixListener::bind(socket.trim()).unwrap();
        let (stream, _) = listener.accept().await.unwrap();
        tokio_tungstenite::accept_async(stream).await.unwrap()
    });
    let s = d
        .create(
            NewSession {
                fresh_worktree: false,
                worktree_beside: false,
                engine: Engine::Codex,
                view: None,
                name: "cleanup".into(),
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
            Some(By::you()),
        )
        .await
        .unwrap();
    let mut ws = server.await.unwrap();
    next_sent(&mut ws, |v| v["method"] == "initialized").await;
    say(
        &mut ws,
        json!({"method": "thread/started", "params": {"thread": {"id": "t1",
            "environments": [{"cwd": "/repo"}], "path": null}}}),
    )
    .await;
    say(
        &mut ws,
        json!({"method": "thread/status/changed",
            "params": {"threadId": "t1", "status": {"type": "active", "activeFlags": []}}}),
    )
    .await;
    let resume = next_sent(&mut ws, |v| v["method"] == "thread/resume").await;
    say(
        &mut ws,
        json!({"id": resume["id"], "result": {"thread": {"id": "t1"}}}),
    )
    .await;
    // Its turn under way, as Codex said: nothing said before it is left to
    // apply when the test goes on.
    eventually("its turn under way", async || {
        d.view(s.id)
            .ok()
            .filter(|v| v.state == workforce_desk::model::SessionState::Working)
    })
    .await;
    (s.id, ws)
}

/// A boss at Act fully over a Codex session whose questions Desk holds for it.
async fn held_for_its_boss(
    base: &Path,
    pool: workforce_postgres::PostgresPool,
) -> (Arc<CrewHub>, Desk, wiremock::MockServer, uuid::Uuid, Server) {
    let cli = fake_cli(base);
    let d = desk_running(pool, base, Default::default(), cli, fake_codex(base)).await;
    let (_overseer, crew, d, llm) = overseeing_on(base, d, "ok", &oversight(), &[], FAST).await;
    d.boss_bounds_with(workforce_desk::charge::Bounds {
        home: base.to_path_buf(),
        ..Default::default()
    });
    eventually("Desk to know it is unbound", async || {
        d.boss_unbound("desk").then_some(())
    })
    .await;
    let (s, ws) = codex_session(&d, base).await;
    // As a sweep tells Desk whose dialogs the boss answers.
    let (answered, seen) = crew.dialog_answerers();
    assert!(answered.contains_key(&s), "its boss's to answer");
    d.set_dialog_answerers_of(answered, seen);
    (crew, d, llm, s, ws)
}

/// Codex asks [`QUESTION`], and the session as it is once Desk holds it.
async fn asks_question(d: &Desk, s: uuid::Uuid, ws: &mut Server) -> SessionView {
    say(
        ws,
        json!({"id": 6, "method": "item/tool/requestUserInput", "params": {
            "threadId": "t1", "turnId": "u1", "itemId": "q-1", "isBlocking": true,
            "questions": [{"id": "where", "header": "Target", "question": QUESTION,
                "isOther": false, "isSecret": false, "options": [
                    {"label": "main", "description": "What is on main now."},
                    {"label": "release", "description": "The release branch."}]}]}}),
    )
    .await;
    eventually("the question held", async || {
        use workforce_desk::model::SessionState;
        let v = d.view(s).ok()?;
        assert!(
            !matches!(v.state, SessionState::Stopped | SessionState::Starting),
            "Desk restarted the session under the test (now {:?}): is it in a boss's charge? {}",
            v.state,
            d.charge_of(s).is_some(),
        );
        Some(v).filter(|v| v.pending.as_ref().is_some_and(|p| p.answerable))
    })
    .await
}

/// One of Codex's approvals shows in front of the question.
async fn asks_approval(d: &Desk, s: uuid::Uuid, ws: &mut Server, question: &SessionView) {
    say(
        ws,
        json!({"id": 7, "method": "item/commandExecution/requestApproval", "params": {
            "threadId": "t1", "turnId": "u1", "itemId": "exec-7", "startedAtMs": 1,
            "reason": "Delete it?", "command": "/bin/zsh -lc 'rm a.txt'", "cwd": "/repo",
            "commandActions": [{"type": "unknown", "command": "rm a.txt"}]}}),
    )
    .await;
    let asked = question.pending.as_ref().unwrap().id;
    eventually("the approval in front", async || {
        d.view(s)
            .ok()?
            .pending
            .filter(|p| p.id != asked)
            .map(|_| ())
    })
    .await;
}

/// Codex's request `id` was answered in its terminal.
async fn resolved(ws: &mut Server, id: i64) {
    say(
        ws,
        json!({"method": "serverRequest/resolved",
            "params": {"threadId": "t1", "requestId": id}}),
    )
    .await;
}

/// The approval arrives and goes while the decide loop is held up, and the
/// boss's call ends in between, its answer not given: the boss is asked again
/// once the question shows, and that answer reaches Codex.
#[tokio::test(flavor = "multi_thread")]
async fn a_question_hidden_as_its_bosss_call_ends_is_asked_again() {
    use wiremock::matchers::{body_string_contains, method, path};
    use wiremock::{Mock, ResponseTemplate};
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let (crew, d, llm, s, mut ws) = held_for_its_boss(&base, pool).await;
        // The first call takes long enough for the approval to arrive in it.
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(body_string_contains(super::super::decide::MARK))
            .and(body_string_contains(QUESTION))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_secs(5))
                    .set_body_json(json!({
                        "id": "d0", "object": "chat.completion", "model": "mock",
                        "choices": [{"index": 0,
                            "message": {"role": "assistant", "content": ANSWER},
                            "finish_reason": "stop"}],
                        "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}
                    })),
            )
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&llm)
            .await;
        decides(&llm, QUESTION, ANSWER).await;

        let question = asks_question(&d, s, &mut ws).await;
        eventually("the boss asked", async || {
            (!calls_about(&llm, QUESTION).await.is_empty()).then_some(())
        })
        .await;
        let held = crew.decide_gate.lock().await;
        asks_approval(&d, s, &mut ws, &question).await;
        eventually("the boss's call over", async || {
            (crew.dialogs_ended.load(Ordering::SeqCst) == 1).then_some(())
        })
        .await;
        resolved(&mut ws, 7).await;
        let asked = question.pending.as_ref().unwrap().id;
        eventually("the question shown again", async || {
            d.view(s)
                .ok()?
                .pending
                .filter(|p| p.id == asked)
                .map(|_| ())
        })
        .await;
        drop(held);

        eventually("the boss asked again", async || {
            (calls_about(&llm, QUESTION).await.len() == 2).then_some(())
        })
        .await;
        assert_eq!(
            next_sent(&mut ws, |v| v["id"] == 6 && v.get("result").is_some()).await,
            json!({"id": 6, "result": {"answers": {"where": {"answers": ["release"]}}}})
        );
    })
    .await;
}

/// A question behind an approval as the boss's turn at it comes is still
/// open, so its model is asked; no answer can be given there, and the decide
/// loop is told to forget it.
#[tokio::test(flavor = "multi_thread")]
async fn a_question_behind_an_approval_is_still_asked_of_its_boss() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let (crew, d, llm, s, mut ws) = held_for_its_boss(&base, pool).await;
        decides(&llm, QUESTION, ANSWER).await;
        // The loop held: only the look below hands anything over.
        let _held = crew.decide_gate.lock().await;
        let question = asks_question(&d, s, &mut ws).await;
        asks_approval(&d, s, &mut ws, &question).await;

        let said = tokio::time::timeout(Duration::from_secs(20), crew.looked_through(question))
            .await
            .expect("the look to end");
        assert_eq!(
            calls_about(&llm, QUESTION).await.len(),
            1,
            "its model is asked"
        );
        assert_eq!(said, [String::new()], "to be forgotten");
    })
    .await;
}

/// A question behind an approval that the person has taken meanwhile is
/// theirs: the decide loop isn't told to forget it, so nothing is said of it
/// again when it shows.
#[tokio::test(flavor = "multi_thread")]
async fn a_hidden_question_the_person_took_is_not_forgotten() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let (crew, d, llm, s, mut ws) = held_for_its_boss(&base, pool).await;
        decides(&llm, QUESTION, ANSWER).await;
        let _held = crew.decide_gate.lock().await;
        let question = asks_question(&d, s, &mut ws).await;
        asks_approval(&d, s, &mut ws, &question).await;
        d.person_typing(s).unwrap();

        let said = tokio::time::timeout(Duration::from_secs(20), crew.looked_through(question))
            .await
            .expect("the look to end");
        assert!(said.is_empty(), "theirs, not to be forgotten: {said:?}");
    })
    .await;
}

/// A question that has closed before the boss's turn at it is asked of nobody.
#[tokio::test(flavor = "multi_thread")]
async fn a_codex_question_that_closed_is_asked_of_nobody() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let (crew, d, llm, s, mut ws) = held_for_its_boss(&base, pool).await;
        decides(&llm, QUESTION, ANSWER).await;
        let _held = crew.decide_gate.lock().await;
        let question = asks_question(&d, s, &mut ws).await;
        resolved(&mut ws, 6).await;
        eventually("the question closed", async || {
            d.view(s).ok()?.pending.is_none().then_some(())
        })
        .await;

        let said = tokio::time::timeout(Duration::from_secs(20), crew.looked_through(question))
            .await
            .expect("the look to end");
        assert!(
            calls_about(&llm, QUESTION).await.is_empty(),
            "nobody is asked"
        );
        assert!(said.is_empty(), "{said:?}");
    })
    .await;
}
