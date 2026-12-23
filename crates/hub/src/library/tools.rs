//! `library.*`: an agent makes the person feeds, previews what one would
//! give, publishes and removes them, and finds what the Library holds.
//! Every call is the turn's person's, about their own Library on this hub.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use chrono::Utc;
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;
use workforce_agent::tools::{Reach, Tool, ToolResult};

use super::feed::{self, FeedSpec, Skills};
use super::refresh::{gone, Runner};
use super::{ops, Draft, Filter, Kind, LibraryStore, Refused, Status};

const OPS: [(&str, Op); 6] = [
    ("library.list", Op::List),
    ("library.get", Op::Get),
    ("library.define_feed", Op::DefineFeed),
    ("library.preview_feed", Op::PreviewFeed),
    ("library.publish", Op::Publish),
    ("library.delete", Op::Delete),
];

const PREVIEW_ROWS: usize = 20;
const NO_PERSON: &str =
    "The Library is a person's: make feeds in a conversation with the person they're for.";
const UNAVAILABLE: &str = "This hub keeps no Library right now.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Op {
    List,
    Get,
    DefineFeed,
    PreviewFeed,
    Publish,
    Delete,
}

impl Op {
    const fn reads(self) -> bool {
        matches!(self, Self::List | Self::Get | Self::PreviewFeed)
    }
}

/// Where the tools keep and run things: this hub's, or a test's.
#[derive(Clone)]
pub struct Parts {
    pub store: Arc<dyn LibraryStore>,
    pub runner: Arc<dyn Runner>,
    pub skills: Arc<Skills>,
}

impl Parts {
    fn of_hub() -> Option<Self> {
        Some(Self {
            store: super::installed()?,
            runner: super::refresh::runner()?,
            skills: Arc::new(feed::installed_skill),
        })
    }
}

pub struct LibraryTool {
    name: &'static str,
    op: Op,
    agent: String,
    parts: Option<Parts>,
}

impl LibraryTool {
    pub fn all(agent: &str, parts: Option<Parts>) -> Vec<Self> {
        OPS.into_iter()
            .map(|(name, op)| Self {
                name,
                op,
                agent: agent.to_string(),
                parts: parts.clone(),
            })
            .collect()
    }

    fn parts(&self) -> Result<Parts, String> {
        self.parts
            .clone()
            .or_else(Parts::of_hub)
            .ok_or_else(|| UNAVAILABLE.to_string())
    }
}

/// Registers `library.*` for `service`, on every hub.
pub fn register(service: &crate::serve::AgentService) {
    for tool in LibraryTool::all(service.agent_id.as_str(), None) {
        if !service.tools.has(tool.name) {
            service.tools.register(Arc::new(tool));
        }
    }
}

const LIST: &str = "Find what the person's Library holds: their feeds (live data a widget \
shows), widgets and apps, and those others shared. Filter by `kind`, `status` (draft or \
published) and `search` (name, description, or anything in its definition, like a tool or column \
name). Each comes with its id, status and latest version.";

const GET: &str = "One item of the Library by its id: what it is, its definition as published \
(or its draft when never published), the newer draft when there is one, and for a feed its data \
as kept now: columns, the first rows, when it was fetched and any error.";

const DEFINE_FEED: &str = "Make the person a feed: a named source of live data that widgets \
show. A feed reads with ONE of your tools that only reads (a connector's read like \
datadog.metrics_query or freeagent's bank transactions, or a wasm skill's tool), with `args`. A \
skill can shape other feeds: name them under `inputs` and their data reaches the tool as \
args.inputs.<name> ({columns, rows}). `select` says where the rows are in the tool's answer (a \
JSON pointer such as \"/data/items\") and which columns to take from each row (key, label, type: \
text, number, date or bool, and `at`, a pointer within the row); leave it out when the tool \
answers {columns, rows} already. `refresh`: {mode: live, every_secs >= 15} while watched, {mode: \
every, every_secs >= 60}, or {mode: on_open, max_age_secs >= 60}. Run library.preview_feed first \
to see what it gives. Pass `id` to save a new version of one of the person's feeds. It is saved \
as a draft: publish it with library.publish when the person is happy. `shared: true` lets \
everyone on this hub see it (never for the person's own bank, mail or calendar).";

const PREVIEW_FEED: &str = "Run a feed's definition once, as library.define_feed takes it, \
without saving anything: its columns, the first rows, how many rows in all, how many cells didn't \
fit their column's type, or why it failed. Use it to get `select` right before saving.";

const PUBLISH: &str = "Publish an item of the person's Library: its latest version, or \
`version`. Dashboards, and everyone it's shared with, see the published version; changes saved \
after it stay a draft until published again. `draft: true` takes it back to a draft.";

const DELETE: &str = "Remove an item from the person's Library, by its id. Its data goes with it.";

fn kind_schema() -> Value {
    json!({ "type": "string", "enum": ["feed", "widget", "app"] })
}

fn feed_schema(with_name: bool) -> Value {
    let mut properties = json!({
        "source": {
            "type": "object",
            "properties": {
                "tool": { "type": "string", "description": "The tool it reads with, one of yours that only reads" },
                "args": { "type": "object", "description": "The tool's arguments" },
                "inputs": { "type": "object", "additionalProperties": { "type": "string" }, "description": "Other feeds of the person's, by name: id, handed to the tool as args.inputs.<name>" }
            },
            "required": ["tool"]
        },
        "select": {
            "type": "object",
            "properties": {
                "rows": { "type": "string", "description": "JSON pointer to the rows in the answer, like /data/items; empty: the answer itself" },
                "columns": { "type": "array", "items": { "type": "object", "properties": {
                    "key": { "type": "string" }, "label": { "type": "string" },
                    "type": { "type": "string", "enum": ["text", "number", "date", "bool"] },
                    "at": { "type": "string", "description": "JSON pointer within one row, like /amount" }
                }, "required": ["key", "type"] } }
            },
            "required": ["columns"]
        },
        "refresh": {
            "type": "object",
            "properties": {
                "mode": { "type": "string", "enum": ["live", "every", "on_open"] },
                "every_secs": { "type": "integer" },
                "max_age_secs": { "type": "integer" }
            },
            "required": ["mode"]
        }
    });
    let mut required = vec!["source"];
    if with_name {
        properties["id"] = json!({ "type": "string", "description": "A feed of the person's to save a new version of" });
        properties["name"] = json!({ "type": "string", "description": "What the person calls it, like \"Hub errors\"" });
        properties["description"] =
            json!({ "type": "string", "description": "What it holds, in a sentence" });
        properties["shared"] =
            json!({ "type": "boolean", "description": "Everyone on this hub may see it" });
        properties["note"] =
            json!({ "type": "string", "description": "What changed in this version" });
        required.push("name");
    }
    json!({ "type": "object", "properties": properties, "required": required })
}

#[derive(Debug, Deserialize)]
struct ListInput {
    kind: Option<Kind>,
    status: Option<Status>,
    search: Option<String>,
}

#[derive(Debug, Deserialize)]
struct IdInput {
    id: Uuid,
}

#[derive(Debug, Deserialize)]
struct PublishInput {
    id: Uuid,
    version: Option<i32>,
    #[serde(default)]
    draft: bool,
}

#[derive(Debug, Deserialize)]
struct DefineInput {
    id: Option<Uuid>,
    name: String,
    description: Option<String>,
    shared: Option<bool>,
    #[serde(default)]
    note: String,
}

fn the_spec(input: &Value) -> Value {
    Value::Object(
        ["source", "select", "refresh"]
            .into_iter()
            .filter_map(|key| {
                input
                    .get(key)
                    .filter(|v| !v.is_null())
                    .map(|v| (key.to_string(), v.clone()))
            })
            .collect(),
    )
}

/// Whether a feed `spec` (saved as `id`) reads the person's own data: its
/// tool is one of their private connectors' or their mail's, or it or
/// anything it reads through was sealed when last fetched.
async fn reads_the_persons_own(
    store: &dyn LibraryStore,
    id: Option<Uuid>,
    spec: &FeedSpec,
) -> Result<bool, String> {
    let tool = &spec.source.tool;
    if workforce_common::connector_binding::is_personal(tool)
        || ["email.", "calendar.", "google.calendar."]
            .iter()
            .any(|own| tool.starts_with(own))
    {
        return Ok(true);
    }
    let roots: Vec<Uuid> = id
        .into_iter()
        .chain(spec.source.inputs.values().copied())
        .collect();
    let read = feed::with_inputs(store, &roots).await?;
    Ok(store
        .snapshots(&read)
        .await
        .map_err(|e| feed::library_unread(&e))?
        .iter()
        .any(|s| !s.sealed_scopes.is_empty()))
}

fn input<T: serde::de::DeserializeOwned>(value: &Value) -> Result<T, String> {
    serde_json::from_value(value.clone()).map_err(|e| format!("Those arguments don't fit: {e}."))
}

impl LibraryTool {
    async fn act(&self, person: &str, parts: &Parts, given: &Value) -> Result<Value, String> {
        let store = parts.store.as_ref();
        match self.op {
            Op::List => {
                let ask: ListInput = input(given)?;
                let filter = Filter {
                    kind: ask.kind,
                    status: ask.status,
                    search: ask.search.filter(|s| !s.trim().is_empty()),
                };
                let found = ops::list(store, person, &filter).await?;
                Ok(json!({ "items": found.iter().map(ops::summary).collect::<Vec<_>>() }))
            }
            Op::Get => {
                let ask: IdInput = input(given)?;
                Ok(ops::view(store, person, ask.id).await?)
            }
            Op::DefineFeed => self.define(person, parts, given).await,
            Op::PreviewFeed => self.preview(person, parts, given).await,
            Op::Publish => {
                let ask: PublishInput = input(given)?;
                let entry = ops::publish(store, person, ask.id, ask.version, ask.draft).await?;
                Ok(json!({ "item": ops::summary(&entry), "said": ops::published_said(&entry) }))
            }
            Op::Delete => {
                let ask: IdInput = input(given)?;
                ops::delete(store, person, ask.id).await?;
                Ok(json!({ "said": "Removed from the Library." }))
            }
        }
    }

    async fn feed_checked(
        &self,
        person: &str,
        parts: &Parts,
        id: Option<Uuid>,
        given: &Value,
    ) -> Result<FeedSpec, String> {
        let spec = feed::parse(&the_spec(given))?;
        let tools = parts
            .runner
            .tools(&self.agent)
            .ok_or_else(|| gone(&self.agent))?;
        feed::checked(
            parts.store.as_ref(),
            &tools,
            parts.skills.as_ref(),
            person,
            id,
            &spec,
        )
        .await?;
        Ok(spec)
    }

    async fn define(&self, person: &str, parts: &Parts, given: &Value) -> Result<Value, String> {
        let ask: DefineInput = input(given)?;
        let store = parts.store.as_ref();
        let was = match ask.id {
            Some(id) => Some(
                store
                    .entry(id)
                    .await
                    .map_err(|e| feed::library_unread(&e))?
                    .filter(|e| e.owner == person && e.kind == Kind::Feed)
                    .ok_or_else(|| Refused::Missing.said(Kind::Feed))?,
            ),
            None => None,
        };
        let description = ask
            .description
            .or_else(|| was.as_ref().map(|e| e.description.clone()))
            .unwrap_or_default();
        let shared = ask
            .shared
            .or_else(|| was.as_ref().map(|e| e.shared))
            .unwrap_or_default();
        ops::named(&ask.name, &description)?;
        let spec = self.feed_checked(person, parts, ask.id, given).await?;
        if shared && reads_the_persons_own(store, ask.id, &spec).await? {
            return Err(
                "This feed reads the person's own data (their bank, mail or calendar), so it \
                 stays theirs alone and can't be shared."
                    .into(),
            );
        }
        let draft = Draft {
            id: ask.id,
            owner: person.to_string(),
            kind: Kind::Feed,
            name: ask.name.trim().to_string(),
            description,
            shared,
            agent: self.agent.clone(),
            spec: serde_json::to_value(&spec).map_err(|e| e.to_string())?,
            note: ask.note,
        };
        let entry = store
            .save(&draft, Utc::now())
            .await
            .map_err(|e| format!("The Library couldn't keep it: {e:#}"))?
            .map_err(|refused| refused.said(Kind::Feed))?;
        Ok(json!({
            "item": ops::summary(&entry),
            "said": format!(
                "Saved \"{}\" as version {}. It's {}; it fetches its data once someone opens it.",
                entry.name,
                entry.head,
                match entry.status() {
                    Status::Draft => "a draft until you publish it",
                    Status::Published => "published at an earlier version, so this one is a draft until you publish it",
                }
            ),
        }))
    }

    async fn preview(&self, person: &str, parts: &Parts, given: &Value) -> Result<Value, String> {
        let spec = self.feed_checked(person, parts, None, given).await?;
        let (inputs, sealed): (BTreeMap<_, _>, _) =
            feed::input_frames(parts.store.as_ref(), person, &spec)
                .await
                .map_err(feed::Unready::said)?;
        let ran = parts
            .runner
            .run(&self.agent, person, &spec, inputs, sealed)
            .await?;
        Ok(json!({
            "columns": ran.frame.columns,
            "rows": ran.frame.head(PREVIEW_ROWS).rows,
            "total_rows": ran.frame.rows.len(),
            "cells_not_fitting_their_type": ran.frame.nulled,
            "cut_to_limits": ran.frame.cut,
            "reads_the_persons_own_data": !ran.sealed_scopes.is_empty(),
        }))
    }
}

#[async_trait]
impl Tool for LibraryTool {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> &str {
        match self.op {
            Op::List => LIST,
            Op::Get => GET,
            Op::DefineFeed => DEFINE_FEED,
            Op::PreviewFeed => PREVIEW_FEED,
            Op::Publish => PUBLISH,
            Op::Delete => DELETE,
        }
    }

    fn input_schema(&self) -> Value {
        let id = json!({ "type": "string", "description": "The item's id" });
        match self.op {
            Op::List => json!({ "type": "object", "properties": {
                "kind": kind_schema(),
                "status": { "type": "string", "enum": ["draft", "published"] },
                "search": { "type": "string" }
            } }),
            Op::Get | Op::Delete => {
                json!({ "type": "object", "properties": { "id": id }, "required": ["id"] })
            }
            Op::DefineFeed => feed_schema(true),
            Op::PreviewFeed => feed_schema(false),
            Op::Publish => json!({ "type": "object", "properties": {
                "id": id,
                "version": { "type": "integer", "description": "The version to publish; the latest when left out" },
                "draft": { "type": "boolean", "description": "Take it back to a draft instead" }
            }, "required": ["id"] }),
        }
    }

    fn reach(&self, _input: &Value) -> Option<Reach> {
        self.op.reads().then_some(Reach::Reads)
    }

    /// A feed's rows are what a connector held: others wrote them.
    fn reads_outside_content(&self) -> bool {
        matches!(self.op, Op::Get | Op::PreviewFeed)
    }

    fn effect(&self, _input: &Value) -> workforce_core::computer::Effect {
        workforce_core::computer::Effect::None
    }

    fn soft_deadline(&self) -> Option<Duration> {
        Some(feed::RUN_FOR + Duration::from_secs(10))
    }

    async fn execute(&self, given: Value) -> eyre::Result<ToolResult> {
        let started = Instant::now();
        let ms = || u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let Some(person) = crate::desk_jobs::current_person() else {
            return Ok(ToolResult::failure(NO_PERSON.to_string(), ms()));
        };
        let done = match self.parts() {
            Ok(parts) => self.act(&person, &parts, &given).await,
            Err(e) => Err(e),
        };
        Ok(match done {
            Ok(output) => ToolResult::success(output, ms()),
            Err(said) => ToolResult::failure(said, ms()),
        })
    }
}
