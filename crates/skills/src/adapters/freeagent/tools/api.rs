//! `freeagent.api` — any FreeAgent endpoint the named tools don't cover,
//! with the business's connection. A `GET` only reads; any other method
//! changes the books and is held for a person.

use eyre::{eyre, Result};
use reqwest::Method;
use serde_json::{json, Map, Value};

use super::super::client::Payload;
use super::spec::{answer, handler, is_segment, object, query_value, Access, ToolSpec};

pub(super) const NAME: &str = "freeagent.api";

/// The OAuth endpoints under the API root, which no call may reach.
const OAUTH_SEGMENTS: &[&str] = &["approve_app", "token_endpoint"];

/// The method a call names: FreeAgent takes no other.
pub(super) fn method(input: &Value) -> Result<Method> {
    match input["method"]
        .as_str()
        .unwrap_or_default()
        .trim()
        .to_ascii_uppercase()
        .as_str()
    {
        "GET" => Ok(Method::GET),
        "POST" => Ok(Method::POST),
        "PUT" => Ok(Method::PUT),
        "DELETE" => Ok(Method::DELETE),
        other => Err(eyre!(
            "'method' must be GET, POST, PUT or DELETE, not '{other}'"
        )),
    }
}

/// `path` as one under the API root: `/`-separated plain segments (letters,
/// digits, `-`, `_`), so no host, scheme, query, escape or dot segment can
/// ride it, and never the OAuth endpoints.
pub(super) fn checked_path(path: &str) -> Result<String> {
    let trimmed = path.trim();
    let rest = trimmed.strip_prefix('/').ok_or_else(|| {
        eyre!("'path' must start with '/' and be relative to the API root, e.g. /invoices/123")
    })?;
    let segments: Vec<&str> = rest.strip_suffix('/').unwrap_or(rest).split('/').collect();
    if !segments.iter().all(|s| is_segment(s)) {
        return Err(eyre!(
            "'path' may hold only letters, digits, '-', '_' and single '/' separators (put \
             query parameters in 'query'): '{trimmed}'"
        ));
    }
    if OAUTH_SEGMENTS.contains(&segments[0]) {
        return Err(eyre!("'path' may not reach FreeAgent's OAuth endpoints"));
    }
    Ok(format!("/{}", segments.join("/")))
}

fn query(input: &Value) -> Result<Vec<(String, String)>> {
    input["query"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(k, v)| {
            query_value(v).map(|v| (k.clone(), v)).ok_or_else(|| {
                eyre!("query parameter '{k}' must be a non-empty string, number or boolean")
            })
        })
        .collect()
}

pub(super) fn spec() -> ToolSpec {
    let props = Map::from_iter([
        (
            "method".to_string(),
            json!({ "type": "string", "enum": ["GET", "POST", "PUT", "DELETE"], "description": "GET reads; POST, PUT and DELETE change the books and are approved by a person first" }),
        ),
        (
            "path".to_string(),
            json!({ "type": "string", "description": "Path under the API root (https://api.freeagent.com/v2), e.g. /notes or /invoices/123/transitions/mark_as_sent; no host and no query string" }),
        ),
        (
            "query".to_string(),
            json!({ "type": "object", "description": "Query parameters, e.g. {\"contact\": \"https://api.freeagent.com/v2/contacts/1\", \"page\": 2}" }),
        ),
        (
            "body".to_string(),
            json!({ "type": "object", "description": "JSON body for POST and PUT, rooted at the resource's singular name, e.g. {\"note\": {\"note\": \"…\"}}" }),
        ),
    ]);
    ToolSpec {
        name: NAME,
        description: "Call any FreeAgent API endpoint (https://dev.freeagent.com/docs) that the \
            named freeagent.* tools don't cover: notes, price list items, properties, payroll, \
            corporation tax and self assessment returns, account locks, sales tax periods. \
            Prefer a named tool when one exists; use the *_pdf_get tools for PDFs. GET only \
            reads; POST, PUT and DELETE change the books and are approved by a person first. \
            Resources are referenced by their full `url`.",
        schema: object(props, &["method", "path"]),
        access: Access::ByMethod,
        handler: handler(|c, input| async move {
            let method = method(&input)?;
            let path = checked_path(input["path"].as_str().unwrap_or_default())?;
            let pairs = query(&input)?;
            let query: Vec<(&str, String)> =
                pairs.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
            let payload = match (&method, &input["body"]) {
                (&Method::POST | &Method::PUT, body @ Value::Object(_)) => {
                    Payload::Json(body.clone())
                }
                (&Method::POST | &Method::PUT, Value::Null) => Payload::None,
                (&Method::POST | &Method::PUT, _) => {
                    return Err(eyre!("'body' must be a JSON object"))
                }
                (_, Value::Null) => Payload::None,
                (m, _) => return Err(eyre!("a {m} takes no 'body'")),
            };
            let answered = c.send(method.clone(), &path, &query, payload).await?;
            Ok(answer(answered, "freeagent_api", || {
                format!("{method} {path}")
            }))
        }),
    }
}
