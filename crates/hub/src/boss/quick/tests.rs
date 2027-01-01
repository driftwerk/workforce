use chrono::Utc;
use uuid::Uuid;
use workforce_agent::runner::InjectedMessage;
use workforce_agent::tools::approval::SelfServe;
use workforce_common::channels::desk::{DeliveryKind, DeskMark};
use workforce_common::channels::DESK_CHANNEL;

use super::*;
use crate::boss::board::Stands;
use crate::boss::person::{told_in, Via, Words};
use crate::boss::store::{
    ChannelState, Child, DigestState, Facts, MemoryBossStore, NewDigest, Notice, Outcome,
    TurnDigest,
};
use crate::boss::BossKey;
use crate::hub_core::live_turns::{Control, LiveTurn};
use crate::serve::TurnInbox;

fn conversation(child: bool) -> Conversation {
    let now = Utc::now();
    Conversation {
        id: Uuid::new_v4(),
        key: BossKey::main("desk", "kingsley"),
        created_at: now,
        turns: 0,
        pause: None,
        beneath: None,
        go_on_until: None,
        failures: 0,
        last_failure: None,
        reseed: false,
        imported_at: None,
        child: child.then(|| Child {
            parent: Uuid::new_v4(),
            item: None,
            anchor: "row-1".into(),
            state: ChannelState::Open,
            done_at: None,
            archived_at: None,
            watch: false,
            helper: false,
            starts: 0,
            retired_at: None,
            retired_item: None,
        }),
    }
}

#[test]
fn spoken_words_are_answered_soonest_then_main_then_elsewhere() {
    assert_eq!(after(&conversation(false), true), SPOKEN_AFTER);
    assert_eq!(after(&conversation(true), true), SPOKEN_AFTER);
    assert_eq!(after(&conversation(false), false), MAIN_AFTER);
    assert_eq!(after(&conversation(true), false), QUICK_AFTER);
}

fn turned(label: &str, minutes_ago: i64, headline: &str) -> TurnDigest {
    let session = Uuid::new_v4();
    let ended = Utc::now() - chrono::Duration::minutes(minutes_ago);
    TurnDigest {
        turn: NewDigest {
            id: NewDigest::id_of(session, ended),
            session,
            ended_at: ended,
            outcome: Outcome::Finished,
            reply: headline.into(),
            facts: Facts {
                label: label.into(),
                headline: headline.into(),
                ..Facts::default()
            },
        },
        reply_chars: 0,
        digest: None,
        state: DigestState::Plain,
        claimed_at: None,
        attempts: 2,
        recorded_at: ended,
    }
}

fn line(name: &str, turn: Option<TurnDigest>) -> BoardRow {
    BoardRow {
        name: name.into(),
        handle: Uuid::new_v4().to_string(),
        state: Stands::Idle,
        headline: None,
        since: Utc::now(),
        asks: 0,
        turn,
    }
}

fn words(text: &str) -> Vec<Heard> {
    vec![Heard {
        text: text.into(),
        user: "kingsley".into(),
        external_id: None,
        at: Utc::now(),
        origin: None,
    }]
}

#[test]
fn the_cards_read_are_of_what_the_waiting_words_name_newest_first_at_most_three() {
    let rows = [
        line(
            "#Billing export",
            Some(turned("Ticket 1", 5, "Export shipped.")),
        ),
        line("Atlas", Some(turned("Atlas", 1, "Login fixed."))),
        line("#Renewal", None),
        line("#Docs", Some(turned("Docs", 9, "Docs written."))),
    ];
    let cards = named(
        &rows,
        &words("how are atlas and the billing export? and renewal?"),
    );
    assert_eq!(cards.len(), 2, "{cards:?}");
    assert!(cards[0].contains("Login fixed."), "{cards:?}");
    assert!(cards[1].contains("Export shipped."), "{cards:?}");
    assert!(named(&rows, &words("hi")).is_empty());

    let many: Vec<BoardRow> = (0..5)
        .map(|n| {
            line(
                &format!("work{n}"),
                Some(turned(&format!("work{n}"), n, "Done.")),
            )
        })
        .collect();
    assert_eq!(
        named(&many, &words("work0 work1 work2 work3 work4")).len(),
        NAMED
    );
}

/// What the person asked in a thread, the work under it and the sessions on
/// either are no lines of the DM's board; the DM's own are.
#[test]
fn a_line_for_what_was_asked_in_a_thread_is_told_from_the_dms_own() {
    let now = Utc::now();
    let item = |source: Option<&str>| WorkItem {
        source: source.map(str::to_string),
        ..work::blank(Uuid::new_v4(), Uuid::nil(), now, now)
    };
    let asked = item(Some("asked:thread:row-1:m-1"));
    let session = Uuid::new_v4();
    let under = WorkItem {
        parent: Some(asked.id),
        holder: Holder::Session(session),
        ..item(None)
    };
    let own = item(Some("asked:dm:m-2"));
    let items = [asked, under, own];
    let from: Vec<bool> = items.iter().map(|i| from_thread(i, &items)).collect();
    assert_eq!(from, [true, true, false]);

    let row = |handle: String| BoardRow {
        handle,
        ..line("x", None)
    };
    let ask = work::handle(items[0].id);
    assert!(is_for(&row(ask.clone()), &items[0]));
    assert!(is_for(&row(format!("helper h · for ask {ask}")), &items[0]));
    assert!(is_for(&row(session.to_string()), &items[1]));
    assert!(!is_for(&row(work::handle(items[2].id)), &items[0]));
}

#[test]
fn only_the_persons_words_and_the_bosss_replies_are_read_as_exchanges() {
    let marked = |role, desk: DeskMark| SessionMessage {
        role,
        desk: Some(desk),
        ..SessionMessage::user("x", None, None, None)
    };
    assert!(exchanged(&SessionMessage::user(
        "ship it", None, None, None
    )));
    assert!(exchanged(&marked(
        MessageRole::Assistant,
        DeskMark::default()
    )));
    assert!(!exchanged(&marked(
        MessageRole::User,
        DeskMark {
            notice: Some("turn_end".into()),
            ..DeskMark::default()
        }
    )));
    assert!(!exchanged(&marked(
        MessageRole::Assistant,
        DeskMark {
            note: true,
            ..DeskMark::default()
        }
    )));
    assert!(!exchanged(&marked(
        MessageRole::System,
        DeskMark::default()
    )));
    let round = format!("{} They wrote in a thread.", crate::desk_surface::CHECK_IN);
    assert!(
        !exchanged(&SessionMessage::user(&round, None, None, None)),
        "a round it was given holds words said anywhere"
    );
    assert!(!exchanged(&marked(
        MessageRole::Assistant,
        DeskMark {
            notice: Some("handed".into()),
            noticed: true,
            ..DeskMark::default()
        }
    )));
}

/// How long a quick reply already owed has to be sent, or not.
const SETTLES: Duration = Duration::from_secs(2);

/// A boss's main on its DM, with a message a thread is on, its light model
/// a mock that says which of the topics it read it is checking.
struct Dm {
    service: Arc<AgentService>,
    llm: wiremock::MockServer,
    bosses: Bosses,
    main: Conversation,
    /// The DM's message the thread is on.
    parent: String,
    /// The person's words given to a turn so far.
    given: std::sync::atomic::AtomicUsize,
    _dir: tempfile::TempDir,
}

/// Its turn live on the person's words.
struct Live {
    turn: Arc<BossTurn>,
    live: LiveTurn,
    _inbox: TurnInbox,
    _watching: tokio_util::task::AbortOnDropHandle<()>,
}

impl Dm {
    /// One whose light model names each of `topics` it reads.
    async fn about(topics: &[&str]) -> Self {
        use wiremock::matchers::{body_string_contains, method, path};
        let dir = tempfile::tempdir().unwrap();
        let (service, llm) = crate::serve::testing::service_on_mock_llm(dir.path()).await;
        llm.reset().await;
        for topic in topics {
            let said = format!("On it: checking the {topic} now.");
            let reply = wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "c1", "object": "chat.completion", "model": "mock",
                "choices": [{
                    "index": 0,
                    "message": {"role": "assistant", "content": said},
                    "finish_reason": "stop"
                }],
                "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}
            }));
            wiremock::Mock::given(method("POST"))
                .and(path("/v1/chat/completions"))
                .and(body_string_contains(*topic))
                .respond_with(reply)
                .mount(&llm)
                .await;
        }
        let person = Uuid::new_v4().to_string();
        let sessions = service.sessions.as_ref();
        let mut head = sessions
            .get_or_create(DESK_CHANNEL, &person, service.agent_id.as_str())
            .unwrap();
        let parent = head.add_assistant_message("The guest list is in the folder.", 0);
        sessions.save(&head).unwrap();
        let bosses = Bosses::local(Arc::new(MemoryBossStore::default()));
        let key = BossKey::main(service.agent_id.as_str(), &person);
        let main = bosses
            .store
            .ensure(head.id.parse().unwrap(), &key)
            .await
            .unwrap();
        Self {
            service,
            llm,
            bosses,
            main,
            parent,
            given: Default::default(),
            _dir: dir,
        }
    }

    /// What the person writes as `said`, each in the thread or the DM, given
    /// to main as Desk gives it, its ask on main's list: long enough ago to
    /// be owed a quick reply.
    async fn wrote(&self, said: &[(bool, &str)]) -> Vec<Notice> {
        use std::sync::atomic::Ordering;
        for (i, &(in_thread, text)) in said.iter().enumerate() {
            let via = match in_thread {
                true => Via::Thread(&self.parent),
                false => Via::Desk,
            };
            let words = Words {
                id: format!("m-{}-{i}", self.given.load(Ordering::Relaxed)),
                text,
                shown: text,
                mark: DeskMark {
                    thread_of: via.thread().map(str::to_string),
                    ..DeskMark::default()
                },
                trust: None,
                via,
                files: &[],
                unseen: None,
                spoken: false,
                origin: None,
            };
            let sessions = self.service.sessions.as_ref();
            person::take(&self.bosses, sessions, &self.main, words)
                .await
                .unwrap();
        }
        let store = self.bosses.store.as_ref();
        let before = self.given.fetch_add(said.len(), Ordering::Relaxed);
        let mut given = store.pending(self.main.id, 50).await.unwrap();
        given.drain(..before);
        assert_eq!(given.len(), said.len());
        given
            .iter_mut()
            .for_each(|n| n.notice.at -= chrono::Duration::seconds(3));
        asks::track(store, &self.main, &given).await.unwrap();
        given
    }

    /// Main's turn live on `given`, its quick replies watched as its runner
    /// has them.
    async fn turn_on(&self, given: &[Notice]) -> Live {
        let session = self.main.id.to_string();
        let (live, inbox) = self
            .service
            .begin_live_turn(&session, SelfServe::Unanswerable, None)
            .await
            .unwrap();
        let turn = BossTurn::new("c:1".into(), given);
        let watching = Replies {
            bosses: self.bosses.clone(),
            service: Arc::clone(&self.service),
            c: self.main.clone(),
            crew: None,
            told: told_in,
            turn: Arc::clone(&turn),
            untaken: live.untaken(),
        }
        .watched(&session);
        Live {
            turn,
            live,
            _inbox: inbox,
            _watching: watching,
        }
    }

    /// `given` handed to `on`'s turn in one follow-up, untaken.
    async fn follow_up(&self, on: &Live, given: &[Notice]) {
        on.turn.followed_up("given-1", given);
        let text: Vec<&str> = given.iter().map(|n| n.notice.text.as_str()).collect();
        let message = InjectedMessage::UserMessage {
            text: text.join("\n\n"),
            user: self.main.key.person.clone(),
            external_id: Some("given-1".into()),
        };
        self.service
            .live_turns
            .apply(&self.main.id.to_string(), Control::Inject(message))
            .await;
    }

    /// The quick replies sent in the thread, or the DM.
    fn sent(&self, in_thread: bool) -> Vec<String> {
        let channel = match in_thread {
            true => dm_thread_channel(&self.parent),
            false => DESK_CHANNEL.to_string(),
        };
        let sessions = self.service.sessions.as_ref();
        sessions
            .find(&channel, &self.main.key.person)
            .unwrap()
            .and_then(|head| sessions.get(&head.id).unwrap())
            .map(|s| s.messages)
            .unwrap_or_default()
            .into_iter()
            .filter(|m| m.desk.as_ref().and_then(|d| d.delivery) == Some(DeliveryKind::QuickReply))
            .map(|m| m.content)
            .collect()
    }

    /// Once `dm` quick replies were sent in the DM and `thread` in the
    /// thread, and no more came after them.
    async fn settled(&self, dm: usize, thread: usize) {
        let sent = || (self.sent(false).len(), self.sent(true).len());
        let _ = tokio::time::timeout(Duration::from_secs(15), async {
            while sent().0 < dm || sent().1 < thread {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await;
        tokio::time::sleep(SETTLES).await;
        assert_eq!(
            sent(),
            (dm, thread),
            "{:?} in the DM, {:?} in the thread",
            self.sent(false),
            self.sent(true)
        );
    }

    /// What the light model was asked for each quick reply.
    async fn read(&self) -> Vec<String> {
        self.llm
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| String::from_utf8_lossy(&r.body).into_owned())
            .filter(|body| body.contains("What the person just wrote"))
            .collect()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_quick_reply_in_a_thread_is_written_from_that_thread_and_sent_there() {
    let dm = Dm::about(&["harbour map", "seating plan"]).await;
    dm.wrote(&[(false, "Which harbour map do the boats use?")])
        .await;
    let given = dm
        .wrote(&[(true, "Use the blue seating plan, not the green one")])
        .await;
    let _live = dm.turn_on(&given).await;

    dm.settled(0, 1).await;
    assert_eq!(dm.sent(true), ["On it: checking the seating plan now."]);
    let [read] = dm.read().await.try_into().unwrap();
    assert!(read.contains("the blue seating plan"), "{read}");
    assert!(
        read.contains("The guest list is in the folder."),
        "the message the thread is on: {read}"
    );
    assert!(!read.contains("harbour"), "nothing of the DM: {read}");
}

#[tokio::test(flavor = "multi_thread")]
async fn thanks_in_a_thread_get_no_quick_reply_and_still_reach_the_turn() {
    let dm = Dm::about(&["harbour map"]).await;
    let asked = dm
        .wrote(&[(false, "The harbour map is out of date, can you redo it?")])
        .await;
    let live = dm.turn_on(&asked).await;
    let thanked = dm.wrote(&[(true, "no worries, yep, cheers")]).await;
    dm.follow_up(&live, &thanked).await;

    tokio::time::sleep(MAIN_AFTER).await;
    dm.settled(1, 0).await;
    assert_eq!(dm.sent(false), ["On it: checking the harbour map now."]);
    assert_eq!(
        live.turn.given_in("given-1"),
        [thanked[0].notice.dedupe.clone()]
    );
    let untaken = live.live.untaken().waiting();
    assert!(
        untaken.iter().any(|h| h.text.contains("no worries, yep")),
        "the turn takes them in: {untaken:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn thanks_in_the_dm_get_no_quick_reply() {
    let dm = Dm::about(&[]).await;
    let given = dm.wrote(&[(false, "ok, cheers")]).await;
    let _live = dm.turn_on(&given).await;

    tokio::time::sleep(MAIN_AFTER).await;
    dm.settled(0, 0).await;
    assert!(dm.read().await.is_empty(), "none is written");
}

#[tokio::test(flavor = "multi_thread")]
async fn thanks_that_also_ask_for_something_get_a_quick_reply() {
    let dm = Dm::about(&["harbour map"]).await;
    let given = dm
        .wrote(&[
            (false, "cheers, now look at the harbour map as well"),
            (true, "ok, cheers"),
        ])
        .await;
    let _live = dm.turn_on(&given).await;

    dm.settled(1, 0).await;
    assert_eq!(dm.sent(false), ["On it: checking the harbour map now."]);
}

/// Words waiting in the DM and in a thread at once, those a turn opened on
/// and those of one follow-up, each get a reply about and in their own
/// place, though main's session and its work list hold the thread's too.
#[tokio::test(flavor = "multi_thread")]
async fn words_waiting_in_the_dm_and_a_thread_never_share_a_quick_reply() {
    let dm = Dm::about(&["harbour map", "seating plan"]).await;
    let both = [
        (false, "Where is the harbour map?"),
        (true, "Is the seating plan done?"),
    ];
    let given = dm.wrote(&both).await;
    let sessions = dm.service.sessions.as_ref();
    let mut head = sessions.get(&dm.main.id.to_string()).unwrap().unwrap();
    let round = format!(
        "{} They wrote of the seating plan.",
        crate::desk_surface::CHECK_IN
    );
    head.add_user_message(&round, None);
    sessions.save(&head).unwrap();
    let live = dm.turn_on(&given).await;
    dm.settled(1, 1).await;

    let more = dm
        .wrote(&[
            (true, "And who made the seating plan?"),
            (false, "And who drew the harbour map?"),
        ])
        .await;
    dm.follow_up(&live, &more).await;
    dm.settled(2, 2).await;

    assert_eq!(
        dm.sent(false),
        ["On it: checking the harbour map now."; 2],
        "the DM's"
    );
    assert_eq!(
        dm.sent(true),
        ["On it: checking the seating plan now."; 2],
        "the thread's"
    );
    for read in dm.read().await {
        assert_ne!(
            read.contains("harbour"),
            read.contains("seating"),
            "of one place alone: {read}"
        );
    }
}
