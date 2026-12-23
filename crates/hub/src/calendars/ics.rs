//! Calendar links (.ics): reading one into events, and fetching one from
//! the public internet only, never from this hub's own network.

use std::collections::BTreeMap;
use std::str::FromStr;
use std::time::Duration as StdDuration;

use async_trait::async_trait;
use chrono::{DateTime, Duration, NaiveDate, TimeZone, Utc};
use icalendar::{CalendarDateTime, Component, DatePerhapsTime, EventLike, Property};
use reqwest::header::{ETAG, IF_MODIFIED_SINCE, IF_NONE_MATCH, LAST_MODIFIED};
use reqwest::StatusCode;

use super::recur::{Changed, Event, Rule};
use super::when::{When, Zone};

/// The largest calendar a link may give.
pub const MAX_BYTES: usize = 10 * 1024 * 1024;
/// The most events kept from one link.
pub const MAX_EVENTS: usize = 20_000;
const FETCH_FOR: StdDuration = StdDuration::from_secs(30);

/// The link as fetched: `webcal` is https.
pub fn link(url: &str) -> Result<url::Url, String> {
    let url = url.trim();
    let url = ["webcals://", "webcal://"]
        .iter()
        .find_map(|scheme| url.strip_prefix(scheme))
        .map_or_else(|| url.to_string(), |rest| format!("https://{rest}"));
    let parsed = url::Url::parse(&url).map_err(|_| "That isn't a link I can read.".to_string())?;
    match parsed.scheme() {
        "https" | "http" => Ok(parsed),
        _ => Err("A calendar link starts with https:// or webcal://.".into()),
    }
}

/// What a fetch found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fetched {
    Body {
        text: String,
        etag: Option<String>,
        modified: Option<String>,
    },
    Unchanged,
}

/// What fetches a link: the public internet, or a test's.
#[async_trait]
pub trait Fetch: Send + Sync {
    async fn fetch(
        &self,
        url: &url::Url,
        etag: Option<&str>,
        modified: Option<&str>,
    ) -> Result<Fetched, String>;
}

/// The public internet, through the same guard the web tools use: no
/// private, loopback or link-local address, before or after a redirect.
pub struct Internet(reqwest::Client);

impl Default for Internet {
    fn default() -> Self {
        Self(workforce_agent::security::ssrf::ssrf_safe_client(
            FETCH_FOR, true,
        ))
    }
}

#[async_trait]
impl Fetch for Internet {
    async fn fetch(
        &self,
        url: &url::Url,
        etag: Option<&str>,
        modified: Option<&str>,
    ) -> Result<Fetched, String> {
        workforce_agent::security::ssrf::check_url_for_ssrf(url)
            .map_err(|why| format!("That link can't be fetched: {why}."))?;
        let request = [(IF_NONE_MATCH, etag), (IF_MODIFIED_SINCE, modified)]
            .into_iter()
            .filter_map(|(name, value)| value.map(|v| (name, v)))
            .fold(self.0.get(url.clone()), |r, (name, value)| {
                r.header(name, value)
            });
        let mut response = request
            .send()
            .await
            .map_err(|e| format!("The link couldn't be reached: {}.", e.without_url()))?;
        if response.status() == StatusCode::NOT_MODIFIED {
            return Ok(Fetched::Unchanged);
        }
        if !response.status().is_success() {
            return Err(format!("The link answered {}.", response.status()));
        }
        let header = |name| {
            response
                .headers()
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
        };
        let (etag, modified) = (header(ETAG), header(LAST_MODIFIED));
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|e| format!("The link stopped answering: {}.", e.without_url()))?
        {
            body.extend_from_slice(&chunk);
            if body.len() > MAX_BYTES {
                return Err(format!(
                    "That calendar is over {} MiB, more than Desk takes.",
                    MAX_BYTES / (1024 * 1024)
                ));
            }
        }
        let text = String::from_utf8(body).map_err(|_| NOT_A_CALENDAR.to_string())?;
        Ok(Fetched::Body {
            text,
            etag,
            modified,
        })
    }
}

pub const NOT_A_CALENDAR: &str = "That link didn't give a calendar.";

/// The events `text` holds, each series with its changed occurrences, and
/// the time zones it named that aren't known (read as UTC).
pub fn parse(text: &str) -> Result<(Vec<Event>, Vec<String>), String> {
    if !text.trim_start().starts_with("BEGIN:VCALENDAR") {
        return Err(NOT_A_CALENDAR.into());
    }
    let calendar = icalendar::Calendar::from_str(text).map_err(|_| NOT_A_CALENDAR.to_string())?;
    let mut unknown = Vec::new();
    let mut series: BTreeMap<String, Event> = BTreeMap::new();
    let mut changes: Vec<(String, Changed)> = Vec::new();
    for vevent in calendar.events() {
        let cancelled = vevent
            .property_value("STATUS")
            .is_some_and(|s| s.eq_ignore_ascii_case("CANCELLED"));
        let Some(uid) = vevent.get_uid().map(str::to_string) else {
            continue;
        };
        let event = match read_event(vevent, &uid, &mut unknown) {
            Some(event) => event,
            None => continue,
        };
        match vevent.get_recurrence_id() {
            Some(id) => changes.push((
                uid,
                Changed {
                    key: key_of(&id, &mut unknown),
                    event: (!cancelled).then(|| Box::new(event)),
                },
            )),
            None if cancelled => {}
            None => {
                series.insert(uid, event);
            }
        }
        if series.len() + changes.len() > MAX_EVENTS {
            break;
        }
    }
    for (uid, change) in changes {
        match series.get_mut(&uid) {
            Some(master) => master.changed.push(change),
            None => {
                if let Some(event) = change.event {
                    series.insert(format!("{uid}/{}", change.key.timestamp()), *event);
                }
            }
        }
    }
    unknown.sort();
    unknown.dedup();
    Ok((series.into_values().collect(), unknown))
}

pub(super) fn read_event(
    vevent: &icalendar::Event,
    uid: &str,
    unknown: &mut Vec<String>,
) -> Option<Event> {
    let start = vevent.get_start()?;
    let when = match start {
        DatePerhapsTime::Date(date) => {
            let until = match vevent.get_end() {
                Some(DatePerhapsTime::Date(end)) if end > date => end,
                _ => duration(vevent)
                    .map(|d| date + Duration::days(d.num_days().max(1)))
                    .unwrap_or(date + Duration::days(1)),
            };
            When::AllDay { date, until }
        }
        DatePerhapsTime::DateTime(at) => {
            let (start, zone) = instant_of(&at, unknown);
            let end = match vevent.get_end() {
                Some(DatePerhapsTime::DateTime(end)) => instant_of(&end, unknown).0,
                Some(DatePerhapsTime::Date(end)) => zone.unwrap_or(Zone::UTC).midnight(end),
                None => start + duration(vevent).unwrap_or_default(),
            };
            When::Timed {
                start,
                end: if end > start {
                    end
                } else {
                    start + Duration::minutes(1)
                },
                zone,
            }
        }
    };
    let many = |name: &str| -> Vec<&Property> {
        vevent
            .multi_properties()
            .get(name)
            .into_iter()
            .flatten()
            .chain(vevent.properties().get(name))
            .collect()
    };
    let lines: Vec<String> = many("RRULE")
        .into_iter()
        .map(|p| format!("RRULE:{}", p.value()))
        .collect();
    let dates = |name: &str, unknown: &mut Vec<String>| -> Vec<DateTime<Utc>> {
        many(name)
            .into_iter()
            .flat_map(|p| {
                let tzid = p.params().get("TZID").map(|t| t.value().to_string());
                p.value()
                    .split(',')
                    .filter_map(|v| moment(v.trim(), tzid.as_deref(), unknown))
                    .collect::<Vec<_>>()
            })
            .collect()
    };
    let extra = dates("RDATE", unknown);
    let skipped = dates("EXDATE", unknown);
    Some(Event {
        id: uid.to_string(),
        title: vevent.get_summary().unwrap_or("Busy").trim().to_string(),
        notes: vevent
            .get_description()
            .unwrap_or_default()
            .trim()
            .to_string(),
        location: vevent.get_location().unwrap_or_default().trim().to_string(),
        link: vevent.get_url().map(str::to_string),
        when,
        busy: !vevent
            .property_value("TRANSP")
            .is_some_and(|t| t.eq_ignore_ascii_case("TRANSPARENT")),
        rule: (!lines.is_empty() || !extra.is_empty()).then_some(Rule {
            lines,
            extra,
            skipped,
        }),
        changed: Vec::new(),
        attendees: Vec::new(),
        revision: None,
    })
}

fn duration(vevent: &icalendar::Event) -> Option<Duration> {
    let text = vevent.property_value("DURATION")?;
    iso8601_duration(text)
}

/// An RFC 5545 duration such as `PT1H30M` or `P2D`.
fn iso8601_duration(text: &str) -> Option<Duration> {
    let (negative, rest) = match text.trim().strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text.trim().trim_start_matches('+')),
    };
    let rest = rest.strip_prefix('P')?;
    let (mut total, mut number, mut in_time) = (Duration::zero(), String::new(), false);
    for c in rest.chars() {
        match c {
            'T' => in_time = true,
            d if d.is_ascii_digit() => number.push(d),
            unit => {
                let n: i64 = number.parse().ok()?;
                number.clear();
                total += match (unit, in_time) {
                    ('W', false) => Duration::weeks(n),
                    ('D', false) => Duration::days(n),
                    ('H', true) => Duration::hours(n),
                    ('M', true) => Duration::minutes(n),
                    ('S', true) => Duration::seconds(n),
                    _ => return None,
                };
            }
        }
    }
    Some(if negative { -total } else { total })
}

fn zone_named(tzid: &str, unknown: &mut Vec<String>) -> Option<Zone> {
    tzid.trim_matches('"')
        .parse::<Zone>()
        .inspect_err(|_| unknown.push(tzid.to_string()))
        .ok()
}

fn instant_of(at: &CalendarDateTime, unknown: &mut Vec<String>) -> (DateTime<Utc>, Option<Zone>) {
    match at {
        CalendarDateTime::Utc(t) => (*t, None),
        CalendarDateTime::Floating(local) => (Utc.from_utc_datetime(local), None),
        CalendarDateTime::WithTimezone { date_time, tzid } => match zone_named(tzid, unknown) {
            Some(zone) => (zone.at(date_time.date(), date_time.time()), Some(zone)),
            None => (Utc.from_utc_datetime(date_time), None),
        },
    }
}

pub(super) fn key_of(at: &DatePerhapsTime, unknown: &mut Vec<String>) -> DateTime<Utc> {
    match at {
        DatePerhapsTime::Date(date) => When::AllDay {
            date: *date,
            until: *date + Duration::days(1),
        }
        .key(),
        DatePerhapsTime::DateTime(at) => instant_of(at, unknown).0,
    }
}

/// One value of an `RDATE` or `EXDATE` list, as [`When::key`] names it.
fn moment(value: &str, tzid: Option<&str>, unknown: &mut Vec<String>) -> Option<DateTime<Utc>> {
    if let Ok(date) = NaiveDate::parse_from_str(value, "%Y%m%d") {
        return Some(key_of(&DatePerhapsTime::Date(date), unknown));
    }
    let utc = value.strip_suffix('Z');
    let local =
        chrono::NaiveDateTime::parse_from_str(utc.unwrap_or(value), "%Y%m%dT%H%M%S").ok()?;
    Some(match (utc, tzid.and_then(|t| zone_named(t, unknown))) {
        (Some(_), _) | (None, None) => Utc.from_utc_datetime(&local),
        (None, Some(zone)) => zone.at(local.date(), local.time()),
    })
}
