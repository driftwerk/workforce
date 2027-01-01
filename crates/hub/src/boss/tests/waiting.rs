//! The person's words marked at a switch: one line about each, and no round.
//! Sent again, they are heard once.

use super::*;
use crate::boss::again_id;
use crate::boss::channels::{
    answered_key, answered_key_undated, event_of, retire, wrote_to_main, Event,
};
use crate::boss::conversation::{switched_off, HANDED_BACK};
use crate::boss::helpers::{ended, failed, on_row};
use crate::boss::person::{Via, UNKEPT};
use crate::boss::resent::{resent, Resent, RESENT, TOLD};
use crate::boss::runner::OWN_AGAIN_HEAD;
use crate::boss::store::{
    Holder, ItemKind, MemoryBossStore, Notice, NoticeState, PauseWhy, Unanswered, LEFT,
};
use crate::boss::turns_claim::TurnsClaim;
use crate::boss::work::asks;
use crate::desk_crew::deliver::theirs_mark;
use crate::turn_loop::kept_if::{kept_if, Look};
use crate::turn_loop::next_turn::{answer_left, NextTurn};
use crate::turn_loop::{sent_again_in, unanswered_question};
use crate::turn_prompt::{TURN_CONTEXT_FOOTER, TURN_CONTEXT_HEADER};
use workforce_common::channels::desk::{DeskMark, DeskTurn, DeskTurnContext};
use workforce_common::session::{MessageRole, SessionMessage, SessionStore};

const SAID: &str = "Use the Dublin bucket for the export.";
const FIRST: &str = "Rename the header first.";
const LATER: &str = "And add a footer.";
const CLASSIC: &str = "[oversight]\nenabled = true\nlevel = \"act\"\n";
/// What a line about words no round had says.
const NOT_HAD: &str = "before this reached me";
/// What a line about words a round had says.
const MAYBE: &str = "may have acted on it";

/// A notice of the person's `text`, sent as `id` in the DM of `c`.
fn persons(c: &Conversation, id: Uuid, text: &str) -> NewNotice {
    NewNotice {
        conversation: c.id,
        kind: NoticeKind::Person,
        source: "desk".into(),
        about: None,
        dedupe: Via::Desk.dedupe(&id.to_string()),
        text: crate::boss::notices::quoted_own(text, "the person"),
        at: Utc::now(),
        digest: None,
    }
}

/// `c`'s turns, held as a round of it holds them.
async fn unheard(hub: &Hub, c: &Conversation) -> TurnsClaim {
    eventually("the conversation's turns held off", async || {
        TurnsClaim::take(&hub.bosses, &hub.overseer.sessions, c.id).unwrap()
    })
    .await
}

/// The telling of `main`'s words held as a hub holds it: no line is kept
/// while this is.
async fn untold(hub: &Hub, main: &Conversation) -> TurnsClaim {
    eventually("the lines held off", async || {
        TurnsClaim::to_tell(&hub.bosses, &hub.overseer.sessions, main.id).unwrap()
    })
    .await
}

/// Records `notice` and then has the boss oversee as `to`, `c`'s turns held.
async fn left_waiting(hub: &Hub, c: &Conversation, notice: &NewNotice, to: &str) {
    let held = unheard(hub, c).await;
    hub.bosses.store.record(notice).await.unwrap().unwrap();
    write_config(&hub.overseer, to);
    held.release().await;
}

/// What heads the new notices in a round's input.
const NEW: &str = "[Notices since your last look, oldest first]";

/// Whether `content`, a message's, has `text` as something new to answer:
/// not in the hub's own context, nor among what a round is given again
/// before its new notices. A provider may join the two in one string.
fn asks_anew(content: &Value, text: &str) -> bool {
    let anew = |said: &str| {
        let asked = said
            .rsplit_once(TURN_CONTEXT_FOOTER)
            .map_or(said, |(_, asked)| asked);
        asked
            .split_once(NEW)
            .map_or(asked, |(_, new)| new)
            .contains(text)
    };
    match content {
        Value::String(said) => anew(said),
        Value::Array(blocks) => blocks.iter().any(|block| match block["text"].as_str() {
            Some(said) => anew(said),
            None => block.to_string().contains(text),
        }),
        other => other.to_string().contains(text),
    }
}

/// A message counts by what it asks, never by what it only quotes.
#[test]
fn only_what_is_new_is_asked_anew() {
    let block = |text: String| serde_json::json!({ "type": "text", "text": text });
    let quoted = format!("{TURN_CONTEXT_HEADER}\n\nThey said: {SAID}\n\n{TURN_CONTEXT_FOOTER}");
    let context = block(quoted.clone());
    let again = format!("{OWN_AGAIN_HEAD}\n- {SAID}\n\n{NEW}\n\n1. ");
    for (content, anew) in [
        (serde_json::json!(SAID), true),
        (serde_json::json!(format!("{quoted}\n{LATER}")), false),
        (serde_json::json!(format!("{quoted}\n{SAID}")), true),
        (
            serde_json::json!(format!("{quoted}\n{again}{LATER}")),
            false,
        ),
        (serde_json::json!(format!("{quoted}\n{again}{SAID}")), true),
        (serde_json::json!([context, block(LATER.into())]), false),
        (serde_json::json!([context, block(SAID.into())]), true),
        (serde_json::json!([block(format!("{again}{LATER}"))]), false),
        (serde_json::json!([block(format!("{again}{SAID}"))]), true),
    ] {
        assert_eq!(asks_anew(&content, SAID), anew, "{content}");
    }
}

/// How many of the boss's rounds had `text` as something new to answer:
/// one whose history or context alone holds it doesn't count.
async fn rounds_on(hub: &Hub, text: &str) -> usize {
    hub.sent()
        .await
        .iter()
        .filter(|body| {
            let body: Value = serde_json::from_str(body).unwrap();
            let messages = body["messages"].as_array().cloned().unwrap_or_default();
            messages
                .iter()
                .rev()
                .take_while(|m| m["role"] != "assistant")
                .any(|m| asks_anew(&m["content"], text))
        })
        .count()
}

/// The person's DM with the boss.
fn dm(hub: &Hub) -> workforce_common::session::Session {
    // Found without its messages.
    let sessions = &hub.overseer.sessions;
    let dm = sessions.find(DESK_CHANNEL, PERSON).unwrap().unwrap();
    sessions.get(&dm.id).unwrap().unwrap()
}

/// How many lines the DM tells the person that hold each of `said`, none of
/// which a turn reads.
fn told(hub: &Hub, said: &[&str]) -> usize {
    let lines = dm(hub).messages;
    lines
        .iter()
        .filter(|m| m.role == MessageRole::Assistant)
        .filter(|m| said.iter().all(|s| m.content.contains(s)))
        .inspect(|m| assert!(!m.is_replayed(), "read by a turn: {}", m.content))
        .count()
}

async fn row(kept: &Kept, n: &NewNotice) -> Notice {
    let row = kept.store.noticed(n.conversation, &n.dedupe).await;
    row.unwrap().unwrap()
}

/// Sweeps until `notice` is done, and once more: the note it is done with.
async fn done(hub: &Hub, kept: &Kept, notice: &NewNotice) -> Option<String> {
    let note = eventually("done", async || {
        hub.ready().await;
        let row = row(kept, notice).await;
        (row.state == NoticeState::Done).then_some(row.note)
    })
    .await;
    hub.ready().await;
    note
}

/// Sweeps of `hubs` at once, each in a task of its own as a hub's is.
async fn swept_together<const N: usize>(hubs: [&Hub; N]) {
    let sweeps = hubs.map(|hub| {
        let hands = HubHands::new(&hub.crew, hub.bosses.clone());
        tokio::spawn(async move { hands.ready().await })
    });
    for sweep in sweeps {
        sweep.await.unwrap();
    }
}

/// What the person's message `id` is taken as, sent again.
async fn again(hub: &Hub, id: Uuid) -> Resent {
    resent(&hub.overseer, PERSON, id).await.unwrap()
}

/// The DM keeps the person's message as a classic turn on it does, under
/// `mark`.
fn turn_keeps(hub: &Hub, mark: &str, text: &str) {
    let mut dm = dm(hub);
    dm.messages
        .push(SessionMessage::user(text, Some(mark), None, None));
    hub.overseer.sessions.save(&dm).unwrap();
}

/// The person's Desk turn in the DM on their message `id`.
fn on_desk(id: Uuid) -> DeskTurnContext {
    let turn = DeskTurn {
        message: Some(id),
        ..DeskTurn::legacy(DESK_CHANNEL).unwrap()
    };
    DeskTurnContext::new(
        turn,
        DESK_CHANNEL,
        None,
        false,
        None,
        Uuid::new_v4().to_string(),
    )
}

/// What a turn of the DM on the message `id` is refused with as it is set
/// up, `look` made just before it keeps the message.
async fn refused(hub: &Hub, id: Uuid, look: Look) -> String {
    let (dm, desk) = (dm(hub).id, on_desk(id));
    let turn = hub.overseer.process_message_with_progress(
        DESK_CHANNEL,
        PERSON,
        Some(PERSON),
        SAID,
        None,
        Some(&dm),
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        Some(&desk),
    );
    let turn = kept_if(Some(look), crate::serve::chat_turn(turn)).await;
    turn.err().expect("refused").to_string()
}

/// A boss of a hub, over every group.
async fn started(dir: &Path, pool: PostgresPool, kept: &Kept) -> (Hub, Conversation) {
    let hub = Hub::start(dir, pool, kept, &conversing("")).await;
    let main = hub.conversation().await;
    let acme = hub.d.change_layout(|l| l.create("acme", "Acme", &[], None));
    acme.await.unwrap();
    (hub, main)
}

fn in_acme() -> String {
    conversing("group = \"acme\"\n")
}

/// Its conversation over `acme`, once a sweep has made it.
async fn acmes(hub: &Hub, kept: &Kept) -> Conversation {
    let key = BossKey {
        scope: "acme".into(),
        ..BossKey::main(BOSS, PERSON)
    };
    eventually("a conversation over acme", async || {
        hub.ready().await;
        kept.store.find(&key).await.unwrap()
    })
    .await
}

/// The person's Desk app, connected to a hub's gateway.
struct App {
    socket: tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
}

impl App {
    async fn on(hub: &Hub) -> Self {
        use crate::desk_attachments::tests::{gateway, serve_on_a_port, until};
        let (state, _) = gateway(&hub.overseer);
        let token = crate::jwt::generate_token_with_identity(
            state.jwt_config.as_ref().unwrap(),
            PERSON,
            workforce_identity::types::IdentityRole::Member,
            Some(PERSON.to_string()),
        )
        .unwrap();
        let addr = serve_on_a_port(&state).await;
        let (mut socket, _) = tokio_tungstenite::connect_async(format!(
            "ws://{addr}/ws?token={token}&agent_id={BOSS}&channel=desk&desk=1"
        ))
        .await
        .unwrap();
        until(&mut socket, "connected").await;
        Self { socket }
    }

    /// Sends `text` in the DM as the message `id`, until its turn ends:
    /// what else the Desk was shown meanwhile.
    async fn send(&mut self, id: Uuid, text: &str) -> String {
        let sent = self.ask(id, text).await;
        self.ended(&sent).await
    }

    /// Sends `text` in the DM as the message `id`: its turn's reference.
    async fn ask(&mut self, id: Uuid, text: &str) -> String {
        use futures::SinkExt;
        let sent = Uuid::new_v4().to_string();
        let chat = serde_json::json!({
            "type": "chat", "content": text, "turn_ref": sent,
            "desk": {"place": {"kind": "dm"}, "speaker": {"kind": "person"}, "message": id},
        });
        let chat = tokio_tungstenite::tungstenite::Message::Text(chat.to_string().into());
        self.socket.send(chat).await.unwrap();
        sent
    }

    /// Once the turn `sent` ends: what else the Desk was shown meanwhile.
    async fn ended(&mut self, sent: &str) -> String {
        let mut shown = String::new();
        loop {
            let next = crate::desk_attachments::tests::frame(&mut self.socket).await;
            if next["type"] == "turn_end" && next["turn_ref"] == sent {
                return shown;
            }
            shown.push_str(&next.to_string());
        }
    }
}

/// Two hubs over the same sessions, each kept in one of `dirs`, and their
/// boss's one conversation. [`on_postgres`] stops them, and the test runs
/// [`on_a_runtime`].
async fn two_hubs(
    dirs: &[tempfile::TempDir; 2],
    pool: &PostgresPool,
    kept: &Kept,
) -> ([Hub; 2], Conversation) {
    use workforce_common::session_postgres::{run_session_migrations, PostgresSessionStore};
    let sessions = PostgresSessionStore::build_pool(&kept.config).unwrap();
    let one = sessions.get().await.unwrap();
    kept.running.lock().unwrap().sessions = deadpool_postgres::Object::pool(&one);
    drop(one);
    run_session_migrations(&sessions).await.unwrap();
    let start = async |dir: &tempfile::TempDir, instance: &str| {
        let store: Arc<dyn SessionStore> =
            PostgresSessionStore::with_shared_pool_as(sessions.clone(), BOSS, instance);
        let oversight = conversing("");
        let hub = Hub::start(dir.path(), pool.clone(), kept, &oversight);
        let hub = crate::session_store_factory::KEPT_IN
            .scope(store, hub)
            .await;
        let stops = (Arc::clone(&hub.crew), hub.cancel.clone());
        kept.running.lock().unwrap().hubs.push(stops);
        hub
    };
    let hubs = [start(&dirs[0], "one").await, start(&dirs[1], "two").await];
    let main = hubs[0].conversation().await;
    let there = hubs[1].conversation().await;
    assert_eq!(there.id, main.id, "one conversation");
    (hubs, main)
}

/// `test` on a store of each kind.
async fn on_both<F, Fut>(test: F)
where
    F: Fn(&'static str, Arc<dyn BossStore>) -> Fut,
    Fut: Future<Output = ()>,
{
    on_postgres(|_pool, kept| async move {
        test("postgres", Arc::clone(&kept.store)).await;
        test("memory", Arc::new(MemoryBossStore::default())).await;
    })
    .await;
}

/// A switch to classic, and a scope change: one line, and no round.
#[tokio::test(flavor = "multi_thread")]
async fn waiting_words_have_one_line_and_no_round() {
    for to in [CLASSIC.to_string(), in_acme()] {
        on_postgres(|pool, kept| async move {
            let dir = tempfile::tempdir().unwrap();
            let (hub, main) = started(dir.path(), pool, &kept).await;
            let notice = persons(&main, Uuid::new_v4(), SAID);
            left_waiting(&hub, &main, &notice, &to).await;
            assert_eq!(done(&hub, &kept, &notice).await.as_deref(), Some(TOLD));
            hub.ready().await;
            assert_eq!(told(&hub, &[SAID, NOT_HAD]), 1);
            assert_eq!(told(&hub, &[MAYBE]), 0);
            assert_eq!(rounds_on(&hub, SAID).await, 0);
        })
        .await;
    }
}

/// A message sent again before its line: the first stays open until the
/// second is kept, and is closed then with no line.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_sent_again_before_its_line_needs_none() {
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let (hub, main) = started(dir.path(), pool, &kept).await;
        let id = Uuid::new_v4();
        let notice = persons(&main, id, SAID);
        let telling = untold(&hub, &main).await;
        left_waiting(&hub, &main, &notice, CLASSIC).await;
        assert_eq!(again(&hub, id).await, Resent::As(again_id(id)));
        assert_eq!(again(&hub, id).await, Resent::As(again_id(id)), "the same");
        let now = row(&kept, &notice).await;
        assert!(now.left(), "open until the one sent again is kept: {now:?}");
        let given = kept.store.give(main.id, &[now.seq], "round-1").await;
        assert!(given.unwrap().is_empty(), "and no round is given it");

        turn_keeps(&hub, &again_id(id).to_string(), SAID);
        telling.release().await;
        assert_eq!(done(&hub, &kept, &notice).await.as_deref(), Some(RESENT));
        assert_eq!(told(&hub, &[SAID]), 0);
        assert_eq!(again(&hub, id).await, Resent::As(again_id(id)), "still it");
    })
    .await;
}

/// A message sent again has the same id over restarts, and one line at most.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_sent_again_has_one_id_over_restarts() {
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let (hub, main) = started(dir.path(), pool.clone(), &kept).await;
        let id = Uuid::new_v4();
        let notice = persons(&main, id, SAID);
        left_waiting(&hub, &main, &notice, CLASSIC).await;
        assert_eq!(again(&hub, id).await, Resent::As(again_id(id)));

        let dir = tempfile::tempdir().unwrap();
        let hub = hub.again(dir.path(), pool.clone(), &kept).await;
        assert_eq!(done(&hub, &kept, &notice).await.as_deref(), Some(TOLD));
        assert_eq!(told(&hub, &[SAID, NOT_HAD]), 1, "told once");

        assert_eq!(again(&hub, id).await, Resent::As(again_id(id)));
        let dir = tempfile::tempdir().unwrap();
        let hub = hub.again(dir.path(), pool, &kept).await;
        hub.ready().await;
        assert_eq!(again(&hub, id).await, Resent::As(again_id(id)), "let in");
        assert_eq!(told(&hub, &[SAID]), 1, "told once in all");
    })
    .await;
}

/// Words open again beside their kept line are closed, with no other line.
#[tokio::test(flavor = "multi_thread")]
async fn a_line_kept_already_is_not_said_again() {
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let (hub, main) = started(dir.path(), pool, &kept).await;
        let notice = persons(&main, Uuid::new_v4(), SAID);
        left_waiting(&hub, &main, &notice, CLASSIC).await;
        done(&hub, &kept, &notice).await;
        let client = kept.rows.get().await.unwrap();
        let open = "UPDATE inbox SET state = 'pending', note = $2, done_at = NULL WHERE seq = $1";
        let seq = row(&kept, &notice).await.seq;
        client.execute(open, &[&seq, &LEFT]).await.unwrap();
        assert_eq!(done(&hub, &kept, &notice).await.as_deref(), Some(TOLD));
        assert_eq!(told(&hub, &[SAID]), 1);
    })
    .await;
}

/// A line after a message is no answer to it.
#[test]
fn a_line_is_no_answer_to_the_message_before_it() {
    let mut dm = workforce_common::session::Session::new(DESK_CHANNEL, PERSON, BOSS);
    let id = again_id(Uuid::new_v4()).to_string();
    dm.messages
        .push(SessionMessage::user(SAID, Some(&id), None, None));
    dm.messages.push(SessionMessage {
        role: MessageRole::Assistant,
        desk: Some(DeskMark {
            told: true,
            noticed: true,
            ..DeskMark::default()
        }),
        ..SessionMessage::user(NOT_HAD, None, None, None)
    });
    assert_eq!(unanswered_question(&dm, &id), Some(0));
    dm.messages.push(SessionMessage {
        role: MessageRole::Assistant,
        ..SessionMessage::user("Done.", None, None, None)
    });
    assert_eq!(unanswered_question(&dm, &id), None);
}

/// Sent over the gateway, and again after a switch to classic, before its
/// line or after it: a classic turn runs it once.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_sent_again_over_the_gateway_runs_once() {
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let (hub, main) = started(dir.path(), pool, &kept).await;
        let mut app = App::on(&hub).await;

        let (before, after) = (Uuid::new_v4(), Uuid::new_v4());
        let held = unheard(&hub, &main).await;
        app.send(before, SAID).await;
        app.send(after, LATER).await;
        let [first, second] = [(before, SAID), (after, LATER)].map(|(id, t)| persons(&main, id, t));
        for n in [&first, &second] {
            assert_eq!(row(&kept, n).await.state, NoticeState::Pending);
        }
        let telling = untold(&hub, &main).await;
        write_config(&hub.overseer, CLASSIC);
        held.release().await;
        for _ in 0..2 {
            app.send(before, SAID).await;
            assert_eq!(rounds_on(&hub, SAID).await, 1);
        }
        telling.release().await;
        assert_eq!(done(&hub, &kept, &first).await.as_deref(), Some(RESENT));
        assert_eq!(told(&hub, &[SAID]), 0);

        assert_eq!(done(&hub, &kept, &second).await.as_deref(), Some(TOLD));
        for _ in 0..2 {
            app.send(after, LATER).await;
            assert_eq!(rounds_on(&hub, LATER).await, 1);
        }
        assert_eq!(told(&hub, &[LATER, NOT_HAD]), 1);
        assert_eq!(rounds_on(&hub, SAID).await, 1, "once in all");
        for id in [before, after].map(|id| again_id(id).to_string()) {
            let kept = dm(&hub).messages;
            assert_eq!(kept.iter().filter(|m| m.asks(&id)).count(), 1);
        }
    })
    .await;
}

/// Sent again over the gateway after a scope change, from a connection made
/// before it and one made after: the new conversation runs it once.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_sent_again_on_either_dm_runs_once() {
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let (hub, main) = started(dir.path(), pool, &kept).await;
        let mut old = App::on(&hub).await;
        let id = Uuid::new_v4();
        let held = unheard(&hub, &main).await;
        let first = persons(&main, id, SAID);
        kept.store.record(&first).await.unwrap().unwrap();
        write_config(&hub.overseer, &in_acme());
        // Its conversation can't be made yet: nothing else runs it.
        let shown = old.send(id, SAID).await;
        assert!(shown.contains(UNKEPT), "{shown}");
        assert_eq!(rounds_on(&hub, SAID).await, 0);
        held.release().await;
        let next = acmes(&hub, &kept).await;
        let mut new = App::on(&hub).await;
        let sent = persons(&next, again_id(id), SAID);
        for _ in 0..2 {
            old.send(id, SAID).await;
            new.send(id, SAID).await;
        }
        eventually("heard", async || {
            hub.bosses.bus.kick(next.id).await;
            (row(&kept, &sent).await.state == NoticeState::Done).then_some(())
        })
        .await;
        old.send(id, SAID).await;
        assert_eq!(rounds_on(&hub, SAID).await, 1);
    })
    .await;
}

/// Run by a classic turn, a message sent again isn't run by the conversation
/// its boss has next, in the same DM or another.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_a_classic_turn_ran_is_not_heard_by_the_next_conversation() {
    for to in [conversing(""), in_acme()] {
        on_postgres(|pool, kept| async move {
            let dir = tempfile::tempdir().unwrap();
            let (hub, main) = started(dir.path(), pool, &kept).await;
            let id = Uuid::new_v4();
            let notice = persons(&main, id, SAID);
            left_waiting(&hub, &main, &notice, CLASSIC).await;
            App::on(&hub).await.send(id, SAID).await;
            done(&hub, &kept, &notice).await;
            assert_eq!(rounds_on(&hub, SAID).await, 1);

            write_config(&hub.overseer, &to);
            if to == in_acme() {
                acmes(&hub, &kept).await;
            }
            hub.ready().await;
            assert_eq!(again(&hub, id).await, Resent::Had);
            App::on(&hub).await.send(id, SAID).await;
            let sent = again_id(id).to_string();
            let known = kept.store.words_known(BOSS, PERSON, &sent).await;
            assert!(known.unwrap().is_empty(), "given to no conversation");
            assert_eq!(rounds_on(&hub, SAID).await, 1);
        })
        .await;
    }
}

/// A classic turn that had a message sent again and kept no answer leaves it
/// to its person: they are told, and it isn't run by the next conversation.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_a_classic_turn_left_unanswered_is_told_of() {
    for to in [conversing(""), in_acme()] {
        on_postgres(|pool, kept| async move {
            let dir = tempfile::tempdir().unwrap();
            let (hub, main) = started(dir.path(), pool, &kept).await;
            let id = Uuid::new_v4();
            let notice = persons(&main, id, SAID);
            let telling = untold(&hub, &main).await;
            left_waiting(&hub, &main, &notice, CLASSIC).await;
            assert_eq!(again(&hub, id).await, Resent::As(again_id(id)));
            turn_keeps(&hub, &again_id(id).to_string(), SAID);
            // A reply to what they said next is no answer to it.
            let next = Uuid::new_v4();
            turn_keeps(&hub, &next.to_string(), LATER);
            let mut now = dm(&hub);
            now.messages.push(SessionMessage {
                role: MessageRole::Assistant,
                desk: Some(DeskMark {
                    in_reply_to: Some(next),
                    ..DeskMark::default()
                }),
                ..SessionMessage::user("Added.", None, None, None)
            });
            hub.overseer.sessions.save(&now).unwrap();
            telling.release().await;
            done(&hub, &kept, &notice).await;

            // While its boss is still classic, and once it isn't.
            for switched in [false, true] {
                if switched {
                    write_config(&hub.overseer, &to);
                    if to == in_acme() {
                        acmes(&hub, &kept).await;
                    }
                    hub.ready().await;
                }
                assert_eq!(again(&hub, id).await, Resent::Unanswered, "{switched}");
                let shown = App::on(&hub).await.send(id, SAID).await;
                assert!(shown.contains(MAYBE), "{switched}: {shown}");
                assert_eq!(rounds_on(&hub, SAID).await, 0);
            }
        })
        .await;
    }
}

/// Found in a DM set aside since, whichever of several it was.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_a_turn_had_is_found_in_any_dm_set_aside() {
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let (hub, main) = started(dir.path(), pool, &kept).await;
        let id = Uuid::new_v4();
        let notice = persons(&main, id, SAID);
        left_waiting(&hub, &main, &notice, CLASSIC).await;
        done(&hub, &kept, &notice).await;
        let fresh = || {
            let sessions = &hub.overseer.sessions;
            sessions.start_fresh(DESK_CHANNEL, PERSON, BOSS).unwrap()
        };
        let between = fresh().id;
        App::on(&hub).await.send(id, SAID).await;
        assert_eq!(rounds_on(&hub, SAID).await, 1);
        assert_eq!(dm(&hub).id, between);
        fresh();
        write_config(&hub.overseer, &conversing(""));
        hub.ready().await;
        assert_eq!(again(&hub, id).await, Resent::Had);
    })
    .await;
}

/// Kept in Postgres, in the archive alone, of the DM or of one before it: it
/// is known, with no line and no other turn.
#[test]
fn a_message_a_turn_had_is_found_in_the_archive() {
    on_a_runtime(async {
        for fresh in [false, true] {
            on_postgres(|pool, kept| async move {
                let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
                let (hubs, main) = two_hubs(&dirs, &pool, &kept).await;
                let hub = &hubs[0];
                let sessions = &hub.overseer.sessions;
                let id = Uuid::new_v4();
                let notice = persons(&main, id, SAID);
                let held = unheard(hub, &main).await;
                kept.store.record(&notice).await.unwrap().unwrap();
                for hub in &hubs {
                    write_config(&hub.overseer, CLASSIC);
                }
                let (at, mark) = (dm(hub).id, again_id(id).to_string());
                let asked = SessionMessage::user(SAID, Some(&mark), None, None);
                let answer = SessionMessage {
                    role: MessageRole::Assistant,
                    ..SessionMessage::user("Done.", None, None, None)
                };
                for m in [&asked, &answer] {
                    sessions.append_to_archive(&at, m).unwrap();
                }
                let holds = |mark: &str| {
                    crate::desk_crew::phone_said::holds(sessions.as_ref(), &at, mark).unwrap()
                };
                assert!(holds(&mark));
                assert!(!holds(&id.to_string()));
                if fresh {
                    sessions.start_fresh(DESK_CHANNEL, PERSON, BOSS).unwrap();
                }
                held.release().await;
                assert_eq!(done(hub, &kept, &notice).await.as_deref(), Some(RESENT));
                assert_eq!(told(hub, &[SAID]), 0);
                assert_eq!(again(hub, id).await, Resent::Had, "started afresh: {fresh}");
            })
            .await;
        }
    });
}

/// Taken by a classic turn under its first id, it has no line and isn't run
/// by the next conversation.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_a_classic_turn_took_as_it_was_has_no_line() {
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let (hub, main) = started(dir.path(), pool, &kept).await;
        let id = Uuid::new_v4();
        let notice = persons(&main, id, SAID);
        let telling = untold(&hub, &main).await;
        left_waiting(&hub, &main, &notice, CLASSIC).await;
        turn_keeps(&hub, &id.to_string(), SAID);
        assert_eq!(again(&hub, id).await, Resent::As(id), "that turn's");
        telling.release().await;
        assert_eq!(done(&hub, &kept, &notice).await.as_deref(), Some(RESENT));
        assert_eq!(told(&hub, &[SAID]), 0);
        write_config(&hub.overseer, &conversing(""));
        hub.ready().await;
        assert_eq!(again(&hub, id).await, Resent::Unanswered);
    })
    .await;
}

/// While the DM can't be read, the words stay open and a boss switched back
/// stays paused. Read again, there is one line.
#[test]
fn a_dm_that_cannot_be_read_keeps_words_open() {
    on_a_runtime(async {
        on_postgres(|pool, kept| async move {
            let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
            let (hubs, main) = two_hubs(&dirs, &pool, &kept).await;
            let hub = &hubs[0];
            let sql = async |sql: &str| {
                let rows = kept.rows.get().await.unwrap();
                rows.batch_execute(sql).await.unwrap();
            };
            let notice = persons(&main, Uuid::new_v4(), SAID);
            let held = unheard(hub, &main).await;
            kept.store.record(&notice).await.unwrap().unwrap();
            let telling = untold(hub, &main).await;
            for hub in &hubs {
                write_config(&hub.overseer, CLASSIC);
            }
            held.release().await;
            eventually("marked", async || {
                hub.ready().await;
                row(&kept, &notice).await.left().then_some(())
            })
            .await;
            sql("ALTER TABLE sessions.session_archive RENAME TO session_archive_away").await;
            telling.release().await;
            for hub in &hubs {
                write_config(&hub.overseer, &conversing(""));
            }
            for _ in 0..3 {
                hub.ready().await;
            }
            assert!(row(&kept, &notice).await.left(), "still open");
            let c = kept.store.conversation(main.id).await.unwrap().unwrap();
            assert_eq!(c.pause.map(|p| p.why), Some(PauseWhy::Config));

            sql("ALTER TABLE sessions.session_archive_away RENAME TO session_archive").await;
            assert_eq!(done(hub, &kept, &notice).await.as_deref(), Some(TOLD));
            assert_eq!(told(hub, &[SAID, NOT_HAD]), 1);
            assert_eq!(rounds_on(hub, SAID).await, 0);
        })
        .await;
    });
}

/// DMs set aside whose messages can't be read hold nothing up, and what their
/// archives say still counts.
#[test]
fn a_dm_set_aside_that_cannot_be_read_holds_nothing_up() {
    on_a_runtime(async {
        on_postgres(|pool, kept| async move {
            let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
            let (hubs, main) = two_hubs(&dirs, &pool, &kept).await;
            let hub = &hubs[0];
            let sessions = &hub.overseer.sessions;
            let (id, ran) = (Uuid::new_v4(), Uuid::new_v4());
            let [notice, taken] = [(id, SAID), (ran, LATER)].map(|(id, t)| persons(&main, id, t));
            let held = unheard(hub, &main).await;
            for n in [&notice, &taken] {
                kept.store.record(n).await.unwrap().unwrap();
            }
            let mark = again_id(ran).to_string();
            let asked = SessionMessage::user(LATER, Some(&mark), None, None);
            let at = main.id.to_string();
            sessions.append_to_archive(&at, &asked).unwrap();
            for hub in &hubs {
                write_config(&hub.overseer, CLASSIC);
            }
            for _ in 0..2 {
                sessions.start_fresh(DESK_CHANNEL, PERSON, BOSS).unwrap();
            }
            let rows = kept.rows.get().await.unwrap();
            rows.batch_execute("UPDATE sessions.sessions SET messages = '{}' WHERE sealed")
                .await
                .unwrap();
            assert!(sessions.get(&at).is_err());
            held.release().await;
            assert_eq!(done(hub, &kept, &notice).await.as_deref(), Some(TOLD));
            assert_eq!(told(hub, &[SAID, NOT_HAD]), 1);
            assert_eq!(done(hub, &kept, &taken).await.as_deref(), Some(RESENT));
            assert_eq!(told(hub, &[LATER]), 0);
            assert_eq!(again(hub, ran).await, Resent::Unanswered);
        })
        .await;
    });
}

/// While the boss's store can't be read, no message to it is taken, one its
/// DM holds or a new one, and an agent that oversees nothing takes its own.
#[tokio::test(flavor = "multi_thread")]
async fn a_store_that_cannot_be_read_holds_up_only_a_boss() {
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let (hub, _) = started(dir.path(), pool, &kept).await;
        let mut app = App::on(&hub).await;
        let id = Uuid::new_v4();
        turn_keeps(&hub, &id.to_string(), SAID);
        write_config(&hub.overseer, CLASSIC);
        let sql = async |sql: &str| {
            let rows = kept.rows.get().await.unwrap();
            rows.batch_execute(sql).await.unwrap();
        };
        sql("ALTER TABLE inbox RENAME TO inbox_away").await;
        assert!(resent(&hub.overseer, PERSON, id).await.is_err());
        let shown = app.send(id, SAID).await;
        assert!(shown.contains(UNKEPT), "{shown}");
        assert_eq!(rounds_on(&hub, SAID).await, 0);
        let shown = app.send(Uuid::new_v4(), LATER).await;
        assert!(shown.contains(UNKEPT), "one the DM doesn't hold: {shown}");
        assert_eq!(rounds_on(&hub, LATER).await, 0);
        // An empty config would leave its oversight as last read.
        write_config(&hub.overseer, "[oversight]\nenabled = false\n");
        eventually("an agent's own", async || {
            let taken = resent(&hub.overseer, PERSON, id).await.ok()?;
            (taken == Resent::As(id)).then_some(())
        })
        .await;
        sql("ALTER TABLE inbox_away RENAME TO inbox").await;
    })
    .await;
}

/// One message sent again to two hubs at once runs in one turn: a classic
/// one, or the conversation's once its boss is switched back.
#[test]
fn a_message_sent_again_to_two_hubs_runs_once() {
    on_a_runtime(async {
        for back in [false, true] {
            on_postgres(|pool, kept| async move {
                let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
                let (hubs, main) = two_hubs(&dirs, &pool, &kept).await;
                let [one, two] = &hubs;
                let (mut first, mut second) = (App::on(one).await, App::on(two).await);
                let id = Uuid::new_v4();
                let notice = persons(&main, id, SAID);
                let held = unheard(one, &main).await;
                kept.store.record(&notice).await.unwrap().unwrap();
                let telling = untold(one, &main).await;
                for hub in [one, two] {
                    write_config(&hub.overseer, CLASSIC);
                }
                held.release().await;
                eventually("marked", async || {
                    one.ready().await;
                    row(&kept, &notice).await.left().then_some(())
                })
                .await;
                if back {
                    for hub in [one, two] {
                        write_config(&hub.overseer, &conversing(""));
                    }
                }

                tokio::join!(first.send(id, SAID), second.send(id, SAID));
                telling.release().await;
                assert_eq!(done(one, &kept, &notice).await.as_deref(), Some(RESENT));
                if back {
                    let sent = persons(&main, again_id(id), SAID);
                    eventually("heard", async || {
                        one.bosses.bus.kick(main.id).await;
                        (row(&kept, &sent).await.state == NoticeState::Done).then_some(())
                    })
                    .await;
                    assert_eq!(row(&kept, &sent).await.gives, 1);
                } else {
                    let sent = again_id(id).to_string();
                    let turns = dm(one).messages;
                    assert_eq!(turns.iter().filter(|m| m.asks(&sent)).count(), 1);
                }
                // And once more to each, one after the other.
                first.send(id, SAID).await;
                second.send(id, SAID).await;
                swept_together([one, two]).await;
                let rounds = rounds_on(one, SAID).await + rounds_on(two, SAID).await;
                assert_eq!(rounds, 1, "switched back: {back}");
                assert_eq!(told(one, &[SAID]), 0);
            })
            .await;
        }
    });
}

/// A turn on a message sent again takes a copy of it, as another hub passes
/// one on, for its own: it reads the message once.
#[tokio::test(flavor = "multi_thread")]
async fn a_turn_on_a_message_sent_again_reads_it_once() {
    use workforce_nats::chat::TurnControl;
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let (hub, main) = started(dir.path(), pool, &kept).await;
        let mut app = App::on(&hub).await;
        let id = Uuid::new_v4();
        let telling = untold(&hub, &main).await;
        left_waiting(&hub, &main, &persons(&main, id, SAID), CLASSIC).await;
        let slow = std::time::Duration::from_secs(3);
        crate::desk_crew::tests::answers_after(&hub.llm, SAID, slow).await;
        let on = dm(&hub).id;
        let live = &hub.overseer.live_turns;
        let copied = async {
            eventually("the turn live", async || live.running(&on).then_some(())).await;
            let copy = TurnControl::FollowUp {
                text: SAID.into(),
                user: PERSON.into(),
                place: Some(workforce_common::channels::desk::DeskPlace::Dm { thread: None }),
                queue: false,
                id: Some(again_id(id).to_string()),
                origin: None,
            };
            let applied = live.apply(&on, copy.into()).await;
            (applied.applied(), live.follow_ups(&on))
        };
        let (_, (applied, taken)) = tokio::join!(app.send(id, SAID), copied);
        assert!(applied, "it is the turn's");
        assert!(taken.is_empty(), "no follow-up: {taken:?}");
        telling.release().await;
        assert_eq!(rounds_on(&hub, SAID).await, 1);
        let sent = again_id(id).to_string();
        let turns = dm(&hub).messages;
        assert_eq!(turns.iter().filter(|m| m.asks(&sent)).count(), 1);
    })
    .await;
}

/// A message sent again as the turn before it is ending waits for that turn,
/// and the turn it then begins takes another copy of it for its own.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_sent_again_as_a_turn_ends_waits_for_it_and_is_read_once() {
    use workforce_agent::tools::approval::SelfServe;
    use workforce_nats::chat::TurnControl;
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let (hub, main) = started(dir.path(), pool, &kept).await;
        let mut app = App::on(&hub).await;
        let id = Uuid::new_v4();
        let telling = untold(&hub, &main).await;
        left_waiting(&hub, &main, &persons(&main, id, SAID), CLASSIC).await;
        let slow = std::time::Duration::from_secs(3);
        crate::desk_crew::tests::answers_after(&hub.llm, SAID, slow).await;
        let on = dm(&hub).id;
        let before = hub
            .overseer
            .begin_live_turn(&on, SelfServe::Unanswerable, None);
        let (ending, inbox) = before.await.unwrap();
        // As a run that is over leaves its turn: nothing reads on.
        drop(inbox);
        ending.over();
        let live = &hub.overseer.live_turns;
        let copied = async {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            assert_eq!(rounds_on(&hub, SAID).await, 0, "it waits");
            drop(ending);
            eventually("the next turn live", async || {
                live.running(&on).then_some(())
            })
            .await;
            let copy = TurnControl::FollowUp {
                text: SAID.into(),
                user: PERSON.into(),
                place: Some(workforce_common::channels::desk::DeskPlace::Dm { thread: None }),
                queue: false,
                id: Some(again_id(id).to_string()),
                origin: None,
            };
            let applied = live.apply(&on, copy.into()).await;
            (applied.applied(), live.follow_ups(&on))
        };
        let (_, (applied, taken)) = tokio::join!(app.send(id, SAID), copied);
        assert!(applied, "it is the turn's");
        assert!(taken.is_empty(), "no follow-up: {taken:?}");
        telling.release().await;
        assert_eq!(rounds_on(&hub, SAID).await, 1);
    })
    .await;
}

/// Words marked as left are none that the person said since: a Stop holds.
#[tokio::test(flavor = "multi_thread")]
async fn a_stop_is_not_held_off_by_words_marked_as_left() {
    on_both(|name, store| async move {
        let key = BossKey::main(BOSS, PERSON);
        let main = store.ensure(Uuid::new_v4(), &key).await.unwrap();
        let first = persons(&main, Uuid::new_v4(), FIRST);
        let first = store.record(&first).await.unwrap().unwrap();
        let later = persons(&main, Uuid::new_v4(), LATER);
        store.record(&later).await.unwrap().unwrap();
        let stopped = store.stop_unless_said_since(main.id, first).await;
        assert!(!stopped.unwrap(), "{name}: said since");
        store.leave(main.id, HANDED_BACK).await.unwrap();
        let stopped = store.stop_unless_said_since(main.id, first).await;
        assert!(stopped.unwrap(), "{name}");
    })
    .await;
}

/// A turn set up on a message sent again is refused, and keeps nothing, when
/// its boss runs as one conversation: from the start, or by the time the
/// message would be kept.
#[tokio::test(flavor = "multi_thread")]
async fn a_turn_set_up_before_a_switch_leaves_a_message_sent_again() {
    use std::sync::atomic::{AtomicBool, Ordering};
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let (hub, _) = started(dir.path(), pool, &kept).await;
        for before in [true, false] {
            let id = again_id(Uuid::new_v4());
            let to = if before {
                conversing("")
            } else {
                CLASSIC.into()
            };
            write_config(&hub.overseer, &to);
            let looked = Arc::new(AtomicBool::new(false));
            let (seen, overseer) = (Arc::clone(&looked), Arc::clone(&hub.overseer));
            let look: Look = Arc::new(move || {
                seen.store(true, Ordering::SeqCst);
                write_config(&overseer, &conversing(""));
                futures::FutureExt::boxed(std::future::ready(Ok(())))
            });
            assert_eq!(refused(&hub, id, look).await, UNKEPT);
            assert_eq!(looked.load(Ordering::SeqCst), !before, "set up no further");
            let kept = dm(&hub).messages;
            assert!(!kept.iter().any(|m| m.asks(&id.to_string())));
        }
        assert_eq!(rounds_on(&hub, SAID).await, 0);
    })
    .await;
}

/// Kept in the DM after a classic turn that didn't read it, a message sent
/// again is answered there once, with what was kept beside it, though its
/// boss runs as one conversation by then.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_kept_for_the_next_turn_is_answered_after_a_switch() {
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let (hub, main) = started(dir.path(), pool, &kept).await;
        let id = Uuid::new_v4();
        let notice = persons(&main, id, SAID);
        let telling = untold(&hub, &main).await;
        left_waiting(&hub, &main, &notice, CLASSIC).await;
        assert_eq!(again(&hub, id).await, Resent::As(again_id(id)));
        let both = [Uuid::new_v4(), again_id(id)].map(|id| id.to_string());
        turn_keeps(&hub, &both[0], LATER);
        turn_keeps(&hub, &both[1], SAID);
        telling.release().await;
        assert_eq!(done(&hub, &kept, &notice).await.as_deref(), Some(RESENT));

        write_config(&hub.overseer, &conversing(""));
        hub.ready().await;
        let next = NextTurn {
            session_id: dm(&hub).id,
            channel: DESK_CHANNEL.into(),
            user: PERSON.into(),
            run_as: PERSON.into(),
            trust_level: None,
            desk: on_desk(again_id(id)),
            prompt: SAID.into(),
            kept: both.to_vec(),
        };
        answer_left(Arc::clone(&hub.overseer), next).await;
        for text in [SAID, LATER] {
            assert_eq!(rounds_on(&hub, text).await, 1, "{text}");
        }
        assert_eq!(told(&hub, &[SAID]), 0);
        assert_eq!(again(&hub, id).await, Resent::Had, "answered");
    })
    .await;
}

/// What becomes of a message sent again besides being left, unread, by a
/// classic turn whose DM is over by its end.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Besides {
    Nothing,
    /// The first is told of: before it was sent again, or since, before its
    /// boss moved or after.
    ToldBefore,
    ToldThenMoved,
    MovedThenTold,
    /// It is sent once more, to the conversation its boss moved to.
    Taken,
    Deleted,
}

/// Taken in by a classic turn that never read it, while its boss moves to one
/// conversation over a group: that turn's DM is over, so its person has one
/// line in the one they have now, whatever they were told in the one before,
/// and no turn runs it. They have none when they sent it once more, to the
/// conversation, or deleted it.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_left_in_a_dm_that_is_over_has_one_line() {
    use crate::desk_crew::tests::ModelHeld;
    use Besides::*;
    for besides in [
        Nothing,
        ToldBefore,
        ToldThenMoved,
        MovedThenTold,
        Taken,
        Deleted,
    ] {
        on_postgres(|pool, kept| async move {
            let dir = tempfile::tempdir().unwrap();
            let (hub, main) = started(dir.path(), pool, &kept).await;
            let sessions = &hub.overseer.sessions;
            let mut app = App::on(&hub).await;
            let id = Uuid::new_v4();
            let notice = persons(&main, id, SAID);
            let mut telling = Some(untold(&hub, &main).await);
            left_waiting(&hub, &main, &notice, CLASSIC).await;
            let mut sweep_tells = async || {
                telling.take().unwrap().release().await;
                assert_eq!(done(&hub, &kept, &notice).await.as_deref(), Some(TOLD));
            };
            if besides == ToldBefore {
                sweep_tells().await;
            }
            let sent = again_id(id);
            assert_eq!(again(&hub, id).await, Resent::As(sent));

            let mut model = ModelHeld::answering(&hub.llm, FIRST).await;
            let turn = app.ask(Uuid::new_v4(), FIRST).await;
            model.begun().await;
            let (over, live) = (dm(&hub).id, &hub.overseer.live_turns);
            let said = crate::hub_core::live_turns::Heard {
                text: SAID.into(),
                user: PERSON.into(),
                external_id: Some(sent.to_string()),
                at: Utc::now(),
                origin: None,
            };
            live.heard(&over).unwrap().unread(said);
            if besides == ToldThenMoved {
                sweep_tells().await;
            }
            write_config(&hub.overseer, &in_acme());
            let next = acmes(&hub, &kept).await;
            assert_ne!(dm(&hub).id, over, "another DM");
            if besides == MovedThenTold {
                sweep_tells().await;
            }
            if besides == Taken {
                App::on(&hub).await.send(id, SAID).await;
                row(&kept, &persons(&next, sent, SAID)).await;
            }
            assert!(live.running(&over), "the turn still runs");
            model.go_on();
            app.ended(&turn).await;

            let (there, left) = eventually("kept where the turn ran", async || {
                let there = sessions.get(&over).unwrap().unwrap().messages;
                let left = there.iter().find(|m| m.asks(&sent.to_string())).cloned();
                left.map(|left| (there, left))
            })
            .await;
            if besides == Deleted {
                sessions.delete_person_message(&over, &left.id).unwrap();
            }
            if let Some(telling) = telling.take() {
                telling.release().await;
            }
            // The hub tells of it by itself.
            if matches!(besides, Nothing | ToldBefore) {
                eventually("told", async || (told(&hub, &[SAID]) > 0).then_some(())).await;
            }
            // Again and again, as after a stop before the first is closed.
            for _ in 0..3 {
                hub.crew
                    .tell_unread(&hub.overseer, &over, DESK_CHANNEL, &[sent.to_string()])
                    .await;
            }
            let (now, earlier, note) = match besides {
                Nothing => (1, 0, RESENT),
                ToldBefore | ToldThenMoved => (1, 1, TOLD),
                MovedThenTold => (1, 0, TOLD),
                Taken | Deleted => (0, 0, RESENT),
            };
            assert_eq!(done(&hub, &kept, &notice).await.as_deref(), Some(note));
            assert_eq!(told(&hub, &[SAID]), now, "{besides:?}");
            if besides == Deleted {
                assert_eq!(told(&hub, &["moved on before this reached me"]), 0);
            }
            let lines = |of: &[SessionMessage]| -> Vec<String> {
                let of = of.iter().filter(|m| m.role == MessageRole::Assistant);
                let of = of.filter(|m| m.content.contains(SAID));
                of.map(|m| m.id.clone()).collect()
            };
            let (here, there) = (lines(&dm(&hub).messages), lines(&there));
            assert_eq!(there.len(), earlier, "{besides:?}, in the DM before");
            assert!(here.iter().all(|id| !there.contains(id)), "its own id");
            if besides == Taken {
                let taken = persons(&next, sent, SAID);
                eventually("heard", async || {
                    hub.bosses.bus.kick(next.id).await;
                    (row(&kept, &taken).await.state == NoticeState::Done).then_some(())
                })
                .await;
            }
            let (rounds, taken_as) = match besides {
                Taken => (1, Resent::Had),
                _ => (0, Resent::Unanswered),
            };
            assert_eq!(rounds_on(&hub, SAID).await, rounds, "{besides:?}");
            assert_eq!(again(&hub, id).await, taken_as, "{besides:?}");
        })
        .await;
    }
}

/// A classic turn that waited has no message sent again its boss's
/// conversation has, or takes by then.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_its_conversation_takes_is_no_classic_turns() {
    use crate::boss::resent::conversations;
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let (hub, main) = started(dir.path(), pool, &kept).await;
        let id = again_id(Uuid::new_v4());
        let marks = [
            id.to_string(),
            theirs_mark(Some(Uuid::new_v4()), &id.to_string()),
        ];
        let theirs = async |mark: &str| conversations(&hub.overseer, PERSON, mark).await;
        for mark in &marks {
            assert!(theirs(mark).await.unwrap(), "it runs as one: {mark}");
        }
        let held = unheard(&hub, &main).await;
        write_config(&hub.overseer, CLASSIC);
        for mark in &marks {
            assert!(!theirs(mark).await.unwrap(), "it runs classic: {mark}");
        }
        kept.store
            .record(&persons(&main, id, SAID))
            .await
            .unwrap()
            .unwrap();
        for mark in &marks {
            assert!(theirs(mark).await.unwrap(), "one has it: {mark}");
        }
        held.release().await;
    })
    .await;
}

/// A turn reads the DM as it stands once it has it, and takes a message sent
/// again once.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_let_through_twice_is_taken_once() {
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let (hub, _) = started(dir.path(), pool, &kept).await;
        let id = again_id(Uuid::new_v4()).to_string();
        let read_before = dm(&hub);
        let fresh = |held| sent_again_in(&hub.overseer, read_before.clone(), &id, held);
        assert!(fresh(true).is_ok(), "new");
        turn_keeps(&hub, &id, SAID);
        let unanswered = fresh(true).unwrap();
        assert!(unanswered_question(&unanswered, &id).is_some(), "taken up");
        assert!(fresh(false).is_err(), "never kept a second time");
        let mut now = dm(&hub);
        now.messages.push(SessionMessage {
            role: MessageRole::Assistant,
            ..SessionMessage::user("Done.", None, None, None)
        });
        hub.overseer.sessions.save(&now).unwrap();
        assert!(fresh(true).is_err(), "answered");
    })
    .await;
}

/// Sent again after a scope change, the new conversation has it once.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_sent_again_after_a_scope_change_is_heard_once() {
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let (hub, main) = started(dir.path(), pool, &kept).await;
        let id = Uuid::new_v4();
        let notice = persons(&main, id, SAID);
        left_waiting(&hub, &main, &notice, &in_acme()).await;
        assert_eq!(again(&hub, id).await, Resent::As(again_id(id)));
        let next = acmes(&hub, &kept).await;
        assert_ne!(next.id, main.id);

        let sent = persons(&next, again_id(id), SAID);
        kept.store.record(&sent).await.unwrap().unwrap();
        eventually("heard", async || {
            hub.bosses.bus.kick(next.id).await;
            let heard = row(&kept, &sent).await.state == NoticeState::Done;
            heard.then_some(())
        })
        .await;
        done(&hub, &kept, &notice).await;
        assert_eq!(again(&hub, id).await, Resent::Had);
        let twice = kept.store.record(&sent).await.unwrap();
        assert_eq!(twice, None, "its conversation has it already");
        assert_eq!(rounds_on(&hub, SAID).await, 1);
    })
    .await;
}

/// A message a round had is not taken as another until its line is kept.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_a_round_had_is_not_heard_again() {
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let (hub, main) = started(dir.path(), pool, &kept).await;
        let held = unheard(&hub, &main).await;
        let (read, had) = (Uuid::new_v4(), Uuid::new_v4());
        for (id, text, turn) in [(read, FIRST, "round-1"), (had, SAID, "round-2")] {
            let seq = kept.store.record(&persons(&main, id, text)).await;
            let seq = seq.unwrap().unwrap();
            kept.store.give(main.id, &[seq], turn).await.unwrap();
        }
        kept.store.settle(main.id, "round-1").await.unwrap();
        for id in [read, had] {
            assert_eq!(again(&hub, id).await, Resent::As(id), "its boss's still");
        }
        write_config(&hub.overseer, CLASSIC);
        for id in [read, had] {
            assert_eq!(again(&hub, id).await, Resent::Had);
        }
        held.release().await;
        done(&hub, &kept, &persons(&main, had, SAID)).await;
        assert_eq!(told(&hub, &[SAID, MAYBE]), 1);
        assert_eq!(told(&hub, &[FIRST]), 0, "settled: no line");
        // Sent again after its line.
        assert_eq!(again(&hub, had).await, Resent::As(again_id(had)));
        assert_eq!(rounds_on(&hub, SAID).await, 0);
    })
    .await;
}

/// No line while a round has the message, nor once that round is settled.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_a_round_is_working_on_is_left_to_it() {
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let (hub, main) = started(dir.path(), pool, &kept).await;
        let held = unheard(&hub, &main).await;
        let notice = persons(&main, Uuid::new_v4(), SAID);
        let seq = kept.store.record(&notice).await.unwrap().unwrap();
        kept.store.give(main.id, &[seq], "round-1").await.unwrap();
        write_config(&hub.overseer, CLASSIC);
        for _ in 0..3 {
            hub.ready().await;
        }
        assert_eq!(row(&kept, &notice).await.state, NoticeState::Given);
        assert_eq!(told(&hub, &[SAID]), 0);
        kept.store.settle(main.id, "round-1").await.unwrap();
        held.release().await;
        hub.ready().await;
        assert_eq!(told(&hub, &[SAID]), 0);
        assert!(kept.store.words_left(main.id).await.unwrap().is_empty());
    })
    .await;
}

/// A phone's message, known by the phone it came from too.
#[tokio::test(flavor = "multi_thread")]
async fn a_phones_message_sent_again_is_known_by_its_phone() {
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let (hub, main) = started(dir.path(), pool, &kept).await;
        let (id, phone) = (Uuid::new_v4(), Some(Uuid::new_v4()));
        let notice = NewNotice {
            dedupe: Via::Desk.dedupe(&theirs_mark(phone, &id.to_string())),
            ..persons(&main, id, SAID)
        };
        let telling = untold(&hub, &main).await;
        left_waiting(&hub, &main, &notice, CLASSIC).await;
        assert_eq!(again(&hub, id).await, Resent::As(again_id(id)));
        let mark = theirs_mark(phone, &again_id(id).to_string());
        assert!(crate::boss::is_again(&mark));
        let answers = Uuid::new_v5(&id, b"an answer's").to_string();
        assert!(!crate::boss::is_again(&answers), "nor any other made id");
        turn_keeps(&hub, &mark, SAID);
        telling.release().await;
        assert_eq!(done(&hub, &kept, &notice).await.as_deref(), Some(RESENT));
        assert_eq!(told(&hub, &[SAID]), 0);
    })
    .await;
}

/// A question of the boss's, answered [`SAID`] in Needs you while no round
/// of `main` can take it in: its item, and the notice of the answer.
async fn answered(hub: &Hub, main: &Conversation, item: Option<Uuid>) -> (Uuid, NewNotice) {
    use workforce_desk::open_item::{NewItem, OpenKind};
    let store = hub.d.store();
    let item = match item {
        Some(item) => item,
        None => {
            let ask = NewItem::ask(BOSS, OpenKind::Ask, None, "Which bucket is it?");
            store.item_open(&ask).await.unwrap().item().id
        }
    };
    assert!(hub.crew.answer_item(item, SAID).await.is_ok(), "answered");
    let closed = store.open_item(item).await.unwrap().unwrap().closed_at;
    let notice = NewNotice {
        dedupe: answered_key(item, SAID, closed),
        ..persons(main, item, SAID)
    };
    (item, notice)
}

/// `notice`, of an answer, kept as builds that didn't say when keyed it.
async fn undated(kept: &Kept, notice: NewNotice) -> NewNotice {
    let seq = row(kept, &notice).await.seq;
    let dedupe = answered_key_undated(&notice.dedupe).to_string();
    assert_ne!(dedupe, notice.dedupe);
    let rows = kept.rows.get().await.unwrap();
    let set = "UPDATE inbox SET dedupe = $2 WHERE seq = $1";
    assert_eq!(rows.execute(set, &[&seq, &dedupe]).await.unwrap(), 1);
    NewNotice { dedupe, ..notice }
}

async fn is_open(hub: &Hub, id: Uuid) -> bool {
    let item = hub.d.store().open_item(id).await.unwrap().unwrap();
    item.state == workforce_desk::open_item::OpenState::Open
}

/// An answer kept with no reply is kept: its question stays closed, and one
/// round has it. Not found, or not to be read, it is asked for again.
#[tokio::test(flavor = "multi_thread")]
async fn an_answer_kept_with_no_reply_is_not_asked_for_again() {
    use workforce_desk::open_item::{NewItem, OpenKind};
    for how in [Unanswered::Kept, Unanswered::KeptUnread, Unanswered::Lost] {
        on_postgres(|pool, mut kept| async move {
            let memory = Arc::new(MemoryBossStore::default());
            kept.store = memory.clone();
            let dir = tempfile::tempdir().unwrap();
            let (hub, _main) = started(dir.path(), pool, &kept).await;
            let ask = NewItem::ask(BOSS, OpenKind::Ask, None, "Which bucket is it?");
            let item = hub.d.store().item_open(&ask).await.unwrap().item().id;
            memory.unanswer(&format!("item:{item}:answered:"), how);
            let answer = hub.crew.answer_item(item, SAID).await;
            let there = how == Unanswered::Kept;
            assert_eq!(answer.is_ok(), there, "{how:?}: {answer:?}");
            assert_eq!(is_open(&hub, item).await, !there, "{how:?}");
            if there {
                assert!(hub.crew.answer_item(item, SAID).await.is_err(), "closed");
                eventually("a round has it", async || {
                    (rounds_on(&hub, SAID).await == 1).then_some(())
                })
                .await;
                hub.ready().await;
                assert_eq!(rounds_on(&hub, SAID).await, 1, "once");
            }
        })
        .await;
    }
}

/// An answer taken back is closed with no line; the same one given anew has
/// one, its question open again.
#[tokio::test(flavor = "multi_thread")]
async fn an_answer_taken_back_has_no_line() {
    for anew in [false, true] {
        on_postgres(|pool, kept| async move {
            let dir = tempfile::tempdir().unwrap();
            let (hub, main) = started(dir.path(), pool, &kept).await;
            let held = unheard(&hub, &main).await;
            let (item, first) = answered(&hub, &main, None).await;
            assert_eq!(row(&kept, &first).await.state, NoticeState::Pending);
            assert!(hub.d.store().item_reopen(item).await.unwrap());
            let second = match anew {
                true => Some(answered(&hub, &main, Some(item)).await.1),
                false => None,
            };
            write_config(&hub.overseer, CLASSIC);
            held.release().await;
            assert_ne!(done(&hub, &kept, &first).await.as_deref(), Some(TOLD));
            if let Some(second) = &second {
                assert_eq!(done(&hub, &kept, second).await.as_deref(), Some(TOLD));
            }
            assert_eq!(told(&hub, &["Which bucket is it?"]), usize::from(anew));
            assert!(is_open(&hub, item).await);
            assert_eq!(rounds_on(&hub, SAID).await, 0);
        })
        .await;
    }
}

/// An answer whose taking back didn't take stands: it has its line.
#[tokio::test(flavor = "multi_thread")]
async fn an_answer_not_taken_back_after_all_has_its_line() {
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let (hub, main) = started(dir.path(), pool, &kept).await;
        let held = unheard(&hub, &main).await;
        let (item, notice) = answered(&hub, &main, None).await;
        let sql = async |sql: &str| {
            let rows = kept.rows.get().await.unwrap();
            rows.batch_execute(sql).await.unwrap();
        };
        sql("ALTER TABLE inbox RENAME TO inbox_away").await;
        let undo = workforce_desk::crew::NeedsAct::Undo;
        assert!(hub.crew.needs_act(item, undo, None).await.is_err());
        sql("ALTER TABLE inbox_away RENAME TO inbox").await;
        assert!(!is_open(&hub, item).await, "closed again");
        write_config(&hub.overseer, CLASSIC);
        held.release().await;
        assert_eq!(done(&hub, &kept, &notice).await.as_deref(), Some(TOLD));
        assert_eq!(told(&hub, &["Which bucket is it?"]), 1);
        assert!(is_open(&hub, item).await);
    })
    .await;
}

/// An answer that stands has one line, its question open again.
#[tokio::test(flavor = "multi_thread")]
async fn an_answer_left_open_is_asked_for_again_once() {
    // Its notice says when it was given, or is of a build that didn't.
    for dated in [true, false] {
        on_postgres(|pool, kept| async move {
            let dir = tempfile::tempdir().unwrap();
            let (hub, main) = started(dir.path(), pool, &kept).await;
            let held = unheard(&hub, &main).await;
            let (item, mut notice) = answered(&hub, &main, None).await;
            if !dated {
                notice = undated(&kept, notice).await;
            }
            write_config(&hub.overseer, CLASSIC);
            hub.crew.answers_lost_before(Utc::now()).await;
            assert!(!is_open(&hub, item).await, "it waits still, {dated}");
            held.release().await;
            assert_eq!(done(&hub, &kept, &notice).await.as_deref(), Some(TOLD));
            assert!(is_open(&hub, item).await, "{dated}");
            hub.crew.answers_lost_before(Utc::now()).await;
            let about = told(&hub, &["Which bucket is it?"]);
            assert_eq!(about, 1, "{dated}: {:?}", dm(&hub).messages);
            assert_eq!(rounds_on(&hub, SAID).await, 0);
        })
        .await;
    }
}

/// The question of an answer handed back is open again as a hub starts.
#[tokio::test(flavor = "multi_thread")]
async fn an_answer_handed_back_is_asked_for_again() {
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let (hub, main) = started(dir.path(), pool, &kept).await;
        let _held = unheard(&hub, &main).await;
        let (item, notice) = answered(&hub, &main, None).await;
        let seq = row(&kept, &notice).await.seq;
        assert!(kept.store.close_words(seq, HANDED_BACK).await.unwrap());
        write_config(&hub.overseer, CLASSIC);
        hub.crew.answers_lost_before(Utc::now()).await;
        assert!(is_open(&hub, item).await);
    })
    .await;
}

/// An answer a round had, handed back by an earlier build, is told of once
/// as a hub starts, and its question stays closed: closed then, or since.
#[tokio::test(flavor = "multi_thread")]
async fn an_answer_a_round_had_is_told_of_and_not_asked_for_again() {
    use workforce_desk::open_item::ClosedBy;
    for since in [false, true] {
        on_postgres(|pool, kept| async move {
            let dir = tempfile::tempdir().unwrap();
            let (hub, main) = started(dir.path(), pool, &kept).await;
            let _held = unheard(&hub, &main).await;
            let (item, notice) = answered(&hub, &main, None).await;
            let notice = undated(&kept, notice).await;
            let seq = row(&kept, &notice).await.seq;
            let given = kept.store.give(main.id, &[seq], "round-1").await.unwrap();
            assert_eq!(given, [seq]);
            assert!(kept.store.close_words(seq, HANDED_BACK).await.unwrap());
            if since {
                let store = hub.d.store();
                assert!(store.item_reopen(item).await.unwrap());
                let why = format!("{}{SAID}", workforce_desk::goal::YOU_ANSWERED);
                let closed = store.item_close(item, ClosedBy::Person, &why).await;
                assert!(closed.unwrap().is_some());
            }
            write_config(&hub.overseer, CLASSIC);
            hub.crew.answers_lost_before(Utc::now()).await;
            hub.crew.answers_lost_before(Utc::now()).await;
            let asked = "Which bucket is it?";
            eventually("told of", async || {
                (told(&hub, &[asked, MAYBE]) == 1).then_some(())
            })
            .await;
            hub.ready().await;
            assert_eq!(told(&hub, &[asked]), 1, "{since}: once");
            assert!(!is_open(&hub, item).await, "{since}");
            assert_eq!(rounds_on(&hub, SAID).await, 0);
        })
        .await;
    }
}

/// While its notice can't be read an answer is neither asked for again nor
/// told of: what is due is done once it can be.
#[tokio::test(flavor = "multi_thread")]
async fn an_answer_is_looked_for_until_its_notice_is_read() {
    for had in [false, true] {
        on_postgres(|pool, kept| async move {
            let dir = tempfile::tempdir().unwrap();
            let (hub, main) = started(dir.path(), pool, &kept).await;
            let _held = unheard(&hub, &main).await;
            let (item, notice) = answered(&hub, &main, None).await;
            let seq = row(&kept, &notice).await.seq;
            if had {
                kept.store.give(main.id, &[seq], "round-1").await.unwrap();
            }
            assert!(kept.store.close_words(seq, HANDED_BACK).await.unwrap());
            write_config(&hub.overseer, CLASSIC);
            let sql = async |sql: &str| {
                let rows = kept.rows.get().await.unwrap();
                rows.batch_execute(sql).await.unwrap();
            };
            sql("ALTER TABLE inbox RENAME TO inbox_away").await;
            hub.crew.answers_lost_before(Utc::now()).await;
            assert!(!is_open(&hub, item).await, "{had}: not asked unread");
            assert_eq!(told(&hub, &["Which bucket is it?"]), 0, "{had}");
            sql("ALTER TABLE inbox_away RENAME TO inbox").await;
            eventually("read", async || {
                let due = match had {
                    true => told(&hub, &["Which bucket is it?", MAYBE]) == 1,
                    false => is_open(&hub, item).await,
                };
                due.then_some(())
            })
            .await;
            assert_eq!(is_open(&hub, item).await, !had, "{had}");
        })
        .await;
    }
}

/// An answer whose notice is never read is told of, its question closed.
#[tokio::test(flavor = "multi_thread")]
async fn an_answer_whose_notice_is_never_read_is_told_of() {
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let (hub, main) = started(dir.path(), pool, &kept).await;
        let _held = unheard(&hub, &main).await;
        let (item, _) = answered(&hub, &main, None).await;
        write_config(&hub.overseer, CLASSIC);
        let closed = hub.d.store().open_item(item).await.unwrap().unwrap();
        let rows = kept.rows.get().await.unwrap();
        let away = "ALTER TABLE inbox RENAME TO inbox_away";
        rows.batch_execute(away).await.unwrap();
        hub.crew
            .answer_looked_for(
                &hub.overseer,
                PERSON,
                &closed,
                SAID,
                std::time::Duration::ZERO,
            )
            .await;
        let says = |m: &&SessionMessage| m.content.contains("I couldn't check whether your answer");
        assert_eq!(dm(&hub).messages.iter().filter(says).count(), 1);
        assert!(!is_open(&hub, item).await);
    })
    .await;
}

/// An answer a child passed to main is asked for again as main's copy says:
/// not when the child had it.
#[tokio::test(flavor = "multi_thread")]
async fn an_answer_a_child_passed_on_is_asked_for_again_unless_it_had_it() {
    for had in [true, false] {
        on_postgres(|pool, kept| async move {
            let dir = tempfile::tempdir().unwrap();
            let (hub, main) = started(dir.path(), pool, &kept).await;
            let store = &kept.store;
            let child = store.ensure_child(Uuid::new_v4(), &main, None, "row-1");
            let child = child.await.unwrap();
            let _held = [unheard(&hub, &main).await, unheard(&hub, &child).await];
            let (item, notice) = answered(&hub, &main, None).await;
            let seq = row(&kept, &notice).await.seq;
            let rows = kept.rows.get().await.unwrap();
            let to = "UPDATE inbox SET conversation = $2 WHERE seq = $1";
            assert_eq!(rows.execute(to, &[&seq, &child.id]).await.unwrap(), 1);
            if had {
                store.give(child.id, &[seq], "round-1").await.unwrap();
                store.release(child.id, None).await.unwrap();
            }
            retire(&hub.bosses, main.id).await.unwrap();
            let copy = eventually("passed to main", async || {
                let passed = store.pending(main.id, 10).await.unwrap();
                passed.into_iter().find(|n| n.notice.text.contains(SAID))
            })
            .await;
            assert!(store.close_words(copy.seq, HANDED_BACK).await.unwrap());
            write_config(&hub.overseer, CLASSIC);
            hub.crew.answers_lost_before(Utc::now()).await;
            if had {
                eventually("told of", async || {
                    (told(&hub, &["Which bucket is it?", MAYBE]) == 1).then_some(())
                })
                .await;
            }
            assert_eq!(is_open(&hub, item).await, !had, "{had}");
        })
        .await;
    }
}

/// The same answer given again is not kept by the notice of the first, one
/// that doesn't say when: its question is open again as a hub starts.
#[tokio::test(flavor = "multi_thread")]
async fn an_answer_given_again_is_not_kept_by_an_earlier_one() {
    use workforce_desk::open_item::ClosedBy;
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let (hub, main) = started(dir.path(), pool, &kept).await;
        let _held = unheard(&hub, &main).await;
        let _telling = untold(&hub, &main).await;
        let (item, first) = answered(&hub, &main, None).await;
        undated(&kept, first).await;
        let store = hub.d.store();
        assert!(store.item_reopen(item).await.unwrap());
        // Closed with it once more, by no notice.
        let why = format!("{}{SAID}", workforce_desk::goal::YOU_ANSWERED);
        let closed = store.item_close(item, ClosedBy::Person, &why).await;
        assert!(closed.unwrap().is_some());
        write_config(&hub.overseer, CLASSIC);
        hub.crew.answers_lost_before(Utc::now()).await;
        assert!(is_open(&hub, item).await);
    })
    .await;
}

/// An answer whose notice doesn't say when, its item opened and closed since:
/// it has its line while it is what closed it, and none once something else is.
#[tokio::test(flavor = "multi_thread")]
async fn an_undated_answer_stands_while_it_closes_its_item() {
    use workforce_desk::open_item::{ClosedBy, DROPPED_WHY};
    let same = format!("{}{SAID}", workforce_desk::goal::YOU_ANSWERED);
    for (why, stands) in [(same.as_str(), true), (DROPPED_WHY, false)] {
        on_postgres(|pool, kept| async move {
            let dir = tempfile::tempdir().unwrap();
            let (hub, main) = started(dir.path(), pool, &kept).await;
            let held = unheard(&hub, &main).await;
            let (item, notice) = answered(&hub, &main, None).await;
            let notice = undated(&kept, notice).await;
            let store = hub.d.store();
            assert!(store.item_reopen(item).await.unwrap());
            let closed = store.item_close(item, ClosedBy::Person, why).await;
            assert!(closed.unwrap().is_some());
            write_config(&hub.overseer, CLASSIC);
            held.release().await;
            let note = done(&hub, &kept, &notice).await;
            assert_eq!(note.as_deref() == Some(TOLD), stands, "{why}: {note:?}");
            let about = told(&hub, &["Which bucket is it?"]);
            assert_eq!(about, usize::from(stands), "{why}");
            assert_eq!(is_open(&hub, item).await, stands, "{why}");
        })
        .await;
    }
}

/// Words a child passed to main have one line, which says what the child's
/// own row does.
#[tokio::test(flavor = "multi_thread")]
async fn words_a_child_passed_to_main_are_told_of_once() {
    for (had, says) in [(true, MAYBE), (false, NOT_HAD)] {
        on_postgres(|pool, kept| async move {
            let dir = tempfile::tempdir().unwrap();
            let (hub, main) = started(dir.path(), pool, &kept).await;
            let child = kept
                .store
                .ensure_child(Uuid::new_v4(), &main, None, "row-1")
                .await
                .unwrap();
            let held = [unheard(&hub, &main).await, unheard(&hub, &child).await];
            let id = Uuid::new_v4();
            let said = persons(&child, id, SAID);
            let seq = kept.store.record(&said).await.unwrap().unwrap();
            if had {
                kept.store.give(child.id, &[seq], "round-1").await.unwrap();
                kept.store.release(child.id, None).await.unwrap();
            }
            retire(&hub.bosses, main.id).await.unwrap();
            let copy = eventually("passed to main", async || {
                let passed = kept.store.pending(main.id, 10).await.unwrap();
                passed.into_iter().find(|n| n.notice.text.contains(SAID))
            })
            .await;
            assert_eq!(copy.gives, 0, "the copy's own count");

            let telling = untold(&hub, &main).await;
            write_config(&hub.overseer, CLASSIC);
            let sent = match had {
                true => Resent::Had,
                false => Resent::As(again_id(id)),
            };
            assert_eq!(again(&hub, id).await, sent, "by what the child had");
            for held in held {
                held.release().await;
            }
            telling.release().await;
            assert_eq!(done(&hub, &kept, &copy.notice).await.as_deref(), Some(TOLD));
            assert_eq!(told(&hub, &[SAID, says]), 1);
            assert_eq!(told(&hub, &[SAID]), 1, "and once");
            assert_eq!(rounds_on(&hub, SAID).await, 0);
        })
        .await;
    }
}

/// Words a child read aren't heard again, whatever main's rows of them say.
#[tokio::test(flavor = "multi_thread")]
async fn words_a_child_read_are_not_heard_again() {
    for (event, closed) in [("told", None), ("wrote", Some(HANDED_BACK))] {
        on_postgres(|pool, kept| async move {
            let dir = tempfile::tempdir().unwrap();
            let (hub, main) = started(dir.path(), pool, &kept).await;
            let store = &kept.store;
            let child = store.ensure_child(Uuid::new_v4(), &main, None, "row-1");
            let child = child.await.unwrap();
            let _held = [unheard(&hub, &main).await, unheard(&hub, &child).await];
            let id = Uuid::new_v4();
            let said = persons(&child, id, SAID);
            let seq = store.record(&said).await.unwrap().unwrap();
            store.give(child.id, &[seq], "round-1").await.unwrap();
            store.settle(child.id, "round-1").await.unwrap();
            let of_it = NewNotice {
                kind: NoticeKind::Channel,
                dedupe: format!("channel:{}:{event}:{}", child.id, said.dedupe),
                ..persons(&main, id, SAID)
            };
            let seq = store.record(&of_it).await.unwrap().unwrap();
            if let Some(note) = closed {
                assert!(store.close_words(seq, note).await.unwrap());
            }
            write_config(&hub.overseer, CLASSIC);
            assert_eq!(again(&hub, id).await, Resent::Had, "{event}");
            hub.ready().await;
            assert_eq!(again(&hub, id).await, Resent::Had, "{event}, swept");
            assert_eq!(told(&hub, &[SAID]), 0, "{event}");
        })
        .await;
    }
}

/// A row that only shows a message sent again is no turn's: it is asked as new.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_only_shown_is_let_in() {
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let (hub, main) = started(dir.path(), pool, &kept).await;
        let id = Uuid::new_v4();
        let notice = persons(&main, id, SAID);
        left_waiting(&hub, &main, &notice, CLASSIC).await;
        done(&hub, &kept, &notice).await;
        let sent = again_id(id).to_string();
        let mut shown = SessionMessage::user(SAID, Some(&sent), None, None);
        shown.desk = Some(DeskMark {
            noticed: true,
            ..DeskMark::default()
        });
        let mut now = dm(&hub);
        now.messages.push(shown);
        hub.overseer.sessions.save(&now).unwrap();

        assert_eq!(again(&hub, id).await, Resent::As(again_id(id)));
        let now = sent_again_in(&hub.overseer, now, &sent, true).unwrap();
        assert_eq!(unanswered_question(&now, &sent), None, "asked as new");
    })
    .await;
}

/// Two hubs over the same sessions keep one line, and run no round.
#[test]
fn two_hubs_keep_one_line() {
    on_a_runtime(async {
        on_postgres(|pool, kept| async move {
            let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
            let (hubs, main) = two_hubs(&dirs, &pool, &kept).await;
            let [one, two] = &hubs;

            let notice = persons(&main, Uuid::new_v4(), SAID);
            let held = unheard(one, &main).await;
            let there = TurnsClaim::take(&two.bosses, &two.overseer.sessions, main.id).unwrap();
            assert!(there.is_none(), "held off in both");
            kept.store.record(&notice).await.unwrap().unwrap();
            for hub in [one, two] {
                write_config(&hub.overseer, CLASSIC);
            }
            held.release().await;

            eventually("done", async || {
                swept_together([one, two, one]).await;
                let row = row(&kept, &notice).await;
                (row.state == NoticeState::Done).then_some(())
            })
            .await;
            swept_together([two, one, two]).await;
            assert_eq!(told(one, &[SAID, NOT_HAD]), 1);
            assert_eq!(told(one, &[SAID]), 1);
            for hub in [one, two] {
                assert_eq!(rounds_on(hub, SAID).await, 0);
            }
        })
        .await;
    });
}

/// Closed words stay so, whatever a turn that had them does.
#[tokio::test(flavor = "multi_thread")]
async fn closed_words_stay_closed() {
    on_both(|name, store| async move {
        let key = BossKey::main(BOSS, PERSON);
        let main = store.ensure(Uuid::new_v4(), &key).await.unwrap();
        let notice = persons(&main, Uuid::new_v4(), SAID);
        let seq = store.record(&notice).await.unwrap().unwrap();
        store.give(main.id, &[seq], "round-1").await.unwrap();
        store.leave(main.id, HANDED_BACK).await.unwrap();
        assert!(store.close_words(seq, TOLD).await.unwrap(), "{name}");
        assert!(!store.close_words(seq, RESENT).await.unwrap(), "{name}");
        assert_eq!(store.regive(main.id, "round-1", "r-2").await.unwrap(), 0);
        assert_eq!(store.release(main.id, None).await.unwrap(), 0, "{name}");
        assert_eq!(store.withdraw(main.id, "round-1").await.unwrap(), 0);
        assert!(!store.mark_left(seq).await.unwrap(), "{name}");
        let now = store.noticed(main.id, &notice.dedupe).await;
        let now = now.unwrap().unwrap();
        assert_eq!(now.state, NoticeState::Done, "{name}");
        assert_eq!(now.note.as_deref(), Some(TOLD), "{name}");
    })
    .await;
}

/// A switch marks the person's words, in main, in a child or passed on by one,
/// and closes the rest, in both stores.
#[tokio::test(flavor = "multi_thread")]
async fn a_switch_marks_the_persons_words_and_closes_the_rest() {
    on_both(|name, store| async move {
        let bosses = Bosses::local(Arc::clone(&store));
        let key = BossKey::main(BOSS, PERSON);
        let main = store.ensure(Uuid::new_v4(), &key).await.unwrap();
        let child = store.ensure_child(Uuid::new_v4(), &main, None, "row-1");
        let child = child.await.unwrap();
        let of = |kind, dedupe: String| NewNotice {
            kind,
            text: dedupe.clone(),
            dedupe,
            ..persons(&main, Uuid::new_v4(), "")
        };
        let item = Uuid::new_v4();
        let answer = answered_key(item, "Tomorrow", Some(Utc::now()));
        let passed = format!("channel:{}:wrote", child.id);
        let words = [
            persons(&main, Uuid::new_v4(), "said in main"),
            persons(&child, Uuid::new_v4(), "said in a child"),
            of(NoticeKind::Channel, format!("{passed}:dm:1")),
            of(NoticeKind::Channel, format!("{passed}:{answer}")),
            of(NoticeKind::PersonElsewhere, answer),
        ];
        let others = [
            of(NoticeKind::TurnEnd, "ended".into()),
            of(NoticeKind::PersonElsewhere, format!("item:{item}:dropped")),
            of(NoticeKind::Channel, format!("{passed}:item:{item}:dropped")),
        ];
        for n in words.iter().chain(&others) {
            store.record(n).await.unwrap().unwrap();
        }
        // To classic, and then to another scope.
        for left in [false, true] {
            let now = store.conversation(main.id).await.unwrap().unwrap();
            switched_off(&bosses, &now, left).await.unwrap();
            for n in &words {
                let row = store.noticed(n.conversation, &n.dedupe).await;
                let row = row.unwrap().unwrap();
                assert!(row.left(), "{name}, scope {left}: {row:?}");
                let c = n.conversation;
                let given = store.give(c, &[row.seq], "round-1").await.unwrap();
                assert!(given.is_empty(), "{name}: {row:?}");
                assert!(store.pending(c, 10).await.unwrap().is_empty(), "{name}");
            }
            for n in &others {
                let row = store.noticed(n.conversation, &n.dedupe).await;
                let row = row.unwrap().unwrap();
                assert_eq!(row.state, NoticeState::Done, "{name}: {row:?}");
            }
        }
        // The child closed, its own are found still.
        retire(&bosses, main.id).await.unwrap();
        let left = store.words_left(main.id).await.unwrap();
        assert_eq!(left.len(), words.len(), "{name}: {left:?}");
        for n in &left {
            assert!(store.close_words(n.seq, TOLD).await.unwrap(), "{name}");
        }
        assert!(store.words_left(main.id).await.unwrap().is_empty());
    })
    .await;
}

/// The ask `id`, as the store has it.
async fn ask(store: &dyn BossStore, id: Uuid) -> WorkItem {
    store.item(id).await.unwrap().expect("on the work list")
}

/// The person's `text`, sent as `id` in the thread on the row `row-1` of
/// `main`'s DM, given the helper there, whose turns are held.
async fn in_a_thread(
    hub: &Hub,
    main: &Conversation,
    id: Uuid,
    text: &str,
) -> (Conversation, NewNotice, TurnsClaim) {
    let sessions = hub.overseer.sessions.as_ref();
    let thread = workforce_common::channels::desk::dm_thread_channel("row-1");
    let thread = sessions.get_or_create(&thread, PERSON, BOSS).unwrap();
    sessions.save(&thread).unwrap();
    let thread: Uuid = thread.id.parse().unwrap();
    let held = eventually("the thread's turns held off", async || {
        TurnsClaim::take(&hub.bosses, &hub.overseer.sessions, thread).unwrap()
    })
    .await;
    let heard = NewNotice {
        conversation: thread,
        dedupe: Via::Thread("row-1").dedupe(&id.to_string()),
        ..persons(main, id, text)
    };
    // As the person's words are kept there before a round has them.
    let mut shown = SessionMessage::user(text, Some(&id.to_string()), None, None);
    shown.desk = Some(DeskMark {
        noticed: true,
        ..DeskMark::default()
    });
    let at = (thread, "row-1");
    let given = on_row(
        &hub.bosses,
        sessions,
        main,
        at,
        (&heard, &shown),
        chrono_tz::UTC,
    );
    let (helper, _) = given.await.unwrap().expect("a helper there");
    assert_eq!(helper.id, thread);
    (helper, heard, held)
}

/// Switches the boss back, until its conversation runs again, and checks
/// that no round is about [`SAID`].
async fn switched_back(hub: &Hub, kept: &Kept, main: &Conversation) {
    write_config(&hub.overseer, &conversing(""));
    eventually("running again", async || {
        hub.ready().await;
        let c = kept.store.conversation(main.id).await.unwrap().unwrap();
        c.pause.is_none().then_some(())
    })
    .await;
    hub.bosses.bus.kick(main.id).await;
    hub.ready().await;
    assert_eq!(rounds_on(hub, SAID).await, 0);
}

/// Words closed unheard have their ask dropped with them, those a child
/// passed to main too, and other words' asks are left as they are.
#[tokio::test(flavor = "multi_thread")]
async fn words_closed_unheard_have_their_ask_dropped() {
    on_both(|name, store| async move {
        let bosses = Bosses::local(Arc::clone(&store));
        let key = BossKey::main(BOSS, PERSON);
        let main = store.ensure(Uuid::new_v4(), &key).await.unwrap();
        let child = store.ensure_child(Uuid::new_v4(), &main, None, "row-1");
        let child = child.await.unwrap();
        let passed = persons(&child, Uuid::new_v4(), SAID);
        store.record(&passed).await.unwrap().unwrap();
        retire(&bosses, main.id).await.unwrap();
        let mut asked = Vec::new();
        for text in [FIRST, LATER] {
            let own = persons(&main, Uuid::new_v4(), text);
            store.record(&own).await.unwrap().unwrap();
            let row = store.noticed(main.id, &own.dedupe).await.unwrap().unwrap();
            asks::track(store.as_ref(), &main, &[row]).await.unwrap();
            asked.push(asks::ask_id(main.id, &own.dedupe));
        }
        let (own, other) = (asked[0], asked[1]);
        let passed = asks::ask_id(child.id, &passed.dedupe);
        for id in [passed, own, other] {
            assert_eq!(ask(store.as_ref(), id).await.state, ItemState::Open);
        }

        let now = store.conversation(main.id).await.unwrap().unwrap();
        switched_off(&bosses, &now, false).await.unwrap();
        let left = store.words_left(main.id).await.unwrap();
        assert_eq!(left.len(), 3, "{name}: {left:?}");
        let closed: Vec<i64> = left
            .iter()
            .filter(|n| !n.notice.text.contains(LATER))
            .map(|n| n.seq)
            .collect();
        assert_eq!(closed.len(), 2, "{name}: {left:?}");
        store.close_unheard(main.id, &closed, TOLD).await.unwrap();

        for id in [passed, own] {
            let ask = ask(store.as_ref(), id).await;
            assert_eq!(ask.state, ItemState::Dropped, "{name}: {ask:?}");
            assert_eq!(ask.evidence.as_deref(), Some(TOLD), "{name}");
            assert_eq!(ask.done_at, None, "{name}: nothing was done");
        }
        let other = ask(store.as_ref(), other).await;
        assert_eq!(other.state, ItemState::Open, "{name}: {other:?}");
        let left = store.words_left(main.id).await.unwrap();
        assert_eq!(left.len(), 1, "{name}: {left:?}");
    })
    .await;
}

/// An ask that was taken up, or whose words a round had, stays as it is.
#[tokio::test(flavor = "multi_thread")]
async fn an_ask_taken_up_stays_as_its_words_are_closed() {
    on_both(|name, store| async move {
        let key = BossKey::main(BOSS, PERSON);
        let main = store.ensure(Uuid::new_v4(), &key).await.unwrap();
        let child = store.ensure_child(Uuid::new_v4(), &main, None, "row-1");
        let child = child.await.unwrap();
        let had = [
            "given",
            "replied",
            "carried",
            "doing",
            "another's",
            "handed on",
            "under it",
            "at work",
        ];
        for how in had.into_iter().chain(["untouched"]) {
            let said = persons(&main, Uuid::new_v4(), how);
            let seq = store.record(&said).await.unwrap().unwrap();
            let row = store.noticed(main.id, &said.dedupe).await.unwrap().unwrap();
            asks::track(store.as_ref(), &main, &[row]).await.unwrap();
            let id = asks::ask_id(main.id, &said.dedupe);
            let open = ask(store.as_ref(), id).await;
            let saved = |item: WorkItem| {
                let store = Arc::clone(&store);
                async move { store.save_item(&item).await.unwrap().unwrap() }
            };
            match how {
                "given" => {
                    store.give(main.id, &[seq], "round-1").await.unwrap();
                }
                "replied" => store.replied(&[id], Utc::now()).await.unwrap(),
                "carried" => {
                    let at = store.now().await.unwrap();
                    let back = NewNotice {
                        kind: NoticeKind::CarryOn,
                        dedupe: "carry_on:1".into(),
                        ..persons(&main, Uuid::new_v4(), "")
                    };
                    assert!(store.carry(id, None, at).await.unwrap(), "{name}");
                    let fired = store.fire_carry(id, at, Some(&back)).await;
                    assert!(fired.unwrap().is_some(), "{name}");
                }
                "doing" => {
                    saved(WorkItem {
                        state: ItemState::Doing,
                        ..open
                    })
                    .await;
                }
                "another's" => {
                    saved(WorkItem {
                        holder: Holder::Session(Uuid::new_v4()),
                        ..open
                    })
                    .await;
                }
                "handed on" => {
                    assert!(store.hand(id, child.id).await.unwrap(), "{name}");
                }
                "under it" => {
                    let part = WorkItem {
                        id: Uuid::new_v4(),
                        parent: Some(id),
                        kind: ItemKind::Task,
                        source: None,
                        ..open
                    };
                    store.add_item(&part).await.unwrap();
                }
                "at work" => {
                    let (since, session) = (open.created_at, Uuid::new_v4().to_string());
                    let due = since + Duration::hours(1);
                    let wait = crate::boss::work::waits::waiting_on(&session, since, due);
                    assert!(store.rewait(&open, &wait).await.unwrap(), "{name}");
                }
                _ => {}
            }
            let before = ask(store.as_ref(), id).await;
            store.leave(main.id, HANDED_BACK).await.unwrap();
            store.close_unheard(main.id, &[seq], TOLD).await.unwrap();
            let row = store.noticed(main.id, &said.dedupe).await.unwrap().unwrap();
            assert_eq!(row.state, NoticeState::Done, "{name}, {how}");
            let now = ask(store.as_ref(), id).await;
            match how {
                "untouched" => assert_eq!(now.state, ItemState::Dropped, "{name}"),
                _ => assert_eq!(now, before, "{name}, {how}"),
            }
            let taken = asks::taken_up(store.as_ref(), &said).await.unwrap();
            let of_ask = !["given", "untouched"].contains(&how);
            assert_eq!(taken, of_ask, "{name}, {how}");
        }
    })
    .await;
}

/// Words closed unheard leave no ask open, whether a round that read them
/// adds it before or after.
#[tokio::test(flavor = "multi_thread")]
async fn an_ask_added_as_its_words_are_closed_is_not_left_open() {
    on_both(|name, store| async move {
        let key = BossKey::main(BOSS, PERSON);
        let main = store.ensure(Uuid::new_v4(), &key).await.unwrap();
        let child = store.ensure_child(Uuid::new_v4(), &main, None, "row-1");
        let child = child.await.unwrap();
        for (c, after) in [
            (&main, true),
            (&main, false),
            (&child, true),
            (&child, false),
        ] {
            let said = persons(c, Uuid::new_v4(), SAID);
            let seq = store.record(&said).await.unwrap().unwrap();
            let read = store.pending(c.id, 10).await.unwrap();
            assert_eq!(read.len(), 1, "{name}: {read:?}");
            if !after {
                asks::track(store.as_ref(), c, &read).await.unwrap();
            }
            store.leave(c.id, HANDED_BACK).await.unwrap();
            store.close_unheard(main.id, &[seq], TOLD).await.unwrap();
            if after {
                asks::track(store.as_ref(), c, &read).await.unwrap();
            }
            let given = store.give(c.id, &[seq], "round-1").await.unwrap();
            assert!(given.is_empty(), "{name}, after {after}: {given:?}");
            let id = asks::ask_id(c.id, &said.dedupe);
            let left = ask(store.as_ref(), id).await;
            assert_eq!(left.state, ItemState::Dropped, "{name}, after {after}");
            let open = store.items(main.id, true).await.unwrap();
            assert!(open.is_empty(), "{name}, after {after}: {open:?}");
        }
    })
    .await;
}

/// Closing words unheard waits for an ask of theirs still being added, and
/// drops it.
#[tokio::test(flavor = "multi_thread")]
async fn closing_words_waits_for_their_ask_being_added() {
    on_postgres(|_pool, kept| async move {
        let store = Arc::clone(&kept.store);
        let key = BossKey::main(BOSS, PERSON);
        let main = store.ensure(Uuid::new_v4(), &key).await.unwrap();
        let said = persons(&main, Uuid::new_v4(), SAID);
        let seq = store.record(&said).await.unwrap().unwrap();
        store.leave(main.id, HANDED_BACK).await.unwrap();
        let own = asks::asked(main.id, main.id, &said, Utc::now()).unwrap();

        let mut adding = kept.rows.get().await.unwrap();
        let adding = adding.transaction().await.unwrap();
        let add = "INSERT INTO work_items (id, conversation, kind, title, state, holder, source, \
                       created_at, updated_at) \
                   VALUES ($1, $2, 'ask', $3, 'open', 'boss', $4, now(), now())";
        adding
            .execute(add, &[&own.id, &main.id, &own.title, &own.source])
            .await
            .unwrap();
        let closing = tokio::spawn({
            let store = Arc::clone(&store);
            async move { store.close_unheard(main.id, &[seq], TOLD).await }
        });
        let looks = kept.rows.get().await.unwrap();
        eventually("the closing waits", async || {
            let waits = "SELECT count(*) FROM pg_stat_activity \
                         WHERE datname = current_database() AND wait_event_type = 'Lock'";
            let waits: i64 = looks.query_one(waits, &[]).await.unwrap().get(0);
            (waits > 0).then_some(())
        })
        .await;
        adding.commit().await.unwrap();
        closing.await.unwrap().unwrap();
        let left = ask(store.as_ref(), own.id).await;
        assert_eq!(left.state, ItemState::Dropped, "{left:?}");
    })
    .await;
}

/// The ask of words a child passed to main, over a switch and back: gone
/// with a line that says nothing was done, kept with one that says
/// something may have been. Sent again meanwhile, they are heard anew only
/// when nothing was.
#[tokio::test(flavor = "multi_thread")]
async fn the_ask_of_words_passed_on_goes_as_their_line_says() {
    for (how, says, state) in [
        ("unheard", NOT_HAD, ItemState::Dropped),
        ("given", MAYBE, ItemState::Open),
        ("replied", MAYBE, ItemState::Open),
    ] {
        on_postgres(|pool, kept| async move {
            let dir = tempfile::tempdir().unwrap();
            let (hub, main) = started(dir.path(), pool, &kept).await;
            let store = &kept.store;
            let child = store.ensure_child(Uuid::new_v4(), &main, None, "row-1");
            let child = child.await.unwrap();
            let held = [unheard(&hub, &main).await, unheard(&hub, &child).await];
            let sent = Uuid::new_v4();
            let said = persons(&child, sent, SAID);
            let seq = store.record(&said).await.unwrap().unwrap();
            if how == "given" {
                store.give(child.id, &[seq], "round-1").await.unwrap();
                store.release(child.id, None).await.unwrap();
            }
            retire(&hub.bosses, main.id).await.unwrap();
            let id = asks::ask_id(child.id, &said.dedupe);
            assert_eq!(ask(store.as_ref(), id).await.state, ItemState::Open);
            if how == "replied" {
                store.replied(&[id], Utc::now()).await.unwrap();
            }
            let copy = NewNotice {
                dedupe: format!("channel:{}:wrote:{}", child.id, said.dedupe),
                ..persons(&main, Uuid::new_v4(), SAID)
            };
            assert_eq!(row(&kept, &copy).await.gives, 0, "{how}");

            let telling = untold(&hub, &main).await;
            write_config(&hub.overseer, CLASSIC);
            let taken = match how {
                "unheard" => Resent::As(again_id(sent)),
                _ => Resent::Had,
            };
            assert_eq!(again(&hub, sent).await, taken, "{how}");
            for held in held {
                held.release().await;
            }
            telling.release().await;
            assert_eq!(done(&hub, &kept, &copy).await.as_deref(), Some(TOLD));
            assert_eq!(told(&hub, &[SAID, says]), 1, "{how}");
            assert_eq!(told(&hub, &[SAID]), 1, "{how}, and once");
            assert_eq!(ask(store.as_ref(), id).await.state, state, "{how}");
            switched_back(&hub, &kept, &main).await;
            assert_eq!(ask(store.as_ref(), id).await.state, state, "{how}, back");
        })
        .await;
    }
}

/// The ask a helper is started on for words in a thread goes with them when
/// no round had them.
#[tokio::test(flavor = "multi_thread")]
async fn the_ask_of_words_in_a_thread_goes_with_them() {
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let (hub, main) = started(dir.path(), pool, &kept).await;
        let (helper, said, held) = in_a_thread(&hub, &main, Uuid::new_v4(), SAID).await;
        let id = asks::ask_id(helper.id, &said.dedupe);
        let open = ask(kept.store.as_ref(), id).await;
        assert_eq!(
            (open.state, open.held_by),
            (ItemState::Open, Some(helper.id))
        );

        write_config(&hub.overseer, CLASSIC);
        held.release().await;
        assert_eq!(done(&hub, &kept, &said).await.as_deref(), Some(TOLD));
        assert_eq!(told(&hub, &[SAID, NOT_HAD]), 1);
        let gone = ask(kept.store.as_ref(), id).await;
        assert_eq!(gone.state, ItemState::Dropped, "{gone:?}");
        switched_back(&hub, &kept, &main).await;
        let open = kept.store.items(main.id, true).await.unwrap();
        assert!(!open.iter().any(asks::is_ask), "{open:?}");
    })
    .await;
}

/// The line about words sent to a helper that had ended is of their words
/// alone.
#[tokio::test(flavor = "multi_thread")]
async fn a_line_about_words_to_an_ended_helper_is_of_them_alone() {
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let (hub, main) = started(dir.path(), pool, &kept).await;
        let mains = unheard(&hub, &main).await;
        let (helper, _, held) = in_a_thread(&hub, &main, Uuid::new_v4(), FIRST).await;
        assert!(ended(&hub.bosses, &helper).await.unwrap());
        let helper = kept.store.conversation(helper.id).await.unwrap().unwrap();
        let id = Uuid::new_v4();
        let said = NewNotice {
            dedupe: Via::Thread("row-1").dedupe(&id.to_string()),
            ..persons(&helper, id, SAID)
        };
        wrote_to_main(&hub.bosses, &helper, &said, SAID)
            .await
            .unwrap();
        let copy = NewNotice {
            dedupe: format!("channel:{}:wrote:{}", helper.id, said.dedupe),
            ..persons(&main, id, SAID)
        };
        let beside = "on your work list";
        assert!(row(&kept, &copy).await.notice.text.contains(beside));
        let there = kept.store.noticed(helper.id, &said.dedupe).await.unwrap();
        assert!(there.is_none(), "no row of the helper's");

        write_config(&hub.overseer, CLASSIC);
        for held in [mains, held] {
            held.release().await;
        }
        assert_eq!(done(&hub, &kept, &copy).await.as_deref(), Some(TOLD));
        assert_eq!(told(&hub, &[SAID, NOT_HAD]), 1);
        assert_eq!(told(&hub, &[beside]), 0);
        let lines = dm(&hub).messages;
        let line = lines
            .iter()
            .find(|m| m.role == MessageRole::Assistant && m.content.contains(SAID));
        assert!(line.unwrap().content.ends_with(SAID), "{line:?}");
    })
    .await;
}

/// A helper whose turn fails once its words are marked ends as one whose
/// request is done: main is told so, and the ask stays closed.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_helpers_closed_ask_stays_closed_once_its_words_are_marked() {
    on_both(|name, store| async move {
        let bosses = Bosses::local(Arc::clone(&store));
        let key = BossKey::main(BOSS, PERSON);
        let main = store.ensure(Uuid::new_v4(), &key).await.unwrap();
        let id = Uuid::new_v4();
        let said = NewNotice {
            conversation: id,
            ..persons(&main, Uuid::new_v4(), SAID)
        };
        let own = asks::asked(id, main.id, &said, Utc::now()).unwrap();
        let own = store.add_item(&own).await.unwrap();
        store
            .ensure_helper(id, &main, own.id, "row-1")
            .await
            .unwrap();
        let started = store.start_helper(id, 0, own.id, std::slice::from_ref(&said));
        let helper = started.await.unwrap().unwrap();
        let seq = store.noticed(id, &said.dedupe).await.unwrap().unwrap().seq;
        store.give(id, &[seq], "round-1").await.unwrap();
        let closed = WorkItem {
            state: ItemState::Done,
            evidence: Some("PR 12 merged".into()),
            done_at: Some(Utc::now()),
            ..ask(store.as_ref(), own.id).await
        };
        store.save_item(&closed).await.unwrap().unwrap();

        let now = store.conversation(main.id).await.unwrap().unwrap();
        switched_off(&bosses, &now, false).await.unwrap();
        failed(&bosses, &helper, "its model failed").await.unwrap();

        let told = store.pending(main.id, 10).await.unwrap();
        let told: Vec<_> = told
            .iter()
            .filter_map(|n| event_of(&n.notice.dedupe))
            .map(|event| event.as_str())
            .collect();
        assert_eq!(told, [Event::Answered.as_str()], "{name}");
        let now = ask(store.as_ref(), own.id).await;
        assert_eq!(now.state, ItemState::Done, "{name}: {now:?}");
        let left = store.words_left(main.id).await.unwrap();
        assert_eq!(left.len(), 1, "{name}: {left:?}");
    })
    .await;
}

/// A session's notice is done at a switch.
#[tokio::test(flavor = "multi_thread")]
async fn a_sessions_notice_is_done_at_a_switch() {
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let (hub, main) = started(dir.path(), pool, &kept).await;
        let notice = NewNotice {
            kind: NoticeKind::TurnEnd,
            text: "Ticket 1 finished.".into(),
            dedupe: "ended".into(),
            ..persons(&main, Uuid::new_v4(), "")
        };
        // It may be the Watch's: looked for there too.
        let watch = hub.watch().await;
        let there = unheard(&hub, &watch).await;
        left_waiting(&hub, &main, &notice, CLASSIC).await;
        there.release().await;
        let gives = eventually("the notice done", async || {
            hub.ready().await;
            for c in [main.id, watch.id] {
                let row = kept.store.noticed(c, "ended").await.unwrap();
                if let Some(row) = row.filter(|n| n.state == NoticeState::Done) {
                    return Some(row.gives);
                }
            }
            None
        })
        .await;
        assert_eq!(gives, 0, "never given to a turn");
        assert_eq!(told(&hub, &["Ticket 1 finished."]), 0);
    })
    .await;
}

/// A boss switched back stays paused, over sweeps and a restart, until its
/// person has their line; what they write meanwhile runs after.
#[tokio::test(flavor = "multi_thread")]
async fn a_boss_switched_back_stays_paused_until_its_person_is_told() {
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let (hub, main) = started(dir.path(), pool.clone(), &kept).await;
        let held = unheard(&hub, &main).await;
        let notice = persons(&main, Uuid::new_v4(), SAID);
        let seq = kept.store.record(&notice).await.unwrap().unwrap();
        kept.store.give(main.id, &[seq], "round-1").await.unwrap();
        write_config(&hub.overseer, CLASSIC);
        hub.ready().await;
        let paused = async || {
            let c = kept.store.conversation(main.id).await.unwrap().unwrap();
            c.pause.map(|p| p.why)
        };
        assert_eq!(paused().await, Some(PauseWhy::Config));

        write_config(&hub.overseer, &conversing(""));
        let later = persons(&main, Uuid::new_v4(), LATER);
        kept.store.record(&later).await.unwrap().unwrap();
        for _ in 0..3 {
            hub.ready().await;
            hub.bosses.bus.kick(main.id).await;
            assert_eq!(paused().await, Some(PauseWhy::Config));
        }
        assert_eq!(row(&kept, &later).await.state, NoticeState::Pending);
        assert_eq!(told(&hub, &[SAID]), 0);

        // A restart.
        held.release().await;
        let dir = tempfile::tempdir().unwrap();
        let hub = hub.again(dir.path(), pool, &kept).await;
        assert_eq!(done(&hub, &kept, &notice).await.as_deref(), Some(TOLD));
        assert_eq!(told(&hub, &[SAID, MAYBE]), 1);
        assert_eq!(paused().await, None);
        eventually("what they wrote meanwhile is run", async || {
            hub.bosses.bus.kick(main.id).await;
            (rounds_on(&hub, LATER).await == 1).then_some(())
        })
        .await;
        assert_eq!(rounds_on(&hub, SAID).await, 0);
    })
    .await;
}

/// Sent again and switched back, the conversation runs the second alone.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_sent_again_and_then_switched_back_is_heard_once() {
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let (hub, main) = started(dir.path(), pool, &kept).await;
        let held = unheard(&hub, &main).await;
        let id = Uuid::new_v4();
        let first = persons(&main, id, SAID);
        kept.store.record(&first).await.unwrap().unwrap();
        let telling = untold(&hub, &main).await;
        write_config(&hub.overseer, CLASSIC);
        assert_eq!(again(&hub, id).await, Resent::As(again_id(id)));
        write_config(&hub.overseer, &conversing(""));
        let sent = persons(&main, again_id(id), SAID);
        kept.store.record(&sent).await.unwrap().unwrap();
        held.release().await;
        telling.release().await;
        assert_eq!(done(&hub, &kept, &first).await.as_deref(), Some(RESENT));
        eventually("heard", async || {
            hub.bosses.bus.kick(main.id).await;
            (row(&kept, &sent).await.state == NoticeState::Done).then_some(())
        })
        .await;
        assert_eq!(rounds_on(&hub, SAID).await, 1);
        assert_eq!(told(&hub, &[SAID]), 0);
    })
    .await;
}

/// Sent again at each of two switches, the last is the one heard.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_sent_again_at_each_of_two_switches_is_followed() {
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let (hub, main) = started(dir.path(), pool, &kept).await;
        let id = Uuid::new_v4();
        let (second, third) = (again_id(id), again_id(again_id(id)));
        let first = persons(&main, id, SAID);
        left_waiting(&hub, &main, &first, CLASSIC).await;
        assert_eq!(done(&hub, &kept, &first).await.as_deref(), Some(TOLD));

        let held = unheard(&hub, &main).await;
        write_config(&hub.overseer, &conversing(""));
        assert_eq!(again(&hub, id).await, Resent::As(second));
        let sent = persons(&main, second, SAID);
        kept.store.record(&sent).await.unwrap().unwrap();
        assert_eq!(again(&hub, id).await, Resent::Had, "the boss's now");
        let telling = untold(&hub, &main).await;
        write_config(&hub.overseer, CLASSIC);
        assert_eq!(again(&hub, id).await, Resent::As(third));
        turn_keeps(&hub, &third.to_string(), SAID);
        held.release().await;
        telling.release().await;
        assert_eq!(done(&hub, &kept, &sent).await.as_deref(), Some(RESENT));
        assert_eq!(told(&hub, &[SAID]), 1, "of the first alone");
        assert_eq!(rounds_on(&hub, SAID).await, 0);
    })
    .await;
}

/// Words under the person's Stop have one line too, and no round.
#[tokio::test(flavor = "multi_thread")]
async fn words_under_a_stop_have_one_line() {
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let (hub, main) = started(dir.path(), pool, &kept).await;
        let child = kept
            .store
            .ensure_child(Uuid::new_v4(), &main, None, "row-1")
            .await
            .unwrap();
        for c in [main.id, child.id] {
            kept.store.pause(c, PauseWhy::Stop, None).await.unwrap();
        }
        let notice = persons(&child, Uuid::new_v4(), SAID);
        left_waiting(&hub, &main, &notice, CLASSIC).await;
        assert_eq!(done(&hub, &kept, &notice).await.as_deref(), Some(TOLD));
        write_config(&hub.overseer, &conversing(""));
        for _ in 0..3 {
            hub.ready().await;
            hub.bosses.bus.kick(main.id).await;
        }
        assert_eq!(told(&hub, &[SAID, NOT_HAD]), 1);
        assert_eq!(told(&hub, &[SAID]), 1);
        assert_eq!(rounds_on(&hub, SAID).await, 0);
    })
    .await;
}

/// Slack's id for a message of the person's there.
const IN_SLACK: &str = "T1:C1:1700000000.000100";

/// [`IN_SLACK`] as it was first sent to `main`, saying `text`.
fn sent_in_slack(main: &Conversation, text: &str) -> NewNotice {
    NewNotice {
        source: "slack".into(),
        dedupe: Via::Slack.dedupe(IN_SLACK),
        ..persons(main, Uuid::new_v4(), text)
    }
}

/// What tells `main` that the person edited [`IN_SLACK`] to `text`, or
/// deleted it.
fn changed_in_slack(main: &Conversation, text: Option<&str>) -> NewNotice {
    let (id, says) = match text {
        Some(text) => (
            format!("{IN_SLACK}:edited:1700000060.000200"),
            crate::boss::notices::quoted_own(text, "the person"),
        ),
        None => (
            format!("{IN_SLACK}:deleted"),
            crate::boss::slack::DELETED.into(),
        ),
    };
    NewNotice {
        dedupe: Via::Slack.dedupe(&id),
        text: says,
        ..sent_in_slack(main, "")
    }
}

/// A message edited in Slack has one line, as it says now, and one deleted
/// there only when a round had it.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_changed_in_slack_is_told_of_as_it_stands() {
    let deleted = "You deleted a message in Slack";
    // Whether a round was given the first, and what it was edited to.
    for (had, edit) in [
        (false, Some(SAID)),
        (true, Some(SAID)),
        (false, None),
        (true, None),
    ] {
        on_postgres(|pool, kept| async move {
            let dir = tempfile::tempdir().unwrap();
            let (hub, main) = started(dir.path(), pool, &kept).await;
            let first = sent_in_slack(&main, FIRST);
            let change = changed_in_slack(&main, edit);
            let held = unheard(&hub, &main).await;
            let seq = kept.store.record(&first).await.unwrap().unwrap();
            if had {
                kept.store.give(main.id, &[seq], "round-1").await.unwrap();
            }
            if had && edit.is_none() {
                kept.store.settle(main.id, "round-1").await.unwrap();
            }
            kept.store.record(&change).await.unwrap().unwrap();
            write_config(&hub.overseer, CLASSIC);
            held.release().await;
            done(&hub, &kept, &first).await;
            done(&hub, &kept, &change).await;

            let edited = edit.is_some();
            let says = if had { MAYBE } else { NOT_HAD };
            assert_eq!(told(&hub, &[SAID, says]), usize::from(edited));
            assert_eq!(told(&hub, &[SAID]), usize::from(edited));
            assert_eq!(told(&hub, &[deleted]), usize::from(had && !edited));
            assert_eq!(told(&hub, &[FIRST]), 0, "as it was: never");
            assert!(hub.sent().await.is_empty(), "no turn");
        })
        .await;
    }
}
