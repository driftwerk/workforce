use futures::StreamExt;
use workforce_common::channels::desk::DeskSpeaker;
use workforce_common::channels::DESK_CHANNEL;
use workforce_common::session::InMemorySessionStore;

use super::*;
use crate::boss::store::{MemoryBossStore, NoticeState, PauseWhy};
use crate::boss::BossKey;

const PERSON: &str = "kingsley";

/// A boss's conversation on its Desk DM, both kept in memory.
async fn dm() -> (Bosses, InMemorySessionStore, Conversation) {
    let bosses = Bosses::local(Arc::new(MemoryBossStore::default()));
    let sessions = InMemorySessionStore::new();
    let session = sessions
        .get_or_create(DESK_CHANNEL, PERSON, "desk")
        .unwrap();
    let c = bosses
        .store
        .ensure(session.id.parse().unwrap(), &BossKey::main("desk", PERSON))
        .await
        .unwrap();
    (bosses, sessions, c)
}

fn words<'a>(id: &str, text: &'a str) -> Words<'a> {
    Words {
        id: id.into(),
        text,
        shown: text,
        mark: DeskMark {
            speaker: Some(DeskSpeaker::Person),
            ..DeskMark::default()
        },
        trust: None,
        edit: false,
    }
}

#[tokio::test]
async fn the_persons_message_is_one_notice_and_one_row_however_often_desk_sends_it() {
    let (bosses, sessions, c) = dm().await;
    let mut kicks = bosses.bus.kicks().await.unwrap();
    let message = words("m-1", "Matt owns that fix, don't build your own.");

    take(&bosses, &sessions, &c, message.clone()).await.unwrap();
    take(&bosses, &sessions, &c, message).await.unwrap();

    let pending = bosses.store.pending(c.id, 10).await.unwrap();
    assert_eq!(pending.len(), 1, "{pending:?}");
    let n = &pending[0];
    assert_eq!(n.notice.kind, NoticeKind::Person);
    assert_eq!(n.state, NoticeState::Pending);
    assert_eq!(n.notice.text, "Matt owns that fix, don't build your own.");

    let session = sessions.get(&c.id.to_string()).unwrap().unwrap();
    let rows: Vec<&SessionMessage> = session.messages.iter().filter(|m| said(m, "m-1")).collect();
    assert_eq!(rows.len(), 1, "shown once");
    let mark = rows[0].desk.as_ref().unwrap();
    assert!(mark.noticed, "left out of the model's history");
    assert_eq!(mark.speaker, Some(DeskSpeaker::Person));
    assert_eq!(kicks.next().await, Some(c.id), "woken");
}

#[tokio::test]
async fn the_persons_message_lifts_their_stop_and_no_other_pause() {
    let (bosses, sessions, c) = dm().await;
    let store = bosses.store.as_ref();

    store.pause(c.id, PauseWhy::Stop, None).await.unwrap();
    take(&bosses, &sessions, &c, words("m-1", "go on"))
        .await
        .unwrap();
    assert_eq!(store.conversation(c.id).await.unwrap().unwrap().pause, None);

    store.pause(c.id, PauseWhy::GlobalStop, None).await.unwrap();
    take(&bosses, &sessions, &c, words("m-2", "and this"))
        .await
        .unwrap();
    let paused = store.conversation(c.id).await.unwrap().unwrap().pause;
    assert_eq!(paused.map(|p| p.why), Some(PauseWhy::GlobalStop));
    assert_eq!(
        store.pending(c.id, 10).await.unwrap().len(),
        2,
        "kept while paused"
    );
}

#[tokio::test]
async fn an_edit_is_said_to_be_one() {
    let (bosses, sessions, c) = dm().await;
    let edited = Words {
        edit: true,
        ..words("m-2", "Ship B before A.")
    };
    take(&bosses, &sessions, &c, edited).await.unwrap();
    let text = &bosses.store.pending(c.id, 1).await.unwrap()[0].notice.text;
    assert!(text.starts_with("(They changed what they wrote"), "{text}");
    assert!(text.ends_with("Ship B before A."), "{text}");
}
