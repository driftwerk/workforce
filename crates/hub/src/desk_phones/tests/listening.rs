//! What a phone hears of its person's DM while the turns there are written
//! (`desk_phones::listen`).

use std::future::Future;

use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_util::task::AbortOnDropHandle;
use workforce_agent::runner::ProgressEvent;
use workforce_common::channels::desk::{
    DeliveryKind, DeskCard, DeskMark, DeskPlace, DeskPointer, DeskStep, DeskTurn, DeskTurnContext,
    TurnEnd,
};
use workforce_desk::crew::{Suggestion, SuggestionState};
use workforce_desk::phone_message_store::{Begun, MessageState};
use workforce_postgres::test_support::with_test_database;

use super::*;
use crate::boss::closing::{BossTurn, Closing};
use crate::boss::hands::HubHands;
use crate::boss::helpers;
use crate::boss::inbox::given_as;
use crate::boss::limit::Round;
use crate::boss::person::{Via, SPOKEN};
use crate::boss::runner::{Ended, Hands as _};
use crate::boss::store::{Conversation, NewNotice, Notice, NoticeState};
use crate::boss::turns_claim::TurnsClaim;
use crate::boss::work::asks::{self, TAKEN_BACK};
use crate::desk_crew::conversing::cards::put_card;
use crate::desk_crew::phone_said::turn_over;
use crate::desk_crew::tests::{agent_configured, eventually};
use crate::desk_surface::Stamp;
use crate::hub_core::live_turns::{relay, Applied, Control, Ending, LiveTurn};
use crate::serve::TurnInbox;
use crate::session_push::{self, SessionPush};
use crate::slack_manager::RESUME_PROMPT;
use crate::slack_reading::sending::{Draft, DraftState};
use crate::slack_reading::tell::{self, Done};

const LISTEN: &str = "/api/desk/dm/scout/listen";
const BOSS: &str = "[oversight]\nenabled = true\n";

type Socket = WebSocketStream<DuplexStream>;

/// The next frame of the DM: where the phone's own messages stand comes in
/// its own time, and is read by [`stands`].
async fn next(ws: &mut Socket) -> Value {
    loop {
        let frame = heard(ws).await.expect("the socket is open");
        if frame["type"] != "typing" && frame["type"] != "message_state" {
            return frame;
        }
    }
}

/// Reads on until message `id` stands as `state`: that frame, and the types
/// of those before it.
async fn stands(ws: &mut Socket, id: Uuid, state: &str) -> (Value, Vec<String>) {
    let mut before = Vec::new();
    loop {
        let frame = heard(ws).await.expect("the socket is open");
        let of_it = frame["type"] == "message_state" && frame["id"] == json!(id);
        if of_it && frame["state"] == state {
            return (frame, before);
        }
        let name = match of_it {
            true => frame["state"].as_str(),
            false => frame["type"].as_str(),
        };
        before.push(name.unwrap().to_string());
    }
}

/// Where message `id` stands, as it is next told.
async fn told(ws: &mut Socket, id: Uuid) -> Value {
    loop {
        let frame = heard(ws).await.expect("the socket is open");
        if frame["type"] == "message_state" && frame["id"] == json!(id) {
            return frame;
        }
    }
}

/// Reads on until message `id` is told as waiting and kept. It is sent
/// before its boss is given it, and may be told as waiting, not kept yet, in
/// between.
async fn waits_kept(ws: &mut Socket, id: Uuid) {
    loop {
        let frame = told(ws, id).await;
        assert_eq!(frame["state"], "waiting", "{frame}");
        if frame["kept"] == true {
            return;
        }
    }
}

/// Reads on until message `id`, told as kept before, stands as `state`: that
/// frame. It is kept in every frame until then.
async fn stands_kept(ws: &mut Socket, id: Uuid, state: &str) -> Value {
    loop {
        let frame = told(ws, id).await;
        assert_eq!(frame["kept"], true, "{frame}");
        if frame["state"] == state {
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
        self.asking(id, &[]).await.0
    }

    /// [`Self::listening`], asking after its messages `named`: where they
    /// and its others stand.
    async fn asking(&self, id: Uuid, named: &[Uuid]) -> (Socket, Value) {
        let named: Vec<String> = named.iter().map(Uuid::to_string).collect();
        let path = format!("{LISTEN}?messages={}", named.join(","));
        let mut ws = self.opened(id, &path).await;
        let mut connected = heard(&mut ws).await.unwrap();
        assert_eq!(connected["type"], "connected");
        assert_eq!(connected["session_id"], self.sid());
        assert_eq!(connected["features"], json!([listen::FEATURE]));
        (ws, connected["messages"].take())
    }

    /// Stops message `id`: whether it is, and where it stands.
    async fn stops(&self, app: &Router, id: Uuid) -> (bool, Value) {
        let (status, mut said) = ask(app, "POST", &stop_of(id), Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{said}");
        (said["stopped"].as_bool().unwrap(), said["message"].take())
    }

    /// Whether the DM with Scout holds message `id` of `phone`'s.
    fn holds(&self, phone: Uuid, id: Uuid) -> bool {
        let dm = self.scout().sessions.get(&self.sid()).unwrap();
        let mark = theirs_mark(Some(phone), &id.to_string());
        dm.is_some_and(|dm| {
            let held = |m: &SessionMessage| m.external_id.as_deref() == Some(mark.as_str());
            dm.messages.iter().any(held)
        })
    }

    /// Has Scout's model take its time over every answer.
    async fn thinks(&self) {
        let slow = wiremock::ResponseTemplate::new(200).set_delay(Duration::from_secs(60));
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .respond_with(slow)
            .with_priority(1)
            .mount(&self._llm)
            .await;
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

/// Runs `test` on a hub whose conversations are kept where other copies of it
/// reach them, with that database.
async fn with_shared_sessions<Fut: Future<Output = ()>>(
    test: impl FnOnce(Hub, PostgresPool) -> Fut,
) {
    with_test_database(|config| async move {
        let pool = build_pool(&config).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let shared = |c: &mut WorkforceConfig| {
            c.sessions.backend = "postgres".into();
            c.postgres = Some(config.clone());
        };
        let scout = agent_configured(dir.path(), "scout", "Shipped.", &[], shared).await;
        let desk = desk(pool.clone(), dir.path()).await;
        let person = Identity::new("Sam", IdentityRole::SystemAdmin);
        let (at, stop) = (pool.clone(), CancellationToken::new());
        let hub = hub_of(scout, person, None, desk, at, dir.path(), BOSS, stop).await;
        // Where a turn no one here asked for is shown.
        let shows = hub.phones.state.broadcast_tx.clone();
        session_push::install(SessionPush::new(None, shows));
        test(hub, pool).await;
    })
    .await;
}

impl Hub {
    /// Has the DM hold `messages`, by their phones and ids: the first's row.
    fn says_in_dm(&self, messages: &[(Uuid, Uuid)]) -> String {
        let sessions = &self.scout().sessions;
        let mut dm = sessions.get(&self.sid()).unwrap().unwrap();
        let rows = messages.iter().map(|(phone, id)| {
            let mark = theirs_mark(Some(*phone), &id.to_string());
            SessionMessage::user("Is it out?", Some(&mark), None, None)
        });
        let rows: Vec<_> = rows.collect();
        let first = rows[0].id.clone();
        rows.into_iter().for_each(|row| dm.push_message(row));
        sessions.save(&dm).unwrap();
        first
    }

    /// The turn on two messages of `phone`'s, the second having joined it,
    /// was another copy's that died minutes ago.
    async fn cut_short(&self, pool: &PostgresPool, phone: Uuid) -> [Uuid; 2] {
        let ids = [(); 2].map(|()| Uuid::new_v4());
        let store = self.other.store();
        for id in ids {
            store.phone_message_said(phone, "scout", id).await.unwrap();
            let begun = store.phone_message_begins("scout", (phone, id));
            assert!(matches!(begun.await.unwrap(), Begun::Now(_)));
            store
                .phone_message_kept("scout", (phone, id))
                .await
                .unwrap();
        }
        let first = self.says_in_dm(&ids.map(|id| (phone, id)));
        let sid: Uuid = self.sid().parse().unwrap();
        let client = pool.get().await.unwrap();
        let cut = "UPDATE sessions.sessions SET turn_instance = 'another', turn_message_id = $2, \
             turn_token = 'theirs', turn_started_at = now() - interval '5 minutes' WHERE id = $1";
        assert_eq!(client.execute(cut, &[&sid, &first]).await.unwrap(), 1);
        let long_ago = "UPDATE desk_phone_messages SET at = now() - interval '5 minutes'";
        client.execute(long_ago, &[]).await.unwrap();
        ids
    }

    /// Has the DM held for a turn of another copy of the hub's.
    async fn held_by_another(&self, pool: &PostgresPool) {
        let claims = "INSERT INTO sessions.turn_claims \
             (tenant_id, agent_id, session_id, owner_instance, claim_id, expires_at) \
             SELECT tenant_id, agent_id, id, 'another', 'theirs', now() + interval '1 hour' \
             FROM sessions.sessions WHERE id = $1";
        let sid: Uuid = self.sid().parse().unwrap();
        let client = pool.get().await.unwrap();
        assert_eq!(client.execute(claims, &[&sid]).await.unwrap(), 1);
    }

    /// Has the hub go on with the turns a restart cut.
    async fn goes_on(&self) {
        let state = &self.phones.state;
        let push = SessionPush::new(None, state.broadcast_tx.clone());
        let registry = Arc::clone(&state.registry);
        crate::slack_manager::resume_interrupted_tasks(registry, Vec::new(), push, None).await;
    }
}

/// Keeps for the boss of `conversation` that something said `text`: its seq.
async fn turn_ended(store: &dyn BossStore, conversation: Uuid, text: &str) -> i64 {
    let ended = NewNotice {
        conversation,
        kind: NoticeKind::TurnEnd,
        source: "desk".into(),
        about: None,
        dedupe: text.into(),
        text: text.into(),
        at: chrono::Utc::now(),
        digest: None,
    };
    store.record(&ended).await.unwrap().unwrap()
}

/// A turn of the DM whose answer the test writes.
struct Writing {
    _turn: LiveTurn,
    inbox: TurnInbox,
    events: mpsc::Sender<ProgressEvent>,
}

impl Writing {
    async fn begins(hub: &Hub, sid: &str, turn_ref: Option<String>) -> Self {
        Self::in_place(hub, sid, turn_ref, DeskTurn::in_dm(), None).await
    }

    /// A turn of the DM begun on the message kept under `opening`.
    async fn on(hub: &Hub, opening: &str) -> Self {
        Self::in_place(hub, &hub.sid(), None, DeskTurn::in_dm(), Some(opening)).await
    }

    async fn in_place(
        hub: &Hub,
        sid: &str,
        turn_ref: Option<String>,
        turn: DeskTurn,
        opening: Option<&str>,
    ) -> Self {
        let desk =
            DeskTurnContext::new(turn, DESK_CHANNEL, None, false, turn_ref, "reply-1".into());
        let serves = SelfServe::answerable_if(false);
        let begun = hub
            .scout()
            .begin_live_turn_on(sid, serves, Some(&desk), opening)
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
        let deltas = frames.iter().filter(|f| f["type"] == "stream_delta");
        assert!(deltas.clone().count() > 0 && deltas.clone().all(|f| f["answer"] == true));

        let (answered, before) = stands(&mut ws, id, "answered").await;
        assert!(before.is_empty(), "told as its turn ends: {before:?}");
        assert_eq!(answered["replies"], json!([kept.id]));
        let never = Uuid::new_v4();
        let (_, messages) = hub.asking(phone, &[id, never]).await;
        let at = |i: usize| {
            (
                &messages[i]["id"],
                &messages[i]["state"],
                &messages[i]["replies"],
            )
        };
        assert_eq!(at(0), (&json!(id), &json!("answered"), &json!([kept.id])));
        assert_eq!(at(1), (&json!(never), &json!("unknown"), &json!([])));
        assert_eq!(hub.stops(&app, id).await, (false, messages[0].clone()));
    })
    .await;
}

/// A message behind another's turn is told of as it waits, and once it is
/// stopped it is never said, nor when it is sent again.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_stopped_before_its_turn_is_never_answered() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = hub_overseen(pool, dir.path(), BOSS).await;
        let phone = hub.paired(false).await;
        let app = hub.app(phone).await;
        let mut ws = hub.listening(phone).await;
        let turn = Writing::begins(&hub, &hub.sid(), None).await;
        let id = Uuid::new_v4();
        let body = json!({ "id": id, "text": "Is it out?" });
        let (said, sent) = (app.clone(), body.clone());
        let said = tokio::spawn(async move { ask(&said, "POST", SAY, sent).await });
        let (waits, _) = stands(&mut ws, id, "waiting").await;
        assert_eq!(
            (&waits["kept"], &waits["by"]),
            (&json!(false), &Value::Null)
        );

        let (stopped, message) = hub.stops(&app, id).await;
        assert!(stopped && !turn._turn.is_cancelled());
        assert_eq!(
            (&message["state"], &message["by"]),
            (&json!("stopped"), &json!("person"))
        );
        stands(&mut ws, id, "stopped").await;
        assert!(hub.stops(&app, id).await.0, "stopped again is stopped");
        drop(turn);
        let stopped = (StatusCode::OK, json!({ "kept": false, "stopped": true }));
        assert_eq!(said.await.unwrap(), stopped);
        assert_eq!(ask(&app, "POST", SAY, body).await, stopped);

        let early = Uuid::new_v4();
        assert!(hub.stops(&app, early).await.0);
        let body = json!({ "id": early, "text": "And the docs?" });
        assert_eq!(ask(&app, "POST", SAY, body).await, stopped);
        assert!(!hub.holds(phone, id) && !hub.holds(phone, early));
    })
    .await;
}

/// A phone that may run things says into the turn running, unless that is a
/// thread's: its message waits then, and stopping it leaves that turn be.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_stopped_behind_a_turn_that_wouldnt_take_it_leaves_that_turn_running() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = hub_overseen(pool, dir.path(), BOSS).await;
        let phone = hub.paired(true).await;
        let app = hub.app(phone).await;
        let thread = DeskTurn {
            place: DeskPlace::Dm {
                thread: Some("m1".into()),
            },
            ..DeskTurn::in_dm()
        };
        let mut turn = Writing::in_place(&hub, &hub.sid(), None, thread, None).await;
        for wait in [0, 5, 300] {
            let id = Uuid::new_v4();
            let (says, body) = (app.clone(), json!({ "id": id, "text": "Is it out?" }));
            let said = tokio::spawn(async move { ask(&says, "POST", SAY, body).await });
            tokio::time::sleep(Duration::from_millis(wait)).await;
            assert!(hub.stops(&app, id).await.0);
            assert!(!turn._turn.is_cancelled());
            said.abort();
        }
        assert!(turn.inbox.rx.try_recv().is_err());
    })
    .await;
}

/// Stopping the message a turn answers stops that turn, and says so once it
/// has.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_stopped_in_its_turn_stops_the_turn() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = hub_overseen(pool, dir.path(), BOSS).await;
        hub.thinks().await;
        let phone = hub.paired(false).await;
        let app = hub.app(phone).await;
        let mut ws = hub.listening(phone).await;
        let id = Uuid::new_v4();
        let body = json!({ "id": id, "text": "Is it out?" });
        assert_eq!(ask(&app, "POST", SAY, body).await.0, StatusCode::OK);
        stands(&mut ws, id, "answering").await;
        let (stopped, message) = hub.stops(&app, id).await;
        assert!(stopped);
        assert_eq!(
            (&message["state"], &message["by"], &message["kept"]),
            (&json!("stopped"), &json!("person"), &json!(true))
        );
        let (_, before) = stands(&mut ws, id, "stopped").await;
        assert_eq!(before.last().unwrap(), "turn_end");
    })
    .await;
}

/// A message no copy of the hub has on its way any more is told as the
/// conversation has it: answered, failed, or never kept.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_a_hub_died_on_is_told_as_the_conversation_has_it() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = hub_overseen(pool.clone(), dir.path(), BOSS).await;
        let phone = hub.paired(false).await;
        let ids = [(); 8].map(|()| Uuid::new_v4());
        let [answered, crashed, later, both, joined, overtaken, unanswered, _] = ids;
        let store = hub.other.store();
        for id in ids {
            store.phone_message_said(phone, "scout", id).await.unwrap();
            let begun = store.phone_message_begins("scout", (phone, id));
            assert!(matches!(begun.await.unwrap(), Begun::Now(_)));
        }
        let scout = hub.scout();
        let mut dm = scout.sessions.get(&hub.sid()).unwrap().unwrap();
        let said = [
            (answered, Some("a1")),
            (crashed, None),
            (later, Some("a2")),
            (both, None),
            (joined, Some("a3")),
            (overtaken, None),
            (unanswered, None),
        ];
        for (id, answer) in said {
            let mark = theirs_mark(Some(phone), &id.to_string());
            dm.push_message(SessionMessage::user("Is it out?", Some(&mark), None, None));
            let beside = match id {
                _ if id == answered => Some((RESUME_PROMPT, None)),
                _ if id == overtaken => Some(("And the docs?", Some("a4"))),
                _ => None,
            };
            if let Some((said, _)) = beside {
                dm.push_message(SessionMessage::user(said, None, None, None));
            }
            if let Some(answer) = answer.or(beside.and_then(|(_, answer)| answer)) {
                let mut row = row(answer, "It is.", DeskMark::default());
                row.desk = None;
                dm.push_message(row);
            }
        }
        // A line no turn said answers nothing.
        let line = DeskMark {
            told: true,
            noticed: true,
            ..DeskMark::default()
        };
        dm.push_message(row("l1", "I was switched over.", line));
        scout.sessions.save(&dm).unwrap();
        let states = async || {
            let (_, messages) = hub.asking(phone, &[]).await;
            ids.map(|id| {
                let all = messages.as_array().unwrap();
                let of = all.iter().find(|m| m["id"] == json!(id)).unwrap();
                (
                    of["state"].as_str().unwrap().to_string(),
                    of["kept"].clone(),
                    of["replies"].clone(),
                )
            })
        };
        let on_its_way = || ("answering".to_string(), json!(false), json!([]));
        assert_eq!(states().await, [(); 8].map(|()| on_its_way()));
        let of = [(phone, later)];
        let ended = store.phone_messages_ended("scout", &of, MessageState::Answered, Some("a2"));
        ended.await.unwrap();

        let long_ago = "UPDATE desk_phone_messages SET at = now() - interval '5 minutes'";
        let ages = async || {
            let client = pool.get().await.unwrap();
            client.execute(long_ago, &[]).await.unwrap();
        };
        ages().await;
        let turn = Writing::begins(&hub, &hub.sid(), None).await;
        assert_eq!(states().await[7], on_its_way(), "while a turn runs");
        drop(turn);
        ages().await;
        let failed = |kept: bool| ("failed".to_string(), json!(kept), json!([]));
        let answered = |by: &str| ("answered".to_string(), json!(true), json!([by]));
        assert_eq!(
            states().await,
            [
                answered("a1"),
                failed(true),
                answered("a2"),
                answered("a3"),
                answered("a3"),
                failed(true),
                failed(true),
                failed(false)
            ]
        );
    })
    .await;
}

/// One reply answers messages said one after another. Told of the last of
/// them first, while a copy of the hub still says the others are on their way,
/// none of the others is taken for unanswered after.
#[tokio::test(flavor = "multi_thread")]
async fn messages_one_reply_answers_are_answered_whichever_is_read_first() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = hub_overseen(pool.clone(), dir.path(), BOSS).await;
        let phone = hub.paired(false).await;
        let ids = [(); 3].map(|()| Uuid::new_v4());
        let [first, second, last] = ids;
        let store = hub.other.store();
        let scout = hub.scout();
        let mut dm = scout.sessions.get(&hub.sid()).unwrap().unwrap();
        for id in ids {
            store.phone_message_said(phone, "scout", id).await.unwrap();
            let begun = store.phone_message_begins("scout", (phone, id));
            assert!(matches!(begun.await.unwrap(), Begun::Now(_)));
            let mark = theirs_mark(Some(phone), &id.to_string());
            dm.push_message(SessionMessage::user("Is it out?", Some(&mark), None, None));
        }
        let mut reply = row("a1", "It is.", DeskMark::default());
        reply.desk = None;
        dm.push_message(reply);
        scout.sessions.save(&dm).unwrap();
        let states = async || {
            let (_, messages) = hub.asking(phone, &ids).await;
            [0, 1, 2].map(|i| {
                let of = &messages[i];
                (of["state"].clone(), of["replies"].clone())
            })
        };
        // All but the last have just been said to be on their way.
        let client = pool.get().await.unwrap();
        let long_ago = "UPDATE desk_phone_messages SET at = now() - interval '5 minutes' \
             WHERE id = $1";
        client.execute(long_ago, &[&last]).await.unwrap();
        let answered = (json!("answered"), json!(["a1"]));
        assert_eq!(states().await[2], answered);
        let long_ago = "UPDATE desk_phone_messages SET at = now() - interval '5 minutes' \
             WHERE id = ANY($1)";
        client
            .execute(long_ago, &[&vec![first, second]])
            .await
            .unwrap();
        assert_eq!(states().await, [(); 3].map(|()| answered.clone()));
    })
    .await;
}

/// Where a message to a boss that runs as one conversation stands is as its
/// inbox has it, and what holds it back is said with whose doing it is.
#[tokio::test(flavor = "multi_thread")]
async fn a_conversing_bosss_messages_are_told_as_it_was_given_them() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = hub_conversing(pool, dir.path()).await;
        let (conversation, store) = hub.conversation().await;
        let phone = hub.paired(false).await;
        let app = hub.app(phone).await;
        let mut ws = hub.listening(phone).await;
        let says = async |text: &str| {
            let id = Uuid::new_v4();
            let body = json!({ "id": id, "text": text });
            assert_eq!(ask(&app, "POST", SAY, body).await.1["kept"], true);
            id
        };
        let seq = async |id: Uuid| {
            let dedupe = format!("dm:{}", theirs_mark(Some(phone), &id.to_string()));
            let kept = store.noticed(conversation, &dedupe).await.unwrap();
            kept.unwrap().seq
        };
        let first = says("Is it out?").await;
        waits_kept(&mut ws, first).await;
        for (why, by) in [(PauseWhy::Limit, "hub"), (PauseWhy::Stop, "person")] {
            store.pause(conversation, why, None).await.unwrap();
            let held = stands_kept(&mut ws, first, "held").await;
            assert_eq!(held["by"], by);
            assert!(!held["why"].as_str().unwrap().is_empty());
        }
        store.resume(conversation, &PauseWhy::ALL).await.unwrap();
        stands_kept(&mut ws, first, "waiting").await;

        let turn = store.begin_turn(conversation).await.unwrap();
        let turn = format!("{conversation}:{turn}");
        let given = [seq(first).await];
        store.give(conversation, &given, &turn).await.unwrap();
        stands_kept(&mut ws, first, "answering").await;
        let phones = hub.other.store();
        let of = [(phone, first)];
        let replied = phones.phone_messages_replied("scout", &of, "m1");
        replied.await.unwrap();
        store.settle(conversation, &turn).await.unwrap();
        let answered = stands_kept(&mut ws, first, "answered").await;
        assert_eq!(answered["replies"], json!(["m1"]));

        let second = says("And the docs?").await;
        let (stopped, message) = hub.stops(&app, second).await;
        assert!(stopped, "{message}");
        assert!(store.pending(conversation, 10).await.unwrap().is_empty());
        stands(&mut ws, second, "stopped").await;

        let third = says("And the notes?").await;
        let given = [seq(third).await];
        let turn = store.begin_turn(conversation).await.unwrap();
        let turn = format!("{conversation}:{turn}");
        store.give(conversation, &given, &turn).await.unwrap();
        let writing = Writing::on(&hub, &given_as(&turn)).await;
        let cut = writing._turn.cancel_token();
        let held = async {
            cut.cancelled().await;
            store.release(conversation, Some(&turn)).await.unwrap();
            store
                .pause(conversation, PauseWhy::Stop, None)
                .await
                .unwrap();
            drop(writing);
        };
        let ((stopped, message), ()) = tokio::join!(hub.stops(&app, third), held);
        assert!(stopped, "{message}");
    })
    .await;
}

/// A message left open at a switch is over for its phone once its person is
/// told of it. Sent again, it is heard, answered and told of under the id the
/// phone gave it, and one stopped before the switch stays stopped.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_left_at_a_switch_is_followed_by_the_id_its_phone_gave_it() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = hub_overseen(pool, dir.path(), CONVERSING).await;
        let (conversation, store) = hub.conversation().await;
        let state = &hub.phones.state;
        let (scout, bosses) = (hub.scout(), state.boss.as_ref().unwrap().clone());
        let held = eventually("its turns held off", async || {
            TurnsClaim::take(&bosses, &scout.sessions, conversation).unwrap()
        })
        .await;
        let phone = hub.paired(false).await;
        let app = hub.app(phone).await;
        let [left, stopped] = [(); 2].map(|()| Uuid::new_v4());
        let says = async |id: Uuid| {
            let body = json!({ "id": id, "text": "Is it out?" });
            ask(&app, "POST", SAY, body).await
        };
        for id in [left, stopped] {
            assert_eq!(says(id).await.1["kept"], true);
        }
        assert!(hub.stops(&app, stopped).await.0);

        write_config(&scout, BOSS);
        held.release().await;
        let crew = crate::desk_crew::for_state(state).unwrap();
        let hands = HubHands::new(&crew, bosses);
        let dedupe = Via::Desk.dedupe(&theirs_mark(Some(phone), &left.to_string()));
        eventually("its person told", async || {
            hands.ready().await;
            let words = store.noticed(conversation, &dedupe).await.unwrap();
            (words.unwrap().state == NoticeState::Done).then_some(())
        })
        .await;
        let mut ws = hub.listening(phone).await;
        let (_, messages) = hub.asking(phone, &[left]).await;
        let of = |messages: &Value, id: Uuid| {
            let all = messages.as_array().unwrap();
            assert_eq!(all.len(), 2, "each once: {messages}");
            let of = all.iter().find(|m| m["id"] == json!(id));
            of.expect("by the id its phone gave it").clone()
        };
        let over = of(&messages, left);
        assert_eq!(
            (&over["state"], &over["kept"], &over["by"]),
            (&json!("failed"), &json!(true), &json!("hub"))
        );

        let (status, said) = says(stopped).await;
        assert_eq!(
            (status, said),
            (StatusCode::OK, json!({ "kept": false, "stopped": true }))
        );
        for _ in 0..2 {
            assert_eq!(says(left).await.1["kept"], true);
        }
        let frames = until(&mut ws, "turn_end").await;
        let end = frames.last().unwrap();
        assert_eq!(
            (&end["turn_ref"], &end["answers"]),
            (&json!(left), &json!([left])),
            "{end}"
        );
        stands(&mut ws, left, "answered").await;
        let (_, messages) = hub.asking(phone, &[left]).await;
        let answered = of(&messages, left);
        assert_eq!(answered["state"], "answered");
        assert_eq!(answered["replies"], json!([end["id"]]));
        assert_eq!(hub.stops(&app, left).await, (false, answered));
    })
    .await;
}

/// The stop of a message that is slow to be stopped leaves alone the turn
/// newer words have started since, and one newer words have joined.
#[tokio::test(flavor = "multi_thread")]
async fn a_late_stop_never_cuts_the_turn_of_the_persons_newer_words() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = hub_overseen(pool, dir.path(), BOSS).await;
        let phone = hub.paired(true).await;
        let app = hub.app(phone).await;
        let store = hub.other.store();
        let mark = |id: Uuid| theirs_mark(Some(phone), &id.to_string());
        let answered = async |id: Uuid| {
            store.phone_message_said(phone, "scout", id).await.unwrap();
            let begun = store.phone_message_begins("scout", (phone, id));
            assert!(matches!(begun.await.unwrap(), Begun::Now(_)));
            Writing::on(&hub, &mark(id)).await
        };
        let stopping = |id: Uuid| {
            let app = app.clone();
            tokio::spawn(async move { ask(&app, "POST", &stop_of(id), Value::Null).await.1 })
        };
        let says = |id: Uuid| {
            let (app, body) = (app.clone(), json!({ "id": id, "text": "And the docs?" }));
            tokio::spawn(async move { ask(&app, "POST", SAY, body).await })
        };

        let [first, second] = [(); 2].map(|()| Uuid::new_v4());
        let slow = answered(first).await;
        let stop = stopping(first);
        slow._turn.cancel_token().cancelled().await;
        drop(slow);
        let next = answered(second).await;
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(!stop.is_finished() && !next._turn.is_cancelled());
        let of = [(phone, first)];
        let ended = store.phone_messages_ended("scout", &of, MessageState::Stopped, None);
        ended.await.unwrap();
        assert_eq!(stop.await.unwrap()["stopped"], true);
        assert!(!next._turn.is_cancelled());

        let joins = Uuid::new_v4();
        let _said = says(joins);
        let mut next = next;
        let taken = tokio::time::timeout(Duration::from_secs(10), next.inbox.rx.recv());
        assert!(taken.await.unwrap().is_some());
        let left = stopping(second).await.unwrap();
        assert_eq!(left["stopped"], false);
        assert_eq!(left["message"]["state"], "answering");
        assert!(!next._turn.is_cancelled());
        let stop = stopping(joins);
        next._turn.cancel_token().cancelled().await;
        let of = [(phone, second), (phone, joins)];
        let ended = store.phone_messages_ended("scout", &of, MessageState::Stopped, None);
        ended.await.unwrap();

        let last = Uuid::new_v4();
        let said = says(last);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            next.inbox.rx.try_recv().is_err(),
            "the cut turn takes no more"
        );
        drop(next);
        assert_eq!(stop.await.unwrap()["stopped"], true);
        assert!(said.await.unwrap().0.is_success());
        let mut ws = hub.listening(phone).await;
        let known = hub.asking(phone, &[last]).await.1;
        if known[0]["state"] != "answered" {
            stands(&mut ws, last, "answered").await;
        }
    })
    .await;
}

/// A stop goes on though the phone that asked for it hung up: a turn that
/// comes to the message then is stopped as it begins.
#[tokio::test(flavor = "multi_thread")]
async fn a_stop_is_seen_through_once_the_phone_that_asked_is_gone() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = hub_overseen(pool, dir.path(), BOSS).await;
        let phone = hub.paired(true).await;
        let app = hub.app(phone).await;
        let (store, id) = (hub.other.store(), Uuid::new_v4());
        store.phone_message_said(phone, "scout", id).await.unwrap();
        let begun = store.phone_message_begins("scout", (phone, id));
        assert!(matches!(begun.await.unwrap(), Begun::Now(_)));
        let stop = stop_of(id);
        let asked = ask(&app, "POST", &stop, Value::Null);
        let hung_up = tokio::time::timeout(Duration::from_millis(500), asked).await;
        assert!(hung_up.is_err());

        let mark = theirs_mark(Some(phone), &id.to_string());
        let turn = Writing::on(&hub, &mark).await;
        let cut = turn._turn.cancel_token();
        let cut = tokio::time::timeout(Duration::from_secs(5), cut.cancelled()).await;
        assert!(cut.is_ok());
    })
    .await;
}

/// A boss's turn is cut for a message only while no newer words of the
/// person's are in it, and one its runner took back is told as stopped.
#[tokio::test(flavor = "multi_thread")]
async fn the_stop_of_a_message_to_a_boss_never_cuts_a_turn_with_newer_words() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = hub_conversing(pool, dir.path()).await;
        let (conversation, store) = hub.conversation().await;
        let phone = hub.paired(false).await;
        let app = hub.app(phone).await;
        let says = async |text: &str| {
            let id = Uuid::new_v4();
            let body = json!({ "id": id, "text": text });
            assert_eq!(ask(&app, "POST", SAY, body).await.1["kept"], true);
            let dedupe = format!("dm:{}", theirs_mark(Some(phone), &id.to_string()));
            let kept = store.noticed(conversation, &dedupe).await.unwrap();
            (id, kept.unwrap().seq)
        };
        let turn = store.begin_turn(conversation).await.unwrap();
        let turn = format!("{conversation}:{turn}");
        let writing = Writing::on(&hub, &given_as(&turn)).await;
        let cut = writing._turn.cancel_token();

        let (first, seq) = says("Is it out?").await;
        store.give(conversation, &[seq], &turn).await.unwrap();
        let (newer, seq) = says("And the docs?").await;
        let log = writing._turn.heard_log();
        log.beside(crate::boss::inbox::heard_as(seq));
        let give = async {
            tokio::time::sleep(Duration::from_millis(500)).await;
            store.give(conversation, &[seq], &turn).await.unwrap();
        };
        let ((stopped, message), ()) = tokio::join!(hub.stops(&app, first), give);
        assert!(!stopped && !cut.is_cancelled());
        assert_eq!(message["state"], "answering");

        // What reached the turn meanwhile isn't theirs, as the inbox says
        // once it has it.
        let ended = turn_ended(store.as_ref(), conversation, "It ended.").await;
        log.beside(crate::boss::inbox::heard_as(ended));
        // Nor is what the hub tells a turn that runs long.
        log.beside(crate::boss::front::long_as(&turn));
        let dedupe = format!("dm:{}", theirs_mark(Some(phone), &newer.to_string()));
        let ends = async {
            tokio::time::sleep(Duration::from_millis(500)).await;
            assert!(!cut.is_cancelled());
            store.give(conversation, &[ended], &turn).await.unwrap();
            cut.cancelled().await;
            store.release(conversation, Some(&turn)).await.unwrap();
            let taken = store.take_back(conversation, &dedupe, TAKEN_BACK);
            assert!(taken.await.unwrap());
            drop(writing);
        };
        let both = async { tokio::join!(hub.stops(&app, newer), ends) };
        let both = tokio::time::timeout(Duration::from_secs(30), both).await;
        let ((stopped, message), ()) = both.expect("its turn is cut");
        assert!(stopped, "{message}");
        assert_eq!(message["state"], "stopped");
    })
    .await;
}

/// A message said again to a copy of the hub that isn't the one its turn runs
/// on stays that turn's: stopping it stops the turn.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_said_again_where_its_turn_isnt_is_still_that_turns() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = hub_overseen(pool, dir.path(), BOSS).await;
        let phone = hub.paired(false).await;
        let app = hub.app(phone).await;
        let (store, id) = (hub.other.store(), Uuid::new_v4());
        store.phone_message_said(phone, "scout", id).await.unwrap();
        let begun = store.phone_message_begins("scout", (phone, id));
        assert!(matches!(begun.await.unwrap(), Begun::Now(_)));
        let theirs = Writing::on(&hub, &theirs_mark(Some(phone), &id.to_string())).await;
        let again = tokio::spawn({
            let (app, body) = (app.clone(), json!({ "id": id, "text": "Is it out?" }));
            async move { ask(&app, "POST", SAY, body).await }
        });
        let answering = async || {
            let read = store.phone_messages(phone, "scout", &[id]).await.unwrap();
            assert_eq!(read[0].state, MessageState::Answering);
        };
        for _ in 0..15 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            answering().await;
        }
        hub.says_in_dm(&[(phone, id)]);
        store
            .phone_message_kept("scout", (phone, id))
            .await
            .unwrap();
        answering().await;
        let stops = async |id: Uuid, theirs: Writing| {
            let cut = theirs._turn.cancel_token();
            let ends = async {
                cut.cancelled().await;
                let of = [(phone, id)];
                let ended = store.phone_messages_ended("scout", &of, MessageState::Stopped, None);
                ended.await.unwrap();
                drop(theirs);
            };
            let both = async { tokio::join!(hub.stops(&app, id), ends) };
            let both = tokio::time::timeout(Duration::from_secs(30), both).await;
            let ((stopped, message), ()) = both.expect("its turn is cut");
            assert!(stopped, "{message}");
        };
        stops(id, theirs).await;
        assert_eq!(again.await.unwrap().0, StatusCode::OK);
        let dm = hub.scout().sessions.get(&hub.sid()).unwrap().unwrap();
        assert_eq!(dm.messages.len(), 1, "it is said once, and never answered");

        // One the DM holds is a turn's, before that is said to have it.
        let next = Uuid::new_v4();
        store
            .phone_message_said(phone, "scout", next)
            .await
            .unwrap();
        store
            .phone_message_kept("scout", (phone, next))
            .await
            .unwrap();
        let theirs = Writing::on(&hub, &theirs_mark(Some(phone), &next.to_string())).await;
        stops(next, theirs).await;
    })
    .await;
}

/// A message another copy of the hub had wait again, once a turn here was to
/// have it, is that turn's: it says so, and stopping it cuts it, as it is cut
/// for one stopped in between.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_had_wait_again_elsewhere_is_the_turns_that_has_it() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = hub_overseen(pool.clone(), dir.path(), BOSS).await;
        hub.thinks().await;
        let store = hub.other.store();
        // As its turn begins, the other copy has it `state` once.
        let elsewhere = async |state: &str| {
            let client = pool.get().await.unwrap();
            let sql = format!(
                "CREATE OR REPLACE FUNCTION elsewhere() RETURNS trigger LANGUAGE plpgsql AS \
                 $$ BEGIN NEW.state := '{state}'; RETURN NEW; END $$; \
                 CREATE OR REPLACE TRIGGER elsewhere BEFORE UPDATE ON desk_phone_messages \
                 FOR EACH ROW WHEN (OLD.at = OLD.said_at AND NEW.state = 'answering') \
                 EXECUTE FUNCTION elsewhere()"
            );
            client.batch_execute(&sql).await.unwrap();
        };
        let says = |app: &Router, id: Uuid| {
            let (app, body) = (app.clone(), json!({ "id": id, "text": "Is it out?" }));
            tokio::spawn(async move { ask(&app, "POST", SAY, body).await })
        };
        let becomes = async |phone: Uuid, id: Uuid, state: MessageState| {
            eventually("where it stands", async || {
                let read = store.phone_messages(phone, "scout", &[id]).await.unwrap();
                read.iter()
                    .any(|m| m.id == id && m.state == state)
                    .then_some(())
            })
            .await;
        };
        let free = async || {
            eventually("no turn of the DM", async || {
                let asked = hub
                    .scout()
                    .live_turns
                    .apply(&hub.sid(), Control::Snapshot)
                    .await;
                (asked == Applied::NotLive).then_some(())
            })
            .await;
        };

        let phone = hub.paired(false).await;
        let app = hub.app(phone).await;
        elsewhere("waiting").await;
        let own = Uuid::new_v4();
        assert_eq!(says(&app, own).await.unwrap().1["kept"], true);
        becomes(phone, own, MessageState::Answering).await;
        assert!(hub.stops(&app, own).await.0);
        free().await;

        elsewhere("stopped").await;
        let stopped = Uuid::new_v4();
        says(&app, stopped).await.unwrap();
        free().await;
        becomes(phone, stopped, MessageState::Stopped).await;

        elsewhere("waiting").await;
        let phone = hub.paired(true).await;
        let app = hub.app(phone).await;
        let (turn, joins) = (
            Writing::begins(&hub, &hub.sid(), None).await,
            Uuid::new_v4(),
        );
        let said = says(&app, joins);
        becomes(phone, joins, MessageState::Answering).await;
        let cut = turn._turn.cancel_token();
        let ends = async {
            cut.cancelled().await;
            let of = [(phone, joins)];
            let ended = store.phone_messages_ended("scout", &of, MessageState::Stopped, None);
            ended.await.unwrap();
            drop(turn);
        };
        let both = async { tokio::join!(hub.stops(&app, joins), ends) };
        let both = tokio::time::timeout(Duration::from_secs(30), both).await;
        assert!(both.expect("its turn is cut").0 .0);
        said.await.unwrap();
    })
    .await;
}

/// Of the messages that joined a turn, those it read have its answer, as do
/// those it was begun with, and the others wait for a turn again.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_a_turn_never_read_waits_again_once_that_has_answered() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = hub_overseen(pool, dir.path(), BOSS).await;
        let phone = hub.paired(true).await;
        let (store, scout) = (hub.other.store(), hub.scout());
        let ids = [(); 4].map(|()| Uuid::new_v4());
        let marks = ids.map(|id| theirs_mark(Some(phone), &id.to_string()));
        let mut begun = Vec::new();
        for id in ids {
            store.phone_message_said(phone, "scout", id).await.unwrap();
            let begins = store.phone_message_begins("scout", (phone, id));
            begun.push(begins.await.unwrap().known_by());
        }
        assert!(begun.iter().all(Option::is_some));
        let turn = Writing::begins(&hub, &hub.sid(), None).await;
        let [with, read, unread, refused] = &marks;
        turn._turn.heard_log().begin_with(vec![Some(with.clone())]);
        for mark in [read, unread, refused] {
            let said = InjectedMessage::UserMessage {
                text: "And the docs?".into(),
                user: hub.person.clone(),
                external_id: Some(mark.clone()),
            };
            let sid = hub.sid();
            let joined = scout.live_turns.apply(&sid, Control::Inject(said));
            assert_eq!(joined.await, Applied::Injected);
        }
        turn._turn.heard_log().judged(refused, false);
        let joined = turn._turn.asked_as().unwrap().1;
        assert!(!joined.contains(refused), "it isn't among what joined it");
        let result = crate::boss::closing::tests::result("It is.", &[read]);
        turn_over(&scout, &turn._turn, &Ending::Finished(Ok(Box::new(result)))).await;
        // Said only now that the turn had it.
        let late = store.phone_message_has_turn("scout", (phone, ids[2]), begun[2], false);
        assert_eq!(late.await.unwrap(), None);
        let kept = store.phone_messages(phone, "scout", &ids).await.unwrap();
        let state = |id: Uuid| {
            let of = kept.iter().find(|m| m.id == id).unwrap();
            (of.state, of.replies.len())
        };
        assert_eq!(
            ids.map(state),
            [
                (MessageState::Answered, 1),
                (MessageState::Answered, 1),
                (MessageState::Waiting, 0),
                (MessageState::Waiting, 0)
            ]
        );
    })
    .await;
}

/// A message a turn may not have waits again however that turn ends, while
/// one that joined it failed with it.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_a_turn_may_not_have_waits_again_though_the_turn_failed() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = hub_overseen(pool, dir.path(), BOSS).await;
        let phone = hub.paired(true).await;
        let (store, scout) = (hub.other.store(), hub.scout());
        let turn = Writing::begins(&hub, &hub.sid(), None).await;
        let log = turn._turn.heard_log();
        let ids = [(); 2].map(|()| Uuid::new_v4());
        let [joined, refused] = ids.map(|id| theirs_mark(Some(phone), &id.to_string()));
        for (id, mark) in ids.into_iter().zip([&joined, &refused]) {
            store.phone_message_said(phone, "scout", id).await.unwrap();
            let begins = store.phone_message_begins("scout", (phone, id));
            begins.await.unwrap();
            log.beside(mark.clone());
        }
        log.judged(&refused, false);
        let failed = Ending::Failed("the run broke".into());
        turn_over(&scout, &turn._turn, &failed).await;
        let kept = store.phone_messages(phone, "scout", &ids).await.unwrap();
        let state = |id: Uuid| kept.iter().find(|m| m.id == id).unwrap().state;
        assert_eq!(
            ids.map(state),
            [MessageState::Failed, MessageState::Waiting]
        );
    })
    .await;
}

/// A turn a restart cut stands as on its way until a copy of the hub goes on
/// with it, and is then the one its messages are heard and answered in.
#[tokio::test(flavor = "multi_thread")]
async fn a_turn_a_restart_cut_goes_on_as_that_of_its_messages() {
    with_shared_sessions(|hub, pool| async move {
        let phone = hub.paired(true).await;
        let ids = hub.cut_short(&pool, phone).await;
        let (mut ws, messages) = hub.asking(phone, &ids).await;
        for of in messages.as_array().unwrap() {
            assert_eq!(of["state"], "answering", "{of}");
        }
        hub.goes_on().await;
        let frames = until(&mut ws, "turn_end").await;
        assert_eq!(written(&frames), "Shipped.");
        let end = frames.last().unwrap();
        assert_eq!(end["answers"], json!(ids));
        assert_eq!(end["turn_ref"], json!(ids[0]));
        for id in ids {
            let (answered, _) = stands(&mut ws, id, "answered").await;
            assert_eq!(answered["replies"], json!([end["id"]]));
        }

        hub.thinks().await;
        let app = hub.app(phone).await;
        let [first, joined] = hub.cut_short(&pool, phone).await;
        hub.goes_on().await;
        while !hub.scout().live_turns.running(&hub.sid()) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let (stopped, message) = hub.stops(&app, first).await;
        assert!(!stopped, "newer words are in it: {message}");
        assert!(hub.stops(&app, joined).await.0);
        let (stopped, message) = hub.stops(&app, first).await;
        assert!(stopped, "it was theirs as well: {message}");
        assert!(!hub.scout().live_turns.running(&hub.sid()));
    })
    .await;
}

/// Stopped before a copy of the hub goes on with it, a turn a restart cut is
/// gone on with by none, though the copy that ran it left its claim.
#[tokio::test(flavor = "multi_thread")]
async fn a_turn_a_restart_cut_is_stopped_before_it_goes_on() {
    with_shared_sessions(|hub, pool| async move {
        let phone = hub.paired(true).await;
        let app = hub.app(phone).await;
        let [first, joined] = hub.cut_short(&pool, phone).await;
        hub.held_by_another(&pool).await;
        let gone = "INSERT INTO sessions.instance_heartbeats (instance_id, last_seen) \
             VALUES ('another', now() - interval '10 minutes')";
        let client = pool.get().await.unwrap();
        client.execute(gone, &[]).await.unwrap();
        drop(client);
        let (stopped, message) = hub.stops(&app, first).await;
        assert!(!stopped);
        assert_eq!(message["state"], "answering");
        let (stopped, message) = hub.stops(&app, joined).await;
        assert!(stopped, "{message}");
        assert!(hub.stops(&app, first).await.0);
        let scout = hub.scout();
        assert!(scout.sessions.interrupted_turns().unwrap().is_empty());
        hub.goes_on().await;
        tokio::time::sleep(Duration::from_secs(1)).await;
        let dm = scout.sessions.get(&hub.sid()).unwrap().unwrap();
        let answered = |m: &SessionMessage| m.role == MessageRole::Assistant;
        assert!(!dm.messages.iter().any(answered));
    })
    .await;
}

/// A turn another copy of the hub has the DM for goes on being heard: that
/// this one couldn't have it for a message ends nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_that_waits_for_another_copys_turn_ends_no_turn() {
    with_shared_sessions(|hub, pool| async move {
        let phone = hub.paired(false).await;
        let app = hub.app(phone).await;
        let mut ws = hub.listening(phone).await;
        hub.held_by_another(&pool).await;
        let id = Uuid::new_v4();
        let body = json!({ "id": id, "text": "Is it out?" });
        let said = tokio::spawn(async move { ask(&app, "POST", SAY, body).await });
        let (_, mut before) = stands(&mut ws, id, "waiting").await;
        tokio::time::sleep(Duration::from_secs(3)).await;
        let lets_go = "DELETE FROM sessions.turn_claims WHERE claim_id = 'theirs'";
        let client = pool.get().await.unwrap();
        client.execute(lets_go, &[]).await.unwrap();
        before.extend(stands(&mut ws, id, "answered").await.1);
        assert_eq!(said.await.unwrap().0, StatusCode::OK);
        let ends = before.iter().filter(|t| *t == "turn_end").count();
        assert_eq!(ends, 1, "its own, once it had it: {before:?}");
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
        let (failed, _) = stands(&mut ws, id, "failed").await;
        assert_eq!(
            (&failed["by"], &failed["kept"], &failed["replies"]),
            (&json!("hub"), &json!(true), &json!([]))
        );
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
        let mut shown = hub.phones.state.broadcast_tx.subscribe();
        let mut turn = Writing::begins(&hub, &hub.sid(), Some(begun.clone())).await;
        turn.event(ProgressEvent::StreamStart).await;
        turn.writes(&format!("The build is green. Use {}", &key[..12]))
            .await;
        while shown.recv().await.unwrap().msg_type != "stream_delta" {}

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
        // The snapshot asked for as it connected may come as late as this.
        let closes = async {
            while let Some(Ok(frame)) = ws.next().await {
                match frame {
                    Ws::Close(_) => return,
                    Ws::Text(text) => {
                        let frame: Value = serde_json::from_str(&text).unwrap();
                        assert_eq!(frame["type"], "turn_snapshot", "more than a phone sends");
                    }
                    _ => {}
                }
            }
        };
        let closed = tokio::time::timeout(Duration::from_secs(10), closes).await;
        closed.expect("more than a phone sends closes it");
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
        let unread = format!("{LISTEN}?messages=m1");
        assert_eq!(refused(phone, &unread).await, StatusCode::BAD_REQUEST);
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
        let resynced = until(&mut slow, "resync").await;
        assert_eq!(resynced.last().unwrap()["messages"], json!([]));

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
        let mut frames = until(&mut ws, "stream_end").await;
        for sid in [&second, &first] {
            hub.broadcasts(BroadcastMessage::turn_end(sid.clone(), end.clone()));
        }
        frames.extend(until(&mut ws, "session_rollover").await);
        // How the turn stands, asked as the phone began to listen.
        frames.retain(|f| f["type"] != "turn_snapshot");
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
        for (spoken, body_text, body) in [
            (
                true,
                "Is it out?",
                json!({ "id": Uuid::new_v4(), "text": "Is it out?", "spoken": true }),
            ),
            (
                false,
                "And the docs?",
                json!({ "id": Uuid::new_v4(), "text": "And the docs?" }),
            ),
        ] {
            assert_eq!(ask(&app, "POST", SAY, body).await.0, StatusCode::OK);
            let dm = hub.scout().sessions.get(&hub.sid()).unwrap().unwrap();
            assert_eq!(dm.is_voice_turn(), spoken);
            let asked = body_text;
            let sent = eventually("the model asked", async || {
                let sent = hub._llm.received_requests().await?;
                sent.iter()
                    .map(|r| String::from_utf8_lossy(&r.body).into_owned())
                    .find(|b| b.contains(asked) && b.contains("\"stream\":true"))
            })
            .await;
            assert_eq!(sent.contains("[VOICE MODE ACTIVE"), spoken);
            assert_eq!(dm.metadata["tts_provider"], "kokoro");
            assert!(!dm.is_dictated_turn());
            let asked = dm.messages.iter().rev().find(|m| m.content == body_text);
            let origin = crate::message_origin::of_phone(spoken);
            assert_eq!(asked.and_then(|m| m.origin), Some(origin));
            assert!(
                sent.contains(&format!("came by: iphone, {}", origin.mode.as_str())),
                "the agent is told how it came"
            );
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
        origin: None,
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
            let origin = crate::message_origin::of_phone(id == spoken);
            let dm = hub.scout().sessions.get(&hub.sid()).unwrap().unwrap();
            let shown = dm
                .messages
                .iter()
                .find(|m| m.external_id.as_deref() == Some(mark.as_str()));
            assert_eq!(shown.and_then(|m| m.origin), Some(origin));
            let by = format!("the person, by iphone, {}", origin.mode.as_str());
            assert!(kept.notice.text.contains(&by), "{}", kept.notice.text);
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
        hub.broadcasts(BroadcastMessage::new(sid.clone(), "typing", ""));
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
        let elsewhere = Uuid::new_v4();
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
                    delivery: Some(DeliveryKind::Update),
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
            row(
                "m6",
                "The docs are out.",
                DeskMark {
                    delivery: Some(DeliveryKind::Update),
                    told: true,
                    in_reply_to: Some(elsewhere),
                    ..of(&format!("{}:1", Uuid::new_v4()))
                },
            ),
            row(
                "m7",
                "Two pull requests merged.",
                DeskMark {
                    delivery: Some(DeliveryKind::Update),
                    told: true,
                    said: Some("roundup".into()),
                    ..Default::default()
                },
            ),
            row(
                "m8",
                "The other one is out.",
                DeskMark {
                    delivery: Some(DeliveryKind::Update),
                    told: true,
                    ..of(&latest)
                },
            ),
        ];
        let phones = hub.other.store();
        phones
            .phone_messages_replied("scout", &[(phone, spoken)], "m2")
            .await
            .unwrap();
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
                f["answer"].clone(),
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
                none(),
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
                none(),
                json!(true)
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
                none(),
                none()
            )
        );
        let asks = told().await;
        assert_eq!(
            (asks.0, asks.2, asks.4, asks.5),
            (json!("m5"), json!("approval"), json!([typed]), json!("r1"))
        );
        // Under what the phone never said, as that says itself.
        let helped = told().await;
        assert_eq!(
            (helped.0, helped.2, helped.4, helped.6),
            (json!("m6"), none(), json!([elsewhere]), json!(true))
        );
        let roundup = told().await;
        assert_eq!(
            (roundup.0, roundup.2, roundup.3, roundup.4, roundup.6),
            (json!("m7"), json!("update"), json!(true), none(), none())
        );
        // Its turn is on what they typed, which it isn't kept as answering.
        let beside = told().await;
        assert_eq!(
            (beside.0, beside.4, beside.6),
            (json!("m8"), none(), none())
        );

        // The next turn has begun by the time this one's end is heard.
        let next_turn = store.begin_turn(conversation).await.unwrap();
        let next_turn = format!("{conversation}:{next_turn}");
        let site = Uuid::new_v4();
        let body = json!({ "id": site, "text": "And the site?" });
        assert_eq!(ask(&app, "POST", SAY, body).await.0, StatusCode::OK);
        let said = store.pending(conversation, 10).await.unwrap();
        let said: Vec<i64> = said.iter().map(|n| n.seq).collect();
        store.give(conversation, &said, &next_turn).await.unwrap();

        let since = chrono::Utc::now();
        hub.broadcasts(BroadcastMessage::turn_alive(
            sid.clone(),
            since,
            Some("m1".into()),
            None,
        ));
        hub.broadcasts(BroadcastMessage::turn_alive(sid.clone(), since, None, None));
        let alive = until(&mut ws, "turn_alive").await.pop().unwrap();
        assert_eq!(alive["answers"], json!([typed]));
        let end = TurnEnd {
            turn_ref: None,
            reply_id: None,
            command: false,
        };
        hub.broadcasts(BroadcastMessage::turn_end(sid.clone(), end));
        let ended = until(&mut ws, "turn_end").await.pop().unwrap();
        assert_eq!(ended["answers"], json!([typed]));

        let posts = async |id: &str, mark: DeskMark| {
            let mut dm = scout.sessions.get(&sid).unwrap().unwrap();
            dm.push_message(row(id, "Stretch.", mark));
            scout.sessions.save(&dm).unwrap();
            hub.broadcasts(BroadcastMessage {
                id: Some(id.into()),
                ..BroadcastMessage::new(sid.clone(), "message", "as it was pushed")
            });
        };
        let of_kind = |kind: DeliveryKind, notify: Option<bool>| DeskMark {
            delivery: Some(kind),
            notify,
            ..Default::default()
        };
        // The next turn runs, though nothing of it was heard yet.
        posts("reminds", of_kind(DeliveryKind::Reminder, None)).await;
        let beside = until(&mut ws, "message").await.pop().unwrap();
        assert_eq!(
            (&beside["id"], &beside["speakable"], &beside["answers"]),
            (&json!("reminds"), &json!(true), &json!([site]))
        );

        // It is over, though its end was lost.
        hub.broadcasts(BroadcastMessage::new(sid.clone(), "typing", ""));
        hub.broadcasts(BroadcastMessage::new(sid.clone(), "stream_start", ""));
        until(&mut ws, "stream_start").await;
        store.settle(conversation, &next_turn).await.unwrap();
        let quiet = || of_kind(DeliveryKind::Notice, Some(false));
        let points = DeskMark {
            pointer: Some(DeskPointer {
                conversation: Uuid::new_v4().to_string(),
                updates: 1,
                item_id: None,
            }),
            ..quiet()
        };
        let talks = DeskMark {
            talk: Some(Uuid::new_v4()),
            ..quiet()
        };
        let drafts = DeskMark {
            draft: Some(Uuid::new_v4()),
            ..quiet()
        };
        let reports = DeskMark {
            said: Some("problem".into()),
            ..quiet()
        };
        let muted = |kind: DeliveryKind| DeskMark {
            said: Stamp::MUTED.said.map(str::to_string),
            ..of_kind(kind, Some(Stamp::MUTED.notify))
        };
        // Its words told again as the reply, a note is left with its steps
        // alone, and nothing is heard of it.
        let retold = DeskMark {
            note: true,
            retold: true,
            steps: vec![DeskStep::of("linear.issue_list", true, 5)],
            ..Default::default()
        };
        posts("retold", retold).await;
        for (id, mark, is_spoken) in [
            ("m9", of_kind(DeliveryKind::Reminder, None), true),
            // As the directives' card, an answer that didn't reach its boss
            // and what an agent sends with its messaging tool are kept.
            ("m10", of_kind(DeliveryKind::Notice, None), true),
            ("m11", of_kind(DeliveryKind::Notice, Some(true)), true),
            ("quiet", quiet(), false),
            ("points", points, true),
            ("talks", talks, true),
            ("drafts", drafts, true),
            ("reports", reports, true),
            ("muted", muted(DeliveryKind::Notice), false),
            ("muted-card", muted(DeliveryKind::Question), false),
            ("m13", of_kind(DeliveryKind::Approval, Some(false)), true),
            ("m14", of_kind(DeliveryKind::Plan, Some(false)), true),
            ("m15", of_kind(DeliveryKind::Question, Some(false)), true),
        ] {
            posts(id, mark).await;
            let alone = until(&mut ws, "message").await.pop().unwrap();
            assert_eq!(
                (&alone["id"], &alone["speakable"], alone.get("answers")),
                (&json!(id), &json!(is_spoken), None)
            );
        }

        // What a later turn comes back with, the person's pop-ups off.
        let phones = hub.other.store();
        phones
            .phone_messages_replied("scout", &[(phone, typed)], "m12")
            .await
            .unwrap();
        let later = DeskMark {
            told: true,
            said: Some("finished".into()),
            turn: Some(format!("{conversation}:99")),
            ..of_kind(DeliveryKind::Update, Some(false))
        };
        posts("m12", later).await;
        let back = until(&mut ws, "message").await.pop().unwrap();
        assert_eq!(
            (&back["id"], &back["speakable"], &back["answers"]),
            (&json!("m12"), &json!(true), &json!([typed]))
        );
    })
    .await;
}

/// What came of the person's Send on their agent's Slack draft is said to a
/// phone unless the message went.
#[tokio::test(flavor = "multi_thread")]
async fn a_slack_draft_that_wasnt_sent_or_may_not_have_been_is_said_aloud() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = hub(pool, dir.path()).await;
        let shows = hub.phones.state.broadcast_tx.clone();
        session_push::install(SessionPush::new(None, shows));
        let phone = hub.paired(true).await;
        let mut ws = hub.listening(phone).await;
        for (state, is_spoken) in [
            (DraftState::Held, true),
            (DraftState::Unsure, true),
            (DraftState::Sent, false),
        ] {
            let draft = Draft {
                person: hub.person.clone(),
                agent: "scout".into(),
                ..tell::tests::draft(state)
            };
            tell::told(&hub.phones.state, &draft, Done::Sent).await;
            let line = until(&mut ws, "message").await.pop().unwrap();
            assert_eq!(
                (&line["kind"], &line["speakable"]),
                (&json!("notice"), &json!(is_spoken)),
                "{line}"
            );
        }
    })
    .await;
}

/// What a helper answers, and what it puts before the person, is of what it
/// was asked, on the phone or on the computer, though the boss itself is on
/// another message from the phone by then.
#[tokio::test(flavor = "multi_thread")]
async fn what_a_helper_says_is_of_what_it_was_asked_whatever_its_boss_is_on() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = hub_conversing(pool, dir.path()).await;
        hub.gated().await;
        let shows = hub.phones.state.broadcast_tx.clone();
        session_push::install(SessionPush::new(None, shows));
        let (conversation, store) = hub.conversation().await;
        let phone = hub.paired(false).await;
        let app = hub.app(phone).await;
        let scout = hub.scout();
        let begins = async |mark: String| {
            let mark = format!("dm:{mark}");
            let kept = store.noticed(conversation, &mark).await;
            let kept = kept.unwrap().unwrap();
            store.begin_turn(conversation).await.unwrap();
            let main = store.conversation(conversation).await.unwrap().unwrap();
            let turn = main.latest_turn();
            store.give(conversation, &[kept.seq], &turn).await.unwrap();
            asks::track(store.as_ref(), &main, std::slice::from_ref(&kept))
                .await
                .unwrap();
            let asked = asks::ask_id(conversation, &kept.notice.dedupe);
            (main, store.item(asked).await.unwrap().unwrap())
        };
        let says = async |id: Uuid, text: &str| {
            let body = json!({ "id": id, "text": text });
            assert_eq!(ask(&app, "POST", SAY, body).await.0, StatusCode::OK);
            theirs_mark(Some(phone), &id.to_string())
        };

        let (from_phone, from_computer) = (Uuid::new_v4(), Uuid::new_v4());
        let mark = theirs_mark(None, &from_computer.to_string());
        let there = NewNotice {
            conversation,
            kind: NoticeKind::Person,
            source: "desk".into(),
            about: None,
            dedupe: format!("dm:{mark}"),
            text: "Why is the build slow?".into(),
            at: chrono::Utc::now(),
            digest: None,
        };
        store.record(&there).await.unwrap().unwrap();
        let marks = [mark, says(from_phone, "Why is the export slow?").await];
        let bosses = hub.phones.state.boss.as_ref().unwrap();
        let mut at_work = Vec::new();
        for (mark, id) in marks.into_iter().zip([from_computer, from_phone]) {
            let (main, asked) = begins(mark).await;
            let sessions = scout.sessions.as_ref();
            let started = helpers::start(bosses, sessions, &main, &asked, "", None, chrono_tz::UTC);
            let (helper, _) = started.await.unwrap();
            store
                .settle(conversation, &main.latest_turn())
                .await
                .unwrap();
            store.begin_turn(helper.id).await.unwrap();
            at_work.push((store.conversation(helper.id).await.unwrap().unwrap(), id));
        }
        let mark = says(Uuid::new_v4(), "Is it out?").await;
        begins(mark).await;
        let mut ws = hub.listening(phone).await;
        hub.broadcasts(BroadcastMessage::new(hub.sid(), "typing", ""));

        let dm = crate::boss::person::told_target(None);
        for (helper, id) in at_work {
            let card = Suggestion {
                id: Uuid::new_v4().to_string(),
                at: chrono::Utc::now(),
                text: "Add an index".into(),
                action: json!({ (crate::boss::tools::CONVERSATION): helper.id }),
                state: SuggestionState::Open,
                subject: None,
                agent_id: "scout".into(),
            };
            let phones = hub.other.store();
            phones.put_suggestion(&card).await.unwrap();
            let shown = DeskCard {
                id: card.id,
                text: card.text,
            };
            put_card(&scout, &helper, &dm, shown, None).await.unwrap();

            let answer = "It reads every row.";
            let tell = scout.tools.get("crew.tell_person").unwrap();
            let tell = tell.execute(json!({ "text": answer, "done": true }));
            let told = CURRENT_SESSION_ID.scope(helper.id.to_string(), tell).await;
            let told = told.unwrap();
            assert!(told.success, "{:?}", told.error);

            for (kind, is_answer) in [(json!("question"), Value::Null), (Value::Null, json!(true))]
            {
                let heard = next(&mut ws).await;
                assert_eq!(
                    (&heard["kind"], &heard["answer"], &heard["answers"]),
                    (&kind, &is_answer, &json!([id])),
                    "{heard}"
                );
            }
        }
    })
    .await;
}

/// A question a boss hands to a helper is answered by it: heard as the
/// answer, and nothing else the helper writes is. Stopped meanwhile, the
/// question isn't, and the phone is told why, or what holds the helper.
#[tokio::test(flavor = "multi_thread")]
async fn what_a_helper_answers_is_heard_as_the_answer_and_a_stop_leaves_it_be() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = hub_conversing(pool, dir.path()).await;
        hub.gated().await;
        let shows = hub.phones.state.broadcast_tx.clone();
        session_push::install(SessionPush::new(None, shows));
        let (conversation, store) = hub.conversation().await;
        let phone = hub.paired(false).await;
        let app = hub.app(phone).await;
        let id = Uuid::new_v4();
        let body = json!({ "id": id, "text": "Why is the export slow?", "spoken": true });
        assert_eq!(ask(&app, "POST", SAY, body).await.0, StatusCode::OK);

        store.begin_turn(conversation).await.unwrap();
        let main = store.conversation(conversation).await.unwrap().unwrap();
        let turn = main.latest_turn();
        let given = store.pending(conversation, 10).await.unwrap();
        store
            .give(conversation, &[given[0].seq], &turn)
            .await
            .unwrap();
        asks::track(store.as_ref(), &main, &given).await.unwrap();
        let asked = asks::ask_id(conversation, &given[0].notice.dedupe);
        let asked = store.item(asked).await.unwrap().unwrap();
        let scout = hub.scout();
        let bosses = hub.phones.state.boss.as_ref().unwrap();
        let sessions = scout.sessions.as_ref();
        let (helper, _) = helpers::start(bosses, sessions, &main, &asked, "", None, chrono_tz::UTC)
            .await
            .unwrap();
        store.settle(conversation, &turn).await.unwrap();
        store.begin_turn(helper.id).await.unwrap();

        store.pause(helper.id, PauseWhy::Stop, None).await.unwrap();
        for may_run in [true, false] {
            let phones = hub.other.store();
            phones
                .phone_change(&hub.person, phone, None, Some(may_run))
                .await
                .unwrap();
            let (stopped, message) = hub.stops(&app, id).await;
            assert!(!stopped, "{message}");
            assert_eq!(
                (&message["state"], &message["by"], &message["why"]),
                (
                    &json!("held"),
                    &json!("person"),
                    &json!("You stopped it. Resume it in Desk on your computer.")
                )
            );
            assert_eq!(message.get("helped"), None);
        }
        store.resume(helper.id, &[PauseWhy::Stop]).await.unwrap();

        let (mut ws, messages) = hub.asking(phone, &[]).await;
        let (stopped, message) = hub.stops(&app, id).await;
        assert!(!stopped, "{message}");
        for stands in [&messages[0], &message] {
            assert_eq!(
                (&stands["state"], &stands["why"]),
                (&json!("answering"), &json!("A helper is on it."))
            );
        }

        let beside =
            BroadcastMessage::new(helper.id.to_string(), "message", "Reading its queries.");
        hub.broadcasts(beside);
        // Asked in its thread on the computer, it says something of that too.
        let helper = store.conversation(helper.id).await.unwrap().unwrap();
        let row = helper.anchor().unwrap();
        let there = NewNotice {
            conversation: helper.id,
            dedupe: format!("thread:{row}:m1"),
            text: "How far is it?".into(),
            ..given[0].notice.clone()
        };
        let seq = store.record(&there).await.unwrap().unwrap();
        let mut words = store.pending(helper.id, 10).await.unwrap();
        words.retain(|n| n.seq == seq);
        let turn = helper.latest_turn();
        store.give(helper.id, &[seq], &turn).await.unwrap();
        asks::track(store.as_ref(), &helper, &words).await.unwrap();
        let tells = async |tell: Value| {
            let tool = scout.tools.get("crew.tell_person").unwrap();
            let tell = tool.execute(tell);
            let told = CURRENT_SESSION_ID.scope(helper.id.to_string(), tell).await;
            let told = told.unwrap();
            assert!(told.success, "{:?}", told.error);
        };
        tells(json!({ "text": "Half way." })).await;
        let heard = next(&mut ws).await;
        assert_eq!(
            (&heard["content"], &heard["answers"]),
            (&json!("Half way."), &json!([row]))
        );
        let answer = "It scans every row.";
        tells(json!({ "text": answer, "done": true, "ask": asked.id })).await;
        let heard = next(&mut ws).await;
        assert_eq!(
            (&heard["content"], &heard["answer"], &heard["answers"]),
            (&json!(answer), &json!(true), &json!([id]))
        );
        let (answered, _) = stands(&mut ws, id, "answered").await;
        assert_eq!(answered["replies"], json!([heard["id"]]));
        assert_eq!(answered["why"], Value::Null);
    })
    .await;
}

/// The person's words that wait for `conversation`, given to its next turn,
/// begun now.
async fn next_turn(store: &dyn BossStore, conversation: Uuid) -> (Conversation, Vec<Notice>) {
    store.begin_turn(conversation).await.unwrap();
    let main = store.conversation(conversation).await.unwrap().unwrap();
    let given = store.pending(conversation, 10).await.unwrap();
    let seqs: Vec<i64> = given.iter().map(|n| n.seq).collect();
    let turn = main.latest_turn();
    store.give(conversation, &seqs, &turn).await.unwrap();
    asks::track(store, &main, &given).await.unwrap();
    (main, given)
}

impl Hub {
    /// Runs `turn` of `main` on a round carrying `words`: how it closed.
    async fn runs(&self, main: &Conversation, turn: &Arc<BossTurn>, words: &str) -> Closing {
        let state = &self.phones.state;
        let crew = crate::desk_crew::for_state(state).unwrap();
        let hands = HubHands::new(&crew, state.boss.as_ref().unwrap().clone());
        let Round::Run(work) = hands.before_round(main).await.unwrap() else {
            panic!("nothing holds it");
        };
        let round = format!("{} {words}", crate::desk_surface::CHECK_IN);
        match hands.run(main, &round, turn, work).await {
            Ended::Kept { closing, .. } => closing,
            ended => panic!("{ended:?}"),
        }
    }
}

/// The words a boss ends a turn on what the person said with reach the phone
/// as one message, said aloud, that answers each of theirs, one an earlier
/// turn was given among them; as they were written they were a note to
/// itself, and the conversation shows them once.
#[tokio::test(flavor = "multi_thread")]
async fn the_words_a_boss_ends_a_turn_on_are_heard_once_as_the_answer_to_each_message() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = hub_conversing(pool, dir.path()).await;
        hub.gated().await;
        let shows = hub.phones.state.broadcast_tx.clone();
        session_push::install(SessionPush::new(None, shows));
        let (conversation, store) = hub.conversation().await;
        let phone = hub.paired(false).await;
        let app = hub.app(phone).await;
        let ids = [(); 2].map(|()| Uuid::new_v4());
        let mut heard = Vec::new();
        for id in ids {
            let body = json!({ "id": id, "text": "Is it out?", "spoken": true });
            assert_eq!(ask(&app, "POST", SAY, body).await.0, StatusCode::OK);
            heard.push(next_turn(store.as_ref(), conversation).await);
        }
        let (main, given) = heard.pop().unwrap();
        let (earlier, left) = heard.pop().unwrap();
        assert_ne!(earlier.latest_turn(), main.latest_turn());
        let mut ws = hub.listening(phone).await;

        let given: Vec<Notice> = left.into_iter().chain(given).collect();
        let turn = BossTurn::new(main.latest_turn(), &given);
        let closing = hub.runs(&main, &turn, "Is it out?").await;
        assert_eq!(closing, Closing::Answered);

        let frames = until(&mut ws, "turn_end").await;
        let spoken: Vec<&Value> = frames.iter().filter(|f| f["speakable"] == true).collect();
        let [reply] = spoken.as_slice() else {
            panic!("said once: {frames:?}");
        };
        assert_eq!(
            (&reply["type"], &reply["content"], &reply["answer"]),
            (&json!("message"), &json!("Shipped."), &json!(true))
        );
        assert_eq!(reply["answers"], json!(ids));
        let (_, read) = ask(&app, "GET", "/api/desk/conversations/scout", Value::Null).await;
        let shown = read["messages"].as_array().unwrap().iter();
        let shown: Vec<&Value> = shown
            .filter(|m| m["text"] == "Shipped.")
            .map(|m| &m["id"])
            .collect();
        assert_eq!(shown, [&reply["id"]], "{read}");
        let kept = hub.other.store();
        let kept = kept.phone_messages(phone, "scout", &ids).await.unwrap();
        assert_eq!(kept.len(), 2);
        for message in kept {
            assert_eq!(json!(message.replies), json!([reply["id"]]));
        }
    })
    .await;
}

/// Asked something from their phone, then something in a thread on their
/// computer, a boss ends its turn on an answer that goes to the thread: the
/// phone hears nothing of that, and at once a turn of its own answers it in
/// the DM, even once it was told that the boss is on it.
#[tokio::test(flavor = "multi_thread")]
async fn what_a_phone_asked_is_answered_in_the_dm_though_the_person_wrote_in_a_thread_since() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = hub_conversing(pool, dir.path()).await;
        hub.gated().await;
        let shows = hub.phones.state.broadcast_tx.clone();
        session_push::install(SessionPush::new(None, shows));
        let (conversation, store) = hub.conversation().await;
        let phone = hub.paired(false).await;
        let app = hub.app(phone).await;
        let id = Uuid::new_v4();
        let body = json!({ "id": id, "text": "Is it out?", "spoken": true });
        assert_eq!(ask(&app, "POST", SAY, body).await.0, StatusCode::OK);
        let there = NewNotice {
            conversation,
            kind: NoticeKind::Person,
            source: "desk".into(),
            about: None,
            dedupe: format!("thread:{}:m2", Uuid::new_v4()),
            text: "And the docs?".into(),
            at: chrono::Utc::now(),
            digest: None,
        };
        store.record(&there).await.unwrap().unwrap();
        let (main, given) = next_turn(store.as_ref(), conversation).await;
        let mut ws = hub.listening(phone).await;

        let on_it = json!({ "text": "On it.", "thread": "dm" });
        calls_tool_once(&hub._llm, "Is it out?", "crew_tell_person", on_it).await;
        let turn = BossTurn::new(main.latest_turn(), &given);
        let closing = hub.runs(&main, &turn, "Is it out?").await;
        let mark = theirs_mark(Some(phone), &id.to_string());
        let owed = vec![format!("dm:{mark}")];
        assert_eq!(closing, Closing::Unanswered(owed.clone()));
        let spoken = |frames: Vec<Value>| -> Vec<Value> {
            let spoken = frames.into_iter().filter(|f| f["speakable"] == true);
            spoken.collect()
        };
        let on_it = spoken(until(&mut ws, "turn_end").await);
        let heard: Vec<&Value> = on_it.iter().map(|f| &f["content"]).collect();
        assert_eq!(heard, ["On it."], "what went to the thread isn't its");

        store.begin_turn(conversation).await.unwrap();
        let main = store.conversation(conversation).await.unwrap().unwrap();
        let again = BossTurn::answering_for(main.latest_turn(), &turn, owed);
        let closing = hub.runs(&main, &again, "Answer them.").await;
        assert_eq!(closing, Closing::Answered);
        let answered = spoken(until(&mut ws, "turn_end").await);
        let [answer] = answered.as_slice() else {
            panic!("said once: {answered:?}");
        };
        assert_eq!(
            (&answer["content"], &answer["answer"], &answer["answers"]),
            (&json!("Shipped."), &json!(true), &json!([id]))
        );
        let kept = hub.other.store();
        let kept = kept.phone_messages(phone, "scout", &[id]).await.unwrap();
        assert_eq!(
            json!(kept[0].replies),
            json!([on_it[0]["id"], answer["id"]])
        );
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
        let runs = copy(&dirs[0]).await;
        // A copy reads which conversations there are as it starts.
        let sid = runs.sid();
        let hears = copy(&dirs[1]).await;
        assert_eq!(hears.sid(), sid);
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
        let (answered, before) = stands(&mut ws, id, "answered").await;
        assert!(before.is_empty(), "{before:?}");
        assert_eq!(answered["replies"], json!([frames.last().unwrap()["id"]]));

        // Stopped where it isn't waiting, it isn't said where it is.
        let turn = Writing::begins(&runs, &runs.sid(), None).await;
        let id = Uuid::new_v4();
        let body = json!({ "id": id, "text": "And the docs?" });
        let said = tokio::spawn(async move { ask(&app, "POST", SAY, body).await });
        stands(&mut ws, id, "waiting").await;
        let there = hears.app(phone).await;
        assert!(hears.stops(&there, id).await.0);
        drop(turn);
        assert_eq!(said.await.unwrap().1["stopped"], true);
        assert!(!runs.holds(phone, id));
    })
    .await;
}

/// What a boss on one copy of the hub tells its person reaches a phone on
/// another at once, as the answer to what they said.
#[tokio::test(flavor = "multi_thread")]
async fn a_bosss_answer_reaches_a_phone_on_another_copy_at_once() {
    let Ok(url) = std::env::var("WORKFORCE_TEST_NATS_URL") else {
        return;
    };
    let nats = async_nats::connect(url).await.unwrap();
    with_test_database(|config| async move {
        let pool = build_pool(&config).unwrap();
        let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
        let person = Identity::new("Sam", IdentityRole::SystemAdmin);
        let bosses = Arc::new(MemoryBossStore::default());
        let copy = async |at: &tempfile::TempDir| {
            // Each reads what the other says there.
            let shared = |c: &mut WorkforceConfig| {
                c.sessions.backend = "postgres".into();
                c.postgres = Some(config.clone());
            };
            let scout = agent_configured(at.path(), "scout", "ok", &[], shared).await;
            scout.0.set_nats(nats.clone());
            let desk = desk(pool.clone(), at.path()).await;
            let (on, stop) = (Some(nats.clone()), CancellationToken::new());
            stop.cancel();
            let (person, pool) = (person.clone(), pool.clone());
            let store: Arc<dyn BossStore> = Arc::clone(&bosses) as _;
            hub_with_store(
                scout,
                person,
                on,
                desk,
                pool,
                at.path(),
                CONVERSING,
                stop,
                store,
            )
            .await
        };
        let (runs, hears) = (copy(&dirs[0]).await, copy(&dirs[1]).await);
        let (conversation, store) = runs.conversation().await;
        assert_eq!(hears.sid(), conversation.to_string());
        let shows = |hub: &Hub| hub.phones.state.broadcast_tx.clone();
        session_push::install(SessionPush::new(Some(nats.clone()), shows(&runs)));
        let _relay = AbortOnDropHandle::new(session_push::spawn_relay(nats.clone(), shows(&hears)));
        let phone = runs.paired(false).await;
        let mut ws = hears.listening(phone).await;
        let app = runs.app(phone).await;
        let id = Uuid::new_v4();
        let body = json!({ "id": id, "text": "Is it out?", "spoken": true });
        assert_eq!(ask(&app, "POST", SAY, body).await.0, StatusCode::OK);
        let pending = store.pending(conversation, 10).await.unwrap();
        let turn = store.begin_turn(conversation).await.unwrap();
        let turn = format!("{conversation}:{turn}");
        store
            .give(conversation, &[pending[0].seq], &turn)
            .await
            .unwrap();

        let asked = std::time::Instant::now();
        let delivery = crate::desk_surface::Delivery::told("It is out.", Some(turn))
            .stamped(crate::desk_surface::Stamp::ANSWER);
        let target = crate::boss::person::told_target(None);
        let row = Uuid::new_v4().to_string();
        runs.other
            .store()
            .phone_messages_replied("scout", &[(phone, id)], &row)
            .await
            .unwrap();
        crate::desk_surface::deliver_as(&runs.scout(), &runs.person, &target, delivery, row)
            .await
            .unwrap();
        let told = until(&mut ws, "message").await.pop().unwrap();
        assert_eq!(
            (&told["answer"], &told["answers"], &told["content"]),
            (&json!(true), &json!([id]), &json!("It is out."))
        );
        assert!(asked.elapsed() < Duration::from_secs(1));
    })
    .await;
}
