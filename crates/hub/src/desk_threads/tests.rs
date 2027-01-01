use std::collections::HashSet;

use chrono::Duration;
use workforce_common::session::{
    InMemorySessionStore, MessageRole, SessionMessage, THREAD_SUMMARY_KEY,
};
use workforce_core::desk::{dm_thread_channel, DeliveryKind, DeskMark};
use workforce_desk::needs_you::{NeedsKind, NeedsState};
use workforce_desk::{Author, ThreadsCursor};

use super::summary::Kept;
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
    listed(r, page, |_| false).unwrap().0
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
/// chain; one with nothing said yet is never listed, whatever answers in
/// it, while one the agent answers in says so.
#[test]
fn a_rolled_over_thread_is_listed_once_and_an_empty_one_never() {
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

    let answering = listed(&r, &ThreadsPage::default(), |s| s == empty)
        .unwrap()
        .0;
    assert_eq!(
        answering
            .threads
            .iter()
            .map(|t| t.parent.as_str())
            .collect::<Vec<_>>(),
        [parents[0].as_str()],
        "nothing said in it yet"
    );
    let running = listed(&r, &ThreadsPage::default(), |s| s == successor.id)
        .unwrap()
        .0;
    assert!(running.threads[0].working, "the agent answers in it now");
}

/// Threads hold only conversations between the person and the agent
/// (DW-1302 §6.2): one of working notes, of copies of what the boss was
/// given, or of a helper still at work with nothing said yet, is never
/// listed; one with the helper's answer is, with that one reply, and one
/// the person wrote in; and a thread on a row pointing only at Desk's own
/// work, such as an old Watch's, never is, whatever it holds.
#[test]
fn only_threads_holding_a_conversation_are_listed() {
    let store = InMemorySessionStore::new();
    let asks: Vec<String> = (0..6).map(|i| format!("ask {i}")).collect();
    let parents = dm_of(&store, &asks);
    let at = |s| t0() + Duration::seconds(s);
    let note = |text: &str, s| {
        marked(
            text,
            at(s),
            DeskMark {
                note: true,
                ..DeskMark::default()
            },
        )
    };
    let copy = |text: &str, s| {
        marked(
            text,
            at(s),
            DeskMark {
                noticed: true,
                ..DeskMark::default()
            },
        )
    };
    thread_on(
        &store,
        &parents[0],
        vec![note("reading the logs", 1), note("still reading", 2)],
    );
    thread_on(
        &store,
        &parents[1],
        vec![
            copy("You are at work on ask 1", 1),
            copy("Main: and the docs", 2),
        ],
    );
    let working = thread_on(
        &store,
        &parents[2],
        vec![copy("You are at work on ask 2", 1)],
    );
    thread_on(
        &store,
        &parents[3],
        vec![
            copy("You are at work on ask 3", 1),
            note("checking", 2),
            marked(
                "The export is slow on one index.",
                at(3),
                DeskMark {
                    told: true,
                    ..DeskMark::default()
                },
            ),
        ],
    );
    thread_on(
        &store,
        &parents[4],
        vec![SessionMessage {
            timestamp: at(4),
            ..SessionMessage::user("and the docs?", None, None, None)
        }],
    );
    thread_on(
        &store,
        &parents[5],
        vec![note("watching", 1), reply("a session finished", at(5))],
    );
    let speaker = scout();
    let r = Reading {
        retired: HashMap::from([(parents[5].clone(), DateTime::<Utc>::MAX_UTC)]),
        ..reading(&store, &speaker, None)
    };

    let got = listed(&r, &ThreadsPage::default(), |s| s == working)
        .unwrap()
        .0;

    assert_eq!(
        got.threads
            .iter()
            .map(|t| (t.parent.as_str(), t.replies))
            .collect::<Vec<_>>(),
        [(parents[4].as_str(), 1), (parents[3].as_str(), 1)]
    );
    let answered = &got.threads[1];
    assert_eq!(answered.authors, [Author::Agent]);
    assert_eq!(
        answered.snippet.as_ref().map(|s| s.text.as_str()),
        Some("The export is slow on one index.")
    );
}

/// A thread on a row pointing only at Desk's own work, left out from when
/// its child was made, is listed again once the person writes in it, with
/// what its agent says there (DW-1302 §6.2).
#[test]
fn a_thread_the_person_wrote_in_under_a_row_left_out_is_listed() {
    let store = InMemorySessionStore::new();
    let parents = dm_of(&store, &["watching".to_string(), "a helper".to_string()]);
    let at = |s| t0() + Duration::seconds(s);
    thread_on(
        &store,
        &parents[0],
        vec![reply("Two sessions finished.", at(5))],
    );
    thread_on(
        &store,
        &parents[1],
        vec![
            reply("The export is fixed.", at(5)),
            SessionMessage {
                timestamp: at(6),
                ..SessionMessage::user("and the import?", None, None, None)
            },
            reply("The import is fine.", at(7)),
        ],
    );
    let speaker = scout();
    let r = Reading {
        retired: parents.iter().map(|p| (p.clone(), at(1))).collect(),
        ..reading(&store, &speaker, None)
    };

    let got = listed_all(&r, &ThreadsPage::default());

    assert_eq!(
        got.threads
            .iter()
            .map(|t| (t.parent.as_str(), t.replies))
            .collect::<Vec<_>>(),
        [(parents[1].as_str(), 3)]
    );
}

/// An answer is listed however many working notes come after it: its
/// thread is read back past pages that hold none.
#[test]
fn an_answer_beneath_a_page_of_working_notes_is_still_listed() {
    let store = InMemorySessionStore::new();
    let parents = dm_of(&store, &["check the export".to_string()]);
    let at = |s| t0() + Duration::seconds(s);
    let answer = reply("The export is fixed.", at(0));
    let notes = (1..=PAGE_MAX as i64 + 5).map(|s| {
        marked(
            &format!("still checking {s}"),
            at(s),
            DeskMark {
                note: true,
                ..DeskMark::default()
            },
        )
    });
    thread_on(
        &store,
        &parents[0],
        std::iter::once(answer).chain(notes).collect(),
    );
    let speaker = scout();

    let got = listed_all(&reading(&store, &speaker, None), &ThreadsPage::default());

    assert_eq!(got.threads.len(), 1);
    assert_eq!((got.threads[0].replies, got.threads[0].last_at), (1, at(0)));
}

/// A helper's answer to the person, told at `at` in their DM as the reply to
/// its row `row`, as the hub posts it.
fn answer(text: &str, row: &str, at: DateTime<Utc>) -> SessionMessage {
    marked(
        text,
        at,
        DeskMark {
            told: true,
            delivery: Some(DeliveryKind::Update),
            in_reply_to: Some(row.parse().unwrap()),
            ..DeskMark::default()
        },
    )
}

/// Keeps `messages` in `ME`'s DM, each said at its time.
fn in_dm(store: &dyn SessionStore, messages: Vec<SessionMessage>) {
    let mut dm = store.get_or_create(DESK_CHANNEL, ME, "scout").unwrap();
    dm.messages.extend(messages);
    store.save(&dm).unwrap();
}

/// A helper answers in the DM, under the message its thread is on: the
/// thread's row counts that answer once, shows its words and has its time.
#[test]
fn a_helpers_answer_in_the_dm_is_on_its_threads_row() {
    let store = InMemorySessionStore::new();
    let parents = dm_of(&store, &["why is the export slow?".to_string()]);
    let at = |s| t0() + Duration::seconds(s);
    thread_on(&store, &parents[0], vec![reply("looking at it now", at(1))]);
    let speaker = scout();
    let r = reading(&store, &speaker, None);
    let before = listed_all(&r, &ThreadsPage::default());
    assert_eq!(before.threads.len(), 1);
    assert_eq!(
        (before.threads[0].replies, before.threads[0].last_at),
        (1, at(1)),
        "its own reply alone, before the answer"
    );

    let said = "it scans every row: an index fixes it";
    in_dm(&store, vec![answer(said, &parents[0], at(2))]);

    let got = listed_all(&r, &ThreadsPage::default());
    assert_eq!(got.threads.len(), 1);
    let one = &got.threads[0];
    let snippet = one.snippet.as_ref().unwrap();
    assert_eq!(
        (
            one.replies,
            one.last_at,
            snippet.text.as_str(),
            snippet.at,
            &snippet.who
        ),
        (2, at(2), said, at(2), &speaker),
        "the answer counted once, the latest reply"
    );
}

/// A thread holding only a helper's working notes is listed once the helper
/// has answered in the DM, that answer its one reply; one whose helper
/// hasn't answered still isn't.
#[test]
fn a_thread_whose_only_reply_is_a_helpers_answer_in_the_dm_is_listed() {
    let store = InMemorySessionStore::new();
    let parents = dm_of(&store, &["answered".to_string(), "at work".to_string()]);
    let at = |s| t0() + Duration::seconds(s);
    for parent in &parents {
        let note = DeskMark {
            note: true,
            ..DeskMark::default()
        };
        thread_on(
            &store,
            parent,
            vec![marked("reading the logs", at(1), note)],
        );
    }
    let speaker = scout();
    let r = reading(&store, &speaker, None);
    assert!(
        listed_all(&r, &ThreadsPage::default()).threads.is_empty(),
        "working notes alone list no thread"
    );

    in_dm(&store, vec![answer("both are up", &parents[0], at(2))]);

    let got = listed_all(&r, &ThreadsPage::default());
    let rows: Vec<_> = got
        .threads
        .iter()
        .map(|t| (t.parent.as_str(), t.replies, t.last_at))
        .collect();
    assert_eq!(rows, [(parents[0].as_str(), 1, at(2))]);
}

/// A helper's answer stays in the DM, there once, and its thread is listed
/// once with that one reply, though the DM rolled over into a successor
/// that still carries it.
#[test]
fn a_helpers_answer_stays_in_the_dm_and_is_counted_once() {
    let store = InMemorySessionStore::new();
    let parents = dm_of(&store, &["check the export".to_string()]);
    thread_on(&store, &parents[0], Vec::new());
    let said = "the export is fixed";
    let told = answer(said, &parents[0], t0() + Duration::seconds(1));
    in_dm(&store, vec![told.clone()]);
    let mut sealed = store.find(DESK_CHANNEL, ME).unwrap().unwrap();
    sealed.seal();
    store.save(&sealed).unwrap();
    let mut successor = store.get_or_create(DESK_CHANNEL, ME, "scout").unwrap();
    assert_ne!(successor.id, sealed.id);
    successor.set_prev_session_id(&sealed.id);
    successor.messages.push(told.clone());
    store.save(&successor).unwrap();
    let speaker = scout();

    let got = listed_all(&reading(&store, &speaker, None), &ThreadsPage::default());

    let rows: Vec<_> = got
        .threads
        .iter()
        .map(|t| (t.parent.as_str(), t.replies))
        .collect();
    assert_eq!(rows, [(parents[0].as_str(), 1)]);
    let dm = crate::desk_conversations::page(
        &store,
        &speaker,
        ME,
        DESK_CHANNEL,
        Cursor::Newest,
        PAGE_MAX,
    )
    .unwrap();
    let there: Vec<_> = dm
        .messages
        .iter()
        .filter(|m| m.text == said)
        .map(|m| (m.id.clone(), m.mark.as_ref().and_then(|k| k.in_reply_to)))
        .collect();
    assert_eq!(
        there,
        [(told.id, Some(parents[0].parse().unwrap()))],
        "under the message it answers, once"
    );
}

/// Only the agent's words to the person are answers: a working note, an
/// aside, a notice, a failure, a turn's plain reply and a message of the
/// person's own in the DM, each naming the row too, are no reply of its
/// thread's and never new in it.
#[test]
fn only_what_a_helper_told_the_person_counts_as_its_answer() {
    let store = InMemorySessionStore::new();
    let parents = dm_of(&store, &["answered".to_string(), "not yet".to_string()]);
    let at = |s| t0() + Duration::seconds(s);
    for parent in &parents {
        thread_on(&store, parent, Vec::new());
        let on = |told: bool, mark: DeskMark| DeskMark {
            told,
            in_reply_to: Some(parent.parse().unwrap()),
            ..mark
        };
        let note = DeskMark {
            note: true,
            ..DeskMark::default()
        };
        let notice = DeskMark {
            notice: Some("turn_end".into()),
            ..DeskMark::default()
        };
        let delivered = DeskMark {
            delivery: Some(DeliveryKind::Notice),
            ..DeskMark::default()
        };
        let failed = DeskMark {
            failed: true,
            ..DeskMark::default()
        };
        in_dm(
            &store,
            vec![
                marked("a working note", at(11), on(false, note.clone())),
                marked("an aside", at(12), on(true, note)),
                marked("a notice", at(13), on(true, notice)),
                marked("a delivered notice", at(14), on(true, delivered)),
                marked("a failure", at(15), on(true, failed)),
                marked("a plain reply", at(16), on(false, DeskMark::default())),
                SessionMessage {
                    role: MessageRole::User,
                    ..marked("their own", at(17), on(true, DeskMark::default()))
                },
            ],
        );
    }
    in_dm(&store, vec![answer("it is up", &parents[0], at(2))]);
    let speaker = scout();

    let got = listed_all(
        &reading(&store, &speaker, Some(at(0))),
        &ThreadsPage::default(),
    );

    let rows: Vec<_> = got
        .threads
        .iter()
        .map(|t| {
            let unread = t.unread.as_ref().unwrap();
            (
                t.parent.as_str(),
                t.replies,
                t.last_at,
                unread.count,
                t.snippet.as_ref().unwrap().text.as_str(),
            )
        })
        .collect();
    assert_eq!(rows, [(parents[0].as_str(), 1, at(2), 1, "it is up")]);
}

/// A thread is placed by an answer in the DM newer than anything its own
/// session changed, and pages of any size hold every thread once, in that
/// order.
#[test]
fn a_helpers_answer_places_its_thread_and_pages_hold_each_once() {
    let store = InMemorySessionStore::new();
    let asks: Vec<String> = (0..6).map(|i| format!("ask {i}")).collect();
    let parents = dm_of(&store, &asks);
    let at = |s| t0() + Duration::seconds(s);
    for (i, parent) in parents.iter().enumerate() {
        let id = thread_on(&store, parent, vec![reply("on it", at(i as i64))]);
        let mut thread = store.get(&id).unwrap().unwrap();
        thread.updated_at = at(i as i64);
        store.save(&thread).unwrap();
    }
    in_dm(
        &store,
        vec![
            answer("the third", &parents[2], at(50)),
            answer("the first", &parents[0], at(100)),
        ],
    );
    let speaker = scout();
    let r = reading(&store, &speaker, None);
    let order = [0, 2, 5, 4, 3, 1].map(|i| parents[i].clone());
    for limit in [1, 2, 4, 50] {
        let listed: Vec<String> = pages(&r, limit)
            .iter()
            .flat_map(|p| p.threads.iter().map(|t| t.parent.clone()))
            .collect();
        assert_eq!(listed, order, "{limit} a page");
    }
}

/// A DM no helper answers in lists its threads as it did: the agent's plain
/// replies there, which name what they reply to as well, change nothing.
#[test]
fn a_dms_plain_replies_change_no_threads_row() {
    let store = InMemorySessionStore::new();
    let parents = dm_of(&store, &["first".to_string(), "second".to_string()]);
    let at = |s| t0() + Duration::seconds(s);
    for (parent, s) in parents.iter().zip([1, 2]) {
        thread_on(&store, parent, vec![reply("in the thread", at(s))]);
    }
    let speaker = scout();
    let r = reading(&store, &speaker, Some(at(0)));
    let before = listed_all(&r, &ThreadsPage::default());
    assert_eq!(before.threads.len(), 2);
    let plain = DeskMark {
        in_reply_to: Some(parents[0].parse().unwrap()),
        ..DeskMark::default()
    };
    in_dm(&store, vec![marked("in the DM", at(9), plain)]);
    assert_eq!(listed_all(&r, &ThreadsPage::default()), before);
}

/// Keeps `messages` in `ME`'s conversation on `channel`, archived as said.
fn archived(store: &dyn SessionStore, channel: &str, messages: &[SessionMessage]) {
    let session = store.get_or_create(channel, ME, "scout").unwrap();
    for m in messages {
        store.append_to_archive(&session.id, m).unwrap();
    }
}

/// A helper's answer is new in its thread, which says it is read through
/// that answer, until the person reads it in the DM.
#[tokio::test(flavor = "multi_thread")]
async fn a_helpers_answer_is_new_in_its_thread_until_read_in_the_dm() {
    use workforce_common::channels::desk::{Mark, ReadPoint};
    use workforce_common::session_postgres::PostgresSessionStore;
    workforce_postgres::test_support::with_test_pool(
        PostgresSessionStore::build_pool,
        |pool| async move {
            let store: Arc<dyn SessionStore> = PostgresSessionStore::with_pool(pool, "scout")
                .await
                .expect("store");
            let store = store.as_ref();
            let at = |s| t0() + Duration::seconds(s);
            let row = Uuid::from_u128(1).to_string();
            kept_thread(store, "scout", &row, &[]);
            archived(store, &dm_thread_channel(&row), &[reply("looking", at(1))]);
            let told = answer("an index fixes it", &row, at(3));
            archived(store, DESK_CHANNEL, std::slice::from_ref(&told));
            let speaker = scout();
            let r = reading(store, &speaker, Some(at(0)));
            let unread = || {
                let got = listed_all(&r, &ThreadsPage::default());
                assert_eq!(got.threads.len(), 1);
                got.threads[0].unread.clone().unwrap()
            };
            let new = unread();
            assert_eq!((new.count, new.for_you), (2, 2), "the reply and the answer");
            assert_eq!(new.last.unwrap().message_id, Some(told.id.clone()));

            let point = ReadPoint {
                at: at(3),
                message: Some(told.id),
            };
            store
                .put_desk_read(ME, DESK_CHANNEL, &point, Mark::Advance)
                .unwrap();
            assert_eq!(unread().count, 1, "its own reply alone");
        },
    )
    .await;
}

/// Opening a thread reads the helper's answer it shows from the DM, and it
/// stays read. A Desk reads a thread through its own newest message, here
/// the note its helper kept before the answer was posted: a thread read to
/// there is read through the answer, one read short of it isn't, one marked
/// unread is unread again, and a later answer is new.
#[tokio::test(flavor = "multi_thread")]
async fn a_thread_read_to_its_own_end_has_its_helpers_answer_read() {
    use workforce_common::channels::desk::Mark;
    use workforce_common::session_postgres::PostgresSessionStore;
    workforce_postgres::test_support::with_test_pool(
        PostgresSessionStore::build_pool,
        |pool| async move {
            let store: Arc<dyn SessionStore> = PostgresSessionStore::with_pool(pool, "scout")
                .await
                .expect("store");
            let store = store.as_ref();
            let at = |s| t0() + Duration::seconds(s);
            let row = Uuid::from_u128(1).to_string();
            let channel = dm_thread_channel(&row);
            kept_thread(store, "scout", &row, &[]);
            let told = answer("an index fixes it", &row, at(3));
            archived(store, DESK_CHANNEL, std::slice::from_ref(&told));
            let note = marked(
                "an index fixes it",
                at(2),
                DeskMark {
                    note: true,
                    ..DeskMark::default()
                },
            );
            archived(store, &channel, &[reply("looking", at(1)), note]);
            let speaker = scout();
            let r = reading(store, &speaker, Some(at(0)));
            let unread = || {
                let got = listed_all(&r, &ThreadsPage::default());
                assert_eq!(got.threads.len(), 1);
                got.threads[0].unread.clone().unwrap()
            };
            let read = |s: i64, mark: Mark| {
                let point = ReadPoint {
                    at: at(s),
                    message: None,
                };
                crate::desk_conversations::moved_read(store, "scout", ME, &channel, point, mark)
                    .unwrap()
            };
            assert_eq!(unread().count, 2);

            read(1, Mark::Advance);
            let left = unread();
            assert_eq!(
                (left.count, left.first),
                (1, Some(told.id.clone())),
                "read short of its own newest message"
            );

            let moved = read(2, Mark::Advance).expect("its point moved");
            assert_eq!((moved.at, moved.message), (at(3), Some(told.id)));
            assert_eq!(unread().count, 0, "opened");
            assert_eq!(unread().count, 0, "and listed again");
            assert_eq!(
                store.desk_read(ME, DESK_CHANNEL).unwrap(),
                None,
                "the DM's own point is left be"
            );

            read(1, Mark::Set);
            assert_eq!(unread().count, 1, "marked unread");
            read(2, Mark::Advance);
            assert_eq!(unread().count, 0);

            let later = answer("shipped", &row, at(5));
            archived(store, DESK_CHANNEL, &[later]);
            assert_eq!(unread().count, 1, "a later answer is new");
        },
    )
    .await;
}

/// A retired row stays hidden with an answer in the DM, told after it was
/// retired: its thread is on no page and found by no search, while a row
/// not retired is on both.
#[tokio::test(flavor = "multi_thread")]
async fn a_retired_row_with_an_answer_in_the_dm_stays_hidden() {
    use workforce_common::session_postgres::PostgresSessionStore;
    workforce_postgres::test_support::with_test_pool(
        PostgresSessionStore::build_pool,
        |pool| async move {
            let store: Arc<dyn SessionStore> = PostgresSessionStore::with_pool(pool, "scout")
                .await
                .expect("store");
            let at = |s| t0() + Duration::seconds(s);
            let [hidden, shown] = [1, 2].map(|n| Uuid::from_u128(n).to_string());
            for row in [&hidden, &shown] {
                kept_thread(store.as_ref(), "scout", row, &[]);
                archived(
                    store.as_ref(),
                    DESK_CHANNEL,
                    &[answer("the basalt export is fixed", row, at(2))],
                );
            }
            let speaker = scout();
            let r = Reading {
                retired: HashMap::from([(hidden.clone(), at(1))]),
                ..reading(store.as_ref(), &speaker, None)
            };
            let listed: Vec<String> = listed_all(&r, &ThreadsPage::default())
                .threads
                .into_iter()
                .map(|t| t.parent)
                .collect();
            assert_eq!(listed, std::slice::from_ref(&shown));

            let retired = retired_left(store.as_ref(), ME, &r.retired).unwrap();
            assert_eq!(retired, [hidden]);
            let agents = [Searched {
                speaker: scout(),
                store: Arc::clone(&store),
                family: None,
                retired,
            }];
            let found: Vec<String> = searched(ME, &agents, &search("basalt", 10))
                .unwrap()
                .threads
                .into_iter()
                .map(|t| t.parent)
                .collect();
            assert_eq!(found, [shown]);
        },
    )
    .await;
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
fn pages(r: &Reading<'_>, limit: usize) -> Vec<Threads> {
    let mut pages: Vec<Threads> = Vec::new();
    loop {
        let before = match pages.last() {
            Some(last) => match &last.next {
                Some(next) => Some(next.parse().unwrap()),
                None => break,
            },
            None => None,
        };
        pages.push(
            listed(r, &ThreadsPage { before, limit }, |_| false)
                .unwrap()
                .0,
        );
    }
    pages
}

/// The threads on retired rows the person hasn't written in since are on
/// no page, with every page full, and in no unread count; one with nothing
/// said in it is on none either.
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

    let all = pages(&reading(&store, &speaker, r.floor), 1);
    assert_eq!(order(&all), [4, 3, 2, 1, 0].map(|i| parents[i].clone()));
    assert_eq!(unread(&all), 5);

    let left = pages(&r, 1);
    assert_eq!(order(&left), [3, 1, 0].map(|i| parents[i].clone()));
    assert_eq!(left.len(), 3);
    assert!(left.iter().all(|p| p.threads.len() == 1));
    assert_eq!(
        left.iter().map(|p| p.more).collect::<Vec<_>>(),
        [true, true, false]
    );
    assert_eq!(left.last().unwrap().next, None);
    assert_eq!(unread(&left), 3, "the hidden threads' replies uncounted");
    assert_eq!(order(&pages(&r, 2)), order(&left));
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

/// A row is finished by the child standing on it: a helper that took up a
/// retired channel's row keeps its thread unfinished while it is open.
#[test]
fn a_row_is_finished_by_the_child_standing_on_it() {
    let archived = child(ChannelState::Archived, None);
    let retired = Conversation {
        child: archived.child.clone().map(|c| Child {
            item: None,
            retired_at: Some(t0()),
            retired_item: c.item,
            ..c
        }),
        ..archived
    };
    let open = child(ChannelState::Open, None);
    let helper = Conversation {
        id: Uuid::from_u128(4),
        child: open.child.clone().map(|c| Child {
            item: Some(Uuid::from_u128(5)),
            helper: true,
            ..c
        }),
        ..open
    };
    let alone = Family {
        children: vec![retired.clone()],
        items: Vec::new(),
    };
    assert_eq!(alone.finished(), ["row-1"]);
    let shared = Family {
        children: vec![retired, helper],
        items: Vec::new(),
    };
    assert!(shared.finished().is_empty(), "the helper's");
}

fn item(id: u128, parent: Option<u128>, state: ItemState, holder: Holder) -> WorkItem {
    WorkItem {
        id: Uuid::from_u128(id),
        conversation: Uuid::from_u128(1),
        parent: parent.map(Uuid::from_u128),
        position: 0,
        kind: ItemKind::Goal,
        title: "Larkspur PRs".into(),
        name: None,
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
        work: Vec::new(),
        work_rev: 0,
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
        questions: Vec::new(),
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

/// A match is excerpted around the first word its search marked, and its
/// marks stay where the search put them: never on a word that only holds
/// what was matched.
#[test]
fn a_match_is_excerpted_around_its_marks_and_keeps_them_in_place() {
    let (s, e) = (MATCH_START, MATCH_END);
    assert_eq!(
        excerpted(&format!("a brunch,  then a {s}run{e}\nand {s}runs{e}")),
        (
            "a brunch, then a run and runs".to_string(),
            format!("a brunch, then a {s}run{e} and {s}runs{e}")
        )
    );
    let (plain, marked) = excerpted(&format!(
        "{} {s}harbor{e}{}",
        "lead ".repeat(60),
        " tail".repeat(60)
    ));
    assert!(plain.starts_with('…') && plain.ends_with('…'), "{plain}");
    assert_eq!(marked.replace(&[s, e][..], ""), plain);
    assert!(marked.contains(&format!("{s}harbor{e}")), "{marked}");
    let (plain, marked) = excerpted(&format!("{s}first{e}{}", " filler".repeat(30)));
    assert_eq!(
        marked,
        format!("{s}first{e}{}…", &plain[5..plain.len() - '…'.len_utf8()])
    );
    let (plain, marked) = excerpted(&format!("{}{s}last{e}", "x".repeat(20)));
    assert_eq!(marked, format!("{}{s}last{e}", "x".repeat(20)));
    assert_eq!(plain, format!("{}last", "x".repeat(20)));
    assert_eq!(
        excerpted("nothing marked"),
        ("nothing marked".to_string(), "nothing marked".to_string())
    );
}

/// A kept message of `ME`'s, said by `role` under the id `id`.
fn kept(id: &str, role: MessageRole, text: &str) -> SessionMessage {
    SessionMessage {
        id: id.into(),
        role,
        ..SessionMessage::user(text, None, None, None)
    }
}

/// The DM row `parent` of `agent`'s, and its thread holding `replies`.
fn kept_thread(store: &dyn SessionStore, agent: &str, parent: &str, replies: &[&str]) {
    let dm = store.get_or_create(DESK_CHANNEL, ME, agent).unwrap();
    store
        .append_to_archive(
            &dm.id,
            &kept(parent, MessageRole::User, &format!("{parent} question")),
        )
        .unwrap();
    let thread = store
        .get_or_create(&dm_thread_channel(parent), ME, agent)
        .unwrap();
    for (n, text) in replies.iter().enumerate() {
        store
            .append_to_archive(
                &thread.id,
                &kept(&format!("{parent}-{n}"), MessageRole::Assistant, text),
            )
            .unwrap();
    }
}

fn search(query: &str, limit: usize) -> ThreadsSearch {
    ThreadsSearch {
        query: query.into(),
        agent: None,
        by: None,
        thread: None,
        before: None,
        after: None,
        finished: true,
        notes: false,
        limit,
        cursor: None,
    }
}

/// A search leaves out the retired rows the listing leaves out: those whose
/// threads the person hasn't written in since, and one with no thread yet,
/// never one they have written in.
#[test]
fn a_search_leaves_out_the_retired_threads_the_listing_does() {
    let store = InMemorySessionStore::new();
    let said = |row: &str, person: bool| {
        let mut thread = store
            .get_or_create(&dm_thread_channel(row), ME, "scout")
            .unwrap();
        match person {
            true => thread.add_user_message("is it out?", None),
            false => thread.add_assistant_message("on it", 1),
        };
        store.save(&thread).unwrap();
    };
    let [left, written_in, threadless] = [1, 2, 3].map(|n| Uuid::from_u128(n).to_string());
    said(&left, false);
    said(&written_in, false);
    let at = Utc::now();
    std::thread::sleep(std::time::Duration::from_millis(5));
    said(&written_in, true);
    let retired: HashMap<String, DateTime<Utc>> = [&left, &written_in, &threadless]
        .into_iter()
        .map(|row| (row.clone(), at))
        .collect();
    let mut got = retired_left(&store, ME, &retired).unwrap();
    got.sort();
    assert_eq!(got, [left, threadless]);
}

/// A boss's working note is no match: a thread holding nothing else is
/// found by no search, as a DM's search finds none.
#[tokio::test(flavor = "multi_thread")]
async fn a_search_of_threads_finds_no_working_note() {
    use workforce_common::session_postgres::PostgresSessionStore;
    workforce_postgres::test_support::with_test_pool(
        PostgresSessionStore::build_pool,
        |pool| async move {
            let store: Arc<dyn SessionStore> = PostgresSessionStore::with_pool(pool, "scout")
                .await
                .expect("store");
            kept_thread(
                store.as_ref(),
                "scout",
                "row-1",
                &["the quarry deploy held"],
            );
            kept_thread(store.as_ref(), "scout", "row-2", &[]);
            let thread = store
                .find(&dm_thread_channel("row-2"), ME)
                .unwrap()
                .unwrap();
            let note = SessionMessage {
                desk: Some(DeskMark {
                    note: true,
                    ..DeskMark::default()
                }),
                ..kept("row-2-note", MessageRole::Assistant, "the quarry workings")
            };
            assert!(note.desk.as_ref().unwrap().is_working_note());
            store.append_to_archive(&thread.id, &note).unwrap();
            let agents = [Searched {
                speaker: scout(),
                store,
                family: None,
                retired: Vec::new(),
            }];

            let found = searched(ME, &agents, &search("quarry", 10)).unwrap();
            assert_eq!(
                found
                    .threads
                    .iter()
                    .map(|t| t.parent.as_str())
                    .collect::<Vec<_>>(),
                ["row-1"]
            );
            let [Searched { speaker, store, .. }] = agents;
            let retired = [Searched {
                speaker,
                store,
                family: None,
                retired: vec!["row-1".into()],
            }];
            assert!(
                searched(ME, &retired, &search("quarry", 10))
                    .unwrap()
                    .threads
                    .is_empty(),
                "a retired channel's thread is found by no search, finished ones asked for too"
            );
        },
    )
    .await;
}

/// Words that only a helper's answer in the DM holds find the thread it
/// answers, whether or not that thread holds another reply, and the answer
/// is shown as a reply, not as the message the thread is on.
#[tokio::test(flavor = "multi_thread")]
async fn a_search_of_threads_finds_a_helpers_answer_in_the_dm_as_a_reply() {
    use workforce_common::session_postgres::PostgresSessionStore;
    workforce_postgres::test_support::with_test_pool(
        PostgresSessionStore::build_pool,
        |pool| async move {
            let store: Arc<dyn SessionStore> = PostgresSessionStore::with_pool(pool, "scout")
                .await
                .expect("store");
            let [replied, unreplied] = [1, 2].map(|n| Uuid::from_u128(n).to_string());
            kept_thread(
                store.as_ref(),
                "scout",
                &replied,
                &["the gravel is checked"],
            );
            kept_thread(store.as_ref(), "scout", &unreplied, &[]);
            let dm = store.find(DESK_CHANNEL, ME).unwrap().unwrap();
            for (id, row) in [("answer-1", &replied), ("answer-2", &unreplied)] {
                let said = SessionMessage {
                    id: id.into(),
                    ..answer("the basalt export needs an index", row, Utc::now())
                };
                store.append_to_archive(&dm.id, &said).unwrap();
            }
            let agents = [Searched {
                speaker: scout(),
                store,
                family: None,
                retired: Vec::new(),
            }];
            let found = |query: &str| {
                let mut found: Vec<_> = searched(ME, &agents, &search(query, 10))
                    .unwrap()
                    .threads
                    .into_iter()
                    .map(|t| {
                        let matches: Vec<_> =
                            t.matches.into_iter().map(|m| (m.id, m.kind)).collect();
                        (t.parent, matches)
                    })
                    .collect();
                found.sort_by(|a, b| a.0.cmp(&b.0));
                found
            };
            assert_eq!(
                found("gravel"),
                [(
                    replied.clone(),
                    vec![(format!("{replied}-0"), MatchKind::Reply)]
                )],
                "a reply in the thread itself"
            );

            assert_eq!(
                found("basalt"),
                [
                    (replied, vec![("answer-1".to_string(), MatchKind::Reply)]),
                    (unreplied, vec![("answer-2".to_string(), MatchKind::Reply)]),
                ]
            );
        },
    )
    .await;
}

/// A search that finds helpers' answers keeps to what it asks for: the
/// agents searched, who said it, when, and the one thread; and its pages
/// hold each thread once, in the whole list's order.
#[tokio::test(flavor = "multi_thread")]
async fn a_search_for_helpers_answers_keeps_to_its_agent_speaker_dates_and_pages() {
    use workforce_common::session::SaidBy;
    use workforce_common::session_postgres::PostgresSessionStore;
    workforce_postgres::test_support::with_test_pool(
        PostgresSessionStore::build_pool,
        |pool| async move {
            let scouts: Arc<dyn SessionStore> =
                PostgresSessionStore::with_pool(pool.clone(), "scout")
                    .await
                    .expect("store");
            let finchs: Arc<dyn SessionStore> =
                PostgresSessionStore::with_shared_pool(pool, "finch");
            let at = |s| t0() + Duration::seconds(s);
            let rows = [1, 2, 3].map(|n| Uuid::from_u128(n).to_string());
            for (store, agent, row, text, s) in [
                (&scouts, "scout", &rows[0], "the basalt export", 10),
                (&scouts, "scout", &rows[1], "basalt basalt import", 20),
                (&finchs, "finch", &rows[2], "some basalt notes", 30),
            ] {
                kept_thread(store.as_ref(), agent, row, &["the gravel is checked"]);
                let dm = store.find(DESK_CHANNEL, ME).unwrap().unwrap();
                store
                    .append_to_archive(&dm.id, &answer(text, row, at(s)))
                    .unwrap();
            }
            let agents = [
                Searched {
                    speaker: scout(),
                    store: scouts,
                    family: None,
                    retired: Vec::new(),
                },
                Searched {
                    speaker: Speaker::agent("finch", "Finch"),
                    store: finchs,
                    family: None,
                    retired: Vec::new(),
                },
            ];
            let found = |agents: &[Searched], asked: ThreadsSearch| {
                let mut found: Vec<String> = searched(ME, agents, &asked)
                    .unwrap()
                    .threads
                    .into_iter()
                    .map(|t| t.parent)
                    .collect();
                found.sort();
                found
            };
            let basalt = || search("basalt", 10);
            assert_eq!(found(&agents, basalt()), rows);
            assert_eq!(found(&agents[..1], basalt()), rows[..2]);
            assert_eq!(found(&agents[1..], basalt()), rows[2..]);
            let by = |by| ThreadsSearch {
                by: Some(by),
                ..basalt()
            };
            assert_eq!(found(&agents, by(SaidBy::Agent)), rows);
            assert!(found(&agents, by(SaidBy::Person)).is_empty());
            let between = |after: Option<i64>, before: Option<i64>| ThreadsSearch {
                after: after.map(at),
                before: before.map(at),
                ..basalt()
            };
            assert_eq!(found(&agents, between(Some(15), None)), rows[1..]);
            assert_eq!(found(&agents, between(None, Some(15))), rows[..1]);
            assert_eq!(found(&agents, between(Some(15), Some(25))), rows[1..2]);
            let one = ThreadsSearch {
                thread: Some(rows[1].clone()),
                ..basalt()
            };
            assert_eq!(found(&agents, one), rows[1..2]);

            let all = searched(ME, &agents, &basalt()).unwrap().threads;
            let mut paged = Vec::new();
            let mut cursor = None;
            for _ in 0..rows.len() {
                let page = searched(
                    ME,
                    &agents,
                    &ThreadsSearch {
                        cursor: cursor.take(),
                        ..search("basalt", 1)
                    },
                )
                .unwrap();
                paged.extend(page.threads);
                cursor = page.next;
            }
            assert_eq!((paged, cursor), (all, None));
        },
    )
    .await;
}

/// A search runs across every agent's threads as one list: pages hold each
/// thread once, named by its work or its parent, each match as the thread
/// shows it, and finished threads left out when asked.
#[tokio::test(flavor = "multi_thread")]
async fn a_search_of_threads_pages_every_agents_threads_as_one() {
    use workforce_common::session_postgres::PostgresSessionStore;
    workforce_postgres::test_support::with_test_pool(
        PostgresSessionStore::build_pool,
        |pool| async move {
            let scout_store: Arc<dyn SessionStore> =
                PostgresSessionStore::with_pool(pool.clone(), "scout")
                    .await
                    .expect("store");
            let finch_store: Arc<dyn SessionStore> =
                PostgresSessionStore::with_shared_pool(pool, "finch");
            kept_thread(
                scout_store.as_ref(),
                "scout",
                "row-1",
                &["the quarry deploy held"],
            );
            kept_thread(
                scout_store.as_ref(),
                "scout",
                "row-2",
                &["quarry quarry quarry rollout", "nothing else"],
            );
            kept_thread(
                finch_store.as_ref(),
                "finch",
                "row-3",
                &["a quarry note", "the deploys are slow"],
            );
            kept_thread(finch_store.as_ref(), "finch", "row-4", &["unrelated"]);
            let family = Family {
                children: vec![child(ChannelState::Done, None)],
                items: vec![item(3, None, ItemState::Done, Holder::Boss)],
            };
            let agents = [
                Searched {
                    speaker: scout(),
                    store: scout_store,
                    family: Some(family),
                    retired: Vec::new(),
                },
                Searched {
                    speaker: Speaker::agent("finch", "Finch"),
                    store: finch_store,
                    family: None,
                    retired: Vec::new(),
                },
            ];

            let all = searched(ME, &agents, &search("quarry", 10)).unwrap();
            assert!(!all.more && all.next.is_none());
            let mut found: Vec<(&str, &str, Option<&str>)> = all
                .threads
                .iter()
                .map(|t| (t.agent.as_str(), t.parent.as_str(), t.name.as_deref()))
                .collect();
            found.sort();
            assert_eq!(
                found,
                [
                    ("finch", "row-3", Some("row-3 question")),
                    ("scout", "row-1", Some("Larkspur PRs")),
                    ("scout", "row-2", Some("row-2 question")),
                ]
            );
            let row_2 = all.threads.iter().find(|t| t.parent == "row-2").unwrap();
            assert_eq!(row_2.matches.len(), 1);
            assert_eq!(row_2.matches[0].kind, MatchKind::Reply);
            assert_eq!(row_2.matches[0].who, scout());
            assert!(row_2.matches[0].excerpt.contains("quarry"));

            let parents = |found: &FoundThreads| {
                let mut parents: Vec<String> =
                    found.threads.iter().map(|t| t.parent.clone()).collect();
                parents.sort();
                parents
            };
            let stemmed = searched(ME, &agents, &search("deploying", 10)).unwrap();
            assert_eq!(
                parents(&stemmed),
                ["row-1", "row-3"],
                "a word is found by its stem"
            );
            let marks: Vec<&str> = stemmed
                .threads
                .iter()
                .flat_map(|t| &t.matches)
                .map(|m| m.mark.as_str())
                .collect();
            for marked in [
                format!("the {MATCH_START}deploys{MATCH_END} are slow"),
                format!("the quarry {MATCH_START}deploy{MATCH_END} held"),
            ] {
                assert!(marks.contains(&marked.as_str()), "{marks:?}");
            }
            assert_eq!(
                parents(&searched(ME, &agents, &search("rollout or slow", 10)).unwrap()),
                ["row-2", "row-3"],
                "either side of an or"
            );
            assert!(all
                .threads
                .windows(2)
                .all(|pair| pair[0].rank >= pair[1].rank));
            let mut paged = Vec::new();
            let mut cursor = None;
            loop {
                let page = searched(
                    ME,
                    &agents,
                    &ThreadsSearch {
                        cursor: cursor.clone(),
                        ..search("quarry", 1)
                    },
                )
                .unwrap();
                assert_eq!(page.threads.len(), 1);
                paged.push(page.threads[0].clone());
                match page.next {
                    Some(next) => cursor = Some(next),
                    None => break,
                }
            }
            assert_eq!(
                paged, all.threads,
                "pages, one after another, are the whole list"
            );

            let open = searched(
                ME,
                &agents,
                &ThreadsSearch {
                    finished: false,
                    ..search("quarry", 10)
                },
            )
            .unwrap();
            assert!(open.threads.iter().all(|t| t.parent != "row-1"));
            assert_eq!(open.threads.len(), 2);

            assert!(matches!(
                searched(
                    ME,
                    &agents,
                    &ThreadsSearch {
                        cursor: Some("nowhere".into()),
                        ..search("quarry", 10)
                    },
                ),
                Err(ConversationError::Invalid(_))
            ));
            assert!(searched("someone-else", &agents, &search("quarry", 10))
                .unwrap()
                .threads
                .is_empty());
        },
    )
    .await;
}

/// Writes every summary as `written`, keeping what it was asked, each once
/// `gate`, if any, lets one through.
pub(crate) struct Writer {
    written: summary::Written,
    pub(crate) asked: parking_lot::Mutex<Vec<String>>,
    gate: Option<Arc<tokio::sync::Semaphore>>,
}

impl Writer {
    pub(crate) fn new(written: summary::Written) -> Arc<Self> {
        Self::gated(written, None)
    }

    pub(crate) fn gated(
        written: summary::Written,
        gate: Option<Arc<tokio::sync::Semaphore>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            written,
            asked: parking_lot::Mutex::new(Vec::new()),
            gate,
        })
    }

    pub(crate) fn summarist(self: &Arc<Self>) -> Arc<summary::Summarist> {
        Arc::new(summary::Summarist::new(
            Arc::clone(self) as Arc<dyn summary::Writes>,
            tokio_util::sync::CancellationToken::new(),
        ))
    }

    fn asked(&self) -> usize {
        self.asked.lock().len()
    }
}

#[async_trait::async_trait]
impl summary::Writes for Writer {
    async fn write(&self, _: &str, _: &str, asked: &str) -> summary::Written {
        self.asked.lock().push(asked.to_string());
        if let Some(gate) = &self.gate {
            gate.acquire().await.expect("an open gate").forget();
        }
        self.written.clone()
    }
}

fn listed_due(r: &Reading<'_>) -> (Threads, Vec<Due>) {
    listed(r, &ThreadsPage::default(), |_| false).unwrap()
}

/// A store of `ME`'s DM with one thread, on a message saying `ask`, and the
/// thread's session.
fn one_thread(ask: &str) -> (Arc<dyn SessionStore>, String) {
    let store: Arc<dyn SessionStore> = Arc::new(InMemorySessionStore::new());
    let parents = dm_of(store.as_ref(), &[ask.to_string()]);
    let session = thread_on(store.as_ref(), &parents[0], vec![reply("on it", t0())]);
    (store, session)
}

/// `due` summarised by `summarist`, every summary begun written.
async fn summarised(
    store: &Arc<dyn SessionStore>,
    summarist: &Arc<summary::Summarist>,
    due: Vec<Due>,
) {
    summarist.begin(store, "scout", ME, due);
    summarist.settled().await;
}

/// A thread holds its parent's whole first line, its name that line
/// clipped, and no summary until one is written; it is due one, asked from
/// its parent's whole text.
#[test]
fn a_threads_line_is_its_parents_whole_first_line() {
    let store = InMemorySessionStore::new();
    let first =
        "Could you look over the installer release notes and check every link in them works";
    let parents = dm_of(&store, &[format!("\n  {first}  \nand the changelog too")]);
    let session = thread_on(&store, &parents[0], vec![reply("on it", t0())]);
    let speaker = scout();
    let (got, due) = listed_due(&reading(&store, &speaker, None));
    let t = &got.threads[0];
    assert_eq!(t.line.as_deref(), Some(first));
    assert_eq!(t.name, Some(clip(first, THREAD_NAME_CHARS)));
    assert_eq!(t.summary, None);
    assert_eq!(
        due,
        [Due {
            session,
            parent: parents[0].clone(),
            asked: format!(
                "[The message the thread was started on]\n{first}  \nand the changelog too"
            ),
            claimed: false,
        }]
    );
}

/// A thread on a parent with no words is due no summary.
#[test]
fn a_thread_on_a_parent_with_no_words_is_due_no_summary() {
    let (store, _) = one_thread(" \n ");
    let speaker = scout();
    let (got, due) = listed_due(&reading(store.as_ref(), &speaker, None));
    assert_eq!(
        (
            got.threads[0].line.as_deref(),
            got.threads[0].name.as_deref()
        ),
        (None, None)
    );
    assert!(due.is_empty());
}

/// A summary is written once, kept in its thread's session, and shown on
/// every read after, which is due none again; a listing read before it
/// was written asks for none again either.
#[tokio::test(flavor = "multi_thread")]
async fn a_summary_is_written_once_and_kept_across_reads() {
    let (store, _) = one_thread("how do the installer docs look?");
    let speaker = scout();
    let r = reading(store.as_ref(), &speaker, None);
    let writer = Writer::new(summary::Written::Text("Installer docs review".into()));
    let summarist = writer.summarist();
    let (_, stale) = listed_due(&r);
    summarised(&store, &summarist, stale.clone()).await;
    for _ in 0..2 {
        let (got, due) = listed_due(&r);
        assert_eq!(
            got.threads[0].summary.as_deref(),
            Some("Installer docs review")
        );
        assert!(due.is_empty(), "written once");
    }
    summarised(&store, &summarist, stale).await;
    assert_eq!(writer.asked(), 1);
}

/// A thread whose only reply is a helper's answer in the DM is named by its
/// parent and due a summary as any is, written once and shown after.
#[tokio::test(flavor = "multi_thread")]
async fn a_thread_with_only_a_helpers_answer_is_summarised() {
    let store: Arc<dyn SessionStore> = Arc::new(InMemorySessionStore::new());
    let parents = dm_of(
        store.as_ref(),
        &["how do the installer docs look?".to_string()],
    );
    let session = thread_on(store.as_ref(), &parents[0], Vec::new());
    in_dm(
        store.as_ref(),
        vec![answer("they read well", &parents[0], t0())],
    );
    let speaker = scout();
    let r = reading(store.as_ref(), &speaker, None);
    let (got, due) = listed_due(&r);
    assert_eq!(got.threads.len(), 1);
    assert_eq!(
        got.threads[0].name.as_deref(),
        Some("how do the installer docs look?")
    );
    assert_eq!(
        due.iter().map(|d| &d.session).collect::<Vec<_>>(),
        [&session]
    );
    let writer = Writer::new(summary::Written::Text("Installer docs review".into()));
    summarised(&store, &writer.summarist(), due).await;
    let (got, due) = listed_due(&r);
    assert_eq!(
        got.threads[0].summary.as_deref(),
        Some("Installer docs review")
    );
    assert!(due.is_empty(), "written once");
    assert_eq!(writer.asked(), 1);
}

/// A summary the model answered nothing usable for leaves the thread named
/// by its parent, and is never tried again.
#[tokio::test(flavor = "multi_thread")]
async fn a_summary_that_failed_is_never_tried_again() {
    let (store, _) = one_thread("what broke the build?");
    let speaker = scout();
    let r = reading(store.as_ref(), &speaker, None);
    let writer = Writer::new(summary::Written::Failed);
    let (_, due) = listed_due(&r);
    summarised(&store, &writer.summarist(), due.clone()).await;
    let (got, again) = listed_due(&r);
    assert_eq!(got.threads[0].summary, None);
    assert_eq!(
        got.threads[0].name.as_deref(),
        Some("what broke the build?")
    );
    assert!(again.is_empty(), "tried once");
    summarised(&store, &writer.summarist(), due).await;
    assert_eq!(writer.asked(), 1);
}

/// `session`'s summary as its store keeps it.
fn held(store: &dyn SessionStore, session: &str) -> serde_json::Value {
    store.get(session).unwrap().unwrap().metadata[THREAD_SUMMARY_KEY].clone()
}

/// `session`'s summary kept as `held`.
fn hold(store: &dyn SessionStore, session: &str, held: serde_json::Value) {
    store
        .merge_metadata(
            session,
            serde_json::Map::from_iter([(THREAD_SUMMARY_KEY.to_string(), held)]),
            &[],
        )
        .unwrap();
}

/// A summary no answer came for, as when no plan could take the call or
/// the call failed, waits to be tried again, longer after each try, and
/// fails after the last: no read has it asked for while it waits, nor
/// does a listing read before.
#[tokio::test(flavor = "multi_thread")]
async fn a_summary_no_answer_came_for_waits_longer_after_each_try() {
    let (store, session) = one_thread("plan the offsite");
    let speaker = scout();
    let r = reading(store.as_ref(), &speaker, None);
    let writer = Writer::new(summary::Written::Unanswered);
    let summarist = writer.summarist();
    let (_, stale) = listed_due(&r);
    let mut waits = Vec::new();
    for tries in 1..=5 {
        for _ in 0..2 {
            summarised(&store, &summarist, listed_due(&r).1).await;
        }
        summarised(&store, &summarist, stale.clone()).await;
        assert_eq!(writer.asked(), tries, "asked once a try");
        let kept = held(store.as_ref(), &session);
        if tries == 5 {
            assert_eq!(
                kept,
                serde_json::json!({ "text": null }),
                "failed after its last try"
            );
            break;
        }
        assert_eq!(kept["tries"], tries);
        let at: DateTime<Utc> = kept["retry_after"].as_str().unwrap().parse().unwrap();
        waits.push(at - Utc::now());
        hold(
            store.as_ref(),
            &session,
            serde_json::json!({
                "retry_after": (Utc::now() - Duration::seconds(1)).to_rfc3339(),
                "tries": tries,
            }),
        );
    }
    assert!(listed_due(&r).1.is_empty());
    assert!(
        waits[0] > Duration::minutes(4) && waits[0] <= Duration::minutes(5),
        "{waits:?}"
    );
    assert!(
        waits.windows(2).all(|w| w[1] > w[0] + Duration::minutes(4)),
        "{waits:?}"
    );
}

/// A summary the model takes too long over waits to be tried again.
#[tokio::test(start_paused = true)]
async fn a_summary_written_too_slowly_waits_to_be_tried_again() {
    let (store, session) = one_thread("plan the offsite");
    let speaker = scout();
    let r = reading(store.as_ref(), &speaker, None);
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let writer = Writer::gated(
        summary::Written::Text("Planning the offsite".into()),
        Some(gate),
    );
    let (_, due) = listed_due(&r);
    summarised(&store, &writer.summarist(), due).await;
    let (got, due) = listed_due(&r);
    assert_eq!((got.threads[0].summary.as_deref(), due), (None, Vec::new()));
    assert_eq!(held(store.as_ref(), &session)["tries"], 1);
}

/// A summary whose writing is stopped as its instance stops is given up:
/// due again at once, untried, or with the tries it had.
#[tokio::test(flavor = "multi_thread")]
async fn a_summary_stopped_with_its_instance_is_given_up() {
    for tries in [0, 2] {
        let (store, session) = one_thread("plan the offsite");
        if tries > 0 {
            hold(
                store.as_ref(),
                &session,
                serde_json::json!({
                    "retry_after": (Utc::now() - Duration::seconds(1)).to_rfc3339(),
                    "tries": tries,
                }),
            );
        }
        let speaker = scout();
        let r = reading(store.as_ref(), &speaker, None);
        let writer = Writer::gated(
            summary::Written::Text("Planning the offsite".into()),
            Some(Arc::new(tokio::sync::Semaphore::new(0))),
        );
        let cancel = tokio_util::sync::CancellationToken::new();
        let summarist = Arc::new(summary::Summarist::new(
            Arc::clone(&writer) as Arc<dyn summary::Writes>,
            cancel.clone(),
        ));
        let (_, due) = listed_due(&r);
        summarist.begin(&store, "scout", ME, due.clone());
        while writer.asked() == 0 {
            tokio::task::yield_now().await;
        }
        cancel.cancel();
        summarist.settled().await;
        let kept = held(store.as_ref(), &session);
        match tries {
            0 => assert!(kept.is_null(), "{kept}"),
            _ => {
                assert_eq!(
                    (kept["tries"].clone(), kept.get("taker")),
                    (tries.into(), None)
                );
                let at: DateTime<Utc> = kept["retry_after"].as_str().unwrap().parse().unwrap();
                assert!(at <= Utc::now());
            }
        }
        assert_eq!(listed_due(&r).1, due);
        summarised(&store, &summarist, due).await;
        assert_eq!(writer.asked(), 1, "none begun once stopped");
    }
}

/// A summary no plan could take a call for waits the longest wait, its
/// tries uncounted, however often that happens: it is never failed for it.
#[tokio::test(flavor = "multi_thread")]
async fn a_summary_no_plan_could_take_waits_and_never_fails_for_it() {
    let (store, session) = one_thread("plan the offsite");
    let speaker = scout();
    let r = reading(store.as_ref(), &speaker, None);
    hold(
        store.as_ref(),
        &session,
        serde_json::json!({ "retry_after": (Utc::now() - Duration::seconds(1)).to_rfc3339(), "tries": 2 }),
    );
    let writer = Writer::new(summary::Written::Unplanned);
    let summarist = writer.summarist();
    for asked in 1..=8 {
        summarised(&store, &summarist, listed_due(&r).1).await;
        assert!(listed_due(&r).1.is_empty(), "waiting");
        assert_eq!(writer.asked(), asked);
        let kept = held(store.as_ref(), &session);
        assert_eq!(kept["tries"], 2, "uncounted");
        let wait = kept["retry_after"]
            .as_str()
            .unwrap()
            .parse::<DateTime<Utc>>()
            .unwrap()
            - Utc::now();
        assert!(
            wait > Duration::minutes(39) && wait <= Duration::minutes(40),
            "{wait:?}"
        );
        hold(
            store.as_ref(),
            &session,
            serde_json::json!({ "retry_after": (Utc::now() - Duration::seconds(1)).to_rfc3339(), "tries": 2 }),
        );
    }
}

/// A summary begun twice at once on this instance is written once.
#[tokio::test(flavor = "multi_thread")]
async fn a_summary_begun_twice_at_once_is_written_once() {
    let (store, _) = one_thread("rotate the staging keys");
    let speaker = scout();
    let r = reading(store.as_ref(), &speaker, None);
    let (_, due) = listed_due(&r);
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let writer = Writer::gated(
        summary::Written::Text("Rotating staging keys".into()),
        Some(Arc::clone(&gate)),
    );
    let summarist = writer.summarist();
    for _ in 0..2 {
        summarist.begin(&store, "scout", ME, due.clone());
    }
    gate.add_permits(2);
    summarist.settled().await;
    assert_eq!(writer.asked(), 1);
    assert_eq!(
        listed_due(&r).0.threads[0].summary.as_deref(),
        Some("Rotating staging keys")
    );
}

/// A claim left by an instance gone is due again, after the threads never
/// claimed, and taken over.
#[tokio::test(flavor = "multi_thread")]
async fn a_claim_left_by_an_instance_gone_is_retaken() {
    let (store, session) = one_thread("move the docs site");
    hold(
        store.as_ref(),
        &session,
        serde_json::json!({ "taker": "an-instance-gone" }),
    );
    let speaker = scout();
    let r = reading(store.as_ref(), &speaker, None);
    let (got, due) = listed_due(&r);
    assert_eq!(got.threads[0].summary, None);
    assert!(due[0].claimed);
    let writer = Writer::new(summary::Written::Text("Moving the docs site".into()));
    summarised(&store, &writer.summarist(), due).await;
    assert_eq!(
        listed_due(&r).0.threads[0].summary.as_deref(),
        Some("Moving the docs site")
    );
}

/// A summary written after its thread's session was read survives that
/// copy's save.
#[tokio::test(flavor = "multi_thread")]
async fn a_summary_survives_a_save_of_a_copy_read_before_it() {
    let (store, session) = one_thread("check the invoices");
    let speaker = scout();
    let r = reading(store.as_ref(), &speaker, None);
    let mut stale = store.get(&session).unwrap().unwrap();
    let writer = Writer::new(summary::Written::Text("Checking the invoices".into()));
    summarised(&store, &writer.summarist(), listed_due(&r).1).await;
    stale
        .messages
        .push(reply("all paid", t0() + Duration::seconds(1)));
    store.save(&stale).unwrap();
    let (got, due) = listed_due(&r);
    assert_eq!(
        got.threads[0].summary.as_deref(),
        Some("Checking the invoices")
    );
    assert!(due.is_empty());
}

/// The thread on `parent`, whose session is `first`, rolled over into a
/// session it carries on in: that one.
fn rolled_over(store: &dyn SessionStore, parent: &str, first: &str) -> String {
    let mut sealed = store.get(first).unwrap().unwrap();
    sealed.seal();
    store.save(&sealed).unwrap();
    let mut successor = store
        .get_or_create(&dm_thread_channel(parent), ME, "scout")
        .unwrap();
    successor.set_prev_session_id(first);
    successor
        .messages
        .push(reply("two", t0() + Duration::seconds(1)));
    store.save(&successor).unwrap();
    successor.id
}

/// A thread kept by several sessions, rolled over, shows the summary any
/// of them holds, and is due none again.
#[test]
fn a_rolled_over_thread_keeps_its_summary() {
    let store = InMemorySessionStore::new();
    let parents = dm_of(&store, &["first".to_string()]);
    let first = thread_on(&store, &parents[0], vec![reply("one", t0())]);
    hold(
        &store,
        &first,
        serde_json::json!({ "text": "The first thing" }),
    );
    rolled_over(&store, &parents[0], &first);
    let speaker = scout();
    let (got, due) = listed_due(&reading(&store, &speaker, None));
    assert_eq!(got.threads[0].summary.as_deref(), Some("The first thing"));
    assert!(due.is_empty());
}

/// A rolled-over thread's summary claimed in an earlier session is
/// written there, never in the session it carries on in as well.
#[tokio::test(flavor = "multi_thread")]
async fn a_rolled_over_threads_summary_is_written_where_it_was_claimed() {
    let store: Arc<dyn SessionStore> = Arc::new(InMemorySessionStore::new());
    let parents = dm_of(store.as_ref(), &["first".to_string()]);
    let first = thread_on(store.as_ref(), &parents[0], vec![reply("one", t0())]);
    hold(
        store.as_ref(),
        &first,
        serde_json::json!({ "taker": "an-instance-gone" }),
    );
    let successor = rolled_over(store.as_ref(), &parents[0], &first);
    let speaker = scout();
    let r = reading(store.as_ref(), &speaker, None);
    let (_, due) = listed_due(&r);
    assert_eq!(
        due.iter().map(|d| d.session.as_str()).collect::<Vec<_>>(),
        [first.as_str()]
    );
    let writer = Writer::new(summary::Written::Text("The first thing".into()));
    summarised(&store, &writer.summarist(), due).await;
    let (got, due) = listed_due(&r);
    assert_eq!(got.threads[0].summary.as_deref(), Some("The first thing"));
    assert!(due.is_empty());
    assert!(held(store.as_ref(), &successor).is_null());
}

/// A thread on a message the agent wrote in a DM that read a person's
/// private connector is due no summary; one on the person's own is.
#[test]
fn a_thread_on_the_agents_private_message_is_due_no_summary() {
    let store = InMemorySessionStore::new();
    let mut dm = store.get_or_create(DESK_CHANNEL, ME, "scout").unwrap();
    let asked = dm.add_user_message("what did I spend?", None);
    let answer = reply("Your card spent this much", t0());
    let answered = answer.id.clone();
    dm.messages.push(answer);
    dm.mark_read_personal();
    store.save(&dm).unwrap();
    for parent in [&asked, &answered] {
        thread_on(&store, parent, vec![reply("on it", t0())]);
    }
    let speaker = scout();
    let (got, due) = listed_due(&reading(&store, &speaker, None));
    assert_eq!(got.threads.len(), 2);
    assert_eq!(
        due.iter().map(|d| d.parent.as_str()).collect::<Vec<_>>(),
        [asked.as_str()]
    );
}

/// The end of a thread's first turn has its summary written, once; a
/// rolled-over thread's, whose earlier sessions keep it, and a boss's are
/// left to the listing.
#[tokio::test(flavor = "multi_thread")]
async fn a_threads_first_turn_has_its_summary_written_once() {
    let dir = tempfile::tempdir().unwrap();
    let (service, _llm) =
        crate::desk_attachments::tests::agent(dir.path(), "scout", "ok", std::time::Duration::ZERO)
            .await;
    let store = &service.sessions;
    let parents = dm_of(
        store.as_ref(),
        &[
            "tidy the backlog".into(),
            "and the board".into(),
            "boss".into(),
        ],
    );
    let session_on = |parent: &str| {
        let id = thread_on(store.as_ref(), parent, vec![reply("on it", t0())]);
        store.get(&id).unwrap().unwrap()
    };
    let writer = Writer::new(summary::Written::Text("Tidying the backlog".into()));
    let summarist = writer.summarist();
    let first = session_on(&parents[0]);
    for _ in 0..2 {
        summarist.after_turn(&service, &store.get(&first.id).unwrap().unwrap());
        summarist.settled().await;
    }
    assert_eq!(
        held(store.as_ref(), &first.id),
        serde_json::json!({ "text": "Tidying the backlog" })
    );
    let mut rolled = session_on(&parents[1]);
    rolled.set_prev_session_id("an-earlier-session");
    let mut boss = session_on(&parents[2]);
    boss.metadata = serde_json::json!({ (workforce_common::session::BOSS_KEY): true });
    for session in [&rolled, &boss] {
        summarist.after_turn(&service, session);
        summarist.settled().await;
        assert!(held(store.as_ref(), &session.id).is_null());
    }
    assert_eq!(
        *writer.asked.lock(),
        ["[The message the thread was started on]\ntidy the backlog"]
    );
}

/// Of what sessions of one thread hold, the furthest on stands.
#[test]
fn a_threads_summary_is_the_furthest_on_its_sessions_hold() {
    let held = |session: &str, kept: Kept| {
        Some(Held {
            session: session.into(),
            kept,
        })
    };
    let written = || held("a", Kept::Written("words".into()));
    let failed = || held("b", Kept::Failed);
    let pending = || {
        held(
            "c",
            Kept::Pending {
                tries: 1,
                retry_after: None,
                claimed: true,
            },
        )
    };
    for (a, b, furthest) in [
        (failed(), written(), written()),
        (written(), failed(), written()),
        (pending(), failed(), failed()),
        (written(), pending(), written()),
        (None, pending(), pending()),
        (failed(), None, failed()),
        (None, None, None),
    ] {
        assert_eq!(Held::either(a.clone(), b.clone()), furthest, "{a:?} {b:?}");
    }
}

/// A listing has summaries written for the first few of its threads due
/// one, newest first, those never claimed first, past those left out.
#[test]
fn a_listing_has_a_few_summaries_written_past_those_left_out() {
    let due = |n: usize| Due {
        session: format!("s{n}"),
        parent: format!("p{n}"),
        asked: "ask".into(),
        claimed: n == 0,
    };
    let chosen = summary::chosen((0..10).map(due).collect(), |d| d.parent == "p1");
    assert_eq!(
        chosen.iter().map(|d| d.parent.as_str()).collect::<Vec<_>>(),
        ["p2", "p3", "p4"]
    );
}

/// A helper's thread named by its work's own name keeps it, and no summary;
/// one whose work has only a title is summarised.
#[test]
fn a_thread_named_by_its_work_keeps_its_name() {
    let c = child(ChannelState::Open, None);
    let titled = item(3, None, ItemState::Doing, Holder::Boss);
    let named = WorkItem {
        name: Some("installer-docs".into()),
        ..titled.clone()
    };
    let of = |item: WorkItem| Family {
        children: vec![c.clone()],
        items: vec![item],
    };
    assert!(of(named).named("row-1"));
    assert!(!of(titled).named("row-1"));
    assert!(!of(item(9, None, ItemState::Doing, Holder::Boss)).named("row-1"));
}

/// The model's line as a summary: one line out of its quotes, a few
/// words with no ending punctuation, and none when nothing is left.
#[test]
fn a_summary_is_a_few_plain_words() {
    for (written, summary) in [
        ("Installer release notes", Some("Installer release notes")),
        (
            "\"Fixing the flaky build.\"",
            Some("Fixing the flaky build"),
        ),
        ("**Q3 budget review**", Some("Q3 budget review")),
        ("\n\n  Offsite plans!  \nand more", Some("Offsite plans")),
        (
            "one two three four five six seven eight nine ten",
            Some("one two three four five six seven eight"),
        ),
        (
            "Reviewing the extraordinarily comprehensive internationalisation work",
            Some("Reviewing the extraordinarily comprehensive"),
        ),
        ("Fix the login (v2)", Some("Fix the login (v2)")),
        ("   ", None),
        ("...", None),
        ("", None),
    ] {
        assert_eq!(
            summary::shortened(written).as_deref(),
            summary,
            "{written:?}"
        );
    }
}
