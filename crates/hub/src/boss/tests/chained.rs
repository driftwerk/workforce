//! §15.1: a goal of three chained tickets, driven to done by the boss from
//! what its sessions and watches tell it, with nothing given twice.

use serde_json::json;

use super::*;
use crate::boss::store::ItemKind;

#[tokio::test(flavor = "multi_thread")]
async fn three_chained_tickets_are_driven_to_done_and_nothing_is_given_twice() {
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::start(dir.path(), pool, &kept, &conversing("")).await;
        let store = kept.store.as_ref();
        let c = hub.conversation().await;

        hub.calls(
            "Ship tickets A, B and C",
            "crew.work",
            work(
                "add",
                json!({
                    "kind": "goal",
                    "title": "Ship A, B and C",
                    "tasks": [{ "title": "Ticket A" }, { "title": "Ticket B" }, { "title": "Ticket C" }],
                }),
            ),
        )
        .await;
        hub.tell(
            &c,
            NoticeKind::Person,
            "Ship tickets A, B and C in order; merge each once its checks are green.",
        )
        .await;
        let goal = item_in(store, c.id, "Ship A, B and C", ItemState::Open).await;
        assert_eq!(goal.kind, ItemKind::Goal);

        for (ticket, number) in [("A", 10), ("B", 11), ("C", 12)] {
            let task = item_in(store, c.id, &format!("Ticket {ticket}"), ItemState::Open).await;
            hub.calls(
                &format!("Opened PR #{number}"),
                "crew.work",
                work(
                    "update",
                    json!({ "id": task.id, "state": "waiting", "pr": format!("acme/web#{number}"), "waits_on": format!("CI on PR #{number}") }),
                ),
            )
            .await;
            let session = opens_pr(&hub, dir.path(), ticket, number).await;
            let waiting = item_in(store, c.id, &task.title, ItemState::Waiting).await;
            assert_eq!(waiting.pr.as_deref(), Some(format!("acme/web#{number}").as_str()));

            let w = pr_watch(c.id, number, task.id, session);
            store.open_watch(&w, 10).await.unwrap();
            let evidence = format!("merged-{number}-green");
            hub.calls(
                &format!("Your watch on PR #{number} in acme/web"),
                "crew.work",
                work("done", json!({ "id": task.id, "evidence": evidence })),
            )
            .await;
            let told = match ticket {
                "C" => {
                    hub.calls(
                        &evidence,
                        "crew.work",
                        work("done", json!({ "id": goal.id, "evidence": "all-three-merged" })),
                    )
                    .await;
                    "all-three-merged"
                }
                _ => evidence.as_str(),
            };
            let said = format!("Ticket {ticket} is merged (PR #{number}) and done.");
            hub.calls(told, "crew.tell_person", json!({ "text": said })).await;
            let (one, two) = (hub.poller(), hub.poller());
            let (a, b) = tokio::join!(one.pass(), two.pass());
            assert_eq!(a.unwrap() + b.unwrap(), 1, "one poller looked at it");
            item_in(store, c.id, &task.title, ItemState::Done).await;
            eventually("the person told", async || (hub.posted(&said) == 1).then_some(())).await;
        }

        let goal = item_in(store, c.id, "Ship A, B and C", ItemState::Done).await;
        assert_eq!(goal.evidence.as_deref(), Some("all-three-merged"));
        assert!(store.watches(c.id).await.unwrap().is_empty(), "each ended once");
        let rows = eventually("every notice kept", async || {
            let rows = kept.inbox(c.id).await;
            rows.iter().all(|r| r.state == "done").then_some(rows)
        })
        .await;
        let of = |kind: &str| rows.iter().filter(|r| r.kind == kind).count();
        assert_eq!((of("person"), of("turn_end"), of("watch_end")), (1, 3, 3), "{rows:?}");
        assert!(rows.iter().all(|r| r.gives == 1), "each given once: {rows:?}");
        let sent = hub.sent().await;
        assert!(!sent.iter().any(|b| b.contains("(again")), "nothing was lost");
        for (ticket, number) in [("A", 10), ("B", 11), ("C", 12)] {
            assert_eq!(
                hub.posted(&format!("Ticket {ticket} is merged (PR #{number}) and done.")),
                1
            );
        }
    })
    .await;
}
