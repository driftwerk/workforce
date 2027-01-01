//! The one gated executor behind every MCP surface the hub serves: the rounds
//! of the CLIs it spawns and the remote MCP external clients reach. A call
//! runs through the same policy → capability → cascade → secret-marker →
//! sentinel → access chain the agent runner applies, inside the scope of the
//! principal it is made for, and its result is tokenised before it leaves.
//!
//! What differs is how a call that needs a person's approval is held:
//! remote MCP parks it for the caller to decide with `approval.decide`
//! ([`ApprovalMode::Park`]); a CLI round holds the call open on its turn's
//! approval ledger until the person answers ([`ApprovalMode::Hold`]).

use std::sync::Arc;
use std::time::{Duration, Instant};
use workforce_agent::runner::AgentRunner;

use async_trait::async_trait;
use parking_lot::Mutex;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::info;
use uuid::Uuid;

use workforce_agent::llm::types::ContentBlock;
use workforce_agent::runner::{
    approval_detail, approval_route, await_approval, deliver_generated, held_prompt, loaded_result,
    render_viewed, route_approval, scope_turn, ApprovalAsk, ApprovalDecision, ApprovalRouter,
    PermissionWriter, ProgressEvent, RouteResolution, SessionContext, ToolInvocation,
    UNREACHABLE_APPROVER,
};
use workforce_agent::security::external_content::tokenize_for_egress;
use workforce_agent::spill::{capped_tool_output, spill_tool_output, RetrievalSurface};
use workforce_agent::tools::access::ToolAccessSnapshot;
use workforce_agent::tools::approval::{GatedCall, Refusal, TurnApprovals};
use workforce_agent::tools::computer::{
    keep_answer, prompt_options, refused_as, settle, settle_answered, settle_gated, Decision,
    Outcome,
};
use workforce_agent::tools::dispatch::{
    execute_approved, execute_decided, gate_tool_call_decided, gate_tool_call_unattended,
    prepare_allowed, tell_guard_refused, GateOutcome, ToolExecution, ToolGates,
};
use workforce_agent::tools::image_gen::ImageSink;
use workforce_agent::tools::image_view::ImageViewSink;
use workforce_agent::tools::registry::ToolRegistry;
use workforce_agent::tools::Destination;
use workforce_agent::tools::{Tool, ToolResult};
use workforce_agent::turn_journal::{ToolCall, TurnJournal};
use workforce_common::session::SpillConfig;
use workforce_core::policy::{PermissionChoice, PermissionPromptOptions};
use workforce_policy::engine::PolicyEngine;

use crate::approvals::slack::hand_off;
use crate::ephemeral::{Ephemeral, EphemeralRegistry};
use crate::hosts::RoutedApproval;
use crate::mcp::{result_text, McpContent, McpReply, Surface, ToolCallExecutor};
use crate::remote_mcp::fleet::{Fleet, Holdings, Key};
use crate::serve::AgentService;
use crate::subscription::pools::TurnSlot;

const PENDING_CALLS_PER_IDENTITY: usize = 8;
const PENDING_CALL_TTL: Duration = Duration::from_secs(600);

/// What a held call answers when its round ended before it did.
pub(crate) const ROUND_ENDED: &str =
    "The turn this call belonged to has ended, so it did not finish.";

pub const DECIDE_NEXT: &str =
    "Ask the user whether to allow this, then call approval.decide with the request_id and their choice";
pub const ROUTED_NEXT: &str =
    "Designated approvers have been asked in Slack; approval.status reports their decision";

pub fn choice_name(choice: PermissionChoice) -> &'static str {
    match choice {
        PermissionChoice::AllowOnce => "allow_once",
        PermissionChoice::DenyOnce => "deny_once",
        PermissionChoice::AllowAlways => "allow_always",
        PermissionChoice::DenyAlways => "deny_always",
        PermissionChoice::AllowSession => "allow_session",
        PermissionChoice::AllowInFolder => "allow_in_folder",
    }
}

/// What a client trying to answer a card only the person answers is told.
pub const PERSON_ONLY: &str = "Only the person answers this, in Desk on their computer: it uses their own Chrome, or waits while they sign in to a site there.";

/// Whether a prompt offers `choice` to a client; an `always_ask` rule
/// withholds `allow_always`, and a caller must not be able to type it back
/// in. A card only the person in Desk answers ("Sign in for me") offers a
/// client nothing; one whose lasting answer lets the agent work on its own
/// offers everything but that answer.
pub fn offered(options: &PermissionPromptOptions, choice: PermissionChoice) -> bool {
    if options.person_only() {
        return false;
    }
    if choice == PermissionChoice::AllowInFolder && options.allow_scope.is_some() {
        return false;
    }
    match choice {
        PermissionChoice::AllowOnce => options.allow_once,
        PermissionChoice::DenyOnce => options.deny_once,
        PermissionChoice::AllowAlways => options.allow_always,
        PermissionChoice::DenyAlways => options.deny_always,
        PermissionChoice::AllowSession => options.allow_session,
        PermissionChoice::AllowInFolder => options.allow_in_folder.is_some(),
    }
}

/// The choices a prompt offers, as `approval.decide` accepts them.
pub fn choice_names(options: &PermissionPromptOptions) -> Vec<&'static str> {
    [
        PermissionChoice::AllowOnce,
        PermissionChoice::DenyOnce,
        PermissionChoice::AllowAlways,
        PermissionChoice::DenyAlways,
    ]
    .into_iter()
    .filter(|choice| offered(options, *choice))
    .map(choice_name)
    .collect()
}

/// What a call answers when a rule routes its approval but nothing could
/// resume it once the approvers decide.
fn unresumable(approvers: &[String], agent_id: &str) -> String {
    format!(
        "This action needs approval from {}. Ask for it in a normal conversation with {agent_id}, \
         where the approval can resume the action.",
        approvers.join(", ")
    )
}

/// Shape a pending outcome for the caller; the route adds its own fields.
fn pending_payload(
    route: &str,
    request_id: &str,
    tool: &str,
    detail: &str,
    reason: &str,
    expires_in_secs: u64,
    next: &str,
) -> serde_json::Value {
    serde_json::json!({
        "status": "approval_pending",
        "route": route,
        "request_id": request_id,
        "tool": tool,
        "detail": detail,
        "reason": reason,
        "expires_in_secs": expires_in_secs,
        "next": next,
    })
}

/// Where a call came from, as its audit line names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CallOrigin {
    /// An external client under a remote MCP token.
    RemoteToken(Uuid),
    /// A CLI round the hub spawned.
    Round,
    /// A Desk board's sync with Linear or Jira, through this hub's own
    /// tools, as the person who linked it.
    BoardSync,
}

#[derive(Clone)]
pub struct CallAudit {
    pub origin: CallOrigin,
    pub identity_id: String,
    pub agent_id: String,
}

impl CallAudit {
    pub fn record(&self, tool: &str, decision: &str, reason: Option<&str>) {
        let reason = reason.unwrap_or("");
        match self.origin {
            CallOrigin::RemoteToken(token) => info!(
                target: "remote_mcp.audit",
                token = %token,
                identity = %self.identity_id,
                agent = %self.agent_id,
                tool,
                decision,
                reason,
                "remote MCP tool call"
            ),
            CallOrigin::Round => info!(
                target: "mcp.audit",
                identity = %self.identity_id,
                agent = %self.agent_id,
                tool,
                decision,
                reason,
                "round MCP tool call"
            ),
            CallOrigin::BoardSync => info!(
                target: "mcp.audit",
                identity = %self.identity_id,
                agent = %self.agent_id,
                tool,
                decision,
                reason,
                "desk board sync tool call"
            ),
        }
    }
}

/// Where a call runs: the agent's gates, tool surface and access snapshot,
/// as the surface was bound.
#[derive(Clone)]
pub struct CallSite {
    pub gates: ToolGates,
    pub policy: Arc<PolicyEngine>,
    pub surface: Surface,
    pub access: ToolAccessSnapshot,
    pub spill: SpillConfig,
    pub audit: CallAudit,
    /// The caller is a program, not a model: Desk's board sync, by this
    /// hub's own route or a paired device's token. Only then is a file's
    /// chunk ([`workforce_agent::spill::is_file_chunk`]) left unstaged.
    pub program: bool,
}

impl CallSite {
    /// Audit a settled call under the decision its record carries, and shape
    /// its result for the MCP client from `tools`, the surface it ran on.
    fn report(&self, tools: &ToolRegistry, name: &str, held: Held) -> ToolResult {
        let Held { exec, decision } = held;
        // What a call returns arms the turn's guard as a runner's call does.
        if let Some(guard) = &self.gates.content_guard {
            workforce_agent::runner::arm_on_result(
                guard,
                tools,
                name,
                exec.success,
                &exec.output_text,
            );
        }
        // A bank call, or a read-back of a conversation that made one,
        // marks the turn it was made in (as the call itself did, as it
        // ran): nothing later in the turn keeps anything of it.
        if exec.success {
            workforce_agent::personal::calling(name);
            workforce_agent::personal::answered(&exec.output);
        }
        self.audit
            .record(name, decision, exec.deny_reason.as_deref());
        self.shape(tools, name, exec)
    }

    /// A settled call's result as the MCP client receives it. The text is
    /// tokenised on both branches: a credential in a result or an error
    /// becomes a marker under the scoped session, or is redacted when there
    /// is none.
    fn shape(&self, tools: &ToolRegistry, name: &str, exec: ToolExecution) -> ToolResult {
        if exec.is_error {
            let (text, _) = capped_tool_output(
                name,
                (
                    tokenize_for_egress(&exec.output_text, name),
                    serde_json::Value::Null,
                ),
                true,
                &self.spill,
                RetrievalSurface::NONE,
                false,
            );
            return ToolResult::failure(text, exec.duration_ms);
        }
        let output = staged(
            self.program,
            &self.spill,
            tools,
            name,
            exec.output_text,
            exec.output,
        );
        ToolResult::success(tokenised(output, name), exec.duration_ms)
    }
}

/// A settled call's output, staged by the spill as for any caller, except
/// a file's chunk read by a `program` (the board sync): it needs the bytes,
/// not a handle, and no model reads it.
fn staged(
    program: bool,
    spill: &SpillConfig,
    tools: &ToolRegistry,
    name: &str,
    text: String,
    output: serde_json::Value,
) -> serde_json::Value {
    if program && workforce_agent::spill::is_file_chunk(name, &output) {
        return output;
    }
    let outside = workforce_agent::runner::returns_outside_content(tools, name, &text);
    spill_tool_output(
        name,
        text,
        output,
        false,
        spill,
        RetrievalSurface::from_registry(tools),
        outside,
    )
    .1
}

/// `output` with every credential in it tokenised, kept structured when there
/// was none.
fn tokenised(output: serde_json::Value, source: &str) -> serde_json::Value {
    let text = result_text(output.clone());
    let safe = tokenize_for_egress(&text, source);
    match safe == text {
        true => output,
        false => serde_json::Value::String(safe),
    }
}

/// A direct tool call parked on a self-serve approval, holding everything
/// its execution needs once the caller decides.
pub struct PendingCall {
    pub owner: String,
    pub tool_name: String,
    pub input: serde_json::Value,
    pub detail: String,
    pub reason: String,
    pub options: PermissionPromptOptions,
    raised: Instant,
    site: CallSite,
    held: Holdings,
}

impl PendingCall {
    fn new(
        tools: &ToolRegistry,
        tool_name: String,
        input: serde_json::Value,
        reason: String,
        options: PermissionPromptOptions,
        site: CallSite,
    ) -> Self {
        Self {
            owner: site.audit.identity_id.clone(),
            detail: approval_detail(tools, &tool_name, &input),
            tool_name,
            input,
            reason,
            options,
            raised: Instant::now(),
            site,
            held: Holdings::default(),
        }
    }

    pub fn agent_id(&self) -> &str {
        &self.site.audit.agent_id
    }

    pub fn expires_in_secs(&self) -> u64 {
        PENDING_CALL_TTL
            .saturating_sub(self.raised.elapsed())
            .as_secs()
    }

    pub fn payload(&self, request_id: &str) -> serde_json::Value {
        let mut payload = pending_payload(
            "self",
            request_id,
            &self.tool_name,
            &self.detail,
            &self.reason,
            self.expires_in_secs(),
            DECIDE_NEXT,
        );
        payload["options"] = choice_names(&self.options).into();
        payload
    }

    /// Run the parked call as the caller. The gate is consulted again so a
    /// capability or rule withdrawn since parking still holds, with the
    /// human's approval standing in for the prompt; secret markers are
    /// substituted and parameters scanned now, so cleartext never waits in
    /// memory.
    pub async fn run(&self) -> ToolResult {
        let site = &self.site;
        let tools = site.surface.now();
        let exec = execute_approved(
            &site.gates,
            &site.policy,
            &tools,
            &site.access,
            &self.tool_name,
            &self.input,
            None,
        )
        .await;
        site.report(&tools, &self.tool_name, Held::ran(exec))
    }
}

impl Ephemeral for PendingCall {
    fn owner(&self) -> &str {
        &self.owner
    }

    fn started(&self) -> Instant {
        self.raised
    }
}

/// The direct calls parked on their callers' approval, each answered for
/// across the hub's replicas while it waits.
pub struct PendingCalls {
    parked: EphemeralRegistry<PendingCall>,
    fleet: Fleet,
}

impl Default for PendingCalls {
    fn default() -> Self {
        Self::on(Fleet::default())
    }
}

impl PendingCalls {
    pub fn on(fleet: Fleet) -> Self {
        Self {
            parked: EphemeralRegistry::bounded(PENDING_CALLS_PER_IDENTITY, PENDING_CALL_TTL),
            fleet,
        }
    }

    /// Park `call` under a fresh request id, answered for across the fleet
    /// before its pending outcome names the id.
    async fn park(&self, call: PendingCall) -> serde_json::Value {
        let request_id = Uuid::new_v4().to_string();
        call.held
            .hold(&self.fleet, Key::Request(request_id.clone()))
            .await;
        let payload = call.payload(&request_id);
        self.parked.insert_as(request_id, Arc::new(call));
        payload
    }

    pub fn get(&self, request_id: &str, owner: &str) -> Option<Arc<PendingCall>> {
        self.parked.get(request_id, owner)
    }

    /// Claim the owner's parked call, so it is decided once.
    pub fn take(&self, request_id: &str, owner: &str) -> Option<Arc<PendingCall>> {
        self.parked.take(request_id, owner)
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.parked.len()
    }
}

/// Whether the call a routed approval holds can be resumed once its
/// approvers decide.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RouteResume {
    /// In the session the call was made in: a runner turn's, or a remote
    /// caller's. The decision resumes it there.
    InSession,
    /// Nowhere: the round that asked has no runner turn to resume, so a
    /// call that routes is refused and nothing is written.
    Nowhere,
}

/// Where a round's media goes: the sink that renders files its calls stage
/// for viewing, and the one that delivers the files they generate.
#[derive(Clone)]
pub struct MediaSinks {
    pub view: Arc<dyn ImageViewSink>,
    pub deliver: Arc<dyn ImageSink>,
}

/// Everything a round's calls run under, captured once at bind.
#[derive(Clone)]
pub struct McpTurn {
    pub(crate) ctx: SessionContext,
    pub(crate) progress: Option<mpsc::Sender<ProgressEvent>>,
    /// The turn's approval ledger; `None` when nobody can answer a prompt.
    pub(crate) approvals: Option<Arc<TurnApprovals>>,
    pub(crate) patience: Duration,
    /// How long the round's client waits for one call before it gives up.
    pub(crate) client: Duration,
    /// When the work the round is part of is cut off, where that is known.
    pub(crate) ends_at: Option<std::time::Instant>,
    pub(crate) writer: Option<Arc<dyn PermissionWriter>>,
    pub(crate) routed: Option<mpsc::Sender<RoutedApproval>>,
    pub(crate) resume: RouteResume,
    pub(crate) media: MediaSinks,
    /// The model a viewed file is rendered for.
    pub(crate) model: String,
    pub(crate) journal: Option<Arc<dyn TurnJournal>>,
    /// The agent turn's pool permit, given back while a call waits.
    pub(crate) park: Option<TurnSlot>,
    /// Whether each call is reported on `progress` as the turn's own tool
    /// activity: the round is an agent's turn, whose CLI reports none.
    pub(crate) reports: bool,
    /// Ends every call the round still holds when the round ends.
    pub(crate) cancel: CancellationToken,
    pub(crate) invocations: Arc<Mutex<Vec<ToolInvocation>>>,
}

impl McpTurn {
    fn record(&self, invocation: ToolInvocation) {
        self.invocations.lock().push(invocation);
    }

    /// `wait`, run with the turn's pool permit given back when it has one.
    async fn parked<F: std::future::Future>(&self, wait: F) -> F::Output {
        match &self.park {
            Some(slot) => slot.parked(wait).await,
            None => wait.await,
        }
    }

    /// Tell the turn's progress about a call, when the round reports its
    /// calls.
    async fn report(&self, event: impl FnOnce() -> ProgressEvent) {
        if let (true, Some(progress)) = (self.reports, &self.progress) {
            let _ = progress.send(event()).await;
        }
    }

    /// Deliver the media `invocations` generated, and the items the files
    /// they staged for viewing render to.
    async fn media(&self, invocations: &[ToolInvocation], ctx: &SessionContext) -> Vec<McpContent> {
        deliver_generated(self.media.deliver.as_ref(), ctx, invocations).await;
        mcp_items(render_viewed(self.media.view.as_ref(), ctx, invocations, &self.model).await)
    }
}

/// How a call that needs a person's approval waits for one.
pub enum ApprovalMode {
    /// Parked for the remote caller to decide with `approval.decide`, whose
    /// own tools (`bridge`) are the only ones exempt from the gate.
    Park {
        pending: Arc<PendingCalls>,
        routed: mpsc::Sender<RoutedApproval>,
        bridge: Arc<[Arc<dyn Tool>]>,
    },
    /// Held open on the round's turn until the person answers, or refused
    /// when nobody can; every call still held ends with `ends`.
    Hold {
        turn: Arc<McpTurn>,
        ends: CancellationToken,
    },
}

/// Runs a resolved tool exactly as the agent runner would for this principal,
/// inside its session scope.
pub struct GatedExecutor {
    pub site: CallSite,
    pub ctx: SessionContext,
    pub router: Option<Arc<dyn ApprovalRouter>>,
    pub mode: ApprovalMode,
}

/// A settled call's execution and the decision its record carries.
struct Held {
    exec: ToolExecution,
    decision: &'static str,
}

impl Held {
    fn ran(exec: ToolExecution) -> Self {
        let decision = exec.decision();
        Self { exec, decision }
    }

    /// Refused while it waited on a person's approval.
    fn refused(message: String, reason: String) -> Self {
        Self {
            exec: ToolExecution::blocked(message, reason),
            decision: "require_approval",
        }
    }
}

/// Where a gated call stands once the gate and the router have spoken.
enum Gated {
    Settled(Held),
    Routed {
        approval: Box<RoutedApproval>,
        ttl: Duration,
    },
    Ask(Asked),
}

/// A call the gates hold for a person's say: why, whether an "Always"
/// answer may be kept, and the destination of a write the surface gate holds.
struct Asked {
    reason: String,
    allow_save_allow: bool,
    holds: Option<Destination>,
    /// The computer gate's decision, when it is what asks: its card, its
    /// grants and its binding, never a permission rule.
    decided: Option<Decision>,
}

impl GatedExecutor {
    /// The approval bridge's own tools are not gated: they only act on calls
    /// that were already gated, and gating them on approval would need an
    /// approval to give an approval. Only the instances the bridge built
    /// qualify, so a skill that shares their names is gated like any other.
    fn bridged(&self, tool: &Arc<dyn Tool>) -> bool {
        match &self.mode {
            ApprovalMode::Park { bridge, .. } => bridge.iter().any(|own| Arc::ptr_eq(own, tool)),
            ApprovalMode::Hold { .. } => false,
        }
    }

    fn resume(&self) -> RouteResume {
        match &self.mode {
            ApprovalMode::Park { .. } => RouteResume::InSession,
            ApprovalMode::Hold { turn, .. } => turn.resume,
        }
    }

    /// Gate the call on `tools`, run it when the gate allows, and route it
    /// when it needs a person's approval.
    async fn gate_and_route(
        &self,
        tools: &ToolRegistry,
        tool: &Arc<dyn Tool>,
        name: &str,
        input: &serde_json::Value,
    ) -> Gated {
        let site = &self.site;
        // Nobody answers a remote caller's computer asks but a person on a
        // card: a parked call's caller can't decide its own, and a round
        // with no card has nobody. Both are decided as a run with nobody to
        // ask is (`[computer] unattended`).
        let unattended = match &self.mode {
            ApprovalMode::Park { .. } => true,
            ApprovalMode::Hold { turn, .. } => turn.approvals.is_none(),
        };
        let (outcome, decided) = match self.bridged(tool) {
            true => (prepare_allowed(&site.gates, name, input), None),
            false if unattended => {
                gate_tool_call_unattended(&site.gates, &site.policy, tools, name, input)
            }
            false => gate_tool_call_decided(&site.gates, &site.policy, tools, name, input),
        };
        let computer = site.gates.computer_gate.as_deref();
        settle_gated(computer, name, decided.as_ref(), input, &outcome);
        let computer_asks = decided
            .as_ref()
            .filter(|d| !matches!(d.verdict, workforce_core::computer::Verdict::Run { .. }));
        if let (true, Some(_), GateOutcome::RequireApproval { reason, .. }) =
            (unattended, computer_asks, &outcome)
        {
            settle(
                computer,
                name,
                decided.as_ref(),
                input,
                Outcome::Unattended,
                Some(reason),
            );
            tell_guard_refused(&site.gates, tools, name, input);
            tracing::info!(agent = %site.audit.agent_id, tool = %name, "a call needing a person's say was refused: nobody can be asked in this round");
            let reason = format!("{name} needs a person's say on this computer, and nobody can be asked here: {reason}");
            return Gated::Settled(Held::refused(reason.clone(), reason));
        }
        match outcome {
            GateOutcome::Blocked {
                message, reason, ..
            } => {
                tracing::info!(agent = %site.audit.agent_id, tool = %name, "a call was blocked by the agent's gates");
                Gated::Settled(Held::ran(ToolExecution::blocked(message, reason)))
            }
            GateOutcome::Execute { exec_input, .. } => Gated::Settled(Held::ran(
                execute_decided(
                    tools,
                    &site.access,
                    name,
                    input,
                    exec_input,
                    decided.as_ref(),
                )
                .await,
            )),
            GateOutcome::RequireApproval {
                reason,
                allow_save_allow,
                holds,
                trustable,
            } => {
                self.route(
                    tools,
                    name,
                    input,
                    trustable,
                    Asked {
                        reason,
                        allow_save_allow,
                        holds,
                        decided: workforce_agent::tools::computer::asking(decided),
                    },
                )
                .await
            }
        }
    }

    /// Route a call that needs approval the way the runner would: to
    /// designated approvers when a rule says so, else to the person asking,
    /// unless they trusted it for the day and nothing their trust can't
    /// answer asks (`trustable`).
    async fn route(
        &self,
        tools: &ToolRegistry,
        name: &str,
        input: &serde_json::Value,
        trustable: bool,
        asked: Asked,
    ) -> Gated {
        let router = self.router.as_deref();
        let agent_id = &self.site.audit.agent_id;
        let trust = trustable.then_some(tools);
        let trusted = || async {
            let site = &self.site;
            Gated::Settled(Held::ran(
                execute_approved(
                    &site.gates,
                    &site.policy,
                    tools,
                    &site.access,
                    name,
                    input,
                    None,
                )
                .await,
            ))
        };
        let unreachable = || {
            tell_guard_refused(&self.site.gates, tools, name, input);
            tracing::info!(agent = %agent_id, tool = %name, "a call needing approval was refused: none of its approvers can be reached");
            Gated::Settled(Held {
                exec: ToolExecution::blocked(
                    UNREACHABLE_APPROVER.to_string(),
                    UNREACHABLE_APPROVER.to_string(),
                ),
                decision: "deny",
            })
        };
        match self.resume() {
            RouteResume::Nowhere => match approval_route(router, agent_id, name, input, trust) {
                ApprovalDecision::Routed(route) => {
                    tell_guard_refused(&self.site.gates, tools, name, input);
                    tracing::info!(agent = %agent_id, tool = %name, "a call needing approval was refused: nothing here resumes it once approved");
                    let refusal = unresumable(&route.approver_user_ids, agent_id);
                    Gated::Settled(Held::refused(refusal.clone(), refusal))
                }
                ApprovalDecision::DenyUnreachable => unreachable(),
                ApprovalDecision::SelfServe => Gated::Ask(asked),
                ApprovalDecision::Trusted => trusted().await,
            },
            RouteResume::InSession => {
                let guard = self.site.gates.content_guard.as_deref();
                match route_approval(router, agent_id, name, &asked.reason, input, guard, trust) {
                    RouteResolution::Routed {
                        request_id,
                        approver_user_ids,
                        ttl,
                    } => Gated::Routed {
                        approval: Box::new(RoutedApproval {
                            agent_id: agent_id.clone(),
                            request_id,
                            tool_name: name.to_string(),
                            detail: approval_detail(tools, name, input),
                            options: workforce_agent::tools::dispatch::options_for_tool(
                                tools,
                                name,
                                input,
                                held_prompt(
                                    asked.allow_save_allow,
                                    asked.holds,
                                    agent_id,
                                    self.site.gates.surface_allows.clone(),
                                    None,
                                )
                                .0,
                            ),
                            reason: asked.reason,
                            approver_user_ids,
                            requester_user_id: self.site.audit.identity_id.clone(),
                            channel: self.ctx.channel_id.clone(),
                            thread: self.ctx.thread_id.clone(),
                            desk: self.ctx.desk.clone(),
                        }),
                        ttl,
                    },
                    RouteResolution::DenyUnreachable => unreachable(),
                    RouteResolution::SelfServe => Gated::Ask(asked),
                    RouteResolution::Trusted => trusted().await,
                }
            }
        }
    }

    // ── Park ────────────────────────────────────────────────────────────

    /// Run a remote call, parking one that needs approval: with its
    /// designated approvers when a rule routes it, else for the caller to
    /// decide.
    async fn run_parked(
        &self,
        tool: &Arc<dyn Tool>,
        name: &str,
        input: serde_json::Value,
        pending: &Arc<PendingCalls>,
        routed: &mpsc::Sender<RoutedApproval>,
    ) -> ToolResult {
        let site = &self.site;
        let tools = site.surface.now();
        match self.gate_and_route(&tools, tool, name, &input).await {
            Gated::Settled(held) => site.report(&tools, name, held),
            Gated::Routed { approval, ttl } => {
                site.audit
                    .record(name, "require_approval", Some(&approval.reason));
                let mut payload = pending_payload(
                    "routed",
                    &approval.request_id,
                    &approval.tool_name,
                    &approval.detail,
                    &approval.reason,
                    ttl.as_secs(),
                    ROUTED_NEXT,
                );
                payload["approvers"] = approval.approver_user_ids.clone().into();
                hand_off(routed, *approval);
                ToolResult::success(payload, 0)
            }
            Gated::Ask(asked) => {
                site.audit
                    .record(name, "require_approval", Some(&asked.reason));
                let call = PendingCall::new(
                    &tools,
                    name.to_string(),
                    input,
                    asked.reason,
                    PermissionPromptOptions::ask(asked.allow_save_allow),
                    site.clone(),
                );
                ToolResult::success(pending.park(call).await, 0)
            }
        }
    }

    // ── Hold ────────────────────────────────────────────────────────────

    /// Run one call of `turn`'s round: gated, held on the turn's ledger when
    /// it needs approval, and abandoned when the round ends first. Everything
    /// the call does — its result tokenised, its media delivered — happens in
    /// the round's session, under a call of its own.
    async fn run_held(
        &self,
        turn: &McpTurn,
        ends: &CancellationToken,
        tool: &Arc<dyn Tool>,
        name: &str,
        input: serde_json::Value,
    ) -> McpReply {
        let call = ToolCall::new(turn.journal.clone(), input.clone())
            .given_up_after(turn.client)
            .over_by(turn.ends_at);
        // Boxed before the scopes wrap it, so each wrapper holds a pointer
        // rather than another copy of the whole call on the poll stack.
        let held = Box::pin(async {
            let started = Instant::now();
            let tools = self.site.surface.now();
            turn.report(|| ProgressEvent::ToolStart {
                name: name.to_string(),
                round: 0,
                detail: approval_detail(&tools, name, &input),
            })
            .await;
            let held = tokio::select! {
                held = turn.parked(self.hold(turn, &tools, tool, name, &input)) => held,
                _ = ends.cancelled() => return McpReply::text(ROUND_ENDED, true),
            };
            turn.report(|| ProgressEvent::ToolEnd {
                name: name.to_string(),
                success: held.exec.success,
                duration_ms: started.elapsed().as_millis() as u64,
                round: 0,
            })
            .await;
            let invocation = ToolInvocation {
                tool_name: name.to_string(),
                input,
                output: held.exec.output.clone(),
                success: held.exec.success,
                policy_decision: held.decision.to_string(),
                duration_ms: started.elapsed().as_millis() as u64,
                denial_reason: held.exec.deny_reason.clone(),
                error: (!held.exec.success).then(|| held.exec.output_text.clone()),
            };
            if let Some(journal) = &turn.journal {
                journal.finished(call.id(), &invocation).await;
            }
            let loads = held.exec.loads.clone();
            let reply = self.with_loads(
                McpReply::from_result(self.site.report(&tools, name, held)),
                &loads,
            );
            let media = turn
                .media(std::slice::from_ref(&invocation), &self.ctx)
                .await;
            turn.record(invocation);
            McpReply {
                content: reply.content.into_iter().chain(media).collect(),
                ..reply
            }
        });
        self.ctx
            .clone()
            .scope(call.clone().scope(scope_turn(
                turn.progress.clone(),
                turn.approvals.clone(),
                held,
            )))
            .await
    }

    /// `reply` followed by the definitions of the tools its call made
    /// callable on this surface, which the client then reaches through
    /// `tool.call`. Read after the call, which is what registered them, and
    /// taken into the turn's registry first when that only follows the
    /// agent's.
    fn with_loads(&self, reply: McpReply, loads: &[String]) -> McpReply {
        if loads.is_empty() {
            return reply;
        }
        self.site.surface.adopt(loads);
        let tools = self.site.surface.now();
        let reachable: Vec<String> = loads.iter().filter(|l| tools.has(l)).cloned().collect();
        match (reachable.is_empty(), reply.content.as_slice()) {
            (false, [McpContent::Text { text }]) => {
                let (text, _) = loaded_result(&tools, text.clone(), &reachable);
                McpReply::text(text, reply.is_error)
            }
            _ => reply,
        }
    }

    async fn hold(
        &self,
        turn: &McpTurn,
        tools: &ToolRegistry,
        tool: &Arc<dyn Tool>,
        name: &str,
        input: &serde_json::Value,
    ) -> Held {
        match self.gate_and_route(tools, tool, name, input).await {
            Gated::Settled(held) => held,
            Gated::Routed { approval, .. } => {
                match &turn.routed {
                    Some(routed) => hand_off(routed, *approval),
                    None => tracing::warn!(
                        request = %approval.request_id,
                        agent = %approval.agent_id,
                        "routed approval has no delivery queue: the agent is in no registry; its approvers will not be messaged"
                    ),
                }
                Held {
                    exec: ToolExecution::routed(),
                    decision: "require_approval",
                }
            }
            Gated::Ask(asked) => self.ask(turn, tools, name, input, asked).await,
        }
    }

    /// Put a self-serve prompt to the person on the turn's card and run the
    /// call once they allow it; with no ledger, nobody could answer.
    async fn ask(
        &self,
        turn: &McpTurn,
        tools: &ToolRegistry,
        name: &str,
        input: &serde_json::Value,
        asked: Asked,
    ) -> Held {
        let site = &self.site;
        let computer = site.gates.computer_gate.as_deref();
        let decided = asked.decided.clone();
        let (options, keeper) = match decided.as_ref() {
            // A computer ask: the gate's card, kept as its grants, never a rule.
            Some(d) => (prompt_options(computer, d), None),
            None => held_prompt(
                asked.allow_save_allow,
                asked.holds,
                &site.audit.agent_id,
                site.gates.surface_allows.clone(),
                turn.writer.clone(),
            ),
        };
        let options =
            workforce_agent::tools::dispatch::options_for_tool(tools, name, input, options);
        let reason = asked.reason;
        let refused = |refusal: Refusal, reason: String| {
            if refusal == Refusal::Unattended {
                tell_guard_refused(&site.gates, tools, name, input);
            }
            let desk = workforce_agent::runner::current_desk();
            Held::refused(refusal.told(&reason, desk.as_ref()), reason)
        };
        let Some(ledger) = &turn.approvals else {
            return refused(Refusal::Unattended, reason);
        };
        let call = GatedCall {
            tool: name.to_string(),
            input: input.clone(),
        };
        let prompt = match ledger.open(call) {
            Ok(prompt) => prompt,
            Err(refusal) => {
                settle(
                    computer,
                    name,
                    decided.as_ref(),
                    input,
                    refused_as(refusal),
                    Some(&reason),
                );
                return refused(refusal, reason);
            }
        };
        let answered = prompt.request_id.clone();
        let detail = approval_detail(tools, name, input);
        let decision = await_approval(
            ApprovalAsk {
                progress: turn.progress.as_ref(),
                agent_id: &site.audit.agent_id,
                tool: name,
                detail: &detail,
                reason: &reason,
                round: 0,
                options,
                writer: keeper.as_deref(),
                requester: Some(&site.audit.identity_id),
            },
            ledger,
            prompt,
            turn.patience,
        )
        .await;
        settle_answered(
            computer,
            name,
            decided.as_ref(),
            input,
            match decision.verdict() {
                Ok(()) => Outcome::Allowed,
                Err(refusal) => refused_as(refusal),
            },
            &answered,
        );
        if let Err(refusal) = decision.verdict() {
            return refused(refusal, reason);
        }
        keep_answer(computer, decided.as_ref(), decision.choice);
        let exec = execute_approved(
            &site.gates,
            &site.policy,
            tools,
            &site.access,
            name,
            input,
            decided.as_ref(),
        )
        .await;
        if exec.is_error {
            ledger.close(decision.call, Refusal::Failed);
        }
        Held::ran(exec)
    }
}

#[async_trait]
impl ToolCallExecutor for GatedExecutor {
    async fn call(
        &self,
        tool: Arc<dyn Tool>,
        name: &str,
        input: serde_json::Value,
    ) -> eyre::Result<McpReply> {
        Ok(match &self.mode {
            ApprovalMode::Park {
                pending, routed, ..
            } => McpReply::from_result(
                self.ctx
                    .clone()
                    .scope(self.run_parked(&tool, name, input, pending, routed))
                    .await,
            ),
            ApprovalMode::Hold { turn, ends } => {
                self.run_held(turn, ends, &tool, name, input).await
            }
        })
    }
}

/// A viewed file's rendered blocks as the items an MCP client can show: text
/// and images as they are, and a document — which MCP carries no native item
/// for — named in text so the model knows it was there.
fn mcp_items(blocks: Vec<ContentBlock>) -> Vec<McpContent> {
    blocks
        .into_iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(McpContent::text(text)),
            ContentBlock::Image { source } => Some(McpContent::Image {
                data: source.data,
                mime_type: source.media_type,
            }),
            ContentBlock::Document { source } => Some(McpContent::text(format!(
                "A {} document was attached, but documents cannot be shown over MCP; \
                 read it with a tool that returns its text.",
                source.media_type
            ))),
            _ => None,
        })
        .collect()
}

/// Where a turn's media goes: files staged by `view_attachment` render
/// into the conversation — the sink itself honours the active model's
/// per-type capability — and every file a tool stages for delivery
/// (charts, diagrams, reports, exports, generated media, WASM skill
/// output) goes to the originating surface: a Slack upload, or a gateway
/// attachment for the web UI and iOS. Neither depends on which `generate_*`
/// tools are enabled.
pub(crate) fn media_sinks(service: &AgentService) -> crate::mcp_gate::MediaSinks {
    let view: Arc<dyn workforce_agent::tools::image_view::ImageViewSink> =
        Arc::new(crate::image_view_sink::HubImageViewSink::new(
            Arc::clone(&service.vision_tiers),
            service.describer.clone(),
            service.transcriber.clone(),
            *service.provider_kind.read(),
            service.video_frames(),
            service.workspace.clone(),
        ));
    let deliver = Arc::new(
        crate::image_sink::HubImageSink::new(
            Arc::clone(&service.surface_registry),
            service.agent_id.as_str(),
            service.image_broadcast.read().clone(),
        )
        .with_sessions(Arc::clone(&service.sessions)),
    );
    crate::mcp_gate::MediaSinks { view, deliver }
}

/// Prepare a freshly-built runner with the shared per-run concerns:
/// the current [`workforce_agent::tools::access::ToolAccess`] filter (if
/// any) and the media sinks. Centralised so every `AgentRunner::new` site
/// wires them identically. (Name kept for call-site stability; scope is
/// broader than tool access.)
pub(crate) fn install_tool_access(service: &AgentService, runner: AgentRunner) -> AgentRunner {
    let runner = match service.tool_access.read().clone() {
        Some(access) => runner.with_tool_access(access),
        None => runner,
    };
    let media = crate::mcp_gate::media_sinks(service);
    runner
        .with_image_view_sink(media.view)
        .with_image_sink(media.deliver)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A client can't answer the sign-in card: only the person in Desk.
    #[test]
    fn a_client_is_offered_nothing_on_the_sign_in_card() {
        let mut options = PermissionPromptOptions::ask(false);
        assert!(offered(&options, PermissionChoice::AllowOnce));
        options.facts = Some(Box::new(workforce_core::computer::ComputerFacts {
            effect: "sign_in".into(),
            why: "Waits while you sign in".into(),
            ..Default::default()
        }));
        assert!(options.person_only());
        for choice in [PermissionChoice::AllowOnce, PermissionChoice::DenyOnce] {
            assert!(!offered(&options, choice), "{choice:?}");
        }
    }

    /// A card that would let the agent work on its own keeps that answer
    /// for the person; a client may still allow it once or deny it.
    #[test]
    fn a_client_answers_an_on_its_own_card_but_never_raises_the_level() {
        let mut options = PermissionPromptOptions::ask(false);
        options.allow_in_folder = Some("devbox".into());
        options.allow_scope = Some(workforce_core::computer::ActionKind::Network);
        assert!(!options.person_only());
        assert!(offered(&options, PermissionChoice::AllowOnce));
        assert!(offered(&options, PermissionChoice::DenyOnce));
        assert!(!offered(&options, PermissionChoice::AllowInFolder));
        options.allow_scope = None;
        assert!(offered(&options, PermissionChoice::AllowInFolder));
    }

    #[test]
    fn choice_names_follow_the_prompt_options() {
        assert_eq!(
            choice_names(&PermissionPromptOptions::ask(true)),
            ["allow_once", "deny_once", "allow_always", "deny_always"]
        );
        assert_eq!(
            choice_names(&PermissionPromptOptions::ask(false)),
            ["allow_once", "deny_once", "deny_always"]
        );
    }
}

#[cfg(test)]
mod staging_tests {
    use super::*;

    /// A file's chunk is left whole only for a program's call; a model's
    /// (a round, an external client) is staged as any other output.
    #[test]
    fn only_a_program_s_call_leaves_a_file_chunk_unstaged() {
        // The process's store, which the first caller installs for good.
        static DIR: std::sync::LazyLock<tempfile::TempDir> = std::sync::LazyLock::new(|| {
            let dir = tempfile::TempDir::new().expect("tempdir");
            workforce_agent::artifacts::set_global_store(
                workforce_agent::artifacts::FsArtifactStore::new(dir.path().to_path_buf())
                    .expect("store"),
            );
            dir
        });
        std::sync::LazyLock::force(&DIR);
        let chunk = serde_json::json!({
            "kind": workforce_agent::spill::FILE_BYTES_KIND,
            "media_type": "image/png",
            "size": 600_000,
            "offset": 0,
            "length": 600_000,
            "data": "A".repeat(800_000),
        });
        // A surface that can read a staged output back.
        let tools = ToolRegistry::new();
        tools.register(crate::mcp_turn::testing::Probe::named(
            workforce_agent::spill::RETRIEVE_TOOL_NAME,
        ));
        let stage = |program| {
            workforce_agent::runner::CURRENT_AGENT_ID.sync_scope("gate-chunk".to_string(), || {
                workforce_agent::runner::CURRENT_SESSION_ID.sync_scope(
                    "gate-chunk-session".to_string(),
                    || {
                        staged(
                            program,
                            &SpillConfig::default(),
                            &tools,
                            "jira.attachment_read",
                            chunk.to_string(),
                            chunk.clone(),
                        )
                    },
                )
            })
        };
        assert_eq!(stage(true), chunk, "the board sync gets the bytes");
        assert_ne!(stage(false), chunk, "a model's call is staged");
    }
}
