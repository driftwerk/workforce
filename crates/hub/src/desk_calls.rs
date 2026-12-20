//! Desk's own model calls made off any conversation (the Floor's lines,
//! sessions' accounts and notes, updates, decisions, readings, a boss
//! conversation's compaction between its turns): who they run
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
        .map(|person| person.to_string());
    let id = service.agent_id.as_str();
    let name = workforce_desk::crew::shown_name(id, service.display_name().as_deref(), false);
    Work::desk_calls(id, owner.as_deref(), &name)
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
/// ([`hub_own`]). It runs as that person only when the agent is theirs:
/// else as the agent's own background work, never as someone else.
#[cfg(feature = "postgres")]
pub(crate) async fn for_desk<F: std::future::Future>(
    service: &AgentService,
    person: Option<&str>,
    call: F,
) -> F::Output {
    let owners = |p: &&str| {
        p.parse()
            .is_ok_and(|id| service.logins.owner().includes(&id))
    };
    let principal = principal(service, person.filter(owners));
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
    use crate::serve::compose::Compose as _;

    const ALICE: &str = "6f1c1c3e-2a51-4a8e-9a57-0d6b1c9f2b11";
    const BOB: &str = "0b7d4f9e-5c2a-4e1b-8f3d-6a9c2e7b1d44";

    /// An agent `owner` owns, or no one.
    async fn agent_of(dir: &std::path::Path, owner: Option<&str>) -> Arc<AgentService> {
        let mut config = workforce_common::settings::WorkforceConfig::default();
        config.hub.data_dir = dir.to_string_lossy().to_string();
        config.memory.db_path = dir.join("memory.db").to_string_lossy().into_owned();
        config.llm.api_key = Some("test-key".into());
        config.agents.push(workforce_common::settings::AgentConfig {
            id: "allan".into(),
            default: true,
            owner_id: owner.map(str::to_string),
            ..Default::default()
        });
        AgentService::from_config(config, None).await.unwrap()
    }

    /// Who a Desk call on `service` for `person` runs as, what it counts
    /// toward, and whether it is the hub's own work.
    async fn in_scope(
        service: &AgentService,
        person: Option<&str>,
    ) -> (Payer, Option<String>, bool) {
        for_desk(service, person, async {
            (
                crate::user_config::current_payer(),
                work_use::current().map(|w| w.key),
                crate::hub_core::logins::install_pool::in_hub_own_work(),
            )
        })
        .await
    }

    /// What a Desk call on `service` runs as when it is the agent's own.
    fn own(service: &AgentService) -> (Payer, Option<String>, bool) {
        let id = service.agent_id.as_str();
        let owner = service
            .agent_work_payer()
            .map_or_else(|| "install".to_string(), |p| p.to_string());
        (
            Payer::paying(None, service.background_principal(None).bill_to.as_deref()),
            Some(format!("desk:{id}:{owner}")),
            true,
        )
    }

    #[tokio::test]
    async fn a_desk_call_runs_as_its_person_when_the_agent_is_theirs_else_as_its_own() {
        let tmp = tempfile::tempdir().unwrap();
        let alices = agent_of(&tmp.path().join("alice"), Some(ALICE)).await;
        assert_eq!(
            in_scope(&alices, Some(ALICE)).await,
            (
                Payer::Person(ALICE.parse().unwrap()),
                Some(format!("desk:allan:{ALICE}")),
                true
            )
        );
        // Someone else, no one, or an id that names nobody: the agent's own,
        // paid by whoever pays for that, never by them.
        for person in [Some(BOB), None, Some("not-a-person")] {
            assert_eq!(in_scope(&alices, person).await, own(&alices), "{person:?}");
        }
        let unowned = agent_of(&tmp.path().join("unowned"), None).await;
        assert_eq!(in_scope(&unowned, Some(ALICE)).await, own(&unowned));
        assert_eq!(
            principal(&alices, Some("not-a-person")),
            principal(&alices, None)
        );
    }

    #[test]
    fn the_installs_calls_for_desk_are_told_apart_from_a_persons() {
        let person = Work::desk_calls("allan", Some(ALICE), "Allan");
        let install = Work::desk_calls("allan", None, "Allan");
        assert_eq!(install.key, "desk:allan:install");
        assert_ne!(person.label, install.label);
    }
}
