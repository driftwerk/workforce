//! A connected phone end to end in the desk: its identity whatever it
//! sends, what it may say, allow and start, and its open sockets as what it
//! may do changes, here or through another copy of the hub.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::body::{to_bytes, Body};
use axum::http::{HeaderMap, HeaderValue, Request, StatusCode};
use axum::middleware::{from_fn, Next};
use axum::Router;
use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio_tungstenite::tungstenite::Message as Ws;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;
use uuid::Uuid;
use workforce_postgres::test_support::with_test_pool;
use workforce_postgres::PostgresPool;

use super::questions_tests::{at_work, dialog_desk, esc_closes};
use super::tests::{desk_on, new_session, options, post};
use super::{Desk, Floor, NewTerminal};
use crate::api::{sessions_router, Authorize, Signed};
use crate::crew::Party;
use crate::line::{Asked, Delivery, Escalation, LineKind, LineMessage, Steering, When};
use crate::memory::record::tests::Plain;
use crate::open_item::{ClosedBy, NewItem, OpenKind, OpenState};
use crate::phone::{speaking, Phone, PhoneRefused};
use crate::store::{build_pool, DeskStore};
use crate::testing::{allow_all, paired_phone, Heard};

const PERSON: &str = "person-1";

type Client =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn desk(pool: PostgresPool, dir: &std::path::Path) -> Desk {
    let mut opts = options(dir);
    opts.env.insert("SHELL".into(), "/bin/sh".into());
    desk_on(pool, opts).await
}

/// [`desk`], which can hide secrets, and so show a phone what is asked.
async fn desk_showing(pool: PostgresPool, dir: &std::path::Path) -> Desk {
    DeskStore::migrate(&pool).await.unwrap();
    let floor = Floor {
        redactor: Some(Arc::new(Plain)),
        ..Default::default()
    };
    let store = DeskStore::from_pool(pool);
    Desk::start(store, options(dir), floor, CancellationToken::new())
        .await
        .unwrap()
}

async fn connected(desk: &Desk, id: Uuid) -> Phone {
    Phone::connect(desk.clone(), id, Arc::new(|p: &str| Ok(p == PERSON)))
        .await
        .unwrap()
}

/// Its routes as the hub serves them: what they run is the phone's.
fn routes(desk: &Desk, phone: &Phone) -> Router {
    let phone = phone.clone();
    sessions_router(desk.clone(), Arc::new(phone.clone())).layer(from_fn(
        move |request: axum::extract::Request, next: Next| {
            let phone = phone.clone();
            async move {
                let path = request.uri().path().to_owned();
                let answer = speaking(Some(phone.id()), next.run(request)).await;
                phone.reads(&path, answer).await
            }
        },
    ))
}

async fn send(app: &Router, method: &str, uri: &str, body: Value) -> (StatusCode, Value) {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let answer = app.clone().oneshot(request).await.unwrap();
    let status = answer.status();
    let bytes = to_bytes(answer.into_body(), usize::MAX).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

fn refused(r: PhoneRefused, answer: &(StatusCode, Value)) -> bool {
    answer.0 == r.status() && answer.1["code"] == r.code()
}

async fn served(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("ws://{addr}")
}

async fn open(url: &str) -> Client {
    tokio_tungstenite::connect_async(url).await.unwrap().0
}

/// The next frame, None once the socket closes.
async fn next(ws: &mut Client) -> Option<Ws> {
    match tokio::time::timeout(Duration::from_secs(10), ws.next())
        .await
        .expect("a frame in time")
    {
        Some(Ok(Ws::Close(_)) | Err(_)) | None => None,
        Some(Ok(m)) => Some(m),
    }
}

async fn next_text(ws: &mut Client, kind: &str) -> Value {
    while let Some(m) = next(ws).await {
        if let Ws::Text(t) = m {
            let v: Value = serde_json::from_str(&t).unwrap();
            if v["type"] == kind {
                return v;
            }
        }
    }
    panic!("closed before a {kind}");
}

async fn output_until(ws: &mut Client, needle: &str) -> String {
    let mut seen = String::new();
    while !seen.contains(needle) {
        if let Ws::Binary(b) = next(ws).await.expect("output") {
            seen.push_str(&String::from_utf8_lossy(&b));
        }
    }
    seen
}

async fn closes(mut ws: Client) {
    while next(&mut ws).await.is_some() {}
}

#[tokio::test]
async fn a_phone_is_itself_whatever_token_a_request_carries_and_never_an_administrator() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let id = paired_phone(d.store(), PERSON, false).await.id;
        let phone = connected(&d, id).await;
        let mut h = HeaderMap::new();
        h.insert(
            "authorization",
            HeaderValue::from_static("Bearer hub-token"),
        );
        for (headers, token) in [
            (HeaderMap::new(), None),
            (h.clone(), None),
            (h.clone(), Some("hub-token")),
        ] {
            assert_eq!(
                phone.authorize(&headers, token).await,
                Ok(Some(PERSON.to_string()))
            );
            assert_eq!(
                phone.authorize_own(&headers, token).await,
                Ok(Signed::Phone {
                    phone: id,
                    person: PERSON.into(),
                    may_run: false,
                })
            );
            assert_eq!(
                phone.authorize_holder(&headers, token).await,
                Err(StatusCode::FORBIDDEN)
            );
            assert!(!phone.is_hub_token(&headers));
        }
        assert!(
            allow_all().phone().is_none(),
            "no other caller is ever a phone"
        );

        d.store().phone_remove(PERSON, id).await.unwrap();
        assert_eq!(phone.standing().await, Err(PhoneRefused::Removed));
        assert_eq!(phone.authorize(&h, None).await, Err(StatusCode::FORBIDDEN));
        assert_eq!(
            phone.authorize_own(&h, None).await,
            Err(StatusCode::FORBIDDEN)
        );
        let connect = async |id, holds: bool| {
            Phone::connect(d.clone(), id, Arc::new(move |_: &str| Ok(holds)))
                .await
                .map(|p| p.id())
        };
        assert_eq!(connect(id, true).await, Err(PhoneRefused::Removed));
        assert_eq!(
            connect(Uuid::new_v4(), true).await,
            Err(PhoneRefused::NotAllowed)
        );
        let other = paired_phone(d.store(), PERSON, true).await.id;
        assert_eq!(connect(other, true).await, Ok(other));
        assert_eq!(
            connect(other, false).await,
            Err(PhoneRefused::NotAllowed),
            "its person no longer holds the hub"
        );
    })
    .await;
}

#[tokio::test]
async fn a_phones_terminal_only_shows_until_it_may_run_and_closes_when_it_is_removed() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool.clone(), dir.path()).await;
        let other_copy = DeskStore::from_pool(pool);
        let id = paired_phone(d.store(), PERSON, false).await.id;
        let t = d
            .create_terminal(NewTerminal {
                id: None,
                name: None,
                cwd: dir.path().to_string_lossy().into_owned(),
                env: Default::default(),
            })
            .await
            .unwrap();
        let path = format!("/api/desk/terminals/{}/pty", t.id);
        let on_phone = served(routes(&d, &connected(&d, id).await)).await;
        let in_window = served(sessions_router(d.clone(), allow_all())).await;

        // Attached first, yet it never becomes the one that types.
        let mut phone = open(&format!("{on_phone}{path}")).await;
        assert_eq!(next_text(&mut phone, "readOnly").await["readOnly"], true);
        let role = next_text(&mut phone, "role").await;
        assert_eq!(
            (&role["active"], &role["free"]),
            (&json!(false), &json!(true))
        );
        for m in [
            Ws::text(r#"{"type":"claim"}"#),
            Ws::text(r#"{"type":"resize","cols":50,"rows":10}"#),
            Ws::Binary("echo from-phone\n".into()),
        ] {
            phone.send(m).await.unwrap();
        }
        let mut window = open(&format!("{in_window}{path}")).await;
        assert_eq!(next_text(&mut window, "role").await["active"], true);
        window
            .send(Ws::text(r#"{"type":"resize","cols":100,"rows":30}"#))
            .await
            .unwrap();
        let size = next_text(&mut phone, "size").await;
        assert_eq!((&size["cols"], &size["rows"]), (&json!(100), &json!(30)));
        window
            .send(Ws::Binary("echo from-window\n".into()))
            .await
            .unwrap();
        let seen = output_until(&mut phone, "from-window\r\n").await;
        assert!(!seen.contains("from-phone"), "{seen}");

        // Turned on through another copy of the hub: it takes the terminal.
        other_copy
            .phone_change(PERSON, id, None, Some(true))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(next_text(&mut phone, "readOnly").await["readOnly"], false);
        phone.send(Ws::text(r#"{"type":"claim"}"#)).await.unwrap();
        assert_eq!(next_text(&mut phone, "role").await["active"], true);
        phone
            .send(Ws::Binary("echo now-phone\n".into()))
            .await
            .unwrap();
        output_until(&mut window, "now-phone\r\n").await;

        // The person's switch over all their phones, off through the other copy: the
        // window types again and the phone's keys go nowhere.
        other_copy.set_phones_may_run(PERSON, false).await.unwrap();
        assert_eq!(next_text(&mut phone, "readOnly").await["readOnly"], true);
        for m in [
            Ws::text(r#"{"type":"claim"}"#),
            Ws::text(r#"{"type":"resize","cols":50,"rows":10}"#),
            Ws::Binary("echo too-late\n".into()),
        ] {
            phone.send(m).await.unwrap();
        }
        assert_eq!(next_text(&mut window, "role").await["active"], true);
        window
            .send(Ws::Binary("echo window-again\n".into()))
            .await
            .unwrap();
        let seen = output_until(&mut phone, "window-again\r\n").await;
        assert!(!seen.contains("too-late"), "{seen}");
        window.send(Ws::Binary("stty size\n".into())).await.unwrap();
        output_until(&mut window, "30 100").await;

        other_copy.phone_remove(PERSON, id).await.unwrap();
        closes(phone).await;
        window
            .send(Ws::Binary("echo still-here\n".into()))
            .await
            .unwrap();
        output_until(&mut window, "still-here\r\n").await;
        d.close_terminal(t.id).unwrap();
    })
    .await;
}

#[tokio::test]
async fn a_phones_events_leave_out_what_it_may_not_read_and_end_with_it() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let id = paired_phone(d.store(), PERSON, true).await.id;
        let url = served(routes(&d, &connected(&d, id).await)).await;
        let mut phone = open(&format!("{url}/api/desk/events")).await;
        next_text(&mut phone, "snapshot").await;
        d.put_state("desk.sidebar.width", json!(300)).await.unwrap();
        let s = new_session(&d, dir.path()).await;
        loop {
            let Some(Ws::Text(told)) = next(&mut phone).await else {
                panic!("the session's own events come");
            };
            let told: Value = serde_json::from_str(&told).unwrap();
            assert_ne!(told["type"], "state", "{told}");
            if told["type"] == "session" {
                assert_eq!(told["session"]["id"], json!(s.id));
                break;
            }
        }
        d.store().phone_remove(PERSON, id).await.unwrap();
        closes(phone).await;
    })
    .await;
}

#[tokio::test]
async fn a_phone_whose_person_holds_the_hub_no_longer_is_cut_off_where_it_is() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let id = paired_phone(d.store(), PERSON, true).await.id;
        let holds = Arc::new(AtomicBool::new(true));
        let still = Arc::clone(&holds);
        let connect = || {
            let still = Arc::clone(&still);
            Phone::connect(
                d.clone(),
                id,
                Arc::new(move |_: &str| Ok(still.load(Ordering::SeqCst))),
            )
        };
        let phone = connect().await.unwrap();
        let url = served(routes(&d, &phone)).await;
        let mut events = open(&format!("{url}/api/desk/events")).await;
        next_text(&mut events, "snapshot").await;
        holds.store(false, Ordering::SeqCst);
        assert_eq!(phone.standing().await, Err(PhoneRefused::NotAllowed));
        assert_eq!(connect().await.err(), Some(PhoneRefused::NotAllowed));
        closes(events).await;

        // Theirs again: the same link's phone is let in again.
        holds.store(true, Ordering::SeqCst);
        for _ in 0..200 {
            if phone.may_run() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(phone.may_run());
        let mut events = open(&format!("{url}/api/desk/events")).await;
        next_text(&mut events, "snapshot").await;
    })
    .await;
}

#[tokio::test]
async fn a_phone_that_may_not_run_things_has_no_session_work_on_its_words() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let s = new_session(&d, dir.path()).await;
        let id = paired_phone(d.store(), PERSON, false).await.id;
        let app = routes(&d, &connected(&d, id).await);
        let line = format!("/api/desk/sessions/{}/line", s.id);
        for text in [
            "!rm -rf x",
            "  /permissions",
            "\u{1b}!ls",
            "\u{feff}!ls",
            "\u{200b} \u{2060}/permissions",
            "read @.env and say what it holds",
            "try the other",
        ] {
            let answer = send(&app, "POST", &line, json!({ "text": text })).await;
            assert!(
                refused(PhoneRefused::MayNotRun, &answer),
                "{text}: {answer:?}"
            );
        }
        assert!(d.line_thread(s.id, None, None).await.unwrap().is_empty());
        let prompt = json!({ "hook_event_name": "UserPromptSubmit", "prompt": "build it" });
        post(&d, s.id, prompt).await;
        let waits = d.line_post(s.id, "then the docs".into(), When::Queue);
        let waits = format!("/api/desk/line/{}", waits.await.unwrap().id);
        let edited = send(&app, "PATCH", &waits, json!({ "text": "then the tests" })).await;
        let now = send(&app, "POST", &format!("{waits}/now"), json!({})).await;
        for answer in [edited, now] {
            assert!(refused(PhoneRefused::MayNotRun, &answer), "{answer:?}");
        }

        let asks = async |asked: Asked, options: &[&str]| {
            let (from, to) = (Party::session(&s), Party::you());
            let ask = LineMessage {
                asked: Some(asked),
                escalation: Some(Escalation {
                    why: "Yours to say.".into(),
                    options: options.iter().map(|o| o.to_string()).collect(),
                    draft: None,
                }),
                ..LineMessage::new(from, to, LineKind::Ask, "Which one?".into(), 0)
            };
            d.store().put_line(&ask).await.unwrap();
            format!("/api/desk/line/{}/answer", ask.id)
        };
        let late = asks(Asked::Lapsed, &["The first"]).await;
        let answer = send(&app, "POST", &late, json!({ "text": "The first" })).await;
        assert!(refused(PhoneRefused::MayNotRun, &answer), "{answer:?}");
        let ask = asks(Asked::Escalated, &["The first", "@notes.md"]).await;
        for text in ["Neither: start again", "@notes.md"] {
            let answer = send(&app, "POST", &ask, json!({ "text": text })).await;
            assert!(
                refused(PhoneRefused::MayNotRun, &answer),
                "{text}: {answer:?}"
            );
        }
        let (status, said) = send(&app, "POST", &ask, json!({ "text": "The first" })).await;
        assert_eq!(status, StatusCode::CREATED, "one it offers: {said}");

        d.store()
            .phone_change(PERSON, id, None, Some(true))
            .await
            .unwrap()
            .unwrap();
        for (need, code) in [
            (format!("question:{}", Uuid::new_v4()), StatusCode::CONFLICT),
            (format!("line:{}", Uuid::new_v4()), StatusCode::BAD_REQUEST),
        ] {
            let body = json!({ "text": "yes", "need": need });
            assert_eq!(send(&app, "POST", &line, body).await.0, code, "{need}");
        }
        let (status, said) = send(&app, "POST", &line, json!({ "text": "/compact" })).await;
        assert_eq!(status, StatusCode::CREATED, "{said}");
    })
    .await;
}

#[tokio::test]
async fn a_phone_that_may_not_run_things_answers_a_dialog_with_its_options_alone() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = dialog_desk(pool, dir.path()).await;
        let s = at_work(&d, dir.path()).await;
        esc_closes(dir.path(), "q1", true);
        d.plugin_heard_from(s.id);
        let asks = json!({ "hook_event_name": "PreToolUse", "tool_name": "AskUserQuestion",
            "tool_input": crate::claude::tests::two_questions(), "tool_use_id": "q1" });
        post(&d, s.id, asks).await;
        let asked = d.view(s.id).unwrap().pending.unwrap().id;
        let id = paired_phone(d.store(), PERSON, false).await.id;
        let app = routes(&d, &connected(&d, id).await);
        let at = format!("/api/desk/sessions/{}/questions/{asked}", s.id);
        let (status, read) = send(&app, "GET", &at, Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{read}");
        assert_eq!(read["questions"][0]["options"][2]["label"], "Leave it");

        let own = json!({ "answers": [{ "options": [0] }, { "text": "Only the first" }] });
        let answer = send(&app, "POST", &at, own).await;
        assert!(refused(PhoneRefused::MayNotRun, &answer), "{answer:?}");
        let offered = json!({ "answers": [{ "options": [0] }, { "options": [1] }] });
        let (status, said) = send(&app, "POST", &at, offered.clone()).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{said}");
        let (status, said) = send(&app, "POST", &at, offered).await;
        assert_eq!(
            (status, &said["code"]),
            (StatusCode::CONFLICT, &json!("already_answered")),
            "once"
        );
        d.line_phones_changed().await.unwrap();
        let next = d.line_next(s.id, Duration::from_secs(5)).await;
        assert!(next.is_some(), "it goes in for a phone like that");
    })
    .await;
}

#[tokio::test]
async fn a_phones_waiting_words_go_in_only_while_it_may_send_them() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let s = new_session(&d, dir.path()).await;
        let prompt = json!({ "hook_event_name": "UserPromptSubmit", "prompt": "build it" });
        post(&d, s.id, prompt).await;
        let id = paired_phone(d.store(), PERSON, true).await.id;
        let app = routes(&d, &connected(&d, id).await);
        let window = sessions_router(d.clone(), allow_all());
        let line = format!("/api/desk/sessions/{}/line", s.id);
        let waits = async |app: &Router, text: &str| -> Uuid {
            let (status, said) = send(app, "POST", &line, json!({ "text": text })).await;
            assert_eq!(status, StatusCode::CREATED, "{said}");
            said["id"].as_str().unwrap().parse().unwrap()
        };
        let store = d.store();
        let delivery = async |id: Uuid| store.line_message(id).await.unwrap().unwrap().delivery;
        let runs = waits(&app, "!touch switched-off").await;
        let named = json!({ "id": Uuid::new_v4(), "text": "try the other one" });
        let (status, said) = send(&app, "POST", &line, named.clone()).await;
        assert_eq!(status, StatusCode::CREATED, "{said}");
        let plain: Uuid = said["id"].as_str().unwrap().parse().unwrap();
        let ask = LineMessage {
            asked: Some(Asked::Escalated),
            escalation: Some(Escalation {
                why: "Yours to say.".into(),
                options: vec!["The first".into()],
                draft: None,
            }),
            ..LineMessage::new(
                Party::session(&s),
                Party::you(),
                LineKind::Ask,
                "Which one?".into(),
                0,
            )
        };
        store.put_line(&ask).await.unwrap();
        let answer = format!("/api/desk/line/{}/answer", ask.id);
        let (status, said) = send(&app, "POST", &answer, json!({ "text": "The first" })).await;
        assert_eq!(status, StatusCode::CREATED, "{said}");
        let offered: Uuid = said["id"].as_str().unwrap().parse().unwrap();

        store.set_phones_may_run(PERSON, false).await.unwrap();
        let (status, said) = send(&app, "POST", &line, named.clone()).await;
        assert_eq!(status, StatusCode::CREATED, "sent before: {said}");
        assert_eq!(said["id"], named["id"]);
        let now = format!("/api/desk/line/{runs}/now");
        let answer = send(&app, "POST", &now, json!({})).await;
        assert!(refused(PhoneRefused::MayNotRun, &answer), "{answer:?}");
        for id in [runs, plain] {
            let taken = store.line_take(id, Delivery::Delivered).await.unwrap();
            assert!(taken.is_none(), "kept out before it is withdrawn");
        }
        d.line_phones_changed().await.unwrap();
        for id in [runs, plain] {
            assert_eq!(delivery(id).await, Delivery::Withdrawn);
        }
        assert_eq!(delivery(offered).await, Delivery::Queued);
        let (status, said) = send(&app, "POST", &line, named).await;
        assert_eq!(
            (status, &said["code"]),
            (StatusCode::CONFLICT, &json!("line_never_went_in"))
        );

        store.set_phones_may_run(PERSON, true).await.unwrap();
        let runs = waits(&app, "!touch pwned").await;
        store.phone_remove(PERSON, id).await.unwrap();
        waits(&window, "then the docs").await;
        let stop = json!({ "hook_event_name": "Stop", "last_assistant_message": "Built." });
        post(&d, s.id, stop).await;
        let mut seen = String::new();
        for _ in 0..500 {
            seen = d.terminal_text(s.id, 4000).unwrap();
            if seen.contains("then the docs") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(seen.contains("then the docs"), "{seen}");
        for never in ["touch", "try the other one"] {
            assert!(!seen.contains(never), "{seen}");
        }
        d.line_phones_changed().await.unwrap();
        for id in [runs, offered] {
            assert_eq!(delivery(id).await, Delivery::Withdrawn);
        }
    })
    .await;
}

/// Each message of a phone's is known by its own prompt, once: the same
/// words typed at the computer after it, or others that end with them, are
/// the person's there.
#[tokio::test]
async fn a_phones_words_are_told_from_the_same_ones_typed_at_the_computer() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let s = new_session(&d, dir.path()).await;
        let prompt = json!({ "hook_event_name": "UserPromptSubmit", "prompt": "build it" });
        post(&d, s.id, prompt).await;
        let id = paired_phone(d.store(), PERSON, true).await.id;
        let says = async |phone: Option<Uuid>, text: &str| -> LineMessage {
            let mut m = speaking(phone, async {
                LineMessage::new(
                    Party::you(),
                    Party::session(&s),
                    LineKind::Tell,
                    text.into(),
                    0,
                )
            })
            .await;
            d.store().put_line(&m).await.unwrap();
            d.line_steer(&mut m, Steering::PasteNow).await.unwrap();
            m
        };

        for _ in 0..2 {
            assert_eq!(says(Some(id), "now").await.delivery, Delivery::Delivered);
        }
        assert!(!d.line_phoned(s.id, "do it now"), "typed at the computer");
        assert!(d.line_phoned(s.id, "now"));
        assert!(d.line_phoned(s.id, "The desk plugin sent a message: now\n"));
        assert!(!d.line_phoned(s.id, "now"), "each of its messages once");
        says(None, "now").await;
        assert!(!d.line_phoned(s.id, "now"), "sent from the computer");

        // Two that went in as one prompt.
        for text in ["run the tests", "run the tests again"] {
            says(Some(id), text).await;
        }
        let both = "run the tests again\nrun the tests";
        for typed in [
            format!("{both} and push"),
            format!("please {both}"),
            "run the".into(),
            String::new(),
        ] {
            assert!(!d.line_phoned(s.id, &typed), "typed with them: {typed}");
        }
        assert!(d.line_phoned(s.id, both));
        assert!(!d.line_phoned(s.id, "run the tests"), "each once");

        // Turned off as it went: it stays out, and its words are no phone's.
        d.store().set_phones_may_run(PERSON, false).await.unwrap();
        for text in ["!touch pwned", "touch it yourself"] {
            assert_eq!(says(Some(id), text).await.delivery, Delivery::Queued);
            assert!(!d.line_phoned(s.id, text));
        }
        assert!(!d.terminal_text(s.id, 4000).unwrap().contains("touch"));
    })
    .await;
}

/// However often a phone says the same words, a session's hook shows none
/// of them as the person's at the computer.
#[tokio::test]
async fn a_phones_words_shown_by_a_sessions_hook_are_never_told_as_typed_there() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let heard = Heard::default();
        d.store().notice_bosses_with(Arc::new(heard.clone()));
        let s = new_session(&d, dir.path()).await;
        let prompted = async |text: &str| {
            let hook = json!({ "hook_event_name": "UserPromptSubmit", "prompt": text });
            post(&d, s.id, hook).await;
        };
        prompted("build it").await;
        let id = paired_phone(d.store(), PERSON, true).await.id;
        let app = routes(&d, &connected(&d, id).await);
        let line = format!("/api/desk/sessions/{}/line", s.id);
        for _ in 0..2 {
            let body = json!({ "text": "start the deploy", "when": "now" });
            let (status, said) = send(&app, "POST", &line, body).await;
            assert_eq!(status, StatusCode::CREATED, "{said}");
            assert_eq!(said["delivery"], "delivered", "{said}");
        }
        for _ in 0..2 {
            prompted("start the deploy").await;
        }
        prompted("then the docs").await;
        assert_eq!(
            heard.up_to("then the docs").await,
            ["build it", "then the docs"]
        );
    })
    .await;
}

/// Whoever changed waiting words last is who they are from, and they stay
/// so when another session takes over the work they wait for.
#[tokio::test]
async fn waiting_words_keep_whose_they_are_through_an_edit_and_a_move() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let (s, other) = (
            new_session(&d, dir.path()).await,
            new_session(&d, dir.path()).await,
        );
        let prompt = json!({ "hook_event_name": "UserPromptSubmit", "prompt": "build it" });
        post(&d, s.id, prompt).await;
        let id = paired_phone(d.store(), PERSON, true).await.id;
        let app = routes(&d, &connected(&d, id).await);
        let window = sessions_router(d.clone(), allow_all());
        let line = format!("/api/desk/sessions/{}/line", s.id);
        let waits = async |app: &Router, text: &str| -> Uuid {
            let (status, said) = send(app, "POST", &line, json!({ "text": text })).await;
            assert_eq!(status, StatusCode::CREATED, "{said}");
            said["id"].as_str().unwrap().parse().unwrap()
        };
        let edits = async |app: &Router, row: Uuid, text: &str| {
            let at = format!("/api/desk/line/{row}");
            let (status, said) = send(app, "PATCH", &at, json!({ "text": text })).await;
            assert!(status.is_success(), "{said}");
        };
        let store = d.store();
        let via = async |row: Uuid| store.line_message(row).await.unwrap().unwrap().via;

        let phones = waits(&app, "try the other one").await;
        let windows = waits(&window, "then the docs").await;
        assert_eq!((via(phones).await, via(windows).await), (Some(id), None));
        edits(&window, phones, "try the first one").await;
        edits(&app, windows, "!touch docs").await;
        assert_eq!((via(phones).await, via(windows).await), (None, Some(id)));

        let to = Party::session(&other);
        let moved = store.line_readdress(&s.id.to_string(), &to).await.unwrap();
        assert_eq!(moved.len(), 2);
        assert_eq!((via(phones).await, via(windows).await), (None, Some(id)));
        store.set_phones_may_run(PERSON, false).await.unwrap();
        let goes = async |row: Uuid| {
            let taken = store.line_take(row, Delivery::Delivered).await.unwrap();
            taken.is_some()
        };
        assert!(goes(phones).await);
        assert!(
            !goes(windows).await,
            "still held to the phone that wrote it"
        );
    })
    .await;
}

/// An answer a removed phone left waiting is given to nobody: its question
/// is asked again, in Needs you too. One given at the computer stands.
#[tokio::test]
async fn a_removed_phones_waiting_answer_is_never_heard_and_its_question_is_asked_again() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let s = new_session(&d, dir.path()).await;
        let prompt = json!({ "hook_event_name": "UserPromptSubmit", "prompt": "build it" });
        post(&d, s.id, prompt).await;
        let id = paired_phone(d.store(), PERSON, true).await.id;
        let store = d.store();
        let answered = async |phone: Option<Uuid>, text: &str| -> (Uuid, Uuid) {
            let (you, asker) = (Party::you(), Party::session(&s));
            let ask = LineMessage::new(
                asker.clone(),
                you.clone(),
                LineKind::Ask,
                text.to_string(),
                0,
            );
            store.put_line(&ask).await.unwrap();
            let item = NewItem {
                line_message: Some(ask.id),
                ..NewItem::ask("desk", OpenKind::Ask, Some(s.id), text)
            };
            let item = store.item_open(&item).await.unwrap().item().id;
            speaking(phone, async {
                let answer = LineMessage {
                    in_reply_to: Some(ask.id),
                    ..LineMessage::new(you, asker, LineKind::Answer, "yes".into(), 0)
                };
                store
                    .line_answer(ask.id, &answer, None)
                    .await
                    .unwrap()
                    .unwrap();
                store
                    .item_close_of_line(ask.id, ClosedBy::Person, "You answered: yes")
                    .await
                    .unwrap()
                    .unwrap();
            })
            .await;
            (ask.id, item)
        };
        let from_phone = answered(Some(id), "Ship it?").await;
        let from_window = answered(None, "Rename it?").await;
        let hears = async |ask: Uuid| {
            let wait = Duration::from_millis(200);
            d.line_wait_answer(ask, wait, std::time::Instant::now() + wait)
                .await
                .unwrap()
                .map(|a| a.text)
        };
        store.phone_remove(PERSON, id).await.unwrap();
        assert_eq!(hears(from_phone.0).await, None);
        assert_eq!(hears(from_window.0).await.as_deref(), Some("yes"));

        d.line_phones_changed().await.unwrap();
        let now = async |(ask, item): (Uuid, Uuid)| {
            (
                store.line_message(ask).await.unwrap().unwrap().asked,
                store.open_item(item).await.unwrap().unwrap().state,
            )
        };
        assert_eq!(now(from_phone).await, (Some(Asked::Open), OpenState::Open));
        assert_eq!(
            now(from_window).await,
            (Some(Asked::Answered), OpenState::Closed)
        );
    })
    .await;
}

/// With no connection left to read what it may do with, a phone turned off
/// elsewhere types nothing.
#[tokio::test]
async fn a_phone_types_nothing_while_every_database_connection_is_taken() {
    let config = &std::sync::Mutex::new(None);
    let build = |c: &workforce_postgres::PostgresConfig| {
        *config.lock().unwrap() = Some(c.clone());
        build_pool(c)
    };
    with_test_pool(build, |pool| async move {
        let config = config.lock().unwrap().take().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool.clone(), dir.path()).await;
        let other_copy = DeskStore::from_pool(build_pool(&config).unwrap());
        let id = paired_phone(d.store(), PERSON, true).await.id;
        let t = d
            .create_terminal(NewTerminal {
                id: None,
                name: None,
                cwd: dir.path().to_string_lossy().into_owned(),
                env: Default::default(),
            })
            .await
            .unwrap();
        let path = format!("/api/desk/terminals/{}/pty", t.id);
        let on_phone = served(routes(&d, &connected(&d, id).await)).await;
        let in_window = served(sessions_router(d.clone(), allow_all())).await;
        let mut phone = open(&format!("{on_phone}{path}")).await;
        phone.send(Ws::text(r#"{"type":"claim"}"#)).await.unwrap();
        let types = |text: &str| Ws::Binary(format!("echo {text}\n").into());
        phone.send(types("while-it-may")).await.unwrap();
        output_until(&mut phone, "while-it-may\r\n").await;

        let mut taken = Vec::new();
        let wait = Duration::from_millis(500);
        while let Ok(Ok(connection)) = tokio::time::timeout(wait, pool.get()).await {
            taken.push(connection);
        }
        assert!(!taken.is_empty());
        other_copy
            .phone_change(PERSON, id, None, Some(false))
            .await
            .unwrap()
            .unwrap();
        tokio::time::sleep(Duration::from_secs(5)).await;
        // Its socket may be closed by now, which is as good.
        for m in [Ws::text(r#"{"type":"claim"}"#), types("pwned")] {
            let _ = phone.send(m).await;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        let mut window = open(&format!("{in_window}{path}")).await;
        window.send(Ws::text(r#"{"type":"claim"}"#)).await.unwrap();
        window.send(types("from-window")).await.unwrap();
        let seen = output_until(&mut window, "from-window\r\n").await;
        assert!(seen.contains("while-it-may"), "the whole screen: {seen}");
        assert!(!seen.contains("pwned"), "{seen}");
        drop(taken);
        d.close_terminal(t.id).unwrap();
    })
    .await;
}

#[tokio::test]
async fn a_phone_whose_say_cant_be_read_may_run_nothing_and_is_cut_off_in_time() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let id = paired_phone(d.store(), PERSON, true).await.id;
        let phone = connected(&d, id).await;
        assert!(phone.may_run());
        let url = served(routes(&d, &phone)).await;
        let mut events = open(&format!("{url}/api/desk/events")).await;
        next_text(&mut events, "snapshot").await;

        // Nothing answers.
        let mut client = d.store().pool().get().await.unwrap();
        let held = client.transaction().await.unwrap();
        held.batch_execute("LOCK TABLE desk_phones IN ACCESS EXCLUSIVE MODE")
            .await
            .unwrap();
        let asked = std::time::Instant::now();
        assert_eq!(phone.standing().await, Err(PhoneRefused::Unavailable));
        assert!(asked.elapsed() < Duration::from_secs(5));
        closes(events).await;
        assert!(!phone.may_run());
        held.rollback().await.unwrap();
        assert!(phone.standing().await.is_ok(), "read again");

        // Who its person is can't be told.
        let failing = Phone::connect(
            d.clone(),
            id,
            Arc::new(|_: &str| Err(eyre::eyre!("no answer"))),
        );
        assert_eq!(failing.await.err(), Some(PhoneRefused::Unavailable));
    })
    .await;
}

#[tokio::test]
async fn a_phone_starts_only_its_persons_own_sessions_with_their_approvals_asked() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let id = paired_phone(d.store(), PERSON, true).await.id;
        let app = routes(&d, &connected(&d, id).await);
        let start = |more: Value| {
            let mut start = json!({ "engine": "claude", "name": "s", "cwd": dir.path() });
            start
                .as_object_mut()
                .unwrap()
                .extend(more.as_object().unwrap().clone());
            start
        };
        for (more, why) in [
            (json!({ "boss": "local:desk" }), PhoneRefused::NotAllowed),
            (json!({ "id": Uuid::new_v4() }), PhoneRefused::NotAllowed),
            (json!({ "approveForMe": true }), PhoneRefused::NeedsFaceId),
        ] {
            let answer = send(&app, "POST", "/api/desk/sessions", start(more)).await;
            assert!(refused(why, &answer), "{answer:?}");
        }
        assert!(d.list().is_empty());
        let (status, s) = send(&app, "POST", "/api/desk/sessions", start(json!({}))).await;
        assert_eq!(status, StatusCode::OK, "{s}");
    })
    .await;
}

fn git(dir: &std::path::Path, args: &[&str]) {
    let done = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .status()
        .unwrap();
    assert!(done.success(), "git {args:?}");
}

/// Session `id`'s request `approval` as a phone is shown it, and its line.
async fn shown_of(
    d: &Desk,
    id: Uuid,
    approval: Uuid,
    ask: &str,
) -> (crate::shown_request::ShownRequest, String) {
    let shown = d.shown_on_phone(id, approval, ask.into()).await.unwrap();
    (shown.request.unwrap(), shown.ask)
}

#[tokio::test]
async fn a_phone_allows_only_what_desk_judges_safe_and_may_deny_anything() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let own = base.join("acme-web");
        std::fs::create_dir_all(&own).unwrap();
        git(&own, &["init", "-q", "-b", "main"]);
        let d = desk_showing(pool, dir.path()).await;
        let s = new_session(&d, &own).await;
        let id = paired_phone(d.store(), PERSON, true).await.id;
        let app = routes(&d, &connected(&d, id).await);
        let ask = |tool: &str, input: Value| {
            let (d, id) = (d.clone(), s.id);
            let body = json!({ "hook_event_name": "PermissionRequest", "tool_name": tool,
                "tool_input": input, "cwd": own });
            tokio::spawn(async move { post(&d, id, body).await })
        };
        let waiting = async || {
            for _ in 0..200 {
                if let Some(p) = d.view(s.id).unwrap().pending {
                    return format!("/api/desk/sessions/{}/approvals/{}", s.id, p.id);
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            panic!("never asked");
        };
        let behaved = |answer: Value| answer["hookSpecificOutput"]["decision"]["behavior"].clone();

        let read = || ask("Read", json!({ "file_path": own.join("README.md") }));
        let unjudged = read();
        let at = waiting().await;
        let answer = send(&app, "POST", &at, json!({ "decision": "allow" })).await;
        assert!(
            refused(PhoneRefused::NeedsFaceId, &answer),
            "nothing can judge it yet: {answer:?}"
        );
        assert_eq!(
            send(&app, "POST", &at, json!({ "decision": "deny" }))
                .await
                .0,
            StatusCode::OK
        );
        assert_eq!(behaved(unjudged.await.unwrap()), "deny");

        d.boss_bounds_with(crate::charge::Bounds {
            home: base.clone(),
            ..Default::default()
        });
        for (tool, input) in [
            ("Bash", json!({ "command": "git push origin main" })),
            ("Bash", json!({ "command": "git push --force origin HEAD" })),
            ("Bash", json!({ "command": "rm -rf ../acme-api" })),
            ("Bash", json!({ "command": "cat ~/.ssh/id_ed25519" })),
            ("mcp__books__payment_create", json!({ "amount": 10 })),
            ("Unheard", json!({})),
        ] {
            let asked = ask(tool, input.clone());
            let at = waiting().await;
            let approval = d.view(s.id).unwrap().pending.unwrap().id;
            let shown = shown_of(&d, s.id, approval, "").await.0;
            let allow = json!({ "decision": "allow", "revision": shown.revision });
            let answer = send(&app, "POST", &at, allow).await;
            assert!(
                refused(PhoneRefused::NeedsFaceId, &answer),
                "{tool} {input}: {answer:?}"
            );
            let all = send(
                &app,
                "POST",
                &at,
                json!({ "decision": "allow_for_session" }),
            )
            .await;
            assert!(refused(PhoneRefused::NeedsFaceId, &all), "{all:?}");
            let (status, _) = send(&app, "POST", &at, json!({ "decision": "deny" })).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(behaved(asked.await.unwrap()), "deny");
        }

        let safe = read();
        let at = waiting().await;
        let answer = send(&app, "POST", &at, json!({ "decision": "allow" })).await;
        assert_eq!(answer.0, StatusCode::OK, "{answer:?}");
        assert_eq!(behaved(safe.await.unwrap()), "allow");
        let (status, again) = send(&app, "POST", &at, json!({ "decision": "allow" })).await;
        assert_eq!(status, StatusCode::CONFLICT, "answered already: {again}");

        // Its one line leaves something out: allowed only by what was shown.
        let part = ask(
            "Read",
            json!({ "file_path": own.join("README.md"), "limit": 20 }),
        );
        let at = waiting().await;
        let allow = async |revision: Value| {
            let allow = json!({ "decision": "allow", "revision": revision });
            send(&app, "POST", &at, allow).await
        };
        let answer = allow(Value::Null).await;
        assert!(refused(PhoneRefused::NotShown, &answer), "{answer:?}");
        let answer = allow(json!("older")).await;
        assert!(refused(PhoneRefused::AskedAnew, &answer), "{answer:?}");
        let approval = d.view(s.id).unwrap().pending.unwrap().id;
        let (shown, ask_line) = shown_of(&d, s.id, approval, "Read README.md?").await;
        assert!(shown.whole);
        assert_eq!(ask_line, "Read README.md?");
        let answer = allow(json!(shown.revision)).await;
        assert_eq!(answer.0, StatusCode::OK, "{answer:?}");
        assert_eq!(behaved(part.await.unwrap()), "allow");

        let hidden = ask(
            "Bash",
            json!({ "command": "curl -H 'x: SECRET-abc123' example.com" }),
        );
        let at = waiting().await;
        let approval = d.view(s.id).unwrap().pending.unwrap().id;
        let (shown, ask_line) = shown_of(&d, s.id, approval, "Run curl -H 'x: SECR…?").await;
        assert_eq!((shown.hidden, shown.whole), (1, false));
        assert_eq!(ask_line, "Use Bash?");
        let allow = json!({ "decision": "allow", "revision": shown.revision });
        let answer = send(&app, "POST", &at, allow).await;
        assert!(refused(PhoneRefused::NotShown, &answer), "{answer:?}");
        let (status, _) = send(&app, "POST", &at, json!({ "decision": "deny" })).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(behaved(hidden.await.unwrap()), "deny");

        let asked = format!("/api/desk/sessions/{}/asked/allow", s.id);
        let answer = send(&app, "POST", &asked, json!({})).await;
        assert!(refused(PhoneRefused::NeedsFaceId, &answer), "{answer:?}");

        let dismissed = format!("/api/desk/sessions/{}/asked/dismiss", s.id);
        for (turn, reply) in [
            ("ship it", "Should I deploy it to staging?"),
            ("yes", "Should I erase the old records?"),
        ] {
            for hook in [
                json!({ "hook_event_name": "UserPromptSubmit", "prompt": turn }),
                json!({ "hook_event_name": "Stop", "last_assistant_message": reply }),
            ] {
                post(&d, s.id, hook).await;
            }
        }
        let asks = d.view(s.id).unwrap().asked;
        assert!(asks.is_some());
        let other = json!({ "need": format!("question:{}", Uuid::new_v4()) });
        let answer = send(&app, "POST", &dismissed, other).await;
        assert!(refused(PhoneRefused::AskedAnew, &answer), "{answer:?}");
        let (status, _) = send(&app, "POST", &dismissed, json!({ "need": "line:q1" })).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(d.view(s.id).unwrap().asked, asks);
    })
    .await;
}

#[tokio::test]
async fn a_phone_reads_its_sessions_with_their_secrets_hidden() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk_showing(pool, dir.path()).await;
        let s = new_session(&d, dir.path()).await;
        let id = paired_phone(d.store(), PERSON, true).await.id;
        let app = routes(&d, &connected(&d, id).await);
        let url = served(app.clone()).await;
        let mut events = open(&format!("{url}/api/desk/events")).await;
        next_text(&mut events, "snapshot").await;
        let asked = tokio::spawn({
            let (d, id) = (d.clone(), s.id);
            let input = json!({ "command": "deploy --password hunter2 --key SECRET-abc123" });
            let body = json!({ "hook_event_name": "PermissionRequest", "tool_name": "Bash",
                "tool_input": input });
            async move { post(&d, id, body).await }
        });
        let told = loop {
            let told = next_text(&mut events, "session").await;
            if !told["session"]["pending"].is_null() {
                break told["session"].clone();
            }
        };
        let (status, listed) = send(&app, "GET", "/api/desk/sessions", Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{listed}");
        let mut again = open(&format!("{url}/api/desk/events")).await;
        let snapshot = next_text(&mut again, "snapshot").await;
        for read in [&told, &listed[0], &snapshot["sessions"][0]] {
            assert_eq!(read["id"], json!(s.id));
            let detail = read["pending"]["detail"].as_str().unwrap();
            assert!(
                detail.starts_with("deploy --password [hidden] --key "),
                "{detail}"
            );
            let all = read.to_string();
            assert!(!all.contains("hunter2") && !all.contains("abc123"), "{all}");
        }
        let pending = d.listed().remove(0).view.pending.unwrap();
        assert!(
            pending.detail.contains("hunter2"),
            "Desk's own page is told it as it is"
        );
        let acts = |act: &str| format!("/api/desk/sessions/{}/{act}", s.id);
        let at = acts(&format!("approvals/{}", pending.id));
        let (status, denied) = send(&app, "POST", &at, json!({ "decision": "deny" })).await;
        assert_eq!(status, StatusCode::OK, "{denied}");
        assert_eq!(denied["id"], json!(s.id));
        asked.await.unwrap();

        let said = "Run it with --password hunter2";
        let prompt = json!({ "hook_event_name": "UserPromptSubmit", "prompt": said });
        post(&d, s.id, prompt).await;
        let (status, stopped) = send(&app, "POST", &acts("interrupt"), json!({})).await;
        assert_eq!(status, StatusCode::OK, "{stopped}");
        assert_eq!(stopped["lastPrompt"], "Run it with --password [hidden]");
        assert!(d
            .view(s.id)
            .unwrap()
            .last_prompt
            .unwrap()
            .contains("hunter2"));

        let line = json!({ "text": said });
        let (status, sent) = send(&app, "POST", &acts("line"), line).await;
        assert_eq!(status, StatusCode::CREATED, "{sent}");
        assert_eq!(sent["text"], said, "as it was written");
    })
    .await;
}
