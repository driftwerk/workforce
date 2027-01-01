//! Jira Cloud agent-callable tools.
//!
//! Each tool accepts an optional `workspace` parameter that overrides the
//! default workspace selection. When the input contains a `project_key` or
//! an `issue_key` like `ENG-123`, the prefix is matched against the
//! configured `prefix_map` to auto-route the request to the right tenant.
//!
//! User-authored content (summaries, descriptions, comment bodies, rendered
//! HTML) is passed through `wrap_external_content` so prompt-injection
//! attempts in Jira data can't escape the security boundary.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use eyre::Result;
use serde_json::{json, Value};
use tracing::{info, warn};

use workforce_agent::security::external_content::wrap_external_content;
use workforce_agent::tools::image_view::{
    stage_for_view, view_pending_note, within_view_cap, MAX_VIEW_BYTES, VIEWED_IMAGES_KEY,
};
use workforce_agent::tools::{Tool, ToolResult};

use crate::adapters::utils::{
    coerce_to_i64, coerce_to_u64, instance_choices, unknown_instance, LiveInstances,
};

use super::client::{JiraClient, AGILE, REST};
use super::markdown::markdown_to_adf;

use workforce_agent::tools::view::{ApprovalView, FieldKind, FieldSpec, Undo, ViewSpec};

const ISSUE_CREATE_VIEW: ViewSpec = ViewSpec {
    one: "create an issue",
    many: "create {n} issues",
    service: "Jira",
    connection: &["/workspace"],
    fields: &[
        FieldSpec::new("Project", FieldKind::Mono, &["/project_key"]),
        FieldSpec::new("Type", FieldKind::Tag, &["/issue_type"]),
        FieldSpec::new("Summary", FieldKind::Text, &["/summary"]),
        FieldSpec::new("Priority", FieldKind::Tag, &["/priority"]),
        FieldSpec::new("Labels", FieldKind::Tag, &["/labels"]),
    ],
    undo: Undo::Undoable,
};

const ISSUE_UPDATE_VIEW: ViewSpec = ViewSpec {
    one: "update an issue",
    many: "update {n} issues",
    fields: &[
        FieldSpec::new("Issue", FieldKind::Mono, &["/issue_key"]),
        FieldSpec::new("Summary", FieldKind::Text, &["/summary"]),
        FieldSpec::new("Priority", FieldKind::Tag, &["/priority"]),
        FieldSpec::new("Labels", FieldKind::Tag, &["/labels"]),
    ],
    ..ISSUE_CREATE_VIEW
};

const ISSUE_DELETE_VIEW: ViewSpec = ViewSpec {
    one: "delete an issue",
    many: "delete {n} issues",
    fields: &[FieldSpec::new("Issue", FieldKind::Mono, &["/issue_key"])],
    undo: Undo::Delete,
    ..ISSUE_CREATE_VIEW
};

const ISSUE_ASSIGN_VIEW: ViewSpec = ViewSpec {
    one: "assign an issue",
    many: "assign {n} issues",
    fields: &[
        FieldSpec::new("Issue", FieldKind::Mono, &["/issue_key"]),
        FieldSpec::new("To", FieldKind::Mono, &["/account_id"]),
    ],
    ..ISSUE_CREATE_VIEW
};

const ISSUE_TRANSITION_VIEW: ViewSpec = ViewSpec {
    one: "move an issue on",
    many: "move {n} issues on",
    fields: &[
        FieldSpec::new("Issue", FieldKind::Mono, &["/issue_key"]),
        FieldSpec::new("To", FieldKind::Tag, &["/transition"]),
    ],
    ..ISSUE_CREATE_VIEW
};

const COMMENT_ADD_VIEW: ViewSpec = ViewSpec {
    one: "comment on an issue",
    many: "comment on {n} issues",
    fields: &[
        FieldSpec::new("Issue", FieldKind::Mono, &["/issue_key"]),
        FieldSpec::new("Comment", FieldKind::Text, &["/body"]),
    ],
    undo: Undo::Irreversible,
    ..ISSUE_CREATE_VIEW
};

const ATTACHMENT_ADD_VIEW: ViewSpec = ViewSpec {
    one: "attach a file to an issue",
    many: "attach {n} files to issues",
    fields: &[
        FieldSpec::new("Issue", FieldKind::Mono, &["/issue_key"]),
        FieldSpec::new("File", FieldKind::Mono, &["/path"]),
    ],
    ..ISSUE_CREATE_VIEW
};

const WORKLOG_ADD_VIEW: ViewSpec = ViewSpec {
    one: "log time on an issue",
    many: "log time on {n} issues",
    fields: &[
        FieldSpec::new("Issue", FieldKind::Mono, &["/issue_key"]),
        FieldSpec::new("Time", FieldKind::Tag, &["/time_spent"]),
        FieldSpec::new("Started", FieldKind::Date, &["/started"]),
        FieldSpec::new("Comment", FieldKind::Text, &["/comment"]),
    ],
    ..ISSUE_CREATE_VIEW
};

// ──────────────────────────────────────────────────────────────────────
// Helpers
// ──────────────────────────────────────────────────────────────────────

/// Wrap a JSON string field with security boundary markers if it contains content.
/// The most of an issue's rendered description one `jira.search` row carries.
pub const SEARCH_DESCRIPTION_MAX: usize = 8_000;

/// `value`'s text cut to `max` characters, marked where it was cut; anything
/// else as it is.
fn clip_chars(value: &Value, max: usize) -> Value {
    match value.as_str() {
        Some(s) if s.chars().count() > max => {
            Value::String(format!("{}…", s.chars().take(max).collect::<String>()))
        }
        _ => value.clone(),
    }
}

fn wrap_field(value: &Value, source: &str) -> Value {
    match value.as_str() {
        Some(s) if !s.is_empty() => Value::String(wrap_external_content(s, source).wrapped_content),
        _ => value.clone(),
    }
}

/// Map an issue's `fields.attachment` array into a compact, agent-facing list of
/// `{ id, filename, mime_type, size }`. The agent passes an `id` to
/// `jira.get_attachment` to read the file. `filename` is attacker-controllable,
/// so it is wrapped; absent or non-array input yields an empty list.
fn attachment_summaries(fields: &Value) -> Vec<Value> {
    fields["attachment"]
        .as_array()
        .map(|atts| {
            atts.iter()
                .map(|a| {
                    json!({
                        "id": a["id"],
                        "filename": wrap_field(&a["filename"], "jira.get_issue.attachment_filename"),
                        "mime_type": a["mimeType"],
                        "size": a["size"],
                        "thumbnail": a.get("thumbnail").is_some_and(|t| t.is_string()),
                        "created": a["created"],
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// The roles a site's own custom fields play, by the field ids a caller
/// names (`custom_fields`): `points`, `sprint`, `start_date`,
/// `development` and `rank` (Jira Software's Rank, each issue's place on
/// its boards). Ids differ per site; `jira.list_fields` finds them.
const CUSTOM_ROLES: &[&str] = &["points", "sprint", "start_date", "development", "rank"];

/// The custom field ids `input.custom_fields` names, by role: only ids
/// that look like one (`customfield_123`), so nothing else is asked for.
fn custom_fields(input: &Value) -> Vec<(&'static str, String)> {
    CUSTOM_ROLES
        .iter()
        .filter_map(|role| {
            let id = input["custom_fields"][role].as_str()?;
            let ok = id
                .strip_prefix("customfield_")
                .is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()));
            ok.then(|| (*role, id.to_string()))
        })
        .collect()
}

/// An issue another one points at (its parent, a linked issue): key,
/// summary (wrapped), type, and status.
fn issue_ref(i: &Value, source: &str) -> Value {
    let f = &i["fields"];
    json!({
        "key": i["key"],
        "summary": wrap_field(&f["summary"], source),
        "issuetype": f["issuetype"]["name"],
        "hierarchy_level": f["issuetype"]["hierarchyLevel"],
        "status": f["status"]["name"],
        "status_category": f["status"]["statusCategory"]["key"],
    })
}

/// The Development field's pull-request summary (`devsummarycf`): how many
/// PRs and their overall state, from the JSON Jira keeps inside its text
/// (`{pullrequest={…}, json={"cachedValue":…}}`). Null when it has none.
fn development_summary(v: &Value) -> Value {
    let parsed = match v {
        Value::String(s) => s
            .find("json=")
            .and_then(|at| {
                let rest = s[at + 5..].trim_end();
                let rest = rest.strip_suffix('}').unwrap_or(rest);
                serde_json::from_str::<Value>(rest).ok()
            })
            .unwrap_or(Value::Null),
        Value::Object(_) => v.clone(),
        _ => Value::Null,
    };
    let overall = &parsed["cachedValue"]["summary"]["pullrequest"]["overall"];
    match overall["count"].as_u64() {
        Some(count) if count > 0 => json!({
            "count": count,
            "state": overall["state"],
            "open": overall["open"],
        }),
        _ => Value::Null,
    }
}

/// What a search row or a read issue carries besides its own words, for
/// each field asked for (`asked`; `None`: every one): parent, sub-tasks and
/// links reduced to key, summary, type and status, components and fix versions by
/// name, comments by count, and the site's custom fields by role. Never a
/// comment's or a linked issue's body.
fn issue_extras(
    f: &Value,
    asked: Option<&[String]>,
    custom: &[(&'static str, String)],
    source: &str,
) -> serde_json::Map<String, Value> {
    let wants = |name: &str| asked.is_none_or(|a| a.iter().any(|f| f == name));
    let names = |v: &Value, what: &str| -> Value {
        Value::Array(
            v.as_array()
                .into_iter()
                .flatten()
                .map(|c| wrap_field(&c["name"], &format!("{source}.{what}")))
                .collect(),
        )
    };
    let mut out = serde_json::Map::new();
    if wants("issuetype") {
        out.insert(
            "issuetype_level".into(),
            f["issuetype"]["hierarchyLevel"].clone(),
        );
    }
    if wants("parent") && f["parent"].is_object() {
        out.insert(
            "parent".into(),
            issue_ref(&f["parent"], &format!("{source}.parent_summary")),
        );
    }
    if wants("subtasks") {
        out.insert(
            "subtasks".into(),
            Value::Array(
                f["subtasks"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    // Each one's key, summary (wrapped), type and status:
                    // Jira's own sub-task rows say no more (not who has it).
                    .map(|s| issue_ref(s, &format!("{source}.subtask_summary")))
                    .collect(),
            ),
        );
    }
    if wants("issuelinks") {
        out.insert(
            "issuelinks".into(),
            Value::Array(
                f["issuelinks"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|l| {
                        // Read from this issue: an inward issue is what it
                        // "is blocked by", an outward one what it "blocks".
                        let (direction, other) = match (&l["inwardIssue"], &l["outwardIssue"]) {
                            (i, _) if i.is_object() => ("inward", i),
                            (_, o) if o.is_object() => ("outward", o),
                            _ => return None,
                        };
                        let mut r = issue_ref(other, &format!("{source}.link_summary"));
                        r["direction"] = json!(direction);
                        r["link_type"] = l["type"]["name"].clone();
                        r["relation"] = l["type"][direction].clone();
                        Some(r)
                    })
                    .collect(),
            ),
        );
    }
    if wants("components") {
        out.insert("components".into(), names(&f["components"], "component"));
    }
    if wants("fixVersions") {
        out.insert(
            "fix_versions".into(),
            names(&f["fixVersions"], "fix_version"),
        );
    }
    if wants("comment") {
        out.insert("comment_total".into(), f["comment"]["total"].clone());
    }
    if wants("created") {
        out.insert("created".into(), f["created"].clone());
    }
    if wants("reporter") {
        out.insert("reporter".into(), f["reporter"]["displayName"].clone());
        out.insert(
            "reporter_account_id".into(),
            f["reporter"]["accountId"].clone(),
        );
    }
    for (role, id) in custom {
        let v = &f[id.as_str()];
        let value = match *role {
            "points" => v.as_f64().map_or(Value::Null, |p| json!(p)),
            "start_date" => v.as_str().map_or(Value::Null, |d| json!(d)),
            "development" => development_summary(v),
            // A LexoRank (`0|i0000f:`): Jira's own string, never a person's.
            "rank" => v.as_str().map_or(Value::Null, |r| json!(r)),
            // A sprint field holds every sprint the issue was in: each
            // one's name (wrapped), state and dates.
            _ => Value::Array(
                v.as_array()
                    .into_iter()
                    .flatten()
                    .map(|s| {
                        json!({
                            "name": wrap_field(&s["name"], &format!("{source}.sprint")),
                            "state": s["state"],
                            "start": s["startDate"],
                            "end": s["endDate"],
                        })
                    })
                    .collect(),
            ),
        };
        out.insert((*role).into(), value);
    }
    out
}

/// Resolve which Jira workspace to use for a given tool input.
///
/// Resolution order:
/// 1. Explicit `workspace` parameter (errors if unknown).
/// 2. `project_key` (uppercase) → `prefix_map` lookup.
/// 3. `issue_key` "ENG-123" → take "ENG" → `prefix_map` lookup.
/// 4. Fall back to `default_workspace`.
fn resolve_client(
    clients: &HashMap<String, Arc<JiraClient>>,
    default_workspace: &str,
    prefix_map: &HashMap<String, String>,
    input: &Value,
) -> Result<Arc<JiraClient>> {
    let requested = input
        .get("workspace")
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .or_else(|| routed_workspace(clients, prefix_map, input));
    let name = workforce_agent::llm::environment::resolve_instance(
        "jira",
        requested.as_deref(),
        default_workspace,
        clients,
    )
    .map_err(|d| eyre::eyre!("{}", d.message))?;
    // One wording whether it was named or the default: a program reads it
    // back for the names (`workforce_core::instances`).
    clients
        .get(&name)
        .cloned()
        .ok_or_else(|| unknown_instance("Jira workspace", &name, clients))
}

/// Workspace auto-routed from a `project_key` / `issue_key` prefix (uppercased),
/// but only when the mapped workspace is actually configured — otherwise `None`,
/// so the caller falls back to the default (or the environment pin).
fn routed_workspace(
    clients: &HashMap<String, Arc<JiraClient>>,
    prefix_map: &HashMap<String, String>,
    input: &Value,
) -> Option<String> {
    let from_prefix = |prefix: &str| {
        prefix_map
            .get(&prefix.to_uppercase())
            .filter(|name| clients.contains_key(*name))
            .cloned()
    };
    if let Some(pk) = input.get("project_key").and_then(|v| v.as_str()) {
        if let Some(name) = from_prefix(pk) {
            return Some(name);
        }
    }
    input
        .get("issue_key")
        .and_then(|v| v.as_str())
        .and_then(|ik| ik.split_once('-'))
        .and_then(|(prefix, _)| from_prefix(prefix))
}

/// Build a dynamic description for the `workspace` parameter, listing the
/// available workspaces so the LLM knows what's valid.
///
/// A set read per caller names none: a schema is built once and shown to
/// everyone, and one person's workspaces are theirs to know.
fn workspace_description(instances: &LiveInstances<JiraClient>) -> String {
    if instances.is_live() {
        return "Jira workspace name. Uses your default if omitted; issue/project keys also \
                auto-route via configured project prefixes."
            .to_string();
    }
    let (clients, default_workspace) = instances.for_caller();
    let (clients, default_workspace) = (&*clients, default_workspace.as_str());
    if clients.len() <= 1 {
        return "Jira workspace name. Uses the default if omitted.".to_string();
    }
    format!(
        "Jira workspace name. {} Issue/project keys also auto-route via configured project prefixes.",
        instance_choices(clients, default_workspace, "workspace")
    )
}

/// Coerce a caller-supplied value into an Atlassian Document Format (ADF)
/// document for REST v3 `description` and comment `body` fields.
///
/// - Objects pass through unchanged so callers can hand over raw ADF.
/// - `null` and empty / whitespace-only strings produce an empty ADF doc.
/// - Everything else is treated as markdown and rendered into ADF nodes.
fn to_adf(value: &Value) -> Value {
    if value.is_object() {
        return value.clone();
    }
    markdown_to_adf(value.as_str().unwrap_or(""))
}

/// Whether a flattened Jira field error is a priority-name rejection — the
/// case where listing the instance's actual priorities lets the caller
/// self-correct in one round.
fn is_priority_rejection(error: &str) -> bool {
    let lower = error.to_ascii_lowercase();
    lower.contains("priority") && (lower.contains("invalid") || lower.contains("not valid"))
}

/// The teaching suffix: every priority name quoted VERBATIM — priority
/// names can carry significant whitespace (a live instance has
/// "Not Prioritised "), and a trimmed name is one Jira then rejects.
fn priority_hint(names: &[String]) -> String {
    let quoted: Vec<String> = names.iter().map(|n| format!("\"{n}\"")).collect();
    format!("Valid priorities on this Jira: {}", quoted.join(", "))
}

/// Append the instance's valid priorities when Jira rejected the one
/// supplied. Fetches only when the error classifies, and fails open to the
/// original message on any lookup problem — a worse error is never worth a
/// different failure.
async fn enrich_priority_error(error: eyre::Report, client: &JiraClient) -> eyre::Report {
    let text = error.to_string();
    if !is_priority_rejection(&text) {
        return error;
    }
    let Ok(list) = client.get(&format!("{REST}/priority")).await else {
        return error;
    };
    let names: Vec<String> = list
        .as_array()
        .map(|priorities| {
            priorities
                .iter()
                .filter_map(|p| p["name"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    if names.is_empty() {
        return error;
    }
    eyre::eyre!("{text}\n{}", priority_hint(&names))
}

/// Resolve the project key from the explicit input or the client's default.
fn resolve_project_key<'a>(
    input: &'a Value,
    client: &'a JiraClient,
) -> std::result::Result<String, String> {
    if let Some(s) = input.get("project_key").and_then(|v| v.as_str()) {
        return Ok(s.to_string());
    }
    client
        .default_project()
        .map(|s| s.to_string())
        .ok_or_else(|| {
            "Missing 'project_key' parameter and no default_project configured".to_string()
        })
}

/// Required string field extractor with a clean error message.
fn required_str<'a>(input: &'a Value, key: &str) -> std::result::Result<&'a str, String> {
    input
        .get(key)
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("Missing required parameter '{key}'"))
}

macro_rules! resolve_or_fail {
    ($self:ident, $input:ident, $start:ident) => {{
        // The caller's workspaces, read now: never the loader's.
        let (clients, default_workspace) = $self.instances.for_caller();
        match resolve_client(&clients, &default_workspace, &$self.prefix_map, &$input) {
            Ok(c) => c,
            Err(e) => {
                return Ok(ToolResult::failure(
                    format!("{e}"),
                    $start.elapsed().as_millis() as u64,
                ))
            }
        }
    }};
}

macro_rules! jira_tool_struct {
    ($name:ident) => {
        pub struct $name {
            instances: Arc<LiveInstances<JiraClient>>,
            prefix_map: Arc<HashMap<String, String>>,
        }

        impl $name {
            /// A fixed set of workspaces (static config, tests).
            pub fn new(
                clients: Arc<HashMap<String, Arc<JiraClient>>>,
                default_workspace: String,
                prefix_map: Arc<HashMap<String, String>>,
            ) -> Self {
                let clients = Arc::try_unwrap(clients).unwrap_or_else(|c| (*c).clone());
                Self::with_instances(
                    Arc::new(LiveInstances::fixed_map(clients, &default_workspace)),
                    prefix_map,
                )
            }

            /// Workspaces read as the caller on each call.
            pub fn with_instances(
                instances: Arc<LiveInstances<JiraClient>>,
                prefix_map: Arc<HashMap<String, String>>,
            ) -> Self {
                Self {
                    instances,
                    prefix_map,
                }
            }

            fn workspace_desc(&self) -> String {
                workspace_description(&self.instances)
            }
        }
    };
}

// ──────────────────────────────────────────────────────────────────────
// 1. jira.search — JQL search via the new /search/jql endpoint
// ──────────────────────────────────────────────────────────────────────

jira_tool_struct!(JiraSearchTool);

#[async_trait]
impl Tool for JiraSearchTool {
    fn name(&self) -> &str {
        "jira.search"
    }
    fn description(&self) -> &str {
        "Search Jira issues using JQL. Returns a paginated list with key, summary, status, assignee."
    }
    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "workspace": { "type": "string", "description": self.workspace_desc() },
                "jql": { "type": "string", "description": "JQL query, e.g. 'project = ENG AND status = \"In Progress\"'" },
                "fields": { "type": "array", "items": { "type": "string" }, "description": "Field IDs to return (default: summary,status,assignee,priority,updated)" },
                "next_page_token": { "type": "string", "description": "Pagination cursor from a previous response" },
                "max_results": { "type": "integer", "description": "Page size (default 50, max 100)" },
                "custom_fields": { "type": "object", "description": "This site's custom field ids by role, from jira.list_fields: points, sprint, start_date, development, rank (e.g. {\"points\": \"customfield_10016\"}). Each comes back under its role's name." }
            },
            "required": ["jql"]
        })
    }
    async fn execute(&self, input: Value) -> Result<ToolResult> {
        let start = std::time::Instant::now();
        let client = resolve_or_fail!(self, input, start);
        let jql = match required_str(&input, "jql") {
            Ok(s) => s.to_string(),
            Err(e) => return Ok(ToolResult::failure(e, start.elapsed().as_millis() as u64)),
        };
        let max_results = coerce_to_u64(&input["max_results"]).unwrap_or(50).min(100);

        let default_fields = vec![
            "summary".to_string(),
            "status".to_string(),
            "assignee".to_string(),
            "priority".to_string(),
            "updated".to_string(),
            "issuetype".to_string(),
        ];
        let mut fields: Vec<String> = input
            .get("fields")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or(default_fields);
        let custom = custom_fields(&input);
        fields.extend(custom.iter().map(|(_, id)| id.clone()));
        let asked = fields.clone();

        // A description asked for comes rendered, as `jira.get_issue` gives it.
        let described = fields.iter().any(|f| f == "description");
        let labelled = fields.iter().any(|f| f == "labels");
        let attached = fields.iter().any(|f| f == "attachment");
        let due = fields.iter().any(|f| f == "duedate");
        let mut body = json!({
            "jql": jql,
            "maxResults": max_results,
            "fields": fields,
        });
        if described {
            body["expand"] = json!("renderedFields");
        }
        if let Some(token) = input.get("next_page_token").and_then(|v| v.as_str()) {
            body["nextPageToken"] = json!(token);
        }

        let path = format!("{REST}/search/jql");
        let duration_ms = start.elapsed().as_millis() as u64;
        match client.post(&path, &body).await {
            Ok(resp) => {
                let issues = resp
                    .get("issues")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                let summary: Vec<Value> = issues
                    .iter()
                    .map(|i| {
                        let f = &i["fields"];
                        let mut out = json!({
                            "key": i["key"],
                            "id": i["id"],
                            "summary": wrap_field(&f["summary"], "jira.search.summary"),
                            "status": f["status"]["name"],
                            "status_category": f["status"]["statusCategory"]["key"],
                            "assignee": f["assignee"]["displayName"],
                            "assignee_account_id": f["assignee"]["accountId"],
                            "priority": f["priority"]["name"],
                            "issuetype": f["issuetype"]["name"],
                            "updated": f["updated"],
                        });
                        // A page of descriptions stays small: each is clipped
                        // before it is wrapped; get_issue reads one whole.
                        if described {
                            out["description_html"] = wrap_field(
                                &clip_chars(
                                    &i["renderedFields"]["description"],
                                    SEARCH_DESCRIPTION_MAX,
                                ),
                                "jira.search.description",
                            );
                        }
                        if attached {
                            out["attachments"] = Value::Array(attachment_summaries(f));
                        }
                        if due {
                            out["duedate"] = f["duedate"].clone();
                        }
                        if let Value::Object(o) = &mut out {
                            o.extend(issue_extras(f, Some(&asked), &custom, "jira.search"));
                        }
                        if labelled {
                            out["labels"] = Value::Array(
                                f["labels"]
                                    .as_array()
                                    .into_iter()
                                    .flatten()
                                    .map(|l| wrap_field(l, "jira.search.label"))
                                    .collect(),
                            );
                        }
                        out
                    })
                    .collect();
                info!(count = summary.len(), "Jira search");
                Ok(ToolResult::success(
                    json!({
                        "count": summary.len(),
                        "issues": summary,
                        "next_page_token": resp.get("nextPageToken"),
                        "is_last": resp.get("isLast"),
                    }),
                    duration_ms,
                ))
            }
            Err(e) => {
                warn!(error = %e, "Jira search failed");
                Ok(ToolResult::from_report(
                    &e.wrap_err("Jira search failed"),
                    duration_ms,
                ))
            }
        }
    }
}

// ──────────────────────────────────────────────────────────────────────
// 2. jira.get_issue
// ──────────────────────────────────────────────────────────────────────

jira_tool_struct!(JiraGetIssueTool);

#[async_trait]
impl Tool for JiraGetIssueTool {
    fn name(&self) -> &str {
        "jira.get_issue"
    }
    fn description(&self) -> &str {
        "Get full details of a Jira issue including comments, status, assignee, rendered description, and attachment list. Read an attachment's contents with jira.get_attachment."
    }
    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "workspace": { "type": "string", "description": self.workspace_desc() },
                "issue_key": { "type": "string", "description": "Issue key, e.g. 'ENG-123'" },
                "custom_fields": { "type": "object", "description": "This site's custom field ids by role, from jira.list_fields: points, sprint, start_date, development, rank. Each comes back under its role's name." },
                "description_adf": { "type": "boolean", "description": "Also answer the description as Jira stores it (Atlassian Document Format), as JSON text under `description_adf`." },
                "changelog": { "type": "boolean", "description": "Also answer the issue's change history (`changelog`): its newest 100 entries, oldest first." }
            },
            "required": ["issue_key"]
        })
    }
    async fn execute(&self, input: Value) -> Result<ToolResult> {
        let start = std::time::Instant::now();
        let client = resolve_or_fail!(self, input, start);
        let key = match required_str(&input, "issue_key") {
            Ok(s) => s.to_string(),
            Err(e) => return Ok(ToolResult::failure(e, start.elapsed().as_millis() as u64)),
        };
        let custom = custom_fields(&input);

        let path = format!("{REST}/issue/{key}?expand=renderedFields,changelog");
        let duration_ms = start.elapsed().as_millis() as u64;
        match client.get(&path).await {
            Ok(issue) => {
                let f = &issue["fields"];
                let rendered = &issue["renderedFields"];
                let out = json!({
                    "key": issue["key"],
                    "id": issue["id"],
                    "summary": wrap_field(&f["summary"], "jira.get_issue.summary"),
                    "description_html": wrap_field(&rendered["description"], "jira.get_issue.description"),
                    "status": f["status"]["name"],
                    "status_category": f["status"]["statusCategory"]["key"],
                    "issuetype": f["issuetype"]["name"],
                    "priority": f["priority"]["name"],
                    "assignee": {
                        "display_name": f["assignee"]["displayName"],
                        "account_id": f["assignee"]["accountId"],
                    },
                    "reporter": {
                        "display_name": f["reporter"]["displayName"],
                        "account_id": f["reporter"]["accountId"],
                    },
                    "labels": f["labels"],
                    "created": f["created"],
                    "updated": f["updated"],
                    "comment_count": f["comment"]["total"],
                    "duedate": f["duedate"],
                    "attachments": attachment_summaries(f),
                });
                let mut out = out;
                // The description as Jira stores it, when asked: JSON text,
                // wrapped as the rendered one is.
                if input["description_adf"].as_bool() == Some(true) && f["description"].is_object()
                {
                    out["description_adf"] = wrap_field(
                        &Value::String(f["description"].to_string()),
                        "jira.get_issue.description",
                    );
                    // Jira's own address of it, which names its site.
                    out["self"] = issue["self"].clone();
                }
                if let Value::Object(o) = &mut out {
                    // Its labels and reporter are said above, as before.
                    let mut extras = issue_extras(f, None, &custom, "jira.get_issue");
                    extras.remove("reporter");
                    o.extend(extras);
                    if input["changelog"].as_bool() == Some(true) {
                        o.insert("changelog".into(), changelog_of(&issue["changelog"]));
                    }
                }
                Ok(ToolResult::success(out, duration_ms))
            }
            Err(e) => Ok(ToolResult::from_report(
                &e.wrap_err(format!("Failed to get issue {key}")),
                duration_ms,
            )),
        }
    }
}

/// The most of an issue's changelog `jira.get_issue` answers.
const CHANGELOG_MAX: usize = 100;

/// An issue's expanded `changelog`, for `jira.get_issue`'s `changelog`: its
/// newest [`CHANGELOG_MAX`] entries, oldest first, each by its author, with
/// what each changed. The values (`fromString`, `toString`) are someone
/// else's words, so wrapped; `total` says how many the issue has, which
/// Jira's own expansion may already hold fewer of.
fn changelog_of(changelog: &Value) -> Value {
    let mut histories: Vec<&Value> = changelog["histories"]
        .as_array()
        .map(|h| h.iter().collect())
        .unwrap_or_default();
    // Jira's order isn't promised: by when, oldest first.
    histories.sort_by(|a, b| {
        a["created"]
            .as_str()
            .unwrap_or_default()
            .cmp(b["created"].as_str().unwrap_or_default())
    });
    let from = histories.len().saturating_sub(CHANGELOG_MAX);
    let entries: Vec<Value> = histories[from..]
        .iter()
        .map(|h| {
            let items: Vec<Value> = h["items"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|i| {
                    json!({
                        "field": i["field"],
                        "field_id": i["fieldId"],
                        "from": wrap_field(&i["fromString"], "jira.get_issue.changelog"),
                        "to": wrap_field(&i["toString"], "jira.get_issue.changelog"),
                    })
                })
                .collect();
            json!({
                "id": h["id"],
                "created": h["created"],
                "author": h["author"]["displayName"],
                "author_account_id": h["author"]["accountId"],
                "author_account_type": h["author"]["accountType"],
                "items": items,
            })
        })
        .collect();
    json!({ "total": changelog["total"], "histories": entries })
}

// ──────────────────────────────────────────────────────────────────────
// 3. jira.create_issue
// ──────────────────────────────────────────────────────────────────────

jira_tool_struct!(JiraCreateIssueTool);

#[async_trait]
impl Tool for JiraCreateIssueTool {
    fn name(&self) -> &str {
        "jira.create_issue"
    }

    fn approval_view(&self, input: &serde_json::Value) -> Option<ApprovalView> {
        Some(ISSUE_CREATE_VIEW.render(input))
    }
    fn description(&self) -> &str {
        "Create a new Jira issue. Descriptions accept markdown (rendered to ADF), a raw ADF object, or null."
    }
    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "workspace": { "type": "string", "description": self.workspace_desc() },
                "project_key": { "type": "string", "description": "Project key, e.g. 'ENG'. Falls back to default_project." },
                "summary": { "type": "string", "description": "Issue title" },
                "issue_type": { "type": "string", "description": "Issue type name (e.g. 'Bug', 'Task', 'Story')" },
                "description": { "type": ["string", "object"], "description": "Markdown (headings, emphasis, code, lists, links, quotes, tables), a raw ADF object, or null." },
                "assignee_account_id": { "type": "string", "description": "Optional account ID to assign" },
                "labels": { "type": "array", "items": { "type": "string" } },
                "priority": { "type": "string", "description": "Priority name, e.g. 'High'" },
                "fields": { "type": "object", "description": "Additional raw fields (e.g. customfield_10035) to merge into the create payload" }
            },
            "required": ["summary", "issue_type"]
        })
    }
    async fn execute(&self, input: Value) -> Result<ToolResult> {
        let start = std::time::Instant::now();
        let client = resolve_or_fail!(self, input, start);
        let project_key = match resolve_project_key(&input, &client) {
            Ok(s) => s,
            Err(e) => return Ok(ToolResult::failure(e, start.elapsed().as_millis() as u64)),
        };
        let summary = match required_str(&input, "summary") {
            Ok(s) => s.to_string(),
            Err(e) => return Ok(ToolResult::failure(e, start.elapsed().as_millis() as u64)),
        };
        let issue_type = match required_str(&input, "issue_type") {
            Ok(s) => s.to_string(),
            Err(e) => return Ok(ToolResult::failure(e, start.elapsed().as_millis() as u64)),
        };

        let mut fields = json!({
            "project": { "key": project_key },
            "summary": summary,
            "issuetype": { "name": issue_type },
        });

        if let Some(desc) = input.get("description") {
            if !desc.is_null() {
                fields["description"] = to_adf(desc);
            }
        }
        if let Some(account_id) = input.get("assignee_account_id").and_then(|v| v.as_str()) {
            fields["assignee"] = json!({ "accountId": account_id });
        }
        if let Some(labels) = input.get("labels").and_then(|v| v.as_array()) {
            fields["labels"] = json!(labels);
        }
        if let Some(prio) = input.get("priority").and_then(|v| v.as_str()) {
            fields["priority"] = json!({ "name": prio });
        }
        if let Some(extra) = input.get("fields").and_then(|v| v.as_object()) {
            if let Some(obj) = fields.as_object_mut() {
                for (k, v) in extra {
                    obj.insert(k.clone(), v.clone());
                }
            }
        }

        let body = json!({ "fields": fields });
        let path = format!("{REST}/issue");
        let duration_ms = start.elapsed().as_millis() as u64;
        match client.post(&path, &body).await {
            Ok(resp) => {
                info!(key = ?resp["key"], "Jira issue created");
                Ok(ToolResult::success(
                    json!({ "key": resp["key"], "id": resp["id"], "self": resp["self"] }),
                    duration_ms,
                ))
            }
            Err(e) => {
                let e = enrich_priority_error(e, &client).await;
                Ok(ToolResult::from_report(
                    &e.wrap_err("Failed to create issue"),
                    start.elapsed().as_millis() as u64,
                ))
            }
        }
    }
}

// ──────────────────────────────────────────────────────────────────────
// 4. jira.update_issue
// ──────────────────────────────────────────────────────────────────────

jira_tool_struct!(JiraUpdateIssueTool);

#[async_trait]
impl Tool for JiraUpdateIssueTool {
    fn name(&self) -> &str {
        "jira.update_issue"
    }

    fn approval_view(&self, input: &serde_json::Value) -> Option<ApprovalView> {
        Some(ISSUE_UPDATE_VIEW.render(input))
    }
    fn description(&self) -> &str {
        "Update fields on an existing Jira issue, and/or move it on its boards (rank it before or after another issue). Descriptions accept markdown (rendered to ADF) or a raw ADF object."
    }
    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "workspace": { "type": "string", "description": self.workspace_desc() },
                "issue_key": { "type": "string" },
                "summary": { "type": "string" },
                "description": { "type": ["string", "object"], "description": "Markdown string (rendered to ADF) or raw ADF object." },
                "labels": { "type": "array", "items": { "type": "string" } },
                "priority": { "type": "string" },
                "fields": { "type": "object", "description": "Raw fields object merged into the update payload (use for custom fields)" },
                "rank_before_issue": { "type": "string", "description": "Move the issue to just above this one (an issue key) on its boards. Give this or rank_after_issue." },
                "rank_after_issue": { "type": "string", "description": "Move the issue to just below this one (an issue key) on its boards." }
            },
            "required": ["issue_key"]
        })
    }
    async fn execute(&self, input: Value) -> Result<ToolResult> {
        let start = std::time::Instant::now();
        let client = resolve_or_fail!(self, input, start);
        let key = match required_str(&input, "issue_key") {
            Ok(s) => s.to_string(),
            Err(e) => return Ok(ToolResult::failure(e, start.elapsed().as_millis() as u64)),
        };

        let mut fields = serde_json::Map::new();
        if let Some(s) = input.get("summary").and_then(|v| v.as_str()) {
            fields.insert("summary".to_string(), json!(s));
        }
        if let Some(desc) = input.get("description") {
            if !desc.is_null() {
                fields.insert("description".to_string(), to_adf(desc));
            }
        }
        if let Some(labels) = input.get("labels").and_then(|v| v.as_array()) {
            fields.insert("labels".to_string(), json!(labels));
        }
        if let Some(prio) = input.get("priority").and_then(|v| v.as_str()) {
            fields.insert("priority".to_string(), json!({ "name": prio }));
        }
        if let Some(extra) = input.get("fields").and_then(|v| v.as_object()) {
            for (k, v) in extra {
                fields.insert(k.clone(), v.clone());
            }
        }

        let rank = match rank_body(&key, &input) {
            Ok(r) => r,
            Err(e) => return Ok(ToolResult::failure(e, start.elapsed().as_millis() as u64)),
        };
        if fields.is_empty() && rank.is_none() {
            return Ok(ToolResult::failure(
                "No fields to update".to_string(),
                start.elapsed().as_millis() as u64,
            ));
        }

        let updated = !fields.is_empty();
        if updated {
            let body = json!({ "fields": Value::Object(fields) });
            let path = format!("{REST}/issue/{key}");
            if let Err(e) = client.put(&path, &body).await {
                let e = enrich_priority_error(e, &client).await;
                return Ok(ToolResult::from_report(
                    &e.wrap_err(format!("Failed to update {key}")),
                    start.elapsed().as_millis() as u64,
                ));
            }
        }
        let ranked = rank.is_some();
        if let Some(body) = rank {
            // 204 when it moved; 207 with each issue's errors when it didn't.
            let failed = match client.put(&format!("{AGILE}/issue/rank"), &body).await {
                Ok(answer) => rank_errors(&answer),
                Err(e) => Some(format!("{e:#}")),
            };
            if let Some(why) = failed {
                let said = match updated {
                    true => format!("Updated {key}, but couldn't rank it: {why}"),
                    false => format!("Couldn't rank {key}: {why}"),
                };
                return Ok(ToolResult::failure(
                    said,
                    start.elapsed().as_millis() as u64,
                ));
            }
        }
        Ok(ToolResult::success(
            json!({ "key": key, "updated": updated, "ranked": ranked }),
            start.elapsed().as_millis() as u64,
        ))
    }
}

/// The body of Jira Software's rank call (`PUT /rest/agile/1.0/issue/rank`)
/// for `key`, from `rank_before_issue` or `rank_after_issue`: None when
/// neither is given; refused when both are, or one isn't an issue key.
fn rank_body(key: &str, input: &Value) -> std::result::Result<Option<Value>, String> {
    let before = input["rank_before_issue"]
        .as_str()
        .filter(|s| !s.is_empty());
    let after = input["rank_after_issue"].as_str().filter(|s| !s.is_empty());
    let (field, other) = match (before, after) {
        (None, None) => return Ok(None),
        (Some(_), Some(_)) => {
            return Err("Give one of rank_before_issue or rank_after_issue, not both.".into())
        }
        (Some(b), None) => ("rankBeforeIssue", b),
        (None, Some(a)) => ("rankAfterIssue", a),
    };
    if !issue_key_ok(other) || other == key {
        return Err(format!(
            "{other} isn't another issue's key to rank {key} by."
        ));
    }
    Ok(Some(json!({ "issues": [key], field: other })))
}

/// What a rank call's 207 answer says went wrong for its issue, if
/// anything (a 204 answers nothing).
fn rank_errors(answer: &Value) -> Option<String> {
    let failed: Vec<String> = answer["entries"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|e| e["status"].as_u64().is_some_and(|s| s >= 300))
        .map(|e| {
            let errors: Vec<&str> = e["errors"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            match errors.is_empty() {
                true => format!("status {}", e["status"]),
                false => errors.join("; "),
            }
        })
        .collect();
    (!failed.is_empty()).then(|| clip_text(&failed.join("; "), 300))
}

fn clip_text(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

// ──────────────────────────────────────────────────────────────────────
// 5. jira.delete_issue
// ──────────────────────────────────────────────────────────────────────

jira_tool_struct!(JiraDeleteIssueTool);

#[async_trait]
impl Tool for JiraDeleteIssueTool {
    fn name(&self) -> &str {
        "jira.delete_issue"
    }

    fn approval_view(&self, input: &serde_json::Value) -> Option<ApprovalView> {
        Some(ISSUE_DELETE_VIEW.render(input))
    }
    fn description(&self) -> &str {
        "Delete a Jira issue permanently. Requires delete permission on the project."
    }
    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "workspace": { "type": "string", "description": self.workspace_desc() },
                "issue_key": { "type": "string" }
            },
            "required": ["issue_key"]
        })
    }
    async fn execute(&self, input: Value) -> Result<ToolResult> {
        let start = std::time::Instant::now();
        let client = resolve_or_fail!(self, input, start);
        let key = match required_str(&input, "issue_key") {
            Ok(s) => s.to_string(),
            Err(e) => return Ok(ToolResult::failure(e, start.elapsed().as_millis() as u64)),
        };
        let path = format!("{REST}/issue/{key}");
        let duration_ms = start.elapsed().as_millis() as u64;
        match client.delete(&path).await {
            Ok(_) => Ok(ToolResult::success(
                json!({ "key": key, "deleted": true }),
                duration_ms,
            )),
            Err(e) => Ok(ToolResult::from_report(
                &e.wrap_err(format!("Failed to delete {key}")),
                duration_ms,
            )),
        }
    }
}

// ──────────────────────────────────────────────────────────────────────
// 6. jira.assign_issue
// ──────────────────────────────────────────────────────────────────────

jira_tool_struct!(JiraAssignIssueTool);

#[async_trait]
impl Tool for JiraAssignIssueTool {
    fn name(&self) -> &str {
        "jira.assign_issue"
    }

    fn approval_view(&self, input: &serde_json::Value) -> Option<ApprovalView> {
        Some(ISSUE_ASSIGN_VIEW.render(input))
    }
    fn description(&self) -> &str {
        "Assign a Jira issue to a user by accountId. Pass null to unassign."
    }
    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "workspace": { "type": "string", "description": self.workspace_desc() },
                "issue_key": { "type": "string" },
                "account_id": { "type": ["string", "null"], "description": "Atlassian accountId, or null to unassign" }
            },
            "required": ["issue_key"]
        })
    }
    async fn execute(&self, input: Value) -> Result<ToolResult> {
        let start = std::time::Instant::now();
        let client = resolve_or_fail!(self, input, start);
        let key = match required_str(&input, "issue_key") {
            Ok(s) => s.to_string(),
            Err(e) => return Ok(ToolResult::failure(e, start.elapsed().as_millis() as u64)),
        };
        let account_id = input.get("account_id").cloned().unwrap_or(Value::Null);
        let body = json!({ "accountId": account_id });
        let path = format!("{REST}/issue/{key}/assignee");
        let duration_ms = start.elapsed().as_millis() as u64;
        match client.put(&path, &body).await {
            Ok(_) => Ok(ToolResult::success(
                json!({ "key": key, "assignee": account_id }),
                duration_ms,
            )),
            Err(e) => Ok(ToolResult::from_report(
                &e.wrap_err(format!("Failed to assign {key}")),
                duration_ms,
            )),
        }
    }
}

// ──────────────────────────────────────────────────────────────────────
// 6b. jira.myself
// ──────────────────────────────────────────────────────────────────────

jira_tool_struct!(JiraListFieldsTool);

/// The custom fields `jira.list_fields` finds by role, from `/field`: the
/// story points (Jira Software's own estimate first), the sprint, the start
/// date, the Development summary and the Rank. Absent when the site has
/// none.
fn field_roles(fields: &[Value]) -> Value {
    let custom = |f: &&Value| f["custom"].as_bool() == Some(true);
    let schema = |f: &Value| {
        f["schema"]["custom"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    };
    let named = |f: &Value, n: &str| {
        f["name"]
            .as_str()
            .is_some_and(|x| x.eq_ignore_ascii_case(n))
    };
    let numeric = |f: &Value| f["schema"]["type"].as_str() == Some("number");
    let id = |f: Option<&Value>| f.map_or(Value::Null, |f| f["id"].clone());
    let all: Vec<&Value> = fields.iter().filter(custom).collect();
    let points = all
        .iter()
        .find(|f| schema(f).ends_with(":jsw-story-points"))
        .or_else(|| {
            all.iter()
                .find(|f| numeric(f) && named(f, "Story point estimate"))
        })
        .or_else(|| all.iter().find(|f| numeric(f) && named(f, "Story Points")))
        .copied();
    let sprint = all
        .iter()
        .find(|f| schema(f) == "com.pyxis.greenhopper.jira:gh-sprint")
        .copied();
    let start = all
        .iter()
        .find(|f| named(f, "Start date") && f["schema"]["type"].as_str() == Some("date"))
        .copied();
    let development = all
        .iter()
        .find(|f| schema(f).ends_with(":devsummarycf"))
        .or_else(|| all.iter().find(|f| named(f, "Development")))
        .copied();
    let rank = all
        .iter()
        .find(|f| schema(f) == "com.pyxis.greenhopper.jira:gh-lexo-rank")
        .copied();
    json!({
        "points": id(points),
        "sprint": id(sprint),
        "start_date": id(start),
        "development": id(development),
        "rank": id(rank),
    })
}

#[async_trait]
impl Tool for JiraListFieldsTool {
    fn name(&self) -> &str {
        "jira.list_fields"
    }
    fn description(&self) -> &str {
        "This Jira site's own custom fields by role (story points, sprint, start date, Development, Rank), for jira.search's and jira.get_issue's custom_fields, and its priorities, highest first."
    }
    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "workspace": { "type": "string", "description": self.workspace_desc() }
            }
        })
    }
    async fn execute(&self, input: Value) -> Result<ToolResult> {
        let start = std::time::Instant::now();
        let client = resolve_or_fail!(self, input, start);
        let fields = match client.get(&format!("{REST}/field")).await {
            Ok(v) => v.as_array().cloned().unwrap_or_default(),
            Err(e) => {
                return Ok(ToolResult::from_report(
                    &e.wrap_err("Failed to list Jira's fields"),
                    start.elapsed().as_millis() as u64,
                ))
            }
        };
        // Priorities come in the site's own order, highest first. A site
        // that won't list them still answers its fields.
        let priorities: Vec<Value> = match client
            .get(&format!("{REST}/priority/search?maxResults=100"))
            .await
        {
            Ok(v) => v["values"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|p| json!({ "id": p["id"], "name": p["name"] }))
                .collect(),
            Err(e) => {
                warn!(error = %e, "Jira's priorities weren't listed");
                vec![]
            }
        };
        Ok(ToolResult::success(
            json!({
                "fields": field_roles(&fields),
                "priorities": priorities,
            }),
            start.elapsed().as_millis() as u64,
        ))
    }
}

jira_tool_struct!(JiraMyselfTool);

#[async_trait]
impl Tool for JiraMyselfTool {
    fn name(&self) -> &str {
        "jira.myself"
    }
    fn description(&self) -> &str {
        "Who the Jira token in use belongs to: its accountId, display name and email, and whether it is your own token (personal) or one shared with others."
    }
    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "workspace": { "type": "string", "description": self.workspace_desc() }
            }
        })
    }
    async fn execute(&self, input: Value) -> Result<ToolResult> {
        let start = std::time::Instant::now();
        let client = resolve_or_fail!(self, input, start);
        let path = format!("{REST}/myself");
        // A shared token's account is whoever owns the token, not the caller.
        let personal = client.token_is_personal();
        match client.get(&path).await {
            Ok(me) => Ok(ToolResult::success(
                json!({
                    "account_id": me["accountId"],
                    "display_name": me["displayName"],
                    "email": me["emailAddress"],
                    "personal": personal,
                    // Which Jira site this is: what a person's choice of
                    // who they are there is kept against.
                    "site": client.site(),
                }),
                start.elapsed().as_millis() as u64,
            )),
            Err(e) => Ok(ToolResult::from_report(
                &e.wrap_err("Failed to read who you are on Jira"),
                start.elapsed().as_millis() as u64,
            )),
        }
    }
}

// ──────────────────────────────────────────────────────────────────────
// 7. jira.add_comment
// ──────────────────────────────────────────────────────────────────────

jira_tool_struct!(JiraAddCommentTool);

#[async_trait]
impl Tool for JiraAddCommentTool {
    fn name(&self) -> &str {
        "jira.add_comment"
    }

    fn approval_view(&self, input: &serde_json::Value) -> Option<ApprovalView> {
        Some(COMMENT_ADD_VIEW.render(input))
    }
    fn description(&self) -> &str {
        "Add a comment to a Jira issue. Bodies accept markdown (rendered to ADF) or a raw ADF object."
    }
    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "workspace": { "type": "string", "description": self.workspace_desc() },
                "issue_key": { "type": "string" },
                "body": { "type": ["string", "object"], "description": "Markdown string (rendered to ADF) or raw ADF object." }
            },
            "required": ["issue_key", "body"]
        })
    }
    async fn execute(&self, input: Value) -> Result<ToolResult> {
        let start = std::time::Instant::now();
        let client = resolve_or_fail!(self, input, start);
        let key = match required_str(&input, "issue_key") {
            Ok(s) => s.to_string(),
            Err(e) => return Ok(ToolResult::failure(e, start.elapsed().as_millis() as u64)),
        };
        let body_val = input.get("body").cloned().unwrap_or(Value::Null);
        if body_val.is_null() {
            return Ok(ToolResult::failure(
                "Missing required parameter 'body'".to_string(),
                start.elapsed().as_millis() as u64,
            ));
        }
        let body = json!({ "body": to_adf(&body_val) });
        let path = format!("{REST}/issue/{key}/comment");
        let duration_ms = start.elapsed().as_millis() as u64;
        match client.post(&path, &body).await {
            Ok(resp) => Ok(ToolResult::success(
                json!({ "key": key, "comment_id": resp["id"] }),
                duration_ms,
            )),
            Err(e) => Ok(ToolResult::from_report(
                &e.wrap_err(format!("Failed to add comment to {key}")),
                duration_ms,
            )),
        }
    }
}

// ──────────────────────────────────────────────────────────────────────
// 8. jira.list_comments
// ──────────────────────────────────────────────────────────────────────

jira_tool_struct!(JiraListCommentsTool);

#[async_trait]
impl Tool for JiraListCommentsTool {
    fn name(&self) -> &str {
        "jira.list_comments"
    }
    fn description(&self) -> &str {
        "List comments on a Jira issue, oldest first, a page at a time: `total` says how many it has."
    }
    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "workspace": { "type": "string", "description": self.workspace_desc() },
                "issue_key": { "type": "string" },
                "max_results": { "type": "integer", "description": "Page size (default 50, max 100)" },
                "start_at": { "type": "integer", "description": "Index of the first comment (default 0), to read the next page" }
            },
            "required": ["issue_key"]
        })
    }
    async fn execute(&self, input: Value) -> Result<ToolResult> {
        let start = std::time::Instant::now();
        let client = resolve_or_fail!(self, input, start);
        let key = match required_str(&input, "issue_key") {
            Ok(s) => s.to_string(),
            Err(e) => return Ok(ToolResult::failure(e, start.elapsed().as_millis() as u64)),
        };
        let max = coerce_to_u64(&input["max_results"])
            .unwrap_or(50)
            .clamp(1, 100)
            .to_string();
        let first = coerce_to_u64(&input["start_at"]).unwrap_or(0).to_string();
        let query = [
            ("expand", "renderedBody"),
            ("maxResults", max.as_str()),
            ("startAt", first.as_str()),
        ];
        let path = format!("{REST}/issue/{key}/comment");
        let duration_ms = start.elapsed().as_millis() as u64;
        match client.get_with_query(&path, &query).await {
            Ok(resp) => {
                let comments: Vec<Value> = resp
                    .get("comments")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default()
                    .iter()
                    .map(|c| {
                        json!({
                            "id": c["id"],
                            "author": c["author"]["displayName"],
                            "author_account_id": c["author"]["accountId"],
                            "author_account_type": c["author"]["accountType"],
                            "body_html": wrap_field(&c["renderedBody"], "jira.list_comments.body"),
                            "created": c["created"],
                            "updated": c["updated"],
                        })
                    })
                    .collect();
                Ok(ToolResult::success(
                    // `total`: how many the issue has, which a page may hold
                    // fewer of.
                    json!({ "issue_key": key, "count": comments.len(), "start_at": resp["startAt"],
                        "total": resp["total"], "comments": comments }),
                    duration_ms,
                ))
            }
            Err(e) => Ok(ToolResult::from_report(
                &e.wrap_err(format!("Failed to list comments for {key}")),
                duration_ms,
            )),
        }
    }
}

// ──────────────────────────────────────────────────────────────────────
// 9. jira.list_transitions
// ──────────────────────────────────────────────────────────────────────

jira_tool_struct!(JiraListTransitionsTool);

#[async_trait]
impl Tool for JiraListTransitionsTool {
    fn name(&self) -> &str {
        "jira.list_transitions"
    }
    fn description(&self) -> &str {
        "List the workflow transitions available for a Jira issue (e.g. 'In Progress', 'Done')."
    }
    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "workspace": { "type": "string", "description": self.workspace_desc() },
                "issue_key": { "type": "string" }
            },
            "required": ["issue_key"]
        })
    }
    async fn execute(&self, input: Value) -> Result<ToolResult> {
        let start = std::time::Instant::now();
        let client = resolve_or_fail!(self, input, start);
        let key = match required_str(&input, "issue_key") {
            Ok(s) => s.to_string(),
            Err(e) => return Ok(ToolResult::failure(e, start.elapsed().as_millis() as u64)),
        };
        let path = format!("{REST}/issue/{key}/transitions");
        let duration_ms = start.elapsed().as_millis() as u64;
        match client.get(&path).await {
            Ok(resp) => {
                let transitions: Vec<Value> = resp
                    .get("transitions")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default()
                    .iter()
                    .map(|t| {
                        json!({
                            "id": t["id"],
                            "name": t["name"],
                            "to_status": t["to"]["name"],
                        })
                    })
                    .collect();
                Ok(ToolResult::success(
                    json!({ "issue_key": key, "transitions": transitions }),
                    duration_ms,
                ))
            }
            Err(e) => Ok(ToolResult::from_report(
                &e.wrap_err(format!("Failed to list transitions for {key}")),
                duration_ms,
            )),
        }
    }
}

// ──────────────────────────────────────────────────────────────────────
// 10. jira.transition_issue
// ──────────────────────────────────────────────────────────────────────

jira_tool_struct!(JiraTransitionIssueTool);

#[async_trait]
impl Tool for JiraTransitionIssueTool {
    fn name(&self) -> &str {
        "jira.transition_issue"
    }

    fn approval_view(&self, input: &serde_json::Value) -> Option<ApprovalView> {
        Some(ISSUE_TRANSITION_VIEW.render(input))
    }
    fn description(&self) -> &str {
        "Move a Jira issue through a workflow transition by transition id or name."
    }
    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "workspace": { "type": "string", "description": self.workspace_desc() },
                "issue_key": { "type": "string" },
                "transition": { "type": "string", "description": "Transition id (preferred) or display name" }
            },
            "required": ["issue_key", "transition"]
        })
    }
    async fn execute(&self, input: Value) -> Result<ToolResult> {
        let start = std::time::Instant::now();
        let client = resolve_or_fail!(self, input, start);
        let key = match required_str(&input, "issue_key") {
            Ok(s) => s.to_string(),
            Err(e) => return Ok(ToolResult::failure(e, start.elapsed().as_millis() as u64)),
        };
        let transition = match required_str(&input, "transition") {
            Ok(s) => s.to_string(),
            Err(e) => return Ok(ToolResult::failure(e, start.elapsed().as_millis() as u64)),
        };

        // Resolve transition id: if input is numeric, use as-is; otherwise look up by name.
        let id = if transition.chars().all(|c| c.is_ascii_digit()) {
            transition.clone()
        } else {
            let path = format!("{REST}/issue/{key}/transitions");
            let resp = match client.get(&path).await {
                Ok(r) => r,
                Err(e) => {
                    return Ok(ToolResult::from_report(
                        &e.wrap_err(format!("Failed to look up transitions for {key}")),
                        start.elapsed().as_millis() as u64,
                    ))
                }
            };
            let found = resp
                .get("transitions")
                .and_then(|v| v.as_array())
                .and_then(|arr| {
                    arr.iter().find(|t| {
                        t["name"]
                            .as_str()
                            .map(|n| n.eq_ignore_ascii_case(&transition))
                            .unwrap_or(false)
                    })
                })
                .and_then(|t| t["id"].as_str().map(String::from));
            match found {
                Some(id) => id,
                None => {
                    return Ok(ToolResult::failure(
                        format!("Transition '{transition}' not available on {key}"),
                        start.elapsed().as_millis() as u64,
                    ))
                }
            }
        };

        let body = json!({ "transition": { "id": id } });
        let path = format!("{REST}/issue/{key}/transitions");
        let duration_ms = start.elapsed().as_millis() as u64;
        match client.post(&path, &body).await {
            Ok(_) => Ok(ToolResult::success(
                json!({ "key": key, "transitioned": true, "transition_id": id }),
                duration_ms,
            )),
            Err(e) => Ok(ToolResult::from_report(
                &e.wrap_err(format!("Failed to transition {key}")),
                duration_ms,
            )),
        }
    }
}

// ──────────────────────────────────────────────────────────────────────
// 11. jira.add_attachment
// ──────────────────────────────────────────────────────────────────────

jira_tool_struct!(JiraAddAttachmentTool);

#[async_trait]
impl Tool for JiraAddAttachmentTool {
    fn name(&self) -> &str {
        "jira.add_attachment"
    }

    fn approval_view(&self, input: &serde_json::Value) -> Option<ApprovalView> {
        Some(ATTACHMENT_ADD_VIEW.render(input))
    }
    fn description(&self) -> &str {
        "Upload a local file as an attachment on a Jira issue."
    }
    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "workspace": { "type": "string", "description": self.workspace_desc() },
                "issue_key": { "type": "string" },
                "path": { "type": "string", "description": "Absolute path to the local file to upload" }
            },
            "required": ["issue_key", "path"]
        })
    }
    async fn execute(&self, input: Value) -> Result<ToolResult> {
        let start = std::time::Instant::now();
        let client = resolve_or_fail!(self, input, start);
        let key = match required_str(&input, "issue_key") {
            Ok(s) => s.to_string(),
            Err(e) => return Ok(ToolResult::failure(e, start.elapsed().as_millis() as u64)),
        };
        let file_path = match required_str(&input, "path") {
            Ok(s) => s.to_string(),
            Err(e) => return Ok(ToolResult::failure(e, start.elapsed().as_millis() as u64)),
        };

        let bytes = match tokio::fs::read(&file_path).await {
            Ok(b) => b,
            Err(e) => {
                return Ok(ToolResult::failure(
                    format!("Failed to read {file_path}: {e}"),
                    start.elapsed().as_millis() as u64,
                ))
            }
        };
        let filename = std::path::Path::new(&file_path)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("attachment")
            .to_string();

        let part = reqwest::multipart::Part::bytes(bytes).file_name(filename.clone());
        let form = reqwest::multipart::Form::new().part("file", part);

        let path = format!("{REST}/issue/{key}/attachments");
        let duration_ms = start.elapsed().as_millis() as u64;
        match client.post_multipart(&path, form).await {
            Ok(resp) => Ok(ToolResult::success(
                json!({ "key": key, "filename": filename, "result": resp }),
                duration_ms,
            )),
            Err(e) => Ok(ToolResult::from_report(
                &e.wrap_err(format!("Failed to attach to {key}")),
                duration_ms,
            )),
        }
    }
}

// ──────────────────────────────────────────────────────────────────────
// 11b. jira.get_attachment
// ──────────────────────────────────────────────────────────────────────

jira_tool_struct!(JiraGetAttachmentTool);

#[async_trait]
impl Tool for JiraGetAttachmentTool {
    fn name(&self) -> &str {
        "jira.get_attachment"
    }
    fn description(&self) -> &str {
        "Download a Jira issue attachment and render it into your view so you can read it — images, \
         PDFs, documents, spreadsheets, audio, or video. Pass the `attachment_id` from a \
         jira.get_issue `attachments` entry. The file appears on your next step; wait for it before \
         describing the contents."
    }
    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "workspace": { "type": "string", "description": self.workspace_desc() },
                "issue_key": { "type": "string", "description": "Issue the attachment belongs to, e.g. 'ENG-123'. Used only to route to the right workspace." },
                "attachment_id": { "type": "string", "description": "Attachment id from a jira.get_issue `attachments` entry." }
            },
            "required": ["attachment_id"]
        })
    }
    async fn execute(&self, input: Value) -> Result<ToolResult> {
        let start = std::time::Instant::now();
        let client = resolve_or_fail!(self, input, start);
        let id = match required_str(&input, "attachment_id") {
            Ok(s) => s.to_string(),
            Err(e) => return Ok(ToolResult::failure(e, start.elapsed().as_millis() as u64)),
        };

        let meta = match client.get(&format!("{REST}/attachment/{id}")).await {
            Ok(m) => m,
            Err(e) => {
                return Ok(ToolResult::from_report(
                    &e.wrap_err(format!("Failed to fetch attachment {id}")),
                    start.elapsed().as_millis() as u64,
                ))
            }
        };
        let size = coerce_to_u64(&meta["size"]).unwrap_or(0);
        if !within_view_cap(size) {
            return Ok(ToolResult::failure(
                format!(
                    "Attachment {id} is {size} bytes, over the {MAX_VIEW_BYTES}-byte limit; \
                     download it with jira.api instead."
                ),
                start.elapsed().as_millis() as u64,
            ));
        }
        let filename = meta["filename"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or("attachment")
            .to_string();
        let media_type = meta["mimeType"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or("application/octet-stream")
            .to_string();

        let bytes = match client
            .get_bytes(&format!("{REST}/attachment/content/{id}"))
            .await
        {
            Ok(b) => b,
            Err(e) => {
                return Ok(ToolResult::from_report(
                    &e.wrap_err(format!("Failed to download attachment {id}")),
                    start.elapsed().as_millis() as u64,
                ))
            }
        };
        if !within_view_cap(bytes.len() as u64) {
            return Ok(ToolResult::failure(
                format!("Attachment {id} exceeds the {MAX_VIEW_BYTES}-byte limit"),
                start.elapsed().as_millis() as u64,
            ));
        }

        let staged = match stage_for_view("jira.get_attachment", bytes, &media_type, &filename) {
            Ok(s) => s,
            Err(msg) => return Ok(ToolResult::failure(msg, start.elapsed().as_millis() as u64)),
        };

        let duration_ms = start.elapsed().as_millis() as u64;
        info!(attachment = %id, filename = %filename, "Staged Jira attachment for viewing");
        Ok(ToolResult::success(
            json!({
                VIEWED_IMAGES_KEY: staged.marker,
                "note": view_pending_note(&filename),
            }),
            duration_ms,
        ))
    }
}

// ──────────────────────────────────────────────────────────────────────
// 11c. jira.attachment_read — a chunk of an attachment's bytes, for Desk
// ──────────────────────────────────────────────────────────────────────

jira_tool_struct!(JiraAttachmentReadTool);

/// Whether `id` can be a Jira attachment's id: digits, as Jira numbers them,
/// so nothing but an id ever goes into the path.
fn attachment_id_ok(id: &str) -> bool {
    !id.is_empty() && id.len() <= 20 && id.chars().all(|c| c.is_ascii_digit())
}

/// Whether `key` can be a Jira issue's key (`ENG-123`), so nothing but a key
/// ever goes into the path.
fn issue_key_ok(key: &str) -> bool {
    let Some((project, n)) = key.rsplit_once('-') else {
        return false;
    };
    let mut p = project.chars();
    p.next().is_some_and(|c| c.is_ascii_uppercase())
        && p.all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
        && project.len() <= 20
        && !n.is_empty()
        && n.len() <= 12
        && n.chars().all(|c| c.is_ascii_digit())
}

/// Attachment `id` as issue `fields` list it: its type and size; `None`
/// when the issue has no such attachment.
fn listed_attachment(fields: &Value, id: &str) -> Option<(String, Option<u64>)> {
    fields["attachment"].as_array()?.iter().find_map(|a| {
        let aid = match &a["id"] {
            Value::String(s) => s.clone(),
            Value::Number(n) => n.to_string(),
            _ => return None,
        };
        (aid == id).then(|| {
            (
                a["mimeType"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .unwrap_or("application/octet-stream")
                    .to_string(),
                coerce_to_u64(&a["size"]),
            )
        })
    })
}

#[async_trait]
impl Tool for JiraAttachmentReadTool {
    fn name(&self) -> &str {
        "jira.attachment_read"
    }
    fn description(&self) -> &str {
        "Desk's board sync reads a Jira attachment's bytes with this, a base64 chunk at a time. \
         To look at an attachment yourself, use jira.get_attachment instead."
    }
    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "workspace": { "type": "string", "description": self.workspace_desc() },
                "issue_key": { "type": "string", "description": "The issue the attachment is on, e.g. 'ENG-123'. Only an attachment that issue lists is read." },
                "attachment_id": { "type": "string", "description": "Attachment id from a jira.get_issue `attachments` entry." },
                "thumbnail": { "type": "boolean", "description": "Read Jira's small picture of it instead." },
                "offset": { "type": "integer", "minimum": 0, "description": "Where the chunk starts, in bytes." },
                "length": { "type": "integer", "minimum": 1, "description": "The most bytes to answer (at most 524288)." }
            },
            "required": ["issue_key", "attachment_id"]
        })
    }
    async fn execute(&self, input: Value) -> Result<ToolResult> {
        use crate::adapters::file_read::{self, memo};
        let start = std::time::Instant::now();
        let ms = || start.elapsed().as_millis() as u64;
        let client = resolve_or_fail!(self, input, start);
        let id = match required_str(&input, "attachment_id") {
            Ok(s) if attachment_id_ok(s) => s.to_string(),
            Ok(_) => {
                return Ok(ToolResult::failure(
                    "attachment_id is a Jira attachment's id, digits only",
                    ms(),
                ))
            }
            Err(e) => return Ok(ToolResult::failure(e, ms())),
        };
        // Only an attachment its issue lists is read: an id alone, walked,
        // would reach every attachment the credential can see.
        let issue = match required_str(&input, "issue_key") {
            Ok(k) if issue_key_ok(k) => k.to_string(),
            Ok(_) => {
                return Ok(ToolResult::failure(
                    "issue_key is an issue's key, like ENG-123",
                    ms(),
                ))
            }
            Err(e) => return Ok(ToolResult::failure(e, ms())),
        };
        let range = match file_read::range_of(&input) {
            Ok(r) => r,
            Err(e) => return Ok(ToolResult::failure(e, ms())),
        };
        let thumbnail = input["thumbnail"].as_bool() == Some(true);
        let path = match thumbnail {
            true => format!("{REST}/attachment/thumbnail/{id}"),
            false => format!("{REST}/attachment/content/{id}"),
        };
        // Kept by the issue too: a kept file was checked against that
        // issue's list when it was read.
        let key = match client.credential_key() {
            Ok(k) => format!("jira:{k}:{issue}:{path}"),
            Err(e) => return Ok(ToolResult::from_report(&e, ms())),
        };
        // Read once for every caller missing it at once, then kept.
        let download = async {
            let listed = match client
                .get(&format!("{REST}/issue/{issue}?fields=attachment"))
                .await
            {
                Ok(i) => listed_attachment(&i["fields"], &id),
                Err(e) => {
                    return Err(ToolResult::from_report(
                        &e.wrap_err(format!("Failed to read {issue}'s attachments")),
                        ms(),
                    ))
                }
            };
            let Some((listed_type, size)) = listed else {
                return Err(ToolResult::failure(
                    format!("{issue} has no attachment {id}"),
                    ms(),
                ));
            };
            if !thumbnail && size.is_some_and(|n| n > file_read::FILE_MAX) {
                return Err(ToolResult::failure(
                    format!(
                        "Attachment {id} is over {} MB",
                        file_read::FILE_MAX / (1024 * 1024)
                    ),
                    ms(),
                ));
            }
            let media_type = match thumbnail {
                true => "image/png".to_string(),
                false => listed_type,
            };
            match client.get_file(&path).await {
                Ok(b) => Ok((b, media_type)),
                Err(e) => Err(ToolResult::from_report(
                    &e.wrap_err(format!("Failed to download attachment {id}")),
                    ms(),
                )),
            }
        };
        match memo().fetch_once(&key, download).await {
            Ok((bytes, media_type)) => Ok(ToolResult::success(
                file_read::chunk(&bytes, &media_type, range),
                ms(),
            )),
            Err(failed) => Ok(failed),
        }
    }
}

// ──────────────────────────────────────────────────────────────────────
// 12. jira.list_projects
// ──────────────────────────────────────────────────────────────────────

jira_tool_struct!(JiraListProjectsTool);

#[async_trait]
impl Tool for JiraListProjectsTool {
    fn name(&self) -> &str {
        "jira.list_projects"
    }
    fn description(&self) -> &str {
        "List Jira projects accessible to the authenticated user."
    }
    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "workspace": { "type": "string", "description": self.workspace_desc() },
                "query": { "type": "string", "description": "Optional substring filter on project key/name" },
                "max_results": { "type": "integer", "description": "Page size (default 50, max 100; Jira Cloud pages at 50)" },
                "start_at": { "type": "integer", "description": "Index of the first project (default 0), to read the next page" }
            }
        })
    }
    async fn execute(&self, input: Value) -> Result<ToolResult> {
        let start = std::time::Instant::now();
        let client = resolve_or_fail!(self, input, start);
        let max = coerce_to_u64(&input["max_results"])
            .unwrap_or(50)
            .min(100)
            .to_string();
        let first = coerce_to_u64(&input["start_at"]).unwrap_or(0).to_string();
        let mut q: Vec<(&str, &str)> =
            vec![("maxResults", max.as_str()), ("startAt", first.as_str())];
        let query_str = input.get("query").and_then(|v| v.as_str()).unwrap_or("");
        if !query_str.is_empty() {
            q.push(("query", query_str));
        }
        let path = format!("{REST}/project/search");
        let duration_ms = start.elapsed().as_millis() as u64;
        match client.get_with_query(&path, &q).await {
            Ok(resp) => {
                let projects: Vec<Value> = resp
                    .get("values")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default()
                    .iter()
                    .map(|p| {
                        json!({
                            "key": p["key"],
                            "id": p["id"],
                            "name": p["name"],
                            "project_type": p["projectTypeKey"],
                            "lead": p["lead"]["displayName"],
                        })
                    })
                    .collect();
                Ok(ToolResult::success(
                    json!({ "count": projects.len(), "projects": projects }),
                    duration_ms,
                ))
            }
            Err(e) => Ok(ToolResult::from_report(
                &e.wrap_err("Failed to list projects"),
                duration_ms,
            )),
        }
    }
}

// ──────────────────────────────────────────────────────────────────────
// 13. jira.get_project
// ──────────────────────────────────────────────────────────────────────

jira_tool_struct!(JiraGetProjectTool);

#[async_trait]
impl Tool for JiraGetProjectTool {
    fn name(&self) -> &str {
        "jira.get_project"
    }
    fn description(&self) -> &str {
        "Get details about a Jira project, including its issue types and components."
    }
    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "workspace": { "type": "string", "description": self.workspace_desc() },
                "project_key": { "type": "string", "description": "Project key or numeric id" }
            },
            "required": ["project_key"]
        })
    }
    async fn execute(&self, input: Value) -> Result<ToolResult> {
        let start = std::time::Instant::now();
        let client = resolve_or_fail!(self, input, start);
        let key = match required_str(&input, "project_key") {
            Ok(s) => s.to_string(),
            Err(e) => return Ok(ToolResult::failure(e, start.elapsed().as_millis() as u64)),
        };
        let path = format!("{REST}/project/{key}");
        let duration_ms = start.elapsed().as_millis() as u64;
        match client.get(&path).await {
            Ok(p) => {
                let issue_types: Vec<Value> = p
                    .get("issueTypes")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default()
                    .iter()
                    .map(|t| json!({ "id": t["id"], "name": t["name"] }))
                    .collect();
                Ok(ToolResult::success(
                    json!({
                        "key": p["key"],
                        "id": p["id"],
                        "name": p["name"],
                        "description": wrap_field(&p["description"], "jira.get_project.description"),
                        "lead": p["lead"]["displayName"],
                        "issue_types": issue_types,
                    }),
                    duration_ms,
                ))
            }
            Err(e) => Ok(ToolResult::from_report(
                &e.wrap_err(format!("Failed to get project {key}")),
                duration_ms,
            )),
        }
    }
}

// ──────────────────────────────────────────────────────────────────────
// 14. jira.search_users
// ──────────────────────────────────────────────────────────────────────

jira_tool_struct!(JiraSearchUsersTool);

#[async_trait]
impl Tool for JiraSearchUsersTool {
    fn name(&self) -> &str {
        "jira.search_users"
    }
    fn description(&self) -> &str {
        "Search Jira users by name or email. Returns accountId for use with assign_issue."
    }
    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "workspace": { "type": "string", "description": self.workspace_desc() },
                "query": { "type": "string", "description": "Search string (name or email substring)" },
                "max_results": { "type": "integer", "description": "Default 20, max 50" }
            },
            "required": ["query"]
        })
    }
    async fn execute(&self, input: Value) -> Result<ToolResult> {
        let start = std::time::Instant::now();
        let client = resolve_or_fail!(self, input, start);
        let q = match required_str(&input, "query") {
            Ok(s) => s.to_string(),
            Err(e) => return Ok(ToolResult::failure(e, start.elapsed().as_millis() as u64)),
        };
        let max = coerce_to_u64(&input["max_results"])
            .unwrap_or(20)
            .min(50)
            .to_string();
        let path = format!("{REST}/user/search");
        let duration_ms = start.elapsed().as_millis() as u64;
        match client
            .get_with_query(
                &path,
                &[("query", q.as_str()), ("maxResults", max.as_str())],
            )
            .await
        {
            Ok(resp) => {
                let users: Vec<Value> = resp
                    .as_array()
                    .cloned()
                    .unwrap_or_default()
                    .iter()
                    .map(|u| {
                        json!({
                            "account_id": u["accountId"],
                            "display_name": u["displayName"],
                            "email": u["emailAddress"],
                            "active": u["active"],
                            "account_type": u["accountType"],
                            "avatar": u["avatarUrls"]["48x48"],
                        })
                    })
                    .collect();
                Ok(ToolResult::success(
                    json!({ "count": users.len(), "users": users }),
                    duration_ms,
                ))
            }
            Err(e) => Ok(ToolResult::from_report(
                &e.wrap_err("Failed to search users"),
                duration_ms,
            )),
        }
    }
}

// ──────────────────────────────────────────────────────────────────────
// 15. jira.list_boards (Agile)
// ──────────────────────────────────────────────────────────────────────

jira_tool_struct!(JiraListBoardsTool);

#[async_trait]
impl Tool for JiraListBoardsTool {
    fn name(&self) -> &str {
        "jira.list_boards"
    }
    fn description(&self) -> &str {
        "List Jira Software (Agile) boards accessible to the authenticated user."
    }
    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "workspace": { "type": "string", "description": self.workspace_desc() },
                "project_key": { "type": "string", "description": "Optional project key filter" },
                "type": { "type": "string", "enum": ["scrum", "kanban", "simple"] },
                "max_results": { "type": "integer", "description": "Default 50" }
            }
        })
    }
    async fn execute(&self, input: Value) -> Result<ToolResult> {
        let start = std::time::Instant::now();
        let client = resolve_or_fail!(self, input, start);
        let max = coerce_to_u64(&input["max_results"])
            .unwrap_or(50)
            .to_string();
        let mut q: Vec<(&str, &str)> = vec![("maxResults", max.as_str())];
        let pk = input
            .get("project_key")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if !pk.is_empty() {
            q.push(("projectKeyOrId", pk));
        }
        let board_type = input.get("type").and_then(|v| v.as_str()).unwrap_or("");
        if !board_type.is_empty() {
            q.push(("type", board_type));
        }
        let path = format!("{AGILE}/board");
        let duration_ms = start.elapsed().as_millis() as u64;
        match client.get_with_query(&path, &q).await {
            Ok(resp) => {
                let boards: Vec<Value> = resp
                    .get("values")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default()
                    .iter()
                    .map(|b| {
                        json!({
                            "id": b["id"],
                            "name": b["name"],
                            "type": b["type"],
                            "project_key": b["location"]["projectKey"],
                        })
                    })
                    .collect();
                Ok(ToolResult::success(
                    json!({ "count": boards.len(), "boards": boards }),
                    duration_ms,
                ))
            }
            Err(e) => Ok(ToolResult::from_report(
                &e.wrap_err("Failed to list boards"),
                duration_ms,
            )),
        }
    }
}

// ──────────────────────────────────────────────────────────────────────
// 15b. jira.board_order (Agile)
// ──────────────────────────────────────────────────────────────────────

jira_tool_struct!(JiraBoardOrderTool);

/// Whether `key` can be a Jira project's key (`ENG`), so nothing but a key
/// ever goes into the query.
fn project_key_ok(key: &str) -> bool {
    let mut c = key.chars();
    c.next().is_some_and(|c| c.is_ascii_uppercase())
        && c.all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
        && key.len() <= 20
}

/// The `ORDER BY` clause of `jql`, as written after the keyword: the last
/// one outside quotes. None when it has none.
fn order_by_clause(jql: &str) -> Option<String> {
    let b = jql.as_bytes();
    let word = |at: usize, w: &[u8]| {
        b.len() >= at + w.len() && b[at..at + w.len()].eq_ignore_ascii_case(w)
    };
    let edge = |at: usize| {
        b.get(at)
            .is_none_or(|c| !c.is_ascii_alphanumeric() && *c != b'_')
    };
    let mut quote: Option<u8> = None;
    let mut found = None;
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        match quote {
            Some(_) if c == b'\\' => i += 1,
            Some(q) if c == q => quote = None,
            Some(_) => {}
            None if c == b'"' || c == b'\'' => quote = Some(c),
            None if word(i, b"order") && (i == 0 || edge(i - 1)) => {
                let mut j = i + 5;
                while b.get(j).is_some_and(u8::is_ascii_whitespace) {
                    j += 1;
                }
                if j > i + 5 && word(j, b"by") && edge(j + 2) {
                    found = Some(j + 2);
                }
            }
            None => {}
        }
        i += 1;
    }
    let clause = jql.get(found?..)?.trim();
    (!clause.is_empty()).then(|| clause.chars().take(500).collect())
}

#[async_trait]
impl Tool for JiraBoardOrderTool {
    fn name(&self) -> &str {
        "jira.board_order"
    }
    fn description(&self) -> &str {
        "How a Jira project's board orders its issues: the board (or the one asked for), its filter's ORDER BY clause and the Rank field it ranks by. Read-only."
    }
    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "workspace": { "type": "string", "description": self.workspace_desc() },
                "project_key": { "type": "string", "description": "The project whose board it is, e.g. 'ENG'" },
                "board_id": { "type": "integer", "description": "One board of the project's; without, the project's only board" }
            },
            "required": ["project_key"]
        })
    }
    async fn execute(&self, input: Value) -> Result<ToolResult> {
        let start = std::time::Instant::now();
        let ms = || start.elapsed().as_millis() as u64;
        let client = resolve_or_fail!(self, input, start);
        let key = match required_str(&input, "project_key") {
            Ok(k) if project_key_ok(k) => k.to_string(),
            Ok(_) => return Ok(ToolResult::failure("Not a Jira project key", ms())),
            Err(e) => return Ok(ToolResult::failure(e, ms())),
        };
        let (boards, truncated): (Vec<Value>, bool) = match client
            .get_with_query(
                &format!("{AGILE}/board"),
                &[("projectKeyOrId", key.as_str()), ("maxResults", "50")],
            )
            .await
        {
            Ok(v) => (
                v["values"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|b| json!({ "id": b["id"], "name": b["name"], "type": b["type"] }))
                    .collect(),
                v["isLast"].as_bool() == Some(false),
            ),
            Err(e) => {
                return Ok(ToolResult::from_report(
                    &e.wrap_err(format!("Failed to list {key}'s boards")),
                    ms(),
                ))
            }
        };
        let asked = coerce_to_u64(&input["board_id"]);
        let board = match asked {
            Some(id) => boards
                .iter()
                .find(|b| b["id"].as_u64() == Some(id))
                .cloned(),
            None if boards.len() == 1 => boards.first().cloned(),
            None => None,
        };
        let Some(board) = board else {
            // None, several, or not the project's: no board to say for.
            let note = match (asked, boards.len()) {
                (Some(id), _) => format!("Board {id} isn't one of {key}'s boards listed here"),
                (None, 0) => format!("{key} has no board"),
                (None, _) => format!("{key} has several boards: pass board_id"),
            };
            return Ok(ToolResult::success(
                json!({ "boards": boards, "truncated": truncated, "board": null,
                        "order_by": null, "note": note }),
                ms(),
            ));
        };
        let id = board["id"].as_u64().unwrap_or_default();
        let config = match client
            .get(&format!("{AGILE}/board/{id}/configuration"))
            .await
        {
            Ok(v) => v,
            Err(e) => {
                return Ok(ToolResult::from_report(
                    &e.wrap_err(format!("Failed to read board {id}'s configuration")),
                    ms(),
                ))
            }
        };
        let rank_field = config["ranking"]["rankCustomFieldId"]
            .as_u64()
            .map(|n| format!("customfield_{n}"));
        let filter = config["filter"]["id"]
            .as_str()
            .map(str::to_string)
            .or_else(|| config["filter"]["id"].as_u64().map(|n| n.to_string()))
            .filter(|f| !f.is_empty() && f.chars().all(|c| c.is_ascii_digit()));
        let Some(filter) = filter else {
            return Ok(ToolResult::failure(
                format!("Board {id} doesn't say which filter it shows"),
                ms(),
            ));
        };
        // A filter not shared with the key's user can't be read: the board
        // and its Rank field are still said.
        let (order_by, note) = match client.get(&format!("{REST}/filter/{filter}")).await {
            Ok(v) => (order_by_clause(v["jql"].as_str().unwrap_or_default()), None),
            Err(e) => {
                warn!(error = %e, board = id, "a board's filter wasn't read");
                (None, Some(format!("Board {id}'s filter couldn't be read")))
            }
        };
        Ok(ToolResult::success(
            json!({
                "boards": boards,
                "truncated": truncated,
                "board": board,
                "order_by": order_by,
                "rank_field": rank_field,
                "note": note,
            }),
            ms(),
        ))
    }
}

// ──────────────────────────────────────────────────────────────────────
// 16. jira.list_sprints (Agile)
// ──────────────────────────────────────────────────────────────────────

jira_tool_struct!(JiraListSprintsTool);

#[async_trait]
impl Tool for JiraListSprintsTool {
    fn name(&self) -> &str {
        "jira.list_sprints"
    }
    fn description(&self) -> &str {
        "List sprints on a Jira board. Filter by state (active, closed, future)."
    }
    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "workspace": { "type": "string", "description": self.workspace_desc() },
                "board_id": { "type": "integer" },
                "state": { "type": "string", "enum": ["active", "closed", "future"] }
            },
            "required": ["board_id"]
        })
    }
    async fn execute(&self, input: Value) -> Result<ToolResult> {
        let start = std::time::Instant::now();
        let client = resolve_or_fail!(self, input, start);
        let board_id = match coerce_to_i64(&input["board_id"]) {
            Some(n) => n,
            None => {
                return Ok(ToolResult::failure(
                    "Missing or invalid 'board_id'".to_string(),
                    start.elapsed().as_millis() as u64,
                ))
            }
        };
        let state = input.get("state").and_then(|v| v.as_str()).unwrap_or("");
        let path = format!("{AGILE}/board/{board_id}/sprint");
        let duration_ms = start.elapsed().as_millis() as u64;
        let result = if state.is_empty() {
            client.get(&path).await
        } else {
            client.get_with_query(&path, &[("state", state)]).await
        };
        match result {
            Ok(resp) => {
                let sprints: Vec<Value> = resp
                    .get("values")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default()
                    .iter()
                    .map(|s| {
                        json!({
                            "id": s["id"],
                            "name": s["name"],
                            "state": s["state"],
                            "start_date": s["startDate"],
                            "end_date": s["endDate"],
                            "goal": wrap_field(&s["goal"], "jira.list_sprints.goal"),
                        })
                    })
                    .collect();
                Ok(ToolResult::success(
                    json!({ "board_id": board_id, "count": sprints.len(), "sprints": sprints }),
                    duration_ms,
                ))
            }
            Err(e) => Ok(ToolResult::from_report(
                &e.wrap_err("Failed to list sprints"),
                duration_ms,
            )),
        }
    }
}

// ──────────────────────────────────────────────────────────────────────
// 17. jira.add_worklog
// ──────────────────────────────────────────────────────────────────────

jira_tool_struct!(JiraAddWorklogTool);

#[async_trait]
impl Tool for JiraAddWorklogTool {
    fn name(&self) -> &str {
        "jira.add_worklog"
    }

    fn approval_view(&self, input: &serde_json::Value) -> Option<ApprovalView> {
        Some(WORKLOG_ADD_VIEW.render(input))
    }
    fn description(&self) -> &str {
        "Log time spent on a Jira issue. time_spent uses Jira format like '3h 30m' or '1d 2h'."
    }
    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "workspace": { "type": "string", "description": self.workspace_desc() },
                "issue_key": { "type": "string" },
                "time_spent": { "type": "string", "description": "Jira duration string, e.g. '3h 30m'" },
                "comment": { "type": ["string", "object"], "description": "Optional comment — markdown string (rendered to ADF) or raw ADF object." },
                "started": { "type": "string", "description": "Optional ISO-8601 timestamp; defaults to now on the server" }
            },
            "required": ["issue_key", "time_spent"]
        })
    }
    async fn execute(&self, input: Value) -> Result<ToolResult> {
        let start = std::time::Instant::now();
        let client = resolve_or_fail!(self, input, start);
        let key = match required_str(&input, "issue_key") {
            Ok(s) => s.to_string(),
            Err(e) => return Ok(ToolResult::failure(e, start.elapsed().as_millis() as u64)),
        };
        let time_spent = match required_str(&input, "time_spent") {
            Ok(s) => s.to_string(),
            Err(e) => return Ok(ToolResult::failure(e, start.elapsed().as_millis() as u64)),
        };
        let mut body = json!({ "timeSpent": time_spent });
        if let Some(c) = input.get("comment") {
            if !c.is_null() {
                body["comment"] = to_adf(c);
            }
        }
        if let Some(s) = input.get("started").and_then(|v| v.as_str()) {
            body["started"] = json!(s);
        }
        let path = format!("{REST}/issue/{key}/worklog");
        let duration_ms = start.elapsed().as_millis() as u64;
        match client.post(&path, &body).await {
            Ok(resp) => Ok(ToolResult::success(
                json!({ "key": key, "worklog_id": resp["id"], "time_spent": time_spent }),
                duration_ms,
            )),
            Err(e) => Ok(ToolResult::from_report(
                &e.wrap_err(format!("Failed to add worklog to {key}")),
                duration_ms,
            )),
        }
    }
}

// ──────────────────────────────────────────────────────────────────────
// 18. jira.api — escape hatch
// ──────────────────────────────────────────────────────────────────────

jira_tool_struct!(JiraApiTool);

#[async_trait]
impl Tool for JiraApiTool {
    fn name(&self) -> &str {
        "jira.api"
    }
    fn description(&self) -> &str {
        "Make an arbitrary Jira REST request. Use sparingly — prefer the dedicated tools."
    }
    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "workspace": { "type": "string", "description": self.workspace_desc() },
                "method": { "type": "string", "enum": ["GET", "POST", "PUT", "DELETE"] },
                "path": { "type": "string", "description": "Path including the /rest/api/3 or /rest/agile/1.0 prefix" },
                "body": { "type": "object", "description": "JSON body for POST/PUT" },
                "query": { "type": "object", "description": "Query string params" }
            },
            "required": ["method", "path"]
        })
    }
    async fn execute(&self, input: Value) -> Result<ToolResult> {
        let start = std::time::Instant::now();
        let client = resolve_or_fail!(self, input, start);
        let method = match required_str(&input, "method") {
            Ok(s) => s.to_uppercase(),
            Err(e) => return Ok(ToolResult::failure(e, start.elapsed().as_millis() as u64)),
        };
        let path = match required_str(&input, "path") {
            Ok(s) => s.to_string(),
            Err(e) => return Ok(ToolResult::failure(e, start.elapsed().as_millis() as u64)),
        };
        let empty = json!({});
        let body = input.get("body").unwrap_or(&empty);

        let duration_ms = start.elapsed().as_millis() as u64;
        let result = match method.as_str() {
            "GET" => {
                if let Some(q) = input.get("query").and_then(|v| v.as_object()) {
                    let pairs: Vec<(String, String)> = q
                        .iter()
                        .filter_map(|(k, v)| {
                            v.as_str()
                                .map(String::from)
                                .or_else(|| v.as_i64().map(|n| n.to_string()))
                                .or_else(|| v.as_bool().map(|b| b.to_string()))
                                .map(|s| (k.clone(), s))
                        })
                        .collect();
                    let refs: Vec<(&str, &str)> = pairs
                        .iter()
                        .map(|(k, v)| (k.as_str(), v.as_str()))
                        .collect();
                    client.get_with_query(&path, &refs).await
                } else {
                    client.get(&path).await
                }
            }
            "POST" => client.post(&path, body).await,
            "PUT" => client.put(&path, body).await,
            "DELETE" => client.delete(&path).await,
            other => Err(eyre::eyre!("Unsupported method: {other}")),
        };
        match result {
            Ok(v) => Ok(ToolResult::success(v, duration_ms)),
            Err(e) => Ok(ToolResult::from_report(
                &e.wrap_err("Jira API request failed"),
                duration_ms,
            )),
        }
    }
}

// ──────────────────────────────────────────────────────────────────────
// jira.dev_status — an issue's PRs, branches, commits and builds
// ──────────────────────────────────────────────────────────────────────

/// Jira's development panel, read the way its own page reads it. This is
/// an undocumented internal endpoint: everything that knows its shape is in
/// [`dev_status_plan`] and [`dev_status_answer`], so a change there breaks
/// one place.
const DEV_STATUS: &str = "/rest/dev-status/latest/issue";

/// The most PRs, branches and builds one answer carries.
const DEV_LISTED_MAX: usize = 50;

/// Whether `id` can be a Jira issue's numeric id.
fn issue_id_ok(id: &str) -> bool {
    !id.is_empty() && id.len() <= 20 && id.chars().all(|c| c.is_ascii_digit())
}

/// Whether `t` can be an instance type the summary names
/// (`oAuth-com.github.integration.production`, `cloud-providers`).
fn instance_type_ok(t: &str) -> bool {
    !t.is_empty()
        && t.len() <= 100
        && t.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_'))
}

/// The detail reads an issue's development summary calls for, as
/// `(dataType, applicationType)`: the summary names, per data type, the
/// instance types that hold some (the GitHub app's is
/// `oAuth-com.github.integration.production`; `GitHub` itself answers
/// nothing for it). A `branch` read carries its PRs too, so a PR read is
/// only made for an instance with PRs and no branches. Builds come from
/// their own instances (`cloud-providers`).
fn dev_status_plan(summary: &Value) -> Vec<(&'static str, String)> {
    let instances = |data_type: &str| -> Vec<String> {
        summary["summary"][data_type]["byInstanceType"]
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(_, v)| v["count"].as_u64().unwrap_or(0) > 0)
            .map(|(k, _)| k.clone())
            .filter(|k| instance_type_ok(k))
            .take(3)
            .collect()
    };
    let branches = instances("branch");
    let mut plan: Vec<(&'static str, String)> =
        branches.iter().map(|t| ("branch", t.clone())).collect();
    for t in instances("pullrequest") {
        if !branches.contains(&t) {
            plan.push(("pullrequest", t));
        }
    }
    for t in instances("build") {
        plan.push(("build", t));
    }
    plan
}

/// The PR reads still wanted once the branch reads are in: an instance
/// whose branches carried fewer PRs than the summary counts for it (a PR
/// whose branch is gone) is read for its PRs too.
fn dev_status_more_prs(summary: &Value, details: &[Value]) -> Vec<String> {
    let entries: Vec<&Value> = details
        .iter()
        .flat_map(|d| d["detail"].as_array().into_iter().flatten())
        .collect();
    let read_by_branch = |t: &str| entries.iter().any(|d| d["_instance"]["type"] == t);
    summary["summary"]["pullrequest"]["byInstanceType"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(t, _)| instance_type_ok(t) && read_by_branch(t))
        .filter(|(t, v)| {
            let counted = v["count"].as_u64().unwrap_or(0);
            let carried: usize = entries
                .iter()
                .filter(|d| d["_instance"]["type"] == t.as_str())
                .map(|d| d["pullRequests"].as_array().map_or(0, Vec::len))
                .sum();
            (carried as u64) < counted
        })
        .map(|(t, _)| t.clone())
        .take(3)
        .collect()
}

/// The PR number in a dev-status id (`#94`), else in its address.
fn dev_pr_number(pr: &Value) -> Value {
    let from_id = pr["id"]
        .as_str()
        .and_then(|s| s.trim().strip_prefix('#'))
        .and_then(|n| n.parse::<u64>().ok());
    let from_url = || {
        let url = pr["url"].as_str()?;
        let (_, rest) = url
            .split_once("/pull/")
            .or_else(|| url.split_once("/merge_requests/"))?;
        rest.split(|c: char| !c.is_ascii_digit())
            .next()?
            .parse::<u64>()
            .ok()
    };
    from_id.or_else(from_url).map_or(Value::Null, Value::from)
}

/// A name as dev-status gives it, wrapped; null when blank.
fn dev_name(v: &Value, source: &str) -> Value {
    match v.as_str().map(str::trim) {
        Some(s) if !s.is_empty() => wrap_field(&Value::String(s.to_string()), source),
        _ => Value::Null,
    }
}

/// A PR's author, wrapped; null for the `"User "` Jira writes for one it
/// can't name.
fn dev_author(v: &Value) -> Value {
    match v.as_str().map(str::trim) {
        Some("User") => Value::Null,
        _ => dev_name(v, "jira.dev_status.author"),
    }
}

/// The issue's development as `jira.dev_status` answers it, from its
/// summary and the detail reads [`dev_status_plan`] asked for: its PRs
/// (each once), branches, commits (how many, and the latest's time, from
/// the summary) and builds (newest first). Every name is wrapped; addresses
/// are passed as they are.
fn dev_status_answer(summary: &Value, details: &[Value]) -> Value {
    let mut prs: Vec<Value> = vec![];
    let mut branches: Vec<Value> = vec![];
    let mut builds: Vec<Value> = vec![];
    let entries = details
        .iter()
        .flat_map(|d| d["detail"].as_array().into_iter().flatten());
    for d in entries {
        for p in d["pullRequests"].as_array().into_iter().flatten() {
            let url = p["url"].clone();
            if prs.len() >= DEV_LISTED_MAX || prs.iter().any(|x| x["url"] == url) {
                continue;
            }
            let reviewers = p["reviewers"].as_array().map_or(&[][..], Vec::as_slice);
            prs.push(json!({
                "id": p["id"],
                "number": dev_pr_number(p),
                "url": url,
                "title": wrap_field(&p["name"], "jira.dev_status.pr_title"),
                "status": p["status"],
                "author": dev_author(&p["author"]["name"]),
                "repo": dev_name(&p["repositoryName"], "jira.dev_status.repo"),
                "source_branch": dev_name(&p["source"]["branch"], "jira.dev_status.branch"),
                "destination_branch": dev_name(&p["destination"]["branch"], "jira.dev_status.branch"),
                "last_update": p["lastUpdate"],
                "reviewers": reviewers.len(),
                "approvals": reviewers.iter().filter(|r| r["approved"].as_bool() == Some(true)).count(),
            }));
        }
        for b in d["branches"].as_array().into_iter().flatten() {
            let url = b["url"].clone();
            if branches.len() >= DEV_LISTED_MAX || branches.iter().any(|x| x["url"] == url) {
                continue;
            }
            branches.push(json!({
                "name": dev_name(&b["name"], "jira.dev_status.branch"),
                "url": url,
                "repo": dev_name(&b["repository"]["name"], "jira.dev_status.repo"),
                "last_commit": b["lastCommit"]["authorTimestamp"],
            }));
        }
        for group in d["jswddBuildsData"].as_array().into_iter().flatten() {
            for b in group["builds"].as_array().into_iter().flatten() {
                let reference = b["references"].as_array().and_then(|r| r.first());
                let branch = reference.and_then(|r| r["ref"]["name"].as_str());
                // `https://api.github.com/repos/acme/app` names `acme/app`.
                let repo = reference
                    .and_then(|r| r["commit"]["repositoryUri"].as_str())
                    .and_then(|u| u.split_once("/repos/"))
                    .map(|(_, r)| r.trim_end_matches('/'));
                builds.push(json!({
                    "name": dev_name(&b["displayName"], "jira.dev_status.build"),
                    "pipeline": b["pipelineId"],
                    "state": b["state"],
                    "url": b["url"],
                    "branch": dev_name(&branch.map_or(Value::Null, Value::from), "jira.dev_status.branch"),
                    "repo": dev_name(&repo.map_or(Value::Null, Value::from), "jira.dev_status.repo"),
                    "updated": b["lastUpdated"],
                }));
            }
        }
    }
    // Newest first, so the latest run of each pipeline comes first.
    builds.sort_by(|a, b| {
        b["updated"]
            .as_str()
            .unwrap_or_default()
            .cmp(a["updated"].as_str().unwrap_or_default())
    });
    builds.truncate(DEV_LISTED_MAX);
    let repository = &summary["summary"]["repository"]["overall"];
    let commits = match repository["count"].as_u64() {
        Some(count) => json!({ "count": count, "latest": repository["lastUpdated"] }),
        None => Value::Null,
    };
    json!({
        "prs": prs,
        "branches": branches,
        "commits": commits,
        "builds": builds,
    })
}

jira_tool_struct!(JiraDevStatusTool);

#[async_trait]
impl Tool for JiraDevStatusTool {
    fn name(&self) -> &str {
        "jira.dev_status"
    }
    fn description(&self) -> &str {
        "A Jira issue's development: its pull requests (state, author, repo, branches), branches, commit count and builds, as the issue's Development panel shows them. Read-only."
    }
    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "workspace": { "type": "string", "description": self.workspace_desc() },
                "issue_key": { "type": "string", "description": "Issue key, e.g. 'ENG-123'" },
                "issue_id": { "type": "string", "description": "The issue's numeric id, when known: saves looking it up by its key" }
            },
            "required": ["issue_key"]
        })
    }
    async fn execute(&self, input: Value) -> Result<ToolResult> {
        let start = std::time::Instant::now();
        let ms = || start.elapsed().as_millis() as u64;
        let client = resolve_or_fail!(self, input, start);
        let key = match required_str(&input, "issue_key") {
            Ok(s) if issue_key_ok(s) => s.to_string(),
            Ok(s) => {
                return Ok(ToolResult::failure(
                    format!("'{s}' isn't an issue key"),
                    ms(),
                ))
            }
            Err(e) => return Ok(ToolResult::failure(e, ms())),
        };
        let given = match &input["issue_id"] {
            Value::String(s) => Some(s.clone()),
            Value::Number(n) => Some(n.to_string()),
            _ => None,
        };
        let id = match given {
            Some(id) if issue_id_ok(&id) => id,
            Some(id) => {
                return Ok(ToolResult::failure(
                    format!("'{id}' isn't an issue id"),
                    ms(),
                ))
            }
            None => match client
                .get(&format!("{REST}/issue/{key}?fields=summary"))
                .await
            {
                Ok(v) => match v["id"].as_str().filter(|id| issue_id_ok(id)) {
                    Some(id) => id.to_string(),
                    None => return Ok(ToolResult::failure(format!("{key} has no id"), ms())),
                },
                Err(e) => {
                    return Ok(ToolResult::from_report(
                        &e.wrap_err(format!("Failed to read {key}")),
                        ms(),
                    ))
                }
            },
        };
        let summary = match client
            .get_with_query(
                &format!("{DEV_STATUS}/summary"),
                &[("issueId", id.as_str())],
            )
            .await
        {
            Ok(v) => v,
            Err(e) => {
                return Ok(ToolResult::from_report(
                    &e.wrap_err(format!("Failed to read {key}'s development")),
                    ms(),
                ))
            }
        };
        let mut details: Vec<Value> = vec![];
        let mut reads: std::collections::VecDeque<_> = dev_status_plan(&summary).into();
        let mut more_asked = false;
        while let Some((data_type, app)) = reads.pop_front() {
            let query = [
                ("issueId", id.as_str()),
                ("applicationType", app.as_str()),
                ("dataType", data_type),
            ];
            match client
                .get_with_query(&format!("{DEV_STATUS}/detail"), &query)
                .await
            {
                Ok(v) => details.push(v),
                // Builds are a nicety: without them the PRs still stand.
                Err(e) if data_type == "build" => {
                    warn!(error = %e, issue = %key, "an issue's builds weren't read");
                }
                // A PR list missing one instance's would read as complete.
                Err(e) => {
                    let what = match data_type {
                        "branch" => "branches",
                        _ => "pull requests",
                    };
                    return Ok(ToolResult::from_report(
                        &e.wrap_err(format!("Failed to read {key}'s {what}")),
                        ms(),
                    ));
                }
            }
            // Once the branches are in, the PRs they didn't carry.
            if !more_asked && !reads.iter().any(|(t, _)| *t == "branch") {
                more_asked = true;
                for t in dev_status_more_prs(&summary, &details) {
                    reads.push_back(("pullrequest", t));
                }
            }
        }
        let mut out = dev_status_answer(&summary, &details);
        out["issue_key"] = json!(key);
        out["issue_id"] = json!(id);
        info!(issue = %key, "Read a Jira issue's development");
        Ok(ToolResult::success(out, ms()))
    }
}

// ──────────────────────────────────────────────────────────────────────
// jira.list_remote_links — the pages, designs and tickets an issue links
// ──────────────────────────────────────────────────────────────────────

/// An issue's remote links (`/issue/{key}/remotelink`): each one's title,
/// summary, app and relation wrapped, and its address as it is when it is
/// https, else wrapped too (anyone can write one).
fn remote_links_of(answer: &Value) -> Vec<Value> {
    answer
        .as_array()
        .into_iter()
        .flatten()
        .take(DEV_LISTED_MAX)
        .map(|l| {
            let o = &l["object"];
            let https = o["url"]
                .as_str()
                .is_some_and(|u| u.starts_with("https://") && !u.contains(char::is_whitespace));
            json!({
                "id": l["id"],
                "url": match https {
                    true => o["url"].clone(),
                    false => wrap_field(&o["url"], "jira.list_remote_links.url"),
                },
                "title": wrap_field(&o["title"], "jira.list_remote_links.title"),
                "summary": wrap_field(&o["summary"], "jira.list_remote_links.summary"),
                "app": wrap_field(&l["application"]["name"], "jira.list_remote_links.app"),
                "relationship": wrap_field(&l["relationship"], "jira.list_remote_links.relationship"),
                "resolved": o["status"]["resolved"],
            })
        })
        .collect()
}

jira_tool_struct!(JiraListRemoteLinksTool);

#[async_trait]
impl Tool for JiraListRemoteLinksTool {
    fn name(&self) -> &str {
        "jira.list_remote_links"
    }
    fn description(&self) -> &str {
        "The web links on a Jira issue (Confluence pages, designs, other trackers): each one's title, address, app and relation. Read-only."
    }
    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "workspace": { "type": "string", "description": self.workspace_desc() },
                "issue_key": { "type": "string", "description": "Issue key, e.g. 'ENG-123'" }
            },
            "required": ["issue_key"]
        })
    }
    async fn execute(&self, input: Value) -> Result<ToolResult> {
        let start = std::time::Instant::now();
        let ms = || start.elapsed().as_millis() as u64;
        let client = resolve_or_fail!(self, input, start);
        let key = match required_str(&input, "issue_key") {
            Ok(s) if issue_key_ok(s) => s.to_string(),
            Ok(s) => {
                return Ok(ToolResult::failure(
                    format!("'{s}' isn't an issue key"),
                    ms(),
                ))
            }
            Err(e) => return Ok(ToolResult::failure(e, ms())),
        };
        match client.get(&format!("{REST}/issue/{key}/remotelink")).await {
            Ok(v) => {
                let links = remote_links_of(&v);
                Ok(ToolResult::success(
                    json!({ "issue_key": key, "count": links.len(), "links": links }),
                    ms(),
                ))
            }
            Err(e) => Ok(ToolResult::from_report(
                &e.wrap_err(format!("Failed to list {key}'s links")),
                ms(),
            )),
        }
    }
}

// ──────────────────────────────────────────────────────────────────────
// Tests
// ──────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    /// PLT-2549's Development field, as Jira's search returns it.
    const DEV_FIELD: &str = r#"{pullrequest={dataType=pullrequest, state=MERGED, stateCount=2}, json={"cachedValue":{"errors":[],"summary":{"pullrequest":{"overall":{"count":2,"lastUpdated":"2026-11-02T20:22:50.000+0000","stateCount":2,"state":"MERGED","dataType":"pullrequest","open":false},"byInstanceType":{"oAuth-com.github.integration.production":{"count":2,"name":"GitHub"}}}}},"isStale":true}}"#;

    #[test]
    fn the_development_field_says_how_many_prs_and_their_state() {
        assert_eq!(
            development_summary(&json!(DEV_FIELD)),
            json!({ "count": 2, "state": "MERGED", "open": false })
        );
        assert_eq!(development_summary(&json!("{}")), Value::Null);
        assert_eq!(development_summary(&Value::Null), Value::Null);
    }

    #[test]
    fn a_search_row_passes_links_parent_and_counts_never_bodies() {
        let f = json!({
            "issuetype": { "name": "Story", "hierarchyLevel": 0 },
            "parent": { "key": "PLT-2282", "fields": { "summary": "Q3 support",
                "issuetype": { "name": "Epic", "hierarchyLevel": 1 },
                "status": { "name": "Product Review", "statusCategory": { "key": "new" } } } },
            "issuelinks": [{ "id": "1", "type": { "name": "Blocks", "inward": "is blocked by", "outward": "blocks" },
                "inwardIssue": { "key": "PLT-2979", "fields": { "summary": "Rotate creds",
                    "issuetype": { "name": "Task" }, "status": { "name": "Backlog", "statusCategory": { "key": "new" } } } } }],
            "subtasks": [{ "key": "PLT-1", "fields": { "status": { "statusCategory": { "key": "done" } } } }],
            "comment": { "total": 3, "comments": [{ "body": "secret words" }] },
            "customfield_10016": 5.0,
            "customfield_10000": DEV_FIELD,
        });
        let asked: Vec<String> = ["issuetype", "parent", "issuelinks", "subtasks", "comment"]
            .map(String::from)
            .to_vec();
        let custom = custom_fields(&json!({ "custom_fields": {
            "points": "customfield_10016", "development": "customfield_10000",
            "sprint": "status; drop" } }));
        assert_eq!(custom.len(), 2, "an id that isn't one is never asked for");
        let out = Value::Object(issue_extras(&f, Some(&asked), &custom, "jira.search"));
        assert_eq!(out["issuetype_level"], 0);
        assert_eq!(out["parent"]["key"], "PLT-2282");
        assert_eq!(out["parent"]["hierarchy_level"], 1);
        let link = &out["issuelinks"][0];
        assert_eq!(
            (&link["key"], &link["direction"], &link["relation"]),
            (
                &json!("PLT-2979"),
                &json!("inward"),
                &json!("is blocked by")
            )
        );
        assert!(link["summary"].as_str().unwrap().contains("Rotate creds"));
        assert_eq!(out["subtasks"][0]["status_category"], "done");
        assert_eq!(out["comment_total"], 3);
        assert!(!out.to_string().contains("secret words"));
        assert_eq!(out["points"], 5.0);
        assert_eq!(out["development"]["count"], 2);
        assert!(out.get("components").is_none(), "not asked, not said");
    }

    #[test]
    fn a_sub_task_comes_with_its_summary_wrapped_and_its_status() {
        let f = json!({
            "subtasks": [{ "key": "ACME-7", "fields": {
                "summary": "Write the migration",
                "issuetype": { "name": "Sub-task", "hierarchyLevel": -1 },
                "status": { "name": "In Review", "statusCategory": { "key": "indeterminate" } },
                "priority": { "name": "High" } } }],
        });
        let asked = vec!["subtasks".to_string()];
        let out = Value::Object(issue_extras(&f, Some(&asked), &[], "jira.search"));
        let sub = &out["subtasks"][0];
        assert_eq!(sub["key"], "ACME-7");
        let summary = sub["summary"].as_str().unwrap();
        assert!(summary.contains("Write the migration"));
        assert_ne!(
            summary, "Write the migration",
            "someone else's words are wrapped"
        );
        assert_eq!(sub["status"], "In Review");
        assert_eq!(sub["status_category"], "indeterminate");
        assert_eq!(sub["issuetype"], "Sub-task");
        assert_eq!(sub["hierarchy_level"], -1);
    }

    #[test]
    fn a_site_s_fields_are_found_by_role() {
        let fields = vec![
            json!({ "id": "summary", "name": "Summary", "custom": false }),
            json!({ "id": "customfield_10026", "name": "Story Points", "custom": true, "schema": { "type": "number", "custom": "com.atlassian.jira.plugin.system.customfieldtypes:float" } }),
            json!({ "id": "customfield_10016", "name": "Story point estimate", "custom": true, "schema": { "type": "number", "custom": "com.pyxis.greenhopper.jira:jsw-story-points" } }),
            json!({ "id": "customfield_10020", "name": "Sprint", "custom": true, "schema": { "type": "array", "custom": "com.pyxis.greenhopper.jira:gh-sprint" } }),
            json!({ "id": "customfield_10015", "name": "Start date", "custom": true, "schema": { "type": "date", "custom": "com.atlassian.jira.plugin.system.customfieldtypes:datepicker" } }),
            json!({ "id": "customfield_10000", "name": "Development", "custom": true, "schema": { "type": "any", "custom": "com.atlassian.jira.plugins.jira-development-integration-plugin:devsummarycf" } }),
            json!({ "id": "customfield_10019", "name": "Rank", "custom": true, "schema": { "type": "any", "custom": "com.pyxis.greenhopper.jira:gh-lexo-rank" } }),
        ];
        assert_eq!(
            field_roles(&fields),
            json!({ "points": "customfield_10016", "sprint": "customfield_10020",
                "start_date": "customfield_10015", "development": "customfield_10000",
                "rank": "customfield_10019" })
        );
        assert_eq!(
            field_roles(&fields[..2]),
            json!({ "points": "customfield_10026", "sprint": null, "start_date": null, "development": null, "rank": null })
        );
    }

    #[test]
    fn a_search_row_carries_its_rank_by_role() {
        let f = json!({ "customfield_10019": "0|i0002f:" });
        let custom = custom_fields(&json!({ "custom_fields": { "rank": "customfield_10019" } }));
        let out = Value::Object(issue_extras(&f, Some(&[][..]), &custom, "jira.search"));
        assert_eq!(out["rank"], "0|i0002f:");
    }

    #[test]
    fn a_rank_names_one_other_issue() {
        assert_eq!(rank_body("ENG-1", &json!({})), Ok(None));
        assert_eq!(
            rank_body("ENG-1", &json!({ "rank_before_issue": "ENG-2" })),
            Ok(Some(
                json!({ "issues": ["ENG-1"], "rankBeforeIssue": "ENG-2" })
            ))
        );
        assert_eq!(
            rank_body("ENG-1", &json!({ "rank_after_issue": "ENG-3" })),
            Ok(Some(
                json!({ "issues": ["ENG-1"], "rankAfterIssue": "ENG-3" })
            ))
        );
        for bad in [
            json!({ "rank_before_issue": "ENG-2", "rank_after_issue": "ENG-3" }),
            json!({ "rank_after_issue": "../x" }),
            json!({ "rank_after_issue": "ENG-1" }),
        ] {
            assert!(rank_body("ENG-1", &bad).is_err(), "{bad}");
        }
    }

    /// A rank call moves the issue with Jira Software's own call; one Jira
    /// answers with a 207 of errors is a failure, in its words.
    #[tokio::test]
    async fn update_issue_ranks_and_says_when_jira_refused() {
        use wiremock::matchers::{body_json, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path("/rest/agile/1.0/issue/rank"))
            .and(body_json(
                json!({ "issues": ["ENG-1"], "rankAfterIssue": "ENG-2" }),
            ))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/rest/agile/1.0/issue/rank"))
            .and(body_json(
                json!({ "issues": ["ENG-1"], "rankBeforeIssue": "ENG-9" }),
            ))
            .respond_with(
                ResponseTemplate::new(207).set_body_json(json!({ "entries": [
                { "issueId": 1, "issueKey": "ENG-1", "status": 403,
                  "errors": ["You don't have permission to rank issues."] } ] })),
            )
            .expect(1)
            .mount(&server)
            .await;
        let clients: ClientMap = Arc::new(
            [("acme".to_string(), make_client(&server.uri()))]
                .into_iter()
                .collect(),
        );
        let tool = JiraUpdateIssueTool::new(clients, "acme".into(), Arc::default());
        let r = tool
            .execute(json!({ "issue_key": "ENG-1", "rank_after_issue": "ENG-2" }))
            .await
            .unwrap();
        assert!(r.success, "{:?}", r.error);
        assert_eq!(r.output["ranked"], true);
        assert_eq!(r.output["updated"], false);
        let r = tool
            .execute(json!({ "issue_key": "ENG-1", "rank_before_issue": "ENG-9" }))
            .await
            .unwrap();
        assert!(!r.success);
        assert!(
            r.error
                .as_deref()
                .unwrap_or_default()
                .contains("permission to rank"),
            "{:?}",
            r.error
        );
    }

    type ClientMap = Arc<HashMap<String, Arc<JiraClient>>>;
    type PrefixMap = Arc<HashMap<String, String>>;

    fn make_client(site: &str) -> Arc<JiraClient> {
        Arc::new(JiraClient::new("you@acme.com", "tok", site, None).unwrap())
    }

    fn fixture_clients() -> (ClientMap, PrefixMap) {
        let clients: HashMap<String, Arc<JiraClient>> = [
            ("acme", "https://acme.atlassian.net"),
            ("client", "https://client.atlassian.net"),
        ]
        .into_iter()
        .map(|(name, site)| (name.to_string(), make_client(site)))
        .collect();
        let prefix: HashMap<String, String> =
            [("ENG", "acme"), ("INFRA", "acme"), ("OPS", "client")]
                .into_iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
        (Arc::new(clients), Arc::new(prefix))
    }

    /// The changelog comes back oldest first, held to its newest entries,
    /// with each value wrapped as someone else's words.
    #[test]
    fn changelog_of_keeps_the_newest_entries_oldest_first_and_wraps_values() {
        let histories: Vec<Value> = (0..105)
            .rev()
            .map(|n| {
                json!({ "id": n.to_string(), "created": format!("2026-11-10T09:{:02}:{:02}.000+0000", n / 60, n % 60),
                    "author": { "displayName": "Dana Kim", "accountId": "acc-1", "accountType": "atlassian" },
                    "items": [{ "field": "status", "fieldId": "status", "from": "1", "fromString": "To Do",
                        "to": "3", "toString": "In Progress" }] })
            })
            .collect();
        let out = changelog_of(&json!({ "total": 105, "histories": histories }));
        let h = out["histories"].as_array().unwrap();
        assert_eq!(h.len(), CHANGELOG_MAX);
        assert_eq!(h[0]["id"], "5", "the oldest five are dropped");
        assert_eq!(h[99]["id"], "104");
        assert_eq!(out["total"], 105);
        assert_eq!(h[0]["author"], "Dana Kim");
        assert_eq!(h[0]["items"][0]["field"], "status");
        assert_eq!(
            h[0]["items"][0]["to"],
            wrap_field(&json!("In Progress"), "jira.get_issue.changelog")
        );
        assert_eq!(changelog_of(&Value::Null)["histories"], json!([]));
    }

    #[test]
    fn attachment_summaries_maps_fields_and_wraps_filename() {
        let fields = json!({
            "attachment": [
                { "id": "69928", "filename": "report.pdf", "mimeType": "application/pdf", "size": 640606 },
                { "id": "70001", "filename": "diagram.png", "mimeType": "image/png", "size": 2054 }
            ]
        });
        let out = attachment_summaries(&fields);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0]["id"], json!("69928"));
        assert_eq!(out[0]["mime_type"], json!("application/pdf"));
        assert_eq!(out[0]["size"], json!(640606));
        assert_eq!(
            out[0]["filename"],
            wrap_field(&json!("report.pdf"), "jira.get_issue.attachment_filename"),
            "filename is routed through the external-content boundary"
        );
    }

    /// The description as Jira stores it comes only when asked for, as
    /// wrapped JSON text beside the rendered one.
    #[tokio::test]
    async fn get_issue_answers_the_stored_description_when_asked() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        let doc = json!({ "type": "doc", "version": 1, "content": [
            { "type": "paragraph", "content": [{ "type": "text", "text": "It fails." }] } ] });
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/ENG-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "key": "ENG-1", "id": "1", "self": "https://acme.example/rest/api/3/issue/1",
                "fields": { "summary": "x", "description": doc },
                "renderedFields": { "description": "<p>It fails.</p>" }
            })))
            .mount(&server)
            .await;
        let clients: ClientMap = Arc::new(
            [("acme".to_string(), make_client(&server.uri()))]
                .into_iter()
                .collect(),
        );
        let tool = JiraGetIssueTool::new(clients, "acme".into(), Arc::default());
        let r = tool.execute(json!({ "issue_key": "ENG-1" })).await.unwrap();
        assert!(r.success, "{:?}", r.error);
        assert!(r.output.get("description_adf").is_none(), "not asked for");
        assert!(r.output["description_html"].is_string());
        let r = tool
            .execute(json!({ "issue_key": "ENG-1", "description_adf": true }))
            .await
            .unwrap();
        let text = r.output["description_adf"].as_str().unwrap();
        assert!(text.starts_with("<<<EXTERNAL_UNTRUSTED_CONTENT_"), "{text}");
        let inner = text.lines().nth(2).unwrap();
        assert_eq!(serde_json::from_str::<Value>(inner).unwrap(), doc);
        assert_eq!(r.output["self"], "https://acme.example/rest/api/3/issue/1");
    }

    /// A page of an issue's comments as asked for, with how many it has.
    #[tokio::test]
    async fn list_comments_asks_for_a_page_and_says_the_total() {
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/ENG-1/comment"))
            .and(query_param("maxResults", "100"))
            .and(query_param("startAt", "0"))
            .and(query_param("expand", "renderedBody"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "startAt": 0, "maxResults": 100, "total": 120,
                "comments": [ { "id": "1", "author": { "displayName": "Dana" },
                    "renderedBody": "<p>hi</p>", "created": "2026-11-10T09:00:00.000+0000" } ]
            })))
            .expect(1)
            .mount(&server)
            .await;
        let clients: ClientMap = Arc::new(
            [("acme".to_string(), make_client(&server.uri()))]
                .into_iter()
                .collect(),
        );
        let tool = JiraListCommentsTool::new(clients, "acme".into(), Arc::default());
        let r = tool
            .execute(json!({ "issue_key": "ENG-1", "max_results": 500 }))
            .await
            .unwrap();
        assert!(r.success, "{:?}", r.error);
        assert_eq!(r.output["total"], 120);
        assert_eq!(r.output["count"], 1);
    }

    /// Desk's read of an attachment: by its id only, a chunk at a time, the
    /// file downloaded once and kept for the next chunk under the
    /// credential that read it.
    #[tokio::test]
    async fn attachment_read_answers_chunks_and_downloads_once() {
        use base64::Engine as _;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        let bytes: Vec<u8> = (0..700_000u32).map(|i| (i % 250) as u8).collect();
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/ENG-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "key": "ENG-1",
                "fields": { "attachment": [
                    { "id": "10001", "filename": "shot.png", "mimeType": "image/png", "size": bytes.len() }
                ]}
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/attachment/content/10001"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(bytes.clone()))
            .expect(1)
            .mount(&server)
            .await;
        let clients: ClientMap = Arc::new(
            [("acme".to_string(), make_client(&server.uri()))]
                .into_iter()
                .collect(),
        );
        let tool = JiraAttachmentReadTool::new(clients, "acme".into(), Arc::default());
        let mut got = vec![];
        for offset in [0u64, 524_288] {
            let r = tool
                .execute(
                    json!({ "issue_key": "ENG-1", "attachment_id": "10001", "offset": offset }),
                )
                .await
                .unwrap();
            assert!(r.success, "{:?}", r.error);
            let out = r.output;
            assert_eq!(out["kind"], "file_bytes");
            assert_eq!(out["size"], bytes.len());
            assert_eq!(out["offset"], offset);
            got.extend(
                base64::engine::general_purpose::STANDARD
                    .decode(out["data"].as_str().unwrap())
                    .unwrap(),
            );
        }
        assert_eq!(got, bytes);
        for bad in ["../10001", "10001/../../x", "", "abc"] {
            let r = tool
                .execute(json!({ "issue_key": "ENG-1", "attachment_id": bad }))
                .await
                .unwrap();
            assert!(!r.success, "{bad}");
        }
    }

    /// An id walked past what its issue lists is refused before anything
    /// is downloaded, and an attachment is never read without its issue.
    #[tokio::test]
    async fn attachment_read_reads_only_what_its_issue_lists() {
        use wiremock::matchers::{method, path, path_regex};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/ENG-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "key": "ENG-1",
                "fields": { "attachment": [ { "id": "10001", "mimeType": "image/png", "size": 10 } ] }
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path_regex("^/rest/api/3/attachment/"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"secret".to_vec()))
            .expect(0)
            .mount(&server)
            .await;
        let clients: ClientMap = Arc::new(
            [("acme".to_string(), make_client(&server.uri()))]
                .into_iter()
                .collect(),
        );
        let tool = JiraAttachmentReadTool::new(clients, "acme".into(), Arc::default());
        let walked = tool
            .execute(json!({ "issue_key": "ENG-1", "attachment_id": "10002" }))
            .await
            .unwrap();
        assert!(!walked.success);
        assert!(walked
            .error
            .unwrap_or_default()
            .contains("has no attachment 10002"));
        let thumb = tool
            .execute(json!({ "issue_key": "ENG-1", "attachment_id": "10002", "thumbnail": true }))
            .await
            .unwrap();
        assert!(!thumb.success, "a thumbnail is checked too");
        for input in [
            json!({ "attachment_id": "10001" }),
            json!({ "issue_key": "eng-1/../x", "attachment_id": "10001" }),
            json!({ "issue_key": "ENG-1?fields=*all", "attachment_id": "10001" }),
        ] {
            let r = tool.execute(input.clone()).await.unwrap();
            assert!(!r.success, "{input}");
        }
    }

    #[test]
    fn attachment_summaries_empty_when_absent_or_not_array() {
        assert!(attachment_summaries(&json!({})).is_empty());
        assert!(attachment_summaries(&json!({ "attachment": null })).is_empty());
        assert!(attachment_summaries(&json!({ "attachment": "nope" })).is_empty());
        assert!(attachment_summaries(&json!({ "attachment": [] })).is_empty());
    }

    #[test]
    fn resolve_client_uses_explicit_workspace() {
        let (clients, prefix) = fixture_clients();
        let input = json!({ "workspace": "client", "issue_key": "ENG-1" });
        let c = resolve_client(&clients, "acme", &prefix, &input).unwrap();
        assert_eq!(c.base_url(), Some("https://client.atlassian.net"));
    }

    #[test]
    fn resolve_client_explicit_unknown_errors() {
        let (clients, prefix) = fixture_clients();
        let input = json!({ "workspace": "ghost" });
        let err = resolve_client(&clients, "acme", &prefix, &input)
            .err()
            .expect("unknown workspace must error")
            .to_string();
        assert!(err.contains("Unknown Jira workspace: 'ghost'"), "{err}");
    }

    #[test]
    fn resolve_client_with_a_default_that_exists_nowhere_lists_the_workspaces() {
        let (clients, prefix) = fixture_clients();
        let err = resolve_client(&clients, "gone", &prefix, &json!({}))
            .err()
            .expect("absent default must error")
            .to_string();
        assert!(err.contains("Unknown Jira workspace: 'gone'"), "{err}");
        assert!(err.contains("acme") && err.contains("client"), "{err}");
        assert!(
            workspace_description(&LiveInstances::fixed_map((*clients).clone(), "gone"))
                .contains("Default: none — pass workspace")
        );
    }

    #[test]
    fn resolve_client_under_environment_lock() {
        use workforce_agent::runner::{ACTIVE_ENVIRONMENT, ACTIVE_SKILL_INSTANCES};
        let (clients, prefix) = fixture_clients();
        let pins: workforce_agent::llm::environment::SkillPins =
            [("jira".to_string(), vec!["acme".to_string()])].into();
        ACTIVE_ENVIRONMENT.sync_scope("harbor-prod".to_string(), || {
            ACTIVE_SKILL_INSTANCES.sync_scope(pins, || {
                let acme = clients.get("acme").unwrap();
                // No routable key → the pin (acme), overriding the "client" default.
                let c = resolve_client(&clients, "client", &prefix, &json!({})).unwrap();
                assert!(Arc::ptr_eq(&c, acme));
                // A key routing to the SAME workspace as the pin resolves.
                let c = resolve_client(
                    &clients,
                    "client",
                    &prefix,
                    &json!({ "issue_key": "ENG-1" }),
                )
                .unwrap();
                assert!(Arc::ptr_eq(&c, acme));
                // A key auto-routing to a DIFFERENT workspace is refused as dormant.
                assert!(resolve_client(
                    &clients,
                    "client",
                    &prefix,
                    &json!({ "issue_key": "OPS-9" })
                )
                .is_err());
                // An explicit mismatching workspace is refused.
                assert!(resolve_client(
                    &clients,
                    "client",
                    &prefix,
                    &json!({ "workspace": "client" })
                )
                .is_err());
            });
        });
    }

    #[test]
    fn resolve_client_auto_routes_from_issue_key_prefix() {
        let (clients, prefix) = fixture_clients();
        let input = json!({ "issue_key": "OPS-42" });
        let c = resolve_client(&clients, "acme", &prefix, &input).unwrap();
        assert_eq!(c.base_url(), Some("https://client.atlassian.net"));
    }

    #[test]
    fn resolve_client_auto_routes_from_project_key() {
        let (clients, prefix) = fixture_clients();
        let input = json!({ "project_key": "infra" }); // case-insensitive
        let c = resolve_client(&clients, "acme", &prefix, &input).unwrap();
        assert_eq!(c.base_url(), Some("https://acme.atlassian.net"));
    }

    #[test]
    fn resolve_client_falls_back_to_default() {
        let (clients, prefix) = fixture_clients();
        let input = json!({});
        let c = resolve_client(&clients, "acme", &prefix, &input).unwrap();
        assert_eq!(c.base_url(), Some("https://acme.atlassian.net"));
    }

    #[test]
    fn resolve_client_unknown_prefix_falls_back_to_default() {
        let (clients, prefix) = fixture_clients();
        let input = json!({ "issue_key": "ZZZ-1" });
        let c = resolve_client(&clients, "acme", &prefix, &input).unwrap();
        assert_eq!(c.base_url(), Some("https://acme.atlassian.net"));
    }

    #[test]
    fn priority_rejections_classify_and_teach_verbatim_names() {
        assert!(is_priority_rejection(
            "Bad request: priority: The priority selected is invalid."
        ));
        assert!(is_priority_rejection(
            "Priority is INVALID for this project"
        ));
        assert!(!is_priority_rejection(
            "Bad request: description: not valid ADF content"
        ));
        assert!(!is_priority_rejection("priority updated"));

        let names = vec![
            "P1".to_string(),
            "Now".to_string(),
            "Not Prioritised ".to_string(),
        ];
        let hint = priority_hint(&names);
        assert_eq!(
            hint,
            "Valid priorities on this Jira: \"P1\", \"Now\", \"Not Prioritised \""
        );
    }

    #[test]
    fn to_adf_renders_plain_text_as_single_paragraph() {
        let v = to_adf(&json!("hello world"));
        assert_eq!(v["type"], "doc");
        assert_eq!(v["version"], 1);
        assert_eq!(v["content"][0]["type"], "paragraph");
        assert_eq!(v["content"][0]["content"][0]["text"], "hello world");
    }

    #[test]
    fn to_adf_passes_object_through() {
        let raw = json!({ "type": "doc", "version": 1, "content": [] });
        let v = to_adf(&raw);
        assert_eq!(v, raw);
    }

    #[test]
    fn text_parameters_accept_a_string_or_an_object() {
        let (clients, prefix) = fixture_clients();
        let args = (clients, "acme".to_string(), prefix);
        let create = JiraCreateIssueTool::new(args.0.clone(), args.1.clone(), args.2.clone());
        let update = JiraUpdateIssueTool::new(args.0.clone(), args.1.clone(), args.2.clone());
        let comment = JiraAddCommentTool::new(args.0.clone(), args.1.clone(), args.2.clone());
        let worklog = JiraAddWorklogTool::new(args.0, args.1, args.2);
        for (schema, key) in [
            (create.input_schema(), "description"),
            (update.input_schema(), "description"),
            (comment.input_schema(), "body"),
            (worklog.input_schema(), "comment"),
        ] {
            assert_eq!(
                schema["properties"][key]["type"],
                json!(["string", "object"]),
                "{key}"
            );
        }
    }

    #[test]
    fn to_adf_null_produces_empty_doc() {
        let v = to_adf(&Value::Null);
        assert_eq!(v["type"], "doc");
        assert_eq!(v["version"], 1);
        assert_eq!(v["content"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn to_adf_empty_string_produces_empty_doc() {
        let v = to_adf(&json!(""));
        assert_eq!(v["type"], "doc");
        assert_eq!(v["content"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn to_adf_string_with_markdown_renders_marks() {
        // Smoke test: confirms the string branch delegates to the markdown
        // converter. `**bold**` should not survive as literal asterisks.
        let v = to_adf(&json!("**bold**"));
        let text = &v["content"][0]["content"][0];
        assert_eq!(text["text"], "bold");
        assert_eq!(text["marks"][0]["type"], "strong");
    }

    #[test]
    fn required_str_rejects_empty_string() {
        let input = json!({ "summary": "" });
        assert!(required_str(&input, "summary").is_err());
    }

    #[test]
    fn required_str_rejects_missing_key() {
        let input = json!({});
        assert!(required_str(&input, "summary").is_err());
    }

    /// An issue's development summary, as a site with the GitHub app and
    /// GitHub Actions builds answers it (scrubbed).
    const DEV_SUMMARY: &str = r##"{"configErrors":[],"errors":[],"summary":{
        "branch":{"byInstanceType":{"oAuth-com.github.integration.production":{"count":1,"name":"GitHub"}},"overall":{"count":1,"dataType":"branch","lastUpdated":"2026-11-12T13:32:28.000+0000"}},
        "build":{"byInstanceType":{"cloud-providers":{"count":2,"name":"Other providers"}},"overall":{"count":2,"dataType":"build","failedBuildCount":0,"lastUpdated":"2026-11-12T22:51:03.000+0000","successfulBuildCount":2,"unknownBuildCount":0}},
        "deployment-environment":{"byInstanceType":{},"overall":{"count":0,"dataType":"deployment-environment","lastUpdated":null}},
        "pullrequest":{"byInstanceType":{"oAuth-com.github.integration.production":{"count":1,"name":"GitHub"}},"overall":{"count":2,"dataType":"pullrequest","lastUpdated":"2026-11-12T22:43:26.000+0000","open":true,"state":"OPEN","stateCount":1}},
        "repository":{"byInstanceType":{"oAuth-com.github.integration.production":{"count":3,"name":"GitHub"}},"overall":{"count":3,"dataType":"repository","lastUpdated":"2026-11-12T13:32:28.000+0000"}},
        "review":{"byInstanceType":{},"overall":{"count":0,"dataType":"review","lastUpdated":null}}}}"##;

    /// Its `dataType=branch` detail, which carries the branches' PRs too.
    const DEV_BRANCHES: &str = r##"{"errors":[],"detail":[{
        "_instance":{"baseUrl":"https://github.com","id":"com.github.integration.production","name":"GitHub","singleInstance":true,"type":"oAuth-com.github.integration.production","typeName":"GitHub"},
        "branches":[{"createPullRequestUrl":"https://github.com/acme/app/compare/eng-1-retry","name":"eng-1-retry",
            "lastCommit":{"author":{"name":"User "},"authorTimestamp":"2026-11-12T13:32:28.000+0000","displayId":"baa4907","id":"baa4907b03f5","message":"Retry the upload","url":"https://github.com/acme/app/commit/baa4907b03f5"},
            "repository":{"id":"203360739","name":"acme/app","url":"https://github.com/acme/app"},
            "url":"https://github.com/acme/app/tree/eng-1-retry"}],
        "pullRequests":[
            {"author":{"avatar":"https://example.com/a.png","name":"User "},"commentCount":3,
             "destination":{"branch":"main","url":"https://github.com/acme/app/tree/main"},
             "id":"#15688","lastUpdate":"2026-11-12T22:43:26.000+0000","name":"ENG-1 Retry the upload",
             "repositoryId":"203360739","repositoryName":"acme/app","repositoryUrl":"https://github.com/acme/app","reviewers":[],
             "source":{"branch":"eng-1-retry","url":"https://github.com/acme/app/tree/eng-1-retry"},
             "status":"OPEN","url":"https://github.com/acme/app/pull/15688"},
            {"author":{"name":"Ada Example"},"commentCount":1,
             "destination":{"branch":"main","url":"https://github.com/acme/app/tree/main"},
             "id":"#16041","lastUpdate":"2026-10-22T13:09:52.000+0000","name":"ENG-1 Check the worked times",
             "repositoryName":"acme/app","reviewers":[{"approved":false,"name":"Bo"},{"approved":true,"name":"Cy"}],
             "source":{"branch":"fix/eng-1-times","url":"https://github.com/acme/app/tree/fix%2Feng-1-times"},
             "status":"MERGED","url":"https://github.com/acme/app/pull/16041"}],
        "repositories":[]}]}"##;

    /// Its `dataType=build` detail: every run, oldest last.
    const DEV_BUILDS: &str = r##"{"errors":[],"detail":[{
        "_instance":{"id":"cloud-providers","name":"cloud-providers","type":"cloud-providers","typeName":"Other providers"},
        "jswddBuildsData":[{"builds":[
            {"buildNumber":56440,"displayName":"Build + Test","id":"pipelineId/17957/buildId/56440","lastUpdated":"2026-10-01T12:20:13Z","pipelineId":"17957",
             "references":[{"commit":{"id":"f5ced","repositoryUri":"https://api.github.com/repos/acme/app"},"ref":{"name":"eng-1-retry","uri":"https://api.github.com/repos/acme/app/tree/eng-1-retry"}}],
             "state":"failed","url":"https://github.com/acme/app/actions/runs/1"},
            {"buildNumber":58671,"displayName":"Build + Test","id":"pipelineId/17957/buildId/58671","lastUpdated":"2026-11-12T22:51:03Z","pipelineId":"17957",
             "references":[{"commit":{"id":"baa49","repositoryUri":"https://api.github.com/repos/acme/app"},"ref":{"name":"eng-1-retry","uri":"https://api.github.com/repos/acme/app/tree/eng-1-retry"}}],
             "state":"successful","url":"https://github.com/acme/app/actions/runs/2"},
            {"buildNumber":10117,"displayName":"Lint","id":"pipelineId/9/buildId/10117","lastUpdated":"2026-11-12T22:42:57Z","pipelineId":"9",
             "references":[{"commit":{"id":"baa49","repositoryUri":"https://api.github.com/repos/acme/app"},"ref":{"name":"eng-1-retry","uri":"https://api.github.com/repos/acme/app/tree/eng-1-retry"}}],
             "state":"successful","url":"https://github.com/acme/app/actions/runs/3"}]}]}]}"##;

    fn unwrapped(v: &Value) -> String {
        let s = v.as_str().unwrap_or_default();
        assert!(s.contains("EXTERNAL_UNTRUSTED_CONTENT"), "{s} is wrapped");
        s.to_string()
    }

    #[test]
    fn the_development_summary_asks_for_each_instance_that_holds_some() {
        let summary: Value = serde_json::from_str(DEV_SUMMARY).unwrap();
        assert_eq!(
            dev_status_plan(&summary),
            vec![
                (
                    "branch",
                    "oAuth-com.github.integration.production".to_string()
                ),
                ("build", "cloud-providers".to_string()),
            ],
            "a branch read carries its PRs, so no PR read is made for the same instance"
        );
        let only_prs = json!({ "summary": { "pullrequest": { "byInstanceType": {
            "oAuth-com.github.integration.production": { "count": 2 },
            "bad type?": { "count": 1 } } } } });
        assert_eq!(
            dev_status_plan(&only_prs),
            vec![(
                "pullrequest",
                "oAuth-com.github.integration.production".to_string()
            )]
        );
        assert!(dev_status_plan(&json!({ "summary": {} })).is_empty());
        assert!(dev_status_plan(&Value::Null).is_empty());
    }

    #[test]
    fn prs_a_branch_read_didn_t_carry_are_read_on_their_own() {
        let branches: Value = serde_json::from_str(DEV_BRANCHES).unwrap();
        let app = "oAuth-com.github.integration.production";
        let summary = |count: u64| json!({ "summary": { "pullrequest": { "byInstanceType": { app: { "count": count } } } } });
        // The branches carried both PRs it counts: nothing more to read.
        assert!(dev_status_more_prs(&summary(2), std::slice::from_ref(&branches)).is_empty());
        // It counts three: the PRs are read too.
        assert_eq!(
            dev_status_more_prs(&summary(3), std::slice::from_ref(&branches)),
            vec![app.to_string()]
        );
        // An instance no branch read covered was planned for its PRs already.
        assert!(dev_status_more_prs(&summary(3), &[]).is_empty());
    }

    #[test]
    fn the_development_answer_lists_prs_branches_commits_and_builds_wrapped() {
        let summary: Value = serde_json::from_str(DEV_SUMMARY).unwrap();
        let details: Vec<Value> = [DEV_BRANCHES, DEV_BUILDS]
            .iter()
            .map(|s| serde_json::from_str(s).unwrap())
            .collect();
        let out = dev_status_answer(&summary, &details);
        let prs = out["prs"].as_array().unwrap();
        assert_eq!(prs.len(), 2);
        assert_eq!(prs[0]["number"], 15688);
        assert_eq!(prs[0]["status"], "OPEN");
        assert_eq!(prs[0]["url"], "https://github.com/acme/app/pull/15688");
        assert!(unwrapped(&prs[0]["title"]).contains("ENG-1 Retry the upload"));
        assert!(unwrapped(&prs[0]["repo"]).contains("acme/app"));
        assert!(unwrapped(&prs[0]["source_branch"]).contains("eng-1-retry"));
        assert_eq!(
            prs[0]["author"],
            Value::Null,
            "an anonymised author is no one"
        );
        assert!(unwrapped(&prs[1]["author"]).contains("Ada Example"));
        assert_eq!(
            (prs[1]["reviewers"].clone(), prs[1]["approvals"].clone()),
            (json!(2), json!(1))
        );
        let branches = out["branches"].as_array().unwrap();
        assert_eq!(branches.len(), 1);
        assert!(unwrapped(&branches[0]["name"]).contains("eng-1-retry"));
        assert_eq!(
            branches[0]["url"],
            "https://github.com/acme/app/tree/eng-1-retry"
        );
        assert_eq!(
            out["commits"],
            json!({ "count": 3, "latest": "2026-11-12T13:32:28.000+0000" })
        );
        let builds = out["builds"].as_array().unwrap();
        assert_eq!(builds.len(), 3);
        assert_eq!(builds[0]["state"], "successful", "newest first");
        assert_eq!(builds[0]["pipeline"], "17957");
        assert_eq!(builds[2]["state"], "failed");
        assert!(unwrapped(&builds[0]["branch"]).contains("eng-1-retry"));
        assert!(unwrapped(&builds[0]["repo"]).contains("acme/app"));
        // The same PR from two instances' reads is listed once.
        let twice = dev_status_answer(&summary, &[details[0].clone(), details[0].clone()]);
        assert_eq!(twice["prs"].as_array().unwrap().len(), 2);
        // An issue with nothing says so, and no commits when the summary hasn't them.
        let none = dev_status_answer(&Value::Null, &[]);
        assert_eq!(
            none,
            json!({ "prs": [], "branches": [], "commits": null, "builds": [] })
        );
    }

    #[tokio::test]
    async fn dev_status_reads_the_summary_then_the_details_it_names() {
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        let body = |s: &str| serde_json::from_str::<Value>(s).unwrap();
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/ENG-1"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({ "id": "82498", "key": "ENG-1" })),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/dev-status/latest/issue/summary"))
            .and(query_param("issueId", "82498"))
            .respond_with(ResponseTemplate::new(200).set_body_json(body(DEV_SUMMARY)))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/dev-status/latest/issue/detail"))
            .and(query_param("dataType", "branch"))
            .and(query_param(
                "applicationType",
                "oAuth-com.github.integration.production",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(body(DEV_BRANCHES)))
            .expect(2)
            .mount(&server)
            .await;
        // A site whose builds can't be read still answers its PRs.
        Mock::given(method("GET"))
            .and(path("/rest/dev-status/latest/issue/detail"))
            .and(query_param("dataType", "build"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        let clients: ClientMap = Arc::new(
            [("acme".to_string(), make_client(&server.uri()))]
                .into_iter()
                .collect(),
        );
        let tool = JiraDevStatusTool::new(clients, "acme".into(), Arc::default());
        // By key, it looks the id up once; with the id, not at all.
        for input in [
            json!({ "issue_key": "ENG-1" }),
            json!({ "issue_key": "ENG-1", "issue_id": "82498" }),
        ] {
            let r = tool.execute(input).await.unwrap();
            assert!(r.success, "{:?}", r.error);
            assert_eq!(r.output["issue_id"], "82498");
            assert_eq!(r.output["prs"].as_array().unwrap().len(), 2);
            assert_eq!(r.output["builds"], json!([]));
        }
        for bad in [
            json!({ "issue_key": "ENG-1/../x" }),
            json!({ "issue_key": "ENG-1", "issue_id": "1&x=2" }),
            json!({}),
        ] {
            assert!(!tool.execute(bad.clone()).await.unwrap().success, "{bad}");
        }
    }

    #[tokio::test]
    async fn remote_links_come_with_their_words_wrapped() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/ENG-1/remotelink"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([
                { "id": 10000, "relationship": "mentioned in",
                  "application": { "type": "com.atlassian.confluence", "name": "Confluence" },
                  "object": { "url": "https://acme.atlassian.net/wiki/x/AbC", "title": "Upload retries",
                              "status": { "resolved": false } } },
                { "id": 10001, "object": { "url": "https://www.figma.com/file/abc", "title": "Retry screen" } },
                { "id": 10002, "object": { "url": "javascript:alert(1)", "title": "Not a page" } }
            ])))
            .mount(&server)
            .await;
        let clients: ClientMap = Arc::new(
            [("acme".to_string(), make_client(&server.uri()))]
                .into_iter()
                .collect(),
        );
        let tool = JiraListRemoteLinksTool::new(clients, "acme".into(), Arc::default());
        let r = tool.execute(json!({ "issue_key": "ENG-1" })).await.unwrap();
        assert!(r.success, "{:?}", r.error);
        let links = r.output["links"].as_array().unwrap();
        assert_eq!(r.output["count"], 3);
        assert_eq!(links[0]["url"], "https://acme.atlassian.net/wiki/x/AbC");
        assert!(unwrapped(&links[0]["title"]).contains("Upload retries"));
        assert!(unwrapped(&links[0]["app"]).contains("Confluence"));
        assert!(unwrapped(&links[0]["relationship"]).contains("mentioned in"));
        assert_eq!(links[1]["app"], Value::Null);
        assert!(
            unwrapped(&links[2]["url"]).contains("javascript:alert(1)"),
            "an address that isn't https is someone's words"
        );
        let bad = tool
            .execute(json!({ "issue_key": "ENG-1?x" }))
            .await
            .unwrap();
        assert!(!bad.success);
    }

    #[test]
    fn workspace_description_lists_available_workspaces() {
        let (clients, _) = fixture_clients();
        let desc = workspace_description(&LiveInstances::fixed_map((*clients).clone(), "acme"));
        assert!(desc.contains("acme"));
        assert!(desc.contains("client"));
        assert!(desc.contains("Default: acme"));
    }

    /// The ORDER BY of a board's filter is read as written, the last one
    /// outside quotes; none when it has none.
    #[test]
    fn order_by_is_read_from_a_filter_s_jql() {
        assert_eq!(
            order_by_clause("project = ENG ORDER BY Rank ASC").as_deref(),
            Some("Rank ASC")
        );
        assert_eq!(
            order_by_clause("project = ENG order   by priority DESC, created").as_deref(),
            Some("priority DESC, created")
        );
        assert_eq!(
            order_by_clause("summary ~ \"order by x\" ORDER BY cf[10019]").as_deref(),
            Some("cf[10019]")
        );
        assert_eq!(order_by_clause("project = ENG"), None);
        assert_eq!(order_by_clause("labels = reorder_by"), None);
        assert_eq!(
            order_by_clause("summary ~ \"é\" ORDER BY duedate").as_deref(),
            Some("duedate")
        );
        assert_eq!(
            order_by_clause(r#"summary ~ "a \" order by b" ORDER BY created DESC"#).as_deref(),
            Some("created DESC")
        );
        assert_eq!(
            order_by_clause("summary ~ 'order by x' ORDER BY updated").as_deref(),
            Some("updated")
        );
        let long = format!("project = ENG ORDER BY {}", "x".repeat(900));
        assert_eq!(order_by_clause(&long).map(|c| c.len()), Some(500));
    }

    /// The project's one board is read through to its filter's ORDER BY
    /// and its Rank field; with several boards and none asked for, none is.
    #[tokio::test]
    async fn board_order_reads_the_board_s_filter() {
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/agile/1.0/board"))
            .and(query_param("projectKeyOrId", "ENG"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "values": [{ "id": 7, "name": "ENG board", "type": "scrum",
                             "location": { "projectKey": "ENG" } }]
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/agile/1.0/board"))
            .and(query_param("projectKeyOrId", "OPS"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "values": [{ "id": 8, "name": "A", "type": "kanban" },
                           { "id": 9, "name": "B", "type": "scrum" }]
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/agile/1.0/board/7/configuration"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": 7,
                "filter": { "id": "10040", "self": "x" },
                "ranking": { "rankCustomFieldId": 10019 }
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/agile/1.0/board/9/configuration"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": 9, "filter": { "id": 10050 }, "ranking": { "rankCustomFieldId": 10019 }
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/filter/10050"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/filter/10040"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "10040",
                "jql": "project = ENG ORDER BY priority DESC, Rank ASC"
            })))
            .mount(&server)
            .await;
        let clients: ClientMap = Arc::new(
            [("acme".to_string(), make_client(&server.uri()))]
                .into_iter()
                .collect(),
        );
        let tool = JiraBoardOrderTool::new(clients, "acme".into(), Arc::default());
        let r = tool.execute(json!({ "project_key": "ENG" })).await.unwrap();
        assert!(r.success, "{:?}", r.error);
        assert_eq!(r.output["order_by"], "priority DESC, Rank ASC");
        assert_eq!(r.output["rank_field"], "customfield_10019");
        assert_eq!(r.output["board"]["name"], "ENG board");
        assert_eq!(r.output["truncated"], false);
        let r = tool.execute(json!({ "project_key": "OPS" })).await.unwrap();
        assert!(r.success, "{:?}", r.error);
        assert!(r.output["board"].is_null());
        assert!(r.output["order_by"].is_null());
        assert_eq!(r.output["boards"].as_array().map(Vec::len), Some(2));
        assert!(r.output["note"]
            .as_str()
            .unwrap_or_default()
            .contains("several boards"));
        let r = tool
            .execute(json!({ "project_key": "OPS", "board_id": 9 }))
            .await
            .unwrap();
        assert!(r.success, "{:?}", r.error);
        assert_eq!(r.output["board"]["name"], "B");
        assert!(
            r.output["order_by"].is_null(),
            "its filter couldn't be read"
        );
        assert_eq!(r.output["rank_field"], "customfield_10019");
        let r = tool
            .execute(json!({ "project_key": "OPS", "board_id": 77 }))
            .await
            .unwrap();
        assert!(r.output["board"].is_null());
        assert!(r.output["note"]
            .as_str()
            .unwrap_or_default()
            .contains("isn't one of"));
        let r = tool
            .execute(json!({ "project_key": "ENG\" OR 1=1" }))
            .await
            .unwrap();
        assert!(!r.success, "nothing but a key goes into the query");
    }

    #[test]
    fn a_jira_write_is_shown_by_its_issue_key() {
        use workforce_agent::tools::view::Undo;
        let created = ISSUE_CREATE_VIEW.render(&json!({
            "workspace": "acme",
            "project_key": "OPS",
            "issue_type": "Bug",
            "summary": "Backups failing",
            "labels": ["infra", "urgent"]
        }));
        assert_eq!(created.action.sentence(2), "create 2 issues in Jira");
        assert_eq!(created.connection.as_deref(), Some("acme"));
        assert_eq!(
            created.summary(),
            "Project: OPS · Type: Bug · Summary: Backups failing · Labels: infra, urgent"
        );
        let moved =
            ISSUE_TRANSITION_VIEW.render(&json!({ "issue_key": "OPS-3", "transition": "Done" }));
        assert_eq!(moved.summary(), "Issue: OPS-3 · To: Done");
        assert_eq!(
            ISSUE_DELETE_VIEW
                .render(&json!({ "issue_key": "OPS-3" }))
                .undo,
            Undo::Delete
        );
    }
}
