//! Events as every source keeps them, and the occurrences a window shows:
//! a recurring event's rule, extra dates, skipped dates and changed
//! occurrences, expanded in the event's own zone so its local time holds
//! across daylight saving.

use std::collections::BTreeSet;
use std::str::FromStr;

use chrono::{DateTime, Duration, NaiveDate, TimeZone, Utc};
use rrule::{RRuleSet, Tz as RTz};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::when::{When, Window, Zone};

/// The most occurrences one event gives one window.
pub const MAX_OCCURRENCES: u16 = 1000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attendee {
    pub email: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response: Option<String>,
}

/// How an event repeats: rule lines (`RRULE:…`), extra starts, and starts
/// skipped, each as [`When::key`] names them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rule {
    pub lines: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra: Vec<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<DateTime<Utc>>,
}

/// One occurrence of a series as changed on its own, or cancelled.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Changed {
    pub key: DateTime<Utc>,
    pub event: Option<Box<Event>>,
}

/// An event as a source keeps it, perhaps repeating.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Event {
    pub id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub notes: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub location: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
    pub when: When,
    pub busy: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule: Option<Rule>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changed: Vec<Changed>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attendees: Vec<Attendee>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<i32>,
}

/// What a view shows: one event, or one occurrence of a series.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Occurrence {
    pub key: String,
    pub calendar: Uuid,
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub occurrence: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub series: Option<String>,
    pub title: String,
    pub when: When,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub location: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub notes: String,
    pub busy: bool,
    pub recurring: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub attendees: Vec<Attendee>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
    pub editable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision: Option<i32>,
    /// The iCalendar UID, which the same event has in every calendar app.
    #[serde(skip)]
    pub uid: Option<String>,
    /// Who organised it, by address, where the source says.
    #[serde(skip)]
    pub organizer: Option<String>,
    /// Where else it is, in words, when it shows once for many calendars.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub also: Option<String>,
    /// The other calendars it shows once for.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub elsewhere: Vec<Uuid>,
}

impl Occurrence {
    /// `event` as it shows in `calendar`, as the occurrence named `key` of
    /// its series when it repeats.
    pub fn of(
        calendar: Uuid,
        event: &Event,
        key: Option<DateTime<Utc>>,
        series: Option<&str>,
        editable: bool,
    ) -> Self {
        Self {
            key: match key {
                Some(at) => format!("{calendar}/{}/{}", event.id, at.timestamp()),
                None => format!("{calendar}/{}", event.id),
            },
            calendar,
            id: event.id.clone(),
            occurrence: key,
            series: series.map(str::to_string),
            title: event.title.clone(),
            when: event.when,
            location: event.location.clone(),
            notes: event.notes.clone(),
            busy: event.busy,
            recurring: key.is_some() || series.is_some(),
            attendees: event.attendees.clone(),
            link: event.link.clone(),
            editable,
            revision: event.revision,
            uid: None,
            organizer: None,
            also: None,
            elsewhere: Vec::new(),
        }
    }

    /// It as named by its iCalendar UID.
    #[must_use]
    pub fn with_uid(self, uid: Option<String>) -> Self {
        Self { uid, ..self }
    }

    /// It as organised by `organizer`, an address.
    #[must_use]
    pub fn with_organizer(self, organizer: Option<String>) -> Self {
        Self {
            organizer: organizer.map(|o| o.trim().to_lowercase()),
            ..self
        }
    }
}

/// The occurrences of `event` in `window`; whether its rule gave more than
/// [`MAX_OCCURRENCES`]; and why its rule couldn't be read, if so (it then
/// shows once, as written).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Expanded {
    pub occurrences: Vec<(Event, Option<DateTime<Utc>>)>,
    pub cut: bool,
    pub problem: Option<String>,
}

pub fn expand(event: &Event, window: &Window) -> Expanded {
    let Some(rule) = event
        .rule
        .as_ref()
        .filter(|r| !r.lines.is_empty() || !r.extra.is_empty())
    else {
        return Expanded {
            occurrences: event
                .when
                .overlaps(window)
                .then(|| (event.clone(), None))
                .into_iter()
                .collect(),
            ..Expanded::default()
        };
    };
    match starts(event, rule, window) {
        Err(problem) => Expanded {
            occurrences: event
                .when
                .overlaps(window)
                .then(|| (event.clone(), None))
                .into_iter()
                .collect(),
            cut: false,
            problem: Some(format!(
                "The repeat of \"{}\" couldn't be read ({problem}), so it shows once.",
                event.title
            )),
        },
        Ok((keys, cut)) => {
            let changed: BTreeSet<DateTime<Utc>> = event.changed.iter().map(|c| c.key).collect();
            let skipped: BTreeSet<DateTime<Utc>> = rule.skipped.iter().copied().collect();
            let plain = keys
                .into_iter()
                .filter(|k| !changed.contains(k) && !skipped.contains(k))
                .map(|k| {
                    (
                        Event {
                            when: event.when.moved_to(k),
                            rule: None,
                            changed: Vec::new(),
                            ..event.clone()
                        },
                        Some(k),
                    )
                })
                .filter(|(e, _)| e.when.overlaps(window));
            let own = event
                .changed
                .iter()
                .filter(|c| !skipped.contains(&c.key))
                .filter_map(|c| c.event.as_deref().map(|e| (e.clone(), Some(c.key))))
                .filter(|(e, _)| e.when.overlaps(window));
            let mut occurrences: Vec<_> = plain.chain(own).collect();
            occurrences.sort_by_key(|(e, _)| e.when.span(window.zone).0);
            Expanded {
                occurrences,
                cut,
                problem: None,
            }
        }
    }
}

/// The zone a series repeats in: its own, else UTC (whole days repeat as
/// midnights in UTC, which [`When::key`] names them by).
fn zone_of(when: When) -> RTz {
    match when {
        When::Timed {
            zone: Some(Zone(tz)),
            ..
        } => RTz::Tz(tz),
        _ => RTz::UTC,
    }
}

fn starts(
    event: &Event,
    rule: &Rule,
    window: &Window,
) -> Result<(Vec<DateTime<Utc>>, bool), String> {
    starts_upto(event, rule, window, MAX_OCCURRENCES)
}

fn starts_upto(
    event: &Event,
    rule: &Rule,
    window: &Window,
    most: u16,
) -> Result<(Vec<DateTime<Utc>>, bool), String> {
    let tz = zone_of(event.when);
    let first = event.when.key().with_timezone(&tz);
    let dtstart = match tz {
        RTz::Tz(zone) => format!(
            "DTSTART;TZID={}:{}",
            zone.name(),
            first.format("%Y%m%dT%H%M%S")
        ),
        _ => format!("DTSTART:{}", first.format("%Y%m%dT%H%M%SZ")),
    };
    let text = std::iter::once(dtstart)
        .chain(rule.lines.iter().map(|l| until_in_utc(&line(l), tz)))
        .collect::<Vec<_>>()
        .join("\n");
    let set = RRuleSet::from_str(&text).map_err(|e| e.to_string())?;
    let set = rule
        .extra
        .iter()
        .fold(set, |set, at| set.rdate(at.with_timezone(&tz)));
    let reach = event.when.length() + Duration::days(1);
    let after = (window.from - reach).with_timezone(&tz);
    let before = (window.to + Duration::days(1)).with_timezone(&tz);
    let found = set.after(after).before(before).all(most);
    let cut = found.limited && found.dates.len() >= usize::from(most);
    Ok((
        found
            .dates
            .into_iter()
            .map(|d| Utc.from_utc_datetime(&d.naive_utc()))
            .collect(),
        cut,
    ))
}

/// `line` with its `UNTIL` in UTC, as the parser takes it beside a start
/// in a zone: a bare date lasts to the end of that day, a floating time is
/// read in `tz`.
fn until_in_utc(line: &str, tz: RTz) -> String {
    let Some(rule) = line.strip_prefix("RRULE:") else {
        return line.to_string();
    };
    let zone = match tz {
        RTz::Tz(zone) => Zone(zone),
        _ => Zone::UTC,
    };
    let utc = |value: &str| -> Option<String> {
        let at = match value.len() {
            8 => NaiveDate::parse_from_str(value, "%Y%m%d")
                .ok()
                .map(|d| zone.midnight(d + Duration::days(1)) - Duration::seconds(1))?,
            15 => chrono::NaiveDateTime::parse_from_str(value, "%Y%m%dT%H%M%S")
                .ok()
                .map(|t| zone.at(t.date(), t.time()))?,
            _ => return None,
        };
        Some(at.format("%Y%m%dT%H%M%SZ").to_string())
    };
    let parts: Vec<String> = rule
        .split(';')
        .map(|part| match part.split_once('=') {
            Some((name, value)) if name.eq_ignore_ascii_case("UNTIL") => {
                utc(value).map_or_else(|| part.to_string(), |v| format!("UNTIL={v}"))
            }
            _ => part.to_string(),
        })
        .collect();
    format!("RRULE:{}", parts.join(";"))
}

/// A rule line as the parser takes it: `RRULE:` when it names none.
fn line(text: &str) -> String {
    let text = text.trim();
    match text.split_once(':') {
        Some((name, _))
            if name
                .chars()
                .all(|c| c.is_ascii_uppercase() || c == '-' || c == ';' || c == '=') =>
        {
            text.to_string()
        }
        _ => format!("RRULE:{text}"),
    }
}

/// `text` as a rule line for a series at `when`, or why it can't repeat so.
pub fn checked_line(when: When, text: &str) -> Result<String, String> {
    let ruled = line(text);
    let only_a_rule = ruled
        .strip_prefix("RRULE:")
        .is_some_and(|rest| !rest.is_empty() && !rest.contains(':'))
        && !ruled.chars().any(char::is_control);
    if !only_a_rule {
        return Err("Give one repeat rule, like FREQ=WEEKLY;BYDAY=MO.".into());
    }
    let rule = Rule {
        lines: vec![ruled],
        ..Rule::default()
    };
    let window = Window {
        from: when.key(),
        to: when.key() + Duration::days(1),
        zone: Zone::UTC,
    };
    starts(&probe(when), &rule, &window)
        .map(|_| rule.lines.concat())
        .map_err(|e| format!("That repeat can't be read ({e}); use one like FREQ=WEEKLY;BYDAY=MO."))
}

/// Whether `key` names an occurrence of a series at `when` repeating by
/// `rule`.
pub fn occurs(when: When, rule: &Rule, key: DateTime<Utc>) -> bool {
    let window = Window {
        from: key,
        to: key + Duration::seconds(1),
        zone: Zone::UTC,
    };
    starts(&probe(when), rule, &window).is_ok_and(|(keys, _)| keys.contains(&key))
}

fn probe(when: When) -> Event {
    Event {
        id: String::new(),
        title: String::new(),
        notes: String::new(),
        location: String::new(),
        link: None,
        when,
        busy: true,
        rule: None,
        changed: Vec::new(),
        attendees: Vec::new(),
        revision: None,
    }
}

fn parts(text: &str) -> Vec<(String, String)> {
    line(text)
        .trim_start_matches("RRULE:")
        .split(';')
        .filter_map(|p| p.split_once('='))
        .map(|(k, v)| (k.to_ascii_uppercase(), v.to_string()))
        .collect()
}

fn joined(parts: &[(String, String)]) -> String {
    format!(
        "RRULE:{}",
        parts
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join(";")
    )
}

/// A series at `when` repeating by `text`, split at its occurrence `key`:
/// the rule that ends it just before, and the rule the rest repeats by
/// from there (none when nothing is left).
pub fn split(
    when: When,
    text: &str,
    key: DateTime<Utc>,
) -> Result<(String, Option<String>), String> {
    let all = parts(text);
    let named = |wanted: &str| all.iter().find(|(name, _)| name == wanted).cloned();
    let open: Vec<(String, String)> = all
        .iter()
        .filter(|(name, _)| name != "COUNT" && name != "UNTIL")
        .cloned()
        .collect();
    let with = |last: Option<(String, String)>| {
        joined(&open.iter().cloned().chain(last).collect::<Vec<_>>())
    };
    let ended = with(Some((
        "UNTIL".to_string(),
        (key - Duration::seconds(1))
            .format("%Y%m%dT%H%M%SZ")
            .to_string(),
    )));
    let count = named("COUNT").and_then(|(_, n)| n.parse::<i64>().ok());
    let rest = match count {
        None => Some(with(named("UNTIL"))),
        Some(n) => {
            let rule = Rule {
                lines: vec![line(text)],
                ..Rule::default()
            };
            let window = Window {
                from: when.key(),
                to: key,
                zone: Zone::UTC,
            };
            let most = u16::try_from(n).unwrap_or(u16::MAX);
            let before = starts_upto(&probe(when), &rule, &window, most)?
                .0
                .into_iter()
                .filter(|k| *k < key)
                .count();
            let left = n - i64::try_from(before).unwrap_or(n);
            (left > 0).then(|| with(Some(("COUNT".to_string(), left.to_string()))))
        }
    };
    Ok((ended, rest))
}
