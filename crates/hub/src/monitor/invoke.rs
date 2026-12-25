//! One governed tool call on behalf of a monitor — reading its source, or
//! running a `run_skill` action — as the monitor's owner, through the gauntlet
//! the runner applies to a model-emitted call: the never-grantable families,
//! the policy engine, the capability gate scored against that user, argument
//! validation, the registry's access snapshot, and the tool's own deadline.
//! Nothing on this path can prompt, so a call that needs approval is refused.
//!
//! Two things an agent call has that this path does not: a system monitor
//! runs as no person, so the capability and cascade gates — which score a
//! user — do not apply to it, and only an administrator may save one; and no
//! session is in scope, so a session-bound tool (messaging, artifacts) run
//! through `run_skill` sees none of a conversation's context.
//!
//! A tool its agent has not loaded yet (a hub just restarted, a skill never
//! enabled) is loaded as the agent would load it itself: a call to
//! `system.enable_skill` for the skill that names that tool is put through
//! the same gauntlet as the monitor's owner — so whether they may enable it
//! decides here too — and the skill is then loaded within their scope, so
//! their own credentials load. The load only adds: nothing already loaded is
//! unloaded, so one owner's monitor never takes another's tools away. A
//! system monitor (no owner) is gated as no person, as its calls are. The
//! call is admitted without running, so whether the agent itself carries
//! `system.enable_skill` does not matter: who may enable a skill is what the
//! gauntlet scores, and the owner's call is scored either way.

use std::sync::Arc;

use crate::hub_core::skill_loads::{Settled, SkillLoads};
use async_trait::async_trait;
use serde_json::{json, Value};
use workforce_agent::runner::{
    approval_route, route_approval, ApprovalDecision, ApprovalRouter, RouteResolution,
    CURRENT_AGENT_ID, CURRENT_AUTOMATED_ORIGIN, UNREACHABLE_APPROVER,
};
use workforce_agent::tools::access::ToolAccessSnapshot;
use workforce_agent::tools::dispatch::{
    asks_every_call, execute_approved, execute_gated, gate_tool_call_decided, unattended_refusal,
    GateOutcome, ToolExecution, ToolGates,
};
use workforce_agent::tools::registry::ToolRegistry;
use workforce_common::session::TurnPrincipal;
use workforce_common::settings::WorkforceConfig;
use workforce_policy::engine::PolicyEngine;
use workforce_skills::adapters::github::allowance::{reading_or, Reader};
use workforce_wasm_runtime::manifest::is_denied_tool;

/// What a tool a monitor calls is told it descends from.
const MONITOR_ORIGIN: &str = "monitor";
/// Who a monitor's GitHub requests are counted as: its owner's own watch,
/// never held for the reserve, as a poll held would count towards turning
/// it off.
const MONITORS: Reader = Reader::foreground("monitors");

/// How a monitor's missing tool is loaded: the agent's own path to it.
const ENABLE_SKILL: &str = "system.enable_skill";

/// Loads a built-in skill into the agent's registry within the scope in
/// force, adding to what is there; what the load said about itself (its
/// context hint), or why it failed.
pub type SkillLoad = Arc<dyn Fn(&str) -> eyre::Result<Option<String>> + Send + Sync>;

/// Beyond the families no skill may be granted, a monitor may not author
/// monitors.
const MONITOR_DENIED: &[&str] = &["monitor"];

/// Why `tool` can never be read or run by a monitor, if it cannot.
pub fn denied_tool(tool: &str) -> Option<String> {
    (is_denied_tool(tool) || MONITOR_DENIED.contains(&tool)).then(|| {
        format!(
            "'{tool}' is in a family a monitor can never call (admin, vault, execution and \
             orchestration surfaces stay out of reach)"
        )
    })
}

/// One call: whose credentials it runs with, who it is recorded as, and what.
pub struct ToolCall<'a> {
    pub owner: Option<&'a str>,
    pub actor: &'a str,
    pub tool: &'a str,
    pub input: Value,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InvokeError {
    /// Refused before it ran; asking again changes nothing.
    Denied(String),
    /// Ran, or may have, and failed.
    Failed(String),
    /// Refused upstream for rate limiting; nothing executed.
    RateLimited(String),
    /// The agent has no such tool and could not load it for this owner;
    /// asking again changes nothing until a tool registers.
    Unavailable(String),
}

impl InvokeError {
    pub fn message(&self) -> &str {
        match self {
            Self::Denied(m) | Self::Failed(m) | Self::RateLimited(m) | Self::Unavailable(m) => m,
        }
    }
}

/// How a call a person clicked for came out: it ran, with its answer, or it
/// was asked of whoever gives its go-ahead.
#[derive(Debug, Clone, PartialEq)]
pub enum Clicked {
    Ran(Value),
    Asked {
        request_id: String,
        approvers: Vec<String>,
    },
}

/// What a clicked call runs as once the gates let it.
enum Go {
    Gated(Option<Value>),
    Approved,
}

/// How a monitor's tool was found on its agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolved {
    /// Already loaded.
    Loaded,
    /// Loaded by enabling `skill` for the agent, as the monitor's owner.
    Enabled { skill: String },
}

impl Resolved {
    /// What a save tells its author about it, if anything.
    pub fn note(&self, tool: &str) -> Option<String> {
        match self {
            Self::Loaded => None,
            Self::Enabled { skill } => Some(format!(
                "Enabled the {skill} skill for this monitor's agent, so it can poll {tool}."
            )),
        }
    }
}

#[async_trait]
pub trait ToolInvoke: Send + Sync {
    /// Find `tool` on the agent as a call by `owner` would, loading its skill
    /// as `owner` when the agent has not loaded it; why not, with the fix.
    /// `actor` is who the load is recorded as.
    async fn resolve(
        &self,
        tool: &str,
        owner: Option<&str>,
        actor: &str,
    ) -> Result<Resolved, String>;

    /// Whether `tool` is loaded on the agent now: a cheap look, loading
    /// nothing, so a monitor that failed for a missing tool can be polled
    /// again as soon as it registers.
    fn has(&self, tool: &str) -> bool;

    /// The tools loaded on the agent now; none where the invoker can't say.
    fn loaded(&self) -> Vec<String> {
        Vec::new()
    }

    async fn invoke(&self, call: ToolCall<'_>) -> Result<Value, InvokeError>;
}

pub type GatesFn = Arc<dyn Fn() -> ToolGates + Send + Sync>;
pub type AccessFn = Arc<dyn Fn() -> ToolAccessSnapshot + Send + Sync>;

/// The production invoker over one agent's registry and gates.
pub struct GovernedInvoker {
    tools: Arc<ToolRegistry>,
    policy: Arc<PolicyEngine>,
    gates: GatesFn,
    access: AccessFn,
    load: Option<SkillLoad>,
    /// What loads as each owner came to, shared with every other load onto
    /// the agent's tools, so a load that left a tool missing is not tried on
    /// every poll, and two never load one skill at once.
    loads: Arc<SkillLoads>,
    /// The owners the gauntlet refused a skill to, kept here: a refusal is
    /// this path's alone, and must not stop their own turns' loads.
    refusals: SkillLoads,
    /// The hub's config: which of a skill's tools it registers.
    config: Arc<WorkforceConfig>,
    /// What the tools it calls are told they descend from.
    origin: &'static str,
}

impl GovernedInvoker {
    pub fn new(
        tools: Arc<ToolRegistry>,
        policy: Arc<PolicyEngine>,
        gates: GatesFn,
        access: AccessFn,
        load: Option<SkillLoad>,
    ) -> Self {
        Self {
            tools,
            policy,
            gates,
            access,
            load,
            loads: Arc::default(),
            refusals: SkillLoads::default(),
            config: Arc::default(),
            origin: MONITOR_ORIGIN,
        }
    }

    /// This invoker, the tools it calls told they descend from `origin`.
    pub fn from_origin(self, origin: &'static str) -> Self {
        Self { origin, ..self }
    }

    /// Puts a call to a tool [`Self::resolve_for`] found through the rest
    /// of the gauntlet and runs it, as `call.owner`: for a caller that
    /// keeps its own list of the tools it never calls in place of a
    /// monitor's.
    pub async fn run_resolved(&self, call: ToolCall<'_>) -> Result<Value, InvokeError> {
        let principal = TurnPrincipal {
            run_as: call.owner.map(str::to_string),
            bill_to: None,
        };
        crate::user_config::as_principal(&principal, self.run(call.actor, call.tool, call.input))
            .await
    }

    /// Puts a call a person clicked for, to a tool [`Self::resolve_for`]
    /// found, through the gauntlet an agent's call faces with them there,
    /// and runs it as `call.owner`. Where only they would be asked, `go_ahead`
    /// (their click on exactly this call) is the answer, unless the call is
    /// asked about every time (it moves money, or its tool demands it); else it is asked through `router` as a turn's ask is, from the
    /// routing scope the caller set, so an approver the hub names is always
    /// asked.
    pub async fn run_clicked(
        &self,
        call: ToolCall<'_>,
        go_ahead: bool,
        router: Option<&dyn ApprovalRouter>,
    ) -> Result<Clicked, InvokeError> {
        let principal = TurnPrincipal {
            run_as: call.owner.map(str::to_string),
            bill_to: None,
        };
        crate::user_config::as_principal(&principal, self.clicked(call, go_ahead, router)).await
    }

    async fn clicked(
        &self,
        call: ToolCall<'_>,
        go_ahead: bool,
        router: Option<&dyn ApprovalRouter>,
    ) -> Result<Clicked, InvokeError> {
        let ToolCall {
            owner,
            actor,
            tool,
            input,
        } = call;
        if let Some(refusal) = workforce_agent::tools::access::program_only_refusal(tool) {
            return Err(InvokeError::Denied(refusal));
        }
        let gates = (self.gates)();
        let go = match gate_tool_call_decided(&gates, &self.policy, &self.tools, tool, &input).0 {
            GateOutcome::Execute { exec_input, .. } => Go::Gated(exec_input),
            GateOutcome::Blocked { reason, .. } => {
                tracing::warn!(target: "sentinel.audit", actor = %actor, tool = %tool, reason = %reason, "clicked tool call denied");
                return Err(InvokeError::Denied(reason));
            }
            GateOutcome::RequireApproval { trustable, .. }
                if go_ahead
                    && !asks_every_call(&self.tools, tool, &input)
                    && (workforce_core::computer::person_only(tool)
                        || theirs_alone(
                            &approval_route(
                                router,
                                gates.agent_id.as_str(),
                                tool,
                                &input,
                                trustable.then_some(self.tools.as_ref()),
                            ),
                            owner,
                        )) =>
            {
                Go::Approved
            }
            GateOutcome::RequireApproval {
                reason, trustable, ..
            } => match route_approval(
                router,
                gates.agent_id.as_str(),
                tool,
                &reason,
                &input,
                None,
                trustable.then_some(self.tools.as_ref()),
            ) {
                RouteResolution::Trusted => Go::Approved,
                RouteResolution::Routed {
                    request_id,
                    approver_user_ids,
                    ..
                } => {
                    return Ok(Clicked::Asked {
                        request_id,
                        approvers: approver_user_ids,
                    })
                }
                RouteResolution::DenyUnreachable => {
                    return Err(InvokeError::Denied(UNREACHABLE_APPROVER.to_string()))
                }
                RouteResolution::SelfServe => {
                    return Err(InvokeError::Denied(format!(
                    "{tool} needs a go-ahead ({reason}), and nobody can be asked for it from here"
                )))
                }
            },
        };
        let access = (self.access)();
        if let Some(reason) = access.block_reason(tool) {
            tracing::warn!(target: "sentinel.audit", actor = %actor, tool = %tool, reason = %reason, "clicked tool call denied");
            return Err(InvokeError::Denied(reason.to_string()));
        }
        tracing::info!(target: "sentinel.audit", actor = %actor, tool = %tool, go_ahead, "clicked tool call dispatched");
        let run = async {
            match go {
                Go::Gated(exec_input) => {
                    execute_gated(&self.tools, &access, tool, &input, exec_input).await
                }
                Go::Approved => {
                    execute_approved(
                        &gates,
                        &self.policy,
                        &self.tools,
                        &access,
                        tool,
                        &input,
                        None,
                    )
                    .await
                }
            }
        };
        let ran = CURRENT_AGENT_ID
            .scope(
                gates.agent_id.as_str().to_string(),
                CURRENT_AUTOMATED_ORIGIN.scope(self.origin.to_string(), run),
            )
            .await;
        settled(ran).map(Clicked::Ran)
    }

    /// How long what a load came to, or a refusal, is answered from memory.
    #[cfg(test)]
    fn with_load_retry(self, after: std::time::Duration) -> Self {
        Self {
            loads: Arc::new(SkillLoads::remembering_for(after)),
            refusals: SkillLoads::remembering_for(after),
            ..self
        }
    }

    /// The invoker for `service`: its registry, policy, gates and access
    /// snapshot read at call time, so a changed capability matrix or tool
    /// filter applies to the next poll; and its vaults to load a skill from.
    pub fn for_service(service: Arc<crate::serve::AgentService>) -> Self {
        let gates = Arc::clone(&service);
        let access = Arc::clone(&service);
        let (loads, config) = (
            Arc::clone(&service.skill_loads),
            Arc::clone(&service.config),
        );
        let load: SkillLoad =
            Arc::new(move |skill: &str| crate::skill_loader::load_onto(&service, skill));
        let invoker = Self::new(
            Arc::clone(&gates.tools),
            Arc::clone(&gates.policy),
            Arc::new(move || gates.tool_gates(crate::desk_surface::allows())),
            // A monitor is no program: the board sync's byte readers are off it.
            Arc::new(move || access.tool_access_snapshot().for_a_turn()),
            Some(load),
        );
        Self {
            config,
            ..invoker.sharing(loads)
        }
    }

    /// This invoker, remembering its loads in `loads` with every other load
    /// onto the agent's tools.
    fn sharing(self, loads: Arc<SkillLoads>) -> Self {
        Self { loads, ..self }
    }

    /// The registry it calls into.
    pub fn tools(&self) -> &ToolRegistry {
        &self.tools
    }

    /// The agent's `tool`, loading the skill that names it as `owner` when
    /// the agent has not loaded it; why not, with the fix.
    pub(crate) async fn resolve_for(
        &self,
        tool: &str,
        owner: Option<&str>,
        actor: &str,
    ) -> Result<Resolved, String> {
        if self.tools.get(tool).is_some() {
            return Ok(Resolved::Loaded);
        }
        let agent = (self.gates)().agent_id.as_str().to_string();
        let Some(skill) = crate::skill_loader::skill_of_tool(tool) else {
            return Err(format!(
                "no tool named '{tool}' is registered for agent '{agent}', and no skill provides \
                 one (system.list_tools lists the tools it has)"
            ));
        };
        let user = owner.unwrap_or_default();
        let wanted = vec![tool.to_string()];
        let remembered = self
            .refusals
            .remembered(skill, user, &wanted)
            .or_else(|| self.loads.remembered(skill, user, &wanted));
        let settled = match remembered {
            Some(outcome) => Settled::Remembered(outcome),
            None => match self.admit_enable(skill, owner, actor).await {
                Ok(()) => self.load_as(skill, user, tool).await,
                Err(why) => {
                    self.refusals
                        .remember(skill, user, Err(why.clone()), wanted);
                    Settled::Tried(Err(why))
                }
            },
        };
        let who = owner.map_or_else(|| "the hub".to_string(), |o| format!("user {o}"));
        let present = || self.tools.get(tool).is_some();
        match settled {
            Settled::Tried(Ok(_)) if present() => {
                tracing::info!(%agent, tool, skill, owner = user, "enabled a skill for a monitor's tool");
                Ok(Resolved::Enabled {
                    skill: skill.to_string(),
                })
            }
            Settled::Present => Ok(Resolved::Loaded),
            _ if present() => Ok(Resolved::Loaded),
            Settled::Tried(Ok(hint)) | Settled::Remembered(Ok(hint)) => Err(format!(
                "{tool} isn't loaded for agent '{agent}': enabling the {skill} skill as {who} \
                 didn't add it{}",
                hint.map(|h| format!(" ({})", h.trim())).unwrap_or_default()
            )),
            Settled::Tried(Err(why)) | Settled::Remembered(Err(why)) => Err(format!(
                "{tool} isn't loaded for agent '{agent}', and enabling the {skill} skill as {who} \
                 failed: {why}. Fix: enable it from a turn that may (system.enable_skill {skill})"
            )),
        }
    }

    /// Whether `owner` may enable `skill`: the `system.enable_skill` call
    /// that would do it, put through the gauntlet as theirs would be.
    async fn admit_enable(
        &self,
        skill: &str,
        owner: Option<&str>,
        actor: &str,
    ) -> Result<(), String> {
        let principal = TurnPrincipal {
            run_as: owner.map(str::to_string),
            bill_to: None,
        };
        crate::user_config::as_principal(
            &principal,
            self.admit(actor, ENABLE_SKILL, json!({ "skill": skill })),
        )
        .await
        .map(|_| ())
        .map_err(|e| e.message().to_string())
    }

    /// Load `skill` within `user`'s scope, adding to what the agent has,
    /// unless `tool` is there by then or a load as them is remembered.
    async fn load_as(&self, skill: &str, user: &str, tool: &str) -> Settled {
        let Some(load) = self.load.clone() else {
            return Settled::Tried(Err("this agent loads no skills".to_string()));
        };
        let (loads, tools, config) = (
            Arc::clone(&self.loads),
            Arc::clone(&self.tools),
            Arc::clone(&self.config),
        );
        let (skill, user, tool) = (skill.to_string(), user.to_string(), tool.to_string());
        // A load reads the vault synchronously: off the async workers, in
        // the owner's scope as the loader reads it.
        tokio::task::spawn_blocking(move || {
            loads.settle(
                &skill,
                &user,
                || {
                    Some(tool.clone())
                        .filter(|tool| tools.get(tool).is_none())
                        .into_iter()
                        .collect()
                },
                || crate::skill_loader::missing_tools(&skill, &config, &tools, |_| true),
                || {
                    workforce_agent::runner::CURRENT_USER_ID
                        .sync_scope(user.clone(), || load(&skill))
                        .map_err(|e| format!("{e:#}"))
                },
            )
        })
        .await
        .unwrap_or_else(|e| Settled::Tried(Err(format!("the load stopped: {e}"))))
    }

    /// Put a call to `tool` through the gauntlet without running it: the
    /// input it would run with, or why not.
    async fn admit(
        &self,
        actor: &str,
        tool: &str,
        input: Value,
    ) -> Result<Option<Value>, InvokeError> {
        if let Some(refusal) = unattended_refusal(&self.tools, tool) {
            return Err(InvokeError::Denied(refusal));
        }
        let gates = (self.gates)();
        // A monitor asks nobody: what the computer gate would ask about runs
        // or is refused as its agent's `[computer] unattended` says.
        let (outcome, decided) = workforce_agent::tools::dispatch::gate_tool_call_unattended(
            &gates,
            &self.policy,
            &self.tools,
            tool,
            &input,
        );
        workforce_agent::tools::computer::settle_gated(
            gates.computer_gate.as_deref(),
            tool,
            decided.as_ref(),
            &input,
            &outcome,
        );
        let exec_input = match outcome {
            GateOutcome::Execute { exec_input, .. } => exec_input,
            GateOutcome::Blocked { reason, .. } => {
                tracing::warn!(
                    target: "sentinel.audit",
                    actor = %actor, tool = %tool, reason = %reason,
                    "monitor tool call denied"
                );
                return Err(InvokeError::Denied(reason));
            }
            GateOutcome::RequireApproval { reason, .. } => {
                tracing::warn!(
                    target: "sentinel.audit",
                    actor = %actor, tool = %tool, reason = %reason,
                    "monitor tool call denied: approval required"
                );
                return Err(InvokeError::Denied(format!(
                    "{tool} requires approval ({reason}), and nothing on a monitor's path can ask for one"
                )));
            }
        };
        if let Some(reason) = (self.access)().block_reason(tool) {
            tracing::warn!(target: "sentinel.audit", actor = %actor, tool = %tool, reason = %reason, "monitor tool call denied");
            return Err(InvokeError::Denied(reason.to_string()));
        }
        Ok(exec_input)
    }

    async fn run(&self, actor: &str, tool: &str, input: Value) -> Result<Value, InvokeError> {
        let exec_input = self.admit(actor, tool, input.clone()).await?;
        let gates = (self.gates)();
        tracing::info!(target: "sentinel.audit", actor = %actor, tool = %tool, "monitor tool call dispatched");
        let run = CURRENT_AGENT_ID
            .scope(
                gates.agent_id.as_str().to_string(),
                CURRENT_AUTOMATED_ORIGIN.scope(
                    self.origin.to_string(),
                    execute_gated(&self.tools, &(self.access)(), tool, &input, exec_input),
                ),
            )
            .await;
        settled(run)
    }
}

/// Whether only `person` would be asked for a call routed by `decision`, so
/// their click can be its go-ahead: nobody is named, the call is trusted, or
/// they alone are named and may answer for themselves.
fn theirs_alone(decision: &ApprovalDecision, person: Option<&str>) -> bool {
    match decision {
        ApprovalDecision::SelfServe | ApprovalDecision::Trusted => true,
        ApprovalDecision::Routed(route) => {
            route.allow_self_approval
                && person.is_some_and(|p| route.approver_user_ids.iter().all(|a| a == p))
        }
        ApprovalDecision::DenyUnreachable => false,
    }
}

/// A run's answer, or how it failed.
fn settled(run: ToolExecution) -> Result<Value, InvokeError> {
    if let Some(reason) = run.deny_reason {
        return Err(InvokeError::Denied(reason));
    }
    if run.success {
        return Ok(run.output);
    }
    Err(match run.rate_limited {
        Some(_) => InvokeError::RateLimited(run.output_text),
        None => InvokeError::Failed(run.output_text),
    })
}

#[async_trait]
impl ToolInvoke for GovernedInvoker {
    async fn resolve(
        &self,
        tool: &str,
        owner: Option<&str>,
        actor: &str,
    ) -> Result<Resolved, String> {
        if let Some(reason) =
            denied_tool(tool).or_else(|| workforce_agent::tools::access::program_only_refusal(tool))
        {
            return Err(reason);
        }
        self.resolve_for(tool, owner, actor).await
    }

    fn has(&self, tool: &str) -> bool {
        self.tools.get(tool).is_some()
    }

    fn loaded(&self) -> Vec<String> {
        self.tools.names()
    }

    async fn invoke(&self, call: ToolCall<'_>) -> Result<Value, InvokeError> {
        if let Some(reason) = denied_tool(call.tool) {
            tracing::warn!(
                target: "sentinel.audit",
                actor = %call.actor, tool = %call.tool,
                "monitor tool call denied: never-grantable family"
            );
            return Err(InvokeError::Denied(reason));
        }
        self.resolve_for(call.tool, call.owner, call.actor)
            .await
            .map_err(InvokeError::Unavailable)?;
        reading_or(MONITORS, self.run_resolved(call)).await
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use serde_json::json;
    use workforce_agent::runner::CURRENT_USER_ID;
    use workforce_agent::tools::arguments::ArgumentValidation;
    use workforce_agent::tools::{Tool, ToolResult};
    use workforce_core::types::AgentId;

    use super::*;

    /// Reports the user it ran as, or refuses as its input asks.
    struct Probe {
        name: &'static str,
        approval: Option<String>,
        seen: Mutex<Vec<Option<String>>>,
    }

    #[async_trait]
    impl Tool for Probe {
        fn name(&self) -> &str {
            self.name
        }
        fn description(&self) -> &str {
            "probe"
        }
        fn input_schema(&self) -> Value {
            json!({ "type": "object", "properties": { "mode": { "type": "string" } } })
        }
        fn approval_requirement(&self) -> Option<String> {
            self.approval.clone()
        }
        async fn execute(&self, input: Value) -> eyre::Result<ToolResult> {
            let user = CURRENT_USER_ID
                .try_with(|u| u.clone())
                .ok()
                .filter(|u| !u.is_empty());
            self.seen.lock().unwrap().push(user.clone());
            Ok(match input["mode"].as_str() {
                Some("fail") => ToolResult::failure("upstream broke", 1),
                Some("limit") => ToolResult::rate_limited("too many", Some(7), 1),
                _ => ToolResult::success(json!({ "ran_as": user }), 1),
            })
        }
    }

    const ALLOW_ALL: &str =
        "rules:\n  - name: allow-all\n    scope: global\n    tool: \"*\"\n    action: allow\n";

    fn invoker_with_policy(probe: Arc<Probe>, policy: PolicyEngine) -> GovernedInvoker {
        let tools = Arc::new(ToolRegistry::new());
        tools.register(probe as Arc<dyn Tool>);
        let agent = AgentId::new("atlas");
        GovernedInvoker::new(
            tools,
            Arc::new(policy),
            Arc::new(move || ToolGates {
                agent_id: agent.clone(),
                team_id: None,
                role: None,
                capability_gate: None,
                permission_gate: None,
                surface_allows: None,
                on_its_own: false,
                computer_gate: None,
                arguments: ArgumentValidation::Off,
                content_guard: None,
                board_sync: false,
            }),
            Arc::new(ToolAccessSnapshot::default),
            None,
        )
    }

    fn invoker(probe: Arc<Probe>) -> GovernedInvoker {
        invoker_with_policy(probe, PolicyEngine::from_yaml(ALLOW_ALL).expect("policy"))
    }

    /// Denies every user but the one it names.
    struct OnlyFor(&'static str);

    impl workforce_agent::runner::CapabilityGate for OnlyFor {
        fn deny_reason(&self, user_id: &str, _: &str, tool: &str, _: &Value) -> Option<String> {
            (user_id != self.0).then(|| format!("{user_id} may not call {tool}"))
        }
    }

    fn gated_invoker(probe: Arc<Probe>, blocked: &[(&str, &str)]) -> GovernedInvoker {
        let tools = Arc::new(ToolRegistry::new());
        tools.register(probe as Arc<dyn Tool>);
        let agent = AgentId::new("atlas");
        let blocked: std::collections::HashMap<String, String> = blocked
            .iter()
            .map(|(tool, why)| (tool.to_string(), why.to_string()))
            .collect();
        GovernedInvoker::new(
            tools,
            Arc::new(PolicyEngine::from_yaml(ALLOW_ALL).expect("policy")),
            Arc::new(move || ToolGates {
                agent_id: agent.clone(),
                team_id: None,
                role: None,
                capability_gate: Some(Arc::new(OnlyFor("alice"))),
                permission_gate: None,
                surface_allows: None,
                on_its_own: false,
                computer_gate: None,
                arguments: ArgumentValidation::Off,
                content_guard: None,
                board_sync: false,
            }),
            Arc::new(move || ToolAccessSnapshot::new(blocked.clone())),
            None,
        )
    }

    fn probe(name: &'static str, approval: Option<&str>) -> Arc<Probe> {
        Arc::new(Probe {
            name,
            approval: approval.map(str::to_string),
            seen: Mutex::new(Vec::new()),
        })
    }

    fn call<'a>(owner: Option<&'a str>, tool: &'a str, input: Value) -> ToolCall<'a> {
        ToolCall {
            owner,
            actor: "monitor:test",
            tool,
            input,
        }
    }

    #[tokio::test]
    async fn a_permitted_tool_runs_as_the_owner_and_answers_with_its_output() {
        let probe = probe("jira.search", None);
        let invoker = invoker(Arc::clone(&probe));
        let out = invoker
            .invoke(call(Some("alice"), "jira.search", json!({})))
            .await
            .unwrap();
        assert_eq!(out["ran_as"], "alice");
        let out = invoker
            .invoke(call(None, "jira.search", json!({})))
            .await
            .unwrap();
        assert_eq!(out["ran_as"], Value::Null, "a system monitor runs unscoped");
        assert_eq!(
            *probe.seen.lock().unwrap(),
            vec![Some("alice".to_string()), None]
        );
        assert_eq!(
            invoker.resolve("jira.search", None, "monitor:test").await,
            Ok(Resolved::Loaded)
        );
        assert!(invoker
            .resolve("nothing.at_all", None, "monitor:test")
            .await
            .unwrap_err()
            .contains("no skill provides"));
    }

    #[tokio::test]
    async fn denied_families_and_unknown_tools_never_reach_the_registry() {
        let probe = probe("vault.get", None);
        let invoker = invoker(Arc::clone(&probe));
        for tool in ["vault.get", "monitor", "exec.run", "workflow"] {
            let err = invoker
                .invoke(call(Some("alice"), tool, json!({})))
                .await
                .unwrap_err();
            assert!(
                matches!(&err, InvokeError::Denied(m) if m.contains("never call")),
                "{tool}: {err:?}"
            );
            assert!(invoker
                .resolve(tool, Some("alice"), "monitor:test")
                .await
                .unwrap_err()
                .contains("never call"));
        }
        let err = invoker
            .invoke(call(Some("alice"), "jira.search", json!({})))
            .await
            .unwrap_err();
        assert!(
            matches!(&err, InvokeError::Unavailable(m)
                if m.starts_with("jira.search isn't loaded for agent 'atlas'")
                    && m.contains("loads no skills")),
            "{err:?}"
        );
        assert!(probe.seen.lock().unwrap().is_empty());
    }

    /// The board sync's byte readers are a program's: a monitor never calls
    /// one, nor is offered it, though its agent's registry holds it.
    #[tokio::test]
    async fn a_monitor_never_calls_a_program_s_tools() {
        for name in ["jira.attachment_read", "linear.upload_read"] {
            let probe = probe(name, None);
            let invoker = invoker(Arc::clone(&probe));
            assert!(
                invoker
                    .resolve(name, Some("alice"), "monitor:test")
                    .await
                    .is_err(),
                "{name}"
            );
            let err = invoker
                .invoke(call(Some("alice"), name, json!({ "attachment_id": "1" })))
                .await
                .unwrap_err();
            assert_eq!(
                err,
                InvokeError::Denied(workforce_agent::tools::access::PROGRAM_ONLY.into()),
                "{name}"
            );
            assert!(probe.seen.lock().unwrap().is_empty(), "{name} never ran");
        }
    }

    #[tokio::test]
    async fn the_capability_gate_scores_the_owner_and_the_access_snapshot_blocks() {
        let probe = probe("jira.search", None);
        let invoker = gated_invoker(Arc::clone(&probe), &[]);
        assert!(invoker
            .invoke(call(Some("alice"), "jira.search", json!({})))
            .await
            .is_ok());
        let err = invoker
            .invoke(call(Some("bob"), "jira.search", json!({})))
            .await
            .unwrap_err();
        assert_eq!(
            err,
            InvokeError::Denied("bob may not call jira.search".into()),
            "the owner, not the saver or the agent, is scored"
        );
        assert_eq!(probe.seen.lock().unwrap().len(), 1);

        let hidden = Arc::new(Probe {
            name: "jira.search",
            approval: None,
            seen: Mutex::new(Vec::new()),
        });
        let invoker = gated_invoker(
            Arc::clone(&hidden),
            &[("jira.search", "hidden by the tool filter")],
        );
        let err = invoker
            .invoke(call(Some("alice"), "jira.search", json!({})))
            .await
            .unwrap_err();
        assert_eq!(err, InvokeError::Denied("hidden by the tool filter".into()));
        assert!(hidden.seen.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn the_policy_engine_fails_closed_before_the_tool_runs() {
        let probe = probe("jira.search", None);
        let invoker = invoker_with_policy(
            Arc::clone(&probe),
            PolicyEngine::new(workforce_policy::rules::PolicyConfig::default()),
        );
        let err = invoker
            .invoke(call(Some("alice"), "jira.search", json!({})))
            .await
            .unwrap_err();
        assert!(
            matches!(&err, InvokeError::Denied(m) if m.contains("No policy rule matches")),
            "{err:?}"
        );
        assert!(probe.seen.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_tool_that_needs_approval_is_refused_before_it_runs() {
        let probe = probe("github.pr_merge", Some("merges code"));
        let invoker = invoker(Arc::clone(&probe));
        let err = invoker
            .invoke(call(Some("alice"), "github.pr_merge", json!({})))
            .await
            .unwrap_err();
        assert!(
            matches!(&err, InvokeError::Denied(m) if m.contains("requires a human to approve")),
            "{err:?}"
        );
        assert!(probe.seen.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn failures_and_rate_limits_are_told_apart() {
        let probe = probe("jira.search", None);
        let invoker = invoker(Arc::clone(&probe));
        assert_eq!(
            invoker
                .invoke(call(
                    Some("alice"),
                    "jira.search",
                    json!({ "mode": "fail" })
                ))
                .await
                .unwrap_err(),
            InvokeError::Failed("upstream broke".into())
        );
        let err = invoker
            .invoke(call(
                Some("alice"),
                "jira.search",
                json!({ "mode": "limit" }),
            ))
            .await
            .unwrap_err();
        assert!(matches!(err, InvokeError::RateLimited(_)), "{err:?}");
        assert_eq!(err.message(), "too many");
    }

    /// Loads `email` into `tools` for whoever is in scope, adding to what
    /// is there: `email.inbox` only for a person whose accounts it can read
    /// (alice), else the setup wizard alone — as a load outside the
    /// person's scope does. Records who each load ran as.
    fn email_loader(
        tools: &Arc<ToolRegistry>,
        ran_as: &Arc<Mutex<Vec<Option<String>>>>,
    ) -> SkillLoad {
        let (tools, ran_as) = (Arc::clone(tools), Arc::clone(ran_as));
        Arc::new(move |skill: &str| {
            assert_eq!(skill, "email", "only the tool's own skill");
            let user = CURRENT_USER_ID
                .try_with(|u| u.clone())
                .ok()
                .filter(|u| !u.is_empty());
            ran_as.lock().unwrap().push(user.clone());
            tools.register(probe("email.setup", None) as Arc<dyn Tool>);
            if user.as_deref() == Some("alice") {
                tools.register(probe("email.inbox", None) as Arc<dyn Tool>);
                return Ok(None);
            }
            Ok(Some(
                "No email accounts configured. Use email.setup to add one.".into(),
            ))
        })
    }

    struct Loads(Arc<Mutex<Vec<Option<String>>>>);

    impl Loads {
        fn len(&self) -> usize {
            self.0.lock().unwrap().len()
        }
    }

    /// An invoker for agent robin with no email loaded yet; only `allowed`
    /// may call `system.enable_skill`.
    fn enabling_invoker(allowed: &'static str) -> (GovernedInvoker, Loads) {
        let tools = Arc::new(ToolRegistry::new());
        let ran_as = Arc::new(Mutex::new(Vec::new()));
        let load = email_loader(&tools, &ran_as);
        let agent = AgentId::new("robin");
        let invoker = GovernedInvoker::new(
            tools,
            Arc::new(PolicyEngine::from_yaml(ALLOW_ALL).expect("policy")),
            Arc::new(move || ToolGates {
                agent_id: agent.clone(),
                team_id: None,
                role: None,
                capability_gate: Some(Arc::new(OnlyFor(allowed))),
                permission_gate: None,
                surface_allows: None,
                on_its_own: false,
                computer_gate: None,
                arguments: ArgumentValidation::Off,
                content_guard: None,
                board_sync: false,
            }),
            Arc::new(ToolAccessSnapshot::default),
            Some(load),
        );
        (invoker, Loads(ran_as))
    }

    /// The incident: the agent had not loaded email (a restart), so its
    /// monitor's poll enables the skill as the monitor's owner — whose
    /// accounts then load — and reads their inbox, with no re-save.
    #[tokio::test]
    async fn a_tool_the_agent_has_not_loaded_is_loaded_as_the_owner_and_runs() {
        let (invoker, loads) = enabling_invoker("alice");
        let out = invoker
            .invoke(call(Some("alice"), "email.inbox", json!({})))
            .await
            .unwrap();
        assert_eq!(out["ran_as"], "alice");
        assert_eq!(*loads.0.lock().unwrap(), vec![Some("alice".into())]);

        // Loaded now: a save resolves it without loading it again.
        assert_eq!(
            invoker
                .resolve("email.inbox", Some("alice"), "monitor:test")
                .await,
            Ok(Resolved::Loaded)
        );
        assert_eq!(loads.len(), 1);
    }

    #[tokio::test]
    async fn a_save_says_which_skill_it_enabled() {
        let (invoker, _) = enabling_invoker("alice");
        let resolved = invoker
            .resolve("email.inbox", Some("alice"), "monitor:test")
            .await
            .unwrap();
        assert_eq!(
            resolved,
            Resolved::Enabled {
                skill: "email".into()
            }
        );
        assert!(resolved
            .note("email.inbox")
            .unwrap()
            .contains("email skill"));
    }

    /// Who may enable a skill decides here as it does for their own call.
    #[tokio::test]
    async fn a_tool_whose_skill_the_owner_may_not_enable_is_refused_with_the_fix() {
        let (invoker, loads) = enabling_invoker("alice");
        let why = invoker
            .resolve("email.inbox", Some("bob"), "monitor:test")
            .await
            .unwrap_err();
        assert!(
            why.starts_with("email.inbox isn't loaded for agent 'robin', and enabling the email skill as user bob failed: bob may not call system.enable_skill"),
            "{why}"
        );
        assert!(why.contains("system.enable_skill email"), "{why}");
        assert_eq!(loads.len(), 0, "never loaded");
    }

    /// A refusal on this path is the monitor's alone: the agent's shared
    /// loads keep no record of it, so the owner's own turns still load the
    /// skill, while the monitor is not put through the gauntlet each poll.
    #[tokio::test]
    async fn a_refusal_is_not_remembered_for_the_owners_other_loads() {
        let (invoker, loads) = enabling_invoker("alice");
        let shared = Arc::new(SkillLoads::default());
        let invoker = invoker.sharing(Arc::clone(&shared));
        let inbox = ["email.inbox".to_string()];
        for _ in 0..2 {
            assert!(invoker
                .resolve("email.inbox", Some("bob"), "monitor:test")
                .await
                .unwrap_err()
                .contains("bob may not call system.enable_skill"));
        }
        assert_eq!(
            invoker
                .refusals
                .remembered("email", "bob", &inbox)
                .map(|o| o.is_err()),
            Some(true)
        );
        assert_eq!(shared.remembered("email", "bob", &inbox), None);
        assert_eq!(loads.len(), 0);
    }

    /// A skill that loads without the tool (no account) says why, and is
    /// not loaded again on every poll, whatever else registers meanwhile;
    /// once someone's load brings the tool, it is there for them too.
    #[tokio::test]
    async fn a_load_that_leaves_the_tool_missing_says_why_and_is_not_repeated() {
        let (invoker, loads) = enabling_invoker("carol");
        let why = invoker
            .resolve("email.inbox", Some("carol"), "monitor:test")
            .await
            .unwrap_err();
        assert_eq!(
            why,
            "email.inbox isn't loaded for agent 'robin': enabling the email skill as user carol \
             didn't add it (No email accounts configured. Use email.setup to add one.)"
        );
        let err = invoker
            .invoke(call(Some("carol"), "email.inbox", json!({})))
            .await
            .unwrap_err();
        assert_eq!(err, InvokeError::Unavailable(why));
        invoker
            .tools
            .register(probe("jira.search", None) as Arc<dyn Tool>);
        assert!(invoker
            .resolve("email.inbox", Some("carol"), "monitor:test")
            .await
            .is_err());
        assert_eq!(loads.len(), 1, "loaded once");

        invoker
            .tools
            .register(probe("email.inbox", None) as Arc<dyn Tool>);
        assert!(invoker.has("email.inbox"));
        assert_eq!(
            invoker
                .resolve("email.inbox", Some("carol"), "monitor:test")
                .await,
            Ok(Resolved::Loaded)
        );
        assert_eq!(loads.len(), 1);
    }

    /// A system monitor (no owner) is gated as no person, as its calls
    /// are: the capability gate scores users, and only an administrator may
    /// save one.
    #[tokio::test]
    async fn a_system_monitor_loads_as_no_person() {
        let (invoker, loads) = enabling_invoker("alice");
        let why = invoker
            .resolve("email.inbox", None, "monitor:system/inbox")
            .await
            .unwrap_err();
        assert!(
            why.contains("enabling the email skill as the hub didn't add it"),
            "{why}"
        );
        assert_eq!(*loads.0.lock().unwrap(), vec![None]);
    }

    /// Only the skill that names the tool is loaded: a name its family does
    /// not list loads nothing.
    #[tokio::test]
    async fn a_tool_no_skill_names_loads_nothing() {
        let (invoker, loads) = enabling_invoker("alice");
        let why = invoker
            .resolve("email.inbx", Some("alice"), "monitor:test")
            .await
            .unwrap_err();
        assert!(why.contains("no skill provides one"), "{why}");
        assert_eq!(loads.len(), 0);
    }

    /// What fixes a failed load may register nothing (an account added to
    /// the vault): it is tried again once its time is up all the same.
    #[tokio::test]
    async fn a_failed_load_is_tried_again_in_time_though_nothing_registers() {
        let (invoker, loads) = enabling_invoker("carol");
        let invoker = invoker.with_load_retry(std::time::Duration::ZERO);
        for _ in 0..2 {
            assert!(invoker
                .resolve("email.inbox", Some("carol"), "monitor:test")
                .await
                .is_err());
        }
        assert_eq!(loads.len(), 2);
    }

    /// The incident on a real agent: the person's email account is theirs
    /// alone (`users/<them>/…`), the agent's email was loaded outside their
    /// scope (setup wizard only), and the monitor's path — the agent's own
    /// registry — enables the skill again as them, so their inbox tool is
    /// there to poll.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_persons_own_email_account_loads_on_the_agent_for_their_monitor() {
        let tmp = tempfile::tempdir().unwrap();
        let service = crate::serve::testing::plain_service(tmp.path()).await;
        let vault = service.vault.clone().expect("agent vault");
        for (key, value) in [
            ("username", "me@example.com"),
            ("password", "pw"),
            ("imap_host", "127.0.0.1"),
            ("smtp_host", "127.0.0.1"),
        ] {
            vault
                .set(
                    &format!("users/alice/skills/email/accounts/default/{key}"),
                    value,
                )
                .unwrap();
        }
        // As the hub left it: email loaded outside anyone's scope, where no
        // account of theirs is seen, so with its setup wizard alone.
        crate::skill_loader::load_and_track(
            "email",
            Arc::clone(&vault),
            service.global_vault.clone(),
            &service.config,
            &service.tools,
            &service.skill_state,
            "vault",
        )
        .unwrap();
        assert!(service.tools.get("email.setup").is_some());
        assert!(
            service.tools.get("email.inbox").is_none(),
            "the incident's state"
        );
        let invoker = GovernedInvoker::for_service(Arc::clone(&service));

        let resolved = invoker
            .resolve("email.inbox", Some("alice"), "monitor:alice/inbox")
            .await;
        assert_eq!(
            resolved,
            Ok(Resolved::Enabled {
                skill: "email".into()
            })
        );
        assert!(service.tools.get("email.inbox").is_some());

        // Another owner's monitors leave alice's tools be: one on a tool the
        // skill doesn't name, and one with no account of their own, which
        // finds the tool loaded and runs it as themselves.
        assert!(invoker
            .resolve("email.inbx", Some("bob"), "monitor:bob/typo")
            .await
            .is_err());
        assert_eq!(
            invoker
                .resolve("email.inbox", Some("bob"), "monitor:bob/inbox")
                .await,
            Ok(Resolved::Loaded)
        );
        assert!(service.tools.get("email.inbox").is_some(), "alice's stays");
    }
}
