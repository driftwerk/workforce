//! `POST /mcp` — the hub as an MCP server for external clients.
//!
//! Every call runs as the token's identity: authenticated live, rate limited
//! per identity, then dispatched through the same policy → capability →
//! cascade → secret-marker → sentinel → access chain the agent runner applies
//! (`workforce_agent::tools::dispatch`), inside the caller's `mcp:<identity>`
//! session scope. Stateless POST with no session id: one JSON body per call,
//! except the calls that wait on an agent turn, which stream to a client that
//! accepts SSE (`super::stream`).

use std::sync::Arc;

use axum::extract::{Path, RawQuery, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::Router;
use tokio::sync::mpsc;

use workforce_agent::tools::registry::ToolRegistry;
use workforce_agent::tools::Tool;
use workforce_common::session::SpillConfig;

use crate::gateway::{check_action_rate_limit, too_many_requests_err, CallerContext, GatewayState};
use crate::hosts::RoutedApproval;
use crate::mcp::{build_mcp_registry, matches_any, McpEndpoint, Surface};
use crate::mcp_gate::{ApprovalMode, CallAudit, CallOrigin, CallSite, GatedExecutor, PendingCalls};
use crate::serve::AgentService;

use super::access::{reachable, reachable_ids, Unreachable};
use super::agent_tools::{agent_tools, AgentToolsContext, ChatTurns};
use super::approvals::approval_tools;
use super::auth::authenticate;
use super::fleet::{self, Fleet, NatsBus};
use super::help::help_tools;
use super::skill_tools::skill_tools;
use super::stream;
use super::talk_tools::talk_tools;

/// The largest JSON-RPC request taken: a tool call's arguments, which may
/// carry a file's text.
const BODY_LIMIT_BYTES: usize = 4 * 1024 * 1024;
/// Outputs above this are staged and replaced with a retrievable handle
/// (when the surface can retrieve it) rather than returned inline.
const RESULT_SPILL_BYTES: usize = 1024 * 1024;
const EXPOSE_ALL: &str = "*";

/// What every remote caller's session channel starts with.
pub const MCP_CHANNEL_PREFIX: &str = "mcp:";

/// The session channel a remote caller's tool calls and `agent.chat` share.
pub fn session_channel(identity_id: &str) -> String {
    format!("{MCP_CHANNEL_PREFIX}{identity_id}")
}

pub struct RemoteMcpState {
    gateway: Arc<GatewayState>,
    agent_tools: Vec<Arc<dyn Tool>>,
    /// How another hub's agent talks to the ones here ([`takes_talks`]).
    talk_tools: Vec<Arc<dyn Tool>>,
    /// The `agent.*` tools `tools_allow` admits, for [`takes_talks`].
    offered_agent_tools: ToolRegistry,
    bridge: Arc<[Arc<dyn Tool>]>,
    pending_calls: Arc<PendingCalls>,
    routed: mpsc::Sender<RoutedApproval>,
    /// When each `(agent, person)` last had its offered adapters loaded
    /// ([`load_offered_adapters`]).
    adapters_checked: AdapterChecks,
}

/// How long a person's offered adapters, once looked at, are left before
/// they are looked at again: so a key they add is picked up within it, and
/// one that can't load is tried (and logged) once in it, not every request.
pub(crate) const ADAPTERS_RECHECK: std::time::Duration = std::time::Duration::from_secs(60);

/// When each `(agent, person)` last had its adapters looked at.
pub(crate) type AdapterChecks = crate::recent::Recent<(String, String), ()>;

/// A fresh [`AdapterChecks`], each kept [`ADAPTERS_RECHECK`].
pub(crate) fn adapter_checks() -> AdapterChecks {
    crate::recent::Recent::new(ADAPTERS_RECHECK)
}

impl RemoteMcpState {
    pub fn new(gateway: Arc<GatewayState>) -> Arc<Self> {
        let (fleet, inbox) = match &gateway.nats {
            Some(nats) => {
                let (bus, inbox) = NatsBus::new(nats.clone());
                (Fleet::over(Arc::new(bus)), Some(inbox))
            }
            None => (Fleet::default(), None),
        };
        let pending_calls = Arc::new(PendingCalls::on(fleet.clone()));
        let routed = gateway.registry.routed_delivery();
        let ctx = Arc::new(AgentToolsContext {
            gateway: Arc::clone(&gateway),
            turns: Arc::new(ChatTurns::default()),
            pending_calls: Arc::clone(&pending_calls),
            routed: routed.clone(),
            config: gateway.remote_mcp.clone(),
            identity_store: gateway.identity_store.clone(),
            sentinel: gateway.sentinel.clone(),
            fleet,
        });
        if let Some(inbox) = inbox {
            fleet::serve(Arc::downgrade(&ctx), inbox);
        }
        let bridge: Arc<[Arc<dyn Tool>]> = approval_tools(Arc::clone(&ctx)).into();
        let mut tools = agent_tools(Arc::clone(&ctx));
        tools.extend(bridge.iter().cloned());
        let talk_tools = talk_tools(Arc::clone(&ctx));
        tools.extend(skill_tools(ctx));
        tools.extend(help_tools());
        let offered_agent_tools = curated_surface(
            &ToolRegistry::new(),
            &tools,
            &gateway.remote_mcp.tools_allow,
        );
        Arc::new(Self {
            gateway,
            agent_tools: tools,
            talk_tools,
            offered_agent_tools,
            bridge,
            pending_calls,
            routed,
            adapters_checked: adapter_checks(),
        })
    }

    /// Whether `person`'s offered adapters on `agent` are due a look, and
    /// if so marks them looked at now, so concurrent requests load once.
    fn adapters_due(&self, agent: &str, person: &str) -> bool {
        self.adapters_checked
            .due((agent.to_string(), person.to_string()), ())
    }

    /// The tools one agent exposes remotely: its registry plus the `agent.*`
    /// collaboration tools, filtered by `[remote_mcp] tools_allow`. Rebuilt
    /// per request so a skill enabled mid-session is visible at once.
    fn surface_for(&self, service: &AgentService) -> Arc<ToolRegistry> {
        Arc::new(curated_surface(
            &service.tools,
            &self.agent_tools,
            &self.gateway.remote_mcp.tools_allow,
        ))
    }
}

/// The tool a talk stands in for: who may not use it isn't given talks.
const CHAT: &str = "agent.chat";

/// Why an agent takes no talks, as `GET /mcp/agents` says it and a hub that
/// links this one reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoTalks {
    /// The hub's admin has them off, or offers no `agent.chat`.
    OffHere,
    /// `agent.chat` to it would be refused, or ask first, for this caller with
    /// this token, by a rule about them or about everyone, or it is no longer
    /// here.
    NotForPerson,
}

/// Whether `service`'s agent may be talked to by `identity_id`'s agents on
/// other hubs, with a token held to a member or not: the hub's admin lets
/// them, and their own `agent.chat` to it would run now without asking
/// anyone.
fn takes_talks(
    remote: &RemoteMcpState,
    service: &AgentService,
    identity_id: &str,
    as_member: bool,
) -> Result<(), NoTalks> {
    if !remote.gateway.remote_mcp.talks || !remote.offered_agent_tools.has(CHAT) {
        return Err(NoTalks::OffHere);
    }
    let agent = service.agent_id.to_string();
    let scope = workforce_agent::runner::SessionContext {
        key: Some(session_channel(identity_id)),
        user_id: Some(identity_id.to_string()),
        agent_id: Some(agent.clone()),
        ..Default::default()
    };
    let runs = scope.sync_scope(|| {
        workforce_agent::tools::dispatch::would_execute(
            &call_gates(service, as_member),
            &service.policy,
            &remote.offered_agent_tools,
            &service.tool_access_snapshot(),
            CHAT,
            &serde_json::json!({ "message": "Hello", "agent_id": agent }),
        )
    });
    runs.then_some(()).ok_or(NoTalks::NotForPerson)
}

/// The gates a remote call to `service` runs through: for a token a paired
/// device made, a member's.
fn call_gates(
    service: &AgentService,
    as_member: bool,
) -> workforce_agent::tools::dispatch::ToolGates {
    let mut gates = service.tool_gates(crate::desk_surface::allows());
    gates.board_sync = as_member;
    if as_member {
        held_to_member(&mut gates);
    }
    gates
}

/// The hub tool kept off every remote surface, see [`curated_surface`].
const HIDDEN_AGENT_SHOW: &str = "agent.show";

/// `tools` and `extra` filtered by `patterns` as `build_mcp_registry` reads
/// them, with `["*"]` meaning everything.
pub fn curated_surface(
    tools: &ToolRegistry,
    extra: &[Arc<dyn Tool>],
    patterns: &[String],
) -> ToolRegistry {
    let everything = patterns.iter().any(|p| p == EXPOSE_ALL);
    let surface = build_mcp_registry(tools, if everything { &[] } else { patterns });
    // The hub's `agent.show` shows any agent, its prompt among it, whatever
    // the agent's access policy: remotely, `agent.list` names the agents a
    // caller may reach, and nothing names the others.
    surface.unregister(HIDDEN_AGENT_SHOW);
    extra
        .iter()
        .filter(|tool| everything || matches_any(tool.name(), patterns))
        .for_each(|tool| surface.register(Arc::clone(tool)));
    surface
}

/// Loads into `service`'s registry, as the caller, each configured built-in
/// adapter whose tools `patterns` (`[remote_mcp] tools_allow`) offer and
/// that isn't there yet, as a turn of theirs or this hub's own board sync
/// loads it. A key a person keeps for themselves (`users/{uid}/skills/…`)
/// is never seen at boot, so without this a restart leaves remote MCP
/// without that adapter's tools until some turn happens to load it.
/// When every offered adapter is registered nothing is read; otherwise the
/// caller's vault paths are listed (in memory) to see which they hold. The
/// caller ([`RemoteMcpState::adapters_due`]) does this at most once a
/// minute per person and agent. The first person to load an adapter sets
/// the instances it lists, as a turn's load does; each call still resolves
/// its caller's own key, address and identity.
fn load_offered_adapters(service: &AgentService, identity_id: &str, patterns: &[String]) {
    let everything = patterns.iter().any(|p| p == EXPOSE_ALL);
    let offered = |tool: &str| {
        // Opt-in only, as at boot.
        crate::skill_loader::skill_of_tool(tool) != Some("obscura")
            && (everything || matches_any(tool, patterns))
    };
    workforce_agent::runner::CURRENT_USER_ID.sync_scope(identity_id.to_string(), || {
        crate::skill_loader::ensure_adapters_loaded(service, offered)
    });
}

/// What the plain route's 403 says when the default agent does not admit
/// the caller. A client of this hub (a Desk's board sync) knows it by these
/// words and goes on to the agents it may reach, so they are kept as they
/// are.
pub const DEFAULT_NOT_ADMITTED: &str = "this hub's default agent does not admit you; connect to /mcp/agents/{agent_id} for an agent you can use";

/// A hub that serves none of this answers with it, and one that links it
/// reads it: links from other hubs are off, not the hub too old for them.
pub const NOT_ENABLED: &str = "remote MCP is not enabled on this install";

pub fn router(remote: Arc<RemoteMcpState>) -> Router {
    let routes = Router::new()
        .route(
            "/mcp",
            post(serve_default)
                .get(method_not_allowed)
                .delete(session_closed),
        )
        .route("/mcp/agents", axum::routing::get(list_agents))
        .route(
            "/mcp/agents/{agent_id}",
            post(serve_agent)
                .get(method_not_allowed)
                .delete(session_closed),
        )
        .with_state(remote);
    crate::gateway::secured(routes, BODY_LIMIT_BYTES)
}

/// `GET /mcp/agents`: the agents the token's person may reach here, each
/// served at `/mcp/agents/{id}`, and which is the default (`/mcp`). What a
/// client (a Desk's board sync) picks from when the default agent lacks the
/// tools it needs. Ids, and whether the person's agents elsewhere may talk to
/// each (`talks`, with `no_talks` saying why not: [`NoTalks`]): each agent's
/// tools are its own `tools/list`.
async fn list_agents(State(remote): State<Arc<RemoteMcpState>>, headers: HeaderMap) -> Response {
    let gateway = &remote.gateway;
    if !gateway.remote_mcp.enabled {
        return (StatusCode::NOT_FOUND, NOT_ENABLED).into_response();
    }
    let caller = match authenticate(gateway, &headers) {
        Ok(caller) => caller,
        Err(refusal) => return refusal.into_response(),
    };
    let identity_id = caller.identity.id.to_string();
    let limited = CallerContext {
        identity_id: Some(identity_id.clone()),
        ..Default::default()
    };
    if let Err(retry_after) = check_action_rate_limit(gateway.action_limiter.as_ref(), &limited) {
        return too_many_requests_err(retry_after).into_response();
    }
    let default_id = gateway.registry.default_id().to_string();
    let agents: Vec<serde_json::Value> = reachable_ids(gateway, &identity_id)
        .into_iter()
        .map(|id| {
            let talks = gateway
                .registry
                .get(&id)
                .ok_or(NoTalks::NotForPerson)
                .and_then(|s| takes_talks(&remote, &s, &identity_id, caller.as_member));
            let mut agent = serde_json::json!({
                "default": id == default_id,
                "id": id,
                "talks": talks.is_ok(),
            });
            if let Err(why) = talks {
                agent["no_talks"] = serde_json::json!(why);
            }
            agent
        })
        .collect();
    axum::Json(serde_json::json!({ "agents": agents })).into_response()
}

async fn method_not_allowed() -> StatusCode {
    StatusCode::METHOD_NOT_ALLOWED
}

async fn session_closed() -> StatusCode {
    StatusCode::OK
}

async fn serve_default(
    State(remote): State<Arc<RemoteMcpState>>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
    body: String,
) -> Response {
    serve(&remote, None, query.as_deref(), &headers, &body).await
}

async fn serve_agent(
    State(remote): State<Arc<RemoteMcpState>>,
    Path(agent_id): Path<String>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
    body: String,
) -> Response {
    serve(&remote, Some(&agent_id), query.as_deref(), &headers, &body).await
}

/// Whether a request's query carries the board sync's mark
/// (`workforce_core::desk::BOARD_SYNC_CALLER`), which a hub's sync of a
/// linked hub puts on every call. Any client could add it: it is no
/// credential, and grants nothing the person can't already read (an
/// attachment opens through `jira.get_attachment` too). It only keeps a
/// program's chunked byte readers off a model's client that doesn't ask;
/// what the hub's defaults hold is lifted by a paired device's token alone.
fn marked_as_board_sync(query: Option<&str>) -> bool {
    query.is_some_and(|q| {
        q.split('&')
            .any(|p| p == workforce_core::desk::BOARD_SYNC_CALLER)
    })
}

/// `surface` without a program's tools
/// ([`workforce_agent::tools::access::PROGRAM_ONLY_TOOLS`]): what a caller
/// that is neither a paired device nor the board sync is offered.
fn without_program_tools(surface: &ToolRegistry) {
    for name in workforce_agent::tools::access::PROGRAM_ONLY_TOOLS {
        surface.unregister(name);
    }
}

async fn serve(
    remote: &RemoteMcpState,
    agent_id: Option<&str>,
    query: Option<&str>,
    headers: &HeaderMap,
    body: &str,
) -> Response {
    let gateway = &remote.gateway;
    if !gateway.remote_mcp.enabled {
        return (StatusCode::NOT_FOUND, NOT_ENABLED).into_response();
    }
    let caller = match authenticate(gateway, headers) {
        Ok(caller) => caller,
        Err(refusal) => return refusal.into_response(),
    };
    let identity_id = caller.identity.id.to_string();
    let limited = CallerContext {
        identity_id: Some(identity_id.clone()),
        ..Default::default()
    };
    if let Err(retry_after) = check_action_rate_limit(gateway.action_limiter.as_ref(), &limited) {
        return too_many_requests_err(retry_after).into_response();
    }
    let service = match reachable(gateway, &identity_id, agent_id) {
        Ok(service) => service,
        // The plain route serves the default agent: one that does not admit
        // the caller leaves them nothing to call through it.
        Err(Unreachable::Denied(_)) if agent_id.is_none() => {
            return (StatusCode::FORBIDDEN, DEFAULT_NOT_ADMITTED).into_response()
        }
        // A named agent the caller may not use reads as one that is not
        // there, so ids cannot be probed.
        Err(_) => return (StatusCode::NOT_FOUND, "unknown agent").into_response(),
    };
    let ctx = match crate::remote_mcp::session_context::session_context(&service, &identity_id)
        .await
    {
        Ok(ctx) => ctx,
        Err(e) => {
            tracing::warn!(error = %e, identity = %identity_id, "remote MCP session unavailable");
            return (StatusCode::INTERNAL_SERVER_ERROR, "session unavailable").into_response();
        }
    };
    // A program, not a model: Desk's board sync, by a paired device's token
    // or a hub's sync of its linked hub. Only a program is offered the
    // file-byte readers, or has a file's chunk left whole.
    let program = caller.as_member || marked_as_board_sync(query);
    if remote.adapters_due(&service.agent_id.to_string(), &identity_id) {
        load_offered_adapters(&service, &identity_id, &gateway.remote_mcp.tools_allow);
    }
    let mut surface = remote.surface_for(&service);
    if caller.as_member {
        surface = Arc::new(device_surface(&surface));
    }
    if takes_talks(remote, &service, &identity_id, caller.as_member).is_ok() {
        remote
            .talk_tools
            .iter()
            .for_each(|tool| surface.register(Arc::clone(tool)));
    }
    let mut access = service.tool_access_snapshot();
    if !program {
        without_program_tools(&surface);
        access = access.for_a_turn();
    }
    let gates = call_gates(&service, caller.as_member);
    let executor = GatedExecutor {
        site: CallSite {
            gates,
            policy: Arc::clone(&service.policy),
            surface: Surface::Fixed(Arc::clone(&surface)),
            access,
            spill: remote_spill_config(service.current_spill_config()),
            audit: CallAudit {
                origin: CallOrigin::RemoteToken(caller.token.id),
                identity_id,
                agent_id: service.agent_id.to_string(),
            },
            program,
        },
        ctx,
        router: service.approval_router.read().clone(),
        mode: ApprovalMode::Park {
            pending: Arc::clone(&remote.pending_calls),
            routed: remote.routed.clone(),
            bridge: Arc::clone(&remote.bridge),
        },
    };
    let instructions = instructions(&surface, &service.agent_id.to_string());
    // The executor scopes each call's full session context, so the endpoint
    // carries no identity of its own.
    let endpoint = McpEndpoint::new(
        Surface::Fixed(surface),
        format!("workforce-{}", service.agent_id),
        Some(instructions),
        Arc::new(executor),
    );
    if stream::streamed(headers, body) {
        let body = body.to_string();
        return stream::respond(
            async move { endpoint.handle(&body).await },
            stream::KEEPALIVE,
        );
    }
    match endpoint.handle(body).await {
        Some(response) => (
            StatusCode::OK,
            [(axum::http::header::CONTENT_TYPE, "application/json")],
            response,
        )
            .into_response(),
        None => StatusCode::ACCEPTED.into_response(),
    }
}

/// What a token a paired device minted may call besides the board sync's
/// own Jira, Linear and identity tools (`workforce_core::desk::BOARD_SYNC_*_TOOLS`),
/// by exact name, within what the hub exposes anyway. Never `agent.*` (a
/// delegated turn runs with the person's own role; `talk.*`, whose turns are
/// held to a member, is added by [`takes_talks`]), `approval.*`, `vault.*`,
/// `jira.api`, a delete, an assign tool or a bulk change. (A board's Take it
/// assigns an issue only to the person, through `jira.update_issue` or
/// `linear.issue_update`, which the sync already calls.)
pub const DEVICE_SURFACE_EXTRA: &[&str] = &["help", "identity.whoami"];

/// `surface` narrowed to the device surface, by exact names only.
fn device_surface(surface: &ToolRegistry) -> ToolRegistry {
    let narrowed = ToolRegistry::empty_like(surface);
    workforce_core::desk::board_sync_tools()
        .chain(DEVICE_SURFACE_EXTRA.iter().copied())
        .filter_map(|name| surface.get(name))
        .for_each(|tool| narrowed.register(tool));
    narrowed
}

/// `gates` for a token a paired device minted: scored as a member whatever
/// the person's role. A gate that can't be held to that is replaced by one
/// refusing every privileged call, so the token never carries an admin's
/// powers.
fn held_to_member(gates: &mut workforce_agent::tools::dispatch::ToolGates) {
    gates.role = Some("member".to_string());
    gates.capability_gate = Some(
        gates
            .capability_gate
            .as_ref()
            .and_then(|g| g.as_member())
            .unwrap_or_else(|| Arc::new(NoPrivilegedCalls)),
    );
}

/// Refuses every call that needs a capability.
struct NoPrivilegedCalls;

impl workforce_agent::runner::CapabilityGate for NoPrivilegedCalls {
    fn deny_reason(
        &self,
        _user_id: &str,
        _agent_id: &str,
        tool: &str,
        input: &serde_json::Value,
    ) -> Option<String> {
        crate::authz::tool_capability(tool, input).map(|_| {
            format!("{tool} needs an administrator; a token a device minted acts as a member")
        })
    }
}

fn remote_spill_config(agent: SpillConfig) -> SpillConfig {
    SpillConfig {
        threshold_bytes: agent.threshold_bytes.max(RESULT_SPILL_BYTES),
        max_inline_bytes: agent.max_inline_bytes.max(RESULT_SPILL_BYTES),
        ..agent
    }
}

fn instructions(surface: &ToolRegistry, agent_id: &str) -> String {
    let mut families: Vec<String> = surface
        .names()
        .iter()
        .map(|n| crate::failed_tools::tool_family(n).to_string())
        .collect();
    families.sort();
    families.dedup();
    format!(
        "Workforce agent `{agent_id}` over remote MCP ({} tools; families: {}). Every call runs as you, \
         under your workforce permissions — a denied call names the capability you lack. Use agent.chat \
         to ask this hub's agents questions or delegate work (agent.poll for turns that outlive the wait), \
         agent.history to reread a session, and agent.list to see who is here. A call that needs your \
         approval comes back pending with a request_id: ask the user, then answer with approval.decide. \
         help serves this install's documentation.",
        surface.len(),
        families.join(", ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote_mcp::testing::{fixture, issue, TokenShape};
    use axum::body::Body;
    use axum::http::Request;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use tower::ServiceExt;
    use workforce_agent::runner::{CapabilityGate, CascadeState, PermissionGate, CURRENT_USER_ID};
    use workforce_agent::tools::access::ToolAccessSnapshot;
    use workforce_agent::tools::approval::testing::RecordingTool;
    use workforce_agent::tools::dispatch::ToolGates;
    use workforce_common::sentinel_config::SentinelConfig;
    use workforce_common::settings::RemoteMcpConfig;

    /// The default surface offers every tool Desk's board sync calls, by
    /// exact name, and none of either system's raw, delete or bulk tools.
    #[test]
    fn the_default_surface_offers_board_sync_by_name() {
        let allow = RemoteMcpConfig::DEFAULT_TOOLS_ALLOW;
        for tool in workforce_core::desk::BOARD_SYNC_JIRA_TOOLS
            .iter()
            .chain(workforce_core::desk::BOARD_SYNC_JIRA_PICK_TOOLS)
            .chain(workforce_core::desk::BOARD_SYNC_LINEAR_TOOLS)
            .chain(workforce_core::desk::BOARD_SYNC_GITHUB_TOOLS)
            .chain(workforce_core::desk::BOARD_SYNC_GITHUB_PICK_TOOLS)
            .chain(workforce_core::desk::BOARD_SYNC_WORKSPACE_TOOLS)
            .chain(workforce_core::desk::BOARD_SYNC_VIEW_TOOLS)
            .chain(workforce_core::desk::BOARD_SYNC_ORDER_TOOLS)
        {
            assert!(allow.contains(tool), "{tool} is not offered by default");
        }
        for wide in [
            "jira.*",
            "linear.*",
            "github.*",
            "github.api",
            "github.pr_merge",
            "github.branch_delete",
            "jira.api",
            "jira.delete_issue",
            "linear.issue_bulk_update",
        ] {
            assert!(!allow.contains(&wide), "{wide} is offered by default");
        }
    }
    use workforce_policy::engine::PolicyEngine;

    use crate::mcp_turn::testing::text_of;
    use async_trait::async_trait;
    use uuid::Uuid;
    use workforce_agent::runner::{
        ApprovalDecision, ApprovalRoute, ApprovalRouteCtx, ApprovalRouter, PendingApprovalCore,
        SessionContext, UNREACHABLE_APPROVER,
    };
    use workforce_agent::tools::ToolResult;
    use workforce_core::types::AgentId;
    use workforce_identity::store::IdentityStore;
    use workforce_identity::types::{Identity, IdentityRole};

    struct Named(&'static str);

    #[async_trait]
    impl Tool for Named {
        fn name(&self) -> &str {
            self.0
        }
        fn description(&self) -> &str {
            "fixture"
        }
        fn input_schema(&self) -> serde_json::Value {
            serde_json::json!({ "type": "object" })
        }
        async fn execute(&self, _input: serde_json::Value) -> eyre::Result<ToolResult> {
            Ok(ToolResult::success(serde_json::json!({ "ran": self.0 }), 0))
        }
    }

    /// Reports the identity the call ran under and counts executions.
    struct WhoAmI {
        runs: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl Tool for WhoAmI {
        fn name(&self) -> &str {
            "test.whoami"
        }
        fn description(&self) -> &str {
            "who"
        }
        fn input_schema(&self) -> serde_json::Value {
            serde_json::json!({ "type": "object" })
        }
        async fn execute(&self, _input: serde_json::Value) -> eyre::Result<ToolResult> {
            self.runs.fetch_add(1, Ordering::SeqCst);
            let who = CURRENT_USER_ID
                .try_with(|u| u.clone())
                .unwrap_or_else(|_| "<unscoped>".into());
            Ok(ToolResult::success(
                serde_json::json!({ "identity": who }),
                0,
            ))
        }
    }

    fn registry(names: &[&'static str]) -> ToolRegistry {
        let registry = ToolRegistry::new();
        names
            .iter()
            .for_each(|n| registry.register(Arc::new(Named(n))));
        registry
    }

    #[test]
    fn a_star_exposes_the_whole_registry() {
        let source = registry(&["exec.run", "vault.set", "workflow"]);
        let extra: Vec<Arc<dyn Tool>> = vec![Arc::new(Named("agent.chat"))];
        let all = curated_surface(&source, &extra, &["*".to_string()]);
        assert_eq!(all.len(), 4);
    }

    #[test]
    fn the_agent_tools_are_subject_to_the_allowlist_too() {
        let source = registry(&["workflow"]);
        let extra: Vec<Arc<dyn Tool>> =
            vec![Arc::new(Named("agent.chat")), Arc::new(Named("agent.list"))];
        let without = curated_surface(&source, &extra, &["workflow".to_string()]);
        assert_eq!(without.names(), ["workflow"]);
        let with = curated_surface(
            &source,
            &extra,
            &["workflow".to_string(), "agent.*".to_string()],
        );
        assert_eq!(with.len(), 3);
    }

    #[test]
    fn the_consent_tools_ride_the_default_allowlist_like_the_agent_tools() {
        let source = registry(&["workflow"]);
        let extra: Vec<Arc<dyn Tool>> = vec![
            Arc::new(Named("skill.grant")),
            Arc::new(Named("skill.visibility")),
            Arc::new(Named("skill.transfer")),
            Arc::new(Named("help")),
        ];
        let mut names =
            curated_surface(&source, &extra, &RemoteMcpConfig::default().tools_allow).names();
        names.sort();
        assert_eq!(
            names,
            [
                "help",
                "skill.grant",
                "skill.transfer",
                "skill.visibility",
                "workflow"
            ]
        );
        let without = curated_surface(&source, &extra, &["workflow".to_string()]);
        assert_eq!(without.names(), ["workflow"]);
    }

    /// `agent.show` would name an agent the caller may not reach, with its
    /// prompt: it is on no remote surface, even one that exposes everything.
    #[test]
    fn the_hub_s_agent_show_is_never_on_the_remote_surface() {
        let source = registry(&["agent.show", "agent.create", "workflow"]);
        let extra: Vec<Arc<dyn Tool>> = vec![Arc::new(Named("agent.list"))];
        for patterns in [
            RemoteMcpConfig::default().tools_allow,
            vec!["*".to_string()],
            vec!["agent.show".to_string()],
        ] {
            let names = curated_surface(&source, &extra, &patterns).names();
            assert!(
                !names.iter().any(|n| n == "agent.show"),
                "{patterns:?}: {names:?}"
            );
        }
    }

    #[test]
    fn the_external_skill_tools_ride_the_default_allowlist_but_the_catalog_install_does_not() {
        let source = registry(&[
            "system.install_external_skill",
            "system.uninstall_external_skill",
            "system.list_external_skills",
            "system.publish_external_skill",
            "system.install_catalog_skill",
            "system.disable_skill",
        ]);
        let mut names =
            curated_surface(&source, &[], &RemoteMcpConfig::default().tools_allow).names();
        names.sort();
        assert_eq!(
            names,
            [
                "system.install_external_skill",
                "system.list_external_skills",
                "system.publish_external_skill",
                "system.uninstall_external_skill"
            ]
        );
    }

    #[test]
    fn the_default_allowlist_keeps_shell_and_code_tools_off_the_surface() {
        let source = registry(&[
            "exec.run",
            "code.git",
            "coding.session",
            "jobs",
            "vault.set",
            "vault.get",
            "workflow",
            "playbook",
            "scheduler",
            "wasm_skill.build",
            "slack.post",
        ]);
        let surface = curated_surface(&source, &[], &RemoteMcpConfig::default().tools_allow);
        let mut names = surface.names();
        names.sort();
        assert_eq!(
            names,
            [
                "playbook",
                "scheduler",
                "vault.get",
                "vault.set",
                "wasm_skill.build",
                "workflow"
            ]
        );
    }

    fn request(method: &str, uri: &str, token: Option<&str>) -> Request<Body> {
        let mut builder = Request::builder().method(method).uri(uri);
        if let Some(token) = token {
            builder = builder.header("authorization", format!("Bearer {token}"));
        }
        builder
            .body(Body::from(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#))
            .unwrap()
    }

    #[tokio::test]
    async fn the_routes_are_absent_until_enabled() {
        let fx = fixture(false);
        let app = router(RemoteMcpState::new(Arc::clone(&fx.state)));
        for uri in ["/mcp", "/mcp/agents/anyone"] {
            let resp = app
                .clone()
                .oneshot(request("POST", uri, None))
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{uri}");
        }
    }

    #[tokio::test]
    async fn only_post_carries_the_protocol() {
        let fx = fixture(true);
        let app = router(RemoteMcpState::new(Arc::clone(&fx.state)));
        let get = app
            .clone()
            .oneshot(request("GET", "/mcp", None))
            .await
            .unwrap();
        assert_eq!(get.status(), StatusCode::METHOD_NOT_ALLOWED);
        let delete = app.oneshot(request("DELETE", "/mcp", None)).await.unwrap();
        assert_eq!(delete.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn an_unauthenticated_post_is_refused_before_anything_else() {
        let fx = fixture(true);
        let app = router(RemoteMcpState::new(Arc::clone(&fx.state)));
        let resp = app.oneshot(request("POST", "/mcp", None)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(resp.headers().get("www-authenticate").unwrap(), "Bearer");
    }

    #[tokio::test]
    async fn every_answer_carries_the_security_headers_and_a_body_past_the_limit_is_refused() {
        let fx = fixture(true);
        let app = router(RemoteMcpState::new(Arc::clone(&fx.state)));
        let post = |len: usize| {
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .body(Body::from(vec![b' '; len]))
                .unwrap()
        };
        let within = app.clone().oneshot(post(BODY_LIMIT_BYTES)).await.unwrap();
        assert_eq!(within.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(within.headers()["x-content-type-options"], "nosniff");
        assert_eq!(within.headers()["x-frame-options"], "DENY");
        let past = app.oneshot(post(BODY_LIMIT_BYTES + 1)).await.unwrap();
        assert_eq!(past.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert!(past.headers().contains_key("content-security-policy"));
    }

    #[tokio::test]
    async fn an_authenticated_caller_reaches_agent_resolution() {
        let fx = fixture(true);
        let who = Identity::new("Member", IdentityRole::Member);
        fx.identities.create(&who).unwrap();
        let token = issue(&fx, &who, TokenShape::default());
        let app = router(RemoteMcpState::new(Arc::clone(&fx.state)));
        let resp = app
            .oneshot(request("POST", "/mcp/agents/nobody", Some(&token)))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        let body = axum::body::to_bytes(resp.into_body(), 1024).await.unwrap();
        assert_eq!(&body[..], b"unknown agent");
    }

    /// A hub serving the default agent and `private`, where `private` (or,
    /// with `default_too`, the default agent as well) admits only `member`.
    async fn hub_with_a_private_agent(
        data_dir: &std::path::Path,
        default_too: bool,
    ) -> (crate::remote_mcp::testing::Fixture, Identity, Identity) {
        use workforce_common::settings::{AccessMode, AgentAccessConfig};
        let fx = fixture(true);
        crate::remote_mcp::testing::with_agents(&fx, data_dir, &["default", "private"]).await;
        let member = Identity::new("Member", IdentityRole::Member);
        let other = Identity::new("Other", IdentityRole::Member);
        fx.identities.create(&member).unwrap();
        fx.identities.create(&other).unwrap();
        let only_member = AgentAccessConfig {
            mode: AccessMode::Allowlist,
            allow: vec![member.id.to_string()],
            ..Default::default()
        };
        fx.state
            .access_gate
            .upsert("private".into(), only_member.clone());
        if default_too {
            fx.state.access_gate.upsert("default".into(), only_member);
        }
        (fx, member, other)
    }

    async fn status_and_body(app: &Router, uri: &str, token: &str) -> (StatusCode, String) {
        let resp = app
            .clone()
            .oneshot(request("POST", uri, Some(token)))
            .await
            .unwrap();
        let status = resp.status();
        let body = axum::body::to_bytes(resp.into_body(), 4096).await.unwrap();
        (status, String::from_utf8_lossy(&body).into_owned())
    }

    #[tokio::test]
    async fn an_agent_whose_policy_excludes_the_caller_reads_as_unknown() {
        let tmp = tempfile::tempdir().unwrap();
        let (fx, member, other) = hub_with_a_private_agent(tmp.path(), false).await;
        let app = router(RemoteMcpState::new(Arc::clone(&fx.state)));
        let admitted = issue(&fx, &member, TokenShape::default());
        let excluded = issue(&fx, &other, TokenShape::default());

        let (status, _) = status_and_body(&app, "/mcp/agents/private", &admitted).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            status_and_body(&app, "/mcp/agents/private", &excluded).await,
            (StatusCode::NOT_FOUND, "unknown agent".to_string())
        );
        let (status, _) = status_and_body(&app, "/mcp", &excluded).await;
        assert_eq!(status, StatusCode::OK, "the default agent admits everyone");
    }

    #[tokio::test]
    async fn a_mistyped_agent_never_reaches_the_default_agent() {
        let tmp = tempfile::tempdir().unwrap();
        let (fx, member, _) = hub_with_a_private_agent(tmp.path(), false).await;
        let app = router(RemoteMcpState::new(Arc::clone(&fx.state)));
        let token = issue(&fx, &member, TokenShape::default());
        assert_eq!(
            status_and_body(&app, "/mcp/agents/defualt", &token).await,
            (StatusCode::NOT_FOUND, "unknown agent".to_string())
        );
    }

    #[tokio::test]
    async fn the_plain_route_refuses_a_caller_the_default_agent_excludes() {
        let tmp = tempfile::tempdir().unwrap();
        let (fx, member, other) = hub_with_a_private_agent(tmp.path(), true).await;
        let app = router(RemoteMcpState::new(Arc::clone(&fx.state)));
        let (status, _) =
            status_and_body(&app, "/mcp", &issue(&fx, &member, TokenShape::default())).await;
        assert_eq!(status, StatusCode::OK);
        let (status, body) =
            status_and_body(&app, "/mcp", &issue(&fx, &other, TokenShape::default())).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(body.contains("/mcp/agents/"), "{body}");
    }

    struct FixedCapability(Option<&'static str>);

    impl CapabilityGate for FixedCapability {
        fn deny_reason(
            &self,
            _u: &str,
            _a: &str,
            _t: &str,
            _i: &serde_json::Value,
        ) -> Option<String> {
            self.0.map(str::to_string)
        }
    }

    struct FixedCascade(CascadeState);

    impl PermissionGate for FixedCascade {
        fn evaluate(&self, _u: &str, _a: &str, _t: &str) -> CascadeState {
            self.0
        }

        fn evaluate_without_saved_allows(&self, u: &str, a: &str, t: &str) -> CascadeState {
            self.evaluate(u, a, t)
        }
    }

    /// Everything an executor shares across the calls of one test: parked
    /// calls, the routing rule, and where routed approvals are handed off.
    struct Bridge {
        pending_calls: Arc<PendingCalls>,
        router: Option<Arc<dyn ApprovalRouter>>,
        routed: mpsc::Sender<RoutedApproval>,
        revoked: Arc<AtomicBool>,
        gateway: Arc<GatewayState>,
        fleet: Fleet,
        ctx: std::sync::OnceLock<Arc<AgentToolsContext>>,
        tools: std::sync::OnceLock<Arc<[Arc<dyn Tool>]>>,
    }

    impl Default for Bridge {
        fn default() -> Self {
            Self {
                pending_calls: Arc::new(PendingCalls::default()),
                router: None,
                routed: mpsc::channel(4).0,
                revoked: Arc::new(AtomicBool::new(false)),
                gateway: Arc::clone(&fixture(true).state),
                fleet: Fleet::default(),
                ctx: Default::default(),
                tools: Default::default(),
            }
        }
    }

    impl Bridge {
        /// One replica of `gateway`'s hub, answering what the others on its
        /// fleet ask.
        fn replica(gateway: &Arc<GatewayState>, (fleet, inbox): (Fleet, fleet::Inbox)) -> Self {
            let bridge = Self {
                pending_calls: Arc::new(PendingCalls::on(fleet.clone())),
                gateway: Arc::clone(gateway),
                fleet,
                ..Default::default()
            };
            fleet::serve(Arc::downgrade(bridge.ctx()), inbox);
            bridge
        }

        fn ctx(&self) -> &Arc<AgentToolsContext> {
            self.ctx.get_or_init(|| {
                Arc::new(AgentToolsContext {
                    gateway: Arc::clone(&self.gateway),
                    turns: Arc::new(ChatTurns::default()),
                    pending_calls: Arc::clone(&self.pending_calls),
                    routed: self.routed.clone(),
                    config: RemoteMcpConfig::default(),
                    identity_store: None,
                    sentinel: SentinelConfig::default(),
                    fleet: self.fleet.clone(),
                })
            })
        }

        /// The `approval.*` tools, wired to the same parked calls as the
        /// executor under test and built once, so the surface and the
        /// executor hold the same instances.
        fn tools(&self) -> Arc<[Arc<dyn Tool>]> {
            Arc::clone(
                self.tools
                    .get_or_init(|| approval_tools(Arc::clone(self.ctx())).into()),
            )
        }
    }

    /// A capability gate that starts open and can be shut after a call was
    /// parked, like an admin revoking the capability meanwhile.
    struct RevocableCapability(Arc<AtomicBool>);

    impl CapabilityGate for RevocableCapability {
        fn deny_reason(
            &self,
            _u: &str,
            _a: &str,
            _t: &str,
            _i: &serde_json::Value,
        ) -> Option<String> {
            self.0
                .load(Ordering::SeqCst)
                .then(|| "capability revoked".to_string())
        }
    }

    fn executor(
        surface: Arc<ToolRegistry>,
        deny: Option<&'static str>,
        cascade: CascadeState,
    ) -> GatedExecutor {
        executor_as("alice", surface, deny, cascade, &Bridge::default())
    }

    fn executor_as(
        identity: &str,
        surface: Arc<ToolRegistry>,
        deny: Option<&'static str>,
        cascade: CascadeState,
        bridge: &Bridge,
    ) -> GatedExecutor {
        executor_on("agent", identity, surface, deny, cascade, bridge)
    }

    fn executor_on(
        agent: &str,
        identity: &str,
        surface: Arc<ToolRegistry>,
        deny: Option<&'static str>,
        cascade: CascadeState,
        bridge: &Bridge,
    ) -> GatedExecutor {
        GatedExecutor {
            site: CallSite {
                gates: ToolGates {
                    agent_id: AgentId::new(agent),
                    team_id: None,
                    role: None,
                    capability_gate: Some(match deny {
                        Some(reason) => Arc::new(FixedCapability(Some(reason))),
                        None => Arc::new(RevocableCapability(Arc::clone(&bridge.revoked))),
                    }),
                    permission_gate: Some(Arc::new(FixedCascade(cascade))),
                    surface_allows: None,
                    on_its_own: false,
                    computer_gate: None,
                    arguments: workforce_agent::tools::arguments::ArgumentValidation::default(),
                    board_sync: false,
                    content_guard: None,
                },
                policy: Arc::new(
                    PolicyEngine::from_yaml(
                        "rules:\n  - name: allow-all\n    scope: global\n    tool: \"*\"\n    action: allow\n",
                    )
                    .unwrap(),
                ),
                surface: Surface::Fixed(surface),
                access: ToolAccessSnapshot::default(),
                spill: SpillConfig::default(),
                audit: CallAudit {
                    origin: CallOrigin::RemoteToken(Uuid::nil()),
                    identity_id: identity.into(),
                    agent_id: agent.into(),
                },
                program: false,
            },
            ctx: SessionContext {
                key: Some(session_channel(identity)),
                id: Some("session-1".into()),
                user_id: Some(identity.into()),
                agent_id: Some(agent.into()),
                ..Default::default()
            },
            router: bridge.router.clone(),
            mode: ApprovalMode::Park {
                pending: Arc::clone(&bridge.pending_calls),
                routed: bridge.routed.clone(),
                bridge: bridge.tools(),
            },
        }
    }

    /// A surface with the caller-reporting tool and the `approval.*` bridge.
    fn bridged_surface(bridge: &Bridge) -> (Arc<ToolRegistry>, Arc<AtomicUsize>) {
        let (surface, runs) = whoami_surface();
        bridge
            .tools()
            .iter()
            .for_each(|tool| surface.register(Arc::clone(tool)));
        (surface, runs)
    }

    async fn park_whoami(surface: &Arc<ToolRegistry>, bridge: &Bridge) -> serde_json::Value {
        let exec = executor_as(
            "alice",
            Arc::clone(surface),
            None,
            CascadeState::Ask,
            bridge,
        );
        let (is_error, text) = text_of(&call(surface, exec, "test_whoami").await);
        assert!(
            !is_error,
            "a parked call is a pending outcome, not an error"
        );
        serde_json::from_str(&text).unwrap()
    }

    async fn decide(
        surface: &Arc<ToolRegistry>,
        bridge: &Bridge,
        identity: &str,
        request_id: &str,
        choice: &str,
    ) -> (bool, String) {
        let exec = executor_as(
            identity,
            Arc::clone(surface),
            None,
            CascadeState::Ask,
            bridge,
        );
        let args = serde_json::json!({ "request_id": request_id, "choice": choice });
        text_of(&call_with(surface, exec, "approval_decide", args).await)
    }

    struct StubRouter {
        decision: fn() -> ApprovalDecision,
        store: Arc<dyn crate::hub_core::approvals::PendingApprovalStore>,
    }

    impl ApprovalRouter for StubRouter {
        fn route(&self, _ctx: &ApprovalRouteCtx<'_>) -> ApprovalDecision {
            (self.decision)()
        }

        fn defer(&self, record: &PendingApprovalCore) -> eyre::Result<()> {
            let expires_at = chrono::Utc::now()
                + chrono::Duration::from_std(record.ttl).unwrap_or(chrono::Duration::hours(1));
            self.store.insert_core(record, None, None, expires_at)
        }
    }

    fn endpoint(surface: &Arc<ToolRegistry>, exec: GatedExecutor) -> McpEndpoint {
        McpEndpoint::new(
            Surface::Fixed(Arc::clone(surface)),
            "t".into(),
            None,
            Arc::new(exec),
        )
    }

    async fn call(
        surface: &Arc<ToolRegistry>,
        exec: GatedExecutor,
        tool: &str,
    ) -> serde_json::Value {
        call_with(surface, exec, tool, serde_json::json!({})).await
    }

    async fn call_with(
        surface: &Arc<ToolRegistry>,
        exec: GatedExecutor,
        tool: &str,
        arguments: serde_json::Value,
    ) -> serde_json::Value {
        crate::mcp_turn::testing::call(&endpoint(surface, exec), tool, arguments).await
    }

    fn whoami_surface() -> (Arc<ToolRegistry>, Arc<AtomicUsize>) {
        let runs = Arc::new(AtomicUsize::new(0));
        let surface = ToolRegistry::new();
        surface.register(Arc::new(WhoAmI {
            runs: Arc::clone(&runs),
        }));
        (Arc::new(surface), runs)
    }

    /// An admin's call through a token a device minted is gated as a
    /// member's: a tool needing an admin is refused at `tools/call`, and the
    /// same call through the admin's own token runs.
    #[tokio::test]
    async fn a_device_minted_token_gets_an_admin_no_admin_tools() {
        let identities =
            Arc::new(workforce_identity::sqlite::SqliteIdentityStore::in_memory().unwrap());
        let admin = Identity::new("Admin", IdentityRole::SystemAdmin);
        identities.create(&admin).unwrap();
        let surface = Arc::new(registry(&["agent.create"]));
        let gate: Arc<dyn CapabilityGate> = Arc::new(crate::cap_gate::HubCapabilityGate::new(
            Some(identities as Arc<dyn IdentityStore>),
            Arc::new(parking_lot::RwLock::new(Arc::new(
                crate::authz::CapabilityMatrix::default(),
            ))),
        ));
        let with = |held: bool| {
            let mut exec = executor_as(
                &admin.id.to_string(),
                Arc::clone(&surface),
                None,
                CascadeState::Allow,
                &Bridge::default(),
            );
            exec.site.gates.capability_gate = Some(Arc::clone(&gate));
            if held {
                held_to_member(&mut exec.site.gates);
            }
            exec
        };
        let (is_error, text) = text_of(&call(&surface, with(false), "agent_create").await);
        assert!(!is_error, "{text}");
        let (is_error, text) = text_of(&call(&surface, with(true), "agent_create").await);
        assert!(is_error, "{text}");
        assert!(text.contains("SystemAdmin"), "{text}");
        // A gate that can't be held to a member refuses privileged calls.
        let mut exec = with(false);
        exec.site.gates.capability_gate = Some(Arc::new(FixedCapability(None)));
        held_to_member(&mut exec.site.gates);
        let (is_error, _) = text_of(&call(&surface, exec, "agent_create").await);
        assert!(is_error);
    }

    /// A device's token sees only the board sync's tools: no `agent.*`
    /// (whose turns run with the person's own role), approvals or vault.
    #[test]
    fn a_device_minted_token_sees_only_the_sync_tools() {
        let source = registry(&[
            "jira.search",
            "jira.api",
            "jira.delete_issue",
            "jira.assign_issue",
            "jira.myself",
            "jira.search_users",
            "identity.jira_user_by_my_email",
            "linear.issue_list",
            "linear.viewer",
            "linear.members_list",
            "identity.linear_member_by_my_email",
            "linear.upload_read",
            "linear.issue_bulk_update",
            "linear.document_delete",
            "vault.get",
            "workflow",
            "help",
        ]);
        let extra: Vec<Arc<dyn Tool>> = vec![
            Arc::new(Named("agent.chat")),
            Arc::new(Named("approval.decide")),
        ];
        let full = curated_surface(&source, &extra, &["*".to_string()]);
        let mut names = device_surface(&full).names();
        names.sort();
        assert_eq!(
            names,
            [
                "help",
                "identity.jira_user_by_my_email",
                "identity.linear_member_by_my_email",
                "jira.myself",
                "jira.search",
                "linear.issue_list",
                "linear.upload_read",
                "linear.viewer"
            ]
        );
    }

    #[tokio::test]
    async fn an_allowed_call_runs_as_the_caller() {
        let (surface, runs) = whoami_surface();
        let exec = executor(Arc::clone(&surface), None, CascadeState::Allow);
        let (is_error, text) = text_of(&call(&surface, exec, "test_whoami").await);
        assert!(!is_error);
        let output: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(output["identity"], "alice");
        assert_eq!(runs.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn remote_mcp_result_is_tokenised() {
        const PAT: &str = concat!("ghp_AB", "CDEFGHIJKLMNOPQRSTUVWXYZabcdefghij1234");
        let surface = Arc::new(ToolRegistry::new());
        surface.register(crate::mcp_turn::testing::Probe::answering(
            "probe.leak",
            serde_json::json!({ "token": PAT }),
        ));
        let exec = executor(Arc::clone(&surface), None, CascadeState::Allow);
        let installed = crate::secret_cache::testing::GlobalCache::install(Arc::new(
            crate::secret_cache::InMemorySecretCache::with_defaults(),
        ));
        let response = call(&surface, exec, "probe_leak").await;
        drop(installed);
        let (is_error, text) = text_of(&response);
        assert!(!is_error);
        assert!(!text.contains(PAT), "{text}");
        assert!(
            text.contains("[[secret:"),
            "a marker under the caller's own session: {text}"
        );
    }

    #[tokio::test]
    async fn a_capability_denial_is_an_error_result_and_never_executes() {
        let (surface, runs) = whoami_surface();
        let exec = executor(
            Arc::clone(&surface),
            Some("needs ShellExec"),
            CascadeState::Allow,
        );
        let (is_error, text) = text_of(&call(&surface, exec, "test_whoami").await);
        assert!(is_error);
        assert_eq!(text, "Policy denied: needs ShellExec");
        assert_eq!(runs.load(Ordering::SeqCst), 0);
    }

    /// A skill tool that holds itself behind a human decision. Policy here
    /// allows everything and the cascade says Allow, so the only thing that
    /// can park the call is the tool's own requirement.
    struct GatedSkillTool(&'static str, Arc<AtomicUsize>);

    #[async_trait::async_trait]
    impl Tool for GatedSkillTool {
        fn name(&self) -> &str {
            self.0
        }
        fn description(&self) -> &str {
            "apply a change"
        }
        fn input_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }
        fn approval_requirement(&self) -> Option<String> {
            Some("Required by the skill's own approval gate".to_string())
        }
        async fn execute(&self, _input: serde_json::Value) -> eyre::Result<ToolResult> {
            self.1.fetch_add(1, Ordering::SeqCst);
            Ok(ToolResult::success(serde_json::json!({"applied": true}), 0))
        }
    }

    /// Park a gated tool and report how many times it actually ran.
    async fn park_gated(name: &'static str) -> (serde_json::Value, usize) {
        let bridge = Bridge::default();
        let (surface, _) = bridged_surface(&bridge);
        let ran = Arc::new(AtomicUsize::new(0));
        surface.register(Arc::new(GatedSkillTool(name, Arc::clone(&ran))));
        let exec = executor_as(
            "alice",
            Arc::clone(&surface),
            None,
            CascadeState::Allow,
            &bridge,
        );
        let (is_error, text) = text_of(&call(&surface, exec, name).await);
        assert!(!is_error, "a parked call is pending, not an error: {text}");
        (
            serde_json::from_str(&text).unwrap(),
            ran.load(Ordering::SeqCst),
        )
    }

    /// The gate's exemption is the approval bridge's own tools, not their
    /// names: a skill tool named like one, or merely under `approval.`, is
    /// gated like any other.
    #[tokio::test]
    async fn a_look_alike_skill_tool_does_not_inherit_the_bridge_exemption() {
        for name in ["approval.apply_change", "approval.decide"] {
            let (payload, ran) = park_gated(name).await;
            assert_eq!(payload["status"], "approval_pending", "{name}");
            assert_eq!(ran, 0, "{name}: nothing ran");
        }
    }

    #[tokio::test]
    async fn a_skill_gated_tool_parks_even_when_policy_and_cascade_allow() {
        let (payload, ran) = park_gated("record-keeper.apply_change").await;
        assert_eq!(payload["status"], "approval_pending");
        assert!(
            !payload["options"]
                .as_array()
                .unwrap()
                .iter()
                .any(|o| o.as_str() == Some("always")),
            "a skill gate never offers Always-Allow: {payload}"
        );
        assert_eq!(ran, 0, "nothing ran");
    }

    /// A computer gate that asks about `test.whoami`, and runs it with
    /// nobody to ask or not, as told.
    struct ComputerAsks(bool);

    impl workforce_agent::tools::computer::ComputerGate for ComputerAsks {
        fn decides(&self, tool: &str) -> bool {
            tool == "test.whoami"
        }
        fn verdict(
            &self,
            _: &str,
            _: &workforce_core::computer::Effect,
        ) -> workforce_core::computer::Verdict {
            workforce_core::computer::Verdict::Ask {
                choices: vec![
                    workforce_core::computer::Choice::AllowOnce,
                    workforce_core::computer::Choice::Deny,
                ],
                why: workforce_core::computer::Why::CantBeUndone,
            }
        }
        fn record(&self, _: workforce_agent::tools::computer::Record) {}
        fn unattended_runs(&self) -> bool {
            self.0
        }
    }

    /// A remote caller never answers its own computer ask: it is decided as
    /// a run with nobody to ask, which runs it by default and refuses it
    /// when the agent says so, and nothing is parked for `approval.decide`.
    #[tokio::test]
    async fn a_computer_ask_is_never_parked_for_the_caller_to_answer() {
        for (runs_unattended, ran) in [(true, 1), (false, 0)] {
            let bridge = Bridge::default();
            let (surface, runs) = bridged_surface(&bridge);
            let mut exec = executor_as(
                "alice",
                Arc::clone(&surface),
                None,
                CascadeState::Allow,
                &bridge,
            );
            exec.site.gates.computer_gate = Some(Arc::new(ComputerAsks(runs_unattended)));
            let (is_error, text) = text_of(&call(&surface, exec, "test_whoami").await);
            assert_eq!(runs.load(Ordering::SeqCst), ran, "{text}");
            assert_eq!(is_error, ran == 0, "{text}");
            assert!(!text.contains("approval_pending"), "{text}");
        }
    }

    #[tokio::test]
    async fn an_ask_decision_parks_the_call_for_the_caller() {
        let bridge = Bridge::default();
        let (surface, runs) = bridged_surface(&bridge);
        let payload = park_whoami(&surface, &bridge).await;
        assert_eq!(payload["status"], "approval_pending");
        assert_eq!(payload["route"], "self");
        assert_eq!(payload["tool"], "test.whoami");
        assert_eq!(
            payload["options"],
            serde_json::json!(["allow_once", "deny_once", "allow_always", "deny_always"])
        );
        assert!(payload["reason"].as_str().is_some_and(|r| !r.is_empty()));
        let request_id = payload["request_id"].as_str().unwrap();
        assert!(bridge.pending_calls.get(request_id, "alice").is_some());
        assert!(bridge.pending_calls.get(request_id, "bob").is_none());
        assert_eq!(runs.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_parked_call_runs_as_the_caller_once_allowed() {
        let bridge = Bridge::default();
        let (surface, runs) = bridged_surface(&bridge);
        let parked = park_whoami(&surface, &bridge).await;
        let request_id = parked["request_id"].as_str().unwrap();

        let (is_error, text) = decide(&surface, &bridge, "alice", request_id, "allow_once").await;
        assert!(!is_error, "{text}");
        let output: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(output["identity"], "alice");
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        assert!(bridge.pending_calls.get(request_id, "alice").is_none());

        let (is_error, text) = decide(&surface, &bridge, "alice", request_id, "allow_once").await;
        assert!(is_error);
        assert_eq!(text, "unknown request");
        assert_eq!(runs.load(Ordering::SeqCst), 1, "a decision is consumed");
    }

    #[tokio::test]
    async fn concurrent_decisions_run_a_parked_call_once() {
        let bridge = Bridge::default();
        let (surface, runs) = bridged_surface(&bridge);
        let parked = park_whoami(&surface, &bridge).await;
        let request_id = parked["request_id"].as_str().unwrap();

        let (first, second) = tokio::join!(
            decide(&surface, &bridge, "alice", request_id, "allow_once"),
            decide(&surface, &bridge, "alice", request_id, "allow_once"),
        );
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        assert_ne!(
            first.0, second.0,
            "exactly one decision wins: {first:?} {second:?}"
        );
    }

    #[tokio::test]
    async fn a_parked_call_is_decided_through_its_own_agent() {
        let bridge = Bridge::default();
        let (surface, runs) = bridged_surface(&bridge);
        let parked = park_whoami(&surface, &bridge).await;
        let request_id = parked["request_id"].as_str().unwrap();

        let exec = executor_on(
            "other",
            "alice",
            Arc::clone(&surface),
            None,
            CascadeState::Allow,
            &bridge,
        );
        let args = serde_json::json!({ "request_id": request_id, "choice": "allow_once" });
        let (is_error, text) = text_of(&call_with(&surface, exec, "approval_decide", args).await);
        assert!(is_error);
        assert!(text.contains("belongs to agent agent"), "{text}");
        assert_eq!(runs.load(Ordering::SeqCst), 0);
        assert!(
            bridge.pending_calls.get(request_id, "alice").is_some(),
            "still parked"
        );
    }

    #[tokio::test]
    async fn an_approved_call_is_still_gated_at_execution() {
        let bridge = Bridge::default();
        let (surface, runs) = bridged_surface(&bridge);
        let parked = park_whoami(&surface, &bridge).await;
        let request_id = parked["request_id"].as_str().unwrap();

        bridge.revoked.store(true, Ordering::SeqCst);
        let (is_error, text) = decide(&surface, &bridge, "alice", request_id, "allow_once").await;
        assert!(is_error);
        assert_eq!(text, "Policy denied: capability revoked");
        assert_eq!(runs.load(Ordering::SeqCst), 0);
        assert!(
            bridge.pending_calls.get(request_id, "alice").is_none(),
            "a refused decision still consumes the request"
        );
    }

    #[tokio::test]
    async fn a_direct_call_missing_a_required_field_is_refused_not_parked() {
        let bridge = Bridge::default();
        let (surface, runs) = bridged_surface(&bridge);
        let catalogue = Arc::new(RecordingTool::default());
        surface.register(Arc::clone(&catalogue) as Arc<dyn Tool>);
        let exec = executor_as(
            "alice",
            Arc::clone(&surface),
            None,
            CascadeState::Ask,
            &bridge,
        );
        let (is_error, text) = text_of(&call(&surface, exec, "catalogue_remove_entry").await);
        assert!(is_error, "{text}");
        assert_eq!(
            text,
            "'catalogue.remove_entry' was called without required input `name`, so it did not \
             run and no approval was requested. Call it again with every required field."
        );
        assert_eq!(bridge.pending_calls.len(), 0, "nothing is parked");
        assert!(catalogue.runs().is_empty());
        assert_eq!(runs.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_choice_the_prompt_withholds_is_refused() {
        let bridge = Bridge::default();
        let (surface, runs) = bridged_surface(&bridge);
        let exec = executor_as(
            "alice",
            Arc::clone(&surface),
            None,
            CascadeState::AlwaysAsk,
            &bridge,
        );
        let (_, text) = text_of(&call(&surface, exec, "test_whoami").await);
        let parked: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(
            parked["options"],
            serde_json::json!(["allow_once", "deny_once", "deny_always"])
        );
        let request_id = parked["request_id"].as_str().unwrap();

        let (is_error, text) = decide(&surface, &bridge, "alice", request_id, "allow_always").await;
        assert!(is_error);
        assert_eq!(text, "allow_always is not offered for this prompt");
        assert_eq!(runs.load(Ordering::SeqCst), 0);
        assert!(bridge.pending_calls.get(request_id, "alice").is_some());
    }

    #[tokio::test]
    async fn a_parked_call_denied_never_runs() {
        let bridge = Bridge::default();
        let (surface, runs) = bridged_surface(&bridge);
        let parked = park_whoami(&surface, &bridge).await;
        let request_id = parked["request_id"].as_str().unwrap();

        let (is_error, text) = decide(&surface, &bridge, "alice", request_id, "deny_once").await;
        assert!(!is_error);
        let output: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(output["status"], "denied");
        assert_eq!(output["tool"], "test.whoami");
        assert_eq!(runs.load(Ordering::SeqCst), 0);
        assert!(bridge.pending_calls.get(request_id, "alice").is_none());
    }

    #[tokio::test]
    async fn a_parked_call_is_only_its_callers_to_decide() {
        let bridge = Bridge::default();
        let (surface, runs) = bridged_surface(&bridge);
        let parked = park_whoami(&surface, &bridge).await;
        let request_id = parked["request_id"].as_str().unwrap();

        let (is_error, text) = decide(&surface, &bridge, "bob", request_id, "allow_once").await;
        assert!(is_error);
        assert_eq!(text, "unknown request");
        assert_eq!(runs.load(Ordering::SeqCst), 0);
        assert!(bridge.pending_calls.get(request_id, "alice").is_some());
    }

    /// A call parked on one replica of a hub with `agent` and `other` is
    /// shown and decided from the other as on its own: by its caller only,
    /// through its own agent only, run once, as the caller, where it was
    /// parked.
    async fn a_call_parked_on_one_replica_is_decided_from_another(
        fleets: [(Fleet, fleet::Inbox); 2],
    ) {
        let data = tempfile::tempdir().unwrap();
        let fx = fixture(true);
        crate::remote_mcp::testing::with_agents(&fx, data.path(), &["agent", "other"]).await;
        let [a, b] = fleets.map(|fleet| Bridge::replica(&fx.state, fleet));
        let (surface_a, runs) = bridged_surface(&a);
        let (surface_b, _) = bridged_surface(&b);
        let parked = park_whoami(&surface_a, &a).await;
        let request_id = parked["request_id"].as_str().unwrap();

        let status = executor_as("alice", Arc::clone(&surface_b), None, CascadeState::Ask, &b);
        let args = serde_json::json!({ "request_id": request_id });
        let (is_error, text) =
            text_of(&call_with(&surface_b, status, "approval_status", args).await);
        assert!(!is_error, "{text}");
        let shown: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(shown["kind"], "call");
        assert_eq!(shown["tool"], "test.whoami");

        let (is_error, text) = decide(&surface_b, &b, "bob", request_id, "allow_once").await;
        assert!(is_error);
        assert_eq!(text, "unknown request");
        let elsewhere = executor_on(
            "other",
            "alice",
            Arc::clone(&surface_b),
            None,
            CascadeState::Allow,
            &b,
        );
        let args = serde_json::json!({ "request_id": request_id, "choice": "allow_once" });
        let (is_error, text) =
            text_of(&call_with(&surface_b, elsewhere, "approval_decide", args).await);
        assert!(is_error);
        assert!(text.contains("belongs to agent agent"), "{text}");
        assert_eq!(runs.load(Ordering::SeqCst), 0);

        let (is_error, text) = decide(&surface_b, &b, "alice", request_id, "allow_once").await;
        assert!(!is_error, "{text}");
        let output: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(output["identity"], "alice");
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        assert!(a.pending_calls.get(request_id, "alice").is_none());
        let (is_error, text) = decide(&surface_a, &a, "alice", request_id, "allow_once").await;
        assert!(is_error);
        assert_eq!(text, "unknown request", "a decision is consumed");

        let parked = park_whoami(&surface_a, &a).await;
        let request_id = parked["request_id"].as_str().unwrap();
        let (here, there) = tokio::join!(
            decide(&surface_a, &a, "alice", request_id, "allow_once"),
            decide(&surface_b, &b, "alice", request_id, "allow_once"),
        );
        assert_eq!(runs.load(Ordering::SeqCst), 2);
        assert_ne!(
            here.0, there.0,
            "exactly one decision wins: {here:?} {there:?}"
        );
    }

    #[tokio::test]
    async fn in_memory_a_call_parked_on_one_replica_is_decided_from_another() {
        let replicas = Arc::new(fleet::testing::Replicas::default());
        a_call_parked_on_one_replica_is_decided_from_another([replicas.join(), replicas.join()])
            .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn over_nats_a_call_parked_on_one_replica_is_decided_from_another() {
        if let Some(fleets) = fleet::testing::over_nats().await {
            a_call_parked_on_one_replica_is_decided_from_another(fleets).await;
        }
    }

    #[tokio::test]
    async fn a_routed_ask_persists_the_row_and_hands_delivery_off() {
        let store: Arc<dyn crate::hub_core::approvals::PendingApprovalStore> =
            Arc::new(crate::approvals::SqlitePendingApprovalStore::in_memory().unwrap());
        let (routed_tx, mut routed_rx) = mpsc::channel(4);
        let bridge = Bridge {
            router: Some(Arc::new(StubRouter {
                decision: || {
                    ApprovalDecision::Routed(ApprovalRoute {
                        approver_user_ids: vec!["bob".into()],
                        allow_self_approval: false,
                        ttl: std::time::Duration::from_secs(3600),
                    })
                },
                store: Arc::clone(&store),
            })),
            routed: routed_tx,
            ..Default::default()
        };
        let (surface, runs) = bridged_surface(&bridge);
        let payload = park_whoami(&surface, &bridge).await;
        assert_eq!(payload["status"], "approval_pending");
        assert_eq!(payload["route"], "routed");
        assert_eq!(payload["approvers"], serde_json::json!(["bob"]));
        assert_eq!(payload["expires_in_secs"], 3600);
        let request_id = payload["request_id"].as_str().unwrap();

        let row = store.get(request_id).unwrap().expect("the durable row");
        assert_eq!(row.requester_id, "alice");
        assert_eq!(row.tool_name, "test.whoami");
        assert_eq!(row.session_key, session_channel("alice"));
        assert!(!row.allow_self_approval);
        let handed = routed_rx.recv().await.unwrap();
        assert_eq!(handed.request_id, request_id);
        assert_eq!(handed.agent_id, "agent");
        assert_eq!(handed.approver_user_ids, ["bob"]);
        assert!(bridge.pending_calls.get(request_id, "alice").is_none());
        assert_eq!(runs.load(Ordering::SeqCst), 0);

        let (is_error, text) = decide(&surface, &bridge, "alice", request_id, "allow_once").await;
        assert!(is_error);
        assert_eq!(
            text, "unknown request",
            "no agent holds the store in this harness"
        );
    }

    #[tokio::test]
    async fn an_unreachable_route_denies_without_parking() {
        let store: Arc<dyn crate::hub_core::approvals::PendingApprovalStore> =
            Arc::new(crate::approvals::SqlitePendingApprovalStore::in_memory().unwrap());
        let bridge = Bridge {
            router: Some(Arc::new(StubRouter {
                decision: || ApprovalDecision::DenyUnreachable,
                store,
            })),
            ..Default::default()
        };
        let (surface, runs) = bridged_surface(&bridge);
        let exec = executor_as(
            "alice",
            Arc::clone(&surface),
            None,
            CascadeState::Ask,
            &bridge,
        );
        let (is_error, text) = text_of(&call(&surface, exec, "test_whoami").await);
        assert!(is_error);
        assert_eq!(text, UNREACHABLE_APPROVER);
        assert_eq!(runs.load(Ordering::SeqCst), 0);
    }

    /// Only the board sync's mark, as a whole query pair, marks a call.
    #[test]
    fn the_board_sync_s_mark_is_read_whole() {
        let mark = workforce_core::desk::BOARD_SYNC_CALLER;
        assert!(marked_as_board_sync(Some(mark)));
        assert!(marked_as_board_sync(Some(&format!("x=1&{mark}"))));
        for q in [
            None,
            Some(""),
            Some("caller=desk"),
            Some("caller=desk-board-sync-x"),
        ] {
            assert!(!marked_as_board_sync(q), "{q:?}");
        }
    }

    /// The file-byte readers are a program's: a plain token's client (a
    /// model's, as like as not) is neither offered them nor runs one; the
    /// board sync's marked calls are, as a paired device's are.
    #[tokio::test]
    async fn only_a_program_is_offered_the_file_readers() {
        let tmp = tempfile::tempdir().unwrap();
        let fx = fixture(true);
        let service = crate::serve::testing::plain_service(tmp.path()).await;
        for name in ["jira.attachment_read", "linear.upload_read", "jira.search"] {
            service.tools.register(Arc::new(Named(name)));
        }
        fx.state.registry.insert("default", Arc::clone(&service));
        let who = Identity::new("Member", IdentityRole::Member);
        fx.identities.create(&who).unwrap();
        let token = issue(&fx, &who, TokenShape::default());
        let app = router(RemoteMcpState::new(Arc::clone(&fx.state)));
        let post = |uri: String, body: &'static str| {
            let app = app.clone();
            let token = token.clone();
            async move {
                let resp = app
                    .oneshot(
                        Request::builder()
                            .method("POST")
                            .uri(uri)
                            .header("authorization", format!("Bearer {token}"))
                            .header("content-type", "application/json")
                            .body(Body::from(body))
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(resp.status(), StatusCode::OK);
                let body = axum::body::to_bytes(resp.into_body(), 1 << 20)
                    .await
                    .unwrap();
                serde_json::from_slice::<serde_json::Value>(&body).unwrap()
            }
        };
        let list = r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#;
        let read = r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"jira_attachment_read","arguments":{"attachment_id":"1"}}}"#;
        let names = |v: serde_json::Value| -> Vec<String> {
            v["result"]["tools"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|t| t["name"].as_str().map(str::to_string))
                .collect()
        };
        let mark = workforce_core::desk::BOARD_SYNC_CALLER;
        for plain in ["/mcp".to_string(), "/mcp/agents/default".to_string()] {
            let offered = names(post(plain.clone(), list).await);
            assert!(offered.contains(&"jira_search".to_string()), "{offered:?}");
            assert!(
                !offered
                    .iter()
                    .any(|n| n == "jira_attachment_read" || n == "linear_upload_read"),
                "{plain}: {offered:?}"
            );
            let refused = post(plain.clone(), read).await;
            assert!(
                refused["error"].is_object() || refused["result"]["isError"] == true,
                "{plain}: {refused}"
            );
            let offered = names(post(format!("{plain}?{mark}"), list).await);
            for n in ["jira_attachment_read", "linear_upload_read"] {
                assert!(offered.contains(&n.to_string()), "{plain}: {offered:?}");
            }
        }
    }

    /// A hub's ask before writes never holds a board's own change made
    /// through a paired device's token, and still holds the same change
    /// from a plain token carrying the board sync's mark: the mark is no
    /// credential.
    #[tokio::test]
    async fn only_a_paired_devices_token_lifts_the_defaults_for_a_boards_sync() {
        use crate::remote_mcp::testing::{fixture_with_devices, pair_device};
        let tmp = tempfile::tempdir().unwrap();
        let (fx, devices) = fixture_with_devices(true);
        let service = crate::serve::testing::service_asking_before_writes(tmp.path()).await;
        service
            .tools
            .register(Arc::new(Named("linear.issue_create")));
        fx.state.registry.insert("default", Arc::clone(&service));
        let mut who = Identity::new("Member", IdentityRole::Member);
        fx.identities.create(&who).unwrap();
        let (device, _) = pair_device(&fx, &devices, &mut who, "Member's Mac");
        let devices_token = issue(
            &fx,
            &who,
            TokenShape {
                scopes: vec![
                    crate::remote_mcp::tokens::TOKEN_SCOPE.into(),
                    format!(
                        "{}{}",
                        crate::remote_mcp::tokens::DEVICE_SCOPE_PREFIX,
                        device.id
                    ),
                ],
                ..TokenShape::default()
            },
        );
        let plain_token = issue(&fx, &who, TokenShape::default());
        let app = router(RemoteMcpState::new(Arc::clone(&fx.state)));
        let create = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"linear_issue_create","arguments":{"title":"t"}}}"#;
        let call = |token: String| {
            let app = app.clone();
            async move {
                let mark = workforce_core::desk::BOARD_SYNC_CALLER;
                let resp = app
                    .oneshot(
                        Request::builder()
                            .method("POST")
                            .uri(format!("/mcp?{mark}"))
                            .header("authorization", format!("Bearer {token}"))
                            .header("content-type", "application/json")
                            .body(Body::from(create))
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(resp.status(), StatusCode::OK);
                let body = axum::body::to_bytes(resp.into_body(), 1 << 20)
                    .await
                    .unwrap();
                let reply: serde_json::Value = serde_json::from_slice(&body).unwrap();
                reply["result"]["content"][0]["text"]
                    .as_str()
                    .map(|t| serde_json::from_str::<serde_json::Value>(t).unwrap_or_default())
                    .unwrap_or_default()
            }
        };
        assert_eq!(
            call(devices_token).await["ran"],
            "linear.issue_create",
            "a paired device's board change runs"
        );
        let held = call(plain_token).await;
        assert_eq!(held["status"], "approval_pending", "{held}");
        assert!(
            held["reason"]
                .as_str()
                .is_some_and(|r| r.contains(workforce_policy::engine::DEFAULT_ASK)),
            "{held}"
        );
    }

    /// A person's offered adapters are looked at once a minute, per agent,
    /// whatever the requests in between.
    #[tokio::test]
    async fn a_persons_adapters_are_looked_at_once_in_a_while() {
        let remote = RemoteMcpState::new(Arc::clone(&fixture(true).state));
        assert!(remote.adapters_due("lattice", "sam"));
        assert!(!remote.adapters_due("lattice", "sam"));
        assert!(remote.adapters_due("lattice", "kim"));
        assert!(remote.adapters_due("koi", "sam"));
        remote.adapters_checked.age(ADAPTERS_RECHECK);
        assert!(
            remote.adapters_due("lattice", "sam"),
            "due again a minute on"
        );
    }

    /// A key a person keeps for themselves is never seen at boot: on a
    /// fresh registry (as after a restart) their remote MCP still lists and
    /// runs the adapter's tools, loaded as them; someone with no key of
    /// their own loads nothing.
    #[tokio::test]
    async fn a_persons_own_key_reaches_their_remote_mcp_after_a_restart() {
        use wiremock::matchers::{method, path_regex};
        let jira = wiremock::MockServer::start().await;
        wiremock::Mock::given(method("GET"))
            .and(path_regex("/myself$"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({"accountId": "a-1", "displayName": "Member"}),
                ),
            )
            .mount(&jira)
            .await;
        let tmp = tempfile::tempdir().unwrap();
        let fx = fixture(true);
        let service = crate::serve::testing::plain_service(tmp.path()).await;
        let who = Identity::new("Member", IdentityRole::Member);
        fx.identities.create(&who).unwrap();
        let other = Identity::new("Other", IdentityRole::Member);
        fx.identities.create(&other).unwrap();
        let vault = service.vault.clone().expect("agent vault");
        let site = jira.uri();
        for (key, value) in [
            ("jira/site", site.as_str()),
            ("jira/email", "member@acme.example"),
            ("jira/api_token", "member-token"),
            ("linear/api_key", "lin_api_member"),
        ] {
            vault
                .set(&format!("users/{}/skills/{key}", who.id), value)
                .unwrap();
        }
        assert!(
            !crate::skill_loader::skill_tools_registered("jira", &service.tools),
            "nothing loads a person's own key at boot"
        );
        fx.state.registry.insert("default", Arc::clone(&service));
        let app = router(RemoteMcpState::new(Arc::clone(&fx.state)));
        let post = |token: String, body: &'static str| {
            let app = app.clone();
            async move {
                let resp = app
                    .oneshot(
                        Request::builder()
                            .method("POST")
                            .uri("/mcp")
                            .header("authorization", format!("Bearer {token}"))
                            .header("content-type", "application/json")
                            .body(Body::from(body))
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(resp.status(), StatusCode::OK);
                let body = axum::body::to_bytes(resp.into_body(), 1 << 20)
                    .await
                    .unwrap();
                serde_json::from_slice::<serde_json::Value>(&body).unwrap()
            }
        };
        let list = r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#;
        let names = |v: serde_json::Value| -> Vec<String> {
            v["result"]["tools"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|t| t["name"].as_str().map(str::to_string))
                .collect()
        };

        // Someone without a key of their own: nothing to load.
        let theirs = names(post(issue(&fx, &other, TokenShape::default()), list).await);
        assert!(!theirs.iter().any(|n| n.starts_with("jira_")), "{theirs:?}");
        assert!(!crate::skill_loader::skill_tools_registered(
            "jira",
            &service.tools
        ));

        let token = issue(&fx, &who, TokenShape::default());
        let offered = names(post(token.clone(), list).await);
        for tool in [
            "jira_myself",
            "jira_get_issue",
            "jira_search",
            "linear_viewer",
        ] {
            assert!(offered.contains(&tool.to_string()), "{tool}: {offered:?}");
        }
        // Called, it runs as them, with their own key.
        let call = r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"jira_myself","arguments":{}}}"#;
        let ran = post(token, call).await;
        assert!(
            ran["error"].is_null() && ran["result"]["isError"] != true,
            "{ran}"
        );
        let sent = jira.received_requests().await.unwrap();
        assert_eq!(sent.len(), 1);
        let theirs_auth = format!(
            "Basic {}",
            base64::Engine::encode(
                &base64::engine::general_purpose::STANDARD,
                "member@acme.example:member-token"
            )
        );
        assert_eq!(
            sent[0]
                .headers
                .get("authorization")
                .and_then(|v| v.to_str().ok()),
            Some(theirs_auth.as_str())
        );

        // Loaded as them, the adapter lends no one else their key: a call
        // by someone without one of their own never reaches Jira.
        let not_theirs = post(issue(&fx, &other, TokenShape::default()), call).await;
        assert!(
            not_theirs["error"].is_object() || not_theirs["result"]["isError"] == true,
            "{not_theirs}"
        );
        assert_eq!(jira.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn the_curated_surface_is_what_tools_list_shows() {
        let source = registry(&["exec.run", "vault.set", "workflow"]);
        let surface = Arc::new(curated_surface(
            &source,
            &[],
            &RemoteMcpConfig::default().tools_allow,
        ));
        let exec = executor(Arc::clone(&surface), None, CascadeState::Allow);
        assert_eq!(
            crate::mcp_turn::testing::listed(&endpoint(&surface, exec)).await,
            ["vault_set", "workflow"]
        );
    }
}
