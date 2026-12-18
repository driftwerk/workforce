use std::sync::Arc;

use chrono::Utc;
use workforce_common::channels::DESK_CHANNEL;
use workforce_common::session::{InMemorySessionStore, SessionMessage};

use super::*;
use crate::boss::store::{Holder, ItemKind, MemoryBossStore, NoticeState};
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
    assert_eq!(
        bosses.store.pending(main.id, 10).await.unwrap().len(),
        1,
        "main told once"
    );
}

#[test]
fn a_child_is_told_what_it_is_for() {
    assert!(told(Some("Billing export")).contains("the channel for “Billing export”"));
    assert!(told(None).contains("a thread of your DM"));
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
        },
    )
    .await;
    assert_eq!(routed.conversation, channel.id);
}
