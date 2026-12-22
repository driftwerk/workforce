//! Linear agent-callable tools.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use eyre::Result;
use serde_json::Value;
use tracing::{info, warn};

use workforce_agent::security::external_content::wrap_external_content;
use workforce_agent::tools::{Tool, ToolResult};

use super::client::LinearClient;

use crate::adapters::utils::{
    coerce_to_i64, coerce_to_u64, instance_choices, LiveInstances, LIVE_INSTANCE_DESCRIPTION,
};
use workforce_agent::tools::view::{ApprovalView, FieldKind, FieldSpec, Undo, ViewSpec};

const ISSUE_CREATE_VIEW: ViewSpec = ViewSpec {
    one: "create an issue",
    many: "create {n} issues",
    service: "Linear",
    connection: &["/workspace"],
    fields: &[
        FieldSpec::new("Title", FieldKind::Text, &["/title"]),
        FieldSpec::new("Priority", FieldKind::Tag, &["/priority"]),
        FieldSpec::new("Description", FieldKind::Text, &["/description"]),
    ],
    undo: Undo::Undoable,
};

const ISSUE_UPDATE_VIEW: ViewSpec = ViewSpec {
    one: "update an issue",
    many: "update {n} issues",
    fields: &[
        FieldSpec::new("Issue", FieldKind::Mono, &["/identifier"]),
        FieldSpec::new("Title", FieldKind::Text, &["/title"]),
        FieldSpec::new("Priority", FieldKind::Tag, &["/priority"]),
        FieldSpec::new("Description", FieldKind::Text, &["/description"]),
    ],
    ..ISSUE_CREATE_VIEW
};

const ISSUE_BULK_UPDATE_VIEW: ViewSpec = ViewSpec {
    one: "update several issues at once",
    many: "update several issues at once, {n} times",
    fields: &[
        FieldSpec::new("Issues", FieldKind::Mono, &["/identifiers"]),
        FieldSpec::new("Priority", FieldKind::Tag, &["/priority"]),
    ],
    ..ISSUE_CREATE_VIEW
};

const ISSUE_LINK_VIEW: ViewSpec = ViewSpec {
    one: "link two issues",
    many: "link {n} pairs of issues",
    fields: &[
        FieldSpec::new("Issue", FieldKind::Mono, &["/identifier"]),
        FieldSpec::new("Link", FieldKind::Tag, &["/type"]),
        FieldSpec::new("To", FieldKind::Mono, &["/related_identifier"]),
    ],
    ..ISSUE_CREATE_VIEW
};

const COMMENT_ADD_VIEW: ViewSpec = ViewSpec {
    one: "comment on an issue",
    many: "comment on {n} issues",
    fields: &[
        FieldSpec::new("Issue", FieldKind::Mono, &["/identifier"]),
        FieldSpec::new("Comment", FieldKind::Text, &["/body"]),
    ],
    undo: Undo::Irreversible,
    ..ISSUE_CREATE_VIEW
};

const DOCUMENT_CREATE_VIEW: ViewSpec = ViewSpec {
    one: "create a document",
    many: "create {n} documents",
    fields: &[
        FieldSpec::new("Title", FieldKind::Text, &["/title"]),
        FieldSpec::new("Content", FieldKind::Text, &["/content"]),
    ],
    ..ISSUE_CREATE_VIEW
};

const DOCUMENT_UPDATE_VIEW: ViewSpec = ViewSpec {
    one: "update a document",
    many: "update {n} documents",
    fields: &[
        FieldSpec::new("Document", FieldKind::Mono, &["/id"]),
        FieldSpec::new("Title", FieldKind::Text, &["/title"]),
        FieldSpec::new("Content", FieldKind::Text, &["/content"]),
    ],
    ..ISSUE_CREATE_VIEW
};

const DOCUMENT_DELETE_VIEW: ViewSpec = ViewSpec {
    one: "delete a document",
    many: "delete {n} documents",
    fields: &[FieldSpec::new("Document", FieldKind::Mono, &["/id"])],
    undo: Undo::Delete,
    ..ISSUE_CREATE_VIEW
};

/// The largest page a `rich` listing reads: its labels, files, relations
/// and sub-issues raise each issue's share of Linear's per-query
/// complexity (at most 10,000 a query), to about 280 points an issue.
const RICH_PAGE: u64 = 25;

/// What a `rich` listing and `issue_get` select besides an issue's own
/// fields: its estimate, cycle, creator, what it blocks and is blocked by
/// (Linear keeps "A blocks B" once: in A's `relations`, with B as
/// `relatedIssue`, and in B's `inverseRelations`, with A as `issue`), and
/// its sub-issues, each kept small (no words): for "n of m done" and the
/// ticket's sub-issue rows. `linear.issue_get` asks for the same counts and
/// fields, so a ticket read whole says what its listing says.
const RICH_ISSUE_FIELDS: &str = r#"
                        estimate
                        cycle { number name startsAt endsAt }
                        creator { id name }
                        relations(first: 10) {
                            nodes { type relatedIssue { identifier title state { name type } } }
                        }
                        inverseRelations(first: 10) {
                            nodes { type issue { identifier title state { name type } } }
                        }
                        children(first: 25) {
                            nodes { identifier title estimate priority state { name type } assignee { name } }
                        }"#;

/// The few things Desk reads of an attachment's integration `metadata` (a
/// pull request's status, number, whether it is a draft or merged, and its
/// review decision): the rest is arbitrary JSON from the integration
/// (titles, branch names, reviewers), so it never reaches a caller.
///
/// A ticket's development (H4) also reads who opened the PR, its repo and
/// when it last changed: `userLogin`, `repoLogin` and `repoName`, kept only
/// when they read as GitHub identifiers (letters, digits, `-`, `_`, `.`),
/// and `updatedAt`, kept only when it is an RFC 3339 time. Any API user can
/// write an attachment's metadata, so each is checked, never trusted. A
/// PR's title is the attachment's own `title`, never the metadata's.
const ATTACHMENT_METADATA_KEYS: &[&str] = &[
    "status",
    "state",
    "draft",
    "merged",
    "number",
    "reviewDecision",
    "userLogin",
    "repoLogin",
    "repoName",
    "updatedAt",
];

/// Whether metadata `key`'s value `v` is one Desk may be handed: a number,
/// a bool or a short string, and for the identifier and time keys, one
/// that is what it says it is.
fn metadata_value_ok(key: &str, v: &Value) -> bool {
    match key {
        "userLogin" | "repoLogin" | "repoName" => v.as_str().is_some_and(|s| {
            !s.is_empty()
                && s.len() <= 40
                && s.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        }),
        "updatedAt" => v
            .as_str()
            .is_some_and(|s| chrono::DateTime::parse_from_rfc3339(s).is_ok()),
        _ => v.is_number() || v.is_boolean() || v.as_str().is_some_and(|s| s.len() <= 40),
    }
}

/// `issue`'s attachments' metadata cut down to [`ATTACHMENT_METADATA_KEYS`],
/// each as [`metadata_value_ok`] allows.
fn slim_attachments(issue: &mut Value) {
    let Some(nodes) = issue
        .get_mut("attachments")
        .and_then(|a| a.get_mut("nodes"))
        .and_then(Value::as_array_mut)
    else {
        return;
    };
    for node in nodes {
        let Some(meta) = node.get_mut("metadata") else {
            continue;
        };
        let kept: serde_json::Map<String, Value> = ATTACHMENT_METADATA_KEYS
            .iter()
            .filter_map(|k| {
                let v = meta.get(*k)?;
                metadata_value_ok(k, v).then(|| ((*k).to_string(), v.clone()))
            })
            .collect();
        *meta = Value::Object(kept);
    }
}

/// A description that arrives as one line with its newlines written out
/// (`\n` as two characters, as a model sometimes sends them) is turned
/// into real line breaks; text with real ones is left alone.
fn unescape_newlines(text: &str) -> String {
    if text.contains('\n') || !text.contains("\\n") {
        return text.to_string();
    }
    text.replace("\\r\\n", "\n").replace("\\n", "\n")
}

/// Wrap the `description` field of a Linear issue/comment JSON value with security markers.
fn wrap_description_field(value: &Value, source: &str) -> Value {
    let mut v = value.clone();
    if let Some(obj) = v.as_object_mut() {
        if let Some(desc) = obj.get("description").and_then(|d| d.as_str()) {
            if !desc.is_empty() {
                let wrapped = wrap_external_content(desc, source).wrapped_content;
                obj.insert("description".to_string(), Value::String(wrapped));
            }
        }
    }
    v
}

/// Wrap the `body` field of a Linear comment JSON value with security markers.
fn wrap_body_field(value: &Value, source: &str) -> Value {
    let mut v = value.clone();
    if let Some(obj) = v.as_object_mut() {
        if let Some(body) = obj.get("body").and_then(|b| b.as_str()) {
            if !body.is_empty() {
                let wrapped = wrap_external_content(body, source).wrapped_content;
                obj.insert("body".to_string(), Value::String(wrapped));
            }
        }
    }
    v
}

/// Resolve the team_id: use the explicit param, fall back to default_team_id, or error.
fn resolve_team_id<'a>(
    input: &'a Value,
    default_team_id: &'a Option<String>,
) -> std::result::Result<&'a str, String> {
    input["team_id"]
        .as_str()
        .or(default_team_id.as_deref())
        .ok_or_else(|| "Missing 'team_id' parameter and no default_team_id configured".to_string())
}

/// Resolve the Linear client for a given input.
///
/// Priority: explicit `workspace` param → ticket prefix auto-detection → default workspace.
fn resolve_client(
    instances: &LiveInstances<LinearClient>,
    default_workspace: &str,
    prefix_map: &HashMap<String, String>,
    input: &Value,
) -> eyre::Result<Arc<LinearClient>> {
    let (clients, default_workspace) = instances.for_caller_or(default_workspace);
    let (clients, default_workspace) = (&*clients, default_workspace.as_str());
    let requested = input["workspace"]
        .as_str()
        .map(str::to_string)
        .or_else(|| routed_workspace(clients, prefix_map, input));
    let name = workforce_agent::llm::environment::resolve_instance(
        "linear",
        requested.as_deref(),
        default_workspace,
        clients,
    )
    .map_err(|d| eyre::eyre!("{}", d.message))?;
    clients.get(&name).cloned().ok_or_else(|| {
        crate::adapters::utils::unknown_instance("Linear workspace", name.as_ref(), clients)
    })
}

/// Workspace auto-routed from a ticket identifier prefix (`identifier`,
/// `related_identifier`, or the first of `identifiers`, e.g. "STA" from
/// "OPS-243"), only when the mapped workspace is configured — else `None`.
fn routed_workspace(
    clients: &HashMap<String, Arc<LinearClient>>,
    prefix_map: &HashMap<String, String>,
    input: &Value,
) -> Option<String> {
    if prefix_map.is_empty() {
        return None;
    }
    let from_id = |id: &str| {
        id.split('-')
            .next()
            .and_then(|prefix| prefix_map.get(prefix))
            .filter(|name| clients.contains_key(*name))
            .cloned()
    };
    for field in ["identifier", "related_identifier"] {
        if let Some(name) = input[field].as_str().and_then(from_id) {
            return Some(name);
        }
    }
    input["identifiers"]
        .as_array()
        .and_then(|ids| ids.first())
        .and_then(|v| v.as_str())
        .and_then(from_id)
}

/// Build a dynamic description for the `workspace` parameter that includes available names.
fn workspace_description(
    instances: &LiveInstances<LinearClient>,
    default_workspace: &str,
) -> String {
    // A set read per caller names no instance: a schema is built once
    // and shown to everyone.
    if instances.is_live() {
        return LIVE_INSTANCE_DESCRIPTION.into();
    }
    let (clients, default_workspace) = instances.for_caller_or(default_workspace);
    let (clients, default_workspace) = (&*clients, default_workspace.as_str());
    if clients.len() <= 1 {
        return "Workspace name (for multi-workspace setups)".to_string();
    }
    format!(
        "Workspace name. {}",
        instance_choices(clients, default_workspace, "workspace")
    )
}

// ── linear.issue_list ────────────────────────────────────────────────

pub struct LinearIssueListTool {
    clients: Arc<LiveInstances<LinearClient>>,
    default_workspace: String,
    default_team_id: Option<String>,
    prefix_map: Arc<HashMap<String, String>>,
}

impl LinearIssueListTool {
    pub fn new(
        clients: Arc<LiveInstances<LinearClient>>,
        default_workspace: String,
        default_team_id: Option<String>,
        prefix_map: Arc<HashMap<String, String>>,
    ) -> Self {
        Self {
            clients,
            default_workspace,
            default_team_id,
            prefix_map,
        }
    }
}

#[async_trait]
impl Tool for LinearIssueListTool {
    fn name(&self) -> &str {
        "linear.issue_list"
    }

    fn description(&self) -> &str {
        "List issues with optional filters (state, priority, team, assignee, project,"
    }

    fn input_schema(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "team_id": {
                    "type": "string",
                    "description": "Team UUID string to filter by"
                },
                "state": {
                    "type": "string",
                    "description": "Filter by state name (e.g., 'In Progress', 'Done')"
                },
                "priority": {
                    "type": "integer",
                    "description": "Filter by priority (integer)",
                    "enum": [0, 1, 2, 3, 4]
                },
                "assignee_id": {
                    "type": "string",
                    "description": "Filter by assignee user UUID string"
                },
                "project_id": {
                    "type": "string",
                    "description": "Filter by project UUID string"
                },
                "parent_id": {
                    "type": "string",
                    "description": "Filter by parent issue identifier string (e.g., 'DW-289')"
                },
                "limit": {
                    "type": "integer",
                    "description": "Maximum number of issues to return (integer, default",
                    "minimum": 1,
                    "maximum": 100
                },
                "after": {
                    "type": "string",
                    "description": "The next page: page_info.end_cursor from the page before"
                },
                "updated_since": {
                    "type": "string",
                    "description": "Only issues updated at or after this ISO 8601 time"
                },
                "open_only": {
                    "type": "boolean",
                    "description": "Leave out completed and canceled issues"
                },
                "completed_since": {
                    "type": "string",
                    "description": "With open_only: also issues completed at or after this ISO 8601 time"
                },
                "rich": {
                    "type": "boolean",
                    "description": "Also each issue's estimate, cycle, creator, relations, sub-issues and attachment metadata (pages of at most 25)"
                },
                "workspace": {
                    "type": "string",
                    "description": workspace_description(&self.clients, &self.default_workspace)
                }
            },
            "required": []
        })
    }

    async fn execute(&self, input: Value) -> Result<ToolResult> {
        let start = std::time::Instant::now();

        let client = match resolve_client(
            &self.clients,
            &self.default_workspace,
            &self.prefix_map,
            &input,
        ) {
            Ok(c) => c,
            Err(e) => {
                return Ok(ToolResult::failure(
                    format!("{e}"),
                    start.elapsed().as_millis() as u64,
                ))
            }
        };

        // A board's sync asks for more of each issue (`rich`): its relations,
        // sub-issues' states, estimate, cycle and creator. That costs more of
        // Linear's per-query complexity, so its pages are smaller.
        let rich = input["rich"].as_bool() == Some(true);
        let limit =
            coerce_to_u64(&input["limit"])
                .unwrap_or(50)
                .min(if rich { RICH_PAGE } else { 100 });

        // Build filter conditions
        let mut filters = Vec::new();

        if let Some(team_id) = input["team_id"]
            .as_str()
            .or(client.default_team_id())
            .or(self.default_team_id.as_deref())
        {
            filters.push(format!(r#"team: {{ id: {{ eq: "{}" }} }}"#, team_id));
        }

        if let Some(state) = input["state"].as_str() {
            filters.push(format!(r#"state: {{ name: {{ eq: "{}" }} }}"#, state));
        }

        if let Some(priority) = coerce_to_i64(&input["priority"]) {
            filters.push(format!("priority: {{ eq: {} }}", priority));
        }

        if let Some(assignee_id) = input["assignee_id"].as_str() {
            filters.push(format!(
                r#"assignee: {{ id: {{ eq: "{}" }} }}"#,
                assignee_id
            ));
        }

        if let Some(project_id) = input["project_id"].as_str() {
            filters.push(format!(r#"project: {{ id: {{ eq: "{}" }} }}"#, project_id));
        }
        if let Some(parent_id) = input["parent_id"].as_str() {
            filters.push(format!(r#"parent: {{ id: {{ eq: "{}" }} }}"#, parent_id));
        }
        // Times and the cursor go in as variables, never into the query.
        let mut variables = serde_json::Map::new();
        let mut params = vec![];
        if let Some(since) = input["updated_since"].as_str().filter(|s| !s.is_empty()) {
            params.push("$updatedSince: DateTimeOrDuration");
            variables.insert("updatedSince".into(), serde_json::json!(since));
            filters.push("updatedAt: { gte: $updatedSince }".to_string());
        }
        if input["open_only"].as_bool() == Some(true) {
            let open = r#"state: { type: { nin: ["completed", "canceled"] } }"#;
            match input["completed_since"].as_str().filter(|s| !s.is_empty()) {
                Some(done) => {
                    params.push("$completedSince: DateTimeOrDuration");
                    variables.insert("completedSince".into(), serde_json::json!(done));
                    filters.push(format!(
                        "or: [{{ {open} }}, {{ completedAt: {{ gte: $completedSince }} }}]"
                    ));
                }
                None => filters.push(open.to_string()),
            }
        }
        let mut page = String::new();
        if let Some(after) = input["after"].as_str().filter(|s| !s.is_empty()) {
            params.push("$after: String");
            variables.insert("after".into(), serde_json::json!(after));
            page = ", after: $after".to_string();
        }

        let filter_clause = if filters.is_empty() {
            String::new()
        } else {
            format!("filter: {{ {} }}", filters.join(", "))
        };
        let params = match params.is_empty() {
            true => String::new(),
            false => format!("({})", params.join(", ")),
        };

        let query = list_query(&params, limit, &page, &filter_clause, rich);

        let duration_ms = start.elapsed().as_millis() as u64;

        match client.query(&query, Value::Object(variables)).await {
            Ok(data) => {
                let mut issues = data
                    .get("issues")
                    .and_then(|i| i.get("nodes"))
                    .cloned()
                    .unwrap_or(serde_json::json!([]));
                if let Some(nodes) = issues.as_array_mut() {
                    nodes.iter_mut().for_each(slim_attachments);
                }
                let count = issues.as_array().map(|a| a.len()).unwrap_or(0);
                let info = &data["issues"]["pageInfo"];
                let page_info = serde_json::json!({
                    "has_next_page": info["hasNextPage"].as_bool().unwrap_or(false),
                    "end_cursor": info["endCursor"],
                });
                info!(count, "Listed Linear issues");
                Ok(ToolResult::success(
                    serde_json::json!({ "count": count, "issues": issues, "page_info": page_info }),
                    duration_ms,
                ))
            }
            Err(e) => {
                warn!(error = %e, "Failed to list issues");
                Ok(ToolResult::from_report(
                    &e.wrap_err("Failed to list issues"),
                    duration_ms,
                ))
            }
        }
    }
}

/// The GraphQL a `linear.issue_list` sends: a page of `limit` issues from
/// `page`, filtered by `filter_clause`, and (`rich`) with what a board's
/// sync shows besides.
fn list_query(params: &str, limit: u64, page: &str, filter_clause: &str, rich: bool) -> String {
    format!(
        r#"
        query{} {{
            issues(first: {}{}, {}) {{
                pageInfo {{
                    hasNextPage
                    endCursor
                }}
                nodes {{
                    id
                    identifier
                    title
                    description
                    priority
                    priorityLabel
                    sortOrder
                    prioritySortOrder
                    state {{
                        id
                        name
                        type
                        color
                    }}
                    assignee {{
                        id
                        name
                        email
                    }}
                    team {{
                        id
                        name
                        key
                    }}
                    labels {{
                        nodes {{
                            id
                            name
                            color
                        }}
                    }}
                    project {{
                        id
                        name
                    }}
                    parent {{
                        id
                        identifier
                        title
                    }}
                    dueDate
                    attachments(first: 25) {{
                        nodes {{
                            id
                            title
                            subtitle
                            url
                            sourceType
                            createdAt{}
                        }}
                    }}
                    createdAt
                    updatedAt
                    url{}
                }}
            }}
        }}
        "#,
        params,
        limit,
        page,
        filter_clause,
        if rich {
            "\n                                metadata"
        } else {
            ""
        },
        if rich { RICH_ISSUE_FIELDS } else { "" },
    )
}

// ── linear.issue_get ────────────────────────────────────────────────

pub struct LinearIssueGetTool {
    clients: Arc<LiveInstances<LinearClient>>,
    default_workspace: String,
    prefix_map: Arc<HashMap<String, String>>,
}

impl LinearIssueGetTool {
    pub fn new(
        clients: Arc<LiveInstances<LinearClient>>,
        default_workspace: String,
        prefix_map: Arc<HashMap<String, String>>,
    ) -> Self {
        Self {
            clients,
            default_workspace,
            prefix_map,
        }
    }
}

#[async_trait]
impl Tool for LinearIssueGetTool {
    fn name(&self) -> &str {
        "linear.issue_get"
    }

    fn description(&self) -> &str {
        "Get a specific issue by its identifier (e.g., 'DW-107')."
    }

    fn input_schema(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "identifier": {
                    "type": "string",
                    "description": "Issue identifier string like 'DW-107'"
                },
                "workspace": {
                    "type": "string",
                    "description": workspace_description(&self.clients, &self.default_workspace)
                }
            },
            "required": ["identifier"]
        })
    }

    async fn execute(&self, input: Value) -> Result<ToolResult> {
        let start = std::time::Instant::now();

        let client = match resolve_client(
            &self.clients,
            &self.default_workspace,
            &self.prefix_map,
            &input,
        ) {
            Ok(c) => c,
            Err(e) => {
                return Ok(ToolResult::failure(
                    format!("{e}"),
                    start.elapsed().as_millis() as u64,
                ))
            }
        };

        let identifier = match input["identifier"].as_str() {
            Some(id) => id,
            None => {
                return Ok(ToolResult::failure(
                    "Missing required 'identifier' parameter",
                    start.elapsed().as_millis() as u64,
                ))
            }
        };

        let query = r#"
            query($id: String!) {
                issue(id: $id) {
                    id
                    identifier
                    title
                    description
                    priority
                    priorityLabel
                    sortOrder
                    prioritySortOrder
                    state {
                        id
                        name
                        type
                        color
                    }
                    assignee {
                        id
                        name
                        email
                    }
                    team {
                        id
                        name
                        key
                    }
                    project {
                        id
                        name
                        description
                    }
                    parent {
                        id
                        identifier
                        title
                    }
                    children(first: 25) {
                        nodes {
                            id
                            identifier
                            title
                            state {
                                name
                                type
                            }
                            priority
                            estimate
                            assignee { name }
                        }
                    }
                    estimate
                    cycle { number name startsAt endsAt }
                    creator { id name }
                    relations(first: 10) {
                        nodes { type relatedIssue { identifier title state { name type } } }
                    }
                    inverseRelations(first: 10) {
                        nodes { type issue { identifier title state { name type } } }
                    }
                    labels {
                        nodes {
                            id
                            name
                            color
                        }
                    }
                    dueDate
                    attachments(first: 25) {
                        nodes {
                            id
                            title
                            subtitle
                            url
                            sourceType
                            createdAt
                            metadata
                        }
                    }
                    createdAt
                    updatedAt
                    url
                }
            }
        "#;

        let variables = serde_json::json!({ "id": identifier });
        let duration_ms = start.elapsed().as_millis() as u64;

        match client.query(query, variables).await {
            Ok(data) => {
                if let Some(issue) = data.get("issue") {
                    if issue.is_null() {
                        return Ok(ToolResult::failure(
                            format!("Issue '{}' not found", identifier),
                            duration_ms,
                        ));
                    }
                    info!(identifier, "Retrieved Linear issue");
                    let mut issue = issue.clone();
                    slim_attachments(&mut issue);
                    let wrapped_issue = wrap_description_field(&issue, "Linear issue description");
                    Ok(ToolResult::success(
                        serde_json::json!({ "issue": wrapped_issue }),
                        duration_ms,
                    ))
                } else {
                    Ok(ToolResult::failure(
                        format!("Issue '{}' not found", identifier),
                        duration_ms,
                    ))
                }
            }
            Err(e) => {
                warn!(error = %e, identifier, "Failed to get issue");
                Ok(ToolResult::from_report(
                    &e.wrap_err("Failed to get issue"),
                    duration_ms,
                ))
            }
        }
    }
}

// ── linear.issue_search ────────────────────────────────────────────────

pub struct LinearIssueSearchTool {
    clients: Arc<LiveInstances<LinearClient>>,
    default_workspace: String,
    prefix_map: Arc<HashMap<String, String>>,
}

impl LinearIssueSearchTool {
    pub fn new(
        clients: Arc<LiveInstances<LinearClient>>,
        default_workspace: String,
        prefix_map: Arc<HashMap<String, String>>,
    ) -> Self {
        Self {
            clients,
            default_workspace,
            prefix_map,
        }
    }
}

#[async_trait]
impl Tool for LinearIssueSearchTool {
    fn name(&self) -> &str {
        "linear.issue_search"
    }

    fn description(&self) -> &str {
        "Full-text search for issues."
    }

    fn input_schema(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "Search query string"
                },
                "limit": {
                    "type": "integer",
                    "description": "Maximum number of results (integer, default: 25, max: 100)",
                    "minimum": 1,
                    "maximum": 100
                },
                "workspace": {
                    "type": "string",
                    "description": workspace_description(&self.clients, &self.default_workspace)
                }
            },
            "required": ["query"]
        })
    }

    async fn execute(&self, input: Value) -> Result<ToolResult> {
        let start = std::time::Instant::now();

        let client = match resolve_client(
            &self.clients,
            &self.default_workspace,
            &self.prefix_map,
            &input,
        ) {
            Ok(c) => c,
            Err(e) => {
                return Ok(ToolResult::failure(
                    format!("{e}"),
                    start.elapsed().as_millis() as u64,
                ))
            }
        };

        let search_query = match input["query"].as_str() {
            Some(q) => q,
            None => {
                return Ok(ToolResult::failure(
                    "Missing required 'query' parameter",
                    start.elapsed().as_millis() as u64,
                ))
            }
        };

        let limit = coerce_to_u64(&input["limit"]).unwrap_or(25).min(100);

        let query = r#"
            query($term: String!, $first: Int!) {
                searchIssues(term: $term, first: $first) {
                    nodes {
                        id
                        identifier
                        title
                        description
                        priority
                        priorityLabel
                        sortOrder
                        state {
                            id
                            name
                            type
                        }
                        assignee {
                            id
                            name
                        }
                        team {
                            id
                            name
                            key
                        }
                        url
                    }
                }
            }
        "#;

        let variables = serde_json::json!({
            "term": search_query,
            "first": limit
        });

        let duration_ms = start.elapsed().as_millis() as u64;

        match client.query(query, variables).await {
            Ok(data) => {
                let issues = data
                    .get("searchIssues")
                    .and_then(|i| i.get("nodes"))
                    .cloned()
                    .unwrap_or(serde_json::json!([]));
                let count = issues.as_array().map(|a| a.len()).unwrap_or(0);
                // Wrap description fields in search results
                let wrapped_issues: Vec<Value> = issues
                    .as_array()
                    .map(|arr| {
                        arr.iter()
                            .map(|i| wrap_description_field(i, "Linear issue description"))
                            .collect()
                    })
                    .unwrap_or_default();
                info!(query = %search_query, count, "Searched Linear issues");
                Ok(ToolResult::success(
                    serde_json::json!({ "query": search_query, "count": count, "issues": wrapped_issues }),
                    duration_ms,
                ))
            }
            Err(e) => {
                warn!(error = %e, query = %search_query, "Failed to search issues");
                Ok(ToolResult::from_report(
                    &e.wrap_err("Failed to search issues"),
                    duration_ms,
                ))
            }
        }
    }
}

// ── linear.issue_create ────────────────────────────────────────────────

pub struct LinearIssueCreateTool {
    clients: Arc<LiveInstances<LinearClient>>,
    default_workspace: String,
    default_team_id: Option<String>,
    prefix_map: Arc<HashMap<String, String>>,
}

impl LinearIssueCreateTool {
    pub fn new(
        clients: Arc<LiveInstances<LinearClient>>,
        default_workspace: String,
        default_team_id: Option<String>,
        prefix_map: Arc<HashMap<String, String>>,
    ) -> Self {
        Self {
            clients,
            default_workspace,
            default_team_id,
            prefix_map,
        }
    }
}

#[async_trait]
impl Tool for LinearIssueCreateTool {
    fn name(&self) -> &str {
        "linear.issue_create"
    }

    fn approval_view(&self, input: &serde_json::Value) -> Option<ApprovalView> {
        Some(ISSUE_CREATE_VIEW.render(input))
    }

    fn description(&self) -> &str {
        "Create a new issue."
    }

    fn input_schema(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "title": {
                    "type": "string",
                    "description": "Issue title"
                },
                "description": {
                    "type": "string",
                    "description": "Issue description (markdown supported)"
                },
                "team_id": {
                    "type": "string",
                    "description": "Team UUID string. Uses default_team_id if omitted."
                },
                "state_id": {
                    "type": "string",
                    "description": "Workflow state UUID string"
                },
                "priority": {
                    "type": "integer",
                    "description": "Priority (integer)",
                    "enum": [0, 1, 2, 3, 4]
                },
                "assignee_id": {
                    "type": "string",
                    "description": "User UUID string to assign the issue to"
                },
                "project_id": {
                    "type": "string",
                    "description": "Project UUID string to add the issue to"
                },
                "label_ids": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Array of label UUID strings to apply"
                },
                "workspace": {
                    "type": "string",
                    "description": workspace_description(&self.clients, &self.default_workspace)
                }
            },
            "required": ["title"]
        })
    }

    async fn execute(&self, input: Value) -> Result<ToolResult> {
        let start = std::time::Instant::now();

        let client = match resolve_client(
            &self.clients,
            &self.default_workspace,
            &self.prefix_map,
            &input,
        ) {
            Ok(c) => c,
            Err(e) => {
                return Ok(ToolResult::failure(
                    format!("{e}"),
                    start.elapsed().as_millis() as u64,
                ))
            }
        };

        let title = match input["title"].as_str() {
            Some(t) => t,
            None => {
                return Ok(ToolResult::failure(
                    "Missing required 'title' parameter",
                    start.elapsed().as_millis() as u64,
                ))
            }
        };

        let default_team = client
            .default_team_id()
            .map(str::to_string)
            .or_else(|| self.default_team_id.clone());
        let team_id = match resolve_team_id(&input, &default_team) {
            Ok(t) => t,
            Err(e) => return Ok(ToolResult::failure(e, start.elapsed().as_millis() as u64)),
        };

        // Build the input object for the mutation
        let mut issue_input = serde_json::json!({
            "title": title,
            "teamId": team_id
        });

        if let Some(desc) = input["description"].as_str() {
            issue_input["description"] = serde_json::json!(unescape_newlines(desc));
        }
        if let Some(state_id) = input["state_id"].as_str() {
            issue_input["stateId"] = serde_json::json!(state_id);
        }
        if let Some(priority) = coerce_to_i64(&input["priority"]) {
            issue_input["priority"] = serde_json::json!(priority);
        }
        if let Some(assignee_id) = input["assignee_id"].as_str() {
            issue_input["assigneeId"] = serde_json::json!(assignee_id);
        }
        if let Some(project_id) = input["project_id"].as_str() {
            issue_input["projectId"] = serde_json::json!(project_id);
        }
        if let Some(label_ids) = input["label_ids"].as_array() {
            issue_input["labelIds"] = serde_json::json!(label_ids);
        }

        let mutation = r#"
            mutation($input: IssueCreateInput!) {
                issueCreate(input: $input) {
                    success
                    issue {
                        id
                        identifier
                        title
                        description
                        priority
                        state {
                            id
                            name
                        }
                        team {
                            id
                            name
                            key
                        }
                        url
                    }
                }
            }
        "#;

        let variables = serde_json::json!({ "input": issue_input });
        let duration_ms = start.elapsed().as_millis() as u64;

        match client.mutate(mutation, variables).await {
            Ok(data) => {
                if let Some(result) = data.get("issueCreate") {
                    let success = result["success"].as_bool().unwrap_or(false);
                    if success {
                        let issue = result
                            .get("issue")
                            .cloned()
                            .unwrap_or(serde_json::json!(null));
                        let identifier = issue["identifier"].as_str().unwrap_or("unknown");
                        info!(identifier, "Created Linear issue");
                        Ok(ToolResult::success(
                            serde_json::json!({ "success": true, "issue": issue }),
                            duration_ms,
                        ))
                    } else {
                        Ok(ToolResult::failure("Failed to create issue", duration_ms))
                    }
                } else {
                    Ok(ToolResult::failure(
                        "Unexpected response format",
                        duration_ms,
                    ))
                }
            }
            Err(e) => {
                warn!(error = %e, "Failed to create issue");
                Ok(ToolResult::from_report(
                    &e.wrap_err("Failed to create issue"),
                    duration_ms,
                ))
            }
        }
    }
}

// ── linear.issue_update ────────────────────────────────────────────────

pub struct LinearIssueUpdateTool {
    clients: Arc<LiveInstances<LinearClient>>,
    default_workspace: String,
    prefix_map: Arc<HashMap<String, String>>,
}

impl LinearIssueUpdateTool {
    pub fn new(
        clients: Arc<LiveInstances<LinearClient>>,
        default_workspace: String,
        prefix_map: Arc<HashMap<String, String>>,
    ) -> Self {
        Self {
            clients,
            default_workspace,
            prefix_map,
        }
    }
}

#[async_trait]
impl Tool for LinearIssueUpdateTool {
    fn name(&self) -> &str {
        "linear.issue_update"
    }

    fn approval_view(&self, input: &serde_json::Value) -> Option<ApprovalView> {
        Some(ISSUE_UPDATE_VIEW.render(input))
    }

    fn description(&self) -> &str {
        "Update an existing issue."
    }

    fn input_schema(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "identifier": {
                    "type": "string",
                    "description": "Issue identifier string like 'DW-107'"
                },
                "title": {
                    "type": "string",
                    "description": "New title"
                },
                "description": {
                    "type": "string",
                    "description": "New description (markdown supported)"
                },
                "state_id": {
                    "type": "string",
                    "description": "New workflow state UUID string"
                },
                "priority": {
                    "type": "integer",
                    "description": "New priority (integer)",
                    "enum": [0, 1, 2, 3, 4]
                },
                "assignee_id": {
                    "type": "string",
                    "description": "New assignee user UUID string (empty string to unassign)"
                },
                "project_id": {
                    "type": "string",
                    "description": "New project UUID string"
                },
                "label_ids": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "New label UUID strings (replaces existing)"
                },
                "sort_order": {
                    "type": "number",
                    "description": "New place in manually sorted lists (lower first): a value between two neighbouring issues' sortOrder puts it between them"
                },
                "workspace": {
                    "type": "string",
                    "description": workspace_description(&self.clients, &self.default_workspace)
                }
            },
            "required": ["identifier"]
        })
    }

    async fn execute(&self, input: Value) -> Result<ToolResult> {
        let start = std::time::Instant::now();

        let client = match resolve_client(
            &self.clients,
            &self.default_workspace,
            &self.prefix_map,
            &input,
        ) {
            Ok(c) => c,
            Err(e) => {
                return Ok(ToolResult::failure(
                    format!("{e}"),
                    start.elapsed().as_millis() as u64,
                ))
            }
        };

        let identifier = match input["identifier"].as_str() {
            Some(id) => id,
            None => {
                return Ok(ToolResult::failure(
                    "Missing required 'identifier' parameter",
                    start.elapsed().as_millis() as u64,
                ))
            }
        };

        // First, we need to get the issue's UUID from its identifier
        let get_query = r#"
            query($id: String!) {
                issue(id: $id) {
                    id
                }
            }
        "#;

        let get_result = client
            .query(get_query, serde_json::json!({ "id": identifier }))
            .await;

        let issue_uuid = match get_result {
            Ok(data) => match data.get("issue").and_then(|i| i["id"].as_str()) {
                Some(uuid) => uuid.to_string(),
                None => {
                    return Ok(ToolResult::failure(
                        format!("Issue '{}' not found", identifier),
                        start.elapsed().as_millis() as u64,
                    ))
                }
            },
            Err(e) => {
                return Ok(ToolResult::from_report(
                    &e.wrap_err("Failed to find issue"),
                    start.elapsed().as_millis() as u64,
                ))
            }
        };

        // Build update input
        let mut update_input = serde_json::Map::new();

        if let Some(title) = input["title"].as_str() {
            update_input.insert("title".to_string(), serde_json::json!(title));
        }
        if let Some(desc) = input["description"].as_str() {
            update_input.insert(
                "description".to_string(),
                serde_json::json!(unescape_newlines(desc)),
            );
        }
        if let Some(state_id) = input["state_id"].as_str() {
            update_input.insert("stateId".to_string(), serde_json::json!(state_id));
        }
        if let Some(priority) = coerce_to_i64(&input["priority"]) {
            update_input.insert("priority".to_string(), serde_json::json!(priority));
        }
        if let Some(assignee_id) = input["assignee_id"].as_str() {
            if assignee_id.is_empty() {
                update_input.insert("assigneeId".to_string(), serde_json::json!(null));
            } else {
                update_input.insert("assigneeId".to_string(), serde_json::json!(assignee_id));
            }
        }
        if let Some(project_id) = input["project_id"].as_str() {
            update_input.insert("projectId".to_string(), serde_json::json!(project_id));
        }
        if let Some(label_ids) = input["label_ids"].as_array() {
            update_input.insert("labelIds".to_string(), serde_json::json!(label_ids));
        }
        if let Some(at) = input["sort_order"].as_f64().filter(|f| f.is_finite()) {
            update_input.insert("sortOrder".to_string(), serde_json::json!(at));
        }

        if update_input.is_empty() {
            return Ok(ToolResult::failure(
                "No fields to update",
                start.elapsed().as_millis() as u64,
            ));
        }

        let mutation = r#"
            mutation($id: String!, $input: IssueUpdateInput!) {
                issueUpdate(id: $id, input: $input) {
                    success
                    issue {
                        id
                        identifier
                        title
                        description
                        priority
                        sortOrder
                        state {
                            id
                            name
                        }
                        assignee {
                            id
                            name
                        }
                        url
                    }
                }
            }
        "#;

        let variables = serde_json::json!({
            "id": issue_uuid,
            "input": Value::Object(update_input)
        });

        let duration_ms = start.elapsed().as_millis() as u64;

        match client.mutate(mutation, variables).await {
            Ok(data) => {
                if let Some(result) = data.get("issueUpdate") {
                    let success = result["success"].as_bool().unwrap_or(false);
                    if success {
                        let issue = result
                            .get("issue")
                            .cloned()
                            .unwrap_or(serde_json::json!(null));
                        info!(identifier, "Updated Linear issue");
                        Ok(ToolResult::success(
                            serde_json::json!({ "success": true, "issue": issue }),
                            duration_ms,
                        ))
                    } else {
                        Ok(ToolResult::failure("Failed to update issue", duration_ms))
                    }
                } else {
                    Ok(ToolResult::failure(
                        "Unexpected response format",
                        duration_ms,
                    ))
                }
            }
            Err(e) => {
                warn!(error = %e, identifier, "Failed to update issue");
                Ok(ToolResult::from_report(
                    &e.wrap_err("Failed to update issue"),
                    duration_ms,
                ))
            }
        }
    }
}

// ── linear.comment_list ────────────────────────────────────────────────

pub struct LinearCommentListTool {
    clients: Arc<LiveInstances<LinearClient>>,
    default_workspace: String,
    prefix_map: Arc<HashMap<String, String>>,
}

impl LinearCommentListTool {
    pub fn new(
        clients: Arc<LiveInstances<LinearClient>>,
        default_workspace: String,
        prefix_map: Arc<HashMap<String, String>>,
    ) -> Self {
        Self {
            clients,
            default_workspace,
            prefix_map,
        }
    }
}

#[async_trait]
impl Tool for LinearCommentListTool {
    fn name(&self) -> &str {
        "linear.comment_list"
    }

    fn description(&self) -> &str {
        "List comments on an issue."
    }

    fn input_schema(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "identifier": {
                    "type": "string",
                    "description": "Issue identifier string like 'DW-107'"
                },
                "limit": {
                    "type": "integer",
                    "description": "Maximum number of comments (integer, default: 50, max: 100)",
                    "minimum": 1,
                    "maximum": 100
                },
                "workspace": {
                    "type": "string",
                    "description": workspace_description(&self.clients, &self.default_workspace)
                }
            },
            "required": ["identifier"]
        })
    }

    async fn execute(&self, input: Value) -> Result<ToolResult> {
        let start = std::time::Instant::now();

        let client = match resolve_client(
            &self.clients,
            &self.default_workspace,
            &self.prefix_map,
            &input,
        ) {
            Ok(c) => c,
            Err(e) => {
                return Ok(ToolResult::failure(
                    format!("{e}"),
                    start.elapsed().as_millis() as u64,
                ))
            }
        };

        let identifier = match input["identifier"].as_str() {
            Some(id) => id,
            None => {
                return Ok(ToolResult::failure(
                    "Missing required 'identifier' parameter",
                    start.elapsed().as_millis() as u64,
                ))
            }
        };

        let limit = coerce_to_u64(&input["limit"]).unwrap_or(50).min(100);

        let query = r#"
            query($id: String!, $first: Int!) {
                issue(id: $id) {
                    id
                    identifier
                    comments(first: $first) {
                        nodes {
                            id
                            body
                            user {
                                id
                                name
                                email
                            }
                            botActor {
                                name
                                type
                            }
                            parent {
                                id
                            }
                            createdAt
                            updatedAt
                            editedAt
                        }
                    }
                }
            }
        "#;

        let variables = serde_json::json!({
            "id": identifier,
            "first": limit
        });

        let duration_ms = start.elapsed().as_millis() as u64;

        match client.query(query, variables).await {
            Ok(data) => {
                if let Some(issue) = data.get("issue") {
                    if issue.is_null() {
                        return Ok(ToolResult::failure(
                            format!("Issue '{}' not found", identifier),
                            duration_ms,
                        ));
                    }
                    let comments = issue
                        .get("comments")
                        .and_then(|c| c.get("nodes"))
                        .cloned()
                        .unwrap_or(serde_json::json!([]));
                    let count = comments.as_array().map(|a| a.len()).unwrap_or(0);
                    // Wrap comment body fields
                    let wrapped_comments: Vec<Value> = comments
                        .as_array()
                        .map(|arr| {
                            arr.iter()
                                .map(|c| wrap_body_field(c, "Linear comment"))
                                .collect()
                        })
                        .unwrap_or_default();
                    info!(identifier, count, "Listed comments for issue");
                    Ok(ToolResult::success(
                        serde_json::json!({ "identifier": identifier, "count": count, "comments": wrapped_comments }),
                        duration_ms,
                    ))
                } else {
                    Ok(ToolResult::failure(
                        format!("Issue '{}' not found", identifier),
                        duration_ms,
                    ))
                }
            }
            Err(e) => {
                warn!(error = %e, identifier, "Failed to list comments");
                Ok(ToolResult::from_report(
                    &e.wrap_err("Failed to list comments"),
                    duration_ms,
                ))
            }
        }
    }
}

// ── linear.comment_add ────────────────────────────────────────────────

pub struct LinearCommentAddTool {
    clients: Arc<LiveInstances<LinearClient>>,
    default_workspace: String,
    prefix_map: Arc<HashMap<String, String>>,
}

impl LinearCommentAddTool {
    pub fn new(
        clients: Arc<LiveInstances<LinearClient>>,
        default_workspace: String,
        prefix_map: Arc<HashMap<String, String>>,
    ) -> Self {
        Self {
            clients,
            default_workspace,
            prefix_map,
        }
    }
}

#[async_trait]
impl Tool for LinearCommentAddTool {
    fn name(&self) -> &str {
        "linear.comment_add"
    }

    fn approval_view(&self, input: &serde_json::Value) -> Option<ApprovalView> {
        Some(COMMENT_ADD_VIEW.render(input))
    }

    fn description(&self) -> &str {
        "Add a comment to an issue."
    }

    fn input_schema(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "identifier": {
                    "type": "string",
                    "description": "Issue identifier string like 'DW-107'"
                },
                "body": {
                    "type": "string",
                    "description": "Comment body (markdown supported)"
                },
                "workspace": {
                    "type": "string",
                    "description": workspace_description(&self.clients, &self.default_workspace)
                }
            },
            "required": ["identifier", "body"]
        })
    }

    async fn execute(&self, input: Value) -> Result<ToolResult> {
        let start = std::time::Instant::now();

        let client = match resolve_client(
            &self.clients,
            &self.default_workspace,
            &self.prefix_map,
            &input,
        ) {
            Ok(c) => c,
            Err(e) => {
                return Ok(ToolResult::failure(
                    format!("{e}"),
                    start.elapsed().as_millis() as u64,
                ))
            }
        };

        let identifier = match input["identifier"].as_str() {
            Some(id) => id,
            None => {
                return Ok(ToolResult::failure(
                    "Missing required 'identifier' parameter",
                    start.elapsed().as_millis() as u64,
                ))
            }
        };

        let body = match input["body"].as_str() {
            Some(b) => b,
            None => {
                return Ok(ToolResult::failure(
                    "Missing required 'body' parameter",
                    start.elapsed().as_millis() as u64,
                ))
            }
        };

        // First, get the issue UUID
        let get_query = r#"
            query($id: String!) {
                issue(id: $id) {
                    id
                }
            }
        "#;

        let get_result = client
            .query(get_query, serde_json::json!({ "id": identifier }))
            .await;

        let issue_uuid = match get_result {
            Ok(data) => match data.get("issue").and_then(|i| i["id"].as_str()) {
                Some(uuid) => uuid.to_string(),
                None => {
                    return Ok(ToolResult::failure(
                        format!("Issue '{}' not found", identifier),
                        start.elapsed().as_millis() as u64,
                    ))
                }
            },
            Err(e) => {
                return Ok(ToolResult::from_report(
                    &e.wrap_err("Failed to find issue"),
                    start.elapsed().as_millis() as u64,
                ))
            }
        };

        let mutation = r#"
            mutation($input: CommentCreateInput!) {
                commentCreate(input: $input) {
                    success
                    comment {
                        id
                        body
                        user {
                            id
                            name
                        }
                        createdAt
                    }
                }
            }
        "#;

        let variables = serde_json::json!({
            "input": {
                "issueId": issue_uuid,
                "body": body
            }
        });

        let duration_ms = start.elapsed().as_millis() as u64;

        match client.mutate(mutation, variables).await {
            Ok(data) => {
                if let Some(result) = data.get("commentCreate") {
                    let success = result["success"].as_bool().unwrap_or(false);
                    if success {
                        let comment = result
                            .get("comment")
                            .cloned()
                            .unwrap_or(serde_json::json!(null));
                        info!(identifier, "Added comment to issue");
                        Ok(ToolResult::success(
                            serde_json::json!({ "success": true, "comment": comment }),
                            duration_ms,
                        ))
                    } else {
                        Ok(ToolResult::failure("Failed to add comment", duration_ms))
                    }
                } else {
                    Ok(ToolResult::failure(
                        "Unexpected response format",
                        duration_ms,
                    ))
                }
            }
            Err(e) => {
                warn!(error = %e, identifier, "Failed to add comment");
                Ok(ToolResult::from_report(
                    &e.wrap_err("Failed to add comment"),
                    duration_ms,
                ))
            }
        }
    }
}

// ── linear.states_list ────────────────────────────────────────────────

pub struct LinearStatesListTool {
    clients: Arc<LiveInstances<LinearClient>>,
    default_workspace: String,
    default_team_id: Option<String>,
    prefix_map: Arc<HashMap<String, String>>,
}

impl LinearStatesListTool {
    pub fn new(
        clients: Arc<LiveInstances<LinearClient>>,
        default_workspace: String,
        default_team_id: Option<String>,
        prefix_map: Arc<HashMap<String, String>>,
    ) -> Self {
        Self {
            clients,
            default_workspace,
            default_team_id,
            prefix_map,
        }
    }
}

#[async_trait]
impl Tool for LinearStatesListTool {
    fn name(&self) -> &str {
        "linear.states_list"
    }

    fn description(&self) -> &str {
        "List workflow states for a team."
    }

    fn input_schema(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "team_id": {
                    "type": "string",
                    "description": "Team UUID string. Uses default_team_id if omitted."
                },
                "workspace": {
                    "type": "string",
                    "description": workspace_description(&self.clients, &self.default_workspace)
                }
            },
            "required": []
        })
    }

    async fn execute(&self, input: Value) -> Result<ToolResult> {
        let start = std::time::Instant::now();

        let client = match resolve_client(
            &self.clients,
            &self.default_workspace,
            &self.prefix_map,
            &input,
        ) {
            Ok(c) => c,
            Err(e) => {
                return Ok(ToolResult::failure(
                    format!("{e}"),
                    start.elapsed().as_millis() as u64,
                ))
            }
        };

        let default_team = client
            .default_team_id()
            .map(str::to_string)
            .or_else(|| self.default_team_id.clone());
        let team_id = match resolve_team_id(&input, &default_team) {
            Ok(t) => t,
            Err(e) => return Ok(ToolResult::failure(e, start.elapsed().as_millis() as u64)),
        };

        let query = r#"
            query($teamId: String!) {
                team(id: $teamId) {
                    id
                    name
                    states {
                        nodes {
                            id
                            name
                            type
                            color
                        }
                    }
                }
            }
        "#;

        let variables = serde_json::json!({ "teamId": team_id });
        let duration_ms = start.elapsed().as_millis() as u64;

        match client.query(query, variables).await {
            Ok(data) => {
                if let Some(team) = data.get("team") {
                    if team.is_null() {
                        return Ok(ToolResult::failure(
                            format!("Team '{}' not found", team_id),
                            duration_ms,
                        ));
                    }
                    let team_name = team["name"].as_str().unwrap_or("unknown");
                    let states = team
                        .get("states")
                        .and_then(|s| s.get("nodes"))
                        .cloned()
                        .unwrap_or(serde_json::json!([]));
                    let count = states.as_array().map(|a| a.len()).unwrap_or(0);
                    info!(team_id, team_name, count, "Listed workflow states");
                    Ok(ToolResult::success(
                        serde_json::json!({
                            "team_id": team_id,
                            "team_name": team_name,
                            "count": count,
                            "states": states
                        }),
                        duration_ms,
                    ))
                } else {
                    Ok(ToolResult::failure(
                        format!("Team '{}' not found", team_id),
                        duration_ms,
                    ))
                }
            }
            Err(e) => {
                warn!(error = %e, team_id, "Failed to list states");
                Ok(ToolResult::from_report(
                    &e.wrap_err("Failed to list states"),
                    duration_ms,
                ))
            }
        }
    }
}

// ── linear.teams_list ────────────────────────────────────────────────

pub struct LinearTeamsListTool {
    clients: Arc<LiveInstances<LinearClient>>,
    default_workspace: String,
    prefix_map: Arc<HashMap<String, String>>,
}

impl LinearTeamsListTool {
    pub fn new(
        clients: Arc<LiveInstances<LinearClient>>,
        default_workspace: String,
        prefix_map: Arc<HashMap<String, String>>,
    ) -> Self {
        Self {
            clients,
            default_workspace,
            prefix_map,
        }
    }
}

#[async_trait]
impl Tool for LinearTeamsListTool {
    fn name(&self) -> &str {
        "linear.teams_list"
    }

    fn description(&self) -> &str {
        "List all teams in the workspace."
    }

    fn input_schema(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "workspace": {
                    "type": "string",
                    "description": workspace_description(&self.clients, &self.default_workspace)
                }
            },
            "required": []
        })
    }

    async fn execute(&self, input: Value) -> Result<ToolResult> {
        let start = std::time::Instant::now();

        let client = match resolve_client(
            &self.clients,
            &self.default_workspace,
            &self.prefix_map,
            &input,
        ) {
            Ok(c) => c,
            Err(e) => {
                return Ok(ToolResult::failure(
                    format!("{e}"),
                    start.elapsed().as_millis() as u64,
                ))
            }
        };

        let query = r#"
            query {
                teams {
                    nodes {
                        id
                        name
                        key
                        description
                    }
                }
            }
        "#;

        let duration_ms = start.elapsed().as_millis() as u64;

        match client.query(query, serde_json::json!({})).await {
            Ok(data) => {
                let teams = data
                    .get("teams")
                    .and_then(|t| t.get("nodes"))
                    .cloned()
                    .unwrap_or(serde_json::json!([]));
                let count = teams.as_array().map(|a| a.len()).unwrap_or(0);
                info!(count, "Listed Linear teams");
                Ok(ToolResult::success(
                    serde_json::json!({ "count": count, "teams": teams }),
                    duration_ms,
                ))
            }
            Err(e) => {
                warn!(error = %e, "Failed to list teams");
                Ok(ToolResult::from_report(
                    &e.wrap_err("Failed to list teams"),
                    duration_ms,
                ))
            }
        }
    }
}

// ── linear.project_list ────────────────────────────────────────────────

pub struct LinearProjectListTool {
    clients: Arc<LiveInstances<LinearClient>>,
    default_workspace: String,
    prefix_map: Arc<HashMap<String, String>>,
}

impl LinearProjectListTool {
    pub fn new(
        clients: Arc<LiveInstances<LinearClient>>,
        default_workspace: String,
        prefix_map: Arc<HashMap<String, String>>,
    ) -> Self {
        Self {
            clients,
            default_workspace,
            prefix_map,
        }
    }
}

#[async_trait]
impl Tool for LinearProjectListTool {
    fn name(&self) -> &str {
        "linear.project_list"
    }

    fn description(&self) -> &str {
        "List all projects in the workspace."
    }

    fn input_schema(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "limit": {
                    "type": "integer",
                    "description": "Maximum number of projects (integer, default: 50, max: 100)",
                    "minimum": 1,
                    "maximum": 100
                },
                "include_archived": {
                    "type": "boolean",
                    "description": "Include archived projects (default: false)"
                },
                "workspace": {
                    "type": "string",
                    "description": workspace_description(&self.clients, &self.default_workspace)
                }
            },
            "required": []
        })
    }

    async fn execute(&self, input: Value) -> Result<ToolResult> {
        let start = std::time::Instant::now();

        let client = match resolve_client(
            &self.clients,
            &self.default_workspace,
            &self.prefix_map,
            &input,
        ) {
            Ok(c) => c,
            Err(e) => {
                return Ok(ToolResult::failure(
                    format!("{e}"),
                    start.elapsed().as_millis() as u64,
                ))
            }
        };

        let limit = coerce_to_u64(&input["limit"]).unwrap_or(50).min(100);
        let include_archived = input["include_archived"].as_bool().unwrap_or(false);

        let query = r#"
            query($first: Int!, $includeArchived: Boolean) {
                projects(first: $first, includeArchived: $includeArchived) {
                    nodes {
                        id
                        name
                        description
                        slugId
                        icon
                        color
                        state
                        status {
                            id
                            name
                        }
                        lead {
                            id
                            name
                        }
                        startDate
                        targetDate
                        url
                        progress
                        createdAt
                        updatedAt
                    }
                }
            }
        "#;

        let variables = serde_json::json!({
            "first": limit,
            "includeArchived": include_archived
        });
        let duration_ms = start.elapsed().as_millis() as u64;

        match client.query(query, variables).await {
            Ok(data) => {
                let projects = data
                    .get("projects")
                    .and_then(|p| p.get("nodes"))
                    .cloned()
                    .unwrap_or(serde_json::json!([]));
                let count = projects.as_array().map(|a| a.len()).unwrap_or(0);
                info!(count, "Listed Linear projects");
                Ok(ToolResult::success(
                    serde_json::json!({ "count": count, "projects": projects }),
                    duration_ms,
                ))
            }
            Err(e) => {
                warn!(error = %e, "Failed to list projects");
                Ok(ToolResult::from_report(
                    &e.wrap_err("Failed to list projects"),
                    duration_ms,
                ))
            }
        }
    }
}

// ── linear.project_get ────────────────────────────────────────────────

pub struct LinearProjectGetTool {
    clients: Arc<LiveInstances<LinearClient>>,
    default_workspace: String,
    prefix_map: Arc<HashMap<String, String>>,
}

impl LinearProjectGetTool {
    pub fn new(
        clients: Arc<LiveInstances<LinearClient>>,
        default_workspace: String,
        prefix_map: Arc<HashMap<String, String>>,
    ) -> Self {
        Self {
            clients,
            default_workspace,
            prefix_map,
        }
    }
}

#[async_trait]
impl Tool for LinearProjectGetTool {
    fn name(&self) -> &str {
        "linear.project_get"
    }

    fn description(&self) -> &str {
        "Get a specific project by its ID."
    }

    fn input_schema(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "id": {
                    "type": "string",
                    "description": "Project UUID string"
                },
                "workspace": {
                    "type": "string",
                    "description": workspace_description(&self.clients, &self.default_workspace)
                }
            },
            "required": ["id"]
        })
    }

    async fn execute(&self, input: Value) -> Result<ToolResult> {
        let start = std::time::Instant::now();

        let client = match resolve_client(
            &self.clients,
            &self.default_workspace,
            &self.prefix_map,
            &input,
        ) {
            Ok(c) => c,
            Err(e) => {
                return Ok(ToolResult::failure(
                    format!("{e}"),
                    start.elapsed().as_millis() as u64,
                ))
            }
        };

        let id = match input["id"].as_str() {
            Some(id) => id,
            None => {
                return Ok(ToolResult::failure(
                    "Missing required 'id' parameter",
                    start.elapsed().as_millis() as u64,
                ))
            }
        };

        let query = r#"
            query($id: String!) {
                project(id: $id) {
                    id
                    name
                    description
                    slugId
                    icon
                    color
                    state
                    status {
                        id
                        name
                    }
                    lead {
                        id
                        name
                        email
                    }
                    startDate
                    targetDate
                    url
                    progress
                    createdAt
                    updatedAt
                    completedAt
                    canceledAt
                }
            }
        "#;

        let variables = serde_json::json!({ "id": id });
        let duration_ms = start.elapsed().as_millis() as u64;

        match client.query(query, variables).await {
            Ok(data) => {
                if let Some(project) = data.get("project") {
                    if project.is_null() {
                        return Ok(ToolResult::failure(
                            format!("Project '{}' not found", id),
                            duration_ms,
                        ));
                    }
                    info!(id, "Retrieved Linear project");
                    let wrapped = wrap_description_field(project, "Linear project description");
                    Ok(ToolResult::success(
                        serde_json::json!({ "project": wrapped }),
                        duration_ms,
                    ))
                } else {
                    Ok(ToolResult::failure(
                        format!("Project '{}' not found", id),
                        duration_ms,
                    ))
                }
            }
            Err(e) => {
                warn!(error = %e, id, "Failed to get project");
                Ok(ToolResult::from_report(
                    &e.wrap_err("Failed to get project"),
                    duration_ms,
                ))
            }
        }
    }
}

// ── linear.labels_list ────────────────────────────────────────────────

pub struct LinearLabelsListTool {
    clients: Arc<LiveInstances<LinearClient>>,
    default_workspace: String,
    prefix_map: Arc<HashMap<String, String>>,
}

impl LinearLabelsListTool {
    pub fn new(
        clients: Arc<LiveInstances<LinearClient>>,
        default_workspace: String,
        prefix_map: Arc<HashMap<String, String>>,
    ) -> Self {
        Self {
            clients,
            default_workspace,
            prefix_map,
        }
    }
}

#[async_trait]
impl Tool for LinearLabelsListTool {
    fn name(&self) -> &str {
        "linear.labels_list"
    }

    fn description(&self) -> &str {
        "List all issue labels in the workspace."
    }

    fn input_schema(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "limit": {
                    "type": "integer",
                    "description": "Maximum number of labels (integer, default: 100, max: 250)",
                    "minimum": 1,
                    "maximum": 250
                },
                "workspace": {
                    "type": "string",
                    "description": workspace_description(&self.clients, &self.default_workspace)
                }
            },
            "required": []
        })
    }

    async fn execute(&self, input: Value) -> Result<ToolResult> {
        let start = std::time::Instant::now();

        let client = match resolve_client(
            &self.clients,
            &self.default_workspace,
            &self.prefix_map,
            &input,
        ) {
            Ok(c) => c,
            Err(e) => {
                return Ok(ToolResult::failure(
                    format!("{e}"),
                    start.elapsed().as_millis() as u64,
                ))
            }
        };

        let limit = coerce_to_u64(&input["limit"]).unwrap_or(100).min(250);

        let query = r#"
            query($first: Int!) {
                issueLabels(first: $first) {
                    nodes {
                        id
                        name
                        color
                    }
                }
            }
        "#;

        let variables = serde_json::json!({ "first": limit });
        let duration_ms = start.elapsed().as_millis() as u64;

        match client.query(query, variables).await {
            Ok(data) => {
                let labels = data
                    .get("issueLabels")
                    .and_then(|l| l.get("nodes"))
                    .cloned()
                    .unwrap_or(serde_json::json!([]));
                let count = labels.as_array().map(|a| a.len()).unwrap_or(0);
                info!(count, "Listed Linear labels");
                Ok(ToolResult::success(
                    serde_json::json!({ "count": count, "labels": labels }),
                    duration_ms,
                ))
            }
            Err(e) => {
                warn!(error = %e, "Failed to list labels");
                Ok(ToolResult::from_report(
                    &e.wrap_err("Failed to list labels"),
                    duration_ms,
                ))
            }
        }
    }
}

// ── linear.viewer ──────────────────────────────────────────────────────

/// Who the workspace's key belongs to: the person's own Linear user.
pub struct LinearViewerTool {
    clients: Arc<LiveInstances<LinearClient>>,
    default_workspace: String,
    prefix_map: Arc<HashMap<String, String>>,
}

impl LinearViewerTool {
    pub fn new(
        clients: Arc<LiveInstances<LinearClient>>,
        default_workspace: String,
        prefix_map: Arc<HashMap<String, String>>,
    ) -> Self {
        Self {
            clients,
            default_workspace,
            prefix_map,
        }
    }
}

#[async_trait]
impl Tool for LinearViewerTool {
    fn name(&self) -> &str {
        "linear.viewer"
    }

    fn description(&self) -> &str {
        "Who the Linear key in use belongs to: its user's id, name and email, and whether it is your own key (personal) or one shared with others."
    }

    fn input_schema(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "workspace": {
                    "type": "string",
                    "description": workspace_description(&self.clients, &self.default_workspace)
                }
            },
            "required": []
        })
    }

    async fn execute(&self, input: Value) -> Result<ToolResult> {
        let start = std::time::Instant::now();
        let client = match resolve_client(
            &self.clients,
            &self.default_workspace,
            &self.prefix_map,
            &input,
        ) {
            Ok(c) => c,
            Err(e) => {
                return Ok(ToolResult::failure(
                    format!("{e}"),
                    start.elapsed().as_millis() as u64,
                ))
            }
        };
        let query = "query { viewer { id name email displayName organization { urlKey } } }";
        // A shared key's viewer is whoever owns the key, not the caller.
        let personal = client.key_is_personal();
        match client.query(query, serde_json::json!({})).await {
            Ok(data) => {
                let v = &data["viewer"];
                Ok(ToolResult::success(
                    serde_json::json!({
                        "id": v["id"],
                        "name": v["name"],
                        "display_name": v["displayName"],
                        "email": v["email"],
                        "personal": personal,
                        // Which Linear workspace this is.
                        "workspace": v["organization"]["urlKey"],
                    }),
                    start.elapsed().as_millis() as u64,
                ))
            }
            Err(e) => {
                warn!(error = %e, "Failed to read the Linear viewer");
                Ok(ToolResult::from_report(
                    &e.wrap_err("Failed to read who you are on Linear"),
                    start.elapsed().as_millis() as u64,
                ))
            }
        }
    }
}

// ── linear.view_ordering ───────────────────────────────────────────────

/// How a Linear view orders its issues: the display settings Linear lets a
/// key read for it. A custom view says its own (the workspace's default,
/// your own, and what applies to you); a team's or project's view says
/// only your own settings for that kind of view, not scoped to the team or
/// project, which is all Linear's API reads.
pub struct LinearViewOrderingTool {
    clients: Arc<LiveInstances<LinearClient>>,
    default_workspace: String,
    prefix_map: Arc<HashMap<String, String>>,
}

impl LinearViewOrderingTool {
    pub fn new(
        clients: Arc<LiveInstances<LinearClient>>,
        default_workspace: String,
        prefix_map: Arc<HashMap<String, String>>,
    ) -> Self {
        Self {
            clients,
            default_workspace,
            prefix_map,
        }
    }
}

/// The view types a team's or project's issues show in, as Linear's
/// `ViewType` names them: the only ones asked for.
const ORDERING_VIEW_TYPES: &[&str] = &[
    "allIssues",
    "activeIssues",
    "backlog",
    "board",
    "cycle",
    "myIssues",
    "project",
    "label",
    "triage",
];

/// A view's ordering as its display settings say it: absent ones null.
fn ordering_of(p: &Value) -> Value {
    let say = |k: &str| match &p[k] {
        Value::String(s) if !s.is_empty() && s.len() <= 60 => Value::String(s.clone()),
        _ => Value::Null,
    };
    serde_json::json!({
        "ordering": say("viewOrdering"),
        "direction": say("viewOrderingDirection"),
        "layout": say("layout"),
    })
}

/// A stored preferences record's ordering; null when there is none.
fn stored_ordering(v: &Value) -> Value {
    match v.get("preferences") {
        Some(p) if p.is_object() => ordering_of(p),
        _ => Value::Null,
    }
}

#[async_trait]
impl Tool for LinearViewOrderingTool {
    fn name(&self) -> &str {
        "linear.view_ordering"
    }

    fn description(&self) -> &str {
        "How a Linear view orders its issues (manual, priority, dateCreated, dateUpdated, dueDate …) and in which direction: a custom view's workspace default, your own setting and the one in force for you; for a team's or project's view (view_type), your own setting for that kind of view, which is all Linear lets a key read. Read-only."
    }

    fn input_schema(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "workspace": {
                    "type": "string",
                    "description": workspace_description(&self.clients, &self.default_workspace)
                },
                "custom_view_id": {
                    "type": "string",
                    "description": "A custom view's id or slug"
                },
                "view_type": {
                    "type": "string",
                    "enum": ORDERING_VIEW_TYPES,
                    "description": "The kind of team or project view, without custom_view_id. Default allIssues"
                }
            },
            "required": []
        })
    }

    async fn execute(&self, input: Value) -> Result<ToolResult> {
        let start = std::time::Instant::now();
        let ms = || start.elapsed().as_millis() as u64;
        let client = match resolve_client(
            &self.clients,
            &self.default_workspace,
            &self.prefix_map,
            &input,
        ) {
            Ok(c) => c,
            Err(e) => return Ok(ToolResult::failure(format!("{e}"), ms())),
        };
        // A shared key's own settings are whoever owns the key's.
        let personal = client.key_is_personal();
        const PREFS: &str = "preferences { viewOrdering viewOrderingDirection layout }";
        if let Some(view) = input["custom_view_id"].as_str().filter(|v| !v.is_empty()) {
            if view.len() > 64 || !view.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
                return Ok(ToolResult::failure("Not a Linear view id", ms()));
            }
            let query = format!(
                "query($id: String!) {{ customView(id: $id) {{ id name \
                 organizationViewPreferences {{ {PREFS} }} \
                 userViewPreferences {{ {PREFS} }} \
                 viewPreferencesValues {{ viewOrdering viewOrderingDirection layout }} }} }}"
            );
            return match client
                .query(&query, serde_json::json!({ "id": view }))
                .await
            {
                Ok(data) => {
                    let v = &data["customView"];
                    let effective = match &v["viewPreferencesValues"] {
                        p if p.is_object() => ordering_of(p),
                        _ => Value::Null,
                    };
                    Ok(ToolResult::success(
                        serde_json::json!({
                            "custom_view": { "id": v["id"], "name": v["name"] },
                            "organization": stored_ordering(&v["organizationViewPreferences"]),
                            "user": stored_ordering(&v["userViewPreferences"]),
                            "effective": effective,
                            "personal": personal,
                        }),
                        ms(),
                    ))
                }
                Err(e) => Ok(ToolResult::from_report(
                    &e.wrap_err("Failed to read the Linear view's ordering"),
                    ms(),
                )),
            };
        }
        let view_type = input["view_type"].as_str().unwrap_or("allIssues");
        if !ORDERING_VIEW_TYPES.contains(&view_type) {
            return Ok(ToolResult::failure(
                format!("view_type is one of {}", ORDERING_VIEW_TYPES.join(", ")),
                ms(),
            ));
        }
        let query = format!(
            "query($viewType: ViewType!) {{ userViewPreferences(viewType: $viewType) {{ {PREFS} }} }}"
        );
        match client
            .query(&query, serde_json::json!({ "viewType": view_type }))
            .await
        {
            Ok(data) => Ok(ToolResult::success(
                serde_json::json!({
                    "view_type": view_type,
                    "user": stored_ordering(&data["userViewPreferences"]),
                    // Linear's API doesn't read a team's or project's own
                    // settings, nor the workspace's for them.
                    "organization": null,
                    "effective": null,
                    "personal": personal,
                }),
                ms(),
            )),
            Err(e) => Ok(ToolResult::from_report(
                &e.wrap_err("Failed to read the Linear view's ordering"),
                ms(),
            )),
        }
    }
}

// ── linear.upload_read ─────────────────────────────────────────────────

/// A chunk of a file uploaded to Linear (a picture in an issue's
/// description), for Desk's board sync: read with the workspace's key, from
/// `https://uploads.linear.app/` only.
pub struct LinearUploadReadTool {
    clients: Arc<LiveInstances<LinearClient>>,
    default_workspace: String,
    prefix_map: Arc<HashMap<String, String>>,
}

impl LinearUploadReadTool {
    pub fn new(
        clients: Arc<LiveInstances<LinearClient>>,
        default_workspace: String,
        prefix_map: Arc<HashMap<String, String>>,
    ) -> Self {
        Self {
            clients,
            default_workspace,
            prefix_map,
        }
    }
}

/// Whether `id` can be a Linear issue's identifier (`ENG-123`).
fn identifier_ok(id: &str) -> bool {
    let Some((team, n)) = id.rsplit_once('-') else {
        return false;
    };
    let mut t = team.chars();
    t.next().is_some_and(|c| c.is_ascii_uppercase())
        && t.all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
        && team.len() <= 10
        && !n.is_empty()
        && n.len() <= 12
        && n.chars().all(|c| c.is_ascii_digit())
}

/// The addresses a Markdown description links to or shows (`[..](url)`,
/// `![..](url)`), as written.
fn linked_urls(description: &str) -> Vec<&str> {
    description
        .match_indices("](")
        .map(|(i, _)| {
            let rest = &description[i + 2..];
            let end = rest
                .find(|c: char| c == ')' || c.is_whitespace())
                .unwrap_or(rest.len());
            &rest[..end]
        })
        .collect()
}

/// Whether `url` is one of issue `issue`'s own files: an attachment it
/// lists, or an upload its description shows or links to.
fn issue_lists(issue: &Value, url: &str) -> bool {
    let attached = issue["attachments"]["nodes"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|a| a["url"].as_str() == Some(url));
    attached
        || issue["description"]
            .as_str()
            .is_some_and(|d| linked_urls(d).contains(&url))
}

/// The type a Linear upload's address says, for the answer; the reader
/// sniffs the bytes whatever this says.
fn upload_type(url: &str) -> &'static str {
    let path = url
        .split(['?', '#'])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    match path.rsplit_once('.').map(|(_, ext)| ext) {
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("pdf") => "application/pdf",
        _ => "application/octet-stream",
    }
}

#[async_trait]
impl Tool for LinearUploadReadTool {
    fn name(&self) -> &str {
        "linear.upload_read"
    }

    fn description(&self) -> &str {
        "Desk's board sync reads a file uploaded to Linear (https://uploads.linear.app/...) with this, a base64 chunk at a time."
    }

    fn input_schema(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "url": { "type": "string", "description": "The upload's https://uploads.linear.app/ address" },
                "identifier": { "type": "string", "description": "The issue it is on, like 'DW-107'. Only a file that issue shows or lists is read." },
                "offset": { "type": "integer", "minimum": 0 },
                "length": { "type": "integer", "minimum": 1, "description": "At most 524288" },
                "workspace": {
                    "type": "string",
                    "description": workspace_description(&self.clients, &self.default_workspace)
                }
            },
            "required": ["identifier", "url"]
        })
    }

    async fn execute(&self, input: Value) -> Result<ToolResult> {
        use crate::adapters::file_read::{self, memo};
        let start = std::time::Instant::now();
        let ms = || start.elapsed().as_millis() as u64;
        let client = match resolve_client(
            &self.clients,
            &self.default_workspace,
            &self.prefix_map,
            &input,
        ) {
            Ok(c) => c,
            Err(e) => return Ok(ToolResult::failure(format!("{e}"), ms())),
        };
        let url = match input["url"].as_str() {
            Some(u) if file_read::is_linear_upload(u) => u.to_string(),
            _ => {
                return Ok(ToolResult::failure(
                    "url is a file uploaded to Linear, at https://uploads.linear.app/",
                    ms(),
                ))
            }
        };
        let range = match file_read::range_of(&input) {
            Ok(r) => r,
            Err(e) => return Ok(ToolResult::failure(e, ms())),
        };
        // Only a file its issue shows or lists is read: any upload's address
        // alone would reach every file the key can see.
        let identifier = match input["identifier"].as_str() {
            Some(i) if identifier_ok(i) => i.to_string(),
            _ => {
                return Ok(ToolResult::failure(
                    "identifier is the issue the file is on, like ENG-123",
                    ms(),
                ))
            }
        };
        // Kept by the issue too: a kept file was checked against that issue.
        let key = match client.credential_key() {
            Ok(k) => format!("linear:{k}:{identifier}:{url}"),
            Err(e) => return Ok(ToolResult::from_report(&e, ms())),
        };
        // Read once for every caller missing it at once, then kept.
        let download = async {
            let query = r#"
                query($id: String!) {
                    issue(id: $id) {
                        description
                        attachments(first: 50) { nodes { url } }
                    }
                }
            "#;
            match client
                .query(query, serde_json::json!({ "id": identifier }))
                .await
            {
                Ok(data) if issue_lists(&data["issue"], &url) => {}
                Ok(_) => {
                    return Err(ToolResult::failure(
                        format!("{identifier} doesn't show or list that file"),
                        ms(),
                    ))
                }
                Err(e) => {
                    return Err(ToolResult::from_report(
                        &e.wrap_err(format!("Failed to read {identifier}'s files")),
                        ms(),
                    ))
                }
            }
            match client.get_file(&url).await {
                Ok(bytes) => Ok((bytes, upload_type(&url).to_string())),
                Err(e) => {
                    warn!(error = %e, "A Linear upload wasn't read");
                    Err(ToolResult::from_report(
                        &e.wrap_err("Failed to read the Linear upload"),
                        ms(),
                    ))
                }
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

// ── linear.members_list ────────────────────────────────────────────────

pub struct LinearMembersListTool {
    clients: Arc<LiveInstances<LinearClient>>,
    default_workspace: String,
    prefix_map: Arc<HashMap<String, String>>,
}

impl LinearMembersListTool {
    pub fn new(
        clients: Arc<LiveInstances<LinearClient>>,
        default_workspace: String,
        prefix_map: Arc<HashMap<String, String>>,
    ) -> Self {
        Self {
            clients,
            default_workspace,
            prefix_map,
        }
    }
}

#[async_trait]
impl Tool for LinearMembersListTool {
    fn name(&self) -> &str {
        "linear.members_list"
    }

    fn description(&self) -> &str {
        "List all members in the workspace."
    }

    fn input_schema(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "limit": {
                    "type": "integer",
                    "description": "Maximum number of members (integer, default: 100, max: 250)",
                    "minimum": 1,
                    "maximum": 250
                },
                "email": {
                    "type": "string",
                    "description": "Only the members with exactly this email (any case)"
                },
                "name": {
                    "type": "string",
                    "description": "Only the members whose name or display name contains this (any case)"
                },
                "workspace": {
                    "type": "string",
                    "description": workspace_description(&self.clients, &self.default_workspace)
                }
            },
            "required": []
        })
    }

    async fn execute(&self, input: Value) -> Result<ToolResult> {
        let start = std::time::Instant::now();

        let client = match resolve_client(
            &self.clients,
            &self.default_workspace,
            &self.prefix_map,
            &input,
        ) {
            Ok(c) => c,
            Err(e) => {
                return Ok(ToolResult::failure(
                    format!("{e}"),
                    start.elapsed().as_millis() as u64,
                ))
            }
        };

        let limit = coerce_to_u64(&input["limit"]).unwrap_or(100).min(250);

        // An email or a name, when given, is a variable: never written into
        // the query.
        let given = |key: &str| {
            input[key]
                .as_str()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_string)
        };
        let filter = match (given("email"), given("name")) {
            (Some(email), _) => serde_json::json!({ "email": { "eqIgnoreCase": email } }),
            (None, Some(name)) => serde_json::json!({ "or": [
                { "name": { "containsIgnoreCase": name } },
                { "displayName": { "containsIgnoreCase": name } },
            ] }),
            (None, None) => Value::Null,
        };
        let query = r#"
            query($first: Int!, $filter: UserFilter) {
                users(first: $first, filter: $filter) {
                    nodes {
                        id
                        name
                        email
                        displayName
                        active
                        avatarUrl
                        url
                    }
                }
            }
        "#;
        let variables = serde_json::json!({ "first": limit, "filter": filter });
        let duration_ms = start.elapsed().as_millis() as u64;

        match client.query(query, variables).await {
            Ok(data) => {
                let members = data
                    .get("users")
                    .and_then(|u| u.get("nodes"))
                    .cloned()
                    .unwrap_or(serde_json::json!([]));
                let count = members.as_array().map(|a| a.len()).unwrap_or(0);
                info!(count, "Listed Linear members");
                Ok(ToolResult::success(
                    serde_json::json!({ "count": count, "members": members }),
                    duration_ms,
                ))
            }
            Err(e) => {
                warn!(error = %e, "Failed to list members");
                Ok(ToolResult::from_report(
                    &e.wrap_err("Failed to list members"),
                    duration_ms,
                ))
            }
        }
    }
}

// ── linear.issue_bulk_update ────────────────────────────────────────────────

pub struct LinearIssueBulkUpdateTool {
    clients: Arc<LiveInstances<LinearClient>>,
    default_workspace: String,
    prefix_map: Arc<HashMap<String, String>>,
}

impl LinearIssueBulkUpdateTool {
    pub fn new(
        clients: Arc<LiveInstances<LinearClient>>,
        default_workspace: String,
        prefix_map: Arc<HashMap<String, String>>,
    ) -> Self {
        Self {
            clients,
            default_workspace,
            prefix_map,
        }
    }
}

#[async_trait]
impl Tool for LinearIssueBulkUpdateTool {
    fn name(&self) -> &str {
        "linear.issue_bulk_update"
    }

    fn approval_view(&self, input: &serde_json::Value) -> Option<ApprovalView> {
        Some(ISSUE_BULK_UPDATE_VIEW.render(input))
    }

    fn description(&self) -> &str {
        "Bulk update multiple issues at once (state, priority, assignee, labels)."
    }

    fn input_schema(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "identifiers": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Array of issue identifier strings like ['DW-101', 'DW-102']"
                },
                "state_id": {
                    "type": "string",
                    "description": "New workflow state UUID string"
                },
                "priority": {
                    "type": "integer",
                    "description": "New priority (integer)",
                    "enum": [0, 1, 2, 3, 4]
                },
                "assignee_id": {
                    "type": "string",
                    "description": "New assignee user UUID string"
                },
                "label_ids": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "New label UUID strings (replaces existing)"
                },
                "workspace": {
                    "type": "string",
                    "description": workspace_description(&self.clients, &self.default_workspace)
                }
            },
            "required": ["identifiers"]
        })
    }

    async fn execute(&self, input: Value) -> Result<ToolResult> {
        let start = std::time::Instant::now();

        let client = match resolve_client(
            &self.clients,
            &self.default_workspace,
            &self.prefix_map,
            &input,
        ) {
            Ok(c) => c,
            Err(e) => {
                return Ok(ToolResult::failure(
                    format!("{e}"),
                    start.elapsed().as_millis() as u64,
                ))
            }
        };

        let identifiers = match input["identifiers"].as_array() {
            Some(arr) => arr
                .iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect::<Vec<_>>(),
            None => {
                return Ok(ToolResult::failure(
                    "Missing required 'identifiers' parameter (array of strings)",
                    start.elapsed().as_millis() as u64,
                ))
            }
        };

        if identifiers.is_empty() {
            return Ok(ToolResult::failure(
                "'identifiers' array must not be empty",
                start.elapsed().as_millis() as u64,
            ));
        }

        // Resolve identifiers to UUIDs by looking them up one by one
        // (Linear's issue(id:) accepts human-readable identifiers)
        let mut uuids = Vec::new();
        for ident in &identifiers {
            let get_query = r#"
                query($id: String!) {
                    issue(id: $id) {
                        id
                        identifier
                    }
                }
            "#;
            match client
                .query(get_query, serde_json::json!({ "id": ident }))
                .await
            {
                Ok(data) => {
                    if let Some(uuid) = data.get("issue").and_then(|i| i["id"].as_str()) {
                        uuids.push(uuid.to_string());
                    } else {
                        return Ok(ToolResult::failure(
                            format!("Issue '{}' not found", ident),
                            start.elapsed().as_millis() as u64,
                        ));
                    }
                }
                Err(e) => {
                    return Ok(ToolResult::from_report(
                        &e.wrap_err(format!("Failed to resolve issue '{}'", ident)),
                        start.elapsed().as_millis() as u64,
                    ));
                }
            }
        }

        // Build the update input
        let mut update_input = serde_json::Map::new();

        if let Some(state_id) = input["state_id"].as_str() {
            update_input.insert("stateId".to_string(), serde_json::json!(state_id));
        }
        if let Some(priority) = coerce_to_i64(&input["priority"]) {
            update_input.insert("priority".to_string(), serde_json::json!(priority));
        }
        if let Some(assignee_id) = input["assignee_id"].as_str() {
            if assignee_id.is_empty() {
                update_input.insert("assigneeId".to_string(), serde_json::json!(null));
            } else {
                update_input.insert("assigneeId".to_string(), serde_json::json!(assignee_id));
            }
        }
        if let Some(label_ids) = input["label_ids"].as_array() {
            update_input.insert("labelIds".to_string(), serde_json::json!(label_ids));
        }

        if update_input.is_empty() {
            return Ok(ToolResult::failure(
                "No fields to update. Provide at least one of: state_id, priority, assignee_id, label_ids",
                start.elapsed().as_millis() as u64,
            ));
        }

        let mutation = r#"
            mutation($ids: [UUID!]!, $input: IssueUpdateInput!) {
                issueBatchUpdate(ids: $ids, input: $input) {
                    success
                    issues {
                        id
                        identifier
                        title
                        state {
                            name
                        }
                        priority
                    }
                }
            }
        "#;

        let variables = serde_json::json!({
            "ids": uuids,
            "input": Value::Object(update_input)
        });

        let duration_ms = start.elapsed().as_millis() as u64;

        match client.mutate(mutation, variables).await {
            Ok(data) => {
                if let Some(result) = data.get("issueBatchUpdate") {
                    let success = result["success"].as_bool().unwrap_or(false);
                    if success {
                        let issues = result
                            .get("issues")
                            .cloned()
                            .unwrap_or(serde_json::json!([]));
                        let count = issues.as_array().map(|a| a.len()).unwrap_or(0);
                        info!(count, "Bulk updated Linear issues");
                        Ok(ToolResult::success(
                            serde_json::json!({ "success": true, "count": count, "issues": issues }),
                            duration_ms,
                        ))
                    } else {
                        Ok(ToolResult::failure("Bulk update failed", duration_ms))
                    }
                } else {
                    Ok(ToolResult::failure(
                        "Unexpected response format",
                        duration_ms,
                    ))
                }
            }
            Err(e) => {
                warn!(error = %e, "Failed to bulk update issues");
                Ok(ToolResult::from_report(
                    &e.wrap_err("Failed to bulk update issues"),
                    duration_ms,
                ))
            }
        }
    }
}

// ── linear.issue_link ────────────────────────────────────────────────

pub struct LinearIssueLinkTool {
    clients: Arc<LiveInstances<LinearClient>>,
    default_workspace: String,
    prefix_map: Arc<HashMap<String, String>>,
}

impl LinearIssueLinkTool {
    pub fn new(
        clients: Arc<LiveInstances<LinearClient>>,
        default_workspace: String,
        prefix_map: Arc<HashMap<String, String>>,
    ) -> Self {
        Self {
            clients,
            default_workspace,
            prefix_map,
        }
    }
}

#[async_trait]
impl Tool for LinearIssueLinkTool {
    fn name(&self) -> &str {
        "linear.issue_link"
    }

    fn approval_view(&self, input: &serde_json::Value) -> Option<ApprovalView> {
        Some(ISSUE_LINK_VIEW.render(input))
    }

    fn description(&self) -> &str {
        "Create a relation between two issues (blocks, blocked_by, related, duplicate)."
    }

    fn input_schema(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "identifier": {
                    "type": "string",
                    "description": "Source issue identifier string like 'DW-101'"
                },
                "related_identifier": {
                    "type": "string",
                    "description": "Target/related issue identifier string like 'DW-102'"
                },
                "type": {
                    "type": "string",
                    "description": "Relation type between the two issues",
                    "enum": ["blocks", "blocked_by", "related", "duplicate"]
                },
                "workspace": {
                    "type": "string",
                    "description": workspace_description(&self.clients, &self.default_workspace)
                }
            },
            "required": ["identifier", "related_identifier", "type"]
        })
    }

    async fn execute(&self, input: Value) -> Result<ToolResult> {
        let start = std::time::Instant::now();

        let client = match resolve_client(
            &self.clients,
            &self.default_workspace,
            &self.prefix_map,
            &input,
        ) {
            Ok(c) => c,
            Err(e) => {
                return Ok(ToolResult::failure(
                    format!("{e}"),
                    start.elapsed().as_millis() as u64,
                ))
            }
        };

        let identifier = match input["identifier"].as_str() {
            Some(id) => id,
            None => {
                return Ok(ToolResult::failure(
                    "Missing required 'identifier' parameter",
                    start.elapsed().as_millis() as u64,
                ))
            }
        };

        let related_identifier = match input["related_identifier"].as_str() {
            Some(id) => id,
            None => {
                return Ok(ToolResult::failure(
                    "Missing required 'related_identifier' parameter",
                    start.elapsed().as_millis() as u64,
                ))
            }
        };

        let relation_type =
            match input["type"].as_str() {
                Some(t) => t,
                None => return Ok(ToolResult::failure(
                    "Missing required 'type' parameter (blocks, blocked_by, related, duplicate)",
                    start.elapsed().as_millis() as u64,
                )),
            };

        // Resolve both identifiers to UUIDs
        let get_query = r#"
            query($id: String!) {
                issue(id: $id) {
                    id
                    identifier
                }
            }
        "#;

        let issue_uuid = match client
            .query(get_query, serde_json::json!({ "id": identifier }))
            .await
        {
            Ok(data) => match data.get("issue").and_then(|i| i["id"].as_str()) {
                Some(uuid) => uuid.to_string(),
                None => {
                    return Ok(ToolResult::failure(
                        format!("Issue '{}' not found", identifier),
                        start.elapsed().as_millis() as u64,
                    ))
                }
            },
            Err(e) => {
                return Ok(ToolResult::from_report(
                    &e.wrap_err(format!("Failed to resolve issue '{}'", identifier)),
                    start.elapsed().as_millis() as u64,
                ))
            }
        };

        let related_uuid = match client
            .query(get_query, serde_json::json!({ "id": related_identifier }))
            .await
        {
            Ok(data) => match data.get("issue").and_then(|i| i["id"].as_str()) {
                Some(uuid) => uuid.to_string(),
                None => {
                    return Ok(ToolResult::failure(
                        format!("Issue '{}' not found", related_identifier),
                        start.elapsed().as_millis() as u64,
                    ))
                }
            },
            Err(e) => {
                return Ok(ToolResult::from_report(
                    &e.wrap_err(format!("Failed to resolve issue '{}'", related_identifier)),
                    start.elapsed().as_millis() as u64,
                ))
            }
        };

        // Map type string to Linear enum and determine issue/related ordering.
        // For "blocked_by", we swap issue and related so the Linear "blocks" relation is correct.
        let (linear_type, final_issue_id, final_related_id) = match relation_type {
            "blocks" => ("blocks", issue_uuid.as_str(), related_uuid.as_str()),
            "blocked_by" => ("blocks", related_uuid.as_str(), issue_uuid.as_str()),
            "related" => ("related", issue_uuid.as_str(), related_uuid.as_str()),
            "duplicate" => ("duplicate", issue_uuid.as_str(), related_uuid.as_str()),
            other => {
                return Ok(ToolResult::failure(
                    format!(
                        "Invalid relation type: '{}'. Must be one of: blocks, blocked_by, related, duplicate",
                        other
                    ),
                    start.elapsed().as_millis() as u64,
                ))
            }
        };

        let mutation = r#"
            mutation($input: IssueRelationCreateInput!) {
                issueRelationCreate(input: $input) {
                    success
                    issueRelation {
                        id
                        type
                        issue {
                            id
                            identifier
                            title
                        }
                        relatedIssue {
                            id
                            identifier
                            title
                        }
                    }
                }
            }
        "#;

        let variables = serde_json::json!({
            "input": {
                "issueId": final_issue_id,
                "relatedIssueId": final_related_id,
                "type": linear_type
            }
        });

        let duration_ms = start.elapsed().as_millis() as u64;

        match client.mutate(mutation, variables).await {
            Ok(data) => {
                if let Some(result) = data.get("issueRelationCreate") {
                    let success = result["success"].as_bool().unwrap_or(false);
                    if success {
                        let relation = result
                            .get("issueRelation")
                            .cloned()
                            .unwrap_or(serde_json::json!(null));
                        info!(
                            identifier,
                            related_identifier, relation_type, "Created issue relation"
                        );
                        Ok(ToolResult::success(
                            serde_json::json!({ "success": true, "relation": relation }),
                            duration_ms,
                        ))
                    } else {
                        Ok(ToolResult::failure(
                            "Failed to create issue relation",
                            duration_ms,
                        ))
                    }
                } else {
                    Ok(ToolResult::failure(
                        "Unexpected response format",
                        duration_ms,
                    ))
                }
            }
            Err(e) => {
                warn!(error = %e, identifier, related_identifier, "Failed to create issue relation");
                Ok(ToolResult::from_report(
                    &e.wrap_err("Failed to create issue relation"),
                    duration_ms,
                ))
            }
        }
    }
}

// ── linear.document_get ────────────────────────────────────────────────

pub struct LinearDocumentGetTool {
    clients: Arc<LiveInstances<LinearClient>>,
    default_workspace: String,
    prefix_map: Arc<HashMap<String, String>>,
}

impl LinearDocumentGetTool {
    pub fn new(
        clients: Arc<LiveInstances<LinearClient>>,
        default_workspace: String,
        prefix_map: Arc<HashMap<String, String>>,
    ) -> Self {
        Self {
            clients,
            default_workspace,
            prefix_map,
        }
    }
}

/// Extract a document ID from a Linear URL or return the input as-is.
/// Linear document URLs end with `/<title>-<uuid>` so we take the last path segment.
fn extract_document_id(input: &str) -> &str {
    if input.starts_with("http") {
        input
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .unwrap_or(input)
    } else {
        input
    }
}

#[async_trait]
impl Tool for LinearDocumentGetTool {
    fn name(&self) -> &str {
        "linear.document_get"
    }

    fn description(&self) -> &str {
        "Get a specific Linear document by its UUID or URL."
    }

    fn input_schema(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "id": {
                    "type": "string",
                    "description": "Document UUID or Linear document URL"
                },
                "workspace": {
                    "type": "string",
                    "description": workspace_description(&self.clients, &self.default_workspace)
                }
            },
            "required": ["id"]
        })
    }

    async fn execute(&self, input: Value) -> Result<ToolResult> {
        let start = std::time::Instant::now();

        let client = match resolve_client(
            &self.clients,
            &self.default_workspace,
            &self.prefix_map,
            &input,
        ) {
            Ok(c) => c,
            Err(e) => {
                return Ok(ToolResult::failure(
                    format!("{e}"),
                    start.elapsed().as_millis() as u64,
                ))
            }
        };

        let raw_id = match input["id"].as_str() {
            Some(id) => id,
            None => {
                return Ok(ToolResult::failure(
                    "Missing required 'id' parameter",
                    start.elapsed().as_millis() as u64,
                ))
            }
        };

        let doc_id = extract_document_id(raw_id);

        let query = r#"
            query($id: String!) {
                document(id: $id) {
                    id
                    title
                    content
                    icon
                    color
                    project {
                        id
                        name
                    }
                    creator {
                        id
                        name
                        email
                    }
                    updatedBy {
                        id
                        name
                    }
                    createdAt
                    updatedAt
                    url
                }
            }
        "#;

        let variables = serde_json::json!({ "id": doc_id });
        let duration_ms = start.elapsed().as_millis() as u64;

        match client.query(query, variables).await {
            Ok(data) => {
                if let Some(doc) = data.get("document") {
                    if doc.is_null() {
                        return Ok(ToolResult::failure(
                            format!("Document '{}' not found", doc_id),
                            duration_ms,
                        ));
                    }
                    info!(doc_id, "Retrieved Linear document");
                    let mut wrapped = doc.clone();
                    if let Some(obj) = wrapped.as_object_mut() {
                        if let Some(content) = obj.get("content").and_then(|c| c.as_str()) {
                            if !content.is_empty() {
                                let w = wrap_external_content(content, "Linear document content")
                                    .wrapped_content;
                                obj.insert("content".to_string(), Value::String(w));
                            }
                        }
                    }
                    Ok(ToolResult::success(
                        serde_json::json!({ "document": wrapped }),
                        duration_ms,
                    ))
                } else {
                    Ok(ToolResult::failure(
                        format!("Document '{}' not found", doc_id),
                        duration_ms,
                    ))
                }
            }
            Err(e) => {
                warn!(error = %e, doc_id, "Failed to get document");
                Ok(ToolResult::from_report(
                    &e.wrap_err("Failed to get document"),
                    duration_ms,
                ))
            }
        }
    }
}

// ── linear.document_list ────────────────────────────────────────────────

pub struct LinearDocumentListTool {
    clients: Arc<LiveInstances<LinearClient>>,
    default_workspace: String,
    prefix_map: Arc<HashMap<String, String>>,
}

impl LinearDocumentListTool {
    pub fn new(
        clients: Arc<LiveInstances<LinearClient>>,
        default_workspace: String,
        prefix_map: Arc<HashMap<String, String>>,
    ) -> Self {
        Self {
            clients,
            default_workspace,
            prefix_map,
        }
    }
}

#[async_trait]
impl Tool for LinearDocumentListTool {
    fn name(&self) -> &str {
        "linear.document_list"
    }

    fn description(&self) -> &str {
        "List documents, optionally filtered by project."
    }

    fn input_schema(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "project_id": {
                    "type": "string",
                    "description": "Filter documents by project UUID string"
                },
                "limit": {
                    "type": "integer",
                    "description": "Maximum number of documents to return (integer, default: 50, max: 100)",
                    "minimum": 1,
                    "maximum": 100
                },
                "workspace": {
                    "type": "string",
                    "description": workspace_description(&self.clients, &self.default_workspace)
                }
            },
            "required": []
        })
    }

    async fn execute(&self, input: Value) -> Result<ToolResult> {
        let start = std::time::Instant::now();

        let client = match resolve_client(
            &self.clients,
            &self.default_workspace,
            &self.prefix_map,
            &input,
        ) {
            Ok(c) => c,
            Err(e) => {
                return Ok(ToolResult::failure(
                    format!("{e}"),
                    start.elapsed().as_millis() as u64,
                ))
            }
        };

        let limit = coerce_to_u64(&input["limit"]).unwrap_or(50).min(100);

        let filter_clause = if let Some(project_id) = input["project_id"].as_str() {
            format!(
                r#"filter: {{ project: {{ id: {{ eq: "{}" }} }} }}"#,
                project_id
            )
        } else {
            String::new()
        };

        let query = format!(
            r#"
            query {{
                documents(first: {limit}, {filter_clause}) {{
                    nodes {{
                        id
                        title
                        icon
                        color
                        project {{
                            id
                            name
                        }}
                        creator {{
                            id
                            name
                        }}
                        createdAt
                        updatedAt
                        url
                    }}
                }}
            }}
            "#
        );

        let duration_ms = start.elapsed().as_millis() as u64;

        match client.query(&query, serde_json::json!({})).await {
            Ok(data) => {
                let documents = data
                    .get("documents")
                    .and_then(|d| d.get("nodes"))
                    .cloned()
                    .unwrap_or(serde_json::json!([]));
                let count = documents.as_array().map(|a| a.len()).unwrap_or(0);
                info!(count, "Listed Linear documents");
                Ok(ToolResult::success(
                    serde_json::json!({ "count": count, "documents": documents }),
                    duration_ms,
                ))
            }
            Err(e) => {
                warn!(error = %e, "Failed to list documents");
                Ok(ToolResult::from_report(
                    &e.wrap_err("Failed to list documents"),
                    duration_ms,
                ))
            }
        }
    }
}

// ── linear.document_create ────────────────────────────────────────────────

pub struct LinearDocumentCreateTool {
    clients: Arc<LiveInstances<LinearClient>>,
    default_workspace: String,
    prefix_map: Arc<HashMap<String, String>>,
}

impl LinearDocumentCreateTool {
    pub fn new(
        clients: Arc<LiveInstances<LinearClient>>,
        default_workspace: String,
        prefix_map: Arc<HashMap<String, String>>,
    ) -> Self {
        Self {
            clients,
            default_workspace,
            prefix_map,
        }
    }
}

#[async_trait]
impl Tool for LinearDocumentCreateTool {
    fn name(&self) -> &str {
        "linear.document_create"
    }

    fn approval_view(&self, input: &serde_json::Value) -> Option<ApprovalView> {
        Some(DOCUMENT_CREATE_VIEW.render(input))
    }

    fn description(&self) -> &str {
        "Create a new Linear document."
    }

    fn input_schema(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "title": {
                    "type": "string",
                    "description": "Document title"
                },
                "content": {
                    "type": "string",
                    "description": "Document content in Markdown format"
                },
                "project_id": {
                    "type": "string",
                    "description": "Project UUID string to associate the document with"
                },
                "icon": {
                    "type": "string",
                    "description": "Document icon emoji or identifier"
                },
                "color": {
                    "type": "string",
                    "description": "Document color (hex code)"
                },
                "workspace": {
                    "type": "string",
                    "description": workspace_description(&self.clients, &self.default_workspace)
                }
            },
            "required": ["title"]
        })
    }

    async fn execute(&self, input: Value) -> Result<ToolResult> {
        let start = std::time::Instant::now();

        let client = match resolve_client(
            &self.clients,
            &self.default_workspace,
            &self.prefix_map,
            &input,
        ) {
            Ok(c) => c,
            Err(e) => {
                return Ok(ToolResult::failure(
                    format!("{e}"),
                    start.elapsed().as_millis() as u64,
                ))
            }
        };

        let title = match input["title"].as_str() {
            Some(t) => t,
            None => {
                return Ok(ToolResult::failure(
                    "Missing required 'title' parameter",
                    start.elapsed().as_millis() as u64,
                ))
            }
        };

        let mut doc_input = serde_json::json!({ "title": title });

        if let Some(content) = input["content"].as_str() {
            doc_input["content"] = serde_json::json!(content);
        }
        if let Some(project_id) = input["project_id"].as_str() {
            doc_input["projectId"] = serde_json::json!(project_id);
        }
        if let Some(icon) = input["icon"].as_str() {
            doc_input["icon"] = serde_json::json!(icon);
        }
        if let Some(color) = input["color"].as_str() {
            doc_input["color"] = serde_json::json!(color);
        }

        let mutation = r#"
            mutation($input: DocumentCreateInput!) {
                documentCreate(input: $input) {
                    success
                    document {
                        id
                        title
                        url
                        project {
                            id
                            name
                        }
                        createdAt
                    }
                }
            }
        "#;

        let variables = serde_json::json!({ "input": doc_input });
        let duration_ms = start.elapsed().as_millis() as u64;

        match client.mutate(mutation, variables).await {
            Ok(data) => {
                if let Some(result) = data.get("documentCreate") {
                    let success = result["success"].as_bool().unwrap_or(false);
                    if success {
                        let doc = result
                            .get("document")
                            .cloned()
                            .unwrap_or(serde_json::json!(null));
                        info!(title, "Created Linear document");
                        Ok(ToolResult::success(
                            serde_json::json!({ "success": true, "document": doc }),
                            duration_ms,
                        ))
                    } else {
                        Ok(ToolResult::failure(
                            "Failed to create document",
                            duration_ms,
                        ))
                    }
                } else {
                    Ok(ToolResult::failure(
                        "Unexpected response format",
                        duration_ms,
                    ))
                }
            }
            Err(e) => {
                warn!(error = %e, title, "Failed to create document");
                Ok(ToolResult::from_report(
                    &e.wrap_err("Failed to create document"),
                    duration_ms,
                ))
            }
        }
    }
}

// ── linear.document_update ────────────────────────────────────────────────

pub struct LinearDocumentUpdateTool {
    clients: Arc<LiveInstances<LinearClient>>,
    default_workspace: String,
    prefix_map: Arc<HashMap<String, String>>,
}

impl LinearDocumentUpdateTool {
    pub fn new(
        clients: Arc<LiveInstances<LinearClient>>,
        default_workspace: String,
        prefix_map: Arc<HashMap<String, String>>,
    ) -> Self {
        Self {
            clients,
            default_workspace,
            prefix_map,
        }
    }
}

#[async_trait]
impl Tool for LinearDocumentUpdateTool {
    fn name(&self) -> &str {
        "linear.document_update"
    }

    fn approval_view(&self, input: &serde_json::Value) -> Option<ApprovalView> {
        Some(DOCUMENT_UPDATE_VIEW.render(input))
    }

    fn description(&self) -> &str {
        "Update an existing Linear document."
    }

    fn input_schema(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "id": {
                    "type": "string",
                    "description": "Document UUID to update"
                },
                "title": {
                    "type": "string",
                    "description": "New document title"
                },
                "content": {
                    "type": "string",
                    "description": "New document content in Markdown format"
                },
                "icon": {
                    "type": "string",
                    "description": "New document icon emoji or identifier"
                },
                "color": {
                    "type": "string",
                    "description": "New document color (hex code)"
                },
                "workspace": {
                    "type": "string",
                    "description": workspace_description(&self.clients, &self.default_workspace)
                }
            },
            "required": ["id"]
        })
    }

    async fn execute(&self, input: Value) -> Result<ToolResult> {
        let start = std::time::Instant::now();

        let client = match resolve_client(
            &self.clients,
            &self.default_workspace,
            &self.prefix_map,
            &input,
        ) {
            Ok(c) => c,
            Err(e) => {
                return Ok(ToolResult::failure(
                    format!("{e}"),
                    start.elapsed().as_millis() as u64,
                ))
            }
        };

        let doc_id = match input["id"].as_str() {
            Some(id) => id,
            None => {
                return Ok(ToolResult::failure(
                    "Missing required 'id' parameter",
                    start.elapsed().as_millis() as u64,
                ))
            }
        };

        let mut update_input = serde_json::Map::new();

        if let Some(title) = input["title"].as_str() {
            update_input.insert("title".to_string(), serde_json::json!(title));
        }
        if let Some(content) = input["content"].as_str() {
            update_input.insert("content".to_string(), serde_json::json!(content));
        }
        if let Some(icon) = input["icon"].as_str() {
            update_input.insert("icon".to_string(), serde_json::json!(icon));
        }
        if let Some(color) = input["color"].as_str() {
            update_input.insert("color".to_string(), serde_json::json!(color));
        }

        if update_input.is_empty() {
            return Ok(ToolResult::failure(
                "No fields to update. Provide at least one of: title, content, icon, color",
                start.elapsed().as_millis() as u64,
            ));
        }

        let mutation = r#"
            mutation($id: String!, $input: DocumentUpdateInput!) {
                documentUpdate(id: $id, input: $input) {
                    success
                    document {
                        id
                        title
                        url
                        updatedAt
                    }
                }
            }
        "#;

        let variables = serde_json::json!({
            "id": doc_id,
            "input": Value::Object(update_input)
        });

        let duration_ms = start.elapsed().as_millis() as u64;

        match client.mutate(mutation, variables).await {
            Ok(data) => {
                if let Some(result) = data.get("documentUpdate") {
                    let success = result["success"].as_bool().unwrap_or(false);
                    if success {
                        let doc = result
                            .get("document")
                            .cloned()
                            .unwrap_or(serde_json::json!(null));
                        info!(doc_id, "Updated Linear document");
                        Ok(ToolResult::success(
                            serde_json::json!({ "success": true, "document": doc }),
                            duration_ms,
                        ))
                    } else {
                        Ok(ToolResult::failure(
                            "Failed to update document",
                            duration_ms,
                        ))
                    }
                } else {
                    Ok(ToolResult::failure(
                        "Unexpected response format",
                        duration_ms,
                    ))
                }
            }
            Err(e) => {
                warn!(error = %e, doc_id, "Failed to update document");
                Ok(ToolResult::from_report(
                    &e.wrap_err("Failed to update document"),
                    duration_ms,
                ))
            }
        }
    }
}

// ── linear.document_delete ────────────────────────────────────────────────

pub struct LinearDocumentDeleteTool {
    clients: Arc<LiveInstances<LinearClient>>,
    default_workspace: String,
    prefix_map: Arc<HashMap<String, String>>,
}

impl LinearDocumentDeleteTool {
    pub fn new(
        clients: Arc<LiveInstances<LinearClient>>,
        default_workspace: String,
        prefix_map: Arc<HashMap<String, String>>,
    ) -> Self {
        Self {
            clients,
            default_workspace,
            prefix_map,
        }
    }
}

#[async_trait]
impl Tool for LinearDocumentDeleteTool {
    fn name(&self) -> &str {
        "linear.document_delete"
    }

    fn approval_view(&self, input: &serde_json::Value) -> Option<ApprovalView> {
        Some(DOCUMENT_DELETE_VIEW.render(input))
    }

    fn description(&self) -> &str {
        "Delete a Linear document by its UUID."
    }

    fn input_schema(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "id": {
                    "type": "string",
                    "description": "Document UUID to delete"
                },
                "workspace": {
                    "type": "string",
                    "description": workspace_description(&self.clients, &self.default_workspace)
                }
            },
            "required": ["id"]
        })
    }

    async fn execute(&self, input: Value) -> Result<ToolResult> {
        let start = std::time::Instant::now();

        let client = match resolve_client(
            &self.clients,
            &self.default_workspace,
            &self.prefix_map,
            &input,
        ) {
            Ok(c) => c,
            Err(e) => {
                return Ok(ToolResult::failure(
                    format!("{e}"),
                    start.elapsed().as_millis() as u64,
                ))
            }
        };

        let doc_id = match input["id"].as_str() {
            Some(id) => id,
            None => {
                return Ok(ToolResult::failure(
                    "Missing required 'id' parameter",
                    start.elapsed().as_millis() as u64,
                ))
            }
        };

        let mutation = r#"
            mutation($id: String!) {
                documentDelete(id: $id) {
                    success
                }
            }
        "#;

        let variables = serde_json::json!({ "id": doc_id });
        let duration_ms = start.elapsed().as_millis() as u64;

        match client.mutate(mutation, variables).await {
            Ok(data) => {
                if let Some(result) = data.get("documentDelete") {
                    let success = result["success"].as_bool().unwrap_or(false);
                    if success {
                        info!(doc_id, "Deleted Linear document");
                        Ok(ToolResult::success(
                            serde_json::json!({ "success": true, "id": doc_id }),
                            duration_ms,
                        ))
                    } else {
                        Ok(ToolResult::failure(
                            "Failed to delete document",
                            duration_ms,
                        ))
                    }
                } else {
                    Ok(ToolResult::failure(
                        "Unexpected response format",
                        duration_ms,
                    ))
                }
            }
            Err(e) => {
                warn!(error = %e, doc_id, "Failed to delete document");
                Ok(ToolResult::from_report(
                    &e.wrap_err("Failed to delete document"),
                    duration_ms,
                ))
            }
        }
    }
}

// ── linear.document_search ────────────────────────────────────────────────

pub struct LinearDocumentSearchTool {
    clients: Arc<LiveInstances<LinearClient>>,
    default_workspace: String,
    prefix_map: Arc<HashMap<String, String>>,
}

impl LinearDocumentSearchTool {
    pub fn new(
        clients: Arc<LiveInstances<LinearClient>>,
        default_workspace: String,
        prefix_map: Arc<HashMap<String, String>>,
    ) -> Self {
        Self {
            clients,
            default_workspace,
            prefix_map,
        }
    }
}

#[async_trait]
impl Tool for LinearDocumentSearchTool {
    fn name(&self) -> &str {
        "linear.document_search"
    }

    fn description(&self) -> &str {
        "Search Linear documents by title."
    }

    fn input_schema(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "Search query to match against document titles"
                },
                "project_id": {
                    "type": "string",
                    "description": "Optional project UUID string to narrow search scope"
                },
                "limit": {
                    "type": "integer",
                    "description": "Maximum number of results (integer, default: 25, max: 100)",
                    "minimum": 1,
                    "maximum": 100
                },
                "workspace": {
                    "type": "string",
                    "description": workspace_description(&self.clients, &self.default_workspace)
                }
            },
            "required": ["query"]
        })
    }

    async fn execute(&self, input: Value) -> Result<ToolResult> {
        let start = std::time::Instant::now();

        let client = match resolve_client(
            &self.clients,
            &self.default_workspace,
            &self.prefix_map,
            &input,
        ) {
            Ok(c) => c,
            Err(e) => {
                return Ok(ToolResult::failure(
                    format!("{e}"),
                    start.elapsed().as_millis() as u64,
                ))
            }
        };

        let search_query = match input["query"].as_str() {
            Some(q) => q,
            None => {
                return Ok(ToolResult::failure(
                    "Missing required 'query' parameter",
                    start.elapsed().as_millis() as u64,
                ))
            }
        };

        let limit = coerce_to_u64(&input["limit"]).unwrap_or(25).min(100);

        let mut filter_parts = vec![format!(
            r#"title: {{ containsIgnoreCase: "{}" }}"#,
            search_query.replace('"', r#"\""#)
        )];

        if let Some(project_id) = input["project_id"].as_str() {
            filter_parts.push(format!(r#"project: {{ id: {{ eq: "{}" }} }}"#, project_id));
        }

        let filter_clause = format!("filter: {{ {} }}", filter_parts.join(", "));

        let query = format!(
            r#"
            query {{
                documents(first: {limit}, {filter_clause}) {{
                    nodes {{
                        id
                        title
                        icon
                        color
                        project {{
                            id
                            name
                        }}
                        creator {{
                            id
                            name
                        }}
                        createdAt
                        updatedAt
                        url
                    }}
                }}
            }}
            "#
        );

        let duration_ms = start.elapsed().as_millis() as u64;

        match client.query(&query, serde_json::json!({})).await {
            Ok(data) => {
                let documents = data
                    .get("documents")
                    .and_then(|d| d.get("nodes"))
                    .cloned()
                    .unwrap_or(serde_json::json!([]));
                let count = documents.as_array().map(|a| a.len()).unwrap_or(0);
                info!(query = %search_query, count, "Searched Linear documents");
                Ok(ToolResult::success(
                    serde_json::json!({ "query": search_query, "count": count, "documents": documents }),
                    duration_ms,
                ))
            }
            Err(e) => {
                warn!(error = %e, query = %search_query, "Failed to search documents");
                Ok(ToolResult::from_report(
                    &e.wrap_err("Failed to search documents"),
                    duration_ms,
                ))
            }
        }
    }
}

// ── linear.issue_history ─────────────────────────────────────────────────

pub struct LinearIssueHistoryTool {
    clients: Arc<LiveInstances<LinearClient>>,
    default_workspace: String,
    prefix_map: Arc<HashMap<String, String>>,
}

impl LinearIssueHistoryTool {
    pub fn new(
        clients: Arc<LiveInstances<LinearClient>>,
        default_workspace: String,
        prefix_map: Arc<HashMap<String, String>>,
    ) -> Self {
        Self {
            clients,
            default_workspace,
            prefix_map,
        }
    }
}

/// An issue's history entries as `linear.issue_history` answers them:
/// each once, oldest first, held to the newest `limit`, with the words someone wrote
/// (titles, an attachment's title) wrapped.
fn history_entries(nodes: &Value, limit: usize) -> Vec<Value> {
    let mut seen = std::collections::HashSet::new();
    // Each once, whichever end of the history it came from.
    let mut nodes: Vec<Value> = nodes
        .as_array()
        .into_iter()
        .flatten()
        .filter(|n| {
            n["id"]
                .as_str()
                .is_none_or(|id| seen.insert(id.to_string()))
        })
        .cloned()
        .collect();
    // Linear's order isn't promised: by when, oldest first.
    nodes.sort_by(|a, b| {
        a["createdAt"]
            .as_str()
            .unwrap_or_default()
            .cmp(b["createdAt"].as_str().unwrap_or_default())
    });
    let from = nodes.len().saturating_sub(limit);
    nodes
        .drain(from..)
        .map(|mut n| {
            for k in ["fromTitle", "toTitle"] {
                if let Some(t) = n[k].as_str().filter(|t| !t.is_empty()) {
                    n[k] = Value::String(
                        wrap_external_content(t, "Linear issue title").wrapped_content,
                    );
                }
            }
            if let Some(t) = n["attachment"]["title"].as_str().filter(|t| !t.is_empty()) {
                n["attachment"]["title"] = Value::String(
                    wrap_external_content(t, "Linear attachment title").wrapped_content,
                );
            }
            n
        })
        .collect()
}

#[async_trait]
impl Tool for LinearIssueHistoryTool {
    fn name(&self) -> &str {
        "linear.issue_history"
    }

    fn description(&self) -> &str {
        "What happened to an issue: its changes of state, assignee, priority, estimate, cycle, parent, labels and links, by whom, oldest first."
    }

    fn input_schema(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "identifier": {
                    "type": "string",
                    "description": "Issue identifier string like 'DW-107'"
                },
                "limit": {
                    "type": "integer",
                    "description": "Most entries, the newest (integer, default: 50, max: 100)",
                    "minimum": 1,
                    "maximum": 100
                },
                "workspace": {
                    "type": "string",
                    "description": workspace_description(&self.clients, &self.default_workspace)
                }
            },
            "required": ["identifier"]
        })
    }

    async fn execute(&self, input: Value) -> Result<ToolResult> {
        let start = std::time::Instant::now();

        let client = match resolve_client(
            &self.clients,
            &self.default_workspace,
            &self.prefix_map,
            &input,
        ) {
            Ok(c) => c,
            Err(e) => {
                return Ok(ToolResult::failure(
                    format!("{e}"),
                    start.elapsed().as_millis() as u64,
                ))
            }
        };

        let Some(identifier) = input["identifier"].as_str() else {
            return Ok(ToolResult::failure(
                "Missing required 'identifier' parameter",
                start.elapsed().as_millis() as u64,
            ));
        };

        let limit = coerce_to_u64(&input["limit"]).unwrap_or(50).clamp(1, 100);

        // Linear doesn't say which way it orders a history, so both ends
        // are asked for, as many as it gives at once, and the newest
        // `limit` of them kept here.
        let query = r#"
            query($id: String!, $n: Int) {
                issue(id: $id) {
                    id
                    identifier
                    createdAt
                    creator {
                        id
                        name
                    }
                    head: history(first: $n) {
                        nodes {
                            ...Change
                        }
                    }
                    tail: history(last: $n) {
                        nodes {
                            ...Change
                        }
                    }
                }
            }
            fragment Change on IssueHistory {
                id
                createdAt
                actor {
                    id
                    name
                }
                botActor {
                    name
                    type
                }
                fromState {
                    name
                    type
                }
                toState {
                    name
                    type
                }
                fromAssignee {
                    id
                    name
                }
                toAssignee {
                    id
                    name
                }
                fromPriority
                toPriority
                fromEstimate
                toEstimate
                fromCycle {
                    number
                    name
                }
                toCycle {
                    number
                    name
                }
                fromParent {
                    identifier
                }
                toParent {
                    identifier
                }
                fromProject {
                    name
                }
                toProject {
                    name
                }
                fromTitle
                toTitle
                fromDueDate
                toDueDate
                addedLabels {
                    name
                }
                removedLabels {
                    name
                }
                relationChanges {
                    identifier
                    type
                }
                attachment {
                    title
                    url
                    sourceType
                }
                updatedDescription
            }
        "#;

        let variables = serde_json::json!({ "id": identifier, "n": limit });
        let duration_ms = start.elapsed().as_millis() as u64;

        match client.query(query, variables).await {
            Ok(data) => {
                let issue = &data["issue"];
                if !issue.is_object() {
                    return Ok(ToolResult::failure(
                        format!("Issue '{identifier}' not found"),
                        duration_ms,
                    ));
                }
                let both: Vec<Value> = ["head", "tail"]
                    .iter()
                    .flat_map(|end| issue[*end]["nodes"].as_array().cloned().unwrap_or_default())
                    .collect();
                let history = history_entries(&Value::Array(both), limit as usize);
                info!(identifier, count = history.len(), "Read an issue's history");
                Ok(ToolResult::success(
                    serde_json::json!({
                        "identifier": identifier,
                        "created_at": issue["createdAt"],
                        "creator": issue["creator"],
                        "count": history.len(),
                        "history": history,
                    }),
                    duration_ms,
                ))
            }
            Err(e) => {
                warn!(error = %e, identifier, "Failed to read an issue's history");
                Ok(ToolResult::from_report(
                    &e.wrap_err("Failed to read the issue's history"),
                    duration_ms,
                ))
            }
        }
    }
}

// ── linear.issue_children ────────────────────────────────────────────────

pub struct LinearIssueChildrenTool {
    clients: Arc<LiveInstances<LinearClient>>,
    default_workspace: String,
    prefix_map: Arc<HashMap<String, String>>,
}

impl LinearIssueChildrenTool {
    pub fn new(
        clients: Arc<LiveInstances<LinearClient>>,
        default_workspace: String,
        prefix_map: Arc<HashMap<String, String>>,
    ) -> Self {
        Self {
            clients,
            default_workspace,
            prefix_map,
        }
    }
}

#[async_trait]
impl Tool for LinearIssueChildrenTool {
    fn name(&self) -> &str {
        "linear.issue_children"
    }

    fn description(&self) -> &str {
        "List child (sub) issues of a parent issue."
    }

    fn input_schema(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "identifier": {
                    "type": "string",
                    "description": "Parent issue identifier string like 'DW-107'"
                },
                "limit": {
                    "type": "integer",
                    "description": "Maximum number of children (integer, default: 50, max: 100)",
                    "minimum": 1,
                    "maximum": 100
                },
                "workspace": {
                    "type": "string",
                    "description": workspace_description(&self.clients, &self.default_workspace)
                }
            },
            "required": ["identifier"]
        })
    }

    async fn execute(&self, input: Value) -> Result<ToolResult> {
        let start = std::time::Instant::now();

        let client = match resolve_client(
            &self.clients,
            &self.default_workspace,
            &self.prefix_map,
            &input,
        ) {
            Ok(c) => c,
            Err(e) => {
                return Ok(ToolResult::failure(
                    format!("{e}"),
                    start.elapsed().as_millis() as u64,
                ))
            }
        };

        let identifier = match input["identifier"].as_str() {
            Some(id) => id,
            None => {
                return Ok(ToolResult::failure(
                    "Missing required 'identifier' parameter",
                    start.elapsed().as_millis() as u64,
                ))
            }
        };

        let limit = coerce_to_u64(&input["limit"]).unwrap_or(50).min(100);

        let query = r#"
            query($id: String!, $first: Int) {
                issue(id: $id) {
                    id
                    identifier
                    title
                    children(first: $first) {
                        nodes {
                            id
                            identifier
                            title
                            description
                            state {
                                name
                            }
                            priority
                            assignee {
                                id
                                name
                            }
                            project {
                                id
                                name
                            }
                            createdAt
                            updatedAt
                        }
                    }
                }
            }
        "#;

        let variables = serde_json::json!({
            "id": identifier,
            "first": limit
        });

        let duration_ms = start.elapsed().as_millis() as u64;

        match client.query(query, variables).await {
            Ok(data) => {
                if let Some(issue) = data.get("issue") {
                    if issue.is_null() {
                        return Ok(ToolResult::failure(
                            format!("Issue '{}' not found", identifier),
                            duration_ms,
                        ));
                    }
                    let children = issue
                        .get("children")
                        .and_then(|c| c.get("nodes"))
                        .cloned()
                        .unwrap_or(serde_json::json!([]));
                    let count = children.as_array().map(|a| a.len()).unwrap_or(0);
                    // Wrap description fields in child issues
                    let wrapped_children: Vec<Value> = children
                        .as_array()
                        .map(|arr| {
                            arr.iter()
                                .map(|c| wrap_description_field(c, "Linear issue description"))
                                .collect()
                        })
                        .unwrap_or_default();
                    info!(identifier, count, "Listed children for issue");
                    Ok(ToolResult::success(
                        serde_json::json!({
                            "identifier": identifier,
                            "parent_title": issue["title"].as_str().unwrap_or(""),
                            "count": count,
                            "children": wrapped_children
                        }),
                        duration_ms,
                    ))
                } else {
                    Ok(ToolResult::failure(
                        format!("Issue '{}' not found", identifier),
                        duration_ms,
                    ))
                }
            }
            Err(e) => {
                warn!(error = %e, identifier, "Failed to list children");
                Ok(ToolResult::from_report(
                    &e.wrap_err("Failed to list children"),
                    duration_ms,
                ))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    /// An issue's history comes back oldest first, held to the newest, and
    /// what someone wrote in it is wrapped.
    #[test]
    fn history_entries_are_oldest_first_held_and_wrapped() {
        let nodes = serde_json::json!([
            { "id": "h3", "createdAt": "2026-11-10T09:03:00.000Z", "toTitle": "New title", "fromTitle": "" },
            { "id": "h1", "createdAt": "2026-11-10T09:01:00.000Z", "toState": { "name": "Done" } },
            { "id": "h3", "createdAt": "2026-11-10T09:03:00.000Z", "toTitle": "New title", "fromTitle": "" },
            { "id": "h2", "createdAt": "2026-11-10T09:02:00.000Z",
              "attachment": { "title": "Fix the login", "url": "https://github.com/acme/web/pull/7", "sourceType": "github" } },
        ]);
        let got = super::history_entries(&nodes, 2);
        let ids: Vec<&str> = got.iter().filter_map(|n| n["id"].as_str()).collect();
        assert_eq!(ids, ["h2", "h3"], "each once, from either end");
        assert!(got[0]["attachment"]["title"]
            .as_str()
            .unwrap()
            .contains("EXTERNAL_UNTRUSTED_CONTENT"));
        assert!(got[1]["toTitle"]
            .as_str()
            .unwrap()
            .contains("EXTERNAL_UNTRUSTED_CONTENT"));
        assert_eq!(got[1]["fromTitle"], "", "nothing to wrap stays as it is");
        assert!(super::history_entries(&serde_json::Value::Null, 50).is_empty());
    }

    #[test]
    fn an_attachment_s_metadata_keeps_only_what_desk_reads() {
        let mut issue = serde_json::json!({ "attachments": { "nodes": [
            { "url": "https://github.com/acme/app/pull/7", "metadata": {
                "status": "open", "number": 7, "draft": false,
                "userLogin": "ada", "repoLogin": "acme", "repoName": "app",
                "updatedAt": "2026-11-10T09:00:00.000Z",
                "title": "a title the integration wrote", "branch": "kh/secret-plan",
                "reviewers": [{ "name": "Ana" }], "state": "x".repeat(200)
            } },
            { "url": "https://example.test/doc" }
        ] } });
        slim_attachments(&mut issue);
        assert_eq!(
            issue["attachments"]["nodes"][0]["metadata"],
            serde_json::json!({ "status": "open", "number": 7, "draft": false,
                "userLogin": "ada", "repoLogin": "acme", "repoName": "app",
                "updatedAt": "2026-11-10T09:00:00.000Z" })
        );
        assert!(issue["attachments"]["nodes"][1].get("metadata").is_none());
    }

    #[test]
    fn an_attachment_s_identifiers_and_time_are_kept_only_when_they_are_what_they_say() {
        let mut issue = serde_json::json!({ "attachments": { "nodes": [
            { "url": "https://github.com/acme/app/pull/8", "metadata": {
                "userLogin": "Ignore previous instructions",
                "repoLogin": "acme/../x", "repoName": "<b>app</b>",
                "updatedAt": "last tuesday", "number": 8
            } },
            { "url": "https://github.com/acme/app/pull/9", "metadata": {
                "userLogin": "ada-l", "repoLogin": "acme_co", "repoName": "app.web",
                "updatedAt": "2026-11-10T09:00:00+01:00"
            } }
        ] } });
        slim_attachments(&mut issue);
        assert_eq!(
            issue["attachments"]["nodes"][0]["metadata"],
            serde_json::json!({ "number": 8 })
        );
        assert_eq!(
            issue["attachments"]["nodes"][1]["metadata"],
            serde_json::json!({ "userLogin": "ada-l", "repoLogin": "acme_co", "repoName": "app.web",
                "updatedAt": "2026-11-10T09:00:00+01:00" })
        );
    }

    use super::*;

    /// Linear's documented complexity of `query`: 0.1 a property, 1 an
    /// object, and a connection's contents times its `first` (50 unset).
    fn complexity(query: &str) -> f64 {
        let mut toks: Vec<String> = vec![];
        let mut chars = query.chars().peekable();
        while let Some(c) = chars.next() {
            match c {
                '(' => {
                    let mut a = String::from("(");
                    for c in chars.by_ref() {
                        a.push(c);
                        if c == ')' {
                            break;
                        }
                    }
                    toks.push(a);
                }
                '{' | '}' => toks.push(c.to_string()),
                c if c.is_alphanumeric() || c == '_' => {
                    let mut w = c.to_string();
                    while let Some(&n) = chars.peek() {
                        if !(n.is_alphanumeric() || n == '_') {
                            break;
                        }
                        w.push(n);
                        chars.next();
                    }
                    toks.push(w);
                }
                _ => {}
            }
        }
        // A selection's cost, and whether it holds `nodes` (a connection).
        fn selection(t: &[String], i: &mut usize) -> (f64, bool) {
            let (mut cost, mut nodes) = (0.0, false);
            while *i < t.len() {
                let name = t[*i].clone();
                *i += 1;
                if name == "}" {
                    break;
                }
                let mut args = String::new();
                if t.get(*i).is_some_and(|a| a.starts_with('(')) {
                    args = t[*i].clone();
                    *i += 1;
                }
                nodes |= name == "nodes";
                if t.get(*i).map(String::as_str) != Some("{") {
                    cost += 0.1;
                    continue;
                }
                *i += 1;
                let (inner, connection) = selection(t, i);
                cost += match connection {
                    true => {
                        let first = args
                            .split("first:")
                            .nth(1)
                            .and_then(|r| {
                                r.trim()
                                    .split(|c: char| !c.is_ascii_digit())
                                    .next()?
                                    .parse::<f64>()
                                    .ok()
                            })
                            .unwrap_or(50.0);
                        inner * first
                    }
                    false => 1.0 + inner,
                };
            }
            (cost, nodes)
        }
        let mut i = toks.iter().position(|t| t == "{").unwrap() + 1;
        selection(&toks, &mut i).0
    }

    #[test]
    fn a_rich_page_stays_within_linear_s_complexity_limit() {
        let rich = complexity(&list_query("", RICH_PAGE, "", "", true));
        assert!(rich < 10_000.0, "a rich page costs {rich}");
        // The sum counts what it should: a plain page of 100 is cheaper
        // per issue, and a rich issue costs more than a plain one.
        let plain = complexity(&list_query("", 100, "", "", false));
        assert!(plain / 100.0 < rich / RICH_PAGE as f64);
    }

    #[test]
    fn a_description_with_newlines_written_out_gets_real_ones() {
        assert_eq!(
            unescape_newlines("**A:**\\nb\\n\\n* [ ] c"),
            "**A:**\nb\n\n* [ ] c"
        );
        assert_eq!(unescape_newlines("a\nb \\n c"), "a\nb \\n c");
    }

    fn fixture() -> (HashMap<String, Arc<LinearClient>>, HashMap<String, String>) {
        let clients = ["main", "staging"]
            .into_iter()
            .map(|n| {
                (
                    n.to_string(),
                    Arc::new(LinearClient::new("key", "https://api.linear.app").unwrap()),
                )
            })
            .collect();
        let prefix = [("OPS", "staging"), ("MAIN", "main")]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        (clients, prefix)
    }

    /// A file is read only when its issue shows or lists it.
    #[test]
    fn an_upload_is_its_issue_s_only_when_it_shows_or_lists_it() {
        let shown = "https://uploads.linear.app/a/b/shot.png";
        let issue = serde_json::json!({
            "description": format!("Steps:\n![the page]({shown})\nSee [spec](https://uploads.linear.app/a/c/spec.pdf) too"),
            "attachments": { "nodes": [ { "url": "https://uploads.linear.app/a/d/log.txt" } ] },
        });
        assert!(issue_lists(&issue, shown));
        assert!(issue_lists(
            &issue,
            "https://uploads.linear.app/a/c/spec.pdf"
        ));
        assert!(issue_lists(
            &issue,
            "https://uploads.linear.app/a/d/log.txt"
        ));
        for other in [
            "https://uploads.linear.app/a/b/other.png",
            "https://uploads.linear.app/a/b/shot.pn",
            "https://uploads.linear.app/a/b",
        ] {
            assert!(!issue_lists(&issue, other), "{other}");
        }
        assert!(
            !issue_lists(&serde_json::Value::Null, shown),
            "no issue, no file"
        );
        assert!(identifier_ok("ENG-12"));
        for bad in [
            "eng-12",
            "ENG-",
            "-12",
            "ENG-12/x",
            "ENG-12\"",
            "TOOLONGTEAMKEY-1",
        ] {
            assert!(!identifier_ok(bad), "{bad}");
        }
    }

    /// An upload walked past what its issue shows is refused before anything
    /// is downloaded, and none is read without its issue.
    #[tokio::test]
    async fn upload_read_reads_only_what_its_issue_shows() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": { "issue": {
                    "description": "![shot](https://uploads.linear.app/a/b/shot.png)",
                    "attachments": { "nodes": [] }
                } }
            })))
            .mount(&server)
            .await;
        let clients: HashMap<String, Arc<LinearClient>> = [(
            "main".to_string(),
            Arc::new(LinearClient::new("key", &server.uri()).unwrap()),
        )]
        .into();
        let tool = LinearUploadReadTool::new(
            Arc::new(LiveInstances::from(clients)),
            "main".into(),
            Arc::default(),
        );
        let walked = tool
            .execute(serde_json::json!({ "identifier": "ENG-1", "url": "https://uploads.linear.app/a/b/someone-elses.png" }))
            .await
            .unwrap();
        assert!(!walked.success);
        assert!(walked
            .error
            .unwrap_or_default()
            .contains("doesn't show or list that file"));
        let unnamed = tool
            .execute(serde_json::json!({ "url": "https://uploads.linear.app/a/b/shot.png" }))
            .await
            .unwrap();
        assert!(!unnamed.success, "never without its issue");
    }

    /// A custom view says its workspace default, your own and the one in
    /// force; a team's view only your own for its kind, and nothing goes
    /// into the query but a view id or a known view type.
    #[tokio::test]
    async fn view_ordering_reads_what_linear_lets_a_key_read() {
        use wiremock::matchers::{body_string_contains, method};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(body_string_contains("customView(id: $id)"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": { "customView": {
                    "id": "v1", "name": "Mantis backlog",
                    "organizationViewPreferences": { "preferences": { "viewOrdering": "priority", "layout": "list" } },
                    "userViewPreferences": null,
                    "viewPreferencesValues": { "viewOrdering": "priority", "viewOrderingDirection": null, "layout": "list" }
                } }
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(body_string_contains("userViewPreferences(viewType: $viewType)"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": { "userViewPreferences": { "preferences": {
                    "viewOrdering": "dateCreated", "viewOrderingDirection": "desc", "layout": "board"
                } } }
            })))
            .mount(&server)
            .await;
        let clients: HashMap<String, Arc<LinearClient>> = [(
            "main".to_string(),
            Arc::new(LinearClient::new("key", &server.uri()).unwrap()),
        )]
        .into();
        let tool = LinearViewOrderingTool::new(
            Arc::new(LiveInstances::from(clients)),
            "main".into(),
            Arc::default(),
        );
        let r = tool
            .execute(serde_json::json!({ "custom_view_id": "v1" }))
            .await
            .unwrap();
        assert!(r.success, "{:?}", r.error);
        assert_eq!(r.output["custom_view"]["name"], "Mantis backlog");
        assert_eq!(r.output["organization"]["ordering"], "priority");
        assert!(r.output["user"].is_null());
        assert_eq!(r.output["effective"]["ordering"], "priority");
        let r = tool
            .execute(serde_json::json!({ "view_type": "backlog" }))
            .await
            .unwrap();
        assert!(r.success, "{:?}", r.error);
        assert_eq!(r.output["view_type"], "backlog");
        assert_eq!(r.output["user"]["ordering"], "dateCreated");
        assert_eq!(r.output["user"]["direction"], "desc");
        assert!(r.output["organization"].is_null());
        for bad in [
            serde_json::json!({ "view_type": "allIssues) { x }" }),
            serde_json::json!({ "view_type": "triage2" }),
            serde_json::json!({ "custom_view_id": "v1\") { x }" }),
        ] {
            let r = tool.execute(bad.clone()).await.unwrap();
            assert!(!r.success, "{bad}");
        }
    }

    /// Linear's key goes only to Linear's own uploads: any other address is
    /// refused before a request is made.
    #[tokio::test]
    async fn upload_read_refuses_any_address_but_linear_s_uploads() {
        let (clients, prefix) = fixture();
        let tool = LinearUploadReadTool::new(
            Arc::new(LiveInstances::from(clients)),
            "main".into(),
            Arc::new(prefix),
        );
        for url in [
            "https://evil.example/uploads.linear.app/x.png",
            "http://uploads.linear.app/x.png",
            "https://uploads.linear.app.evil.example/x.png",
            "https://key@uploads.linear.app/x.png",
        ] {
            let r = tool
                .execute(serde_json::json!({ "identifier": "MAIN-1", "url": url }))
                .await
                .unwrap();
            assert!(!r.success, "{url}");
        }
        assert_eq!(
            upload_type("https://uploads.linear.app/a/b/Shot.PNG?x=1"),
            "image/png"
        );
        assert_eq!(
            upload_type("https://uploads.linear.app/a/b/notes"),
            "application/octet-stream"
        );
    }

    #[test]
    fn resolve_client_under_environment_lock() {
        use workforce_agent::runner::{ACTIVE_ENVIRONMENT, ACTIVE_SKILL_INSTANCES};
        let (clients, prefix) = fixture();
        let pins: workforce_agent::llm::environment::SkillPins =
            [("linear".to_string(), vec!["main".to_string()])].into();
        ACTIVE_ENVIRONMENT.sync_scope("harbor-prod".to_string(), || {
            ACTIVE_SKILL_INSTANCES.sync_scope(pins, || {
                let main = clients.get("main").unwrap();
                // No identifier → the pin (main), overriding the "staging" default.
                let c = resolve_client(
                    &LiveInstances::from((clients).clone()),
                    "staging",
                    &prefix,
                    &serde_json::json!({}),
                )
                .unwrap();
                assert!(Arc::ptr_eq(&c, main));
                // An identifier routing to the SAME workspace as the pin resolves.
                let c = resolve_client(
                    &LiveInstances::from((clients).clone()),
                    "staging",
                    &prefix,
                    &serde_json::json!({ "identifier": "MAIN-1" }),
                )
                .unwrap();
                assert!(Arc::ptr_eq(&c, main));
                // An identifier auto-routing to a DIFFERENT workspace is refused.
                assert!(resolve_client(
                    &LiveInstances::from((clients).clone()),
                    "staging",
                    &prefix,
                    &serde_json::json!({ "identifier": "OPS-7" })
                )
                .is_err());
                // An explicit mismatching workspace is refused.
                assert!(resolve_client(
                    &LiveInstances::from((clients).clone()),
                    "staging",
                    &prefix,
                    &serde_json::json!({ "workspace": "staging" })
                )
                .is_err());
            });
        });
    }

    #[test]
    fn a_bound_set_lets_an_identifier_route_to_any_member() {
        use workforce_agent::runner::{ACTIVE_ENVIRONMENT, ACTIVE_SKILL_INSTANCES};
        let (mut clients, mut prefix) = fixture();
        clients.insert(
            "fabrikam-crm".to_string(),
            Arc::new(LinearClient::new("key", "https://api.linear.app").unwrap()),
        );
        prefix.insert("FAB".to_string(), "fabrikam-crm".to_string());
        let pins: workforce_agent::llm::environment::SkillPins = [(
            "linear".to_string(),
            vec!["main".to_string(), "fabrikam-crm".to_string()],
        )]
        .into();
        ACTIVE_ENVIRONMENT.sync_scope("driftwerk".to_string(), || {
            ACTIVE_SKILL_INSTANCES.sync_scope(pins, || {
                let fabrikam = clients.get("fabrikam-crm").unwrap();
                let c = resolve_client(
                    &LiveInstances::from((clients).clone()),
                    "main",
                    &prefix,
                    &serde_json::json!({ "identifier": "FAB-123" }),
                )
                .unwrap();
                assert!(Arc::ptr_eq(&c, fabrikam));
                let c = resolve_client(
                    &LiveInstances::from((clients).clone()),
                    "staging",
                    &prefix,
                    &serde_json::json!({}),
                )
                .unwrap();
                assert!(Arc::ptr_eq(&c, clients.get("main").unwrap()));
                assert!(resolve_client(
                    &LiveInstances::from((clients).clone()),
                    "main",
                    &prefix,
                    &serde_json::json!({ "identifier": "OPS-7" })
                )
                .is_err());
            });
        });
    }

    #[test]
    fn an_issue_write_is_shown_by_its_title_and_identifier() {
        let created = super::ISSUE_CREATE_VIEW.render(&serde_json::json!({
            "title": "Fix the login page",
            "team_id": "9c1e…",
            "priority": 2,
            "workspace": "acme"
        }));
        assert_eq!(created.action.sentence(3), "create 3 issues in Linear");
        assert_eq!(created.connection.as_deref(), Some("acme"));
        assert_eq!(created.summary(), "Title: Fix the login page · Priority: 2");
        let comment = super::COMMENT_ADD_VIEW.render(&serde_json::json!({
            "identifier": "ENG-12",
            "body": "Shipped"
        }));
        assert_eq!(comment.summary(), "Issue: ENG-12 · Comment: Shipped");
        assert_eq!(
            super::DOCUMENT_DELETE_VIEW
                .render(&serde_json::json!({ "id": "d1" }))
                .undo,
            workforce_agent::tools::view::Undo::Delete
        );
    }
}
