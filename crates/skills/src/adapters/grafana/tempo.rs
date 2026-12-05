use std::cmp::Reverse;
use std::collections::BTreeSet;

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use chrono::{DateTime, Duration, Utc};
use serde_json::{json, Map, Value};

use super::client::GrafanaError::{self, NotFound};
use super::client::{checked_query, checked_trace_id, hex, Kind, Session};
use super::query::{
    bounded, clipped, cut, fenced, present, rfc3339_nanos, text, Reply, Window, MAX_TEXT_CHARS,
};
use crate::adapters::utils::coerce_to_i64;

pub const SOURCE: &str = "grafana_tempo";

const MAX_ATTRIBUTES: usize = 20;
const MAX_ATTRIBUTE_CHARS: usize = 300;
const MAX_EXCEPTION_CHARS: usize = 1_000;
const KEPT_ATTRIBUTES: [&str; 8] = [
    "error",
    "exception",
    "http",
    "url",
    "db",
    "rpc",
    "messaging",
    "server",
];

pub async fn search(
    session: &Session,
    input: &Value,
    now: DateTime<Utc>,
) -> Result<Reply, GrafanaError> {
    let query = text(input, "query").map_or(Ok("{}"), checked_query)?;
    let window = Window::read(input, Duration::hours(1), now)?;
    let limit = bounded(input, "limit", 20, 100);
    let spans_per_set = bounded(input, "spans_per_set", 3, 10);
    let uid = session
        .datasource(text(input, "datasource"), Kind::Tempo)
        .await?;
    let params = [
        ("q", query.to_string()),
        ("start", window.from.timestamp().to_string()),
        ("end", window.to.timestamp().to_string()),
        ("limit", limit.to_string()),
        ("spss", spans_per_set.to_string()),
    ];
    let body = session.proxy(&uid, "api/search", &params).await?;
    let traces: Vec<Value> = body["traces"]
        .as_array()
        .into_iter()
        .flatten()
        .map(found_trace)
        .collect();
    Ok(match traces.is_empty() {
        true => Reply::Nothing(format!("No traces matched {query} {}", window.said())),
        false => Reply::Found(fenced(
            SOURCE,
            [("traces_returned", json!(traces.len()))]
                .into_iter()
                .chain(window.facts()),
            &Value::Array(traces),
        )),
    })
}

fn found_trace(trace: &Value) -> Value {
    let sets = trace["spanSets"]
        .as_array()
        .cloned()
        .or_else(|| trace.get("spanSet").map(|set| vec![set.clone()]))
        .unwrap_or_default();
    let spans: Vec<Value> = sets
        .iter()
        .flat_map(|set| set["spans"].as_array().cloned().unwrap_or_default())
        .map(|span| {
            json!({
                "span_id": span["spanID"],
                "name": clipped(&span["name"], MAX_TEXT_CHARS),
                "start": nanos(&span["startTimeUnixNano"]).map(rfc3339_nanos),
                "duration_ms": nanos(&span["durationNanos"]).map(millis),
                "attributes": capped(attributes(&span["attributes"])),
            })
        })
        .collect();
    json!({
        "trace_id": trace["traceID"],
        "root_service": clipped(&trace["rootServiceName"], MAX_TEXT_CHARS),
        "root_name": clipped(&trace["rootTraceName"], MAX_TEXT_CHARS),
        "start": nanos(&trace["startTimeUnixNano"]).map(rfc3339_nanos),
        "duration_ms": trace["durationMs"],
        "spans": spans,
    })
}

pub async fn trace_get(
    session: &Session,
    input: &Value,
    now: DateTime<Utc>,
) -> Result<Reply, GrafanaError> {
    let id = checked_trace_id(text(input, "trace_id").unwrap_or_default())?;
    let max_spans = bounded(input, "max_spans", 200, 1_000) as usize;
    let window = [present(&input["from"]), present(&input["to"])]
        .iter()
        .any(Option::is_some)
        .then(|| Window::read(input, Duration::days(1), now))
        .transpose()?;
    let uid = session
        .datasource(text(input, "datasource"), Kind::Tempo)
        .await?;
    let params: Vec<(&str, String)> = window
        .iter()
        .flat_map(|w| {
            [
                ("start", w.from.timestamp().to_string()),
                ("end", w.to.timestamp().to_string()),
            ]
        })
        .collect();
    let missing = || {
        NotFound(format!(
            "Trace {id} not found{}: give from and to if it is older than Tempo's search window",
            window.map(|w| format!(" {}", w.said())).unwrap_or_default()
        ))
    };
    let body = session
        .proxy(&uid, &format!("api/traces/{id}"), &params)
        .await
        .map_err(|e| match e {
            NotFound(_) => missing(),
            other => other,
        })?;
    let spans = spans(&body);
    match spans.is_empty() {
        true => Err(missing()),
        false => Ok(Reply::Found(summarised(&id, spans, max_spans))),
    }
}

/// A span flattened from Tempo's OTLP JSON, ids in hex.
#[derive(Debug, Clone, PartialEq)]
pub struct Span {
    pub span_id: String,
    pub parent_span_id: Option<String>,
    pub service: Option<String>,
    pub name: String,
    pub kind: String,
    pub start: i64,
    pub end: i64,
    pub error: bool,
    pub status: Option<String>,
    pub attributes: Map<String, Value>,
    pub exception: Option<Value>,
}

/// Every span of a trace, from `batches` (Tempo's own JSON) or
/// `resourceSpans` (OTLP), bare or under `trace`.
pub fn spans(body: &Value) -> Vec<Span> {
    let resources = ["batches", "resourceSpans"]
        .iter()
        .find_map(|key| {
            body[*key]
                .as_array()
                .or_else(|| body["trace"][*key].as_array())
        })
        .cloned()
        .unwrap_or_default();
    resources
        .iter()
        .flat_map(|resource| {
            let service = attributes(&resource["resource"]["attributes"])
                .get("service.name")
                .and_then(Value::as_str)
                .map(|name| cut(name, MAX_TEXT_CHARS).0);
            ["scopeSpans", "instrumentationLibrarySpans"]
                .iter()
                .flat_map(|key| resource[*key].as_array().cloned().unwrap_or_default())
                .flat_map(|scope| scope["spans"].as_array().cloned().unwrap_or_default())
                .map(move |span| flattened(&span, service.clone()))
                .collect::<Vec<_>>()
        })
        .collect()
}

fn flattened(span: &Value, service: Option<String>) -> Span {
    let all = attributes(&span["attributes"]);
    let (code, message) = (&span["status"]["code"], span["status"]["message"].as_str());
    let error = code == "STATUS_CODE_ERROR" || code == 2;
    let exception = span["events"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|event| event["name"] == "exception")
        .map(|event| {
            let found = attributes(&event["attributes"]);
            json!({
                "type": found.get("exception.type").map(|t| clipped(t, MAX_TEXT_CHARS)),
                "message": found.get("exception.message").map(|m| clipped(m, MAX_EXCEPTION_CHARS)),
                "stacktrace": found.get("exception.stacktrace").map(|s| clipped(s, MAX_EXCEPTION_CHARS)),
            })
        });
    Span {
        span_id: id_hex(&span["spanId"]).unwrap_or_default(),
        parent_span_id: id_hex(&span["parentSpanId"]),
        service,
        name: cut(span["name"].as_str().unwrap_or_default(), MAX_TEXT_CHARS).0,
        kind: kind(&span["kind"]),
        start: nanos(&span["startTimeUnixNano"]).unwrap_or_default(),
        end: nanos(&span["endTimeUnixNano"]).unwrap_or_default(),
        error: error || exception.is_some(),
        status: message
            .filter(|m| !m.is_empty())
            .map(|m| cut(m, MAX_EXCEPTION_CHARS).0),
        attributes: kept(all),
        exception,
    }
}

fn kept(all: Map<String, Value>) -> Map<String, Value> {
    capped(all.into_iter().filter(|(key, _)| {
        let root = key.split(['.', '_']).next().unwrap_or_default();
        KEPT_ATTRIBUTES.contains(&root)
    }))
}

/// At most twenty attributes, each value cut.
fn capped(attributes: impl IntoIterator<Item = (String, Value)>) -> Map<String, Value> {
    attributes
        .into_iter()
        .take(MAX_ATTRIBUTES)
        .map(|(key, value)| (key, clipped(&value, MAX_ATTRIBUTE_CHARS)))
        .collect()
}

fn summarised(id: &str, mut all: Vec<Span>, max_spans: usize) -> Value {
    let services: BTreeSet<&str> = all.iter().filter_map(|s| s.service.as_deref()).collect();
    let services: Vec<String> = services.into_iter().map(str::to_string).collect();
    let error_spans = all.iter().filter(|s| s.error).count();
    let start = all.iter().map(|s| s.start).min().unwrap_or_default();
    let end = all.iter().map(|s| s.end).max().unwrap_or_default();
    let root = all
        .iter()
        .find(|s| s.parent_span_id.is_none())
        .map(|s| json!({ "service": s.service, "name": s.name }));
    let span_count = all.len();
    all.sort_by_key(|s| (Reverse(s.error), s.start));
    let shown: Vec<Value> = all
        .into_iter()
        .take(max_spans)
        .map(|s| {
            json!({
                "span_id": s.span_id,
                "parent_span_id": s.parent_span_id,
                "service": s.service,
                "name": s.name,
                "kind": s.kind,
                "start": rfc3339_nanos(s.start),
                "duration_ms": millis(s.end - s.start),
                "error": s.error,
                "status": s.status,
                "attributes": s.attributes,
                "exception": s.exception,
            })
        })
        .collect();
    fenced(
        SOURCE,
        [
            ("trace_id", json!(id)),
            ("span_count", json!(span_count)),
            ("spans_returned", json!(shown.len())),
            ("error_spans", json!(error_spans)),
            ("duration_ms", json!(millis(end - start))),
            ("start", json!(rfc3339_nanos(start))),
        ],
        &json!({ "root": root, "services": services, "spans": shown }),
    )
}

/// OTLP attributes (`[{key, value: {stringValue | intValue | …}}]`) as a map.
fn attributes(list: &Value) -> Map<String, Value> {
    list.as_array()
        .into_iter()
        .flatten()
        .filter_map(|a| Some((a["key"].as_str()?.to_string(), any_value(&a["value"]))))
        .collect()
}

fn any_value(value: &Value) -> Value {
    let Some(map) = value.as_object() else {
        return value.clone();
    };
    map.iter()
        .next()
        .map(|(kind, inner)| match kind.as_str() {
            "intValue" => coerce_to_i64(inner).map_or_else(|| inner.clone(), |n| json!(n)),
            "arrayValue" => Value::Array(
                inner["values"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(any_value)
                    .collect(),
            ),
            "kvlistValue" => Value::Object(attributes(&inner["values"])),
            _ => inner.clone(),
        })
        .unwrap_or(Value::Null)
}

fn kind(value: &Value) -> String {
    match value {
        Value::String(s) => s.trim_start_matches("SPAN_KIND_").to_ascii_lowercase(),
        value => match value.as_i64() {
            Some(1) => "internal".into(),
            Some(2) => "server".into(),
            Some(3) => "client".into(),
            Some(4) => "producer".into(),
            Some(5) => "consumer".into(),
            _ => "unspecified".into(),
        },
    }
}

/// An id as hex: kept when it already is (16 or 32 digits), else decoded
/// from base64, as Tempo's JSON gives them.
fn id_hex(value: &Value) -> Option<String> {
    let raw = value.as_str().map(str::trim).filter(|s| !s.is_empty())?;
    let is_hex = matches!(raw.len(), 16 | 32) && raw.chars().all(|c| c.is_ascii_hexdigit());
    match is_hex {
        true => Some(raw.to_ascii_lowercase()),
        false => STANDARD
            .decode(raw)
            .ok()
            .filter(|b| !b.is_empty())
            .map(|b| hex(&b)),
    }
}

fn nanos(value: &Value) -> Option<i64> {
    coerce_to_i64(value)
}

fn millis(nanos: i64) -> f64 {
    (nanos as f64 / 1e4).round() / 100.0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn otlp() -> Value {
        json!({ "batches": [{
            "resource": { "attributes": [{ "key": "service.name", "value": { "stringValue": "checkout" } }] },
            "scopeSpans": [{ "spans": [
                {
                    "traceId": "AAAAAAAAAAAAAAAAAAAAAQ==", "spanId": "AAAAAAAAAAE=", "name": "GET /cart",
                    "kind": "SPAN_KIND_SERVER", "startTimeUnixNano": "1000000000", "endTimeUnixNano": "1250000000",
                    "attributes": [
                        { "key": "http.route", "value": { "stringValue": "/cart" } },
                        { "key": "http.status_code", "value": { "intValue": "500" } },
                        { "key": "thread.id", "value": { "intValue": "7" } }
                    ],
                    "status": {}
                },
                {
                    "spanId": "AAAAAAAAAAI=", "parentSpanId": "AAAAAAAAAAE=", "name": "SELECT carts",
                    "kind": 3, "startTimeUnixNano": 1100000000, "endTimeUnixNano": 1200000000,
                    "attributes": [{ "key": "db.statement", "value": { "stringValue": "x".repeat(400) } }],
                    "status": { "code": "STATUS_CODE_ERROR", "message": "timeout" },
                    "events": [{ "name": "exception", "attributes": [
                        { "key": "exception.type", "value": { "stringValue": "Timeout" } },
                        { "key": "exception.message", "value": { "stringValue": "query timed out" } }
                    ]}]
                }
            ]}]
        }]})
    }

    fn resource_spans_in_hex() -> Value {
        let mut body = otlp();
        let mut batch = body["batches"][0].take();
        batch["scopeSpans"][0]["spans"][0]["spanId"] = json!("0000000000000001");
        batch["scopeSpans"][0]["spans"][1]["spanId"] = json!("0000000000000002");
        batch["scopeSpans"][0]["spans"][1]["parentSpanId"] = json!("0000000000000001");
        batch["scopeSpans"][0]["spans"][1]["status"]["code"] = json!(2);
        batch["scopeSpans"][0]["spans"][1]["kind"] = json!("SPAN_KIND_CLIENT");
        batch["scopeSpans"][0]["spans"][1]["startTimeUnixNano"] = json!("1100000000");
        batch["scopeSpans"][0]["spans"][1]["endTimeUnixNano"] = json!("1200000000");
        json!({ "trace": { "resourceSpans": [batch] } })
    }

    #[test]
    fn base64_batches_and_hex_resource_spans_flatten_the_same() {
        let a = spans(&otlp());
        let b = spans(&resource_spans_in_hex());
        assert_eq!(a, b);
        assert_eq!(a[0].span_id, "0000000000000001");
        assert_eq!(a[1].parent_span_id.as_deref(), Some("0000000000000001"));
        assert_eq!(a[1].service.as_deref(), Some("checkout"));
        assert_eq!(a[1].kind, "client");
        assert!(a[1].error);
        assert_eq!(a[1].status.as_deref(), Some("timeout"));
        assert_eq!(a[1].exception.as_ref().unwrap()["type"], "Timeout");
    }

    #[test]
    fn only_telling_attributes_are_kept_and_cut() {
        let found = spans(&otlp());
        assert_eq!(found[0].attributes["http.status_code"], 500);
        assert!(!found[0].attributes.contains_key("thread.id"));
        assert_eq!(
            found[1].attributes["db.statement"].as_str().unwrap().len(),
            MAX_ATTRIBUTE_CHARS
        );
    }

    #[test]
    fn error_spans_come_first_under_the_cap() {
        let out = summarised("01", spans(&otlp()), 1);
        assert_eq!(out["span_count"], 2);
        assert_eq!(out["spans_returned"], 1);
        assert_eq!(out["error_spans"], 1);
        assert_eq!(out["duration_ms"], 250.0);
        let data = out["data"].as_str().unwrap();
        assert!(data.contains("SELECT carts"));
        assert!(!data.contains("GET /cart\",\"parent"));
        assert!(data.contains("\"root\":{\"name\":\"GET /cart\",\"service\":\"checkout\"}"));
    }

    #[test]
    fn an_empty_trace_has_no_spans() {
        assert!(spans(&json!({})).is_empty());
        assert!(spans(&json!({ "batches": [] })).is_empty());
    }

    #[test]
    fn a_search_hit_is_slimmed() {
        let trace = found_trace(&json!({
            "traceID": "2f3e", "rootServiceName": "api", "rootTraceName": "POST /pay",
            "startTimeUnixNano": "1700000000000000000", "durationMs": 12,
            "spanSets": [{ "spans": [{ "spanID": "ab", "name": "charge", "startTimeUnixNano": "1700000000000000000",
                "durationNanos": "5000000", "attributes": [{ "key": "error.type", "value": { "stringValue": "card" } }] }] }]
        }));
        assert_eq!(trace["root_service"], "api");
        assert_eq!(trace["spans"][0]["duration_ms"], 5.0);
        assert_eq!(trace["spans"][0]["attributes"]["error.type"], "card");
        let noisy = found_trace(&json!({
            "rootTraceName": "n".repeat(1_000),
            "spanSets": [{ "spans": [{ "name": "s".repeat(1_000), "attributes": (0..40).map(|i| json!({
                "key": format!("a{i}"), "value": { "stringValue": "v".repeat(1_000) }
            })).collect::<Vec<_>>() }] }]
        }));
        let span = &noisy["spans"][0];
        assert_eq!(noisy["root_name"].as_str().unwrap().len(), MAX_TEXT_CHARS);
        assert_eq!(span["name"].as_str().unwrap().len(), MAX_TEXT_CHARS);
        let attributes = span["attributes"].as_object().unwrap();
        assert_eq!(attributes.len(), MAX_ATTRIBUTES);
        assert!(attributes
            .values()
            .all(|v| v.as_str().unwrap().len() == MAX_ATTRIBUTE_CHARS));
    }

    #[test]
    fn a_spans_exception_and_status_are_cut() {
        let mut body = otlp();
        let span = &mut body["batches"][0]["scopeSpans"][0]["spans"][1];
        span["status"]["message"] = json!("m".repeat(5_000));
        span["events"][0]["attributes"][1]["value"]["stringValue"] = json!("e".repeat(5_000));
        let found = spans(&body);
        assert_eq!(
            found[1].status.as_deref().map(str::len),
            Some(MAX_EXCEPTION_CHARS)
        );
        assert_eq!(
            found[1].exception.as_ref().unwrap()["message"]
                .as_str()
                .unwrap()
                .len(),
            MAX_EXCEPTION_CHARS
        );
    }
}
