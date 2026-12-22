//! Linear skill — agent-callable tools for the Linear GraphQL API: tickets,
//! comments, labels, projects, milestones, project updates, initiatives,
//! documents, cycles, teams, workflow states and members.
//!
//! Authentication is via API key stored in the secrets vault or environment variables.
//! Supports both single-workspace and multi-workspace configurations. Deletes
//! and bulk label changes hold themselves for a person's approval.

pub mod client;
pub mod config;
pub mod event_handler;
pub mod tools;
pub mod types;

use std::collections::HashMap;
use std::sync::Arc;

use workforce_agent::tools::Tool;

use crate::adapters::utils::{
    build_instances, live_from_config, InstancePaths, Instances, LiveInstances,
};
use crate::definition::{
    CredentialRequirement, SkillDefinition, SkillPolicy, SkillRequirements, SkillTool,
};

pub use config::LinearSkillConfig;

/// Read-only Linear tools — the worker-safe read surface fed to
/// [`crate::adapters::read_only_adapter_tools`] and the outside reads.
pub fn read_tools() -> Vec<&'static str> {
    tools::tools_that_read(true)
}

/// The Linear tools that change something.
pub fn write_tools() -> Vec<&'static str> {
    tools::tools_that_read(false)
}

/// The Linear skill — provides tools for interacting with the Linear GraphQL API.
pub struct LinearSkill {
    clients: Arc<LiveInstances<client::LinearClient>>,
    default_workspace: String,
    default_team_id: Option<String>,
    /// Team key prefix → workspace name (e.g. "STA" → "contoso").
    prefix_map: Arc<HashMap<String, String>>,
}

impl LinearSkill {
    /// Create from config with static credentials captured at build time.
    /// Use [`LinearSkill::with_store`] for per-user credential resolution.
    pub fn new(config: LinearSkillConfig) -> eyre::Result<Self> {
        Self::build(config, None, |_, ws| {
            client::LinearClient::new(&ws.api_key, &ws.base_url)
        })
    }

    /// Build a `LinearSkill` whose clients resolve their API keys from
    /// `store` on every request. The store is expected to be a
    /// `LayeredUserVault` so per-user overrides
    /// (`users/{uid}/skills/linear/workspaces/{ws}/api_key`) take effect
    /// transparently. The hub uses this; single-tenant CLI uses
    /// [`LinearSkill::new`].
    pub fn with_store(
        config: LinearSkillConfig,
        store: Arc<dyn workforce_common::settings::SecretStore>,
    ) -> eyre::Result<Self> {
        let live = (Arc::clone(&store), Self::instance_paths());
        Self::build(config, Some(live), move |name, ws| {
            // A workspace's default team is a shared setting, read here for
            // any name (not only the loader's).
            let team = ws.default_team_id.clone().or_else(|| {
                let path = match name {
                    // The flat key's instance: the flat default team.
                    "default" => "skills/linear/default_team_id".to_string(),
                    _ => format!("skills/linear/workspaces/{name}/default_team_id"),
                };
                crate::adapters::auth::shared_get(store.as_ref(), &path)
            });
            client::LinearClient::with_store(Arc::clone(&store), name, &ws.base_url)
                .map(|c| c.with_default_team(team))
        })
    }

    fn build(
        config: LinearSkillConfig,
        live: Option<(
            Arc<dyn workforce_common::settings::SecretStore>,
            InstancePaths,
        )>,
        make: impl Fn(&str, &config::LinearWorkspaceConfig) -> eyre::Result<client::LinearClient>
            + Send
            + Sync
            + 'static,
    ) -> eyre::Result<Self> {
        // Each workspace's client carries its own (shared) default team, so
        // a call reads the default team of the workspace it resolves to.
        let make = move |name: &str, ws: &config::LinearWorkspaceConfig| {
            make(name, ws).map(|c| match ws.default_team_id.clone() {
                Some(team) => c.with_default_team(Some(team)),
                None => c,
            })
        };
        let resolved = config.resolve();
        let Instances { clients, default } = build_instances(
            "linear",
            &resolved,
            config.default_workspace.as_deref(),
            "No Linear workspaces configured. Set api_key or workspaces.",
            &make,
        )?;
        let default_team_id = resolved
            .iter()
            .find(|(name, _)| *name == default)
            .and_then(|(_, ws)| ws.default_team_id.clone());
        // Store-backed: the instances are the caller's, read per call, and
        // the default_team_id a call naming none falls back to is a shared one,
        // never one of the loader's own workspaces.
        let (default_team_id, clients) = match live {
            None => (
                default_team_id,
                LiveInstances::fixed(Instances {
                    clients,
                    default: default.clone(),
                }),
            ),
            Some((store, paths)) => (
                config.default_team_id.clone(),
                live_from_config(
                    store,
                    paths,
                    config.default_workspace.clone(),
                    resolved.clone(),
                    config::LinearWorkspaceConfig {
                        api_key: String::new(),
                        base_url: config::default_base_url(),
                        default_team_id: None,
                    },
                    make,
                ),
            ),
        };
        let clients = Arc::new(clients);
        Ok(Self {
            clients,
            default_workspace: default,
            default_team_id,
            prefix_map: Arc::new(config.prefix_map),
        })
    }

    /// Where this adapter's instances live in the vault.
    pub fn instance_paths() -> InstancePaths {
        InstancePaths::new(
            "skills/linear/workspaces/",
            "api_key",
            "skills/linear/api_key",
        )
    }

    /// The instances this skill exposes, read as whoever asks.
    pub fn instance_source(&self) -> Arc<dyn workforce_agent::llm::environment::InstanceSource> {
        Arc::clone(&self.clients) as Arc<dyn workforce_agent::llm::environment::InstanceSource>
    }

    /// Return all agent-callable tools.
    pub fn tools(&self) -> Vec<Arc<dyn Tool>> {
        tools::all(&tools::Ctx {
            clients: Arc::clone(&self.clients),
            default_workspace: self.default_workspace.clone(),
            default_team_id: self.default_team_id.clone(),
            prefix_map: Arc::clone(&self.prefix_map),
        })
    }

    /// Tool names provided by this skill, in registration order.
    pub fn tool_names() -> Vec<&'static str> {
        tools::tool_names()
    }

    /// Skill definition for the Linear integration: each tool as it
    /// describes itself, asking for approval exactly when it holds itself
    /// for one.
    pub fn definition() -> SkillDefinition {
        let (tools, default_policies) = tools::all(&tools::Ctx::unbound())
            .iter()
            .map(|tool| {
                (
                    SkillTool {
                        name: tool.name().to_string(),
                        description: tool.description().to_string(),
                        input_schema: tool.input_schema(),
                    },
                    SkillPolicy {
                        tool: tool.name().to_string(),
                        action: match tool.approval_requirement() {
                            Some(_) => "require_approval",
                            None => "allow",
                        }
                        .to_string(),
                    },
                )
            })
            .unzip();
        SkillDefinition {
            name: "linear-integration".to_string(),
            version: "1.0.0".to_string(),
            description: "Work in Linear: tickets (create, update, cancel, archive, trash and restore, relations, subscribers, cycles, links, comments), labels and label groups, projects with milestones, updates and dependencies, initiatives, documents, teams, workflow states and members"
                .to_string(),
            author: "workforce".to_string(),
            license: "MIT".to_string(),
            tools,
            event_sources: Vec::new(),
            default_policies,
            memory_schemas: Vec::new(),
            requirements: SkillRequirements {
                credentials: vec![CredentialRequirement {
                    name: "linear_api_key".to_string(),
                    r#type: "api_key".to_string(),
                    description: "Linear API Key".to_string(),
                }],
                config: Vec::new(),
            },
            dependencies: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bob's own key on a workspace whose default team is a shared setting:
    /// his calls get that team, though the loader never had the workspace.
    #[tokio::test]
    async fn a_workspaces_shared_default_team_reaches_each_persons_calls() {
        use crate::adapters::test_support::People;
        let store = People::new(&[("skills/linear/workspaces/acme/default_team_id", "team-acme")]);
        store.own("bob", "skills/linear/workspaces/acme/api_key", "lin_bob");
        store.own("ann", "skills/linear/workspaces/other/api_key", "lin_ann");
        let config = LinearSkillConfig {
            api_key: None,
            base_url: config::default_base_url(),
            default_team_id: None,
            workspaces: [(
                "other".to_string(),
                config::LinearWorkspaceConfig {
                    api_key: "lin_ann".into(),
                    base_url: config::default_base_url(),
                    default_team_id: None,
                },
            )]
            .into(),
            default_workspace: None,
            prefix_map: Default::default(),
        };
        let skill = LinearSkill::with_store(config, store).unwrap();
        let team = workforce_agent::runner::CURRENT_USER_ID.sync_scope("bob".to_string(), || {
            skill.clients.for_caller().0["acme"]
                .default_team_id()
                .map(str::to_string)
        });
        assert_eq!(team.as_deref(), Some("team-acme"));
    }

    fn named(names: &[&str], default_workspace: Option<&str>) -> LinearSkillConfig {
        LinearSkillConfig {
            api_key: None,
            base_url: "https://api.linear.app/graphql".to_string(),
            default_team_id: None,
            workspaces: names
                .iter()
                .map(|name| {
                    (
                        name.to_string(),
                        config::LinearWorkspaceConfig {
                            api_key: "k".to_string(),
                            base_url: "https://api.linear.app/graphql".to_string(),
                            default_team_id: Some(format!("{name}-team")),
                        },
                    )
                })
                .collect(),
            default_workspace: default_workspace.map(str::to_string),
            prefix_map: std::collections::HashMap::new(),
        }
    }

    #[test]
    fn the_default_team_follows_the_effective_default_workspace() {
        let sole = LinearSkill::new(named(&["acme"], None)).unwrap();
        assert_eq!(sole.default_workspace, "acme");
        assert_eq!(sole.default_team_id.as_deref(), Some("acme-team"));

        let selected = LinearSkill::new(named(&["acme", "client"], Some("client"))).unwrap();
        assert_eq!(selected.default_workspace, "client");
        assert_eq!(selected.default_team_id.as_deref(), Some("client-team"));

        let unselected = LinearSkill::new(named(&["acme", "client"], None)).unwrap();
        assert_eq!(unselected.default_workspace, "default");
        assert!(unselected.default_team_id.is_none());
    }

    #[test]
    fn tool_names_matches_registered_tools() {
        let cfg = LinearSkillConfig {
            api_key: Some("k".to_string()),
            base_url: "https://api.linear.app/graphql".to_string(),
            default_team_id: None,
            workspaces: std::collections::HashMap::new(),
            default_workspace: None,
            prefix_map: std::collections::HashMap::new(),
        };
        let skill = LinearSkill::new(cfg).unwrap();
        let registered: Vec<String> = skill.tools().iter().map(|t| t.name().to_string()).collect();
        let declared: Vec<String> = LinearSkill::tool_names()
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(
            registered, declared,
            "LinearSkill::tool_names() drifted from tools()"
        );
    }

    #[test]
    fn definition_lists_every_tool_and_asks_only_before_the_destructive_ones() {
        let def = LinearSkill::definition();
        let names: Vec<&str> = def.tools.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, LinearSkill::tool_names());
        assert_eq!(def.default_policies.len(), def.tools.len());
        let asking: Vec<&str> = def
            .default_policies
            .iter()
            .filter(|p| p.action == "require_approval")
            .map(|p| p.tool.as_str())
            .collect();
        assert_eq!(
            asking,
            [
                "linear.label_delete",
                "linear.issue_labels_bulk_update",
                "linear.issue_delete",
                "linear.project_delete",
                "linear.initiative_delete",
                "linear.document_delete",
            ]
        );
    }

    #[test]
    fn read_and_write_tool_lists_cover_all_tools() {
        crate::adapters::test_support::assert_read_write_partition(
            LinearSkill::tool_names(),
            &read_tools(),
            &write_tools(),
        );
    }
}
