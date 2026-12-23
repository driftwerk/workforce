//! Invitations that wait on the person's answer (DW-972 §5.7): read from
//! each of their calendar accounts in scope through a [`CalendarReader`],
//! the next fortnight's events whose own attendee row still needs an
//! answer. Their answer settles the item; the event cancelled, started or
//! taken off the calendar lets it go. No reading: an invitation asks by
//! what it is.

use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use serde_json::{json, Value};
use workforce_desk::needs_you::{Found, How, NeedsFrom, NeedsKind, Offer, Settled};

use super::{Collector, Looked, Looking, Seen, Tools};
use crate::calendars::sources::google_when;
use crate::calendars::when::{When, Zone};

/// What a calendar item's key starts with.
const KEY: &str = "calendar:";
/// How far ahead an invitation is looked for.
const AHEAD: Duration = Duration::days(14);
/// The most events one account's read gives.
const EVENTS: u32 = 250;

const OFFERS: &[Offer] = &[
    Offer {
        label: "Accept",
        then: "Desk accepts the invitation for you.",
    },
    Offer {
        label: "Decline",
        then: "Desk declines the invitation for you.",
    },
    Offer {
        label: "Maybe",
        then: "Desk answers maybe for you.",
    },
];

/// When `when` starts, for the person in `zone`.
fn starts(when: When, zone: Zone) -> DateTime<Utc> {
    when.span(zone).0
}

/// When `when` starts, in the person's words in `zone`: "Thu 24 Dec at
/// 09:30", or the day of an all-day event.
fn start_words(when: When, zone: Zone) -> String {
    match when {
        When::Timed { start, .. } => start
            .with_timezone(&zone.0)
            .format("%a %-d %b at %H:%M")
            .to_string(),
        When::AllDay { date, .. } => date.format("%a %-d %b").to_string(),
    }
}

/// The person's own answer to an event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Answer {
    Waits,
    Given,
}

/// One event of the person's calendar, as a reader gives it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Event {
    pub id: String,
    pub title: String,
    pub when: When,
    pub organiser: String,
    pub location: Option<String>,
    pub cancelled: bool,
    /// None when the person isn't one of its attendees.
    pub answer: Option<Answer>,
}

/// One account's events over a span: whether that was all of them.
pub(super) struct Events {
    pub events: Vec<Event>,
    pub whole: bool,
}

/// Where the person's calendars are read from: Google's today, the
/// Calendars feature's once it is in.
#[async_trait]
pub(super) trait CalendarReader: Send + Sync {
    /// The person's calendar accounts, by name.
    async fn accounts(&self, tools: Tools<'_>) -> Result<Vec<String>, String>;
    /// `account`'s events starting from `from` to `to`.
    async fn events(
        &self,
        tools: Tools<'_>,
        account: &str,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> Result<Events, String>;
}

/// The person's Google calendars, through `google.*`: every account's,
/// with the person's own answer, the organiser and cancelled events, none
/// of which the Calendars feature's own read keeps.
pub(super) struct Google;

fn google_event(e: &Value) -> Option<Event> {
    let me = e["attendees"]
        .as_array()
        .and_then(|a| a.iter().find(|a| a["self"].as_bool() == Some(true)));
    let organiser = &e["organizer"];
    Some(Event {
        id: e["id"].as_str()?.to_string(),
        title: e["summary"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("An event")
            .to_string(),
        when: google_when(e)?,
        organiser: organiser["displayName"]
            .as_str()
            .or(organiser["email"].as_str())
            .unwrap_or("someone")
            .to_string(),
        location: e["location"]
            .as_str()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(str::to_string),
        cancelled: e["status"].as_str() == Some("cancelled"),
        answer: me.map(|me| match me["responseStatus"].as_str() {
            Some("needsAction") | None => Answer::Waits,
            Some(_) => Answer::Given,
        }),
    })
}

#[async_trait]
impl CalendarReader for Google {
    async fn accounts(&self, tools: Tools<'_>) -> Result<Vec<String>, String> {
        let output = tools.call("google.workspaces", json!({})).await?;
        Ok(output["workspaces"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect())
    }

    async fn events(
        &self,
        tools: Tools<'_>,
        account: &str,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> Result<Events, String> {
        let output = tools
            .call(
                "google.calendar.events",
                json!({
                    "workspace": account, "time_min": from.to_rfc3339(), "time_max": to.to_rfc3339(),
                    "max_results": EVENTS, "single_events": true
                }),
            )
            .await?;
        Ok(Events {
            events: output["items"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(google_event)
                .collect(),
            whole: output["nextPageToken"].is_null(),
        })
    }
}

fn key_of(account: &str, event: &Event) -> String {
    format!("{KEY}{account}:{}", event.id)
}

/// A calendar item's account and event id.
fn keyed(key: &str) -> Option<(&str, &str)> {
    key.strip_prefix(KEY)?.rsplit_once(':')
}

fn waits(event: &Event, now: DateTime<Utc>, zone: Zone) -> bool {
    event.answer == Some(Answer::Waits) && !event.cancelled && starts(event.when, zone) > now
}

fn found(account: &str, event: &Event, zone: Zone) -> Found {
    let on = start_words(event.when, zone);
    let place = event
        .location
        .as_deref()
        .map_or(String::new(), |l| format!(", at {l}"));
    Found {
        key: key_of(account, event),
        kind: NeedsKind::Invite,
        title: format!("{} on {on}", event.title),
        what: format!(
            "{} invited you to {} on {on}{place} (calendar {account}, event {}).",
            event.organiser, event.title, event.id
        ),
        source: format!("Invitation from {}", event.organiser),
        offers: OFFERS,
        session: None,
    }
}

/// How the event of an item keyed `id` of a wholly read account ended, if
/// it did.
fn settled_of(events: &Events, id: &str, now: DateTime<Utc>, zone: Zone) -> Option<How> {
    match events.events.iter().find(|e| e.id == id) {
        Some(e) if e.cancelled => Some(How::Gone("the event was cancelled.".into())),
        Some(e) if e.answer == Some(Answer::Given) => Some(How::Outside("you answered it.".into())),
        Some(e) if starts(e.when, zone) <= now => Some(How::Gone("the event started.".into())),
        Some(_) => None,
        None if events.whole => Some(How::Gone(
            "the event started or was taken off your calendar.".into(),
        )),
        None => None,
    }
}

/// Invitations read through a reader, their times in the person's zone.
pub(super) struct Calendar(pub &'static dyn CalendarReader, pub Zone);

#[async_trait]
impl Collector for Calendar {
    fn source(&self) -> NeedsFrom {
        NeedsFrom::Calendar
    }

    fn key(&self) -> &'static str {
        KEY
    }

    fn every(&self) -> Duration {
        Duration::minutes(15)
    }

    async fn look(&self, looking: Looking<'_>) -> Result<Looked, String> {
        let scope = &looking.setting.scope.accounts;
        let accounts: Vec<String> = self
            .0
            .accounts(looking.tools)
            .await?
            .into_iter()
            .filter(|a| scope.is_empty() || scope.iter().any(|s| s.eq_ignore_ascii_case(a)))
            .collect();
        let zone = self.1;
        let mut read: Vec<(String, Events)> = Vec::new();
        let mut failed: Vec<(String, String)> = Vec::new();
        for account in accounts {
            match self
                .0
                .events(looking.tools, &account, looking.now, looking.now + AHEAD)
                .await
            {
                Ok(events) => read.push((account, events)),
                Err(why) => failed.push((account, why)),
            }
        }
        if read.is_empty() && !failed.is_empty() {
            return Err(failed
                .iter()
                .map(|(account, why)| format!("{account}: {why}"))
                .collect::<Vec<_>>()
                .join("; "));
        }
        let settled = looking
            .open
            .iter()
            .filter_map(|i| {
                let (account, id) = keyed(&i.dedupe_key)?;
                let (_, events) = read.iter().find(|(a, _)| a == account)?;
                settled_of(events, id, looking.now, zone).map(|how| Settled { item: i.id, how })
            })
            .collect();
        let waiting = read
            .iter()
            .flat_map(|(account, events)| {
                events
                    .events
                    .iter()
                    .filter(|e| waits(e, looking.now, zone))
                    .map(|e| found(account, e, zone))
            })
            .collect();
        let unread = |account: &str| {
            failed.iter().any(|(a, _)| a == account)
                || read.iter().any(|(a, e)| a == account && !e.whole)
        };
        let (found, cursor) = Seen::of(looking.cursor)
            .fresh(waiting, |key| keyed(key).is_some_and(|(a, _)| unread(a)));
        Ok(Looked {
            found,
            settled,
            cursor,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::fakes::{FakeReads, FakeTools};
    use super::*;
    use workforce_desk::needs_you::{default_setting, SourceSetting};
    use workforce_desk::open_item::OpenItem;

    fn now() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-12-23T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    fn event(id: &str, start: &str, mine: Option<&str>) -> Value {
        json!({
            "id": id, "summary": format!("Review {id}"), "status": "confirmed",
            "start": {"dateTime": start}, "end": {"dateTime": start}, "organizer": {"displayName": "Ann Lee", "email": "ann@client.example"},
            "location": "Room 2",
            "attendees": mine.map(|m| vec![
                json!({"email": "ann@client.example", "responseStatus": "accepted"}),
                json!({"email": "me@work.example", "self": true, "responseStatus": m}),
            ]).unwrap_or_default()
        })
    }

    fn tools(events: Vec<Value>) -> FakeTools {
        let t = FakeTools::default();
        t.says(
            "google.workspaces",
            json!({}),
            Ok(json!({"workspaces": ["work", "home"], "default": "work"})),
        );
        t.says(
            "google.calendar.events",
            json!({}),
            Ok(json!({"items": []})),
        );
        t.says(
            "google.calendar.events",
            json!({"workspace": "work"}),
            Ok(json!({ "items": events })),
        );
        t
    }

    async fn look(
        tools: &FakeTools,
        setting: &SourceSetting,
        cursor: &Value,
        open: &[&OpenItem],
    ) -> Result<Looked, String> {
        Calendar(&Google, Zone::UTC)
            .look(Looking {
                setting,
                cursor,
                open,
                tools: Tools {
                    invoke: tools,
                    owner: "you",
                },
                reads: &FakeReads::default(),
                now: now(),
            })
            .await
    }

    fn item(key: &str) -> OpenItem {
        let mut i = crate::desk_crew::plan_limit::tests::ask("x", &[]);
        i.dedupe_key = key.into();
        i
    }

    #[tokio::test]
    async fn an_invitation_waiting_on_an_answer_is_found_once() {
        let t = tools(vec![
            event("e1", "2026-12-24T09:30:00+01:00", Some("needsAction")),
            event("e2", "2026-12-24T11:00:00Z", Some("accepted")),
            event("e3", "2026-12-24T12:00:00Z", None),
            event("e4", "2026-12-23T09:00:00Z", Some("needsAction")),
        ]);
        let setting = default_setting(NeedsFrom::Calendar);
        let looked = look(&t, &setting, &Value::Null, &[]).await.unwrap();
        assert_eq!(looked.found.len(), 1);
        let f = &looked.found[0];
        assert_eq!(f.key, "calendar:work:e1");
        assert_eq!(f.kind, NeedsKind::Invite);
        assert_eq!(
            f.title, "Review e1 on Thu 24 Dec at 08:30",
            "in the person's zone"
        );
        assert_eq!(
            f.what,
            "Ann Lee invited you to Review e1 on Thu 24 Dec at 08:30, at Room 2 (calendar work, event e1)."
        );
        assert_eq!(f.source, "Invitation from Ann Lee");
        let read = t.called("google.calendar.events");
        assert_eq!(read.len(), 2, "both accounts are read");
        assert_eq!(read[0]["time_min"], json!(now().to_rfc3339()));

        let again = look(&t, &setting, &looked.cursor, &[]).await.unwrap();
        assert!(again.found.is_empty(), "one set aside isn't found again");
    }

    #[tokio::test]
    async fn the_accounts_in_scope_are_the_only_ones_read() {
        let t = tools(vec![]);
        let mut setting = default_setting(NeedsFrom::Calendar);
        setting.scope.accounts = vec!["Home".into()];
        look(&t, &setting, &Value::Null, &[]).await.unwrap();
        let read: Vec<Value> = t
            .called("google.calendar.events")
            .iter()
            .map(|c| c["workspace"].clone())
            .collect();
        assert_eq!(read, [json!("home")]);
    }

    #[tokio::test]
    async fn an_answer_settles_it_and_a_cancelled_or_gone_event_lets_it_go() {
        let mut cancelled = event("e2", "2026-12-24T11:00:00Z", Some("needsAction"));
        cancelled["status"] = json!("cancelled");
        let t = tools(vec![
            event("e1", "2026-12-24T09:30:00Z", Some("declined")),
            cancelled,
            event("e4", "2026-12-24T09:30:00Z", Some("needsAction")),
        ]);
        let items = [
            item("calendar:work:e1"),
            item("calendar:work:e2"),
            item("calendar:work:e3"),
            item("calendar:work:e4"),
            item("calendar:elsewhere:e5"),
        ];
        let open: Vec<&OpenItem> = items.iter().collect();
        let looked = look(
            &t,
            &default_setting(NeedsFrom::Calendar),
            &Value::Null,
            &open,
        )
        .await
        .unwrap();
        let settled: Vec<(uuid::Uuid, How)> = looked
            .settled
            .into_iter()
            .map(|s| (s.item, s.how))
            .collect();
        assert_eq!(
            settled,
            [
                (items[0].id, How::Outside("you answered it.".into())),
                (items[1].id, How::Gone("the event was cancelled.".into())),
                (
                    items[2].id,
                    How::Gone("the event started or was taken off your calendar.".into())
                ),
            ],
            "an account that wasn't read settles nothing"
        );
    }

    #[tokio::test]
    async fn an_account_read_in_part_lets_nothing_go_and_all_failing_fails() {
        let t = tools(vec![]);
        t.says(
            "google.calendar.events",
            json!({"workspace": "work"}),
            Ok(json!({"items": [], "nextPageToken": "more"})),
        );
        let items = [item("calendar:work:e3")];
        let open: Vec<&OpenItem> = items.iter().collect();
        let setting = default_setting(NeedsFrom::Calendar);
        let looked = look(&t, &setting, &Value::Null, &open).await.unwrap();
        assert!(looked.settled.is_empty());

        t.says("google.calendar.events", json!({}), Err("expired".into()));
        assert!(look(&t, &setting, &Value::Null, &open).await.is_err());
    }

    #[tokio::test]
    async fn an_invitation_seen_on_an_account_that_failed_is_not_found_again() {
        let t = tools(vec![event(
            "e1",
            "2026-12-24T09:30:00Z",
            Some("needsAction"),
        )]);
        let setting = default_setting(NeedsFrom::Calendar);
        let first = look(&t, &setting, &Value::Null, &[]).await.unwrap();
        assert_eq!(first.found.len(), 1);
        t.says(
            "google.calendar.events",
            json!({"workspace": "work"}),
            Err("the server didn't answer".into()),
        );
        let failed = look(&t, &setting, &first.cursor, &[]).await.unwrap();
        assert!(failed.found.is_empty());
        t.says(
            "google.calendar.events",
            json!({"workspace": "work"}),
            Ok(json!({"items": [event("e1", "2026-12-24T09:30:00Z", Some("needsAction"))]})),
        );
        let back = look(&t, &setting, &failed.cursor, &[]).await.unwrap();
        assert!(back.found.is_empty(), "the one set aside stays set aside");
    }

    #[test]
    fn an_all_day_event_reads_as_its_day() {
        let e = google_event(&json!({
            "id": "a", "start": {"date": "2026-12-25"}, "end": {"date": "2026-12-26"},
            "organizer": {"email": "bo@x.example"}
        }))
        .unwrap();
        let zone: Zone = "America/New_York".parse().unwrap();
        assert_eq!(
            (e.title.as_str(), start_words(e.when, zone)),
            ("An event", "Fri 25 Dec".into())
        );
        assert_eq!(
            starts(e.when, zone),
            DateTime::parse_from_rfc3339("2026-12-25T05:00:00Z")
                .unwrap()
                .with_timezone(&Utc),
            "an all-day event starts at the person's midnight"
        );
        assert_eq!((e.organiser.as_str(), e.answer), ("bo@x.example", None));
        assert_eq!(keyed("calendar:me:work:a_1"), Some(("me:work", "a_1")));
    }
}
