pub mod alerting;
pub mod catalog;
pub mod client;
pub mod loki;
pub mod patterns;
pub mod prometheus;
pub mod query;
pub mod tempo;
pub mod tools;

use std::collections::HashMap;
use std::sync::Arc;

use workforce_agent::llm::environment::InstanceSource;
use workforce_agent::tools::Tool;
use workforce_common::settings::SecretStore;

pub use client::GrafanaInstanceConfig;

use crate::adapters::utils::{build_instances, InstancePaths, Instances, LiveInstances};

pub const READ_TOOLS: &[&str] = &[
    "grafana.datasources_list",
    "grafana.loki_query",
    "grafana.loki_labels_list",
    "grafana.loki_export",
    "grafana.prometheus_query",
    "grafana.prometheus_series_list",
    "grafana.prometheus_labels_list",
    "grafana.tempo_search",
    "grafana.tempo_trace_get",
    "grafana.alert_rules_list",
    "grafana.alerts_list",
    "grafana.log_patterns",
    "grafana.dashboards_search",
    "grafana.dashboard_get",
    "grafana.annotations_list",
];

pub const WRITE_TOOLS: &[&str] = &["grafana.api"];

/// Text nobody vouches for reaches the model here: log lines, label values,
/// span attributes, alert annotations and dashboard titles.
pub const OUTSIDE_READS: &[&str] = &[
    "grafana.loki_query",
    "grafana.loki_labels_list",
    "grafana.loki_export",
    "grafana.prometheus_query",
    "grafana.prometheus_series_list",
    "grafana.prometheus_labels_list",
    "grafana.tempo_search",
    "grafana.tempo_trace_get",
    "grafana.alert_rules_list",
    "grafana.alerts_list",
    "grafana.log_patterns",
    "grafana.dashboards_search",
    "grafana.dashboard_get",
    "grafana.annotations_list",
];

pub const ALERTS_MONITOR_RECIPE: &str = include_str!("alerts.monitor.toml");
pub const LOG_PATTERNS_MONITOR_RECIPE: &str = include_str!("log_patterns.monitor.toml");

pub const DEFAULT_INSTANCE: &str = "skills/grafana/default_instance";

/// Grafana instances held from a static config (workforce-local-mcp).
#[derive(Debug, Clone, Default)]
pub struct GrafanaSkillConfig {
    pub instances: HashMap<String, GrafanaInstanceConfig>,
    pub default_instance: Option<String>,
}

pub struct GrafanaSkill {
    clients: Arc<LiveInstances<client::Connection>>,
    default: String,
}

impl GrafanaSkill {
    /// Instances read per call, as the caller, from `store`.
    pub fn with_store(store: Arc<dyn SecretStore>, selector: Option<String>) -> Self {
        let reads = Arc::clone(&store);
        let clients = LiveInstances::live(store, Self::instance_paths(), selector, move |name| {
            client::Connection::vault(Arc::clone(&reads), name)
        });
        Self {
            clients: Arc::new(clients),
            default: "default".into(),
        }
    }

    /// Instances held from `config`.
    pub fn new(config: GrafanaSkillConfig) -> eyre::Result<Self> {
        let mut resolved: Vec<(String, GrafanaInstanceConfig)> =
            config.instances.into_iter().collect();
        resolved.sort_by(|a, b| a.0.cmp(&b.0));
        let Instances { clients, default } = build_instances(
            "grafana",
            &resolved,
            config.default_instance.as_deref(),
            "No Grafana instances configured. Set api_token and site_url.",
            |_, instance| client::Connection::fixed(instance.clone()),
        )?;
        Ok(Self {
            clients: Arc::new(LiveInstances::fixed(Instances {
                clients,
                default: default.clone(),
            })),
            default,
        })
    }

    pub fn instance_paths() -> InstancePaths {
        InstancePaths::new(
            "skills/grafana/instances/",
            "api_token",
            "skills/grafana/api_token",
        )
    }

    pub fn instance_source(&self) -> Arc<dyn InstanceSource> {
        Arc::clone(&self.clients) as Arc<dyn InstanceSource>
    }

    pub fn tools(&self) -> Vec<Arc<dyn Tool>> {
        let ctx = tools::Ctx::new(Arc::clone(&self.clients), self.default.clone());
        tools::Op::ALL
            .into_iter()
            .map(|op| Arc::new(tools::GrafanaTool::new(op, ctx.clone())) as Arc<dyn Tool>)
            .collect()
    }

    pub fn tool_names() -> Vec<&'static str> {
        tools::Op::ALL.into_iter().map(tools::Op::name).collect()
    }
}
