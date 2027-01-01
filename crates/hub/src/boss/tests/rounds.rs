//! §15.3 and §4.2: what a turn was given when its replica went comes back
//! on another, said to be seen maybe; what a turn never reached the boss
//! with, as another turn held its session, comes back unmarked. What a
//! turn that ran out of rounds left is the next one's (DW-943). Each on
//! the Watch, whose lane the sessions' notices are.

use serde_json::json;

use super::*;
use crate::boss::closing::GO_ON;
use crate::boss::newer_word::given_to_turn;
use crate::desk_crew::tests::{answers_first_after, hold_session};

#[tokio::test(flavor = "multi_thread")]
async fn a_turn_lost_with_its_replica_comes_back_on_another_said_so() {
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::start(dir.path(), pool, &kept, &conversing("")).await;
        let store = kept.store.as_ref();
        let c = hub.watch().await;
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
        let about = hub.work_on(&c, "Ticket 1").await;
        hub.calls(
            "PR #618 is open",
            "crew.tell_person",
            json!({ "text": said, "about": about }),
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
            (hub.told(&c, said).await == 1).then_some(())
        })
        .await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_busy_session_leaves_what_waited_unmarked_and_it_is_given_once_free() {
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::start(dir.path(), pool, &kept, &conversing("")).await;
        let c = hub.watch().await;
        let (person, _inbox) = hold_session(&hub.overseer, &c.id.to_string()).await;

        let told = "Ticket 2 finished.";
        hub.tell(&c, NoticeKind::TurnEnd, told).await;

        eventually("a turn that never began", async || {
            let rows = kept.inbox(c.id).await;
            (hub.shown(&c, told) == 1 && rows[0].state == "pending" && rows[0].gives == 0)
                .then_some(())
        })
        .await;
        assert!(
            !hub.sent().await.iter().any(|b| b.contains(told)),
            "the boss never saw it"
        );

        drop(person);
        hub.replica()
            .swept(std::time::Duration::ZERO)
            .await
            .unwrap();
        let given = eventually("given once its session is free", async || {
            hub.sent().await.into_iter().find(|b| b.contains(told))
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

#[tokio::test(flavor = "multi_thread")]
async fn a_call_dropped_as_a_turn_ran_out_of_rounds_is_made_by_the_next() {
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::start(dir.path(), pool, &kept, &conversing("")).await;
        *hub.overseer.active_max_rounds.write() = Some(2);
        let c = hub.watch().await;
        let (one, two) = ("Ticket 1 is done.", "Ticket 2 is done.");
        let about = hub.work_on(&c, "Tickets 1 and 2").await;
        for (marker, said) in [("Both finished", one), (one, two), (GO_ON, two)] {
            hub.calls(
                marker,
                "crew.tell_person",
                json!({ "text": said, "about": about }),
            )
            .await;
        }
        hub.tell(&c, NoticeKind::TurnEnd, "Both finished.").await;

        eventually("the person told of both", async || {
            (hub.told(&c, one).await == 1 && hub.told(&c, two).await == 1).then_some(())
        })
        .await;
        let rows = eventually("every notice kept", async || {
            let rows = kept.inbox(c.id).await;
            rows.iter().all(|r| r.state == "done").then_some(rows)
        })
        .await;
        assert!(rows.iter().any(|r| r.kind == "carry_on"), "{rows:?}");
        assert!(rows.iter().all(|r| r.gives == 1), "{rows:?}");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_turn_knows_its_cap_and_leaves_a_sessions_turn_to_the_next() {
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::start(dir.path(), pool, &kept, &conversing("")).await;
        *hub.overseer.active_max_rounds.write() = Some(2);
        let c = hub.watch().await;
        let (one, two) = ("Ticket 1 finished.", "Ticket 2 finished.");
        answers_first_after(&hub.llm, one, std::time::Duration::from_secs(4)).await;
        hub.tell(&c, NoticeKind::TurnEnd, one).await;
        eventually("its first round", async || {
            hub.sent()
                .await
                .iter()
                .any(|b| b.contains(one))
                .then_some(())
        })
        .await;
        hub.tell(&c, NoticeKind::TurnEnd, two).await;

        eventually("the first kept", async || {
            (kept.inbox(c.id).await[0].state == "done").then_some(())
        })
        .await;
        eventually("the second's round", async || {
            hub.sent()
                .await
                .iter()
                .any(|b| b.contains(two))
                .then_some(())
        })
        .await;
        eventually("both kept", async || {
            let rows = kept.inbox(c.id).await;
            rows.iter().all(|r| r.state == "done").then_some(())
        })
        .await;
        let given: Vec<_> = kept.given(c.id).await.into_iter().flatten().collect();
        assert!(!given_to_turn(&given[1], &given[0]), "{given:?}");
        assert!(!hub.sent().await.iter().any(|b| b.contains("[FOLLOW-UP")));
    })
    .await;
}

/// A boss's round in its conversation with the person is offered every tool
/// its agent has, each whole or as a catalogue line it loads, but for the
/// opt-in refactor tool its config leaves off: what its quick replies are
/// written without (DW-1230).
#[tokio::test(flavor = "multi_thread")]
async fn a_boss_round_is_offered_every_tool_its_agent_has() {
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::start(dir.path(), pool, &kept, &conversing("")).await;
        let c = hub.conversation().await;
        let told = "Is PR #620 open yet?";
        hub.tell(&c, NoticeKind::Person, told).await;

        let round = eventually("a round", async || {
            hub.sent().await.into_iter().find(|b| b.contains(told))
        })
        .await;
        let tools = hub.overseer.tools.names();
        assert!(tools.iter().any(|t| t.starts_with("crew.")), "{tools:?}");
        let refactor_off = hub.overseer.refactor().is_none();
        let missing: Vec<&String> = tools
            .iter()
            .filter(|t| !(refactor_off && t.as_str() == crate::code::refactor::TOOL_NAME))
            .filter(|t| {
                !round.contains(&workforce_agent::runner::to_llm_name(t))
                    && !round.contains(t.as_str())
            })
            .collect();
        assert!(missing.is_empty(), "{missing:?}");
    })
    .await;
}
