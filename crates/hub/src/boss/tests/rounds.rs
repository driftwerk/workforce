//! §15.3 and §4.2: what a turn was given when its replica went comes back
//! on another, said to be seen maybe; what a turn never reached the boss
//! with, as the person's own turn held the DM, comes back unmarked.

use serde_json::json;

use super::*;
use crate::desk_crew::tests::hold_session;

#[tokio::test(flavor = "multi_thread")]
async fn a_turn_lost_with_its_replica_comes_back_on_another_said_so() {
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::start(dir.path(), pool, &kept, &conversing("")).await;
        let store = kept.store.as_ref();
        let c = hub.conversation().await;
        let seq = hub
            .record(
                &c,
                NoticeKind::TurnEnd,
                "Ticket 1 finished: PR #618 is open.",
            )
            .await;
        let lost = format!("{}:{}", c.id, store.begin_turn(c.id).await.unwrap());
        assert_eq!(store.give(c.id, &[seq], &lost).await.unwrap(), [seq]);
        let said = "Ticket 1's PR #618 is open.";
        hub.calls(
            "PR #618 is open",
            "crew.tell_person",
            json!({ "text": said }),
        )
        .await;

        hub.replica()
            .swept(std::time::Duration::ZERO)
            .await
            .unwrap();

        let rows = eventually("its notice kept", async || {
            let rows = kept.inbox(c.id).await;
            rows.iter().all(|r| r.state == "done").then_some(rows)
        })
        .await;
        assert_eq!(rows[0].gives, 2, "{rows:?}");
        let given = hub
            .sent()
            .await
            .into_iter()
            .find(|body| body.contains("PR #618 is open"))
            .expect("given again");
        assert!(given.contains(AGAIN), "{given}");
        eventually("one turn told the person", async || {
            (hub.posted(said) == 1).then_some(())
        })
        .await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_busy_dm_leaves_what_waited_unmarked_and_it_is_given_once_free() {
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::start(dir.path(), pool, &kept, &conversing("")).await;
        let store = kept.store.as_ref();
        let c = hub.conversation().await;
        let (person, _inbox) = hold_session(&hub.overseer, &c.id.to_string()).await;

        hub.tell(&c, NoticeKind::TurnEnd, "Ticket 2 finished.")
            .await;

        eventually("a turn that never began", async || {
            let turns = store.conversation(c.id).await.unwrap().unwrap().turns;
            let rows = kept.inbox(c.id).await;
            (turns > c.turns && rows[0].state == "pending" && rows[0].gives == 0).then_some(())
        })
        .await;
        assert!(
            !hub.sent()
                .await
                .iter()
                .any(|b| b.contains("Ticket 2 finished.")),
            "the boss never saw it"
        );

        drop(person);
        hub.replica()
            .swept(std::time::Duration::ZERO)
            .await
            .unwrap();
        let given = eventually("given once the DM is free", async || {
            hub.sent()
                .await
                .into_iter()
                .find(|b| b.contains("Ticket 2 finished."))
        })
        .await;
        assert!(!given.contains(AGAIN), "never seen: {given}");
        eventually("kept", async || {
            let rows = kept.inbox(c.id).await;
            (rows[0].state == "done" && rows[0].gives == 1).then_some(())
        })
        .await;
    })
    .await;
}
