use chrono::{DateTime, Duration, Utc};
use serde_json::{json, Value};

use super::client::GrafanaError::{self, Invalid};
use super::client::{checked_uid, Session};
use super::query::{bounded, clipped, cut, fenced, strings, text, Reply, Window, MAX_TEXT_CHARS};

pub const SOURCE: &str = "grafana_dashboards";

const DASHBOARDS_NEED: &str = "dashboards:read on the dashboard's folder";
const MAX_PANELS: usize = 200;
const MAX_EXPR_CHARS: usize = 1_000;
const MAX_NOTE_CHARS: usize = 1_000;
const EXPRESSION_FIELDS: [&str; 4] = ["expr", "query", "rawSql", "expression"];

pub async fn datasources(session: &Session, input: &Value) -> Result<Reply, GrafanaError> {
    let listed = session.datasources().await?;
    let kind = text(input, "type");
    let shown: Vec<Value> = listed
        .all
        .iter()
        .filter(|ds| kind.is_none_or(|k| ds.kind.eq_ignore_ascii_case(k)))
        .map(|ds| json!({ "name": ds.name, "uid": ds.uid, "type": ds.kind, "is_default": ds.is_default }))
        .collect();
    Ok(match shown.is_empty() {
        true => Reply::Nothing(match kind {
            Some(kind) => format!("No {kind} datasource this token can query"),
            None => "This token can query no datasources".into(),
        }),
        false => Reply::Found(json!({
            "grafana_version": listed.version,
            "default": listed.all.iter().find(|ds| ds.is_default).map(|ds| &ds.name),
            "datasources": shown,
        })),
    })
}

pub async fn dashboards(session: &Session, input: &Value) -> Result<Reply, GrafanaError> {
    let params: Vec<(&str, String)> = [("type", "dash-db".to_string())]
        .into_iter()
        .chain(text(input, "query").map(|q| ("query", q.to_string())))
        .chain(strings(&input["tag"]).into_iter().map(|t| ("tag", t)))
        .chain(
            text(input, "folder_uid")
                .map(|f| checked_uid(f).map(|f| ("folderUIDs", f.to_string())))
                .transpose()?,
        )
        .chain([
            ("limit", bounded(input, "limit", 50, 500).to_string()),
            ("page", bounded(input, "page", 1, u64::MAX).to_string()),
        ])
        .collect();
    let body = session.get("/api/search", &params, DASHBOARDS_NEED).await?;
    let found: Vec<Value> = body
        .as_array()
        .into_iter()
        .flatten()
        .map(|d| {
            json!({
                "uid": d["uid"],
                "title": clipped(&d["title"], MAX_TEXT_CHARS),
                "folder": clipped(&d["folderTitle"], MAX_TEXT_CHARS),
                "folder_uid": d["folderUid"],
                "tags": clipped(&d["tags"], MAX_TEXT_CHARS),
                "url": d["url"],
            })
        })
        .collect();
    Ok(match found.is_empty() {
        true => Reply::Nothing("No dashboards match, among those this token can read".into()),
        false => Reply::Found(fenced(
            SOURCE,
            [("returned", json!(found.len()))],
            &Value::Array(found),
        )),
    })
}

pub async fn dashboard(session: &Session, input: &Value) -> Result<Reply, GrafanaError> {
    let uid = checked_uid(text(input, "uid").unwrap_or_default())?;
    let body = session
        .get(&format!("/api/dashboards/uid/{uid}"), &[], DASHBOARDS_NEED)
        .await?;
    Ok(Reply::Found(fenced(
        SOURCE,
        [("uid", json!(uid))],
        &slim(&body),
    )))
}

/// A dashboard as its panels' queries and its variables, row panels
/// opened, at most two hundred panels.
pub fn slim(body: &Value) -> Value {
    let dashboard = &body["dashboard"];
    let panels: Vec<Value> = flat(
        dashboard["panels"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default(),
    );
    let total = panels.len();
    json!({
        "uid": dashboard["uid"],
        "title": clipped(&dashboard["title"], MAX_TEXT_CHARS),
        "folder": clipped(&body["meta"]["folderTitle"], MAX_TEXT_CHARS),
        "tags": clipped(&dashboard["tags"], MAX_TEXT_CHARS),
        "version": dashboard["version"],
        "url": body["meta"]["url"],
        "variables": dashboard["templating"]["list"].as_array().into_iter().flatten().take(MAX_PANELS).map(|v| json!({
            "name": clipped(&v["name"], MAX_TEXT_CHARS),
            "type": v["type"],
            "query": clipped(match &v["query"] {
                Value::Object(q) => q.get("query").unwrap_or(&Value::Null),
                other => other,
            }, MAX_EXPR_CHARS),
        })).collect::<Vec<_>>(),
        "panel_count": total,
        "panels": panels.into_iter().take(MAX_PANELS).collect::<Vec<_>>(),
    })
}

fn flat(panels: &[Value]) -> Vec<Value> {
    panels
        .iter()
        .flat_map(|panel| {
            let nested = flat(panel["panels"].as_array().map(Vec::as_slice).unwrap_or_default());
            let own = (panel["type"] != "row").then(|| {
                json!({
                    "id": panel["id"],
                    "title": clipped(&panel["title"], MAX_TEXT_CHARS),
                    "type": panel["type"],
                    "datasource": clipped(&panel["datasource"], MAX_TEXT_CHARS),
                    "targets": panel["targets"].as_array().into_iter().flatten().take(MAX_PANELS).map(|t| json!({
                        "ref_id": t["refId"],
                        "datasource": clipped(&t["datasource"], MAX_TEXT_CHARS),
                        "expr": EXPRESSION_FIELDS.iter().find_map(|f| t[*f].as_str()).map(|e| cut(e, MAX_EXPR_CHARS).0),
                    })).collect::<Vec<_>>(),
                })
            });
            own.into_iter().chain(nested)
        })
        .collect()
}

pub async fn annotations(
    session: &Session,
    input: &Value,
    now: DateTime<Utc>,
) -> Result<Reply, GrafanaError> {
    let window = Window::read(input, Duration::days(1), now)?;
    let kind = text(input, "type");
    if let Some(bad) = kind.filter(|k| !matches!(*k, "alert" | "annotation")) {
        return Err(Invalid(format!(
            "`type` {bad:?} must be alert or annotation"
        )));
    }
    let params: Vec<(&str, String)> = [
        ("from", window.from.timestamp_millis().to_string()),
        ("to", window.to.timestamp_millis().to_string()),
        ("limit", bounded(input, "limit", 100, 1_000).to_string()),
    ]
    .into_iter()
    .chain(
        text(input, "dashboard_uid")
            .map(|d| checked_uid(d).map(|d| ("dashboardUID", d.to_string())))
            .transpose()?,
    )
    .chain(strings(&input["tags"]).into_iter().map(|t| ("tags", t)))
    .chain(kind.map(|k| ("type", k.to_string())))
    .collect();
    let body = session
        .get("/api/annotations", &params, "annotations:read")
        .await?;
    let found: Vec<Value> = body
        .as_array()
        .into_iter()
        .flatten()
        .map(annotation)
        .collect();
    Ok(match found.is_empty() {
        true => Reply::Nothing(format!("No annotations {}", window.said())),
        false => Reply::Found(fenced(
            "grafana_annotations",
            [("returned", json!(found.len()))]
                .into_iter()
                .chain(window.facts()),
            &Value::Array(found),
        )),
    })
}

fn annotation(a: &Value) -> Value {
    let at = |key: &str| a[key].as_i64().and_then(DateTime::from_timestamp_millis);
    let (time, end) = (at("time"), at("timeEnd"));
    json!({
        "id": a["id"],
        "time": time.map(|t| t.to_rfc3339()),
        "time_end": end.filter(|e| Some(*e) != time).map(|t| t.to_rfc3339()),
        "text": clipped(&a["text"], MAX_NOTE_CHARS),
        "tags": clipped(&a["tags"], MAX_TEXT_CHARS),
        "dashboard_uid": a["dashboardUID"],
        "panel_id": a["panelId"],
        "alert_id": a["alertId"].as_i64().filter(|id| *id > 0),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_open_and_targets_are_slimmed() {
        let body = json!({
            "meta": { "folderTitle": "Payments", "url": "/d/abc/checkout" },
            "dashboard": {
                "uid": "abc", "title": "Checkout", "version": 3,
                "templating": { "list": [
                    { "name": "env", "type": "query", "query": { "query": "label_values(up, env)" } },
                    { "name": "pod", "type": "custom", "query": "a,b" }
                ]},
                "panels": [
                    { "id": 1, "type": "timeseries", "title": "Errors", "targets": [{ "refId": "A", "expr": "sum(rate(errors[5m]))" }] },
                    { "id": 2, "type": "row", "title": "Logs", "panels": [
                        { "id": 3, "type": "logs", "title": "Lines", "targets": [{ "refId": "A", "expr": "x".repeat(2000) }] }
                    ]}
                ]
            }
        });
        let out = slim(&body);
        assert_eq!(out["panel_count"], 2);
        assert_eq!(out["panels"][1]["id"], 3);
        assert_eq!(
            out["panels"][1]["targets"][0]["expr"]
                .as_str()
                .unwrap()
                .len(),
            MAX_EXPR_CHARS
        );
        assert_eq!(out["panels"][0]["targets"][0]["ref_id"], "A");
        assert_eq!(out["variables"][0]["query"], "label_values(up, env)");
        assert_eq!(out["variables"][1]["query"], "a,b");
        let mut noisy = body.clone();
        noisy["dashboard"]["templating"]["list"][1]["query"] = json!("q".repeat(5_000));
        noisy["dashboard"]["title"] = json!("t".repeat(5_000));
        let out = slim(&noisy);
        assert_eq!(
            out["variables"][1]["query"].as_str().unwrap().len(),
            MAX_EXPR_CHARS
        );
        assert_eq!(out["title"].as_str().unwrap().len(), MAX_TEXT_CHARS);
        assert_eq!(out["folder"], "Payments");
    }

    #[test]
    fn a_dashboard_without_panels_is_still_slim() {
        let out = slim(&json!({ "dashboard": { "uid": "v2", "title": "New" } }));
        assert_eq!(out["panel_count"], 0);
        assert_eq!(out["panels"], json!([]));
    }

    #[test]
    fn a_point_annotation_has_no_end() {
        let point = annotation(
            &json!({ "id": 1, "time": 1_700_000_000_000_i64, "timeEnd": 1_700_000_000_000_i64, "alertId": 0 }),
        );
        assert_eq!(point["time_end"], Value::Null);
        assert_eq!(point["alert_id"], Value::Null);
        let region = annotation(
            &json!({ "id": 2, "time": 1_700_000_000_000_i64, "timeEnd": 1_700_000_060_000_i64 }),
        );
        assert_eq!(region["time_end"], "2023-11-14T22:14:20+00:00");
        let long =
            annotation(&json!({ "id": 3, "text": "w".repeat(5_000), "tags": ["x".repeat(500)] }));
        assert_eq!(long["text"].as_str().unwrap().len(), MAX_NOTE_CHARS);
        assert_eq!(long["tags"][0].as_str().unwrap().len(), MAX_TEXT_CHARS);
    }
}
