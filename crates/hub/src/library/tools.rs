//! `library.*`: an agent makes the person feeds, the widgets that show
//! them and the apps that act on them, previews what a feed would give,
//! publishes and removes them, finds what the Library holds, and shows an
//! item inline in the conversation.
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

use super::app::{self, AppSpec};
use super::feed::{self, FeedSpec, Skills};
use super::refresh::{gone, Runner};
use super::widget::{self, WidgetSpec};
use super::{builtin, inline, ops, Draft, Entry, Filter, Kind, LibraryStore, Refused, Status};

const OPS: [(&str, Op); 9] = [
    ("library.list", Op::List),
    ("library.get", Op::Get),
    ("library.define_feed", Op::DefineFeed),
    ("library.preview_feed", Op::PreviewFeed),
    ("library.save_widget", Op::SaveWidget),
    ("library.save_app", Op::SaveApp),
    ("library.publish", Op::Publish),
    ("library.delete", Op::Delete),
    ("library.show", Op::Show),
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
    SaveWidget,
    SaveApp,
    Publish,
    Delete,
    Show,
}

impl Op {
    const fn reads(self) -> bool {
        matches!(
            self,
            Self::List | Self::Get | Self::PreviewFeed | Self::Show
        )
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
name). Each comes with its id, status, latest version, what it's wired to (a feed's tool and \
inputs, a widget's feeds) and what uses it.";

const GET: &str = "One item of the Library by its id: what it is, its definition as published \
(or its draft when never published), the newer draft when there is one, and for a feed its data \
as kept now: columns, the first rows, when it was fetched and any error. A feed whose `grant` \
names a wasm skill waits for the person to let that skill use its tools: call \
wasm_skill.ask_grant with it, never ask them to type a command; library.preview_feed shows why \
any other skill's feed failed.";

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

const SAVE_WIDGET: &str = "Make the person a widget: a `title` and up to 12 `parts`, each \
showing ONE of the person's feeds (`feed`: its id) through a `view` that names that feed's \
columns by key and never holds data. Views: {kind: stat, value, delta?, tone?, unit?} (one big \
number from the first row; tone is a column holding good, warn, bad or accent); {kind: chart, \
chart: pie|bar|line|area|scatter, x, y: [columns], series_labels?, stacked?, horizontal?, unit?}; \
{kind: table, columns: [key or {key, label?, format?: number|currency|integer|percent|id|text, \
unit?}]}; {kind: bars, label, value, max?} (a bar per row); {kind: chips, label, tone?}; {kind: \
text, text} (markdown from the first row); {kind: stages, name, state, order?} (a pipeline's \
steps left to right; state passed, running, failed or waiting); {kind: flow, from, to, label?, \
tone?} (a graph, one edge per row); {kind: agenda, start, end?, title, all_day?, label?, colour?} (events by day in the viewer's time zone; \
start and end are date columns, all_day a yes/no one, colour a calendar colour 1-8); {kind: timeline, \
lane, from, to?, label?, state?, tone?, link?} (today in the viewer's time zone, one lane per lane \
value, a stretch per row from `from` to `to` or now; state names a stretch, link is a desk: or \
https: link a click on the lane opens); {kind: log, at, text, who?, detail?, tone?, link?, filter?, \
filters?} (entries newest first under each day; filters lists up to 6 labels offered beside All, \
filter the column holding the label each row shows under); {kind: custom, html} (your own HTML and script, drawn in a \
sandbox with no network: it is sent {frames, theme} by postMessage, frames by feed id and theme as \
the person's colours by CSS variable, and posts {height} back to size itself). Every column must \
be one its feed gives: library.get on a feed shows them. Colours come from the person's theme. Pass `id` to save a new version of one of \
the person's widgets. It is saved as a draft: publish it with library.publish when the person is \
happy. `shared: true` lets everyone on this hub see it, once each of its feeds is shared.";

const SAVE_APP: &str = "Make the person an app: a widget (`title` and `parts`, exactly as \
library.save_widget takes them) with up to 12 `actions` they run with a click. Each action: \
`name` (letters, digits and _), `label` (what its button says), `tool` (one of your tools, which \
may change things), `for`: none (a button), row (a button on each row of a table part), picked \
(the rows the person ticks in a table part, one call per row) or form (a form it asks first, \
`form`: {fields: [{name, label, type: text|textarea|email|number|date|select|checkbox|radio|\
hidden, options?, required?}], submit_label?}); `part` (the table part's number, counted from 1; \
the first table when left out); `args`, the tool's arguments, where \"{row.k}\" puts in the row's \
column k and \"{form.k}\" the form's field k (a string that is only that keeps the value's type); \
and `undo` {tool, args}, the call that puts it back, which may also use \"{result.k}\" from the \
action's answer. Without `undo` the person is told it can't be undone. Once published, the \
person's click is their go-ahead for exactly that call (an approver the hub names is still \
asked) and they can undo it for ten minutes; while \
it's a draft each click waits for a go-ahead in Needs you. Pass `id` to save a new version of one \
of the person's apps.";

const PREVIEW_FEED: &str = "Run a feed's definition once, as library.define_feed takes it, \
without saving anything: its columns, the first rows, how many rows in all, how many cells didn't \
fit their column's type, or why it failed. Use it to get `select` right before saving.";

const PUBLISH: &str = "Publish an item of the person's Library: its latest version, or \
`version`. Dashboards, and everyone it's shared with, see the published version; changes saved \
after it stay a draft until published again. `draft: true` takes it back to a draft.";

const DELETE: &str = "Remove an item from the person's Library, by its id. Its data goes with \
it. While dashboards show it, it's refused unless `force`: they then say it was removed.";

const SHOW: &str = "Show one of the person's widgets or apps right here in the conversation, \
live: this gives the line to put in your reply, on a line of its own and exactly as it is, and \
Desk draws the item there with its data, which the person can add to a dashboard or copy into \
their own Library. Pass the item's `id`, and `version` to show one other than its latest. Where \
the conversation isn't in Desk, the line is the item's name and where to find it.";

fn kind_schema() -> Value {
    json!({ "type": "string", "enum": ["feed", "widget", "app"] })
}

fn naming(properties: &mut Value, what: &str) {
    properties["id"] = json!({ "type": "string", "description": format!("A {what} of the person's to save a new version of") });
    properties["name"] =
        json!({ "type": "string", "description": "What the person calls it, like \"Hub errors\"" });
    properties["description"] =
        json!({ "type": "string", "description": "What it holds, in a sentence" });
    properties["shared"] =
        json!({ "type": "boolean", "description": "Everyone on this hub may see it" });
    properties["note"] = json!({ "type": "string", "description": "What changed in this version" });
}

fn widget_schema() -> Value {
    let mut properties = json!({
        "title": { "type": "string", "description": "What the widget's header says" },
        "parts": { "type": "array", "maxItems": widget::MAX_PARTS, "items": { "type": "object", "properties": {
            "feed": { "type": "string", "description": "The id of one of the person's feeds" },
            "title": { "type": "string", "description": "What this part is, when the widget has several" },
            "view": { "type": "object", "properties": {
                "kind": { "type": "string", "enum": widget::VIEW_KINDS }
            }, "required": ["kind"], "description": "How the feed is shown, naming its columns by key" }
        }, "required": ["feed", "view"] } }
    });
    naming(&mut properties, "widget");
    json!({ "type": "object", "properties": properties, "required": ["name", "parts"] })
}

fn app_schema() -> Value {
    let mut schema = widget_schema();
    schema["properties"]["id"]["description"] =
        json!("An app of the person's to save a new version of");
    schema["properties"]["actions"] = json!({ "type": "array", "maxItems": app::MAX_ACTIONS, "items": { "type": "object", "properties": {
        "name": { "type": "string" },
        "label": { "type": "string", "description": "What its button says" },
        "tool": { "type": "string", "description": "The tool it runs, one of yours" },
        "for": { "type": "string", "enum": ["none", "row", "picked", "form"] },
        "part": { "type": "integer", "description": "The table part whose rows it takes, counted from 1" },
        "args": { "type": "object", "description": "The tool's arguments, with {row.k} and {form.k} holes" },
        "undo": { "type": "object", "properties": {
            "tool": { "type": "string" }, "args": { "type": "object" }
        }, "required": ["tool"], "description": "The call that puts it back; may use {result.k}" },
        "form": { "type": "object", "description": "For `for: form`: {fields: [...], submit_label?}" }
    }, "required": ["name", "label", "tool"] } });
    schema["required"] = json!(["name", "parts", "actions"]);
    schema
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
        naming(&mut properties, "feed");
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
struct DeleteInput {
    id: Uuid,
    #[serde(default)]
    force: bool,
}

#[derive(Debug, Deserialize)]
struct ShowInput {
    id: Uuid,
    version: Option<i32>,
}

#[derive(Debug, Deserialize)]
struct PublishInput {
    id: Uuid,
    version: Option<i32>,
    #[serde(default)]
    draft: bool,
}

#[derive(Debug, Deserialize)]
struct SaveInput {
    id: Option<Uuid>,
    name: String,
    description: Option<String>,
    shared: Option<bool>,
    #[serde(default)]
    note: String,
}

/// A save as it will be kept: what was asked, with the description and
/// sharing the entry had when the call leaves them out.
struct Saving {
    kind: Kind,
    ask: SaveInput,
    description: String,
    shared: bool,
}

const FEED_KEYS: [&str; 3] = ["source", "select", "refresh"];
const WIDGET_KEYS: [&str; 2] = ["title", "parts"];
const APP_KEYS: [&str; 3] = ["title", "parts", "actions"];

fn the_spec(input: &Value, keys: &[&str]) -> Value {
    Value::Object(
        keys.iter()
            .copied()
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

fn saved_said(entry: &Entry) -> String {
    format!(
        "Saved \"{}\" as version {}. It's {}.",
        entry.name,
        entry.head,
        match entry.status() {
            Status::Draft => "a draft until you publish it",
            Status::Published =>
                "published at an earlier version, so this one is a draft until you publish it",
        }
    )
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
                Ok(
                    json!({ "items": found.iter().map(|item| item.json(false)).collect::<Vec<_>>() }),
                )
            }
            Op::Get => {
                let ask: IdInput = input(given)?;
                Ok(ops::view(store, &builtin::Unread, person, ask.id, None).await?)
            }
            Op::DefineFeed => self.define(person, parts, given).await,
            Op::PreviewFeed => self.preview(person, parts, given).await,
            Op::SaveWidget => self.save_widget(person, store, given).await,
            Op::SaveApp => self.save_app(person, parts, given).await,
            Op::Publish => {
                let ask: PublishInput = input(given)?;
                let entry = ops::publish(store, person, ask.id, ask.version, ask.draft).await?;
                Ok(json!({ "item": ops::summary(&entry), "said": ops::published_said(&entry) }))
            }
            Op::Delete => {
                let ask: DeleteInput = input(given)?;
                ops::delete(store, person, ask.id, ask.force).await?;
                Ok(json!({ "said": "Removed from the Library." }))
            }
            Op::Show => {
                let ask: ShowInput = input(given)?;
                let in_desk = workforce_agent::runner::current_desk().is_some();
                Ok(inline::show(store, person, ask.id, ask.version, in_desk).await?)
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
        let spec = feed::parse(&the_spec(given, &FEED_KEYS))?;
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

    async fn saving(
        &self,
        person: &str,
        store: &dyn LibraryStore,
        kind: Kind,
        given: &Value,
    ) -> Result<Saving, String> {
        let ask: SaveInput = input(given)?;
        let was = match ask.id {
            Some(id) => Some(
                store
                    .entry(id)
                    .await
                    .map_err(|e| feed::library_unread(&e))?
                    .filter(|e| e.owner == person && e.kind == kind)
                    .ok_or_else(|| Refused::Missing.said(kind))?,
            ),
            None => None,
        };
        let description = ask
            .description
            .clone()
            .or_else(|| was.as_ref().map(|e| e.description.clone()))
            .unwrap_or_default();
        let shared = ask
            .shared
            .or_else(|| was.as_ref().map(|e| e.shared))
            .unwrap_or_default();
        ops::named(&ask.name, &description)?;
        Ok(Saving {
            kind,
            ask,
            description,
            shared,
        })
    }

    async fn keep(
        &self,
        person: &str,
        store: &dyn LibraryStore,
        saving: Saving,
        spec: Value,
    ) -> Result<Entry, String> {
        let Saving {
            kind,
            ask,
            description,
            shared,
        } = saving;
        let draft = Draft {
            id: ask.id,
            owner: person.to_string(),
            kind,
            name: ask.name.trim().to_string(),
            description,
            shared,
            agent: self.agent.clone(),
            spec,
            note: ask.note,
        };
        let entry = store
            .save(&draft, Utc::now())
            .await
            .map_err(|e| format!("The Library couldn't keep it: {e:#}"))?
            .map_err(|refused| refused.said(kind))?;
        super::changed(&[person.to_string()]).await;
        Ok(entry)
    }

    async fn define(&self, person: &str, parts: &Parts, given: &Value) -> Result<Value, String> {
        let store = parts.store.as_ref();
        let saving = self.saving(person, store, Kind::Feed, given).await?;
        let spec = self
            .feed_checked(person, parts, saving.ask.id, given)
            .await?;
        if saving.shared && reads_the_persons_own(store, saving.ask.id, &spec).await? {
            return Err(
                "This feed reads the person's own data (their bank, mail or calendar), so it \
                 stays theirs alone and can't be shared."
                    .into(),
            );
        }
        let spec = serde_json::to_value(&spec).map_err(|e| e.to_string())?;
        let entry = self.keep(person, store, saving, spec).await?;
        Ok(json!({
            "item": ops::summary(&entry),
            "said": format!("{} It fetches its data once someone opens it.", saved_said(&entry)),
        }))
    }

    async fn save_widget(
        &self,
        person: &str,
        store: &dyn LibraryStore,
        given: &Value,
    ) -> Result<Value, String> {
        let saving = self.saving(person, store, Kind::Widget, given).await?;
        let spec: WidgetSpec = widget::validate(&the_spec(given, &WIDGET_KEYS))
            .map_err(|e| format!("That isn't a widget this hub can keep: {e}."))?;
        let unknown = widget::checked(store, person, &spec, saving.shared).await?;
        let kept = serde_json::to_value(&spec).map_err(|e| e.to_string())?;
        let entry = self.keep(person, store, saving, kept).await?;
        let said: Vec<String> = std::iter::once(saved_said(&entry)).chain(unknown).collect();
        Ok(json!({ "item": ops::summary(&entry), "said": said.join(" ") }))
    }

    async fn save_app(&self, person: &str, parts: &Parts, given: &Value) -> Result<Value, String> {
        let store = parts.store.as_ref();
        let saving = self.saving(person, store, Kind::App, given).await?;
        let spec: AppSpec = app::validate(&the_spec(given, &APP_KEYS))
            .map_err(|e| format!("That isn't an app this hub can keep: {e}."))?;
        let tools = parts
            .runner
            .tools(&self.agent)
            .ok_or_else(|| gone(&self.agent))?;
        let unknown = app::checked(store, &tools, person, &spec, saving.shared).await?;
        let lasting = spec
            .actions
            .iter()
            .filter(|a| a.undo.is_none())
            .map(|a| {
                format!(
                    "\u{201c}{}\u{201d} can\u{2019}t be undone, and its button says so.",
                    a.label
                )
            })
            .collect::<Vec<_>>();
        let kept = serde_json::to_value(&spec).map_err(|e| e.to_string())?;
        let entry = self.keep(person, store, saving, kept).await?;
        let said: Vec<String> = std::iter::once(saved_said(&entry))
            .chain(std::iter::once(
                "Once it's published, the person's click is the go-ahead for its actions; a click on a \
                 draft waits for a go-ahead in Needs you."
                    .to_string(),
            ))
            .chain(lasting)
            .chain(unknown)
            .collect();
        Ok(json!({ "item": ops::summary(&entry), "said": said.join(" ") }))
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
            Op::SaveWidget => SAVE_WIDGET,
            Op::SaveApp => SAVE_APP,
            Op::Publish => PUBLISH,
            Op::Delete => DELETE,
            Op::Show => SHOW,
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
            Op::Get => {
                json!({ "type": "object", "properties": { "id": id }, "required": ["id"] })
            }
            Op::Delete => json!({ "type": "object", "properties": {
                "id": id,
                "force": { "type": "boolean", "description": "Remove it even while dashboards show it" }
            }, "required": ["id"] }),
            Op::DefineFeed => feed_schema(true),
            Op::PreviewFeed => feed_schema(false),
            Op::SaveWidget => widget_schema(),
            Op::SaveApp => app_schema(),
            Op::Show => json!({ "type": "object", "properties": {
                "id": id,
                "version": { "type": "integer", "minimum": 1, "description": "The version to show; its latest when left out" }
            }, "required": ["id"] }),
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
