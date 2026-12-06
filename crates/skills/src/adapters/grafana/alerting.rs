use std::cmp::Reverse;
use std::collections::HashSet;

use serde_json::{json, Map, Value};

use super::client::GrafanaError::{self, Invalid};
use super::client::Session;
use super::query::{bounded, clipped, cut, fenced, strings, text, Reply, MAX_TEXT_CHARS};

pub const SOURCE: &str = "grafana_alerting";

const RULES: &str = "/api/prometheus/grafana/api/v1/rules";
const ALERTS: &str = "/api/alertmanager/grafana/api/v2/alerts";
const RULES_NEED: &str = "alert.rules:read on the rules' folders";
const ALERTS_NEED: &str = "alert.instances:read";
const STATES: [&str; 7] = [
    "firing",
    "pending",
    "inactive",
    "nodata",
    "normal",
    "error",
    "recovering",
];
const HEALTHS: [&str; 3] = ["ok", "error", "nodata"];
const ERROR_PAGES: usize = 10;
const ERROR_GROUPS_PER_PAGE: u64 = 100;
const MAX_ALERTS: usize = 100;
const MAX_RULE_ERRORS: usize = 50;
const MAX_SUMMARY_CHARS: usize = 300;
const MAX_ERROR_CHARS: usize = 1_000;
const CONTEXT_LABELS: [&str; 4] = ["service", "job", "instance", "namespace"];

/// One page of rule groups, and the token of the next when there is one.
async fn rule_page(
    session: &Session,
    params: &[(&str, String)],
) -> Result<(Vec<Value>, Option<String>), GrafanaError> {
    let body = session.get(RULES, params, RULES_NEED).await?;
    let groups = body["data"]["groups"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let next = [&body["data"]["groupNextToken"], &body["data"]["nextToken"]]
        .into_iter()
        .find_map(Value::as_str)
        .filter(|t| !t.is_empty())
        .map(str::to_string);
    Ok((groups, next))
}

pub async fn rules(session: &Session, input: &Value) -> Result<Reply, GrafanaError> {
    let states = strings(&input["state"]);
    if let Some(bad) = states.iter().find(|s| !STATES.contains(&s.as_str())) {
        return Err(Invalid(format!(
            "`state` {bad:?} isn't one of {}",
            STATES.join(", ")
        )));
    }
    let health = text(input, "health");
    if let Some(bad) = health.filter(|h| !HEALTHS.contains(h)) {
        return Err(Invalid(format!(
            "`health` {bad:?} isn't one of {}",
            HEALTHS.join(", ")
        )));
    }
    let params: Vec<(&str, String)> = states
        .iter()
        .map(|s| ("state", s.clone()))
        .chain(health.map(|h| ("health", h.to_string())))
        .chain(text(input, "rule_name").map(|n| ("search.rule_name", n.to_string())))
        .chain(text(input, "folder_uid").map(|f| ("folder_uid", f.to_string())))
        .chain(text(input, "page_token").map(|t| ("group_next_token", t.to_string())))
        .chain([
            (
                "limit_alerts",
                bounded(input, "limit_alerts", 5, 50).to_string(),
            ),
            (
                "group_limit",
                bounded(input, "group_limit", 50, 200).to_string(),
            ),
        ])
        .collect();
    let (groups, next) = rule_page(session, &params).await?;
    let rules: Vec<Value> = groups.iter().flat_map(group_rules).collect();
    Ok(match rules.is_empty() {
        true => Reply::Nothing(
            "No alert rules match, among those in folders this token can read".into(),
        ),
        false => Reply::Found(fenced(
            SOURCE,
            [
                ("groups_returned", json!(groups.len())),
                ("rules_returned", json!(rules.len())),
                ("next_page_token", json!(next)),
            ],
            &Value::Array(rules),
        )),
    })
}

fn group_rules(group: &Value) -> Vec<Value> {
    group["rules"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|rule| {
            json!({
                "uid": rule["uid"],
                "name": clipped(&rule["name"], MAX_TEXT_CHARS),
                "folder": clipped(&group["file"], MAX_TEXT_CHARS),
                "folder_uid": group["folderUid"],
                "group": clipped(&group["name"], MAX_TEXT_CHARS),
                "state": rule["state"],
                "health": rule["health"],
                "last_error": rule["lastError"].as_str().filter(|e| !e.is_empty()).map(|e| cut(e, MAX_ERROR_CHARS).0),
                "last_evaluation": rule["lastEvaluation"],
                "labels": clipped(&rule["labels"], MAX_TEXT_CHARS),
                "summary": clipped(&rule["annotations"]["summary"], MAX_SUMMARY_CHARS),
                "instances": rule["alerts"].as_array().into_iter().flatten().map(|alert| json!({
                    "state": alert["state"],
                    "labels": visible(&alert["labels"]),
                    "active_at": alert["activeAt"],
                    "value": alert["value"],
                })).collect::<Vec<_>>(),
                "instance_totals": rule["totals"],
            })
        })
        .collect()
}

pub async fn findings(session: &Session, input: &Value) -> Result<Value, GrafanaError> {
    let silenced = input["include_silenced"].as_bool().unwrap_or(false);
    let params: Vec<(&str, String)> = [
        ("active", "true".to_string()),
        ("silenced", silenced.to_string()),
        ("inhibited", "false".to_string()),
    ]
    .into_iter()
    .chain(strings(&input["filter"]).into_iter().map(|f| ("filter", f)))
    .collect();
    let alerts = session.get(ALERTS, &params, ALERTS_NEED).await?;
    let errors = match input["include_rule_errors"].as_bool().unwrap_or(true) {
        true => erroring_rules(session).await?,
        false => Vec::new(),
    };
    Ok(found(
        alerts.as_array().map(Vec::as_slice).unwrap_or_default(),
        &errors,
    ))
}

async fn erroring_rules(session: &Session) -> Result<Vec<Value>, GrafanaError> {
    let mut groups = Vec::new();
    let mut token: Option<String> = None;
    for _ in 0..ERROR_PAGES {
        let params: Vec<(&str, String)> = [
            ("health", "error".to_string()),
            ("limit_alerts", "0".to_string()),
            ("group_limit", ERROR_GROUPS_PER_PAGE.to_string()),
        ]
        .into_iter()
        .chain(token.clone().map(|t| ("group_next_token", t)))
        .collect();
        let (page, next) = rule_page(session, &params).await?;
        groups.extend(page);
        match next.filter(|n| token.as_ref() != Some(n)) {
            Some(next) => token = Some(next),
            None => break,
        }
    }
    Ok(groups)
}

/// The monitor's findings: firing alerts newest first, at most a hundred,
/// then rules that can't be evaluated, at most fifty, so neither kind
/// crowds out the other.
pub fn found(alerts: &[Value], groups: &[Value]) -> Value {
    let mut ids = HashSet::new();
    let errors: Vec<Value> = groups
        .iter()
        .flat_map(rule_errors)
        .filter(|finding| ids.insert(finding["id"].to_string()))
        .collect();
    let mut firing: Vec<&Value> = alerts
        .iter()
        .filter(|a| a["fingerprint"].is_string())
        .collect();
    firing.sort_by_key(|a| Reverse(a["startsAt"].as_str().unwrap_or_default().to_string()));
    let total = errors.len() + firing.len();
    let (alerts_firing, rule_errors) = (firing.len(), errors.len());
    let findings: Vec<Value> = firing
        .into_iter()
        .take(MAX_ALERTS)
        .map(alert_finding)
        .chain(errors.into_iter().take(MAX_RULE_ERRORS))
        .collect();
    json!({
        "findings": findings,
        "total": total,
        "alerts_firing": alerts_firing,
        "rule_errors": rule_errors,
    })
}

fn rule_errors(group: &Value) -> Vec<Value> {
    let folder = cut(group["file"].as_str().unwrap_or_default(), MAX_TEXT_CHARS).0;
    group["rules"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|rule| rule["health"] == "error" && rule["uid"].is_string())
        .map(|rule| {
            let name = cut(rule["name"].as_str().unwrap_or_default(), MAX_TEXT_CHARS).0;
            let error = cut(
                rule["lastError"].as_str().filter(|e| !e.is_empty()).unwrap_or("no reason given"),
                MAX_ERROR_CHARS,
            )
            .0;
            json!({
                "id": format!("rule-error:{}", rule["uid"].as_str().unwrap_or_default()),
                "kind": "rule_error",
                "rule_uid": rule["uid"],
                "name": name,
                "folder": folder,
                "group": clipped(&group["name"], MAX_TEXT_CHARS),
                "last_error": error,
                "last_evaluation": rule["lastEvaluation"],
                "summary": capped(format!("Alert rule {name} ({folder}) can't be evaluated: {error}")),
            })
        })
        .collect()
}

fn alert_finding(alert: &Value) -> Value {
    let labels = visible(&alert["labels"]);
    let name = labels["alertname"].as_str().unwrap_or("alert");
    let said = ["summary", "description"].iter().find_map(|key| {
        alert["annotations"][*key]
            .as_str()
            .filter(|s| !s.trim().is_empty())
    });
    let starts_at = alert["startsAt"].as_str().unwrap_or_default();
    let context: Vec<String> = ["severity"]
        .iter()
        .chain(CONTEXT_LABELS.iter())
        .filter_map(|key| labels[*key].as_str().map(|v| format!("{key}={v}")))
        .collect();
    let summary = [
        Some(format!("{name} firing since {starts_at}")),
        said.map(|s| format!(": {s}")),
        (!context.is_empty()).then(|| format!(" ({})", context.join(", "))),
    ]
    .into_iter()
    .flatten()
    .collect::<String>();
    json!({
        "id": format!("alert:{}", alert["fingerprint"].as_str().unwrap_or_default()),
        "kind": "alert",
        "alertname": name,
        "rule_uid": alert["labels"]["__alert_rule_uid__"],
        "folder": labels["grafana_folder"],
        "severity": labels["severity"],
        "labels": labels,
        "summary_annotation": said.map(|s| cut(s, MAX_SUMMARY_CHARS).0),
        "starts_at": starts_at,
        "summary": capped(summary),
    })
}

/// Labels without Grafana's internal `__…__` ones, cut short.
fn visible(labels: &Value) -> Value {
    clipped(
        &Value::Object(
            labels
                .as_object()
                .into_iter()
                .flatten()
                .filter(|(key, _)| !(key.starts_with("__") && key.ends_with("__")))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect::<Map<_, _>>(),
        ),
        MAX_TEXT_CHARS,
    )
}

fn capped(text: String) -> String {
    cut(&text, MAX_SUMMARY_CHARS).0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn alert(fingerprint: &str, starts_at: &str) -> Value {
        json!({
            "fingerprint": fingerprint,
            "startsAt": starts_at,
            "labels": {
                "alertname": "HighErrorRate", "severity": "critical", "service": "checkout",
                "grafana_folder": "Payments", "__alert_rule_uid__": "rule-1"
            },
            "annotations": { "description": "5xx above 5%", "__dashboardUid__": "d1" }
        })
    }

    fn groups() -> Vec<Value> {
        vec![json!({
            "name": "payments", "file": "Payments", "folderUid": "f1",
            "rules": [
                { "uid": "r-ok", "name": "Fine", "health": "ok" },
                { "uid": "r-bad", "name": "Broken", "health": "error", "lastError": "parse error: bad query" }
            ]
        })]
    }

    #[test]
    fn alert_findings_are_named_by_fingerprint_without_internal_labels() {
        let out = found(&[alert("aa11", "2026-12-01T10:00:00Z")], &[]);
        let finding = &out["findings"][0];
        assert_eq!(finding["id"], "alert:aa11");
        assert_eq!(finding["rule_uid"], "rule-1");
        assert_eq!(finding["folder"], "Payments");
        assert!(finding["labels"].get("__alert_rule_uid__").is_none());
        assert_eq!(
            finding["summary"],
            "HighErrorRate firing since 2026-12-01T10:00:00Z: 5xx above 5% (severity=critical, service=checkout)"
        );
    }

    #[test]
    fn only_erroring_rules_are_findings_after_the_alerts() {
        let out = found(
            &[
                alert("old", "2026-12-01T09:00:00Z"),
                alert("new", "2026-12-01T10:00:00Z"),
            ],
            &[groups(), groups()].concat(),
        );
        let ids: Vec<&str> = out["findings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["alert:new", "alert:old", "rule-error:r-bad"]);
        assert_eq!(
            out["findings"][2]["summary"],
            "Alert rule Broken (Payments) can't be evaluated: parse error: bad query"
        );
        assert_eq!(
            (out["total"].as_u64(), out["rule_errors"].as_u64()),
            (Some(3), Some(1))
        );
    }

    #[test]
    fn findings_are_capped_and_summaries_cut() {
        let many: Vec<Value> = (0..150)
            .map(|i| alert(&format!("f{i}"), "2026-12-01T10:00:00Z"))
            .collect();
        let out = found(&many, &[]);
        assert_eq!(out["findings"].as_array().unwrap().len(), MAX_ALERTS);
        assert_eq!(out["total"], 150);
        let mut long = alert("x", "t");
        long["annotations"]["description"] = json!("y".repeat(1_000));
        assert_eq!(
            alert_finding(&long)["summary"]
                .as_str()
                .unwrap()
                .chars()
                .count(),
            MAX_SUMMARY_CHARS
        );
    }

    #[test]
    fn an_outage_of_broken_rules_hides_no_firing_alert() {
        let broken = json!({
            "name": "all", "file": "Everything",
            "rules": (0..150).map(|i| json!({
                "uid": format!("r{i}"), "name": format!("Rule {i}"), "health": "error",
                "lastError": "x".repeat(5_000)
            })).collect::<Vec<_>>()
        });
        let alerts: Vec<Value> = (0..3)
            .map(|i| alert(&format!("f{i}"), "2026-12-01T10:00:00Z"))
            .collect();
        let out = found(&alerts, &[broken]);
        let findings = out["findings"].as_array().unwrap();
        let kinds = |kind: &str| findings.iter().filter(|f| f["kind"] == kind).count();
        assert_eq!((kinds("alert"), kinds("rule_error")), (3, MAX_RULE_ERRORS));
        assert_eq!(out["total"], 153);
        assert!(findings.iter().all(|f| f["last_error"]
            .as_str()
            .is_none_or(|e| e.chars().count() <= MAX_ERROR_CHARS)));
    }

    #[test]
    fn a_rule_is_listed_with_its_instances() {
        let group = json!({
            "name": "payments", "file": "Payments", "folderUid": "f1",
            "rules": [{
                "uid": "r1", "name": "Errors", "state": "firing", "health": "error", "lastError": "",
                "annotations": { "summary": "too many" }, "totals": { "error": 1 },
                "alerts": [{ "state": "Normal (Error)", "labels": { "__name__": "x", "pod": "a" }, "activeAt": "t", "value": "1" }]
            }]
        });
        let rules = group_rules(&group);
        assert_eq!(rules[0]["folder"], "Payments");
        assert_eq!(rules[0]["last_error"], Value::Null);
        assert_eq!(rules[0]["instances"][0]["state"], "Normal (Error)");
        assert_eq!(rules[0]["instances"][0]["labels"], json!({ "pod": "a" }));
    }
}
