use std::collections::HashSet;
use std::sync::LazyLock;

use chrono::{DateTime, Duration, Utc};
use regex::Regex;
use serde_json::{json, Map, Value};
use workforce_agent::data::{estimate_json_bytes, MAX_RESULT_BYTES};

use super::client::GrafanaError::{self, Invalid};
use super::client::{checked_query, Kind, Session};
use super::query::{
    bounded, clipped, cut, fenced, present, rfc3339_nanos, series, text, warnings, Labels, Reply,
    Window, MAX_TEXT_CHARS,
};
use crate::adapters::export::{Destination, Export, Format};

pub const SOURCE: &str = "grafana_loki";
pub const LABELS: Labels = Labels {
    root: "loki/api/v1",
    input: "query",
    param: "query",
    max_selectors: 1,
    limits: false,
    source: SOURCE,
};

const QUERY_RANGE: &str = "loki/api/v1/query_range";
const MAX_LINE_CHARS: usize = 2_000;
const MAX_SHOWN_BYTES: usize = 256 * 1024;
const MAX_SERIES: usize = 50;
const EXPORT_PAGE: usize = 5_000;
const TRACE_LABELS: [&str; 4] = ["trace_id", "traceID", "traceId", "traceid"];
const SERVICE_LABELS: [&str; 4] = ["service_name", "service", "app", "job"];
const LEVEL_LABELS: [&str; 3] = ["level", "detected_level", "severity"];

static TRACE_IN_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)\btrace_?id["']?\s*[:=]\s*["']?([0-9a-f]{16,32})\b"#)
        .expect("the trace id pattern is valid")
});

pub const EXPORT: Export<'static> = Export {
    tool: "grafana.loki_export",
    columns: &["time", "service", "level", "trace_id", "labels", "line"],
    sheet: "Logs",
    file_stem: "grafana-logs",
    noun: "log lines",
};

/// One log line of a stream, its time in nanoseconds since the epoch.
#[derive(Debug, Clone, PartialEq)]
pub struct Line {
    pub nanos: i64,
    pub labels: Map<String, Value>,
    pub text: String,
}

impl Line {
    pub fn label(&self, names: &[&str]) -> Option<&str> {
        names
            .iter()
            .find_map(|name| self.labels.get(*name).and_then(Value::as_str))
            .filter(|v| !v.is_empty())
    }

    pub fn trace_id(&self) -> Option<String> {
        self.label(&TRACE_LABELS)
            .map(str::to_string)
            .or_else(|| TRACE_IN_LINE.captures(&self.text).map(|c| c[1].to_string()))
            .map(|id| id.to_ascii_lowercase())
    }

    fn key(&self) -> (String, String) {
        (
            Value::Object(self.labels.clone()).to_string(),
            self.text.clone(),
        )
    }

    fn shown(&self) -> Value {
        let (line, truncated) = cut(&self.text, MAX_LINE_CHARS);
        let mut row = json!({
            "time": rfc3339_nanos(self.nanos),
            "labels": clipped(&Value::Object(self.labels.clone()), MAX_TEXT_CHARS),
            "trace_id": self.trace_id(),
            "line": line,
        });
        if truncated {
            row["truncated"] = json!(true);
        }
        row
    }

    fn row(&self) -> Value {
        json!({
            "time": rfc3339_nanos(self.nanos),
            "service": self.label(&SERVICE_LABELS),
            "level": self.label(&LEVEL_LABELS),
            "trace_id": self.trace_id(),
            "labels": Value::Object(self.labels.clone()).to_string(),
            "line": self.text,
        })
    }
}

/// The lines of a `streams` result, newest first.
pub fn lines(result: &Value) -> Vec<Line> {
    let mut lines: Vec<Line> = result
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|stream| {
            let labels = stream["stream"].as_object().cloned().unwrap_or_default();
            stream["values"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(move |entry| {
                    Some(Line {
                        nanos: entry[0].as_str()?.parse().ok()?,
                        labels: labels.clone(),
                        text: entry[1].as_str()?.to_string(),
                    })
                })
        })
        .collect();
    lines.sort_by(|a, b| b.nanos.cmp(&a.nanos));
    lines
}

/// The newest lines of a log query from `from` up to `to`, at most
/// `asked`, and the count asked in the end: halved while Grafana's answer
/// is larger than it takes.
pub async fn newest(
    session: &Session,
    uid: &str,
    query: &str,
    (from, to): (DateTime<Utc>, DateTime<Utc>),
    asked: usize,
) -> Result<(Vec<Line>, usize), GrafanaError> {
    let (body, asked) = fitted(session, uid, QUERY_RANGE, asked, |limit| {
        range(query, from, to, limit, "backward")
    })
    .await?;
    match body["data"]["resultType"].as_str() {
        Some("streams") => Ok((lines(&body["data"]["result"]), asked)),
        _ => Err(Invalid(
            "That is a metric query: give a log query (a selector and line filters)".into(),
        )),
    }
}

/// Loki's answer at `path` to the parameters `params` builds for a limit of
/// `asked`, and the limit asked in the end: halved while the answer is
/// larger than Grafana's reads take.
async fn fitted(
    session: &Session,
    uid: &str,
    path: &str,
    asked: usize,
    params: impl Fn(usize) -> Vec<(&'static str, String)>,
) -> Result<(Value, usize), GrafanaError> {
    let mut asked = asked;
    loop {
        match session.proxy(uid, path, &params(asked)).await {
            Err(GrafanaError::TooLarge(_)) if asked > 1 => asked /= 2,
            answer => return answer.map(|body| (body, asked)),
        }
    }
}

fn range(
    query: &str,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
    limit: usize,
    direction: &str,
) -> Vec<(&'static str, String)> {
    vec![
        ("query", query.to_string()),
        ("start", Window::nanos(from).to_string()),
        ("end", Window::nanos(to).to_string()),
        ("limit", limit.to_string()),
        ("direction", direction.to_string()),
    ]
}

pub async fn query(
    session: &Session,
    input: &Value,
    now: DateTime<Utc>,
) -> Result<Reply, GrafanaError> {
    let query = checked_query(text(input, "query").unwrap_or_default())?;
    let limit = bounded(input, "limit", 100, 1_000) as usize;
    let direction = match text(input, "direction").unwrap_or("backward") {
        direction @ ("backward" | "forward") => direction,
        _ => return Err(Invalid("`direction` must be backward or forward".into())),
    };
    let instant = input["instant"].as_bool().unwrap_or(false);
    let window = Window::read(input, Duration::hours(1), now)?;
    let uid = session
        .datasource(text(input, "datasource"), Kind::Loki)
        .await?;
    let path = match instant {
        true => "loki/api/v1/query",
        false => QUERY_RANGE,
    };
    let (body, asked) = fitted(session, &uid, path, limit, |limit| match instant {
        true => vec![
            ("query", query.to_string()),
            ("time", Window::nanos(window.to).to_string()),
            ("limit", limit.to_string()),
            ("direction", direction.to_string()),
        ],
        false => range(query, window.from, window.to, limit, direction),
    })
    .await?;
    answer(&body, query, window, asked, direction)
}

fn answer(
    body: &Value,
    query: &str,
    window: Window,
    limit: usize,
    direction: &str,
) -> Result<Reply, GrafanaError> {
    let data = &body["data"];
    let bytes = data["stats"]["summary"]["totalBytesProcessed"].clone();
    let nothing = || Reply::Nothing(format!("No lines matched {query} {}", window.said()));
    match data["resultType"].as_str() {
        Some("streams") => {
            let found: Vec<Line> = match direction {
                "forward" => lines(&data["result"]).into_iter().rev().collect(),
                _ => lines(&data["result"]),
            };
            let shown: Vec<Value> = found
                .iter()
                .map(Line::shown)
                .scan(0, |used, row| {
                    *used += estimate_json_bytes(&row);
                    (*used <= MAX_SHOWN_BYTES).then_some(row)
                })
                .collect();
            let limited = found.len() >= limit || shown.len() < found.len();
            Ok(match found.is_empty() {
                true => nothing(),
                false => Reply::Found(fenced(
                    SOURCE,
                    [
                        ("result_type", json!("streams")),
                        ("lines_returned", json!(shown.len())),
                        ("limit_reached", json!(limited)),
                        ("bytes_processed", bytes),
                    ]
                    .into_iter()
                    .chain(window.facts())
                    .chain(warnings(body))
                    .chain(limited.then(|| {
                        ("hint", json!("More lines matched than are shown: narrow the window or the query, or use grafana.loki_export for every line"))
                    })),
                    &Value::Array(shown),
                )),
            })
        }
        _ => {
            let (facts, rows) = series(data, MAX_SERIES)?;
            Ok(match rows.as_array().is_some_and(Vec::is_empty) {
                true => nothing(),
                false => Reply::Found(fenced(
                    SOURCE,
                    facts
                        .into_iter()
                        .chain([("bytes_processed", bytes)])
                        .chain(window.facts())
                        .chain(warnings(body)),
                    &rows,
                )),
            })
        }
    }
}

pub async fn labels(
    session: &Session,
    input: &Value,
    now: DateTime<Utc>,
) -> Result<Reply, GrafanaError> {
    let window = Window::read(input, Duration::hours(6), now)?;
    let uid = session
        .datasource(text(input, "datasource"), Kind::Loki)
        .await?;
    LABELS.list(session, &uid, input, window).await
}

/// Where an export's backward paging stands: the exclusive end of the next
/// page, and the lines already taken at the oldest time seen, which the
/// next page repeats.
#[derive(Debug, Clone, PartialEq)]
pub struct Pager {
    pub end: i64,
    boundary: Option<(i64, HashSet<(String, String)>)>,
}

/// What one page of an export gave.
#[derive(Debug, PartialEq)]
pub enum Step {
    More(Pager, Vec<Line>),
    Done(Vec<Line>),
}

impl Pager {
    pub fn new(end: i64) -> Self {
        Self {
            end,
            boundary: None,
        }
    }

    /// The new lines of a page asked for with `asked` lines, and where the
    /// next one ends. Loki's end is exclusive, so the next page ends one
    /// nanosecond past the oldest line seen and the lines repeated at that
    /// nanosecond are skipped; a page of nothing but repeats ends the next
    /// at the boundary itself, so paging always moves.
    pub fn next(self, page: Vec<Line>, asked: usize) -> Step {
        let complete = page.len() < asked;
        let Some(oldest) = page.iter().map(|l| l.nanos).min() else {
            return Step::Done(Vec::new());
        };
        let repeated = |line: &Line| {
            self.boundary
                .as_ref()
                .is_some_and(|(at, seen)| line.nanos == *at && seen.contains(&line.key()))
        };
        let fresh: Vec<Line> = page.iter().filter(|l| !repeated(l)).cloned().collect();
        if complete {
            return Step::Done(fresh);
        }
        let pager = match fresh.is_empty() {
            true => Self::new(oldest),
            false => Self {
                end: oldest + 1,
                boundary: Some((
                    oldest,
                    page.iter()
                        .filter(|l| l.nanos == oldest)
                        .map(Line::key)
                        .chain(
                            self.boundary
                                .into_iter()
                                .filter(|(at, _)| *at == oldest)
                                .flat_map(|(_, seen)| seen),
                        )
                        .collect(),
                )),
            },
        };
        Step::More(pager, fresh)
    }
}

pub async fn export(
    session: &Session,
    input: &Value,
    now: DateTime<Utc>,
) -> Result<Reply, GrafanaError> {
    let query = checked_query(text(input, "query").unwrap_or_default())?;
    if present(&input["from"]).is_none() {
        return Err(Invalid(
            "`from` is required: the start of the export's window".into(),
        ));
    }
    let window = Window::read(input, Duration::hours(1), now)?;
    let max = bounded(input, "max_records", 20_000, 100_000) as usize;
    let format = Format::from_input(input).map_err(Invalid)?;
    let destination = Destination::current().map_err(GrafanaError::Failed)?;
    let uid = session
        .datasource(text(input, "datasource"), Kind::Loki)
        .await?;
    let (rows, capped) = page_through(session, &uid, query, window, max).await?;
    if rows.is_empty() {
        return Ok(Reply::Nothing(format!(
            "No lines matched {query} {}",
            window.said()
        )));
    }
    let cap_note = match capped {
        true => format!(
            " Stopped at {} lines: narrow the window or the query for the rest.",
            rows.len()
        ),
        false => String::new(),
    };
    EXPORT
        .deliver(&destination, format, rows, &cap_note)
        .map(Reply::Found)
        .map_err(GrafanaError::Failed)
}

/// Every line of `query` in `window` as export rows, newest first, at most
/// `max`, and whether more were left.
async fn page_through(
    session: &Session,
    uid: &str,
    query: &str,
    window: Window,
    max: usize,
) -> Result<(Vec<Value>, bool), GrafanaError> {
    let start = Window::nanos(window.from);
    let mut pager = Pager::new(Window::nanos(window.to));
    let mut taken: Vec<Value> = Vec::new();
    let mut bytes = 0;
    let mut page = EXPORT_PAGE;
    loop {
        let to = DateTime::from_timestamp_nanos(pager.end);
        let (found, asked) = newest(
            session,
            uid,
            query,
            (window.from, to),
            page.min(max - taken.len()),
        )
        .await?;
        page = asked;
        let (next, fresh) = match pager.next(found, asked) {
            Step::More(next, fresh) => (Some(next), fresh),
            Step::Done(fresh) => (None, fresh),
        };
        let rows: Vec<Value> = fresh.iter().map(Line::row).collect();
        bytes += rows.iter().map(estimate_json_bytes).sum::<usize>();
        taken.extend(rows);
        let full = taken.len() >= max || bytes > MAX_RESULT_BYTES;
        match (next.filter(|p| p.end > start), full) {
            (Some(next), false) => pager = next,
            (more, _) => return Ok((taken, full && more.is_some())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(nanos: i64, stream: &str, text: &str) -> Line {
        Line {
            nanos,
            labels: Map::from_iter([("app".to_string(), json!(stream))]),
            text: text.to_string(),
        }
    }

    #[test]
    fn streams_flatten_newest_first() {
        let result = json!([
            { "stream": { "app": "api" }, "values": [["30", "c"], ["10", "a"]] },
            { "stream": { "app": "web" }, "values": [["20", "b"], ["bad", "x"]] }
        ]);
        let found = lines(&result);
        assert_eq!(
            found.iter().map(|l| l.text.as_str()).collect::<Vec<_>>(),
            ["c", "b", "a"]
        );
        assert_eq!(found[1].label(&SERVICE_LABELS), Some("web"));
    }

    #[test]
    fn a_trace_id_from_a_label_or_the_line() {
        let mut labelled = line(1, "api", "boom");
        labelled
            .labels
            .insert("traceID".into(), json!("ABCDEF0123456789"));
        assert_eq!(labelled.trace_id().as_deref(), Some("abcdef0123456789"));
        let logfmt = line(
            1,
            "api",
            "level=error trace_id=0af7651916cd43dd8448eb211c80319c msg=x",
        );
        assert_eq!(
            logfmt.trace_id().as_deref(),
            Some("0af7651916cd43dd8448eb211c80319c")
        );
        let json_line = line(1, "api", r#"{"traceId":"00000000000000a1","msg":"x"}"#);
        assert_eq!(json_line.trace_id().as_deref(), Some("00000000000000a1"));
        assert_eq!(line(1, "api", "trace_id=short").trace_id(), None);
    }

    #[test]
    fn a_long_line_is_cut_and_said_to_be() {
        let shown = line(1, "api", &"x".repeat(MAX_LINE_CHARS + 5)).shown();
        assert_eq!(shown["line"].as_str().unwrap().len(), MAX_LINE_CHARS);
        assert_eq!(shown["truncated"], true);
        assert!(line(1, "api", "short").shown().get("truncated").is_none());
    }

    #[test]
    fn an_answer_of_streams_is_fenced_with_its_facts() {
        let now = DateTime::from_timestamp(10_000, 0).unwrap();
        let window = Window::read(&json!({}), Duration::hours(1), now).unwrap();
        let body = json!({ "data": {
            "resultType": "streams",
            "result": [{ "stream": { "app": "api" }, "values": [["1", "a"], ["2", "b"]] }],
            "stats": { "summary": { "totalBytesProcessed": 42 } }
        }});
        let Reply::Found(out) = answer(&body, "{app=\"api\"}", window, 2, "backward").unwrap()
        else {
            panic!("lines were found");
        };
        assert_eq!(out["lines_returned"], 2);
        assert_eq!(out["limit_reached"], true);
        assert_eq!(out["bytes_processed"], 42);
        assert!(out["hint"].is_string());
        assert!(out["data"].as_str().unwrap().contains("\"line\":\"b\""));
        let empty = json!({ "data": { "resultType": "streams", "result": [] } });
        assert!(
            matches!(answer(&empty, "{app=\"api\"}", window, 2, "backward").unwrap(), Reply::Nothing(m) if m.starts_with("No lines matched"))
        );
        let matrix = json!({ "data": { "resultType": "matrix", "result": [
            { "metric": { "app": "api" }, "values": [[1, "3"]] }
        ]}});
        let Reply::Found(out) =
            answer(&matrix, "rate({app=\"api\"}[1m])", window, 2, "backward").unwrap()
        else {
            panic!("a series was found");
        };
        assert_eq!(out["series_total"], 1);
    }

    #[test]
    fn forward_lines_come_oldest_first_and_long_answers_stop_at_the_budget() {
        let now = DateTime::from_timestamp(10_000, 0).unwrap();
        let window = Window::read(&json!({}), Duration::hours(1), now).unwrap();
        let body = json!({ "data": { "resultType": "streams", "result": [
            { "stream": { "app": "api" }, "values": [["3", "c"], ["1", "a"], ["2", "b"]] }
        ]}});
        let order = |direction: &str| {
            let Reply::Found(out) = answer(&body, "{app=\"api\"}", window, 10, direction).unwrap()
            else {
                panic!("lines were found");
            };
            let data = out["data"].as_str().unwrap().to_string();
            ["\"line\":\"a\"", "\"line\":\"b\"", "\"line\":\"c\""].map(|l| data.find(l).unwrap())
        };
        let [a, b, c] = order("forward");
        assert!(a < b && b < c);
        let [a, b, c] = order("backward");
        assert!(c < b && b < a);
        let long: Vec<Value> = (0..400)
            .map(|i| json!([i.to_string(), "x".repeat(MAX_LINE_CHARS)]))
            .collect();
        let wide = json!({ "data": { "resultType": "streams", "result": [
            { "stream": { "app": "api" }, "values": long }
        ]}});
        let Reply::Found(out) = answer(&wide, "{app=\"api\"}", window, 1_000, "backward").unwrap()
        else {
            panic!("lines were found");
        };
        let returned = out["lines_returned"].as_u64().unwrap();
        assert!(returned > 0 && returned < 400, "{returned}");
        assert_eq!(out["limit_reached"], true);
        assert!(out["data"].as_str().unwrap().len() < MAX_SHOWN_BYTES + 16 * 1024);
    }

    #[test]
    fn paging_over_a_shared_boundary_loses_and_repeats_nothing() {
        let first = vec![line(50, "a", "5"), line(40, "a", "4"), line(30, "a", "3a")];
        let Step::More(pager, taken) = Pager::new(100).next(first, 3) else {
            panic!("a full page asks for more");
        };
        assert_eq!(taken.len(), 3);
        assert_eq!(pager.end, 31);
        let second = vec![line(30, "a", "3a"), line(30, "b", "3b"), line(20, "a", "2")];
        let Step::More(pager, taken) = pager.next(second, 3) else {
            panic!("a full page asks for more");
        };
        assert_eq!(
            taken.iter().map(|l| l.text.as_str()).collect::<Vec<_>>(),
            ["3b", "2"]
        );
        assert_eq!(pager.end, 21);
        let Step::Done(taken) = pager.next(vec![line(20, "a", "2"), line(10, "a", "1")], 3) else {
            panic!("a short page is the last");
        };
        assert_eq!(
            taken.iter().map(|l| l.text.as_str()).collect::<Vec<_>>(),
            ["1"]
        );
    }

    #[test]
    fn a_page_of_only_repeats_still_moves() {
        let Step::More(pager, _) =
            Pager::new(100).next(vec![line(30, "a", "x"), line(30, "b", "y")], 2)
        else {
            panic!("a full page asks for more");
        };
        let Step::More(pager, taken) = pager.next(vec![line(30, "a", "x"), line(30, "b", "y")], 2)
        else {
            panic!("a full page asks for more");
        };
        assert!(taken.is_empty());
        assert_eq!(pager.end, 30);
        assert_eq!(Pager::new(100).next(Vec::new(), 2), Step::Done(Vec::new()));
    }

    #[test]
    fn an_export_row_names_its_service_level_and_trace() {
        let mut l = line(
            1_700_000_000_123_456_789,
            "api",
            "failed trace_id=0af7651916cd43dd",
        );
        l.labels.insert("detected_level".into(), json!("error"));
        let row = l.row();
        assert_eq!(row["service"], "api");
        assert_eq!(row["level"], "error");
        assert_eq!(row["trace_id"], "0af7651916cd43dd");
        assert_eq!(row["time"], "2023-11-14T22:13:20.123456789Z");
        assert!(EXPORT.columns.iter().all(|c| row.get(*c).is_some()));
    }
}
