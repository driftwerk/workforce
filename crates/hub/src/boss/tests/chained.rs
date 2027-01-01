//! §15.1: a goal of three chained tickets, driven to done by the boss from
//! what its sessions and watches tell its Watch, with nothing given twice.

use serde_json::json;

use super::*;
use crate::boss::store::ItemKind;

/// The hub's log, from info up, in this test's output, which is shown when
/// it fails: a turn that failed, was tried again or was put off is said
/// only there. For the whole process, as the hub's tasks run on any thread.
pub(super) fn logged() {
    let _ = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_max_level(tracing::Level::INFO)
        .with_test_writer()
        .try_init();
}

/// [`eventually`], over the same wait, a failure saying `state` too: how
/// things stood then.
pub(super) async fn eventually_or(
    what: &str,
    mut check: impl AsyncFnMut() -> Option<()>,
    state: impl AsyncFnOnce() -> String,
) {
    for _ in 0..400 {
        if check().await.is_some() {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("{what} never happened{}", state().await);
}

/// [`Kept::inbox`], or why it couldn't be read.
async fn inbox_read(kept: &Kept, conversation: Uuid) -> eyre::Result<Vec<Row>> {
    let rows = kept
        .rows
        .get()
        .await?
        .query(
            "SELECT kind, state, gives FROM inbox WHERE conversation = $1 ORDER BY seq",
            &[&conversation],
        )
        .await?;
    Ok(rows
        .iter()
        .map(|r| Row {
            kind: r.get(0),
            state: r.get(1),
            gives: r.get(2),
        })
        .collect())
}

impl Hub {
    /// How `c` stands, for a failure to say: its DM's rows; the end of each
    /// of the last requests its model was sent and which carried `marker`,
    /// where a refused call or one whose answer was dropped shows; its
    /// notices; and its turns, pause and last failure.
    pub(super) async fn standing(&self, c: Uuid, kept: &Kept, marker: &str) -> String {
        const REQUESTS: usize = 8;
        const WITHIN: std::time::Duration = std::time::Duration::from_secs(5);
        let clip = |text: String| text.chars().take(2000).collect::<String>();
        let found = self.overseer.sessions.find(DESK_CHANNEL, PERSON);
        let unread = found.as_ref().err().map(|e| format!("{e:#}"));
        let dm: Vec<String> = found
            .ok()
            .flatten()
            .into_iter()
            .flat_map(|dm| dm.messages)
            .map(|m| {
                let turn = m.desk.and_then(|d| d.turn);
                clip(format!(
                    "{} {} turn {turn:?}: {}",
                    m.timestamp, m.id, m.content
                ))
            })
            .collect();
        let sent = self.sent().await;
        let carried: Vec<usize> = (0..sent.len())
            .filter(|&n| sent[n].contains(marker))
            .collect();
        let ends: Vec<String> = sent
            .iter()
            .enumerate()
            .skip(sent.len().saturating_sub(REQUESTS))
            .map(|(n, body)| {
                let body: Value = serde_json::from_str(body).unwrap_or_default();
                let messages: Vec<&Value> = body["messages"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|m| m["role"] != "system")
                    .collect();
                let end: Vec<String> = messages[messages.len().saturating_sub(2)..]
                    .iter()
                    .map(|m| clip(m.to_string()))
                    .collect();
                format!("{n}, stream {}: {}", body["stream"], end.join("\n   "))
            })
            .collect();
        // Within a time, so a Postgres that doesn't answer is said too.
        let notices = tokio::time::timeout(WITHIN, inbox_read(kept, c)).await;
        let conversation = tokio::time::timeout(WITHIN, kept.store.conversation(c)).await;
        let pools = workforce_postgres::PoolBudget::now(0).shares;
        format!(
            "\nDM, unread for {unread:?}: {dm:#?}\nrequests carrying {marker:?}: {carried:?} of {}, the last:\n{}\nnotices: {notices:?}\nconversation: {conversation:?}\npools: {pools:?}",
            sent.len(),
            ends.join("\n")
        )
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn three_chained_tickets_are_driven_to_done_and_nothing_is_given_twice() {
    logged();
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::start(dir.path(), pool, &kept, &conversing("")).await;
        let store = kept.store.as_ref();
        let c = hub.conversation().await;
        let watch = hub.watch().await;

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
            hub.calls(
                told,
                "crew.tell_person",
                json!({ "text": said, "about": task.id }),
            )
            .await;
            let (one, two) = (hub.poller(), hub.poller());
            let (a, b) = tokio::join!(one.pass(), two.pass());
            assert_eq!(a.unwrap() + b.unwrap(), 1, "one poller looked at it");
            item_in(store, c.id, &task.title, ItemState::Done).await;
            eventually_or(
                &format!("the person told of ticket {ticket}"),
                async || (hub.told(&c, &said).await == 1).then_some(()),
                async || hub.standing(c.id, &kept, told).await,
            )
            .await;
        }

        let goal = item_in(store, c.id, "Ship A, B and C", ItemState::Done).await;
        assert_eq!(goal.evidence.as_deref(), Some("all-three-merged"));
        assert!(store.watches(c.id).await.unwrap().is_empty(), "each ended once");
        let rows = eventually("every notice kept", async || {
            let mut rows = kept.inbox(c.id).await;
            rows.extend(kept.inbox(watch.id).await);
            rows.iter().all(|r| r.state == "done").then_some(rows)
        })
        .await;
        let of = |kind: &str| rows.iter().filter(|r| r.kind == kind).count();
        assert_eq!((of("person"), of("turn_end"), of("watch_end")), (1, 3, 3), "{rows:?}");
        assert!(
            kept.inbox(c.id)
                .await
                .iter()
                .all(|r| r.kind != "turn_end" && r.kind != "watch_end"),
            "main hears no session nor watch"
        );
        assert!(rows.iter().all(|r| r.gives == 1), "each given once: {rows:?}");
        let sent = hub.sent().await;
        assert!(!sent.iter().any(|b| b.contains(AGAIN)), "nothing was lost");
        for (ticket, number) in [("A", 10), ("B", 11), ("C", 12)] {
            assert_eq!(
                hub.told(
                    &c,
                    &format!("Ticket {ticket} is merged (PR #{number}) and done.")
                )
                .await,
                1
            );
        }
    })
    .await;
}

/// A turn given the person's words beside another notice, which told them
/// where it stood and so left their words unanswered, its closing words
/// reaching no one, has the turn after it told what it told them, in a
/// note of the hub's in their DM that they never see: what reached them is
/// there once, though the note says it too.
#[tokio::test(flavor = "multi_thread")]
async fn what_a_turn_told_the_person_is_posted_once_though_the_next_turn_is_told_it() {
    const ASKED: &str = "How is ticket A going?";
    const SAID: &str = "Ticket A is waiting on its checks.";
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::start(dir.path(), pool, &kept, &conversing("")).await;
        let c = hub.conversation().await;
        hub.calls(ASKED, "crew.tell_person", json!({ "text": SAID }))
            .await;
        // Main hears only the person (DW-1302 §3.2): their words in a
        // session it runs are what comes beside their words to it.
        hub.record(
            &c,
            NoticeKind::PersonElsewhere,
            "The person wrote into ticket B's session, which you run.",
        )
        .await;
        hub.tell(&c, NoticeKind::Person, ASKED).await;
        let saying = |hidden: bool| {
            hub.overseer
                .sessions
                .find(DESK_CHANNEL, PERSON)
                .unwrap()
                .map_or(0, |dm| {
                    dm.messages
                        .iter()
                        .filter(|m| m.content.contains(SAID))
                        .filter(|m| crate::desk_surface::hub_note(m.content.trim()) == hidden)
                        .count()
                })
        };
        eventually("the next turn told what this one told them", async || {
            (saying(true) == 1).then_some(())
        })
        .await;
        assert_eq!(saying(false), 1, "told them once");
        assert_eq!(hub.posted(SAID), 1);
    })
    .await;
}
