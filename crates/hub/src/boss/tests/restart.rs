//! §15.2: the hub restarts mid-plan. Main goes on where it was, on what
//! its lost turn was given, and its Watch on what came while it was away,
//! hearing of the session the hub lost with it mid-turn, never of one lost
//! idle.

use serde_json::json;

use super::*;
use crate::boss::store::PauseWhy;
use crate::boss::work::asks;

/// What the person said last before the hub went.
const SAID: &str = "Keep ticket B small.";
/// What only a request of main's says: it alone is given the person's
/// words as theirs, which Watch may read on the work list.
const TO_MAIN: &str = "the person wrote to you";

#[tokio::test(flavor = "multi_thread")]
async fn a_restart_mid_plan_goes_on_where_it_was_and_tells_of_a_session_lost_with_the_hub() {
    restarted_mid_plan(false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restart_mid_plan_goes_on_the_same_when_watch_asks_its_model_first() {
    restarted_mid_plan(true).await;
}

/// The scenario, main and Watch woken side by side once the hub is back; or,
/// when `watch_first`, main only once Watch's model was sent a request that
/// shows the person's words too.
async fn restarted_mid_plan(watch_first: bool) {
    on_postgres(|pool, kept| async move {
        let (first, second) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let hub = Hub::start(first.path(), pool.clone(), &kept, &conversing("")).await;
        let store = kept.store.as_ref();
        let c = hub.conversation().await;
        let watch = hub.watch().await;
        hub.calls(
            "Ship tickets A and B",
            "crew.work",
            work(
                "add",
                json!({ "kind": "goal", "title": "Ship A and B", "tasks": [{ "title": "Ticket A" }, { "title": "Ticket B" }] }),
            ),
        )
        .await;
        hub.tell(&c, NoticeKind::Person, "Ship tickets A and B in order.")
            .await;
        let a = item_in(store, c.id, "Ticket A", ItemState::Open).await;
        let b = item_in(store, c.id, "Ticket B", ItemState::Open).await;
        let watched = pr_watch(c.id, 10, a.id, Uuid::new_v4());
        store
            .open_watch(
                &Watch {
                    next_poll_at: Utc::now() + Duration::hours(1),
                    ..watched.clone()
                },
                10,
            )
            .await
            .unwrap();

        eventually("the first turn kept", async || {
            let rows = kept.inbox(c.id).await;
            rows.iter().all(|r| r.state == "done").then_some(())
        })
        .await;

        // The hub goes mid-turn, the turn given what the person said last;
        // ticket A's session ends its turn while it is away, and ticket B's
        // is working when it is gone.
        hub.cancel.cancel();
        let said = hub.record(&c, NoticeKind::Person, SAID).await;
        let running = format!("{}:{}", c.id, store.begin_turn(c.id).await.unwrap());
        assert_eq!(store.give(c.id, &[said], &running).await.unwrap(), [said]);
        opens_pr(&hub, first.path(), "A", 10).await;
        let working = new_session(&hub.d, first.path(), "ticket-B").await;
        let url = hook_url(first.path(), working.id).await;
        for event in [
            json!({"hook_event_name": "SessionStart", "session_id": working.id.to_string()}),
            json!({"hook_event_name": "UserPromptSubmit", "prompt": "Do ticket B."}),
        ] {
            hook(&url, event).await;
        }
        eventually("ticket A's turn end, kept for the hub's return", async || {
            let rows = kept.inbox(watch.id).await;
            rows.iter()
                .any(|r| r.kind == "turn_end" && r.state == "pending")
                .then_some(())
        })
        .await;
        for away in [c.id, watch.id] {
            kept.earlier(away, std::time::Duration::from_secs(60)).await;
        }

        hub.calls(
            "Opened PR #10",
            "crew.work",
            work(
                "update",
                json!({ "id": a.id, "state": "waiting", "pr": "acme/web#10" }),
            ),
        )
        .await;
        hub.calls(
            "acme/web#10",
            "crew.work",
            work("update", json!({ "id": b.id, "state": "doing", "holder": "boss" })),
        )
        .await;
        if watch_first {
            // The lost turn had put the words on the work list, as a turn does
            // with those it is given. This pause, unlike a Stop, holds main
            // alone.
            let given = store.noticed(c.id, SAID).await.unwrap().unwrap();
            asks::track(store, &c, &[given]).await.unwrap();
            store.pause(c.id, PauseWhy::Failing, None).await.unwrap();
        }
        let hub = hub.again(second.path(), pool, &kept).await;
        if watch_first {
            let request = eventually("Watch's request with the words", async || {
                hub.sent().await.into_iter().find(|b| b.contains(SAID))
            })
            .await;
            assert!(!request.contains(TO_MAIN), "Watch's, not main's: {request}");
            store.resume(c.id, &[PauseWhy::Failing]).await.unwrap();
            hub.bosses.bus.kick(c.id).await;
        }

        item_in(store, c.id, "Ticket A", ItemState::Waiting).await;
        item_in(store, c.id, "Ticket B", ItemState::Doing).await;
        let resumed = eventually("main's first turn after the restart", async || {
            hub.sent()
                .await
                .into_iter()
                .find(|body| body.contains(TO_MAIN) && body.contains(SAID))
        })
        .await;
        assert!(
            resumed.contains(&format!("{TO_MAIN} {AGAIN}:\\n{SAID}")),
            "what the lost turn was given, said maybe seen: {resumed}"
        );
        assert_eq!(
            hub.bosses.store.find(&c.key).await.unwrap().map(|c| c.id),
            Some(c.id),
            "the same conversation"
        );
        let lost = eventually("the session lost with the hub told", async || {
            hub.sent()
                .await
                .into_iter()
                .find(|body| body.contains("was lost when the hub restarted"))
        })
        .await;
        assert!(lost.contains("ticket-B"), "{lost}");
        let watches = store.watches(c.id).await.unwrap();
        assert_eq!(
            watches.iter().map(|w| w.id).collect::<Vec<_>>(),
            [watched.id],
            "its watch waits on"
        );
        let kept_all = async |id: Uuid| {
            eventually("every notice kept", async || {
                let rows = kept.inbox(id).await;
                rows.iter().all(|r| r.state == "done").then_some(rows)
            })
            .await
        };
        let rows = kept_all(c.id).await;
        assert!(
            rows.iter()
                .all(|r| r.kind != "turn_end" && r.kind != "failed"),
            "main hears no session: {rows:?}"
        );
        assert_eq!(
            resumed.matches(AGAIN).count(),
            rows.iter().filter(|r| r.gives > 1).count(),
            "only what a lost turn was given may have been seen: {resumed}"
        );
        let failed = kept.texts(watch.id, "failed").await;
        assert!(
            matches!(failed.as_slice(), [one] if one.contains("ticket-B") && !one.contains("ticket-A")),
            "only the session lost mid-turn: {failed:?}"
        );
        kept_all(watch.id).await;
    })
    .await;
}
