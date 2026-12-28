//! §8 and §15: the person stops all their bosses' conversations. A turn
//! running is cut and what it held waits; nothing runs while the stop
//! lasts; letting them go on wakes each for what waited.

use serde_json::json;

use super::*;
use crate::boss::channels;
use crate::boss::closing::BossTurn;
use crate::boss::conversation::stop_all;
use crate::boss::hands::stopped_retired;
use crate::boss::limit::Round;
use crate::boss::runner::Ended;
use crate::boss::store::PauseWhy;
use crate::desk_crew::tests::hold_session;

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
                &BossTurn::new(c.latest_turn(), &[]),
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

/// The stop a thread's retiring sends reaches the turn that holds its
/// session, never the thread's own still waiting for it (VEL-153).
#[tokio::test(flavor = "multi_thread")]
async fn a_turn_whose_thread_is_retired_while_it_waits_for_its_session_never_goes_live() {
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let timing = Timing {
            free_within: std::time::Duration::from_secs(60),
            ..FAST
        };
        let hub = Hub::timed(dir.path(), pool, &kept, &conversing(""), timing).await;
        let main = hub.conversation().await;
        let sessions = hub.overseer.sessions.as_ref();
        let thread = channels::legacy(&hub.bosses, sessions, &main, None, "row-1").await;
        let hands = HubHands::new(&hub.crew, hub.bosses.clone());
        let Round::Run(work) = hands.before_round(&thread).await.unwrap() else {
            panic!("nothing holds it");
        };
        let (busy, _inbox) = hold_session(&hub.overseer, &thread.id.to_string()).await;

        let begun = Utc::now();
        let turn = BossTurn::new(thread.latest_turn(), &[]);
        let retired = async {
            channels::retire(&hub.bosses, main.id).await.unwrap();
            let stop = busy.cancel_token();
            let holder = async {
                stop.cancelled().await;
                drop(busy);
            };
            let now = kept.store.conversation(thread.id).await.unwrap().unwrap();
            assert!(now.child.is_some_and(|k| k.is_retired()));
            assert_eq!(now.pause, None, "retired, never paused");
            let sent = stopped_retired(Some(&hub.overseer), std::slice::from_ref(&thread));
            tokio::join!(sent, holder);
        };
        let (ended, ()) = tokio::join!(
            hands.run(&thread, "Deploy the export.", &turn, work),
            retired
        );

        assert_eq!(ended, Ended::Unrun);
        let steps = turn.steps_taken(begun).concat();
        assert!(steps.contains("live="), "it had its session: {steps}");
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
