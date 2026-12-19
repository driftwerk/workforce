//! The switch an agent's owner or an admin flips, shown to everyone the agent
//! is listed to: whether it acts on its own or asks first (`[sentinel] asks`,
//! read by [`crate::sentinel_asks`]).
//!
//! It is shown and flipped the same way from the hub's API, its settings page
//! and Slack's `cmd: asks on|off`. A flip is saved through the settings' own
//! path ([`crate::agent_config_write`]): it is recorded before it lands, and
//! the next turn on every replica reads it. Each flip is kept in the audit
//! log.

use serde::Serialize;
use workforce_common::admin::AuditOutcome;
use workforce_common::config_files::{self, WORKSPACE_CONFIG};
use workforce_common::sentinel_asks::Asks;
use workforce_common::settings::OwnerType;
use workforce_core::never::{WithoutYou, WITHOUT_YOU};
use workforce_orchestrator::workflow_store::{EditContext, WorkflowStore};
use workforce_permissions::types::{PermissionScope, PermissionState};
use workforce_policy::rules::PolicyScope;

use crate::serve::AgentService;

/// The audit action of a flip of the switch.
pub const FLIPPED: &str = "sentinel.asks";

/// The feature a hub that serves the switch to everyone its agent is listed
/// to declares to a Desk (`/api/agents/{id}/sentinel-asks`).
pub const FEATURE: &str = "desk.acts_on_its_own";

/// The switch as whoever looks sees it.
#[derive(Debug, Serialize)]
pub struct Shown {
    pub asks: Asks,
    /// Whether whoever looks may flip it ([`may_flip`]).
    pub can_change: bool,
    /// What it asks about even when it acts on its own.
    pub never: Vec<&'static str>,
    /// The rules a person set that make it ask either way: for whoever may
    /// flip it, as the hub's rules are management detail; empty for anyone
    /// else.
    pub still_asked_by: Vec<StillAsked>,
}

/// A rule a person set that makes the agent ask before a tool.
#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct StillAsked {
    /// `policy`: the hub's policy; `rule`: a permission rule on this agent.
    pub by: &'static str,
    pub name: String,
    pub tool: String,
}

/// Why a flip didn't happen.
#[derive(Debug, PartialEq, Eq)]
pub enum Unflipped {
    /// Only the agent's owner or an admin flips it.
    NotYours,
    /// Its config.toml couldn't be read or saved, and why.
    NotSaved(String),
}

impl std::fmt::Display for Unflipped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotYours => f.write_str(
                "Only this agent's owner or an admin can change what it asks you about.",
            ),
            Self::NotSaved(why) => write!(f, "Not changed: {why}."),
        }
    }
}

/// `service`'s switch, as `store`'s history says, as `by` sees it.
pub async fn shown(service: &AgentService, store: Option<&WorkflowStore>, by: &By<'_>) -> Shown {
    let can_change = may_flip(service, by);
    Shown {
        asks: crate::sentinel_asks::asks_in(service, store).await,
        can_change,
        never: WITHOUT_YOU.map(WithoutYou::why).to_vec(),
        still_asked_by: if can_change {
            still_asked_by(service)
        } else {
            Vec::new()
        },
    }
}

/// The hub's policy rules and this agent's permission rules that ask
/// before a tool: what a person set, which the switch leaves standing.
fn still_asked_by(service: &AgentService) -> Vec<StillAsked> {
    let agent = service.agent_id.as_str();
    let policy = service
        .policy
        .list_all_rules()
        .into_iter()
        .filter(|rule| rule.action.requires_prompt())
        .filter(|rule| match &rule.scope {
            PolicyScope::Global => true,
            PolicyScope::Agent { agent: of } => of == agent,
            PolicyScope::Team { .. } | PolicyScope::Role { .. } => false,
        })
        .map(|rule| StillAsked {
            by: "policy",
            name: rule.name,
            tool: rule.tool,
        });
    let evaluator = service.permission_evaluator.read().clone();
    let rules = evaluator
        .map(|evaluator| {
            evaluator
                .store()
                .rules_for_scopes(&[(PermissionScope::Agent, agent)])
                .unwrap_or_else(|e| {
                    tracing::warn!(agent_id = agent, error = %e, "Couldn't read the agent's permission rules");
                    Vec::new()
                })
        })
        .unwrap_or_default()
        .into_iter()
        .filter(|rule| matches!(rule.state, PermissionState::Ask | PermissionState::AlwaysAsk))
        .map(|rule| StillAsked {
            by: "rule",
            name: rule.id.to_string(),
            tool: rule.tool_pattern,
        });
    policy.chain(rules).collect()
}

/// The audit actor of a flip by the hub's own token, which names no person.
const TOKEN_ACTOR: &str = "rest:owner-token";

/// Whether `by` may flip `service`'s switch: its owner, a member of the team
/// that owns it, or an admin.
pub fn may_flip(service: &AgentService, by: &By<'_>) -> bool {
    let Some(person) = by.person else {
        return by.admin;
    };
    by.admin
        || crate::authz::is_admin(service, person)
        || match service.effective_owner() {
            (Some(owner), OwnerType::User) => owner == person,
            (Some(team), OwnerType::Team) => {
                crate::team_reach::TeamReach::for_service(service, Some(person.into()))
                    .team_ids()
                    .contains(&team)
            }
            (None, _) => false,
        }
}

/// Who flips the switch, and where from.
#[derive(Debug, Clone, Copy)]
pub struct By<'a> {
    /// Their identity id; none for the hub's own token.
    pub person: Option<&'a str>,
    /// Whether the way they came in already makes them an admin (an admin's
    /// token, the hub's own); an admin's identity is one too.
    pub admin: bool,
    /// `web` or `slack`.
    pub via: &'static str,
}

/// Set `service`'s switch to `asks`, as `by` says, saved where `store`
/// keeps the history, and kept in the audit log.
pub async fn flip(
    service: &AgentService,
    store: Option<&WorkflowStore>,
    asks: Asks,
    by: By<'_>,
) -> Result<Asks, Unflipped> {
    if !may_flip(service, &by) {
        return Err(Unflipped::NotYours);
    }
    let By { person, via, .. } = by;
    let was = crate::sentinel_asks::asks_in(service, store).await;
    let current = config_files::read(&service.workspace.join(WORKSPACE_CONFIG))
        .map_err(|e| Unflipped::NotSaved(format!("its config.toml can't be read ({e})")))?
        .unwrap_or_default();
    let body = with_asks(&current, asks)
        .ok_or_else(|| Unflipped::NotSaved("its config.toml doesn't parse".into()))?;
    let agent = service.agent_id.as_str();
    crate::agent_config_write::save(
        service,
        agent,
        store,
        &body,
        EditContext::new(via, person),
        |now| now.unwrap_or_default() == current,
    )
    .await
    .map_err(|refused| Unflipped::NotSaved(refused.to_string()))?;
    let detail = serde_json::json!({ "from": was, "to": asks, "via": via }).to_string();
    let (telemetry, person, agent) = (
        std::sync::Arc::clone(&service.telemetry_store),
        person.unwrap_or(TOKEN_ACTOR).to_string(),
        agent.to_string(),
    );
    let kept = tokio::task::spawn_blocking(move || {
        telemetry.record_audit(
            &person,
            FLIPPED,
            &agent,
            Some(&detail),
            AuditOutcome::Success,
        )
    })
    .await;
    if let Err(e) = kept.map_err(eyre::Report::from).and_then(|kept| kept) {
        tracing::warn!(agent_id = %service.agent_id, error = %e, "A flip of what the agent asks wasn't kept in the audit log");
    }
    Ok(asks)
}

/// `body` with its `[sentinel] asks` set to `asks`, everything else as it
/// was. `None` when it doesn't parse or its `sentinel` isn't a table.
pub fn with_asks(body: &str, asks: Asks) -> Option<String> {
    let mut doc: toml_edit::DocumentMut = body.parse().ok()?;
    match doc.entry("sentinel").or_insert(toml_edit::table()) {
        toml_edit::Item::Table(t) => {
            t.insert("asks", toml_edit::value(asks.as_str()));
        }
        toml_edit::Item::Value(toml_edit::Value::InlineTable(t)) => {
            t.insert("asks", asks.as_str().into());
        }
        _ => return None,
    }
    Some(doc.to_string())
}

/// What `asks` means, as the person reads it.
pub fn said(asks: Asks) -> String {
    match asks {
        Asks::Dangerous => format!(
            "It acts on its own. It asks you only before something that {}.",
            WITHOUT_YOU.map(WithoutYou::why).join("; or ")
        ),
        Asks::Risky => "It asks you first, before anything risky.".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_switch_is_set_and_the_rest_of_the_file_kept() {
        let body = "# mine\n[llm]\nmodel = \"m\"\n";
        let set = with_asks(body, Asks::Risky).unwrap();
        assert!(set.starts_with("# mine\n[llm]\nmodel = \"m\"\n"), "{set}");
        assert_eq!(
            workforce_common::sentinel_asks::of_config(&set, Asks::Dangerous),
            Asks::Risky
        );
        let back = with_asks(&set, Asks::Dangerous).unwrap();
        assert_eq!(
            workforce_common::sentinel_asks::of_config(&back, Asks::Risky),
            Asks::Dangerous
        );
        assert_eq!(back.matches("[sentinel]").count(), 1);
        let inline = with_asks("sentinel = { asks = \"risky\" }\n", Asks::Dangerous).unwrap();
        assert!(inline.starts_with("sentinel = {"), "{inline}");
        assert_eq!(
            workforce_common::sentinel_asks::of_config(&inline, Asks::Risky),
            Asks::Dangerous
        );
        assert_eq!(with_asks("sentinel = 1\n", Asks::Risky), None);
        assert_eq!(with_asks("not toml [", Asks::Risky), None);
    }

    const OWNER: &str = "0b7f3d52-8f0a-4c2f-9d44-3c1e6a1f4e22";

    fn by<'a>(person: &'a str, via: &'static str) -> By<'a> {
        By {
            person: Some(person),
            admin: false,
            via,
        }
    }
    const SOMEONE: &str = "6a1f4e22-8f0a-4c2f-9d44-3c1e0b7f3d52";

    /// Its owner flips it, and the flip is in the file, read by the next
    /// turn, and kept in the audit log; anyone else changes nothing.
    #[tokio::test]
    async fn only_its_owner_flips_it_and_each_flip_is_kept() {
        let data = tempfile::tempdir().unwrap();
        let service = crate::serve::testing::plain_service(data.path()).await;
        *service.owner_override.write() = Some((Some(OWNER.into()), OwnerType::User));
        let first = shown(&service, None, &by(SOMEONE, "web")).await;
        assert_eq!(first.asks, Asks::Dangerous);
        assert!(
            !first.can_change,
            "someone else sees it but can't change it"
        );

        assert_eq!(
            flip(&service, None, Asks::Risky, by(SOMEONE, "web")).await,
            Err(Unflipped::NotYours)
        );
        assert_eq!(
            crate::sentinel_asks::asks_in(&service, None).await,
            Asks::Dangerous
        );

        assert_eq!(
            flip(&service, None, Asks::Risky, by(OWNER, "slack")).await,
            Ok(Asks::Risky)
        );
        assert_eq!(
            crate::sentinel_asks::asks_in(&service, None).await,
            Asks::Risky
        );
        let shown = shown(&service, None, &by(OWNER, "web")).await;
        assert_eq!(shown.asks, Asks::Risky);
        assert!(shown.can_change);
        assert_eq!(shown.never.len(), WITHOUT_YOU.len());
        let kept = service.telemetry_store.recent_audit(10).unwrap();
        let flipped = kept.iter().find(|e| e.action == FLIPPED).expect("kept");
        assert_eq!(
            (flipped.actor.as_str(), flipped.resource.as_str()),
            (OWNER, service.agent_id.as_str())
        );
        let detail: serde_json::Value =
            serde_json::from_str(flipped.detail.as_deref().unwrap()).unwrap();
        assert_eq!(
            detail,
            serde_json::json!({"from": "dangerous", "to": "risky", "via": "slack"})
        );
    }

    /// A rule a person set that asks before a tool is listed, a hub-wide
    /// one or this agent's; one for another agent, or that allows, isn't.
    #[tokio::test]
    async fn what_still_asks_is_the_rules_people_set() {
        use workforce_policy::rules::{PolicyRule, RuleAction};
        let data = tempfile::tempdir().unwrap();
        let service = crate::serve::testing::plain_service(data.path()).await;
        let agent = service.agent_id.to_string();
        let rule = |name: &str, scope: PolicyScope, action: RuleAction| PolicyRule {
            name: name.into(),
            scope,
            tool: "vault.*".into(),
            action,
            conditions: Vec::new(),
            priority: 0,
            constitutional: false,
        };
        service.policy.add_rules(vec![
            rule("hub", PolicyScope::Global, RuleAction::AlwaysAsk),
            rule(
                "mine",
                PolicyScope::Agent {
                    agent: agent.clone(),
                },
                RuleAction::Ask,
            ),
            rule(
                "theirs",
                PolicyScope::Agent {
                    agent: "other".into(),
                },
                RuleAction::Ask,
            ),
            rule("allowed", PolicyScope::Global, RuleAction::Allow),
        ]);
        let names: Vec<String> = still_asked_by(&service)
            .into_iter()
            .filter(|s| s.by == "policy")
            .map(|s| s.name)
            .collect();
        assert!(
            names.contains(&"hub".to_string()) && names.contains(&"mine".to_string()),
            "{names:?}"
        );
        assert!(
            !names.iter().any(|n| n == "theirs" || n == "allowed"),
            "{names:?}"
        );

        *service.owner_override.write() = Some((Some(OWNER.into()), OwnerType::User));
        assert!(!shown(&service, None, &by(OWNER, "web"))
            .await
            .still_asked_by
            .is_empty());
        assert_eq!(
            shown(&service, None, &by(SOMEONE, "web"))
                .await
                .still_asked_by,
            Vec::new(),
            "someone it is only listed to isn't told the hub's rules"
        );
    }
}
