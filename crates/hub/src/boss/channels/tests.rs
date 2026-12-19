use std::sync::Arc;

use chrono::Utc;
use workforce_common::channels::DESK_CHANNEL;
use workforce_common::session::{InMemorySessionStore, SessionMessage};

use super::*;
use crate::boss::store::{Holder, ItemKind, ItemState, MemoryBossStore, Notice, NoticeState};
use crate::boss::BossKey;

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
    let block = index(store, &main, |_| async { true })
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
        asked(&bosses, &channel, item, "Ship it?").await.unwrap();
    }
    let open = format!("item:{ask}");
    let block = index(store, &main, |about| {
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
    let listed = index(bosses.store.as_ref(), &main, |_| async { true })
        .await
        .unwrap()
        .unwrap();
    assert!(listed.contains("- a thread of your DM"), "{listed}");
    assert_eq!(
        index(bosses.store.as_ref(), &thread, |_| async { true })
            .await
            .unwrap(),
        None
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
    asked(&bosses, &main, ask, "Ship it?").await.unwrap();
    assert_eq!(
        acting(vec![ask_key(ask)]).await,
        main.id,
        "main's own asks are main's"
    );
    asked(&bosses, &thread, ask, "Ship it?").await.unwrap();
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
    asked(&bosses, &thread, ask, "Ship it?").await.unwrap();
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
