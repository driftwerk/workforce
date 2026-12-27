use std::collections::HashSet;

use chrono::Duration;
use workforce_common::session::{InMemorySessionStore, MessageRole, SessionMessage};
use workforce_core::desk::{dm_thread_channel, DeliveryKind, DeskMark};
use workforce_desk::needs_you::{NeedsKind, NeedsState};
use workforce_desk::{Author, ThreadsCursor};

use super::*;
use crate::boss::store::{Child, ItemKind, ItemState, Pause, PauseWhy};
use crate::boss::BossKey;

const ME: &str = "identity-1";

/// A day back, to the second: every reply was said before its thread's
/// session was last kept, as it always is.
fn t0() -> DateTime<Utc> {
    static T0: std::sync::LazyLock<DateTime<Utc>> =
        std::sync::LazyLock::new(|| (Utc::now() - Duration::days(1)).trunc_subsecs(0));
    *T0
}

fn scout() -> Speaker {
    Speaker::agent("scout", "Scout")
}

/// A DM of `ME`'s with one message per name in `asks`, and the ids they
/// were kept under.
fn dm_of(store: &dyn SessionStore, asks: &[String]) -> Vec<String> {
    let mut dm = store.get_or_create(DESK_CHANNEL, ME, "scout").unwrap();
    let ids = asks
        .iter()
        .map(|ask| dm.add_user_message(ask, None))
        .collect();
    store.save(&dm).unwrap();
    ids
}

/// Keeps `messages` in the thread on `parent`, each said at its time.
fn thread_on(store: &dyn SessionStore, parent: &str, messages: Vec<SessionMessage>) -> String {
    let mut thread = store
        .get_or_create(&dm_thread_channel(parent), ME, "scout")
        .unwrap();
    thread.messages.extend(messages);
    store.save(&thread).unwrap();
    thread.id
}

fn reply(text: &str, at: DateTime<Utc>) -> SessionMessage {
    SessionMessage {
        role: MessageRole::Assistant,
        timestamp: at,
        ..SessionMessage::user(text, None, None, None)
    }
}

fn marked(text: &str, at: DateTime<Utc>, mark: DeskMark) -> SessionMessage {
    SessionMessage {
        desk: Some(mark),
        ..reply(text, at)
    }
}

fn reading<'a>(
    store: &'a dyn SessionStore,
    speaker: &'a Speaker,
    floor: Option<DateTime<Utc>>,
) -> Reading<'a> {
    Reading {
        store,
        speaker,
        owner: ME,
        floor,
        retired: HashMap::new(),
    }
}

fn listed_all(r: &Reading<'_>, page: &ThreadsPage) -> Threads {
    listed(r, page, |_| false, |_| false).unwrap()
}

/// Every thread of a DM with 600, many with their last replies at the same
/// moment, is on one page of 50, once, newest reply first.
#[test]
fn pages_of_fifty_hold_every_one_of_six_hundred_threads_once() {
    let store = InMemorySessionStore::new();
    let asks: Vec<String> = (0..600).map(|i| format!("ask {i}")).collect();
    let parents = dm_of(&store, &asks);
    for (i, parent) in parents.iter().enumerate() {
        let at = t0() + Duration::seconds((i % 40) as i64) + Duration::nanoseconds(250);
        thread_on(&store, parent, vec![reply(&format!("answer {i}"), at)]);
    }
    let speaker = scout();
    let r = reading(&store, &speaker, None);
    let mut page = ThreadsPage {
        before: None,
        limit: 50,
    };
    let mut seen = Vec::new();
    loop {
        let got = listed_all(&r, &page);
        assert!(got.threads.len() <= 50);
        seen.extend(got.threads.iter().map(|t| (t.key().0, t.parent.clone())));
        match got.next {
            Some(next) => page.before = Some(next.parse().unwrap()),
            None => break,
        }
    }
    assert_eq!(seen.len(), 600);
    assert_eq!(
        seen.iter().map(|(_, p)| p).collect::<HashSet<_>>().len(),
        600
    );
    assert!(seen.windows(2).all(|w| w[0] > w[1]), "newest first");
    let whole = listed_all(&r, &ThreadsPage::default());
    assert_eq!((whole.threads.len(), whole.more), (200, true));
}

/// A thread's replies are what was said to the person and by them: notes,
/// notices, reactions and failures neither count nor are its latest reply,
/// nor unread.
#[test]
fn a_threads_replies_snippet_and_unread_leave_its_asides_out() {
    let store = InMemorySessionStore::new();
    let parents = dm_of(&store, &["check quarry prod".to_string()]);
    let at = |s| t0() + Duration::seconds(s);
    let long = "the deploy went out cleanly and both replicas answer; ".repeat(5);
    thread_on(
        &store,
        &parents[0],
        vec![
            SessionMessage {
                timestamp: at(1),
                ..SessionMessage::user("and the logs?", None, None, None)
            },
            reply(&long, at(2)),
            marked(
                "reading the logs",
                at(3),
                DeskMark {
                    note: true,
                    ..DeskMark::default()
                },
            ),
            marked(
                "turn ended",
                at(4),
                DeskMark {
                    notice: Some("turn_end".into()),
                    ..DeskMark::default()
                },
            ),
            marked(
                "a session finished",
                at(5),
                DeskMark {
                    delivery: Some(DeliveryKind::Notice),
                    ..DeskMark::default()
                },
            ),
            marked(
                "it failed",
                at(6),
                DeskMark {
                    failed: true,
                    ..DeskMark::default()
                },
            ),
        ],
    );
    let speaker = scout();
    let got = listed_all(
        &reading(&store, &speaker, Some(at(0))),
        &ThreadsPage::default(),
    );
    let one = &got.threads[0];
    assert_eq!(one.replies, 2);
    assert_eq!(one.last_at, at(2));
    assert_eq!(one.authors, [Author::User, Author::Agent]);
    assert_eq!(one.name.as_deref(), Some("check quarry prod"));
    assert_eq!(one.origin, ThreadOrigin::Dm);
    assert_eq!(one.mark, None);
    let snippet = one.snippet.as_ref().unwrap();
    assert_eq!((snippet.who.clone(), snippet.at), (speaker.clone(), at(2)));
    assert_eq!(snippet.text.chars().count(), SNIPPET_CHARS);
    assert!(snippet.text.ends_with('…'));
    let unread = one.unread.as_ref().unwrap();
    assert_eq!(unread.for_you, 2, "the reply and the failure, never a note");
    assert!(unread.count >= unread.for_you);
    let read_through = listed_all(
        &reading(&store, &speaker, Some(at(6))),
        &ThreadsPage::default(),
    );
    assert_eq!(read_through.threads[0].unread.as_ref().unwrap().for_you, 0);
    let unkept = listed_all(&reading(&store, &speaker, None), &ThreadsPage::default());
    assert_eq!(unkept.threads[0].unread, None, "a hub that keeps no reads");
}

/// A thread rolled over into a successor is one thread, read through its
/// chain; one with nothing said yet is listed only while something stands
/// on its parent or answers in it.
#[test]
fn a_rolled_over_thread_is_listed_once_and_an_empty_one_while_kept() {
    let store = InMemorySessionStore::new();
    let parents = dm_of(&store, &["first".to_string(), "second".to_string()]);
    let first = thread_on(&store, &parents[0], vec![reply("one", t0())]);
    let mut sealed = store.get(&first).unwrap().unwrap();
    sealed.seal();
    store.save(&sealed).unwrap();
    let mut successor = store
        .get_or_create(&dm_thread_channel(&parents[0]), ME, "scout")
        .unwrap();
    assert_ne!(successor.id, first);
    successor.set_prev_session_id(&first);
    successor
        .messages
        .push(reply("two", t0() + Duration::seconds(1)));
    store.save(&successor).unwrap();
    let empty = thread_on(&store, &parents[1], Vec::new());

    let speaker = scout();
    let r = reading(&store, &speaker, None);
    let got = listed_all(&r, &ThreadsPage::default());
    assert_eq!(got.threads.len(), 1);
    assert_eq!(got.threads[0].parent, parents[0]);
    assert_eq!(got.threads[0].last_at, t0() + Duration::seconds(1));

    let kept = listed(&r, &ThreadsPage::default(), |p| p == parents[1], |_| false).unwrap();
    assert_eq!(
        kept.threads
            .iter()
            .map(|t| t.parent.as_str())
            .collect::<Vec<_>>(),
        [parents[1].as_str(), parents[0].as_str()]
    );
    assert_eq!(kept.threads[0].replies, 0);
    let answering = listed(&r, &ThreadsPage::default(), |_| false, |s| s == empty).unwrap();
    assert!(answering
        .threads
        .iter()
        .any(|t| t.parent == parents[1] && t.working));
}

/// A page from a cursor holds only what is past it, and says where the next
/// starts only while more remain.
#[test]
fn a_page_from_a_cursor_holds_only_older_threads() {
    let store = InMemorySessionStore::new();
    let asks: Vec<String> = (0..5).map(|i| format!("ask {i}")).collect();
    let parents = dm_of(&store, &asks);
    for (i, parent) in parents.iter().enumerate() {
        thread_on(
            &store,
            parent,
            vec![reply("r", t0() + Duration::seconds(i as i64))],
        );
    }
    let speaker = scout();
    let r = reading(&store, &speaker, None);
    let page = ThreadsPage {
        before: Some(ThreadsCursor {
            at: t0() + Duration::seconds(3),
            parent: None,
        }),
        limit: 2,
    };
    let got = listed_all(&r, &page);
    assert_eq!(
        got.threads
            .iter()
            .map(|t| t.parent.as_str())
            .collect::<Vec<_>>(),
        [parents[2].as_str(), parents[1].as_str()]
    );
    assert!(got.more);
    let last = listed_all(
        &r,
        &ThreadsPage {
            before: got.next.map(|n| n.parse().unwrap()),
            limit: 2,
        },
    );
    assert_eq!(
        last.threads
            .iter()
            .map(|t| t.parent.as_str())
            .collect::<Vec<_>>(),
        [parents[0].as_str()]
    );
    assert_eq!((last.more, last.next), (false, None));
}

/// Every page of the threads `r` reads, `limit` at a time from the first.
fn pages(r: &Reading<'_>, limit: usize, kept: impl Fn(&str) -> bool) -> Vec<Threads> {
    let mut pages: Vec<Threads> = Vec::new();
    loop {
        let before = match pages.last() {
            Some(last) => match &last.next {
                Some(next) => Some(next.parse().unwrap()),
                None => break,
            },
            None => None,
        };
        pages.push(listed(r, &ThreadsPage { before, limit }, &kept, |_| false).unwrap());
    }
    pages
}

/// The threads on retired rows the person hasn't written in since are on
/// no page, with every page full, and in no unread count; one with nothing
/// said in it never comes back for what stands on its row.
#[test]
fn a_thread_left_retired_is_on_no_page_and_in_no_count() {
    let store = InMemorySessionStore::new();
    let asks: Vec<String> = (0..6).map(|i| format!("ask {i}")).collect();
    let parents = dm_of(&store, &asks);
    for (i, parent) in parents[..5].iter().enumerate() {
        thread_on(
            &store,
            parent,
            vec![reply("r", t0() + Duration::seconds(i as i64))],
        );
    }
    thread_on(&store, &parents[5], Vec::new());
    let speaker = scout();
    let since = Utc::now();
    let r = Reading {
        retired: [4, 2, 5]
            .into_iter()
            .map(|i| (parents[i].clone(), since))
            .collect(),
        ..reading(&store, &speaker, Some(t0() - Duration::seconds(1)))
    };
    let unread = |pages: &[Threads]| -> i64 {
        pages
            .iter()
            .flat_map(|p| &p.threads)
            .filter_map(|t| t.unread.as_ref())
            .map(|u| u.for_you)
            .sum()
    };
    let order = |pages: &[Threads]| -> Vec<String> {
        pages
            .iter()
            .flat_map(|p| p.threads.iter().map(|t| t.parent.clone()))
            .collect()
    };

    let all = pages(&reading(&store, &speaker, r.floor), 1, |_| true);
    assert_eq!(order(&all), [5, 4, 3, 2, 1, 0].map(|i| parents[i].clone()));
    assert_eq!(unread(&all), 5);

    let left = pages(&r, 1, |_| true);
    assert_eq!(order(&left), [3, 1, 0].map(|i| parents[i].clone()));
    assert_eq!(left.len(), 3);
    assert!(left.iter().all(|p| p.threads.len() == 1));
    assert_eq!(
        left.iter().map(|p| p.more).collect::<Vec<_>>(),
        [true, true, false]
    );
    assert_eq!(left.last().unwrap().next, None);
    assert_eq!(unread(&left), 3, "the hidden threads' replies uncounted");
    assert_eq!(order(&pages(&r, 2, |_| false)), order(&left));
}

fn child(state: ChannelState, pause: Option<PauseWhy>) -> Conversation {
    let main = Uuid::from_u128(1);
    Conversation {
        id: Uuid::from_u128(2),
        key: BossKey::main("desk", ME).child(None, "row-1"),
        created_at: t0(),
        turns: 0,
        pause: pause.map(|why| Pause {
            why,
            at: t0(),
            until: None,
        }),
        beneath: None,
        go_on_until: None,
        failures: 0,
        last_failure: None,
        reseed: false,
        imported_at: None,
        child: Some(Child {
            parent: main,
            item: Some(Uuid::from_u128(3)),
            anchor: "row-1".into(),
            state,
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

fn item(id: u128, parent: Option<u128>, state: ItemState, holder: Holder) -> WorkItem {
    WorkItem {
        id: Uuid::from_u128(id),
        conversation: Uuid::from_u128(1),
        parent: parent.map(Uuid::from_u128),
        position: 0,
        kind: ItemKind::Goal,
        title: "Larkspur PRs".into(),
        detail: String::new(),
        state,
        holder,
        ticket: None,
        pr: None,
        watch: None,
        waits_on: None,
        due_at: None,
        due_told_at: None,
        evidence: None,
        source: None,
        carries: 0,
        carry_at: None,
        replied_at: None,
        created_at: t0(),
        updated_at: t0(),
        done_at: None,
        held_by: None,
    }
}

fn tally(given: u64, pending: u64) -> Tally {
    Tally {
        pending,
        given,
        open_work: 0,
        open_watches: 0,
    }
}

/// Each mark, from every combination of what could set it: the most
/// pressing one wins.
#[test]
fn a_threads_mark_is_the_most_pressing_of_what_stands_on_it() {
    use ThreadMark::*;
    let open = item(3, None, ItemState::Doing, Holder::Boss);
    let closed = item(3, None, ItemState::Done, Holder::Boss);
    for needs in [false, true] {
        for given in [0, 1] {
            for pending in [0, 1] {
                for busy in [false, true] {
                    for paused in [false, true] {
                        for done in [false, true] {
                            let c = child(ChannelState::Open, paused.then_some(PauseWhy::Stop));
                            let states = [match busy {
                                true => SessionState::Working,
                                false => SessionState::Idle,
                            }];
                            let it = if done { &closed } else { &open };
                            let got = mark(&c, Some(it), &tally(given, pending), &states, needs);
                            let running = given > 0 || (pending > 0 && !paused) || busy;
                            let expected = if needs {
                                Some(Needs)
                            } else if running {
                                Some(Running)
                            } else if paused {
                                Some(Stopped)
                            } else if done {
                                Some(Done)
                            } else {
                                None
                            };
                            assert_eq!(
                                got, expected,
                                "needs {needs} given {given} pending {pending} busy {busy} paused {paused} done {done}"
                            );
                        }
                    }
                }
            }
        }
    }
    for state in [ChannelState::Done, ChannelState::Archived] {
        assert_eq!(
            mark(&child(state, None), None, &tally(0, 0), &[], false),
            Some(Done)
        );
    }
    assert_eq!(
        mark(
            &child(ChannelState::Open, None),
            None,
            &tally(0, 0),
            &[],
            false
        ),
        None,
        "nothing attached"
    );
    let queued_but_stopped = child(ChannelState::Open, Some(PauseWhy::Failing));
    assert_eq!(
        mark(&queued_but_stopped, Some(&open), &tally(0, 3), &[], false),
        Some(Stopped)
    );
}

/// The sessions of a thread are those holding its work or any piece of it.
#[test]
fn a_threads_sessions_hold_its_work_or_a_piece_of_it() {
    let s1 = Uuid::from_u128(11);
    let s2 = Uuid::from_u128(12);
    let items = [
        item(3, None, ItemState::Doing, Holder::Session(s1)),
        item(4, Some(3), ItemState::Doing, Holder::Session(s2)),
        item(5, Some(4), ItemState::Open, Holder::Person),
        item(
            6,
            None,
            ItemState::Doing,
            Holder::Session(Uuid::from_u128(13)),
        ),
    ];
    assert_eq!(sessions_of(&items, &items[0]), [s1, s2]);
}

fn needs(state: NeedsState, anchor: Option<&str>, session: Option<Uuid>) -> NeedsItem {
    NeedsItem {
        id: Uuid::new_v4(),
        boss: "desk".into(),
        kind: NeedsKind::Decision,
        state,
        blocking: false,
        title: "Merge it?".into(),
        what: "Merge it?".into(),
        why: None,
        holding_up: None,
        source: None,
        since: t0(),
        choices: Vec::new(),
        for_you: false,
        snoozed_until: None,
        settled_at: None,
        result: None,
        undo: false,
        anchor: anchor.map(str::to_string),
        channel: "desk".into(),
        revision: "r1".into(),
        approval: None,
        plan: None,
        talk: None,
        draft: None,
        session,
    }
}

/// One Needs you list, as `/api/desk/needs-you` lists it, marks a thread
/// when an open item of it is its row's card or about one of its sessions;
/// a snoozed, answered or other thread's item never does.
#[test]
fn the_needs_you_list_marks_the_threads_it_is_about_and_no_other() {
    let s1 = Uuid::from_u128(11);
    let list = [
        needs(NeedsState::Open, Some("row-1"), None),
        needs(NeedsState::Open, None, Some(s1)),
        needs(NeedsState::Snoozed, Some("row-3"), None),
        needs(NeedsState::Answered, Some("row-4"), None),
    ];
    assert!(waits_on_person(&list, "row-1", &[]));
    assert!(waits_on_person(&list, "row-2", &[s1]));
    assert!(!waits_on_person(&list, "row-2", &[Uuid::from_u128(12)]));
    assert!(!waits_on_person(&list, "row-3", &[]));
    assert!(!waits_on_person(&list, "row-4", &[]));
    assert!(!waits_on_person(&[], "row-1", &[s1]));
}

/// A retired row is left out but while a card of its boss's on it waits on
/// the person, snoozed too; one settled, on another row or about a session
/// alone keeps none.
#[test]
fn a_retired_row_stays_listed_while_its_card_waits_on_the_person() {
    let retired: HashMap<String, DateTime<Utc>> = ["row-1", "row-2", "row-3", "row-4"]
        .into_iter()
        .map(|row| (row.to_string(), t0()))
        .collect();
    let list = [
        needs(NeedsState::Open, Some("row-1"), None),
        needs(NeedsState::Snoozed, Some("row-2"), None),
        needs(NeedsState::Resolved, Some("row-3"), None),
        needs(NeedsState::Open, None, Some(Uuid::from_u128(11))),
    ];
    let mut left: Vec<String> = left_out(retired.clone(), &list).into_keys().collect();
    left.sort();
    assert_eq!(left, ["row-3", "row-4"]);
    assert_eq!(left_out(retired.clone(), &[]), retired);
}
