//! [`ApprovalRouter`] adapter for the hub.
//!
//! Pure resolution (`route`) is a single indexed store read plus set
//! algebra: most-specific approvers-bearing rule → expand
//! `ApproverRef`s to user ids → drop the requester (four-eyes) and the
//! Slack-unreachable → the eligibility/fallback table. Persistence
//! (`defer`) writes the durable core row before the runner returns the
//! synthetic pending result. No Slack dependency here.

use std::collections::HashMap;
use std::str::FromStr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use uuid::Uuid;

use workforce_agent::runner::{
    ApprovalDecision, ApprovalRoute, ApprovalRouteCtx, ApprovalRouter, PendingApprovalCore,
};
use workforce_identity::store::{IdentityFilter, IdentityStore};
use workforce_identity::team::TeamStore;
use workforce_identity::types::IdentityRole;
use workforce_permissions::store::PermissionStore;
use workforce_permissions::types::{ApproverRef, PermissionScope};

use super::store::{Kept, PendingApprovalStore, Trust};

/// Same short TTL the cascade gate uses for its team-membership cache —
/// long enough that a multi-turn conversation doesn't hammer the
/// identity store, short enough that "add user to team" propagates
/// within a minute.
const TEAM_CACHE_TTL: Duration = Duration::from_secs(60);

pub struct HubApprovalRouter {
    /// Where designated-approver rules are read; none with `[permissions]`
    /// off, when only a person's own unattended Desk runs are routed.
    permissions: Option<Arc<dyn PermissionStore>>,
    identity: Arc<dyn IdentityStore>,
    team_store: Option<Arc<dyn TeamStore>>,
    pending: Arc<dyn PendingApprovalStore>,
    /// Lifetime of a routed approval before the sweeper expires it.
    default_ttl: Duration,
    /// Lifetime of an ask of an agent that acts on its own before it is
    /// declined (`[sentinel] ask_ttl_minutes`).
    ask_ttl: Duration,
    /// The person who owns an agent, asked on a turn that isn't a person's.
    owner_of: OwnerOf,
    /// Whether a job's, monitor's or workflow's ask is routed to a person
    /// as an agent acting on its own's is: on a hub without Desk, where
    /// Desk's own unattended routing doesn't reach.
    routes_unattended_runs: bool,
    /// Where each call a person's trust for the day lets run is kept.
    audit: Option<Arc<dyn workforce_common::telemetry::TelemetryStore>>,
    team_cache: Mutex<HashMap<Uuid, (Vec<String>, Instant)>>,
}

/// The identity id of the person who owns an agent, by the agent's id.
pub type OwnerOf = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

impl HubApprovalRouter {
    pub fn new(
        permissions: Option<Arc<dyn PermissionStore>>,
        identity: Arc<dyn IdentityStore>,
        pending: Arc<dyn PendingApprovalStore>,
        default_ttl: Duration,
    ) -> Self {
        Self {
            permissions,
            identity,
            team_store: None,
            pending,
            default_ttl,
            ask_ttl: default_ttl,
            owner_of: Arc::new(|_| None),
            routes_unattended_runs: false,
            audit: None,
            team_cache: Mutex::new(HashMap::new()),
        }
    }

    /// How long an ask of an agent that acts on its own waits for the
    /// person before it is declined.
    pub fn with_ask_ttl(mut self, ask_ttl: Duration) -> Self {
        self.ask_ttl = ask_ttl;
        self
    }

    /// Who owns each agent, for what an agent acting on its own asks on a
    /// turn that isn't a person's (a system job's).
    pub fn with_owners(mut self, owner_of: OwnerOf) -> Self {
        self.owner_of = owner_of;
        self
    }

    /// Route every unattended run's ask to a person
    /// ([`Self::routes_unattended_runs`]).
    pub fn routing_unattended_runs(mut self, on: bool) -> Self {
        self.routes_unattended_runs = on;
        self
    }

    /// Keep each call a person's trust for the day lets run in `telemetry`'s
    /// audit log.
    pub fn with_audit(
        mut self,
        telemetry: Arc<dyn workforce_common::telemetry::TelemetryStore>,
    ) -> Self {
        self.audit = Some(telemetry);
        self
    }

    pub fn with_team_store(mut self, team_store: Arc<dyn TeamStore>) -> Self {
        self.team_store = Some(team_store);
        self
    }

    /// Resolve the requester's team UUIDs as strings — the shape the
    /// scope lookup expects. Mirrors `CascadePermissionGate::team_ids_for`
    /// (UUID-parse guard, fail-open to empty, short-TTL cache); a missing
    /// team store or non-UUID user simply yields no Team-scope rules.
    fn team_ids_for(&self, user_id: &str) -> Vec<String> {
        let Some(store) = self.team_store.as_ref() else {
            return Vec::new();
        };
        let Ok(uid) = Uuid::from_str(user_id) else {
            return Vec::new();
        };
        {
            let cache = self.team_cache.lock();
            if let Some((teams, deadline)) = cache.get(&uid) {
                if Instant::now() < *deadline {
                    return teams.clone();
                }
            }
        }
        let teams = match store.teams_for_member(uid) {
            Ok(rows) => rows.into_iter().map(|t| t.id.to_string()).collect(),
            Err(e) => {
                tracing::warn!(error = %e, user = %user_id, "team lookup failed; routing without Team-scope rules");
                Vec::new()
            }
        };
        self.team_cache
            .lock()
            .insert(uid, (teams.clone(), Instant::now() + TEAM_CACHE_TTL));
        teams
    }

    /// Expand `ApproverRef`s to distinct internal user ids, preserving
    /// first-seen order so route() is deterministic. Role refs resolve
    /// via `IdentityStore::list(role)`.
    fn expand_approvers(&self, refs: &[ApproverRef]) -> Vec<String> {
        let mut seen = std::collections::HashSet::new();
        let mut out = Vec::new();
        let mut push = |id: String, out: &mut Vec<String>| {
            if seen.insert(id.clone()) {
                out.push(id);
            }
        };
        for r in refs {
            match r {
                ApproverRef::User { id } => push(id.clone(), &mut out),
                ApproverRef::Role { role } => {
                    let filter = IdentityFilter {
                        role: Some(IdentityRole::from_str_lossy(role)),
                        ..IdentityFilter::default()
                    };
                    match self.identity.list(&filter) {
                        Ok(ids) => {
                            for identity in ids {
                                push(identity.id.to_string(), &mut out);
                            }
                        }
                        Err(e) => {
                            tracing::warn!(error = %e, role = %role, "role expansion failed for approval routing")
                        }
                    }
                }
            }
        }
        out
    }

    /// Drop the requester (when self-approval is off) and any candidate
    /// without a linked Slack id (cannot DM), preserving order.
    fn filter_eligible(
        &self,
        candidates: Vec<String>,
        requester: &str,
        allow_self_approval: bool,
    ) -> Vec<String> {
        candidates
            .into_iter()
            .filter(|id| allow_self_approval || id != requester)
            .filter(|id| self.has_slack_link(id))
            .collect()
    }

    fn has_slack_link(&self, user_id: &str) -> bool {
        let Ok(uuid) = Uuid::from_str(user_id) else {
            return false;
        };
        matches!(
            self.identity.get_by_id(uuid),
            Ok(Some(identity)) if identity.linked_ids.get("slack").is_some_and(|s| !s.is_empty())
        )
    }
}

/// A run nobody attends that was made in a Desk conversation, a job or a
/// workflow, has no one to answer a self-serve prompt: its own person, the
/// one whose conversation it answers to and who decides as an identity, is
/// asked there instead, as a routed approval only they need give. Every
/// other decision stands.
fn for_unattended_desk(
    decision: ApprovalDecision,
    requester: &str,
    desk: Option<&workforce_common::channels::desk::DeskScope>,
    ttl: Duration,
) -> ApprovalDecision {
    match (decision, desk) {
        (ApprovalDecision::SelfServe, Some(scope))
            if !scope.attended && scope.owner == requester && Uuid::from_str(requester).is_ok() =>
        {
            ApprovalDecision::Routed(ApprovalRoute {
                approver_user_ids: vec![requester.to_string()],
                allow_self_approval: true,
                ttl,
            })
        }
        (decision, _) => decision,
    }
}

/// A Desk group's boss woken by its engines runs with nobody there: what it
/// would ask in its conversation is asked of the conversation's person, as
/// a routed approval only they need give, delivered into the group's Slack
/// thread and to Desk. Only a wake turn (or one resumed from a wake's
/// approval) runs under [`crate::boss_links::wake::ORIGIN`], and only after
/// the conversation proved to be the person's; a rule that routes the call
/// to someone else still stands.
fn for_boss_wake(decision: ApprovalDecision, requester: &str, ttl: Duration) -> ApprovalDecision {
    let waking = workforce_agent::runner::CURRENT_AUTOMATED_ORIGIN
        .try_with(|o| o == crate::boss_links::wake::ORIGIN)
        .unwrap_or(false);
    match decision {
        ApprovalDecision::SelfServe if waking && Uuid::from_str(requester).is_ok() => {
            ApprovalDecision::Routed(ApprovalRoute {
                approver_user_ids: vec![requester.to_string()],
                allow_self_approval: true,
                ttl,
            })
        }
        decision => decision,
    }
}

/// What unattended work asks never waits on a prompt in one process, nor
/// is refused with nobody told: it is asked durably of `asked` (the person
/// whose turn it is, else the agent's owner, else the hub's admins),
/// answered from wherever they are, and waits `ttl` before it is declined.
/// With nobody to ask it is asked as before. A rule that routes it to
/// someone else still stands, on the same wait.
fn for_unattended(
    decision: ApprovalDecision,
    asked: impl FnOnce() -> Vec<String>,
    ttl: Duration,
) -> ApprovalDecision {
    match decision {
        ApprovalDecision::SelfServe => match asked() {
            asked if asked.is_empty() => ApprovalDecision::SelfServe,
            asked => ApprovalDecision::Routed(ApprovalRoute {
                approver_user_ids: asked,
                allow_self_approval: true,
                ttl,
            }),
        },
        ApprovalDecision::Routed(route) => ApprovalDecision::Routed(ApprovalRoute { ttl, ..route }),
        decision => decision,
    }
}

/// `id` when it names a person (an identity), not a system caller.
pub(crate) fn person(id: &str) -> Option<String> {
    Uuid::from_str(id).is_ok().then(|| id.to_string())
}

/// The one person `decision` asks about their own call: `requester`'s own
/// prompt, or a routed approval's only approver when the call is theirs or
/// a system job's (the owner it goes to), never another person's.
fn asked_alone(decision: &ApprovalDecision, requester: &str) -> Option<String> {
    match decision {
        ApprovalDecision::SelfServe => person(requester),
        ApprovalDecision::Routed(route) => match route.approver_user_ids.as_slice() {
            [only] if person(requester).is_none_or(|requester| requester == *only) => person(only),
            _ => None,
        },
        ApprovalDecision::DenyUnreachable | ApprovalDecision::Trusted => None,
    }
}

impl ApprovalRouter for HubApprovalRouter {
    fn route(&self, ctx: &ApprovalRouteCtx<'_>) -> ApprovalDecision {
        let ruled = self.route_by_rules(ctx);
        let unruled = ruled.is_none();
        let decision = for_unattended_desk(
            ruled.unwrap_or(ApprovalDecision::SelfServe),
            ctx.user_id,
            workforce_agent::runner::current_desk().as_ref(),
            self.default_ttl,
        );
        let decision = for_boss_wake(decision, ctx.user_id, self.default_ttl);
        let decision = match self.unattended() {
            true => for_unattended(decision, || self.asked(ctx), self.ask_ttl),
            false => decision,
        };
        match unruled {
            true => self.trusted_or(ctx, decision),
            false => decision,
        }
    }

    /// An ask of unattended work is its approvers' at once, on Desk's
    /// floor and their phone, kept reminded until it is answered, and
    /// declined, said, when it lapses.
    fn defer(&self, record: &PendingApprovalCore) -> eyre::Result<()> {
        self.defer_core(record)?;
        if !self.unattended() {
            return Ok(());
        }
        let targeted = self.pending.targets(&record.request_id)?;
        for approver in &record.approver_user_ids {
            if !targeted.iter().any(|t| &t.approver_id == approver) {
                self.pending.add_target(&record.request_id, approver, "")?;
            }
        }
        self.pending.keep(&record.request_id, Kept::Reminded)?;
        super::approvers_changed(record.approver_user_ids.iter().map(String::as_str));
        Ok(())
    }
}

impl HubApprovalRouter {
    /// Whether the turn running here is routed as one nobody sits in on:
    /// an agent's that acts on its own, or, where
    /// [`Self::routes_unattended_runs`], a run of a job, monitor, workflow
    /// or other unattended work ([`workforce_agent::runner::current_run_source`]).
    fn unattended(&self) -> bool {
        workforce_agent::runner::acting_on_its_own()
            || (self.routes_unattended_runs
                && workforce_agent::runner::current_run_source().is_some())
    }

    /// Who unattended work's ask goes to: the person whose turn it is, else
    /// the agent's owner, else the hub's active admins. When there is
    /// nobody, the log says so and the run is told it wasn't approved.
    fn asked(&self, ctx: &ApprovalRouteCtx<'_>) -> Vec<String> {
        let asked = person(ctx.user_id)
            .or_else(|| (self.owner_of)(ctx.agent_id).and_then(|owner| person(&owner)))
            .map(|one| vec![one])
            .unwrap_or_else(|| self.admins());
        if asked.is_empty() {
            tracing::warn!(agent = %ctx.agent_id, tool = %ctx.tool_name, "unattended work needs a person's approval and nobody can be asked: no person runs it, its agent has no owner and the hub no active admin");
        }
        asked
    }

    fn admins(&self) -> Vec<String> {
        let filter = IdentityFilter {
            role: Some(IdentityRole::SystemAdmin),
            status: Some(workforce_identity::types::IdentityStatus::Active),
            ..IdentityFilter::default()
        };
        self.identity
            .list(&filter)
            .map(|admins| admins.into_iter().map(|a| a.id.to_string()).collect())
            .unwrap_or_else(|e| {
                tracing::warn!(error = %e, "listing the hub's admins to ask failed");
                Vec::new()
            })
    }

    /// [`ApprovalDecision::Trusted`] when `decision` would ask one person
    /// alone (the caller, or the owner a system job asks), only the permissions ask about it
    /// ([`ApprovalRouteCtx::trust`]), it is trustable now
    /// ([`trustable_view`](workforce_agent::tools::view::trustable_view)),
    /// and they trust its agent with its tool on its connection today;
    /// `decision` otherwise. Each call so let run is kept in the audit log.
    fn trusted_or(
        &self,
        ctx: &ApprovalRouteCtx<'_>,
        decision: ApprovalDecision,
    ) -> ApprovalDecision {
        let trust =
            ctx.trust
                .zip(asked_alone(&decision, ctx.user_id))
                .and_then(|(tools, person)| {
                    workforce_agent::tools::view::trustable_view(tools, ctx.tool_name, ctx.input)
                        .map(|view| Trust {
                            person,
                            agent: ctx.agent_id.to_string(),
                            tool: ctx.tool_name.to_string(),
                            connection: view.connection,
                        })
                });
        let Some(trust) = trust else {
            return decision;
        };
        match self.pending.trusted_until(&trust, chrono::Utc::now()) {
            Ok(Some(until)) => {
                if let Some(telemetry) = &self.audit {
                    super::trust::audit(telemetry, super::trust::TRUSTED_CALL, &trust, until);
                }
                tracing::info!(agent = %trust.agent, tool = %trust.tool, %until, "a call ran without asking: its person trusts it today");
                ApprovalDecision::Trusted
            }
            Ok(None) => decision,
            Err(e) => {
                tracing::warn!(error = %e, tool = %ctx.tool_name, "reading a trust for the day failed; asking");
                decision
            }
        }
    }

    /// Who the permission rules say approves the call, after the
    /// four-eyes and Slack-reachability filters; `None` when no rule
    /// names anyone for it.
    fn route_by_rules(&self, ctx: &ApprovalRouteCtx<'_>) -> Option<ApprovalDecision> {
        let permissions = self.permissions.as_ref()?;
        let team_ids = self.team_ids_for(ctx.user_id);
        let mut scopes: Vec<(PermissionScope, &str)> = vec![
            (PermissionScope::Agent, ctx.agent_id),
            (PermissionScope::User, ctx.user_id),
        ];
        scopes.extend(team_ids.iter().map(|t| (PermissionScope::Team, t.as_str())));

        let rule = match permissions.approval_routing_for(&scopes, ctx.tool_name) {
            Ok(rule) => rule?,
            Err(e) => {
                tracing::warn!(error = %e, tool = %ctx.tool_name, "approval routing lookup failed; self-serve");
                return Some(ApprovalDecision::SelfServe);
            }
        };

        let candidates = self.expand_approvers(&rule.approvers);
        let eligible = self.filter_eligible(candidates, ctx.user_id, rule.allow_self_approval);

        Some(if !eligible.is_empty() {
            ApprovalDecision::Routed(ApprovalRoute {
                approver_user_ids: eligible,
                allow_self_approval: rule.allow_self_approval,
                ttl: self.default_ttl,
            })
        } else if rule.allow_self_approval {
            ApprovalDecision::SelfServe
        } else {
            ApprovalDecision::DenyUnreachable
        })
    }

    fn defer_core(&self, record: &PendingApprovalCore) -> eyre::Result<()> {
        let (workspace_id, thread_ts) = parse_session_key(&record.session_key);
        let expires_at = chrono::Utc::now()
            + chrono::Duration::from_std(record.ttl)
                .unwrap_or_else(|_| chrono::Duration::hours(24));
        self.pending.insert_core(
            record,
            workspace_id.as_deref(),
            thread_ts.as_deref(),
            expires_at,
        )
    }
}

/// Split a `slack:ws:channel:thread` session key into workspace + thread.
/// The channel is already on the core row; thread may be empty.
pub fn parse_session_key(session_key: &str) -> (Option<String>, Option<String>) {
    let parts: Vec<&str> = session_key.splitn(4, ':').collect();
    let nonempty = |s: &str| (!s.is_empty()).then(|| s.to_string());
    match parts.as_slice() {
        ["slack", ws, _chan, thread] => (nonempty(ws), nonempty(thread)),
        ["slack", ws, _chan] => (nonempty(ws), None),
        _ => (None, None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use workforce_identity::sqlite::SqliteIdentityStore;
    use workforce_identity::types::{Identity, IdentityRole};
    use workforce_permissions::sqlite::SqlitePermissionStore;
    use workforce_permissions::types::{PermissionOrigin, PermissionRule, PermissionState};

    use crate::approvals::store::SqlitePendingApprovalStore;

    fn identity(id: Uuid, role: IdentityRole, slack: Option<&str>) -> Identity {
        let mut ident = Identity::new(format!("user-{id}"), role);
        ident.id = id;
        if let Some(s) = slack {
            ident.linked_ids.insert("slack".to_string(), s.to_string());
        }
        ident
    }

    #[tokio::test]
    async fn a_boss_wake_asks_its_own_person_and_only_a_wake_does() {
        use workforce_agent::runner::CURRENT_AUTOMATED_ORIGIN;
        let person = Uuid::new_v4().to_string();
        let ttl = Duration::from_secs(60);
        let waking = |origin: &'static str, decision: ApprovalDecision, requester: String| {
            CURRENT_AUTOMATED_ORIGIN.scope(origin.to_string(), async move {
                for_boss_wake(decision, &requester, ttl)
            })
        };
        match waking(
            crate::boss_links::wake::ORIGIN,
            ApprovalDecision::SelfServe,
            person.clone(),
        )
        .await
        {
            ApprovalDecision::Routed(route) => {
                assert_eq!(route.approver_user_ids, vec![person.clone()]);
                assert!(route.allow_self_approval);
            }
            _ => panic!("the person is asked"),
        }
        // Any other origin, or none, asks in the conversation as before.
        assert!(matches!(
            waking("heartbeat", ApprovalDecision::SelfServe, person.clone()).await,
            ApprovalDecision::SelfServe
        ));
        assert!(matches!(
            for_boss_wake(ApprovalDecision::SelfServe, &person, ttl),
            ApprovalDecision::SelfServe
        ));
        // A requester that isn't a person, or a rule's own route, stands.
        assert!(matches!(
            waking(
                crate::boss_links::wake::ORIGIN,
                ApprovalDecision::SelfServe,
                "scheduler".into()
            )
            .await,
            ApprovalDecision::SelfServe
        ));
        assert!(matches!(
            waking(
                crate::boss_links::wake::ORIGIN,
                ApprovalDecision::DenyUnreachable,
                person.clone()
            )
            .await,
            ApprovalDecision::DenyUnreachable
        ));
    }

    #[test]
    fn an_unattended_desk_run_asks_its_own_person_and_nothing_else_changes() {
        use workforce_common::channels::desk::{DeskPlace, DeskScope, DeskTarget};
        let person = Uuid::new_v4().to_string();
        let scope = |attended, owner: &str| DeskScope {
            target: DeskTarget::of_turn(&DeskPlace::Dm { thread: None }, "desk", None, false),
            attended,
            relayed: false,
            relayed_by: None,
            owner: owner.into(),
        };
        let ttl = Duration::from_secs(60);
        let route = |requester: &str, desk: Option<&DeskScope>| {
            for_unattended_desk(ApprovalDecision::SelfServe, requester, desk, ttl)
        };
        match route(&person, Some(&scope(false, &person))) {
            ApprovalDecision::Routed(route) => {
                assert_eq!(route.approver_user_ids, vec![person.clone()]);
                assert!(route.allow_self_approval);
            }
            _ => panic!("expected the person to be asked"),
        }
        assert!(matches!(
            route(&person, Some(&scope(true, &person))),
            ApprovalDecision::SelfServe
        ));
        assert!(matches!(route(&person, None), ApprovalDecision::SelfServe));
        assert!(
            matches!(
                route(&person, Some(&scope(false, &Uuid::new_v4().to_string()))),
                ApprovalDecision::SelfServe
            ),
            "a run answering to someone else's conversation does not ask them"
        );
        assert!(
            matches!(
                route("device-1", Some(&scope(false, "device-1"))),
                ApprovalDecision::SelfServe
            ),
            "a device decides no routed approval"
        );
        assert!(matches!(
            for_unattended_desk(
                ApprovalDecision::DenyUnreachable,
                &person,
                Some(&scope(false, &person)),
                ttl
            ),
            ApprovalDecision::DenyUnreachable
        ));
    }

    struct Fixture {
        router: HubApprovalRouter,
        permissions: Arc<dyn PermissionStore>,
    }

    fn fixture(identities: Vec<Identity>) -> Fixture {
        let permissions: Arc<dyn PermissionStore> =
            Arc::new(SqlitePermissionStore::in_memory().unwrap());
        let id_store = Arc::new(SqliteIdentityStore::in_memory().unwrap());
        for i in &identities {
            id_store.create(i).unwrap();
        }
        let identity: Arc<dyn IdentityStore> = id_store;
        let pending: Arc<dyn PendingApprovalStore> =
            Arc::new(SqlitePendingApprovalStore::in_memory().unwrap());
        let router = HubApprovalRouter::new(
            Some(Arc::clone(&permissions)),
            identity,
            pending,
            Duration::from_secs(3600),
        )
        .routing_unattended_runs(true);
        Fixture {
            router,
            permissions,
        }
    }

    fn rule_with_approvers(
        agent: &str,
        approvers: Vec<ApproverRef>,
        allow_self: bool,
    ) -> PermissionRule {
        PermissionRule::new(
            PermissionScope::Agent,
            agent,
            "vault.*",
            PermissionState::AlwaysAsk,
            PermissionOrigin::Admin,
        )
        .with_approvers(approvers)
        .with_allow_self_approval(allow_self)
    }

    fn ctx<'a>(user: &'a str, agent: &'a str, tool: &'a str) -> ApprovalRouteCtx<'a> {
        ApprovalRouteCtx {
            user_id: user,
            agent_id: agent,
            tool_name: tool,
            input: &serde_json::Value::Null,
            trust: None,
        }
    }

    #[tokio::test]
    async fn without_permission_rules_only_an_unattended_desk_run_is_routed_to_its_person() {
        use workforce_common::channels::desk::{DeskPlace, DeskScope, DeskTarget};
        let router = HubApprovalRouter::new(
            None,
            Arc::new(SqliteIdentityStore::in_memory().unwrap()),
            Arc::new(SqlitePendingApprovalStore::in_memory().unwrap()),
            Duration::from_secs(3600),
        );
        let uid = Uuid::new_v4().to_string();
        assert!(matches!(
            router.route(&ctx(&uid, "atlas", "slack.send")),
            ApprovalDecision::SelfServe
        ));
        let scope = DeskScope {
            target: DeskTarget::of_turn(&DeskPlace::Dm { thread: None }, "desk", None, false),
            attended: false,
            relayed: false,
            relayed_by: None,
            owner: uid.clone(),
        };
        let routed = workforce_agent::runner::with_desk(Some(scope), async {
            router.route(&ctx(&uid, "atlas", "slack.send"))
        })
        .await;
        match routed {
            ApprovalDecision::Routed(route) => assert_eq!(route.approver_user_ids, vec![uid]),
            _ => panic!("a Desk-made job's person is asked"),
        }
    }

    #[test]
    fn no_rule_is_self_serve() {
        let f = fixture(vec![]);
        let uid = Uuid::new_v4().to_string();
        assert!(matches!(
            f.router.route(&ctx(&uid, "atlas", "vault.delete")),
            ApprovalDecision::SelfServe
        ));
    }

    #[test]
    fn reachable_approver_routes() {
        let bob = Uuid::new_v4();
        let f = fixture(vec![identity(bob, IdentityRole::Manager, Some("U_BOB"))]);
        f.permissions
            .upsert_rule(&rule_with_approvers(
                "atlas",
                vec![ApproverRef::User {
                    id: bob.to_string(),
                }],
                false,
            ))
            .unwrap();
        let alice = Uuid::new_v4().to_string();
        match f.router.route(&ctx(&alice, "atlas", "vault.delete")) {
            ApprovalDecision::Routed(route) => {
                assert_eq!(route.approver_user_ids, vec![bob.to_string()]);
                assert!(!route.allow_self_approval);
            }
            _ => panic!("expected Routed"),
        }
    }

    #[test]
    fn requester_excluded_when_self_approval_off() {
        let alice = Uuid::new_v4();
        let bob = Uuid::new_v4();
        let f = fixture(vec![
            identity(alice, IdentityRole::Manager, Some("U_ALICE")),
            identity(bob, IdentityRole::Manager, Some("U_BOB")),
        ]);
        // Role-based rule names every manager; alice (the requester) is one.
        f.permissions
            .upsert_rule(&rule_with_approvers(
                "atlas",
                vec![ApproverRef::Role {
                    role: "manager".to_string(),
                }],
                false,
            ))
            .unwrap();
        match f
            .router
            .route(&ctx(&alice.to_string(), "atlas", "vault.delete"))
        {
            ApprovalDecision::Routed(route) => {
                assert_eq!(
                    route.approver_user_ids,
                    vec![bob.to_string()],
                    "requester dropped by four-eyes"
                );
            }
            _ => panic!("expected Routed"),
        }
    }

    #[test]
    fn requester_included_when_self_approval_on() {
        let alice = Uuid::new_v4();
        let f = fixture(vec![identity(
            alice,
            IdentityRole::Manager,
            Some("U_ALICE"),
        )]);
        f.permissions
            .upsert_rule(&rule_with_approvers(
                "atlas",
                vec![ApproverRef::Role {
                    role: "manager".to_string(),
                }],
                true,
            ))
            .unwrap();
        match f
            .router
            .route(&ctx(&alice.to_string(), "atlas", "vault.delete"))
        {
            ApprovalDecision::Routed(route) => {
                assert_eq!(route.approver_user_ids, vec![alice.to_string()]);
            }
            _ => panic!("expected Routed"),
        }
    }

    #[test]
    fn unreachable_approver_dropped() {
        let bob = Uuid::new_v4();
        // bob has no slack link → not reachable.
        let f = fixture(vec![identity(bob, IdentityRole::Manager, None)]);
        f.permissions
            .upsert_rule(&rule_with_approvers(
                "atlas",
                vec![ApproverRef::User {
                    id: bob.to_string(),
                }],
                false,
            ))
            .unwrap();
        let alice = Uuid::new_v4().to_string();
        // No reachable approver + self-approval off → deny-fast.
        assert!(matches!(
            f.router.route(&ctx(&alice, "atlas", "vault.delete")),
            ApprovalDecision::DenyUnreachable
        ));
    }

    #[test]
    fn empty_eligible_with_self_approval_falls_back_to_self_serve() {
        let bob = Uuid::new_v4();
        let f = fixture(vec![identity(bob, IdentityRole::Manager, None)]);
        f.permissions
            .upsert_rule(&rule_with_approvers(
                "atlas",
                vec![ApproverRef::User {
                    id: bob.to_string(),
                }],
                true,
            ))
            .unwrap();
        let alice = Uuid::new_v4().to_string();
        assert!(matches!(
            f.router.route(&ctx(&alice, "atlas", "vault.delete")),
            ApprovalDecision::SelfServe
        ));
    }

    #[test]
    fn requester_only_candidate_self_off_denies() {
        let alice = Uuid::new_v4();
        let f = fixture(vec![identity(
            alice,
            IdentityRole::Manager,
            Some("U_ALICE"),
        )]);
        f.permissions
            .upsert_rule(&rule_with_approvers(
                "atlas",
                vec![ApproverRef::User {
                    id: alice.to_string(),
                }],
                false,
            ))
            .unwrap();
        assert!(matches!(
            f.router
                .route(&ctx(&alice.to_string(), "atlas", "vault.delete")),
            ApprovalDecision::DenyUnreachable
        ));
    }

    #[test]
    fn defer_persists_core_with_parsed_session() {
        let bob = Uuid::new_v4();
        let f = fixture(vec![identity(bob, IdentityRole::Manager, Some("U_BOB"))]);
        let core = PendingApprovalCore {
            request_id: Uuid::new_v4().to_string(),
            agent_id: "atlas".to_string(),
            session_key: "slack:T123:C456:THREAD9".to_string(),
            channel_id: "C456".to_string(),
            requester_user_id: "alice".to_string(),
            tool_name: "vault.delete".to_string(),
            tool_input: serde_json::json!({"id": 1}),
            reason: "r".to_string(),
            allow_self_approval: false,
            approver_user_ids: vec![bob.to_string()],
            ttl: Duration::from_secs(60),
            chat: false,
            origin: None,
            content_scope: None,
            source: None,
        };
        f.router.defer(&core).unwrap();
        // Read it back through the same pending store via a fresh handle.
        let row = f
            .router
            .pending
            .get(&core.request_id)
            .unwrap()
            .expect("persisted");
        assert_eq!(row.workspace_id.as_deref(), Some("T123"));
        assert_eq!(row.thread_ts.as_deref(), Some("THREAD9"));
        assert_eq!(row.channel_id.as_deref(), Some("C456"));
        assert!(row.expires_at > Utc::now());
    }

    /// What an agent that acts on its own asks goes to the person whose
    /// turn it is, on the shorter wait, and is kept reminded; a rule's route
    /// keeps its approvers on that wait; one that asks first is asked as
    /// ever.
    #[tokio::test]
    async fn an_ask_on_its_own_is_routed_to_its_person_and_kept_reminded() {
        let person = Uuid::new_v4().to_string();
        let f = fixture(vec![]);
        let router = f.router.with_ask_ttl(Duration::from_secs(240 * 60));
        async fn on_its_own<T>(future: impl std::future::Future<Output = T>) -> T {
            workforce_agent::runner::with_on_its_own(
                Some(Arc::new(workforce_agent::runner::KeptInMemory::default())),
                future,
            )
            .await
        }
        let routed = on_its_own(async { router.route(&ctx(&person, "atlas", "vault.get")) }).await;
        match routed {
            ApprovalDecision::Routed(route) => {
                assert_eq!(route.approver_user_ids, vec![person.clone()]);
                assert!(route.allow_self_approval);
                assert_eq!(route.ttl, Duration::from_secs(240 * 60));
            }
            _ => panic!("routed to the person"),
        }
        assert!(matches!(
            router.route(&ctx(&person, "atlas", "vault.get")),
            ApprovalDecision::SelfServe
        ));
        let ruled = ApprovalRoute {
            approver_user_ids: vec!["bob".into()],
            allow_self_approval: false,
            ttl: Duration::from_secs(3600),
        };
        match for_unattended(
            ApprovalDecision::Routed(ruled),
            || vec![person.clone()],
            Duration::from_secs(60),
        ) {
            ApprovalDecision::Routed(route) => {
                assert_eq!(route.approver_user_ids, vec!["bob".to_string()]);
                assert_eq!(route.ttl, Duration::from_secs(60));
            }
            _ => panic!("the rule's route stands"),
        }
        assert!(matches!(
            for_unattended(
                ApprovalDecision::SelfServe,
                Vec::new,
                Duration::from_secs(60)
            ),
            ApprovalDecision::SelfServe
        ));

        let core = |id: &str| PendingApprovalCore {
            request_id: id.to_string(),
            agent_id: "atlas".to_string(),
            session_key: "desk:s1".to_string(),
            channel_id: String::new(),
            requester_user_id: person.clone(),
            tool_name: "vault.get".to_string(),
            tool_input: serde_json::json!({}),
            reason: "a secret".to_string(),
            allow_self_approval: true,
            approver_user_ids: vec![person.clone()],
            ttl: Duration::from_secs(60),
            chat: false,
            origin: None,
            content_scope: None,
            source: None,
        };
        let (kept, asked_first) = (Uuid::new_v4().to_string(), Uuid::new_v4().to_string());
        on_its_own(async { router.defer(&core(&kept)).unwrap() }).await;
        router.defer(&core(&asked_first)).unwrap();
        assert_eq!(router.pending.kept(&kept).unwrap(), Some(Kept::Reminded));
        assert_eq!(router.pending.kept(&asked_first).unwrap(), None);
        let approvers = |id: &str| {
            router
                .pending
                .targets(id)
                .unwrap()
                .into_iter()
                .map(|t| t.approver_id)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            approvers(&kept),
            std::slice::from_ref(&person),
            "on the floor at once"
        );
        assert!(approvers(&asked_first).is_empty());
    }

    /// On a turn that isn't a person's (a system job's), the agent's owner
    /// is asked; with no owner, it is asked as before.
    #[tokio::test]
    async fn a_system_turn_s_ask_goes_to_the_agent_s_owner() {
        let owner = Uuid::new_v4().to_string();
        let known = owner.clone();
        let router = fixture(vec![]).router.with_owners(Arc::new(move |agent| {
            (agent == "atlas").then(|| known.clone())
        }));
        let routed = |agent: &'static str| {
            let router = &router;
            workforce_agent::runner::with_on_its_own(
                Some(Arc::new(workforce_agent::runner::KeptInMemory::default())),
                async move { router.route(&ctx("system", agent, "vault.get")) },
            )
        };
        match routed("atlas").await {
            ApprovalDecision::Routed(route) => assert_eq!(route.approver_user_ids, vec![owner]),
            _ => panic!("routed to the owner"),
        }
        assert!(matches!(
            routed("orphan").await,
            ApprovalDecision::SelfServe
        ));
    }

    fn a_job() -> Option<workforce_agent::runner::RunSource> {
        Some(workforce_agent::runner::RunSource::new(
            workforce_agent::runner::RunKind::Job,
            "nightly",
            "Nightly triage",
        ))
    }

    /// A job's ask goes to a person whatever its agent asks about first:
    /// the person it runs as, else the agent's owner, else the hub's active
    /// admins; only with none of them is it asked as before. A turn a
    /// person sits in on is asked as ever.
    #[tokio::test]
    async fn an_unattended_runs_ask_reaches_its_person_owner_or_admins() {
        use workforce_identity::types::IdentityStatus;
        let (owner, admin, away) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let mut suspended = identity(away, IdentityRole::SystemAdmin, None);
        suspended.status = IdentityStatus::Suspended;
        let f = fixture(vec![
            identity(admin, IdentityRole::SystemAdmin, None),
            suspended,
            identity(Uuid::new_v4(), IdentityRole::Member, None),
        ]);
        let known = owner.to_string();
        let router = f
            .router
            .with_ask_ttl(Duration::from_secs(600))
            .with_owners(Arc::new(move |agent| {
                (agent == "atlas").then(|| known.clone())
            }));
        let in_a_job = |user: String, agent: &'static str| {
            let router = &router;
            workforce_agent::runner::with_run_source(a_job(), async move {
                router.route(&ctx(&user, agent, "linear.issue_create"))
            })
        };
        let asked = |decision: ApprovalDecision| match decision {
            ApprovalDecision::Routed(route) => {
                assert_eq!(route.ttl, Duration::from_secs(600));
                route.approver_user_ids
            }
            _ => panic!("routed durably"),
        };
        let system = || "system".to_string();
        assert_eq!(
            asked(in_a_job(system(), "atlas").await),
            [owner.to_string()]
        );
        assert_eq!(
            asked(in_a_job(system(), "orphan").await),
            [admin.to_string()]
        );
        let person = Uuid::new_v4().to_string();
        assert_eq!(asked(in_a_job(person.clone(), "atlas").await), [person]);
        assert!(matches!(
            router.route(&ctx("system", "atlas", "linear.issue_create")),
            ApprovalDecision::SelfServe
        ));
        let nobody = fixture(vec![]).router;
        assert!(matches!(
            workforce_agent::runner::with_run_source(a_job(), async {
                nobody.route(&ctx("system", "orphan", "linear.issue_create"))
            })
            .await,
            ApprovalDecision::SelfServe
        ));
        let on_desk = router.routing_unattended_runs(false);
        assert!(
            matches!(
                workforce_agent::runner::with_run_source(a_job(), async {
                    on_desk.route(&ctx("system", "atlas", "linear.issue_create"))
                })
                .await,
                ApprovalDecision::SelfServe
            ),
            "a Desk hub's job is routed as it was"
        );
    }

    /// The owner a system job asks may trust it for the day, and their
    /// trust stands in for them on the job's next call.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_owners_trust_stands_in_for_them_on_a_system_jobs_call() {
        let owner = Uuid::new_v4().to_string();
        let known = owner.clone();
        let router = fixture(vec![])
            .router
            .with_owners(Arc::new(move |_| Some(known.clone())));
        let tools = books(workforce_agent::tools::view::Undo::Undoable);
        let acme = serde_json::json!({ "workspace": "Acme" });
        let route = || {
            workforce_agent::runner::with_run_source(a_job(), async {
                router.route(&trusting("system", "kat", EXPLAIN, &acme, &tools))
            })
        };
        assert!(matches!(route().await, ApprovalDecision::Routed(_)));
        router
            .pending
            .grant_trust(
                &Trust {
                    person: owner.clone(),
                    agent: "kat".into(),
                    tool: EXPLAIN.into(),
                    connection: Some("Acme".into()),
                },
                chrono::Utc::now() + chrono::Duration::hours(1),
            )
            .unwrap();
        assert!(matches!(route().await, ApprovalDecision::Trusted));
    }

    /// One approver's trust stands in for their own call or a system job's,
    /// never for another person's call a rule routes to them alone.
    #[test]
    fn a_routed_ask_is_the_approvers_own_only_for_their_call_or_a_jobs() {
        let (approver, member) = (Uuid::new_v4().to_string(), Uuid::new_v4().to_string());
        let to_approver = ApprovalDecision::Routed(ApprovalRoute {
            approver_user_ids: vec![approver.clone()],
            allow_self_approval: true,
            ttl: Duration::from_secs(60),
        });
        assert_eq!(asked_alone(&to_approver, &member), None);
        assert_eq!(
            asked_alone(&to_approver, "scheduler").as_ref(),
            Some(&approver)
        );
        assert_eq!(
            asked_alone(&to_approver, &approver).as_ref(),
            Some(&approver)
        );
        assert_eq!(
            asked_alone(&ApprovalDecision::SelfServe, &member).as_ref(),
            Some(&member)
        );
    }

    /// The runner's own routing, from a turn acting on its own, writes the
    /// row kept reminded and asked of the turn's person.
    #[tokio::test]
    async fn the_runner_routes_what_an_agent_on_its_own_asks() {
        use workforce_agent::runner::{
            route_approval, with_on_its_own, KeptInMemory, RouteResolution, CURRENT_SESSION_KEY,
            CURRENT_USER_ID,
        };
        let person = Uuid::new_v4().to_string();
        let f = fixture(vec![]);
        let resolved = with_on_its_own(
            Some(Arc::new(KeptInMemory::default())),
            CURRENT_USER_ID.scope(
                person.clone(),
                CURRENT_SESSION_KEY.scope("desk:s1".into(), async {
                    route_approval(
                        Some(&f.router),
                        "atlas",
                        "vault.get",
                        "a secret",
                        &serde_json::json!({}),
                        None,
                        None,
                    )
                }),
            ),
        )
        .await;
        let RouteResolution::Routed {
            request_id,
            approver_user_ids,
            ..
        } = resolved
        else {
            panic!("routed durably");
        };
        assert_eq!(approver_user_ids, vec![person]);
        assert_eq!(
            f.router.pending.kept(&request_id).unwrap(),
            Some(Kept::Reminded)
        );
    }

    /// The runner's own routing, from a job of an agent that asks first
    /// and runs as no one, writes the row asked of the agent's owner, on
    /// the floor at once and kept reminded, with the job it came from.
    #[tokio::test]
    async fn the_runner_routes_a_jobs_ask_to_the_agents_owner() {
        use workforce_agent::runner::{
            route_approval, with_run_source, RouteResolution, CURRENT_SESSION_KEY, CURRENT_USER_ID,
        };
        let owner = Uuid::new_v4().to_string();
        let known = owner.clone();
        let router = fixture(vec![])
            .router
            .with_owners(Arc::new(move |_| Some(known.clone())));
        let resolved = with_run_source(
            a_job(),
            CURRENT_USER_ID.scope(
                "scheduler".into(),
                CURRENT_SESSION_KEY.scope("scheduler:nightly".into(), async {
                    route_approval(
                        Some(&router),
                        "atlas",
                        "linear.issue_create",
                        workforce_policy::engine::DEFAULT_ASK,
                        &serde_json::json!({ "title": "t" }),
                        None,
                        None,
                    )
                }),
            ),
        )
        .await;
        let RouteResolution::Routed {
            request_id,
            approver_user_ids,
            ..
        } = resolved
        else {
            panic!("routed durably, never refused on the spot");
        };
        assert_eq!(approver_user_ids, std::slice::from_ref(&owner));
        assert_eq!(
            router.pending.kept(&request_id).unwrap(),
            Some(Kept::Reminded)
        );
        let targets = router.pending.targets(&request_id).unwrap();
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].approver_id, owner);
        let row = router.pending.get(&request_id).unwrap().unwrap();
        assert_eq!(
            row.source.map(|s| s.name).as_deref(),
            Some("Nightly triage")
        );
    }

    use crate::approvals::trust::testing::{books, EXPLAIN};

    fn trusting<'a>(
        user: &'a str,
        agent: &'a str,
        tool: &'a str,
        input: &'a serde_json::Value,
        tools: &'a workforce_agent::tools::registry::ToolRegistry,
    ) -> ApprovalRouteCtx<'a> {
        ApprovalRouteCtx {
            input,
            trust: Some(tools),
            ..ctx(user, agent, tool)
        }
    }

    /// A person's trust lets exactly their own calls of the agent's action
    /// on the connection run without asking, while it lasts, kept in the
    /// audit log; never another person's, agent's, action's or connection's,
    /// one another gate holds, or one no longer undoable when it is called.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_trust_stands_in_only_for_its_own_person_agent_action_and_connection() {
        use workforce_agent::tools::view::Undo;
        let telemetry: Arc<dyn workforce_common::telemetry::TelemetryStore> =
            Arc::new(workforce_common::persistence::SqliteStore::in_memory().unwrap());
        let router = fixture(vec![]).router.with_audit(Arc::clone(&telemetry));
        let person = Uuid::new_v4().to_string();
        let tools = books(Undo::Undoable);
        let acme = serde_json::json!({ "workspace": "Acme" });
        let other = serde_json::json!({ "workspace": "Other" });
        let trusted =
            |ctx: ApprovalRouteCtx<'_>| matches!(router.route(&ctx), ApprovalDecision::Trusted);
        assert!(!trusted(trusting(&person, "robin", EXPLAIN, &acme, &tools)));
        let until = chrono::Utc::now() + chrono::Duration::hours(1);
        router
            .pending
            .grant_trust(
                &Trust {
                    person: person.clone(),
                    agent: "robin".into(),
                    tool: EXPLAIN.into(),
                    connection: Some("Acme".into()),
                },
                until,
            )
            .unwrap();
        assert!(trusted(trusting(&person, "robin", EXPLAIN, &acme, &tools)));
        let someone = Uuid::new_v4().to_string();
        for (user, agent, tool, input) in [
            (someone.as_str(), "robin", EXPLAIN, &acme),
            (person.as_str(), "sam", EXPLAIN, &acme),
            (person.as_str(), "robin", "books.explanation_update", &acme),
            (person.as_str(), "robin", EXPLAIN, &other),
        ] {
            assert!(
                !trusted(trusting(user, agent, tool, input, &tools)),
                "{user} {agent} {tool} {input}"
            );
        }
        assert!(
            !trusted(ApprovalRouteCtx {
                input: &acme,
                ..ctx(&person, "robin", EXPLAIN)
            }),
            "another gate holds it"
        );
        assert!(
            !trusted(trusting(
                &person,
                "robin",
                EXPLAIN,
                &acme,
                &books(Undo::Delete)
            )),
            "no longer undoable when it is called"
        );
        let kept = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let rows = telemetry.recent_audit(10).unwrap();
                if let Some(row) = rows
                    .into_iter()
                    .find(|row| row.action == super::super::trust::TRUSTED_CALL)
                {
                    break row;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("kept within 5 s");
        assert_eq!(
            (kept.actor.as_str(), kept.resource.as_str()),
            (person.as_str(), EXPLAIN)
        );
    }

    /// A trust never waives anyone a rule names, nor stands where a rule
    /// decides who is asked; where the person alone is asked on a run they
    /// don't attend, it stands.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_trust_stands_only_where_the_person_alone_would_be_asked() {
        use workforce_common::channels::desk::{DeskPlace, DeskScope, DeskTarget};
        let bob = Uuid::new_v4();
        let f = fixture(vec![identity(bob, IdentityRole::Manager, Some("U_BOB"))]);
        let person = Uuid::new_v4().to_string();
        let tools = books(workforce_agent::tools::view::Undo::Undoable);
        let acme = serde_json::json!({ "workspace": "Acme" });
        for agent in ["robin", "sam"] {
            f.router
                .pending
                .grant_trust(
                    &Trust {
                        person: person.clone(),
                        agent: agent.into(),
                        tool: EXPLAIN.into(),
                        connection: Some("Acme".into()),
                    },
                    chrono::Utc::now() + chrono::Duration::hours(1),
                )
                .unwrap();
        }
        f.permissions
            .upsert_rule(
                &PermissionRule::new(
                    PermissionScope::Agent,
                    "sam",
                    "books.*",
                    PermissionState::AlwaysAsk,
                    PermissionOrigin::Admin,
                )
                .with_approvers(vec![ApproverRef::User {
                    id: bob.to_string(),
                }])
                .with_allow_self_approval(true),
            )
            .unwrap();
        match f
            .router
            .route(&trusting(&person, "sam", EXPLAIN, &acme, &tools))
        {
            ApprovalDecision::Routed(route) => {
                assert_eq!(route.approver_user_ids, vec![bob.to_string()])
            }
            _ => panic!("the designated approver is still asked"),
        }
        let scope = DeskScope {
            target: DeskTarget::of_turn(&DeskPlace::Dm { thread: None }, "desk", None, false),
            attended: false,
            relayed: false,
            relayed_by: None,
            owner: person.clone(),
        };
        let routed = workforce_agent::runner::with_desk(Some(scope), async {
            f.router
                .route(&trusting(&person, "robin", EXPLAIN, &acme, &tools))
        })
        .await;
        assert!(matches!(routed, ApprovalDecision::Trusted));
    }

    /// The runner's routing carries a trusted call out as one to run.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_runner_runs_a_trusted_call() {
        use workforce_agent::runner::{
            route_approval, RouteResolution, CURRENT_SESSION_KEY, CURRENT_USER_ID,
        };
        let f = fixture(vec![]);
        let person = Uuid::new_v4().to_string();
        let tools = books(workforce_agent::tools::view::Undo::Undoable);
        let acme = serde_json::json!({ "workspace": "Acme" });
        f.router
            .pending
            .grant_trust(
                &Trust {
                    person: person.clone(),
                    agent: "robin".into(),
                    tool: EXPLAIN.into(),
                    connection: Some("Acme".into()),
                },
                chrono::Utc::now() + chrono::Duration::hours(1),
            )
            .unwrap();
        let (router, acme) = (&f.router, &acme);
        let routed = |trust| {
            CURRENT_USER_ID.scope(
                person.clone(),
                CURRENT_SESSION_KEY.scope("desk:s1".into(), async move {
                    route_approval(Some(router), "robin", EXPLAIN, "books", acme, None, trust)
                }),
            )
        };
        assert!(matches!(
            routed(Some(&tools)).await,
            RouteResolution::Trusted
        ));
        assert!(matches!(routed(None).await, RouteResolution::SelfServe));
    }

    #[test]
    fn session_key_parsing_handles_missing_thread() {
        assert_eq!(
            parse_session_key("slack:T1:C1:"),
            (Some("T1".to_string()), None)
        );
        assert_eq!(
            parse_session_key("slack:T1:C1:TS"),
            (Some("T1".to_string()), Some("TS".to_string()))
        );
        assert_eq!(parse_session_key("cli"), (None, None));
    }
}
