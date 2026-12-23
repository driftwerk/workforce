//! Where an ask from work nobody attends opens (DW-968): a job's ask opens
//! in the person's boss's chat by default, on both delivery paths, one
//! card a burst; in its agent's own chat once `asks_in = "agent"`; and a
//! boss at Act fully can't decide it, only the person can. The boss changes
//! the setting for an agent of its own on the person's word alone.

use super::*;
use crate::approvals::store::{PendingApprovalStore, SqlitePendingApprovalStore};
use workforce_agent::runner::{PendingApprovalCore, RunKind, RunSource, ToolInvocation};
use workforce_common::channels::desk::DeliveryKind;
use workforce_common::sentinel_asks::AsksIn;

/// A job's routed ask of `agent`'s, for `person` alone to approve.
fn asked_of(
    store: &Arc<dyn PendingApprovalStore>,
    agent: &AgentService,
    person: &str,
    request_id: &str,
) -> ToolInvocation {
    let core = PendingApprovalCore {
        request_id: request_id.into(),
        agent_id: agent.agent_id.to_string(),
        session_key: "scheduler:j1".into(),
        channel_id: String::new(),
        requester_user_id: person.into(),
        tool_name: "ledger.entry_update".into(),
        tool_input: json!({ "id": request_id }),
        reason: "Changes your books".into(),
        allow_self_approval: true,
        approver_user_ids: vec![person.into()],
        ttl: Duration::from_secs(3600),
        chat: false,
        origin: None,
        content_scope: None,
        source: Some(RunSource::new(RunKind::Job, "j1", "Daily books")),
    };
    store
        .insert_core(
            &core,
            None,
            None,
            chrono::Utc::now() + chrono::Duration::hours(1),
        )
        .unwrap();
    ToolInvocation {
        tool_name: core.tool_name,
        input: core.tool_input,
        output: json!({ "approval_request_id": request_id, "approver_user_ids": [person], "detail": "entry" }),
        success: false,
        policy_decision: "require_approval".into(),
        duration_ms: 0,
        denial_reason: None,
        error: None,
    }
}

/// The approval cards in `service`'s Desk DM with `person`.
fn cards(service: &AgentService, person: &str) -> Vec<workforce_common::session::SessionMessage> {
    service
        .sessions
        .find(DESK_CHANNEL, person)
        .ok()
        .flatten()
        .map(|dm| {
            dm.messages
                .into_iter()
                .filter(|m| {
                    m.desk.as_ref().and_then(|d| d.delivery) == Some(DeliveryKind::Approval)
                })
                .collect()
        })
        .unwrap_or_default()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_jobs_asks_open_in_the_boss_chat_and_only_the_person_decides_them() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let (robin, _) =
            agent_configured(&base, "robin", "ok", &[], |c| c.desk.enabled = true).await;
        let (overseer, crew, _d, llm) = overseeing(
            &base,
            pool,
            "ok",
            super::decides_at_once::THEIRS,
            std::slice::from_ref(&robin),
        )
        .await;
        let person = uuid::Uuid::new_v4().to_string();
        let dm = overseer
            .sessions
            .get_or_create(DESK_CHANNEL, &person, "desk")
            .unwrap();
        overseer.sessions.save(&dm).unwrap();
        let store: Arc<dyn PendingApprovalStore> =
            Arc::new(SqlitePendingApprovalStore::in_memory().unwrap());
        for service in [&robin, &overseer] {
            service.set_pending_approval_store(Arc::clone(&store));
        }
        let (_, o) = crew.overseer_service().unwrap();
        assert!(crew.unbound(&o), "the boss acts fully");

        let first = asked_of(&store, &robin, &person, "r1");
        crate::approvals::slack::deliver_routed_for_invocations(&robin, &[first]).await;
        let routed = crate::agent_registry::AgentRegistry::routed_delivery(&crew.state.registry);
        let queued = |request_id: &str| {
            let asked = asked_of(&store, &robin, &person, request_id);
            crate::approvals::slack::hand_off(
                &routed,
                crate::hosts::RoutedApproval {
                    agent_id: robin.agent_id.to_string(),
                    request_id: request_id.into(),
                    tool_name: asked.tool_name,
                    detail: "entry".into(),
                    reason: "Changes your books".into(),
                    options: workforce_core::policy::PermissionPromptOptions::ask(false),
                    approver_user_ids: vec![person.clone()],
                    requester_user_id: person.clone(),
                    channel: None,
                    thread: None,
                    desk: None,
                },
            );
        };
        queued("r2");
        eventually("the second ask to join the card", async || {
            store.get("r2").unwrap().and_then(|row| row.card)
        })
        .await;

        let posted = cards(&overseer, &person);
        assert_eq!(
            posted.len(),
            1,
            "one card in the boss chat for the burst: {posted:?}"
        );
        assert!(
            cards(&robin, &person).is_empty(),
            "nothing in the agent's own chat"
        );
        let text = &posted[0].content;
        for said in [
            "Robin wants to update an entry in Ledger.",
            "From the scheduled job “Daily books”.",
            "Changes your books",
            "Only you can decide this; Desk won't decide it for you.",
        ] {
            assert!(text.contains(said), "{said} in {text}");
        }
        let mark = posted[0].desk.clone().unwrap();
        assert_eq!(
            mark.notify,
            Some(false),
            "it is quiet: its Needs you item's popup is the one alert of it"
        );
        let card = store.get("r1").unwrap().unwrap().card.unwrap();
        assert_eq!(card.agent, "desk", "the card is the boss's");
        assert_eq!(store.get("r2").unwrap().unwrap().card, Some(card));

        tokio::time::sleep(Duration::from_millis(600)).await;
        for request in ["r1", "r2"] {
            assert!(
                store.get(request).unwrap().unwrap().is_pending(),
                "a boss at Act fully leaves {request} to the person"
            );
        }
        let woke = llm
            .received_requests()
            .await
            .unwrap_or_default()
            .iter()
            .any(|r| String::from_utf8_lossy(&r.body).contains("Daily books"));
        assert!(!woke, "the boss is neither woken nor asked to decide");
        let decided = crate::approvals::decide::decide(
            &crew.state.registry,
            "r1",
            crate::approvals::decide::Decider::Person(&person),
            workforce_core::policy::PermissionChoice::AllowOnce,
        )
        .await;
        assert!(
            matches!(decided, Ok(crate::approvals::decide::Decided::Resolved(_))),
            "{decided:?}"
        );
        assert!(!store.get("r1").unwrap().unwrap().is_pending());

        crate::sentinel_switch::flip(
            &robin,
            None,
            crate::sentinel_switch::Change {
                asks: None,
                asks_in: Some(AsksIn::Agent),
            },
            crate::sentinel_switch::By {
                person: None,
                admin: true,
                via: "web",
            },
        )
        .await
        .unwrap();
        let third = asked_of(&store, &robin, &person, "r3");
        crate::approvals::slack::deliver_routed_for_invocations(&robin, &[third]).await;
        let own = cards(&robin, &person);
        assert_eq!(own.len(), 1, "asks_in = agent: its own chat");
        assert!(!own[0].content.contains("Only you can decide this"));
        queued("r4");
        eventually("the queued ask to join its card", async || {
            store.get("r4").unwrap().and_then(|row| row.card)
        })
        .await;
        assert_eq!(
            store.get("r4").unwrap().unwrap().card.unwrap().agent,
            "robin"
        );
        assert_eq!(cards(&robin, &person).len(), 1, "on the same card");
        assert_eq!(
            cards(&overseer, &person).len(),
            1,
            "no new card in the boss chat"
        );
    })
    .await;
}

/// `crew.agent_asks_in` says where an agent's asks open at any time, and
/// changes it only in a turn answering the person's own message, for an
/// agent in the boss's scope.
#[tokio::test(flavor = "multi_thread")]
async fn the_boss_changes_where_its_agents_asks_open_only_on_the_persons_word() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let (robin, _) = agent(&base, "robin", "ok").await;
        *robin.owner_override.write() = Some((
            Some(PERSON.into()),
            workforce_common::settings::OwnerType::User,
        ));
        let (overseer, crew, _d, _llm) = overseeing(
            &base,
            pool,
            "ok",
            "[oversight]\nenabled = true\n",
            std::slice::from_ref(&robin),
        )
        .await;
        let (_, oversight) = crew.overseer_service().unwrap();
        let b = super::super::tools::Bound {
            seen: crew.desk.seen_by(&oversight.scope),
            service: Arc::clone(&overseer),
            oversight,
            turn: workforce_desk::crew::Turn::Main,
        };
        let read = crew
            .asks_in_tool(&b, &json!({ "agent": "robin" }))
            .await
            .unwrap();
        assert!(
            read.as_str().unwrap().contains("your boss's chat"),
            "{read}"
        );
        let change = json!({ "agent": "robin", "asks_in": "agent" });
        let refused = crew.asks_in_tool(&b, &change).await.unwrap_err();
        assert!(refused.contains("Only the person"), "{refused}");
        assert_eq!(
            crate::sentinel_asks::sentinel_in(&robin, None)
                .await
                .asks_in,
            AsksIn::Boss
        );
        assert!(crew
            .asks_in_tool(&b, &json!({ "agent": "nobody", "asks_in": "agent" }))
            .await
            .is_err());

        let dm = overseer
            .sessions
            .get_or_create(DESK_CHANNEL, PERSON, "desk")
            .unwrap();
        crew.person_turns.lock().insert(
            dm.id.clone(),
            "ask me about robin's jobs in her own chat".into(),
        );
        let changed = workforce_agent::runner::CURRENT_SESSION_ID
            .scope(dm.id.clone(), crew.asks_in_tool(&b, &change))
            .await
            .unwrap();
        assert!(
            changed.as_str().unwrap().starts_with("Changed."),
            "{changed}"
        );
        assert_eq!(
            crate::sentinel_asks::sentinel_in(&robin, None)
                .await
                .asks_in,
            AsksIn::Agent
        );
        crew.person_turns.lock().remove(&dm.id);
    })
    .await;
}
