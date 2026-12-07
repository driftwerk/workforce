//! Per-user tool-visibility decision for MCP shadows. Implements the
//! [`workforce_agent::tools::access::ToolAccess`] trait so the runner
//! can ask, once per LLM round, which tools are off-limits for the
//! active user — and surface the same answer at both the LLM
//! tool-list boundary and the dispatch path.
//!
//! Decision per installed server with a non-empty shadow plan:
//!
//! | sign-in | `fallback_to_builtin` | built-in registered? | `builtin_when_signed_in` | result |
//! |---|---|---|---|---|
//! | Active | — | — | false | hide built-ins (MCP is the surface) |
//! | Active | — | — | true | hide nothing |
//! | Missing / Lapsed / NoPerson | true | yes | — | hide MCP (built-in is the surface) |
//! | Missing / Lapsed / NoPerson | true | no | — | hide built-ins (no fallback possible) |
//! | Missing / Lapsed / NoPerson | false | — | — | hide built-ins (MCP fails loudly) |
//!
//! The sign-in is a vault probe at the paths the live `AuthProvider`
//! reads, so visibility tracks the auth path exactly. One [`ServerSignIn`]
//! per server drives the visibility snapshot, the turn's `## Sign-ins`
//! note and a refused call's reason, so the three never disagree.

use std::collections::HashMap;
use std::sync::{Arc, Weak};

use chrono::{DateTime, Utc};
use workforce_agent::tools::access::{ToolAccess, ToolAccessSnapshot};
use workforce_agent::tools::registry::ToolRegistry;
use workforce_common::settings::McpAuthBinding;
use workforce_oauth_client::{PathLayout, LAPSED_AT};

use super::oauth_bridge::McpVaultLayout;
use super::registry::McpServerRegistry;
use super::server::{ShadowPlan, SharedShadowPlan, TokenProbe};
use super::shadows;
use crate::serve::is_person;
use crate::user_config::current_identity_id;
use crate::vault::Vault;

pub struct McpToolAccess {
    servers: Arc<McpServerRegistry>,
    tools: Arc<ToolRegistry>,
    agent_vault: Option<Arc<Vault>>,
    global_vault: Option<Arc<Vault>>,
}

impl McpToolAccess {
    pub fn new(
        servers: Arc<McpServerRegistry>,
        tools: Arc<ToolRegistry>,
        agent_vault: Option<Arc<Vault>>,
        global_vault: Option<Arc<Vault>>,
    ) -> Self {
        Self {
            servers,
            tools,
            agent_vault,
            global_vault,
        }
    }

    /// The sign-in of `user_id` to every server with a shadow plan, in
    /// server order.
    pub fn sign_ins(&self, user_id: Option<&str>) -> Vec<ServerSignIn> {
        self.sign_ins_and_registered(user_id).0
    }

    fn sign_ins_and_registered(&self, user_id: Option<&str>) -> (Vec<ServerSignIn>, Vec<String>) {
        let plans = self.servers.shadow_plans();
        if plans.is_empty() {
            return (Vec::new(), Vec::new());
        }
        let registered = self.tools.names();
        let ctx = VaultCtx {
            user_id,
            agent_vault: self.agent_vault.as_deref(),
            global_vault: self.global_vault.as_deref(),
        };
        let mut sign_ins: Vec<ServerSignIn> = plans
            .into_iter()
            .map(|(server_id, plan)| ServerSignIn::probe(&server_id, plan, &ctx, &registered))
            .collect();
        sign_ins.sort_by(|a, b| a.server_id.cmp(&b.server_id));
        (sign_ins, registered)
    }
}

impl ToolAccess for McpToolAccess {
    fn snapshot(&self) -> ToolAccessSnapshot {
        let (sign_ins, registered) = self.sign_ins_and_registered(current_identity_id().as_deref());
        let blocked = sign_ins
            .iter()
            .fold(HashMap::new(), |mut blocked, sign_in| {
                apply_plan(&mut blocked, sign_in, &registered);
                blocked
            });
        ToolAccessSnapshot::new(blocked)
    }
}

/// Where a person stands with one MCP server's sign-in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SignIn {
    Active,
    Missing,
    /// The provider refused the sign-in's refresh at `since`; only signing
    /// in again restores it.
    Lapsed {
        since: DateTime<Utc>,
    },
    /// A per-person sign-in with no person on the turn (monitors,
    /// workflows, scheduled runs).
    NoPerson,
}

impl SignIn {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Missing => "missing",
            Self::Lapsed { .. } => "lapsed",
            Self::NoPerson => "no_person",
        }
    }
}

/// One server's sign-in for the turn, with what decides its surface.
#[derive(Debug, Clone)]
pub struct ServerSignIn {
    pub server_id: String,
    pub label: String,
    pub plan: ShadowPlan,
    pub state: SignIn,
    pub builtin_registered: bool,
}

/// Which of a shadowing server's two tool sets a turn is offered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Surface {
    Mcp,
    Builtin,
    Both,
}

impl ServerSignIn {
    fn probe(server_id: &str, plan: ShadowPlan, ctx: &VaultCtx<'_>, registered: &[String]) -> Self {
        let state = ctx.sign_in(&plan.token_probe, server_id);
        let builtin_registered = registered
            .iter()
            .any(|name| is_shadowed_builtin(server_id, &plan, name));
        Self {
            server_id: server_id.to_string(),
            label: super::presets::lookup(server_id)
                .map_or(server_id, |preset| preset.label)
                .to_string(),
            plan,
            state,
            builtin_registered,
        }
    }

    fn surface(&self) -> Surface {
        match self.state {
            SignIn::Active if self.plan.builtin_when_signed_in => Surface::Both,
            SignIn::Active => Surface::Mcp,
            _ if self.plan.fallback_to_builtin && self.builtin_registered => Surface::Builtin,
            _ => Surface::Mcp,
        }
    }

    fn hides(&self, name: &str) -> bool {
        match self.surface() {
            Surface::Mcp => is_shadowed_builtin(&self.server_id, &self.plan, name),
            Surface::Builtin => name.starts_with(&mcp_prefix(&self.server_id)),
            Surface::Both => false,
        }
    }

    fn per_person(&self) -> bool {
        matches!(
            self.plan.token_probe,
            TokenProbe::Oauth {
                binding: McpAuthBinding::User
            }
        )
    }
}

fn mcp_prefix(server_id: &str) -> String {
    format!("mcp.{server_id}.")
}

fn is_shadowed_builtin(server_id: &str, plan: &ShadowPlan, name: &str) -> bool {
    !name.starts_with(&mcp_prefix(server_id)) && shadows::matches_any(&plan.patterns, name)
}

/// Why a tool `sign_in` hides is off-limits, or why its server refused a
/// call: the turn note's line for the person on the turn.
pub fn block_reason(sign_in: &ServerSignIn) -> String {
    describe(sign_in, "this person")
}

/// The turn's `## Sign-ins` section, naming `person` (or "this person");
/// `None` when no server routes by sign-in.
pub fn render_sign_ins(sign_ins: &[ServerSignIn], person: Option<&str>) -> Option<String> {
    let who = person
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or("this person");
    (!sign_ins.is_empty()).then(|| {
        let lines: Vec<String> = sign_ins
            .iter()
            .map(|sign_in| format!("- {}", describe(sign_in, who)))
            .collect();
        format!(
            "## Sign-ins\n\n{}\n\nState only what is listed here about who is signed in.",
            lines.join("\n")
        )
    })
}

fn describe(sign_in: &ServerSignIn, who: &str) -> String {
    let label = &sign_in.label;
    let mcp = format!("`mcp.{}.*`", sign_in.server_id);
    let shared = sign_in
        .plan
        .patterns
        .iter()
        .map(|pattern| format!("`{pattern}`"))
        .collect::<Vec<_>>()
        .join(", ");
    let per_person = sign_in.per_person();
    let surface = sign_in.surface();
    let lapsed_on = |since: &DateTime<Utc>| since.format("%-d %B %Y").to_string();
    let unavailable = |state: String| {
        let remedy = if per_person {
            "They can sign in from Settings → MCP Servers."
        } else {
            "An operator can sign it in from Settings → MCP Servers."
        };
        match surface {
            Surface::Builtin => format!(
                "`{label}` MCP: {state}, so {mcp} are not available this turn. Use the shared {shared} tools (the organisation's shared access). {remedy}"
            ),
            _ => format!("`{label}` MCP: {state}, so the {mcp} tools will be refused. {remedy}"),
        }
    };
    match (&sign_in.state, per_person) {
        (SignIn::Active, true) => {
            let also = match surface {
                Surface::Both if sign_in.builtin_registered => {
                    format!(" The shared {shared} tools are also available.")
                }
                _ => String::new(),
            };
            format!(
                "`{label}` MCP: {who} is signed in, so use the {mcp} tools, which work with their own `{label}` access.{also}"
            )
        }
        (SignIn::Active, false) => format!(
            "`{label}` MCP: its shared sign-in is active, so use the {mcp} tools, which work with the organisation's `{label}` access."
        ),
        (SignIn::NoPerson, _) => match surface {
            Surface::Builtin => format!(
                "`{label}` MCP: no person is on this turn, so only the shared {shared} tools are available."
            ),
            _ => format!(
                "`{label}` MCP: no person is on this turn, so the {mcp} tools will be refused."
            ),
        },
        (SignIn::Missing, true) => unavailable(format!("{who} is not signed in")),
        (SignIn::Missing, false) => unavailable("it has no shared sign-in".to_string()),
        (SignIn::Lapsed { since }, true) => {
            unavailable(format!("{who}'s sign-in lapsed on {}", lapsed_on(since)))
        }
        (SignIn::Lapsed { since }, false) => {
            unavailable(format!("its shared sign-in lapsed on {}", lapsed_on(since)))
        }
    }
}

/// What a server's refused call needs to say which sign-in refused it:
/// its live plan, and weak handles on the stores the snapshot reads, so
/// the answer matches the next round's visibility.
pub(crate) struct SignInCheck {
    plan: SharedShadowPlan,
    tools: Weak<ToolRegistry>,
    agent_vault: Option<Weak<Vault>>,
    global_vault: Option<Weak<Vault>>,
}

impl SignInCheck {
    pub(crate) fn new(
        plan: SharedShadowPlan,
        tools: &Arc<ToolRegistry>,
        agent_vault: &Option<Arc<Vault>>,
        global_vault: &Option<Arc<Vault>>,
    ) -> Self {
        Self {
            plan,
            tools: Arc::downgrade(tools),
            agent_vault: agent_vault.as_ref().map(Arc::downgrade),
            global_vault: global_vault.as_ref().map(Arc::downgrade),
        }
    }

    /// `user_id`'s sign-in to `server_id` as of now; `None` once the agent
    /// holding the server is gone.
    pub(crate) fn sign_in(&self, server_id: &str, user_id: Option<&str>) -> Option<ServerSignIn> {
        let tools = self.tools.upgrade()?;
        let agent_vault = self.agent_vault.as_ref().and_then(Weak::upgrade);
        let global_vault = self.global_vault.as_ref().and_then(Weak::upgrade);
        let ctx = VaultCtx {
            user_id,
            agent_vault: agent_vault.as_deref(),
            global_vault: global_vault.as_deref(),
        };
        let plan = self.plan.read().clone();
        Some(ServerSignIn::probe(server_id, plan, &ctx, &tools.names()))
    }
}

/// Borrowed snapshot of the vault chain at the moment a [`ToolAccessSnapshot`]
/// is computed. Holding `Option<&Vault>` instead of `Arc<Vault>` keeps the
/// pure helpers below cheap and side-effect-free.
struct VaultCtx<'a> {
    user_id: Option<&'a str>,
    agent_vault: Option<&'a Vault>,
    global_vault: Option<&'a Vault>,
}

impl<'a> VaultCtx<'a> {
    /// Resolution chain matching [`crate::user_config::LayeredUserVault::get`]:
    /// `users/{uid}/{path}` in global → in agent → bare `{path}` in agent → in global.
    fn layered_get(&self, path: &str) -> Option<String> {
        let user_key = self.user_id.map(|uid| format!("users/{uid}/{path}"));
        user_key
            .as_deref()
            .and_then(|k| self.global_vault.and_then(|v| v.get(k)))
            .or_else(|| {
                user_key
                    .as_deref()
                    .and_then(|k| self.agent_vault.and_then(|v| v.get(k)))
            })
            .or_else(|| self.agent_vault.and_then(|v| v.get(path)))
            .or_else(|| self.global_vault.and_then(|v| v.get(path)))
    }

    /// The sign-in at the paths [`super::auth::TokenStoreAuth`] reads: a
    /// `User` binding only ever its person's own, never a shared token, and
    /// automated work running as itself has no person to be signed in.
    fn sign_in(&self, probe: &TokenProbe, server_id: &str) -> SignIn {
        let present = |found: bool| {
            if found {
                SignIn::Active
            } else {
                SignIn::Missing
            }
        };
        let binding = match probe {
            TokenProbe::Pat { vault_path } => {
                return present(self.layered_get(vault_path).is_some())
            }
            TokenProbe::Oauth { binding } => binding,
        };
        let owner = match binding {
            McpAuthBinding::Shared => String::new(),
            McpAuthBinding::User => match self.user_id.filter(|uid| is_person(uid)) {
                Some(uid) => format!("users/{uid}/"),
                None => return SignIn::NoPerson,
            },
        };
        let get = |suffix: &str| {
            self.global_vault.and_then(|g| {
                g.get(&format!(
                    "{owner}{}",
                    McpVaultLayout.path(server_id, suffix)
                ))
            })
        };
        get(LAPSED_AT)
            .and_then(|secs| secs.parse::<i64>().ok())
            .and_then(|secs| DateTime::from_timestamp(secs, 0))
            .map_or_else(
                || present(get("refresh_token").is_some()),
                |since| SignIn::Lapsed { since },
            )
    }
}

fn apply_plan(
    blocked: &mut HashMap<String, String>,
    sign_in: &ServerSignIn,
    registered: &[String],
) {
    let reason = block_reason(sign_in);
    blocked.extend(
        registered
            .iter()
            .filter(|name| sign_in.hides(name))
            .map(|name| (name.clone(), reason.clone())),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn tmp_vault(seed: &[(&str, &str)]) -> (TempDir, Arc<Vault>) {
        let tmp = TempDir::new().unwrap();
        let vault = Vault::open(&tmp.path().join("vault.json"), "test-key").unwrap();
        for (k, v) in seed {
            vault.set(k, v).unwrap();
        }
        (tmp, Arc::new(vault))
    }

    /// Built-in adapter tools register under DOTTED internal names in
    /// production (`linear.issue_create`), so the fixtures must use the
    /// dotted form — the underscored patterns in presets are expected to
    /// match these via [`shadows::matches`]'s normalisation.
    fn registered_tool_names() -> Vec<String> {
        [
            "linear.issue_create",
            "linear.issue_get",
            "mcp.linear.create_issue",
            "mcp.linear.list_issues",
            "filesystem_read",
        ]
        .map(String::from)
        .to_vec()
    }

    fn plan(binding: McpAuthBinding, fallback: bool, keep_builtin: bool) -> ShadowPlan {
        ShadowPlan {
            patterns: vec!["linear_*".to_string()],
            fallback_to_builtin: fallback,
            builtin_when_signed_in: keep_builtin,
            token_probe: TokenProbe::Oauth { binding },
        }
    }

    fn oauth_user_plan() -> ShadowPlan {
        plan(McpAuthBinding::User, false, false)
    }

    fn pat_plan(fallback: bool) -> ShadowPlan {
        ShadowPlan {
            token_probe: TokenProbe::Pat {
                vault_path: "skills/test/token".to_string(),
            },
            ..plan(McpAuthBinding::User, fallback, false)
        }
    }

    fn ctx<'a>(
        user_id: Option<&'a str>,
        agent_vault: Option<&'a Vault>,
        global_vault: Option<&'a Vault>,
    ) -> VaultCtx<'a> {
        VaultCtx {
            user_id,
            agent_vault,
            global_vault,
        }
    }

    fn sign_in(plan: ShadowPlan, registered: &[String], ctx: &VaultCtx<'_>) -> ServerSignIn {
        ServerSignIn::probe("linear", plan, ctx, registered)
    }

    fn run(
        plan: &ShadowPlan,
        registered: &[String],
        ctx: &VaultCtx<'_>,
    ) -> HashMap<String, String> {
        let mut blocked = HashMap::new();
        apply_plan(
            &mut blocked,
            &sign_in(plan.clone(), registered, ctx),
            registered,
        );
        blocked
    }

    fn hidden(blocked: &HashMap<String, String>) -> Vec<&str> {
        let mut names: Vec<&str> = blocked.keys().map(String::as_str).collect();
        names.sort_unstable();
        names
    }

    const LAPSED: &str = "1795795200";

    fn lapsed_vault() -> (TempDir, Arc<Vault>) {
        tmp_vault(&[
            ("users/u1/mcp/v1/linear/refresh_token", "rt"),
            ("users/u1/mcp/v1/linear/lapsed_at", LAPSED),
        ])
    }

    fn lapsed_since() -> DateTime<Utc> {
        DateTime::from_timestamp(LAPSED.parse().unwrap(), 0).unwrap()
    }

    #[test]
    fn a_user_binding_reads_its_persons_own_sign_in() {
        let (_tmp, v) = tmp_vault(&[("users/u1/mcp/v1/linear/refresh_token", "rt")]);
        let probe = oauth_user_plan().token_probe;
        assert_eq!(
            ctx(Some("u1"), None, Some(&v)).sign_in(&probe, "linear"),
            SignIn::Active
        );
        assert_eq!(
            ctx(Some("u2"), None, Some(&v)).sign_in(&probe, "linear"),
            SignIn::Missing
        );
        for automated in [None, Some("monitor"), Some("scheduler")] {
            assert_eq!(
                ctx(automated, None, Some(&v)).sign_in(&probe, "linear"),
                SignIn::NoPerson,
                "{automated:?}"
            );
        }
        let (_tmp, lapsed) = lapsed_vault();
        assert_eq!(
            ctx(Some("u1"), None, Some(&lapsed)).sign_in(&probe, "linear"),
            SignIn::Lapsed {
                since: lapsed_since()
            },
            "a refused refresh outranks the token still held"
        );
    }

    #[test]
    fn a_user_binding_never_counts_the_shared_token() {
        let (_tmp, v) = tmp_vault(&[("mcp/v1/linear/refresh_token", "rt")]);
        assert_eq!(
            ctx(Some("u1"), Some(&v), Some(&v)).sign_in(&oauth_user_plan().token_probe, "linear"),
            SignIn::Missing
        );
    }

    #[test]
    fn a_shared_binding_reads_the_shared_sign_in_whoever_is_on_the_turn() {
        let probe = plan(McpAuthBinding::Shared, false, false).token_probe;
        let (_tmp, v) = tmp_vault(&[("mcp/v1/linear/refresh_token", "rt")]);
        assert_eq!(
            ctx(None, None, Some(&v)).sign_in(&probe, "linear"),
            SignIn::Active
        );
        let (_tmp, empty) = tmp_vault(&[]);
        assert_eq!(
            ctx(Some("u1"), None, Some(&empty)).sign_in(&probe, "linear"),
            SignIn::Missing
        );
        let (_tmp, lapsed) = tmp_vault(&[
            ("mcp/v1/linear/refresh_token", "rt"),
            ("mcp/v1/linear/lapsed_at", LAPSED),
        ]);
        assert_eq!(
            ctx(None, None, Some(&lapsed)).sign_in(&probe, "linear"),
            SignIn::Lapsed {
                since: lapsed_since()
            }
        );
    }

    #[test]
    fn a_pat_is_active_when_its_token_resolves() {
        let probe = pat_plan(false).token_probe;
        let (_tmp, v) = tmp_vault(&[("skills/test/token", "ghp_x")]);
        assert_eq!(
            ctx(None, Some(&v), None).sign_in(&probe, "linear"),
            SignIn::Active
        );
        let (_tmp, empty) = tmp_vault(&[]);
        assert_eq!(
            ctx(Some("u1"), Some(&empty), None).sign_in(&probe, "linear"),
            SignIn::Missing
        );
    }

    #[test]
    fn empty_plans_hide_nothing() {
        let plan = ShadowPlan {
            patterns: vec![],
            ..oauth_user_plan()
        };
        assert!(run(&plan, &registered_tool_names(), &ctx(None, None, None)).is_empty());
    }

    #[test]
    fn an_active_sign_in_hides_the_builtins() {
        let (_tmp, v) = tmp_vault(&[("users/u1/mcp/v1/linear/refresh_token", "rt")]);
        let blocked = run(
            &oauth_user_plan(),
            &registered_tool_names(),
            &ctx(Some("u1"), None, Some(&v)),
        );
        assert_eq!(
            hidden(&blocked),
            vec!["linear.issue_create", "linear.issue_get"]
        );
    }

    #[test]
    fn an_active_sign_in_keeps_the_builtins_when_asked() {
        let (_tmp, v) = tmp_vault(&[("users/u1/mcp/v1/linear/refresh_token", "rt")]);
        let blocked = run(
            &plan(McpAuthBinding::User, true, true),
            &registered_tool_names(),
            &ctx(Some("u1"), None, Some(&v)),
        );
        assert!(blocked.is_empty(), "{blocked:?}");
    }

    #[test]
    fn no_active_sign_in_with_a_fallback_hides_the_mcp_tools() {
        let (_tmp, empty) = tmp_vault(&[]);
        let (_tmp, lapsed) = lapsed_vault();
        for (user, vault) in [(Some("u1"), &empty), (Some("u1"), &lapsed), (None, &empty)] {
            for keep_builtin in [false, true] {
                let blocked = run(
                    &plan(McpAuthBinding::User, true, keep_builtin),
                    &registered_tool_names(),
                    &ctx(user, None, Some(vault)),
                );
                assert_eq!(
                    hidden(&blocked),
                    vec!["mcp.linear.create_issue", "mcp.linear.list_issues"]
                );
            }
        }
    }

    #[test]
    fn a_fallback_with_no_builtin_registered_keeps_the_mcp_tools() {
        let (_tmp, v) = tmp_vault(&[]);
        let only_mcp = vec![
            "mcp.linear.create_issue".to_string(),
            "filesystem_read".to_string(),
        ];
        let blocked = run(
            &plan(McpAuthBinding::User, true, true),
            &only_mcp,
            &ctx(Some("u1"), None, Some(&v)),
        );
        assert!(blocked.is_empty(), "{blocked:?}");
    }

    #[test]
    fn no_active_sign_in_without_a_fallback_hides_the_builtins() {
        let (_tmp, empty) = tmp_vault(&[]);
        let (_tmp, lapsed) = lapsed_vault();
        for (user, vault) in [(Some("u1"), &empty), (Some("u1"), &lapsed), (None, &empty)] {
            let blocked = run(
                &plan(McpAuthBinding::User, false, true),
                &registered_tool_names(),
                &ctx(user, None, Some(vault)),
            );
            assert_eq!(
                hidden(&blocked),
                vec!["linear.issue_create", "linear.issue_get"]
            );
        }
    }

    #[test]
    fn a_pat_routes_like_a_sign_in() {
        let (_tmp, v) = tmp_vault(&[("skills/test/token", "ghp_x")]);
        let blocked = run(
            &pat_plan(false),
            &registered_tool_names(),
            &ctx(None, Some(&v), None),
        );
        assert!(blocked.contains_key("linear.issue_create"));
        let (_tmp, empty) = tmp_vault(&[]);
        let blocked = run(
            &pat_plan(true),
            &registered_tool_names(),
            &ctx(None, Some(&empty), None),
        );
        assert!(blocked.contains_key("mcp.linear.create_issue"));
        assert!(!blocked.contains_key("linear.issue_create"));
    }

    #[test]
    fn hubspot_shadows_its_builtins_but_not_the_skills_beside_them() {
        let plan = ShadowPlan {
            patterns: vec!["hubspot_*".to_string()],
            ..plan(McpAuthBinding::User, false, false)
        };
        let registered = [
            "hubspot.api",
            "hubspot.ticket_get",
            "hubspot-triage.fetch_ticket",
            "hubspot-login.status",
            "mcp.hubspot.search_conversations",
        ]
        .map(String::from);
        let (_tmp, v) = tmp_vault(&[("users/u1/mcp/v1/hubspot/refresh_token", "rt")]);
        let mut blocked = HashMap::new();
        apply_plan(
            &mut blocked,
            &ServerSignIn::probe(
                "hubspot",
                plan,
                &ctx(Some("u1"), None, Some(&v)),
                &registered,
            ),
            &registered,
        );
        assert_eq!(hidden(&blocked), vec!["hubspot.api", "hubspot.ticket_get"]);
    }

    fn every_state(fallback: bool) -> Vec<ServerSignIn> {
        let registered = registered_tool_names();
        let (_tmp, active) = tmp_vault(&[("users/u1/mcp/v1/linear/refresh_token", "rt")]);
        let (_tmp, empty) = tmp_vault(&[]);
        let (_tmp, lapsed) = lapsed_vault();
        let plan = plan(McpAuthBinding::User, fallback, true);
        [
            (Some("u1"), &active),
            (Some("u1"), &empty),
            (Some("u1"), &lapsed),
            (None, &empty),
        ]
        .into_iter()
        .map(|(user, vault)| sign_in(plan.clone(), &registered, &ctx(user, None, Some(vault))))
        .collect()
    }

    #[test]
    fn only_an_active_sign_in_is_said_to_be_signed_in() {
        for sign_in in every_state(true).into_iter().chain(every_state(false)) {
            let reason = block_reason(&sign_in);
            assert_eq!(
                reason.contains("is signed in"),
                sign_in.state == SignIn::Active,
                "{reason}"
            );
            assert!(reason.starts_with("`Linear` MCP: "), "{reason}");
        }
    }

    #[test]
    fn a_lapsed_reason_says_when() {
        let lapsed = every_state(true).remove(2);
        let reason = block_reason(&lapsed);
        assert!(
            reason.contains("this person's sign-in lapsed on 27 November 2026"),
            "{reason}"
        );
        assert!(
            reason.contains("Use the shared `linear_*` tools"),
            "{reason}"
        );
    }

    #[test]
    fn the_sign_ins_section_has_one_line_per_state() {
        let section = render_sign_ins(&every_state(true), Some("Ada")).unwrap();
        assert_eq!(
            section,
            "## Sign-ins\n\n\
             - `Linear` MCP: Ada is signed in, so use the `mcp.linear.*` tools, which work with their own `Linear` access. The shared `linear_*` tools are also available.\n\
             - `Linear` MCP: Ada is not signed in, so `mcp.linear.*` are not available this turn. Use the shared `linear_*` tools (the organisation's shared access). They can sign in from Settings → MCP Servers.\n\
             - `Linear` MCP: Ada's sign-in lapsed on 27 November 2026, so `mcp.linear.*` are not available this turn. Use the shared `linear_*` tools (the organisation's shared access). They can sign in from Settings → MCP Servers.\n\
             - `Linear` MCP: no person is on this turn, so only the shared `linear_*` tools are available.\n\n\
             State only what is listed here about who is signed in."
        );
    }

    #[test]
    fn without_a_fallback_the_section_says_the_mcp_tools_will_be_refused() {
        let section = render_sign_ins(&every_state(false)[1..2], Some("Ada")).unwrap();
        assert!(
            section.contains(
                "Ada is not signed in, so the `mcp.linear.*` tools will be refused. They can sign in"
            ),
            "{section}"
        );
        assert!(!section.contains("shared `linear_*`"), "{section}");
    }

    #[test]
    fn a_nameless_person_is_this_person() {
        for person in [None, Some(""), Some("  ")] {
            let section = render_sign_ins(&every_state(true)[1..2], person).unwrap();
            assert!(
                section.contains("this person is not signed in"),
                "{section}"
            );
        }
    }

    #[test]
    fn no_plans_give_no_section() {
        assert!(render_sign_ins(&[], Some("Ada")).is_none());
    }

    #[test]
    fn a_refused_call_is_checked_against_the_live_stores() {
        let (_tmp, v) = lapsed_vault();
        let tools = Arc::new(ToolRegistry::new());
        let live_plan: SharedShadowPlan = Arc::new(parking_lot::RwLock::new(plan(
            McpAuthBinding::User,
            true,
            true,
        )));
        let check = SignInCheck::new(Arc::clone(&live_plan), &tools, &None, &Some(Arc::clone(&v)));
        let sign_in = check.sign_in("linear", Some("u1")).unwrap();
        assert_eq!(
            sign_in.state,
            SignIn::Lapsed {
                since: lapsed_since()
            }
        );
        assert!(!sign_in.builtin_registered);
        live_plan.write().fallback_to_builtin = false;
        assert!(
            !check
                .sign_in("linear", Some("u1"))
                .unwrap()
                .plan
                .fallback_to_builtin,
            "a settings change reaches the check"
        );
        drop(tools);
        assert!(check.sign_in("linear", Some("u1")).is_none());
    }
}
