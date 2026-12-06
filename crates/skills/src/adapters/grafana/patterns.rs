use std::collections::BTreeMap;
use std::sync::LazyLock;

use chrono::{DateTime, Duration, Utc};
use regex::Regex;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::client::GrafanaError::{self, Invalid};
use super::client::{checked_label, checked_query, hex, Kind, Session};
use super::loki::{newest, Line};
use super::query::{bounded, cut, rfc3339_nanos, text, Window};

const DEFAULT_FILTER: &str = r#"|~ "(?i)(error|exception|panic|fatal|critical)""#;
const FALLBACK_GROUPS: [&str; 3] = ["service", "app", "job"];
const MESSAGE_FIELDS: [&str; 4] = ["msg", "message", "error", "err"];
const MAX_PATTERN_CHARS: usize = 200;
const MAX_EXAMPLE_CHARS: usize = 300;
const PATTERNS_PER_GROUP: usize = 20;
const MAX_FINDINGS: usize = 100;

struct Placeholder {
    pattern: Regex,
    with: &'static str,
    needs_digit: bool,
}

static PLACEHOLDERS: LazyLock<Vec<Placeholder>> = LazyLock::new(|| {
    [
        (
            r"(?i)\b[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\b",
            "<uuid>",
            false,
        ),
        (
            r"(?:\d{4}-\d{2}-\d{2}[T ])?\d{2}:\d{2}:\d{2}(?:[.,]\d+)?(?:Z|[+-]\d{2}:?\d{2})?",
            "<time>",
            false,
        ),
        (r"[\w.+-]+@[\w-]+(?:\.[\w-]+)+", "<email>", false),
        (r"\b(?:\d{1,3}\.){3}\d{1,3}(?::\d+)?\b", "<ip>", false),
        (
            r"(?i)(?:\b[0-9a-f]{1,4})?(?::[0-9a-f]{0,4}){2,7}\b",
            "<ip>",
            true,
        ),
        (r"(?i)\b(?:0x)?[0-9a-f]{8,}\b", "<hex>", false),
        (r"\b\d+(?:\.\d+)?\b", "<n>", false),
        (r"\s+", " ", false),
    ]
    .into_iter()
    .map(|(pattern, with, needs_digit)| Placeholder {
        pattern: Regex::new(pattern).expect("a placeholder pattern is valid"),
        with,
        needs_digit,
    })
    .collect()
});

impl Placeholder {
    fn apply(&self, text: &str) -> String {
        self.pattern
            .replace_all(text, |found: &regex::Captures<'_>| {
                let all = &found[0];
                match self.needs_digit && !all.chars().any(|c| c.is_ascii_digit()) {
                    true => all.to_string(),
                    false => self.with.to_string(),
                }
            })
            .into_owned()
    }
}

/// A log message with what varies between occurrences (ids, times,
/// addresses, numbers) replaced by placeholders, quoted text kept.
pub fn normalised(message: &str) -> String {
    let replaced = PLACEHOLDERS
        .iter()
        .fold(message.to_string(), |text, placeholder| {
            placeholder.apply(&text)
        });
    cut(replaced.trim(), MAX_PATTERN_CHARS).0
}

/// The message of a line: a JSON line's `msg`, `message`, `error` or `err`,
/// else the line.
pub fn message(line: &str) -> String {
    serde_json::from_str::<Value>(line)
        .ok()
        .and_then(|value| {
            MESSAGE_FIELDS.iter().find_map(|key| {
                value[*key]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .map(str::to_string)
            })
        })
        .unwrap_or_else(|| line.to_string())
}

/// What a line is grouped under: the `group_by` label, else the usual
/// service labels, else `unknown`.
fn group_of(line: &Line, group_by: &str) -> String {
    line.label(&[group_by])
        .or_else(|| line.label(&FALLBACK_GROUPS))
        .unwrap_or("unknown")
        .to_string()
}

#[derive(Debug, Default)]
struct Seen {
    count: usize,
    first: i64,
    last: i64,
    example: String,
}

impl Seen {
    fn with(self, line: &Line) -> Self {
        match self.count {
            0 => Self {
                count: 1,
                first: line.nanos,
                last: line.nanos,
                example: line.text.clone(),
            },
            count => Self {
                count: count + 1,
                first: self.first.min(line.nanos),
                last: self.last.max(line.nanos),
                example: match line.nanos > self.last {
                    true => line.text.clone(),
                    false => self.example,
                },
            },
        }
    }
}

/// A finding per (group, pattern), the newest first seen first, so a new
/// kind of line is never crowded out by older frequent ones: at most twenty
/// a group with the rest of it as one `other` finding, at most a hundred.
pub fn found(lines: &[Line], group_by: &str) -> Vec<Value> {
    let tally = lines.iter().fold(
        BTreeMap::<(String, String), Seen>::new(),
        |mut tally, line| {
            let key = (group_of(line, group_by), normalised(&message(&line.text)));
            let seen = tally.remove(&key).unwrap_or_default().with(line);
            tally.insert(key, seen);
            tally
        },
    );
    let by_group = tally.into_iter().fold(
        BTreeMap::<String, Vec<(String, Seen)>>::new(),
        |mut groups, ((group, pattern), seen)| {
            groups.entry(group).or_default().push((pattern, seen));
            groups
        },
    );
    let mut findings: Vec<(i64, Value)> = by_group
        .into_iter()
        .flat_map(|(group, mut patterns)| {
            patterns.sort_by(|a, b| {
                b.1.first
                    .cmp(&a.1.first)
                    .then_with(|| b.1.count.cmp(&a.1.count))
                    .then_with(|| a.0.cmp(&b.0))
            });
            let rest = patterns.split_off(patterns.len().min(PATTERNS_PER_GROUP));
            let other = other_finding(&group, &rest);
            patterns
                .into_iter()
                .map(|(pattern, seen)| (seen.first, pattern_finding(&group, &pattern, &seen)))
                .chain(other)
                .collect::<Vec<_>>()
        })
        .collect();
    findings.sort_by(|a, b| b.0.cmp(&a.0));
    findings
        .into_iter()
        .take(MAX_FINDINGS)
        .map(|(_, f)| f)
        .collect()
}

/// A finding's id under `group`: what it holds, hashed, after `prefix`.
fn finding_id<'a>(group: &str, prefix: &str, held: impl IntoIterator<Item = &'a str>) -> String {
    let digest = held
        .into_iter()
        .fold(Sha256::new().chain_update(group), |hash, pattern| {
            hash.chain_update("\n").chain_update(pattern)
        })
        .finalize();
    format!("pattern:{group}:{prefix}{}", &hex(&digest)[..12])
}

fn pattern_finding(group: &str, pattern: &str, seen: &Seen) -> Value {
    json!({
        "id": finding_id(group, "", [pattern]),
        "service": group,
        "pattern": pattern,
        "count": seen.count,
        "first_seen": rfc3339_nanos(seen.first),
        "last_seen": rfc3339_nanos(seen.last),
        "example": cut(&seen.example, MAX_EXAMPLE_CHARS).0,
        "summary": format!("{group}: new kind of error line, {} seen: {pattern}", seen.count),
    })
}

fn other_finding(group: &str, rest: &[(String, Seen)]) -> Option<(i64, Value)> {
    let count: usize = rest.iter().map(|(_, s)| s.count).sum();
    let first = rest.iter().map(|(_, s)| s.first).max()?;
    let mut kinds: Vec<&str> = rest.iter().map(|(pattern, _)| pattern.as_str()).collect();
    kinds.sort_unstable();
    Some((
        first,
        json!({
            "id": finding_id(group, "other:", kinds),
            "service": group,
            "pattern": null,
            "count": count,
            "first_seen": rest.iter().map(|(_, s)| s.first).min().map(rfc3339_nanos),
            "last_seen": rest.iter().map(|(_, s)| s.last).max().map(rfc3339_nanos),
            "example": rest.first().map(|(_, s)| cut(&s.example, MAX_EXAMPLE_CHARS).0),
            "summary": format!("{group}: and {} older kinds of error line, {count} seen", rest.len()),
        }),
    ))
}

pub async fn findings(
    session: &Session,
    input: &Value,
    now: DateTime<Utc>,
) -> Result<Value, GrafanaError> {
    let selector = text(input, "selector")
        .filter(|s| s.starts_with('{'))
        .ok_or_else(|| {
            Invalid("`selector` is required: a stream selector like {namespace=\"prod\"}".into())
        })?;
    let filter = match &input["filter"] {
        Value::String(f) => f.trim(),
        _ => DEFAULT_FILTER,
    };
    let group_by = checked_label(text(input, "group_by").unwrap_or("service_name"))?;
    let minutes = bounded(input, "minutes", 60, 1_440).max(5);
    let limit = bounded(input, "limit", 2_000, 5_000) as usize;
    let query = checked_query(&format!("{selector} {filter}"))?.to_string();
    let window = Window {
        from: now - Duration::minutes(minutes as i64),
        to: now,
    };
    let uid = session
        .datasource(text(input, "datasource"), Kind::Loki)
        .await?;
    let (lines, asked) = newest(session, &uid, &query, (window.from, window.to), limit).await?;
    let findings = found(&lines, group_by);
    Ok(json!({
        "findings": findings,
        "lines_sampled": lines.len(),
        "sample_limit": asked,
        "sampled_all": lines.len() < asked,
        "query": query,
        "minutes": minutes,
    }))
}

#[cfg(test)]
mod tests {
    use serde_json::Map;

    use super::*;

    fn line(nanos: i64, labels: &[(&str, &str)], text: &str) -> Line {
        Line {
            nanos,
            labels: labels
                .iter()
                .map(|(k, v)| (k.to_string(), json!(v)))
                .collect::<Map<_, _>>(),
            text: text.to_string(),
        }
    }

    #[test]
    fn each_varying_part_becomes_a_placeholder() {
        assert_eq!(
            normalised("user 9f8b2c1e-4d3a-4b5c-8d7e-6f5a4b3c2d1e at 2026-12-01T10:00:00.123Z from 10.0.0.12:443 mail ops@example.com sha deadbeefcafe1234 took 35ms retry 3"),
            "user <uuid> at <time> from <ip> mail <email> sha <hex> took 35ms retry <n>"
        );
        assert_eq!(
            normalised("conn fe80::1:2:3 lost at 10:00:05"),
            "conn <ip> lost at <time>"
        );
        assert_eq!(normalised("in crate::db::pool"), "in crate::db::pool");
        assert_eq!(
            normalised("relation  \"users\"   does not exist (id 42)"),
            "relation \"users\" does not exist (id <n>)"
        );
        assert_eq!(normalised(&"z".repeat(500)).len(), MAX_PATTERN_CHARS);
    }

    #[test]
    fn a_json_line_gives_its_message() {
        assert_eq!(message(r#"{"level":"error","msg":"db down"}"#), "db down");
        assert_eq!(message(r#"{"err":"x","message":""}"#), "x");
        assert_eq!(message("plain text"), "plain text");
    }

    #[test]
    fn lines_group_by_label_then_fallbacks() {
        let found = found(
            &[
                line(1, &[("service_name", "api")], "timeout after 30 s"),
                line(2, &[("job", "worker")], "timeout after 31 s"),
                line(3, &[], "boom"),
            ],
            "service_name",
        );
        let services: Vec<&str> = found
            .iter()
            .map(|f| f["service"].as_str().unwrap())
            .collect();
        assert_eq!(services.len(), 3);
        for service in ["api", "worker", "unknown"] {
            assert!(services.contains(&service), "{service}");
        }
    }

    #[test]
    fn ids_are_stable_and_counts_merge_variants() {
        let lines = [
            line(1, &[("app", "api")], "timeout after 30 s"),
            line(5, &[("app", "api")], "timeout after 45 s"),
        ];
        let first = found(&lines, "service_name");
        let reversed: Vec<Line> = lines.iter().rev().cloned().collect();
        let second = found(&reversed, "service_name");
        assert_eq!(first, second);
        assert_eq!(first.len(), 1);
        assert_eq!(first[0]["count"], 2);
        assert_eq!(first[0]["example"], "timeout after 45 s");
        assert!(first[0]["id"].as_str().unwrap().starts_with("pattern:api:"));
        assert_eq!(
            first[0]["id"].as_str().unwrap().len(),
            "pattern:api:".len() + 12
        );
    }

    #[test]
    fn past_twenty_kinds_a_service_has_one_other() {
        let lines: Vec<Line> = (0..25)
            .map(|i| {
                line(
                    i,
                    &[("service_name", "api")],
                    &format!("failure kind {}", "x".repeat(i as usize + 1)),
                )
            })
            .collect();
        let found = found(&lines, "service_name");
        assert_eq!(found.len(), PATTERNS_PER_GROUP + 1);
        let other_id = |found: &[Value]| {
            found
                .iter()
                .filter_map(|f| f["id"].as_str())
                .find(|id| id.starts_with("pattern:api:other:"))
                .map(str::to_string)
                .unwrap()
        };
        let other = found
            .iter()
            .find(|f| f["id"] == other_id(&found).as_str())
            .unwrap();
        assert_eq!(other["count"], 5);
        assert!(other["summary"].as_str().unwrap().contains("5 older kinds"));
        let again: Vec<Line> = lines.iter().rev().cloned().collect();
        assert_eq!(
            other_id(&found),
            other_id(&super::found(&again, "service_name"))
        );
        let more: Vec<Line> = lines
            .iter()
            .cloned()
            .chain([line(0, &[("service_name", "api")], "failure kind z")])
            .collect();
        assert_ne!(
            other_id(&found),
            other_id(&super::found(&more, "service_name"))
        );
    }

    #[test]
    fn a_new_rare_kind_is_found_among_older_frequent_ones() {
        let old: Vec<Line> = (0..30)
            .flat_map(|kind| {
                (0..10).map(move |n| {
                    line(
                        kind * 10 + n,
                        &[("service_name", "api")],
                        &format!("old failure {}", "y".repeat(kind as usize + 1)),
                    )
                })
            })
            .collect();
        let fresh = line(10_000, &[("service_name", "api")], "brand new failure");
        let found = found(&[old, vec![fresh]].concat(), "service_name");
        assert_eq!(found[0]["pattern"], "brand new failure");
        assert_eq!(found[0]["count"], 1);
        assert_eq!(found.len(), PATTERNS_PER_GROUP + 1);
    }
}
