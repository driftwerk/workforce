//! The shapes a Linear tool is declared in: what it may do ([`Access`]), its
//! schema, and the handler that calls Linear. Most tools are one GraphQL
//! operation ([`Op`]) over typed inputs ([`Field`]) and are built from them,
//! so the schema, the input object and the document of each come from one
//! declaration. No value is ever written into a document: every one travels
//! in `variables`.

use std::collections::HashSet;
use std::future::Future;
use std::sync::Arc;

use eyre::{eyre, Result};
use futures::future::BoxFuture;
use futures::FutureExt;
use serde_json::{json, Map, Value};

use workforce_agent::security::external_content::wrap_external_content;
use workforce_agent::tools::view::{Undo, ViewSpec};

use super::super::client::LinearClient;
use super::unescape_newlines;
use crate::adapters::utils::{coerce_to_i64, coerce_to_u64};

/// One call of a tool: the workspace's client, the team a call naming none
/// goes to, and what the agent passed.
pub(super) struct Call {
    pub client: Arc<LinearClient>,
    pub default_team: Option<String>,
    pub input: Value,
}

impl Call {
    pub(super) fn team(&self) -> Result<String> {
        optional_str(&self.input, "team_id")
            .map(str::to_string)
            .or_else(|| self.default_team.clone())
            .ok_or_else(|| eyre!("'team_id' is required: no default team is set"))
    }
}

pub(super) type Handler = Box<dyn Fn(Call) -> BoxFuture<'static, Result<Value>> + Send + Sync>;

pub(super) fn handler<F, Fut>(f: F) -> Handler
where
    F: Fn(Call) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<Value>> + Send + 'static,
{
    Box::new(move |call| f(call).boxed())
}

/// What a tool may do in Linear.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Access {
    /// Only reads.
    Reads,
    /// Changes something, as every Linear write may without asking.
    Writes,
    /// Deletes, or changes many tickets at once: a person approves each
    /// call first, for this reason.
    Asks(&'static str),
}

impl Access {
    pub(super) fn reads(self) -> bool {
        self == Self::Reads
    }

    pub(super) fn requirement(self) -> Option<&'static str> {
        match self {
            Self::Asks(reason) => Some(reason),
            Self::Reads | Self::Writes => None,
        }
    }
}

pub(super) struct ToolSpec {
    pub name: &'static str,
    pub description: &'static str,
    pub schema: Value,
    pub access: Access,
    pub handler: Handler,
    pub view: Option<ViewSpec>,
}

impl ToolSpec {
    pub(super) fn new(
        name: &'static str,
        description: &'static str,
        access: Access,
        schema: Value,
        handler: Handler,
    ) -> Self {
        Self {
            name,
            description,
            schema,
            access,
            handler,
            view: None,
        }
    }

    /// It, shown on an approval card as `view` declares.
    pub(super) fn viewed(self, view: ViewSpec) -> Self {
        Self {
            view: Some(view),
            ..self
        }
    }
}

/// What every Linear approval card shares: the service and the workspace a
/// call acts in.
pub(super) const VIEW: ViewSpec = ViewSpec {
    one: "",
    many: "",
    service: "Linear",
    connection: &["/workspace"],
    fields: &[],
    undo: Undo::Undoable,
};

/// How a [`Field`]'s value is read from the agent and sent to Linear.
#[derive(Debug, Clone, Copy)]
pub(super) enum Kind {
    Text,
    /// Markdown, with newlines a model wrote out as `\n` made real.
    Markdown,
    Id,
    Ids,
    Int,
    Number,
    Bool,
    Date,
    Choice(&'static [&'static str]),
    Priority,
}

/// Whether a write makes something new (a field left out or `null`, or a
/// blank id or date, is not sent) or changes something (`null`, or `""`
/// for an id or a date, clears).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Mode {
    Create,
    Update,
}

/// One input a tool takes under `key` and sends to Linear as `gql`.
#[derive(Debug, Clone, Copy)]
pub(super) struct Field {
    pub key: &'static str,
    gql: &'static str,
    kind: Kind,
    about: &'static str,
}

impl Field {
    pub(super) const fn new(
        key: &'static str,
        gql: &'static str,
        kind: Kind,
        about: &'static str,
    ) -> Self {
        Self {
            key,
            gql,
            kind,
            about,
        }
    }

    fn schema(&self) -> Value {
        match self.kind {
            Kind::Text | Kind::Markdown | Kind::Id => {
                json!({ "type": "string", "description": self.about })
            }
            Kind::Date => {
                json!({ "type": "string", "description": format!("{} (YYYY-MM-DD)", self.about) })
            }
            Kind::Ids => {
                json!({ "type": "array", "items": { "type": "string" }, "description": self.about })
            }
            Kind::Int => json!({ "type": "integer", "description": self.about }),
            Kind::Number => json!({ "type": "number", "description": self.about }),
            Kind::Bool => json!({ "type": "boolean", "description": self.about }),
            Kind::Choice(values) => {
                json!({ "type": "string", "enum": values, "description": self.about })
            }
            Kind::Priority => json!({
                "type": "integer",
                "enum": [0, 1, 2, 3, 4],
                "description": format!("{}: 0 none, 1 urgent, 2 high, 3 medium, 4 low", self.about)
            }),
        }
    }

    /// The value to send for this field, if any.
    fn value(&self, input: &Value, mode: Mode) -> Result<Option<Value>> {
        let Some(raw) = input.get(self.key) else {
            return Ok(None);
        };
        let clears = mode == Mode::Update;
        let blank = raw.as_str().is_some_and(|s| s.trim().is_empty());
        match (raw, self.kind) {
            (Value::Null, _) => Ok(clears.then_some(Value::Null)),
            (_, Kind::Id | Kind::Date) if blank => Ok(clears.then_some(Value::Null)),
            (_, kind) => self.convert(raw, kind).map(Some),
        }
    }

    fn convert(&self, raw: &Value, kind: Kind) -> Result<Value> {
        let key = self.key;
        let text = || {
            raw.as_str()
                .ok_or_else(|| eyre!("'{key}' must be a string"))
        };
        match kind {
            Kind::Text => text().map(|s| json!(s)),
            Kind::Markdown => text().map(|s| json!(unescape_newlines(s))),
            Kind::Id => text().map(|s| json!(s.trim())),
            Kind::Date => text().and_then(|s| {
                chrono::NaiveDate::parse_from_str(s.trim(), "%Y-%m-%d")
                    .map(|_| json!(s.trim()))
                    .map_err(|_| eyre!("'{key}' must be a date as YYYY-MM-DD"))
            }),
            Kind::Ids => string_list(raw, key).map(|ids| json!(ids)),
            Kind::Int => coerce_to_i64(raw)
                .map(|n| json!(n))
                .ok_or_else(|| eyre!("'{key}' must be a whole number")),
            Kind::Number => raw
                .as_f64()
                .or_else(|| raw.as_str().and_then(|s| s.trim().parse().ok()))
                .filter(|n: &f64| n.is_finite())
                .map(|n| json!(n))
                .ok_or_else(|| eyre!("'{key}' must be a number")),
            Kind::Bool => raw
                .as_bool()
                .map(|b| json!(b))
                .ok_or_else(|| eyre!("'{key}' must be true or false")),
            Kind::Choice(values) => text().and_then(|s| {
                values
                    .contains(&s)
                    .then(|| json!(s))
                    .ok_or_else(|| eyre!("'{key}' must be one of: {}", values.join(", ")))
            }),
            Kind::Priority => coerce_to_i64(raw)
                .filter(|p| (0..=4).contains(p))
                .map(|p| json!(p))
                .ok_or_else(|| {
                    eyre!("'{key}' must be 0 (none), 1 (urgent), 2 (high), 3 (medium) or 4 (low)")
                }),
        }
    }
}

/// The schema properties of `fields`.
pub(super) fn props(fields: &[Field]) -> Map<String, Value> {
    fields
        .iter()
        .map(|f| (f.key.to_string(), f.schema()))
        .collect()
}

/// The GraphQL input object `fields` make of `input`.
pub(super) fn input_of(fields: &[Field], input: &Value, mode: Mode) -> Result<Map<String, Value>> {
    fields
        .iter()
        .filter_map(|f| {
            f.value(input, mode)
                .transpose()
                .map(|v| v.map(|v| (f.gql.to_string(), v)))
        })
        .collect()
}

/// [`input_of`] for a change, refused when it changes nothing.
pub(super) fn changes(fields: &[Field], input: &Value) -> Result<Map<String, Value>> {
    let changes = input_of(fields, input, Mode::Update)?;
    match changes.is_empty() {
        true => Err(eyre!(
            "Nothing to change: give at least one of {}",
            fields.iter().map(|f| f.key).collect::<Vec<_>>().join(", ")
        )),
        false => Ok(changes),
    }
}

/// An object schema of `properties`, requiring `required`.
pub(super) fn object(properties: Map<String, Value>, required: &[&str]) -> Value {
    json!({ "type": "object", "properties": properties, "required": required })
}

pub(super) fn prop(kind: &str, description: &str) -> Value {
    json!({ "type": kind, "description": description })
}

pub(super) fn ids_prop(description: &str) -> Value {
    json!({ "type": "array", "items": { "type": "string" }, "description": description })
}

pub(super) fn with(mut base: Map<String, Value>, extra: &[(&str, Value)]) -> Map<String, Value> {
    base.extend(extra.iter().map(|(k, v)| (k.to_string(), v.clone())));
    base
}

pub(super) fn require_str<'a>(input: &'a Value, key: &str) -> Result<&'a str> {
    optional_str(input, key).ok_or_else(|| eyre!("'{key}' is required"))
}

pub(super) fn optional_str<'a>(input: &'a Value, key: &str) -> Option<&'a str> {
    input[key].as_str().map(str::trim).filter(|s| !s.is_empty())
}

/// `raw` as a list of non-empty strings.
pub(super) fn string_list(raw: &Value, key: &str) -> Result<Vec<String>> {
    raw.as_array()
        .ok_or_else(|| eyre!("'{key}' must be a list of strings"))?
        .iter()
        .map(|v| {
            v.as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .ok_or_else(|| eyre!("'{key}' must be a list of strings"))
        })
        .collect()
}

/// `input[key]` as a list, empty when left out.
pub(super) fn list_or_empty(input: &Value, key: &str) -> Result<Vec<String>> {
    match &input[key] {
        Value::Null => Ok(Vec::new()),
        raw => string_list(raw, key),
    }
}

/// A GraphQL operation: its root field, its typed arguments (each passed
/// as the variable of the same name) and what it selects. A mutation's
/// selection leaves out `success`, which [`Op::mutate`] adds and checks.
#[derive(Debug, Clone, Copy)]
pub(super) struct Op {
    pub field: &'static str,
    args: &'static [(&'static str, &'static str)],
    select: &'static str,
}

impl Op {
    pub(super) const fn new(
        field: &'static str,
        args: &'static [(&'static str, &'static str)],
        select: &'static str,
    ) -> Self {
        Self {
            field,
            args,
            select,
        }
    }

    pub(super) fn document(&self, kind: &str) -> String {
        let join = |f: &dyn Fn(&(&str, &str)) -> String| {
            self.args.iter().map(f).collect::<Vec<_>>().join(", ")
        };
        let selection = match kind {
            "mutation" => format!("success {}", self.select),
            _ => self.select.to_string(),
        };
        match self.args.is_empty() {
            true => format!("{kind} {{ {} {{ {selection} }} }}", self.field),
            false => format!(
                "{kind}({}) {{ {}({}) {{ {selection} }} }}",
                join(&|(n, t)| format!("${n}: {t}")),
                self.field,
                join(&|(n, _)| format!("{n}: ${n}")),
            ),
        }
    }

    /// Run the mutation: what its payload carries besides `success`, or an
    /// error naming it when Linear says it didn't succeed.
    pub(super) async fn mutate(&self, client: &LinearClient, variables: Value) -> Result<Value> {
        let data = client.mutate(&self.document("mutation"), variables).await?;
        let mut payload = data.get(self.field).cloned().unwrap_or(Value::Null);
        match payload["success"].as_bool() {
            Some(true) => {
                let rest = payload
                    .as_object_mut()
                    .map(|map| {
                        map.remove("success");
                        std::mem::take(map)
                    })
                    .unwrap_or_default();
                Ok(match rest.len() {
                    1 => rest.into_iter().next().map(|(_, v)| v).unwrap_or_default(),
                    _ => Value::Object(rest),
                })
            }
            _ => Err(eyre!("Linear didn't complete {}", self.field)),
        }
    }

    /// Run the query: what its root field answers, or an error saying
    /// nothing was found.
    pub(super) async fn query(&self, client: &LinearClient, variables: Value) -> Result<Value> {
        let data = client.query(&self.document("query"), variables).await?;
        match data.get(self.field).cloned().unwrap_or(Value::Null) {
            Value::Null => Err(eyre!("Linear found no {}", self.field)),
            found => Ok(found),
        }
    }
}

/// The fields of a written answer that hold text other people wrote, each
/// wrapped as outside content wherever it sits.
const OUTSIDE_TEXT: &[&str] = &["description", "content", "body"];

pub(super) fn fenced(value: Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(k, v)| {
                    let v = match v {
                        Value::String(s) if OUTSIDE_TEXT.contains(&k.as_str()) && !s.is_empty() => {
                            Value::String(
                                wrap_external_content(&s, &format!("Linear {k}")).wrapped_content,
                            )
                        }
                        v => fenced(v),
                    };
                    (k, v)
                })
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.into_iter().map(fenced).collect()),
        v => v,
    }
}

/// A write's answer: `value` under `key`, fenced.
pub(super) fn done(key: &str, value: Value) -> Value {
    json!({ "success": true, key: fenced(value) })
}

/// A Linear connection's page: its nodes under `key`, how many, and the
/// cursor of the next page when there is one.
pub(super) fn page(connection: &Value, key: &str) -> Value {
    let nodes = connection["nodes"].clone();
    let info = &connection["pageInfo"];
    json!({
        "count": nodes.as_array().map_or(0, Vec::len),
        key: fenced(nodes),
        "next_cursor": info["hasNextPage"].as_bool().unwrap_or(false).then(|| info["endCursor"].clone()),
    })
}

/// The paging inputs of a list of at most `max`, `default` a page.
pub(super) fn page_props(default: u64, max: u64) -> Map<String, Value> {
    Map::from_iter([
        (
            "limit".to_string(),
            json!({ "type": "integer", "minimum": 1, "maximum": max, "description": format!("How many (default {default}, at most {max})") }),
        ),
        (
            "after".to_string(),
            prop(
                "string",
                "The `next_cursor` of the page before, for the next page",
            ),
        ),
        (
            "include_archived".to_string(),
            prop(
                "boolean",
                "Include archived and trashed ones (default false)",
            ),
        ),
    ])
}

/// The paging variables of a list of at most `max`, `default` a page.
pub(super) fn page_vars(input: &Value, default: u64, max: u64) -> Map<String, Value> {
    Map::from_iter([
        (
            "first".to_string(),
            json!(coerce_to_u64(&input["limit"])
                .unwrap_or(default)
                .clamp(1, max)),
        ),
        ("after".to_string(), json!(optional_str(input, "after"))),
        (
            "includeArchived".to_string(),
            json!(input["include_archived"].as_bool().unwrap_or(false)),
        ),
    ])
}

/// A filter of the parts given, `null` when none is.
pub(super) fn filter(parts: impl IntoIterator<Item = Option<(&'static str, Value)>>) -> Value {
    let map: Map<String, Value> = parts
        .into_iter()
        .flatten()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
    match map.is_empty() {
        true => Value::Null,
        false => Value::Object(map),
    }
}

/// `{ <key>: { id: { eq: <input[from]> } } }` when `from` is given.
pub(super) fn by_id_of(
    input: &Value,
    from: &str,
    key: &'static str,
) -> Option<(&'static str, Value)> {
    optional_str(input, from).map(|id| (key, json!({ "id": { "eq": id } })))
}

pub(super) fn is_uuid(raw: &str) -> bool {
    uuid::Uuid::parse_str(raw).is_ok()
}

/// What can be looked up by its URL as well as its id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Entity {
    Project,
    Document,
    Initiative,
}

impl Entity {
    fn field(self) -> &'static str {
        match self {
            Self::Project => "project",
            Self::Document => "document",
            Self::Initiative => "initiative",
        }
    }
}

/// The short id in a Linear URL of `entity`: the part after the last `-`
/// of the path segment after `/project/`, `/document/` or `/initiative/`.
pub(super) fn slug_of(url: &str, entity: Entity) -> Option<&str> {
    let path = url
        .strip_prefix("https://linear.app/")
        .or_else(|| url.strip_prefix("http://linear.app/"))?;
    let path = path.split(['?', '#']).next()?;
    let mut segments = path.split('/');
    segments.find(|s| *s == entity.field())?;
    segments
        .next()
        .and_then(|s| s.rsplit('-').next())
        .filter(|slug| !slug.is_empty() && slug.chars().all(|c| c.is_ascii_alphanumeric()))
}

/// How a tool names what it acts on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Ref {
    /// A ticket, by `identifier` (`ENG-12`) or UUID.
    Issue,
    /// Anything else by its UUID, under `id`; the noun says what it is.
    Id(&'static str),
    /// Under `id`: a UUID, a slug or a Linear URL.
    Url(Entity),
}

impl Ref {
    pub(super) fn key(self) -> &'static str {
        match self {
            Self::Issue => "identifier",
            Self::Id(_) | Self::Url(_) => "id",
        }
    }

    pub(super) fn prop(self) -> Value {
        match self {
            Self::Issue => prop("string", "The ticket's identifier, e.g. 'ENG-12'"),
            Self::Id(noun) => prop("string", &format!("The {noun}'s id")),
            Self::Url(entity) => prop(
                "string",
                &format!("The {}'s id, slug or Linear URL", entity.field()),
            ),
        }
    }

    /// What names it in a read: a slug Linear finds as well as an id.
    pub(super) fn lookup(self, input: &Value) -> Result<String> {
        let raw = require_str(input, self.key())?;
        Ok(match self {
            Self::Url(entity) => slug_of(raw, entity).unwrap_or(raw),
            Self::Issue | Self::Id(_) => raw,
        }
        .to_string())
    }

    /// Its UUID, for a write.
    pub(super) async fn resolve(self, client: &LinearClient, input: &Value) -> Result<String> {
        let named = self.lookup(input)?;
        match self {
            _ if is_uuid(&named) => Ok(named),
            Self::Issue => issue_ids(client, &[named])
                .await
                .map(|mut ids| ids.remove(0)),
            Self::Url(entity) => entity_id(client, entity, &named).await,
            Self::Id(_) => Ok(named),
        }
    }
}

async fn entity_id(client: &LinearClient, entity: Entity, named: &str) -> Result<String> {
    let document = format!(
        "query($id: String!) {{ {}(id: $id) {{ id }} }}",
        entity.field()
    );
    client.query(&document, json!({ "id": named })).await?[entity.field()]["id"]
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| eyre!("No {} '{named}' was found", entity.field()))
}

/// The most tickets one call changes, as Linear's batch update allows.
pub(super) const MAX_BATCH: usize = 50;

/// The UUIDs of 1 to [`MAX_BATCH`] tickets named by identifier or UUID,
/// each once and in order, read in one query.
pub(super) async fn issue_ids(client: &LinearClient, named: &[String]) -> Result<Vec<String>> {
    let mut seen = HashSet::new();
    let named: Vec<&str> = named
        .iter()
        .map(String::as_str)
        .filter(|n| seen.insert(*n))
        .collect();
    match named.len() {
        0 => return Err(eyre!("Name at least one ticket")),
        n if n > MAX_BATCH => {
            return Err(eyre!(
                "{n} tickets is more than the {MAX_BATCH} one call can change"
            ))
        }
        _ => {}
    }
    if named.iter().all(|n| is_uuid(n)) {
        return Ok(named.into_iter().map(str::to_string).collect());
    }
    let params = (0..named.len())
        .map(|i| format!("$t{i}: String!"))
        .collect::<Vec<_>>()
        .join(", ");
    let fields = (0..named.len())
        .map(|i| format!("t{i}: issue(id: $t{i}) {{ id }}"))
        .collect::<Vec<_>>()
        .join(" ");
    let variables: Map<String, Value> = named
        .iter()
        .enumerate()
        .map(|(i, n)| (format!("t{i}"), json!(n)))
        .collect();
    let data = client
        .query(
            &format!("query({params}) {{ {fields} }}"),
            Value::Object(variables),
        )
        .await?;
    named
        .iter()
        .enumerate()
        .map(|(i, n)| {
            data[format!("t{i}")]["id"]
                .as_str()
                .map(str::to_string)
                .ok_or_else(|| eyre!("Ticket '{n}' wasn't found"))
        })
        .collect()
}

/// The arguments of Linear's `issueBatchUpdate`.
pub(super) const BATCH_ARGS: &[(&str, &str)] =
    &[("ids", "[UUID!]!"), ("input", "IssueUpdateInput!")];

/// Change every ticket the call's `identifiers` names with `input`, all or
/// none, through `op` (an `issueBatchUpdate`), answering the tickets as it
/// selects them.
pub(super) async fn batch_update(call: &Call, op: Op, input: Value) -> Result<Value> {
    let named = string_list(&call.input["identifiers"], "identifiers")?;
    let ids = issue_ids(&call.client, &named).await?;
    let issues = op
        .mutate(&call.client, json!({ "ids": ids, "input": input }))
        .await?;
    Ok(json!({
        "success": true,
        "count": issues.as_array().map_or(0, Vec::len),
        "issues": issues,
    }))
}

/// A tool that runs `op` on the one thing `target` names, answering what
/// it returns under `key`.
pub(super) fn by_id(
    name: &'static str,
    description: &'static str,
    access: Access,
    op: Op,
    target: Ref,
    key: &'static str,
) -> ToolSpec {
    ToolSpec::new(
        name,
        description,
        access,
        object(
            Map::from_iter([(target.key().to_string(), target.prop())]),
            &[target.key()],
        ),
        handler(move |call: Call| async move {
            let id = target.resolve(&call.client, &call.input).await?;
            Ok(done(
                key,
                op.mutate(&call.client, json!({ "id": id })).await?,
            ))
        }),
    )
}

/// A tool that makes something of `fields` through `op`.
pub(super) fn create(
    name: &'static str,
    description: &'static str,
    op: Op,
    fields: &'static [Field],
    required: &'static [&'static str],
    key: &'static str,
) -> ToolSpec {
    ToolSpec::new(
        name,
        description,
        Access::Writes,
        object(props(fields), required),
        handler(move |call: Call| async move {
            required
                .iter()
                .try_for_each(|k| require_present(&call.input, k))?;
            let input = input_of(fields, &call.input, Mode::Create)?;
            Ok(done(
                key,
                op.mutate(&call.client, json!({ "input": input })).await?,
            ))
        }),
    )
}

/// A tool that changes `fields` of the one thing `target` names through
/// `op`.
pub(super) fn update(
    name: &'static str,
    description: &'static str,
    op: Op,
    target: Ref,
    fields: &'static [Field],
    key: &'static str,
) -> ToolSpec {
    ToolSpec::new(
        name,
        description,
        Access::Writes,
        object(
            with(props(fields), &[(target.key(), target.prop())]),
            &[target.key()],
        ),
        handler(move |call: Call| async move {
            let input = changes(fields, &call.input)?;
            let id = target.resolve(&call.client, &call.input).await?;
            Ok(done(
                key,
                op.mutate(&call.client, json!({ "id": id, "input": input }))
                    .await?,
            ))
        }),
    )
}

fn require_present(input: &Value, key: &str) -> Result<()> {
    match &input[key] {
        Value::Null => Err(eyre!("'{key}' is required")),
        Value::String(s) if s.trim().is_empty() => Err(eyre!("'{key}' is required")),
        Value::Array(a) if a.is_empty() => Err(eyre!("'{key}' is required")),
        _ => Ok(()),
    }
}

/// A paged list read through `op`, of at most `max` a page, filtered by
/// what `filter_of` makes of the input.
pub(super) fn list(
    name: &'static str,
    description: &'static str,
    op: Op,
    filters: Map<String, Value>,
    (default, max): (u64, u64),
    filter_of: fn(&Call) -> Result<Value>,
    key: &'static str,
) -> ToolSpec {
    ToolSpec::new(
        name,
        description,
        Access::Reads,
        object(
            filters
                .into_iter()
                .chain(page_props(default, max))
                .collect(),
            &[],
        ),
        handler(move |call: Call| async move {
            let mut variables = page_vars(&call.input, default, max);
            variables.insert("filter".to_string(), filter_of(&call)?);
            Ok(page(
                &op.query(&call.client, Value::Object(variables)).await?,
                key,
            ))
        }),
    )
}

/// A read of the one thing `target` names through `op`, under `key`.
pub(super) fn get(
    name: &'static str,
    description: &'static str,
    op: Op,
    target: Ref,
    key: &'static str,
) -> ToolSpec {
    ToolSpec::new(
        name,
        description,
        Access::Reads,
        object(
            Map::from_iter([(target.key().to_string(), target.prop())]),
            &[target.key()],
        ),
        handler(move |call: Call| async move {
            let id = target.lookup(&call.input)?;
            Ok(json!({ key: fenced(op.query(&call.client, json!({ "id": id })).await?) }))
        }),
    )
}
