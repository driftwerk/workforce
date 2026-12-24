use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use chrono::{DateTime, Duration, NaiveDate, NaiveTime, TimeDelta, TimeZone, Timelike, Utc};
use serde_json::{json, Value};
use uuid::Uuid;
use workforce_agent::runner::CURRENT_USER_ID;
use workforce_agent::tools::{Tool, ToolResult};
use workforce_common::channels::desk::DeskSignal;

use super::caldav::{Dav, Login};
use super::free::{self, Wanted};
use super::icloud::{Icloud, Keys};
use super::ics::{self, Fetch, Fetched};
use super::ops::{self, Adding, Edit, Fields, Parts, Refusal, Scope};
use super::recur::{self, Event, Rule};
use super::sources::{self, Tools};
use super::tools::CalendarTool;
use super::when::{When, Window, Zone};
use super::*;

const ANN: &str = "6f1c2a3b-4d5e-4f60-8a1b-2c3d4e5f6a7b";
const BOB: &str = "7a2d3b4c-5e6f-4a71-9b2c-3d4e5f6a7b8c";
const LONDON: &str = "Europe/London";

fn at(minutes: i64) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 21, 0, 0, 0).unwrap() + Duration::minutes(minutes)
}

fn utc(y: i32, m: u32, d: u32, h: u32, min: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(y, m, d, h, min, 0).unwrap()
}

fn day(y: i32, m: u32, d: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, d).unwrap()
}

fn london() -> Zone {
    LONDON.parse().unwrap()
}

fn timed(start: DateTime<Utc>, minutes: i64) -> When {
    When::Timed {
        start,
        end: start + Duration::minutes(minutes),
        zone: None,
    }
}

fn window(from: DateTime<Utc>, days: i64) -> Window {
    Window::new(from, from + Duration::days(days), Zone::UTC).unwrap()
}

fn event(id: &str, when: When) -> Event {
    Event {
        id: id.into(),
        title: id.into(),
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

fn new_calendar(owner: &str, source: Source, name: &str) -> NewCalendar {
    NewCalendar {
        owner: owner.into(),
        writable: !matches!(source, Source::Ics { .. }),
        source,
        name: name.into(),
        colour: 1,
        agent: "atlas".into(),
    }
}

fn google(account: &str, calendar: &str) -> Source {
    Source::Google {
        account: account.into(),
        calendar: calendar.into(),
    }
}

fn link(url: &str) -> Source {
    Source::Ics {
        url: url.into(),
        every_secs: 3600,
    }
}

fn kept(calendar: Uuid, title: &str, when: When) -> Kept {
    Kept {
        id: Uuid::new_v4(),
        calendar,
        series: None,
        occurrence: None,
        title: title.into(),
        notes: String::new(),
        location: String::new(),
        when,
        busy: true,
        rrule: None,
        skipped: Vec::new(),
        revision: 1,
    }
}

fn removal(scope: Scope, occurrence: Option<DateTime<Utc>>) -> ops::Removal {
    ops::Removal {
        scope,
        occurrence,
        revision: None,
    }
}

async fn added(store: &dyn CalendarStore, new: NewCalendar) -> Calendar {
    store.add(&new, at(0)).await.unwrap().unwrap()
}

#[test]
fn a_zone_is_read_by_its_name_and_said_plainly_when_unknown() {
    assert_eq!(london().name(), LONDON);
    assert!("Mars/Olympus"
        .parse::<Zone>()
        .unwrap_err()
        .contains("Mars/Olympus"));
    let when: When =
        serde_json::from_value(json!({ "date": "2026-12-24", "until": "2026-12-26" })).unwrap();
    assert!(when.all_day());
    assert_eq!(
        when.span(london()),
        (utc(2026, 12, 24, 0, 0), utc(2026, 12, 26, 0, 0))
    );
    assert!(When::AllDay {
        date: day(2026, 12, 24),
        until: day(2026, 12, 24)
    }
    .checked()
    .is_err());
    assert!(Window::new(at(0), at(0) + Duration::days(93), Zone::UTC).is_err());
    assert!(Window::new(at(10), at(0), Zone::UTC).is_err());
}

#[test]
fn a_local_time_is_read_in_the_zone_it_is_given() {
    assert_eq!(
        when::instant("2026-07-01T09:00", london()).unwrap(),
        utc(2026, 7, 1, 8, 0)
    );
    assert_eq!(
        when::instant("2026-12-01 09:00", london()).unwrap(),
        utc(2026, 12, 1, 9, 0)
    );
    assert_eq!(
        when::instant("2026-12-01T09:00:00-05:00", london()).unwrap(),
        utc(2026, 12, 1, 14, 0)
    );
    assert_eq!(
        when::instant("2026-07-01", london()).unwrap(),
        utc(2026, 6, 30, 23, 0)
    );
    assert!(when::instant("tomorrow", london()).is_err());
}

#[test]
fn a_weekly_event_keeps_its_local_time_across_a_clock_change() {
    let first = london().at(day(2027, 3, 15), NaiveTime::from_hms_opt(9, 0, 0).unwrap());
    let meeting = Event {
        rule: Some(Rule {
            lines: vec!["RRULE:FREQ=WEEKLY;COUNT=4".into()],
            ..Rule::default()
        }),
        ..event(
            "standup",
            When::Timed {
                start: first,
                end: first + Duration::minutes(15),
                zone: Some(london()),
            },
        )
    };
    let found = recur::expand(&meeting, &window(utc(2027, 3, 10, 0, 0), 40));
    let hours: Vec<u32> = found
        .occurrences
        .iter()
        .map(|(e, _)| e.when.key().with_timezone(&london().0).hour())
        .collect();
    assert_eq!(hours, [9, 9, 9, 9]);
    assert_eq!(
        found.occurrences.get(2).map(|(e, _)| e.when.key()),
        Some(utc(2027, 3, 29, 8, 0)),
        "after the clock change 09:00 in London is 08:00 UTC"
    );
    assert!(found.problem.is_none() && !found.cut);
}

#[test]
fn a_series_shows_without_its_skipped_and_with_its_changed_occurrences() {
    let first = utc(2026, 12, 1, 10, 0);
    let moved = Event {
        title: "Moved".into(),
        ..event("daily", timed(utc(2026, 12, 3, 15, 0), 30))
    };
    let daily = Event {
        rule: Some(Rule {
            lines: vec!["FREQ=DAILY;COUNT=5".into()],
            extra: Vec::new(),
            skipped: vec![utc(2026, 12, 2, 10, 0)],
        }),
        changed: vec![recur::Changed {
            key: utc(2026, 12, 3, 10, 0),
            event: Some(Box::new(moved)),
        }],
        ..event("daily", timed(first, 30))
    };
    let found = recur::expand(&daily, &window(utc(2026, 11, 30, 0, 0), 10));
    let shown: Vec<(String, DateTime<Utc>, Option<DateTime<Utc>>)> = found
        .occurrences
        .iter()
        .map(|(e, key)| (e.title.clone(), e.when.key(), *key))
        .collect();
    let daily_at = |d: u32| {
        (
            "daily".to_string(),
            utc(2026, 12, d, 10, 0),
            Some(utc(2026, 12, d, 10, 0)),
        )
    };
    assert_eq!(
        shown,
        [
            daily_at(1),
            (
                "Moved".into(),
                utc(2026, 12, 3, 15, 0),
                Some(utc(2026, 12, 3, 10, 0))
            ),
            daily_at(4),
            daily_at(5),
        ]
    );
    let broken = Event {
        rule: Some(Rule {
            lines: vec!["RRULE:FREQ=SOMETIMES".into()],
            ..Rule::default()
        }),
        ..event("odd", timed(first, 30))
    };
    let once = recur::expand(&broken, &window(utc(2026, 11, 30, 0, 0), 10));
    assert_eq!(once.occurrences.len(), 1);
    assert!(once.problem.is_some());
}

#[test]
fn a_series_split_ends_before_the_occurrence_and_counts_what_is_left() {
    let first = timed(utc(2026, 12, 1, 10, 0), 30);
    let fourth = utc(2026, 12, 4, 10, 0);
    let (ended, rest) = recur::split(first, "FREQ=DAILY", fourth).unwrap();
    assert_eq!(ended, "RRULE:FREQ=DAILY;UNTIL=20261204T095959Z");
    assert_eq!(rest.as_deref(), Some("RRULE:FREQ=DAILY"));
    let (ended, rest) = recur::split(first, "FREQ=DAILY;COUNT=5", fourth).unwrap();
    assert_eq!(ended, "RRULE:FREQ=DAILY;UNTIL=20261204T095959Z");
    assert_eq!(rest.as_deref(), Some("RRULE:FREQ=DAILY;COUNT=2"));
    let (_, none) = recur::split(first, "FREQ=DAILY;COUNT=3", utc(2026, 12, 9, 10, 0)).unwrap();
    assert_eq!(none, None);
    assert!(recur::checked_line(first, "FREQ=FORTNIGHTLY").is_err());
}

#[test]
fn free_time_is_the_gaps_in_working_hours_long_enough_and_on_quarter_hours() {
    let monday = utc(2026, 12, 21, 0, 0);
    let busy = vec![
        (utc(2026, 12, 21, 9, 0), utc(2026, 12, 21, 10, 0)),
        (utc(2026, 12, 21, 9, 30), utc(2026, 12, 21, 11, 10)),
        (utc(2026, 12, 21, 12, 0), utc(2026, 12, 21, 16, 30)),
    ];
    let slots = free::find(busy, &window(monday, 7), Wanted::default());
    assert_eq!(
        slots.first().map(|s| (s.start, s.end)),
        Some((utc(2026, 12, 22, 9, 0), utc(2026, 12, 22, 17, 0))),
        "11:15-12:00 and 16:30-17:00 are too short for an hour"
    );
    assert_eq!(slots.len(), 4, "the weekend is left out");
    let half = Wanted {
        minutes: 30,
        ..Wanted::default()
    };
    let slots = free::find(
        vec![(utc(2026, 12, 21, 9, 0), utc(2026, 12, 21, 11, 10))],
        &window(monday, 1),
        half,
    );
    assert_eq!(slots[0].start, utc(2026, 12, 21, 11, 15));
    let weekends = Wanted {
        weekends: true,
        ..Wanted::default()
    };
    assert_eq!(
        free::find(Vec::new(), &window(monday, 7), weekends).len(),
        7
    );
    assert!(Wanted {
        minutes: 2,
        ..Wanted::default()
    }
    .checked()
    .is_err());
}

const FIXTURE: &str = "BEGIN:VCALENDAR\r
VERSION:2.0\r
PRODID:-//test//EN\r
BEGIN:VEVENT\r
UID:weekly@example.com\r
DTSTART;TZID=Europe/London:20261201T090000\r
DTEND;TZID=Europe/London:20261201T093000\r
RRULE:FREQ=WEEKLY;COUNT=4\r
EXDATE;TZID=Europe/London:20261208T090000\r
SUMMARY:Team sync\r
LOCATION:Room 2\r
END:VEVENT\r
BEGIN:VEVENT\r
UID:weekly@example.com\r
RECURRENCE-ID;TZID=Europe/London:20261215T090000\r
DTSTART;TZID=Europe/London:20261215T140000\r
DURATION:PT1H\r
SUMMARY:Team sync (moved)\r
END:VEVENT\r
BEGIN:VEVENT\r
UID:holiday@example.com\r
DTSTART;VALUE=DATE:20261225\r
DTEND;VALUE=DATE:20261227\r
SUMMARY:Holiday\r
TRANSP:TRANSPARENT\r
END:VEVENT\r
BEGIN:VEVENT\r
UID:gone@example.com\r
DTSTART:20261210T100000Z\r
DTEND:20261210T110000Z\r
STATUS:CANCELLED\r
SUMMARY:Cancelled\r
END:VEVENT\r
BEGIN:VEVENT\r
UID:quiet@example.com\r
DTSTART:20261211T100000Z\r
DTEND:20261211T110000Z\r
END:VEVENT\r
END:VCALENDAR\r
";

#[test]
fn a_calendar_link_is_read_with_its_repeats_skips_changes_and_whole_days() {
    let (events, unknown) = ics::parse(FIXTURE).unwrap();
    assert!(unknown.is_empty());
    assert_eq!(events.len(), 3, "the cancelled event is left out");
    let found: Vec<(String, DateTime<Utc>, bool)> = events
        .iter()
        .flat_map(|e| recur::expand(e, &window(utc(2026, 11, 30, 0, 0), 40)).occurrences)
        .map(|(e, _)| (e.title, e.when.key(), e.busy))
        .collect();
    assert!(found.contains(&("Team sync".into(), utc(2026, 12, 1, 9, 0), true)));
    assert!(!found.iter().any(|(_, k, _)| *k == utc(2026, 12, 8, 9, 0)));
    assert!(found.contains(&("Team sync (moved)".into(), utc(2026, 12, 15, 14, 0), true)));
    assert!(found.contains(&("Holiday".into(), utc(2026, 12, 25, 0, 0), false)));
    assert!(found.contains(&("Busy".into(), utc(2026, 12, 11, 10, 0), true)));
    assert_eq!(found.len(), 5);
    let weekly = events
        .iter()
        .find(|e| e.id == "weekly@example.com")
        .unwrap();
    assert_eq!(weekly.location, "Room 2");
    assert_eq!(
        ics::parse("<html>nope</html>").unwrap_err(),
        ics::NOT_A_CALENDAR
    );
}

#[test]
fn a_link_is_https_or_http_and_webcal_is_read_as_https() {
    assert_eq!(
        ics::link("webcal://example.com/a.ics").unwrap().as_str(),
        "https://example.com/a.ics"
    );
    assert!(ics::link("https://example.com/a.ics").is_ok());
    assert!(ics::link("ftp://example.com/a.ics").is_err());
    assert!(ics::link("not a link").is_err());
}

#[test]
fn the_calendars_signal_is_personal_and_reads_as_itself() {
    assert_eq!(DeskSignal::Calendars.frame(), "calendars_changed");
    assert_eq!(DeskSignal::Calendars.feature(), "desk.calendars");
    assert!(DeskSignal::Calendars.personal());
    assert_eq!(
        DeskSignal::of_frame("calendars_changed"),
        Some(DeskSignal::Calendars)
    );
}

async fn contract(store: &dyn CalendarStore) {
    let desk = added(store, new_calendar(ANN, Source::Desk, "Personal")).await;
    let work = added(store, new_calendar(ANN, google("work", "primary"), "Work")).await;
    assert_eq!(
        store
            .add(
                &new_calendar(ANN, google("work", "primary"), "Again"),
                at(1)
            )
            .await
            .unwrap(),
        Err(Refused::Already("Work".into()))
    );
    added(store, new_calendar(BOB, google("work", "primary"), "Work")).await;
    let feed = added(
        store,
        new_calendar(ANN, link("https://example.com/a.ics"), "Holidays"),
    )
    .await;
    assert_eq!(
        store
            .calendars(ANN)
            .await
            .unwrap()
            .iter()
            .map(|c| (c.name.as_str(), c.position))
            .collect::<Vec<_>>(),
        [("Personal", 0), ("Work", 1), ("Holidays", 2)]
    );
    let hidden = store
        .change(
            ANN,
            work.id,
            &Change {
                shown: Some(false),
                colour: Some(5),
                ..Change::default()
            },
            at(2),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (hidden.shown, hidden.colour, hidden.name.as_str()),
        (false, 5, "Work")
    );
    assert!(store
        .change(BOB, work.id, &Change::default(), at(2))
        .await
        .unwrap()
        .is_none());

    let lunch = kept(desk.id, "Lunch", timed(at(12 * 60), 60));
    let weekly = Kept {
        rrule: Some("RRULE:FREQ=WEEKLY".into()),
        ..kept(desk.id, "Review", timed(at(-14 * 24 * 60 + 600), 30))
    };
    let far = kept(desk.id, "Far", timed(at(60 * 24 * 60), 30));
    let made = store
        .apply(
            ANN,
            desk.id,
            &[
                Write::Insert(lunch.clone()),
                Write::Insert(weekly.clone()),
                Write::Insert(far.clone()),
            ],
            at(3),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(made.len(), 3);
    let nope = |c: Uuid| vec![Write::Insert(kept(c, "Nope", timed(at(0), 5)))];
    assert_eq!(
        store
            .apply(BOB, desk.id, &nope(desk.id), at(3))
            .await
            .unwrap(),
        Err(Refused::Missing)
    );
    assert_eq!(
        store
            .apply(ANN, work.id, &nope(work.id), at(3))
            .await
            .unwrap(),
        Err(Refused::Missing),
        "only Desk calendars keep events"
    );
    let mut titles: Vec<String> = store
        .events(&[desk.id], at(0), at(24 * 60))
        .await
        .unwrap()
        .into_iter()
        .map(|k| k.title)
        .collect();
    titles.sort();
    assert_eq!(
        titles,
        ["Lunch", "Review"],
        "a series from before counts, an event far off doesn't"
    );

    let moved = Kept {
        title: "Long lunch".into(),
        ..lunch.clone()
    };
    let changed = store
        .apply(ANN, desk.id, &[Write::Update(moved.clone())], at(4))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(changed[0].revision, 2);
    assert_eq!(
        store
            .apply(ANN, desk.id, &[Write::Update(moved.clone())], at(5))
            .await
            .unwrap(),
        Err(Refused::Changed)
    );
    let key = weekly.when.key() + Duration::days(7);
    let alone = Kept {
        id: Uuid::new_v4(),
        series: Some(weekly.id),
        occurrence: Some(key),
        title: "Review (late)".into(),
        rrule: None,
        when: timed(key + Duration::hours(2), 30),
        ..weekly.clone()
    };
    store
        .apply(ANN, desk.id, &[Write::Insert(alone)], at(6))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(store.series(desk.id, weekly.id).await.unwrap().len(), 2);
    store
        .apply(
            ANN,
            desk.id,
            &[Write::Skip {
                series: weekly.id,
                key,
            }],
            at(7),
        )
        .await
        .unwrap()
        .unwrap();
    let series = store.series(desk.id, weekly.id).await.unwrap();
    assert_eq!(series.len(), 1, "skipping an occurrence drops its change");
    assert_eq!(
        (series[0].skipped.clone(), series[0].revision),
        (vec![key], 2)
    );
    let refused = store
        .apply(
            ANN,
            desk.id,
            &[Write::Delete(far.id), Write::Update(moved)],
            at(8),
        )
        .await
        .unwrap();
    assert_eq!(refused, Err(Refused::Changed));
    assert_eq!(
        store.series(desk.id, far.id).await.unwrap().len(),
        1,
        "a refused list keeps nothing of it"
    );

    let view = store
        .save_view(ANN, None, "Everything", &[desk.id, work.id], at(9))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        store
            .save_view(ANN, None, "everything", &[desk.id], at(9))
            .await
            .unwrap(),
        Err(Refused::NameTaken("everything".into()))
    );
    let renamed = store
        .save_view(ANN, Some(view.id), "All", &[desk.id], at(10))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (renamed.id, renamed.calendars.clone()),
        (view.id, vec![desk.id])
    );
    assert_eq!(store.views(BOB).await.unwrap(), Vec::new());

    let due = store
        .take_due(at(11), TimeDelta::minutes(2), 8)
        .await
        .unwrap();
    assert_eq!(
        due.iter().map(|d| d.calendar.id).collect::<Vec<_>>(),
        [feed.id]
    );
    assert!(store
        .take_due(at(11), TimeDelta::minutes(2), 8)
        .await
        .unwrap()
        .is_empty());
    let holiday = event(
        "h",
        When::AllDay {
            date: day(2026, 12, 25),
            until: day(2026, 12, 26),
        },
    );
    let noting = |n: i64, note: Option<&str>| Settled::Fetched {
        events: vec![holiday.clone()],
        note: note.map(str::to_string),
        etag: Some("v1".into()),
        modified: None,
        items: None,
        at: at(n),
        next_at: at(n + 60),
    };
    let fetched = |n: i64| noting(n, None);
    assert!(store.settle(feed.id, &fetched(12)).await.unwrap());
    assert!(
        !store.settle(feed.id, &fetched(13)).await.unwrap(),
        "the same events again changed nothing"
    );
    let failed = Settled::Failed {
        error: "That link didn't answer.".into(),
        next_at: at(200),
    };
    assert!(store.settle(feed.id, &failed).await.unwrap());
    let snap = store.snapshots(&[feed.id]).await.unwrap().remove(0);
    assert_eq!(
        (
            snap.events,
            snap.failures,
            snap.etag.as_deref(),
            snap.next_at
        ),
        (Some(vec![holiday.clone()]), 1, Some("v1"), at(200)),
        "a failure keeps what the link last gave"
    );
    let unchanged = Settled::Unchanged {
        at: at(201),
        next_at: at(261),
    };
    assert!(store.settle(feed.id, &unchanged).await.unwrap());
    let snap = store.snapshots(&[feed.id]).await.unwrap().remove(0);
    assert_eq!(
        (snap.failures, snap.error, snap.next_at),
        (0, None, at(261))
    );
    let due = store
        .take_due(at(262), TimeDelta::minutes(2), 8)
        .await
        .unwrap();
    assert_eq!(due[0].etag.as_deref(), Some("v1"));

    let noted = noting(
        263,
        Some("It names time zones Desk doesn't know (Mars), so their times are read as UTC."),
    );
    assert!(
        store.settle(feed.id, &noted).await.unwrap(),
        "a new note is a change"
    );
    let snap = store.snapshots(&[feed.id]).await.unwrap().remove(0);
    assert_eq!((snap.failures, snap.error.is_some()), (0, true));

    let clash = added(store, new_calendar(BOB, Source::Desk, "Bob's")).await;
    let bobs_work = store
        .calendars(BOB)
        .await
        .unwrap()
        .into_iter()
        .find(|c| c.source == google("work", "primary"))
        .unwrap();
    store
        .save_view(BOB, None, "All", &[clash.id, bobs_work.id], at(14))
        .await
        .unwrap()
        .unwrap();
    store.reassign(BOB, ANN).await.unwrap();
    let mine = store.calendars(ANN).await.unwrap();
    assert!(mine.iter().any(|c| c.id == clash.id));
    let moved_view = store
        .views(ANN)
        .await
        .unwrap()
        .into_iter()
        .find(|v| v.name == "All (2)")
        .unwrap();
    assert_eq!(
        moved_view.calendars,
        [clash.id, work.id],
        "a view of a calendar both had now shows the one kept"
    );
    assert!(
        mine.iter().map(|c| c.position).max() > Some(2),
        "what was handed on comes after what they had"
    );
    assert_eq!(
        mine.iter()
            .filter(|c| c.source == google("work", "primary"))
            .count(),
        1,
        "a calendar the one merged into has already stays theirs"
    );
    let mut names: Vec<String> = store
        .views(ANN)
        .await
        .unwrap()
        .into_iter()
        .map(|v| v.name)
        .collect();
    names.sort();
    assert_eq!(names, ["All", "All (2)"]);
    assert!(store.people().await.unwrap().iter().all(|(p, _)| p == ANN));
    assert!(store.held(ANN).await.unwrap() >= 5);

    assert!(store.remove(ANN, desk.id).await.unwrap());
    assert!(!store.remove(ANN, desk.id).await.unwrap());
    assert!(store.series(desk.id, lunch.id).await.unwrap().is_empty());
    assert!(store
        .views(ANN)
        .await
        .unwrap()
        .iter()
        .all(|v| !v.calendars.contains(&desk.id)));
    store.forget(ANN).await.unwrap();
    assert_eq!(store.held(ANN).await.unwrap(), 0);
    assert!(store.snapshots(&[feed.id]).await.unwrap().is_empty());
}

#[tokio::test]
async fn the_memory_calendars_keep_the_contract() {
    contract(&MemoryCalendars::default()).await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn the_postgres_calendars_keep_the_contract() {
    workforce_postgres::test_support::with_test_pool(
        super::postgres::PostgresCalendars::build_pool,
        |pool| async move {
            contract(
                &super::postgres::PostgresCalendars::with_pool(pool)
                    .await
                    .unwrap(),
            )
            .await;
        },
    )
    .await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn two_replicas_never_take_the_same_link() {
    workforce_postgres::test_support::with_test_pool(
        super::postgres::PostgresCalendars::build_pool,
        |pool| async move {
            let a = super::postgres::PostgresCalendars::with_pool(pool.clone())
                .await
                .unwrap();
            let b = super::postgres::PostgresCalendars::with_pool(pool)
                .await
                .unwrap();
            for n in 0..6 {
                let url = format!("https://example.com/{n}.ics");
                added(&a, new_calendar(ANN, link(&url), &format!("Link {n}"))).await;
            }
            let (one, two) = tokio::join!(
                a.take_due(at(1), TimeDelta::minutes(2), 4),
                b.take_due(at(1), TimeDelta::minutes(2), 4)
            );
            let mut ids: Vec<Uuid> = one
                .unwrap()
                .into_iter()
                .chain(two.unwrap())
                .map(|d| d.calendar.id)
                .collect();
            assert_eq!(ids.len(), 6);
            ids.sort();
            ids.dedup();
            assert_eq!(ids.len(), 6);
        },
    )
    .await;
}

/// Agents' tools as a test sets them: each tool's answer or refusal, and
/// every call made.
#[derive(Default)]
struct FakeTools {
    answers: HashMap<&'static str, Result<Value, String>>,
    calls: Mutex<Vec<(String, String, Value)>>,
    asked: Mutex<Vec<(String, acts::Asked)>>,
    /// Google's events by id, as `google.calendar.event_get` gives them.
    events: HashMap<&'static str, Value>,
}

impl FakeTools {
    fn with(answers: impl IntoIterator<Item = (&'static str, Result<Value, String>)>) -> Self {
        Self {
            answers: answers.into_iter().collect(),
            ..Self::default()
        }
    }

    fn called(&self, tool: &str) -> Vec<Value> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, t, _)| t == tool)
            .map(|(_, _, args)| args.clone())
            .collect()
    }

    fn agents(&self, tool: &str) -> Vec<String> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, t, _)| t == tool)
            .map(|(agent, _, _)| agent.clone())
            .collect()
    }

    fn answer(&self, agent: &str, tool: &str, args: Value) -> Result<Value, String> {
        let event = args["event_id"]
            .as_str()
            .and_then(|id| self.events.get(id))
            .cloned();
        self.calls
            .lock()
            .unwrap()
            .push((agent.to_string(), tool.to_string(), args));
        match (tool, self.answers.get(tool)) {
            (_, Some(answer)) => answer.clone(),
            ("google.calendar.event_get", None) => event.ok_or_else(|| "Not Found".to_string()),
            _ => Err(format!("{tool} isn't loaded")),
        }
    }
}

#[async_trait]
impl Tools for FakeTools {
    async fn read(&self, agent: &str, _: &str, tool: &str, args: Value) -> Result<Value, String> {
        self.answer(agent, tool, args)
    }

    async fn write(&self, agent: &str, _: &str, tool: &str, args: Value) -> Result<Value, String> {
        self.answer(agent, tool, args)
    }

    async fn ask(&self, owner: &str, asked: &acts::Asked) -> Result<Value, String> {
        self.asked
            .lock()
            .unwrap()
            .push((owner.to_string(), asked.clone()));
        Ok(json!({ "id": format!("batch-{}", asked.request), "since": at(0), "card": "card" }))
    }
}

fn google_items() -> Value {
    json!({ "items": [
        {
            "id": "a1", "summary": "Planning", "status": "confirmed",
            "start": { "dateTime": "2026-12-21T10:00:00Z", "timeZone": "Europe/London" },
            "end": { "dateTime": "2026-12-21T11:00:00Z" },
            "attendees": [{ "email": "sam@example.com", "responseStatus": "accepted" }],
            "htmlLink": "https://calendar.google.com/event?eid=a1"
        },
        {
            "id": "a2", "summary": "Declined",
            "start": { "dateTime": "2026-12-21T12:00:00Z" }, "end": { "dateTime": "2026-12-21T13:00:00Z" },
            "attendees": [{ "email": "me@example.com", "self": true, "responseStatus": "declined" }]
        },
        {
            "id": "a3", "summary": "Focus", "transparency": "transparent",
            "start": { "dateTime": "2026-12-21T14:00:00Z" }, "end": { "dateTime": "2026-12-21T15:00:00Z" }
        },
        {
            "id": "a4", "status": "cancelled",
            "start": { "dateTime": "2026-12-21T09:00:00Z" }, "end": { "dateTime": "2026-12-21T09:30:00Z" }
        },
        {
            "id": "a5_20261222", "summary": "Standup", "recurringEventId": "a5",
            "originalStartTime": { "dateTime": "2026-12-22T09:00:00Z" },
            "start": { "dateTime": "2026-12-22T09:15:00Z" }, "end": { "dateTime": "2026-12-22T09:30:00Z" }
        },
        {
            "id": "a6",
            "start": { "date": "2026-12-24" }, "end": { "date": "2026-12-25" }
        }
    ] })
}

#[test]
fn google_events_are_read_with_free_declined_cancelled_and_repeats_as_google_says() {
    let calendar = Calendar {
        id: Uuid::new_v4(),
        owner: ANN.into(),
        source: google("work", "primary"),
        name: "Work".into(),
        colour: 1,
        shown: true,
        writable: true,
        agent: "atlas".into(),
        position: 0,
        created_at: at(0),
        updated_at: at(0),
    };
    let read = sources::google_read(&calendar, &google_items(), &window(at(0), 7));
    let shown: Vec<(&str, &str, bool)> = read
        .occurrences
        .iter()
        .map(|o| (o.id.as_str(), o.title.as_str(), o.busy))
        .collect();
    assert_eq!(
        shown,
        [
            ("a1", "Planning", true),
            ("a2", "Declined", false),
            ("a3", "Focus", false),
            ("a5_20261222", "Standup", true),
            ("a6", "Busy", true),
        ]
    );
    let standup = &read.occurrences[3];
    assert_eq!(
        (
            standup.series.as_deref(),
            standup.occurrence,
            standup.recurring
        ),
        (Some("a5"), Some(utc(2026, 12, 22, 9, 0)), true)
    );
    assert_eq!(read.occurrences[0].attendees[0].email, "sam@example.com");
    assert!(read.occurrences[4].when.all_day());
    assert!(!read.cut);
}

/// Each person's Apple IDs and app-specific passwords, as a test keeps
/// them.
#[derive(Default)]
struct HeldKeys(Mutex<Vec<(String, Login)>>);

impl Keys for HeldKeys {
    fn logins(&self, owner: &str) -> Vec<Login> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .filter(|(o, _)| o == owner)
            .map(|(_, l)| l.clone())
            .collect()
    }

    fn keep(&self, owner: &str, login: &Login) -> Result<(), String> {
        self.forget(owner, &login.apple_id)?;
        self.0.lock().unwrap().push((owner.into(), login.clone()));
        Ok(())
    }

    fn forget(&self, owner: &str, apple_id: &str) -> Result<(), String> {
        self.0
            .lock()
            .unwrap()
            .retain(|(o, l)| !(o == owner && l.apple_id.eq_ignore_ascii_case(apple_id)));
        Ok(())
    }
}

/// Parts with an iCloud at `dav`.
fn parts_at(tools: FakeTools, dav: Dav) -> (Parts, Arc<FakeTools>) {
    let tools = Arc::new(tools);
    (
        Parts {
            store: Arc::new(MemoryCalendars::default()),
            tools: Arc::clone(&tools) as Arc<dyn Tools>,
            mac: Arc::new(super::mac::Link::of(|| true)),
            icloud: Arc::new(Icloud {
                dav,
                keys: Arc::new(HeldKeys::default()),
            }),
        },
        tools,
    )
}

/// An iCloud no test's calendar reaches.
fn no_icloud() -> Icloud {
    Icloud {
        dav: Dav::icloud(),
        keys: Arc::new(HeldKeys::default()),
    }
}

fn parts(tools: FakeTools) -> (Parts, Arc<FakeTools>) {
    parts_at(tools, Dav::icloud())
}

#[tokio::test]
async fn calendars_read_together_say_the_one_that_failed_and_keep_the_rest() {
    let (parts, _) = parts(FakeTools::with([(
        "google.calendar.events",
        Err("the account's sign-in expired".into()),
    )]));
    let store = parts.store.as_ref();
    let desk = added(store, new_calendar(ANN, Source::Desk, "Personal")).await;
    let work = added(store, new_calendar(ANN, google("work", "primary"), "Work")).await;
    let feed = added(
        store,
        new_calendar(ANN, link("https://example.com/a.ics"), "Holidays"),
    )
    .await;
    ops::create_event(
        store,
        ANN,
        desk.id,
        &Fields {
            title: Some("Dentist".into()),
            when: Some(timed(at(9 * 60), 30)),
            ..Fields::default()
        },
    )
    .await
    .unwrap();
    store
        .settle(
            feed.id,
            &Settled::Failed {
                error: "That link didn't answer.".into(),
                next_at: at(60),
            },
        )
        .await
        .unwrap();
    let chosen = ops::chosen(store, ANN, None, None).await.unwrap();
    let read = ops::events(&parts, &window(at(0), 2), &chosen).await;
    assert_eq!(read.occurrences.len(), 1);
    assert_eq!(read.occurrences[0].title, "Dentist");
    let failing: Vec<Uuid> = read.problems.iter().map(|p| p.calendar).collect();
    assert_eq!(failing, [work.id, feed.id]);
    assert!(read.problems[0].said.contains("sign-in expired"));
}

#[tokio::test]
async fn a_repeating_desk_event_changes_for_one_the_rest_or_all() {
    let (parts, _) = parts(FakeTools::default());
    let store = parts.store.as_ref();
    let desk = added(store, new_calendar(ANN, Source::Desk, "Personal")).await;
    let first = utc(2026, 12, 1, 10, 0);
    let made = ops::create_event(
        store,
        ANN,
        desk.id,
        &Fields {
            title: Some("Review".into()),
            when: Some(timed(first, 30)),
            rrule: Some("FREQ=DAILY;COUNT=6".into()),
            ..Fields::default()
        },
    )
    .await
    .unwrap();
    assert!(made.recurring);
    let id: Uuid = made.id.parse().unwrap();
    let shown = || async {
        let chosen = ops::chosen(store, ANN, None, None).await.unwrap();
        ops::events(&parts, &window(utc(2026, 11, 30, 0, 0), 10), &chosen)
            .await
            .occurrences
            .into_iter()
            .map(|o| (o.title, o.when.key()))
            .collect::<Vec<_>>()
    };
    let titled = |all: &[(String, DateTime<Utc>)], title: &str| {
        all.iter()
            .filter(|(t, _)| t == title)
            .map(|(_, k)| *k)
            .collect::<Vec<_>>()
    };
    let edit = |title: Option<&str>, when: Option<When>, scope, occurrence, revision| Edit {
        fields: Fields {
            title: title.map(str::to_string),
            when,
            ..Fields::default()
        },
        scope,
        occurrence,
        revision,
    };

    let third = first + Duration::days(2);
    let one = ops::edit_event(
        store,
        ANN,
        desk.id,
        id,
        &edit(
            Some("Review (long)"),
            Some(timed(third + Duration::hours(1), 60)),
            Scope::This,
            Some(third),
            made.revision,
        ),
    )
    .await
    .unwrap();
    assert_eq!(
        (one.title.as_str(), one.occurrence, one.key.as_str()),
        (
            "Review (long)",
            Some(third),
            format!("{}/{id}/{}", desk.id, third.timestamp()).as_str()
        )
    );
    let stale = ops::edit_event(
        store,
        ANN,
        desk.id,
        id,
        &edit(Some("Too late"), None, Scope::All, None, made.revision),
    )
    .await;
    assert!(matches!(stale, Err(Refusal::Changed(_))));
    let all = shown().await;
    assert_eq!(all.len(), 6);
    assert_eq!(titled(&all, "Review (long)"), [third + Duration::hours(1)]);

    let fifth = first + Duration::days(4);
    ops::edit_event(
        store,
        ANN,
        desk.id,
        id,
        &edit(
            Some("Review (new)"),
            None,
            Scope::Following,
            Some(fifth),
            None,
        ),
    )
    .await
    .unwrap();
    let all = shown().await;
    assert_eq!(
        titled(&all, "Review (new)"),
        [fifth, fifth + Duration::days(1)],
        "the rest keep the count that was left"
    );
    assert_eq!(titled(&all, "Review").len(), 3);

    ops::delete_event(store, ANN, desk.id, id, removal(Scope::This, Some(first)))
        .await
        .unwrap();
    let all = shown().await;
    assert_eq!(all.len(), 5);
    assert!(!all.iter().any(|(_, k)| *k == first));

    let second = first + Duration::days(1);
    ops::edit_event(
        store,
        ANN,
        desk.id,
        id,
        &edit(
            None,
            Some(timed(second + Duration::hours(2), 30)),
            Scope::All,
            Some(second),
            None,
        ),
    )
    .await
    .unwrap();
    let all = shown().await;
    assert_eq!(
        titled(&all, "Review"),
        [
            first + Duration::hours(2),
            second + Duration::hours(2),
            third + Duration::hours(2),
            third + Duration::days(1) + Duration::hours(2)
        ],
        "moving every occurrence moves the series, and its own changes and skips go"
    );
    assert!(titled(&all, "Review (long)").is_empty());

    assert!(matches!(
        ops::delete_event(store, BOB, desk.id, id, removal(Scope::All, None)).await,
        Err(Refusal::Missing(_))
    ));
    ops::delete_event(store, ANN, desk.id, id, removal(Scope::All, None))
        .await
        .unwrap();
    assert_eq!(shown().await.len(), 2);
}

#[tokio::test]
async fn adding_a_calendar_checks_its_name_colour_link_and_google_access() {
    let (parts, tools) = parts(FakeTools::with([
        (
            "google.workspaces",
            Ok(json!({ "workspaces": ["work"], "default": "work" })),
        ),
        (
            "google.calendar.calendars",
            Ok(json!({ "items": [
                { "id": "primary@example.com", "summary": "Me", "accessRole": "owner", "backgroundColor": "#4285f4", "primary": true },
                { "id": "team@example.com", "summary": "Team", "accessRole": "reader", "backgroundColor": "#0b8043" }
            ] })),
        ),
    ]));
    let google_add = |calendar: &str| Adding::Google {
        account: "work".into(),
        calendar: calendar.into(),
        name: None,
        colour: None,
    };
    let team = ops::add(&parts, ANN, "atlas", google_add("team"))
        .await
        .unwrap();
    assert_eq!(
        (team.name.as_str(), team.writable, team.colour),
        ("Team", false, 3)
    );
    assert_eq!(
        tools.called("google.calendar.calendars")[0]["workspace"],
        "work"
    );
    let again = ops::add(&parts, ANN, "atlas", google_add("team@example.com")).await;
    assert!(matches!(again, Err(Refusal::Invalid(said)) if said.contains("already")));
    let moved = ops::add(&parts, ANN, "scout", google_add("team"))
        .await
        .unwrap();
    assert_eq!(
        (moved.id, moved.agent.as_str()),
        (team.id, "scout"),
        "connecting it again moves it to the agent that did"
    );
    let home = ops::add(
        &parts,
        ANN,
        "atlas",
        Adding::Google {
            account: "home".into(),
            calendar: "team".into(),
            name: None,
            colour: None,
        },
    )
    .await;
    assert!(
        matches!(&home, Err(Refusal::Missing(said)) if said.contains("home Google account isn't connected")),
        "{home:?}"
    );
    let ics = |url: &str, every_secs| Adding::Ics {
        url: url.into(),
        name: "Holidays".into(),
        every_secs,
    };
    for bad in [
        Adding::Desk {
            name: " ".into(),
            colour: 1,
        },
        Adding::Desk {
            name: "x".repeat(81),
            colour: 1,
        },
        Adding::Desk {
            name: "Home".into(),
            colour: 9,
        },
        ics("ftp://example.com/a.ics", 3600),
        ics("https://example.com/a.ics", 60),
    ] {
        assert!(matches!(
            ops::add(&parts, ANN, "atlas", bad).await,
            Err(Refusal::Invalid(_))
        ));
    }
    let feed = ops::add(&parts, ANN, "atlas", ics("webcal://example.com/a.ics", 900))
        .await
        .unwrap();
    assert_eq!(
        feed.source,
        Source::Ics {
            url: "https://example.com/a.ics".into(),
            every_secs: 900
        }
    );
    let listed = ops::listing(parts.store.as_ref(), ANN).await.unwrap();
    assert_eq!(listed["calendars"][0]["ref"], format!("google:{}", team.id));
    assert_eq!(listed["calendars"][1]["group"], "Subscribed");
    assert_eq!(listed["sources"], json!({ "mac": false, "caldav": true }));
    assert_eq!(ops::nearest_colour("#d50000"), 2);
    assert_eq!(ops::nearest_colour("#616161"), 8);
}

struct Links(Mutex<Vec<Result<Fetched, String>>>);

#[async_trait]
impl Fetch for Links {
    async fn fetch(
        &self,
        _: &url::Url,
        _: Option<&str>,
        _: Option<&str>,
    ) -> Result<Fetched, String> {
        self.0.lock().unwrap().remove(0)
    }
}

#[tokio::test]
async fn a_link_is_fetched_kept_and_tried_again_later_when_it_fails() {
    let store = MemoryCalendars::default();
    let feed = added(
        &store,
        new_calendar(ANN, link("https://example.com/a.ics"), "Holidays"),
    )
    .await;
    let links = Links(Mutex::new(vec![Ok(Fetched::Body {
        text: FIXTURE.into(),
        etag: Some("v1".into()),
        modified: None,
    })]));
    let icloud = no_icloud();
    assert_eq!(refresh::pass(&store, &links, &icloud).await.unwrap(), 1);
    let snap = store.snapshots(&[feed.id]).await.unwrap().remove(0);
    assert_eq!(snap.events.map(|e| e.len()), Some(3));
    assert_eq!(snap.etag.as_deref(), Some("v1"));
    assert_eq!(
        refresh::pass(&store, &links, &icloud).await.unwrap(),
        0,
        "not due again for an hour"
    );

    let due = Due {
        calendar: feed.clone(),
        failures: 0,
        etag: Some("v1".into()),
        modified: None,
    };
    let fails = Links(Mutex::new(vec![
        Err("That link didn't answer.".into()),
        Ok(Fetched::Body {
            text: "<html/>".into(),
            etag: None,
            modified: None,
        }),
        Ok(Fetched::Unchanged),
    ]));
    assert!(refresh::refresh(&store, &fails, &icloud, due.clone())
        .await
        .unwrap());
    let snap = store.snapshots(&[feed.id]).await.unwrap().remove(0);
    assert_eq!((snap.failures, snap.events.map(|e| e.len())), (1, Some(3)));
    refresh::refresh(
        &store,
        &fails,
        &icloud,
        Due {
            failures: 1,
            ..due.clone()
        },
    )
    .await
    .unwrap();
    let snap = store.snapshots(&[feed.id]).await.unwrap().remove(0);
    assert_eq!(snap.error.as_deref(), Some(ics::NOT_A_CALENDAR));
    refresh::refresh(&store, &fails, &icloud, due)
        .await
        .unwrap();
    let snap = store.snapshots(&[feed.id]).await.unwrap().remove(0);
    assert_eq!((snap.failures, snap.error), (0, None));

    assert_eq!(refresh::retry_at(900, 0, at(0)), at(15));
    assert_eq!(refresh::retry_at(900, 2, at(0)), at(60));
    assert_eq!(refresh::retry_at(3600, 30, at(0)), at(24 * 60));
}

async fn call(tool: &CalendarTool, input: Value) -> ToolResult {
    CURRENT_USER_ID
        .scope(ANN.into(), tool.execute(input))
        .await
        .unwrap()
}

fn tool(parts: &Parts, name: &str) -> CalendarTool {
    CalendarTool::all("atlas", Some(parts.clone()))
        .into_iter()
        .find(|t| t.name() == name)
        .unwrap()
}

#[tokio::test]
async fn agents_write_desk_calendars_at_once_and_ask_before_writing_google() {
    let (parts, tools) = parts(FakeTools::with([
        ("google.calendar.create", Ok(json!({ "id": "g1" }))),
        (
            "google.calendar.freebusy",
            Ok(json!({ "calendars": { "sam@example.com": { "busy": [
                { "start": "2026-12-22T09:00:00Z", "end": "2026-12-22T17:00:00Z" }
            ] } } })),
        ),
    ]));
    let store = parts.store.as_ref();
    let desk = added(store, new_calendar(ANN, Source::Desk, "Personal")).await;
    let work = added(store, new_calendar(ANN, google("work", "primary"), "Work")).await;
    let create = tool(&parts, "calendar.create_event");
    let on_desk = json!({
        "calendar": format!("desk:{}", desk.id),
        "title": "Gym",
        "when": { "start": "2026-12-21T18:00:00Z", "end": "2026-12-21T19:00:00Z" }
    });
    assert_eq!(create.approval_requirement_for(&on_desk), None);
    let done = call(&create, on_desk).await;
    assert!(done.success, "{:?}", done.error);
    assert_eq!(done.output["occurrence"]["title"], "Gym");

    let on_google = json!({
        "calendar": format!("google:{}", work.id),
        "title": "Planning",
        "when": { "start": "2026-12-22T10:00:00Z", "end": "2026-12-22T10:30:00Z" },
        "invite": ["sam@example.com"]
    });
    assert!(create.approval_requirement_for(&on_google).is_some());
    let card = create.approval_view(&on_google).unwrap();
    assert_eq!(card.action.one, "add an event");
    assert!(card
        .fields
        .iter()
        .any(|f| f.label == "Invites" && f.value == "sam@example.com"));
    let pretend = json!({
        "calendar": format!("desk:{}", work.id),
        "title": "Sneaky",
        "when": { "start": "2026-12-22T10:00:00Z", "end": "2026-12-22T10:30:00Z" }
    });
    assert_eq!(create.approval_requirement_for(&pretend), None);
    let refused = call(&create, pretend).await;
    assert!(refused
        .error
        .unwrap()
        .contains(&format!("google:{}", work.id)));
    assert!(tools.called("google.calendar.create").is_empty());

    let invited = json!({
        "calendar": format!("desk:{}", desk.id),
        "title": "Party",
        "when": { "date": "2026-12-31", "until": "2027-01-01" },
        "invite": ["sam@example.com"]
    });
    assert!(call(&create, invited)
        .await
        .error
        .unwrap()
        .contains("invitations"));

    let sent = call(&create, on_google).await;
    assert!(sent.success, "{:?}", sent.error);
    let args = &tools.called("google.calendar.create")[0];
    assert_eq!(
        (
            &args["workspace"],
            &args["calendar_id"],
            &args["attendees"],
            &args["send_updates"]
        ),
        (
            &json!("work"),
            &json!("primary"),
            &json!(["sam@example.com"]),
            &json!("all")
        )
    );

    let found = call(
        &tool(&parts, "calendar.free_time"),
        json!({
            "from": "2026-12-21", "to": "2026-12-23", "zone": "UTC",
            "people": ["sam@example.com"],
            "calendars": [format!("desk:{}", desk.id)]
        }),
    )
    .await;
    assert!(found.success, "{:?}", found.error);
    let slots = found.output["slots"].as_array().unwrap();
    assert_eq!(slots.len(), 1, "Sam is busy all of the 22nd");
    assert_eq!(slots[0]["start"], "2026-12-21T09:00:00Z");

    let change = tool(&parts, "calendar.change");
    let desk_ref = format!("desk:{}", desk.id);
    assert!(change
        .approval_requirement_for(&json!({ "calendar": desk_ref, "remove": true }))
        .is_some());
    assert_eq!(
        change.approval_requirement_for(&json!({ "calendar": desk_ref, "shown": false })),
        None
    );
    let nobody = tool(&parts, "calendar.list")
        .execute(json!({}))
        .await
        .unwrap();
    assert!(nobody.error.unwrap().contains("person"));
}

#[tokio::test]
async fn agents_list_calendars_with_refs_and_the_google_calendars_they_could_add() {
    let (parts, _) = parts(FakeTools::with([
        (
            "google.workspaces",
            Ok(json!({ "workspaces": ["work", "home"], "default": "work" })),
        ),
        (
            "google.calendar.calendars",
            Ok(json!({ "items": [{ "id": "primary", "summary": "Me", "accessRole": "owner" }] })),
        ),
    ]));
    let work = added(
        parts.store.as_ref(),
        new_calendar(ANN, google("work", "primary"), "Work"),
    )
    .await;
    let listed = call(&tool(&parts, "calendar.list"), json!({ "google": true })).await;
    assert!(listed.success, "{:?}", listed.error);
    assert_eq!(
        listed.output["calendars"][0]["ref"],
        format!("google:{}", work.id)
    );
    let accounts = listed.output["google"].as_array().unwrap();
    assert_eq!(accounts.len(), 2);
    assert_eq!(accounts[0]["calendars"][0]["added"], json!(work.id));
    assert!(accounts[1]["calendars"][0].get("added").is_none());
}

const REPEATS: &str = "BEGIN:VCALENDAR\r
VERSION:2.0\r
PRODID:-//test//EN\r
BEGIN:VEVENT\r
UID:birthday@example.com\r
DTSTART;VALUE=DATE:20261225\r
DTEND;VALUE=DATE:20261226\r
RRULE:FREQ=YEARLY;UNTIL=20281225\r
SUMMARY:Birthday\r
END:VEVENT\r
BEGIN:VEVENT\r
UID:sync@example.com\r
DTSTART;TZID=Europe/London:20261201T090000\r
DTEND;TZID=Europe/London:20261201T093000\r
RRULE:FREQ=WEEKLY;UNTIL=20261215T090000\r
SUMMARY:Sync\r
END:VEVENT\r
BEGIN:VEVENT\r
UID:outlook@example.com\r
DTSTART;TZID=GMT Standard Time:20260701T090000\r
DTEND;TZID=GMT Standard Time:20260701T100000\r
SUMMARY:Outlook\r
END:VEVENT\r
BEGIN:VEVENT\r
UID:mozilla@example.com\r
DTSTART;TZID=/mozilla.org/20050126_1/America/New_York:20260701T090000\r
DTEND;TZID=/mozilla.org/20050126_1/America/New_York:20260701T100000\r
SUMMARY:Thunderbird\r
END:VEVENT\r
BEGIN:VEVENT\r
UID:far@example.com\r
DTSTART;TZID=Mars/Olympus:20260701T090000\r
DTEND;TZID=Mars/Olympus:20260701T100000\r
SUMMARY:Far\r
END:VEVENT\r
END:VCALENDAR\r
";

#[test]
fn a_repeat_ends_on_its_last_day_however_its_end_is_written() {
    let (events, unknown) = ics::parse(REPEATS).unwrap();
    assert_eq!(unknown, ["Mars/Olympus"]);
    let named = |id: &str| events.iter().find(|e| e.id == id).unwrap();
    let keys = |e: &Event, from: DateTime<Utc>| {
        let found = recur::expand(e, &window(from, 40));
        assert!(found.problem.is_none(), "{:?}", found.problem);
        found
            .occurrences
            .into_iter()
            .map(|(e, _)| e.when.key())
            .collect::<Vec<_>>()
    };
    let birthday = named("birthday@example.com");
    assert_eq!(
        keys(birthday, utc(2028, 12, 1, 0, 0)),
        [utc(2028, 12, 25, 0, 0)],
        "a date UNTIL includes that day"
    );
    assert!(keys(birthday, utc(2029, 12, 1, 0, 0)).is_empty());
    assert_eq!(
        keys(named("sync@example.com"), utc(2026, 11, 30, 0, 0)),
        [
            utc(2026, 12, 1, 9, 0),
            utc(2026, 12, 8, 9, 0),
            utc(2026, 12, 15, 9, 0)
        ],
        "a floating UNTIL is read in the series' zone"
    );
    assert_eq!(
        named("outlook@example.com").when.key(),
        utc(2026, 7, 1, 8, 0),
        "Windows zone names are read as theirs"
    );
    assert_eq!(
        named("mozilla@example.com").when.key(),
        utc(2026, 7, 1, 13, 0),
        "a prefixed zone name is read by its IANA name"
    );

    let first = london().at(day(2026, 12, 1), NaiveTime::from_hms_opt(9, 0, 0).unwrap());
    let when = When::Timed {
        start: first,
        end: first + Duration::minutes(30),
        zone: Some(london()),
    };
    let rule = recur::checked_line(when, "FREQ=DAILY;UNTIL=20261203").unwrap();
    let daily = Event {
        rule: Some(Rule {
            lines: vec![rule.clone()],
            ..Rule::default()
        }),
        ..event("daily", when)
    };
    assert_eq!(keys(&daily, utc(2026, 11, 30, 0, 0)).len(), 3);
    let rule = Rule {
        lines: vec![rule],
        ..Rule::default()
    };
    assert!(recur::occurs(when, &rule, utc(2026, 12, 2, 9, 0)));
    assert!(!recur::occurs(when, &rule, utc(2026, 12, 2, 10, 0)));
    for bad in [
        "EXDATE:20261202T090000Z",
        "FREQ=DAILY\nEXDATE:20261202T090000Z",
        "RRULE:",
    ] {
        assert!(recur::checked_line(when, bad).is_err(), "{bad:?}");
    }
    assert_eq!(
        recur::checked_line(when, "RRULE:FREQ=WEEKLY").unwrap(),
        "RRULE:FREQ=WEEKLY"
    );
}

#[tokio::test]
async fn a_link_naming_an_unknown_zone_says_so_beside_its_events() {
    let store = MemoryCalendars::default();
    let feed = added(
        &store,
        new_calendar(ANN, link("https://example.com/r.ics"), "Mixed"),
    )
    .await;
    let links = Links(Mutex::new(vec![Ok(Fetched::Body {
        text: REPEATS.into(),
        etag: None,
        modified: None,
    })]));
    assert_eq!(
        refresh::pass(&store, &links, &no_icloud()).await.unwrap(),
        1
    );
    let read = sources::read(
        &store,
        &FakeTools::default(),
        &feed,
        &window(utc(2026, 11, 30, 0, 0), 30),
    )
    .await
    .unwrap();
    assert_eq!(read.occurrences.len(), 4, "the birthday and three syncs");
    assert_eq!(read.problems.len(), 1);
    assert!(
        read.problems[0].contains("Mars/Olympus") && !read.problems[0].contains("Showing what"),
        "{:?}",
        read.problems
    );
}

#[tokio::test]
async fn a_desk_series_keeps_its_zone_and_changes_only_its_own_occurrences() {
    let (parts, _) = parts(FakeTools::default());
    let store = parts.store.as_ref();
    let desk = added(store, new_calendar(ANN, Source::Desk, "Personal")).await;
    let nine = |d: NaiveDate| london().at(d, NaiveTime::from_hms_opt(9, 0, 0).unwrap());
    let first = nine(day(2027, 3, 22));
    let made = ops::create_event(
        store,
        ANN,
        desk.id,
        &Fields {
            title: Some("Standup".into()),
            when: Some(When::Timed {
                start: first,
                end: first + Duration::minutes(15),
                zone: Some(london()),
            }),
            rrule: Some("FREQ=WEEKLY;COUNT=4".into()),
            ..Fields::default()
        },
    )
    .await
    .unwrap();
    let id: Uuid = made.id.parse().unwrap();
    let edit = |fields: Fields, scope, occurrence, revision| Edit {
        fields,
        scope,
        occurrence,
        revision,
    };
    let later = ops::edit_event(
        store,
        ANN,
        desk.id,
        id,
        &edit(
            Fields {
                when: Some(timed(first + Duration::minutes(30), 15)),
                ..Fields::default()
            },
            Scope::All,
            None,
            made.revision,
        ),
    )
    .await
    .unwrap();
    assert!(
        matches!(later.when, When::Timed { zone: Some(z), .. } if z == london()),
        "a time given without a zone keeps the series' zone"
    );
    let shown = || async {
        let chosen = ops::chosen(store, ANN, None, None).await.unwrap();
        ops::events(&parts, &window(utc(2027, 3, 20, 0, 0), 30), &chosen)
            .await
            .occurrences
    };
    let local: Vec<(String, u32, u32)> = shown()
        .await
        .iter()
        .map(|o| {
            let t = o.when.key().with_timezone(&london().0);
            (o.title.clone(), t.hour(), t.minute())
        })
        .collect();
    assert_eq!(local, vec![("Standup".to_string(), 9, 30); 4]);

    let second = nine(day(2027, 3, 29)) + Duration::minutes(30);
    let not_one = first + Duration::hours(1);
    assert!(matches!(
        ops::edit_event(
            store,
            ANN,
            desk.id,
            id,
            &edit(Fields::default(), Scope::This, Some(not_one), None)
        )
        .await,
        Err(Refusal::Missing(_))
    ));
    assert!(matches!(
        ops::delete_event(store, ANN, desk.id, id, removal(Scope::This, Some(not_one))).await,
        Err(Refusal::Missing(_))
    ));
    ops::edit_event(
        store,
        ANN,
        desk.id,
        id,
        &edit(
            Fields {
                when: Some(timed(second + Duration::hours(2), 15)),
                ..Fields::default()
            },
            Scope::This,
            Some(second),
            None,
        ),
    )
    .await
    .unwrap();
    ops::edit_event(
        store,
        ANN,
        desk.id,
        id,
        &edit(
            Fields {
                title: Some("Standup (new)".into()),
                ..Fields::default()
            },
            Scope::Following,
            Some(second),
            None,
        ),
    )
    .await
    .unwrap();
    let third = second + Duration::days(7);
    let rest: Uuid = shown()
        .await
        .iter()
        .find(|o| o.when.key() == third)
        .unwrap()
        .id
        .parse()
        .unwrap();
    ops::delete_event(store, ANN, desk.id, rest, removal(Scope::This, Some(third)))
        .await
        .unwrap();
    assert!(!shown().await.iter().any(|o| o.when.key() == third));
    let back = ops::restore_occurrence(store, ANN, desk.id, rest, third)
        .await
        .unwrap();
    assert_eq!(back.occurrence, Some(third));
    assert!(shown().await.iter().any(|o| o.when.key() == third));
    assert!(matches!(
        ops::restore_occurrence(store, ANN, desk.id, rest, third).await,
        Err(Refusal::Missing(_))
    ));
    let renamed: Vec<DateTime<Utc>> = shown()
        .await
        .iter()
        .filter(|o| o.title == "Standup (new)")
        .map(|o| o.when.key())
        .collect();
    assert_eq!(
        renamed.first(),
        Some(&second),
        "the rest start at the series' time, not one occurrence's own"
    );
    assert_eq!(renamed.len(), 3);
    assert!(matches!(
        ops::delete_event(
            store,
            ANN,
            desk.id,
            id,
            ops::Removal {
                revision: Some(made.revision.unwrap()),
                ..removal(Scope::All, None)
            }
        )
        .await,
        Err(Refusal::Changed(_))
    ));

    let start = nine(day(2027, 4, 12));
    let late = ops::create_event(
        store,
        ANN,
        desk.id,
        &Fields {
            title: Some("Retro".into()),
            when: Some(timed(start, 60)),
            rrule: Some("FREQ=WEEKLY;COUNT=2".into()),
            ..Fields::default()
        },
    )
    .await
    .unwrap();
    let early = nine(day(2027, 4, 8));
    ops::edit_event(
        store,
        ANN,
        desk.id,
        late.id.parse().unwrap(),
        &edit(
            Fields {
                when: Some(timed(early, 60)),
                ..Fields::default()
            },
            Scope::This,
            Some(start),
            None,
        ),
    )
    .await
    .unwrap();
    let chosen = ops::chosen(store, ANN, None, None).await.unwrap();
    let before = ops::events(&parts, &window(nine(day(2027, 4, 7)), 2), &chosen).await;
    assert!(
        before
            .occurrences
            .iter()
            .any(|o| o.title == "Retro" && o.when.key() == early),
        "an occurrence moved before its series starts still shows"
    );
}

#[tokio::test]
async fn agents_hold_time_in_local_times_and_write_google_as_its_calendar_reads() {
    let (parts, tools) = parts(FakeTools::with([
        ("google.calendar.update", Ok(json!({ "id": "a5" }))),
        (
            "google.workspaces",
            Ok(json!({ "workspaces": ["work"], "default": "work" })),
        ),
        (
            "google.calendar.calendars",
            Ok(json!({ "items": [{ "id": "primary", "summary": "Me", "accessRole": "owner" }] })),
        ),
    ]));
    let store = parts.store.as_ref();
    let desk = added(store, new_calendar(ANN, Source::Desk, "Personal")).await;
    let work = added(
        store,
        NewCalendar {
            agent: "scout".into(),
            ..new_calendar(ANN, google("work", "primary"), "Work")
        },
    )
    .await;
    let create = tool(&parts, "calendar.create_event");
    let hold = call(
        &create,
        json!({
            "calendar": format!("desk:{}", desk.id),
            "title": "Deep work",
            "hold": true,
            "busy": false,
            "when": { "start": "2026-07-01T14:00", "end": "2026-07-01T15:00", "zone": "Europe/London" }
        }),
    )
    .await;
    assert!(hold.success, "{:?}", hold.error);
    let made = &hold.output["occurrence"];
    assert_eq!(
        (
            &made["title"],
            &made["busy"],
            &made["when"]["start"],
            &made["when"]["zone"]
        ),
        (
            &json!("Deep work (hold)"),
            &json!(true),
            &json!("2026-07-01T13:00:00Z"),
            &json!("Europe/London")
        )
    );
    let guests = call(
        &create,
        json!({
            "calendar": format!("google:{}", work.id),
            "title": "Deep work",
            "hold": true,
            "invite": ["sam@example.com"],
            "when": { "start": "2026-07-01T14:00", "end": "2026-07-01T15:00" }
        }),
    )
    .await;
    assert!(guests.error.unwrap().contains("no guests"));

    let update = tool(&parts, "calendar.update_event");
    let google_ref = format!("google:{}", work.id);
    let one = json!({ "calendar": google_ref, "event": "a5_1", "series": "a5", "title": "New" });
    let card = update.approval_view(&one).unwrap();
    assert!(card
        .fields
        .iter()
        .any(|f| f.label == "Series" && f.value == "a5"));
    assert!(call(&update, one).await.success);
    assert!(
        call(
            &update,
            json!({ "calendar": google_ref, "event": "a5_1", "series": "a5", "scope": "all", "title": "New" })
        )
        .await
        .success
    );
    let following = call(
        &update,
        json!({ "calendar": google_ref, "event": "a5_1", "scope": "following", "title": "New" }),
    )
    .await;
    assert!(following.error.unwrap().contains("this and following"));
    let targets: Vec<Value> = tools
        .called("google.calendar.update")
        .into_iter()
        .map(|args| args["event_id"].clone())
        .collect();
    assert_eq!(
        targets,
        [json!("a5_1"), json!("a5")],
        "the series only when every occurrence is asked for"
    );
    assert_eq!(
        tools.agents("google.calendar.update"),
        ["scout", "scout"],
        "written with the agent whose connection holds the account"
    );

    let connect = tool(&parts, "calendar.connect");
    let listed = call(&connect, json!({ "google": { "account": "work" } })).await;
    assert!(listed.success, "{:?}", listed.error);
    assert_eq!(listed.output["account"]["calendars"][0]["id"], "primary");
    let unknown = call(&connect, json!({ "google": { "account": "home" } })).await;
    assert!(unknown.error.unwrap().contains("isn't connected"));
}

#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread")]
async fn desk_reads_and_changes_its_own_persons_calendars_alone() {
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

    let dir = tempfile::tempdir().unwrap();
    let (scout, _llm) = crate::desk_attachments::tests::agent(
        dir.path(),
        "scout",
        "Seen.",
        std::time::Duration::ZERO,
    )
    .await;
    let (state, [(alice, alice_token), (_, bob_token)]) =
        crate::desk_attachments::tests::gateway(&scout);
    let (parts, _) = parts(FakeTools::with([(
        "google.calendar.freebusy",
        Ok(json!({ "calendars": { "sam@example.com": { "busy": [
            { "start": "2026-12-22T09:00:00Z", "end": "2026-12-22T09:30:00Z" }
        ] } } })),
    )]));
    let parts = Parts {
        mac: Arc::new(super::mac::Link::of(|| false)),
        ..parts
    };
    let hub_token = state.auth_token.clone();
    let app = routes::with(state, Some(parts.clone()));
    let send = |token: &str, method: &str, uri: String, body: Option<Value>| {
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "application/json")
            .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
            .unwrap();
        let app = app.clone();
        async move {
            let response = app.oneshot(request).await.unwrap();
            let status = response.status();
            let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
                .await
                .unwrap();
            (
                status,
                serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null),
            )
        }
    };
    let mut pushes = crate::session_push::subscribe_for_tests();

    let (status, added) = send(
        &alice_token,
        "POST",
        "/api/desk/calendars".into(),
        Some(json!({ "desk": { "name": "Home", "colour": 3 } })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{added}");
    let home = added["calendar"]["id"].as_str().unwrap().to_string();
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while let Ok(m) = pushes.recv().await {
            if m.msg_type == "calendars_changed"
                && m.target_identity.as_deref() == Some(alice.as_str())
            {
                return;
            }
        }
    })
    .await
    .expect("the add signals its owner's Desks");

    let (status, made) = send(
        &alice_token,
        "POST",
        format!("/api/desk/calendars/{home}/events"),
        Some(json!({
            "title": "Dentist",
            "when": { "start": "2026-12-22T10:00:00Z", "end": "2026-12-22T11:00:00Z", "zone": "Europe/London" }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{made}");
    let event = made["occurrence"]["id"].as_str().unwrap().to_string();
    let revision = made["occurrence"]["revision"].as_i64().unwrap();

    let (status, read) = send(
        &alice_token,
        "GET",
        "/api/desk/calendars/events?from=2026-12-21&to=2026-12-28&zone=Europe/London".into(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{read}");
    assert_eq!(read["occurrences"][0]["title"], "Dentist");
    let (_, bobs) = send(
        &bob_token,
        "GET",
        "/api/desk/calendars/events?from=2026-12-21&to=2026-12-28".into(),
        None,
    )
    .await;
    assert_eq!(
        bobs["occurrences"],
        json!([]),
        "Bob sees nothing of Alice's"
    );
    let (status, _) = send(
        &bob_token,
        "PATCH",
        format!("/api/desk/calendars/{home}"),
        Some(json!({ "name": "Mine" })),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, free) = send(
        &alice_token,
        "POST",
        "/api/desk/calendars/free".into(),
        Some(json!({ "from": "2026-12-22", "to": "2026-12-23", "zone": "Europe/London", "minutes": 60 })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{free}");
    assert_eq!(
        free["slots"][0],
        json!({ "start": "2026-12-22T09:00:00Z", "end": "2026-12-22T10:00:00Z" })
    );
    assert_eq!(
        (&free["day_start"], &free["day_end"], &free["teammates"]),
        (&json!("09:00"), &json!("17:00"), &json!([]))
    );
    assert_eq!(
        free["busy"],
        json!([{ "start": "2026-12-22T10:00:00Z", "end": "2026-12-22T11:00:00Z", "title": "Dentist", "calendar": home }])
    );
    let (status, with_sam) = send(
        &alice_token,
        "POST",
        "/api/desk/calendars/free".into(),
        Some(json!({
            "from": "2026-12-22", "to": "2026-12-23", "zone": "Europe/London", "minutes": 30,
            "day_start": "08:30", "people": ["Sam@example.com"], "calendars": [home]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{with_sam}");
    assert_eq!(
        (&with_sam["day_start"], &with_sam["teammates"]),
        (
            &json!("08:30"),
            &json!([{ "email": "sam@example.com", "busy": [
                { "start": "2026-12-22T09:00:00Z", "end": "2026-12-22T09:30:00Z" }
            ] }])
        )
    );
    assert_eq!(
        with_sam["slots"][0],
        json!({ "start": "2026-12-22T08:30:00Z", "end": "2026-12-22T09:00:00Z" })
    );
    let (status, _) = send(
        &alice_token,
        "POST",
        "/api/desk/calendars/free".into(),
        Some(json!({ "from": "2026-12-22", "to": "2026-12-23", "people": ["sam"] })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, moved) = send(
        &alice_token,
        "PATCH",
        format!("/api/desk/calendars/{home}/events/{event}"),
        Some(json!({ "title": "Dentist (moved)", "revision": revision })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{moved}");
    let (status, stale) = send(
        &alice_token,
        "PATCH",
        format!("/api/desk/calendars/{home}/events/{event}"),
        Some(json!({ "title": "Too late", "revision": revision })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{stale}");
    let (status, _) = send(
        &alice_token,
        "DELETE",
        format!("/api/desk/calendars/{home}/events/{event}?revision={revision}"),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "a stale removal is refused too"
    );
    let (status, _) = send(
        &alice_token,
        "DELETE",
        format!("/api/desk/calendars/{home}/events/{event}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, view) = send(
        &alice_token,
        "POST",
        "/api/desk/calendars/views".into(),
        Some(json!({ "name": "Family", "calendars": [home] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{view}");
    let view_id = view["view"]["id"].as_str().unwrap().to_string();
    let (status, renamed) = send(
        &alice_token,
        "PATCH",
        format!("/api/desk/calendars/views/{view_id}"),
        Some(json!({ "name": "Home life" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{renamed}");
    assert_eq!(
        renamed["view"]["calendars"],
        json!([home]),
        "what isn't given stays"
    );
    let (status, listed) = send(&alice_token, "GET", "/api/desk/calendars".into(), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(listed["views"][0]["name"], "Home life");
    assert_eq!(listed["calendars"][0]["ref"], format!("desk:{home}"));
    let (status, _) = send("not-a-token", "GET", "/api/desk/calendars".into(), None).await;
    assert_ne!(status, StatusCode::OK);

    assert_eq!(listed["sources"], json!({ "mac": false, "caldav": true }));
    let (status, icloud) = send(
        &alice_token,
        "GET",
        "/api/desk/calendars/icloud".into(),
        None,
    )
    .await;
    assert_eq!(
        (status, icloud),
        (StatusCode::OK, json!({ "accounts": [] }))
    );
    let (status, refused) = send(
        &alice_token,
        "POST",
        "/api/desk/calendars/icloud".into(),
        Some(json!({ "apple_id": "alice", "password": "abcd-efgh-ijkl-mnop" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    let (status, _) = send(&alice_token, "GET", "/api/desk/calendars/mac".into(), None).await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "only the hub Desk runs on a Mac has its calendars"
    );
    for (method, uri) in [
        ("GET", "/api/desk/calendars/mac/relay".to_string()),
        (
            "POST",
            format!("/api/desk/calendars/mac/relay/{}", Uuid::new_v4()),
        ),
        ("POST", "/api/desk/calendars/mac/changed".to_string()),
    ] {
        let (status, _) = send(&alice_token, method, uri.clone(), Some(json!({ "ok": {} }))).await;
        assert!(
            status.is_client_error(),
            "{uri} is Desk.app's own, not a person's"
        );
        let (status, said) = send(&hub_token, method, uri.clone(), Some(json!({ "ok": {} }))).await;
        assert_eq!(
            (status, said["error"].as_str()),
            (StatusCode::NOT_FOUND, Some(super::mac::NOT_HERE)),
            "{uri} carries nothing on a hub that isn't Desk's on a Mac"
        );
    }
}

mod agenda;
mod card;
mod changes;
mod icloud;
mod mac;
