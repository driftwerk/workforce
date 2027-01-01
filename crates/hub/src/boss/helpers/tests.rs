use std::sync::Arc;

use chrono::Utc;
use uuid::Uuid;
use workforce_common::channels::DESK_CHANNEL;
use workforce_common::session::{InMemorySessionStore, SessionMessage};

use super::*;
use crate::boss::store::{Child, Holder, ItemKind, MemoryBossStore};
use crate::boss::BossKey;

fn ask(main: Uuid, dedupe: &str, title: &str, detail: &str) -> WorkItem {
    let now = Utc::now();
    WorkItem {
        kind: ItemKind::Ask,
        title: title.into(),
        detail: detail.into(),
        source: Some(format!("asked:{dedupe}")),
        ..work::blank(asks::ask_id(main, dedupe), main, now, now)
    }
}

#[test]
fn a_helper_hangs_on_the_persons_own_row_when_they_wrote_in_the_dm() {
    let main = Uuid::new_v4();
    let theirs = ask(main, "dm:m1", "Why is the export slow?", "");
    assert_eq!(anchor_of(main, &theirs), (person::row_id(main, "m1"), true));
}

#[test]
fn a_helper_on_words_from_elsewhere_hangs_on_a_row_of_its_own() {
    let main = Uuid::new_v4();
    for dedupe in ["slack:1700000000.0001", "hub"] {
        let elsewhere = ask(main, dedupe, "Why is the export slow?", "");
        let (row, own) = anchor_of(main, &elsewhere);
        assert!(!own, "{dedupe}");
        assert_eq!(
            row,
            Uuid::new_v5(&main, format!("helper:{}", elsewhere.id).as_bytes()).to_string()
        );
        assert_ne!(
            row,
            anchor_of(Uuid::new_v4(), &elsewhere).0,
            "each main its own"
        );
    }
}

#[test]
fn a_helper_on_words_in_a_thread_hangs_on_the_row_that_thread_is_on() {
    let main = Uuid::new_v4();
    let replied = ask(main, "thread:t1:m2", "And the import?", "");
    assert_eq!(anchor_of(main, &replied), ("t1".to_string(), true));
}

#[test]
fn a_helper_is_briefed_with_the_persons_whole_words() {
    let main = Uuid::new_v4();
    let short = ask(main, "dm:m1", "Why is the export slow?", "");
    assert_eq!(words_of(&short), "Why is the export slow?");
    let whole = "Why is the export slow?\nIt took an hour last night.";
    let long = ask(main, "dm:m2", "Why is the export slow?", whole);
    assert_eq!(words_of(&long), whole);
}

#[test]
fn a_helper_is_named_by_its_request_clipped() {
    let main = Uuid::new_v4();
    let named = name(&ask(main, "dm:m1", "Why is the export slow?", ""));
    assert_eq!(named, "the helper on “Why is the export slow?”");
    let long = name(&ask(main, "dm:m2", &"x".repeat(200), ""));
    assert!(long.chars().count() < 100, "{long}");
    let named = WorkItem {
        name: Some("Slow export".into()),
        ..ask(main, "dm:m3", "Why is the export slow?", "")
    };
    assert_eq!(name(&named), "the helper on “Slow export”");
}

#[test]
fn an_answer_is_known_by_its_helper_and_the_requests_it_finishes() {
    let main = Uuid::new_v4();
    let (one, two) = (
        ask(main, "dm:m1", "Why is the export slow?", ""),
        ask(main, "dm:m2", "And the import?", ""),
    );
    let helper = Uuid::new_v4();
    let both = answer_id(helper, 0, &[one.clone(), two.clone()]);
    assert_eq!(both, answer_id(helper, 0, &[two.clone(), one.clone()]));
    assert_ne!(both, answer_id(helper, 0, std::slice::from_ref(&one)));
    assert_ne!(
        both,
        answer_id(helper, 3, &[one.clone(), two.clone()]),
        "started again"
    );
    assert_ne!(both, answer_id(Uuid::new_v4(), 0, &[one, two]));
}

#[tokio::test]
async fn an_answer_names_the_requests_its_helper_holds_closed_or_open() {
    let store = crate::boss::store::MemoryBossStore::default();
    let main = store
        .ensure(
            Uuid::new_v4(),
            &super::super::BossKey::main("desk", "kingsley"),
        )
        .await
        .unwrap();
    let asked = store
        .add_item(&ask(main.id, "dm:m1", "Why is the export slow?", ""))
        .await
        .unwrap();
    let helper = store
        .ensure_helper(Uuid::new_v4(), &main, asked.id, "row-1")
        .await
        .unwrap();
    let brief = NewNotice {
        conversation: helper.id,
        kind: NoticeKind::Handed,
        source: "hub".into(),
        about: None,
        dedupe: "helper:brief:1".into(),
        text: "Find why.".into(),
        at: Utc::now(),
        digest: None,
    };
    let helper = store
        .start_helper(helper.id, 0, asked.id, std::slice::from_ref(&brief))
        .await
        .unwrap()
        .unwrap();
    let ids = |answers: Vec<WorkItem>| answers.iter().map(|a| a.id).collect::<Vec<_>>();
    let answers = answering(&store, &helper, &[], true).await.unwrap();
    assert_eq!(ids(answers), [asked.id]);

    let held = store.item(asked.id).await.unwrap().unwrap();
    let done = store
        .save_item(&WorkItem {
            state: ItemState::Done,
            ..held
        })
        .await
        .unwrap()
        .unwrap();
    let answers = answering(&store, &helper, &[], true).await.unwrap();
    assert_eq!(ids(answers), [done.id], "the same answer, told again");
    let named = [work::handle(done.id)];
    assert_eq!(
        asks_named(&store, &helper, &named).await,
        Ok(vec![done.id]),
        "named, though it marked it done"
    );

    store.hand(done.id, main.id).await.unwrap();
    assert!(
        asks_named(&store, &helper, &named).await.is_err(),
        "closed, and main's"
    );
    assert!(
        answering(&store, &helper, &[], true)
            .await
            .unwrap()
            .is_empty(),
        "a later answer is an answer of its own, never taken for the one before"
    );
}

/// A helper is briefed with its own request's words alone: the others the
/// person made are listed as being answered elsewhere, by their handles,
/// and none of their words is given it, not even in main's conversation it
/// is shown, so it answers only its own.
#[tokio::test]
async fn a_helper_is_briefed_with_its_own_request_and_told_the_others_are_not_its_own() {
    let f = family().await;
    let store = f.bosses.store.as_ref();
    let mut said = Vec::new();
    for (id, words) in [
        ("m1", "Why is the export slow?\nIt took an hour last night."),
        ("m2", "Rename the billing job.\nCall it invoices-nightly."),
    ] {
        let seq = store
            .record(&NewNotice {
                conversation: f.main.id,
                kind: NoticeKind::Person,
                source: "desk".into(),
                about: None,
                dedupe: format!("dm:{id}"),
                text: words.into(),
                at: Utc::now(),
                digest: None,
            })
            .await
            .unwrap()
            .unwrap();
        said.push(seq);
    }
    store
        .give(f.main.id, &said, &f.main.latest_turn())
        .await
        .unwrap();
    let given = store
        .person_words(f.main.id, Utc::now() - chrono::Duration::hours(1))
        .await
        .unwrap();
    asks::track(store, &f.main, &given).await.unwrap();
    let mut dm = f.sessions.get(&f.main.id.to_string()).unwrap().unwrap();
    dm.messages.push(SessionMessage::user(
        "Why is the export slow?\nIt took an hour last night.",
        Some("m1"),
        None,
        None,
    ));
    dm.messages.push(SessionMessage {
        id: person::row_id(f.main.id, "m2"),
        ..SessionMessage::user(
            "Rename the billing job.\nCall it invoices-nightly.",
            None,
            None,
            None,
        )
    });
    dm.add_assistant_message("Looking into both now.", 4);
    f.sessions.save(&dm).unwrap();
    let own = store
        .item(asks::ask_id(f.main.id, "dm:m1"))
        .await
        .unwrap()
        .unwrap();
    let other = asks::ask_id(f.main.id, "dm:m2");

    let (helper, briefed) = start(
        &f.bosses,
        &f.sessions,
        &f.main,
        &own,
        "Find why.",
        None,
        chrono_tz::UTC,
    )
    .await
    .unwrap();

    assert!(briefed);
    let brief = store
        .pending(helper.id, 10)
        .await
        .unwrap()
        .into_iter()
        .map(|n| n.notice.text)
        .find(|text| text.contains("You are at work on ask"))
        .expect("its brief");
    assert!(
        brief.contains("It took an hour last night."),
        "its own words: {brief}"
    );
    assert!(
        brief.contains(super::super::runner::NOT_YOURS) && brief.contains(&work::handle(other)),
        "the other request listed as not its own: {brief}"
    );
    assert!(
        !brief.contains("Call it invoices-nightly."),
        "none of the other request's words: {brief}"
    );
    assert!(
        brief.contains("Looking into both now."),
        "main's conversation all the same: {brief}"
    );
    assert!(
        !brief.contains(super::super::runner::OWN_AGAIN_HEAD),
        "none of the person's words of the day: {brief}"
    );
    assert!(
        !brief.contains(work::INDEX),
        "no list of its own to keep: {brief}"
    );
    let listed = &brief[brief.find(super::super::runner::NOT_YOURS).unwrap()..];
    assert!(
        !listed.contains(&work::handle(own.id)),
        "its own request is no other's: {listed}"
    );
}

/// `c`, its child as `child` makes it.
fn child_of(c: &Conversation, child: impl FnOnce(Child) -> Child) -> Conversation {
    Conversation {
        child: c.child.clone().map(child),
        ..c.clone()
    }
}

#[tokio::test]
async fn a_reply_in_a_thread_is_heard_by_its_helper_at_work_main_on_watch_s_else_starts_one() {
    let f = family().await;
    let ask = f
        .bosses
        .store
        .add_item(&ask(f.main.id, "dm:m1", "Why is the export slow?", ""))
        .await
        .unwrap();
    let open = f
        .bosses
        .store
        .ensure_helper(Uuid::new_v4(), &f.main, ask.id, "row-1")
        .await
        .unwrap();
    let main = f.main.id;
    let table = [
        (Some(open.clone()), main, Row::Heard, "a helper at work"),
        (
            Some(child_of(&open, |k| Child {
                watch: true,
                helper: false,
                item: None,
                ..k
            })),
            main,
            Row::Main,
            "the Watch's, which hears only notices",
        ),
        (
            Some(child_of(&open, |k| Child {
                state: ChannelState::Archived,
                ..k
            })),
            main,
            Row::Start,
            "an ended helper",
        ),
        (
            Some(child_of(&open, |k| Child {
                helper: false,
                item: None,
                retired_at: Some(Utc::now()),
                state: ChannelState::Archived,
                ..k
            })),
            main,
            Row::Start,
            "a retired thread",
        ),
        (None, main, Row::Start, "no helper"),
        (
            Some(child_of(&open, |k| Child { helper: false, ..k })),
            main,
            Row::Main,
            "a channel no sweep retired",
        ),
        (
            Some(child_of(&open, |k| Child {
                helper: false,
                item: None,
                ..k
            })),
            main,
            Row::Main,
            "a thread no sweep retired",
        ),
        (Some(open), Uuid::new_v4(), Row::Main, "another main's"),
    ];
    for (there, of, row, what) in table {
        assert_eq!(row_of(there.as_ref(), of), row, "{what}");
    }
}

/// Why a turn failed, longer than main is shown of it.
const FAILURE: &str = "the model provider refused the request: the account this agent runs on \
     has no credit left for it, and every other account that could have served it is resting \
     after refusals of its own, so nothing could answer; it is tried again once one of them is \
     back";

/// A main conversation, its DM kept, beside nothing yet.
struct Family {
    bosses: Bosses,
    sessions: InMemorySessionStore,
    main: Conversation,
}

async fn family() -> Family {
    let bosses = Bosses::local(Arc::new(MemoryBossStore::default()));
    let sessions = InMemorySessionStore::new();
    let dm = sessions.get_or_create(DESK_CHANNEL, "ann", "desk").unwrap();
    let main = bosses
        .store
        .ensure(dm.id.parse().unwrap(), &BossKey::main("desk", "ann"))
        .await
        .unwrap();
    Family {
        bosses,
        sessions,
        main,
    }
}

impl Family {
    /// The thread on the row `parent` of main's DM.
    fn thread(&self, parent: &str) -> Uuid {
        self.sessions
            .get_or_create(
                &dm_thread_channel(parent),
                &self.main.key.person,
                &self.main.key.agent,
            )
            .unwrap()
            .id
            .parse()
            .unwrap()
    }

    /// The person's words `text`, their message `id` in the thread on the
    /// row `parent`.
    fn heard(&self, parent: &str, id: &str, text: &str) -> NewNotice {
        NewNotice {
            conversation: self.thread(parent),
            kind: NoticeKind::Person,
            source: "desk".into(),
            about: None,
            dedupe: format!("thread:{parent}:{id}"),
            text: text.into(),
            at: Utc::now(),
            digest: None,
        }
    }

    /// Who hears the person's message `id`, `text`, in the thread on the
    /// row `parent`.
    async fn reply(&self, parent: &str, id: &str, text: &str) -> Option<Conversation> {
        self.given(parent, id, text).await.map(|(c, _)| c)
    }

    /// [`on_row`] of the person's message `id`, `text`, in the thread on
    /// the row `parent`.
    async fn given(&self, parent: &str, id: &str, text: &str) -> Option<(Conversation, bool)> {
        let heard = self.heard(parent, id, text);
        let shown = SessionMessage::user(text, Some(id), None, None);
        let at = (self.thread(parent), parent);
        on_row(
            &self.bosses,
            &self.sessions,
            &self.main,
            at,
            (&heard, &shown),
            chrono_tz::UTC,
        )
        .await
        .unwrap()
    }

    /// The keys of the person's words main is told of once `helper`'s
    /// `turn-1` was lost and it failed.
    async fn wrote_once_failed(&self, helper: &Conversation) -> Vec<String> {
        let store = self.bosses.store.as_ref();
        store.release(helper.id, Some("turn-1")).await.unwrap();
        failed(&self.bosses, helper, "its model failed")
            .await
            .unwrap();
        let now = store.conversation(helper.id).await.unwrap().unwrap();
        assert!(is_ended(&now));
        let told = store.pending(self.main.id, 50).await.unwrap();
        told.into_iter()
            .map(|n| n.notice.dedupe)
            .filter(|d| channels::event_of(d) == Some(Event::Wrote))
            .collect()
    }

    /// The helper main started itself on the person's words `text`, their
    /// message `id` in the DM, which main heard in a turn of its own, at
    /// work on its brief in `turn-1`.
    async fn started_by_main(&self, id: &str, text: &str) -> (Conversation, WorkItem) {
        let store = self.bosses.store.as_ref();
        let words = NewNotice {
            conversation: self.main.id,
            dedupe: format!("dm:{id}"),
            ..self.heard("row-1", id, text)
        };
        store.record(&words).await.unwrap().unwrap();
        self.gives_all(&self.main, "main-1").await;
        store.settle(self.main.id, "main-1").await.unwrap();
        let ask = store
            .item(asks::ask_id(self.main.id, &words.dedupe))
            .await
            .unwrap()
            .unwrap();
        let (helper, briefed) = start(
            &self.bosses,
            &self.sessions,
            &self.main,
            &ask,
            "Look it up.",
            None,
            chrono_tz::UTC,
        )
        .await
        .unwrap();
        assert!(briefed);
        assert_eq!(self.gives_all(&helper, "turn-1").await, 1, "its brief");
        let ask = store.item(ask.id).await.unwrap().unwrap();
        assert_eq!(ask.held_by, Some(helper.id));
        (helper, ask)
    }

    /// Gives `turn` of `c` all that waits for it, the person's words among
    /// it on the work list: how many.
    async fn gives_all(&self, c: &Conversation, turn: &str) -> usize {
        let store = self.bosses.store.as_ref();
        let given = store.pending(c.id, 10).await.unwrap();
        let seqs: Vec<i64> = given.iter().map(|n| n.seq).collect();
        let given_now = store.give(c.id, &seqs, turn).await.unwrap();
        asks::track(store, c, &given).await.unwrap();
        given_now.len()
    }

    /// `helper` tells the person it is on `ask`, then marks it `state`,
    /// shown by `shown`.
    async fn on_it_then(
        &self,
        helper: &Conversation,
        ask: Uuid,
        state: ItemState,
        shown: Option<&str>,
    ) {
        let store = self.bosses.store.as_ref();
        let theirs = store.item(ask).await.unwrap().unwrap();
        answered(&self.bosses, helper, &[theirs], &[], false, "On it.")
            .await
            .unwrap();
        let open = store.item(ask).await.unwrap().unwrap();
        assert!(open.state.is_open() && open.replied_at.is_some());
        store
            .save_item(&WorkItem {
                state,
                evidence: shown.map(str::to_string),
                done_at: (state == ItemState::Done).then(Utc::now),
                ..open
            })
            .await
            .unwrap()
            .unwrap();
    }

    /// What main is told of its children, in order, once `turn` of
    /// `helper`'s was lost and it failed.
    async fn told_once_failed(&self, helper: &Conversation, turn: &str) -> Vec<(Event, String)> {
        self.told_once(helper, turn, FAILURE).await
    }

    /// [`Self::told_once_failed`], `helper` failing with `error`.
    async fn told_once(
        &self,
        helper: &Conversation,
        turn: &str,
        error: &str,
    ) -> Vec<(Event, String)> {
        let store = self.bosses.store.as_ref();
        store.release(helper.id, Some(turn)).await.unwrap();
        failed(&self.bosses, helper, error).await.unwrap();
        let now = store.conversation(helper.id).await.unwrap().unwrap();
        assert!(is_ended(&now));
        let told = store.pending(self.main.id, 50).await.unwrap();
        told.into_iter()
            .filter_map(|n| Some((channels::event_of(&n.notice.dedupe)?, n.notice.text)))
            .collect()
    }

    /// Main's helpers, archived or not.
    async fn helpers(&self) -> Vec<Conversation> {
        self.bosses
            .store
            .children(self.main.id, true)
            .await
            .unwrap()
            .into_iter()
            .filter(is_helper)
            .collect()
    }

    /// The ask a reply of the person's, their message `id` in the thread on
    /// the row `parent`, is.
    fn ask_of(&self, parent: &str, id: &str) -> Uuid {
        asks::ask_id(self.thread(parent), &format!("thread:{parent}:{id}"))
    }
}

#[tokio::test]
async fn a_first_reply_starts_the_helper_on_its_thread_given_their_words_and_a_later_one_tells_it()
{
    let f = family().await;
    let store = f.bosses.store.as_ref();
    let (helper, given) = f
        .given("row-1", "m1", "Why is the export slow?")
        .await
        .unwrap();
    assert_eq!(helper.id, f.thread("row-1"), "the thread is the helper");
    assert!(given, "given their words as it started");
    let ask = f.ask_of("row-1", "m1");
    let kept = store.item(ask).await.unwrap().unwrap();
    assert_eq!(
        (kept.title.as_str(), kept.held_by),
        ("Why is the export slow?", Some(helper.id))
    );
    assert_eq!(helper.child.as_ref().and_then(|k| k.helps()), Some(ask));
    assert!(store
        .noticed(helper.id, "thread:row-1:m1")
        .await
        .unwrap()
        .is_some_and(|n| n.notice.kind == NoticeKind::Person));

    let again = f
        .given("row-1", "m1", "Why is the export slow?")
        .await
        .unwrap();
    assert_eq!(
        (again.0.id, again.1),
        (helper.id, false),
        "sent again, it is told again"
    );
    let later = f.given("row-1", "m2", "And the import?").await.unwrap();
    assert_eq!(
        (later.0.id, later.1),
        (helper.id, false),
        "at work, it hears the next one"
    );
    assert_eq!(
        store.item(f.ask_of("row-1", "m2")).await.unwrap(),
        None,
        "its own turn makes the ask of words it hears"
    );
    let helpers = f.helpers().await;
    assert_eq!(helpers.len(), 1, "{helpers:?}");
    assert_eq!(helpers[0].child.as_ref().map(|k| k.starts), Some(1));
}

#[tokio::test]
async fn a_reply_to_an_ended_helper_starts_it_again_on_the_same_thread() {
    let f = family().await;
    let helper = f
        .reply("row-1", "m1", "Why is the export slow?")
        .await
        .unwrap();
    assert!(ended(&f.bosses, &helper).await.unwrap());
    let ended_now = f
        .bosses
        .store
        .conversation(helper.id)
        .await
        .unwrap()
        .unwrap();
    assert!(is_ended(&ended_now));

    let again = f.reply("row-1", "m2", "And the import?").await.unwrap();
    assert_eq!(again.id, helper.id);
    let k = again.child.unwrap();
    assert_eq!((k.state, k.starts), (ChannelState::Open, 2));
    assert!(f
        .bosses
        .store
        .noticed(helper.id, "thread:row-1:m2")
        .await
        .unwrap()
        .is_some());
    assert_eq!(f.helpers().await.len(), 1);
}

/// A helper told the person one of their messages was done, and then its
/// turn failed: main is told the words it still owes, and never those it
/// answered, which main would answer again.
#[tokio::test]
async fn words_a_helper_answered_before_its_turn_failed_are_not_told_main() {
    let f = family().await;
    let store = f.bosses.store.as_ref();
    let helper = f
        .reply("row-1", "m1", "Why is the export slow?")
        .await
        .unwrap();
    let next = f.heard("row-1", "m2", "And the import?");
    store.record(&next).await.unwrap().unwrap();
    let given = store.pending(helper.id, 10).await.unwrap();
    let seqs: Vec<i64> = given.iter().map(|n| n.seq).collect();
    assert_eq!(
        store.give(helper.id, &seqs, "turn-1").await.unwrap().len(),
        seqs.len()
    );
    asks::track(store, &helper, &given).await.unwrap();
    let theirs = store.item(f.ask_of("row-1", "m2")).await.unwrap().unwrap();
    let closed = answered(&f.bosses, &helper, &[theirs], &[], true, "It is fine.").await;
    assert_eq!(closed.unwrap().len(), 1);

    let wrote = f.wrote_once_failed(&helper).await;
    assert_eq!(wrote.len(), 1, "{wrote:?}");
    assert!(
        wrote[0].ends_with("thread:row-1:m1"),
        "only what is still owed: {wrote:?}"
    );
}

/// A helper said it was on it, marked the ask done with `crew.work`, and
/// its turn failed before it told the person the answer: they still wait on
/// it, so main is told their words, and their ask is open, unreplied.
#[tokio::test]
async fn words_a_helper_marked_done_and_never_answered_are_main_s_to_answer() {
    let f = family().await;
    let store = f.bosses.store.as_ref();
    let helper = f
        .reply("row-1", "m1", "Is PR 12 merged yet?")
        .await
        .unwrap();
    let given = store.pending(helper.id, 10).await.unwrap();
    let seqs: Vec<i64> = given.iter().map(|n| n.seq).collect();
    store.give(helper.id, &seqs, "turn-1").await.unwrap();
    asks::track(store, &helper, &given).await.unwrap();
    let ask = f.ask_of("row-1", "m1");
    let theirs = store.item(ask).await.unwrap().unwrap();
    answered(&f.bosses, &helper, &[theirs], &[], false, "On it.")
        .await
        .unwrap();
    let open = store.item(ask).await.unwrap().unwrap();
    assert!(open.state.is_open() && open.replied_at.is_some());
    store
        .save_item(&WorkItem {
            state: ItemState::Done,
            evidence: Some("PR 12 merged".into()),
            done_at: Some(Utc::now()),
            ..open
        })
        .await
        .unwrap()
        .unwrap();

    let wrote = f.wrote_once_failed(&helper).await;
    assert_eq!(wrote.len(), 1, "{wrote:?}");
    assert!(wrote[0].ends_with("thread:row-1:m1"), "{wrote:?}");
    let owed = store.item(ask).await.unwrap().unwrap();
    assert!(asks::unreplied(&owed), "{owed:?}");
    assert_eq!(owed.held_by, None, "main's");
}

/// The request a helper was started on is said to main one way as it fails:
/// done when it answered it, and as the person's words, main's alone to
/// answer, when it marked it done and never did.
#[tokio::test]
async fn main_hears_a_failed_helper_s_own_request_is_done_or_owed_never_both() {
    for (shown, hears) in [
        (asks::HELPER_ANSWERED, vec![Event::Answered.as_str()]),
        (
            "PR 12 merged",
            vec![Event::Wrote.as_str(), Event::Failing.as_str()],
        ),
    ] {
        let f = family().await;
        let store = f.bosses.store.as_ref();
        let helper = f
            .reply("row-1", "m1", "Is PR 12 merged yet?")
            .await
            .unwrap();
        let own = ask_of(store, &helper).await.unwrap().unwrap();
        assert_eq!(own.id, f.ask_of("row-1", "m1"), "started on it");
        store.replied(&[own.id], Utc::now()).await.unwrap();
        store
            .save_item(&WorkItem {
                state: ItemState::Done,
                evidence: Some(shown.into()),
                done_at: Some(Utc::now()),
                ..own
            })
            .await
            .unwrap()
            .unwrap();

        failed(&f.bosses, &helper, "its model failed")
            .await
            .unwrap();

        let told = store.pending(f.main.id, 50).await.unwrap();
        let events: Vec<&str> = told
            .iter()
            .filter_map(|n| channels::event_of(&n.notice.dedupe))
            .map(|event| event.as_str())
            .collect();
        assert_eq!(events, hears, "said once: {shown}");
        let mains = told
            .iter()
            .any(|n| n.notice.text.contains("Only main answers ask "));
        assert_eq!(mains, shown != asks::HELPER_ANSWERED, "{shown}: {told:?}");
    }
}

/// A helper failed before it was done with the words it was started on: they
/// are main's to answer, and only main's, so its family is told so first,
/// then of another it marked done unanswered, and of why it failed.
#[tokio::test]
async fn a_request_whose_words_a_failed_helper_left_main_is_main_s_alone_to_answer() {
    for another in [false, true] {
        let f = family().await;
        let store = f.bosses.store.as_ref();
        let helper = f
            .reply("row-1", "m1", "Is PR 12 merged yet?")
            .await
            .unwrap();
        f.gives_all(&helper, "turn-1").await;
        let own = f.ask_of("row-1", "m1");
        let other = store
            .add_item(&ask(f.main.id, "dm:m2", "And is it deployed?", ""))
            .await
            .unwrap()
            .id;
        if another {
            assert!(store.hand(other, helper.id).await.unwrap());
            f.on_it_then(&helper, other, ItemState::Done, Some("deployed"))
                .await;
        }

        // Short, so nothing said is cut off.
        let told = f.told_once(&helper, "turn-1", "its model failed").await;

        let [(Event::Wrote, wrote), (Event::Failing, said)] = told.as_slice() else {
            panic!("told their words once, and once that it failed: {told:?}");
        };
        assert!(wrote.contains(&work::handle(own)), "{wrote}");
        let mains = format!("Only main answers ask {}.", work::handle(own));
        assert!(said.contains(&mains), "{said}");
        assert!(!said.contains("Its request is yours again"), "{said}");
        assert!(said.contains("its model failed"), "{said}");
        assert_eq!(said.contains(&work::handle(other)), another, "{said}");
        let owed = store.item(own).await.unwrap().unwrap();
        assert!(asks::unreplied(&owed), "{owed:?}");
        assert_eq!(owed.held_by, None, "main's");
    }
}

/// The person's reply under an older request started a helper on it, which
/// failed before it was done with the reply: main has the reply to answer,
/// so main alone answers the request too, which comes back to it later. One
/// left waiting comes back by nothing, so the helper's family is told of it.
#[tokio::test]
async fn an_older_request_is_main_s_alone_while_it_has_a_reply_on_it_to_answer() {
    for state in [ItemState::Open, ItemState::Done, ItemState::Waiting] {
        let f = family().await;
        let store = f.bosses.store.as_ref();
        let parent = person::row_id(f.main.id, "m1");
        let own = store
            .add_item(&ask(f.main.id, "dm:m1", "Why is the export slow?", ""))
            .await
            .unwrap()
            .id;
        let helper = f.reply(&parent, "m2", "Any luck?").await.unwrap();
        assert_eq!(helper.child.as_ref().and_then(|k| k.helps()), Some(own));
        f.gives_all(&helper, "turn-1").await;
        match state {
            ItemState::Done => {
                f.on_it_then(&helper, own, state, Some("its index is missing"))
                    .await
            }
            ItemState::Waiting => {
                let held = store.item(own).await.unwrap().unwrap();
                let waiting = WorkItem {
                    state,
                    waits_on: Some("its own work".into()),
                    ..held
                };
                store.save_item(&waiting).await.unwrap().unwrap();
            }
            _ => {}
        }

        // Short, so nothing said is cut off.
        let told = f.told_once(&helper, "turn-1", "its model failed").await;

        let [(Event::Wrote, wrote), (Event::Failing, said)] = told.as_slice() else {
            panic!("{state:?}: told the reply once, and once that it failed: {told:?}");
        };
        let reply = work::handle(f.ask_of(&parent, "m2"));
        assert!(wrote.contains(&reply), "{state:?}: {wrote}");
        let own_said = work::handle(own);
        let mains = said.contains(&format!("Only main answers ask {own_said}."));
        let again = said.contains(&format!("Its request is yours again (ask {own_said})"));
        let waits = state == ItemState::Waiting;
        assert_eq!((mains, again), (!waits, waits), "{state:?}: {said}");
        assert!(!said.contains("Answer each"), "{state:?}: {said}");
        asks::after_turn(store, &f.main).await.unwrap();
        let back = store.item(own).await.unwrap().unwrap();
        assert!(back.state.is_open() && back.held_by.is_none(), "{back:?}");
        assert_eq!(back.carry_at.is_some(), !waits, "back to main: {back:?}");
    }
}

/// What a failed helper's family is told names its request, and what to do
/// of it, whatever the length of the error it failed with.
#[tokio::test]
async fn a_failed_helper_s_request_is_named_before_why_it_failed() {
    let f = family().await;
    let (helper, ask) = f.started_by_main("m1", "Is PR 12 merged yet?").await;

    let told = f.told_once_failed(&helper, "turn-1").await;

    let [(Event::Failing, said)] = told.as_slice() else {
        panic!("{told:?}");
    };
    let named = format!(
        "Its request is yours again (ask {}): tell the person",
        work::handle(ask.id)
    );
    assert!(said.contains(&named), "{said}");
}

/// Main heard the person's words itself and started a helper on them, so
/// the helper has none of them to leave main. It said it was on it, marked
/// their ask done and failed before it told them the answer: main is woken,
/// never told it is done, and the ask is main's, open and unreplied.
#[tokio::test]
async fn a_request_main_gave_a_helper_that_marked_it_done_unanswered_is_main_s_again() {
    let f = family().await;
    let store = f.bosses.store.as_ref();
    let (helper, ask) = f.started_by_main("m1", "Is PR 12 merged yet?").await;
    f.on_it_then(&helper, ask.id, ItemState::Done, Some("PR 12 merged"))
        .await;

    let told = f.told_once_failed(&helper, "turn-1").await;

    let [(Event::Failing, said)] = told.as_slice() else {
        panic!("woken once, and told nothing else: {told:?}");
    };
    assert!(
        said.contains(&format!(
            "ask {}. Answer each, or drop it",
            work::handle(ask.id)
        )) && said.contains("has its answer."),
        "what to do of it isn't cut off: {said}"
    );
    let owed = store.item(ask.id).await.unwrap().unwrap();
    assert!(asks::unreplied(&owed), "{owed:?}");
    assert_eq!((owed.evidence, owed.done_at), (None, None));
    assert_eq!(owed.held_by, None, "main's");
}

/// The same of one that was left waiting before its helper marked it done:
/// opened again, it waits on nothing, so it comes back to main.
#[tokio::test]
async fn a_request_that_waited_before_it_was_marked_done_unanswered_comes_back_to_main() {
    for wait in ["waits_on", "watch", "due_at", "person"] {
        let f = family().await;
        let store = f.bosses.store.as_ref();
        let (helper, ask) = f.started_by_main("m1", "Is PR 12 merged yet?").await;
        let waiting = WorkItem {
            state: ItemState::Waiting,
            waits_on: (wait == "waits_on").then(|| "its own work".into()),
            watch: (wait == "watch").then(Uuid::new_v4),
            due_at: (wait == "due_at").then(|| Utc::now() + chrono::Duration::days(1)),
            holder: match wait {
                "person" => Holder::Person,
                _ => Holder::Boss,
            },
            ..ask.clone()
        };
        store.save_item(&waiting).await.unwrap().unwrap();
        f.on_it_then(&helper, ask.id, ItemState::Done, Some("PR 12 merged"))
            .await;

        f.told_once_failed(&helper, "turn-1").await;

        asks::after_turn(store, &f.main).await.unwrap();
        let back = store.item(ask.id).await.unwrap().unwrap();
        assert!(asks::unreplied(&back), "{wait}: {back:?}");
        assert_eq!(back.held_by, None, "{wait}: main's");
        assert!(back.carry_at.is_some(), "{wait}: comes back: {back:?}");
    }
}

/// A request marked done unanswered whose words were marked left stays closed
/// as its helper fails, whether or not their person was told of them or sent
/// them again yet: they aren't answered twice.
#[tokio::test]
async fn a_request_whose_words_were_left_stays_closed_as_its_helper_fails() {
    use crate::boss::resent::{RESENT, TOLD};
    for over in [None, Some(TOLD), Some(RESENT)] {
        let f = family().await;
        let store = f.bosses.store.as_ref();
        let helper = f
            .reply("row-1", "m1", "Is PR 12 merged yet?")
            .await
            .unwrap();
        f.gives_all(&helper, "turn-1").await;
        let ask = f.ask_of("row-1", "m1");
        f.on_it_then(&helper, ask, ItemState::Done, Some("PR 12 merged"))
            .await;
        store.leave(helper.id, "switched over").await.unwrap();
        let left = store.words_left(f.main.id).await.unwrap();
        assert_eq!(left.len(), 1, "{left:?}");
        if let Some(note) = over {
            assert!(store.close_words(left[0].seq, note).await.unwrap());
        }

        let told = f.told_once_failed(&helper, "turn-1").await;

        assert!(
            matches!(told.as_slice(), [(Event::Answered, _)]),
            "{over:?}: {told:?}"
        );
        let closed = store.item(ask).await.unwrap().unwrap();
        assert_eq!(closed.state, ItemState::Done, "{over:?}: {closed:?}");
    }
}

/// A request marked done unanswered whose work still goes on waits on that
/// work as before once opened again, and what read it before it closed closes nothing.
#[tokio::test]
async fn a_request_whose_work_goes_on_waits_on_it_still_once_opened_again() {
    let f = family().await;
    let store = f.bosses.store.as_ref();
    let (helper, ask) = f.started_by_main("m1", "Is PR 12 merged yet?").await;
    let (now, session) = (Utc::now(), Uuid::new_v4().to_string());
    let on_it = work::waits::waiting_on(&session, now, now + chrono::Duration::hours(1));
    assert!(store.rewait(&ask, &on_it).await.unwrap());
    let before = store.item(ask.id).await.unwrap().unwrap();
    f.on_it_then(&helper, ask.id, ItemState::Done, Some("PR 12 merged"))
        .await;

    f.told_once_failed(&helper, "turn-1").await;

    let back = store.item(ask.id).await.unwrap().unwrap();
    assert!(asks::unreplied(&back), "{back:?}");
    assert_eq!(back.held_by, None, "main's");
    assert_eq!(back.work_wait(), before.work_wait());
    assert_eq!(back.work_rev, before.work_rev + 1);
    let stale = WorkItem {
        held_by: None,
        ..before
    };
    let closed = store.close_item(&stale, "answered", Utc::now()).await;
    assert!(!closed.unwrap(), "read before it was opened again");
}

/// The same of words a helper heard itself in a turn it finished: marked
/// done in a later one that failed, they are no longer its to leave main.
#[tokio::test]
async fn a_request_marked_done_unanswered_in_a_helper_s_later_turn_is_main_s_again() {
    let f = family().await;
    let store = f.bosses.store.as_ref();
    let helper = f
        .reply("row-1", "m1", "Is PR 12 merged yet?")
        .await
        .unwrap();
    f.gives_all(&helper, "turn-1").await;
    store.settle(helper.id, "turn-1").await.unwrap();
    let ask = f.ask_of("row-1", "m1");
    f.on_it_then(&helper, ask, ItemState::Done, Some("PR 12 merged"))
        .await;

    let told = f.told_once_failed(&helper, "turn-2").await;

    assert!(matches!(told.as_slice(), [(Event::Failing, _)]), "{told:?}");
    let owed = store.item(ask).await.unwrap().unwrap();
    assert!(asks::unreplied(&owed), "{owed:?}");
    assert_eq!(owed.held_by, None, "main's");
}

/// A helper holds two of the person's requests, its own `m1` and `m2`, heard
/// in a turn it finished.
async fn with_two(f: &Family) -> (Conversation, Uuid, Uuid) {
    let store = f.bosses.store.as_ref();
    let helper = f
        .reply("row-1", "m1", "Is PR 12 merged yet?")
        .await
        .unwrap();
    let next = f.heard("row-1", "m2", "And is it deployed?");
    store.record(&next).await.unwrap().unwrap();
    f.gives_all(&helper, "turn-1").await;
    store.settle(helper.id, "turn-1").await.unwrap();
    let (own, other) = (f.ask_of("row-1", "m1"), f.ask_of("row-1", "m2"));
    for ask in [own, other] {
        let held = store.item(ask).await.unwrap().unwrap().held_by;
        assert_eq!(held, Some(helper.id));
    }
    (helper, own, other)
}

/// Every request a helper marked done unanswered in the turn that failed is
/// main's again, not only the one it was started on, whether that one is
/// open still or answered.
#[tokio::test]
async fn every_request_a_failed_helper_marked_done_unanswered_is_main_s_again() {
    for own_answered in [false, true] {
        let f = family().await;
        let store = f.bosses.store.as_ref();
        let (helper, own, other) = with_two(&f).await;
        if own_answered {
            f.on_it_then(&helper, own, ItemState::Done, Some(asks::HELPER_ANSWERED))
                .await;
        }
        f.on_it_then(&helper, other, ItemState::Done, Some("deployed"))
            .await;

        let told = f.told_once_failed(&helper, "turn-2").await;

        let events: Vec<&str> = told.iter().map(|(e, _)| e.as_str()).collect();
        let hears = match own_answered {
            true => vec![Event::Answered.as_str(), Event::Failing.as_str()],
            false => vec![Event::Failing.as_str()],
        };
        assert_eq!(events, hears, "{told:?}");
        let said = &told.last().unwrap().1;
        assert!(
            said.contains(&format!("ask {}.", work::handle(other))),
            "{said}"
        );
        let owed = store.item(other).await.unwrap().unwrap();
        assert!(asks::unreplied(&owed), "{owed:?}");
        assert_eq!(owed.held_by, None, "main's");
        let own = store.item(own).await.unwrap().unwrap();
        assert_eq!(own.state.is_open(), !own_answered, "{own:?}");
    }
}

/// Every request a helper closed in a turn that was kept is main's, so a
/// later turn that fails opens none of them again.
#[tokio::test]
async fn a_request_a_helper_closed_in_a_turn_it_finished_stays_closed_as_it_fails() {
    let f = family().await;
    let store = f.bosses.store.as_ref();
    let (helper, own, other) = with_two(&f).await;
    f.on_it_then(&helper, other, ItemState::Done, Some("deployed"))
        .await;

    channels::settle(&f.bosses, &helper).await.unwrap();

    let held = async |ask| store.item(ask).await.unwrap().unwrap().held_by;
    assert_eq!(held(other).await, None, "main's");
    assert_eq!(held(own).await, Some(helper.id), "open, its own still");
    let told = f.told_once_failed(&helper, "turn-2").await;
    let [(Event::Failing, said)] = told.as_slice() else {
        panic!("{told:?}");
    };
    assert!(!said.contains(&work::handle(other)), "{said}");
    let closed = store.item(other).await.unwrap().unwrap();
    assert_eq!(closed.state, ItemState::Done);
    assert_eq!(closed.evidence.as_deref(), Some("deployed"));
}

/// A helper marked its request done and then told the person the answer,
/// done: it is answered, and stays closed as the helper fails.
#[tokio::test]
async fn a_request_answered_after_it_was_marked_done_stays_closed_as_its_helper_fails() {
    let f = family().await;
    let store = f.bosses.store.as_ref();
    let (helper, ask) = f.started_by_main("m1", "Is PR 12 merged yet?").await;
    f.on_it_then(&helper, ask.id, ItemState::Done, Some("PR 12 merged"))
        .await;
    let answers = answering(store, &helper, &[], true).await.unwrap();
    let closed = answered(
        &f.bosses,
        &helper,
        &answers,
        &[],
        true,
        "Yes, it is merged.",
    )
    .await
    .unwrap();
    assert_eq!(closed, [work::handle(ask.id)]);

    let told = f.told_once_failed(&helper, "turn-1").await;

    assert!(
        matches!(told.as_slice(), [(Event::Answered, _)]),
        "{told:?}"
    );
    let kept = store.item(ask.id).await.unwrap().unwrap();
    assert!(asks::answered_whole(&kept), "{kept:?}");
}

/// An answer that names no request may be to another the helper has, which
/// it marked done too or a session holds: its own, marked done, isn't kept
/// as answered, and is main's again as the helper fails.
#[tokio::test]
async fn an_unnamed_answer_is_none_to_a_request_marked_done_while_another_is_owed() {
    for with_a_session in [false, true] {
        let f = family().await;
        let store = f.bosses.store.as_ref();
        let (helper, own, other) = with_two(&f).await;
        f.on_it_then(&helper, own, ItemState::Done, Some("PR 12 merged"))
            .await;
        if with_a_session {
            let open = store.item(other).await.unwrap().unwrap();
            let held = WorkItem {
                holder: Holder::Session(Uuid::new_v4()),
                ..open
            };
            store.save_item(&held).await.unwrap().unwrap();
        } else {
            f.on_it_then(&helper, other, ItemState::Done, Some("deployed"))
                .await;
        }
        let answers = answering(store, &helper, &[], true).await.unwrap();

        let closed = answered(&f.bosses, &helper, &answers, &[], true, "It is.")
            .await
            .unwrap();

        assert_eq!(closed, Vec::<String>::new(), "session: {with_a_session}");
        f.told_once_failed(&helper, "turn-2").await;
        let owed = store.item(own).await.unwrap().unwrap();
        assert!(
            asks::unreplied(&owed),
            "session: {with_a_session}: {owed:?}"
        );
    }
}

/// An answer that names no request and closes an open one says nothing of
/// another marked done before it; named, each it names is answered.
#[tokio::test]
async fn an_answer_to_one_request_is_none_to_another_marked_done_unless_it_names_it() {
    for names_both in [false, true] {
        let f = family().await;
        let store = f.bosses.store.as_ref();
        let (helper, own, other) = with_two(&f).await;
        f.on_it_then(&helper, own, ItemState::Done, Some("PR 12 merged"))
            .await;
        let named = match names_both {
            true => vec![own, other],
            false => Vec::new(),
        };
        let answers = answering(store, &helper, &named, true).await.unwrap();
        assert_eq!(answers.len(), 2);

        answered(&f.bosses, &helper, &answers, &named, true, "It is.")
            .await
            .unwrap();

        let whole = async |ask| asks::answered_whole(&store.item(ask).await.unwrap().unwrap());
        assert!(whole(other).await, "named: {names_both}");
        assert_eq!(whole(own).await, names_both);
    }
}

/// A request main gave a helper stays closed as the helper fails when it
/// answered it, dropped it, or main took it back once closed.
#[tokio::test]
async fn a_request_main_gave_a_helper_that_is_dealt_with_stays_closed_as_it_fails() {
    let shown = "PR 12 merged";
    for (state, evidence, taken_back, hears) in [
        (ItemState::Done, asks::HELPER_ANSWERED, false, 1),
        (ItemState::Done, shown, true, 1),
        (ItemState::Dropped, shown, false, 0),
    ] {
        let f = family().await;
        let store = f.bosses.store.as_ref();
        let (helper, ask) = f.started_by_main("m1", "Is PR 12 merged yet?").await;
        f.on_it_then(&helper, ask.id, state, Some(evidence)).await;
        if taken_back {
            assert!(store.hand(ask.id, f.main.id).await.unwrap());
        }

        let told = f.told_once_failed(&helper, "turn-1").await;

        let what = format!("{state:?}, {evidence}, taken back: {taken_back}: {told:?}");
        assert_eq!(told.len(), hears, "{what}");
        assert!(told.iter().all(|(e, _)| *e == Event::Answered), "{what}");
        let closed = store.item(ask.id).await.unwrap().unwrap();
        assert_eq!(closed.state, state, "{what}");
        assert_eq!(closed.evidence.as_deref(), Some(evidence), "{what}");
    }
}

#[tokio::test]
async fn a_thread_reply_s_ask_is_kept_as_main_keeps_the_person_s_words() {
    let f = family().await;
    let store = f.bosses.store.as_ref();
    let words = "Pay GB82WEST12345698765432 today.\nUse the usual reference.";
    let helper = f.reply("row-1", "m1", words).await.unwrap();
    let kept = store.item(f.ask_of("row-1", "m1")).await.unwrap().unwrap();
    let masked = workforce_common::financial::masked_text(words);
    assert_ne!(masked, words);
    assert_eq!(kept.held_by, Some(helper.id));
    assert_eq!(
        (kept.title.as_str(), kept.detail.as_str()),
        (masked.lines().next().unwrap(), masked.as_str()),
        "as the inbox keeps their words"
    );
}

#[tokio::test]
async fn a_reply_after_its_helper_answered_starts_it_again_on_the_reply_s_own_ask() {
    let f = family().await;
    let store = f.bosses.store.as_ref();
    let helper = f
        .reply("row-1", "m1", "Why is the export slow?")
        .await
        .unwrap();
    let first = store.item(f.ask_of("row-1", "m1")).await.unwrap().unwrap();
    store
        .save_item(&WorkItem {
            state: ItemState::Done,
            evidence: Some(asks::HELPER_ANSWERED.into()),
            ..first
        })
        .await
        .unwrap()
        .unwrap();
    assert!(ended(&f.bosses, &helper).await.unwrap());

    let again = f.reply("row-1", "m2", "And the import?").await.unwrap();
    let next = f.ask_of("row-1", "m2");
    assert_eq!(again.id, helper.id, "the same thread");
    assert_eq!(again.child.as_ref().and_then(|k| k.helps()), Some(next));
    assert_eq!(again.key, f.main.key.helper(next));
    assert_eq!(
        store.conversation(helper.id).await.unwrap().unwrap(),
        again,
        "kept so"
    );
    assert_eq!(
        asks::named_for_start(store, &again, None).await,
        Err(asks::UNNAMED.to_string()),
        "the reply's request is unnamed"
    );
}

#[tokio::test]
async fn a_reply_on_the_row_of_an_open_ask_starts_the_helper_for_that_ask() {
    let f = family().await;
    let store = f.bosses.store.as_ref();
    let parent = person::row_id(f.main.id, "m1");
    let theirs = store
        .add_item(&ask(f.main.id, "dm:m1", "Why is the export slow?", ""))
        .await
        .unwrap();
    let helper = f.reply(&parent, "m2", "It took an hour.").await.unwrap();
    assert_eq!(
        helper.child.as_ref().and_then(|k| k.helps()),
        Some(theirs.id)
    );
    assert_eq!(store.item(f.ask_of(&parent, "m2")).await.unwrap(), None);
}

/// What a helper is at the end of a reply main handed it the ask of.
#[derive(Debug, Clone, Copy)]
enum Then {
    /// It answered the reply and ended.
    Answered,
    /// It ended before it acted on the reply.
    Ended,
}

/// A reply under an ask main handed the helper on another thread reaches
/// that helper; sent again once that helper answered it or ended without
/// acting on it (`then`), it starts no helper of its own.
async fn a_reply_under_an_ask_main_handed_another_helper_reaches_that_helper_once(then: Then) {
    let f = family().await;
    let store = f.bosses.store.as_ref();
    let first = store
        .add_item(&ask(f.main.id, "dm:m1", "Why is the export slow?", ""))
        .await
        .unwrap();
    let second = store
        .add_item(&ask(f.main.id, "dm:m2", "And the import?", ""))
        .await
        .unwrap();
    let (helper, _) = start(
        &f.bosses,
        &f.sessions,
        &f.main,
        &first,
        "",
        None,
        chrono_tz::UTC,
    )
    .await
    .unwrap();
    assert!(
        tell(&f.bosses, &f.main, &helper, "Take this too.", Some(&second))
            .await
            .unwrap()
    );

    let parent = person::row_id(f.main.id, "m2");
    let words = "Use the staging data.";
    let (heard, given) = f.given(&parent, "m3", words).await.unwrap();
    assert_eq!(
        (heard.id, given),
        (helper.id, true),
        "the helper holding the ask under it is given it"
    );
    assert_eq!(f.helpers().await.len(), 1, "no helper is started for it");
    assert_eq!(store.item(f.ask_of(&parent, "m3")).await.unwrap(), None);
    assert_eq!(
        store.item(second.id).await.unwrap().unwrap().held_by,
        Some(helper.id)
    );

    let dedupe = f.heard(&parent, "m3", words).dedupe;
    let reply = store
        .noticed(helper.id, &dedupe)
        .await
        .unwrap()
        .unwrap()
        .seq;
    if let Then::Answered = then {
        store.give(helper.id, &[reply], "turn-1").await.unwrap();
        store.settle(helper.id, "turn-1").await.unwrap();
        for done in [&first, &second] {
            let now = store.item(done.id).await.unwrap().unwrap();
            store
                .save_item(&WorkItem {
                    state: ItemState::Done,
                    ..now
                })
                .await
                .unwrap()
                .unwrap();
        }
    }
    assert!(ended(&f.bosses, &helper).await.unwrap());

    let (again, _) = f.given(&parent, "m3", words).await.unwrap();
    assert_eq!(again.id, helper.id, "sent again, it is where it was heard");
    assert_eq!(
        f.helpers().await.len(),
        1,
        "{then:?}: no helper is started for it"
    );
    assert_eq!(store.item(f.ask_of(&parent, "m3")).await.unwrap(), None);
}

#[tokio::test]
async fn a_reply_a_helper_answered_starts_no_helper_sent_again() {
    a_reply_under_an_ask_main_handed_another_helper_reaches_that_helper_once(Then::Answered).await;
}

#[tokio::test]
async fn a_reply_a_helper_ended_on_starts_no_helper_sent_again() {
    a_reply_under_an_ask_main_handed_another_helper_reaches_that_helper_once(Then::Ended).await;
}

#[tokio::test]
async fn the_ask_a_reply_made_is_kept_only_by_its_own_thread_s_helper_at_work() {
    let f = family().await;
    let store = f.bosses.store.as_ref();
    let theirs = store
        .add_item(&ask(f.main.id, "dm:m1", "Why is the export slow?", ""))
        .await
        .unwrap();
    let (helper, _) = start(
        &f.bosses,
        &f.sessions,
        &f.main,
        &theirs,
        "",
        None,
        chrono_tz::UTC,
    )
    .await
    .unwrap();
    let made = |n: &str| {
        ask(
            f.main.id,
            &format!("thread:row-9:{n}"),
            "Use the staging data.",
            "",
        )
    };
    let elsewhere = (f.main.id, Uuid::new_v4());
    let own = (f.main.id, helper.id);

    let other = store.add_item(&made("m1")).await.unwrap();
    heard_by(store, elsewhere, Some(other.id), &helper)
        .await
        .unwrap();
    assert_eq!(
        store.item(other.id).await.unwrap(),
        None,
        "another thread's helper keeps an ask of its own of them"
    );

    let kept = store.add_item(&made("m2")).await.unwrap();
    heard_by(store, own, Some(kept.id), &helper).await.unwrap();
    assert_eq!(
        store.item(kept.id).await.unwrap().unwrap().held_by,
        Some(helper.id),
        "its own thread's helper at work takes it"
    );

    let left = store.add_item(&made("m3")).await.unwrap();
    assert!(ended(&f.bosses, &helper).await.unwrap());
    let gone = store.conversation(helper.id).await.unwrap().unwrap();
    heard_by(store, own, Some(left.id), &gone).await.unwrap();
    assert_eq!(
        store.item(left.id).await.unwrap().map(|a| a.held_by),
        Some(None),
        "an ended helper's may be main's again"
    );
}

#[tokio::test]
async fn a_reply_in_a_retired_thread_makes_it_a_helper() {
    let f = family().await;
    let retired = channels::legacy(&f.bosses, &f.sessions, &f.main, None, "row-1").await;
    channels::retire(&f.bosses, f.main.id).await.unwrap();
    let helper = f.reply("row-1", "m1", "Is the release out?").await.unwrap();
    assert_eq!(helper.id, retired.id, "adopted");
    assert_eq!(
        helper.child.as_ref().and_then(|k| k.helps()),
        Some(f.ask_of("row-1", "m1"))
    );
}

#[tokio::test]
async fn a_reply_main_hears_starts_no_helper() {
    let f = family().await;
    let store = f.bosses.store.as_ref();
    channels::legacy(&f.bosses, &f.sessions, &f.main, None, "row-1").await;
    assert_eq!(f.reply("row-1", "m1", "Is the release out?").await, None);
    assert_eq!(store.item(f.ask_of("row-1", "m1")).await.unwrap(), None);

    let mut said = f.heard("row-2", "m2", "And the docs?");
    said.conversation = f.main.id;
    store.record(&said).await.unwrap();
    assert_eq!(
        f.reply("row-2", "m2", "And the docs?").await,
        None,
        "heard by main already, it stays main's"
    );
    assert!(f.helpers().await.is_empty());
}

#[tokio::test]
async fn with_no_room_beside_main_a_reply_is_mains() {
    let f = family().await;
    let store = f.bosses.store.as_ref();
    for n in 0..channels::MAX_OPEN {
        store
            .ensure_helper(Uuid::new_v4(), &f.main, Uuid::new_v4(), &format!("row-{n}"))
            .await
            .unwrap();
    }
    assert_eq!(f.reply("row-new", "m1", "And the docs?").await, None);
    assert_eq!(store.item(f.ask_of("row-new", "m1")).await.unwrap(), None);
    assert_eq!(f.helpers().await.len(), channels::MAX_OPEN);
}

#[tokio::test]
async fn replicas_racing_first_replies_in_a_thread_make_one_helper() {
    let f = family().await;
    let (one, two) = tokio::join!(
        f.reply("row-1", "m1", "Why is the export slow?"),
        f.reply("row-1", "m1", "Why is the export slow?"),
    );
    assert_eq!(one.map(|c| c.id), Some(f.thread("row-1")));
    assert_eq!(two.map(|c| c.id), Some(f.thread("row-1")));
    assert_eq!(f.helpers().await.len(), 1, "the same reply");

    let (one, two) = tokio::join!(
        f.reply("row-2", "m2", "And the import?"),
        f.reply("row-2", "m3", "And the docs?"),
    );
    assert_eq!(one.map(|c| c.id), Some(f.thread("row-2")));
    assert_eq!(two.map(|c| c.id), Some(f.thread("row-2")));
    assert_eq!(
        f.helpers().await.len(),
        2,
        "two replies, one helper on their thread"
    );
}

/// A word of the person's that came at `at`, `state` now.
fn word(at: DateTime<Utc>, state: NoticeState) -> Notice {
    Notice {
        seq: 1,
        notice: NewNotice {
            conversation: Uuid::nil(),
            kind: NoticeKind::Person,
            source: "desk".into(),
            about: None,
            dedupe: "dm:m2".into(),
            text: "Carry on with it.".into(),
            at,
            digest: None,
        },
        recorded_at: at,
        state,
        given_turn: None,
        given_at: None,
        gives: 0,
        done_at: None,
        note: None,
        waited_at: None,
        wait_claimed_at: None,
        ended_well: None,
        phone: None,
    }
}

/// VEL-150: words of the person's put off telling them of an ask given up
/// on, but for a day at most, whether none is ever heard or more keep
/// coming.
#[test]
fn words_put_off_an_ask_given_up_on_for_a_day_at_most() {
    use NoticeState::{Done, Given, Pending};
    let now = Utc::now();
    let ago = |hours: i64| now - chrono::Duration::hours(hours);
    let waits = |words: &[Notice]| still_to_hear(words, false, ago(40), now);
    assert!(!waits(&[]), "nobody wrote");
    assert!(!waits(&[word(ago(1), Done)]), "heard");
    assert!(waits(&[word(ago(23), Pending)]), "still to be heard");
    assert!(waits(&[word(ago(1), Given)]), "being heard");
    assert!(!waits(&[word(ago(25), Pending)]), "never heard");
    assert!(!waits(&[word(ago(25), Given)]), "a turn on them never ends");
    assert!(
        waits(&[word(ago(23), Done), word(ago(0), Pending)]),
        "more came"
    );
    assert!(
        !waits(&[word(ago(25), Done), word(ago(0), Pending)]),
        "more keep coming"
    );
    assert!(still_to_hear(&[], true, ago(23), now), "a helper left some");
    assert!(
        !still_to_hear(&[], true, ago(25), now),
        "helpers keep leaving some"
    );
}
