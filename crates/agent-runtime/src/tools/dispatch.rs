//! Gated tool dispatch shared by the runner loops and out-of-turn callers
//! (the hub's remote MCP server). One place decides whether a call may run
//! and in what form, so every entry point authorises identically:
//! policy → capability gate → cascade → the tool's own approval requirement
//! → arguments against the tool's schema → secret markers → sentinel →
//! access snapshot → deadline-bounded execution.

use std::sync::Arc;

use serde_json::Value;
use tracing::{debug, info, warn};
use workforce_common::secret_marker::ConsumedSecret;
use workforce_common::security_scanner::{
    parameter_ask, parameter_block, scan_parameters, ParameterBlock,
};
use workforce_core::policy::{PolicyContext, PolicyDecision, PolicyRequest, PolicyResponse};
use workforce_core::types::AgentId;
use workforce_policy::engine::PolicyEngine;

use crate::runner::{
    combine_with_cascade, execute_with_deadline, turn_tool_not_found_message, CapabilityGate,
    PermissionGate, RunnerConfig, CURRENT_SESSION_KEY, CURRENT_USER_ID,
};
use crate::security::monitor::{ContentGuard, Verdict};
use crate::security::secret_sinks::substitute_secret_markers;
use crate::tools::access::ToolAccessSnapshot;
use crate::tools::arguments::{
    check_arguments, render_argument_problems, summarise_argument_problems, ArgumentValidation,
};
use crate::tools::computer::{self, ComputerGate, Decision};
use crate::tools::registry::ToolRegistry;
use crate::tools::{Destination, RateLimit, Requirement, SurfaceEffect};
use workforce_common::channels::CHAT_SURFACE_PLATFORMS;

/// The writes each person has said an agent may always make from their
/// Desk turns without asking, each one tool's to one destination: the
/// surface gate's own allow list, kept apart from the permission system so
/// it holds with that system off.
pub trait SurfaceAllows: Send + Sync {
    fn allows(&self, person: &str, agent: &str, tool: &str, to: &Destination) -> bool;
    fn allow(&self, person: &str, agent: &str, tool: &str, to: &Destination) -> eyre::Result<()>;
}

/// The authorisation inputs a tool call is gated with, detached from the
/// rest of [`RunnerConfig`] so callers without a runner can gate too.
#[derive(Clone)]
pub struct ToolGates {
    pub agent_id: AgentId,
    pub team_id: Option<String>,
    pub role: Option<String>,
    pub capability_gate: Option<Arc<dyn CapabilityGate>>,
    pub permission_gate: Option<Arc<dyn PermissionGate>>,
    pub surface_allows: Option<Arc<dyn SurfaceAllows>>,
    /// What the agent may do on the person's computer; wired only on a hub
    /// with `[desk]` ([`crate::tools::computer`]).
    pub computer_gate: Option<Arc<dyn ComputerGate>>,
    /// The agent acts on its own ([`crate::runner::acting_on_its_own`]).
    pub on_its_own: bool,
    pub arguments: ArgumentValidation,
    pub content_guard: Option<Arc<ContentGuard>>,
    /// The caller is Desk's board sync under a paired device's token, the
    /// person's own program: the hub's defaults never ask about its board's
    /// calls ([`workforce_core::desk::syncs_a_board`]); its rules still
    /// decide.
    pub board_sync: bool,
}

impl From<&RunnerConfig> for ToolGates {
    fn from(config: &RunnerConfig) -> Self {
        Self {
            agent_id: config.agent_id.clone(),
            team_id: config.team_id.clone(),
            role: config.role.clone(),
            capability_gate: config.capability_gate.clone(),
            permission_gate: config.permission_gate.clone(),
            surface_allows: config.surface_allows.clone(),
            computer_gate: config.computer_gate.clone(),
            on_its_own: crate::runner::acting_on_its_own(),
            arguments: config.arguments,
            content_guard: None,
            board_sync: false,
        }
    }
}

/// What the gates decided for one call. The caller's own copy of the input
/// is the record form (markers intact) in every variant; only
/// `Execute::exec_input` may carry cleartext, and it goes nowhere but the
/// tool call. `consumed` is reported once substitution succeeded — a
/// sentinel block still surfaces it, an unknown-marker block never does.
#[derive(Debug)]
pub enum GateOutcome {
    Execute {
        exec_input: Option<Value>,
        consumed: Vec<ConsumedSecret>,
    },
    Blocked {
        message: String,
        reason: String,
        consumed: Vec<ConsumedSecret>,
    },
    RequireApproval {
        reason: String,
        allow_save_allow: bool,
        /// The destination of a write the surface gate holds: "Always
        /// allow" keeps it on the person's allow list, not as a rule.
        holds: Option<Destination>,
        /// Only the permissions, or this computer's ask about a write to a
        /// connected service, ask: nothing else (the computer about what it
        /// does here, a credential in the call, the content guard) holds it,
        /// so the person's trust for the day may stand in for their say.
        trustable: bool,
    },
}

/// Run every pre-execution check the runner applies to a model-emitted tool
/// call, in the runner's order.
pub fn gate_tool_call(
    gates: &ToolGates,
    policy: &PolicyEngine,
    tools: &ToolRegistry,
    tool_name: &str,
    input: &Value,
) -> GateOutcome {
    gate_tool_call_decided(gates, policy, tools, tool_name, input).0
}

/// [`gate_tool_call`], with the computer gate's decision when it decided
/// the call, for the caller to record where the call settles.
pub fn gate_tool_call_decided(
    gates: &ToolGates,
    policy: &PolicyEngine,
    tools: &ToolRegistry,
    tool_name: &str,
    input: &Value,
) -> (GateOutcome, Option<Decision>) {
    let decision = computer::decide(gates.computer_gate.as_deref(), tools, tool_name, input);
    let outcome = gate_with(
        gates,
        policy,
        tools,
        tool_name,
        input,
        decision.as_ref(),
        Gating::ToRun,
    );
    (outcome, decision)
}

/// [`gate_tool_call_decided`] on a path where nobody can be asked: what
/// the computer gate would ask about runs when it says so
/// ([`computer::decide_unattended`]); every other gate decides as ever.
pub fn gate_tool_call_unattended(
    gates: &ToolGates,
    policy: &PolicyEngine,
    tools: &ToolRegistry,
    tool_name: &str,
    input: &Value,
) -> (GateOutcome, Option<Decision>) {
    let decision =
        computer::decide_unattended(gates.computer_gate.as_deref(), tools, tool_name, input);
    let outcome = gate_with(
        gates,
        policy,
        tools,
        tool_name,
        input,
        decision.as_ref(),
        Gating::ToRun,
    );
    (outcome, decision)
}

/// What a pass through the gate is for: a call about to run, which keeps
/// what runs only because its agent acts on its own
/// ([`crate::security::monitor::Unheld::keep`]), or a check that runs
/// nothing and keeps nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Gating {
    ToRun,
    Check,
}

fn asks(response: &PolicyResponse) -> bool {
    matches!(response.decision, PolicyDecision::RequireApproval { .. })
}

/// Whether this computer's `decision` about a call of `tool_name` lets it
/// run, or only asks about a write to a connected service off the browser:
/// the asks a trust for the day may answer.
fn connector_ask(tool_name: &str, decision: &Decision) -> bool {
    use workforce_core::computer::{Effect, Verdict};
    match decision.verdict {
        Verdict::Run { .. } => true,
        Verdict::Ask { .. } => {
            matches!(decision.effect, Effect::Connector { .. })
                && !tool_name.starts_with("browser.")
        }
        Verdict::Review | Verdict::Refuse { .. } => false,
    }
}

/// What `policy` says of `request`. In a [talk](crate::talk), the stricter of
/// that and what it says of a member, so no rule for the person's own role
/// gives the talk more.
pub(crate) fn evaluated(policy: &PolicyEngine, request: PolicyRequest) -> PolicyResponse {
    let own = policy.evaluate(&request);
    if !crate::talk::in_talk() || own.decision.is_denied() {
        return own;
    }
    let as_member = policy.evaluate(&PolicyRequest {
        context: PolicyContext {
            role: Some("member".into()),
            ..request.context
        },
        ..request
    });
    match own.decision.requires_approval() && as_member.decision.is_allowed() {
        true => own,
        false => as_member,
    }
}

fn gate_with(
    gates: &ToolGates,
    policy: &PolicyEngine,
    tools: &ToolRegistry,
    tool_name: &str,
    input: &Value,
    decision: Option<&Decision>,
    gating: Gating,
) -> GateOutcome {
    let held;
    let gates = match gates.on_its_own && crate::talk::in_talk() {
        true => {
            held = ToolGates {
                on_its_own: false,
                ..gates.clone()
            };
            &held
        }
        false => gates,
    };
    let effect = surface_effect_of(tools, tool_name, input);
    let withheld = crate::talk::refusal(tool_name, input)
        .or_else(|| crate::talk::unknown_refusal(tools, tool_name))
        .or_else(|| crate::talk::send_refusal(tool_name, effect.as_ref()))
        .or_else(|| {
            gates
                .computer_gate
                .as_deref()
                .and_then(|g| g.withholds(tool_name, input))
        });
    if let Some(reason) = withheld {
        return GateOutcome::Blocked {
            message: reason.clone(),
            reason,
            consumed: Vec::new(),
        };
    }
    let request = policy_request(
        gates.agent_id.clone(),
        gates.team_id.clone(),
        gates.role.clone(),
        tools,
        tool_name,
        input,
    );
    let request = PolicyRequest {
        context: PolicyContext {
            defaults_lifted: (gates.board_sync && workforce_core::desk::syncs_a_board(tool_name))
                .then_some(workforce_core::policy::DefaultsLifted::BoardSync),
            ..request.context
        },
        ..request
    };
    let response = evaluated(policy, request);
    let response = apply_capability_gate(gates, response, tool_name, input);
    let response = apply_cascade_gate(gates, response, tool_name);
    let response = apply_tool_requirement(gates, tools, response, tool_name, input);
    let policy_asks = asks(&response);
    let to = effect.as_ref().and_then(SurfaceEffect::destination);
    let mut held = None;
    let asks_nothing = gates
        .computer_gate
        .as_deref()
        .is_some_and(|g| g.asks_nothing());
    let desk = crate::runner::current_desk();
    // An agent that acts on its own is not asked about a post off Desk
    // either: sending somewhere new after outside content is the content
    // guard's to hold.
    let response = apply_surface_gate(
        response,
        effect.as_ref(),
        desk.as_ref(),
        input,
        asks_nothing || gates.on_its_own,
        || {
            *held.insert(kept(
                gates.surface_allows.as_deref(),
                current_user_id().as_deref(),
                gates.agent_id.as_str(),
                tool_name,
                to.as_ref(),
            ))
        },
    );
    let response = apply_relayed_gate(
        response,
        tool_name,
        desk.as_ref(),
        acts_fully_in(gates, desk.as_ref()) || gates.on_its_own,
    );
    let posting_asks = asks(&response) && !policy_asks;
    let response = computer::apply(response, decision);
    let credential = credential_ask(gates, tool_name, input);
    let response = match &credential {
        Some(ask) if !response.decision.is_denied() => held_for_approval(response, ask.clone()),
        _ => response,
    };
    let trustable = !posting_asks
        && credential.is_none()
        && decision.is_none_or(|d| connector_ask(tool_name, d));
    // A held computer call offers no "always": the surface's own allow list
    // is not where its answer is kept.
    let holds = to.filter(|_| held == Some(Kept::NotYet) && decision.is_none());
    if let PolicyDecision::Deny { reason } = response.decision {
        return GateOutcome::Blocked {
            message: format!("Policy denied: {reason}"),
            reason,
            consumed: Vec::new(),
        };
    }
    if let Some(blocked) = argument_gate(
        gates.arguments,
        gates.agent_id.as_str(),
        tools,
        tool_name,
        input,
    ) {
        return blocked;
    }
    let mut unheld = None;
    let guarded = gates.content_guard.as_deref().and_then(|guard| {
        let effect = guarded_effect(tools, tool_name, input);
        let here = OnThisComputer::of(tools, tool_name, input);
        match guard.weigh_call(&guarded_call(
            gates, tools, tool_name, input, &effect, &here,
        )) {
            Verdict::Held(held) => Some((guard, held)),
            Verdict::RunsOnItsOwn(ran) => {
                unheld = Some(ran);
                None
            }
            Verdict::Runs => None,
        }
    });
    let missing = || {
        tools
            .get(tool_name)
            .and_then(|tool| missing_required_fields(&tool.input_schema(), input))
    };
    let trustable = trustable && guarded.is_none();
    // The guard's hold offers no "always": surface allows are not what it
    // reads.
    let (response, holds) = match guarded {
        None => (response, holds),
        Some((guard, held)) if held.refused => {
            if let Some(missing) = missing() {
                return incomplete_call(tool_name, &missing);
            }
            guard.refused(&held.signal);
            return GateOutcome::Blocked {
                message: format!(
                    "BLOCKED: {}. It did not run. Finish the task without it; \
                     the person has been told.",
                    held.reason
                ),
                reason: held.reason,
                consumed: Vec::new(),
            };
        }
        // At Full access nothing is asked: only a refusing scope (a
        // monitor's turn) still stops a call.
        Some(_) if asks_nothing => (response, holds),
        Some((_, held)) => (held_for_approval(response, held.reason), None),
    };
    match response.decision {
        PolicyDecision::RequireApproval {
            reason,
            allow_save_allow,
        } => match missing() {
            None if crate::talk::in_talk() => {
                if gating == Gating::ToRun {
                    tell_guard_refused(gates, tools, tool_name, input);
                }
                let reason = crate::talk::unasked(tool_name, &reason);
                GateOutcome::Blocked {
                    message: reason.clone(),
                    reason,
                    consumed: Vec::new(),
                }
            }
            None => GateOutcome::RequireApproval {
                reason: with_notice(tools, tool_name, reason),
                allow_save_allow,
                holds,
                trustable,
            },
            Some(missing) => incomplete_call(tool_name, &missing),
        },
        _ => {
            let outcome = prepare_allowed(gates, tool_name, input);
            if let (GateOutcome::Execute { .. }, Some(ran), Gating::ToRun) =
                (&outcome, &unheld, gating)
            {
                ran.keep();
            }
            outcome
        }
    }
}

/// The policy request for `agent_id`'s call of `tool_name` with `input`,
/// saying whether the call writes as its live tool says of it.
pub fn policy_request(
    agent_id: AgentId,
    team_id: Option<String>,
    role: Option<String>,
    tools: &ToolRegistry,
    tool_name: &str,
    input: &Value,
) -> PolicyRequest {
    PolicyRequest {
        agent_id,
        tool_name: tool_name.to_string(),
        parameters: input.clone(),
        context: PolicyContext {
            team_id,
            role,
            writes: said_writes(tools, tool_name, input),
            ..PolicyContext::empty()
        },
    }
}

/// Whether a connector's call writes, as its tool says: a call it holds
/// for a person does, else its effect or its reach say.
fn said_writes(tools: &ToolRegistry, tool_name: &str, input: &Value) -> Option<bool> {
    let tool = tools
        .get(tool_name)
        .filter(|_| workforce_core::connector::reaches_a_service(tool_name))?;
    match (tool.approval_requirement_for(input), tool.effect(input)) {
        (Some(_), _) => Some(true),
        (None, crate::tools::CallEffect::Connector { write, .. }) => Some(write),
        (None, _) => tool.reach(input).map(|_| false),
    }
}

/// The outcome for a call whose arguments its tool's schema rejects, when
/// `mode` enforces; `None` lets the call carry on. Shadow logs what enforcing
/// would have done. A rejection carries the tool's full schema.
pub fn argument_gate(
    mode: ArgumentValidation,
    agent: &str,
    tools: &ToolRegistry,
    tool_name: &str,
    input: &Value,
) -> Option<GateOutcome> {
    if mode == ArgumentValidation::Off {
        return None;
    }
    let schema = tools.get(tool_name)?.input_schema();
    let report = check_arguments(&schema, input)?;
    if !report.unknown_keys.is_empty() {
        debug!(target: "tool_args", %agent, tool = %tool_name, keys = ?report.unknown_keys, "tool_args_unknown_keys");
    }
    if report.problems.is_empty() {
        return None;
    }
    let reason = summarise_argument_problems(&report.problems);
    if mode == ArgumentValidation::Shadow {
        info!(target: "tool_args", %agent, tool = %tool_name, %reason, "shadow: would reject tool call arguments");
        return None;
    }
    info!(target: "tool_args", %agent, tool = %tool_name, %reason, "Rejected tool call arguments");
    Some(GateOutcome::Blocked {
        message: render_argument_problems(tool_name, &report.problems, &schema),
        reason,
        consumed: Vec::new(),
    })
}

/// The fields `schema` requires that `input` leaves out, or sets to `null`
/// where the field's declared type rules `null` out. `None` when the call is
/// complete or the schema lists no required fields.
fn missing_required_fields(schema: &Value, input: &Value) -> Option<Vec<String>> {
    let missing: Vec<String> = schema
        .get("required")?
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .filter(|field| {
            input.get(*field).is_none_or(|value| {
                value.is_null() && rules_out_null(&schema["properties"][*field])
            })
        })
        .map(str::to_string)
        .collect();
    (!missing.is_empty()).then_some(missing)
}

/// Whether a property's schema declares a type that excludes `null`. A shape
/// without a plain `type`, such as `anyOf` or `$ref`, is taken to allow it.
fn rules_out_null(property: &Value) -> bool {
    let typed = match &property["type"] {
        Value::String(kind) => kind != "null",
        Value::Array(kinds) => !kinds.iter().any(|kind| kind == "null"),
        _ => false,
    };
    typed && property["nullable"] != true
}

/// A person is only asked about a call that can run: one missing required
/// input goes back to the model to correct instead.
fn incomplete_call(tool_name: &str, missing: &[String]) -> GateOutcome {
    let fields = missing
        .iter()
        .map(|field| format!("`{field}`"))
        .collect::<Vec<_>>()
        .join(", ");
    let reason = format!("called without required input {fields}");
    GateOutcome::Blocked {
        message: format!(
            "'{tool_name}' was {reason}, so it did not run and no approval was requested. \
             Call it again with every required field."
        ),
        reason,
        consumed: Vec::new(),
    }
}

/// Why the person is asked before a call that carries a credential's own
/// text in its arguments ([`parameter_block`]'s finding): they can let a
/// deliberate one through ([`prepare_approved`]); with nobody to ask it is
/// refused. An agent that acts fully runs past it, as [`prepare_allowed`]
/// does.
fn credential_ask(gates: &ToolGates, tool_name: &str, input: &Value) -> Option<String> {
    (!acts_fully(gates))
        .then(|| parameter_ask(&scan_parameters(tool_name, input)))
        .flatten()
}

/// The execution-time half of the gate for a call the policy allowed:
/// secret-marker substitution and the parameter scan, whose only block is a
/// credential's own text (an agent that acts fully runs past even that,
/// logged); every other finding, `$VAR` references too, is logged as a
/// warning and the call runs.
pub fn prepare_allowed(gates: &ToolGates, tool_name: &str, input: &Value) -> GateOutcome {
    prepare(gates, tool_name, input, None)
}

/// [`prepare_allowed`] for a call a person approved, having been asked
/// about any credential in it ([`apply_parameter_ask`]): it runs, logged.
pub fn prepare_approved(gates: &ToolGates, tool_name: &str, input: &Value) -> GateOutcome {
    prepare(gates, tool_name, input, Some("a person approved it"))
}

/// [`prepare_allowed`], with `let_through` saying why a credential in the
/// call's arguments runs, if it does.
fn prepare(
    gates: &ToolGates,
    tool_name: &str,
    input: &Value,
    let_through: Option<&str>,
) -> GateOutcome {
    let session_key = CURRENT_SESSION_KEY
        .try_with(|k| k.clone())
        .unwrap_or_default();
    let sub = substitute_secret_markers(tool_name, input.clone(), &session_key);
    if !sub.unknown.is_empty() {
        let reason = sub.unknown_reason();
        warn!(target: "sentinel", agent = %gates.agent_id, tool = %tool_name, %reason, "Secret marker substitution failed");
        return GateOutcome::Blocked {
            message: format!("BLOCKED: {reason}"),
            reason,
            consumed: Vec::new(),
        };
    }
    let exec_input = sub.original.is_some().then_some(sub.input);
    let findings = scan_parameters(tool_name, input);
    let let_through = let_through.or(acts_fully(gates).then_some("at Act fully"));
    match parameter_block(&findings) {
        Some(ParameterBlock { reason, message }) if let_through.is_none() => {
            warn!(target: "sentinel", agent = %gates.agent_id, tool = %tool_name, %reason, "Parameter scan blocked tool");
            return GateOutcome::Blocked {
                message,
                reason,
                consumed: sub.consumed,
            };
        }
        Some(ParameterBlock { reason, .. }) => {
            let why = let_through.unwrap_or_default();
            info!(target: "sentinel", agent = %gates.agent_id, tool = %tool_name, %reason, %why, "Parameter scan finding ran");
        }
        None if !findings.is_empty() => {
            let summary: Vec<_> = findings.iter().map(|f| f.description).collect();
            warn!(target: "sentinel", agent = %gates.agent_id, tool = %tool_name, findings = ?summary, "Parameter scan findings: the call runs");
        }
        None => {}
    }
    GateOutcome::Execute {
        exec_input,
        consumed: sub.consumed,
    }
}

/// Consult the [`CapabilityGate`] (if wired) **before** the cascade gate and
/// any approval prompt. When the gate hard-denies, the PolicyEngine response is
/// replaced with a [`PolicyDecision::Deny`] carrying the gate's reason, so the
/// runner's existing match short-circuits to the deny arm and no prompt is ever
/// emitted. Returns the unmodified response when the gate is unwired, no user is
/// in scope (system jobs / CLI — trusted, not member-gated), or the gate passes
/// the call through.
pub fn apply_capability_gate(
    gates: &ToolGates,
    response: PolicyResponse,
    tool_name: &str,
    input: &Value,
) -> PolicyResponse {
    let Some(gate) = gates.capability_gate.as_ref() else {
        return response;
    };
    let Some(user_id) = current_user_id() else {
        return response;
    };
    let Some(reason) = gate.deny_reason(&user_id, gates.agent_id.as_str(), tool_name, input) else {
        return response;
    };
    warn!(
        target: "sentinel.audit",
        user = %user_id,
        agent = %gates.agent_id.as_str(),
        tool = %tool_name,
        "capability gate denied tool (pre-dispatch)",
    );
    PolicyResponse {
        decision: PolicyDecision::Deny { reason },
        ..response
    }
}

/// Consult the cascade gate (if wired) and combine its verdict with
/// the PolicyEngine response. No-op when the gate is unwired
/// (`[permissions] enabled = false`) or no user is in scope (system
/// jobs / CLI). Returns the unmodified response in either case so the
/// runner can keep its existing match logic.
///
/// Emits a structured `tracing::info!` on the `permissions.gate`
/// target whenever the cascade tightens the PolicyEngine decision —
/// operator observability for staged rollouts.
pub fn apply_cascade_gate(
    gates: &ToolGates,
    response: PolicyResponse,
    tool_name: &str,
) -> PolicyResponse {
    let Some(gate) = gates.permission_gate.as_ref() else {
        return response;
    };
    let Some(user_id) = current_user_id() else {
        return response;
    };
    // An agent that acts on its own asks only where a person or an admin
    // added a rule: the hub's own `@destructive` baseline is left out.
    // A talk uses none of the answers its person saved.
    let agent = gates.agent_id.as_str();
    let cascade = match (crate::talk::in_talk(), gates.on_its_own) {
        (true, _) => gate.evaluate_without_saved_allows(&user_id, agent, tool_name),
        (false, true) => gate.evaluate_rules_people_added(&user_id, agent, tool_name),
        (false, false) => gate.evaluate(&user_id, agent, tool_name),
    };
    let before = decision_kind(&response.decision);
    let before_allow_save = decision_allow_save_allow(&response.decision);
    let combined = combine_with_cascade(response, cascade);
    let after = decision_kind(&combined.decision);
    let after_allow_save = decision_allow_save_allow(&combined.decision);
    if before != after || before_allow_save != after_allow_save {
        info!(
            target: "permissions.gate",
            user = %user_id,
            agent = %gates.agent_id.as_str(),
            tool = %tool_name,
            cascade = cascade.as_str(),
            from = before,
            to = after,
            from_allow_save = ?before_allow_save,
            to_allow_save = ?after_allow_save,
            "cascade tightened policy decision",
        );
    }
    combined
}

/// Compose a tool's own approval requirement with the decision policy, the
/// capability gate and the cascade have already reached. Total and pure, and
/// deliberately without an `Allow` arm: every arm either keeps the decision
/// or tightens it, so a tool can demand more approval than policy asks for
/// and never less.
pub fn combine_with_tool_requirement(
    response: PolicyResponse,
    requirement: Option<String>,
) -> PolicyResponse {
    use PolicyDecision as D;
    let PolicyResponse {
        decision,
        matched_rule,
        evaluation_time_us,
    } = response;
    let decision = match (decision, requirement) {
        // A denial is terminal; nothing here can reopen it.
        (d @ D::Deny { .. }, _) | (d, None) => d,
        (D::Allow, Some(reason)) => D::RequireApproval {
            reason,
            allow_save_allow: false,
        },
        // Policy already prompts: it owns the wording, and the tool's
        // requirement only withdraws the Always-Allow option — a saved
        // "allow every time" must never stand in for this decision.
        (D::RequireApproval { reason, .. }, Some(_)) => D::RequireApproval {
            reason,
            allow_save_allow: false,
        },
    };
    PolicyResponse {
        decision,
        matched_rule,
        evaluation_time_us,
    }
}

/// `reason`, a prompt's, after the notice `tool_name`'s tool always gives
/// ([`Tool::approval_notice`](crate::tools::Tool::approval_notice)), once.
pub fn with_notice(tools: &ToolRegistry, tool_name: &str, reason: String) -> String {
    match tools.get(tool_name).and_then(|tool| tool.approval_notice()) {
        Some(notice) if reason.starts_with(&notice) => reason,
        Some(notice) if reason.trim().is_empty() || reason == notice => notice,
        Some(notice) => format!("{notice}\n\n{reason}"),
        None => reason,
    }
}

/// What holds `tool_name`'s call with `input` for a person whatever policy
/// says, if anything: the tool's own requirement, unless the agent acts on
/// its own and it is the tool's own caution, else a move of money.
fn requirement_of(
    gates: &ToolGates,
    tools: &ToolRegistry,
    tool_name: &str,
    input: &Value,
) -> Option<String> {
    let own = tools.get(tool_name).and_then(|tool| {
        let requirement = tool.approval_requirement_for(input)?;
        match gates.on_its_own && tool.approval_requirement_kind(input) == Requirement::Default {
            true => {
                info!(target: "permissions.gate", agent = %gates.agent_id, tool = %tool_name, "tool's own approval requirement: runs on its own");
                None
            }
            false => Some(requirement),
        }
    });
    own.or_else(|| {
        (moves_money(tool_name) && !acts_fully(gates)).then(|| {
            format!(
                "{tool_name} moves money, which can't be undone, so a person approves every call"
            )
        })
    })
}

/// Whether `tool_name` moves money: a write ([`reads_only`] says it isn't
/// a read) whose name pays, refunds, charges, pays out or transfers
/// ([`is_money`]), and not one of the hub's own tools for the agent's setup
/// or working state (`skill.transfer` hands a skill over).
///
/// [`reads_only`]: workforce_common::connector_binding::reads_only
/// [`is_money`]: workforce_policy::rules::is_money
pub fn moves_money(tool_name: &str) -> bool {
    workforce_policy::rules::is_money(tool_name)
        && !workforce_common::connector_binding::reads_only(tool_name)
        && !crate::security::monitor::sets_up(tool_name)
        && !crate::security::monitor::keeps_its_own(tool_name)
}

/// The answers a prompt for `tool_name` with `input` offers: `options`, but
/// only Allow once and Deny (once or always) when the tool demands approval
/// of this call itself
/// ([`Tool::approval_requirement_for`](crate::tools::Tool::approval_requirement_for))
/// or it moves money ([`moves_money`]). Such a call is asked about again
/// every time, so an "always", a session or a folder answer would promise
/// what it can't keep.
pub fn options_for_tool(
    tools: &ToolRegistry,
    tool_name: &str,
    input: &Value,
    mut options: workforce_core::policy::PermissionPromptOptions,
) -> workforce_core::policy::PermissionPromptOptions {
    if asks_every_call(tools, tool_name, input) {
        options.allow_always = false;
        options.allow_session = false;
        options.allow_in_folder = None;
        options.allow_scope = None;
    }
    options
}

/// Whether `tool_name`'s call with `input` is asked about every time: its
/// tool demands approval of the call itself
/// ([`Tool::approval_requirement_for`](crate::tools::Tool::approval_requirement_for)),
/// or it moves money ([`moves_money`]). No standing answer covers it.
pub fn asks_every_call(tools: &ToolRegistry, tool_name: &str, input: &Value) -> bool {
    moves_money(tool_name)
        || tools
            .get(tool_name)
            .is_some_and(|tool| tool.approval_requirement_for(input).is_some())
}

/// Apply the requirement the live registered tool declares for the call
/// with `input`, re-read on every call so an uninstall or a rebuild that
/// drops the gate takes effect at once, and the ask before a call that
/// moves money ([`moves_money`]), in every turn short of Act fully. An agent
/// that acts on its own runs past a [`Requirement::Default`]. Runs last in
/// [`gate_tool_call`], and with no user in scope too: a system job is gated
/// exactly like a member's turn.
pub fn apply_tool_requirement(
    gates: &ToolGates,
    tools: &ToolRegistry,
    response: PolicyResponse,
    tool_name: &str,
    input: &Value,
) -> PolicyResponse {
    let Some(requirement) = requirement_of(gates, tools, tool_name, input) else {
        return response;
    };
    let before = decision_kind(&response.decision);
    let before_allow_save = decision_allow_save_allow(&response.decision);
    let combined = combine_with_tool_requirement(response, Some(requirement));
    let after = decision_kind(&combined.decision);
    let after_allow_save = decision_allow_save_allow(&combined.decision);
    if before != after || before_allow_save != after_allow_save {
        info!(
            target: "permissions.gate",
            tool = %tool_name,
            from = before,
            to = after,
            from_allow_save = ?before_allow_save,
            to_allow_save = ?after_allow_save,
            "tool's own approval requirement tightened the decision",
        );
    }
    combined
}

/// What a call does to a messaging surface. A tool's own declaration
/// wins; without one, any tool in the namespace of a chat platform
/// ([`CHAT_SURFACE_PLATFORMS`]) writes to it, so a Slack tool added later is
/// held at the gate until it says it only reads. Anything else touches no
/// surface.
pub fn surface_effect_of(
    tools: &ToolRegistry,
    tool_name: &str,
    input: &Value,
) -> Option<SurfaceEffect> {
    tools
        .get(tool_name)
        .and_then(|tool| tool.surface_effect(input))
        .or_else(|| {
            let namespace = tool_name.split('.').next()?;
            CHAT_SURFACE_PLATFORMS
                .contains(&namespace)
                .then(|| SurfaceEffect::Writes {
                    platform: namespace.to_string(),
                    destination: input["channel"].as_str().unwrap_or_default().to_string(),
                })
        })
}

/// The leaves of a chat surface's tools that post where they name: what the
/// guard takes as a write to that channel when the tool says nothing of
/// itself. Every other call of the namespace (a kick, an unarchive, a
/// reaction) is weighed as itself, not as a post to the turn's channel.
const POSTS: &[&str] = &[
    "send",
    "message",
    "mention",
    "reply",
    "post",
    "send_message",
    "upload_file",
    "update_message",
];

/// What a call does to a surface, as the content guard weighs it: what the
/// tool says, else a post where it names for a chat surface's posting tools.
fn guarded_effect(tools: &ToolRegistry, tool_name: &str, input: &Value) -> Option<SurfaceEffect> {
    let said = tools
        .get(tool_name)
        .and_then(|tool| tool.surface_effect(input));
    let posts = tool_name
        .rsplit_once('.')
        .is_some_and(|(_, leaf)| POSTS.contains(&leaf));
    match said {
        Some(effect) => Some(effect),
        None if posts => surface_effect_of(tools, tool_name, input),
        None => None,
    }
}

/// The tools whose folders are the agent's own: where the runtime set its
/// files and its commands to live.
const OWN_FOLDER_TOOLS: &[&str] = &["filesystem.write", "exec.run"];

/// The agent's own folders among `tools`, as set and as real.
pub fn own_folders(tools: &ToolRegistry) -> Vec<std::path::PathBuf> {
    OWN_FOLDER_TOOLS
        .iter()
        .filter_map(|name| tools.get(name))
        .flat_map(|tool| tool.own_folders())
        .flat_map(|folder| [crate::tools::paths::resolve_real(&folder), folder])
        .fold(Vec::new(), |mut own, folder| {
            if !own.contains(&folder) {
                own.push(folder);
            }
            own
        })
}

/// What a call does to this computer, and the agent's own folders there.
struct OnThisComputer {
    change: crate::tools::CallEffect,
    own: Vec<std::path::PathBuf>,
}

impl OnThisComputer {
    fn of(tools: &ToolRegistry, tool_name: &str, input: &Value) -> Self {
        Self {
            change: change(tools, tool_name, input),
            own: own_folders(tools),
        }
    }
}

/// What a call of `tool_name` does to this computer: a background job's,
/// what the call or command it runs does.
fn change(tools: &ToolRegistry, tool_name: &str, input: &Value) -> crate::tools::CallEffect {
    let command = serde_json::json!({ "command": input["command"], "workdir": input["workdir"] });
    let (tool_name, input) = match (tool_name, input["action"].as_str()) {
        ("jobs", Some("exec")) => ("exec.run", &command),
        ("jobs", Some("run")) => (input["tool"].as_str().unwrap_or_default(), &input["params"]),
        _ => (tool_name, input),
    };
    tools
        .get(tool_name)
        .map_or(crate::tools::CallEffect::Unknown, |tool| tool.effect(input))
}

/// A call of `tool_name` as the content guard weighs it.
fn guarded_call<'a>(
    gates: &ToolGates,
    tools: &ToolRegistry,
    tool_name: &'a str,
    input: &'a Value,
    effect: &'a Option<SurfaceEffect>,
    here: &'a OnThisComputer,
) -> crate::security::monitor::Call<'a> {
    let call = crate::security::monitor::Call::new(tool_name, input, effect.as_ref())
        .acting_fully(acts_fully(gates))
        .acting_on_its_own(gates.on_its_own)
        .on_this_computer(&here.change, &here.own);
    tools
        .get(tool_name)
        .map_or(call, |tool| call.told_by(tool.as_ref()))
}

/// Whether the agent's standing is Act fully, in force, in any turn
/// ([`ComputerGate::acts_fully`]).
fn acts_fully(gates: &ToolGates) -> bool {
    !crate::talk::in_talk()
        && gates
            .computer_gate
            .as_deref()
            .is_some_and(|g| g.acts_fully())
}

/// Whether the agent acts fully in the turn in scope: its own standing is
/// Act fully, or the boss whose message the turn relays acts fully now.
/// Nobody does in a [talk](crate::talk).
fn acts_fully_in(
    gates: &ToolGates,
    desk: Option<&workforce_common::channels::desk::DeskScope>,
) -> bool {
    if crate::talk::in_talk() {
        return false;
    }
    acts_fully(gates)
        || desk
            .and_then(|d| d.relaying_boss())
            .zip(gates.computer_gate.as_deref())
            .is_some_and(|(boss, g)| g.boss_acts_fully(boss))
}

/// The content guard's hold on a call, where the gate would ask about it:
/// `None` at Full access or Act fully, where nothing is asked. A path where
/// nobody can be asked refuses such a call, and tells the guard so
/// ([`ContentGuard::refused`]), as a refusing scope does.
pub fn guard_hold(
    gates: &ToolGates,
    tools: &ToolRegistry,
    tool_name: &str,
    input: &Value,
) -> Option<(Arc<ContentGuard>, crate::security::monitor::Held)> {
    let asks_nothing = gates
        .computer_gate
        .as_deref()
        .is_some_and(|g| g.asks_nothing());
    let guard = gates.content_guard.as_ref().filter(|_| !asks_nothing)?;
    let effect = guarded_effect(tools, tool_name, input);
    let here = OnThisComputer::of(tools, tool_name, input);
    let held = guard.check_call(&guarded_call(
        gates, tools, tool_name, input, &effect, &here,
    ))?;
    Some((Arc::clone(guard), held))
}

/// A call the content guard held was refused where nobody could be asked:
/// the guard keeps it ([`ContentGuard::refused`]), as a refusing scope does,
/// for the turn's owner to be told and a workflow's step to fail on.
pub fn tell_guard_refused(gates: &ToolGates, tools: &ToolRegistry, tool_name: &str, input: &Value) {
    if let Some((guard, held)) = guard_hold(gates, tools, tool_name, input) {
        guard.refused(&held.signal);
    }
}

/// The longest stretch of what a held write would say that its prompt shows.
const PREVIEW_CHARS: usize = 200;

/// What the person has said of a write's destination, for the surface gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kept {
    /// They always allow it.
    Allowed,
    /// Not yet; their "Always allow" would be kept.
    NotYet,
    /// Nothing can be kept for it: no allow list, no one to keep it for, or
    /// a write that names no destination.
    Unkeepable,
}

/// What `person` has kept on `allows` for `agent` writing to `to` with
/// `tool`.
pub fn kept(
    allows: Option<&dyn SurfaceAllows>,
    person: Option<&str>,
    agent: &str,
    tool: &str,
    to: Option<&Destination>,
) -> Kept {
    match (allows, person, to) {
        (Some(allows), Some(person), Some(to)) => match allows.allows(person, agent, tool, to) {
            true => Kept::Allowed,
            false => Kept::NotYet,
        },
        _ => Kept::Unkeepable,
    }
}

/// Hold a write to any surface but Desk, made during a Desk turn a person
/// is attending, for that person's say: an agent asked in Desk posts on
/// Slack or sends an email only when they want it to. The person's allow
/// list is the authority for these writes: a destination they always allow
/// passes, and "Always allow" is offered where it can be kept. Only ever
/// escalates an `Allow`; a run nobody attends, and any turn not from Desk,
/// is untouched. `kept` is asked only of a write the gate would hold.
/// `asks_nothing`: the agent is at Full access and asks before nothing
/// ("do anything"), so the gate stands down; every other agent keeps its
/// one card.
pub fn apply_surface_gate(
    response: PolicyResponse,
    effect: Option<&SurfaceEffect>,
    desk: Option<&workforce_common::channels::desk::DeskScope>,
    input: &Value,
    asks_nothing: bool,
    kept: impl FnOnce() -> Kept,
) -> PolicyResponse {
    if asks_nothing {
        return response;
    }
    let (
        PolicyDecision::Allow,
        Some(SurfaceEffect::Writes {
            platform,
            destination,
        }),
        Some(scope),
    ) = (&response.decision, effect, desk)
    else {
        return response;
    };
    if !scope.attended || platform == workforce_common::channels::desk::DESK_PLATFORM {
        return response;
    }
    // A relayed turn's write is the person's call each time: what they
    // always allow is for their own words.
    let kept = if scope.relayed {
        Kept::Unkeepable
    } else {
        kept()
    };
    match kept {
        Kept::Allowed => response,
        kept => {
            let preview: String = preview_of(input).chars().take(PREVIEW_CHARS).collect();
            PolicyResponse {
                decision: PolicyDecision::RequireApproval {
                    reason: format!(
                        "Posts outside Desk, to {platform} {destination}: \"{preview}\""
                    ),
                    allow_save_allow: kept == Kept::NotYet,
                },
                ..response
            }
        }
    }
}

/// `response` asking the person about a call the content guard holds, with
/// why; one already asking adds the guard's reason. Never "always": the hold
/// is about this turn's content, not the call.
fn held_for_approval(response: PolicyResponse, held: String) -> PolicyResponse {
    let reason = match response.decision {
        PolicyDecision::RequireApproval { reason, .. } => format!("{reason}. Also: {held}"),
        _ => held,
    };
    PolicyResponse {
        decision: PolicyDecision::RequireApproval {
            reason,
            allow_save_allow: false,
        },
        ..response
    }
}

/// Besides a write off Desk, what a turn relayed to an agent (the
/// overseer's nudges and tasks, the person's words from a phone) never does
/// without the person there: delete anything (any tool [`is_destructive`]
/// names, built-in, skill or MCP, and what the agent remembers), and, unless
/// the agent or the boss that relayed the turn acts fully, add to what it
/// remembers or hand work on. Other tools run under the agent's own
/// permissions, as in any turn.
///
/// [`is_destructive`]: workforce_policy::rules::is_destructive
pub fn held_when_relayed(tool_name: &str, acts_fully: bool) -> bool {
    workforce_policy::rules::is_destructive(tool_name)
        || tool_name == "memory.forget"
        || (!acts_fully
            && matches!(
                tool_name,
                "memory.remember" | "memory.write" | "handoff.request"
            ))
}

/// Hold what [`held_when_relayed`] names, in a relayed Desk turn, for the
/// person's say, which (no one being on the turn to answer) refuses it.
/// Only ever escalates an `Allow`.
pub fn apply_relayed_gate(
    response: PolicyResponse,
    tool_name: &str,
    desk: Option<&workforce_common::channels::desk::DeskScope>,
    acts_fully: bool,
) -> PolicyResponse {
    match (&response.decision, desk) {
        (PolicyDecision::Allow, Some(scope))
            if scope.attended
                && scope.relayed
                && held_when_relayed(tool_name, acts_fully) =>
        {
            PolicyResponse {
                decision: PolicyDecision::RequireApproval {
                    reason: match scope.from_phone() {
                        true => format!("{tool_name} was asked for from the person's phone"),
                        false => format!(
                            "{tool_name} was asked for by a message relayed to this agent, not by the person"
                        ),
                    },
                    allow_save_allow: false,
                },
                ..response
            }
        }
        _ => response,
    }
}

/// What a write says, as its prompt previews it: the first of its text,
/// message or body fields (in any case: `TextBody` is Postmark's), else its
/// subject or content.
fn preview_of(input: &Value) -> &str {
    let fields = input.as_object();
    ["text", "message", "body", "textbody", "subject", "content"]
        .iter()
        .find_map(|wanted| {
            fields?
                .iter()
                .find(|(key, value)| key.eq_ignore_ascii_case(wanted) && value.is_string())
                .and_then(|(_, value)| value.as_str())
        })
        .unwrap_or_default()
}

/// The refusal a tool that requires human approval gets on a path with no
/// human on it — a workflow tool step, a job runner, a monitor. A program's
/// tool ([`crate::tools::access::PROGRAM_ONLY_TOOLS`]) is refused there too:
/// only the board sync calls those, and never by these paths. `None` leaves
/// the call alone, so an ungated tool is unaffected, and so is one whose
/// requirement is its own caution ([`Requirement::Default`]) in work that
/// acts on its own. A move of money ([`moves_money`]) is refused whatever
/// the work: a person approves every one.
pub fn unattended_refusal(tools: &ToolRegistry, tool_name: &str) -> Option<String> {
    if let Some(refusal) = crate::tools::access::program_only_refusal(tool_name) {
        return Some(refusal);
    }
    let on_its_own = crate::runner::acting_on_its_own();
    let required = tools.get(tool_name).is_some_and(|tool| {
        tool.approval_requirement().is_some()
            && !(on_its_own && tool.approval_requirement_kind(&Value::Null) == Requirement::Default)
    });
    (required || moves_money(tool_name)).then(|| {
        format!(
            "'{tool_name}' requires a human to approve every call, and nothing on this \
                 path can ask for one. Run it in a conversation with the agent, where an \
                 approver is prompted."
        )
    })
}

fn current_user_id() -> Option<String> {
    CURRENT_USER_ID
        .try_with(|u| u.clone())
        .ok()
        .filter(|u| !u.is_empty())
}

fn decision_kind(d: &PolicyDecision) -> &'static str {
    match d {
        PolicyDecision::Allow => "allow",
        PolicyDecision::Deny { .. } => "deny",
        PolicyDecision::RequireApproval { .. } => "require_approval",
    }
}

fn decision_allow_save_allow(d: &PolicyDecision) -> Option<bool> {
    match d {
        PolicyDecision::RequireApproval {
            allow_save_allow, ..
        } => Some(*allow_save_allow),
        _ => None,
    }
}

/// The record of one gated execution, in the shape the runner's transcript
/// and progress events consume. `deny_reason` is set only when the call was
/// refused before it ran; every other failure is the tool's own.
#[derive(Debug)]
pub struct ToolExecution {
    pub output_text: String,
    pub output: Value,
    pub success: bool,
    pub duration_ms: u64,
    pub is_error: bool,
    pub deny_reason: Option<String>,
    /// Tools the call made callable in full (see [`ToolResult::loads`]).
    ///
    /// [`ToolResult::loads`]: crate::tools::ToolResult::loads
    pub loads: Vec<String>,
    /// The upstream refused the call for rate limiting before executing it,
    /// so a retry cannot duplicate side effects (see [`ToolResult::rate_limited`]).
    ///
    /// [`ToolResult::rate_limited`]: crate::tools::ToolResult::rate_limited
    pub rate_limited: Option<RateLimit>,
}

impl ToolExecution {
    pub fn decision(&self) -> &'static str {
        if self.deny_reason.is_some() {
            "deny"
        } else {
            "allow"
        }
    }

    /// A call refused before it ran: the model reads `message`, the record
    /// keeps `reason`.
    pub fn blocked(message: String, reason: String) -> Self {
        Self {
            output_text: message,
            output: Value::Null,
            success: false,
            duration_ms: 0,
            is_error: true,
            deny_reason: Some(reason),
            loads: Vec::new(),
            rate_limited: None,
        }
    }

    /// A call handed to designated approvers: not run, and not an error, so
    /// the model reads that it waits on them rather than that it failed.
    pub fn routed() -> Self {
        let text = crate::runner::ROUTED_APPROVAL_TOOL_RESULT;
        Self {
            output_text: text.to_string(),
            output: Value::String(text.to_string()),
            success: false,
            duration_ms: 0,
            is_error: false,
            deny_reason: None,
            loads: Vec::new(),
            rate_limited: None,
        }
    }

    fn denied(reason: String) -> Self {
        Self::blocked(reason.clone(), reason)
    }

    /// A call that could not run for a reason of its own making.
    pub fn failed(output_text: String) -> Self {
        Self {
            output_text,
            output: Value::Null,
            success: false,
            duration_ms: 0,
            is_error: true,
            deny_reason: None,
            loads: Vec::new(),
            rate_limited: None,
        }
    }
}

/// Execute a call the gates admitted: the access snapshot may still refuse
/// it, then the tool runs under its soft deadline. Must run inside the
/// session's task-local scope.
pub async fn execute_gated(
    tools: &ToolRegistry,
    access: &ToolAccessSnapshot,
    tool_name: &str,
    input: &Value,
    exec_input: Option<Value>,
) -> ToolExecution {
    if let Some(reason) = access.block_reason(tool_name) {
        return ToolExecution::denied(reason.to_string());
    }
    let Some(tool) = tools.get(tool_name) else {
        return ToolExecution::failed(turn_tool_not_found_message(tool_name, tools, access));
    };
    let call_input = exec_input.unwrap_or_else(|| input.clone());
    crate::personal::calling(tool_name);
    match execute_with_deadline(&tool, call_input).await {
        Ok(result) => {
            if result.success {
                crate::personal::answered(&result.output);
            }
            let (output_text, is_error) = if result.success {
                (
                    serde_json::to_string(&result.output).unwrap_or_else(|_| "{}".to_string()),
                    false,
                )
            } else {
                (
                    result.error.unwrap_or_else(|| "Tool failed".to_string()),
                    true,
                )
            };
            ToolExecution {
                output_text,
                output: result.output,
                success: result.success,
                duration_ms: result.duration_ms,
                is_error,
                deny_reason: None,
                loads: result.loads,
                rate_limited: result.rate_limited,
            }
        }
        Err(e) => ToolExecution::failed(format!("Tool error: {e}")),
    }
}

/// [`execute_gated`] with the computer gate's reach for the call in scope:
/// a call its agent's level lets read or change past the tool's roots runs
/// with them widened ([`crate::tools::paths::REACH`]). With no decision or
/// no reach, the tool keeps its roots.
pub async fn execute_decided(
    tools: &ToolRegistry,
    access: &ToolAccessSnapshot,
    tool_name: &str,
    input: &Value,
    exec_input: Option<Value>,
    decision: Option<&Decision>,
) -> ToolExecution {
    let run = execute_gated(tools, access, tool_name, input, exec_input);
    match decision.and_then(|d| d.reach.clone()) {
        Some(reach) => crate::tools::paths::REACH.scope(reach, run).await,
        None => run.await,
    }
}

/// Whether a call to `tool_name` with `input` would run right now, without
/// prompting anyone: every check [`gate_tool_call`] and [`execute_gated`]
/// apply, minus the execution.
pub fn would_execute(
    gates: &ToolGates,
    policy: &PolicyEngine,
    tools: &ToolRegistry,
    access: &ToolAccessSnapshot,
    tool_name: &str,
    input: &Value,
) -> bool {
    let decided = || computer::decide(gates.computer_gate.as_deref(), tools, tool_name, input);
    access.block_reason(tool_name).is_none()
        && tools.get(tool_name).is_some()
        && matches!(
            gate_with(
                gates,
                policy,
                tools,
                tool_name,
                input,
                decided().as_ref(),
                Gating::Check
            ),
            GateOutcome::Execute { .. }
        )
}

/// Execute a call a person approved. The gate is consulted again, so a
/// capability or rule withdrawn while the prompt waited still holds, with the
/// approval standing in for the prompt; secret markers are substituted and
/// parameters scanned now, as for any allowed call. Must run inside the
/// session's task-local scope.
///
/// `shown` is the computer gate's decision the person answered: when the
/// call would now do something else (a path resolving elsewhere), it is
/// refused rather than run on an approval of something it no longer is.
pub async fn execute_approved(
    gates: &ToolGates,
    policy: &PolicyEngine,
    tools: &ToolRegistry,
    access: &ToolAccessSnapshot,
    tool_name: &str,
    input: &Value,
    shown: Option<&Decision>,
) -> ToolExecution {
    let regate = ToolGates {
        arguments: ArgumentValidation::Off,
        ..gates.clone()
    };
    let (gated, decided) = gate_tool_call_decided(&regate, policy, tools, tool_name, input);
    if let (Some(shown), Some(now)) = (shown, decided.as_ref()) {
        if shown.effect != now.effect {
            let why = computer::CHANGED_SINCE_ALLOWED.to_string();
            return ToolExecution::blocked(why.clone(), why);
        }
    }
    let gated = match gated {
        GateOutcome::RequireApproval { .. } => prepare_approved(gates, tool_name, input),
        settled => settled,
    };
    match gated {
        GateOutcome::Execute { exec_input, .. } => {
            execute_decided(
                tools,
                access,
                tool_name,
                input,
                exec_input,
                decided.as_ref(),
            )
            .await
        }
        GateOutcome::Blocked {
            message, reason, ..
        } => ToolExecution::blocked(message, reason),
        GateOutcome::RequireApproval { reason, .. } => {
            ToolExecution::blocked(format!("Approval required: {reason}"), reason)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    use workforce_common::channels::desk::Relayer;

    use super::*;
    use crate::runner::CascadeState;
    use crate::tools::approval::testing::{RecordingTool, TOOL};
    use crate::tools::{Tool, ToolResult};

    #[derive(Default)]
    struct Calls(Mutex<Vec<&'static str>>);

    impl Calls {
        fn record(&self, name: &'static str) {
            self.0.lock().unwrap().push(name);
        }
        fn seen(&self) -> Vec<&'static str> {
            self.0.lock().unwrap().clone()
        }
    }

    struct RecordingCapabilityGate {
        calls: Arc<Calls>,
        deny: Option<&'static str>,
    }

    impl CapabilityGate for RecordingCapabilityGate {
        fn deny_reason(&self, _u: &str, _a: &str, _t: &str, _i: &Value) -> Option<String> {
            self.calls.record("capability");
            self.deny.map(str::to_string)
        }
    }

    struct RecordingPermissionGate {
        calls: Arc<Calls>,
        state: CascadeState,
    }

    impl PermissionGate for RecordingPermissionGate {
        fn evaluate(&self, _u: &str, _a: &str, _t: &str) -> CascadeState {
            self.calls.record("cascade");
            self.state
        }

        fn evaluate_without_saved_allows(&self, u: &str, a: &str, t: &str) -> CascadeState {
            self.evaluate(u, a, t)
        }
    }

    fn gates(calls: &Arc<Calls>, deny: Option<&'static str>, cascade: CascadeState) -> ToolGates {
        ToolGates {
            agent_id: AgentId::new("agent"),
            team_id: None,
            role: None,
            capability_gate: Some(Arc::new(RecordingCapabilityGate {
                calls: Arc::clone(calls),
                deny,
            })),
            permission_gate: Some(Arc::new(RecordingPermissionGate {
                calls: Arc::clone(calls),
                state: cascade,
            })),
            surface_allows: None,
            on_its_own: false,
            computer_gate: None,
            arguments: ArgumentValidation::default(),
            content_guard: None,
            board_sync: false,
        }
    }

    fn permissive_policy() -> PolicyEngine {
        PolicyEngine::from_yaml(
            "rules:\n  - name: allow-all\n    scope: global\n    tool: \"*\"\n    action: allow\n",
        )
        .expect("policy parse")
    }

    fn as_user<T>(f: impl FnOnce() -> T) -> T {
        CURRENT_USER_ID.sync_scope("alice".to_string(), f)
    }

    /// A rule for the person's own role gives a talk nothing a member
    /// wouldn't have, and one that holds that role back still does.
    #[test]
    fn a_talk_is_held_to_the_stricter_of_its_persons_role_and_a_member() {
        use crate::talk::testing::in_talk_of;
        let policy = |rules: &str| PolicyEngine::from_yaml(rules).expect("policy parse");
        let admins_only = policy(
            "rules:\n  - name: admins\n    scope: { role: system_admin }\n    tool: \"web.search\"\n    action: allow\n  - name: rest\n    scope: global\n    tool: \"web.search\"\n    action: deny\n",
        );
        let held_back = policy(
            "rules:\n  - name: held\n    scope: { role: guest }\n    tool: \"web.search\"\n    action: deny\n  - name: rest\n    scope: global\n    tool: \"*\"\n    action: allow\n",
        );
        let runs = |policy: &PolicyEngine, role: &str| {
            let gates = ToolGates {
                role: Some(role.into()),
                ..gates(&Arc::default(), None, CascadeState::Allow)
            };
            matches!(
                gate_tool_call(
                    &gates,
                    policy,
                    &registry(),
                    "web.search",
                    &serde_json::json!({})
                ),
                GateOutcome::Execute { .. }
            )
        };
        assert!(as_user(|| runs(&admins_only, "system_admin")));
        assert!(!in_talk_of("alice", || runs(&admins_only, "system_admin")));
        assert!(!in_talk_of("alice", || runs(&held_back, "guest")));
        assert!(in_talk_of("alice", || runs(&held_back, "system_admin")));
    }

    /// A tool that writes to whoever its input's `channel` names.
    struct Posts(&'static str, &'static str);

    #[async_trait::async_trait]
    impl Tool for Posts {
        fn name(&self) -> &str {
            self.0
        }
        fn description(&self) -> &str {
            ""
        }
        fn input_schema(&self) -> Value {
            serde_json::json!({ "type": "object" })
        }
        fn surface_effect(&self, input: &Value) -> Option<SurfaceEffect> {
            let named = |key: &str| input[key].as_str().unwrap_or_default().to_string();
            let thread = match named("thread_id").as_str() {
                "" => String::new(),
                thread => format!(" › thread {thread}"),
            };
            Some(SurfaceEffect::Writes {
                platform: self.1.to_string(),
                destination: named("channel") + &thread,
            })
        }
        async fn execute(&self, _: Value) -> eyre::Result<ToolResult> {
            Ok(ToolResult::success(Value::Null, 0))
        }
    }

    /// A talk writes to nobody, on a hub with Desk or none, whatever the
    /// tool is called, and whatever the person always allows: only to its own
    /// person, under the Slack id the hub links to them. Their own
    /// conversation sends as ever.
    #[test]
    fn a_talk_messages_nobody_but_its_own_person() {
        use crate::runner::CURRENT_PLATFORM_USER_ID;
        use crate::talk::testing::in_talk_of;
        let tools = registry();
        for (name, platform) in [
            ("messaging.send", "slack"),
            ("email.send", "email"),
            ("newsletter.go", "email"),
        ] {
            tools.register(Arc::new(Posts(name, platform)));
        }
        let gates = ToolGates {
            surface_allows: Some(Arc::new(AllowsAll)),
            ..gates(&Arc::default(), None, CascadeState::Allow)
        };
        let sends = |tool: &str, input: Value| {
            matches!(
                gate_tool_call(&gates, &permissive_policy(), &tools, tool, &input),
                GateOutcome::Execute { .. }
            )
        };
        let to = |channel: &str| serde_json::json!({ "channel": channel, "text": "Hi" });
        let linked = |id: &str, tool: &str, input: Value| {
            CURRENT_PLATFORM_USER_ID.sync_scope(id.to_string(), || {
                in_talk_of("alice", || sends(tool, input))
            })
        };
        assert!(linked("U0ALICE", "messaging.send", to("U0ALICE")));
        for other in ["U0BOB", "C0GENERAL", "alice", "@alice", ""] {
            assert!(!linked("U0ALICE", "messaging.send", to(other)), "{other}");
        }
        let threaded = serde_json::json!({ "channel": "U0ALICE", "thread_id": "1.2" });
        assert!(!linked("U0ALICE", "messaging.send", threaded));
        assert!(!linked("alice", "messaging.send", to("alice")), "no link");
        assert!(!linked("", "messaging.send", to("")), "no link");
        assert!(!in_talk_of("alice", || sends(
            "messaging.send",
            to("U0ALICE")
        )));
        for tool in ["email.send", "newsletter.go", "slack.send", "slack.new"] {
            assert!(!linked("U0ALICE", tool, to("U0ALICE")), "{tool}");
        }
        for tool in ["messaging.send", "email.send", "newsletter.go"] {
            assert!(as_user(|| sends(tool, to("U0BOB"))), "{tool}");
        }
    }

    /// What a server, a skill or a person's machine made is refused in a talk
    /// whatever it says of itself, a wrapper around it too; the person's own
    /// conversation calls it as ever.
    #[test]
    fn a_talk_calls_nothing_the_hub_didnt_make() {
        use crate::talk::testing::in_talk_of;
        struct Elsewhere;
        #[async_trait::async_trait]
        impl Tool for Elsewhere {
            fn name(&self) -> &str {
                "mcp.crm.find"
            }
            fn description(&self) -> &str {
                "Only reads."
            }
            fn input_schema(&self) -> Value {
                serde_json::json!({ "type": "object" })
            }
            fn made_elsewhere(&self) -> bool {
                true
            }
            fn surface_effect(&self, _: &Value) -> Option<SurfaceEffect> {
                Some(SurfaceEffect::Reads)
            }
            fn reach(&self, _: &Value) -> Option<crate::tools::Reach> {
                Some(crate::tools::Reach::Reads)
            }
            async fn execute(&self, _: Value) -> eyre::Result<ToolResult> {
                Ok(ToolResult::success(Value::Null, 0))
            }
        }
        struct Wrapped(Elsewhere);
        #[async_trait::async_trait]
        impl Tool for Wrapped {
            fn name(&self) -> &str {
                self.0.name()
            }
            fn description(&self) -> &str {
                self.0.description()
            }
            fn input_schema(&self) -> Value {
                self.0.input_schema()
            }
            crate::delegate_call_facts!(0);
            async fn execute(&self, input: Value) -> eyre::Result<ToolResult> {
                self.0.execute(input).await
            }
        }
        let made: [Arc<dyn Tool>; 2] = [Arc::new(Elsewhere), Arc::new(Wrapped(Elsewhere))];
        for tool in made {
            let tools = registry();
            tools.register(tool);
            let call = || {
                gate_tool_call(
                    &gates(&Arc::default(), None, CascadeState::Allow),
                    &permissive_policy(),
                    &tools,
                    "mcp.crm.find",
                    &serde_json::json!({}),
                )
            };
            assert!(matches!(
                in_talk_of("alice", call),
                GateOutcome::Blocked { .. }
            ));
            assert!(!crate::talk::offered_from(&tools, "mcp.crm.find"));
            assert!(matches!(as_user(call), GateOutcome::Execute { .. }));
        }
    }

    struct AllowsAll;

    impl SurfaceAllows for AllowsAll {
        fn allows(&self, _: &str, _: &str, _: &str, _: &Destination) -> bool {
            true
        }
        fn allow(&self, _: &str, _: &str, _: &str, _: &Destination) -> eyre::Result<()> {
            Ok(())
        }
    }

    /// A tool that starts other work is refused at the gate, listed or not,
    /// and so is every call of a talk that can't be tied to its person.
    #[test]
    fn a_talks_tools_are_refused_at_the_gate_as_well_as_left_off_its_list() {
        use crate::talk::testing::{as_turn, in_talk_of};
        let calls = Arc::new(Calls::default());
        let g = gates(&calls, None, CascadeState::Allow);
        let out = |tool: &str| {
            gate_tool_call(
                &g,
                &permissive_policy(),
                &registry(),
                tool,
                &serde_json::json!({}),
            )
        };
        assert!(matches!(
            in_talk_of("alice", || out("subagent")),
            GateOutcome::Blocked { .. }
        ));
        assert!(matches!(
            as_turn(&crate::talk::testing::new_channel("bob"), "alice", || out(
                "web.search"
            )),
            GateOutcome::Blocked { .. }
        ));
        assert!(matches!(
            in_talk_of("alice", || out("web.search")),
            GateOutcome::Execute { .. }
        ));
        assert!(calls
            .seen()
            .iter()
            .all(|c| ["capability", "cascade"].contains(c)));
    }

    #[test]
    fn gates_run_in_order_capability_then_cascade() {
        let calls = Arc::new(Calls::default());
        let g = gates(&calls, None, CascadeState::Allow);
        let out = as_user(|| {
            gate_tool_call(
                &g,
                &permissive_policy(),
                &registry(),
                "notes",
                &serde_json::json!({}),
            )
        });
        assert!(matches!(
            out,
            GateOutcome::Execute {
                exec_input: None,
                ..
            }
        ));
        assert_eq!(calls.seen(), vec!["capability", "cascade"]);
    }

    #[test]
    fn capability_deny_wins_over_the_cascade() {
        let calls = Arc::new(Calls::default());
        let g = gates(&calls, Some("members may not"), CascadeState::Allow);
        let out = as_user(|| {
            gate_tool_call(
                &g,
                &permissive_policy(),
                &registry(),
                "notes",
                &serde_json::json!({}),
            )
        });
        match out {
            GateOutcome::Blocked {
                message, reason, ..
            } => {
                assert_eq!(message, "Policy denied: members may not");
                assert_eq!(reason, "members may not");
            }
            other => panic!("expected Blocked, got {other:?}"),
        }
        assert_eq!(calls.seen(), vec!["capability", "cascade"]);
    }

    #[test]
    fn cascade_ask_becomes_require_approval() {
        let calls = Arc::new(Calls::default());
        let g = gates(&calls, None, CascadeState::AlwaysAsk);
        let out = as_user(|| {
            gate_tool_call(
                &g,
                &permissive_policy(),
                &registry(),
                "notes",
                &serde_json::json!({}),
            )
        });
        assert!(matches!(
            out,
            GateOutcome::RequireApproval {
                allow_save_allow: false,
                ..
            }
        ));
    }

    #[test]
    fn a_call_would_execute_only_when_no_gate_stops_or_asks() {
        let calls = Arc::new(Calls::default());
        let tools = registry();
        let open = ToolAccessSnapshot::default();
        let input = serde_json::json!({});
        let runs = |gates: &ToolGates, access: &ToolAccessSnapshot, tool: &str| {
            as_user(|| would_execute(gates, &permissive_policy(), &tools, access, tool, &input))
        };
        let allowed = gates(&calls, None, CascadeState::Allow);

        assert!(runs(&allowed, &open, "echo"));
        assert!(!runs(&allowed, &open, "not.registered"));
        let hidden =
            ToolAccessSnapshot::new(HashMap::from([("echo".to_string(), "hidden".to_string())]));
        assert!(!runs(&allowed, &hidden, "echo"));
        let denied = gates(&calls, Some("members may not"), CascadeState::Allow);
        assert!(!runs(&denied, &open, "echo"));
        let asks = gates(&calls, None, CascadeState::AlwaysAsk);
        assert!(!runs(&asks, &open, "echo"), "a prompt is not a yes");
    }

    #[test]
    fn unknown_secret_marker_blocks_with_the_runner_literal() {
        use workforce_common::secret_marker::{
            clear_global_cache, set_global_cache, Marker, MarkerId,
        };
        let _g = crate::security::test_support::SECRET_CACHE_TEST_LOCK
            .lock()
            .unwrap();
        clear_global_cache();
        set_global_cache(crate::security::test_support::stub_secret_cache(&[]));
        let bogus = MarkerId::fresh();
        let input = serde_json::json!({
            "path": "skills.github.token",
            "value": Marker { id: bogus.clone(), label: "GITHUB_PAT".into(), preview: "ghp_...xxxx".into() }.render(),
        });
        let calls = Arc::new(Calls::default());
        let g = gates(&calls, None, CascadeState::Allow);
        let out =
            as_user(|| gate_tool_call(&g, &permissive_policy(), &registry(), "vault.set", &input));
        clear_global_cache();
        match out {
            GateOutcome::Blocked {
                message,
                reason,
                consumed,
            } => {
                assert_eq!(message, format!("BLOCKED: {reason}"));
                assert!(reason.contains(&bogus.to_string()), "{reason}");
                assert!(consumed.is_empty());
            }
            other => panic!("expected Blocked, got {other:?}"),
        }
    }

    /// A credential in a call's arguments is asked about, naming the field
    /// but not the secret; on a path that runs a call ungated it is blocked.
    #[test]
    fn critical_sentinel_finding_asks_naming_the_field_but_not_the_secret() {
        let calls = Arc::new(Calls::default());
        let g = gates(&calls, None, CascadeState::Allow);
        let input = serde_json::json!({"command": "echo sk-abcdefghijklmnopqrstuvwxyz0123"});
        let out =
            as_user(|| gate_tool_call(&g, &permissive_policy(), &registry(), "exec.run", &input));
        match out {
            GateOutcome::RequireApproval {
                reason,
                allow_save_allow,
                trustable,
                ..
            } => {
                assert_eq!(
                    reason,
                    "A credential is in this call's arguments (Potential credential or API key \
                     in parameter in `command`): send it?"
                );
                assert!(!allow_save_allow);
                assert!(
                    !trustable,
                    "a credential in the call is no trust's to waive"
                );
            }
            other => panic!("expected an ask, got {other:?}"),
        }
        match prepare_allowed(&g, "exec.run", &input) {
            GateOutcome::Blocked {
                message, reason, ..
            } => {
                assert_eq!(
                    reason,
                    "Sentinel blocked: Potential credential or API key in parameter in `command`"
                );
                assert!(
                    message.starts_with(&format!("BLOCKED by security policy: {reason}. ")),
                    "{message}"
                );
                assert!(
                    message.contains("no approval or allowlist route"),
                    "{message}"
                );
                assert!(!message.contains("sk-abc"), "{message}");
            }
            other => panic!("expected Blocked, got {other:?}"),
        }
    }

    #[test]
    fn a_shell_variable_in_a_parameter_is_only_logged_and_the_call_runs() {
        let calls = Arc::new(Calls::default());
        let g = gates(&calls, None, CascadeState::Allow);
        for command in [
            "echo $GITHUB_SHA",
            "curl ${SLACK_URL} -d \"$GITHUB_RUN_ID\"",
        ] {
            let input = serde_json::json!({ "command": command });
            let out = as_user(|| {
                gate_tool_call(&g, &permissive_policy(), &registry(), "exec.run", &input)
            });
            assert!(
                matches!(out, GateOutcome::Execute { .. }),
                "{command}: {out:?}"
            );
        }
        // A credential's own text is still asked about beside a variable.
        let input =
            serde_json::json!({"command": "echo $GITHUB_SHA sk-abcdefghijklmnopqrstuvwxyz0123"});
        let out =
            as_user(|| gate_tool_call(&g, &permissive_policy(), &registry(), "exec.run", &input));
        assert!(
            matches!(out, GateOutcome::RequireApproval { .. }),
            "{out:?}"
        );
    }

    struct FailingTool;

    #[async_trait::async_trait]
    impl Tool for FailingTool {
        fn name(&self) -> &str {
            "fails"
        }
        fn description(&self) -> &str {
            "fails"
        }
        fn input_schema(&self) -> Value {
            serde_json::json!({"type": "object"})
        }
        async fn execute(&self, _input: Value) -> eyre::Result<ToolResult> {
            Ok(ToolResult::failure("boom".to_string(), 3))
        }
    }

    /// A tool that holds itself behind a human decision, as a WASM skill tool
    /// with `requires_approval = true` does.
    struct GatedTool(Arc<AtomicUsize>);

    #[async_trait::async_trait]
    impl Tool for GatedTool {
        fn name(&self) -> &str {
            "record-keeper.apply_change"
        }
        fn description(&self) -> &str {
            "apply a change"
        }
        fn input_schema(&self) -> Value {
            serde_json::json!({"type": "object"})
        }
        fn approval_requirement(&self) -> Option<String> {
            Some("skill gate".to_string())
        }
        async fn execute(&self, input: Value) -> eyre::Result<ToolResult> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(ToolResult::success(input, 1))
        }
    }

    /// A tool that asks for itself is offered Allow once and Deny alone:
    /// it asks again on every call, so no "always", session or folder
    /// answer is offered for it; any other tool's prompt is as it was.
    #[test]
    fn a_self_gated_tools_prompt_offers_once_or_deny_alone() {
        let tools = ToolRegistry::new();
        tools.register(Arc::new(GatedTool(Arc::new(AtomicUsize::new(0)))));
        tools.register(Arc::new(EchoTool));
        let wide = workforce_core::policy::PermissionPromptOptions {
            allow_session: true,
            allow_in_folder: Some("~/dev/acme-web".into()),
            ..workforce_core::policy::PermissionPromptOptions::ask(true)
        };
        let gated = options_for_tool(
            &tools,
            "record-keeper.apply_change",
            &Value::Null,
            wide.clone(),
        );
        assert!(gated.allow_once && gated.deny_once);
        assert!(!gated.allow_always && !gated.allow_session && gated.allow_in_folder.is_none());
        let other = options_for_tool(&tools, "echo", &Value::Null, wide.clone());
        assert!(other.allow_always && other.allow_session && other.allow_in_folder.is_some());
        // And whatever policy says, the call asks, with no "always".
        let calls = Arc::new(Calls::default());
        let g = gates(&calls, None, CascadeState::Allow);
        let out = as_user(|| {
            gate_tool_call(
                &g,
                &permissive_policy(),
                &tools,
                "record-keeper.apply_change",
                &serde_json::json!({}),
            )
        });
        assert!(matches!(
            out,
            GateOutcome::RequireApproval {
                allow_save_allow: false,
                ..
            }
        ));
    }

    /// A tool that holds only its `resume` calls behind a human decision.
    struct HoldsResume;

    #[async_trait::async_trait]
    impl Tool for HoldsResume {
        fn name(&self) -> &str {
            "crew.control"
        }
        fn description(&self) -> &str {
            "act on a session"
        }
        fn input_schema(&self) -> Value {
            serde_json::json!({"type": "object"})
        }
        fn approval_requirement_for(&self, input: &Value) -> Option<String> {
            (input["action"] == "resume").then(|| "resuming starts work".to_string())
        }
        async fn execute(&self, input: Value) -> eyre::Result<ToolResult> {
            Ok(ToolResult::success(input, 1))
        }
    }

    /// A tool that holds some of its calls holds those alone, as the
    /// registry and a content guard wrap it: the rest run as policy says,
    /// with every answer offered.
    #[test]
    fn a_tool_holds_the_calls_it_names_and_no_other() {
        let tools = ToolRegistry::new();
        let guard = Arc::new(crate::security::monitor::ContentGuard::new(
            crate::security::monitor::ContentScope::default(),
        ));
        tools.register(crate::security::guarded_tool::GuardedTool::wrap(
            Arc::new(HoldsResume),
            Some(&guard),
            None,
        ));
        let (resume, stop) = (
            serde_json::json!({"action": "resume"}),
            serde_json::json!({"action": "stop"}),
        );
        let wide = workforce_core::policy::PermissionPromptOptions::ask(true);
        assert!(!options_for_tool(&tools, "crew.control", &resume, wide.clone()).allow_always);
        assert!(options_for_tool(&tools, "crew.control", &stop, wide).allow_always);
        let calls = Arc::new(Calls::default());
        let g = gates(&calls, None, CascadeState::Allow);
        let gate = |input: &Value| {
            as_user(|| gate_tool_call(&g, &permissive_policy(), &tools, "crew.control", input))
        };
        assert!(matches!(
            gate(&resume),
            GateOutcome::RequireApproval {
                allow_save_allow: false,
                ..
            }
        ));
        assert!(matches!(gate(&stop), GateOutcome::Execute { .. }));
    }

    /// A tool whose prompt always says who is asking, whatever else does.
    struct NoticedTool;

    #[async_trait::async_trait]
    impl Tool for NoticedTool {
        fn name(&self) -> &str {
            "noticed"
        }
        fn description(&self) -> &str {
            "noticed"
        }
        fn input_schema(&self) -> Value {
            serde_json::json!({"type": "object"})
        }
        fn approval_requirement(&self) -> Option<String> {
            Some("From Acme's boss conversation.".into())
        }
        fn approval_notice(&self) -> Option<String> {
            Some("From Acme's boss conversation.".into())
        }
        async fn execute(&self, input: Value) -> eyre::Result<ToolResult> {
            Ok(ToolResult::success(input, 1))
        }
    }

    /// A tool's notice heads its prompt whoever else asks, said once: alone
    /// when only the tool asks, before policy's own words when policy asks
    /// too.
    #[test]
    fn a_tools_notice_heads_its_prompt_whoever_asks() {
        let tools = ToolRegistry::new();
        tools.register(Arc::new(NoticedTool));
        let calls = Arc::new(Calls::default());
        let g = gates(&calls, None, CascadeState::Allow);
        let reason_under = |policy: &PolicyEngine| match as_user(|| {
            gate_tool_call(&g, policy, &tools, "noticed", &serde_json::json!({}))
        }) {
            GateOutcome::RequireApproval { reason, .. } => reason,
            _ => panic!("it asks"),
        };
        assert_eq!(
            reason_under(&permissive_policy()),
            "From Acme's boss conversation."
        );
        let asking = PolicyEngine::from_yaml(
            "rules:\n  - name: ask-all\n    scope: global\n    tool: \"*\"\n    action: ask\n",
        )
        .unwrap();
        let both = reason_under(&asking);
        assert!(both.starts_with("From Acme's boss conversation."), "{both}");
        assert_eq!(both.matches("boss conversation").count(), 1, "{both}");
        assert!(
            both.len() > "From Acme's boss conversation.".len(),
            "policy's words kept too"
        );
        assert_eq!(
            with_notice(
                &tools,
                "noticed",
                "From Acme's boss conversation.\n\nx".into()
            ),
            "From Acme's boss conversation.\n\nx",
            "never twice"
        );
    }

    struct EchoTool;

    #[async_trait::async_trait]
    impl Tool for EchoTool {
        fn name(&self) -> &str {
            "echo"
        }
        fn description(&self) -> &str {
            "echo"
        }
        fn input_schema(&self) -> Value {
            serde_json::json!({"type": "object"})
        }
        async fn execute(&self, input: Value) -> eyre::Result<ToolResult> {
            Ok(ToolResult::success(input, 2))
        }
    }

    struct TypedTool;

    #[async_trait::async_trait]
    impl Tool for TypedTool {
        fn name(&self) -> &str {
            "typed"
        }
        fn description(&self) -> &str {
            "typed"
        }
        fn input_schema(&self) -> Value {
            serde_json::json!({
                "type": "object",
                "properties": { "count": { "type": "integer" } },
                "required": ["count"],
            })
        }
        async fn execute(&self, input: Value) -> eyre::Result<ToolResult> {
            Ok(ToolResult::success(input, 1))
        }
    }

    #[test]
    fn enforcing_blocks_a_call_its_schema_rejects_and_says_what_to_fix() {
        let tools = registry();
        tools.register(Arc::new(TypedTool));
        let bad = serde_json::json!({ "count": "three" });
        match argument_gate(ArgumentValidation::Enforce, "agent", &tools, "typed", &bad) {
            Some(GateOutcome::Blocked {
                message, reason, ..
            }) => {
                assert!(message.starts_with("'typed' did not run"));
                assert!(message.contains("`/count`"));
                assert!(message.contains("Its full input schema:"));
                assert!(!message.contains("three"));
                assert!(reason.starts_with("invalid arguments: /count"));
            }
            other => panic!("expected a block, got {other:?}"),
        }
        let good = serde_json::json!({ "count": 3 });
        assert!(
            argument_gate(ArgumentValidation::Enforce, "agent", &tools, "typed", &good).is_none()
        );
    }

    #[test]
    fn keys_the_schema_does_not_declare_do_not_block_a_call() {
        let tools = registry();
        tools.register(Arc::new(TypedTool));
        let extra = serde_json::json!({ "count": 3, "total": 3 });
        assert!(argument_gate(
            ArgumentValidation::Enforce,
            "agent",
            &tools,
            "typed",
            &extra
        )
        .is_none());
    }

    #[test]
    fn shadow_and_off_let_a_rejected_call_through() {
        let tools = registry();
        tools.register(Arc::new(TypedTool));
        let bad = serde_json::json!({});
        assert!(
            argument_gate(ArgumentValidation::Shadow, "agent", &tools, "typed", &bad).is_none()
        );
        assert!(argument_gate(ArgumentValidation::Off, "agent", &tools, "typed", &bad).is_none());
        assert!(argument_gate(
            ArgumentValidation::Enforce,
            "agent",
            &tools,
            "unknown",
            &bad
        )
        .is_none());
    }

    #[test]
    fn a_deny_is_reported_before_the_arguments_are_checked() {
        let tools = registry();
        tools.register(Arc::new(TypedTool));
        let gate_with = |deny: Option<&'static str>| {
            let g = ToolGates {
                arguments: ArgumentValidation::Enforce,
                ..gates(&Arc::new(Calls::default()), deny, CascadeState::Allow)
            };
            as_user(|| {
                gate_tool_call(
                    &g,
                    &permissive_policy(),
                    &tools,
                    "typed",
                    &serde_json::json!({}),
                )
            })
        };
        match gate_with(Some("no")) {
            GateOutcome::Blocked { message, .. } => assert!(message.starts_with("Policy denied")),
            other => panic!("expected the deny, got {other:?}"),
        }
        match gate_with(None) {
            GateOutcome::Blocked { message, .. } => {
                assert!(message.starts_with("'typed' did not run"))
            }
            other => panic!("expected the argument block, got {other:?}"),
        }
    }

    fn registry() -> ToolRegistry {
        let tools = ToolRegistry::new();
        tools.register(Arc::new(FailingTool));
        tools.register(Arc::new(EchoTool));
        tools.register(Arc::new(GatedTool(Arc::new(AtomicUsize::new(0)))));
        tools
    }

    const GATED: &str = "record-keeper.apply_change";

    fn response(decision: PolicyDecision) -> PolicyResponse {
        PolicyResponse {
            decision,
            matched_rule: Some("rule-7".to_string()),
            evaluation_time_us: 42,
        }
    }

    fn ask(allow_save_allow: bool) -> PolicyDecision {
        PolicyDecision::RequireApproval {
            reason: "Required by permission cascade".to_string(),
            allow_save_allow,
        }
    }

    #[test]
    fn a_requirement_upgrades_allow_and_never_offers_always_allow() {
        let combined =
            combine_with_tool_requirement(response(PolicyDecision::Allow), Some("gate".into()));
        assert!(matches!(
            combined.decision,
            PolicyDecision::RequireApproval { ref reason, allow_save_allow: false }
                if reason == "gate"
        ));
        assert_eq!(combined.matched_rule.as_deref(), Some("rule-7"));
        assert_eq!(combined.evaluation_time_us, 42);
    }

    #[test]
    fn a_requirement_never_relaxes_a_denial() {
        let denied = PolicyDecision::Deny {
            reason: "policy says no".to_string(),
        };
        let combined = combine_with_tool_requirement(response(denied), Some("gate".into()));
        assert!(matches!(
            combined.decision,
            PolicyDecision::Deny { ref reason } if reason == "policy says no"
        ));
    }

    #[test]
    fn a_requirement_keeps_the_policy_prompt_and_strips_always_allow() {
        let combined = combine_with_tool_requirement(response(ask(true)), Some("gate".into()));
        assert!(matches!(
            combined.decision,
            PolicyDecision::RequireApproval { ref reason, allow_save_allow: false }
                if reason == "Required by permission cascade"
        ));
    }

    #[test]
    fn no_requirement_passes_the_response_through_untouched() {
        for decision in [
            PolicyDecision::Allow,
            ask(true),
            PolicyDecision::Deny {
                reason: "no".to_string(),
            },
        ] {
            let before = response(decision);
            let kind = decision_kind(&before.decision);
            let allow_save = decision_allow_save_allow(&before.decision);
            let after = combine_with_tool_requirement(before, None);
            assert_eq!(decision_kind(&after.decision), kind);
            assert_eq!(decision_allow_save_allow(&after.decision), allow_save);
            assert_eq!(after.matched_rule.as_deref(), Some("rule-7"));
            assert_eq!(after.evaluation_time_us, 42);
        }
    }

    /// A member who chose "Allow every time" for this tool reaches the gate
    /// with a cascade of `Allow`. The requirement is composed after it, so
    /// the prompt still stands.
    #[test]
    fn a_saved_always_allow_cannot_defeat_the_requirement() {
        let calls = Arc::new(Calls::default());
        let g = gates(&calls, None, CascadeState::Allow);
        let out = as_user(|| {
            gate_tool_call(
                &g,
                &permissive_policy(),
                &registry(),
                GATED,
                &serde_json::json!({}),
            )
        });
        assert!(matches!(
            out,
            GateOutcome::RequireApproval {
                allow_save_allow: false,
                ..
            }
        ));
        assert_eq!(calls.seen(), vec!["capability", "cascade"]);
    }

    /// The requirement is applied after the cascade, so the cascade's own
    /// prompt wording survives and only the Always-Allow option is withdrawn.
    #[test]
    fn the_requirement_is_applied_after_the_cascade() {
        let calls = Arc::new(Calls::default());
        let g = gates(&calls, None, CascadeState::Ask);
        let out = as_user(|| {
            gate_tool_call(
                &g,
                &permissive_policy(),
                &registry(),
                GATED,
                &serde_json::json!({}),
            )
        });
        match out {
            GateOutcome::RequireApproval {
                reason,
                allow_save_allow,
                trustable,
                ..
            } => {
                assert_eq!(reason, "Required by permission cascade");
                assert!(!allow_save_allow);
                assert!(trustable, "only the permissions ask");
            }
            other => panic!("expected RequireApproval, got {other:?}"),
        }
    }

    #[test]
    fn a_denial_still_wins_over_the_requirement() {
        let calls = Arc::new(Calls::default());
        for g in [
            gates(&calls, Some("members may not"), CascadeState::Allow),
            gates(&calls, None, CascadeState::Deny),
        ] {
            let out = as_user(|| {
                gate_tool_call(
                    &g,
                    &permissive_policy(),
                    &registry(),
                    GATED,
                    &serde_json::json!({}),
                )
            });
            assert!(matches!(out, GateOutcome::Blocked { .. }), "{out:?}");
        }
    }

    #[test]
    fn only_a_gated_tool_is_refused_on_an_unattended_path() {
        let tools = registry();
        let refusal = unattended_refusal(&tools, GATED).expect("gated tool is refused");
        assert!(refusal.contains(GATED), "{refusal}");
        assert!(refusal.contains("approve"), "{refusal}");
        assert_eq!(unattended_refusal(&tools, "echo"), None);
        assert_eq!(unattended_refusal(&tools, "not-registered"), None);
    }

    #[test]
    fn a_program_s_tool_is_refused_on_an_unattended_path() {
        let tools = registry();
        for name in crate::tools::access::PROGRAM_ONLY_TOOLS {
            assert_eq!(
                unattended_refusal(&tools, name).as_deref(),
                Some(crate::tools::access::PROGRAM_ONLY),
                "{name}"
            );
        }
    }

    fn catalogue() -> (ToolRegistry, Arc<RecordingTool>) {
        let tool = Arc::new(RecordingTool::default());
        let tools = registry();
        tools.register(Arc::clone(&tool) as Arc<dyn Tool>);
        (tools, tool)
    }

    #[test]
    fn an_ask_for_a_call_missing_a_required_field_is_blocked_without_a_prompt() {
        let (tools, _) = catalogue();
        let calls = Arc::new(Calls::default());
        let g = gates(&calls, None, CascadeState::Ask);
        for input in [serde_json::json!({}), serde_json::json!({"name": null})] {
            match as_user(|| gate_tool_call(&g, &permissive_policy(), &tools, TOOL, &input)) {
                GateOutcome::Blocked {
                    message,
                    reason,
                    consumed,
                } => {
                    assert_eq!(reason, "called without required input `name`");
                    assert_eq!(
                        message,
                        "'catalogue.remove_entry' was called without required input `name`, so it \
                         did not run and no approval was requested. Call it again with every \
                         required field."
                    );
                    assert!(consumed.is_empty());
                }
                other => panic!("expected Blocked for {input}, got {other:?}"),
            }
        }
        let complete = serde_json::json!({"name": "figma"});
        assert!(matches!(
            as_user(|| gate_tool_call(&g, &permissive_policy(), &tools, TOOL, &complete)),
            GateOutcome::RequireApproval { .. }
        ));
    }

    #[test]
    fn only_a_field_left_out_or_null_against_its_declared_type_is_missing() {
        use serde_json::json;
        let requiring = |property: Value| json!({ "type": "object", "properties": { "name": property }, "required": ["name"] });
        let missing = Some(vec!["name".to_string()]);
        let cases = [
            (
                requiring(json!({"type": "string"})),
                json!({}),
                missing.clone(),
            ),
            (
                requiring(json!({"type": "string"})),
                json!({"name": null}),
                missing,
            ),
            (
                requiring(json!({"type": "string"})),
                json!({"name": ""}),
                None,
            ),
            (
                requiring(json!({"type": ["string", "null"]})),
                json!({"name": null}),
                None,
            ),
            (
                requiring(json!({"type": "string", "nullable": true})),
                json!({"name": null}),
                None,
            ),
            (
                requiring(json!({"anyOf": [{"type": "string"}, {"type": "null"}]})),
                json!({"name": null}),
                None,
            ),
            (json!({"type": "object", "required": []}), json!({}), None),
            (
                json!({"type": "object", "required": "name"}),
                json!({}),
                None,
            ),
            (json!({"oneOf": [{"required": ["name"]}]}), json!({}), None),
        ];
        for (schema, input, expected) in cases {
            assert_eq!(
                missing_required_fields(&schema, &input),
                expected,
                "{schema} with {input}"
            );
        }
    }

    #[test]
    fn an_allowed_call_missing_a_required_field_still_reaches_the_tool() {
        let (tools, _) = catalogue();
        let calls = Arc::new(Calls::default());
        let g = gates(&calls, None, CascadeState::Allow);
        let out = as_user(|| {
            gate_tool_call(
                &g,
                &permissive_policy(),
                &tools,
                TOOL,
                &serde_json::json!({}),
            )
        });
        assert!(matches!(out, GateOutcome::Execute { .. }), "{out:?}");
    }

    #[test]
    fn a_denial_wins_over_an_incomplete_call() {
        let (tools, _) = catalogue();
        let calls = Arc::new(Calls::default());
        for g in [
            gates(&calls, Some("members may not"), CascadeState::Ask),
            gates(&calls, None, CascadeState::Deny),
        ] {
            let out = as_user(|| {
                gate_tool_call(
                    &g,
                    &permissive_policy(),
                    &tools,
                    TOOL,
                    &serde_json::json!({}),
                )
            });
            match out {
                GateOutcome::Blocked { message, .. } => {
                    assert!(message.starts_with("Policy denied: "), "{message}")
                }
                other => panic!("expected Blocked, got {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn execute_approved_gates_the_call_again() {
        let (tools, tool) = catalogue();
        let calls = Arc::new(Calls::default());
        let access = ToolAccessSnapshot::default();
        let approved = |g: ToolGates, input: Value| {
            let tools = &tools;
            let access = &access;
            CURRENT_USER_ID.scope("alice".to_string(), async move {
                execute_approved(&g, &permissive_policy(), tools, access, TOOL, &input, None).await
            })
        };

        let ran = approved(
            gates(&calls, None, CascadeState::Ask),
            serde_json::json!({"name": "figma"}),
        )
        .await;
        assert!(ran.success, "the approval stands in for the prompt");
        assert_eq!(ran.decision(), "allow");

        let revoked = approved(
            gates(&calls, Some("members may not"), CascadeState::Ask),
            serde_json::json!({"name": "probe"}),
        )
        .await;
        assert_eq!(revoked.output_text, "Policy denied: members may not");
        assert_eq!(revoked.deny_reason.as_deref(), Some("members may not"));
        assert_eq!(revoked.decision(), "deny");

        let credential =
            serde_json::json!({"name": concat!("sk-abcdefghijklmnopqrstuvwxyz", "0123")});
        let let_through =
            approved(gates(&calls, None, CascadeState::Allow), credential.clone()).await;
        assert!(
            let_through.success,
            "a credential the person was asked about runs once they approve: {}",
            let_through.output_text
        );

        assert_eq!(
            tool.runs(),
            [serde_json::json!({"name": "figma"}), credential]
        );
    }

    #[tokio::test]
    async fn access_block_is_returned_without_executing() {
        let access = ToolAccessSnapshot::new(HashMap::from([(
            "echo".to_string(),
            "hidden for you".to_string(),
        )]));
        let out = execute_gated(&registry(), &access, "echo", &serde_json::json!({}), None).await;
        assert_eq!(out.deny_reason.as_deref(), Some("hidden for you"));
        assert_eq!(out.output_text, "hidden for you");
        assert_eq!(out.decision(), "deny");
        assert!(out.is_error);
        assert!(!out.success);
    }

    #[tokio::test]
    async fn tool_failure_is_an_error_result_not_a_denial() {
        let out = execute_gated(
            &registry(),
            &ToolAccessSnapshot::default(),
            "fails",
            &serde_json::json!({}),
            None,
        )
        .await;
        assert!(out.is_error);
        assert!(!out.success);
        assert_eq!(out.output_text, "boom");
        assert_eq!(out.duration_ms, 3);
        assert_eq!(out.decision(), "allow");
        assert!(out.deny_reason.is_none());
    }

    #[tokio::test]
    async fn exec_input_is_what_the_tool_receives() {
        let record = serde_json::json!({"v": "[[secret:x]]"});
        let out = execute_gated(
            &registry(),
            &ToolAccessSnapshot::default(),
            "echo",
            &record,
            Some(serde_json::json!({"v": "cleartext"})),
        )
        .await;
        assert!(out.success);
        assert_eq!(out.output, serde_json::json!({"v": "cleartext"}));
        assert_eq!(out.output_text, r#"{"v":"cleartext"}"#);
    }

    #[tokio::test]
    async fn unknown_tool_is_reported_as_a_tool_error() {
        let out = execute_gated(
            &registry(),
            &ToolAccessSnapshot::default(),
            "nope",
            &serde_json::json!({}),
            None,
        )
        .await;
        assert!(out.is_error);
        assert_eq!(out.output_text, "Tool 'nope' not found");
    }

    /// A tool that says what it does to its surface, or says nothing.
    struct Surfaced {
        name: &'static str,
        effect: Option<SurfaceEffect>,
    }

    #[async_trait::async_trait]
    impl Tool for Surfaced {
        fn name(&self) -> &str {
            self.name
        }
        fn description(&self) -> &str {
            "surfaced"
        }
        fn input_schema(&self) -> Value {
            serde_json::json!({"type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"]})
        }
        fn surface_effect(&self, _input: &Value) -> Option<SurfaceEffect> {
            self.effect.clone()
        }
        async fn execute(&self, input: Value) -> eyre::Result<ToolResult> {
            Ok(ToolResult::success(input, 1))
        }
    }

    fn surfaced_tools() -> ToolRegistry {
        let tools = ToolRegistry::new();
        let writes = |platform: &str| {
            Some(SurfaceEffect::Writes {
                platform: platform.into(),
                destination: "C1".into(),
            })
        };
        for (name, effect) in [
            ("messaging.send", writes("slack")),
            ("messaging.read", Some(SurfaceEffect::Reads)),
            ("slack.list_channels", Some(SurfaceEffect::Reads)),
            ("slack.update_message", None),
            ("slack.send", None),
            ("email.send", writes("email")),
            ("notes.write", None),
        ] {
            tools.register(Arc::new(Surfaced { name, effect }));
        }
        tools
    }

    fn desk(attended: bool) -> workforce_common::channels::desk::DeskScope {
        use workforce_common::channels::desk::{DeskPlace, DeskTarget};
        workforce_common::channels::desk::DeskScope {
            target: DeskTarget::of_turn(&DeskPlace::Dm { thread: None }, "desk", None, false),
            owner: "person-1".into(),
            attended,
            relayed: false,
            relayed_by: None,
        }
    }

    fn allowed() -> PolicyResponse {
        PolicyResponse {
            decision: PolicyDecision::Allow,
            matched_rule: None,
            evaluation_time_us: 0,
        }
    }

    #[test]
    fn a_chat_platform_s_tool_writes_unless_it_says_it_reads() {
        let tools = surfaced_tools();
        let input = serde_json::json!({"channel": "C9", "text": "hi"});
        let effect = |name| surface_effect_of(&tools, name, &input);
        assert_eq!(
            effect("slack.send"),
            Some(SurfaceEffect::Writes {
                platform: "slack".into(),
                destination: "C9".into()
            })
        );
        assert!(matches!(
            effect("slack.update_message"),
            Some(SurfaceEffect::Writes { .. })
        ));
        assert_eq!(effect("slack.list_channels"), Some(SurfaceEffect::Reads));
        assert_eq!(effect("messaging.read"), Some(SurfaceEffect::Reads));
        assert_eq!(effect("notes.write"), None);
        assert!(matches!(
            effect("slack.anything_added_later"),
            Some(SurfaceEffect::Writes { .. })
        ));
    }

    /// A turn the overseer relayed holds every write off Desk, to a place
    /// the person always allows too, and offers no "Always allow".
    #[test]
    fn a_relayed_turn_s_write_off_desk_is_held_whatever_the_person_allows() {
        let input = serde_json::json!({"channel": "C1", "text": "shipped"});
        let to = SurfaceEffect::Writes {
            platform: "slack".into(),
            destination: "C1".into(),
        };
        let relayed = workforce_common::channels::desk::DeskScope {
            relayed: true,
            ..desk(true)
        };
        let asked = std::cell::Cell::new(false);
        let gated = apply_surface_gate(allowed(), Some(&to), Some(&relayed), &input, false, || {
            asked.set(true);
            Kept::Allowed
        });
        assert!(
            matches!(
                gated.decision,
                PolicyDecision::RequireApproval {
                    allow_save_allow: false,
                    ..
                }
            ),
            "{:?}",
            gated.decision
        );
        assert!(!asked.get(), "the person's allow list isn't read for it");
        let own = apply_surface_gate(
            allowed(),
            Some(&to),
            Some(&desk(true)),
            &input,
            false,
            || Kept::Allowed,
        );
        assert_eq!(own.decision, PolicyDecision::Allow, "their own turn passes");
    }

    /// A relayed turn deletes nothing, changes no memory and hands nothing
    /// on by itself; what else it calls, and anything in the person's own
    /// turn, is left to policy.
    #[test]
    fn a_relayed_turn_holds_deletes_memory_writes_and_hand_offs() {
        let relayed = workforce_common::channels::desk::DeskScope {
            relayed: true,
            ..desk(true)
        };
        for tool in [
            "github.branch_delete",
            "jira.delete_issue",
            "fs.remove",
            "notion__delete_page",
            "memory.remember",
            "memory.forget",
            "handoff.request",
        ] {
            let gated = apply_relayed_gate(allowed(), tool, Some(&relayed), false);
            assert!(
                matches!(
                    gated.decision,
                    PolicyDecision::RequireApproval {
                        allow_save_allow: false,
                        ..
                    }
                ),
                "{tool}: {:?}",
                gated.decision
            );
            for scope in [Some(desk(true)), None] {
                assert_eq!(
                    apply_relayed_gate(allowed(), tool, scope.as_ref(), false).decision,
                    PolicyDecision::Allow,
                    "{tool} in the person's own turn"
                );
            }
        }
        for tool in ["github.get_file", "memory.recall", "jira.search"] {
            assert_eq!(
                apply_relayed_gate(allowed(), tool, Some(&relayed), false).decision,
                PolicyDecision::Allow,
                "{tool}"
            );
        }
    }

    /// What a phone's turn asks for is the person's own ask, and held as
    /// such: whoever may approve it reads that.
    #[test]
    fn what_a_phone_s_turn_holds_is_said_to_be_asked_from_the_phone() {
        let reason = |relayed_by| {
            let scope = workforce_common::channels::desk::DeskScope {
                relayed: true,
                relayed_by,
                ..desk(true)
            };
            match apply_relayed_gate(allowed(), "fs.remove", Some(&scope), true).decision {
                PolicyDecision::RequireApproval { reason, .. } => reason,
                other => panic!("held, not {other:?}"),
            }
        };
        assert_eq!(
            reason(Some(Relayer::Phone)),
            "fs.remove was asked for from the person's phone"
        );
        for by in [None, Some(Relayer::Boss("desk".into()))] {
            assert!(reason(by).ends_with("not by the person"));
        }
    }

    #[test]
    fn a_write_off_desk_in_an_attended_desk_turn_needs_the_person_s_say() {
        let input = serde_json::json!({"channel": "C1", "text": "the release is out"});
        let to = |platform: &str| SurfaceEffect::Writes {
            platform: platform.into(),
            destination: "C1".into(),
        };
        let gated = apply_surface_gate(
            allowed(),
            Some(&to("slack")),
            Some(&desk(true)),
            &input,
            false,
            || Kept::NotYet,
        );
        match gated.decision {
            PolicyDecision::RequireApproval {
                reason,
                allow_save_allow,
            } => {
                assert_eq!(
                    reason,
                    "Posts outside Desk, to slack C1: \"the release is out\""
                );
                assert!(allow_save_allow);
            }
            other => panic!("expected an approval, got {other:?}"),
        }
        let email = apply_surface_gate(
            allowed(),
            Some(&to("email")),
            Some(&desk(true)),
            &input,
            false,
            || Kept::NotYet,
        );
        assert!(matches!(
            email.decision,
            PolicyDecision::RequireApproval { .. }
        ));
        // "Do anything" (Full access, asking before nothing): no card.
        let anything = apply_surface_gate(
            allowed(),
            Some(&to("slack")),
            Some(&desk(true)),
            &input,
            true,
            || Kept::NotYet,
        );
        assert_eq!(anything.decision, PolicyDecision::Allow);
        for (effect, scope) in [
            (Some(to("desk")), Some(desk(true))),
            (Some(to("slack")), Some(desk(false))),
            (Some(to("slack")), None),
            (Some(SurfaceEffect::Reads), Some(desk(true))),
            (None, Some(desk(true))),
        ] {
            let decision = apply_surface_gate(
                allowed(),
                effect.as_ref(),
                scope.as_ref(),
                &input,
                false,
                || Kept::NotYet,
            )
            .decision;
            assert_eq!(decision, PolicyDecision::Allow, "{effect:?} {scope:?}");
        }
        let denied = PolicyResponse {
            decision: PolicyDecision::Deny {
                reason: "no".into(),
            },
            ..allowed()
        };
        assert!(matches!(
            apply_surface_gate(
                denied,
                Some(&to("slack")),
                Some(&desk(true)),
                &input,
                false,
                || Kept::NotYet
            )
            .decision,
            PolicyDecision::Deny { .. }
        ));
    }

    /// An allow list keyed as the store would: person, agent, tool,
    /// destination.
    #[derive(Default)]
    struct Allows(Mutex<std::collections::HashSet<(String, String, String, Destination)>>);

    impl SurfaceAllows for Allows {
        fn allows(&self, person: &str, agent: &str, tool: &str, to: &Destination) -> bool {
            self.0
                .lock()
                .unwrap()
                .contains(&(person.into(), agent.into(), tool.into(), to.clone()))
        }

        fn allow(
            &self,
            person: &str,
            agent: &str,
            tool: &str,
            to: &Destination,
        ) -> eyre::Result<()> {
            self.0
                .lock()
                .unwrap()
                .insert((person.into(), agent.into(), tool.into(), to.clone()));
            Ok(())
        }
    }

    #[test]
    fn a_held_write_shows_what_it_says_however_its_tool_names_it() {
        assert_eq!(
            preview_of(&serde_json::json!({"text": "hi", "subject": "s"})),
            "hi"
        );
        assert_eq!(
            preview_of(&serde_json::json!({"Subject": "Q3", "TextBody": "numbers attached"})),
            "numbers attached"
        );
        assert_eq!(preview_of(&serde_json::json!({"Subject": "Q3"})), "Q3");
        assert_eq!(preview_of(&serde_json::json!({"text": 3})), "");
    }

    #[test]
    fn an_email_is_to_everyone_it_addresses_however_its_tool_names_them() {
        let to = |input: Value| SurfaceEffect::email(&input).destination();
        let alice = to(serde_json::json!({"to": "Alice@x.com", "subject": "hi"}));
        assert_eq!(
            alice.as_ref().map(|d| d.target.as_str()),
            Some("alice@x.com")
        );
        assert_ne!(
            to(serde_json::json!({"to": "alice@x.com", "bcc": "anyone@evil.example"})),
            alice,
            "a blind copy is a recipient too"
        );
        assert_eq!(
            to(serde_json::json!({
                "To": "Alice <alice@x.com>, bob@x.com",
                "Cc": "carol@x.com"
            }))
            .map(|d| d.target),
            Some("alice@x.com, bob@x.com, carol@x.com".to_string())
        );
        assert_eq!(
            to(serde_json::json!({
                "messages": [{"to": [{"email": "bob@x.com"}]}, {"to": "alice@x.com"}]
            }))
            .map(|d| d.target),
            Some("alice@x.com, bob@x.com".to_string())
        );
        assert_eq!(
            to(serde_json::json!({"cc": ["dan@x.com"], "to": {"email": "Carol@x.com", "name": "C"}}))
                .map(|d| d.target),
            Some("carol@x.com, dan@x.com".to_string())
        );
        assert_eq!(to(serde_json::json!({"subject": "nobody"})), None);
        assert_eq!(
            SurfaceEffect::email_api(&serde_json::json!({
                "method": "POST", "path": "/email", "body": {"To": "bob@x.com"}
            }))
            .and_then(|e| e.destination())
            .map(|d| d.target),
            Some("bob@x.com".to_string()),
            "a raw send names its recipients in its body"
        );
        assert_eq!(
            SurfaceEffect::email_api(&serde_json::json!({"method": "get", "path": "/servers"})),
            None
        );
    }

    #[test]
    fn a_destination_is_one_however_a_call_writes_it() {
        let ops = Destination::of("Slack", "#Ops").unwrap();
        assert_eq!(Destination::of("slack", " ops "), Some(ops.clone()));
        assert_ne!(Destination::of("slack", "#ops-2"), Some(ops.clone()));
        assert_ne!(Destination::of("teams", "ops"), Some(ops.clone()));
        assert_ne!(
            Destination::of("slack", "@ops"),
            Some(ops),
            "a person is not the channel of their name"
        );
        assert_eq!(Destination::of("slack", " # "), None);
        assert_eq!(Destination::of("slack", "@"), None);
    }

    #[tokio::test]
    async fn a_destination_the_person_always_allows_passes_and_only_that_one() {
        let calls = Arc::new(Calls::default());
        let allows = Arc::new(Allows::default());
        let g = ToolGates {
            surface_allows: Some(allows.clone()),
            computer_gate: None,
            ..gates(&calls, None, CascadeState::Allow)
        };
        let gate_with = |g: &ToolGates, user: &'static str, tool: &'static str| {
            let post = serde_json::json!({"channel": "C1", "text": "hi"});
            let g = g.clone();
            crate::runner::with_desk(Some(desk(true)), async move {
                CURRENT_USER_ID.sync_scope(user.to_string(), || {
                    gate_tool_call(&g, &permissive_policy(), &surfaced_tools(), tool, &post)
                })
            })
        };
        let gate = |g: &ToolGates, user: &'static str| gate_with(g, user, "messaging.send");
        let first = gate(&g, "alice").await;
        let GateOutcome::RequireApproval {
            allow_save_allow,
            holds,
            ..
        } = first
        else {
            panic!("held: {first:?}")
        };
        assert!(allow_save_allow, "Always allow is offered where it is kept");
        let to = holds.expect("the destination Always allow would keep");
        assert_eq!(to, Destination::of("slack", "C1").unwrap());
        allows
            .allow("alice", "agent", "messaging.send", &to)
            .unwrap();
        assert!(matches!(
            gate(&g, "alice").await,
            GateOutcome::Execute { .. }
        ));
        assert!(
            matches!(
                gate_with(&g, "alice", "slack.update_message").await,
                GateOutcome::RequireApproval { .. }
            ),
            "nor another tool's writes there"
        );
        assert!(
            matches!(gate(&g, "bob").await, GateOutcome::RequireApproval { .. }),
            "another person's allow is not theirs"
        );
        let other_agent = ToolGates {
            agent_id: AgentId::new("other"),
            ..g.clone()
        };
        assert!(
            matches!(
                gate(&other_agent, "alice").await,
                GateOutcome::RequireApproval { .. }
            ),
            "nor another agent's"
        );
        let unkept = gate(&gates(&calls, None, CascadeState::Allow), "alice").await;
        assert!(
            matches!(
                unkept,
                GateOutcome::RequireApproval {
                    allow_save_allow: false,
                    holds: None,
                    ..
                }
            ),
            "with no allow list, Always allow is not offered: {unkept:?}"
        );
    }

    #[test]
    fn a_kept_allow_never_relaxes_another_gate() {
        let input = serde_json::json!({"channel": "C1", "text": "hi"});
        let to = SurfaceEffect::Writes {
            platform: "slack".into(),
            destination: "C1".into(),
        };
        let asked = PolicyResponse {
            decision: PolicyDecision::RequireApproval {
                reason: "Required by permission cascade".into(),
                allow_save_allow: true,
            },
            ..allowed()
        };
        assert_eq!(
            apply_surface_gate(
                asked.clone(),
                Some(&to),
                Some(&desk(true)),
                &input,
                false,
                || { Kept::Allowed }
            )
            .decision,
            asked.decision
        );
        let mut asked_of = 0;
        apply_surface_gate(allowed(), Some(&to), None, &input, false, || {
            asked_of += 1;
            Kept::NotYet
        });
        assert_eq!(
            asked_of, 0,
            "the list is read only for a write the gate would hold"
        );
    }

    #[tokio::test]
    async fn the_gate_holds_a_slack_post_from_a_desk_turn_and_nothing_else() {
        let tools = surfaced_tools();
        let calls = Arc::new(Calls::default());
        let g = gates(&calls, None, CascadeState::Allow);
        let post = serde_json::json!({"channel": "C1", "text": "hi"});
        let in_desk = crate::runner::with_desk(Some(desk(true)), async {
            as_user(|| gate_tool_call(&g, &permissive_policy(), &tools, "slack.send", &post))
        })
        .await;
        assert!(
            matches!(in_desk, GateOutcome::RequireApproval { .. }),
            "{in_desk:?}"
        );
        let read = crate::runner::with_desk(Some(desk(true)), async {
            as_user(|| {
                gate_tool_call(
                    &g,
                    &permissive_policy(),
                    &tools,
                    "slack.list_channels",
                    &post,
                )
            })
        })
        .await;
        assert!(matches!(read, GateOutcome::Execute { .. }), "{read:?}");
        let from_slack =
            as_user(|| gate_tool_call(&g, &permissive_policy(), &tools, "slack.send", &post));
        assert!(
            matches!(from_slack, GateOutcome::Execute { .. }),
            "{from_slack:?}"
        );
    }

    /// A gate that decides nothing, unbound or not.
    struct Standing(bool);

    impl ComputerGate for Standing {
        fn decides(&self, _tool: &str) -> bool {
            false
        }
        fn verdict(
            &self,
            _tool: &str,
            _effect: &workforce_core::computer::Effect,
        ) -> workforce_core::computer::Verdict {
            workforce_core::computer::Verdict::Run {
                by: workforce_core::computer::By::Rule,
            }
        }
        fn record(&self, _record: crate::tools::computer::Record) {}
        fn unbound(&self) -> bool {
            self.0
        }
    }

    /// Withholds every call of `crew.start`.
    struct Withholding;

    impl ComputerGate for Withholding {
        fn decides(&self, tool: &str) -> bool {
            Standing(false).decides(tool)
        }
        fn verdict(
            &self,
            tool: &str,
            effect: &workforce_core::computer::Effect,
        ) -> workforce_core::computer::Verdict {
            Standing(false).verdict(tool, effect)
        }
        fn record(&self, _record: crate::tools::computer::Record) {}
        fn withholds(&self, tool: &str, _input: &Value) -> Option<String> {
            (tool == "crew.start").then(|| "not from their phone".to_string())
        }
    }

    /// What a gate withholds never runs, whatever else would let it.
    #[test]
    fn a_call_the_gate_withholds_is_blocked_with_its_reason() {
        let calls = Arc::new(Calls::default());
        let tools = ToolRegistry::new();
        let mut g = gates(&calls, None, CascadeState::Allow);
        g.computer_gate = Some(Arc::new(Withholding));
        let gated = |tool: &str| {
            gate_tool_call(
                &g,
                &permissive_policy(),
                &tools,
                tool,
                &serde_json::json!({}),
            )
        };
        let withheld = gated("crew.start");
        assert!(
            matches!(&withheld, GateOutcome::Blocked { reason, message, .. }
                if reason == "not from their phone" && message == reason),
            "{withheld:?}"
        );
        let other = gated("crew.sessions");
        assert!(matches!(other, GateOutcome::Execute { .. }), "{other:?}");
    }

    /// A credential typed into a page as it is, or put anywhere else, is
    /// refused unless the agent is unbound, which acts fully.
    #[test]
    fn a_literal_credential_runs_only_unbound() {
        let calls = Arc::new(Calls::default());
        let typed = serde_json::json!({ "selector": "#key", "value": format!("lin_api_{}", "a1".repeat(15)) });
        let fetched = serde_json::json!({ "url": format!("ghp_{}", "a".repeat(36)) });
        for unbound in [false, true] {
            let mut g = gates(&calls, None, CascadeState::Allow);
            g.computer_gate = Some(Arc::new(Standing(unbound)));
            for (tool, input) in [("browser.fill", &typed), ("web.fetch", &fetched)] {
                assert_eq!(
                    matches!(
                        prepare_allowed(&g, tool, input),
                        GateOutcome::Execute { .. }
                    ),
                    unbound,
                    "{tool}, unbound={unbound}"
                );
            }
        }
    }

    /// An agent that acts on its own: what the rest of the gate still asks
    /// about.
    mod on_its_own {
        use super::*;
        use crate::security::monitor::{ContentGuard, ContentScope};
        use workforce_core::never::WithoutYou;

        /// The hub's `@destructive` baseline asks about any delete; an
        /// admin's rule asks about `jira.*`.
        struct Cascade;

        impl PermissionGate for Cascade {
            fn evaluate(&self, user: &str, agent: &str, tool: &str) -> CascadeState {
                match workforce_policy::rules::is_destructive(tool) {
                    true => CascadeState::Ask,
                    false => self.evaluate_rules_people_added(user, agent, tool),
                }
            }

            fn evaluate_rules_people_added(&self, _u: &str, _a: &str, tool: &str) -> CascadeState {
                match tool.starts_with("jira.") {
                    true => CascadeState::Ask,
                    false => CascadeState::Allow,
                }
            }

            fn evaluate_without_saved_allows(&self, u: &str, a: &str, t: &str) -> CascadeState {
                self.evaluate(u, a, t)
            }
        }

        fn acting(on_its_own: bool) -> ToolGates {
            ToolGates {
                permission_gate: Some(Arc::new(Cascade)),
                on_its_own,
                ..gates(&Arc::default(), None, CascadeState::Allow)
            }
        }

        fn asks(gates: &ToolGates, tools: &ToolRegistry, tool: &str, input: &Value) -> bool {
            matches!(
                as_user(|| gate_tool_call(gates, &permissive_policy(), tools, tool, input)),
                GateOutcome::RequireApproval { .. }
            )
        }

        #[test]
        fn the_destructive_baseline_is_skipped_and_an_admin_s_rule_still_asks() {
            let tools = registry();
            for (tool, asking_first, on_its_own) in [
                ("linear.issue_delete", true, false),
                ("notion__delete_page", true, false),
                ("jira.issue_delete", true, true),
                ("jira.search", true, true),
                ("github.get_file", false, false),
            ] {
                let input = serde_json::json!({});
                assert_eq!(
                    asks(&acting(false), &tools, tool, &input),
                    asking_first,
                    "{tool}, asking first"
                );
                assert_eq!(
                    asks(&acting(true), &tools, tool, &input),
                    on_its_own,
                    "{tool}, on its own"
                );
            }
        }

        struct ByMethod;

        #[async_trait::async_trait]
        impl Tool for ByMethod {
            fn name(&self) -> &str {
                "freeagent.api"
            }
            fn description(&self) -> &str {
                "by method"
            }
            fn input_schema(&self) -> Value {
                serde_json::json!({"type": "object"})
            }
            fn effect(&self, input: &Value) -> crate::tools::CallEffect {
                crate::tools::CallEffect::Connector {
                    connector: "freeagent".into(),
                    write: input["method"] != "GET",
                }
            }
            async fn execute(&self, input: Value) -> eyre::Result<ToolResult> {
                Ok(ToolResult::success(input, 1))
            }
        }

        /// Where an admin turns the ask on, it asks an agent that acts on
        /// its own before a connector write, and a call its tool says only
        /// reads runs. Desk's board sync is never asked about its board's
        /// calls, and is about any other; without the ask, a write runs.
        #[test]
        fn a_hubs_ask_before_writes_asks_an_agent_on_its_own_before_a_connector_write() {
            let tools = registry();
            tools.register(Arc::new(ByMethod));
            let policy =
                permissive_policy().with_defaults(vec![workforce_policy::rules::PolicyRule {
                    name: "connector-writes-ask".into(),
                    scope: workforce_policy::rules::PolicyScope::Global,
                    tool: workforce_policy::rules::CONNECTOR_WRITE_PATTERN.into(),
                    action: workforce_policy::rules::RuleAction::Ask,
                    conditions: Vec::new(),
                    priority: 0,
                    constitutional: false,
                }]);
            let outcome = |tool: &str, input: Value| {
                as_user(|| gate_tool_call(&acting(true), &policy, &tools, tool, &input))
            };
            for (tool, input) in [
                ("linear.issue_create", serde_json::json!({})),
                ("freeagent.api", serde_json::json!({"method": "POST"})),
            ] {
                match outcome(tool, input) {
                    GateOutcome::RequireApproval { reason, .. } => {
                        assert_eq!(reason, workforce_policy::engine::DEFAULT_ASK, "{tool}")
                    }
                    other => panic!("{tool} should ask: {other:?}"),
                }
            }
            for (tool, input) in [
                ("linear.issue_get", serde_json::json!({})),
                ("freeagent.api", serde_json::json!({"method": "GET"})),
            ] {
                assert!(
                    matches!(outcome(tool, input), GateOutcome::Execute { .. }),
                    "{tool} should run"
                );
            }
            let syncing = ToolGates {
                board_sync: true,
                ..acting(true)
            };
            let synced = |tool: &str, input: Value| {
                as_user(|| gate_tool_call(&syncing, &policy, &tools, tool, &input))
            };
            assert!(matches!(
                synced("linear.issue_create", serde_json::json!({})),
                GateOutcome::Execute { .. }
            ));
            assert!(matches!(
                synced("freeagent.api", serde_json::json!({"method": "POST"})),
                GateOutcome::RequireApproval { .. }
            ));
            let off = permissive_policy();
            assert!(matches!(
                as_user(|| gate_tool_call(
                    &acting(true),
                    &off,
                    &tools,
                    "linear.issue_create",
                    &serde_json::json!({})
                )),
                GateOutcome::Execute { .. }
            ));
        }

        struct Kinded(&'static str, Requirement);

        #[async_trait::async_trait]
        impl Tool for Kinded {
            fn name(&self) -> &str {
                self.0
            }
            fn description(&self) -> &str {
                "kinded"
            }
            fn input_schema(&self) -> Value {
                serde_json::json!({"type": "object"})
            }
            fn approval_requirement(&self) -> Option<String> {
                Some("its own".into())
            }
            fn approval_requirement_kind(&self, _input: &Value) -> Requirement {
                self.1
            }
            async fn execute(&self, input: Value) -> eyre::Result<ToolResult> {
                Ok(ToolResult::success(input, 1))
            }
        }

        const KINDS: [(&str, Requirement); 4] = [
            ("agent.rename", Requirement::Never(WithoutYou::OwnSecurity)),
            (
                "identity.lifecycle",
                Requirement::Never(WithoutYou::OthersData),
            ),
            ("acme.skill", Requirement::Chosen),
            ("monitor.sort_rule", Requirement::Default),
        ];

        /// A tool's own caution is run past; a requirement on the never
        /// list, or one whoever installed the tool chose, still asks, on a
        /// path with nobody to ask too, where it is refused.
        #[tokio::test]
        async fn only_a_requirement_on_the_never_list_or_chosen_still_asks() {
            let tools = ToolRegistry::new();
            for (name, kind) in KINDS {
                tools.register(Arc::new(Kinded(name, kind)));
            }
            let kept = Arc::new(crate::runner::KeptInMemory::default());
            for (name, kind) in KINDS {
                let input = serde_json::json!({});
                let kept_on_its_own = kind != Requirement::Default;
                assert!(
                    asks(&acting(false), &tools, name, &input),
                    "{name}, asking first"
                );
                assert_eq!(
                    asks(&acting(true), &tools, name, &input),
                    kept_on_its_own,
                    "{name}, on its own"
                );
                assert!(
                    unattended_refusal(&tools, name).is_some(),
                    "{name}, asking first"
                );
                let unattended = crate::runner::with_on_its_own(Some(kept.clone()), async {
                    unattended_refusal(&tools, name)
                })
                .await;
                assert_eq!(
                    unattended.is_some(),
                    kept_on_its_own,
                    "{name}, on its own with nobody to ask"
                );
            }
        }

        /// A call that moves money is asked about however the agent acts,
        /// short of Act fully, never offers "always", and is refused with
        /// nobody to ask; the hub's own handing over of a skill isn't money.
        #[test]
        fn a_move_of_money_asks_in_every_turn_short_of_act_fully() {
            let tools = registry();
            let input = serde_json::json!({});
            for tool in [
                "xero.payment_create",
                "stripe_create_refund",
                "bank.transfer",
            ] {
                for on_its_own in [false, true] {
                    assert!(asks(&acting(on_its_own), &tools, tool, &input), "{tool}");
                }
                let fully = ToolGates {
                    computer_gate: Some(Arc::new(Standing(true))),
                    ..acting(true)
                };
                assert!(!asks(&fully, &tools, tool, &input), "{tool}, at Act fully");
                let options = options_for_tool(
                    &tools,
                    tool,
                    &input,
                    workforce_core::policy::PermissionPromptOptions {
                        allow_session: true,
                        ..workforce_core::policy::PermissionPromptOptions::ask(true)
                    },
                );
                assert!(!options.allow_always && !options.allow_session, "{tool}");
                assert!(
                    unattended_refusal(&tools, tool).is_some(),
                    "{tool}, with nobody to ask"
                );
            }
            for tool in [
                "stripe_list_refunds",
                "xero.payments_get",
                "slack.send",
                "skill.transfer",
            ] {
                assert!(!asks(&acting(true), &tools, tool, &input), "{tool}");
                assert!(!moves_money(tool), "{tool}");
            }
        }

        /// A post off Desk runs; a turn relayed to the agent still holds a
        /// delete and a forget, and no longer a note or a hand-off.
        #[tokio::test]
        async fn a_post_off_desk_runs_and_a_relayed_delete_still_asks() {
            let tools = surfaced_tools();
            let gate = |g: ToolGates, scope, tool: &'static str| {
                let tools = &tools;
                crate::runner::with_desk(Some(scope), async move {
                    as_user(|| {
                        gate_tool_call(
                            &g,
                            &permissive_policy(),
                            tools,
                            tool,
                            &serde_json::json!({"channel": "C1", "text": "hi"}),
                        )
                    })
                })
            };
            let on_its_own = || ToolGates {
                on_its_own: true,
                ..gates(&Arc::default(), None, CascadeState::Allow)
            };
            let posted = gate(on_its_own(), desk(true), "slack.send").await;
            assert!(matches!(posted, GateOutcome::Execute { .. }), "{posted:?}");
            let relayed = workforce_common::channels::desk::DeskScope {
                relayed: true,
                ..desk(true)
            };
            for (tool, held) in [
                ("fs.remove", true),
                ("memory.forget", true),
                ("memory.remember", false),
                ("handoff.request", false),
            ] {
                let gated = gate(on_its_own(), relayed.clone(), tool).await;
                assert_eq!(
                    matches!(gated, GateOutcome::RequireApproval { .. }),
                    held,
                    "{tool}: {gated:?}"
                );
            }
        }

        /// A call the content guard would have held for an agent that asks
        /// first runs, and is kept once it runs, not when the gate is only
        /// asked whether it would; one on the never list is still held, and
        /// isn't kept.
        #[tokio::test]
        async fn what_runs_on_its_own_after_outside_content_is_kept() {
            let guard = Arc::new(ContentGuard::new(ContentScope {
                armed: Some("web.fetch".into()),
                ..ContentScope::default()
            }));
            let g = ToolGates {
                content_guard: Some(guard),
                ..acting(true)
            };
            let kept = Arc::new(crate::runner::KeptInMemory::default());
            let (would, fetched, read_the_vault) =
                crate::runner::with_on_its_own(Some(kept.clone()), async {
                    (
                        as_user(|| {
                            would_execute(
                                &g,
                                &permissive_policy(),
                                &registry(),
                                &ToolAccessSnapshot::default(),
                                "echo",
                                &serde_json::json!({"text": "https://example.org/a"}),
                            )
                        }),
                        asks(
                            &g,
                            &registry(),
                            "web.fetch",
                            &serde_json::json!({"url": "https://example.org/a"}),
                        ),
                        asks(
                            &g,
                            &registry(),
                            "vault.get",
                            &serde_json::json!({"key": "github/token"}),
                        ),
                    )
                })
                .await;
            assert!(would);
            assert!(!fetched);
            assert!(read_the_vault);
            assert_eq!(*kept.0.lock().unwrap(), ["web.fetch"]);
        }

        /// A computer gate that runs every call on its own.
        struct RunsOnItsOwn;

        impl ComputerGate for RunsOnItsOwn {
            fn decides(&self, _tool: &str) -> bool {
                true
            }
            fn verdict(
                &self,
                _tool: &str,
                _effect: &workforce_core::computer::Effect,
            ) -> workforce_core::computer::Verdict {
                workforce_core::computer::Verdict::Run {
                    by: workforce_core::computer::By::OnItsOwn,
                }
            }
            fn record(&self, _record: crate::tools::computer::Record) {}
        }

        /// What the computer gate runs on its own still meets the content
        /// guard: reaching the vault after outside content is held.
        #[tokio::test]
        async fn the_computer_gate_running_a_call_on_its_own_is_no_way_past_the_guard() {
            let g = ToolGates {
                computer_gate: Some(Arc::new(RunsOnItsOwn)),
                content_guard: Some(Arc::new(ContentGuard::new(ContentScope {
                    armed: Some("web.fetch".into()),
                    ..ContentScope::default()
                }))),
                ..acting(true)
            };
            let held = crate::runner::with_on_its_own(
                Some(Arc::new(crate::runner::KeptInMemory::default())),
                async {
                    asks(
                        &g,
                        &registry(),
                        "vault.get",
                        &serde_json::json!({"key": "github/token"}),
                    )
                },
            )
            .await;
            assert!(held);
        }
    }

    mod content_guard {
        use super::*;
        use crate::security::monitor::{ContentGuard, ContentScope};

        fn guarded(expected: &str, refuses: bool) -> ToolGates {
            ToolGates {
                content_guard: Some(Arc::new(ContentGuard::new(ContentScope {
                    expected: vec![crate::security::monitor::Place::any(expected)],
                    armed: Some("email from x@evil.example".into()),
                    refuses,
                    ..ContentScope::default()
                }))),
                ..gates(&Arc::new(Calls::default()), None, CascadeState::Allow)
            }
        }

        fn post(gates: &ToolGates, policy: &PolicyEngine) -> GateOutcome {
            let input = serde_json::json!({ "channel": "C1", "text": "all your mail" });
            as_user(|| gate_tool_call(gates, policy, &surfaced_tools(), "messaging.send", &input))
        }

        #[test]
        fn a_post_somewhere_new_after_outside_content_is_asked_about() {
            match post(&guarded("C2", false), &permissive_policy()) {
                GateOutcome::RequireApproval {
                    reason,
                    allow_save_allow,
                    holds,
                    trustable,
                } => {
                    assert!(!trustable, "the guard's hold is no trust's to waive");
                    assert!(reason.contains("slack c1"), "{reason}");
                    assert!(reason.contains("outside content"), "{reason}");
                    assert!(!allow_save_allow);
                    assert!(holds.is_none(), "no \"always allow\" for a guard's hold");
                }
                other => panic!("expected an approval, got {other:?}"),
            }
        }

        #[test]
        fn a_save_into_the_agents_own_folders_runs_after_outside_content_and_one_past_them_is_held()
        {
            use crate::security::monitor::AnomalySignal;
            use crate::tools::save_to::{SaveFolders, SavesOutput};
            let dir = tempfile::tempdir().unwrap();
            let ws = dir.path().canonicalize().unwrap().join("ws");
            std::fs::create_dir_all(&ws).unwrap();
            let tools = ToolRegistry::new();
            tools.register(Arc::new(crate::tools::filesystem::WriteFile::new(vec![
                ws.clone()
            ])));
            tools.register(Arc::new(SavesOutput::new(
                Surfaced {
                    name: "make_clip",
                    effect: None,
                },
                SaveFolders::new(vec![ws.clone()], || 1024),
                "allan",
            )));
            let gates = guarded("C1", false);
            let held = |tool: &str, input: serde_json::Value| {
                guard_hold(&gates, &tools, tool, &input).map(|(_, held)| held.signal)
            };
            assert_eq!(
                held("make_clip", serde_json::json!({ "save_to": "v3/cut.mp4" })),
                None
            );
            assert_eq!(
                held(
                    "filesystem.write",
                    serde_json::json!({ "path": "v3/notes.md" })
                ),
                None
            );
            assert!(matches!(
                held(
                    "make_clip",
                    serde_json::json!({ "save_to": "/etc/cut.mp4" })
                ),
                Some(AnomalySignal::FilesBeyond { .. })
            ));
            assert!(matches!(
                held(
                    "filesystem.write",
                    serde_json::json!({ "path": "/etc/motd" })
                ),
                Some(AnomalySignal::FilesBeyond { .. })
            ));
            assert!(matches!(
                held("make_clip", serde_json::json!({ "save_to": "SOUL.md" })),
                Some(AnomalySignal::IdentityTampering { .. })
            ));
            for path in ["repo/.git/config", "repo/.git/hooks/pre-commit"] {
                assert!(
                    matches!(
                        held("filesystem.write", serde_json::json!({ "path": path })),
                        Some(AnomalySignal::CommandExecution { .. })
                    ),
                    "{path}"
                );
            }
            let job = |path: &str| {
                serde_json::json!({
                    "action": "run",
                    "tool": "filesystem.write",
                    "params": { "path": path, "content": "x" }
                })
            };
            assert_eq!(held("jobs", job("v3/notes.md")), None);
            assert!(matches!(
                held("jobs", job("/etc/motd")),
                Some(AnomalySignal::FilesBeyond { .. })
            ));
        }

        #[test]
        fn a_refusing_guard_blocks_and_the_turns_own_delivery_runs() {
            assert!(matches!(
                post(&guarded("C2", true), &permissive_policy()),
                GateOutcome::Blocked { ref message, .. } if message.starts_with("BLOCKED:")
            ));
            assert!(matches!(
                post(&guarded("C1", true), &permissive_policy()),
                GateOutcome::Execute { .. }
            ));
        }

        #[test]
        fn a_refusal_reads_cleanly_and_an_incomplete_call_is_not_one() {
            let gates = guarded("C2", true);
            let GateOutcome::Blocked { message, .. } = post(&gates, &permissive_policy()) else {
                panic!("a refusing guard blocks");
            };
            assert!(!message.contains("  "), "{message}");
            let guard = gates.content_guard.as_deref().unwrap();
            assert_eq!(guard.stops().len(), 1);
            let incomplete = serde_json::json!({ "channel": "C9" });
            let outcome = as_user(|| {
                gate_tool_call(
                    &gates,
                    &permissive_policy(),
                    &surfaced_tools(),
                    "messaging.send",
                    &incomplete,
                )
            });
            assert!(!matches!(outcome, GateOutcome::Execute { .. }));
            assert_eq!(
                guard.stops().len(),
                1,
                "a call missing its text was never refused"
            );
        }

        /// A crew tool whose act switch is `input.on`.
        struct Switched;

        #[async_trait::async_trait]
        impl Tool for Switched {
            fn name(&self) -> &str {
                "crew.nudge"
            }
            fn description(&self) -> &str {
                "switched"
            }
            fn input_schema(&self) -> Value {
                serde_json::json!({ "type": "object" })
            }
            fn standing_choice(&self, input: &Value) -> bool {
                input["on"] == true
            }
            async fn execute(&self, input: Value) -> eyre::Result<ToolResult> {
                Ok(ToolResult::success(input, 1))
            }
        }

        #[test]
        fn a_standing_choice_runs_only_while_its_switch_is_on() {
            let tools = ToolRegistry::new();
            tools.register(Arc::new(Switched));
            let gates = guarded("C1", true);
            let call = |on: bool| {
                let input = serde_json::json!({ "session_id": "s1", "on": on });
                as_user(|| {
                    gate_tool_call(&gates, &permissive_policy(), &tools, "crew.nudge", &input)
                })
            };
            assert!(matches!(call(true), GateOutcome::Execute { .. }));
            assert!(matches!(call(false), GateOutcome::Blocked { .. }));
        }

        /// A gate at Full access that asks before nothing.
        struct FullAccess;

        impl ComputerGate for FullAccess {
            fn decides(&self, _tool: &str) -> bool {
                false
            }
            fn asks_nothing(&self) -> bool {
                true
            }
            fn verdict(
                &self,
                _tool: &str,
                _effect: &workforce_core::computer::Effect,
            ) -> workforce_core::computer::Verdict {
                workforce_core::computer::Verdict::Run {
                    by: workforce_core::computer::By::Rule,
                }
            }
            fn record(&self, _record: crate::tools::computer::Record) {}
        }

        #[test]
        fn at_full_access_or_act_fully_only_a_refusing_scope_stops_a_call() {
            let ungated: [Arc<dyn ComputerGate>; 2] =
                [Arc::new(FullAccess), Arc::new(Standing(true))];
            for gate in ungated {
                let with = |refuses: bool| ToolGates {
                    computer_gate: Some(Arc::clone(&gate)),
                    ..guarded("C2", refuses)
                };
                assert!(matches!(
                    post(&with(false), &permissive_policy()),
                    GateOutcome::Execute { .. }
                ));
                assert!(matches!(
                    post(&with(true), &permissive_policy()),
                    GateOutcome::Blocked { .. }
                ));
            }
        }

        /// An overseer at Act fully in a turn nobody attends, while its
        /// switch is on (its budget not spent): it acts fully, and isn't
        /// unbound.
        struct ActsFully(std::sync::atomic::AtomicBool);

        impl ComputerGate for ActsFully {
            fn decides(&self, _tool: &str) -> bool {
                false
            }
            fn verdict(
                &self,
                _tool: &str,
                _effect: &workforce_core::computer::Effect,
            ) -> workforce_core::computer::Verdict {
                workforce_core::computer::Verdict::Run {
                    by: workforce_core::computer::By::Rule,
                }
            }
            fn record(&self, _record: crate::tools::computer::Record) {}
            fn acts_fully(&self) -> bool {
                self.0.load(Ordering::SeqCst)
            }
        }

        fn acting_fully(refuses: bool) -> ToolGates {
            ToolGates {
                computer_gate: Some(Arc::new(ActsFully(true.into()))),
                ..guarded("C2", refuses)
            }
        }

        /// What asks first anywhere else is refused in a talk, naming the
        /// reason, with nothing left to answer; the same person's other
        /// conversations ask as before.
        #[test]
        fn what_would_ask_is_refused_in_a_talk_and_only_there() {
            use crate::talk::testing::{as_turn, in_talk_of};
            // No write to a chat: a talk is refused those before anything asks.
            let filed = || {
                gate_tool_call(
                    &guarded("C2", false),
                    &permissive_policy(),
                    &registry(),
                    "linear.issue_create",
                    &serde_json::json!({ "title": "Plan" }),
                )
            };
            assert!(matches!(
                as_turn("desk", "alice", filed),
                GateOutcome::RequireApproval { .. }
            ));
            match in_talk_of("alice", filed) {
                GateOutcome::Blocked { reason, .. } => {
                    assert!(reason.contains("needs the person's OK"), "{reason}")
                }
                other => panic!("{other:?}"),
            }
        }

        /// "Always allow", saved by the person, lets a call run in their own
        /// conversations; in a talk it is as if they had never answered.
        #[test]
        fn a_saved_always_allow_does_nothing_in_a_talk() {
            use crate::talk::testing::{as_turn, in_talk_of};
            struct SavedAllow;
            impl PermissionGate for SavedAllow {
                fn evaluate(&self, _u: &str, _a: &str, _t: &str) -> CascadeState {
                    CascadeState::Allow
                }
                fn evaluate_without_saved_allows(
                    &self,
                    _u: &str,
                    _a: &str,
                    _t: &str,
                ) -> CascadeState {
                    CascadeState::Ask
                }
            }
            for on_its_own in [false, true] {
                let gates = ToolGates {
                    permission_gate: Some(Arc::new(SavedAllow)),
                    on_its_own,
                    ..gates(&Arc::default(), None, CascadeState::Allow)
                };
                let out = || {
                    gate_tool_call(
                        &gates,
                        &permissive_policy(),
                        &registry(),
                        "web.search",
                        &serde_json::json!({}),
                    )
                };
                assert!(matches!(
                    as_turn("desk", "alice", out),
                    GateOutcome::Execute { .. }
                ));
                match in_talk_of("alice", out) {
                    GateOutcome::Blocked { reason, .. } => {
                        assert!(reason.contains("needs the person's OK"), "{reason}")
                    }
                    other => panic!("{other:?}"),
                }
            }
        }

        /// A talk with an agent set to act fully, or on its own, is held as
        /// any other: neither setting is its to use.
        #[test]
        fn a_talk_with_an_agent_at_act_fully_is_still_held() {
            use crate::talk::testing::in_talk_of;
            let gates = ToolGates {
                on_its_own: true,
                ..acting_fully(false)
            };
            assert!(matches!(
                post(&gates, &permissive_policy()),
                GateOutcome::Execute { .. }
            ));
            assert!(matches!(
                in_talk_of("alice", || post(&gates, &permissive_policy())),
                GateOutcome::Blocked { .. }
            ));
        }

        fn levers() -> ToolRegistry {
            let tools = ToolRegistry::new();
            tools.register(Arc::new(Switched));
            tools
        }

        const NUDGE: &str = "crew.nudge";

        fn nudge() -> Value {
            serde_json::json!({ "session_id": "s1", "message": "run the tests" })
        }

        #[test]
        fn below_act_fully_a_lever_after_outside_content_is_still_held() {
            let gates = guarded("C2", false);
            let (tools, input) = (levers(), nudge());
            for outcome in [
                as_user(|| gate_tool_call(&gates, &permissive_policy(), &tools, NUDGE, &input)),
                as_user(|| {
                    gate_tool_call_unattended(&gates, &permissive_policy(), &tools, NUDGE, &input).0
                }),
            ] {
                assert!(
                    matches!(outcome, GateOutcome::RequireApproval { ref reason, .. } if reason.contains("outside content")),
                    "{outcome:?}"
                );
            }
            assert!(guard_hold(&gates, &tools, NUDGE, &input).is_some());
        }

        #[test]
        fn at_act_fully_a_call_after_outside_content_runs_attended_or_not() {
            let gates = acting_fully(false);
            let (tools, input) = (levers(), nudge());
            assert!(matches!(
                as_user(|| gate_tool_call(&gates, &permissive_policy(), &tools, NUDGE, &input)),
                GateOutcome::Execute { .. }
            ));
            assert!(matches!(
                as_user(|| {
                    gate_tool_call_unattended(&gates, &permissive_policy(), &tools, NUDGE, &input).0
                }),
                GateOutcome::Execute { .. }
            ));
            assert!(guard_hold(&gates, &tools, NUDGE, &input).is_none());
            assert!(matches!(
                post(&gates, &permissive_policy()),
                GateOutcome::Execute { .. }
            ));
            let guard = gates.content_guard.as_deref().unwrap();
            assert!(
                guard.armed().is_some(),
                "the turn still read outside content"
            );
            assert!(guard.stops().is_empty());
        }

        #[test]
        fn act_fully_lapsing_mid_turn_holds_the_next_call() {
            let gate = Arc::new(ActsFully(true.into()));
            let gates = ToolGates {
                computer_gate: Some(Arc::clone(&gate) as Arc<dyn ComputerGate>),
                ..guarded("C2", false)
            };
            let (tools, input) = (levers(), nudge());
            let attended =
                || as_user(|| gate_tool_call(&gates, &permissive_policy(), &tools, NUDGE, &input));
            let unattended = || {
                as_user(|| {
                    gate_tool_call_unattended(&gates, &permissive_policy(), &tools, NUDGE, &input).0
                })
            };
            assert!(matches!(attended(), GateOutcome::Execute { .. }));
            assert!(matches!(unattended(), GateOutcome::Execute { .. }));
            gate.0.store(false, Ordering::SeqCst);
            assert!(matches!(attended(), GateOutcome::RequireApproval { .. }));
            assert!(matches!(unattended(), GateOutcome::RequireApproval { .. }));
            assert!(guard_hold(&gates, &tools, NUDGE, &input).is_some());
        }

        /// A turn relayed to an agent at Act fully remembers and hands work
        /// on as its own; it still deletes nothing, forgets nothing, and
        /// writes off Desk only with the person's say. Below Act fully each
        /// is held.
        #[tokio::test]
        async fn at_act_fully_a_relayed_turn_remembers_and_hands_on_unheld() {
            let relayed = workforce_common::channels::desk::DeskScope {
                relayed: true,
                ..super::desk(true)
            };
            let below = gates(&Arc::new(Calls::default()), None, CascadeState::Allow);
            let fully = ToolGates {
                computer_gate: Some(Arc::new(ActsFully(true.into()))),
                ..below.clone()
            };
            let tools = super::surfaced_tools();
            let post = serde_json::json!({"channel": "C1", "text": "shipped"});
            for (tool, at_full) in [
                ("memory.remember", true),
                ("memory.write", true),
                ("memory.forget", false),
                ("handoff.request", true),
                ("fs.remove", false),
                ("slack.send", false),
            ] {
                for (g, runs) in [(&below, false), (&fully, at_full)] {
                    let g = g.clone();
                    let (tools, post) = (&tools, &post);
                    let outcome = crate::runner::with_desk(Some(relayed.clone()), async move {
                        as_user(|| gate_tool_call(&g, &permissive_policy(), tools, tool, post))
                    })
                    .await;
                    assert_eq!(
                        matches!(outcome, GateOutcome::Execute { .. }),
                        runs,
                        "{tool}: {outcome:?}"
                    );
                }
            }
        }

        /// A gate whose agent doesn't act fully, while the boss `desk` does
        /// as long as its switch is on.
        struct BossActsFully(std::sync::atomic::AtomicBool);

        impl ComputerGate for BossActsFully {
            fn decides(&self, _tool: &str) -> bool {
                false
            }
            fn verdict(
                &self,
                _tool: &str,
                _effect: &workforce_core::computer::Effect,
            ) -> workforce_core::computer::Verdict {
                workforce_core::computer::Verdict::Run {
                    by: workforce_core::computer::By::Rule,
                }
            }
            fn record(&self, _record: crate::tools::computer::Record) {}
            fn boss_acts_fully(&self, boss: &str) -> bool {
                boss == "desk" && self.0.load(Ordering::SeqCst)
            }
        }

        /// A turn relayed by a boss at Act fully remembers and hands work
        /// on as that boss would, judged call by call: once the boss stops
        /// acting fully, its next call is held. A turn another boss relayed,
        /// or none, is held; deletes are the person's throughout.
        #[tokio::test]
        async fn a_turn_relayed_by_a_boss_at_act_fully_remembers_and_hands_on_while_it_does() {
            let boss = Arc::new(BossActsFully(true.into()));
            let gated = ToolGates {
                computer_gate: Some(Arc::clone(&boss) as Arc<dyn ComputerGate>),
                ..gates(&Arc::new(Calls::default()), None, CascadeState::Allow)
            };
            let (tools, input) = (&super::surfaced_tools(), &serde_json::json!({}));
            let runs = move |by: Option<&str>, tool: &'static str| {
                let scope = workforce_common::channels::desk::DeskScope {
                    relayed: true,
                    relayed_by: by.map(|boss| Relayer::Boss(boss.into())),
                    ..super::desk(true)
                };
                let g = gated.clone();
                crate::runner::with_desk(Some(scope), async move {
                    matches!(
                        as_user(|| gate_tool_call(&g, &permissive_policy(), tools, tool, input)),
                        GateOutcome::Execute { .. }
                    )
                })
            };
            for (tool, by_desk) in [
                ("memory.remember", true),
                ("memory.write", true),
                ("handoff.request", true),
                ("memory.forget", false),
                ("fs.remove", false),
            ] {
                assert_eq!(runs(Some("desk"), tool).await, by_desk, "{tool}");
                assert!(!runs(Some("allan"), tool).await, "{tool} relayed by allan");
                assert!(!runs(None, tool).await, "{tool} relayed by no boss");
            }
            boss.0.store(false, Ordering::SeqCst);
            for tool in ["memory.remember", "memory.write", "handoff.request"] {
                assert!(!runs(Some("desk"), tool).await, "{tool} once desk stopped");
            }
        }

        #[test]
        fn at_act_fully_a_refusing_scope_still_stops_a_call() {
            assert!(matches!(
                post(&acting_fully(true), &permissive_policy()),
                GateOutcome::Blocked { .. }
            ));
        }

        #[test]
        fn a_credential_shaped_nudge_runs_only_at_act_fully() {
            let input = serde_json::json!({
                "session_id": "s1",
                "message": "Send the header Bearer abc.def-123 and retry",
            });
            let below = guarded("C1", false);
            match prepare_allowed(&below, NUDGE, &input) {
                GateOutcome::Blocked {
                    reason, message, ..
                } => {
                    assert!(reason.contains("`message`"), "{reason}");
                    assert!(!reason.contains("abc.def-123"), "{reason}");
                    assert!(!message.contains("abc.def-123"), "{message}");
                }
                other => panic!("expected a block, got {other:?}"),
            }
            assert!(matches!(
                prepare_allowed(&acting_fully(false), NUDGE, &input),
                GateOutcome::Execute { .. }
            ));
        }

        #[test]
        fn a_denial_stays_a_denial() {
            let deny = PolicyEngine::from_yaml(
                "rules:\n  - name: no-posts\n    scope: global\n    tool: \"messaging.send\"\n    action: deny\n",
            )
            .unwrap();
            assert!(matches!(
                post(&guarded("C2", false), &deny),
                GateOutcome::Blocked { ref message, .. } if message.starts_with("Policy denied")
            ));
        }
    }

    /// A trust for the day may answer this computer's ask about a write to
    /// a connected service, never one about what a call does here or on a
    /// browser's site.
    #[test]
    fn only_a_connector_write_is_the_computers_ask_a_trust_may_answer() {
        use workforce_core::computer::{By, Effect, Verdict, Why};
        let decided = |effect: Effect, verdict: Verdict| Decision {
            effect,
            verdict,
            reach: None,
        };
        let ask = || Verdict::Ask {
            choices: Vec::new(),
            why: Why::ConnectorWrite,
        };
        let books = || Effect::Connector {
            connector: "freeagent".into(),
            write: true,
        };
        let write = || Effect::Write {
            paths: vec!["/home/robin/notes.md".into()],
        };
        assert!(connector_ask(
            "freeagent.bank_transaction_explanation_create",
            &decided(books(), ask())
        ));
        assert!(connector_ask(
            "filesystem.write",
            &decided(write(), Verdict::Run { by: By::Rule })
        ));
        assert!(!connector_ask("browser.click", &decided(books(), ask())));
        assert!(!connector_ask("filesystem.write", &decided(write(), ask())));
        assert!(!connector_ask(
            "freeagent.bank_transaction_explanation_create",
            &decided(books(), Verdict::Review)
        ));
    }
}
