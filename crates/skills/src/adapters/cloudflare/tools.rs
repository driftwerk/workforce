use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use chrono::Utc;
use serde_json::{json, Map, Value};
use tracing::warn;
use workforce_agent::security::external_content::wrap_external_content;
use workforce_agent::tools::{Reach, Tool, ToolResult};

use super::client::{
    account_tag, clamp_per_page, CloudflareError, Connection, Owner, Page, Session, TokenStatus,
    MAX_PER_PAGE, MIN_PER_PAGE,
};
use super::graphql::{self, Answer};
use super::{security, OUTSIDE_READS};
use crate::adapters::utils::{
    coerce_to_u64, unknown_instance, LiveInstances, LIVE_INSTANCE_DESCRIPTION,
};

const SOURCE: &str = "cloudflare_analytics";

const TOKEN_VERIFY: &str = "Check the connection's Cloudflare token: whether it is active, when it expires, and whether a user or an account owns it.";
const ACCOUNTS_LIST: &str = "List the Cloudflare accounts this token can see (id, name, type).";
const ZONES_LIST: &str = "Find zones (domains) and their 32-character ids. Pass `name` to resolve one domain to the zoneTag analytics queries need.";
const ANALYTICS_QUERY: &str = concat!(
    "Run a read-only Cloudflare GraphQL Analytics query (zone or account traffic, cache, status codes, firewall events).",
    "\n\n",
    include_str!("SKILL.md"),
);
const SECURITY_EVENTS: &str = concat!(
    "Watch a zone for unusual Cloudflare firewall activity: spikes, new rules firing, one IP or network hammering. Built for a monitor to poll.",
    "\n\n",
    include_str!("SECURITY.md"),
    "\n```toml\n",
    include_str!("monitor.toml"),
    "```\n",
);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    TokenVerify,
    AccountsList,
    ZonesList,
    AnalyticsQuery,
    SecurityEvents,
}

enum Reply {
    Found(Value),
    Nothing(String),
}

impl Op {
    pub const ALL: [Op; 5] = [
        Op::TokenVerify,
        Op::AccountsList,
        Op::ZonesList,
        Op::AnalyticsQuery,
        Op::SecurityEvents,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Op::TokenVerify => "cloudflare.token_verify",
            Op::AccountsList => "cloudflare.accounts_list",
            Op::ZonesList => "cloudflare.zones_list",
            Op::AnalyticsQuery => "cloudflare.analytics_query",
            Op::SecurityEvents => "cloudflare.security_events",
        }
    }

    fn description(self) -> &'static str {
        match self {
            Op::TokenVerify => TOKEN_VERIFY,
            Op::AccountsList => ACCOUNTS_LIST,
            Op::ZonesList => ZONES_LIST,
            Op::AnalyticsQuery => ANALYTICS_QUERY,
            Op::SecurityEvents => SECURITY_EVENTS,
        }
    }

    fn properties(self) -> Vec<(&'static str, Value)> {
        let paging = || {
            vec![
                ("page", json!({ "type": "integer", "minimum": 1 })),
                (
                    "per_page",
                    json!({ "type": "integer", "minimum": MIN_PER_PAGE, "maximum": MAX_PER_PAGE, "description": "Default 20, from 5 to 50" }),
                ),
            ]
        };
        match self {
            Op::TokenVerify => Vec::new(),
            Op::AccountsList => paging(),
            Op::ZonesList => [
                (
                    "name",
                    json!({ "type": "string", "description": "Exact domain, e.g. example.com" }),
                ),
                (
                    "account_id",
                    json!({ "type": "string", "description": "Only this account's zones (32 hex). Defaults to the connection's account_id when set" }),
                ),
                (
                    "status",
                    json!({ "type": "string", "enum": ["active", "pending", "initializing", "moved"] }),
                ),
            ]
            .into_iter()
            .chain(paging())
            .collect(),
            Op::AnalyticsQuery => vec![
                (
                    "query",
                    json!({ "type": "string", "description": "A GraphQL query. Use variables for zoneTag/accountTag and times" }),
                ),
                (
                    "variables",
                    json!({ "type": "object", "description": "e.g. {\"zoneTag\": \"<id from zones_list>\", \"since\": \"2026-12-01\", \"until\": \"2026-12-03\"}. accountTag is filled from the connection when the query declares $accountTag" }),
                ),
            ],
            Op::SecurityEvents => vec![
                (
                    "zone",
                    json!({ "type": "string", "description": "The zone's 32-character id from cloudflare.zones_list, or its domain" }),
                ),
                (
                    "minutes",
                    json!({ "type": "integer", "enum": [5, 15, 60], "description": "The window; default 15" }),
                ),
                (
                    "sensitivity",
                    json!({ "type": "string", "enum": ["low", "medium", "high"], "description": "Default medium" }),
                ),
            ],
        }
    }

    fn required(self) -> &'static [&'static str] {
        match self {
            Op::AnalyticsQuery => &["query"],
            Op::SecurityEvents => &["zone"],
            Op::TokenVerify | Op::AccountsList | Op::ZonesList => &[],
        }
    }

    async fn run(self, session: Session, input: Value) -> Result<Reply, CloudflareError> {
        match self {
            Op::TokenVerify => session
                .verify()
                .await
                .map(|status| Reply::Found(verified(&status))),
            Op::AccountsList => {
                let page = session.list("/accounts", &paged(&input)).await?;
                Ok(listed("accounts", &page, slim_account, || {
                    "The token sees no accounts".to_string()
                }))
            }
            Op::ZonesList => {
                let name = text(&input, "name").map(domain);
                let query: Vec<(&str, String)> = paged(&input)
                    .into_iter()
                    .chain(zone_filters(
                        &session,
                        name.as_deref(),
                        text(&input, "account_id"),
                    )?)
                    .chain(text(&input, "status").map(|s| ("status", s.to_string())))
                    .collect();
                let page = session.list("/zones", &query).await?;
                Ok(listed("zones", &page, slim_zone, || {
                    name.as_deref().map_or_else(
                        || "This token can read no zones: it needs Zone › Zone › Read".to_string(),
                        no_zone_named,
                    )
                }))
            }
            Op::AnalyticsQuery => {
                let query = graphql::checked(input["query"].as_str().unwrap_or_default())?;
                let variables =
                    graphql::variables(query, input.get("variables"), session.account_id())?;
                let body = session.graphql(query, &variables).await?;
                Ok(match graphql::answer(body)? {
                    Answer::Rows { data, errors } => Reply::Found(fenced(&data, errors)),
                    Answer::Nothing(message) => Reply::Nothing(message.to_string()),
                })
            }
            Op::SecurityEvents => security::run(&session, &input, Utc::now())
                .await
                .map(Reply::Found),
        }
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

    fn session(&self, input: &Value) -> Result<Session, CloudflareError> {
        let (clients, default) = self.clients.for_caller_or(&self.default);
        let name = workforce_agent::llm::environment::resolve_instance(
            "cloudflare",
            input["account"].as_str(),
            &default,
            &clients,
        )
        .map_err(|d| CloudflareError::Refused(d.message))?;
        clients
            .get(&name)
            .ok_or_else(|| {
                CloudflareError::Invalid(
                    unknown_instance("Cloudflare connection", &name, &clients).to_string(),
                )
            })?
            .session()
    }
}

pub struct CloudflareTool {
    op: Op,
    ctx: Ctx,
}

impl CloudflareTool {
    pub fn new(op: Op, ctx: Ctx) -> Self {
        Self { op, ctx }
    }
}

#[async_trait]
impl Tool for CloudflareTool {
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
            .chain([(
                "account",
                json!({ "type": "string", "description": LIVE_INSTANCE_DESCRIPTION }),
            )])
            .map(|(key, schema)| (key.to_string(), schema))
            .collect();
        json!({ "type": "object", "properties": properties, "required": self.op.required() })
    }

    fn reach(&self, _input: &Value) -> Option<Reach> {
        Some(Reach::Reads)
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

fn result(op: Op, outcome: Result<Reply, CloudflareError>, started: Instant) -> ToolResult {
    let ms = started.elapsed().as_millis() as u64;
    match outcome {
        Ok(Reply::Found(value)) => ToolResult::success(value, ms),
        Ok(Reply::Nothing(message)) => ToolResult::empty(message, ms),
        Err(CloudflareError::RateLimited {
            message,
            retry_after,
        }) => ToolResult::rate_limited(message, retry_after, ms),
        Err(e) => {
            warn!(tool = op.name(), error = %e, "Cloudflare call failed");
            ToolResult::failure(e.to_string(), ms)
        }
    }
}

pub(super) fn text<'a>(input: &'a Value, key: &str) -> Option<&'a str> {
    input[key].as_str().map(str::trim).filter(|v| !v.is_empty())
}

pub(super) fn domain(raw: &str) -> String {
    raw.trim().trim_end_matches('.').to_lowercase()
}

pub(super) fn zone_filters(
    session: &Session,
    name: Option<&str>,
    account: Option<&str>,
) -> Result<Vec<(&'static str, String)>, CloudflareError> {
    let account = account
        .map(account_tag)
        .transpose()?
        .or_else(|| session.account_id().map(str::to_string));
    Ok(name
        .map(|name| ("name", name.to_string()))
        .into_iter()
        .chain(account.map(|id| ("account.id", id)))
        .collect())
}

pub(super) fn no_zone_named(name: &str) -> String {
    format!("No zone named {name} that this token can read: check the spelling, and that the token has Zone › Zone › Read on it")
}

fn paged(input: &Value) -> Vec<(&'static str, String)> {
    vec![
        (
            "page",
            coerce_to_u64(&input["page"])
                .filter(|p| *p > 0)
                .unwrap_or(1)
                .to_string(),
        ),
        (
            "per_page",
            clamp_per_page(coerce_to_u64(&input["per_page"])).to_string(),
        ),
    ]
}

fn listed(
    key: &str,
    page: &Page,
    slim: fn(&Value) -> Value,
    none: impl FnOnce() -> String,
) -> Reply {
    match page.total_count == 0 && page.result.is_empty() {
        true => Reply::Nothing(none()),
        false => Reply::Found(Value::Object(
            paging(page)
                .into_iter()
                .chain([(key.to_string(), page.result.iter().map(slim).collect())])
                .collect(),
        )),
    }
}

fn paging(page: &Page) -> Map<String, Value> {
    let next_page = (page.page < page.total_pages).then_some(page.page + 1);
    [
        ("page", json!(page.page)),
        ("total_pages", json!(page.total_pages)),
        ("total_count", json!(page.total_count)),
        ("next_page", json!(next_page)),
    ]
    .into_iter()
    .map(|(key, value)| (key.to_string(), value))
    .collect()
}

fn slim_zone(zone: &Value) -> Value {
    json!({
        "id": zone["id"],
        "name": zone["name"],
        "status": zone["status"],
        "paused": zone["paused"],
        "plan": zone["plan"]["name"],
        "account_id": zone["account"]["id"],
        "account_name": zone["account"]["name"],
    })
}

fn slim_account(account: &Value) -> Value {
    json!({ "id": account["id"], "name": account["name"], "type": account["type"] })
}

fn verified(status: &TokenStatus) -> Value {
    let (owner, account_id) = match &status.owner {
        Owner::User => ("user", None),
        Owner::Account(id) => ("account", Some(id)),
    };
    json!({
        "status": status.status,
        "id": status.id,
        "expires_on": status.expires_on,
        "not_before": status.not_before,
        "owner": owner,
        "account_id": account_id,
    })
}

fn fenced(data: &Value, errors: Vec<Value>) -> Value {
    let rendered = serde_json::to_string(data).unwrap_or_default();
    let errors = (!errors.is_empty()).then(|| ("errors".to_string(), Value::Array(errors)));
    Value::Object(
        [
            ("source".to_string(), json!(SOURCE)),
            (
                "data".to_string(),
                json!(wrap_external_content(&rendered, SOURCE).wrapped_content),
            ),
        ]
        .into_iter()
        .chain(errors)
        .collect(),
    )
}

#[cfg(test)]
mod tests;
