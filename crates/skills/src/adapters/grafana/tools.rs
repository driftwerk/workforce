use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use chrono::Utc;
use reqwest::Method;
use serde_json::{json, Map, Value};
use tracing::warn;
use workforce_agent::tools::{Reach, Tool, ToolResult};

use super::client::{Body, Connection, GrafanaError, Session};
use super::query::{fenced, Reply};
use super::{alerting, catalog, loki, patterns, prometheus, tempo, OUTSIDE_READS};
use crate::adapters::export::Format;
use crate::adapters::utils::{unknown_instance, LiveInstances, LIVE_INSTANCE_DESCRIPTION};

const DATASOURCES_LIST: &str = concat!(
    "List the Loki, Prometheus and Tempo datasources (and any others) this Grafana token can query, with Grafana's version. Start here.",
    "\n\n",
    include_str!("SKILL.md"),
);
const LOKI_QUERY: &str = "Run a LogQL query on Loki: log lines (newest first, with any trace_id found) or, for a metric query like sum by (level) (count_over_time({app=\"api\"}[5m])), series. Window defaults to the last hour.";
const LOKI_LABELS_LIST: &str = "List Loki's label names, or with `label` that label's values, in a window (default 6 h). Pass `query` (a stream selector) to narrow. Use it to find the labels a log query can select on.";
const LOKI_EXPORT: &str = "Export every line of a Loki log query in an explicit window, out of context, as a spreadsheet or a tabular_artifact for data.query. For when grafana.loki_query's limit is not enough.";
const PROMETHEUS_QUERY: &str = "Run a PromQL query on Prometheus over a range (default the last hour, step auto) or at an instant. Series are ranked by their peak, with min, max, avg and last.";
const PROMETHEUS_SERIES_LIST: &str = "List the series (label sets) matching one or more selectors, like up{job=\"api\"}, in a window (default the last hour).";
const PROMETHEUS_LABELS_LIST: &str = "List Prometheus label names, or with `label` that label's values, in a window (default 6 h). Pass `match` (selectors) to narrow; label=__name__ lists metric names.";
const TEMPO_SEARCH: &str = "Search Tempo with TraceQL, like {resource.service.name=\"checkout\" && status=error}. Returns traces with their root service, duration and matching spans. Window defaults to the last hour.";
const TEMPO_TRACE_GET: &str = "Get one trace by id (from a log line's trace_id or grafana.tempo_search): its spans flattened, errors first, with services, durations, status, exceptions and the telling attributes.";
const ALERT_RULES_LIST: &str = "List Grafana-managed alert rules with their state, health and last evaluation error, and their alert instances (state as Grafana shows it, e.g. Alerting, Normal (Error), NoData). Filter by state, health, rule name or folder.";
const ALERTS_LIST: &str = concat!(
    "Grafana alerts firing now, and alert rules that can't be evaluated (health error, often shown as Normal (Error), which never fires), as findings. Built for a monitor to poll.",
    "\n\n",
    include_str!("MONITORING.md"),
    "\n```toml\n",
    include_str!("alerts.monitor.toml"),
    "```\n",
);
const LOG_PATTERNS: &str = concat!(
    "Group recent error lines from Loki into patterns per service (ids, times, addresses and numbers made placeholders), as findings, so a monitor alerts once per new kind of error.",
    "\n\n",
    include_str!("MONITORING.md"),
    "\n```toml\n",
    include_str!("log_patterns.monitor.toml"),
    "```\n",
);
const DASHBOARDS_SEARCH: &str = "Search Grafana dashboards by title, tag or folder.";
const DASHBOARD_GET: &str = "Get a dashboard by uid as its panels' queries (PromQL, LogQL, …) and its variables: a way to learn the queries a team already uses.";
const ANNOTATIONS_LIST: &str = "List Grafana annotations (deploys, incidents, alert state changes) in a window (default 24 h), by dashboard, tags or type.";
const API: &str = "Make any request to Grafana's HTTP API (paths under /api/), for what no other tool does. A GET only reads; anything else changes Grafana and waits for approval. Prefer the dedicated tools.";

const API_METHODS: [&str; 5] = ["GET", "POST", "PUT", "PATCH", "DELETE"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    DatasourcesList,
    LokiQuery,
    LokiLabelsList,
    LokiExport,
    PrometheusQuery,
    PrometheusSeriesList,
    PrometheusLabelsList,
    TempoSearch,
    TempoTraceGet,
    AlertRulesList,
    AlertsList,
    LogPatterns,
    DashboardsSearch,
    DashboardGet,
    AnnotationsList,
    Api,
}

fn string(description: &str) -> Value {
    json!({ "type": "string", "description": description })
}

fn integer(description: &str) -> Value {
    json!({ "type": "integer", "minimum": 1, "description": description })
}

fn one_or_more(description: &str) -> Value {
    json!({
        "anyOf": [{ "type": "string" }, { "type": "array", "items": { "type": "string" } }],
        "description": description,
    })
}

fn datasource(kind: &str) -> (&'static str, Value) {
    (
        "datasource",
        string(&format!(
            "The {kind} datasource's uid or name from grafana.datasources_list; defaults to the only or default one"
        )),
    )
}

fn window(default: &str) -> [(&'static str, Value); 2] {
    [
        (
            "from",
            json!({ "type": ["string", "integer"], "description": format!("Start: epoch seconds, RFC 3339, or now-15m, now-2h, now-1d. Default {default} before `to`") }),
        ),
        (
            "to",
            json!({ "type": ["string", "integer"], "description": "End, in the same forms. Default now" }),
        ),
    ]
}

impl Op {
    pub const ALL: [Op; 16] = [
        Op::DatasourcesList,
        Op::LokiQuery,
        Op::LokiLabelsList,
        Op::LokiExport,
        Op::PrometheusQuery,
        Op::PrometheusSeriesList,
        Op::PrometheusLabelsList,
        Op::TempoSearch,
        Op::TempoTraceGet,
        Op::AlertRulesList,
        Op::AlertsList,
        Op::LogPatterns,
        Op::DashboardsSearch,
        Op::DashboardGet,
        Op::AnnotationsList,
        Op::Api,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Op::DatasourcesList => "grafana.datasources_list",
            Op::LokiQuery => "grafana.loki_query",
            Op::LokiLabelsList => "grafana.loki_labels_list",
            Op::LokiExport => "grafana.loki_export",
            Op::PrometheusQuery => "grafana.prometheus_query",
            Op::PrometheusSeriesList => "grafana.prometheus_series_list",
            Op::PrometheusLabelsList => "grafana.prometheus_labels_list",
            Op::TempoSearch => "grafana.tempo_search",
            Op::TempoTraceGet => "grafana.tempo_trace_get",
            Op::AlertRulesList => "grafana.alert_rules_list",
            Op::AlertsList => "grafana.alerts_list",
            Op::LogPatterns => "grafana.log_patterns",
            Op::DashboardsSearch => "grafana.dashboards_search",
            Op::DashboardGet => "grafana.dashboard_get",
            Op::AnnotationsList => "grafana.annotations_list",
            Op::Api => "grafana.api",
        }
    }

    fn description(self) -> &'static str {
        match self {
            Op::DatasourcesList => DATASOURCES_LIST,
            Op::LokiQuery => LOKI_QUERY,
            Op::LokiLabelsList => LOKI_LABELS_LIST,
            Op::LokiExport => LOKI_EXPORT,
            Op::PrometheusQuery => PROMETHEUS_QUERY,
            Op::PrometheusSeriesList => PROMETHEUS_SERIES_LIST,
            Op::PrometheusLabelsList => PROMETHEUS_LABELS_LIST,
            Op::TempoSearch => TEMPO_SEARCH,
            Op::TempoTraceGet => TEMPO_TRACE_GET,
            Op::AlertRulesList => ALERT_RULES_LIST,
            Op::AlertsList => ALERTS_LIST,
            Op::LogPatterns => LOG_PATTERNS,
            Op::DashboardsSearch => DASHBOARDS_SEARCH,
            Op::DashboardGet => DASHBOARD_GET,
            Op::AnnotationsList => ANNOTATIONS_LIST,
            Op::Api => API,
        }
    }

    fn properties(self) -> Vec<(&'static str, Value)> {
        let labels = |selector: (&'static str, Value), kind: &str| {
            vec![
                (
                    "label",
                    string("A label whose values to list; omit for label names"),
                ),
                selector,
                datasource(kind),
            ]
            .into_iter()
            .chain(window("6h"))
            .collect()
        };
        match self {
            Op::DatasourcesList => vec![("type", string("Only this plugin type: loki, prometheus, tempo, …"))],
            Op::LokiQuery => [
                ("query", string("LogQL, e.g. {service_name=\"checkout\"} |= \"error\" | json")),
                ("limit", integer("Lines at most; default 100, max 1000")),
                ("direction", json!({ "type": "string", "enum": ["backward", "forward"], "description": "backward (newest first, default) or forward" })),
                ("instant", json!({ "type": "boolean", "description": "Evaluate a metric query at `to` only" })),
                datasource("Loki"),
            ]
            .into_iter()
            .chain(window("1h"))
            .collect(),
            Op::LokiLabelsList => labels(("query", string("A stream selector to narrow by, e.g. {namespace=\"prod\"}")), "Loki"),
            Op::LokiExport => [
                ("query", string("A LogQL log query (not a metric query)")),
                ("max_records", integer("Lines at most; default 20000, max 100000")),
                ("format", json!({ "type": "string", "enum": [Format::Xlsx.name(), Format::Artifact.name()], "description": Format::SCHEMA_DESCRIPTION })),
                datasource("Loki"),
            ]
            .into_iter()
            .chain(window("1h"))
            .collect(),
            Op::PrometheusQuery => [
                ("query", string("PromQL, e.g. sum by (code) (rate(http_requests_total{job=\"api\"}[5m]))")),
                ("step", json!({ "type": ["string", "integer"], "description": "Seconds, or like 30s, 5m; default the range over 250" })),
                ("instant", json!({ "type": "boolean", "description": "Evaluate at `to` only" })),
                ("max_series", integer("Series at most; default 50, max 200")),
                datasource("Prometheus"),
            ]
            .into_iter()
            .chain(window("1h"))
            .collect(),
            Op::PrometheusSeriesList => [
                ("match", one_or_more("Series selectors, e.g. up{job=\"api\"}")),
                ("limit", integer("Series at most; default 100, max 1000")),
                datasource("Prometheus"),
            ]
            .into_iter()
            .chain(window("1h"))
            .collect(),
            Op::PrometheusLabelsList => labels(("match", one_or_more("Series selectors to narrow by")), "Prometheus"),
            Op::TempoSearch => [
                ("query", string("TraceQL; default {} (every trace)")),
                ("limit", integer("Traces at most; default 20, max 100")),
                ("spans_per_set", integer("Matching spans shown per trace; default 3, max 10")),
                datasource("Tempo"),
            ]
            .into_iter()
            .chain(window("1h"))
            .collect(),
            Op::TempoTraceGet => [
                ("trace_id", string("The trace id, up to 32 hex digits")),
                ("max_spans", integer("Spans at most, errors first; default 200, max 1000")),
                datasource("Tempo"),
            ]
            .into_iter()
            .chain(window("1d"))
            .collect(),
            Op::AlertRulesList => vec![
                ("state", json!({ "anyOf": [{ "type": "string" }, { "type": "array", "items": { "type": "string" } }], "description": "firing, pending, inactive, nodata, normal, error or recovering; one or more" })),
                ("health", json!({ "type": "string", "enum": ["ok", "error", "nodata"] })),
                ("rule_name", string("Rules whose name contains this")),
                ("folder_uid", string("Only this folder's rules")),
                ("limit_alerts", integer("Instances shown per rule; default 5, max 50")),
                ("group_limit", integer("Rule groups per page; default 50, max 200")),
                ("page_token", string("next_page_token from the previous page")),
            ],
            Op::AlertsList => vec![
                ("filter", one_or_more("Alertmanager matchers, e.g. severity=\"critical\"")),
                ("include_silenced", json!({ "type": "boolean", "description": "Default false" })),
                ("include_rule_errors", json!({ "type": "boolean", "description": "Also rules that can't be evaluated; default true" })),
            ],
            Op::LogPatterns => vec![
                ("selector", string("A stream selector, e.g. {namespace=\"prod\"}")),
                ("filter", string("A LogQL line filter; default |~ \"(?i)(error|exception|panic|fatal|critical)\", \"\" for none")),
                ("group_by", string("The label lines are grouped by; default service_name, then service, app, job")),
                ("minutes", json!({ "type": "integer", "minimum": 5, "maximum": 1440, "description": "The window; default 60" })),
                ("limit", integer("Newest lines sampled; default 2000, max 5000")),
                datasource("Loki"),
            ],
            Op::DashboardsSearch => vec![
                ("query", string("Words in the title")),
                ("tag", one_or_more("Dashboards with every one of these tags")),
                ("folder_uid", string("Only this folder's dashboards")),
                ("limit", integer("Default 50, max 500")),
                ("page", integer("Page, from 1")),
            ],
            Op::DashboardGet => vec![("uid", string("The dashboard's uid"))],
            Op::AnnotationsList => [
                ("dashboard_uid", string("Only this dashboard's annotations")),
                ("tags", one_or_more("Annotations with these tags")),
                ("type", json!({ "type": "string", "enum": ["alert", "annotation"] })),
                ("limit", integer("Default 100, max 1000")),
            ]
            .into_iter()
            .chain(window("1d"))
            .collect(),
            Op::Api => vec![
                ("method", json!({ "type": "string", "enum": API_METHODS })),
                ("path", string("A path under /api/, e.g. /api/health")),
                ("query", json!({ "type": "object", "description": "Query parameters: strings, numbers, booleans or arrays of them" })),
                ("body", json!({ "description": "A JSON body" })),
            ],
        }
    }

    fn required(self) -> &'static [&'static str] {
        match self {
            Op::LokiQuery | Op::PrometheusQuery => &["query"],
            Op::LokiExport => &["query", "from"],
            Op::PrometheusSeriesList => &["match"],
            Op::TempoTraceGet => &["trace_id"],
            Op::LogPatterns => &["selector"],
            Op::DashboardGet => &["uid"],
            Op::Api => &["method", "path"],
            Op::DatasourcesList
            | Op::LokiLabelsList
            | Op::PrometheusLabelsList
            | Op::TempoSearch
            | Op::AlertRulesList
            | Op::AlertsList
            | Op::DashboardsSearch
            | Op::AnnotationsList => &[],
        }
    }

    async fn run(self, session: Session, input: Value) -> Result<Reply, GrafanaError> {
        let now = Utc::now();
        let session = &session;
        let input = &input;
        match self {
            Op::DatasourcesList => catalog::datasources(session, input).await,
            Op::LokiQuery => loki::query(session, input, now).await,
            Op::LokiLabelsList => loki::labels(session, input, now).await,
            Op::LokiExport => loki::export(session, input, now).await,
            Op::PrometheusQuery => prometheus::query(session, input, now).await,
            Op::PrometheusSeriesList => prometheus::series_list(session, input, now).await,
            Op::PrometheusLabelsList => prometheus::labels(session, input, now).await,
            Op::TempoSearch => tempo::search(session, input, now).await,
            Op::TempoTraceGet => tempo::trace_get(session, input, now).await,
            Op::AlertRulesList => alerting::rules(session, input).await,
            Op::AlertsList => alerting::findings(session, input).await.map(Reply::Found),
            Op::LogPatterns => patterns::findings(session, input, now)
                .await
                .map(Reply::Found),
            Op::DashboardsSearch => catalog::dashboards(session, input).await,
            Op::DashboardGet => catalog::dashboard(session, input).await,
            Op::AnnotationsList => catalog::annotations(session, input, now).await,
            Op::Api => api(session, input).await,
        }
    }
}

/// A request for the escape hatch, checked before it is sent.
#[derive(Debug, PartialEq)]
pub struct ApiCall {
    pub method: Method,
    pub path: String,
    pub query: Vec<(String, String)>,
}

impl ApiCall {
    pub fn read(input: &Value) -> Result<Self, GrafanaError> {
        let method = input["method"]
            .as_str()
            .map(|m| m.trim().to_ascii_uppercase())
            .filter(|m| API_METHODS.contains(&m.as_str()))
            .ok_or_else(|| {
                GrafanaError::Invalid(format!(
                    "`method` is required: one of {}",
                    API_METHODS.join(", ")
                ))
            })?;
        let path = input["path"].as_str().map(str::trim).unwrap_or_default();
        let plain = path.starts_with("/api/")
            && !["..", "//", "?", "#", "\\"]
                .iter()
                .any(|bad| path.contains(bad))
            && !path.chars().any(|c| c.is_whitespace() || c.is_control());
        if !plain {
            return Err(GrafanaError::Invalid(
                "`path` must be a path under /api/ with no scheme, host, query, `..` or `//`; put parameters in `query`".into(),
            ));
        }
        Ok(Self {
            method: Method::from_bytes(method.as_bytes())
                .map_err(|_| GrafanaError::Invalid("`method` is not a method".into()))?,
            path: path.to_string(),
            query: query_pairs(&input["query"])?,
        })
    }
}

fn query_pairs(query: &Value) -> Result<Vec<(String, String)>, GrafanaError> {
    let scalar = |value: &Value| match value {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    };
    let refuse = |key: &str| {
        GrafanaError::Invalid(format!(
            "`query.{key}` must be a string, number, boolean or an array of them"
        ))
    };
    match query {
        Value::Null => Ok(Vec::new()),
        Value::Object(map) => map
            .iter()
            .flat_map(|(key, value)| match value {
                Value::Array(items) => items
                    .iter()
                    .map(|item| {
                        scalar(item)
                            .map(|v| (key.clone(), v))
                            .ok_or_else(|| refuse(key))
                    })
                    .collect::<Vec<_>>(),
                value => vec![scalar(value)
                    .map(|v| (key.clone(), v))
                    .ok_or_else(|| refuse(key))],
            })
            .collect(),
        _ => Err(GrafanaError::Invalid("`query` must be an object".into())),
    }
}

async fn api(session: &Session, input: &Value) -> Result<Reply, GrafanaError> {
    let call = ApiCall::read(input)?;
    let body = input.get("body").filter(|b| !b.is_null());
    let said = [
        ("method", json!(call.method.as_str())),
        ("path", json!(call.path)),
    ];
    match session
        .call(call.method.clone(), &call.path, &call.query, body)
        .await?
    {
        Body::Json(value) => Ok(Reply::Found(fenced("grafana_api", said, &value))),
        Body::Text(text) => Ok(Reply::Found(fenced("grafana_api", said, &json!(text)))),
        Body::Empty => Ok(Reply::Nothing(format!(
            "Grafana answered {} {} with no content",
            call.method, call.path
        ))),
    }
}

#[derive(Clone)]
pub struct Ctx {
    clients: Arc<LiveInstances<Connection>>,
    default: String,
}

impl Ctx {
    pub fn new(clients: Arc<LiveInstances<Connection>>, default: String) -> Self {
        Self { clients, default }
    }

    fn session(&self, input: &Value) -> Result<Session, GrafanaError> {
        let (clients, default) = self.clients.for_caller_or(&self.default);
        let name = workforce_agent::llm::environment::resolve_instance(
            "grafana",
            input["instance"].as_str(),
            &default,
            &clients,
        )
        .map_err(|d| GrafanaError::Refused(d.message))?;
        clients
            .get(&name)
            .ok_or_else(|| {
                GrafanaError::Invalid(
                    unknown_instance("Grafana instance", &name, &clients).to_string(),
                )
            })?
            .session()
    }
}

pub struct GrafanaTool {
    op: Op,
    ctx: Ctx,
}

impl GrafanaTool {
    pub fn new(op: Op, ctx: Ctx) -> Self {
        Self { op, ctx }
    }
}

#[async_trait]
impl Tool for GrafanaTool {
    fn name(&self) -> &str {
        self.op.name()
    }

    fn description(&self) -> &str {
        self.op.description()
    }

    fn input_schema(&self) -> Value {
        let properties: Map<String, Value> = self
            .op
            .properties()
            .into_iter()
            .chain([("instance", string(LIVE_INSTANCE_DESCRIPTION))])
            .map(|(key, schema)| (key.to_string(), schema))
            .collect();
        json!({ "type": "object", "properties": properties, "required": self.op.required() })
    }

    fn reach(&self, _input: &Value) -> Option<Reach> {
        (self.op != Op::Api).then_some(Reach::Reads)
    }

    fn reads_outside_content(&self) -> bool {
        OUTSIDE_READS.contains(&self.op.name())
    }

    async fn execute(&self, input: Value) -> eyre::Result<ToolResult> {
        let started = Instant::now();
        let outcome = match self.ctx.session(&input) {
            Ok(session) => self.op.run(session, input).await,
            Err(e) => Err(e),
        };
        Ok(result(self.op, outcome, started))
    }
}

fn result(op: Op, outcome: Result<Reply, GrafanaError>, started: Instant) -> ToolResult {
    let ms = started.elapsed().as_millis() as u64;
    match outcome {
        Ok(Reply::Found(value)) => ToolResult::success(value, ms),
        Ok(Reply::Nothing(message)) => ToolResult::empty(message, ms),
        Err(GrafanaError::RateLimited {
            message,
            retry_after,
        }) => ToolResult::rate_limited(message, retry_after, ms),
        Err(e) => {
            warn!(tool = op.name(), error = %e, "Grafana call failed");
            ToolResult::failure(e.to_string(), ms)
        }
    }
}

#[cfg(test)]
mod tests;
