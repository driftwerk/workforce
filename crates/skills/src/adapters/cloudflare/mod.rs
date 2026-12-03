pub mod client;
pub mod graphql;
pub mod security;
pub mod tools;

use std::sync::Arc;

use workforce_agent::llm::environment::InstanceSource;
use workforce_agent::tools::Tool;
use workforce_common::settings::SecretStore;

use crate::adapters::utils::{InstancePaths, LiveInstances};

pub const READ_TOOLS: &[&str] = &[
    "cloudflare.token_verify",
    "cloudflare.accounts_list",
    "cloudflare.zones_list",
    "cloudflare.analytics_query",
    "cloudflare.security_events",
];

pub const WRITE_TOOLS: &[&str] = &[];

/// Text nobody vouches for reaches the model here: what visitors sent (paths, user agents,
/// referers), rule descriptions and network names.
pub const OUTSIDE_READS: &[&str] = &["cloudflare.analytics_query", "cloudflare.security_events"];

pub const MONITOR_RECIPE: &str = include_str!("monitor.toml");

pub const DEFAULT_ACCOUNT: &str = "skills/cloudflare/default_account";

pub struct CloudflareSkill {
    clients: Arc<LiveInstances<client::Connection>>,
    default: String,
}

impl CloudflareSkill {
    pub fn with_store(store: Arc<dyn SecretStore>, selector: Option<String>, base: &str) -> Self {
        let base = base.to_string();
        let reads = Arc::clone(&store);
        let clients = LiveInstances::live(store, Self::instance_paths(), selector, move |name| {
            client::Connection::new(Arc::clone(&reads), name, &base)
        });
        Self {
            clients: Arc::new(clients),
            default: "default".into(),
        }
    }

    pub fn instance_paths() -> InstancePaths {
        InstancePaths::new(
            "skills/cloudflare/accounts/",
            "api_token",
            "skills/cloudflare/api_token",
        )
    }

    pub fn instance_source(&self) -> Arc<dyn InstanceSource> {
        Arc::clone(&self.clients) as Arc<dyn InstanceSource>
    }

    pub fn tools(&self) -> Vec<Arc<dyn Tool>> {
        let ctx = tools::Ctx::new(Arc::clone(&self.clients), self.default.clone());
        tools::Op::ALL
            .into_iter()
            .map(|op| Arc::new(tools::CloudflareTool::new(op, ctx.clone())) as Arc<dyn Tool>)
            .collect()
    }

    pub fn tool_names() -> Vec<&'static str> {
        tools::Op::ALL.into_iter().map(tools::Op::name).collect()
    }
}
