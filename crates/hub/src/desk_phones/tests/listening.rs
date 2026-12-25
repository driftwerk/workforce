//! What a phone hears of its person's DM while the turns there are written
//! (`desk_phones::listen`).

use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use workforce_agent::runner::ProgressEvent;
use workforce_common::channels::desk::{
    DeliveryKind, DeskMark, DeskTurn, DeskTurnContext, TurnEnd,
};

use super::*;
use crate::boss::person::SPOKEN;
use crate::hub_core::live_turns::{relay, LiveTurn};
use crate::serve::TurnInbox;

const LISTEN: &str = "/api/desk/dm/scout/listen";
const BOSS: &str = "[oversight]\nenabled = true\n";

type Socket = WebSocketStream<DuplexStream>;

/// The next frame that isn't of `skipped` types.
async fn next(ws: &mut Socket) -> Value {
    loop {
        let frame = heard(ws).await.expect("the socket is open");
        if frame["type"] != "typing" {
            return frame;
        }
    }
}

/// The frames up to the first of type `last`, that one included.
async fn until(ws: &mut Socket, last: &str) -> Vec<Value> {
    let mut frames = Vec::new();
    loop {
        frames.push(next(ws).await);
        if frames.last().unwrap()["type"] == last {
            return frames;
        }
    }
}

/// What the hub closes the socket with, whatever it says first.
async fn closed(ws: &mut Socket) -> CloseCode {
    loop {
        let next = tokio::time::timeout(Duration::from_secs(15), ws.next()).await;
        match next.expect("closed in time") {
            Some(Ok(Ws::Close(Some(why)))) => return why.code,
            Some(Ok(Ws::Text(_))) => {}
            other => panic!("closed without saying why: {other:?}"),
        }
    }
}

async fn says(ws: &mut Socket, frame: Value) {
    ws.send(Ws::Text(frame.to_string().into())).await.unwrap();
}

impl Hub {
    /// Phone `id` listening to Scout's DM, once it is told it does.
    async fn listening(&self, id: Uuid) -> Socket {
        let mut ws = self.opened(id, LISTEN).await;
        let connected = heard(&mut ws).await.unwrap();
        assert_eq!(connected["type"], "connected");
        assert_eq!(connected["session_id"], self.sid());
        assert_eq!(connected["features"], json!([listen::FEATURE]));
        ws
    }

    fn scout(&self) -> Arc<AgentService> {
        self.phones.state.registry.get("scout").unwrap()
    }

    /// The session the person's DM with Scout is on.
    fn sid(&self) -> String {
        let sessions = &self.scout().sessions;
        let dm = sessions.get_or_create(DESK_CHANNEL, &self.person, "scout");
        dm.unwrap().id
    }

    fn broadcasts(&self, msg: BroadcastMessage) {
        let _ = self.phones.state.broadcast_tx.send(msg);
    }

    async fn app(&self, id: Uuid) -> Router {
        self.phones.router(&self.phones.connect(id).await.unwrap())
    }
}

/// A turn of the DM whose answer the test writes.
struct Writing {
    _turn: LiveTurn,
    inbox: TurnInbox,
    events: mpsc::Sender<ProgressEvent>,
}

impl Writing {
    async fn begins(hub: &Hub, sid: &str, turn_ref: Option<String>) -> Self {
        let desk = DeskTurnContext::new(
            DeskTurn::in_dm(),
            DESK_CHANNEL,
            None,
            false,
            turn_ref,
            "reply-1".into(),
        );
        let serves = SelfServe::answerable_if(false);
        let begun = hub
            .scout()
            .begin_live_turn_on(sid, serves, Some(&desk), None)
            .await;
        let (turn, inbox) = begun.unwrap();
        let (events, progress) = mpsc::channel(64);
        let (passes, relayed) = mpsc::channel(64);
        tokio::spawn(relay(progress, passes, turn.watch()));
        let tx = hub.phones.state.broadcast_tx.clone();
        let sid = sid.to_string();
        tokio::spawn(crate::gateway::forward_local_progress(
            relayed, tx, sid, false, None, None,
        ));
        Self {
            _turn: turn,
            inbox,
            events,
        }
    }

    async fn event(&self, event: ProgressEvent) {
        self.events.send(event).await.unwrap();
    }

    async fn writes(&self, text: &str) {
        let text = text.to_string();
        self.event(ProgressEvent::StreamDelta { text }).await;
    }
}

fn types(frames: &[Value]) -> Vec<&str> {
    frames.iter().map(|f| f["type"].as_str().unwrap()).collect()
}

/// What `frames` say of an answer, from its latest snapshot.
fn written(frames: &[Value]) -> String {
    frames
        .iter()
        .fold(String::new(), |said, f| match f["type"].as_str() {
            Some("turn_snapshot") => f["text"].as_str().unwrap().to_string(),
            Some("stream_delta") => said + f["content"].as_str().unwrap(),
            Some("message") if f["turn_ref"].is_string() => {
                f["content"].as_str().unwrap().to_string()
            }
            _ => said,
        })
}

/// What a phone says to an agent is answered in a turn it hears, named by
/// the id it gave the message, and the answer is kept as the turn said.
#[tokio::test(flavor = "multi_thread")]
async fn a_phone_hears_the_answer_to_what_it_said_and_which_message_it_is() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = hub_overseen(pool, dir.path(), BOSS).await;
        let phone = hub.paired(false).await;
        let mut ws = hub.listening(phone).await;
        let app = hub.app(phone).await;
        let id = Uuid::new_v4();
        let body = json!({ "id": id, "text": "Is it out?" });
        assert_eq!(ask(&app, "POST", SAY, body).await.0, StatusCode::OK);

        let frames = until(&mut ws, "turn_end").await;
        let asked = frames.iter().find(|f| f["type"] == "user_message").unwrap();
        assert_eq!(asked["content"], "Is it out?");
        assert!(asked["turn_ref"].is_null());
        assert_eq!(written(&frames), "Shipped.");
        let end = frames.last().unwrap();
        assert_eq!(end["answers"], json!([id]));
        for frame in frames.iter().filter(|f| f["type"] != "user_message") {
            assert_eq!(frame["turn_ref"], json!(id), "{frame}");
            assert_eq!(frame["session_id"], hub.sid());
        }
        let dm = hub.scout().sessions.get(&hub.sid()).unwrap().unwrap();
        let kept = dm.messages.last().unwrap();
        assert_eq!(kept.content, "Shipped.");
        assert_eq!(end["id"], json!(kept.id));
    })
    .await;
}

/// A turn that fails ends for the phone too, and what it failed with isn't
/// told.
#[tokio::test(flavor = "multi_thread")]
async fn a_turn_that_fails_ends_and_says_only_that_it_did() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = hub_overseen(pool, dir.path(), BOSS).await;
        let refused = wiremock::ResponseTemplate::new(400).set_body_string("no such /etc/model");
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .respond_with(refused)
            .with_priority(1)
            .mount(&hub._llm)
            .await;
        let phone = hub.paired(false).await;
        let mut ws = hub.listening(phone).await;
        let app = hub.app(phone).await;
        let id = Uuid::new_v4();
        let body = json!({ "id": id, "text": "Is it out?" });
        ask(&app, "POST", SAY, body).await;
        let frames = until(&mut ws, "turn_end").await;
        assert_eq!(frames.last().unwrap()["turn_ref"], json!(id));
        let told = json!(frames).to_string();
        assert!(!told.contains("/etc/model"), "{told}");
    })
    .await;
}

/// A phone that joins a turn is told how it stands and goes on from there,
/// with no part of a secret that was being written, and each message that
/// joins the turn is named as one it answers.
#[tokio::test(flavor = "multi_thread")]
async fn a_phone_joining_mid_turn_hears_it_from_the_start_and_what_joins_it() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = hub_overseen(pool, dir.path(), BOSS).await;
        let phone = hub.paired(true).await;
        let begun = Uuid::new_v4().to_string();
        let key = concat!("ghp_", "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghij1234");
        let mut turn = Writing::begins(&hub, &hub.sid(), Some(begun.clone())).await;
        turn.event(ProgressEvent::StreamStart).await;
        turn.writes(&format!("The build is green. Use {}", &key[..12]))
            .await;
        tokio::time::sleep(Duration::from_millis(100)).await;

        let mut ws = hub.listening(phone).await;
        let stands = next(&mut ws).await;
        assert_eq!(stands["type"], "turn_snapshot");
        assert_eq!(stands["text"], "The build is green. Use ");
        assert_eq!(stands["status"], "writing");
        assert_eq!(
            (&stands["turn_ref"], &stands["id"]),
            (&json!(begun), &json!("reply-1"))
        );
        assert_eq!(stands["answers"], json!([begun]));

        turn.writes(&key[12..]).await;
        turn.writes(" and ship").await;
        let more = next(&mut ws).await;
        assert_eq!(more["type"], "stream_delta");
        assert_eq!(more["content"], "[REDACTED GITHUB_PAT] and ");

        let app = hub.app(phone).await;
        let joins = Uuid::new_v4();
        let body = json!({ "id": joins, "text": "And the docs?", "spoken": true });
        let said = tokio::spawn(async move { ask(&app, "POST", SAY, body).await });
        let given = tokio::time::timeout(Duration::from_secs(10), turn.inbox.rx.recv()).await;
        assert!(given.unwrap().is_some());
        let stands = next(&mut ws).await;
        assert_eq!(stands["type"], "turn_snapshot");
        assert_eq!(stands["answers"], json!([begun, joins]));

        let mut back = hub.listening(phone).await;
        let stands = next(&mut back).await;
        assert_eq!(
            stands["answers"],
            json!([begun, joins]),
            "told again once back"
        );
        turn.event(ProgressEvent::StreamEnd).await;
        let rest = until(&mut back, "stream_end").await;
        assert_eq!(written(&rest), "ship");
        drop(turn);
        said.await.unwrap();
    })
    .await;
}

/// Only the DM is heard: no other conversation of anyone's, and nothing
/// addressed to someone.
#[tokio::test(flavor = "multi_thread")]
async fn a_phone_hears_no_other_conversation() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = hub_overseen(pool, dir.path(), BOSS).await;
        let phone = hub.paired(false).await;
        let mut ws = hub.listening(phone).await;
        let sessions = &hub.scout().sessions;
        for (channel, owner) in [
            (DESK_CHANNEL, "someone-else"),
            ("desk:thread:m1", hub.person.as_str()),
            ("slack", hub.person.as_str()),
        ] {
            let other = sessions.get_or_create(channel, owner, "scout").unwrap();
            hub.broadcasts(BroadcastMessage::new(other.id, "message", "not for it"));
        }
        let sid = hub.sid();
        hub.broadcasts(BroadcastMessage {
            target_identity: Some("someone-else".into()),
            ..BroadcastMessage::new(sid.clone(), "message", "not for it")
        });
        hub.broadcasts(BroadcastMessage::voice_announce(
            "car",
            &hub.person,
            "not for it",
        ));
        hub.broadcasts(BroadcastMessage::new(sid, "message", "for it"));
        assert_eq!(next(&mut ws).await["content"], "for it");
    })
    .await;
}

/// What a phone sends on the socket does nothing, bar being answered that
/// the hub is there.
#[tokio::test(flavor = "multi_thread")]
async fn nothing_a_phone_sends_while_it_listens_has_any_effect() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = hub_overseen(pool, dir.path(), BOSS).await;
        let phone = hub.paired(true).await;
        let mut ws = hub.listening(phone).await;
        let mut turn = Writing::begins(&hub, &hub.sid(), None).await;
        assert_eq!(next(&mut ws).await["type"], "turn_snapshot");
        for sent in [
            json!({ "type": "message", "content": "Merge it." }),
            json!({ "type": "cancel", "session_id": hub.sid() }),
            json!({ "type": "permission_response", "request_id": "r1", "approved": true }),
            json!("no frame"),
            json!({ "type": "ping" }),
        ] {
            says(&mut ws, sent).await;
        }
        let frames = until(&mut ws, "pong").await;
        assert!(types(&frames)
            .iter()
            .all(|t| ["turn_snapshot", "pong"].contains(t)));
        assert!(turn.inbox.rx.try_recv().is_err());
        assert!(!turn._turn.is_cancelled());
        assert!(hub.dm().is_empty());
        let _ = ws.send(Ws::Text("x".repeat(64 * 1024).into())).await;
        let next = tokio::time::timeout(Duration::from_secs(10), ws.next()).await;
        let closed = !matches!(next.unwrap(), Some(Ok(Ws::Text(_))));
        assert!(closed, "more than a phone sends");
    })
    .await;
}

/// Ends a phone's right to listen some way.
enum Ends {
    Removed,
    SwitchedOff,
    KeptFromAgent,
    Suspended,
}

#[tokio::test(flavor = "multi_thread")]
async fn a_phone_that_may_no_longer_listen_is_closed_on_mid_turn() {
    for ends in [
        Ends::Removed,
        Ends::SwitchedOff,
        Ends::KeptFromAgent,
        Ends::Suspended,
    ] {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            // No boss: a phone hears it only while it may run things.
            let hub = hub(pool, dir.path()).await;
            let phone = hub.paired(true).await;
            let mut ws = hub.listening(phone).await;
            let turn = Writing::begins(&hub, &hub.sid(), None).await;
            turn.event(ProgressEvent::StreamStart).await;
            turn.writes("It is ").await;
            assert_eq!(written(&until(&mut ws, "stream_delta").await), "It is ");
            match ends {
                Ends::Removed => {
                    let removed = hub.other.store().phone_remove(&hub.person, phone);
                    assert!(removed.await.unwrap());
                }
                Ends::SwitchedOff => hub.switches(phone, false).await,
                Ends::KeptFromAgent => hub.keep_from_scout(),
                Ends::Suspended => {
                    let people = hub.phones.state.identity_store.as_ref().unwrap();
                    let person = people.get_by_id(hub.person.parse().unwrap());
                    let mut person = person.unwrap().unwrap();
                    person.status = IdentityStatus::Suspended;
                    people.update(&person).unwrap();
                }
            }
            assert_eq!(closed(&mut ws).await, CloseCode::Policy);
        })
        .await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_phone_listens_only_to_agents_it_may_message() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = hub(pool, dir.path()).await;
        let refused = async |phone: Uuid, path: &str| {
            let app = hub.phones.router(&hub.phones.connect(phone).await.unwrap());
            let (ours, theirs) = tokio::io::duplex(64 * 1024);
            tokio::spawn(async move { axum::serve(Link(Some(ours)), app).await });
            let opened = tokio_tungstenite::client_async(format!("ws://phone{path}"), theirs);
            match opened.await {
                Err(tokio_tungstenite::tungstenite::Error::Http(answer)) => answer.status(),
                other => panic!("let in: {:?}", other.map(|_| ())),
            }
        };
        let limited = hub.paired(false).await;
        assert_eq!(refused(limited, LISTEN).await, StatusCode::FORBIDDEN);
        let phone = hub.paired(true).await;
        let none = "/api/desk/dm/none-such/listen";
        assert_eq!(refused(phone, none).await, StatusCode::NOT_FOUND);
        hub.keep_from_scout();
        assert_eq!(refused(phone, LISTEN).await, StatusCode::NOT_FOUND);
    })
    .await;
}

/// A phone that doesn't take what it is told misses some of it, is told to
/// read again, and is closed on in time once it may not listen.
#[tokio::test(flavor = "multi_thread")]
async fn a_slow_phone_is_told_it_missed_some_and_holds_nothing_open() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = hub_overseen(pool, dir.path(), BOSS).await;
        let phone = hub.paired(false).await;
        let mut slow = hub.listening(phone).await;
        let mut removed = hub.listening(phone).await;
        let line = "word ".repeat(200);
        for _ in 0..6_000 {
            hub.broadcasts(BroadcastMessage::new(hub.sid(), "message", line.clone()));
        }
        until(&mut slow, "resync").await;

        let gone = hub.other.store().phone_remove(&hub.person, phone);
        assert!(gone.await.unwrap());
        tokio::time::sleep(Duration::from_secs(3)).await;
        let mut left = 0;
        while let Ok(Some(Ok(Ws::Text(_)))) =
            tokio::time::timeout(Duration::from_secs(5), removed.next()).await
        {
            left += 1;
        }
        assert!(left < 200, "only what was on its way: {left}");
    })
    .await;
}

/// The DM going on in another session is followed: at once when no turn is
/// heard, and after the turn that is.
#[tokio::test(flavor = "multi_thread")]
async fn a_phone_follows_the_dm_into_its_next_session_after_the_turn_it_hears() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = hub_overseen(pool, dir.path(), BOSS).await;
        let phone = hub.paired(false).await;
        let first = hub.sid();
        let mut ws = hub.listening(phone).await;
        let turn = Writing::begins(&hub, &first, Some("asked".into())).await;
        turn.event(ProgressEvent::StreamStart).await;
        until(&mut ws, "stream_start").await;

        let fresh = hub
            .scout()
            .sessions
            .start_fresh(DESK_CHANNEL, &hub.person, "scout");
        let second = fresh.unwrap().id;
        assert_ne!(first, second);
        tokio::time::sleep(Duration::from_secs(3)).await;
        turn.writes("Done. ").await;
        turn.event(ProgressEvent::StreamEnd).await;
        let end = TurnEnd {
            turn_ref: Some("asked".into()),
            reply_id: None,
            command: false,
        };
        tokio::time::sleep(Duration::from_millis(200)).await;
        for sid in [&second, &first] {
            hub.broadcasts(BroadcastMessage::turn_end(sid.clone(), end.clone()));
        }
        let frames = until(&mut ws, "session_rollover").await;
        assert_eq!(
            types(&frames),
            ["stream_delta", "stream_end", "turn_end", "session_rollover"]
        );
        assert_eq!(frames.last().unwrap()["session_id"], json!(second));

        let fresh = hub
            .scout()
            .sessions
            .start_fresh(DESK_CHANNEL, &hub.person, "scout");
        let moved = until(&mut ws, "session_rollover").await;
        let third = fresh.unwrap().id;
        assert_eq!(moved.last().unwrap()["session_id"], json!(third));
        hub.broadcasts(BroadcastMessage::new(third, "message", "here"));
        assert_eq!(next(&mut ws).await["content"], "here");
    })
    .await;
}

/// A message spoken into a phone is answered to be heard, and the one typed
/// after it to be read.
#[tokio::test(flavor = "multi_thread")]
async fn a_classic_agents_turn_is_spoken_only_for_a_message_that_was() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = hub_overseen(pool, dir.path(), BOSS).await;
        let phone = hub.paired(false).await;
        let app = hub.app(phone).await;
        for (spoken, body) in [
            (
                true,
                json!({ "id": Uuid::new_v4(), "text": "Is it out?", "spoken": true }),
            ),
            (
                false,
                json!({ "id": Uuid::new_v4(), "text": "And the docs?" }),
            ),
        ] {
            assert_eq!(ask(&app, "POST", SAY, body).await.0, StatusCode::OK);
            let dm = hub.scout().sessions.get(&hub.sid()).unwrap().unwrap();
            assert_eq!(dm.is_voice_turn(), spoken);
            assert_eq!(dm.metadata["tts_provider"], "kokoro");
            assert!(!dm.is_dictated_turn());
        }
        let body = json!({ "id": Uuid::new_v4(), "text": "hi", "loud": true });
        let (status, _) = ask(&app, "POST", SAY, body).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    })
    .await;
}

fn row(id: &str, text: &str, mark: DeskMark) -> SessionMessage {
    SessionMessage {
        id: id.into(),
        role: MessageRole::Assistant,
        content: text.into(),
        tool_data: None,
        timestamp: chrono::Utc::now(),
        tokens: 0,
        external_id: None,
        attachments: None,
        trust_level: None,
        actor: None,
        desk: Some(mark),
    }
}

/// A boss that runs as one conversation: what it was told aloud is kept as
/// spoken, what it writes is a note, and what it tells the person says which
/// of their messages it answers and whether it is only a quick reply.
#[tokio::test(flavor = "multi_thread")]
async fn a_conversing_boss_is_heard_by_what_it_tells_and_which_message_that_answers() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = hub_conversing(pool, dir.path()).await;
        let (conversation, store) = hub.conversation().await;
        let phone = hub.paired(false).await;
        let app = hub.app(phone).await;
        let (spoken, typed) = (Uuid::new_v4(), Uuid::new_v4());
        for (id, body) in [
            (
                spoken,
                json!({ "id": spoken, "text": "Is it out?", "spoken": true }),
            ),
            (typed, json!({ "id": typed, "text": "And the docs?" })),
        ] {
            assert_eq!(ask(&app, "POST", SAY, body).await.0, StatusCode::OK);
            let mark = theirs_mark(Some(phone), &id.to_string());
            let dedupe = format!("dm:{mark}");
            let kept = store.noticed(conversation, &dedupe).await.unwrap().unwrap();
            assert_eq!(kept.notice.source == SPOKEN, id == spoken);
            let turn = store.begin_turn(conversation).await.unwrap();
            let turn = format!("{conversation}:{turn}");
            store.give(conversation, &[kept.seq], &turn).await.unwrap();
        }
        let latest = store
            .conversation(conversation)
            .await
            .unwrap()
            .unwrap()
            .latest_turn();
        let first = latest.replace(":2", ":1");
        assert_ne!(first, latest);

        let mut ws = hub.listening(phone).await;
        let sid = hub.sid();
        hub.broadcasts(BroadcastMessage::new(sid.clone(), "stream_start", ""));
        hub.broadcasts(BroadcastMessage::new(
            sid.clone(),
            "stream_delta",
            "I'll look. ",
        ));
        let frames = until(&mut ws, "stream_delta").await;
        assert_eq!(frames.last().unwrap()["speakable"], false);

        let scout = hub.scout();
        let mut dm = scout.sessions.get(&sid).unwrap().unwrap();
        let of = |turn: &str| DeskMark {
            turn: Some(turn.into()),
            ..Default::default()
        };
        let rows = [
            row(
                "m1",
                "On it.",
                DeskMark {
                    delivery: Some(DeliveryKind::QuickReply),
                    ..of(&first)
                },
            ),
            row(
                "m2",
                "It is out.",
                DeskMark {
                    told: true,
                    ..of(&first)
                },
            ),
            row(
                "m3",
                "In a thread.",
                DeskMark {
                    thread_of: Some("m1".into()),
                    ..of(&first)
                },
            ),
            row(
                "m4",
                "Looked.",
                DeskMark {
                    note: true,
                    ..of(&latest)
                },
            ),
            row(
                "m5",
                "Allow it?",
                DeskMark {
                    delivery: Some(DeliveryKind::Approval),
                    request_id: Some("r1".into()),
                    ..Default::default()
                },
            ),
        ];
        rows.iter().for_each(|row| dm.push_message(row.clone()));
        scout.sessions.save(&dm).unwrap();
        for row in &rows {
            hub.broadcasts(BroadcastMessage {
                id: Some(row.id.clone()),
                ..BroadcastMessage::new(sid.clone(), "message", "as it was pushed")
            });
        }
        let mut told = async || {
            let f = next(&mut ws).await;
            (
                f["id"].clone(),
                f["content"].clone(),
                f["kind"].clone(),
                f["speakable"].clone(),
                f["answers"].clone(),
                f["request_id"].clone(),
            )
        };
        let none = || Value::Null;
        assert_eq!(
            told().await,
            (
                json!("m1"),
                json!("On it."),
                json!("quick_reply"),
                json!(true),
                json!([spoken]),
                none()
            )
        );
        assert_eq!(
            told().await,
            (
                json!("m2"),
                json!("It is out."),
                none(),
                json!(true),
                json!([spoken]),
                none()
            )
        );
        assert_eq!(
            told().await,
            (
                json!("m4"),
                json!("Looked."),
                json!("note"),
                json!(false),
                json!([typed]),
                none()
            )
        );
        let asks = told().await;
        assert_eq!(
            (asks.0, asks.2, asks.5),
            (json!("m5"), json!("approval"), json!("r1"))
        );

        let since = chrono::Utc::now();
        hub.broadcasts(BroadcastMessage::turn_alive(
            sid.clone(),
            since,
            Some("m1".into()),
            None,
        ));
        hub.broadcasts(BroadcastMessage::turn_alive(sid.clone(), since, None, None));
        let alive = next(&mut ws).await;
        assert_eq!(
            (&alive["type"], &alive["answers"]),
            (&json!("turn_alive"), &json!([typed]))
        );
        let end = TurnEnd {
            turn_ref: None,
            reply_id: None,
            command: false,
        };
        hub.broadcasts(BroadcastMessage::turn_end(sid, end));
        assert_eq!(next(&mut ws).await["answers"], json!([typed]));
    })
    .await;
}

/// A phone's link says the computer has the route, and no other link does.
#[tokio::test(flavor = "multi_thread")]
async fn a_phone_is_offered_to_listen_on_its_link() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = hub(pool, dir.path()).await;
        let phone = hub.paired(false).await;
        let mut link = hub.linked(phone).await;
        let hello = heard(&mut link).await.unwrap();
        let offered = hello["features"].as_array().unwrap();
        assert!(offered.contains(&json!(listen::FEATURE)));
        let theirs = crate::gateway::desk_features(true);
        assert!(!theirs.iter().any(|f| f == listen::FEATURE));
    })
    .await;
}

/// With two copies of the hub, a phone on one hears the turn the other
/// runs, once and in order, joining it midway too.
#[tokio::test(flavor = "multi_thread")]
async fn a_phone_hears_a_turn_another_copy_of_the_hub_runs() {
    let Ok(url) = std::env::var("WORKFORCE_TEST_NATS_URL") else {
        return;
    };
    let nats = async_nats::connect(url).await.unwrap();
    with_test_pool(build_pool, |pool| async move {
        let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
        let person = Identity::new("Sam", IdentityRole::SystemAdmin);
        let copy = async |at: &tempfile::TempDir| {
            // The same agent, its conversations kept in the same place.
            let scout = agent(dirs[0].path(), "scout", "It went out at noon.").await;
            scout.0.set_nats(nats.clone());
            let desk = desk(pool.clone(), at.path()).await;
            let (on, stop) = (Some(nats.clone()), CancellationToken::new());
            let (person, pool) = (person.clone(), pool.clone());
            hub_of(scout, person, on, desk, pool, at.path(), BOSS, stop).await
        };
        let (runs, hears) = (copy(&dirs[0]).await, copy(&dirs[1]).await);
        let phone = runs.paired(false).await;
        let mut ws = hears.listening(phone).await;
        let app = runs.app(phone).await;
        let id = Uuid::new_v4();
        let body = json!({ "id": id, "text": "Is it out?" });
        assert_eq!(ask(&app, "POST", SAY, body).await.0, StatusCode::OK);
        let frames = until(&mut ws, "turn_end").await;
        assert_eq!(written(&frames), "It went out at noon.");
        let count = |of: &str| types(&frames).iter().filter(|t| **t == of).count();
        assert_eq!((count("user_message"), count("turn_end")), (1, 1));
        assert_eq!(frames.last().unwrap()["answers"], json!([id]));
        let kept = runs.scout().sessions.get(&runs.sid()).unwrap().unwrap();
        assert_eq!(
            frames.last().unwrap()["id"],
            json!(kept.messages.last().unwrap().id)
        );
    })
    .await;
}
