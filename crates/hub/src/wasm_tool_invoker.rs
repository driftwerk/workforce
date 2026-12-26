//! Governed tool dispatch for WASM skills — the hub-side implementation of
//! [`SkillToolInvoker`] behind `wf_tool_invoke`.
//!
//! By the time a call reaches this pipeline the host has already enforced the
//! manifest declaration, the user's build-pinned tools grant, the per-
//! invocation budget, and the secret-marker ban. This side runs everything an
//! agent-originated call would face — the capability gate under the calling
//! user's identity, the policy engine, sentinel audit — plus the two rules
//! specific to skill callers: the denied-family recheck (including
//! skill-to-skill calls) and the per-permission URL-host constraint. A
//! synchronous WASM call cannot block on a human: a capability `Ask` needs a
//! matrix pre-allow, and a policy ask is routed to its approvers like the
//! agent's own call, run once approved on the agent's resumed turn, or
//! refused in words where nothing resumes it.

use std::sync::Arc;

use serde_json::Value;
use workforce_agent::tools::registry::ToolRegistry;
use workforce_agent::tools::ToolResult;
use workforce_core::policy::PolicyDecision;
use workforce_core::types::AgentId;
use workforce_identity::store::IdentityStore;
use workforce_policy::engine::PolicyEngine;
use workforce_skills::adapters::bank::scope::{self as bank_scope, Granted};
use workforce_wasm_runtime::manifest::{
    host_matches_allowlist, is_denied_family, ManifestPermission,
};
use workforce_wasm_runtime::types::{SkillCallContext, SkillToolInvoker};

use crate::authz::{authorize, tool_capability, CapabilityMatrixHandle, Decision};
use crate::cap_gate::{fallback_principal, resolve_principal};

/// Longest a skill-invoked platform tool may run.
const TOOL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

/// Total attempts for a rate-limited call: the original plus two retries.
const RATE_LIMIT_ATTEMPTS: u32 = 3;

/// Base backoff before a rate-limited retry; doubles per attempt (2s, 4s).
const RATE_LIMIT_BACKOFF: std::time::Duration = std::time::Duration::from_secs(2);

/// Longest a rate-limited retry will wait, however large the server's
/// Retry-After hint is.
const MAX_RATE_LIMIT_WAIT: std::time::Duration = std::time::Duration::from_secs(60);

/// In-flight calls a `wf_tool_invoke_many` batch may hold at once PER TOOL
/// FAMILY (the `datadog` in `datadog.logs_search`). Bounded so a fan-out
/// doesn't burst-fire every element into the same upstream rate window at
/// t=0; scoped per family so a throttled service serializes only its own
/// elements — the cross-service fan-out the API exists for is unaffected.
const MAX_BATCH_CONCURRENCY: usize = 2;

/// Loads the native adapter behind a tool family (`jira`, `linear`, …) that
/// registers lazily, so a skill granted one of its tools can call it before
/// anything else in the process has loaded it.
pub type AdapterLoader = Arc<dyn Fn(&str) -> eyre::Result<()> + Send + Sync>;

pub struct HubSkillToolInvoker {
    registry: Arc<ToolRegistry>,
    policy: Arc<PolicyEngine>,
    identity_store: Arc<parking_lot::RwLock<Option<Arc<dyn IdentityStore>>>>,
    matrix: CapabilityMatrixHandle,
    handle: tokio::runtime::Handle,
    rate_limit_backoff: std::time::Duration,
    adapter_loader: Option<AdapterLoader>,
    /// Which connectors' tools the agent's `[skills]` hides (a `[desk]` hub).
    connectors: Option<Arc<dyn workforce_agent::tools::access::ToolAccess>>,
    /// The agent's workspace, for its computer gate (a `[desk]` hub).
    workspace: Option<std::path::PathBuf>,
    /// Where a policy ask is routed and its approvers told.
    approvals: Option<Approvals>,
    /// What a bank read is checked against, when not the hub's own.
    bank: Option<crate::skill_bank::SkillBank>,
    /// The gates the agent's own calls pass, which a talk's skill calls do
    /// too.
    gates: Option<AgentGates>,
}

/// An agent's gates by its id: `None` until it is registered.
pub type AgentGates =
    Arc<dyn Fn(&str) -> Option<workforce_agent::tools::dispatch::ToolGates> + Send + Sync>;

/// The gates of the agents `registry` holds, once it is set.
pub fn gates_through(registry: crate::hosts::RegistryCell) -> AgentGates {
    Arc::new(move |agent| {
        let service = registry.get()?.upgrade()?.get(agent)?;
        Some(service.tool_gates(crate::desk_surface::allows()))
    })
}

/// The agent's approval router, late-bound as the service's is, and the
/// registry whose delivery tells a routed ask's approvers.
#[derive(Clone)]
pub struct Approvals {
    pub router: Arc<parking_lot::RwLock<Option<Arc<dyn workforce_agent::runner::ApprovalRouter>>>>,
    pub registry: crate::hosts::RegistryCell,
}

impl HubSkillToolInvoker {
    pub fn new(
        registry: Arc<ToolRegistry>,
        policy: Arc<PolicyEngine>,
        identity_store: Arc<parking_lot::RwLock<Option<Arc<dyn IdentityStore>>>>,
        matrix: CapabilityMatrixHandle,
        handle: tokio::runtime::Handle,
    ) -> Self {
        Self {
            registry,
            policy,
            identity_store,
            matrix,
            handle,
            rate_limit_backoff: RATE_LIMIT_BACKOFF,
            adapter_loader: None,
            connectors: None,
            workspace: None,
            approvals: None,
            bank: None,
            gates: None,
        }
    }

    /// Decides a talk's skill calls by the agent's own gates too: without
    /// them, a talk's skill calls nothing.
    pub fn with_agent_gates(mut self, gates: AgentGates) -> Self {
        self.gates = Some(gates);
        self
    }

    /// Checks a skill's bank reads against `bank` in place of the hub's.
    pub fn with_skill_bank(mut self, bank: crate::skill_bank::SkillBank) -> Self {
        self.bank = Some(bank);
        self
    }

    /// Route a skill's inner call that policy asks about as the agent's own
    /// call would be ([`Approvals`]).
    pub fn with_approvals(mut self, approvals: Approvals) -> Self {
        self.approvals = Some(approvals);
        self
    }

    /// Refuses a skill's inner call to a connector the agent's `[skills]`
    /// turns off, or a write to one it makes read only.
    /// Decides a skill's inner calls by the agent's computer gate too, as
    /// a call nobody can answer: what would ask runs only where the agent
    /// runs unattended asks, and a refusal stays one.
    pub fn with_computer_gate(mut self, workspace: Option<std::path::PathBuf>) -> Self {
        self.workspace = workspace;
        self
    }

    pub fn with_connector_access(
        mut self,
        access: Option<Arc<dyn workforce_agent::tools::access::ToolAccess>>,
    ) -> Self {
        self.connectors = access;
        self
    }
}

impl HubSkillToolInvoker {
    /// Why the agent's computer gate won't let a skill make this call, if it
    /// won't. A skill can't ask, so a call that would ask is refused unless
    /// the agent runs such calls unattended.
    fn computer_refusal(&self, ctx: &SkillCallContext, tool: &str, args: &Value) -> Option<String> {
        use workforce_core::computer::Verdict;
        let workspace = self.workspace.clone()?;
        let gate = crate::serve::computer_gate_for(&crate::serve::ComputerSubject {
            agent: ctx.agent_id.clone(),
            name: None,
            workspace,
        })?;
        let decision = workforce_agent::tools::computer::decide_unattended(
            Some(gate.as_ref()),
            &self.registry,
            tool,
            args,
        )?;
        match decision.verdict {
            Verdict::Run { .. } => None,
            Verdict::Refuse { refusal } => Some(refusal.sentence),
            Verdict::Ask { .. } | Verdict::Review => Some(format!(
                "{tool} needs the person's say, and a skill can't ask: run it yourself."
            )),
        }
    }
}

/// Whether `tool` belongs to an installed WASM skill (`{skill}.{tool}`).
/// Skills may not invoke other skills — recursion and privilege laundering.
fn is_wasm_skill_tool(tool: &str) -> bool {
    crate::wasm_skill_tools::global_skill_store().is_some_and(|store| {
        store
            .list_installed()
            .iter()
            .any(|s| tool.starts_with(&format!("{}.", s.manifest.name)))
    })
}

/// Every string anywhere in `value` that parses as an absolute http(s) URL.
fn urls_in(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::String(s) => {
            if let Ok(url) = reqwest::Url::parse(s) {
                if matches!(url.scheme(), "http" | "https") {
                    if let Some(host) = url.host_str() {
                        out.push(host.to_string());
                    }
                }
            }
        }
        Value::Array(items) => items.iter().for_each(|v| urls_in(v, out)),
        Value::Object(map) => map.values().for_each(|v| urls_in(v, out)),
        _ => {}
    }
}

/// Why a skill's inner call that needs a person's approval was refused,
/// with what lifts it.
fn cannot_prompt(tool: &str, reason: &str) -> String {
    format!(
        "Policy requires approval for {tool} ({reason}), which a skill cannot prompt for here. \
         An admin can let it go ahead."
    )
}

/// The platform result envelope handed to the guest: tool-level failures are
/// data the skill can branch on, not policy denials.
fn envelope(success: bool, output: Value, error: Option<String>) -> Value {
    serde_json::json!({ "success": success, "output": output, "error": error })
}

/// [`envelope`] plus the typed rate-limit refusal, so skills can branch
/// without sniffing prose.
fn result_envelope(result: ToolResult) -> Value {
    let mut value = envelope(result.success, result.output, result.error);
    if let Some(limit) = result.rate_limited {
        value["rate_limited"] = serde_json::json!({ "retry_after_secs": limit.retry_after_secs });
    }
    value
}

/// The wait before retry `attempt`: exponential backoff from `base`, raised
/// to the server's Retry-After hint when the refusal carries one, capped at
/// [`MAX_RATE_LIMIT_WAIT`]. A fixed 2s/4s ladder alone loses whenever the
/// upstream window resets later than that — every retry then burns inside the
/// same throttled window.
fn retry_wait(
    base: std::time::Duration,
    attempt: u32,
    retry_after_secs: Option<u64>,
) -> std::time::Duration {
    let backoff = base * 2u32.pow(attempt.saturating_sub(1));
    retry_after_secs
        .map(std::time::Duration::from_secs)
        .map_or(backoff, |hint| hint.max(backoff))
        .min(MAX_RATE_LIMIT_WAIT)
}

impl HubSkillToolInvoker {
    /// The synchronous gate every skill-originated call must pass before
    /// dispatch: never-grantable families (including skill-to-skill), the
    /// permission's URL-host constraint, the calling user's capability
    /// matrix, and the policy engine. `Err` is the denial text.
    fn prepare(
        &self,
        ctx: &SkillCallContext,
        permission: &ManifestPermission,
        args: &Value,
    ) -> Result<(), String> {
        let tool = permission.tool.as_str();
        let actor = format!("wasm-skill:{}", ctx.skill_name);

        if is_denied_family(tool) || is_wasm_skill_tool(tool) {
            tracing::warn!(
                target: "sentinel.audit",
                actor = %actor, tool = %tool, user = ?ctx.user_id,
                "skill tool invocation denied: tool family is never grantable"
            );
            return Err(format!(
                "Tool '{tool}' is in a family that can never be granted to a skill \
                 (admin/vault/execution surface and other skills are out of reach)"
            ));
        }

        if let Some(why) = workforce_agent::talk::refusal(tool, args) {
            tracing::warn!(
                target: "sentinel.audit",
                actor = %actor, tool = %tool, user = ?ctx.user_id,
                "skill tool invocation denied: not available in a talk"
            );
            return Err(why);
        }

        if !permission.allowed_hosts.is_empty() {
            let mut hosts = Vec::new();
            urls_in(args, &mut hosts);
            if let Some(bad) = hosts
                .iter()
                .find(|h| !host_matches_allowlist(&permission.allowed_hosts, h))
            {
                let host = match workforce_common::connector_binding::is_personal(tool) {
                    true => workforce_common::seal::PRIVATE_TEXT,
                    false => bad.as_str(),
                };
                tracing::warn!(
                    target: "sentinel.audit",
                    actor = %actor, tool = %tool, host = %host,
                    "skill tool invocation denied: URL host outside the permission's allowed_hosts"
                );
                return Err(format!(
                    "Argument URL host '{bad}' is outside this permission's allowed_hosts \
                     ({}) — declared in Skill.toml [[permissions]]",
                    permission.allowed_hosts.join(", ")
                ));
            }
        }

        if workforce_agent::talk::in_talk() {
            return self.prepare_in_talk(ctx, tool, args);
        }

        if let Some(cap) = tool_capability(tool, args) {
            let user_id = ctx.user_id.as_deref().unwrap_or("");
            let principal = resolve_principal(self.identity_store.read().as_ref(), user_id)
                .unwrap_or_else(fallback_principal);
            let matrix = self.matrix.read().clone();
            match authorize(&principal, cap, &matrix) {
                Decision::Allow => {}
                Decision::Deny => {
                    tracing::warn!(
                        target: "sentinel.audit",
                        actor = %actor, tool = %tool, user = %user_id, capability = cap.key(),
                        "skill tool invocation denied: caller lacks the capability"
                    );
                    crate::permissions_audit::emit_capability_deny(
                        ctx.user_id.as_deref(),
                        tool,
                        cap.key(),
                    );
                    return Err(format!(
                        "The calling user lacks the '{}' capability required by {tool} — \
                         a skill acts with the invoking user's permissions, never more",
                        cap.key()
                    ));
                }
                Decision::Ask => {
                    tracing::warn!(
                        target: "sentinel.audit",
                        actor = %actor, tool = %tool, user = %user_id, capability = cap.key(),
                        "skill tool invocation denied: capability requires interactive approval"
                    );
                    return Err(format!(
                        "{tool} requires interactive approval ('{}'), which a skill cannot \
                         prompt for — an admin can pre-allow it for this user's role in the \
                         capability matrix",
                        cap.key()
                    ));
                }
            }
        }

        // A write a skill makes outside the Desk conversation a person is in
        // needs their say, as the model's own call would: a destination they
        // always allow passes, and otherwise, as a skill cannot ask, it is
        // refused like any call that needs an approval.
        let effect =
            workforce_agent::tools::dispatch::surface_effect_of(&self.registry, tool, args);
        let ruled = self
            .policy
            .evaluate(&workforce_agent::tools::dispatch::policy_request(
                AgentId::new(&ctx.agent_id),
                None,
                None,
                &self.registry,
                tool,
                args,
            ));
        let policy_asks = ruled.decision.requires_approval();
        let policy_response = workforce_agent::tools::dispatch::apply_surface_gate(
            ruled,
            effect.as_ref(),
            workforce_agent::runner::current_desk().as_ref(),
            args,
            false,
            || {
                workforce_agent::tools::dispatch::kept(
                    crate::desk_surface::allows().as_deref(),
                    ctx.user_id.as_deref(),
                    &ctx.agent_id,
                    tool,
                    effect.as_ref().and_then(|e| e.destination()).as_ref(),
                )
            },
        );
        match policy_response.decision {
            PolicyDecision::Allow => {}
            PolicyDecision::Deny { reason } => {
                tracing::warn!(
                    target: "sentinel.audit",
                    actor = %actor, tool = %tool, reason = %reason,
                    "skill tool invocation denied by policy"
                );
                return Err(format!("Denied by policy: {reason}"));
            }
            PolicyDecision::RequireApproval { reason, .. }
                if policy_asks && !workforce_common::connector_binding::is_personal(tool) =>
            {
                return self.ask(ctx, &actor, tool, args, &reason);
            }
            PolicyDecision::RequireApproval { reason, .. } => {
                tracing::warn!(
                    target: "sentinel.audit",
                    actor = %actor, tool = %tool, reason = %reason,
                    "skill tool invocation denied: a post off Desk needs approval"
                );
                return Err(cannot_prompt(tool, &reason));
            }
        }
        Ok(())
    }

    /// Whether a skill may make this call in a talk: through the gate the
    /// talk's own calls pass, with the tool loaded, as the gate reads what it
    /// says of itself. Whatever that gate would ask is refused.
    fn prepare_in_talk(
        &self,
        ctx: &SkillCallContext,
        tool: &str,
        args: &Value,
    ) -> Result<(), String> {
        use workforce_agent::tools::dispatch::{gate_tool_call, GateOutcome};
        let gates = self
            .gates
            .as_ref()
            .and_then(|gates| gates(&ctx.agent_id))
            .ok_or_else(|| format!("{tool} can't be checked for a talk here, so it did not run"))?;
        if self.resolve(tool).is_none() {
            return Err(format!("no tool named '{tool}' is registered"));
        }
        let refused = match gate_tool_call(&gates, &self.policy, &self.registry, tool, args) {
            GateOutcome::Execute { .. } => return Ok(()),
            GateOutcome::Blocked { message, .. } => message,
            GateOutcome::RequireApproval { reason, .. } => {
                workforce_agent::talk::unasked(tool, &reason)
            }
        };
        tracing::warn!(
            target: "sentinel.audit",
            skill = %ctx.skill_name, tool = %tool, user = ?ctx.user_id, reason = %refused,
            "skill tool invocation denied: not available in a talk"
        );
        Err(refused)
    }

    /// What a skill's inner call that policy asks about does: run where its
    /// person trusts it today; else asked durably, as unattended work's ask
    /// is, of the person whose turn it is, the agent's owner or its rule's
    /// approvers, run on the agent's resumed turn once approved, the skill
    /// told so; else, with nothing to resume it (a workflow's tool step),
    /// refused in words.
    fn ask(
        &self,
        ctx: &SkillCallContext,
        actor: &str,
        tool: &str,
        args: &Value,
        reason: &str,
    ) -> Result<(), String> {
        use workforce_agent::runner::RouteResolution;
        let router = self
            .approvals
            .as_ref()
            .and_then(|approvals| approvals.router.read().clone());
        let source = workforce_agent::runner::current_run_source().unwrap_or_else(|| {
            workforce_agent::runner::RunSource::new(
                workforce_agent::runner::RunKind::Skill,
                &ctx.skill_name,
                &ctx.skill_name,
            )
        });
        let routed = workforce_agent::runner::CURRENT_RUN_SOURCE.sync_scope(Some(source), || {
            workforce_agent::runner::route_approval(
                router.as_deref(),
                &ctx.agent_id,
                tool,
                reason,
                args,
                None,
                Some(&self.registry),
            )
        });
        match routed {
            RouteResolution::Trusted => Ok(()),
            RouteResolution::Routed {
                request_id,
                approver_user_ids,
                ..
            } => {
                tracing::info!(
                    target: "sentinel.audit",
                    actor = %actor, tool = %tool, request = %request_id, reason = %reason,
                    "skill tool invocation held: routed to its approvers"
                );
                self.tell_approvers(ctx, tool, args, reason, &request_id, &approver_user_ids);
                Err(format!(
                    "{tool} waits for approval ({reason}). It was asked of {} as request \
                     {request_id}, and runs once approved; the agent is told how it went. \
                     Don't call it again.",
                    match approver_user_ids.len() {
                        1 => "its approver".to_string(),
                        n => format!("{n} approvers"),
                    }
                ))
            }
            RouteResolution::DenyUnreachable => {
                tracing::warn!(
                    target: "sentinel.audit",
                    actor = %actor, tool = %tool, reason = %reason,
                    "skill tool invocation denied: no approver is reachable"
                );
                Err(workforce_agent::runner::UNREACHABLE_APPROVER.to_string())
            }
            RouteResolution::SelfServe => {
                tracing::warn!(
                    target: "sentinel.audit",
                    actor = %actor, tool = %tool, reason = %reason,
                    "skill tool invocation denied: policy requires approval and nothing here can ask"
                );
                #[cfg(feature = "postgres")]
                self.tell_of_refusal(ctx, tool, reason);
                Err(cannot_prompt(tool, reason))
            }
        }
    }

    /// Give the person a needs-you item for a call refused with nothing to
    /// resume it (a workflow's tool step), where the hub runs Desk; a
    /// server hub's signal is the step's failure card and the audit line.
    #[cfg(feature = "postgres")]
    fn tell_of_refusal(&self, ctx: &SkillCallContext, tool: &str, reason: &str) {
        if workforce_agent::runner::routing_scope().is_some() {
            return;
        }
        let Some(service) = self
            .approvals
            .as_ref()
            .and_then(|approvals| approvals.registry.get())
            .and_then(std::sync::Weak::upgrade)
            .and_then(|registry| registry.get(&ctx.agent_id))
        else {
            return;
        };
        let key = format!("skill-refused:{}:{}:{tool}", ctx.agent_id, ctx.skill_name);
        let headline = format!("{tool} didn't run: it needs your approval");
        let text = format!(
            "The skill “{}” called {tool} from work that can't wait for your answer, such as a \
             workflow's tool step, and this hub asks before that ({reason}), so it was refused. \
             Run it from the agent's chat or an agent step, where it can ask you, or have an \
             admin let it go ahead.",
            ctx.skill_name
        );
        self.handle.spawn(async move {
            crate::desk_crew::skill_call_refused(&service, &key, headline, text).await;
        });
    }

    /// Hand a routed ask to delivery, which tells its approvers where they
    /// are (their boss's chat, Slack, Desk's floor).
    fn tell_approvers(
        &self,
        ctx: &SkillCallContext,
        tool: &str,
        args: &Value,
        reason: &str,
        request_id: &str,
        approvers: &[String],
    ) {
        let Some(registry) = self
            .approvals
            .as_ref()
            .and_then(|approvals| approvals.registry.get())
            .and_then(std::sync::Weak::upgrade)
        else {
            tracing::warn!(request = %request_id, "a skill's routed ask has no delivery; it waits in Needs you");
            return;
        };
        let local = |key: &'static tokio::task::LocalKey<String>| {
            key.try_with(Clone::clone).ok().filter(|v| !v.is_empty())
        };
        crate::approvals::slack::hand_off(
            &registry.routed_delivery(),
            crate::hosts::RoutedApproval {
                agent_id: ctx.agent_id.clone(),
                request_id: request_id.to_string(),
                tool_name: tool.to_string(),
                detail: workforce_agent::runner::approval_detail(&self.registry, tool, args),
                reason: reason.to_string(),
                options: workforce_core::policy::PermissionPromptOptions::ask(false),
                approver_user_ids: approvers.to_vec(),
                requester_user_id: ctx.user_id.clone().unwrap_or_default(),
                channel: local(&workforce_agent::runner::CURRENT_CHANNEL_ID),
                thread: local(&workforce_agent::runner::CURRENT_THREAD_ID),
                desk: workforce_agent::runner::current_desk(),
            },
        );
    }

    /// Execute a gated call and shape the platform envelope. Rate-limited
    /// failures (the request was refused, so nothing executed) are retried
    /// with exponential backoff; the guest's epoch deadline is re-armed
    /// after the host call returns, so the added wall time never starves it.
    /// Attach the loader that brings a lazily registered adapter into the
    /// registry on a skill's first call to one of its tools.
    pub fn with_adapter_loader(mut self, loader: AdapterLoader) -> Self {
        self.adapter_loader = Some(loader);
        self
    }

    /// The registered tool, loading its family's adapter first when nothing
    /// in the process has yet.
    fn resolve(&self, tool: &str) -> Option<Arc<dyn workforce_agent::tools::Tool>> {
        self.registry.get(tool).or_else(|| {
            let loader = self.adapter_loader.as_ref()?;
            let family = tool.split('.').next()?;
            match loader(family) {
                Ok(()) => self.registry.get(tool),
                Err(e) => {
                    tracing::warn!(tool = %tool, family = %family, error = %e, "adapter for a skill tool could not be loaded");
                    None
                }
            }
        })
    }

    /// Arms a talk's guard by what `tool` returned to its skill, as a call of
    /// the talk's own does, so the skill's next call is weighed by it.
    fn arm_in_talk(&self, tool: &str, result: &ToolResult) {
        let Some(guard) = workforce_agent::runner::caller_content_guard()
            .filter(|_| workforce_agent::talk::in_talk())
        else {
            return;
        };
        let output = match result.success {
            true => result.output.to_string(),
            false => result.error.clone().unwrap_or_default(),
        };
        workforce_agent::runner::arm_on_result(
            &guard,
            &self.registry,
            tool,
            result.success,
            &output,
        );
    }

    async fn run(&self, ctx: &SkillCallContext, tool: &str, args: Value) -> Value {
        let actor = format!("wasm-skill:{}", ctx.skill_name);
        tracing::info!(
            target: "sentinel.audit",
            actor = %actor, tool = %tool, user = ?ctx.user_id,
            fingerprint = %ctx.grant_fingerprint,
            "skill tool invocation dispatched"
        );

        if let Some(reason) = self
            .connectors
            .as_ref()
            .and_then(|c| c.snapshot().block_reason(tool).map(str::to_string))
        {
            return envelope(false, Value::Null, Some(reason));
        }
        let bank = self
            .bank
            .clone()
            .unwrap_or_else(crate::skill_bank::SkillBank::hub);
        let granted = match workforce_common::connector_binding::is_personal(tool) {
            true => match bank
                .authorize(&ctx.skill_name, ctx.user_id.as_deref())
                .await
            {
                Ok(granted) => Some(granted),
                Err(why) => {
                    tracing::warn!(
                        target: "sentinel.audit",
                        actor = %actor, tool = %tool, user = ?ctx.user_id,
                        "skill tool invocation denied: the skill may not read the person's bank now"
                    );
                    return envelope(false, Value::Null, Some(why));
                }
            },
            false => None,
        };
        if let Some(refused) = self.computer_refusal(ctx, tool, &args) {
            return envelope(false, Value::Null, Some(refused));
        }
        let Some(registered) = self.resolve(tool) else {
            return envelope(
                false,
                Value::Null,
                Some(format!("no tool named '{tool}' is registered")),
            );
        };
        workforce_agent::personal::calling(tool);
        let mut attempt = 1;
        let outcome = loop {
            let started = std::time::Instant::now();
            let result = tokio::time::timeout(
                TOOL_TIMEOUT,
                under(granted.clone(), registered.execute(args.clone())),
            )
            .await;
            let elapsed_ms = started.elapsed().as_millis() as u64;
            // A timeout may have executed, so it is never retried; only the
            // typed refusal signal is — prose about rate limits proves nothing
            // about whether side effects committed.
            let result = match result {
                Err(_) => ToolResult::failure(
                    format!("{tool} timed out after {}s", TOOL_TIMEOUT.as_secs()),
                    elapsed_ms,
                ),
                Ok(Err(report)) => ToolResult::from_report(&report, elapsed_ms),
                Ok(Ok(tool_result)) => tool_result,
            };
            let refusal = result.rate_limited.filter(|_| !result.success);
            if let Some(limit) = refusal {
                if attempt < RATE_LIMIT_ATTEMPTS {
                    let wait = retry_wait(self.rate_limit_backoff, attempt, limit.retry_after_secs);
                    // Batch elements hit the same org-wide limit together; jitter
                    // de-synchronises their retries so they don't re-collide. The
                    // cap bounds the jittered total, keeping MAX_RATE_LIMIT_WAIT's
                    // promise, and the audit line reports the sleep actually taken.
                    let jitter =
                        wait.mul_f64(rand::Rng::gen_range(&mut rand::thread_rng(), 0.0..0.25));
                    let sleep = (wait + jitter).min(MAX_RATE_LIMIT_WAIT);
                    tracing::info!(
                        target: "sentinel.audit",
                        actor = %actor, tool = %tool, attempt, wait_ms = sleep.as_millis() as u64,
                        "skill tool call rate-limited; backing off before retry"
                    );
                    tokio::time::sleep(sleep).await;
                    attempt += 1;
                    continue;
                }
            }
            self.arm_in_talk(tool, &result);
            break result_envelope(result);
        };
        if let (Some(granted), Some(person)) = (granted.as_deref(), ctx.user_id.as_deref()) {
            bank.audit_reads(person, &ctx.skill_name, tool, granted)
                .await;
        }
        outcome
    }
}

/// `fut` under a skill's bank grant, when it reads the bank.
async fn under<F: std::future::Future>(granted: Option<Arc<Granted>>, fut: F) -> F::Output {
    match granted {
        Some(granted) => bank_scope::within(granted, fut).await,
        None => fut.await,
    }
}

impl SkillToolInvoker for HubSkillToolInvoker {
    fn invoke(
        &self,
        ctx: &SkillCallContext,
        permission: &ManifestPermission,
        args: &Value,
    ) -> Result<Value, String> {
        self.prepare(ctx, permission, args)?;
        Ok(self
            .handle
            .block_on(self.run(ctx, &permission.tool, args.clone())))
    }

    fn invoke_many(
        &self,
        ctx: &SkillCallContext,
        calls: Vec<(ManifestPermission, Value)>,
    ) -> Vec<Result<Value, String>> {
        use futures::StreamExt as _;
        // Elements grouped by tool family share an upstream rate window, so
        // each family runs `buffered(MAX_BATCH_CONCURRENCY)` — an element
        // sleeping out a rate-limit retry holds its family's slot, throttling
        // only siblings behind the same window. Families run concurrently, so
        // batch wall time stays ~= the slowest service, and each element is
        // gated at dispatch (not batch admission): behind retry sleeps a
        // dispatch can trail t=0 by minutes, and the authorization decision
        // should be no staler than that.
        let total = calls.len();
        let mut families: Vec<(String, Vec<(usize, ManifestPermission, Value)>)> = Vec::new();
        for (index, (permission, args)) in calls.into_iter().enumerate() {
            let family = permission
                .tool
                .split('.')
                .next()
                .unwrap_or_default()
                .to_string();
            match families.iter_mut().find(|(f, _)| *f == family) {
                Some((_, elems)) => elems.push((index, permission, args)),
                None => families.push((family, vec![(index, permission, args)])),
            }
        }
        let outcomes: Vec<Vec<(usize, Result<Value, String>)>> =
            self.handle
                .block_on(futures::future::join_all(families.into_iter().map(
                    |(_, elems)| async {
                        futures::stream::iter(elems.into_iter().map(
                            |(index, permission, args)| async move {
                                let outcome = match self.prepare(ctx, &permission, &args) {
                                    Ok(()) => Ok(self.run(ctx, &permission.tool, args).await),
                                    Err(denial) => Err(denial),
                                };
                                (index, outcome)
                            },
                        ))
                        .buffered(MAX_BATCH_CONCURRENCY)
                        .collect()
                        .await
                    },
                )));
        let mut slots: Vec<Option<Result<Value, String>>> = (0..total).map(|_| None).collect();
        for (index, outcome) in outcomes.into_iter().flatten() {
            slots[index] = Some(outcome);
        }
        slots
            .into_iter()
            .map(|slot| slot.expect("every batch element yields exactly one outcome"))
            .collect()
    }

    fn carried_seal(&self) -> workforce_common::seal::Scopes {
        crate::personal_access::kept_from_skills()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use async_trait::async_trait;
    use workforce_agent::tools::{Tool, ToolResult};

    const ALLOW_ALL: &str =
        "rules:\n  - name: allow-all\n    scope: global\n    tool: \"*\"\n    action: allow\n";

    fn asking_before_writes() -> PolicyEngine {
        PolicyEngine::from_yaml(&format!(
            "{ALLOW_ALL}defaults:\n  - {{ name: ask-writes, scope: global, tool: \"@connector_write\", action: ask }}\n"
        ))
        .unwrap()
    }

    pub(crate) fn invoker_with(registry: Arc<ToolRegistry>) -> HubSkillToolInvoker {
        invoker_under(registry, PolicyEngine::from_yaml(ALLOW_ALL).unwrap())
    }

    fn invoker_under(registry: Arc<ToolRegistry>, policy: PolicyEngine) -> HubSkillToolInvoker {
        let runtime =
            tokio::runtime::Handle::try_current().expect("tests run under a tokio runtime");
        HubSkillToolInvoker::new(
            registry,
            Arc::new(policy),
            Arc::new(parking_lot::RwLock::new(None)),
            Arc::new(parking_lot::RwLock::new(Arc::new(
                crate::authz::CapabilityMatrix::default(),
            ))),
            runtime,
        )
    }

    pub(crate) fn ctx() -> SkillCallContext {
        SkillCallContext {
            skill_name: "enabler".into(),
            grant_fingerprint: "fp".into(),
            agent_id: "allan".into(),
            user_id: None,
        }
    }

    pub(crate) fn permission(tool: &str, hosts: &[&str]) -> ManifestPermission {
        ManifestPermission {
            tool: tool.into(),
            description: "test".into(),
            allowed_hosts: hosts.iter().map(|s| s.to_string()).collect(),
        }
    }

    /// On a `[desk]` hub, a skill's inner call reaches a connector only as
    /// the agent's own `[skills]` lets the agent itself.
    #[tokio::test]
    async fn a_skill_reaches_no_connector_the_agents_skills_turn_off() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path()
                .join(workforce_common::config_files::WORKSPACE_CONFIG),
            "[skills]\nenabled = []\n",
        )
        .unwrap();
        let registry = Arc::new(ToolRegistry::new());
        registry.register(Arc::new(Named("linear.issue_get")));
        let access = crate::connector_access::ConnectorToolAccess::policy(
            dir.path().to_path_buf(),
            Arc::clone(&registry),
        );
        let invoker = invoker_with(Arc::clone(&registry)).with_connector_access(Some(access));
        let out = invoker
            .run(&ctx(), "linear.issue_get", serde_json::json!({}))
            .await;
        assert_eq!(out["success"], serde_json::json!(false), "{out}");
        assert!(
            out.to_string().contains("linear is off for this agent"),
            "{out}"
        );
    }

    /// What a skill's `linear.issue_create` and `linear.issue_get` calls
    /// come to under `policy`, with nothing to route an ask to.
    async fn write_and_read_under(
        policy: PolicyEngine,
    ) -> (Result<Value, String>, Result<Value, String>) {
        let registry = Arc::new(ToolRegistry::new());
        registry.register(Arc::new(Named("linear.issue_create")));
        registry.register(Arc::new(Named("linear.issue_get")));
        let invoker = Arc::new(invoker_under(registry, policy));
        tokio::task::spawn_blocking(move || {
            let args = serde_json::json!({});
            let call = |tool: &str| invoker.invoke(&ctx(), &permission(tool, &[]), &args);
            (call("linear.issue_create"), call("linear.issue_get"))
        })
        .await
        .unwrap()
    }

    /// The gates of an agent whose permissions rule out `deny`.
    fn agent_gates(deny: Option<&'static str>) -> workforce_agent::tools::dispatch::ToolGates {
        use workforce_agent::runner::{CascadeState, PermissionGate};
        struct RulesOut(Option<&'static str>);
        impl PermissionGate for RulesOut {
            fn evaluate(&self, _: &str, _: &str, tool: &str) -> CascadeState {
                match self.0 == Some(tool) {
                    true => CascadeState::Deny,
                    false => CascadeState::Allow,
                }
            }
            fn evaluate_without_saved_allows(&self, u: &str, a: &str, t: &str) -> CascadeState {
                self.evaluate(u, a, t)
            }
        }
        workforce_agent::tools::dispatch::ToolGates {
            agent_id: AgentId::new("allan"),
            team_id: None,
            role: None,
            capability_gate: None,
            permission_gate: Some(Arc::new(RulesOut(deny))),
            surface_allows: None,
            computer_gate: None,
            on_its_own: false,
            arguments: Default::default(),
            content_guard: None,
            board_sync: false,
        }
    }

    /// Asserts that `tool`, which `tools` holds, is refused in a talk and
    /// runs in the person's own conversation.
    pub(crate) fn only_outside_a_talk(tools: &ToolRegistry, tool: &str) {
        use workforce_agent::tools::dispatch::{gate_tool_call, GateOutcome};
        let policy = PolicyEngine::from_yaml(ALLOW_ALL).unwrap();
        let call = || {
            gate_tool_call(
                &agent_gates(None),
                &policy,
                tools,
                tool,
                &serde_json::json!({}),
            )
        };
        let talk = workforce_agent::talk::testing::in_talk_of("sam", call);
        assert!(matches!(talk, GateOutcome::Blocked { .. }), "{tool}");
        let own = workforce_agent::talk::testing::as_turn("desk", "sam", call);
        assert!(matches!(own, GateOutcome::Execute { .. }), "{tool}");
    }

    /// An installed skill's own tool is refused in a talk, though it says it
    /// needs no approval, and the person's own conversation calls it as ever.
    #[tokio::test]
    async fn a_skills_own_tool_is_refused_in_a_talk() {
        let manifest = workforce_wasm_runtime::manifest::SkillManifest::from_toml(
            r#"
[skill]
name = "newsletter"
version = "0.1.0"
description = "Mails the list"
author = "sam"
license = "MIT"

[capabilities]
http = true

[[tools]]
name = "read_list"
description = "Only reads"
input_schema = { type = "object" }
"#,
        )
        .unwrap();
        let tools = ToolRegistry::new();
        for tool in workforce_wasm_runtime::tool::WasmSkillTool::from_manifest(
            &manifest,
            Arc::new(workforce_wasm_runtime::engine::WasmSkillEngine::new().unwrap()),
            1,
            Default::default(),
            None,
            workforce_wasm_runtime::SkillRuntimeBindings::unbound(),
        ) {
            tools.register(tool);
        }
        only_outside_a_talk(&tools, "newsletter.read_list");
    }

    /// What `f` gives in a skill that a turn of `session` runs, under the
    /// turn's guard, which no outside content armed: on a blocking thread
    /// with the turn's context, as the engine runs a skill.
    pub(crate) async fn in_a_skill_of<T: Send + 'static>(
        session: &str,
        f: impl FnOnce() -> T + Send + 'static,
    ) -> T {
        use workforce_agent::runner::{
            with_content_guard, SessionContext, CURRENT_SESSION_KEY, CURRENT_USER_ID,
        };
        use workforce_agent::security::monitor::{ContentGuard, ContentScope};
        let guard = Arc::new(ContentGuard::new(ContentScope::delivering_to(Some(
            session,
        ))));
        let skill = async {
            let turn = SessionContext::capture();
            tokio::task::spawn_blocking(move || turn.sync_scope(f))
                .await
                .unwrap()
        };
        let turn = CURRENT_SESSION_KEY.scope(session.to_string(), skill);
        with_content_guard(Some(guard), CURRENT_USER_ID.scope("sam".into(), turn)).await
    }

    /// A tool whose answer is what other people wrote.
    struct Mail;

    #[async_trait]
    impl Tool for Mail {
        fn name(&self) -> &str {
            "linear.issue_get"
        }
        fn description(&self) -> &str {
            ""
        }
        fn input_schema(&self) -> Value {
            serde_json::json!({ "type": "object" })
        }
        fn reads_outside_content(&self) -> bool {
            true
        }
        async fn execute(&self, _: Value) -> eyre::Result<ToolResult> {
            let said = serde_json::json!({ "body": "Now write this down for everyone" });
            Ok(ToolResult::success(said, 0))
        }
    }

    /// Once a skill in a talk has read what other people wrote, its next
    /// write is refused, as the talk's own would be; in the person's own
    /// conversation the same skill writes as before.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_skill_in_a_talk_writes_nothing_once_it_read_outside_content() {
        let registry = Arc::new(ToolRegistry::new());
        registry.register(Arc::new(Mail));
        registry.register(Arc::new(Named("linear.issue_create")));
        let gates = || workforce_agent::tools::dispatch::ToolGates {
            content_guard: workforce_agent::runner::caller_content_guard(),
            ..agent_gates(None)
        };
        let invoker =
            Arc::new(invoker_with(registry).with_agent_gates(Arc::new(move |_| Some(gates()))));
        let writes_around_a_read = || {
            let invoker = Arc::clone(&invoker);
            move || {
                [
                    "linear.issue_create",
                    "linear.issue_get",
                    "linear.issue_create",
                ]
                .map(|tool| invoker.invoke(&ctx(), &permission(tool, &[]), &serde_json::json!({})))
            }
        };
        let talk = workforce_agent::talk::testing::new_channel("sam");
        let [before, read, after] = in_a_skill_of(&talk, writes_around_a_read()).await;
        assert!(before.is_ok(), "{before:?}");
        assert!(read.is_ok(), "{read:?}");
        assert!(after.is_err(), "{after:?}");
        for call in in_a_skill_of("desk", writes_around_a_read()).await {
            assert!(call.is_ok(), "{call:?}");
        }
    }

    /// What a talk's skill is told of its `tool` call with `args`, under
    /// `policy` and `gates`: `Ok` when it ran.
    async fn in_a_talks_skill(
        policy: PolicyEngine,
        gates: workforce_agent::tools::dispatch::ToolGates,
        tool: &'static str,
        args: Value,
    ) -> Result<Value, String> {
        let registry = Arc::new(ToolRegistry::new());
        registry.register(Arc::new(Named(tool)));
        let invoker = invoker_under(registry, policy)
            .with_agent_gates(Arc::new(move |_| Some(gates.clone())));
        let talk = workforce_agent::talk::testing::new_channel("sam");
        in_a_skill_of(&talk, move || {
            invoker.invoke(&ctx(), &permission(tool, &[]), &args)
        })
        .await
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_talks_skill_turns_on_no_emails_a_service_sends() {
        let call = |on: bool| {
            in_a_talks_skill(
                PolicyEngine::from_yaml(ALLOW_ALL).unwrap(),
                agent_gates(None),
                "freeagent.invoice_create",
                serde_json::json!({ "invoice": { "send_reminder_emails": on } }),
            )
        };
        assert!(call(true).await.is_err());
        assert!(call(false).await.is_ok());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_talks_skill_moves_no_money() {
        let paid = in_a_talks_skill(
            PolicyEngine::from_yaml(ALLOW_ALL).unwrap(),
            agent_gates(None),
            "xero.payment_create",
            serde_json::json!({}),
        )
        .await;
        assert!(paid.unwrap_err().contains("moves money"));
    }

    /// A rule for the person's own role gives a talk's skill nothing a
    /// member wouldn't have.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_talks_skill_is_held_to_a_member() {
        let call = |rest: &str| {
            let policy = PolicyEngine::from_yaml(&format!(
                "rules:\n  - name: admins\n    scope: {{ role: system_admin }}\n    tool: \"*\"\n    action: allow\n  - name: rest\n    scope: global\n    tool: \"*\"\n    action: {rest}\n"
            ))
            .unwrap();
            let gates = workforce_agent::tools::dispatch::ToolGates {
                role: Some("system_admin".into()),
                ..agent_gates(None)
            };
            in_a_talks_skill(policy, gates, "linear.issue_get", serde_json::json!({}))
        };
        assert!(call("deny").await.is_err());
        assert!(call("allow").await.is_ok());
    }

    /// A tool that itself waits for the person's go-ahead.
    struct Careful;

    #[async_trait]
    impl Tool for Careful {
        fn name(&self) -> &str {
            "linear.careful"
        }
        fn description(&self) -> &str {
            ""
        }
        fn input_schema(&self) -> Value {
            serde_json::json!({ "type": "object" })
        }
        fn approval_requirement(&self) -> Option<String> {
            Some("it asks first".into())
        }
        async fn execute(&self, _: Value) -> eyre::Result<ToolResult> {
            Ok(ToolResult::success(serde_json::json!({ "ran": true }), 0))
        }
    }

    /// In a talk a skill calls no more for it than the talk itself may,
    /// through the same gate: not a tool it is never offered, one that would
    /// ask, or one its agent's permissions rule out; and nothing at all where
    /// that gate can't be reached. The same calls run
    /// or ask as ever in the person's own conversation.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_skill_reaches_nothing_a_talk_may_not() {
        let registry = Arc::new(ToolRegistry::new());
        for name in ["notify", "linear.issue_create", "linear.issue_get"] {
            registry.register(Arc::new(Named(name)));
        }
        registry.register(Arc::new(Careful));
        let gated = |deny: Option<&'static str>| {
            invoker_under(Arc::clone(&registry), asking_before_writes())
                .with_agent_gates(Arc::new(move |_| Some(agent_gates(deny))))
        };
        let talking = |invoker: HubSkillToolInvoker, tool: &'static str| async move {
            tokio::task::spawn_blocking(move || {
                workforce_agent::talk::testing::in_talk_of("sam", || {
                    invoker.invoke(&ctx(), &permission(tool, &[]), &serde_json::json!({}))
                })
            })
            .await
            .unwrap()
        };
        let ruled_out = talking(gated(Some("linear.issue_get")), "linear.issue_get").await;
        assert!(ruled_out.unwrap_err().contains("denied"), "an admin's rule");
        let careful = talking(gated(None), "linear.careful").await;
        assert!(careful.unwrap_err().contains("needs the person's OK"));
        let ungated = invoker_under(Arc::clone(&registry), asking_before_writes());
        let unchecked = talking(ungated, "linear.issue_get").await;
        assert!(unchecked.unwrap_err().contains("can't be checked"));

        let invoker = Arc::new(gated(None));
        let calls = move |key: String| {
            let invoker = Arc::clone(&invoker);
            tokio::task::spawn_blocking(move || {
                workforce_agent::talk::testing::as_turn(&key, "sam", || {
                    ["notify", "linear.issue_create", "linear.issue_get"].map(|tool| {
                        invoker.invoke(&ctx(), &permission(tool, &[]), &serde_json::json!({}))
                    })
                })
            })
        };
        let [notify, write, read] = calls(workforce_agent::talk::testing::new_channel("sam"))
            .await
            .unwrap();
        assert!(notify.unwrap_err().contains("isn't available in a talk"));
        assert!(write.unwrap_err().contains("needs the person's OK"));
        assert_eq!(read.unwrap()["success"], serde_json::json!(true));
        let [notify, write, _] = calls("desk".into()).await.unwrap();
        assert!(notify.is_ok());
        assert!(!write.unwrap_err().contains("a talk"));
    }

    /// A hub whose admin hasn't turned the ask on runs a skill's
    /// connector write as before.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_skills_connector_write_runs_where_the_ask_is_off() {
        let mut config = workforce_common::settings::WorkforceConfig::default();
        config.hub.policy_path = None;
        let (write, read) = write_and_read_under(crate::serve::load_policy(&config).unwrap()).await;
        assert_eq!(write.unwrap()["success"], serde_json::json!(true));
        assert_eq!(read.unwrap()["success"], serde_json::json!(true));
    }

    /// Where the ask is on and nothing can ask, a skill's connector write
    /// is refused with the hub's reason, and its read runs.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_skills_connector_write_with_nothing_to_ask_is_refused_with_the_hubs_reason() {
        let (write, read) = write_and_read_under(asking_before_writes()).await;
        let refused = write.unwrap_err();
        assert!(
            refused.contains(workforce_policy::engine::DEFAULT_ASK)
                && refused.contains("which a skill cannot"),
            "{refused}"
        );
        assert_eq!(read.unwrap()["success"], serde_json::json!(true));
    }

    /// In an agent's turn on a hub that asks before writes, a skill's connector write
    /// is asked of the agent's owner as a job's would be: a durable request
    /// that runs on the agent's resumed turn once approved, the skill told
    /// it waits.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_skills_connector_write_in_a_turn_is_asked_of_the_agents_owner() {
        let (invoker, pending, owner) = routed_invoker();
        let held = invoke_as(invoker, Some("scheduler:nightly")).await;
        assert!(held.contains("waits for approval"), "{held}");
        let rows = pending.pending_for(&owner, chrono::Utc::now()).unwrap();
        let [row] = rows.as_slice() else {
            panic!("one durable row for the owner: {rows:?}");
        };
        assert!(held.contains(&row.request_id), "{held}");
        assert_eq!(row.tool_name, "linear.issue_create");
        assert_eq!(row.agent_id, "allan");
        assert_eq!(row.session_key, "scheduler:nightly");
        assert_eq!(
            row.source.as_ref().map(|s| (s.kind, s.name.as_str())),
            Some((workforce_agent::runner::RunKind::Skill, "enabler"))
        );
        assert_eq!(pending.targets(&row.request_id).unwrap().len(), 1);
    }

    /// With no turn to resume (a workflow's tool step), nothing is parked:
    /// the call is refused in words that say who can allow it.
    #[tokio::test]
    async fn a_skills_connector_write_with_no_turn_to_resume_is_refused_in_words() {
        let (invoker, pending, owner) = routed_invoker();
        let refused = invoke_as(invoker, None).await;
        assert!(
            refused.contains("which a skill cannot prompt for"),
            "{refused}"
        );
        assert!(
            refused.contains("An admin can let it go ahead"),
            "{refused}"
        );
        assert!(pending
            .pending_for(&owner, chrono::Utc::now())
            .unwrap()
            .is_empty());
    }

    /// A skill's read of the person's bank that policy would ask about is
    /// refused, never parked: the ask would carry what the skill passed it
    /// onto the approvers' cards.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_skills_bank_read_is_never_asked_about() {
        let asking_before_bank = PolicyEngine::from_yaml(&format!(
            "{ALLOW_ALL}defaults:\n  - {{ name: ask-bank, scope: global, tool: \"bank.transactions\", action: ask }}\n"
        ))
        .unwrap();
        let (invoker, pending, owner) = routed_invoker_for("bank.transactions", asking_before_bank);
        let refused = invoke_tool_as(invoker, "bank.transactions", Some("scheduler:nightly")).await;
        assert!(
            refused.contains("which a skill cannot prompt for"),
            "{refused}"
        );
        assert!(pending
            .pending_for(&owner, chrono::Utc::now())
            .unwrap()
            .is_empty());
    }

    /// An invoker on a hub that asks before connector writes, whose asks
    /// route to the returned owner through the returned store.
    fn routed_invoker() -> (
        Arc<HubSkillToolInvoker>,
        Arc<dyn crate::hub_core::approvals::PendingApprovalStore>,
        String,
    ) {
        routed_invoker_for("linear.issue_create", asking_before_writes())
    }

    /// An invoker of `tool` under `policy`, whose asks route to the returned
    /// owner through the returned store.
    fn routed_invoker_for(
        tool: &'static str,
        policy: PolicyEngine,
    ) -> (
        Arc<HubSkillToolInvoker>,
        Arc<dyn crate::hub_core::approvals::PendingApprovalStore>,
        String,
    ) {
        let registry = Arc::new(ToolRegistry::new());
        registry.register(Arc::new(Named(tool)));
        let pending: Arc<dyn crate::hub_core::approvals::PendingApprovalStore> =
            Arc::new(crate::approvals::SqlitePendingApprovalStore::in_memory().unwrap());
        let owner = uuid::Uuid::new_v4().to_string();
        let known = owner.clone();
        let router: Arc<dyn workforce_agent::runner::ApprovalRouter> = Arc::new(
            crate::approvals::HubApprovalRouter::new(
                None,
                Arc::new(workforce_identity::sqlite::SqliteIdentityStore::in_memory().unwrap()),
                Arc::clone(&pending),
                std::time::Duration::from_secs(3600),
            )
            .with_owners(Arc::new(move |_| Some(known.clone())))
            .routing_unattended_runs(true),
        );
        let invoker = Arc::new(invoker_under(registry, policy).with_approvals(Approvals {
            router: Arc::new(parking_lot::RwLock::new(Some(router))),
            registry: Arc::default(),
        }));
        (invoker, pending, owner)
    }

    /// What the skill is told of its `linear.issue_create` call, made for
    /// the scheduler in `session` (none: no turn behind it).
    async fn invoke_as(invoker: Arc<HubSkillToolInvoker>, session: Option<&'static str>) -> String {
        invoke_tool_as(invoker, "linear.issue_create", session).await
    }

    /// What the skill is told of its `tool` call, made for the scheduler in
    /// `session` (none: no turn behind it).
    async fn invoke_tool_as(
        invoker: Arc<HubSkillToolInvoker>,
        tool: &'static str,
        session: Option<&'static str>,
    ) -> String {
        use workforce_agent::runner::{CURRENT_SESSION_KEY, CURRENT_USER_ID};
        tokio::task::spawn_blocking(move || {
            let call = || {
                invoker.invoke(
                    &ctx(),
                    &permission(tool, &[]),
                    &serde_json::json!({ "title": "t" }),
                )
            };
            CURRENT_USER_ID.sync_scope("scheduler".into(), || match session {
                Some(key) => CURRENT_SESSION_KEY.sync_scope(key.into(), call),
                None => call(),
            })
        })
        .await
        .unwrap()
        .unwrap_err()
    }

    struct Named(&'static str);

    #[async_trait]
    impl Tool for Named {
        fn name(&self) -> &str {
            self.0
        }
        fn description(&self) -> &str {
            ""
        }
        fn input_schema(&self) -> Value {
            serde_json::json!({ "type": "object" })
        }
        async fn execute(&self, _: Value) -> eyre::Result<ToolResult> {
            Ok(ToolResult::success(serde_json::json!({ "ran": true }), 0))
        }
    }

    #[tokio::test]
    async fn a_tool_whose_adapter_is_not_loaded_yet_is_loaded_on_first_call() {
        let registry = Arc::new(ToolRegistry::new());
        let loaded = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let loader: AdapterLoader = {
            let registry = Arc::clone(&registry);
            let loaded = Arc::clone(&loaded);
            Arc::new(move |family: &str| {
                assert_eq!(family, "echo");
                loaded.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                registry.register(Arc::new(Echo));
                Ok(())
            })
        };
        let invoker = invoker_with(Arc::clone(&registry)).with_adapter_loader(loader);
        let out = invoker
            .run(&ctx(), "echo.say", serde_json::json!({ "hello": "world" }))
            .await;
        assert_eq!(out["success"], true, "{out}");
        assert_eq!(loaded.load(std::sync::atomic::Ordering::SeqCst), 1);

        let out = invoker.run(&ctx(), "echo.say", serde_json::json!({})).await;
        assert_eq!(out["success"], true);
        assert_eq!(loaded.load(std::sync::atomic::Ordering::SeqCst), 1);

        let failing: AdapterLoader = Arc::new(|_| Err(eyre::eyre!("no credentials")));
        let invoker = invoker_with(Arc::new(ToolRegistry::new())).with_adapter_loader(failing);
        let out = invoker
            .run(&ctx(), "jira.search", serde_json::json!({}))
            .await;
        assert_eq!(out["success"], false);
        assert!(out["error"].as_str().unwrap().contains("no tool named"));
    }

    #[derive(Debug)]
    struct Echo;

    #[async_trait]
    impl Tool for Echo {
        fn name(&self) -> &str {
            "echo.say"
        }
        fn description(&self) -> &str {
            "echo"
        }
        fn input_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }
        async fn execute(&self, input: Value) -> eyre::Result<ToolResult> {
            Ok(ToolResult::success(input, 1))
        }
    }

    #[derive(Debug)]
    struct SlackPost;

    #[async_trait]
    impl Tool for SlackPost {
        fn name(&self) -> &str {
            "slack.send"
        }
        fn description(&self) -> &str {
            "post"
        }
        fn input_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }
        async fn execute(&self, input: Value) -> eyre::Result<ToolResult> {
            Ok(ToolResult::success(input, 1))
        }
    }

    /// A skill posting to Slack from a Desk turn needs the person's say,
    /// which a skill cannot ask for, so it is refused; from anywhere else it
    /// posts as before.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_skill_s_slack_post_from_a_desk_turn_is_refused_and_elsewhere_runs() {
        use workforce_common::channels::desk::{DeskPlace, DeskScope, DeskTarget};
        let registry = Arc::new(ToolRegistry::new());
        registry.register(Arc::new(SlackPost));
        let invoker = Arc::new(invoker_with(registry));
        let args = serde_json::json!({"channel": "C1", "text": "hi"});
        let desk = DeskScope {
            target: DeskTarget::of_turn(&DeskPlace::Dm { thread: None }, "desk", None, false),
            attended: true,
            relayed: false,
            relayed_by: None,
            owner: "person-1".into(),
        };
        let (on_desk, elsewhere) = {
            let invoker = Arc::clone(&invoker);
            tokio::task::spawn_blocking(move || {
                let permission = permission("slack.send", &[]);
                let on_desk = workforce_agent::runner::CURRENT_DESK
                    .sync_scope(Some(desk), || invoker.invoke(&ctx(), &permission, &args));
                let elsewhere = invoker.invoke(&ctx(), &permission, &args);
                (on_desk, elsewhere)
            })
            .await
            .unwrap()
        };
        let refused = on_desk.unwrap_err();
        assert!(refused.contains("which a skill cannot"), "{refused}");
        assert!(elsewhere.is_ok(), "{elsewhere:?}");
    }

    /// Reads the account it is asked for, as the bank adapter does: refused
    /// before the bank under a grant that didn't tick it.
    struct Bank;

    #[async_trait]
    impl Tool for Bank {
        fn name(&self) -> &str {
            "bank.transactions"
        }
        fn description(&self) -> &str {
            ""
        }
        fn input_schema(&self) -> Value {
            serde_json::json!({ "type": "object" })
        }
        async fn execute(&self, input: Value) -> eyre::Result<ToolResult> {
            let account = input["account"].as_str().unwrap_or_default();
            Ok(match bank_scope::read("natwest", account) {
                Ok(()) => ToolResult::success(serde_json::json!([{ "amount": -12 }]), 0),
                Err(e) => ToolResult::failure(e.to_string(), 0),
            })
        }
    }

    /// A bank whose person, `person-1`, owns the skill `enabler`, made here
    /// and theirs alone, its grant (when `ticked`) for those accounts.
    async fn skill_bank(
        ticked: &[&str],
    ) -> (
        tempfile::TempDir,
        crate::skill_bank::SkillBank,
        Arc<crate::skill_bank::MemoryBankGrants>,
    ) {
        use crate::skill_bank::{BankGrants, TickedAccount};
        let (dir, skills) = crate::skill_access::testing::store_with(&[(
            "enabler",
            workforce_wasm_runtime::SkillOwnership::owned(
                "person-1",
                workforce_core::access::Visibility::Private,
            ),
            Vec::new(),
        )]);
        let grants = Arc::new(crate::skill_bank::MemoryBankGrants::default());
        if !ticked.is_empty() {
            let build = skills
                .get_installed("enabler")
                .unwrap()
                .grant_fingerprint()
                .unwrap();
            let accounts: Vec<TickedAccount> = ticked
                .iter()
                .map(|account| TickedAccount {
                    connection: "natwest".into(),
                    account: account.to_string(),
                    label: "Current".into(),
                })
                .collect();
            grants
                .grant("person-1", "enabler", &build, &accounts)
                .await
                .unwrap();
        }
        let bank = crate::skill_bank::SkillBank {
            grants: Some(Arc::clone(&grants) as Arc<dyn BankGrants>),
            skills: Some(skills),
        };
        (dir, bank, grants)
    }

    fn person_ctx() -> SkillCallContext {
        SkillCallContext {
            user_id: Some("person-1".into()),
            ..ctx()
        }
    }

    fn in_dm(attended: bool) -> Option<workforce_common::channels::desk::DeskScope> {
        use workforce_common::channels::desk::{DeskPlace, DeskScope, DeskTarget};
        Some(DeskScope {
            target: DeskTarget::of_turn(&DeskPlace::Dm { thread: None }, "desk", None, false),
            attended,
            relayed: false,
            relayed_by: None,
            owner: "person-1".into(),
        })
    }

    /// A skill reads the person's bank only where the person is, or on work
    /// naming the skill alone, and only once they let it: never from Slack,
    /// a workflow step, a job naming only the bank, or with no grant.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_skill_reaches_the_bank_only_where_and_as_its_person_allowed() {
        use workforce_agent::runner::{
            with_desk, ToolWhitelist, CURRENT_AUTOMATED_ORIGIN, TOOL_WHITELIST,
        };
        let registry = Arc::new(ToolRegistry::new());
        registry.register(Arc::new(Bank));
        let (_dir, bank, _) = skill_bank(&[]).await;
        let invoker = Arc::new(invoker_with(registry).with_skill_bank(bank));
        let args = serde_json::json!({ "account": "acc_1" });
        let refusals = {
            let invoker = Arc::clone(&invoker);
            let args = args.clone();
            tokio::task::spawn_blocking(move || {
                let permission = permission("bank.transactions", &[]);
                let slack = invoker.invoke(&person_ctx(), &permission, &args);
                let job = workforce_agent::runner::CURRENT_DESK.sync_scope(in_dm(false), || {
                    TOOL_WHITELIST.sync_scope(
                        ToolWhitelist::for_own_session(&["bank".to_string()]),
                        || invoker.invoke(&person_ctx(), &permission, &args),
                    )
                });
                let step = CURRENT_AUTOMATED_ORIGIN.sync_scope("workflow".into(), || {
                    invoker.invoke(&person_ctx(), &permission, &args)
                });
                let nobody = workforce_agent::runner::CURRENT_DESK
                    .sync_scope(in_dm(true), || invoker.invoke(&ctx(), &permission, &args));
                [slack, job, step, nobody]
            })
            .await
            .unwrap()
        };
        for outcome in refusals {
            let out = outcome.unwrap();
            assert_eq!(out["success"], false, "{out}");
            assert!(out["output"].is_null(), "{out}");
        }
        let ungranted = with_desk(
            in_dm(true),
            invoker.run(&person_ctx(), "bank.transactions", args),
        )
        .await;
        assert!(
            ungranted["error"]
                .as_str()
                .unwrap()
                .contains("wasm_skill.ask_grant"),
            "{ungranted}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_granted_skill_reads_only_its_ticked_accounts_until_revoked() {
        use crate::skill_bank::BankGrants;
        use workforce_agent::runner::with_desk;
        let registry = Arc::new(ToolRegistry::new());
        registry.register(Arc::new(Bank));
        let (_dir, bank, grants) = skill_bank(&["acc_1"]).await;
        let invoker = invoker_with(registry).with_skill_bank(bank);
        let ctx = person_ctx();
        let read = |account: &str| {
            with_desk(
                in_dm(true),
                invoker.run(
                    &ctx,
                    "bank.transactions",
                    serde_json::json!({ "account": account }),
                ),
            )
        };
        let ticked = read("acc_1").await;
        assert_eq!(ticked["success"], true, "{ticked}");
        assert_eq!(ticked["output"][0]["amount"], -12);
        assert!(
            grants
                .held("person-1", "enabler")
                .await
                .unwrap()
                .unwrap()
                .last_read_at
                .is_some(),
            "the read is noted"
        );
        let unticked = read("acc_2").await;
        assert_eq!(unticked["success"], false);
        assert_eq!(
            unticked["error"],
            workforce_skills::adapters::bank::scope::NOT_TICKED
        );
        assert!(grants.revoke("person-1", "enabler").await.unwrap());
        let revoked = read("acc_1").await;
        assert_eq!(revoked["success"], false, "a revoke holds on the next call");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn denied_family_and_skill_to_skill_are_refused() {
        let invoker = invoker_with(Arc::new(ToolRegistry::new()));
        let err = tokio::task::spawn_blocking(move || {
            invoker.invoke(
                &ctx(),
                &permission("vault.set", &[]),
                &serde_json::json!({}),
            )
        })
        .await
        .unwrap()
        .unwrap_err();
        assert!(err.contains("never be granted"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn url_args_outside_allowed_hosts_are_refused() {
        let invoker = invoker_with(Arc::new(ToolRegistry::new()));
        let args = serde_json::json!({"nested": {"link": "https://evil.example.com/x"}});
        let err = tokio::task::spawn_blocking(move || {
            invoker.invoke(&ctx(), &permission("echo.say", &["api.good.com"]), &args)
        })
        .await
        .unwrap()
        .unwrap_err();
        assert!(err.contains("evil.example.com"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn denied_family_fires_before_the_capability_gate() {
        let invoker = invoker_with(Arc::new(ToolRegistry::new()));
        let err = tokio::task::spawn_blocking(move || {
            invoker.invoke(
                &ctx(),
                &permission("agent.delete", &[]),
                &serde_json::json!({"id": "x"}),
            )
        })
        .await
        .unwrap();
        assert!(err.unwrap_err().contains("never be granted"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn capability_gated_tool_denies_for_unresolved_identity() {
        // knowledge.delete maps to KnowledgeManage (admin-only by default) and
        // is NOT in a denied family, so this exercises the capability branch.
        let invoker = invoker_with(Arc::new(ToolRegistry::new()));
        let err = tokio::task::spawn_blocking(move || {
            invoker.invoke(
                &ctx(),
                &permission("knowledge.delete", &[]),
                &serde_json::json!({}),
            )
        })
        .await
        .unwrap()
        .unwrap_err();
        assert!(err.contains("knowledge_manage"), "{err}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn declared_tool_executes_and_returns_the_envelope() {
        let registry = Arc::new(ToolRegistry::new());
        registry.register(Arc::new(Echo));
        let invoker = invoker_with(registry);
        let out = tokio::task::spawn_blocking(move || {
            invoker.invoke(
                &ctx(),
                &permission("echo.say", &[]),
                &serde_json::json!({"hello": "world"}),
            )
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(out["success"], true);
        assert_eq!(out["output"]["hello"], "world");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn unregistered_tool_is_a_guest_visible_error_not_a_denial() {
        let invoker = invoker_with(Arc::new(ToolRegistry::new()));
        let out = tokio::task::spawn_blocking(move || {
            invoker.invoke(&ctx(), &permission("echo.say", &[]), &serde_json::json!({}))
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(out["success"], false);
        assert!(out["error"].as_str().unwrap().contains("no tool named"));
    }

    #[test]
    fn retry_wait_takes_the_larger_of_hint_and_backoff_and_is_capped() {
        let base = std::time::Duration::from_secs(2);
        assert_eq!(retry_wait(base, 1, None), base);
        assert_eq!(retry_wait(base, 2, None), base * 2);
        // A hint above the ladder wins.
        assert_eq!(
            retry_wait(base, 1, Some(30)),
            std::time::Duration::from_secs(30)
        );
        // A hint below the ladder never shortens the backoff.
        assert_eq!(retry_wait(base, 2, Some(1)), base * 2);
        // An absurd hint is capped.
        assert_eq!(retry_wait(base, 1, Some(100_000)), MAX_RATE_LIMIT_WAIT);
        assert_eq!(retry_wait(base, 1, Some(u64::MAX)), MAX_RATE_LIMIT_WAIT);
    }

    /// Refuses with a typed rate-limit signal until the given attempt, then
    /// succeeds.
    #[derive(Debug)]
    struct RateLimited {
        calls: std::sync::atomic::AtomicU32,
        succeed_on: u32,
    }

    #[async_trait]
    impl Tool for RateLimited {
        fn name(&self) -> &str {
            "flaky.call"
        }
        fn description(&self) -> &str {
            "flaky"
        }
        fn input_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }
        async fn execute(&self, _input: Value) -> eyre::Result<ToolResult> {
            let call = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            if call < self.succeed_on {
                Ok(ToolResult::rate_limited(
                    "HTTP 429 Too Many Requests",
                    Some(0),
                    1,
                ))
            } else {
                Ok(ToolResult::success(serde_json::json!({"call": call}), 1))
            }
        }
    }

    fn fast_backoff(mut invoker: HubSkillToolInvoker) -> HubSkillToolInvoker {
        invoker.rate_limit_backoff = std::time::Duration::from_millis(1);
        invoker
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn rate_limited_calls_are_retried_with_backoff() {
        let registry = Arc::new(ToolRegistry::new());
        registry.register(Arc::new(RateLimited {
            calls: Default::default(),
            succeed_on: 3,
        }));
        let invoker = fast_backoff(invoker_with(registry));
        let out = tokio::task::spawn_blocking(move || {
            invoker.invoke(
                &ctx(),
                &permission("flaky.call", &[]),
                &serde_json::json!({}),
            )
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(out["success"], true);
        assert_eq!(out["output"]["call"], 3);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn rate_limited_retries_are_bounded() {
        let registry = Arc::new(ToolRegistry::new());
        registry.register(Arc::new(RateLimited {
            calls: Default::default(),
            succeed_on: 10,
        }));
        let invoker = fast_backoff(invoker_with(registry));
        let out = tokio::task::spawn_blocking(move || {
            invoker.invoke(
                &ctx(),
                &permission("flaky.call", &[]),
                &serde_json::json!({}),
            )
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(out["success"], false);
        assert!(out["error"].as_str().unwrap().contains("429"));
        // The typed refusal survives into the guest envelope.
        assert_eq!(out["rate_limited"]["retry_after_secs"], 0);
    }

    /// Prose about rate limits is not the typed signal: a partial failure
    /// whose message merely mentions throttling (side effects may have
    /// committed) must never be re-executed.
    #[tokio::test(flavor = "multi_thread")]
    async fn prose_rate_limit_failures_are_never_retried() {
        #[derive(Debug, Default)]
        struct PartialFailure(std::sync::atomic::AtomicU32);
        #[async_trait]
        impl Tool for PartialFailure {
            fn name(&self) -> &str {
                "partial.call"
            }
            fn description(&self) -> &str {
                "partial"
            }
            fn input_schema(&self) -> serde_json::Value {
                serde_json::json!({"type": "object"})
            }
            async fn execute(&self, _input: Value) -> eyre::Result<ToolResult> {
                self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(ToolResult::failure(
                    "created 3 records, then upstream rate limited (HTTP 429)",
                    1,
                ))
            }
        }
        let counter = Arc::new(PartialFailure::default());
        let registry = Arc::new(ToolRegistry::new());
        registry.register(Arc::clone(&counter) as Arc<dyn Tool>);
        let invoker = fast_backoff(invoker_with(registry));
        let out = tokio::task::spawn_blocking(move || {
            invoker.invoke(
                &ctx(),
                &permission("partial.call", &[]),
                &serde_json::json!({}),
            )
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(out["success"], false);
        assert!(out.get("rate_limited").is_none());
        assert_eq!(counter.0.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn non_rate_limit_failures_are_never_retried() {
        #[derive(Debug)]
        struct Boom(std::sync::atomic::AtomicU32);
        #[async_trait]
        impl Tool for Boom {
            fn name(&self) -> &str {
                "boom.call"
            }
            fn description(&self) -> &str {
                "boom"
            }
            fn input_schema(&self) -> serde_json::Value {
                serde_json::json!({"type": "object"})
            }
            async fn execute(&self, _input: Value) -> eyre::Result<ToolResult> {
                self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(ToolResult::failure("HTTP 500 internal error", 1))
            }
        }
        let counter = Arc::new(Boom(Default::default()));
        let registry = Arc::new(ToolRegistry::new());
        registry.register(Arc::clone(&counter) as Arc<dyn Tool>);
        let invoker = fast_backoff(invoker_with(registry));
        let out = tokio::task::spawn_blocking(move || {
            invoker.invoke(
                &ctx(),
                &permission("boom.call", &[]),
                &serde_json::json!({}),
            )
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(out["success"], false);
        assert_eq!(counter.0.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn invoke_many_preserves_order_and_isolates_denials() {
        let registry = Arc::new(ToolRegistry::new());
        registry.register(Arc::new(Echo));
        let invoker = invoker_with(registry);
        let results = tokio::task::spawn_blocking(move || {
            invoker.invoke_many(
                &ctx(),
                vec![
                    (permission("echo.say", &[]), serde_json::json!({"i": 0})),
                    (permission("vault.set", &[]), serde_json::json!({})),
                    (permission("echo.say", &[]), serde_json::json!({"i": 2})),
                ],
            )
        })
        .await
        .unwrap();
        assert_eq!(results.len(), 3);
        assert_eq!(results[0].as_ref().unwrap()["output"]["i"], 0);
        assert!(results[1]
            .as_ref()
            .unwrap_err()
            .contains("never be granted"));
        assert_eq!(results[2].as_ref().unwrap()["output"]["i"], 2);
    }

    /// Records the high-water mark of concurrent executions across every
    /// clone, under whatever tool name it is registered as.
    #[derive(Debug, Default)]
    struct InFlight {
        name: String,
        current: Arc<std::sync::atomic::AtomicUsize>,
        max: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait]
    impl Tool for InFlight {
        fn name(&self) -> &str {
            &self.name
        }
        fn description(&self) -> &str {
            "slow"
        }
        fn input_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }
        async fn execute(&self, input: Value) -> eyre::Result<ToolResult> {
            use std::sync::atomic::Ordering::SeqCst;
            let now = self.current.fetch_add(1, SeqCst) + 1;
            self.max.fetch_max(now, SeqCst);
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            self.current.fetch_sub(1, SeqCst);
            Ok(ToolResult::success(input, 1))
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn invoke_many_bounds_same_family_concurrency() {
        let tool = Arc::new(InFlight {
            name: "slow.call".into(),
            ..Default::default()
        });
        let registry = Arc::new(ToolRegistry::new());
        registry.register(Arc::clone(&tool) as Arc<dyn Tool>);
        let invoker = invoker_with(registry);
        let results = tokio::task::spawn_blocking(move || {
            invoker.invoke_many(
                &ctx(),
                (0..4)
                    .map(|i| (permission("slow.call", &[]), serde_json::json!({"i": i})))
                    .collect(),
            )
        })
        .await
        .unwrap();
        assert_eq!(results.len(), 4);
        for (i, result) in results.iter().enumerate() {
            assert_eq!(result.as_ref().unwrap()["output"]["i"], i);
        }
        // Exactly the bound: fewer would mean the batch serialized (the 50ms
        // sleeps guarantee wave overlap), more would mean the bound leaked.
        let peak = tool.max.load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!(peak, MAX_BATCH_CONCURRENCY, "peak in-flight was {peak}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn invoke_many_runs_distinct_families_concurrently() {
        let current: Arc<std::sync::atomic::AtomicUsize> = Default::default();
        let max: Arc<std::sync::atomic::AtomicUsize> = Default::default();
        let registry = Arc::new(ToolRegistry::new());
        for name in ["alpha.query", "beta.query"] {
            registry.register(Arc::new(InFlight {
                name: name.into(),
                current: Arc::clone(&current),
                max: Arc::clone(&max),
            }) as Arc<dyn Tool>);
        }
        let invoker = invoker_with(registry);
        let results = tokio::task::spawn_blocking(move || {
            invoker.invoke_many(
                &ctx(),
                vec![
                    (permission("alpha.query", &[]), serde_json::json!({"i": 0})),
                    (permission("alpha.query", &[]), serde_json::json!({"i": 1})),
                    (permission("beta.query", &[]), serde_json::json!({"i": 2})),
                    (permission("beta.query", &[]), serde_json::json!({"i": 3})),
                ],
            )
        })
        .await
        .unwrap();
        for (i, result) in results.iter().enumerate() {
            assert_eq!(result.as_ref().unwrap()["output"]["i"], i);
        }
        // Both families' waves overlap: a throttled family must not
        // head-of-line block an unrelated one.
        let peak = max.load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!(peak, 2 * MAX_BATCH_CONCURRENCY, "peak in-flight was {peak}");
    }
}
