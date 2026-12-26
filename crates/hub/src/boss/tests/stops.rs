//! §8 and §15: the person stops all their bosses' conversations. A turn
//! running is cut and what it held waits; nothing runs while the stop
//! lasts; letting them go on wakes each for what waited.

use serde_json::json;

use super::*;
use crate::boss::conversation::stop_all;
use crate::boss::inbox::{given_as, heard_as};
use crate::boss::limit::Round;
use crate::boss::runner::Ended;
use crate::boss::store::PauseWhy;
use crate::hub_core::live_turns::{Applied, Control};

#[tokio::test(flavor = "multi_thread")]
async fn a_stop_of_all_cuts_the_turn_running_and_going_on_again_gives_what_waited() {
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::start(dir.path(), pool, &kept, &conversing("")).await;
        let store = kept.store.as_ref();
        let c = hub.conversation().await;
        hub.stalls("Deploy the export.").await;
        hub.tell(&c, NoticeKind::Person, "Deploy the export.").await;
        eventually("a turn running on it", async || {
            hub.sent()
                .await
                .iter()
                .any(|b| b.contains("Deploy the export."))
                .then_some(())
        })
        .await;

        let stopped = stop_all(&hub.crew, &hub.bosses, None, PERSON, true)
            .await
            .unwrap();
        assert_eq!(stopped, [c.id]);
        eventually("cut, what it held waiting", async || {
            let rows = kept.inbox(c.id).await;
            (rows[0].state == "pending" && rows[0].gives == 1).then_some(())
        })
        .await;
        let paused = store.conversation(c.id).await.unwrap().unwrap().pause;
        assert_eq!(
            paused.map(|p| p.why),
            Some(PauseWhy::GlobalStop),
            "never as failing"
        );
        assert!(store.person_stopped(PERSON).await.unwrap().is_some());

        hub.tell(&c, NoticeKind::TurnEnd, "Ticket 3 finished.")
            .await;
        hub.replica()
            .swept(std::time::Duration::ZERO)
            .await
            .unwrap();
        assert!(
            !hub.sent()
                .await
                .iter()
                .any(|b| b.contains("Ticket 3 finished.")),
            "nothing runs while stopped"
        );
        assert_eq!(kept.inbox(c.id).await[1].gives, 0);

        let said = "Back on the export and ticket 3.";
        hub.calls(
            "Ticket 3 finished.",
            "crew.tell_person",
            json!({ "text": said }),
        )
        .await;
        let resumed = stop_all(&hub.crew, &hub.bosses, None, PERSON, false)
            .await
            .unwrap();
        assert_eq!(resumed, [c.id]);
        eventually("told once going on", async || {
            (hub.posted(said) == 1).then_some(())
        })
        .await;
        let given = hub
            .sent()
            .await
            .into_iter()
            .find(|b| b.contains("Ticket 3 finished."))
            .unwrap();
        assert!(
            given.contains("Deploy the export.") && given.contains(AGAIN),
            "what the cut turn held, said maybe seen: {given}"
        );
        assert_eq!(store.conversation(c.id).await.unwrap().unwrap().pause, None);
    })
    .await;
}

/// A turn stopped for one message goes on at once to what the person said
/// as it was stopped, without that message; stopped for one with nothing
/// said since, the boss is paused as by any Stop.
#[tokio::test(flavor = "multi_thread")]
async fn a_turn_stopped_for_one_message_goes_on_to_what_the_person_said_since() {
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::start(dir.path(), pool, &kept, &conversing("")).await;
        let store = kept.store.as_ref();
        let c = hub.conversation().await;
        let stops = async |text: &str, since: Option<&str>| {
            hub.stalls(text).await;
            let seq = hub.tell(&c, NoticeKind::Person, text).await;
            eventually("a turn running on it", async || {
                let sent = hub.sent().await;
                sent.iter().any(|b| b.contains(text)).then_some(())
            })
            .await;
            let turn = store.conversation(c.id).await.unwrap().unwrap();
            let stop = Control::CancelMessage {
                id: given_as(&turn.latest_turn()),
                known: vec![heard_as(seq)],
            };
            let sid = c.id.to_string();
            // Last, so the turn doesn't take it in first.
            if let Some(since) = since {
                hub.record(&c, NoticeKind::Person, since).await;
            }
            let stopped = hub.overseer.live_turns.apply(&sid, stop).await;
            assert_eq!(stopped, Applied::Settled);
        };

        stops("Deploy the export.", Some("Is ticket 3 out?")).await;
        eventually("their newer words answered", async || {
            let sent = hub.sent().await;
            let newer = sent.iter().find(|b| b.contains("Is ticket 3 out?"))?;
            assert!(!newer.contains(AGAIN), "without what they stopped");
            Some(())
        })
        .await;
        let paused = async || store.conversation(c.id).await.unwrap().unwrap().pause;
        assert_eq!(paused().await, None);
        eventually("that turn over", async || {
            let rows = kept.inbox(c.id).await;
            rows.iter().all(|n| n.state == "done").then_some(())
        })
        .await;

        stops("Write the notes.", None).await;
        eventually("paused", async || paused().await).await;
        let rows = kept.inbox(c.id).await;
        assert_eq!(rows.last().unwrap().state, "pending", "kept for Resume");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_turn_its_runner_began_before_the_stop_never_goes_live_after_it() {
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::start(dir.path(), pool, &kept, &conversing("")).await;
        let c = hub.conversation().await;
        let hands = HubHands::new(&hub.crew, hub.bosses.clone());
        let Round::Run(work) = hands.before_round(&c).await.unwrap() else {
            panic!("nothing holds it");
        };

        stop_all(&hub.crew, &hub.bosses, None, PERSON, true)
            .await
            .unwrap();
        let ended = hands
            .run(
                &c,
                "Deploy the export.",
                &crate::boss::closing::BossTurn::new(c.latest_turn(), &[]),
                work,
            )
            .await;

        assert_eq!(ended, Ended::Unrun, "what it was given waits");
        assert!(
            !hub.sent()
                .await
                .iter()
                .any(|b| b.contains("Deploy the export.")),
            "the model was never asked"
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_persons_stop_of_one_conversation_outlasts_their_stop_of_all() {
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::start(dir.path(), pool, &kept, &conversing("")).await;
        let store = kept.store.as_ref();
        let c = hub.conversation().await;
        store.pause(c.id, PauseWhy::Stop, None).await.unwrap();

        stop_all(&hub.crew, &hub.bosses, None, PERSON, true)
            .await
            .unwrap();
        hub.tell(&c, NoticeKind::TurnEnd, "Ticket 4 finished.")
            .await;
        stop_all(&hub.crew, &hub.bosses, None, PERSON, false)
            .await
            .unwrap();
        hub.replica()
            .swept(std::time::Duration::ZERO)
            .await
            .unwrap();

        let paused = store.conversation(c.id).await.unwrap().unwrap().pause;
        assert_eq!(paused.map(|p| p.why), Some(PauseWhy::Stop));
        assert!(
            !hub.sent()
                .await
                .iter()
                .any(|b| b.contains("Ticket 4 finished.")),
            "still stopped, as the person left it"
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_hubs_own_token_stops_no_one() {
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::start(dir.path(), pool, &kept, &conversing("")).await;
        let c = hub.conversation().await;
        let gateway = hub_with(
            std::slice::from_ref(&hub.overseer),
            Some(hub.bosses.clone()),
        );
        let app = crate::boss::state::routes(Arc::clone(&gateway), Some(Arc::clone(&hub.crew)));

        for token in [Some(gateway.auth_token.as_str()), None] {
            let mut put =
                Request::put("/api/desk/boss/stop").header("content-type", "application/json");
            if let Some(token) = token {
                put = put.header("authorization", format!("Bearer {token}"));
            }
            let response = app
                .clone()
                .oneshot(put.body(Body::from(r#"{"stopped":true}"#)).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        }

        assert_eq!(kept.store.person_stopped(PERSON).await.unwrap(), None);
        let now = kept.store.conversation(c.id).await.unwrap().unwrap();
        assert_eq!(now.pause, None, "no one's stopped");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_turn_running_while_its_conversation_is_held_for_the_plan_is_cut_too() {
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::start(dir.path(), pool, &kept, &conversing("")).await;
        let store = kept.store.as_ref();
        let c = hub.conversation().await;
        hub.stalls("Deploy the export.").await;
        hub.tell(&c, NoticeKind::Person, "Deploy the export.").await;
        eventually("a turn running on it", async || {
            hub.sent()
                .await
                .iter()
                .any(|b| b.contains("Deploy the export."))
                .then_some(())
        })
        .await;
        let reset = Utc::now() + Duration::hours(2);
        store
            .pause(c.id, PauseWhy::Plan, Some(reset))
            .await
            .unwrap();

        stop_all(&hub.crew, &hub.bosses, None, PERSON, true)
            .await
            .unwrap();

        eventually("cut, what it held waiting", async || {
            let rows = kept.inbox(c.id).await;
            (rows[0].state == "pending" && rows[0].gives == 1).then_some(())
        })
        .await;
        let now = store.conversation(c.id).await.unwrap().unwrap();
        assert_eq!(
            (now.pause.map(|p| p.why), now.beneath.map(|p| p.why)),
            (Some(PauseWhy::GlobalStop), Some(PauseWhy::Plan))
        );
    })
    .await;
}
