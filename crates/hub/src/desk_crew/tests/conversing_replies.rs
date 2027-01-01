//! A turn that heard the person replies to them with the words it ends on
//! (DW-1231): delivered as its message where they wrote, its words between
//! calls and a turn of notices alone reaching no one, and an answer it
//! already told never delivered twice.

use uuid::Uuid;
use workforce_common::channels::desk::{DeskMark, Weight};
use workforce_common::session::SessionMessage;

use super::conversing::{conversing, heard, with_stores};
use super::*;
use crate::boss::closing::{BossTurn, Closing};
use crate::boss::hands::HubHands;
use crate::boss::runner::{Ended, Hands as _};
use crate::boss::store::{Conversation, ItemState, NewNotice, Notice, NoticeKind, WorkItem};
use crate::boss::{BossKey, BossStore};

const DIAGRAM: &str = "The release flow:\n\n```mermaid\nflowchart LR\n  A[Build] --> B[Ship]\n```";
const TABLE: &str =
    "Grouped by state:\n\n| Ticket | State |\n|---|---|\n| Billing | Done |\n| Auth | Open |";

/// A conversing boss's main conversation, readied, with what runs it.
struct Main {
    overseer: Arc<AgentService>,
    crew: Arc<CrewHub>,
    llm: wiremock::MockServer,
    hands: HubHands,
    c: Conversation,
    _desk: Desk,
    _dir: tempfile::TempDir,
}

impl Main {
    /// Its crew's loops stopped, so no sweep retires a child and no round
    /// runs but as the test runs it.
    async fn readied(pool: workforce_postgres::PostgresPool, store: &Arc<dyn BossStore>) -> Self {
        Self::with(pool, store, false).await
    }

    /// Its crew's loops running: its rounds run as the hub runs them.
    async fn running(pool: workforce_postgres::PostgresPool, store: &Arc<dyn BossStore>) -> Self {
        Self::with(pool, store, true).await
    }

    async fn with(
        pool: workforce_postgres::PostgresPool,
        store: &Arc<dyn BossStore>,
        running: bool,
    ) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let oversight = conversing("act", "nudge = true");
        let (overseer, crew, desk, llm) = match running {
            true => overseeing_conversing(dir.path(), pool, &oversight, Arc::clone(store)).await,
            false => {
                overseeing_conversing_unswept(dir.path(), pool, &oversight, Arc::clone(store)).await
            }
        };
        let dm = overseer
            .sessions
            .get_or_create(DESK_CHANNEL, PERSON, "desk")
            .unwrap();
        overseer.sessions.save(&dm).unwrap();
        let hands = HubHands::new(&crew, crate::boss::Bosses::local(Arc::clone(store)));
        hands.ready().await;
        let c = store
            .find(&BossKey::main("desk", PERSON))
            .await
            .unwrap()
            .expect("made when readied");
        Self {
            overseer,
            crew,
            llm,
            hands,
            c,
            _desk: desk,
            _dir: dir,
        }
    }

    /// Runs a turn of `c` given `given`, on a round carrying `words`.
    async fn turn(&self, c: &Conversation, given: &[Notice], words: &str) -> Closing {
        let round = format!("{} {words}", crate::desk_surface::CHECK_IN);
        self.ran(c, &round, &BossTurn::new(c.latest_turn(), given))
            .await
    }

    /// Runs a turn of `c` given `given`, on the round the runner lays out
    /// for them, and the turn it ran.
    async fn laid(&self, c: &Conversation, given: &[Notice]) -> (Arc<BossTurn>, Closing) {
        let (round, _) = crate::boss::inbox::laid_out(None, given, chrono_tz::UTC);
        assert!(round.contains(crate::boss::inbox::TELLING), "{round}");
        let turn = BossTurn::new(c.latest_turn(), given);
        let closing = self.ran(c, &round, &turn).await;
        (turn, closing)
    }

    /// Runs `turn` of `c` on `round`.
    async fn ran(&self, c: &Conversation, round: &str, turn: &Arc<BossTurn>) -> Closing {
        let crate::boss::limit::Round::Run(work) = self.hands.before_round(c).await.unwrap() else {
            panic!("nothing holds it");
        };
        match self.hands.run(c, round, turn, work).await {
            Ended::Kept { closing, .. } => closing,
            ended => panic!("{ended:?}"),
        }
    }

    /// Runs the turn given to answer for `turn` of `c`, which left the
    /// person's words keyed `owed` unanswered, as the runner does.
    async fn answering(&self, c: &Conversation, turn: &BossTurn, owed: Vec<String>) -> Closing {
        let again = BossTurn::answering_for(format!("{}:again", turn.id()), turn, owed.clone());
        let round = crate::boss::closing::unanswered(c, &owed, turn.told_them().as_deref());
        self.ran(c, &round, &again).await
    }

    /// The conversation of `c` as Desk's page reads it back, from its
    /// archive.
    fn page(&self, c: &Conversation) -> Vec<workforce_desk::Said> {
        let session = self
            .overseer
            .sessions
            .get(&c.id.to_string())
            .unwrap()
            .unwrap();
        crate::desk_conversations::page(
            self.overseer.sessions.as_ref(),
            &workforce_desk::Speaker::agent(self.overseer.agent_id.as_str(), "Agent"),
            &session.owner,
            &session.channel,
            workforce_desk::Cursor::Newest,
            50,
        )
        .unwrap()
        .messages
    }

    /// A helper main started, briefed, on the ask of the person's words
    /// `asked` in their DM, and that ask.
    async fn helped(&self, store: &Arc<dyn BossStore>, asked: &str) -> (Conversation, WorkItem) {
        heard(store, &self.c, "dm:m1", asked).await;
        let ask = store
            .item(crate::boss::work::asks::ask_id(self.c.id, "dm:m1"))
            .await
            .unwrap()
            .unwrap();
        let bosses = crate::boss::Bosses::local(Arc::clone(store));
        let (helper, briefed) = crate::boss::helpers::start(
            &bosses,
            self.overseer.sessions.as_ref(),
            &self.c,
            &ask,
            "Draw it.",
            None,
            chrono_tz::UTC,
        )
        .await
        .unwrap();
        assert!(briefed);
        (helper, ask)
    }

    /// The person says `asked` in a new thread of their DM, whose helper
    /// closes on [`TABLE`]: the message of the DM the thread is on.
    async fn asked_in_a_thread(&self, asked: &str) -> Uuid {
        use workforce_common::channels::desk::{
            dm_thread_channel, DeskPlace, DeskTarget, DeskTurn, DeskTurnContext,
        };
        let parent = Uuid::new_v4();
        crate::desk_surface::deliver_as(
            &self.overseer,
            PERSON,
            &DeskTarget::of_turn(&DeskPlace::Dm { thread: None }, DESK_CHANNEL, None, false),
            crate::desk_surface::Delivery::told("Ticket 3 is merged.", None),
            parent.to_string(),
        )
        .await
        .unwrap();
        let channel = dm_thread_channel(&parent.to_string());
        let thread = self
            .overseer
            .sessions
            .get_or_create(&channel, PERSON, "desk")
            .unwrap();
        says_once(&self.llm, asked, TABLE).await;
        let message = Uuid::new_v4();
        let turn = DeskTurn {
            message: Some(message),
            ..DeskTurn::legacy(&channel).unwrap()
        };
        let context = DeskTurnContext::new(turn, &channel, None, false, None, "r-1".into());
        let words = crate::boss::person::Words {
            id: message.to_string(),
            text: asked,
            shown: asked,
            mark: context.turn.mark(),
            trust: None,
            via: crate::boss::person::Via::desk(&context.turn.place),
            files: &[],
            unseen: None,
            spoken: false,
            origin: None,
        };
        let given = crate::boss::person::given(
            &self.crew.state,
            &self.overseer,
            &thread.id,
            PERSON,
            &context,
            words,
        )
        .await;
        assert_eq!(given, Some(Ok(())), "the helper's to take");
        parent
    }

    /// The rows where main tells the person in `thread` of their DM, or in
    /// the DM.
    fn rows_in(&self, thread: Option<&str>) -> Vec<SessionMessage> {
        let sessions = self.overseer.sessions.as_ref();
        let target = crate::boss::person::told_in(&self.c, thread.map(str::to_string));
        sessions
            .find(&target.channel, PERSON)
            .unwrap()
            .and_then(|head| sessions.get(&head.id).unwrap())
            .map(|s| s.messages)
            .unwrap_or_default()
    }

    /// The light model's quick reply `said` to the person in `c`'s DM, now.
    fn replied_quickly(&self, c: &Conversation, said: &str) {
        let sessions = &self.overseer.sessions;
        let mut dm = sessions.get(&c.id.to_string()).unwrap().unwrap();
        dm.add_assistant_message(said, 1);
        dm.messages.last_mut().unwrap().desk = Some(DeskMark {
            delivery: Some(workforce_common::channels::desk::DeliveryKind::QuickReply),
            ..DeskMark::default()
        });
        sessions.save(&dm).unwrap();
    }

    /// The rows of `c`'s session.
    fn rows(&self, c: &Conversation) -> Vec<SessionMessage> {
        self.overseer
            .sessions
            .get(&c.id.to_string())
            .unwrap()
            .unwrap()
            .messages
    }
}

/// The rows of `rows` told to the person, by their text.
fn told(rows: &[SessionMessage]) -> Vec<&str> {
    rows.iter()
        .filter(|m| m.desk.as_ref().is_some_and(|mark| mark.told))
        .map(|m| m.content.as_str())
        .collect()
}

/// Whether `rows` keep `text` as a working note the model reads, weighed
/// routine.
fn kept_quiet(rows: &[SessionMessage], text: &str) -> bool {
    rows.iter().any(|m| {
        m.content == text
            && m.is_replayed()
            && m.desk
                .as_ref()
                .is_some_and(|mark| mark.is_working_note() && mark.weight == Some(Weight::Routine))
    })
}

/// The notice that a session of the crew finished its turn, given to `c`'s
/// latest turn.
async fn turn_ended(store: &Arc<dyn BossStore>, c: &Conversation) -> Notice {
    const DEDUPE: &str = "turn_end:s-9:1";
    let seq = store
        .record(&NewNotice {
            conversation: c.id,
            kind: NoticeKind::TurnEnd,
            source: "crew".into(),
            about: None,
            dedupe: DEDUPE.into(),
            text: "Session s-9 finished its turn.".into(),
            at: chrono::Utc::now(),
            digest: None,
        })
        .await
        .unwrap()
        .unwrap();
    store.give(c.id, &[seq], &c.latest_turn()).await.unwrap();
    store
        .noticed(c.id, DEDUPE)
        .await
        .unwrap()
        .expect("recorded")
}

const ASKED: &str = "Which tickets are open?";
const REMARK: &str = "Session s-9 finished its turn; nothing to do.";

/// The text of the working notes among `rows`.
fn notes(rows: &[SessionMessage]) -> Vec<&str> {
    rows.iter()
        .filter(|m| m.desk.as_ref().is_some_and(DeskMark::is_working_note))
        .map(|m| m.content.as_str())
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_diagram_left_only_in_the_closing_words_reaches_the_person_and_finishes_their_ask() {
    with_stores(|pool, store| async move {
        let main = Main::readied(pool, &store).await;
        let c = &main.c;
        let given = heard(&store, c, "dm:m1", "Draw me the release flow.").await;
        says_once(&main.llm, "Draw me the release flow.", DIAGRAM).await;
        let mut frames = main.crew.broadcast_tx().subscribe();

        let closing = main.turn(c, &given, "Draw me the release flow.").await;

        assert_eq!(closing, Closing::Answered);
        let rows = main.rows(c);
        assert_eq!(told(&rows), [DIAGRAM], "told whole, once");
        let sid = c.id.to_string();
        let end = std::iter::from_fn(|| frames.try_recv().ok())
            .filter(|f| f.session_id == sid)
            .last()
            .expect("its frames");
        let replied = rows.iter().find(|m| m.content == DIAGRAM).unwrap();
        assert!(replied.is_replayed(), "the model reads it as its words");
        assert_eq!(
            (end.msg_type.as_str(), end.id.as_deref()),
            ("turn_end", Some(replied.id.as_str())),
            "the turn's end names the row that answers it"
        );
        let reply = rows
            .iter()
            .find(|m| m.desk.as_ref().is_some_and(|mark| mark.told))
            .and_then(|m| m.desk.clone())
            .unwrap();
        assert_eq!(
            reply.turn,
            Some(c.latest_turn()),
            "of the turn that said it"
        );
        let ask = store
            .item(crate::boss::work::asks::ask_id(c.id, "dm:m1"))
            .await
            .unwrap()
            .unwrap();
        assert!(ask.replied_at.is_some(), "kept as its reply");
        assert_eq!(ask.state, ItemState::Done, "it waited on nothing more");
        assert!(notes(&rows).is_empty(), "its closing note is taken out");
        assert_eq!(
            rows.iter().filter(|m| m.content == DIAGRAM).count(),
            1,
            "no setting shows it beside the reply"
        );
        let shown: Vec<String> = main.page(c).into_iter().map(|said| said.text).collect();
        assert_eq!(
            shown.iter().filter(|text| text.as_str() == DIAGRAM).count(),
            1,
            "Desk's page, read again, shows it once: {shown:?}"
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_answer_after_saying_it_is_on_it_reaches_the_person() {
    with_stores(|pool, store| async move {
        let main = Main::readied(pool, &store).await;
        let c = &main.c;
        let given = heard(&store, c, "dm:m1", "Group the todo tickets by state.").await;
        calls_tool_once(
            &main.llm,
            "Group the todo tickets by state.",
            "crew_tell_person",
            json!({ "text": "On it." }),
        )
        .await;
        says_once(&main.llm, "Told the person.", TABLE).await;

        let closing = main
            .turn(c, &given, "Group the todo tickets by state.")
            .await;

        assert_eq!(closing, Closing::Answered);
        assert_eq!(told(&main.rows(c)), ["On it.", TABLE]);
    })
    .await;
}

/// The person's words, the quick reply that told them they are in hand,
/// and a word of main's that only says so again.
const IN_RELEASE: &str = "What is in the release?";
const QUICK: &str = "On it: checking the release now.";
const AGAIN: &str = "I'm checking what is in the release and will send you the list here.";

/// DW-1302 §8.2: once a quick reply told the person their words are in
/// hand, main's word that only says so again reaches no one and leaves
/// their ask open; its answer reaches them and finishes it.
#[tokio::test(flavor = "multi_thread")]
async fn after_a_quick_reply_only_the_answer_reaches_the_person() {
    const ANSWER: &str = "The release carries the new sign-in and the export fix.";
    with_stores(|pool, store| async move {
        let main = Main::readied(pool, &store).await;
        let c = &main.c;
        let given = heard(&store, c, "dm:m1", IN_RELEASE).await;
        main.replied_quickly(c, QUICK);
        calls_tool_once(
            &main.llm,
            IN_RELEASE,
            "crew_tell_person",
            json!({ "text": AGAIN }),
        )
        .await;
        calls_tool_once(
            &main.llm,
            "told already that you are on it",
            "crew_tell_person",
            json!({ "text": ANSWER, "done": true }),
        )
        .await;
        says_once(&main.llm, "Told the person.", "That is all of it.").await;

        let closing = main.turn(c, &given, IN_RELEASE).await;

        assert_eq!(closing, Closing::Answered);
        assert_eq!(
            told(&main.rows(c)),
            [ANSWER],
            "said once, and only the answer"
        );
        assert!(
            !main.rows(c).iter().any(|m| m.content == AGAIN),
            "its holding word reached no one"
        );
        let sent: Vec<String> = main
            .llm
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| String::from_utf8_lossy(&r.body).into_owned())
            .collect();
        assert!(
            sent.iter()
                .any(|b| b.contains("told already that you are on it")),
            "the boss was told why"
        );
        let ask = store
            .item(crate::boss::work::asks::ask_id(c.id, "dm:m1"))
            .await
            .unwrap()
            .unwrap();
        assert!(ask.replied_at.is_some(), "kept as its reply");
        assert_eq!(ask.state, ItemState::Done, "the answer finished it");
    })
    .await;
}

/// DW-1302 §8.2: a turn whose closing words only say again that it is on
/// it, after a quick reply did, replies with nothing, so its ask is still
/// owed its answer.
#[tokio::test(flavor = "multi_thread")]
async fn after_a_quick_reply_closing_words_that_only_hold_the_person_off_reach_no_one() {
    with_stores(|pool, store| async move {
        let main = Main::readied(pool, &store).await;
        let c = &main.c;
        let given = heard(&store, c, "dm:m1", IN_RELEASE).await;
        main.replied_quickly(c, QUICK);
        says_once(&main.llm, IN_RELEASE, AGAIN).await;

        let closing = main.turn(c, &given, IN_RELEASE).await;

        assert_eq!(closing, Closing::Unanswered(vec!["dm:m1".into()]));
        assert!(told(&main.rows(c)).is_empty(), "{:?}", told(&main.rows(c)));
        let ask = store
            .item(crate::boss::work::asks::ask_id(c.id, "dm:m1"))
            .await
            .unwrap()
            .unwrap();
        assert!(
            ask.replied_at.is_none() && ask.state.is_open(),
            "still owed: {ask:?}"
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_turn_of_notices_alone_shows_the_person_nothing() {
    with_stores(|pool, store| async move {
        let main = Main::readied(pool, &store).await;
        let c = &main.c;
        says_once(&main.llm, "Ticket 9 finished its turn.", REMARK).await;

        let closing = main.turn(c, &[], "Ticket 9 finished its turn.").await;

        assert_eq!(closing, Closing::Answered);
        let rows = main.rows(c);
        assert!(told(&rows).is_empty(), "{:?}", told(&rows));
        assert_eq!(notes(&rows), [REMARK]);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_answer_told_whole_is_never_delivered_again_nor_a_leftover_after_it() {
    with_stores(|pool, store| async move {
        let main = Main::readied(pool, &store).await;
        let c = &main.c;
        let given = heard(&store, c, "dm:m1", "Draw me the release flow.").await;
        calls_tool_once(
            &main.llm,
            "Draw me the release flow.",
            "crew_tell_person",
            json!({ "text": DIAGRAM }),
        )
        .await;
        says_once(&main.llm, "Told the person.", "Done.").await;

        let closing = main.turn(c, &given, "Draw me the release flow.").await;

        assert_eq!(closing, Closing::Answered);
        let rows = main.rows(c);
        assert_eq!(told(&rows), [DIAGRAM]);
        assert_eq!(notes(&rows), ["Done."]);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_thread_s_turn_replies_in_the_thread_alone() {
    use workforce_common::channels::desk::dm_thread_channel;
    with_stores(|pool, store| async move {
        let main = Main::readied(pool, &store).await;
        let parent = Uuid::new_v4().to_string();
        let session = main
            .overseer
            .sessions
            .get_or_create(&dm_thread_channel(&parent), PERSON, "desk")
            .unwrap();
        main.overseer.sessions.save(&session).unwrap();
        let c = store
            .ensure_child(session.id.parse().unwrap(), &main.c, None, &parent)
            .await
            .unwrap();
        let place = format!("thread:{parent}:m1");
        let given = heard(&store, &c, &place, "Which tickets are open?").await;
        says_once(&main.llm, "Which tickets are open?", TABLE).await;

        let closing = main.turn(&c, &given, "Which tickets are open?").await;

        assert_eq!(closing, Closing::Answered);
        assert_eq!(told(&main.rows(&c)), [TABLE], "told in the thread");
        assert!(told(&main.rows(&main.c)).is_empty(), "never in the DM");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_helper_given_the_person_s_words_replies_under_their_message_with_its_closing_words() {
    with_stores(|pool, store| async move {
        let main = Main::running(pool, &store).await;
        let parent = main
            .asked_in_a_thread("Which tickets are still open?")
            .await;

        let rows = eventually("its reply in main's DM", async || {
            Some(main.rows(&main.c)).filter(|rows| told(rows).contains(&TABLE))
        })
        .await;
        let reply = rows
            .iter()
            .find(|m| m.content == TABLE)
            .and_then(|m| m.desk.clone())
            .unwrap();
        assert!(reply.told && !reply.note, "{reply:?}");
        assert_eq!(
            reply.in_reply_to,
            Some(parent),
            "under the message their thread is on"
        );
        assert_eq!(told(&rows).iter().filter(|t| **t == TABLE).count(), 1);
    })
    .await;
}

/// What a helper answers the person in main's DM is the latest reply on the
/// row of its thread in the list of threads.
#[tokio::test(flavor = "multi_thread")]
async fn a_helper_s_answer_in_main_s_dm_is_the_latest_reply_of_its_thread_in_the_list() {
    with_stores(|pool, store| async move {
        let main = Main::running(pool, &store).await;
        let parent = main
            .asked_in_a_thread("Which tickets are still open?")
            .await
            .to_string();
        let sessions = main.overseer.sessions.as_ref();
        let dm = main.c.id.to_string();
        let answer = eventually("its reply kept in main's DM", async || {
            let reply = main
                .rows(&main.c)
                .into_iter()
                .find(|m| m.content == TABLE)?;
            sessions.read_archive_message(&dm, &reply.id).unwrap()
        })
        .await;

        let speaker = workforce_desk::Speaker::agent("desk", "Desk");
        let reading = crate::desk_threads::Reading {
            store: sessions,
            speaker: &speaker,
            owner: PERSON,
            floor: None,
            retired: HashMap::new(),
        };
        let page = workforce_desk::ThreadsPage::default();
        let (listed, _) = crate::desk_threads::listed(&reading, &page, |_| false).unwrap();
        let thread = listed
            .threads
            .iter()
            .find(|t| t.parent == parent)
            .expect("the thread is listed");
        let snippet = thread.snippet.as_ref().expect("its latest reply");
        assert!(
            snippet.text.starts_with("Grouped by state:"),
            "the answer is its latest reply: {snippet:?}"
        );
        assert_eq!(thread.last_at, answer.timestamp);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_helper_main_started_answers_the_person_with_its_closing_words() {
    with_stores(|pool, store| async move {
        let main = Main::readied(pool, &store).await;
        let (helper, ask) = main.helped(&store, "Draw me the release flow.").await;
        let brief = store
            .noticed(helper.id, &format!("{}1", crate::boss::inbox::BRIEF))
            .await
            .unwrap()
            .expect("its brief");
        store
            .give(helper.id, &[brief.seq], &helper.latest_turn())
            .await
            .unwrap();
        says_once(&main.llm, "You are at work on ask", DIAGRAM).await;

        let closing = main.turn(&helper, &[brief], "You are at work on ask").await;

        assert_eq!(closing, Closing::Answered);
        assert_eq!(
            told(&main.rows(&main.c)),
            [DIAGRAM],
            "under their message in the DM"
        );
        assert!(
            kept_quiet(&main.rows(&helper), DIAGRAM),
            "the helper still reads what it answered"
        );
        let note = main
            .page(&helper)
            .into_iter()
            .find(|said| said.text == DIAGRAM)
            .expect("the helper's page keeps its note");
        assert_eq!(
            note.mark.and_then(|mark| mark.weight),
            Some(Weight::Routine),
            "Desk's page, read again, weighs it routine"
        );
        let ask = store.item(ask.id).await.unwrap().unwrap();
        assert!(ask.replied_at.is_some(), "kept as its reply");
        assert_eq!(ask.state, ItemState::Done);
    })
    .await;
}

/// A helper's tell says it reached the person in main's DM, under their
/// message, wherever it names.
#[tokio::test(flavor = "multi_thread")]
async fn a_helper_s_tell_lands_in_main_s_dm() {
    with_stores(|pool, store| async move {
        let main = Main::readied(pool, &store).await;
        let (helper, _) = main.helped(&store, "Draw me the release flow.").await;
        let (_, oversight) = main.crew.overseer_named(&helper.key.agent).unwrap();
        let bound = main
            .crew
            .conversing_bound(&helper.key.agent, &oversight.scope)
            .unwrap();
        let telling = crate::desk_crew::conversing::Telling {
            text: "On it, drawing it now.",
            place: Some("a-thread"),
            kind: None,
            done: false,
            asks: &[],
            answer: None,
            about: None,
        };
        assert_eq!(
            main.crew
                .tell_person(&bound, &helper, telling)
                .await
                .unwrap(),
            serde_json::json!({
                "told": "Told the person, under their message.",
                (crate::boss::person::LANDED): crate::boss::person::DM,
            })
        );
        assert_eq!(told(&main.rows(&main.c)), ["On it, drawing it now."]);
    })
    .await;
}

/// DW-1302 §8.2: a helper's word that only says it is on it, after a
/// quick reply told the person so, reaches no one; its answer reaches them.
#[tokio::test(flavor = "multi_thread")]
async fn after_a_quick_reply_a_helper_s_holding_words_reach_no_one_and_its_answer_once() {
    const ANSWER: &str = "The release flow is build, then ship.";
    with_stores(|pool, store| async move {
        let main = Main::readied(pool, &store).await;
        let (helper, ask) = main.helped(&store, "Draw me the release flow.").await;
        main.replied_quickly(&main.c, QUICK);
        let (_, oversight) = main.crew.overseer_named(&helper.key.agent).unwrap();
        let bound = main
            .crew
            .conversing_bound(&helper.key.agent, &oversight.scope)
            .unwrap();
        let tell = |text: &'static str, done: bool| crate::desk_crew::conversing::Telling {
            text,
            place: None,
            kind: None,
            done,
            asks: &[],
            answer: None,
            about: None,
        };

        let refused = main
            .crew
            .tell_person(&bound, &helper, tell(AGAIN, false))
            .await
            .unwrap_err();
        assert!(
            refused.contains("told already that you are on it"),
            "{refused}"
        );
        assert!(told(&main.rows(&main.c)).is_empty());
        main.crew
            .tell_person(&bound, &helper, tell(ANSWER, true))
            .await
            .unwrap();
        assert_eq!(told(&main.rows(&main.c)), [ANSWER], "only its answer");
        let ask = store.item(ask.id).await.unwrap().unwrap();
        assert_eq!(ask.state, ItemState::Done, "its answer finished it");
    })
    .await;
}

/// A request a helper answered is answered: named again, without finishing
/// it or beside another, nothing is told; the same answer told again is
/// known as told, and the other is answered by a word that names it alone.
#[tokio::test(flavor = "multi_thread")]
async fn a_helper_tells_nothing_more_on_a_request_it_answered() {
    const ANSWER: &str = "The release flow is build, then ship.";
    const NEXT: &str = "Billing ships on Friday.";
    with_stores(|pool, store| async move {
        let main = Main::readied(pool, &store).await;
        let (helper, ask) = main.helped(&store, "Draw me the release flow.").await;
        heard(&store, &helper, "dm:m2", "When does billing ship?").await;
        let handle = crate::boss::work::handle;
        let other = crate::boss::work::asks::ask_id(helper.id, "dm:m2");
        let (first, second) = (handle(ask.id), handle(other));
        let (_, oversight) = main.crew.overseer_named(&helper.key.agent).unwrap();
        let bound = main
            .crew
            .conversing_bound(&helper.key.agent, &oversight.scope)
            .unwrap();
        let tell = async |text: &str, done: bool, asks: &[String]| {
            let telling = crate::desk_crew::conversing::Telling {
                text,
                place: None,
                kind: None,
                done,
                asks,
                answer: None,
                about: None,
            };
            main.crew.tell_person(&bound, &helper, telling).await
        };
        let alone = [first.clone()];
        tell(ANSWER, true, &alone).await.unwrap();

        for (done, asks) in [
            (false, vec![first.clone()]),
            (true, vec![first.clone(), second.clone()]),
        ] {
            let refused = tell(NEXT, done, &asks).await.unwrap_err();
            assert!(
                refused.contains(&format!("their answer to ask {first} already")),
                "done: {done}: {refused}"
            );
        }
        assert_eq!(told(&main.rows(&main.c)), [ANSWER]);
        let open = store.item(other).await.unwrap().unwrap();
        assert!(open.state.is_open(), "{open:?}");

        let again = tell(ANSWER, true, &alone).await.unwrap();
        let said = again["told"].as_str().unwrap_or_default();
        assert!(said.starts_with("Told the person already"), "{said}");
        assert_eq!(told(&main.rows(&main.c)), [ANSWER], "posted once");
        tell(NEXT, true, &[second]).await.unwrap();
        assert_eq!(told(&main.rows(&main.c)), [ANSWER, NEXT]);
        let answered = store.item(other).await.unwrap().unwrap();
        assert_eq!(answered.state, ItemState::Done);
    })
    .await;
}

/// A helper whose requests are all answered tells nothing more by naming
/// none, done or not; its answer to one that comes after goes all the same.
#[tokio::test(flavor = "multi_thread")]
async fn a_helper_naming_no_request_tells_nothing_more_once_all_are_answered() {
    const ANSWER: &str = "The release flow is build, then ship; billing ships on Friday.";
    const MORE: &str = "The release flow is build and ship.";
    const NEXT: &str = "The docs ship on Monday.";
    with_stores(|pool, store| async move {
        let main = Main::readied(pool, &store).await;
        let (helper, ask) = main.helped(&store, "Draw me the release flow.").await;
        heard(&store, &helper, "dm:m2", "When does billing ship?").await;
        let handle = crate::boss::work::handle;
        let of = |key: &str| crate::boss::work::asks::ask_id(helper.id, key);
        let (_, oversight) = main.crew.overseer_named(&helper.key.agent).unwrap();
        let bound = main
            .crew
            .conversing_bound(&helper.key.agent, &oversight.scope)
            .unwrap();
        let tell = async |text: &str, done: bool, asks: &[String]| {
            let telling = crate::desk_crew::conversing::Telling {
                text,
                place: None,
                kind: None,
                done,
                asks,
                answer: None,
                about: None,
            };
            main.crew.tell_person(&bound, &helper, telling).await
        };
        let both = [handle(ask.id), handle(of("dm:m2"))];
        tell(ANSWER, true, &both).await.unwrap();

        for done in [false, true] {
            let refused = tell(MORE, done, &[]).await.unwrap_err();
            assert!(
                refused.contains(&format!("their answer to ask {} already", both[0])),
                "done: {done}: {refused}"
            );
        }
        assert_eq!(told(&main.rows(&main.c)), [ANSWER]);

        heard(&store, &helper, "dm:m3", "And the docs?").await;
        tell(NEXT, true, &[]).await.unwrap();
        assert_eq!(told(&main.rows(&main.c)), [ANSWER, NEXT]);
        let answered = store.item(of("dm:m3")).await.unwrap().unwrap();
        assert_eq!(answered.state, ItemState::Done);
    })
    .await;
}

/// The Watch's answer to a request main is still answering, of words said to
/// main or that a helper left it, is told to no one and closes nothing; once
/// main is done with those words and it is open still, it goes and closes it.
#[tokio::test(flavor = "multi_thread")]
async fn the_watch_tells_nothing_on_a_request_main_is_still_answering() {
    const FIRST: &str = "The release is on Friday.";
    const SECOND: &str = "Billing ships on Monday.";
    with_stores(|pool, store| async move {
        use crate::boss::work::{asks, handle};
        let main = Main::readied(pool, &store).await;
        let watch = store
            .ensure_watch(Uuid::new_v4(), &main.c, "watch-row")
            .await
            .unwrap();
        let (_, oversight) = main.crew.overseer_named(&main.c.key.agent).unwrap();
        let bound = main
            .crew
            .conversing_bound(&main.c.key.agent, &oversight.scope)
            .unwrap();
        let tell = async |text: &str, done: bool, ask: Uuid| {
            let named = [handle(ask)];
            let telling = crate::desk_crew::conversing::Telling {
                text,
                place: None,
                kind: None,
                done,
                asks: &named,
                answer: None,
                about: None,
            };
            main.crew.tell_person(&bound, &watch, telling).await
        };
        let (helper, _) = main.helped(&store, "Draw me the release flow.").await;
        heard(&store, &helper, "dm:m2", "When does billing ship?").await;
        let bosses = crate::boss::Bosses::local(Arc::clone(&store));
        crate::boss::helpers::failed(&bosses, &helper, "its model failed")
            .await
            .unwrap();
        heard(&store, &main.c, "dm:m3", "When is the release?").await;
        let own = asks::ask_id(main.c.id, "dm:m3");
        let left = asks::ask_id(helper.id, "dm:m2");

        for (text, ask) in [(FIRST, own), (SECOND, left)] {
            for done in [false, true] {
                let refused = tell(text, done, ask).await.unwrap_err();
                assert!(
                    refused.contains(&format!("main is still answering ask {}", handle(ask))),
                    "done: {done}: {refused}"
                );
            }
            assert!(store.item(ask).await.unwrap().unwrap().state.is_open());
        }
        assert!(told(&main.rows(&main.c)).is_empty());

        let turn = main.c.latest_turn();
        let pending = store.pending(main.c.id, 50).await.unwrap();
        let seqs: Vec<i64> = pending.iter().map(|n| n.seq).collect();
        store.give(main.c.id, &seqs, &turn).await.unwrap();
        store.settle(main.c.id, &turn).await.unwrap();
        for (text, ask) in [(FIRST, own), (SECOND, left)] {
            let said = tell(text, true, ask).await.unwrap();
            let said = said["told"].as_str().unwrap_or_default();
            let closed = format!("Closed as answered: ask {}.", handle(ask));
            assert!(said.ends_with(&closed), "{said}");
        }
        assert_eq!(told(&main.rows(&main.c)), [FIRST, SECOND]);
    })
    .await;
}

/// A helper's word of where it stands, naming no message, answers the
/// person's words given to its turn as well as the request it helps with:
/// none of them is left for a turn after it to answer again.
#[tokio::test(flavor = "multi_thread")]
async fn a_helper_s_progress_tell_answers_the_words_given_to_its_turn() {
    with_stores(|pool, store| async move { told_where_it_stands(pool, &store, false).await }).await;
}

/// A boss's reply in its DM has the origin of the words it replies to.
#[tokio::test(flavor = "multi_thread")]
async fn a_boss_s_reply_has_the_origin_of_the_words_it_answers() {
    use workforce_core::origin::{App, MessageOrigin, Mode};
    with_stores(|pool, store| async move {
        let main = Main::readied(pool, &store).await;
        let c = &main.c;
        let asked = "Which tickets are open?";
        let aloud = Some(MessageOrigin::new(App::Iphone, Mode::Voice));
        let message = SessionMessage {
            id: Uuid::new_v5(&c.id, b"m1").to_string(),
            origin: aloud,
            ..SessionMessage::user(asked, None, None, None)
        };
        let sessions = main.overseer.sessions.as_ref();
        crate::boss::dm::keep_once_where(sessions, c, crate::boss::person::Via::Desk, &message)
            .unwrap();
        let given = heard(&store, c, "dm:m1", asked).await;
        says_once(&main.llm, asked, TABLE).await;

        let closing = main.turn(c, &given, asked).await;

        assert_eq!(closing, Closing::Answered);
        let rows = main.rows(c);
        let reply = rows
            .iter()
            .find(|m| m.content == TABLE && m.desk.as_ref().is_some_and(|d| d.told));
        assert_eq!(reply.expect("its reply").origin, aloud);
    })
    .await;
}

/// A helper's answer has the origin of the words it answers: of the request
/// it helps with, or of what the person said in its thread since, from
/// whatever app; and none when it answers words from several at once.
#[tokio::test(flavor = "multi_thread")]
async fn a_helper_s_answer_has_the_origin_of_the_words_it_answers() {
    use crate::boss::person::Via;
    use workforce_core::origin::{App, MessageOrigin, Mode};
    with_stores(|pool, store| async move {
        let main = Main::readied(pool, &store).await;
        let (helper, _) = main.helped(&store, "Draw me the release flow.").await;
        let parent = Uuid::new_v4().to_string();
        let aloud = MessageOrigin::new(App::Iphone, Mode::Voice);
        let typed = MessageOrigin::new(App::Desk, Mode::Text);
        let kept = |via: Via<'_>, id: String, text: &str, origin: MessageOrigin| {
            let message = SessionMessage {
                id,
                origin: Some(origin),
                ..SessionMessage::user(text, None, None, None)
            };
            crate::boss::dm::keep_once_where(
                main.overseer.sessions.as_ref(),
                &main.c,
                via,
                &message,
            )
            .unwrap();
        };
        let row = |id: &str| Uuid::new_v5(&main.c.id, id.as_bytes()).to_string();
        let thread = Via::Thread(&parent);
        kept(Via::Desk, row("m1"), "Draw me the release flow.", aloud);
        kept(thread, row("m2"), "How far along is it?", typed);
        kept(thread, row("m3"), "And the tests?", aloud);
        let (_, oversight) = main.crew.overseer_named(&helper.key.agent).unwrap();
        let bound = main
            .crew
            .conversing_bound(&helper.key.agent, &oversight.scope)
            .unwrap();
        for (said, text, origin) in [
            (None, "The build step is in.", Some(aloud)),
            (Some("m2"), "Half drawn: the ship step is in.", Some(typed)),
            (Some("m3"), "The tests come after the build.", None),
        ] {
            if let Some(id) = said {
                heard(&store, &helper, &format!("thread:{parent}:{id}"), "Go on.").await;
            }
            let telling = crate::desk_crew::conversing::Telling {
                text,
                place: None,
                kind: None,
                done: false,
                asks: &[],
                answer: None,
                about: None,
            };
            main.crew
                .tell_person(&bound, &helper, telling)
                .await
                .unwrap();
            let rows = main.rows(&main.c);
            let answer = rows.iter().find(|m| m.content == text).expect(text);
            assert_eq!(answer.origin, origin, "{text}");
        }
    })
    .await;
}

/// The person's words given to a helper's turn, put to wait on the person
/// before its word of where it stands, are answered by it all the same.
#[tokio::test(flavor = "multi_thread")]
async fn a_helper_s_progress_tell_answers_the_words_it_set_waiting() {
    with_stores(|pool, store| async move { told_where_it_stands(pool, &store, true).await }).await;
}

/// A helper given the person's words, put to wait on the person first when
/// `waiting`, tells them where it stands naming no message: their ask is
/// kept as replied to, and stays open.
async fn told_where_it_stands(
    pool: workforce_postgres::PostgresPool,
    store: &Arc<dyn BossStore>,
    waiting: bool,
) {
    let main = Main::readied(pool, store).await;
    let (helper, _) = main.helped(store, "Draw me the release flow.").await;
    heard(store, &helper, "dm:m2", "How far along is it?").await;
    let asked = crate::boss::work::asks::ask_id(helper.id, "dm:m2");
    if waiting {
        let open = store.item(asked).await.unwrap().unwrap();
        store
            .save_item(&WorkItem {
                state: ItemState::Waiting,
                holder: crate::boss::store::Holder::Person,
                ..open
            })
            .await
            .unwrap()
            .unwrap();
    }
    let (_, oversight) = main.crew.overseer_named(&helper.key.agent).unwrap();
    let bound = main
        .crew
        .conversing_bound(&helper.key.agent, &oversight.scope)
        .unwrap();
    let telling = crate::desk_crew::conversing::Telling {
        text: "Half drawn: the build and ship steps are in.",
        place: None,
        kind: None,
        done: false,
        asks: &[],
        answer: None,
        about: None,
    };
    main.crew
        .tell_person(&bound, &helper, telling)
        .await
        .unwrap();
    let asked = store.item(asked).await.unwrap().unwrap();
    assert!(
        asked.replied_at.is_some(),
        "answered where it stands: {asked:?}"
    );
    assert!(asked.state.is_open(), "{asked:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn main_s_reply_in_a_thread_stays_in_main_s_history() {
    const SEED: &str = "Ticket 3 is merged.";
    with_stores(|pool, store| async move {
        let main = Main::readied(pool, &store).await;
        let c = &main.c;
        let parent = Uuid::new_v4().to_string();
        crate::desk_surface::deliver_as(
            &main.overseer,
            PERSON,
            &crate::boss::person::told_in(c, None),
            crate::desk_surface::Delivery::told(SEED, None),
            parent.clone(),
        )
        .await
        .unwrap();
        let given = heard(&store, c, &format!("thread:{parent}:m1"), ASKED).await;
        says_once(&main.llm, ASKED, TABLE).await;

        let closing = main.turn(c, &given, ASKED).await;

        assert_eq!(closing, Closing::Answered);
        assert_eq!(told(&main.rows_in(Some(&parent))), [TABLE], "in the thread");
        let own = main.rows(c);
        assert_eq!(told(&own), [SEED], "never told in the DM");
        assert!(kept_quiet(&own, TABLE), "main still reads what it answered");
    })
    .await;
}

/// The person wrote in their DM and then in a thread of it, so a tell naming
/// no thread reaches them in the thread, after an "On it" there when
/// `on_it`: it answers the thread alone, and the turn's closing words reach
/// the DM, each place answered once.
async fn a_tell_naming_no_thread_answers_where_it_reached_them(on_it: bool) {
    const SEED: &str = "Ticket 3 is merged.";
    const ASKED: &str = "Is PR 12 merged?";
    const ANSWER: &str = "PR 12 is merged.";
    const CLOSING: &str = "The release is at five.";
    with_stores(|pool, store| async move {
        let main = Main::readied(pool, &store).await;
        let c = &main.c;
        let parent = Uuid::new_v4().to_string();
        crate::desk_surface::deliver_as(
            &main.overseer,
            PERSON,
            &crate::boss::person::told_in(c, None),
            crate::desk_surface::Delivery::told(SEED, None),
            parent.clone(),
        )
        .await
        .unwrap();
        let in_thread = format!("thread:{parent}:m2");
        let given = [
            heard(&store, c, "dm:m1", "When is the release?").await,
            heard(&store, c, &in_thread, ASKED).await,
        ]
        .concat();
        let answer = json!({ "text": ANSWER, "done": true });
        match on_it {
            true => {
                let on_it = json!({ "text": "On it." });
                calls_tool_once(&main.llm, ASKED, "crew_tell_person", on_it).await;
                let marker = "Told the person, in their thread.";
                calls_tool_once(&main.llm, marker, "crew_tell_person", answer).await;
            }
            false => calls_tool_once(&main.llm, ASKED, "crew_tell_person", answer).await,
        }
        says_once(&main.llm, "Closed as answered", CLOSING).await;

        let closing = main.turn(c, &given, ASKED).await;

        assert_eq!(closing, Closing::Answered);
        let thread_told = match on_it {
            true => vec!["On it.", ANSWER],
            false => vec![ANSWER],
        };
        assert_eq!(told(&main.rows_in(Some(&parent))), thread_told);
        assert_eq!(told(&main.rows_in(None)), [SEED, CLOSING]);
        for key in ["dm:m1", in_thread.as_str()] {
            let ask = store
                .item(crate::boss::work::asks::ask_id(c.id, key))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(ask.state, ItemState::Done, "{key}");
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tell_naming_no_thread_after_words_in_the_dm_and_a_thread_answers_each_once() {
    a_tell_naming_no_thread_answers_where_it_reached_them(false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_on_it_and_a_tell_naming_no_thread_leave_the_dm_its_own_answer() {
    a_tell_naming_no_thread_answers_where_it_reached_them(true).await;
}

/// One reply to what the person wrote in their DM and in a thread of it,
/// finishing neither, is posted in the thread alone: though it names both,
/// their words in the DM wait on a reply there, which the turn after gives.
#[tokio::test(flavor = "multi_thread")]
async fn a_reply_finishing_nothing_leaves_the_words_said_elsewhere_unanswered() {
    use crate::boss::closing::tests::result;
    use crate::boss::reply::{deliver, Teller};
    with_stores(|pool, store| async move {
        let main = Main::readied(pool, &store).await;
        let c = &main.c;
        let parent = Uuid::new_v4().to_string();
        crate::desk_surface::deliver_as(
            &main.overseer,
            PERSON,
            &crate::boss::person::told_in(c, None),
            crate::desk_surface::Delivery::told("Ticket 3 is merged.", None),
            parent.clone(),
        )
        .await
        .unwrap();
        let in_thread = format!("thread:{parent}:m2");
        let given = [
            heard(&store, c, "dm:m1", "When is the release?").await,
            heard(&store, c, &in_thread, "Is PR 12 merged?").await,
        ]
        .concat();
        let turn = BossTurn::new(c.latest_turn(), &given);
        let cut = workforce_agent::runner::RunResult {
            hit_round_cap: true,
            ..result("PR 12 is merged; still checking the release.", &[])
        };
        let teller = Teller::Crew(Arc::downgrade(&main.crew));
        let sent = deliver(&teller, store.as_ref(), c, &turn, &cut).await;
        assert!(sent.is_some());
        assert_eq!(
            told(&main.rows_in(Some(&parent))),
            ["PR 12 is merged; still checking the release."]
        );
        assert_eq!(
            turn.closing(store.as_ref(), c, &cut).await,
            Closing::Unanswered(vec!["dm:m1".into()]),
            "never answered where they wrote it"
        );
    })
    .await;
}

/// A round of the person's words beside other notices: its closing words,
/// about those, reach no one, and the turn given to answer for it carries
/// their words alone, so its closing words are the reply.
#[tokio::test(flavor = "multi_thread")]
async fn a_mixed_round_that_told_nothing_is_answered_by_the_turn_after_it() {
    with_stores(|pool, store| async move {
        let main = Main::readied(pool, &store).await;
        let c = &main.c;
        let mut given = heard(&store, c, "dm:m1", ASKED).await;
        given.push(turn_ended(&store, c).await);
        says_once(&main.llm, ASKED, REMARK).await;
        says_once(&main.llm, "[Unanswered]", TABLE).await;

        let (turn, closing) = main.laid(c, &given).await;

        assert_eq!(closing, Closing::Unanswered(vec!["dm:m1".into()]));
        assert!(told(&main.rows(c)).is_empty(), "{:?}", told(&main.rows(c)));
        assert_eq!(
            main.answering(c, &turn, vec!["dm:m1".into()]).await,
            Closing::Answered
        );
        assert_eq!(told(&main.rows(c)), [TABLE]);
    })
    .await;
}

/// A round of the person's words beside other notices that answered them
/// with a tell: the tell reaches them once, its closing words no one.
#[tokio::test(flavor = "multi_thread")]
async fn a_mixed_round_s_tell_is_its_answer_and_its_closing_words_stay_its_own() {
    with_stores(|pool, store| async move {
        let main = Main::readied(pool, &store).await;
        let c = &main.c;
        let mut given = heard(&store, c, "dm:m1", ASKED).await;
        given.push(turn_ended(&store, c).await);
        calls_tool_once(
            &main.llm,
            ASKED,
            "crew_tell_person",
            json!({ "text": TABLE, "done": true }),
        )
        .await;
        says_once(&main.llm, "Told the person.", REMARK).await;

        let (_, closing) = main.laid(c, &given).await;

        assert_eq!(closing, Closing::Answered);
        let rows = main.rows(c);
        assert_eq!(told(&rows), [TABLE]);
        assert_eq!(notes(&rows), [REMARK]);
    })
    .await;
}

/// The person's words `given`, as a turn picks them up given to `gives`
/// turns before it.
fn given_before(given: &[Notice], gives: i32) -> Vec<Notice> {
    given
        .iter()
        .map(|n| Notice { gives, ..n.clone() })
        .collect()
}

/// A reply in the DM is posted under an id of the words it heard and its
/// own: the same answer once however often it is made, and a different
/// answer to words given for the first time as a reply of its own.
#[tokio::test(flavor = "multi_thread")]
async fn a_reply_in_the_dm_is_posted_once_and_a_different_answer_apart() {
    use crate::boss::closing::tests::result;
    use crate::boss::reply::{deliver, Teller};
    const OTHER: &str = "Billing and auth are both done.";
    with_stores(|pool, store| async move {
        let main = Main::readied(pool, &store).await;
        let c = &main.c;
        let given = given_before(&heard(&store, c, "dm:m1", ASKED).await, 0);
        let teller = Teller::Crew(Arc::downgrade(&main.crew));
        let ask = crate::boss::work::asks::ask_id(c.id, "dm:m1");
        let mut posted = Vec::new();
        for (at, words) in [TABLE, TABLE, OTHER].into_iter().enumerate() {
            if at > 0 {
                let answered = store.item(ask).await.unwrap().unwrap();
                assert_eq!(answered.state, ItemState::Done, "closed by the reply");
                store
                    .save_item(&WorkItem {
                        state: ItemState::Open,
                        ..answered
                    })
                    .await
                    .unwrap();
            }
            let turn = BossTurn::new(format!("{}:{at}", c.latest_turn()), &given);
            let id = deliver(&teller, store.as_ref(), c, &turn, &result(words, &[])).await;
            posted.push(id.expect("replied"));
        }
        assert_eq!(posted[1], posted[0], "the same answer");
        assert_ne!(posted[2], posted[0], "a different answer");
        assert_eq!(told(&main.rows(c)), [TABLE, OTHER]);
    })
    .await;
}

/// A turn lost after it told the person it was on it and posted its reply,
/// before it settled their ask: the turn given their words again replies
/// with other words, and the reply they have stands for it, settling it.
#[tokio::test(flavor = "multi_thread")]
async fn a_reply_posted_by_a_turn_lost_before_it_ended_is_not_posted_again() {
    use crate::boss::closing::tests::result;
    use crate::boss::reply::{deliver, Teller};
    with_stores(|pool, store| async move {
        let main = Main::readied(pool, &store).await;
        let c = &main.c;
        let given = heard(&store, c, "dm:m1", ASKED).await;
        let teller = Teller::Crew(Arc::downgrade(&main.crew));
        let ask = crate::boss::work::asks::ask_id(c.id, "dm:m1");
        crate::boss::work::asks::replied(store.as_ref(), c, None)
            .await
            .unwrap();
        let on_it = store.item(ask).await.unwrap().unwrap();
        let first = BossTurn::new(format!("{}:0", c.latest_turn()), &given_before(&given, 0));
        let replied = deliver(&teller, store.as_ref(), c, &first, &result(TABLE, &[])).await;
        assert!(replied.is_some());
        store.save_item(&on_it).await.unwrap();
        let again = BossTurn::new(format!("{}:1", c.latest_turn()), &given_before(&given, 1));
        let reworded = "| Ticket | State |\n|:--|--:|\n| Billing | Done |";
        let rerun = deliver(&teller, store.as_ref(), c, &again, &result(reworded, &[])).await;
        assert!(rerun.is_some());
        assert_eq!(told(&main.rows(c)), [TABLE], "posted once");
        let settled = store.item(ask).await.unwrap().unwrap();
        assert_eq!(settled.state, ItemState::Done, "settled by the rerun");
    })
    .await;
}

/// A turn lost after a reply that finished nothing (it ran out of rounds),
/// before it ended: the turn given their words again answers them whole,
/// and that answer is posted, finishing their ask.
#[tokio::test(flavor = "multi_thread")]
async fn a_whole_answer_after_a_lost_turn_s_unfinished_reply_is_posted() {
    use crate::boss::closing::tests::result;
    use crate::boss::reply::{deliver, Teller};
    const WHOLE: &str = "Billing and auth are both done.";
    with_stores(|pool, store| async move {
        let main = Main::readied(pool, &store).await;
        let c = &main.c;
        let given = heard(&store, c, "dm:m1", ASKED).await;
        let teller = Teller::Crew(Arc::downgrade(&main.crew));
        let ask = crate::boss::work::asks::ask_id(c.id, "dm:m1");
        let cut = workforce_agent::runner::RunResult {
            hit_round_cap: true,
            ..result(TABLE, &[])
        };
        let first = BossTurn::new(format!("{}:0", c.latest_turn()), &given_before(&given, 0));
        assert!(deliver(&teller, store.as_ref(), c, &first, &cut)
            .await
            .is_some());
        let open = store.item(ask).await.unwrap().unwrap();
        assert!(
            open.state.is_open(),
            "the cut reply finished nothing: {open:?}"
        );
        let again = BossTurn::new(format!("{}:1", c.latest_turn()), &given_before(&given, 1));
        let whole = deliver(&teller, store.as_ref(), c, &again, &result(WHOLE, &[])).await;
        assert!(whole.is_some());
        assert_eq!(told(&main.rows(c)), [TABLE, WHOLE]);
        let done = store.item(ask).await.unwrap().unwrap();
        assert_eq!(done.state, ItemState::Done, "finished by the whole answer");
    })
    .await;
}

/// A turn lost after a reply that finished nothing: the turn given their
/// words again marks their ask done with crew.work and answers them, and
/// that answer is posted though it finishes nothing itself.
#[tokio::test(flavor = "multi_thread")]
async fn the_answer_after_crew_work_done_following_a_lost_unfinished_reply_is_posted() {
    use crate::boss::closing::tests::result;
    use crate::boss::reply::{deliver, Teller};
    const WHOLE: &str = "Billing and auth are both done.";
    with_stores(|pool, store| async move {
        let main = Main::readied(pool, &store).await;
        let c = &main.c;
        let given = heard(&store, c, "dm:m1", ASKED).await;
        let teller = Teller::Crew(Arc::downgrade(&main.crew));
        let ask = crate::boss::work::asks::ask_id(c.id, "dm:m1");
        let cut = workforce_agent::runner::RunResult {
            hit_round_cap: true,
            ..result(TABLE, &[])
        };
        let first = BossTurn::new(format!("{}:0", c.latest_turn()), &given_before(&given, 0));
        assert!(deliver(&teller, store.as_ref(), c, &first, &cut)
            .await
            .is_some());
        let open = store.item(ask).await.unwrap().unwrap();
        store
            .save_item(&WorkItem {
                state: ItemState::Done,
                evidence: Some("PR 12 merged".into()),
                done_at: Some(chrono::Utc::now()),
                ..open
            })
            .await
            .unwrap();
        let again = BossTurn::new(format!("{}:1", c.latest_turn()), &given_before(&given, 1));
        let whole = deliver(&teller, store.as_ref(), c, &again, &result(WHOLE, &[])).await;
        assert!(whole.is_some());
        assert_eq!(told(&main.rows(c)), [TABLE, WHOLE]);
    })
    .await;
}

/// A helper given the person's words while its work goes on replies where
/// it stands: that reply finishes nothing, and still answers those words,
/// so no turn after it is owed them.
#[tokio::test(flavor = "multi_thread")]
async fn a_helper_s_reply_while_its_work_goes_on_answers_the_words_it_was_given() {
    use crate::boss::closing::tests::result;
    use crate::boss::reply::{deliver, Teller};
    const RUNNING: &str = "Still running: the release flow is half drawn.";
    with_stores(|pool, store| async move {
        let main = Main::readied(pool, &store).await;
        let (helper, _) = main.helped(&store, "Draw me the release flow.").await;
        let given = heard(&store, &helper, "dm:m2", "How far along is it?").await;
        let teller = Teller::Crew(Arc::downgrade(&main.crew));
        let sent = workforce_agent::runner::ToolInvocation {
            tool_name: "crew.send".into(),
            input: json!({ "session_id": "s-1", "message": "Finish the flow." }),
            output: serde_json::Value::Null,
            success: true,
            policy_decision: "allow".into(),
            duration_ms: 1,
            denial_reason: None,
            error: None,
        };
        let left = workforce_agent::runner::RunResult {
            tool_invocations: vec![sent],
            ..result(RUNNING, &[])
        };
        let turn = BossTurn::new(helper.latest_turn(), &given);
        assert!(deliver(&teller, store.as_ref(), &helper, &turn, &left)
            .await
            .is_some());
        assert_eq!(told(&main.rows(&main.c)), [RUNNING]);
        let asked = crate::boss::work::asks::ask_id(helper.id, "dm:m2");
        let asked = store.item(asked).await.unwrap().unwrap();
        assert!(asked.replied_at.is_some(), "kept as its reply: {asked:?}");
        assert!(asked.state.is_open(), "its work goes on: {asked:?}");
        assert_eq!(
            turn.closing(store.as_ref(), &helper, &left).await,
            Closing::Answered
        );
    })
    .await;
}

/// The ask of `key` in `c`, marked done with crew.work after a tell said
/// the turn was on it.
async fn worked_done(store: &Arc<dyn BossStore>, c: &Conversation, key: &str) -> Uuid {
    crate::boss::work::asks::replied(store.as_ref(), c, None)
        .await
        .unwrap();
    let id = crate::boss::work::asks::ask_id(c.id, key);
    let open = store.item(id).await.unwrap().unwrap();
    store
        .save_item(&WorkItem {
            state: ItemState::Done,
            evidence: Some("PR 12 merged".into()),
            done_at: Some(chrono::Utc::now()),
            ..open
        })
        .await
        .unwrap();
    id
}

/// "On it.", the ask marked done with crew.work, then the answer, in main
/// and in a helper: the answer is posted, and the ask stays done.
#[tokio::test(flavor = "multi_thread")]
async fn the_answer_after_on_it_and_crew_work_done_is_posted_in_main_and_a_helper() {
    use crate::boss::closing::tests::result;
    use crate::boss::reply::{deliver, Teller};
    const WHOLE: &str = "PR 12 is merged, and its checks are green.";
    with_stores(|pool, store| async move {
        let main = Main::readied(pool, &store).await;
        let teller = Teller::Crew(Arc::downgrade(&main.crew));
        let c = &main.c;
        let given = heard(&store, c, "dm:m0", ASKED).await;
        let ask = worked_done(&store, c, "dm:m0").await;
        let turn = BossTurn::new(c.latest_turn(), &given);
        let replied = deliver(&teller, store.as_ref(), c, &turn, &result(WHOLE, &[])).await;
        assert!(replied.is_some(), "main's answer");
        assert_eq!(told(&main.rows(c)), [WHOLE]);
        let done = store.item(ask).await.unwrap().unwrap();
        assert_eq!(done.state, ItemState::Done, "{done:?}");

        let (helper, _) = main.helped(&store, "Draw me the release flow.").await;
        let given = heard(&store, &helper, "dm:m2", "Is PR 12 merged?").await;
        let ask = worked_done(&store, &helper, "dm:m2").await;
        let turn = BossTurn::new(helper.latest_turn(), &given);
        let replied = deliver(&teller, store.as_ref(), &helper, &turn, &result(WHOLE, &[])).await;
        assert!(replied.is_some(), "the helper's answer");
        assert_eq!(told(&main.rows(c)), [WHOLE, WHOLE]);
        let done = store.item(ask).await.unwrap().unwrap();
        assert_eq!(done.state, ItemState::Done, "{done:?}");
    })
    .await;
}

const BUILD: &str = "Is the nightly build green?\nIt failed twice this week.";
const DOCS: &str = "And are the docs up?";
const BOTH: &str = "The nightly build is green, and the docs are up.";

/// Two of the person's messages given to one turn, answered by one reply:
/// it reaches them once, closes each as replied, and neither comes back to
/// be answered again (DW-1302 §7.2).
#[tokio::test(flavor = "multi_thread")]
async fn one_reply_to_two_messages_reaches_the_person_once_and_neither_comes_back() {
    use crate::boss::work::asks;
    with_stores(|pool, store| async move {
        let main = Main::readied(pool, &store).await;
        let c = &main.c;
        let mut given = heard(&store, c, "dm:m1", BUILD).await;
        given.extend(heard(&store, c, "dm:m2", DOCS).await);
        says_once(&main.llm, DOCS, BOTH).await;

        let closing = main.turn(c, &given, &format!("{BUILD} {DOCS}")).await;

        assert_eq!(closing, Closing::Answered);
        assert_eq!(told(&main.rows(c)), [BOTH], "told once");
        assert!(asks::after_turn(store.as_ref(), c)
            .await
            .unwrap()
            .is_empty());
        for key in ["dm:m1", "dm:m2"] {
            let ask = store.item(asks::ask_id(c.id, key)).await.unwrap().unwrap();
            assert_eq!(
                (ask.state, ask.evidence.as_deref(), ask.carry_at),
                (ItemState::Done, Some(asks::REPLIED), None),
                "{key}: answered, it never comes back"
            );
        }
    })
    .await;
}

/// A successful call of the tool `tool` given `input`.
fn called(tool: &str, input: serde_json::Value) -> workforce_agent::runner::ToolInvocation {
    workforce_agent::runner::ToolInvocation {
        tool_name: tool.into(),
        input,
        output: json!({}),
        success: true,
        policy_decision: "allow".into(),
        duration_ms: 1,
        denial_reason: None,
        error: None,
    }
}

/// A message given while a turn answering another runs is answered by its
/// closing words with the first: each reaches the person once, in one
/// reply, and both are closed as replied (DW-1302 §7.3).
#[tokio::test(flavor = "multi_thread")]
async fn a_message_given_while_a_turn_runs_is_answered_with_it_once() {
    use crate::boss::closing::tests::result;
    use crate::boss::reply::{close_replied, delivered, Teller};
    use crate::boss::work::asks;
    with_stores(|pool, store| async move {
        let main = Main::readied(pool, &store).await;
        let c = &main.c;
        let first = heard(&store, c, "dm:m1", BUILD).await;
        let turn = BossTurn::new(c.latest_turn(), &first);
        let follow_up = format!("boss:{}:1", turn.id());
        turn.followed_up(&follow_up, &heard(&store, c, "dm:m2", DOCS).await);
        let left = result(BOTH, &[follow_up.as_str()]);
        let teller = Teller::Crew(Arc::downgrade(&main.crew));

        let reply = delivered(&teller, store.as_ref(), c, &turn, &left)
            .await
            .unwrap();
        let bosses = crate::boss::Bosses::local(Arc::clone(&store));
        close_replied(&bosses, c, &turn, &left, Some(&reply), &[]).await;

        assert_eq!(told(&main.rows(c)), [BOTH], "told once");
        for key in ["dm:m1", "dm:m2"] {
            let ask = store.item(asks::ask_id(c.id, key)).await.unwrap().unwrap();
            assert_eq!(
                (ask.state, ask.evidence.as_deref()),
                (ItemState::Done, Some(asks::REPLIED)),
                "{key}"
            );
        }
    })
    .await;
}

/// A turn closes only the messages it answered, however a word of it
/// marked all of them replied to: not one a tell naming another finished,
/// nor one it only said where it stands on or held them off on; each
/// still comes back to the boss to be answered (DW-1302 §7.2).
#[tokio::test(flavor = "multi_thread")]
async fn a_turn_closes_only_the_messages_it_answered() {
    use crate::boss::closing::tests::result;
    use crate::boss::reply::close_replied;
    use crate::boss::work::asks;
    with_stores(|pool, store| async move {
        let main = Main::readied(pool, &store).await;
        let c = &main.c;
        let bosses = crate::boss::Bosses::local(Arc::clone(&store));
        let ask = |key: &str| {
            let store = Arc::clone(&store);
            let id = asks::ask_id(c.id, key);
            async move { store.item(id).await.unwrap().unwrap() }
        };
        let tell = |input| called("crew.tell_person", input);

        let mut given = heard(&store, c, "dm:m1", BUILD).await;
        given.extend(heard(&store, c, "dm:m2", DOCS).await);
        let turn = BossTurn::new(c.latest_turn(), &given);
        asks::replied(store.as_ref(), c, None).await.unwrap();
        let named = workforce_agent::runner::RunResult {
            tool_invocations: vec![tell(json!({
                "text": "The docs are up.",
                "ask": asks::ask_id(c.id, "dm:m2").to_string(),
                "done": true,
            }))],
            ..result("", &[])
        };
        close_replied(&bosses, c, &turn, &named, None, &[]).await;
        assert!(
            ask("dm:m1").await.state.is_open(),
            "the tell named the other"
        );
        assert_eq!(ask("dm:m2").await.state, ItemState::Done);

        let more = heard(&store, c, "dm:m3", "And the release notes?").await;
        let turn = BossTurn::new(c.latest_turn(), &more);
        asks::replied(store.as_ref(), c, None).await.unwrap();
        let progress = workforce_agent::runner::RunResult {
            tool_invocations: vec![tell(json!({
                "text": "Looking at the release notes now.",
                "kind": "progress",
            }))],
            ..result("", &[])
        };
        close_replied(&bosses, c, &turn, &progress, None, &[]).await;
        assert!(ask("dm:m3").await.state.is_open(), "a word of progress");

        let holding = workforce_agent::runner::RunResult {
            tool_invocations: vec![tell(
                json!({ "text": "Checking now, then I'll let you know." }),
            )],
            ..result("", &[])
        };
        close_replied(&bosses, c, &turn, &holding, None, &[]).await;
        assert!(
            ask("dm:m3").await.state.is_open(),
            "a word that only holds them off"
        );
    })
    .await;
}

/// A later turn's word about one of the person's open messages, named in
/// about, is its answer: it reaches them under no other name, is kept as
/// its reply and, said done, closes that message and no other.
#[tokio::test(flavor = "multi_thread")]
async fn a_later_word_about_an_open_message_answers_that_one_alone() {
    use crate::boss::work::{self, asks};
    const GREEN: &str = "The nightly build is green again.";
    with_stores(|pool, store| async move {
        let main = Main::readied(pool, &store).await;
        heard(&store, &main.c, "dm:m1", BUILD).await;
        heard(&store, &main.c, "dm:m2", DOCS).await;
        store.begin_turn(main.c.id).await.unwrap();
        let c = store.conversation(main.c.id).await.unwrap().unwrap();
        let (_, oversight) = main.crew.overseer_named(&c.key.agent).unwrap();
        let bound = main
            .crew
            .conversing_bound(&c.key.agent, &oversight.scope)
            .unwrap();
        let build = asks::ask_id(c.id, "dm:m1");
        let about = work::handle(build);
        let telling = crate::desk_crew::conversing::Telling {
            text: GREEN,
            place: None,
            kind: Some(workforce_desk::update_write::EventKind::Finished),
            done: true,
            asks: &[],
            answer: None,
            about: Some(&about),
        };

        main.crew.tell_person(&bound, &c, telling).await.unwrap();

        assert_eq!(told(&main.rows(&c)), [GREEN], "under no other name");
        let build = store.item(build).await.unwrap().unwrap();
        assert_eq!(build.state, ItemState::Done);
        assert!(build.replied_at.is_some(), "kept as its reply");
        let docs = store
            .item(asks::ask_id(c.id, "dm:m2"))
            .await
            .unwrap()
            .unwrap();
        assert!(docs.state.is_open(), "the other stays open");
    })
    .await;
}

/// One reply to two messages from a turn that left their work going on
/// closes neither: each still comes back to the boss until it is finished.
#[tokio::test(flavor = "multi_thread")]
async fn one_reply_to_two_messages_while_their_work_goes_on_closes_neither() {
    use crate::boss::closing::tests::result;
    use crate::boss::reply::{close_replied, delivered, Teller};
    use crate::boss::work::asks;
    with_stores(|pool, store| async move {
        let main = Main::readied(pool, &store).await;
        let c = &main.c;
        let mut given = heard(&store, c, "dm:m1", BUILD).await;
        given.extend(heard(&store, c, "dm:m2", DOCS).await);
        let left = workforce_agent::runner::RunResult {
            tool_invocations: vec![called(
                "crew.send",
                json!({ "session_id": "s-1", "message": "Rebuild and publish the docs." }),
            )],
            ..result(BOTH, &[])
        };
        let turn = BossTurn::new(c.latest_turn(), &given);
        let teller = Teller::Crew(Arc::downgrade(&main.crew));
        let reply = delivered(&teller, store.as_ref(), c, &turn, &left)
            .await
            .unwrap();
        assert_eq!(reply.answers.len(), 2);

        let bosses = crate::boss::Bosses::local(Arc::clone(&store));
        close_replied(&bosses, c, &turn, &left, Some(&reply), &[]).await;
        asks::after_turn(store.as_ref(), c).await.unwrap();

        for key in ["dm:m1", "dm:m2"] {
            let ask = store.item(asks::ask_id(c.id, key)).await.unwrap().unwrap();
            assert!(ask.replied_at.is_some(), "{key}: replied to");
            assert!(ask.state.is_open(), "{key}: its work goes on");
            assert!(ask.carry_at.is_some(), "{key}: it comes back to the boss");
        }
        let replied = workforce_agent::runner::RunResult {
            tool_invocations: Vec::new(),
            ..left
        };
        close_replied(
            &bosses,
            c,
            &turn,
            &replied,
            Some(&reply),
            &["dm:m2".to_string()],
        )
        .await;
        let ask = |key: &str| {
            let store = Arc::clone(&store);
            let id = asks::ask_id(c.id, key);
            async move { store.item(id).await.unwrap().unwrap() }
        };
        assert_eq!(ask("dm:m1").await.evidence.as_deref(), Some(asks::REPLIED));
        assert!(
            ask("dm:m2").await.state.is_open(),
            "words the turn left unanswered stay open"
        );
    })
    .await;
}

/// The person asked in a thread and wrote last in their DM: a tell naming
/// no place reaches them in the DM, so, of the work it tells of, it is no
/// reply on their words in the thread, which come back for the boss to
/// answer there.
#[tokio::test(flavor = "multi_thread")]
async fn a_tell_in_the_dm_of_work_for_words_in_a_thread_replies_to_none() {
    use crate::boss::work::{asks, waits};
    with_stores(|pool, store| async move {
        let main = Main::readied(pool, &store).await;
        let c = main.c.clone();
        let in_thread = format!("thread:{}:m1", Uuid::new_v4());
        heard(&store, &c, &in_thread, "Is PR 12 merged?").await;
        let session = Uuid::new_v4().to_string();
        waits::set_going(store.as_ref(), &c, waits::Going::of(&session, None)).await;
        let ask = asks::ask_id(c.id, &in_thread);
        assert!(waits::work_waited(&store.item(ask).await.unwrap().unwrap()));
        heard(&store, &c, "dm:m2", "When is the release?").await;

        let seq = store
            .record(&NewNotice {
                conversation: c.id,
                kind: NoticeKind::TurnEnd,
                source: "crew".into(),
                about: Some(format!("session:{session}")),
                dedupe: format!("end:{session}"),
                text: "A session finished its turn.".into(),
                at: store.now().await.unwrap(),
                digest: None,
            })
            .await
            .unwrap()
            .unwrap();
        let end: Vec<Notice> = store
            .pending(c.id, 40)
            .await
            .unwrap()
            .into_iter()
            .filter(|n| n.seq == seq)
            .collect();
        let turn = BossTurn::new(c.latest_turn(), &[]);
        let released = waits::work_ended(store.as_ref(), &c, &end, turn.id(), waits::unlined)
            .await
            .unwrap();
        turn.work(|w| w.release(released));
        let (_, oversight) = main.crew.overseer_named(&c.key.agent).unwrap();
        let bound = main
            .crew
            .conversing_bound(&c.key.agent, &oversight.scope)
            .unwrap();
        let (crew, at) = (Arc::clone(&main.crew), c.clone());
        crate::boss::hands::within_boss_turn(Some(Arc::clone(&turn)), async move {
            let about = format!("session:{session}");
            let telling = crate::desk_crew::conversing::Telling {
                text: "PR 12 is merged.",
                place: None,
                kind: Some(workforce_desk::update_write::EventKind::Finished),
                done: false,
                asks: &[],
                answer: None,
                about: Some(&about),
            };
            let told = crew.tell_person(&bound, &at, telling).await.unwrap();
            assert_eq!(told[crate::boss::person::LANDED], crate::boss::person::DM);
        })
        .await;

        let released = turn.work(|w| w.take_released(|_| true));
        assert!(waits::settle(store.as_ref(), &released)
            .await
            .unwrap()
            .is_empty());
        let back = store.item(ask).await.unwrap().unwrap();
        assert!(
            back.state.is_open() && asks::unreplied(&back) && back.carry_at.is_some(),
            "told in the DM, not where they asked: owed back, {back:?}"
        );
    })
    .await;
}
