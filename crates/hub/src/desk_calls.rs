//! Desk's own model calls made off any conversation (the Floor's lines,
//! sessions' accounts and notes, updates, decisions, readings): who they run
//! as, and what they count toward. Each is counted toward its agent's calls
//! for Desk ([`Work::desk_calls`]), so what it moves of a plan, and its
//! tokens, are in Desk's usage and the plan guard's figures, as a job's are.
//! They are counted only, never held: none starts a turn.

use workforce_common::session::TurnPrincipal;
use workforce_common::subscription::Payer;
use workforce_common::work_use::{self, Work};

use crate::serve::AgentService;

/// Who a Desk call on `service` for `person` runs as: the person, when it
/// names one, else the agent's own background work, billed to whoever pays
/// for that ([`AgentService::background_principal`]).
pub(crate) fn principal(service: &AgentService, person: Option<&str>) -> TurnPrincipal {
    let person = person.filter(|p| matches!(Payer::classify(Some(p)), Payer::Person(_)));
    service.background_principal(person)
}

/// What a Desk call on `service` as `principal` counts toward: its calls for
/// the person whose plan it draws on, else for the install.
pub(crate) fn work(service: &AgentService, principal: &TurnPrincipal) -> Work {
    let owner = Payer::paying(principal.run_as.as_deref(), principal.bill_to.as_deref())
        .person()
        .map_or_else(|| "install".to_string(), |person| person.to_string());
    let id = service.agent_id.as_str();
    let name = workforce_desk::crew::shown_name(id, service.display_name().as_deref(), false);
    Work::desk_calls(id, &owner, &name)
}

/// Run `call`, Desk's call on `service` as `principal` with what it records
/// of its cost, counted toward [`work`].
pub(crate) async fn counted<F: std::future::Future>(
    service: &AgentService,
    principal: &TurnPrincipal,
    call: F,
) -> F::Output {
    work_use::within(work(service, principal), call).await
}

/// Run `call` as the hub's own work for the person whose hub this is, which
/// may have no person in scope by design: a login it draws on is noted at
/// debug, and it may run on the person's accounts when the install's login
/// is at its limit.
pub(crate) async fn hub_own<F: std::future::Future>(call: F) -> F::Output {
    crate::hub_core::logins::install_pool::hub_own_work(crate::subscription::unowned_by_design(
        call,
    ))
    .await
}

/// [`counted`] for a call `service` makes for the person whose Desk this
/// is (`person`), run as [`principal`] and as the hub's own work for them
/// ([`hub_own`]).
#[cfg(feature = "postgres")]
pub(crate) async fn for_desk<F: std::future::Future>(
    service: &AgentService,
    person: Option<&str>,
    call: F,
) -> F::Output {
    let principal = principal(service, person);
    counted(
        service,
        &principal,
        crate::user_config::as_principal(&principal, hub_own(call)),
    )
    .await
}

#[cfg(all(test, feature = "postgres"))]
mod tests {
    use std::sync::Arc;

    use super::*;

    const ALICE: &str = "6f1c1c3e-2a51-4a8e-9a57-0d6b1c9f2b11";

    #[tokio::test]
    async fn a_desk_call_runs_as_its_person_else_as_the_agents_own_background_work() {
        let tmp = tempfile::tempdir().unwrap();
        let service = crate::serve::testing::plain_service(tmp.path()).await;
        let payer = crate::user_config::current_payer;
        let in_scope = |person: Option<&'static str>| {
            let service = Arc::clone(&service);
            async move {
                for_desk(&service, person, async {
                    (
                        payer(),
                        work_use::current().map(|w| w.key),
                        crate::hub_core::logins::install_pool::in_hub_own_work(),
                    )
                })
                .await
            }
        };
        let id = service.agent_id.as_str().to_string();
        assert_eq!(
            in_scope(Some(ALICE)).await,
            (
                Payer::Person(ALICE.parse().unwrap()),
                Some(format!("desk:{id}:{ALICE}")),
                true
            )
        );
        // No person, or one that names nobody: the agent's own, paid by
        // whoever pays for that.
        let own = (
            Payer::paying(None, service.background_principal(None).bill_to.as_deref()),
            Some(format!(
                "desk:{id}:{}",
                service
                    .agent_work_payer()
                    .map_or_else(|| "install".to_string(), |p| p.to_string())
            )),
            true,
        );
        assert_eq!(in_scope(None).await, own);
        assert_eq!(in_scope(Some("not-a-person")).await, own);
        assert_eq!(
            principal(&service, Some("not-a-person")),
            principal(&service, None)
        );
    }
}
