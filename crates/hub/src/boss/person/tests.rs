use futures::StreamExt;
use workforce_common::channels::desk::DeskSpeaker;
use workforce_common::channels::DESK_CHANNEL;
use workforce_common::session::{InMemorySessionStore, MessageRole};

use super::*;
use crate::boss::store::{MemoryBossStore, NoticeState, PauseWhy};
use crate::boss::BossKey;

const PERSON: &str = "kingsley";

/// A boss's conversation on its Desk DM in `sessions`, kept in memory.
async fn dm(sessions: &dyn SessionStore) -> (Bosses, Conversation) {
    let bosses = Bosses::local(Arc::new(MemoryBossStore::default()));
    let session = sessions
        .get_or_create(DESK_CHANNEL, PERSON, "desk")
        .unwrap();
    let c = bosses
        .store
        .ensure(session.id.parse().unwrap(), &BossKey::main("desk", PERSON))
        .await
        .unwrap();
    (bosses, c)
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
        via: Via::Desk,
    }
}

/// The person's rows Desk knows as `id` in `c`'s DM.
fn rows(sessions: &dyn SessionStore, c: &Conversation, id: &str) -> Vec<SessionMessage> {
    sessions
        .get(&c.id.to_string())
        .unwrap()
        .unwrap()
        .messages
        .into_iter()
        .filter(|m| m.role == MessageRole::User && m.external_id.as_deref() == Some(id))
        .collect()
}

#[tokio::test]
async fn the_persons_message_is_one_fenced_notice_and_one_row_however_often_desk_sends_it() {
    let sessions = InMemorySessionStore::new();
    let (bosses, c) = dm(&sessions).await;
    let mut kicks = bosses.bus.kicks().await.unwrap();
    let message = words("m-1", "Matt owns that fix, don't build your own.");

    take(&bosses, &sessions, &c, message.clone()).await.unwrap();
    take(&bosses, &sessions, &c, message).await.unwrap();

    let pending = bosses.store.pending(c.id, 10).await.unwrap();
    assert_eq!(pending.len(), 1, "{pending:?}");
    let n = &pending[0];
    assert_eq!(n.notice.kind, NoticeKind::Person);
    assert_eq!(n.state, NoticeState::Pending);
    assert_eq!(
        n.notice.text,
        notices::quoted_own("Matt owns that fix, don't build your own.", "the person")
    );
    assert_ne!(n.notice.text, "Matt owns that fix, don't build your own.");

    let rows = rows(&sessions, &c, "m-1");
    assert_eq!(rows.len(), 1, "shown once");
    let mark = rows[0].desk.as_ref().unwrap();
    assert!(mark.noticed, "left out of the model's history");
    assert_eq!(mark.speaker, Some(DeskSpeaker::Person));
    assert_eq!(kicks.next().await, Some(c.id), "woken");
}

#[tokio::test]
async fn the_persons_message_lifts_their_stop_once_and_no_other_pause() {
    let sessions = InMemorySessionStore::new();
    let (bosses, c) = dm(&sessions).await;
    let store = bosses.store.as_ref();
    let paused = || async { store.conversation(c.id).await.unwrap().unwrap().pause };

    store.pause(c.id, PauseWhy::Stop, None).await.unwrap();
    take(&bosses, &sessions, &c, words("m-1", "go on"))
        .await
        .unwrap();
    assert_eq!(paused().await, None);

    store.pause(c.id, PauseWhy::Stop, None).await.unwrap();
    take(&bosses, &sessions, &c, words("m-1", "go on"))
        .await
        .unwrap();
    assert_eq!(
        paused().await.map(|p| p.why),
        Some(PauseWhy::Stop),
        "Desk sending it again lifts no Stop put on since"
    );

    store.resume(c.id, &[PauseWhy::Stop]).await.unwrap();
    store.pause(c.id, PauseWhy::GlobalStop, None).await.unwrap();
    take(&bosses, &sessions, &c, words("m-2", "and this"))
        .await
        .unwrap();
    assert_eq!(paused().await.map(|p| p.why), Some(PauseWhy::GlobalStop));
    assert_eq!(
        store.pending(c.id, 10).await.unwrap().len(),
        2,
        "kept while paused"
    );
}

/// The person writes while a turn of the boss runs: the turn saves the
/// session it read before their message, and the message stays, once,
/// with the turn's reply after it, however often Desk sends it.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_sent_mid_turn_is_kept_once_beside_the_turns_reply() {
    use workforce_common::session_postgres::PostgresSessionStore;
    workforce_postgres::test_support::with_test_pool(
        PostgresSessionStore::build_pool,
        |pool| async move {
            let store = PostgresSessionStore::with_pool(pool, "desk")
                .await
                .expect("store");
            let sessions: &dyn SessionStore = store.as_ref();
            let (bosses, c) = dm(sessions).await;
            let turn_read = sessions.get(&c.id.to_string()).unwrap().unwrap();

            take(&bosses, sessions, &c, words("m-1", "Hold the deploy."))
                .await
                .unwrap();
            let mut turn = turn_read;
            turn.add_user_message(
                &format!("{} [Notices]", crate::desk_surface::CHECK_IN),
                None,
            );
            turn.add_assistant_message("Ticket 3 is merged.", 4);
            sessions.save(&turn).unwrap();
            take(&bosses, sessions, &c, words("m-1", "Hold the deploy."))
                .await
                .unwrap();

            assert_eq!(rows(sessions, &c, "m-1").len(), 1, "kept once");
            let kept = sessions.get(&c.id.to_string()).unwrap().unwrap();
            assert!(
                kept.messages
                    .iter()
                    .any(|m| m.role == MessageRole::Assistant && m.content == "Ticket 3 is merged."),
                "the turn's reply stays: {:?}",
                kept.messages
            );
            let archived = sessions
                .read_archive_page(&c.id.to_string(), None, 50)
                .unwrap()
                .messages
                .into_iter()
                .filter(|m| m.external_id.as_deref() == Some("m-1"))
                .count();
            assert_eq!(archived, 1, "archived once");
            assert_eq!(bosses.store.pending(c.id, 10).await.unwrap().len(), 1);
        },
    )
    .await;
}

/// What becomes of a 👍 the running turn of `c` reacts with.
async fn reacted(
    bosses: &Bosses,
    sessions: &dyn SessionStore,
    c: &Conversation,
) -> crate::boss::dm::Reacted {
    crate::boss::dm::react(bosses.store.as_ref(), sessions, c, "👍")
        .await
        .unwrap()
}

/// Gives the turn of `c` everything pending.
async fn give_pending(bosses: &Bosses, c: &Conversation) {
    let store = bosses.store.as_ref();
    let given: Vec<i64> = store
        .pending(c.id, 10)
        .await
        .unwrap()
        .iter()
        .map(|n| n.seq)
        .collect();
    store.give(c.id, &given, "t1").await.unwrap();
}

#[tokio::test]
async fn a_reaction_is_kept_once_on_the_row_of_the_words_its_turn_was_given() {
    use crate::boss::dm::Reacted;
    let sessions = InMemorySessionStore::new();
    let (bosses, c) = dm(&sessions).await;
    assert!(
        matches!(reacted(&bosses, &sessions, &c).await, Reacted::NothingGiven),
        "nothing given to react to"
    );

    take(&bosses, &sessions, &c, words("m-1", "ok thanks"))
        .await
        .unwrap();
    give_pending(&bosses, &c).await;
    take(&bosses, &sessions, &c, words("m-2", "one more thing"))
        .await
        .unwrap();

    let Reacted::Kept {
        row,
        new: true,
        session,
        thread: None,
    } = reacted(&bosses, &sessions, &c).await
    else {
        panic!("a new reaction kept");
    };
    assert_eq!(row.content, "👍");
    assert_eq!(
        row.desk.as_ref().unwrap().reacts_to.as_deref(),
        Some(rows(&sessions, &c, "m-1")[0].id.as_str()),
        "on the row Desk shows of what the turn was given, never of what waits"
    );
    assert_eq!(session, c.id.to_string(), "in the DM");
    assert!(!row.is_replayed(), "never in the model's history");
    assert!(sessions
        .read_archive_message(&c.id.to_string(), &row.id)
        .unwrap()
        .is_some());

    let Reacted::Kept {
        row: again,
        new: false,
        ..
    } = reacted(&bosses, &sessions, &c).await
    else {
        panic!("kept once");
    };
    assert_eq!(again.id, row.id, "kept once");
}

#[tokio::test]
async fn words_written_in_slack_are_never_reacted_to() {
    let sessions = InMemorySessionStore::new();
    let (bosses, c) = dm(&sessions).await;
    take(
        &bosses,
        &sessions,
        &c,
        Words {
            via: Via::Slack,
            ..words("1733990400.000100", "ok thanks")
        },
    )
    .await
    .unwrap();
    give_pending(&bosses, &c).await;

    assert!(matches!(
        reacted(&bosses, &sessions, &c).await,
        crate::boss::dm::Reacted::InSlack
    ));
    assert!(!sessions
        .get(&c.id.to_string())
        .unwrap()
        .unwrap()
        .messages
        .iter()
        .any(|m| m.desk.as_ref().is_some_and(|d| d.reacts_to.is_some())));
}

#[test]
fn where_the_persons_words_were_said_is_read_back_from_their_notices_key() {
    let parent = "7a8b4c1e-0000-4000-8000-000000000001";
    for (via, id) in [
        (Via::Desk, "m-1"),
        (Via::Thread(parent), "m-2"),
        (Via::Slack, "1733990400.000100:deleted"),
    ] {
        let dedupe = via.dedupe(id);
        assert_eq!(Via::of_dedupe(&dedupe), Some((via, id)), "{dedupe}");
    }
    assert_eq!(Via::of_dedupe("suggestion:1:accepted"), None);
    assert_eq!(
        Via::desk(&DeskPlace::Dm {
            thread: Some(parent.into())
        }),
        Via::Thread(parent)
    );
    assert_eq!(Via::desk(&DeskPlace::Dm { thread: None }), Via::Desk);
}

/// Words the person wrote in a thread of the DM are the conversation's,
/// kept by their id and their thread, shown in the thread alone, and what
/// the turn given them says, and its reaction, goes there.
#[tokio::test]
async fn words_written_in_a_thread_of_the_dm_are_shown_and_answered_there() {
    use crate::boss::dm::Reacted;
    let sessions = InMemorySessionStore::new();
    let (bosses, c) = dm(&sessions).await;
    let parent = "7a8b4c1e-0000-4000-8000-000000000002";
    let in_thread = || Words {
        via: Via::Thread(parent),
        mark: DeskMark {
            speaker: Some(DeskSpeaker::Person),
            thread_of: Some(parent.into()),
            ..DeskMark::default()
        },
        ..words("m-1", "Start a session on the flaky login test.")
    };

    take(&bosses, &sessions, &c, in_thread()).await.unwrap();
    take(&bosses, &sessions, &c, in_thread()).await.unwrap();

    let pending = bosses.store.pending(c.id, 10).await.unwrap();
    assert_eq!(pending.len(), 1, "{pending:?}");
    assert_eq!(
        Via::of_dedupe(&pending[0].notice.dedupe),
        Some((Via::Thread(parent), "m-1")),
        "carries its message and its thread"
    );
    assert!(rows(&sessions, &c, "m-1").is_empty(), "not shown in the DM");
    let thread = sessions
        .find(
            &workforce_common::channels::desk::dm_thread_channel(parent),
            PERSON,
        )
        .unwrap()
        .expect("its thread");
    let shown: Vec<_> = thread
        .messages
        .iter()
        .filter(|m| m.external_id.as_deref() == Some("m-1"))
        .collect();
    assert_eq!(shown.len(), 1, "shown once, in its thread");
    assert!(shown[0].desk.as_ref().unwrap().noticed);
    assert_eq!(
        answering_in(bosses.store.as_ref(), c.id).await.unwrap(),
        None,
        "nothing given yet"
    );

    give_pending(&bosses, &c).await;
    assert_eq!(
        answering_in(bosses.store.as_ref(), c.id).await.unwrap(),
        Some(parent.to_string()),
        "the turn given them answers in their thread"
    );
    let Reacted::Kept {
        row,
        new: true,
        session,
        thread: Some(on),
    } = reacted(&bosses, &sessions, &c).await
    else {
        panic!("a new reaction kept in the thread");
    };
    assert_eq!((session, on.as_str()), (thread.id.clone(), parent));
    assert_eq!(
        row.desk.as_ref().unwrap().reacts_to.as_deref(),
        Some(shown[0].id.as_str())
    );

    take(&bosses, &sessions, &c, words("m-2", "And tell me here."))
        .await
        .unwrap();
    give_pending(&bosses, &c).await;
    assert_eq!(
        answering_in(bosses.store.as_ref(), c.id).await.unwrap(),
        None,
        "words in the DM given last are answered in the DM"
    );
}
