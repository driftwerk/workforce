use std::sync::Arc;

use chrono::Utc;
use workforce_common::channels::DESK_CHANNEL;
use workforce_common::session::{InMemorySessionStore, SessionMessage};

use super::*;
use crate::boss::store::{
    Holder, ItemKind, ItemState, MemoryBossStore, Notice, NoticeState, PauseWhy, STOPPED_WAITS_ON,
};
use crate::boss::{dm, BossKey};
use crate::broadcast::BroadcastMessage;

/// The conversation of `main`'s family that acts on the first of `abouts`
/// one of it acts on ([`acting_by`]): `main` when none is.
pub(crate) async fn acting_on(store: &dyn BossStore, main: Uuid, abouts: &[&str]) -> Result<Uuid> {
    Ok(acting_by(store, main, abouts)
        .await?
        .map_or(main, |(acting, _)| acting))
}

async fn main_of(bosses: &Bosses, sessions: &dyn SessionStore) -> Conversation {
    let dm = sessions
        .get_or_create(DESK_CHANNEL, "kingsley", "desk")
        .unwrap();
    let id = dm.id.parse().unwrap();
    let asked = SessionMessage::user("Build the billing export, CSV for now.", None, None, None);
    dm::keep_once(sessions, id, &asked).unwrap();
    bosses
        .store
        .ensure(id, &BossKey::main("desk", "kingsley"))
        .await
        .unwrap()
}

/// Watch's row, which a Watch made before it hung on none kept in the DM,
/// is left out of every listing and search of the DM's threads from when
/// Watch was made, so until the person writes in its thread, and only for
/// its own boss.
#[tokio::test]
async fn a_watch_s_row_is_never_among_the_dm_s_threads() {
    let store = MemoryBossStore::default();
    let main = store
        .ensure(Uuid::new_v4(), &BossKey::main("desk", "the-person"))
        .await
        .unwrap();
    let watch = store
        .ensure_watch(Uuid::new_v4(), &main, "watch-row")
        .await
        .unwrap();
    assert!(watch.is_watch());
    let rows = unlisted_rows(&store, &InMemorySessionStore::new(), "the-person", "desk")
        .await
        .unwrap();
    assert_eq!(rows.get("watch-row"), Some(&watch.created_at));
    assert!(unlisted_rows(
        &store,
        &InMemorySessionStore::new(),
        "the-person",
        "another-boss"
    )
    .await
    .unwrap()
    .is_empty());
}

/// An old Watch's thread, left out since Watch was made, stays left out
/// while what the person wrote there before Watch's own last row in it,
/// which Watch answered, is all they wrote; once they write after it, the
/// words main answers now, it is listed again, and stays listed whatever
/// main answers there or Watch notes there as it works.
#[tokio::test]
async fn an_old_watch_s_thread_is_listed_again_once_the_person_writes_after_its_last_row() {
    let store = MemoryBossStore::default();
    let sessions = InMemorySessionStore::new();
    let main = store
        .ensure(Uuid::new_v4(), &BossKey::main("desk", "the-person"))
        .await
        .unwrap();
    let row = Uuid::new_v4().to_string();
    let mut thread = sessions
        .get_or_create(
            &workforce_common::channels::desk::dm_thread_channel(&row),
            "the-person",
            "desk",
        )
        .unwrap();
    let watch = store
        .ensure_watch(thread.id.parse().unwrap(), &main, &row)
        .await
        .unwrap();
    let at = |s| Utc::now() + chrono::Duration::seconds(s);
    let theirs = |text: &str, when| SessionMessage {
        timestamp: when,
        ..SessionMessage::user(text, None, None, None)
    };
    thread
        .messages
        .push(theirs("Which sessions finished?", at(10)));
    thread.add_assistant_message("Sessions 2 and 4.", 4);
    let answer = thread.messages.last_mut().unwrap();
    answer.timestamp = at(20);
    answer.desk = Some(workforce_common::channels::desk::DeskMark {
        turn: Some(watch.latest_turn()),
        ..Default::default()
    });
    sessions.save(&thread).unwrap();
    let (boss, kept) = (&store, &sessions);
    let left = || async move {
        let rows = unlisted_rows(boss, kept, "the-person", "desk")
            .await
            .unwrap();
        crate::desk_threads::retired_left(kept, "the-person", &rows).unwrap()
    };
    assert_eq!(
        left().await,
        std::slice::from_ref(&row),
        "what Watch answered already"
    );

    thread.messages.push(theirs("And session 5?", at(30)));
    thread.updated_at = at(30);
    sessions.save(&thread).unwrap();
    assert!(left().await.is_empty(), "listed again");

    for (text, when, mark) in [
        (
            "Session 5 finished too.",
            at(40),
            workforce_common::channels::desk::DeskMark {
                turn: Some(main.latest_turn()),
                ..Default::default()
            },
        ),
        (
            "Looking at session 6.",
            at(50),
            workforce_common::channels::desk::DeskMark {
                turn: Some(watch.latest_turn()),
                note: true,
                ..Default::default()
            },
        ),
    ] {
        thread.add_assistant_message(text, 4);
        let row = thread.messages.last_mut().unwrap();
        row.timestamp = when;
        row.desk = Some(mark);
        thread.updated_at = when;
    }
    sessions.save(&thread).unwrap();
    assert!(
        left().await.is_empty(),
        "main's answer and Watch's working note keep it listed"
    );
}

/// A helper at work on what isn't the person's words, nor under them,
/// hangs on a row that points only at Desk's own work, so its thread isn't
/// listed nor its
/// row shown in the DM; one on their words is theirs, whether they said
/// them in the DM or in Slack (DW-1302 §6.2).
#[tokio::test]
async fn only_a_helper_on_work_that_isn_t_the_person_s_words_is_left_out() {
    let store = MemoryBossStore::default();
    let main = store
        .ensure(Uuid::new_v4(), &BossKey::main("desk", "the-person"))
        .await
        .unwrap();
    let now = Utc::now();
    let item = async |source: Option<&str>, parent: Option<Uuid>| {
        store
            .add_item(&WorkItem {
                source: source.map(str::to_string),
                parent,
                ..crate::boss::work::blank(Uuid::new_v4(), main.id, now, now)
            })
            .await
            .unwrap()
            .id
    };
    let slack = item(Some("asked:slack:1700000000.0001"), None).await;
    let helping = [
        ("work-row", item(None, None).await),
        ("slack-row", slack),
        ("dm-row", item(Some("asked:dm:m1"), None).await),
        ("part-row", item(None, Some(slack)).await),
    ];
    for (row, ask) in helping {
        store
            .ensure_helper(Uuid::new_v4(), &main, ask, row)
            .await
            .unwrap();
    }
    let items = store.items(main.id, false).await.unwrap();
    assert!(!anchor_only(&main, &items));

    let inward = inward_rows(&store, &InMemorySessionStore::new(), "the-person", "desk")
        .await
        .unwrap();
    assert_eq!(
        inward.keys().collect::<Vec<_>>(),
        ["work-row"],
        "a part of their request is theirs too"
    );
    let rows = unlisted_rows(&store, &InMemorySessionStore::new(), "the-person", "desk")
        .await
        .unwrap();
    assert_eq!(rows.get("work-row"), inward.get("work-row"));
    for theirs in ["slack-row", "dm-row", "part-row"] {
        assert!(!rows.contains_key(theirs), "{theirs}: {rows:?}");
    }
}

#[test]
fn a_child_is_told_what_it_is_for() {
    assert!(told(Some("Billing export")).contains("the channel for “Billing export”"));
    assert!(told(None).contains("a thread of your DM"));
}

#[tokio::test]
async fn a_child_acts_only_on_its_own_work_and_sessions_and_main_on_any() {
    let bosses = Bosses::local(Arc::new(MemoryBossStore::default()));
    let sessions = InMemorySessionStore::new();
    let main = main_of(&bosses, &sessions).await;
    let store = bosses.store.as_ref();
    let now = Utc::now();
    let session = Uuid::new_v4();
    let billing = store
        .add_item(&WorkItem {
            title: "Billing export".into(),
            holder: Holder::Session(session),
            ..work::blank(Uuid::new_v4(), main.id, now, now)
        })
        .await
        .unwrap();
    let docs = store
        .add_item(&WorkItem {
            title: "Docs".into(),
            ..work::blank(Uuid::new_v4(), main.id, now, now)
        })
        .await
        .unwrap();
    let channel = legacy(&bosses, &sessions, &main, Some(&billing), "billing").await;
    let thread = legacy(&bosses, &sessions, &main, None, "row-9").await;
    let billing = store.item(billing.id).await.unwrap().unwrap();

    assert_eq!(item_held(store, &channel, &billing).await.unwrap(), None);
    assert_eq!(item_held(store, &main, &billing).await.unwrap(), None);
    assert_eq!(item_held(store, &main, &docs).await.unwrap(), None);
    assert_eq!(
        item_held(store, &thread, &billing).await.unwrap(),
        Some(format!(
            "Not changed: #Billing export acts on “Billing export”; {ASK_THERE}"
        )),
        "a thread tells main nothing, so isn't sent to"
    );
    assert_eq!(
        item_held(store, &channel, &docs).await.unwrap(),
        Some(format!("Not changed: main acts on “Docs”; {ASK_WATCH}"))
    );

    let session = session.to_string();
    assert_eq!(session_held(store, &channel, &session).await.unwrap(), None);
    assert_eq!(session_held(store, &main, &session).await.unwrap(), None);
    assert_eq!(
        session_held(store, &thread, &session).await.unwrap(),
        Some(format!(
            "Not done: #Billing export acts on that session; {ASK_THERE}"
        ))
    );
    assert_eq!(
        session_held(store, &channel, &Uuid::new_v4().to_string())
            .await
            .unwrap(),
        Some(format!("Not done: main acts on that session; {ASK_WATCH}")),
        "a session with no charge is main's"
    );
    assert_eq!(
        name_of(store, thread.id).await.unwrap(),
        "a thread of your DM"
    );
}

#[tokio::test]
async fn what_a_child_acts_on_or_asked_is_told_to_it_and_the_rest_to_main() {
    let bosses = Bosses::local(Arc::new(MemoryBossStore::default()));
    let sessions = InMemorySessionStore::new();
    let main = main_of(&bosses, &sessions).await;
    let store = bosses.store.as_ref();
    let session = Uuid::new_v4();
    let now = Utc::now();
    let goal = store
        .add_item(&WorkItem {
            kind: ItemKind::Goal,
            title: "Billing export".into(),
            holder: Holder::Session(session),
            ..work::blank(Uuid::new_v4(), main.id, now, now)
        })
        .await
        .unwrap();
    let channel = legacy(&bosses, &sessions, &main, Some(&goal), "billing").await;
    let thread = store
        .ensure_child(Uuid::new_v4(), &main, None, "row-1")
        .await
        .unwrap();
    let acting = |abouts: Vec<String>| async move {
        let abouts: Vec<&str> = abouts.iter().map(String::as_str).collect();
        acting_on(store, main.id, &abouts).await.unwrap()
    };

    assert_eq!(acting(vec![format!("session:{session}")]).await, channel.id);
    assert_eq!(
        acting(vec![format!("session:mac-mini/{session}")]).await,
        channel.id,
        "a session on a machine is named by its machine too"
    );
    assert_eq!(acting(vec![format!("item:{}", goal.id)]).await, channel.id);
    assert_eq!(
        acting(vec![format!("session:{}", Uuid::new_v4())]).await,
        main.id
    );
    assert_eq!(acting(vec!["card:1".into()]).await, main.id);

    let ask = Uuid::new_v4();
    asked(store, &main, ask).await.unwrap();
    assert_eq!(
        acting(vec![ask_key(ask)]).await,
        main.id,
        "main's own asks are main's"
    );
    asked(store, &thread, ask).await.unwrap();
    assert_eq!(
        acting(vec![ask_key(ask), format!("session:{session}")]).await,
        thread.id,
        "the answer goes to the one that asked, before what it is about"
    );

    let routed = routed(
        store,
        NewNotice {
            conversation: main.id,
            kind: NoticeKind::TurnEnd,
            source: "desk".into(),
            about: Some(format!("session:{session}")),
            dedupe: "t1".into(),
            text: "It finished.".into(),
            at: now,
            digest: None,
        },
    )
    .await;
    assert_eq!(routed.conversation, channel.id);
}

#[tokio::test]
async fn what_main_must_act_on_wakes_it_once_and_closed_work_marks_its_channel_done() {
    let bosses = Bosses::local(Arc::new(MemoryBossStore::default()));
    let sessions = InMemorySessionStore::new();
    let main = main_of(&bosses, &sessions).await;
    let store = bosses.store.as_ref();
    let now = Utc::now();
    let goal = store
        .add_item(&WorkItem {
            title: "Billing export".into(),
            ..work::blank(Uuid::new_v4(), main.id, now, now)
        })
        .await
        .unwrap();
    let channel = legacy(&bosses, &sessions, &main, Some(&goal), "billing").await;

    let important = async || -> Vec<Notice> {
        store
            .pending(main.id, 10)
            .await
            .unwrap()
            .into_iter()
            .filter(|n| crate::boss::dm::weight(n) == Weight::Important)
            .collect()
    };
    tell_main(&bosses, &main, Event::Needs, "a", "Ship it?")
        .await
        .unwrap();
    assert!(important().await.is_empty(), "main tells itself nothing");
    for _ in 0..2 {
        tell_main(
            &bosses,
            &channel,
            Event::Needs,
            "a",
            "Ship it?\nIt is ready.",
        )
        .await
        .unwrap();
    }
    let told = important().await;
    assert_eq!(told.len(), 1, "told once");
    assert_eq!(
        (
            told[0].notice.kind,
            told[0].state,
            told[0].notice.about.clone()
        ),
        (
            NoticeKind::Channel,
            NoticeState::Pending,
            Some(about(channel.id))
        )
    );
    assert!(
        told[0]
            .notice
            .text
            .starts_with("#Billing export, beside you, asked the person:"),
        "{}",
        told[0].notice.text
    );
    assert!(
        !told[0].notice.text.contains("It is ready."),
        "its first line"
    );

    settle(&bosses, &channel).await.unwrap();
    assert_eq!(
        store.children(main.id, false).await.unwrap()[0]
            .child
            .as_ref()
            .map(|c| c.state),
        Some(ChannelState::Open),
        "open while its work is"
    );
    store
        .save_item(&WorkItem {
            state: ItemState::Done,
            ..store.item(goal.id).await.unwrap().unwrap()
        })
        .await
        .unwrap();
    settle(&bosses, &channel).await.unwrap();
    let done = store.conversation(channel.id).await.unwrap().unwrap();
    assert_eq!(done.child.map(|c| c.state), Some(ChannelState::Done));
    assert!(
        store
            .pending(main.id, 10)
            .await
            .unwrap()
            .iter()
            .any(|n| n.notice.text.contains("closed its work")),
        "main told its work closed"
    );
}

#[tokio::test]
async fn a_thread_never_tells_or_wakes_main() {
    let bosses = Bosses::local(Arc::new(MemoryBossStore::default()));
    let sessions = InMemorySessionStore::new();
    let main = main_of(&bosses, &sessions).await;
    let store = bosses.store.as_ref();
    let thread = store
        .ensure_child(Uuid::new_v4(), &main, None, "row-1")
        .await
        .unwrap();
    let mut kicks = bosses.bus.kicks().await.unwrap();

    let ask = Uuid::new_v4();
    asked(bosses.store.as_ref(), &thread, ask).await.unwrap();
    for event in [Event::Told, Event::Failing] {
        tell_main(&bosses, &thread, event, "t", "It broke.")
            .await
            .unwrap();
    }

    assert_eq!(
        acting_on(store, main.id, &[ask_key(ask).as_str()])
            .await
            .unwrap(),
        thread.id,
        "its answer still goes to it"
    );
    assert_eq!(store.pending(main.id, 10).await.unwrap(), Vec::new());
    assert_eq!(
        futures::FutureExt::now_or_never(futures::StreamExt::next(&mut kicks)),
        None,
        "main isn't woken"
    );
}

#[tokio::test]
async fn a_channel_wakes_main_only_for_what_needs_it() {
    let bosses = Bosses::local(Arc::new(MemoryBossStore::default()));
    let sessions = InMemorySessionStore::new();
    let main = main_of(&bosses, &sessions).await;
    let store = bosses.store.as_ref();
    let now = Utc::now();
    let goal = store
        .add_item(&WorkItem {
            title: "Billing export".into(),
            holder: Holder::Session(Uuid::new_v4()),
            ..work::blank(Uuid::new_v4(), main.id, now, now)
        })
        .await
        .unwrap();
    let channel = legacy(&bosses, &sessions, &main, Some(&goal), "billing").await;
    let mut kicks = bosses.bus.kicks().await.unwrap();
    let woken =
        |kicks: &mut _| futures::FutureExt::now_or_never(futures::StreamExt::next(kicks)).is_some();

    for (n, event) in [Event::Told, Event::Notes].into_iter().enumerate() {
        tell_main(
            &bosses,
            &channel,
            event,
            &n.to_string(),
            "The export shipped.",
        )
        .await
        .unwrap();
        assert!(!woken(&mut kicks), "{event:?} rides along");
    }
    tell_main(&bosses, &channel, Event::Needs, "q", "Which region?")
        .await
        .unwrap();
    assert!(woken(&mut kicks), "a question for the person wakes main");
    assert_eq!(
        store.pending(main.id, 10).await.unwrap().len(),
        3,
        "both lines and its question wait in main"
    );
}

#[tokio::test]
async fn a_closed_channel_hands_its_work_back_and_its_notices_go_to_main() {
    let bosses = Bosses::local(Arc::new(MemoryBossStore::default()));
    let sessions = InMemorySessionStore::new();
    let main = main_of(&bosses, &sessions).await;
    let store = bosses.store.as_ref();
    let session = Uuid::new_v4();
    let started = Uuid::new_v4();
    let now = Utc::now();
    let goal = store
        .add_item(&WorkItem {
            title: "Billing export".into(),
            holder: Holder::Session(session),
            ..work::blank(Uuid::new_v4(), main.id, now, now)
        })
        .await
        .unwrap();
    let channel = legacy(&bosses, &sessions, &main, Some(&goal), "billing").await;
    store
        .charge(&started.to_string(), channel.id, main.id)
        .await
        .unwrap();
    let acting = async |session: Uuid| {
        acting_on(store, main.id, &[format!("session:{session}").as_str()])
            .await
            .unwrap()
    };
    assert_eq!(acting(started).await, channel.id);

    store
        .save_item(&WorkItem {
            state: ItemState::Done,
            ..store.item(goal.id).await.unwrap().unwrap()
        })
        .await
        .unwrap();
    settle(&bosses, &main).await.unwrap();

    assert_eq!(store.item(goal.id).await.unwrap().unwrap().held_by, None);
    assert_eq!(
        store
            .charged_to(&session.to_string())
            .await
            .unwrap()
            .map(|c| c.conversation),
        Some(main.id),
        "its work's session is main's again"
    );
    assert_eq!(
        acting(started).await,
        main.id,
        "what a done channel was charged with is told to main"
    );
    assert!(
        store
            .pending(main.id, 10)
            .await
            .unwrap()
            .iter()
            .all(|n| !n.notice.text.contains("closed its work")),
        "main closed it itself"
    );
}

#[tokio::test]
async fn what_a_channel_says_is_a_line_in_main_folded_and_as_the_settings_let_it() {
    use chrono::TimeZone;
    use workforce_common::oversight::{Cadence, Pointers};
    use workforce_desk::update_cadence::Saying;
    use workforce_desk::update_write::EventKind;

    let bosses = Bosses::local(Arc::new(MemoryBossStore::default()));
    let sessions = InMemorySessionStore::new();
    let main = main_of(&bosses, &sessions).await;
    let store = bosses.store.as_ref();
    let now = Utc::now();
    let goal = store
        .add_item(&WorkItem {
            title: "Billing export".into(),
            ..work::blank(Uuid::new_v4(), main.id, now, now)
        })
        .await
        .unwrap();
    let channel = legacy(&bosses, &sessions, &main, Some(&goal), "billing").await;
    let outbox = crate::desk_surface::Outbox {
        agent_id: "desk",
        sessions: &sessions,
    };
    let noon = (
        Utc.with_ymd_and_hms(2026, 12, 19, 12, 0, 0).unwrap(),
        chrono_tz::UTC,
    );
    let said = |event, key, text, saying| Said {
        event,
        key,
        text,
        saying,
        card: None,
    };
    let pointers = || -> Vec<SessionMessage> {
        sessions
            .get(&main.id.to_string())
            .unwrap()
            .unwrap()
            .messages
            .into_iter()
            .filter(|m| m.desk.as_ref().is_some_and(|d| d.pointer.is_some()))
            .collect()
    };
    let balanced = Cadence::default();

    let card = Uuid::new_v4();
    let asked = Said {
        card: Some(card),
        ..said(
            Event::Needs,
            "a",
            "Ship it?\nIt is ready.",
            Saying::NeedsYou,
        )
    };
    let mut kept = Vec::new();
    for _ in 0..2 {
        kept.push(
            point(store, outbox, &channel, &asked, &balanced, noon)
                .await
                .unwrap(),
        );
    }
    assert_eq!(
        kept,
        [
            Some("#Billing export · needs you: Ship it?".to_string()),
            None
        ],
        "said once to be posted elsewhere too"
    );
    let lines = pointers();
    assert_eq!(lines.len(), 1, "one line, however often it is said");
    assert_eq!(lines[0].content, "#Billing export · needs you: Ship it?");
    assert_eq!(
        lines[0].desk.as_ref().and_then(|d| d.notify),
        Some(false),
        "a pointer never notifies by itself"
    );
    let pointer_of = |m: &SessionMessage| m.desk.as_ref().and_then(|d| d.pointer.clone());
    assert_eq!(
        pointer_of(&lines[0]).and_then(|p| p.item_id),
        Some(card),
        "a needs-you line carries its card's buttons"
    );

    let failed = said(
        Event::Told,
        "t1",
        "The export failed.",
        Saying::Report(EventKind::Problem),
    );
    for _ in 0..2 {
        let folds = point(store, outbox, &channel, &failed, &balanced, noon)
            .await
            .unwrap();
        assert_eq!(folds, None, "a fold is no line of its own");
    }
    let lines = pointers();
    assert_eq!(lines.len(), 1, "one after another, they fold");
    assert_eq!(
        pointer_of(&lines[0]).and_then(|p| p.item_id),
        None,
        "folded past the question, the line carries no buttons"
    );
    assert_eq!(
        lines[0].content,
        "#Billing export · 2 updates · last: The export failed."
    );
    assert_eq!(
        lines[0]
            .desk
            .as_ref()
            .unwrap()
            .pointer
            .as_ref()
            .unwrap()
            .updates,
        2
    );

    let finished = said(
        Event::Told,
        "t2",
        "Merged.",
        Saying::Report(EventKind::Finished),
    );
    point(store, outbox, &channel, &finished, &balanced, noon)
        .await
        .unwrap();
    assert_eq!(
        pointers()[0]
            .desk
            .as_ref()
            .unwrap()
            .pointer
            .as_ref()
            .unwrap()
            .updates,
        2,
        "what the settings hold for the roundup the roundup tells"
    );

    let needs_only = Cadence {
        pointers: Pointers::Needs,
        ..balanced
    };
    let problem = said(
        Event::Told,
        "t3",
        "Stuck.",
        Saying::Report(EventKind::Problem),
    );
    point(store, outbox, &channel, &problem, &needs_only, noon)
        .await
        .unwrap();
    assert_eq!(
        pointers()[0]
            .desk
            .as_ref()
            .unwrap()
            .pointer
            .as_ref()
            .unwrap()
            .updates,
        2
    );
    let off = Cadence {
        pointers: Pointers::Off,
        ..balanced
    };
    let again = said(Event::Needs, "b", "And this?", Saying::NeedsYou);
    point(store, outbox, &channel, &again, &off, noon)
        .await
        .unwrap();
    assert_eq!(
        pointers()[0]
            .desk
            .as_ref()
            .unwrap()
            .pointer
            .as_ref()
            .unwrap()
            .updates,
        2
    );

    point(store, outbox, &main, &again, &balanced, noon)
        .await
        .unwrap();
    assert_eq!(pointers().len(), 1, "main points to none of its own");
    let thread = store
        .ensure_child(Uuid::new_v4(), &main, None, "row-1")
        .await
        .unwrap();
    point(store, outbox, &thread, &again, &balanced, noon)
        .await
        .unwrap();
    assert_eq!(
        pointers().len(),
        1,
        "a thread, the person's own place, is pointed to by none"
    );
}

#[tokio::test]
async fn a_person_s_own_main_keeps_a_watch_whatever_their_desk_says_and_a_group_s_none() {
    let bosses = Bosses::local(Arc::new(MemoryBossStore::default()));
    let sessions = InMemorySessionStore::new();
    let main = main_of(&bosses, &sessions).await;
    let group = Conversation {
        key: BossKey {
            scope: "team-billing".into(),
            ..main.key.clone()
        },
        ..main.clone()
    };
    assert!(keeps_watch(&main));
    assert!(!keeps_watch(&group), "a group's keeps none");
    let watch = keep_watch(&bosses, &sessions, &main).await.unwrap();
    assert!(!keeps_watch(&watch), "a child keeps none");
    assert_eq!(
        kept_watch(&bosses, &sessions, &main).await.unwrap().id,
        watch.id,
        "the one it has"
    );
}

/// A child's turn none of the person's words started is pushed to their
/// links, naming its thread; a turn of their words, or of main, is not.
#[tokio::test]
async fn a_channel_turning_by_itself_is_pushed_to_its_person_alone() {
    let mut pushed = crate::session_push::subscribe_for_tests();
    let bosses = Bosses::local(Arc::new(MemoryBossStore::default()));
    let sessions = InMemorySessionStore::new();
    let main = main_of(&bosses, &sessions).await;
    let store = bosses.store.as_ref();
    let now = Utc::now();
    let goal = store
        .add_item(&WorkItem {
            kind: ItemKind::Goal,
            title: "Billing export".into(),
            ..work::blank(Uuid::new_v4(), main.id, now, now)
        })
        .await
        .unwrap();
    let anchor = Uuid::new_v4().to_string();
    let channel = legacy(&bosses, &sessions, &main, Some(&goal), &anchor).await;
    let notice = |kind: NoticeKind, dedupe: &str| {
        let new = NewNotice {
            conversation: channel.id,
            kind,
            source: "desk".into(),
            about: None,
            dedupe: dedupe.into(),
            text: "It finished.".into(),
            at: now,
            digest: None,
        };
        async move {
            store.record(&new).await.unwrap();
            store
                .noticed(new.conversation, &new.dedupe)
                .await
                .unwrap()
                .unwrap()
        }
    };
    let ended = notice(NoticeKind::TurnEnd, "t1").await;
    let said = notice(NoticeKind::Person, "p1").await;
    let thread = dm_thread_channel(&channel.child.as_ref().unwrap().anchor);
    let turns = |message: &BroadcastMessage| {
        message.msg_type == "channels_changed" && message.content == thread
    };

    turning(&main, std::slice::from_ref(&ended)).await;
    turning(&channel, &[ended.clone(), said]).await;
    turning(&channel, &[ended]).await;
    let message = loop {
        let message = pushed.recv().await.unwrap();
        if turns(&message) {
            break message;
        }
    };
    assert_eq!(
        (
            message.target_identity.as_deref(),
            message.agent_id.as_deref()
        ),
        (Some("kingsley"), Some("desk"))
    );
    while let Ok(message) = pushed.try_recv() {
        assert!(!turns(&message), "pushed once: {message:?}");
    }
}

/// A child's turn ending is pushed whoever started it, so its thread's
/// replies and mark are read again.
#[tokio::test]
async fn a_childs_turn_ending_is_pushed_to_its_person() {
    let mut pushed = crate::session_push::subscribe_for_tests();
    let bosses = Bosses::local(Arc::new(MemoryBossStore::default()));
    let sessions = InMemorySessionStore::new();
    let main = main_of(&bosses, &sessions).await;
    let now = Utc::now();
    let goal = bosses
        .store
        .add_item(&WorkItem {
            kind: ItemKind::Goal,
            title: "Billing export".into(),
            ..work::blank(Uuid::new_v4(), main.id, now, now)
        })
        .await
        .unwrap();
    let row = Uuid::new_v4().to_string();
    let channel = bosses
        .store
        .ensure_child(Uuid::new_v4(), &main, Some(goal.id), &row)
        .await
        .unwrap();
    let thread = dm_thread_channel(&row);
    changed(&main).await;
    changed(&channel).await;
    let message = loop {
        let message = pushed.recv().await.unwrap();
        if message.msg_type == "channels_changed" && message.content == thread {
            break message;
        }
    };
    assert_eq!(
        message.target_identity.as_deref(),
        Some(main.key.person.as_str())
    );
}

#[tokio::test]
async fn watch_stands_beside_main_on_no_row_hears_what_no_channel_holds_and_is_kept_up() {
    let bosses = Bosses::local(Arc::new(MemoryBossStore::default()));
    let sessions = InMemorySessionStore::new();
    let main = main_of(&bosses, &sessions).await;
    let store = bosses.store.as_ref();
    let now = Utc::now();
    let held = Uuid::new_v4();
    let goal = store
        .add_item(&WorkItem {
            title: "Billing export".into(),
            holder: Holder::Session(held),
            ..work::blank(Uuid::new_v4(), main.id, now, now)
        })
        .await
        .unwrap();
    let channel = legacy(&bosses, &sessions, &main, Some(&goal), "billing").await;
    let watches = || async {
        store
            .children(main.id, true)
            .await
            .unwrap()
            .into_iter()
            .filter(|c| c.child.as_ref().is_some_and(|k| k.watch))
            .collect::<Vec<Conversation>>()
    };
    assert!(watches().await.is_empty());
    for _ in 0..2 {
        kept_up(&bosses, &sessions, &main).await.unwrap();
    }
    let [watch] = watches().await.try_into().unwrap();
    let k = watch.child.clone().unwrap();
    assert!(!k.is_thread());
    assert_eq!((k.parent, k.item), (main.id, None));
    assert_eq!(named(store, &watch).await.unwrap(), "Watch");
    let its = Some(watch.id.to_string());
    assert!(
        sessions
            .get(&main.id.to_string())
            .unwrap()
            .unwrap()
            .messages
            .iter()
            .all(|m| m.id != k.anchor && m.desk.as_ref().and_then(|d| d.channel.clone()) != its),
        "no row for it in main's DM, so no list shows its thread"
    );

    for n in 0..MAX_OPEN - 1 {
        let item = store
            .add_item(&WorkItem {
                title: format!("Work {n}"),
                ..work::blank(Uuid::new_v4(), main.id, now, now)
            })
            .await
            .unwrap();
        legacy(&bosses, &sessions, &main, Some(&item), &format!("work-{n}")).await;
    }
    assert!(
        !room(store, &main).await.unwrap(),
        "Watch takes no channel's room"
    );

    let told = |session: Uuid| NewNotice {
        conversation: main.id,
        kind: NoticeKind::TurnEnd,
        source: "desk".into(),
        about: Some(format!("session:{session}")),
        dedupe: format!("t:{session}"),
        text: "It finished.".into(),
        at: now,
        digest: None,
    };
    let loose = Uuid::new_v4();
    assert_eq!(routed(store, told(loose)).await.conversation, watch.id);
    assert_eq!(
        routed(store, told(held)).await.conversation,
        channel.id,
        "a channel's session is its own"
    );
    for about in ["card:1".to_string(), format!("session:{loose}")] {
        let theirs = NewNotice {
            kind: NoticeKind::PersonElsewhere,
            about: Some(about),
            ..told(loose)
        };
        assert_eq!(
            routed(store, theirs).await.conversation,
            main.id,
            "the person's words are main's, whatever session they are about"
        );
    }
    let ticket = NewNotice {
        about: Some("ticket:DW-1".into()),
        ..told(loose)
    };
    let had = NewNotice {
        dedupe: "t:had".into(),
        ..ticket.clone()
    };
    assert_eq!(
        routed(store, ticket).await.conversation,
        watch.id,
        "what none acts on of Watch's lane is Watch's"
    );
    store.record(&had).await.unwrap().unwrap();
    assert_eq!(
        routed(store, had).await.conversation,
        main.id,
        "what main has already is main's, kept once"
    );
    let driven = Uuid::new_v4();
    store
        .charge(&driven.to_string(), watch.id, main.id)
        .await
        .unwrap();
    assert_eq!(routed(store, told(driven)).await.conversation, watch.id);
    let theirs = NewNotice {
        kind: NoticeKind::PersonElsewhere,
        ..told(driven)
    };
    assert_eq!(
        routed(store, theirs).await.conversation,
        main.id,
        "the person's words in a session Watch drives are main's"
    );
    let item = Uuid::new_v4();
    asked(store, &watch, item).await.unwrap();
    let answer = NewNotice {
        kind: NoticeKind::Person,
        about: Some(ask_key(item)),
        ..told(driven)
    };
    assert_eq!(
        routed(store, answer).await.conversation,
        watch.id,
        "their answer to what Watch asked is Watch's"
    );
    assert!(
        !k.hears_the_person(),
        "Desk lists no thread of Watch's, and words there are main's"
    );
    assert_eq!(
        session_held(store, &watch, &loose.to_string())
            .await
            .unwrap(),
        None,
        "Watch acts on a session no channel holds"
    );

    store
        .pause(watch.id, PauseWhy::Channels, None)
        .await
        .unwrap();
    assert_eq!(
        routed(store, told(loose)).await.conversation,
        main.id,
        "paused with channels off by an earlier build, it hears nothing"
    );
    kept_up(&bosses, &sessions, &main).await.unwrap();
    assert_eq!(
        store.conversation(watch.id).await.unwrap().unwrap().pause,
        None,
        "an earlier build's pause is lifted, shown or not"
    );
    assert_eq!(routed(store, told(loose)).await.conversation, watch.id);

    store
        .set_channel_state(watch.id, ChannelState::Done)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(routed(store, told(loose)).await.conversation, main.id);
    kept_up(&bosses, &sessions, &main).await.unwrap();
    let [again] = watches().await.try_into().unwrap();
    assert_eq!(again.id, watch.id, "the same Watch, opened again");
    assert_eq!(again.child.map(|k| k.state), Some(ChannelState::Open));
    assert_eq!(routed(store, told(loose)).await.conversation, watch.id);
}

/// DW-1302 §3.2: what Watch would tell main is its own lane, so it would
/// only come back to it: main hears from it only the person's words it
/// can't answer, and from a thread nothing.
#[tokio::test]
async fn watch_tells_main_only_the_person_s_words_and_a_thread_nothing() {
    let bosses = Bosses::local(Arc::new(MemoryBossStore::default()));
    let sessions = InMemorySessionStore::new();
    let main = main_of(&bosses, &sessions).await;
    let store = bosses.store.as_ref();
    let watch = keep_watch(&bosses, &sessions, &main).await.unwrap();
    assert_eq!(
        keep_watch(&bosses, &sessions, &main).await.unwrap().id,
        watch.id,
        "made once"
    );
    let side = legacy(&bosses, &sessions, &main, None, "row-9").await;
    tell_main(&bosses, &side, Event::Needs, "a", "Ship it?")
        .await
        .unwrap();
    for (event, key) in [
        (Event::Blocked, "b"),
        (Event::Needs, "c"),
        (Event::Says, "d"),
        (Event::Failing, "e"),
    ] {
        tell_main(&bosses, &watch, event, key, "CI is down")
            .await
            .unwrap();
    }
    tell_main(&bosses, &watch, Event::Wrote, "dm:m1", "Is the deploy out?")
        .await
        .unwrap();
    let said: Vec<String> = store
        .pending(main.id, 50)
        .await
        .unwrap()
        .into_iter()
        .filter(|n| n.notice.kind == NoticeKind::Channel)
        .map(|n| n.notice.text)
        .collect();
    let [said] = said.try_into().unwrap();
    assert!(said.contains("Is the deploy out?"), "{said}");
}

/// DW-1302 §3.2: Watch acts on what main holds, as main's own lane is
/// handed to it, but not on what a helper holds; and what was handed to it
/// is still found as main's.
#[tokio::test]
async fn watch_acts_on_main_s_work_and_what_main_was_told_is_found_once_handed() {
    let bosses = Bosses::local(Arc::new(MemoryBossStore::default()));
    let sessions = InMemorySessionStore::new();
    let main = main_of(&bosses, &sessions).await;
    let store = bosses.store.as_ref();
    let now = Utc::now();
    let watch = keep_watch(&bosses, &sessions, &main).await.unwrap();
    let mains = store
        .add_item(&work::blank(Uuid::new_v4(), main.id, now, now))
        .await
        .unwrap();
    assert_eq!(item_held(store, &watch, &mains).await.unwrap(), None);
    let ask = store
        .add_item(&WorkItem {
            title: "Docs".into(),
            ..work::blank(Uuid::new_v4(), main.id, now, now)
        })
        .await
        .unwrap();
    let helper = store
        .ensure_helper(Uuid::new_v4(), &main, ask.id, "row-h")
        .await
        .unwrap();
    assert!(store.hand(ask.id, helper.id).await.unwrap());
    let held = store.item(ask.id).await.unwrap().unwrap();
    assert_eq!(
        item_held(store, &watch, &held).await.unwrap(),
        Some(format!(
            "Not changed: {} acts on “Docs”; {LEAVE_IT}",
            name_of(store, helper.id).await.unwrap()
        ))
    );

    let plan = NewNotice {
        conversation: main.id,
        kind: NoticeKind::Plan,
        source: "desk".into(),
        about: Some("plan:1".into()),
        dedupe: "plan:1:settled".into(),
        text: "Every ticket is settled.".into(),
        at: now,
        digest: None,
    };
    store.record(&plan).await.unwrap().unwrap();
    assert_eq!(store.hand_to_watch(main.id, watch.id).await.unwrap(), 1);
    let found = noticed(store, main.id, &plan.dedupe)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(found.notice.conversation, watch.id);
    assert_eq!(noticed(store, main.id, "plan:2").await.unwrap(), None);
}

#[tokio::test]
async fn an_ended_helper_passes_main_a_question_unless_it_was_looked_past() {
    let bosses = Bosses::local(Arc::new(MemoryBossStore::default()));
    let sessions = InMemorySessionStore::new();
    let main = main_of(&bosses, &sessions).await;
    let store = bosses.store.as_ref();
    let helper = store
        .ensure_helper(Uuid::new_v4(), &main, Uuid::new_v4(), "row-1")
        .await
        .unwrap();
    let session = Uuid::new_v4();
    let asked = |dedupe: &str| NewNotice {
        conversation: helper.id,
        kind: NoticeKind::Asked,
        source: "desk".into(),
        about: Some(format!("session:{session}")),
        dedupe: dedupe.into(),
        text: "Which table first?".into(),
        at: Utc::now(),
        digest: None,
    };
    let (past, open) = (
        asked(&format!("asked:{session}:0")),
        asked(&format!("asked:{session}:1")),
    );
    let looked = store.record(&past).await.unwrap().unwrap();
    store.record(&open).await.unwrap().unwrap();
    assert!(store.mark_waited(helper.id, looked).await.unwrap());

    let told = left_for_main(store, &helper, false).await.unwrap();
    let left = |n: Option<Notice>| told(&n.unwrap());
    assert_eq!(
        left(store.noticed(helper.id, &past.dedupe).await.unwrap()),
        None,
        "a question already looked past is held back"
    );
    assert_eq!(
        left(store.noticed(helper.id, &open.dedupe).await.unwrap()),
        Some(NewNotice {
            conversation: main.id,
            ..open.clone()
        }),
        "an open one reaches main as it came, under its own key"
    );
}

/// Words the person wrote to a helper that ends before it heard them, or
/// had ended when they came, reach main with the ask main answers by name.
#[tokio::test]
async fn words_written_to_an_ended_helper_reach_main_as_an_ask_it_names() {
    let bosses = Bosses::local(Arc::new(MemoryBossStore::default()));
    let sessions = InMemorySessionStore::new();
    let main = main_of(&bosses, &sessions).await;
    let store = bosses.store.as_ref();
    let helper = store
        .ensure_helper(Uuid::new_v4(), &main, Uuid::new_v4(), "row-1")
        .await
        .unwrap();
    let wrote = |dedupe: &str, text: &str| NewNotice {
        conversation: helper.id,
        kind: NoticeKind::Person,
        source: "desk".into(),
        about: None,
        dedupe: dedupe.into(),
        text: text.into(),
        at: Utc::now(),
        digest: None,
    };
    let before = wrote("dm:m-1", "And the archive too.");
    store.record(&before).await.unwrap().unwrap();
    assert!(crate::boss::helpers::ended(&bosses, &helper).await.unwrap());
    let ended = store.conversation(helper.id).await.unwrap().unwrap();
    let after = wrote("dm:m-2", "And the backups.");
    for _ in 0..2 {
        wrote_to_main(&bosses, &ended, &after, &after.text)
            .await
            .unwrap();
    }

    let told = store.pending(main.id, 10).await.unwrap();
    assert_eq!(told.len(), 2, "each once: {told:?}");
    for (told, words) in told.iter().zip([&before, &after]) {
        let ask = store
            .item(asks::ask_id(helper.id, &words.dedupe))
            .await
            .unwrap()
            .expect("an ask on main's list");
        assert_eq!((ask.conversation, ask.held_by), (main.id, None));
        assert_eq!((ask.state, &ask.title), (ItemState::Open, &words.text));
        let said = &told.notice.text;
        assert!(said.contains(&words.text), "{said}");
        assert!(said.contains(&work::handle(ask.id)), "{said}");
    }
}

async fn back_in_main(store: &dyn BossStore, main: Uuid) -> Vec<Notice> {
    store
        .pending(main, 50)
        .await
        .unwrap()
        .into_iter()
        .filter(|n| n.notice.dedupe.starts_with(CAME_BACK))
        .collect()
}

async fn retired_ids(bosses: &Bosses, main: Uuid) -> Vec<Uuid> {
    retire(bosses, main)
        .await
        .unwrap()
        .iter()
        .map(|c| c.id)
        .collect()
}

/// A helper an earlier build ended that still holds a question a turn took
/// and left unanswered is ended again as its family is kept up: its family
/// is asked it, by Watch, whose lane it is (DW-1302 §3).
#[tokio::test]
async fn a_question_an_ended_helper_held_is_asked_of_main_as_its_family_is_kept_up() {
    let bosses = Bosses::local(Arc::new(MemoryBossStore::default()));
    let sessions = InMemorySessionStore::new();
    let main = main_of(&bosses, &sessions).await;
    let store = bosses.store.as_ref();
    let now = Utc::now();
    let ask = store
        .add_item(&work::blank(Uuid::new_v4(), main.id, now, now))
        .await
        .unwrap();
    let helper = store
        .ensure_helper(Uuid::new_v4(), &main, ask.id, "row-h")
        .await
        .unwrap();
    let dedupe = format!("asked:{}", Uuid::new_v4());
    let asked = store
        .record(&NewNotice {
            conversation: helper.id,
            kind: NoticeKind::Asked,
            source: "desk".into(),
            about: None,
            dedupe: dedupe.clone(),
            text: "Which branch?".into(),
            at: now,
            digest: None,
        })
        .await
        .unwrap()
        .unwrap();
    store.give(helper.id, &[asked], "turn-1").await.unwrap();
    store.settle(helper.id, "turn-1").await.unwrap();
    store
        .set_channel_state(helper.id, ChannelState::Archived)
        .await
        .unwrap()
        .unwrap();

    kept_up(&bosses, &sessions, &main).await.unwrap();
    let watch = watching(store, main.id).await.unwrap().unwrap();
    let moved: Vec<String> = store
        .open_asks(watch.id, 10)
        .await
        .unwrap()
        .into_iter()
        .map(|n| n.notice.dedupe)
        .collect();
    assert_eq!(moved, [dedupe], "Watch is asked it");
    assert_eq!(store.open_asks(main.id, 10).await.unwrap(), Vec::new());
    assert_eq!(store.open_asks(helper.id, 10).await.unwrap(), Vec::new());
    assert_eq!(
        store.helpers_left(main.id, now).await.unwrap(),
        Vec::new(),
        "and it is ended once"
    );
}

/// A question a replica claimed to give the person as the channel it was
/// asked in is retired is left to it, never asked of main as well, and
/// the channel is not due again while that claim holds.
#[tokio::test]
async fn a_question_a_replica_gives_the_person_is_left_to_it_as_its_channel_retires() {
    let bosses = Bosses::local(Arc::new(MemoryBossStore::default()));
    let sessions = InMemorySessionStore::new();
    let main = main_of(&bosses, &sessions).await;
    let store = bosses.store.as_ref();
    let channel = legacy(&bosses, &sessions, &main, None, "row-1").await;
    let asked = store
        .record(&NewNotice {
            conversation: channel.id,
            kind: NoticeKind::Asked,
            source: "desk".into(),
            about: None,
            dedupe: format!("asked:{}", Uuid::new_v4()),
            text: "Which branch?".into(),
            at: Utc::now(),
            digest: None,
        })
        .await
        .unwrap()
        .unwrap();
    assert!(store
        .claim_ask(channel.id, asked, Utc::now())
        .await
        .unwrap());

    assert_eq!(retired_ids(&bosses, main.id).await, [channel.id]);
    assert_eq!(
        store.open_asks(main.id, 10).await.unwrap(),
        Vec::new(),
        "main isn't asked it"
    );
    let left = store.open_asks(channel.id, 10).await.unwrap();
    assert_eq!(
        left.iter().map(|n| n.seq).collect::<Vec<_>>(),
        [asked],
        "never looked past"
    );
    assert_eq!(retired_ids(&bosses, main.id).await, Vec::<Uuid>::new());
}

/// A stopped channel and a running one retired together: the work the
/// person stopped comes back apart, waiting on them, and main is asked to
/// carry on only the rest.
#[tokio::test]
async fn work_a_stopped_channel_held_comes_back_waiting_on_the_person() {
    let bosses = Bosses::local(Arc::new(MemoryBossStore::default()));
    let sessions = InMemorySessionStore::new();
    let main = main_of(&bosses, &sessions).await;
    let store = bosses.store.as_ref();
    let now = Utc::now();
    let work_of = |title: &str| WorkItem {
        title: title.into(),
        ..work::blank(Uuid::new_v4(), main.id, now, now)
    };
    let running = store.add_item(&work_of("Billing export")).await.unwrap();
    let stopped = store.add_item(&work_of("Invoice mail")).await.unwrap();
    legacy(&bosses, &sessions, &main, Some(&running), "row-1").await;
    let held = legacy(&bosses, &sessions, &main, Some(&stopped), "row-2").await;
    store.pause(held.id, PauseWhy::Stop, None).await.unwrap();

    assert_eq!(retired_ids(&bosses, main.id).await.len(), 2);
    let [told] = back_in_main(store, main.id).await.try_into().unwrap();
    let (carry, left) = told.notice.text.split_once(STOPPED_SAID).unwrap();
    assert!(carry.contains("Billing export"), "{carry}");
    assert!(!carry.contains("Invoice mail"), "never carried on: {carry}");
    assert!(left.contains("Invoice mail"), "{left}");
    let now_stopped = store.item(stopped.id).await.unwrap().unwrap();
    assert_eq!(
        (now_stopped.state, now_stopped.waits_on.as_deref()),
        (ItemState::Waiting, Some(STOPPED_WAITS_ON)),
        "left waiting on the person"
    );
    assert_eq!(
        store.item(running.id).await.unwrap().unwrap().state,
        ItemState::Open
    );
}

#[tokio::test]
async fn retiring_twice_retires_each_child_once_and_wakes_main_once_with_the_work_that_came_back() {
    let bosses = Bosses::local(Arc::new(MemoryBossStore::default()));
    let sessions = InMemorySessionStore::new();
    let main = main_of(&bosses, &sessions).await;
    let store = bosses.store.as_ref();
    let now = Utc::now();
    let goal = store
        .add_item(&WorkItem {
            title: "Billing export".into(),
            ..work::blank(Uuid::new_v4(), main.id, now, now)
        })
        .await
        .unwrap();
    let channel = legacy(&bosses, &sessions, &main, Some(&goal), "billing").await;
    let side = legacy(&bosses, &sessions, &main, None, "row-9").await;
    let mut kicks = bosses.bus.kicks().await.unwrap();
    let woken =
        |kicks: &mut _| futures::FutureExt::now_or_never(futures::StreamExt::next(kicks)).is_some();

    let mut retired = retired_ids(&bosses, main.id).await;
    retired.sort();
    let mut both = [channel.id, side.id];
    both.sort();
    assert_eq!(retired, both);
    assert!(woken(&mut kicks), "main is woken");
    assert_eq!(
        retire(&bosses, main.id).await.unwrap(),
        Vec::new(),
        "retired already, nothing is retired again"
    );
    assert!(!woken(&mut kicks), "nor is main woken again");

    let [told] = back_in_main(store, main.id).await.try_into().unwrap();
    assert_eq!(told.notice.kind, NoticeKind::Channel);
    assert!(
        told.notice.text.starts_with("Work channels are retired"),
        "{}",
        told.notice.text
    );
    assert!(
        told.notice
            .text
            .contains(&format!("- {}: “Billing export”", work::handle(goal.id))),
        "{}",
        told.notice.text
    );
    assert!(wakes(&told.notice), "it wakes main");
}

#[tokio::test]
async fn retiring_hands_a_channels_work_and_sessions_back_to_main_and_leaves_helpers_and_watch_be()
{
    let bosses = Bosses::local(Arc::new(MemoryBossStore::default()));
    let sessions = InMemorySessionStore::new();
    let main = main_of(&bosses, &sessions).await;
    let store = bosses.store.as_ref();
    let (session, started) = (Uuid::new_v4(), Uuid::new_v4());
    let now = Utc::now();
    let goal = store
        .add_item(&WorkItem {
            title: "Billing export".into(),
            holder: Holder::Session(session),
            ..work::blank(Uuid::new_v4(), main.id, now, now)
        })
        .await
        .unwrap();
    let channel = legacy(&bosses, &sessions, &main, Some(&goal), "billing").await;
    store
        .charge(&started.to_string(), channel.id, main.id)
        .await
        .unwrap();
    let helper = store
        .ensure_helper(Uuid::new_v4(), &main, Uuid::new_v4(), "row-h")
        .await
        .unwrap();
    let watch = keep_watch(&bosses, &sessions, &main).await.unwrap();

    assert_eq!(retired_ids(&bosses, main.id).await, [channel.id]);
    let k = store
        .conversation(channel.id)
        .await
        .unwrap()
        .unwrap()
        .child
        .unwrap();
    assert_eq!(
        (k.state, k.item, k.retired_item),
        (ChannelState::Archived, None, Some(goal.id))
    );
    assert!(k.is_retired());
    assert_eq!(
        name_of(store, channel.id).await.unwrap(),
        "#Billing export",
        "named still by the work it was for"
    );
    assert_eq!(store.item(goal.id).await.unwrap().unwrap().held_by, None);
    for on in [session, started] {
        assert_eq!(
            store
                .charged_to(&on.to_string())
                .await
                .unwrap()
                .map(|c| c.conversation),
            Some(main.id),
            "its sessions are main's again"
        );
    }
    assert_eq!(
        acting_on(store, main.id, &[format!("item:{}", goal.id).as_str()])
            .await
            .unwrap(),
        main.id
    );
    for standing in [helper.id, watch.id] {
        let k = store
            .conversation(standing)
            .await
            .unwrap()
            .unwrap()
            .child
            .unwrap();
        assert_eq!(k.state, ChannelState::Open);
        assert!(!k.is_retired());
    }

    let taken = store
        .ensure_helper(Uuid::new_v4(), &main, goal.id, "row-x")
        .await
        .unwrap();
    assert!(
        taken
            .child
            .is_some_and(|k| k.helper && k.item == Some(goal.id)),
        "its work is free for a helper to take up"
    );
}

#[tokio::test]
async fn the_persons_words_left_for_a_retired_channel_reach_main_and_so_do_those_written_after() {
    let bosses = Bosses::local(Arc::new(MemoryBossStore::default()));
    let sessions = InMemorySessionStore::new();
    let main = main_of(&bosses, &sessions).await;
    let store = bosses.store.as_ref();
    let now = Utc::now();
    let goal = store
        .add_item(&WorkItem {
            title: "Billing export".into(),
            ..work::blank(Uuid::new_v4(), main.id, now, now)
        })
        .await
        .unwrap();
    let channel = legacy(&bosses, &sessions, &main, Some(&goal), "billing").await;
    let words = |dedupe: &str, text: &str| NewNotice {
        conversation: channel.id,
        kind: NoticeKind::Person,
        source: "desk".into(),
        about: None,
        dedupe: dedupe.into(),
        text: text.into(),
        at: now,
        digest: None,
    };
    let wrote = || async {
        store
            .pending(main.id, 50)
            .await
            .unwrap()
            .into_iter()
            .filter(|n| event_of(&n.notice.dedupe) == Some(Event::Wrote))
            .map(|n| n.notice.text)
            .collect::<Vec<String>>()
    };
    let long = format!(
        "Ship it tonight. {}",
        "Check every region first. ".repeat(100)
    );
    let attached = "They attached, for view_attachment to open with its id as `reference`, or its name where none is given: \"plan.pdf\" (application/pdf, id \"a1\").";
    store
        .record(&words("p1", &format!("{long}\n{attached}")))
        .await
        .unwrap()
        .unwrap();

    retire(&bosses, main.id).await.unwrap();
    let [told] = wrote().await.try_into().unwrap();
    assert!(told.contains("a retired channel"), "{told}");
    assert!(
        told.contains(long.trim_end()),
        "whole, past 2,000 characters: {told}"
    );
    assert!(
        told.contains("\"plan.pdf\""),
        "with what they attached: {told}"
    );
    let left = store.noticed(channel.id, "p1").await.unwrap().unwrap();
    assert_eq!(left.state, NoticeState::Done, "left done in the channel");

    store
        .record(&words("p2", "And for AT too."))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        retired_ids(&bosses, main.id).await,
        [channel.id],
        "what came for it since is passed on"
    );
    let told = wrote().await;
    assert_eq!(told.len(), 2);
    assert!(
        told.iter().any(|t| t.contains("And for AT too.")),
        "{told:?}"
    );
    assert_eq!(
        back_in_main(store, main.id).await.len(),
        1,
        "its work came back once"
    );
}

#[tokio::test]
async fn words_an_earlier_build_moved_to_a_channel_reach_main_when_it_is_retired() {
    let bosses = Bosses::local(Arc::new(MemoryBossStore::default()));
    let sessions = InMemorySessionStore::new();
    let main = main_of(&bosses, &sessions).await;
    let store = bosses.store.as_ref();
    let channel = legacy(&bosses, &sessions, &main, None, "row-9").await;
    let moved = NewNotice {
        conversation: channel.id,
        kind: NoticeKind::Handed,
        source: "hub".into(),
        about: Some(about(main.id)),
        dedupe: format!("{MOVED}m-1"),
        text: "The person wrote this in main, and it was moved here for you: Use the EU bucket."
            .into(),
        at: Utc::now(),
        digest: None,
    };
    store.record(&moved).await.unwrap().unwrap();

    assert_eq!(retired_ids(&bosses, main.id).await, [channel.id]);
    let wrote: Vec<String> = store
        .pending(main.id, 50)
        .await
        .unwrap()
        .into_iter()
        .filter(|n| event_of(&n.notice.dedupe) == Some(Event::Wrote))
        .map(|n| n.notice.text)
        .collect();
    assert_eq!(wrote.len(), 1, "{wrote:?}");
    assert!(wrote[0].contains("Use the EU bucket."), "{wrote:?}");
}

#[tokio::test]
async fn a_plain_thread_is_retired_too_and_main_hears_only_of_open_work_that_came_back() {
    let bosses = Bosses::local(Arc::new(MemoryBossStore::default()));
    let sessions = InMemorySessionStore::new();
    let main = main_of(&bosses, &sessions).await;
    let store = bosses.store.as_ref();
    let side = legacy(&bosses, &sessions, &main, None, "row-9").await;

    assert_eq!(retired_ids(&bosses, main.id).await, [side.id]);
    let k = store
        .conversation(side.id)
        .await
        .unwrap()
        .unwrap()
        .child
        .unwrap();
    assert_eq!(k.state, ChannelState::Archived);
    assert!(k.is_retired());
    assert!(
        back_in_main(store, main.id).await.is_empty(),
        "no work came back with a plain thread"
    );

    let now = Utc::now();
    let add = |title: &str| WorkItem {
        title: title.into(),
        ..work::blank(Uuid::new_v4(), main.id, now, now)
    };
    let billing = store.add_item(&add("Billing export")).await.unwrap();
    let invoices = store.add_item(&add("Invoices")).await.unwrap();
    legacy(&bosses, &sessions, &main, Some(&billing), "billing").await;
    legacy(&bosses, &sessions, &main, Some(&invoices), "invoices").await;
    store
        .save_item(&WorkItem {
            state: ItemState::Done,
            ..store.item(invoices.id).await.unwrap().unwrap()
        })
        .await
        .unwrap();

    assert_eq!(retire(&bosses, main.id).await.unwrap().len(), 2);
    let [told] = back_in_main(store, main.id).await.try_into().unwrap();
    assert!(
        told.notice.text.contains("“Billing export”"),
        "{}",
        told.notice.text
    );
    assert!(
        !told.notice.text.contains("Invoices"),
        "closed work is not said: {}",
        told.notice.text
    );
    assert_eq!(
        store.item(invoices.id).await.unwrap().unwrap().held_by,
        None,
        "though it is main's again"
    );
}
