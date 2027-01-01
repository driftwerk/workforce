//! §8 and §15: the person stops all their bosses' conversations. A turn
//! running is cut and what it held waits; nothing runs while the stop
//! lasts; letting them go on wakes each for what waited.

use serde_json::json;

use super::*;
use crate::boss::conversation::stop_all;
use crate::boss::limit::Round;
use crate::boss::runner::Ended;
use crate::boss::store::{NoticeState, PauseWhy};
use crate::desk_phones::messages::given_in;
use crate::hub_core::live_turns::Applied;

#[tokio::test(flavor = "multi_thread")]
async fn a_stop_of_all_cuts_the_turn_running_and_going_on_again_gives_what_waited() {
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::start(dir.path(), pool, &kept, &conversing("")).await;
        let store = kept.store.as_ref();
        let c = hub.conversation().await;
        let sorted = |mut ids: Vec<Uuid>| {
            ids.sort();
            ids
        };
        let family = sorted(vec![c.id, hub.watch().await.id]);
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
        assert_eq!(sorted(stopped), family, "main and its Watch");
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

        hub.tell(&c, NoticeKind::Person, "Ship ticket 3 too.").await;
        hub.replica()
            .swept(std::time::Duration::ZERO)
            .await
            .unwrap();
        assert!(
            !hub.sent()
                .await
                .iter()
                .any(|b| b.contains("Ship ticket 3 too.")),
            "nothing runs while stopped"
        );
        assert_eq!(kept.inbox(c.id).await[1].gives, 0);

        let said = "Back on the export and ticket 3.";
        hub.calls(
            "Ship ticket 3 too.",
            "crew.tell_person",
            json!({ "text": said }),
        )
        .await;
        let resumed = stop_all(&hub.crew, &hub.bosses, None, PERSON, false)
            .await
            .unwrap();
        assert_eq!(sorted(resumed), family);
        eventually("told once going on", async || {
            (hub.posted(said) == 1).then_some(())
        })
        .await;
        let given = hub
            .sent()
            .await
            .into_iter()
            .find(|b| b.contains("Ship ticket 3 too."))
            .unwrap();
        assert!(
            given.contains("Deploy the export.") && given.contains(AGAIN),
            "what the cut turn held, said maybe seen: {given}"
        );
        assert_eq!(store.conversation(c.id).await.unwrap().unwrap().pause, None);
    })
    .await;
}

impl Hub {
    /// Has a turn of `c` stall on the person's `text`, and stops it for that
    /// message as their phone does, `since` said just before: what the stop
    /// came to.
    async fn stops_for(&self, c: &Conversation, text: &str, since: Option<&str>) -> Applied {
        let store = self.bosses.store.as_ref();
        self.stalls(text).await;
        self.tell(c, NoticeKind::Person, text).await;
        eventually("a turn running on it", async || {
            let sent = self.sent().await;
            sent.iter().any(|b| b.contains(text)).then_some(())
        })
        .await;
        if let Some(since) = since {
            self.record(c, NoticeKind::Person, since).await;
        }
        let sid = c.id.to_string();
        eventually("the stop to be certain", async || {
            let now = store.conversation(c.id).await.unwrap().unwrap();
            let given = store.given(c.id, &now.latest_turn()).await.unwrap();
            match given_in(&given, &now, text) {
                Ok(stop) => {
                    let stopped = self.overseer.live_turns.apply(&sid, stop.into()).await;
                    // Something reached the turn since it was looked at.
                    (stopped != Applied::Newer).then_some(stopped)
                }
                Err(why) => Some(why),
            }
        })
        .await
    }
}

/// A turn stopped for one message goes on at once to what the person said
/// as it was stopped, without that message. It isn't stopped once it has
/// their newer words.
#[tokio::test(flavor = "multi_thread")]
async fn a_turn_stopped_for_one_message_goes_on_to_what_the_person_said_since() {
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::start(dir.path(), pool, &kept, &conversing("")).await;
        let c = hub.conversation().await;
        let since = "Is ticket 3 out?";
        let stopped = hub.stops_for(&c, "Deploy the export.", Some(since)).await;
        if stopped == Applied::Newer {
            let given = kept.store.noticed(c.id, since).await.unwrap().unwrap();
            assert_eq!(given.state, NoticeState::Given);
            return;
        }
        assert_eq!(stopped, Applied::Settled);
        eventually("their newer words answered", async || {
            let sent = hub.sent().await;
            let newer = sent.iter().find(|b| b.contains(since))?;
            assert!(!newer.contains(AGAIN), "without what they stopped");
            Some(())
        })
        .await;
        let c = kept.store.conversation(c.id).await.unwrap().unwrap();
        assert_eq!(c.pause, None);
    })
    .await;
}

/// Stopped for one message with nothing said since, a boss is paused as by
/// any Stop.
#[tokio::test(flavor = "multi_thread")]
async fn a_turn_stopped_for_the_persons_last_message_pauses_its_boss() {
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::start(dir.path(), pool, &kept, &conversing("")).await;
        let c = hub.conversation().await;
        let text = "Write the notes.";
        assert_eq!(hub.stops_for(&c, text, None).await, Applied::Settled);
        eventually("paused", async || {
            let now = kept.store.conversation(c.id).await.unwrap().unwrap();
            now.pause.filter(|p| p.why == PauseWhy::Stop)
        })
        .await;
        let waits = kept.store.noticed(c.id, text).await.unwrap().unwrap();
        assert_eq!(waits.state, NoticeState::Pending, "kept for Resume");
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
        hub.tell(&c, NoticeKind::Person, "Ship ticket 4.").await;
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
                .any(|b| b.contains("Ship ticket 4.")),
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
