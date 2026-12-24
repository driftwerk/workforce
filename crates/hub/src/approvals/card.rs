//! Asking a routed approval on Desk: as one of a batch, the requests of one
//! person, for one agent, action and connection, in one place, asked on one
//! card. The first request of a batch with no card standing opens one (a
//! Desk message, claimed first-wins across replicas); the rest join it, and
//! the card reads them live, so nothing is posted or edited for them. A
//! request asked nowhere on Desk is still batched, for the Floor to group.
//! Where a request is asked is [`super::place`]'s to say.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use sha2::{Digest, Sha256};
use uuid::Uuid;
use workforce_agent::tools::registry::ToolRegistry;
use workforce_agent::tools::view::{approval_view, ApprovalView};
use workforce_common::channels::desk::{DeliveryKind, DeskBatch, DeskTarget};

use super::place::Place;
use super::store::{ApprovalCard, PendingApproval, PendingApprovalStore};
use crate::agent_registry::AgentRegistry;
use crate::desk_surface::{Delivery, Stamp};
use crate::serve::AgentService;

/// What separates the parts of a batch's and a card's ids.
const SEPARATOR: char = '\u{241f}';

/// The batch of `person`'s requests for `agent` to call `tool` on
/// `connection`, asked at `place` (as [`Place::key`] says it).
pub(crate) fn batch_id(
    person: &str,
    agent: &str,
    tool: &str,
    connection: Option<&str>,
    place: &str,
) -> String {
    let said =
        [person, agent, tool, connection.unwrap_or_default(), place].join(&SEPARATOR.to_string());
    hex::encode(Sha256::digest(said.as_bytes()))[..32].to_string()
}

/// The Desk message the card of `batch` standing since `since` is: the same
/// on every replica, so a repeat delivery of it is kept once.
pub(crate) fn message_id(batch: &str, since: DateTime<Utc>) -> String {
    let said = format!("{batch}{SEPARATOR}{}", since.to_rfc3339());
    Uuid::new_v5(&Uuid::NAMESPACE_OID, said.as_bytes()).to_string()
}

/// The agent that asked `row`, by its display name, and the call as its
/// card shows it: from the agent's own tools, else from its name alone.
pub(crate) fn shown(
    registry: &Arc<AgentRegistry>,
    row: &PendingApproval,
) -> (String, ApprovalView) {
    let service = super::resume::resume_service(registry, row);
    let view = view_of(service.as_ref().map(|s| s.tools.as_ref()), row);
    let name = service
        .as_ref()
        .filter(|s| s.agent_id.as_str() == row.agent_id)
        .map_or_else(
            || workforce_desk::crew::shown_name(&row.agent_id, None, false),
            |s| crate::desk_crew::name_of(s),
        );
    (name, view)
}

/// How `row`'s card shows its call: a person's grant ask as the hub kept
/// it, any other from the agent's own `tools`, else from its name alone.
fn view_of(tools: Option<&ToolRegistry>, row: &PendingApproval) -> ApprovalView {
    super::grant::Ask::of_row(row).map_or_else(
        || {
            tools.map_or_else(
                || {
                    ApprovalView::from_schema(
                        &row.tool_name,
                        "",
                        &serde_json::Value::Null,
                        &row.tool_input,
                    )
                },
                |tools| approval_view(tools, &row.tool_name, &row.tool_input),
            )
        },
        |ask| ask.view(),
    )
}

/// How a request's card names the agent that asks and what it wants to
/// do, where it came from and why it asks; in a boss's chat, that only the
/// person decides it.
pub(crate) fn asking(
    agent: &str,
    view: &ApprovalView,
    row: &PendingApproval,
    boss: Option<&str>,
) -> String {
    let from = row
        .source
        .as_ref()
        .map(|source| format!("From {}.", source.said()));
    [
        Some(format!("{agent} wants to {}.", view.action.sentence(1))),
        from,
        Some(row.reason.trim().to_string()).filter(|reason| !reason.is_empty()),
        boss.map(|boss| format!("Only you can decide this; {boss} won't decide it for you.")),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join("\n")
}

/// Ask `row` of `person` at `place`, recording them as its approver: else,
/// with no one to ask, batch it for the Floor alone. Whether it is asked on
/// a Desk card: it opened one, joined the one standing, or was on it
/// already.
pub(crate) async fn ask(
    svc: &Arc<AgentService>,
    store: &Arc<dyn PendingApprovalStore>,
    row: &PendingApproval,
    person: Option<&str>,
    place: Place,
) -> bool {
    let view = view_of(Some(&svc.tools), row);
    let batch = batch_id(
        person.unwrap_or(&row.requester_id),
        &row.agent_id,
        &row.tool_name,
        super::grant::apart(row).or(view.connection.as_deref()),
        &place.key(&row.agent_id),
    );
    let Some(person) = person else {
        return floored(store, row, &batch);
    };
    if let Err(e) = store.add_target(&row.request_id, person, "") {
        tracing::warn!(error = %e, request = %row.request_id, "failed to record the Desk approver");
        return false;
    }
    let (outbox, target, boss) = match place {
        Place::Floor => {
            super::approvers_changed([person]);
            return floored(store, row, &batch);
        }
        Place::Conversation(target) => (Arc::clone(svc), target, None),
        Place::Chat {
            outbox,
            target,
            boss,
        } => (outbox, target, boss),
    };
    let proposed = ApprovalCard {
        agent: outbox.agent_id.to_string(),
        owner: person.to_string(),
        channel: target.channel.clone(),
        place: target.place.clone(),
        message_id: message_id(&batch, row.created_at),
        opener: row.request_id.clone(),
        since: row.created_at,
    };
    let standing = store.claim_card(&row.request_id, &batch, &proposed);
    super::approvers_changed([person]);
    let standing = match standing {
        Ok(standing) => standing,
        Err(e) => {
            tracing::warn!(error = %e, request = %row.request_id, "failed to claim a routed approval's card");
            return false;
        }
    };
    if standing.opener != row.request_id || row.card.as_ref() == Some(&standing) {
        return true;
    }
    let boss_name = boss.as_ref().map(|_| crate::desk_crew::name_of(&outbox));
    let text = asking(
        &crate::desk_crew::name_of(svc),
        &view,
        row,
        boss_name.as_deref(),
    );
    post(&outbox, store, &batch, &standing, row, text, boss).await
}

/// Post the message of `batch`'s card `card`, opened by `row`, saying
/// `text`, in its conversation, weighed as `stamp` says ([`weighed`]), and
/// record it posted: whether it was. One left unposted is posted again by [`repost`].
async fn post(
    outbox: &Arc<AgentService>,
    store: &Arc<dyn PendingApprovalStore>,
    batch: &str,
    card: &ApprovalCard,
    row: &PendingApproval,
    text: String,
    stamp: Option<Stamp>,
) -> bool {
    let delivery = Delivery {
        request_id: Some(row.request_id.clone()),
        batch: Some(DeskBatch {
            id: batch.to_string(),
            since: card.since,
            card: card.message_id.clone(),
        }),
        stamp: weighed(outbox, stamp).await,
        ..Delivery::text(DeliveryKind::Approval, text)
    };
    let target = DeskTarget {
        place: card.place.clone(),
        channel: card.channel.clone(),
        device: None,
        spoken: false,
    };
    let posted = crate::desk_surface::deliver_as(
        outbox,
        &card.owner,
        &target,
        delivery,
        card.message_id.clone(),
    )
    .await;
    match posted {
        Ok(_) => {
            if let Err(e) = store.card_posted(batch, card.since) {
                tracing::warn!(error = %e, %batch, "failed to record a routed approval's card posted");
            }
            true
        }
        Err(e) => {
            tracing::warn!(error = %e, request = %row.request_id, "failed to ask for approval on Desk; its card is posted again later");
            false
        }
    }
}

/// How a card of `outbox`'s weighed as `stamp` notifies: quietly while the
/// person's Needs you list carries it, its item's popup the one alert of it.
async fn weighed(outbox: &AgentService, stamp: Option<Stamp>) -> Option<Stamp> {
    #[cfg(feature = "postgres")]
    {
        if let Some((crew, _)) = crate::desk_crew::for_agent(outbox) {
            if crew.carries_approvals().await {
                return Some(Stamp {
                    notify: false,
                    ..stamp.unwrap_or(Stamp::QUIET)
                });
            }
        }
    }
    #[cfg(not(feature = "postgres"))]
    let _ = outbox;
    stamp
}

/// `row`, asked on no Desk card, kept in `batch` for the Floor to group.
fn floored(store: &Arc<dyn PendingApprovalStore>, row: &PendingApproval, batch: &str) -> bool {
    if let Err(e) = store.set_batch(&row.request_id, batch) {
        tracing::warn!(error = %e, request = %row.request_id, "failed to batch a routed approval");
    }
    false
}

/// How long a card's posting is left to finish before it is tried again.
const REPOST_AFTER: chrono::Duration = chrono::Duration::minutes(2);

/// Post again, at `now`, each card left unposted (its posting failed, or
/// the hub stopped between claiming it and posting it) that a pending
/// request is still on, for its oldest pending one: each taken by one
/// replica only, and its message the same whoever posts it.
pub(crate) async fn repost(
    registry: &Arc<AgentRegistry>,
    store: &Arc<dyn PendingApprovalStore>,
    now: DateTime<Utc>,
) {
    let due = match store.unposted_cards(now - REPOST_AFTER, now) {
        Ok(due) => due,
        Err(e) => {
            tracing::warn!(error = %e, "reading the routed approvals' unposted cards failed");
            return;
        }
    };
    for (batch, card) in due {
        let opener = match store.batch(&batch, &card.owner, card.since, &card.message_id) {
            Ok(rows) => match rows.into_iter().find(PendingApproval::is_pending) {
                Some(row) => row,
                None => continue,
            },
            Err(e) => {
                tracing::warn!(error = %e, %batch, "reading an unposted card's requests failed");
                continue;
            }
        };
        let Some(outbox) = registry.get(&card.agent) else {
            tracing::warn!(%batch, agent = %card.agent, "an unposted card's agent is gone");
            continue;
        };
        let (name, view) = shown(registry, &opener);
        let boss = (card.agent != opener.agent_id).then(|| {
            let stamp = super::resume::resume_service(registry, &opener)
                .and_then(|asker| super::place::restamp(&asker, &card, now))
                .unwrap_or(Stamp::QUIET);
            (crate::desk_crew::name_of(&outbox), stamp)
        });
        let text = asking(
            &name,
            &view,
            &opener,
            boss.as_ref().map(|(n, _)| n.as_str()),
        );
        post(
            &outbox,
            store,
            &batch,
            &card,
            &opener,
            text,
            boss.map(|(_, stamp)| stamp),
        )
        .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use workforce_agent::runner::{RunKind, RunSource};
    use workforce_common::channels::desk::{DeskPlace, DeskTarget};

    fn target(channel: &str) -> DeskTarget {
        DeskTarget {
            place: DeskPlace::Dm { thread: None },
            channel: channel.into(),
            device: None,
            spoken: false,
        }
    }

    #[test]
    fn a_batch_is_one_person_agent_action_connection_and_place() {
        let at = |place: &Place| place.key("robin");
        let books = Place::Conversation(target("desk:dm-1"));
        let one = batch_id(
            "p1",
            "robin",
            "freeagent.explain",
            Some("Acme"),
            &at(&books),
        );
        assert_eq!(one.len(), 32);
        assert_eq!(
            one,
            batch_id(
                "p1",
                "robin",
                "freeagent.explain",
                Some("Acme"),
                &at(&books)
            )
        );
        for other in [
            batch_id(
                "p2",
                "robin",
                "freeagent.explain",
                Some("Acme"),
                &at(&books),
            ),
            batch_id("p1", "sam", "freeagent.explain", Some("Acme"), &at(&books)),
            batch_id(
                "p1",
                "robin",
                "freeagent.unexplain",
                Some("Acme"),
                &at(&books),
            ),
            batch_id(
                "p1",
                "robin",
                "freeagent.explain",
                Some("Other"),
                &at(&books),
            ),
            batch_id("p1", "robin", "freeagent.explain", None, &at(&books)),
            batch_id(
                "p1",
                "robin",
                "freeagent.explain",
                Some("Acme"),
                &at(&Place::Floor),
            ),
            batch_id(
                "p1",
                "robin",
                "freeagent.explain",
                Some("Acme"),
                &at(&Place::Conversation(target("desk:dm-2"))),
            ),
        ] {
            assert_ne!(one, other);
        }
    }

    #[test]
    fn a_cards_message_is_its_batch_and_since() {
        let since = Utc::now();
        assert_eq!(message_id("b1", since), message_id("b1", since));
        assert_ne!(message_id("b1", since), message_id("b2", since));
        assert_ne!(
            message_id("b1", since),
            message_id("b1", since + chrono::Duration::seconds(1))
        );
    }

    #[test]
    fn the_card_says_who_wants_what_from_where_and_why() {
        let view = ApprovalView::from_schema(
            "freeagent.bank_transaction_explanation_create",
            "",
            &serde_json::Value::Null,
            &serde_json::json!({}),
        );
        let row = PendingApproval {
            source: Some(RunSource::new(RunKind::Job, "j1", "Daily books")),
            reason: "Writes to your books".into(),
            ..super::super::store::pending_fixture("r1")
        };
        assert_eq!(
            asking("Robin", &view, &row, None),
            "Robin wants to create a bank transaction explanation in FreeAgent.\n\
             From the scheduled job “Daily books”.\nWrites to your books"
        );
        assert_eq!(
            asking("Robin", &view, &row, Some("Atlas")),
            "Robin wants to create a bank transaction explanation in FreeAgent.\n\
             From the scheduled job “Daily books”.\nWrites to your books\n\
             Only you can decide this; Atlas won't decide it for you."
        );
    }

    #[tokio::test]
    async fn a_runs_asks_are_one_card_until_all_are_answered_and_each_action_its_own() {
        let tmp = tempfile::tempdir().unwrap();
        let service = crate::serve::testing::plain_service(tmp.path()).await;
        let store: Arc<dyn PendingApprovalStore> =
            Arc::new(super::super::store::SqlitePendingApprovalStore::in_memory().unwrap());
        service.set_pending_approval_store(Arc::clone(&store));
        let place = || Place::Conversation(target("desk:dm-1"));
        let asked = |request_id: &str, tool: &str| {
            let core = workforce_agent::runner::PendingApprovalCore {
                request_id: request_id.into(),
                agent_id: service.agent_id.to_string(),
                session_key: "scheduler:j1".into(),
                channel_id: String::new(),
                requester_user_id: "p1".into(),
                tool_name: tool.into(),
                tool_input: serde_json::json!({ "request": request_id }),
                reason: "Changes your books".into(),
                allow_self_approval: true,
                approver_user_ids: vec!["p1".into()],
                ttl: std::time::Duration::from_secs(3600),
                chat: false,
                origin: None,
                content_scope: None,
                source: Some(RunSource::new(RunKind::Job, "j1", "Daily books")),
            };
            store
                .insert_core(&core, None, None, Utc::now() + chrono::Duration::hours(1))
                .unwrap();
            store.get(request_id).unwrap().unwrap()
        };
        let cards = || {
            let id = service
                .sessions
                .get_or_create("desk:dm-1", "p1", service.agent_id.as_str())
                .unwrap()
                .id;
            service
                .sessions
                .get(&id)
                .unwrap()
                .unwrap()
                .messages
                .into_iter()
                .filter(|m| {
                    m.desk.as_ref().and_then(|d| d.delivery) == Some(DeliveryKind::Approval)
                })
                .collect::<Vec<_>>()
        };
        for request_id in ["r1", "r2", "r3"] {
            let row = asked(request_id, "ledger.entry_update");
            assert!(ask(&service, &store, &row, Some("p1"), place()).await);
        }
        let posted = cards();
        assert_eq!(posted.len(), 1, "one card for the run's asks: {posted:?}");
        assert_eq!(
            posted[0].content,
            format!(
                "{} wants to update an entry in Ledger.\nFrom the scheduled job “Daily books”.\nChanges your books",
                crate::desk_crew::name_of(&service)
            )
        );
        let batch = posted[0].desk.clone().unwrap().batch.unwrap();
        assert_eq!(batch.card, posted[0].id);
        assert_eq!(
            store
                .batch(&batch.id, "p1", batch.since, &batch.card)
                .unwrap()
                .into_iter()
                .map(|row| row.request_id)
                .collect::<Vec<_>>(),
            ["r1", "r2", "r3"]
        );
        let first = store.get("r1").unwrap().unwrap();
        assert!(ask(&service, &store, &first, Some("p1"), place()).await);
        assert_eq!(cards().len(), 1, "a repeat delivery posts nothing");

        for request_id in ["r1", "r2", "r3"] {
            assert!(store
                .claim(
                    request_id,
                    super::super::store::ApprovalOutcome::Approved,
                    "p1"
                )
                .unwrap());
        }
        let later = asked("r4", "ledger.entry_update");
        assert!(ask(&service, &store, &later, Some("p1"), place()).await);
        let posted = cards();
        assert_eq!(
            posted.len(),
            2,
            "once all are answered the next opens a card"
        );
        assert_ne!(posted[1].id, posted[0].id);
        let reopened = posted[1].desk.clone().unwrap().batch.unwrap();
        assert_eq!(reopened.id, batch.id, "the same batch, on a new card");
        assert_eq!(
            store
                .batch(&batch.id, "p1", batch.since, &batch.card)
                .unwrap()
                .len(),
            3,
            "the folded card still lists its own"
        );

        let other = asked("r5", "ledger.entry_delete");
        assert!(ask(&service, &store, &other, Some("p1"), place()).await);
        assert_eq!(cards().len(), 3, "another action is another batch");
        let elsewhere = asked("r6", "ledger.entry_update");
        assert!(!ask(&service, &store, &elsewhere, Some("p1"), Place::Floor).await);
        assert_eq!(cards().len(), 3, "Desk's needs alone post nothing");
        let floored = store.get("r6").unwrap().unwrap();
        assert!(floored.batch.is_some_and(|b| b != batch.id));
        assert_eq!(floored.card, None);
        assert_eq!(
            store
                .targets("r6")
                .unwrap()
                .into_iter()
                .map(|t| t.approver_id)
                .collect::<Vec<_>>(),
            ["p1"],
            "asked in Desk's needs alone, it is still theirs to answer"
        );
        let unasked = asked("r7", "ledger.entry_update");
        assert!(!ask(&service, &store, &unasked, None, place()).await);
        assert_eq!(cards().len(), 3, "with no one to ask, no card");
        assert!(store.targets("r7").unwrap().is_empty());
        assert!(store.get("r7").unwrap().unwrap().batch.is_some());

        let registry = Arc::new(AgentRegistry::single(Arc::clone(&service)));
        let stopped = asked("r17", "ledger.entry_create");
        let card = ApprovalCard {
            agent: service.agent_id.to_string(),
            owner: "p1".into(),
            channel: "desk:dm-1".into(),
            place: DeskPlace::Dm { thread: None },
            message_id: message_id("b7", stopped.created_at),
            opener: "r17".into(),
            since: stopped.created_at,
        };
        store.add_target("r17", "p1", "").unwrap();
        assert_eq!(store.claim_card("r17", "b7", &card).unwrap(), card);
        asked("r18", "ledger.entry_create");
        store.add_target("r18", "p1", "").unwrap();
        assert_eq!(
            store.claim_card("r18", "b7", &card).unwrap(),
            card,
            "a request joins the card left unposted"
        );
        assert!(store
            .claim("r17", super::super::store::ApprovalOutcome::Approved, "p1")
            .unwrap());
        assert_eq!(cards().len(), 3, "the hub stopped before posting it");
        repost(&registry, &store, Utc::now()).await;
        assert_eq!(cards().len(), 3, "its posting is left time to finish");
        let later = Utc::now() + REPOST_AFTER + chrono::Duration::seconds(1);
        repost(&registry, &store, later).await;
        let posted = cards();
        assert_eq!(posted.len(), 4, "posted again once it was left");
        assert_eq!(posted[3].id, card.message_id);
        assert_eq!(
            posted[3].desk.as_ref().and_then(|d| d.batch.clone()),
            Some(DeskBatch {
                id: "b7".into(),
                since: card.since,
                card: card.message_id.clone(),
            })
        );
        assert_eq!(
            posted[3]
                .desk
                .as_ref()
                .and_then(|d| d.request_id.as_deref()),
            Some("r18"),
            "it is posted for the oldest request still pending on it"
        );
        repost(&registry, &store, later + REPOST_AFTER * 2).await;
        assert_eq!(cards().len(), 4, "a posted card is never posted again");
    }
}
