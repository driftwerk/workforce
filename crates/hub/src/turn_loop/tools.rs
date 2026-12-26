//! The tools one turn is offered, decided once for every turn path, and
//! what its system prompt may speak about.

use std::sync::Arc;

use tracing::{info, warn};
use workforce_common::session::Session;

use crate::serve::AgentService;

/// Tools a workflow step keeps even when it declares an exclusive whitelist:
/// **retrieval only** — `data.query`, `data.inspect`, `tool.retrieve`.
///
/// Retrieval is infrastructure a step cannot know to ask for: a large tool
/// result is spilled to an artifact only when the registry can read it back,
/// so stripping these turns the step into a surface that cannot spill and
/// every big result lands inline — on precisely the steps configured because
/// the model struggles with a wide context. Everything else is the
/// whitelist's contract: a step that needs `messaging.send` or `memory`
/// declares it. (Scaffolding used to bleed through wholesale — ~70 schemas
/// per step and observed misfires like a step burning a round on
/// `system.routing_status`.)
pub(crate) fn survives_exclusive_filter(name: &str) -> bool {
    name == workforce_agent::tools::data::DATA_QUERY_TOOL_NAME
        || name == workforce_agent::tools::data::DATA_INSPECT_TOOL_NAME
        || name == workforce_agent::spill::RETRIEVE_TOOL_NAME
}

pub(crate) use workforce_agent::runner::names_tool;

/// Whether an exclusive surface for `whitelist` keeps `name`.
fn whitelisted(whitelist: &[String], name: &str) -> bool {
    whitelist.iter().any(|entry| names_tool(entry, name)) || survives_exclusive_filter(name)
}

/// A copy of `source` holding only the tools `whitelist` names (by name or
/// namespace) and retrieval ([`survives_exclusive_filter`]). An empty
/// whitelist leaves retrieval alone. Tools registered in `source` later never
/// reach it on their own; a call that loads one the whitelist names (enabling
/// its skill) brings it in for the rest of the turn.
pub(crate) fn exclusive_registry(
    source: &Arc<workforce_agent::tools::registry::ToolRegistry>,
    whitelist: &[String],
) -> workforce_agent::tools::registry::ToolRegistry {
    let kept = whitelist.to_vec();
    let filtered = workforce_agent::tools::registry::ToolRegistry::follow(source, move |name| {
        whitelisted(&kept, name)
    });
    filtered
        .names()
        .into_iter()
        .filter(|name| !whitelisted(whitelist, name))
        .for_each(|name| {
            filtered.unregister(&name);
        });
    filtered
}

/// The tools one turn is offered, and whether they are an exclusive subset
/// chosen for the turn (a whitelist or a game sandbox) rather than the
/// agent's whole surface.
#[derive(Clone)]
pub struct TurnTools {
    pub registry: Arc<workforce_agent::tools::registry::ToolRegistry>,
    pub exclusive: bool,
}

/// What the system prompt may speak about: every section for the agent's
/// whole surface, and only guidance for tools present on an exclusive one.
pub(crate) enum PromptSurface<'a> {
    Full,
    Exclusive(&'a workforce_agent::tools::registry::ToolRegistry),
}

impl PromptSurface<'_> {
    pub(crate) fn of(tools: &TurnTools) -> PromptSurface<'_> {
        if tools.exclusive {
            PromptSurface::Exclusive(&tools.registry)
        } else {
            PromptSurface::Full
        }
    }

    /// Whether the surface holds a tool that is, or is under, one of `any_of`.
    pub(crate) fn admits(&self, any_of: &[&str]) -> bool {
        match self {
            Self::Full => true,
            Self::Exclusive(registry) => registry
                .names()
                .iter()
                .any(|name| any_of.iter().any(|entry| names_tool(entry, name))),
        }
    }

    /// Whether the surface offers any of a loaded skill's tools.
    pub(crate) fn offers_skill(
        &self,
        skill: &crate::hub_core::skill_state::LoadedSkillState,
    ) -> bool {
        match self {
            Self::Full => true,
            Self::Exclusive(registry) => skill.tool_names.iter().any(|t| registry.has(t)),
        }
    }
}

/// Record on `session` the whitelist an automated turn declared when the
/// session was minted for that run alone, so a turn resumed on it by id is
/// offered the same surface. A session other work shares never keeps one
/// run's narrow surface.
pub(crate) fn stamp_tool_whitelist(session: &mut Session) {
    if let Some(whitelist) =
        workforce_agent::runner::tool_whitelist().filter(|whitelist| whitelist.owns_session)
    {
        session.set_tool_whitelist(&whitelist.tools);
        crate::monitor::scope::keep(session);
    }
}

/// [`turn_tools_in`] for a turn that isn't its person's own.
#[cfg(test)]
pub(crate) async fn turn_tools(
    service: &AgentService,
    session: &Session,
    whitelist: Option<&[String]>,
) -> TurnTools {
    turn_tools_in(service, session, whitelist, false).await
}

/// The tools `session`'s turn is offered, decided in one place for every
/// turn path: none in a game sandbox; the agent's registry with the
/// session's local agent standing in for `exec.run`; without outbound
/// delivery tools when the caller delivers; and narrowed to a whitelist
/// — `whitelist`, else the turn's declared [`tool_whitelist`], else the
/// one stamped on the session — as a frozen [`exclusive_registry`]. With
/// `private` (the turn's prompt may carry its person's own context:
/// [`PromptPrivacy::Private`]), also what their Desk shared.
///
/// [`tool_whitelist`]: workforce_agent::runner::tool_whitelist
/// [`PromptPrivacy::Private`]: workforce_hub_core::serve::PromptPrivacy::Private
pub(crate) async fn turn_tools_in(
    service: &AgentService,
    session: &Session,
    whitelist: Option<&[String]>,
    private: bool,
) -> TurnTools {
    if workforce_agent::runner::game_sandboxed() {
        return TurnTools {
            registry: Arc::new(workforce_agent::tools::registry::ToolRegistry::new()),
            exclusive: true,
        };
    }
    let whitelist = whitelist
        .map(<[String]>::to_vec)
        .or_else(|| workforce_agent::runner::tool_whitelist().map(|w| w.tools.to_vec()))
        .or_else(|| session.tool_whitelist());
    if let Some(whitelist) = &whitelist {
        crate::skill_loader::ensure_adapters_loaded(service, |tool| {
            whitelist.iter().any(|entry| names_tool(entry, tool))
        });
    }
    let base = session_registry(service, session, private).await;
    let base = if workforce_agent::runner::delivery_tools_suppressed() {
        Arc::new(workforce_agent::runner::without_delivery_tools(&base))
    } else {
        base
    };
    let base = held_to_a_talk(session, without_disabled_tools(service, base));
    // A Desk group's boss conversation: its boss tools and the agent's
    // fenced memory alone, whatever else a whitelist names.
    if session.claims_desk_boss() {
        return TurnTools {
            registry: crate::boss_links::tools::for_turn(service, session, base),
            exclusive: true,
        };
    }
    let Some(whitelist) = whitelist else {
        return TurnTools {
            registry: base,
            exclusive: false,
        };
    };
    let registry = exclusive_registry(&base, &whitelist);
    let offered = registry.names();
    let unmatched: Vec<&String> = whitelist
        .iter()
        .filter(|entry| !offered.iter().any(|name| names_tool(entry, name)))
        .collect();
    if !unmatched.is_empty() {
        warn!(
            session_id = %session.id,
            ?unmatched,
            "Tool whitelist entries match no tool this turn is offered"
        );
    }
    info!(
        tools_before = base.len(),
        tools_after = registry.len(),
        "Exclusive tool surface applied"
    );
    TurnTools {
        registry: Arc::new(registry),
        exclusive: true,
    }
}

/// `base` without the hot opt-in tools this agent's config has off this
/// turn; `base` itself when there are none to hide.
fn without_disabled_tools(
    service: &AgentService,
    base: Arc<workforce_agent::tools::registry::ToolRegistry>,
) -> Arc<workforce_agent::tools::registry::ToolRegistry> {
    let refactor = crate::code::refactor::TOOL_NAME;
    if !base.has(refactor) || service.refactor().is_some() {
        return base;
    }
    let without =
        workforce_agent::tools::registry::ToolRegistry::follow(&base, move |name| name != refactor);
    without.unregister(refactor);
    Arc::new(without)
}

/// `base` without what a talk's turn is never offered
/// ([`workforce_agent::talk::offered_from`]); `base` itself for any other session.
fn held_to_a_talk(
    session: &Session,
    base: Arc<workforce_agent::tools::registry::ToolRegistry>,
) -> Arc<workforce_agent::tools::registry::ToolRegistry> {
    use workforce_agent::talk;
    if !talk::is_channel(&session.channel) {
        return base;
    }
    let source = Arc::clone(&base);
    let held = workforce_agent::tools::registry::ToolRegistry::follow(&base, move |name| {
        talk::offered_from(&source, name)
    });
    held.names()
        .iter()
        .filter(|name| !talk::offered_from(&base, name))
        .for_each(|name| {
            held.unregister(name);
        });
    Arc::new(held)
}

/// Whether `session` is its person's own conversation with the agent: one
/// of their screens, or a Slack DM. Nowhere else may reach their machine —
/// in a channel, a thread, a desk room or a shared conversation, what others
/// write would act on it, and an automated run's output can leave them.
pub(crate) fn is_own_conversation(session: &Session) -> bool {
    use workforce_common::channels::{is_platform, CONVERSATIONAL_CHANNELS};
    !session.is_shared_conversation()
        && (CONVERSATIONAL_CHANNELS.contains(&session.channel.as_str())
            || (is_platform(&session.channel, "slack")
                && session.context_type == Some(workforce_common::session::SessionContextType::Dm)))
}

/// The agent's registry for `session`'s turn: with `exec.run` routed to the
/// local agent the session selected (DW-324), the tools of the nodes the
/// turn's person has connected, when the node acts for them and the session
/// is [their own conversation](is_own_conversation), and with `private`
/// what their Desk lets the turn reach ([`desk_tools`]).
async fn session_registry(
    service: &AgentService,
    session: &Session,
    private: bool,
) -> Arc<workforce_agent::tools::registry::ToolRegistry> {
    let base = node_registry(service, session).await;
    let tools = match private {
        true => desk_tools(service, session).await,
        false => Vec::new(),
    };
    if tools.is_empty() {
        return base;
    }
    let registry = workforce_agent::tools::registry::ToolRegistry::follow(&base, |_| true);
    for tool in tools {
        registry.register(tool);
    }
    Arc::new(registry)
}

/// What the person's Desk lets their turn with the agent reach: the reads
/// of what it shared ([`desk_work`]), and, off Desk itself, handing their
/// Desk boss a request of theirs ([`crate::desk_knows::handed`]).
async fn desk_tools(
    service: &AgentService,
    session: &Session,
) -> Vec<Arc<dyn workforce_agent::tools::Tool>> {
    let Some(work) =
        crate::desk_knows::installed().and_then(|store| work_for(store, service.agent_id.as_str()))
    else {
        return Vec::new();
    };
    let on_desk =
        session.channel.split(':').next() == Some(workforce_common::channels::DESK_CHANNEL);
    let hand = (!on_desk).then(|| crate::desk_knows::handed::tool(work.clone(), service, session));
    held(work, session)
        .await
        .map(|work| crate::desk_knows::tools::tools(&work))
        .unwrap_or_default()
        .into_iter()
        .chain(hand)
        .collect()
}

/// What the person's Desk shared with this agent, for the person's own
/// conversation with it (Sees K4): only when the turn runs as them, in a
/// conversation that is theirs alone, and they hold something. The caller
/// also makes sure the turn is theirs ([`PromptPrivacy::Private`]): never
/// an automated run reporting to them, nor one run as them for others.
///
/// [`PromptPrivacy::Private`]: workforce_hub_core::serve::PromptPrivacy::Private
pub(crate) async fn desk_work(
    service: &AgentService,
    session: &Session,
) -> Option<crate::desk_knows::tools::Work> {
    desk_work_in(
        crate::desk_knows::installed()?,
        service.agent_id.as_str(),
        session,
    )
    .await
}

async fn desk_work_in(
    store: Arc<dyn crate::desk_knows::store::KnowsStore>,
    agent: &str,
    session: &Session,
) -> Option<crate::desk_knows::tools::Work> {
    held(work_for(store, agent)?, session).await
}

/// What `agent` reads for the person whose turn this is.
fn work_for(
    store: Arc<dyn crate::desk_knows::store::KnowsStore>,
    agent: &str,
) -> Option<crate::desk_knows::tools::Work> {
    let person = uuid::Uuid::parse_str(&crate::user_config::current_identity_id()?).ok()?;
    Some(crate::desk_knows::tools::Work {
        store,
        reader: crate::desk_knows::store::Reader {
            person,
            agent: agent.to_string(),
        },
    })
}

/// `work`, when `session` is its person's own conversation and they hold
/// something.
async fn held(
    work: crate::desk_knows::tools::Work,
    session: &Session,
) -> Option<crate::desk_knows::tools::Work> {
    if !is_own_conversation(session) {
        return None;
    }
    match tokio::time::timeout(
        crate::desk_knows::tools::READ_WAIT,
        work.store.holds(&work.reader),
    )
    .await
    {
        Ok(Ok(true)) => Some(work),
        Ok(Ok(false)) => None,
        Err(_) => {
            tracing::warn!("what Desk shared took too long to check; left out of this turn");
            None
        }
        Ok(Err(e)) => {
            tracing::warn!(error = %format!("{e:#}"), "what Desk shared couldn't be checked");
            None
        }
    }
}

/// The agent's registry with the turn's person's nodes' tools.
async fn node_registry(
    service: &AgentService,
    session: &Session,
) -> Arc<workforce_agent::tools::registry::ToolRegistry> {
    let (Some(agents), Some(person)) = (
        service.local_agents.as_ref(),
        crate::user_config::current_identity_id(),
    ) else {
        return Arc::clone(&service.tools);
    };
    if !is_own_conversation(session) {
        return Arc::clone(&service.tools);
    }
    let online = agents.agents_of(&person).await;
    let selected = session
        .metadata
        .get("selected_local_agent")
        .and_then(|v| v.as_str())
        .filter(|node| online.iter().any(|agent| agent.key == *node));
    let node_tools: Vec<_> = online.iter().flat_map(|agent| agent.offered()).collect();
    if selected.is_none() && node_tools.is_empty() {
        return Arc::clone(&service.tools);
    }
    let registry = workforce_agent::tools::registry::ToolRegistry::follow(&service.tools, |_| true);
    if let Some((node, original_exec)) = selected.zip(service.tools.get("exec.run")) {
        registry.register(Arc::new(crate::local_agent_tool::LocalAgentExecTool::new(
            Arc::clone(agents),
            node.to_string(),
            original_exec,
        )));
    }
    for offered in node_tools {
        registry.register(Arc::new(crate::local_agent_tool::NodeTool::new(
            Arc::clone(agents),
            offered,
        )));
    }
    Arc::new(registry)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use workforce_agent::tools::registry::ToolRegistry;
    use workforce_agent::tools::{Tool, ToolResult};

    use crate::serve::testing::plain_service;

    struct Named(String);

    #[async_trait::async_trait]
    impl Tool for Named {
        fn name(&self) -> &str {
            &self.0
        }
        fn description(&self) -> &str {
            "stub"
        }
        fn input_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }
        async fn execute(&self, _input: serde_json::Value) -> eyre::Result<ToolResult> {
            Ok(ToolResult::success(serde_json::json!({}), 0))
        }
    }

    /// A connected server's tool.
    struct Elsewhere;

    #[async_trait::async_trait]
    impl Tool for Elsewhere {
        fn name(&self) -> &str {
            "mcp.crm.find"
        }
        fn description(&self) -> &str {
            ""
        }
        fn input_schema(&self) -> serde_json::Value {
            serde_json::json!({ "type": "object" })
        }
        fn made_elsewhere(&self) -> bool {
            true
        }
        async fn execute(
            &self,
            _: serde_json::Value,
        ) -> eyre::Result<workforce_agent::tools::ToolResult> {
            unreachable!("only offered")
        }
    }

    pub(crate) fn named(name: &str) -> Arc<dyn Tool> {
        Arc::new(Named(name.to_string()))
    }

    const RETRIEVAL: [&str; 3] = [
        workforce_agent::tools::data::DATA_INSPECT_TOOL_NAME,
        workforce_agent::tools::data::DATA_QUERY_TOOL_NAME,
        workforce_agent::spill::RETRIEVE_TOOL_NAME,
    ];

    fn registry(names: &[&str]) -> Arc<ToolRegistry> {
        Arc::new(ToolRegistry::from_tools(
            names.iter().chain(RETRIEVAL.iter()).map(|name| named(name)),
        ))
    }

    fn sorted(mut names: Vec<String>) -> Vec<String> {
        names.sort();
        names
    }

    /// Retrieval survives any whitelist: without it the turn cannot spill —
    /// `RetrievalSurface::from_registry` reports no capability, so every
    /// oversized tool result lands inline on exactly the turns narrowed for
    /// models that cannot cope with one.
    #[test]
    fn exclusive_registry_keeps_whitelisted_namespaces_and_retrieval() {
        let source = registry(&[
            "github.pr_list",
            "github.issue_get",
            "githubx.search",
            "messaging.send",
            "messaging.read",
            "memory",
            "memory_extra",
            "system.version",
        ]);
        let kept = exclusive_registry(
            &source,
            &["github".into(), "messaging.send".into(), "memory".into()],
        );
        let mut expected: Vec<String> = [
            "github.issue_get",
            "github.pr_list",
            "memory",
            "messaging.send",
        ]
        .iter()
        .chain(RETRIEVAL.iter())
        .map(|name| name.to_string())
        .collect();
        expected.sort();
        assert_eq!(sorted(kept.names()), expected);
        assert_eq!(source.len(), 11, "the source registry is untouched");
    }

    #[test]
    fn a_monitors_turn_is_offered_its_reads_and_delivery_and_nothing_else() {
        let source = registry(&[
            "email.read",
            "email.search",
            "email.send",
            "email.forward",
            "email.move",
            "email.rules",
            "messaging.read",
            "messaging.send",
            "vault.get",
            "exec.run",
            "monitor",
            "scheduler",
            "system.enable_skill",
            "tool.describe",
            "program_run",
            "web.fetch",
        ]);
        let delivery = crate::monitor::scope::Delivery::Posts {
            surface: "slack",
            dest: "C1",
            deliver_to: "#ops",
        };
        let offered = |named: &[String]| {
            let tools = crate::monitor::scope::turn_tools(&delivery, named);
            sorted(exclusive_registry(&source, &tools).names())
                .into_iter()
                .filter(|name| !RETRIEVAL.contains(&name.as_str()))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            offered(&[]),
            [
                "email.read",
                "email.search",
                "messaging.read",
                "messaging.send"
            ]
        );
        assert_eq!(
            offered(&["email.move".into()]),
            [
                "email.move",
                "email.read",
                "email.search",
                "messaging.read",
                "messaging.send"
            ]
        );
    }

    #[test]
    fn empty_whitelist_keeps_only_retrieval_survivors() {
        let kept = exclusive_registry(&registry(&["memory", "messaging.send"]), &[]);
        assert_eq!(
            sorted(kept.names()),
            sorted(RETRIEVAL.iter().map(|name| name.to_string()).collect())
        );
    }

    #[test]
    fn exclusive_registry_is_a_snapshot_immune_to_later_registration() {
        let source = registry(&["github.pr_list"]);
        let kept = exclusive_registry(&source, &["github".into()]);
        source.register(named("github.issue_get"));
        assert!(source.has("github.issue_get"));
        assert!(!kept.has("github.issue_get"));
        assert!(kept.has("github.pr_list"));
    }

    /// A skill enabled mid-turn reaches a whitelisted turn only for the tools
    /// its whitelist names.
    #[test]
    fn exclusive_registry_adopts_only_whitelisted_tools_a_call_loads() {
        let source = registry(&["github.pr_list"]);
        let kept = exclusive_registry(&source, &["github".into()]);
        source.register(named("github.issue_get"));
        source.register(named("messaging.send"));
        let taken = kept.adopt(&["github.issue_get".into(), "messaging.send".into()]);
        assert_eq!(taken, ["github.issue_get"]);
        assert!(!kept.has("messaging.send"));
    }

    #[test]
    fn scaffolding_and_subject_matter_are_both_filterable() {
        for name in [
            "system.version",
            "system.routing_status",
            "messaging.send",
            "memory",
            "notes",
            "workflow",
            "jobs",
            "linear.issue_list",
            "aws.s3.get",
            "code.search",
        ] {
            assert!(
                !survives_exclusive_filter(name),
                "{name} must be filterable — a step that needs it whitelists it"
            );
        }
    }

    fn automated_session(service: &AgentService) -> Session {
        Session::new(
            "heartbeat:inbox:1",
            workforce_common::subscription::HEARTBEAT,
            service.agent_id.as_str(),
        )
    }

    fn names_of(tools: &TurnTools) -> Vec<String> {
        tools.registry.names()
    }

    fn only_whitelisted_or_retrieval(names: &[String], whitelist: &[&str]) -> bool {
        names.iter().all(|name| {
            whitelist.iter().any(|entry| names_tool(entry, name)) || survives_exclusive_filter(name)
        })
    }

    /// A node's tools reach its own person's conversations, and nobody
    /// else's, nor a conversation others read; a session naming another
    /// person's node runs `exec.run` on the hub as before.
    #[tokio::test]
    async fn a_persons_node_tools_reach_only_their_own_conversations() {
        use crate::local_agent_registry::NodeHello;
        use workforce_agent::runner::CURRENT_USER_ID;
        use workforce_gateway_client::protocol::NodeToolSpec;

        let tmp = tempfile::tempdir().unwrap();
        let (service, _llm) = crate::serve::testing::service_on_mock_llm_with(tmp.path(), |c| {
            c.local_agents.enabled = true
        })
        .await;
        let agents = service.local_agents.clone().expect("local agents are on");
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        agents
            .register(
                NodeHello::agent(
                    "studio".into(),
                    "Studio".into(),
                    vec![],
                    vec![NodeToolSpec {
                        name: "desk_sessions".into(),
                        description: "List desk sessions".into(),
                        input_schema: serde_json::json!({"type": "object"}),
                        read_only: false,
                    }],
                ),
                "alice".into(),
                tx,
                vec![],
            )
            .await
            .unwrap();
        let agent = service.agent_id.as_str();
        let offered = |person: &str, channel: &str, owner: &str| {
            let mut session = Session::new(channel, owner, agent);
            session.metadata = serde_json::json!({"selected_local_agent": "studio"});
            let service = &service;
            CURRENT_USER_ID.scope(person.to_string(), async move {
                turn_tools(service, &session, None).await.registry
            })
        };

        let alices = offered("alice", "desk", "alice").await;
        let tool = alices.get("node.studio.desk_sessions").expect("offered");
        assert!(tool.description().contains("Studio"));
        assert!(tool.description().contains("List desk sessions"));
        assert_eq!(
            alices.get("exec.run").unwrap().description(),
            "Manage local agent processes",
            "her selected node runs her commands"
        );

        let bobs = offered("bob", "desk", "bob").await;
        assert!(!bobs.has("node.studio.desk_sessions"));
        assert_ne!(
            bobs.get("exec.run").unwrap().description(),
            "Manage local agent processes",
            "naming her node routes nothing to it"
        );
        for (channel, owner) in [
            ("desk:release", "alice"),
            ("slack:C1", "shared:1700000000.0001"),
            ("slack:C1:1700000000.0001", "alice"),
            ("scheduler:job-1", "alice"),
        ] {
            let elsewhere = offered("alice", channel, owner).await;
            assert!(!elsewhere.has("node.studio.desk_sessions"), "{channel}");
        }
    }

    /// What a person's Desk shared reaches their own conversation with the
    /// agent on any channel, and no one else's, nor a shared one (Sees K4).
    #[tokio::test]
    async fn desk_work_reaches_only_the_persons_own_conversations() {
        use crate::desk_knows::store::{Item, KnowsStore, MemoryKnows, Owner};
        use workforce_agent::runner::CURRENT_USER_ID;

        let alice = uuid::Uuid::from_u128(7).to_string();
        let bob = uuid::Uuid::from_u128(8).to_string();
        let store = MemoryKnows::new();
        store
            .push(
                &Owner {
                    person: uuid::Uuid::from_u128(7),
                    source: "mac".into(),
                    agent: "allan".into(),
                },
                &[Item {
                    kind: "account".into(),
                    reference: "s1".into(),
                    session: Some("s1".into()),
                    group_name: None,
                    at: chrono::Utc::now(),
                    body: serde_json::json!({"name": "atlas", "text": "atlas"}),
                }],
                chrono::Utc::now(),
            )
            .await
            .unwrap();
        let store: Arc<dyn KnowsStore> = store;
        let reaches = |person: String, channel: &str, owner: &str, agent: &'static str| {
            let session = Session::new(channel, owner, agent);
            let store = Arc::clone(&store);
            CURRENT_USER_ID.scope(person, async move {
                desk_work_in(store, agent, &session).await.is_some()
            })
        };
        assert!(reaches(alice.clone(), "desk", &alice, "allan").await);
        assert!(reaches(alice.clone(), "ios", &alice, "allan").await);
        assert!(reaches(alice.clone(), "web", &alice, "allan").await);
        // Her Slack DM with him too.
        let mut dm = Session::new("slack:D123", &alice, "allan");
        dm.context_type = Some(workforce_common::session::SessionContextType::Dm);
        let in_dm = CURRENT_USER_ID.scope(alice.clone(), {
            let store = Arc::clone(&store);
            async move { desk_work_in(store, "allan", &dm).await.is_some() }
        });
        assert!(in_dm.await);
        // Another person's turn with the same agent holds nothing of hers.
        assert!(!reaches(bob.clone(), "desk", &bob, "allan").await);
        // Another agent holds nothing she gave Allan.
        assert!(!reaches(alice.clone(), "desk", &alice, "lattice").await);
        for (channel, owner) in [
            ("desk:release", alice.as_str()),
            ("slack:C1", "shared:1700000000.0001"),
            ("slack:C1:1700000000.0001", alice.as_str()),
            ("scheduler:job-1", alice.as_str()),
        ] {
            assert!(
                !reaches(alice.clone(), channel, owner, "allan").await,
                "{channel}"
            );
        }
    }

    /// Bob's own email account, on an agent whose email was loaded outside
    /// anyone's scope: its setup wizard alone.
    async fn bobs_mail_set_up_only(dir: &std::path::Path) -> Arc<AgentService> {
        let service = plain_service(dir).await;
        let vault = service.vault.clone().expect("agent vault");
        [
            ("username", "bob@example.com"),
            ("password", "pw"),
            ("imap_host", "imap.example.com"),
            ("smtp_host", "smtp.example.com"),
        ]
        .into_iter()
        .for_each(|(key, value)| {
            vault
                .set(
                    &format!("users/bob/skills/email/accounts/work/{key}"),
                    value,
                )
                .unwrap();
        });
        crate::skill_loader::load_and_track(
            "email",
            vault,
            service.global_vault.clone(),
            &service.config,
            &service.tools,
            &service.skill_state,
            "vault",
        )
        .unwrap();
        assert!(service.tools.has("email.setup") && !service.tools.has("email.read"));
        service
    }

    /// A job's turn whose tools name Bob's mail reads, run as Bob on an agent
    /// with email's setup wizard alone, is offered them: a skill with some
    /// tool registered is not taken for one with what the turn wants.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_whitelisted_turn_loads_the_tools_it_names_that_a_partial_skill_lacks() {
        let tmp = tempfile::tempdir().unwrap();
        let service = bobs_mail_set_up_only(tmp.path()).await;
        let session = automated_session(&service);
        let whitelist = ["email.read".to_string(), "email.search".to_string()];

        let turn = workforce_agent::runner::CURRENT_USER_ID
            .scope(
                "bob".to_string(),
                turn_tools(&service, &session, Some(&whitelist)),
            )
            .await;

        let names = names_of(&turn);
        for tool in &whitelist {
            assert!(names.contains(tool), "{tool}: {names:?}");
        }
    }

    /// A tool a skill never registers on this hub (`google.setup` on Desk)
    /// never has it loaded again: the skill loads once; a tool that load did
    /// register, gone since (another person's reload), loads it again.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_tool_this_hub_never_registers_never_has_its_skill_loaded_again() {
        let tmp = tempfile::tempdir().unwrap();
        let (service, _server) =
            crate::serve::testing::service_on_mock_llm_with(tmp.path(), |config| {
                config.desk.enabled = true
            })
            .await;
        let vault = service.vault.clone().expect("agent vault");
        [
            ("skills/google/oauth_client/client_id", "cid"),
            ("skills/google/oauth_client/client_secret", "secret"),
            (
                "users/bob/skills/google/workspaces/work/refresh_token",
                "rt",
            ),
        ]
        .into_iter()
        .for_each(|(path, value)| vault.set(path, value).unwrap());
        let session = automated_session(&service);
        let whitelist = ["google".to_string()];
        let turn = || {
            workforce_agent::runner::CURRENT_USER_ID.scope(
                "bob".to_string(),
                turn_tools(&service, &session, Some(&whitelist)),
            )
        };
        let google = |names: Vec<String>| {
            sorted(
                names
                    .into_iter()
                    .filter(|name| name.starts_with("google."))
                    .collect(),
            )
        };

        let offered = google(names_of(&turn().await));
        assert!(!offered.is_empty());
        assert!(!service.tools.has("google.setup"), "not on Desk");
        assert_eq!(
            crate::skill_loader::missing_tools("google", &service.config, &service.tools, |_| true),
            Vec::<String>::new(),
            "nothing of google is missing on Desk once loaded"
        );

        service.skill_state.mark_unloaded("google");
        assert_eq!(google(names_of(&turn().await)), offered);
        assert!(
            !service.skill_state.is_loaded("google"),
            "not loaded again for the setup tool"
        );

        service.tools.unregister(&offered[0]);
        assert_eq!(google(names_of(&turn().await)), offered);
        assert!(
            service.skill_state.is_loaded("google"),
            "loaded again for the tool it registered"
        );
    }

    #[tokio::test]
    async fn turn_tools_honours_task_local_whitelist() {
        let tmp = tempfile::tempdir().unwrap();
        let service = plain_service(tmp.path()).await;
        let session = automated_session(&service);

        let full = turn_tools(&service, &session, None).await;
        assert!(!full.exclusive);
        let mut offered = service.tools.names();
        offered.retain(|name| name != crate::code::refactor::TOOL_NAME);
        assert_eq!(sorted(full.registry.names()), sorted(offered));

        let narrowed = workforce_agent::runner::with_tool_whitelist(
            Some(workforce_agent::runner::ToolWhitelist::for_turn(&[
                "memory".to_string(),
                "heartbeat".to_string(),
            ])),
            turn_tools(&service, &session, None),
        )
        .await;
        assert!(narrowed.exclusive);
        let names = names_of(&narrowed);
        assert!(names.iter().any(|n| n == "memory"));
        assert!(names.iter().any(|n| n == "heartbeat.list"));
        assert!(
            only_whitelisted_or_retrieval(&names, &["memory", "heartbeat"]),
            "{names:?}"
        );
    }

    /// A turn in a Desk group's boss conversation runs the agent's fenced
    /// memory as it is and asks the person before every call of any other of
    /// its tools, whatever a whitelist names; it never has this hub's own
    /// crew, and adopts nothing mid-turn. Any other conversation's turn has
    /// them all, unasked.
    #[tokio::test]
    async fn a_boss_conversations_turn_asks_before_anything_that_could_send() {
        let tmp = tempfile::tempdir().unwrap();
        let service = plain_service(tmp.path()).await;
        for name in [
            "http.request",
            "messaging.send",
            "web.fetch",
            "crew.overview",
            "subagent",
            "coding.fanout",
        ] {
            service.tools.register(named(name));
        }
        // The real memory tool, as the hub registers it.
        let memory = service.tools.get("memory").expect("the hub's memory tool");
        assert!(service.tools.is_builtin("memory"));
        assert_ne!(memory.description(), "stub");
        let boss = Session::new("desk:boss:k-acme", "sam", service.agent_id.as_str());
        let dm = Session::new("desk", "sam", service.agent_id.as_str());
        for whitelist in [None, Some(&["http".to_string(), "web".to_string()][..])] {
            let turn = turn_tools(&service, &boss, whitelist).await;
            assert!(turn.exclusive);
            let names = names_of(&turn);
            let asks = |n: &str| {
                turn.registry
                    .get(n)
                    .is_some_and(|t| t.approval_requirement().is_some())
            };
            assert!(
                names
                    .iter()
                    .all(|n| crate::boss_links::hold::kept(&turn.registry, n) != asks(n)),
                "each kept, or held: {names:?}"
            );
            for held in ["http.request", "messaging.send", "web.fetch"] {
                assert!(asks(held), "{held}");
                assert!(
                    turn.registry.get(held).is_some_and(|t| matches!(
                        t.approval_requirement_kind(&serde_json::json!({})),
                        workforce_agent::tools::Requirement::Never(_)
                    )),
                    "{held} is held from an agent that acts on its own too"
                );
            }
            assert!(
                !turn.registry.has("crew.overview"),
                "never this hub's own crew"
            );
            for delegating in ["subagent", "coding.fanout", "workflow", "agent_message"] {
                assert!(
                    !turn.registry.has(delegating),
                    "{delegating} starts a run of its own"
                );
            }
            assert!(!asks("memory"));
            assert!(names.iter().any(|n| n == "memory"), "{names:?}");
            assert!(std::ptr::addr_eq(
                Arc::as_ptr(&turn.registry.get("memory").unwrap()),
                Arc::as_ptr(&memory)
            ));
            service.tools.register(named("http.get"));
            assert!(turn.registry.adopt(&["http.get".into()]).is_empty());
        }
        // An MCP server or a skill shadowing it: held, never kept.
        service.tools.register(named("memory"));
        let shadowed = turn_tools(&service, &boss, None).await;
        assert!(shadowed
            .registry
            .get("memory")
            .is_some_and(|t| t.approval_requirement().is_some()));
        let plain = turn_tools(&service, &dm, None).await;
        assert!(["http.request", "messaging.send", "web.fetch"]
            .iter()
            .all(|n| plain
                .registry
                .get(n)
                .unwrap()
                .approval_requirement()
                .is_none()));
        assert!([
            "http.request",
            "messaging.send",
            "web.fetch",
            "crew.overview"
        ]
        .iter()
        .all(|n| plain.registry.has(n)));
    }

    /// A talk's turn is offered none of the tools that start other work or
    /// reach what is secret, nor takes one enabled during it; every tool that
    /// backs a promise of later work is among them. The person's own
    /// conversation has them all.
    #[tokio::test]
    async fn a_talks_turn_is_offered_nothing_that_outlives_it() {
        let tmp = tempfile::tempdir().unwrap();
        let service = plain_service(tmp.path()).await;
        for name in [
            "web.fetch",
            "vault.get",
            "connections.list",
            "crew.overview",
        ] {
            service.tools.register(named(name));
        }
        service.tools.register(Arc::new(Elsewhere));
        let talk = Session::new(
            &workforce_agent::talk::testing::new_channel("sam"),
            "sam",
            service.agent_id.as_str(),
        );
        let turn = turn_tools(&service, &talk, None).await;
        let names = names_of(&turn);
        assert!(names.iter().any(|n| n == "web.fetch"), "{names:?}");
        assert!(!names.iter().any(|n| n == Elsewhere.name()), "{names:?}");
        assert!(
            names.iter().all(|n| workforce_agent::talk::offered(n)),
            "{names:?}"
        );
        service.tools.register(named("watch"));
        assert!(turn.registry.adopt(&["watch".into()]).is_empty());
        for backing in crate::commitments::BACKING_TOOLS {
            assert!(!workforce_agent::talk::offered(backing), "{backing}");
        }
        let dm = Session::new("desk", "sam", service.agent_id.as_str());
        let own = turn_tools(&service, &dm, None).await;
        for name in ["vault.get", "connections.list", "watch", Elsewhere.name()] {
            assert!(own.registry.has(name), "{name}");
        }
    }

    /// The prod case: an agent not opted in to `code.refactor` runs every
    /// turn on a copy of its registry. A skill enabled mid-turn lands in the
    /// agent's registry; the turn's copy takes its tools when the call loads
    /// them, and still never takes the tool it hides.
    #[tokio::test]
    async fn a_turns_copy_takes_tools_enabled_during_it_but_not_hidden_ones() {
        let tmp = tempfile::tempdir().unwrap();
        let service = plain_service(tmp.path()).await;
        let session = automated_session(&service);
        let refactor = crate::code::refactor::TOOL_NAME;
        let turn = turn_tools(&service, &session, None).await;
        assert!(!turn.registry.has(refactor), "the turn runs on a copy");

        service.tools.register(named("tracker.create_issue"));
        assert!(!turn.registry.has("tracker.create_issue"));
        let taken = turn
            .registry
            .adopt(&["tracker.create_issue".into(), refactor.into()]);
        assert_eq!(taken, ["tracker.create_issue"]);
        assert!(!turn.registry.has(refactor));
    }

    #[tokio::test]
    async fn structural_editing_is_offered_only_to_an_agent_that_opted_in() {
        let tmp = tempfile::tempdir().unwrap();
        let service = plain_service(tmp.path()).await;
        let session = automated_session(&service);
        let refactor = crate::code::refactor::TOOL_NAME;
        assert!(service.tools.has(refactor), "registered for the hot opt-in");
        assert!(!turn_tools(&service, &session, None)
            .await
            .registry
            .has(refactor));

        let agent: workforce_common::settings::AgentWorkspaceConfig =
            toml::from_str("[tools.refactor]\nenabled = true\n").unwrap();
        service
            .resolved
            .store(crate::hub_core::resolved_config::ResolvedConfig::resolve(
                None,
                Some(&agent),
                &service.config,
                "anthropic",
                None,
            ));
        let full = turn_tools(&service, &session, None).await;
        assert!(full.registry.has(refactor));
        assert!(
            Arc::ptr_eq(&full.registry, &service.tools),
            "nothing to hide, nothing cloned"
        );
    }

    #[tokio::test]
    async fn turn_tools_falls_back_to_stamped_session_whitelist() {
        let tmp = tempfile::tempdir().unwrap();
        let service = plain_service(tmp.path()).await;
        let mut session = automated_session(&service);
        workforce_agent::runner::with_tool_whitelist(
            Some(workforce_agent::runner::ToolWhitelist::for_own_session(&[
                "notes".to_string(),
            ])),
            async { stamp_tool_whitelist(&mut session) },
        )
        .await;
        service.sessions.save(&session).unwrap();
        let resumed = service.sessions.get(&session.id).unwrap().unwrap();

        let tools = turn_tools(&service, &resumed, None).await;

        assert!(tools.exclusive, "a turn resumed by id keeps its surface");
        let names = names_of(&tools);
        assert!(names.iter().any(|n| n == "notes"));
        assert!(
            only_whitelisted_or_retrieval(&names, &["notes"]),
            "{names:?}"
        );
    }

    #[tokio::test]
    async fn whitelist_stamp_never_narrows_a_shared_session() {
        let tmp = tempfile::tempdir().unwrap();
        let service = plain_service(tmp.path()).await;
        let mut conversation = Session::new("briefing", "scheduler", service.agent_id.as_str());
        workforce_agent::runner::with_tool_whitelist(
            Some(workforce_agent::runner::ToolWhitelist::for_turn(&[
                "notes".to_string()
            ])),
            async { stamp_tool_whitelist(&mut conversation) },
        )
        .await;

        assert_eq!(conversation.tool_whitelist(), None);
        assert!(!turn_tools(&service, &conversation, None).await.exclusive);
    }

    #[tokio::test]
    async fn whitelist_composes_with_delivery_suppression() {
        let tmp = tempfile::tempdir().unwrap();
        let service = plain_service(tmp.path()).await;
        let session = automated_session(&service);

        let tools = workforce_agent::runner::SUPPRESS_DELIVERY_TOOLS
            .scope(
                true,
                turn_tools(&service, &session, Some(&["messaging".to_string()])),
            )
            .await;

        let names = names_of(&tools);
        assert!(names.iter().any(|n| n == "messaging.read"), "{names:?}");
        assert!(
            !names.iter().any(|n| n == "messaging.send"),
            "a whitelist never restores a delivery tool the caller took away"
        );
        assert!(only_whitelisted_or_retrieval(&names, &["messaging"]));
    }

    #[tokio::test]
    async fn whitelisted_configured_adapter_is_loaded_before_narrowing() {
        let tmp = tempfile::tempdir().unwrap();
        let service = plain_service(tmp.path()).await;
        service
            .vault
            .as_ref()
            .expect("the agent vault")
            .set("skills/linear/api_key", "lk_test")
            .unwrap();
        assert!(!service
            .tools
            .names()
            .iter()
            .any(|n| n.starts_with("linear.")));
        let session = automated_session(&service);

        let tools = turn_tools(&service, &session, Some(&["linear".to_string()])).await;

        let names = names_of(&tools);
        assert!(
            names.iter().any(|n| n.starts_with("linear.")),
            "the configured adapter the whitelist names is offered: {names:?}"
        );
        assert!(only_whitelisted_or_retrieval(&names, &["linear"]));
    }
}
