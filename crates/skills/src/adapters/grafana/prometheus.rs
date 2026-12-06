use chrono::{DateTime, Duration, Utc};
use serde_json::{json, Value};

use super::client::GrafanaError::{self, Invalid};
use super::client::{checked_query, Kind, Session};
use super::query::{
    bounded, clipped, fenced, selectors, series, text, warnings, Labels, Reply, Window,
    MAX_SELECTORS, MAX_TEXT_CHARS,
};
use crate::adapters::time::duration_secs;
use crate::adapters::utils::coerce_to_i64;

pub const SOURCE: &str = "grafana_prometheus";
pub const LABELS: Labels = Labels {
    root: "api/v1",
    input: "match",
    param: "match[]",
    max_selectors: MAX_SELECTORS,
    limits: true,
    source: SOURCE,
};

const MAX_POINTS: i64 = 11_000;
const AUTO_POINTS: i64 = 250;

/// The step of a range query in seconds: as asked, or the range over 250,
/// refused when it would give Prometheus more points than it answers.
pub fn step(input: &Value, window: Window) -> Result<i64, GrafanaError> {
    let span = window.span_secs();
    let step = match &input["step"] {
        Value::Null => (span / AUTO_POINTS).max(1),
        Value::String(s) if s.trim().is_empty() => (span / AUTO_POINTS).max(1),
        Value::String(s) => coerce_to_i64(&input["step"])
            .map_or_else(|| duration_secs(s), Ok)
            .map_err(|e| Invalid(format!("`step`: {e}")))?,
        value => coerce_to_i64(value)
            .ok_or_else(|| Invalid("`step` must be seconds or like 30s".into()))?,
    };
    let smallest = (span + MAX_POINTS - 1) / MAX_POINTS;
    match (step > 0, span / step.max(1) < MAX_POINTS) {
        (false, _) => Err(Invalid("`step` must be positive".into())),
        (_, false) => Err(Invalid(format!(
            "A {step}s step over this range gives more than {MAX_POINTS} points: use a step of at least {smallest}s"
        ))),
        _ => Ok(step),
    }
}

pub async fn query(
    session: &Session,
    input: &Value,
    now: DateTime<Utc>,
) -> Result<Reply, GrafanaError> {
    let query = checked_query(text(input, "query").unwrap_or_default())?;
    let window = Window::read(input, Duration::hours(1), now)?;
    let max_series = bounded(input, "max_series", 50, 200) as usize;
    let instant = input["instant"].as_bool().unwrap_or(false);
    let uid = session
        .datasource(text(input, "datasource"), Kind::Prometheus)
        .await?;
    let (path, params, step) = match instant {
        true => (
            "api/v1/query",
            vec![
                ("query", query.to_string()),
                ("time", window.to.timestamp().to_string()),
            ],
            None,
        ),
        false => {
            let step = step(input, window)?;
            (
                "api/v1/query_range",
                vec![
                    ("query", query.to_string()),
                    ("start", window.from.timestamp().to_string()),
                    ("end", window.to.timestamp().to_string()),
                    ("step", step.to_string()),
                ],
                Some(step),
            )
        }
    };
    let body = session.proxy(&uid, path, &params).await?;
    let (facts, rows) = series(&body["data"], max_series)?;
    Ok(match rows.as_array().is_some_and(Vec::is_empty) {
        true => Reply::Nothing(format!("No series for {query} {}", window.said())),
        false => Reply::Found(fenced(
            SOURCE,
            facts
                .into_iter()
                .chain(step.map(|s| ("step_seconds", json!(s))))
                .chain(window.facts())
                .chain(warnings(&body)),
            &rows,
        )),
    })
}

pub async fn series_list(
    session: &Session,
    input: &Value,
    now: DateTime<Utc>,
) -> Result<Reply, GrafanaError> {
    let selectors = selectors(input, "match", MAX_SELECTORS)?;
    if selectors.is_empty() {
        return Err(Invalid(
            "`match` is required: one or more series selectors like up{job=\"api\"}".into(),
        ));
    }
    let window = Window::read(input, Duration::hours(1), now)?;
    let limit = bounded(input, "limit", 100, 1_000) as usize;
    let uid = session
        .datasource(text(input, "datasource"), Kind::Prometheus)
        .await?;
    let params: Vec<(&str, String)> = selectors
        .iter()
        .map(|s| ("match[]", s.clone()))
        .chain([
            ("start", window.from.timestamp().to_string()),
            ("end", window.to.timestamp().to_string()),
            ("limit", (limit + 1).to_string()),
        ])
        .collect();
    let body = session.proxy(&uid, "api/v1/series", &params).await?;
    let all = body["data"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    Ok(match all.is_empty() {
        true => Reply::Nothing(format!(
            "No series match {} {}",
            selectors.join(", "),
            window.said()
        )),
        false => Reply::Found(fenced(
            SOURCE,
            [
                ("returned", json!(all.len().min(limit))),
                ("more", json!(all.len() > limit)),
            ]
            .into_iter()
            .chain(window.facts())
            .chain(warnings(&body)),
            &Value::Array(
                all.iter()
                    .take(limit)
                    .map(|labels| clipped(labels, MAX_TEXT_CHARS))
                    .collect(),
            ),
        )),
    })
}

pub async fn labels(
    session: &Session,
    input: &Value,
    now: DateTime<Utc>,
) -> Result<Reply, GrafanaError> {
    let window = Window::read(input, Duration::hours(6), now)?;
    let uid = session
        .datasource(text(input, "datasource"), Kind::Prometheus)
        .await?;
    LABELS.list(session, &uid, input, window).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hour() -> Window {
        let to = DateTime::from_timestamp(10_000, 0).unwrap();
        Window {
            from: to - Duration::hours(1),
            to,
        }
    }

    #[test]
    fn the_step_defaults_to_the_range_over_250() {
        assert_eq!(step(&json!({}), hour()).unwrap(), 14);
        assert_eq!(step(&json!({ "step": "" }), hour()).unwrap(), 14);
        let short = Window {
            from: hour().to - Duration::seconds(100),
            to: hour().to,
        };
        assert_eq!(step(&json!({}), short).unwrap(), 1);
    }

    #[test]
    fn a_step_in_seconds_or_a_duration() {
        assert_eq!(step(&json!({ "step": 30 }), hour()).unwrap(), 30);
        assert_eq!(step(&json!({ "step": "60" }), hour()).unwrap(), 60);
        assert_eq!(step(&json!({ "step": "5m" }), hour()).unwrap(), 300);
        assert!(step(&json!({ "step": "fast" }), hour()).is_err());
        assert!(step(&json!({ "step": 0 }), hour()).is_err());
        assert!(step(&json!({ "step": true }), hour()).is_err());
    }

    #[test]
    fn too_many_points_names_the_smallest_step() {
        let week = Window {
            from: hour().to - Duration::weeks(1),
            to: hour().to,
        };
        let error = step(&json!({ "step": "15s" }), week).unwrap_err();
        assert!(error.to_string().contains("at least 55s"), "{error}");
        assert_eq!(step(&json!({ "step": "55s" }), week).unwrap(), 55);
    }
}
