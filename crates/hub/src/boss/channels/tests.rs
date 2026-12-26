use std::sync::Arc;

use chrono::Utc;
use workforce_common::channels::DESK_CHANNEL;
use workforce_common::session::{InMemorySessionStore, SessionMessage, BOSS_KEY};

use super::*;
use crate::boss::store::{
    Holder, ItemKind, ItemState, MemoryBossStore, Notice, NoticeState, PauseWhy,
};
use crate::boss::BossKey;
use crate::broadcast::BroadcastMessage;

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

#[tokio::test]
async fn a_channel_opens_once_beside_main_with_its_work_its_sessions_and_a_brief() {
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

    let channel = open(&bosses, &sessions, &main, &goal).await.unwrap();
    assert_eq!(
        open(&bosses, &sessions, &main, &goal).await.unwrap(),
        channel,
        "opened again, it is the same one"
    );
    let child = channel.child.clone().unwrap();
    assert_eq!((child.parent, child.item), (main.id, Some(goal.id)));
    let thread = sessions.get(&channel.id.to_string()).unwrap().unwrap();
    assert_eq!(thread.channel, dm_thread_channel(&child.anchor));

    let anchors: Vec<SessionMessage> = sessions
        .get(&main.id.to_string())
        .unwrap()
        .unwrap()
        .messages
        .into_iter()
        .filter(|m| m.id == child.anchor)
        .collect();
    assert_eq!(anchors.len(), 1, "one row for it in main's DM");
    assert_eq!(anchors[0].content, "#Billing export");
    assert_eq!(
        anchors[0].desk.as_ref().and_then(|d| d.channel.clone()),
        Some(channel.id.to_string())
    );

    assert_eq!(
        store.item(goal.id).await.unwrap().unwrap().held_by,
        Some(channel.id),
        "it acts on its work"
    );
    assert_eq!(
        store
            .charged_to(&session.to_string())
            .await
            .unwrap()
            .map(|c| c.conversation),
        Some(channel.id),
        "and on its session"
    );

    let brief = store.pending(channel.id, 10).await.unwrap();
    assert_eq!(brief.len(), 1, "briefed once");
    assert_eq!(brief[0].notice.kind, NoticeKind::Handed);
    assert!(brief[0].notice.text.contains("Billing export"));
    assert!(
        brief[0]
            .notice
            .text
            .contains("the person: Build the billing export, CSV for now."),
        "{}",
        brief[0].notice.text
    );
    let told = store.pending(main.id, 10).await.unwrap();
    assert_eq!(told.len(), 1, "main told once");
    assert_eq!(
        (told[0].notice.kind, told[0].state),
        (NoticeKind::Channel, NoticeState::Pending)
    );
    assert_eq!(told[0].notice.about, Some(about(channel.id)));
    assert_eq!(
        crate::boss::dm::weight(&told[0]),
        Weight::Routine,
        "its opening is routine"
    );
    let block = listed(store, main.id, false, |_| async { true })
        .await
        .unwrap()
        .unwrap();
    assert!(
        block.contains(&format!(
            "- #Billing export (channel {}, item {}): 1 new for it",
            channel.id,
            work::handle(goal.id)
        )),
        "{block}"
    );

    let (ask, answered) = (Uuid::new_v4(), Uuid::new_v4());
    for item in [ask, answered] {
        asked(bosses.store.as_ref(), &channel, item).await.unwrap();
    }
    let open = format!("item:{ask}");
    let block = listed(store, main.id, false, |about| {
        let open = about == open;
        async move { open }
    })
    .await
    .unwrap()
    .unwrap();
    assert!(
        block.contains(&format!(
            "(channel {}, item {}): waiting on the person; 1 ask of the person open",
            channel.id,
            work::handle(goal.id)
        )),
        "only the asks still open count: {block}"
    );
}

#[tokio::test]
async fn only_top_level_work_of_a_main_conversation_gets_a_channel() {
    let bosses = Bosses::local(Arc::new(MemoryBossStore::default()));
    let sessions = InMemorySessionStore::new();
    let main = main_of(&bosses, &sessions).await;
    let now = Utc::now();
    let goal = bosses
        .store
        .add_item(&work::blank(Uuid::new_v4(), main.id, now, now))
        .await
        .unwrap();
    let task = bosses
        .store
        .add_item(&WorkItem {
            parent: Some(goal.id),
            ..work::blank(Uuid::new_v4(), main.id, now, now)
        })
        .await
        .unwrap();
    assert!(open(&bosses, &sessions, &main, &task).await.is_err());
    let channel = open(&bosses, &sessions, &main, &goal).await.unwrap();
    assert!(
        open(&bosses, &sessions, &channel, &goal).await.is_err(),
        "a channel opens none of its own"
    );
}

#[tokio::test]
async fn a_thread_is_a_conversation_of_its_own_in_its_session() {
    let bosses = Bosses::local(Arc::new(MemoryBossStore::default()));
    let sessions = InMemorySessionStore::new();
    let main = main_of(&bosses, &sessions).await;
    let session = sessions
        .get_or_create(&dm_thread_channel("row-1"), "kingsley", "desk")
        .unwrap();
    let id: Uuid = session.id.parse().unwrap();
    let thread = thread(&bosses, &sessions, &main, id, "row-1")
        .await
        .unwrap();
    assert_eq!(thread.id, id);
    assert_eq!(thread.anchor(), Some("row-1"));
    assert_eq!(thread.child.as_ref().and_then(|c| c.item), None);
    assert_eq!(thread.root(), main.id);
    assert_eq!(thread.holds(), Some(id));
    let kept = sessions.get(&id.to_string()).unwrap().unwrap();
    assert!(
        kept.is_boss_conversation(),
        "its session is its boss conversation, so its turns are rounds"
    );
    assert_eq!(kept.metadata[BOSS_KEY]["scope"], thread.key.scope);
    assert_eq!(
        super::thread(&bosses, &sessions, &main, id, "row-1")
            .await
            .unwrap(),
        thread
    );
    assert!(
        bosses.store.pending(main.id, 10).await.unwrap().is_empty(),
        "main takes no turn for a thread the person opened"
    );
    assert_eq!(
        bosses.store.pending(id, 10).await.unwrap().len(),
        1,
        "briefed once"
    );
    let listed = listed(bosses.store.as_ref(), main.id, false, |_| async { true })
        .await
        .unwrap()
        .unwrap();
    assert!(listed.contains("- a thread of your DM"), "{listed}");
    assert_eq!(
        crate::boss::board::of(
            bosses.store.as_ref(),
            &thread,
            |_| async { true },
            Utc::now(),
            chrono_tz::UTC
        )
        .await
        .unwrap(),
        None,
        "a thread is given no board"
    );
}

#[test]
fn a_child_is_told_what_it_is_for() {
    assert!(told(Some("Billing export")).contains("the channel for “Billing export”"));
    assert!(told(None).contains("a thread of your DM"));
}

#[tokio::test]
async fn each_piece_of_work_a_session_took_up_gets_one_channel_of_its_own() {
    let bosses = Bosses::local(Arc::new(MemoryBossStore::default()));
    let sessions = InMemorySessionStore::new();
    let main = main_of(&bosses, &sessions).await;
    let store = bosses.store.as_ref();
    let now = Utc::now();
    let add = |title: &str, parent: Option<Uuid>, holder: Holder| WorkItem {
        title: title.into(),
        parent,
        holder,
        ..work::blank(Uuid::new_v4(), main.id, now, now)
    };
    let goal = store
        .add_item(&add("Billing export", None, Holder::Boss))
        .await
        .unwrap();
    store
        .add_item(&add(
            "CSV writer",
            Some(goal.id),
            Holder::Session(Uuid::new_v4()),
        ))
        .await
        .unwrap();
    let idle = store
        .add_item(&add("Tidy the docs", None, Holder::Boss))
        .await
        .unwrap();

    spread(&bosses, &sessions, &main).await.unwrap();
    spread(&bosses, &sessions, &main).await.unwrap();
    let children = store.children(main.id, false).await.unwrap();
    assert_eq!(children.len(), 1, "one channel, opened once");
    assert_eq!(
        children[0].child.as_ref().and_then(|c| c.item),
        Some(goal.id)
    );
    assert_eq!(store.item(idle.id).await.unwrap().unwrap().held_by, None);

    store.hand(goal.id, main.id).await.unwrap();
    spread(&bosses, &sessions, &main).await.unwrap();
    assert_eq!(
        store.item(goal.id).await.unwrap().unwrap().held_by,
        None,
        "work main took back stays with it"
    );

    store
        .set_channel_state(children[0].id, ChannelState::Done)
        .await
        .unwrap();
    let goal = store.item(goal.id).await.unwrap().unwrap();
    let reopened = open(&bosses, &sessions, &main, &goal).await.unwrap();
    assert_eq!(reopened.id, children[0].id);
    assert_eq!(
        reopened.child.map(|c| c.state),
        Some(ChannelState::Open),
        "opening a closed channel's work again reopens it"
    );
    assert_eq!(
        store.item(goal.id).await.unwrap().unwrap().held_by,
        Some(reopened.id)
    );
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
    let channel = open(&bosses, &sessions, &main, &billing).await.unwrap();
    let thread_session = sessions
        .get_or_create(&dm_thread_channel("row-9"), "kingsley", "desk")
        .unwrap();
    let thread = thread(
        &bosses,
        &sessions,
        &main,
        thread_session.id.parse().unwrap(),
        "row-9",
    )
    .await
    .unwrap();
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
        Some(format!("Not changed: main acts on “Docs”; {ASK_MAIN}"))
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
        Some(format!("Not done: main acts on that session; {ASK_MAIN}")),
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
    let channel = open(&bosses, &sessions, &main, &goal).await.unwrap();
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
    let channel = open(&bosses, &sessions, &main, &goal).await.unwrap();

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
    let channel = open(&bosses, &sessions, &main, &goal).await.unwrap();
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
        4,
        "its opening, both lines and its question wait in main"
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
    let channel = open(&bosses, &sessions, &main, &goal).await.unwrap();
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
async fn a_full_family_keeps_new_work_in_main_and_says_so_once() {
    let bosses = Bosses::local(Arc::new(MemoryBossStore::default()));
    let sessions = InMemorySessionStore::new();
    let main = main_of(&bosses, &sessions).await;
    let store = bosses.store.as_ref();
    for n in 0..MAX_OPEN {
        store
            .ensure_child(Uuid::new_v4(), &main, None, &format!("row-{n}"))
            .await
            .unwrap();
    }
    let now = Utc::now();
    let goal = store
        .add_item(&WorkItem {
            title: "Billing export".into(),
            holder: Holder::Session(Uuid::new_v4()),
            ..work::blank(Uuid::new_v4(), main.id, now, now)
        })
        .await
        .unwrap();

    assert!(!room(store, &main).await.unwrap());
    spread(&bosses, &sessions, &main).await.unwrap();
    spread(&bosses, &sessions, &main).await.unwrap();
    assert_eq!(
        store.children(main.id, false).await.unwrap().len(),
        MAX_OPEN
    );
    assert_eq!(store.item(goal.id).await.unwrap().unwrap().held_by, None);
    let told: Vec<_> = store
        .pending(main.id, 10)
        .await
        .unwrap()
        .into_iter()
        .filter(|n| n.notice.dedupe == format!("channels-full:{}", goal.id))
        .collect();
    assert_eq!(told.len(), 1, "main is told once");
    assert!(told[0].notice.text.contains(FULL), "{told:?}");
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
    let channel = open(&bosses, &sessions, &main, &goal).await.unwrap();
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
async fn the_persons_words_in_main_move_to_a_channel_with_the_answer_once() {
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
    let channel = open(&bosses, &sessions, &main, &goal).await.unwrap();
    let words = SessionMessage::user("Use semicolons for DE.", None, None, None);
    let answer = SessionMessage {
        role: MessageRole::Assistant,
        content: "Noted: semicolons for DE.".into(),
        desk: Some(DeskMark {
            told: true,
            ..DeskMark::default()
        }),
        ..SessionMessage::user("", None, None, None)
    };
    for m in [&words, &answer] {
        dm::keep_once(&sessions, main.id, m).unwrap();
    }

    for _ in 0..2 {
        assert_eq!(
            moved(&bosses, &sessions, &channel, &words.id)
                .await
                .unwrap(),
            "#Billing export"
        );
    }
    let in_main = sessions
        .get(&main.id.to_string())
        .unwrap()
        .unwrap()
        .messages;
    let row = in_main.iter().find(|m| m.id == words.id).unwrap();
    assert_eq!(row.content, "Moved to #Billing export.");
    assert_eq!(
        row.desk.as_ref().and_then(|d| d.moved.clone()),
        Some(channel.id.to_string())
    );
    assert!(
        !in_main.iter().any(|m| m.id == answer.id),
        "the answer went with it"
    );
    let there = sessions
        .get(&channel.id.to_string())
        .unwrap()
        .unwrap()
        .messages;
    for m in [&words, &answer] {
        assert!(there.iter().any(|t| t.id == m.id && t.content == m.content));
    }
    let handed: Vec<Notice> = store
        .pending(channel.id, 10)
        .await
        .unwrap()
        .into_iter()
        .filter(|n| n.notice.dedupe == format!("moved:{}", words.id))
        .collect();
    assert_eq!(handed.len(), 1, "the channel is handed them once");
    assert!(handed[0].notice.text.ends_with("Use semicolons for DE."));
    assert_eq!(handed[0].phone, None);
    assert!(moved(&bosses, &sessions, &channel, "row-gone")
        .await
        .is_err());

    let closed = store
        .set_channel_state(channel.id, ChannelState::Done)
        .await
        .unwrap()
        .unwrap();
    let phone = Uuid::new_v4();
    let mark = crate::desk_crew::deliver::theirs_mark(Some(phone), "m2");
    let later = SessionMessage::user("And for AT too.", Some(&mark), None, None);
    dm::keep_once(&sessions, main.id, &later).unwrap();
    moved(&bosses, &sessions, &closed, &later.id).await.unwrap();
    assert_eq!(
        store
            .conversation(channel.id)
            .await
            .unwrap()
            .and_then(|c| c.child)
            .map(|c| c.state),
        Some(ChannelState::Open),
        "moving words into a closed channel reopens it, as writing there would"
    );
    let handed = store.pending(channel.id, 10).await.unwrap();
    let of_phone: Vec<&Notice> = handed.iter().filter(|n| n.phone.is_some()).collect();
    assert_eq!(of_phone.len(), 1);
    assert_eq!(of_phone[0].notice.dedupe, format!("moved:{}", later.id));
    assert_eq!(of_phone[0].phone, Some(phone), "still the phone's words");
}

#[tokio::test]
async fn channels_off_pause_their_work_back_to_main_and_on_again_take_it_back() {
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
    let channel = open(&bosses, &sessions, &main, &goal).await.unwrap();
    let side = thread(&bosses, &sessions, &main, Uuid::new_v4(), "row-9")
        .await
        .unwrap();
    let brief: Vec<i64> = store
        .pending(channel.id, 10)
        .await
        .unwrap()
        .iter()
        .map(|n| n.seq)
        .collect();
    store.give(channel.id, &brief, "turn-1").await.unwrap();
    let paused = |id: Uuid| async move {
        store
            .conversation(id)
            .await
            .unwrap()
            .unwrap()
            .pause
            .map(|p| p.why)
    };
    let offs = || async {
        store
            .pending(main.id, 50)
            .await
            .unwrap()
            .into_iter()
            .filter(|n| event_of(&n.notice.dedupe) == Some(Event::Off))
            .count()
    };
    let at_now = |id: Uuid| async move { store.conversation(id).await.unwrap().unwrap() };

    switched(&bosses, &sessions, &main, false).await.unwrap();
    assert_eq!(paused(channel.id).await, Some(PauseWhy::Channels));
    assert_eq!(paused(side.id).await, None, "a thread goes on");
    assert_eq!(
        store.item(goal.id).await.unwrap().unwrap().held_by,
        Some(channel.id),
        "its turn finishes first"
    );
    assert_eq!(offs().await, 0);

    store.settle(channel.id, "turn-1").await.unwrap();
    for _ in 0..2 {
        switched(&bosses, &sessions, &main, false).await.unwrap();
    }
    assert_eq!(store.item(goal.id).await.unwrap().unwrap().held_by, None);
    assert_eq!(
        store
            .charged_to(&session.to_string())
            .await
            .unwrap()
            .map(|c| c.conversation),
        Some(main.id)
    );
    assert_eq!(offs().await, 1, "main is told once what came back");

    let text = "Ship it tonight.";
    let words = crate::boss::person::Words {
        id: "m-1".into(),
        text,
        shown: text,
        mark: DeskMark::default(),
        trust: None,
        via: crate::boss::person::Via::Desk,
        files: &[],
        unseen: None,
        spoken: false,
    };
    crate::boss::person::take(&bosses, &sessions, &at_now(channel.id).await, words)
        .await
        .unwrap();
    assert!(
        store.pending(channel.id, 10).await.unwrap().is_empty(),
        "writing in it wakes nothing"
    );
    let wrote: Vec<Notice> = store
        .pending(main.id, 50)
        .await
        .unwrap()
        .into_iter()
        .filter(|n| event_of(&n.notice.dedupe) == Some(Event::Wrote))
        .collect();
    assert_eq!(wrote.len(), 1);
    assert!(wrote[0].notice.text.contains(text), "{:?}", wrote[0].notice);

    dm::keep_once(
        &sessions,
        main.id,
        &SessionMessage::user("Use semicolons for DE.", None, None, None),
    )
    .unwrap();
    for _ in 0..2 {
        switched(&bosses, &sessions, &main, true).await.unwrap();
    }
    assert_eq!(paused(channel.id).await, None);
    assert_eq!(
        store.item(goal.id).await.unwrap().unwrap().held_by,
        Some(channel.id)
    );
    assert_eq!(
        store
            .charged_to(&session.to_string())
            .await
            .unwrap()
            .map(|c| c.conversation),
        Some(channel.id)
    );
    let back: Vec<Notice> = store
        .pending(channel.id, 10)
        .await
        .unwrap()
        .into_iter()
        .filter(|n| n.notice.dedupe.starts_with("channel:back:"))
        .collect();
    assert_eq!(back.len(), 1, "told once what it missed");
    assert!(back[0].notice.text.contains("Work channels were off from"));
    assert!(back[0].notice.text.contains("Use semicolons for DE."));
}

#[tokio::test]
async fn work_main_handed_elsewhere_while_channels_were_off_stays_there() {
    let bosses = Bosses::local(Arc::new(MemoryBossStore::default()));
    let sessions = InMemorySessionStore::new();
    let main = main_of(&bosses, &sessions).await;
    let store = bosses.store.as_ref();
    let now = Utc::now();
    let add = |title: &str| WorkItem {
        title: title.into(),
        ..work::blank(Uuid::new_v4(), main.id, now, now)
    };
    let goal = store.add_item(&add("Billing export")).await.unwrap();
    let other = store.add_item(&add("Invoices")).await.unwrap();
    let billing = open(&bosses, &sessions, &main, &goal).await.unwrap();
    let invoices = open(&bosses, &sessions, &main, &other).await.unwrap();

    switched(&bosses, &sessions, &main, false).await.unwrap();
    assert!(!store
        .hand_from(goal.id, Some(billing.id), main.id)
        .await
        .unwrap());
    store
        .resume(invoices.id, &[PauseWhy::Channels])
        .await
        .unwrap();
    assert!(store.hand_from(goal.id, None, invoices.id).await.unwrap());
    switched(&bosses, &sessions, &main, true).await.unwrap();

    assert_eq!(
        store.item(goal.id).await.unwrap().unwrap().held_by,
        Some(invoices.id)
    );
    assert_eq!(
        store.conversation(billing.id).await.unwrap().unwrap().pause,
        None,
        "it goes on, without that work"
    );
}

/// Two replicas open the same work's channel at once, each with its own
/// sessions store over one database: one thread session, one channel in it,
/// one anchor row and one word to main. The boss store's side of the race is
/// `two_replicas_make_one_child_and_charge_one_conversation`'s.
#[tokio::test(flavor = "multi_thread")]
async fn two_replicas_open_one_channel_in_one_thread_session() {
    use workforce_common::session_postgres::PostgresSessionStore;
    workforce_postgres::test_support::with_test_pool(
        PostgresSessionStore::build_pool,
        |pool| async move {
            let (a, b) = (
                PostgresSessionStore::with_pool(pool.clone(), "desk")
                    .await
                    .expect("store"),
                PostgresSessionStore::with_pool(pool, "desk")
                    .await
                    .expect("the migration is idempotent"),
            );
            let bosses = Bosses::local(Arc::new(MemoryBossStore::default()));
            let main = main_of(&bosses, a.as_ref()).await;
            let now = Utc::now();
            let goal = bosses
                .store
                .add_item(&WorkItem {
                    title: "Billing export".into(),
                    ..work::blank(Uuid::new_v4(), main.id, now, now)
                })
                .await
                .unwrap();
            let opening = |sessions: Arc<PostgresSessionStore>| {
                let (bosses, main, goal) = (bosses.clone(), main.clone(), goal.clone());
                tokio::spawn(async move {
                    open(&bosses, sessions.as_ref(), &main, &goal)
                        .await
                        .unwrap()
                })
            };
            let (one, two) = tokio::join!(opening(Arc::clone(&a)), opening(Arc::clone(&b)));
            let (one, two) = (one.unwrap(), two.unwrap());
            assert_eq!(one.id, two.id, "one channel");
            let child = one.child.clone().unwrap();
            let thread = a
                .find(&dm_thread_channel(&child.anchor), "kingsley")
                .unwrap()
                .expect("its thread session");
            assert_eq!(thread.id, one.id.to_string(), "the channel is its session");
            for replica in [&a, &b] {
                let kept = replica.get(&thread.id).unwrap().unwrap();
                assert!(kept.is_boss_conversation(), "marked on every replica");
            }
            let anchors = a
                .get(&main.id.to_string())
                .unwrap()
                .unwrap()
                .messages
                .iter()
                .filter(|m| m.id == child.anchor)
                .count();
            assert_eq!(anchors, 1);
            let opened = bosses
                .store
                .pending(main.id, 10)
                .await
                .unwrap()
                .into_iter()
                .filter(|n| event_of(&n.notice.dedupe) == Some(Event::Opened))
                .count();
            assert_eq!(opened, 1, "main hears of it once");
        },
    )
    .await;
}

#[tokio::test]
async fn a_family_keeps_channels_only_when_on_its_own_and_its_desk_shows_them() {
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
    assert!(
        !kept(&sessions, &main, true).unwrap(),
        "its Desk said nothing"
    );
    shows(&sessions, &main.id.to_string()).unwrap();
    assert!(kept(&sessions, &main, true).unwrap());
    assert!(
        !kept(&sessions, &main, false).unwrap(),
        "the person turned them off"
    );
    assert!(
        !kept(&sessions, &group, true).unwrap(),
        "a group's keeps none"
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
    let channel = open(&bosses, &sessions, &main, &goal).await.unwrap();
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
    let channel = open(&bosses, &sessions, &main, &goal).await.unwrap();
    let thread = dm_thread_channel(&channel.child.as_ref().unwrap().anchor);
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
async fn watch_stands_beside_main_once_hears_the_sessions_no_channel_holds_and_pauses_with_channels_off(
) {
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
    open(&bosses, &sessions, &main, &goal).await.unwrap();
    for _ in 0..2 {
        switched(&bosses, &sessions, &main, true).await.unwrap();
    }
    let watches: Vec<Conversation> = store
        .children(main.id, false)
        .await
        .unwrap()
        .into_iter()
        .filter(|c| c.child.as_ref().is_some_and(|k| k.watch))
        .collect();
    let [watch] = watches.try_into().unwrap();
    let k = watch.child.clone().unwrap();
    assert!(!k.is_thread());
    assert_eq!((k.parent, k.item), (main.id, None));
    assert_eq!(named(store, &watch).await.unwrap(), "Watch");
    let rows: Vec<SessionMessage> = sessions
        .get(&main.id.to_string())
        .unwrap()
        .unwrap()
        .messages
        .into_iter()
        .filter(|m| m.id == k.anchor)
        .collect();
    assert_eq!(rows.len(), 1, "one row for it in main's DM");
    assert_eq!(rows[0].content, WATCH_TITLE);

    for n in 0..MAX_OPEN - 1 {
        let item = store
            .add_item(&WorkItem {
                title: format!("Work {n}"),
                ..work::blank(Uuid::new_v4(), main.id, now, now)
            })
            .await
            .unwrap();
        open(&bosses, &sessions, &main, &item).await.unwrap();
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
        store.item(goal.id).await.unwrap().unwrap().held_by.unwrap(),
        "a channel's session is its own"
    );
    let card = NewNotice {
        about: Some("card:1".into()),
        ..told(loose)
    };
    assert_eq!(routed(store, card).await.conversation, main.id);
    assert_eq!(
        session_held(store, &watch, &loose.to_string())
            .await
            .unwrap(),
        None,
        "Watch acts on a session no channel holds"
    );

    switched(&bosses, &sessions, &main, false).await.unwrap();
    let paused = store.conversation(watch.id).await.unwrap().unwrap().pause;
    assert_eq!(paused.map(|p| p.why), Some(PauseWhy::Channels));
    assert_eq!(routed(store, told(loose)).await.conversation, main.id);
    switched(&bosses, &sessions, &main, true).await.unwrap();
    assert_eq!(
        store.conversation(watch.id).await.unwrap().unwrap().pause,
        None
    );
    assert_eq!(routed(store, told(loose)).await.conversation, watch.id);
}

#[tokio::test]
async fn watch_tells_main_what_it_must_and_a_thread_never_does() {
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
    let side = thread(&bosses, &sessions, &main, Uuid::new_v4(), "row-9")
        .await
        .unwrap();
    tell_main(&bosses, &side, Event::Needs, "a", "Ship it?")
        .await
        .unwrap();
    tell_main(&bosses, &watch, Event::Blocked, "b", "CI is down")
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
    assert!(said.contains("Watch"), "{said}");
    assert!(said.contains("CI is down"), "{said}");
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
