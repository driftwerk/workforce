//! The shapes a FreeAgent tool is declared in: what it may do to the books
//! ([`Access`]), its schema, and the handler that calls FreeAgent. Most tools
//! are one REST call on a resource ([`Resource`]) and are built from it, so
//! the path, query, body and schema of each come from one declaration.

use std::future::Future;
use std::sync::Arc;

use eyre::{eyre, Result};
use futures::future::BoxFuture;
use futures::FutureExt;
use reqwest::Method;
use serde_json::{json, Map, Value};

use workforce_agent::security::external_content::wrap_external_content;
use workforce_agent::tools::view::ViewSpec;

use super::super::client::{clamp_page, clamp_per_page, FreeAgentClient, Payload};
use crate::adapters::utils::coerce_to_u64;

pub(super) type Handler =
    Box<dyn Fn(Arc<FreeAgentClient>, Value) -> BoxFuture<'static, Result<Value>> + Send + Sync>;

/// `f` as a [`Handler`].
pub(super) fn handler<F, Fut>(f: F) -> Handler
where
    F: Fn(Arc<FreeAgentClient>, Value) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<Value>> + Send + 'static,
{
    Box::new(move |client, input| f(client, input).boxed())
}

/// What a tool may do to the books.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Access {
    /// Only reads: runs freely.
    Reads,
    /// Changes the books: a person approves it first.
    Writes,
    /// Reads on a `GET`, and writes on any other `method`.
    ByMethod,
}

impl Access {
    pub(super) fn reads(self, input: &Value) -> bool {
        match self {
            Self::Reads => true,
            Self::Writes => false,
            Self::ByMethod => input["method"]
                .as_str()
                .is_some_and(|m| m.trim().eq_ignore_ascii_case("GET")),
        }
    }

    pub(super) fn policy_action(self) -> &'static str {
        match self {
            Self::Reads => "allow",
            Self::Writes | Self::ByMethod => "require_approval",
        }
    }
}

pub(super) struct ToolSpec {
    pub name: &'static str,
    pub description: &'static str,
    pub schema: Value,
    pub access: Access,
    pub handler: Handler,
    /// How an approval card shows a call; `None` describes it from its
    /// name and schema.
    pub view: Option<ViewSpec>,
}

impl ToolSpec {
    pub(super) fn read(
        name: &'static str,
        description: &'static str,
        schema: Value,
        handler: Handler,
    ) -> Self {
        Self {
            name,
            description,
            schema,
            access: Access::Reads,
            handler,
            view: None,
        }
    }

    pub(super) fn write(
        name: &'static str,
        description: &'static str,
        schema: Value,
        handler: Handler,
    ) -> Self {
        Self {
            name,
            description,
            schema,
            access: Access::Writes,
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

/// The connection a FreeAgent call acts on: the business it names.
pub(super) const CONNECTION: &[&str] = &["/workspace"];

/// A FreeAgent collection: its path, the singular name its request body
/// and answers are keyed by (`invoices`, `invoice`), and what names one
/// (an id, a VAT return's period end).
#[derive(Debug, Clone, Copy)]
pub(super) struct Resource {
    pub collection: &'static str,
    pub singular: &'static str,
    key: &'static str,
}

impl Resource {
    pub(super) const fn new(collection: &'static str, singular: &'static str) -> Self {
        Self {
            collection,
            singular,
            key: "id",
        }
    }

    /// One named by `key` rather than an id.
    pub(super) const fn keyed_by(self, key: &'static str) -> Self {
        Self { key, ..self }
    }

    fn noun(self) -> String {
        self.singular.replace('_', " ")
    }

    pub(super) fn source(self) -> String {
        format!("freeagent_{}", self.singular)
    }

    pub(super) fn list_source(self) -> String {
        format!("freeagent_{}", self.collection)
    }

    pub(super) fn item_path(self, id: &str) -> String {
        format!("/{}/{id}", self.collection)
    }

    pub(super) fn id_prop(self) -> Value {
        json!({
            "type": "string",
            "description": format!("The {}'s {}, or its full FreeAgent `url`", self.noun(), self.key)
        })
    }
}

/// One query parameter a tool passes through to FreeAgent under the same name.
#[derive(Debug, Clone)]
pub(super) struct Param {
    pub key: &'static str,
    pub schema: Value,
    pub required: bool,
}

impl Param {
    fn new(key: &'static str, schema: Value) -> Self {
        Self {
            key,
            schema,
            required: false,
        }
    }

    pub(super) fn text(key: &'static str, description: &str) -> Self {
        Self::new(key, json!({ "type": "string", "description": description }))
    }

    pub(super) fn choice(key: &'static str, values: &[&str], description: &str) -> Self {
        Self::new(
            key,
            json!({ "type": "string", "enum": values, "description": description }),
        )
    }

    pub(super) fn view(values: &[&str]) -> Self {
        Self::choice("view", values, "Which records to list")
    }

    pub(super) fn sort(values: &[&str]) -> Self {
        Self::text(
            "sort",
            &format!(
                "Sort by {}; prefix `-` for descending",
                values
                    .iter()
                    .map(|v| format!("`{v}`"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        )
    }

    pub(super) fn date(key: &'static str, label: &str) -> Self {
        Self::text(key, &format!("{label} (YYYY-MM-DD)"))
    }

    pub(super) fn url(key: &'static str, label: &str) -> Self {
        Self::text(key, &format!("{label}: the full FreeAgent `url`"))
    }

    pub(super) fn flag(key: &'static str, description: &str) -> Self {
        Self::new(
            key,
            json!({ "type": "boolean", "description": description }),
        )
    }

    pub(super) fn from_to() -> Vec<Self> {
        vec![
            Self::date("from_date", "Earliest date"),
            Self::date("to_date", "Latest date"),
        ]
    }

    pub(super) fn updated_since() -> Self {
        Self::text(
            "updated_since",
            "Only records changed since this ISO 8601 time, e.g. 2026-01-31T09:00:00Z",
        )
    }

    pub(super) fn required(self) -> Self {
        Self {
            required: true,
            ..self
        }
    }
}

/// A scalar input as FreeAgent reads it on a query string; `None` for one
/// left out or empty.
pub(super) fn query_value(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => Some(s.trim().to_string()).filter(|s| !s.is_empty()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

fn params_query(input: &Value, params: &[Param]) -> Result<Vec<(&'static str, String)>> {
    params
        .iter()
        .filter_map(|p| match (query_value(&input[p.key]), p.required) {
            (Some(v), _) => Some(Ok((p.key, v))),
            (None, true) => Some(Err(eyre!("'{}' is required", p.key))),
            (None, false) => None,
        })
        .collect()
}

fn paging(input: &Value) -> [(&'static str, String); 2] {
    [
        (
            "page",
            clamp_page(coerce_to_u64(&input["page"])).to_string(),
        ),
        (
            "per_page",
            clamp_per_page(coerce_to_u64(&input["per_page"])).to_string(),
        ),
    ]
}

fn paging_props() -> Map<String, Value> {
    Map::from_iter([
        (
            "page".to_string(),
            json!({ "type": "integer", "minimum": 1, "description": "1-based page number" }),
        ),
        (
            "per_page".to_string(),
            json!({ "type": "integer", "minimum": 1, "maximum": 100, "description": "Rows per page (max 100, default 25)" }),
        ),
    ])
}

/// An object schema of `properties`, requiring `required`.
pub(super) fn object(properties: Map<String, Value>, required: &[&str]) -> Value {
    match required.is_empty() {
        true => json!({ "type": "object", "properties": properties }),
        false => json!({ "type": "object", "properties": properties, "required": required }),
    }
}

/// `params` as schema properties, and the keys among them that are required.
fn param_props(params: &[Param]) -> (Map<String, Value>, Vec<&'static str>) {
    (
        params
            .iter()
            .map(|p| (p.key.to_string(), p.schema.clone()))
            .collect(),
        params
            .iter()
            .filter(|p| p.required)
            .map(|p| p.key)
            .collect(),
    )
}

/// `schema` with `description`.
pub(super) fn described(mut schema: Value, description: &str) -> Value {
    schema["description"] = json!(description);
    schema
}

/// Serialise a FreeAgent response and wrap it so every field that crosses the
/// trust boundary carries injection markers.
pub(super) fn wrap_payload(value: Value, source: &str) -> Value {
    let rendered = serde_json::to_string(&value).unwrap_or_default();
    let wrapped = wrap_external_content(&rendered, source).wrapped_content;
    json!({ "source": source, "data": wrapped })
}

/// A response worth reading wrapped; an empty one as what was done.
pub(super) fn answer(value: Value, source: &str, done: impl FnOnce() -> String) -> Value {
    match value {
        Value::Null => json!({ "done": done() }),
        value => wrap_payload(value, source),
    }
}

pub(super) fn require_str<'a>(input: &'a Value, key: &str) -> Result<&'a str> {
    input[key]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| eyre!("'{key}' is required"))
}

pub(super) fn require_object(input: &Value, key: &str) -> Result<Value> {
    Some(&input[key])
        .filter(|v| v.is_object())
        .cloned()
        .ok_or_else(|| eyre!("'{key}' must be a JSON object matching the FreeAgent payload"))
}

/// FreeAgent resource ids are full API URLs in responses; tools accept either
/// a full URL or a bare id and address the endpoint by the trailing segment,
/// which must be a plain word so it can't reach another path.
pub(super) fn resource_id(raw: &str) -> Result<&str> {
    raw.trim()
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .filter(|id| is_segment(id))
        .ok_or_else(|| eyre!("'{raw}' is not a FreeAgent id or url"))
}

/// Whether `s` is one plain path segment: letters, digits, `-` and `_`.
pub(super) fn is_segment(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
}

pub(super) fn item_id(input: &Value, key: &str) -> Result<String> {
    resource_id(require_str(input, key)?).map(str::to_string)
}

fn body_prop(resource: Resource, fields: &str) -> Value {
    json!({
        "type": "object",
        "description": format!("The FreeAgent {} object: {fields}", resource.noun()),
    })
}

/// A paged list of `resource`, filtered by `params`.
pub(super) fn list(
    name: &'static str,
    description: &'static str,
    resource: Resource,
    params: Vec<Param>,
) -> ToolSpec {
    let (mut props, required) = param_props(&params);
    props.extend(paging_props());
    ToolSpec::read(
        name,
        description,
        object(props, &required),
        handler(move |c, input| {
            let params = params.clone();
            async move {
                let query: Vec<_> = paging(&input)
                    .into_iter()
                    .chain(params_query(&input, &params)?)
                    .collect();
                let path = format!("/{}", resource.collection);
                Ok(wrap_payload(
                    c.get_paged(&path, &query).await?,
                    &resource.list_source(),
                ))
            }
        }),
    )
}

/// One unpaged read of `path`, filtered by `params`.
pub(super) fn report(
    name: &'static str,
    description: &'static str,
    path: &'static str,
    source: &'static str,
    params: Vec<Param>,
) -> ToolSpec {
    let (props, required) = param_props(&params);
    ToolSpec::read(
        name,
        description,
        object(props, &required),
        handler(move |c, input| {
            let params = params.clone();
            async move {
                let query = params_query(&input, &params)?;
                Ok(wrap_payload(c.get(path, &query).await?, source))
            }
        }),
    )
}

/// One `resource` by id, with optional `params`.
pub(super) fn get(
    name: &'static str,
    description: &'static str,
    resource: Resource,
    params: Vec<Param>,
) -> ToolSpec {
    let (mut props, mut required) = param_props(&params);
    props.insert("id".to_string(), resource.id_prop());
    required.push("id");
    ToolSpec::read(
        name,
        description,
        object(props, &required),
        handler(move |c, input| {
            let params = params.clone();
            async move {
                let id = item_id(&input, "id")?;
                let query = params_query(&input, &params)?;
                Ok(wrap_payload(
                    c.get(&resource.item_path(&id), &query).await?,
                    &resource.source(),
                ))
            }
        }),
    )
}

/// Create a `resource` from the object under its singular key; `params` ride
/// the query string (a task's `project`).
pub(super) fn create(
    name: &'static str,
    description: &'static str,
    resource: Resource,
    fields: &'static str,
    params: Vec<Param>,
) -> ToolSpec {
    create_with(
        name,
        description,
        resource,
        body_prop(resource, fields),
        params,
    )
}

/// [`create`] with a schema of its own for the body.
pub(super) fn create_with(
    name: &'static str,
    description: &'static str,
    resource: Resource,
    body_schema: Value,
    params: Vec<Param>,
) -> ToolSpec {
    let (mut props, mut required) = param_props(&params);
    props.insert(resource.singular.to_string(), body_schema);
    required.push(resource.singular);
    ToolSpec::write(
        name,
        description,
        object(props, &required),
        handler(move |c, input| {
            let params = params.clone();
            async move {
                let body = require_object(&input, resource.singular)?;
                let query = params_query(&input, &params)?;
                let created = c
                    .send(
                        Method::POST,
                        &format!("/{}", resource.collection),
                        &query,
                        Payload::Json(json!({ resource.singular: body })),
                    )
                    .await?;
                Ok(answer(created, &resource.source(), || {
                    format!("created the {}", resource.noun())
                }))
            }
        }),
    )
}

/// Change the fields of one `resource` given under its singular key.
pub(super) fn update(
    name: &'static str,
    description: &'static str,
    resource: Resource,
    fields: &'static str,
) -> ToolSpec {
    update_with(name, description, resource, body_prop(resource, fields))
}

/// [`update`] with a schema of its own for the body.
pub(super) fn update_with(
    name: &'static str,
    description: &'static str,
    resource: Resource,
    body_schema: Value,
) -> ToolSpec {
    let props = Map::from_iter([
        ("id".to_string(), resource.id_prop()),
        (resource.singular.to_string(), body_schema),
    ]);
    ToolSpec::write(
        name,
        description,
        object(props, &["id", resource.singular]),
        handler(move |c, input| async move {
            let id = item_id(&input, "id")?;
            let body = require_object(&input, resource.singular)?;
            let path = resource.item_path(&id);
            let updated = c.put(&path, json!({ resource.singular: body })).await?;
            Ok(answer(updated, &resource.source(), || {
                format!("updated {path}")
            }))
        }),
    )
}

/// Delete one `resource`.
pub(super) fn delete(
    name: &'static str,
    description: &'static str,
    resource: Resource,
) -> ToolSpec {
    ToolSpec::write(
        name,
        description,
        object(
            Map::from_iter([("id".to_string(), resource.id_prop())]),
            &["id"],
        ),
        handler(move |c, input| async move {
            let path = resource.item_path(&item_id(&input, "id")?);
            let deleted = c.delete(&path).await?;
            Ok(answer(deleted, &resource.source(), || {
                format!("deleted {path}")
            }))
        }),
    )
}

/// Move one `resource` through one of its `transitions`
/// (`PUT /{collection}/:id/transitions/{transition}`).
pub(super) fn transition(
    name: &'static str,
    description: &'static str,
    resource: Resource,
    transitions: &'static [&'static str],
) -> ToolSpec {
    let props = Map::from_iter([
        ("id".to_string(), resource.id_prop()),
        (
            "transition".to_string(),
            json!({ "type": "string", "enum": transitions, "description": "The status change to make" }),
        ),
    ]);
    ToolSpec::write(
        name,
        description,
        object(props, &["id", "transition"]),
        handler(move |c, input| async move {
            let id = item_id(&input, "id")?;
            let transition = require_str(&input, "transition")?;
            let transition = transitions
                .iter()
                .find(|t| **t == transition)
                .ok_or_else(|| {
                    eyre!(
                        "'transition' must be one of {}, not '{transition}'",
                        transitions.join(", ")
                    )
                })?;
            let path = format!("{}/transitions/{transition}", resource.item_path(&id));
            let moved = c.send(Method::PUT, &path, &[], Payload::None).await?;
            Ok(answer(moved, &resource.source(), || {
                format!("{transition} on {}", resource.item_path(&id))
            }))
        }),
    )
}

/// Make the next record from an existing one (`POST /{collection}/:id/duplicate`).
pub(super) async fn duplicate(c: &FreeAgentClient, resource: Resource, id: &str) -> Result<Value> {
    let path = format!("{}/duplicate", resource.item_path(id));
    c.send(Method::POST, &path, &[], Payload::None).await
}
