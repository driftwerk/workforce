//! The built-in feeds' data, read from the hub's own floor, plans,
//! pipelines, calendars and Desk log as the person on Desk reads them
//! there, and shaped as frames.

use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use workforce_common::usage::{PlanKind, Window};
use workforce_desk::crew::{self, Event, Party, PartyKind};
use workforce_desk::floor::{Lane, Need, NeedKind, Place, SpanKind, Work};

use super::builtin::{Stream, Streams, BOSS, NEEDS_YOU};
use super::{free_name, Frame};
use crate::calendars::ops::{self as calendars, Agenda, Parts};
use crate::calendars::when::When;
use crate::desk_floor::{PersonFloor, UsageView};
use crate::gateway::{CallerContext, GatewayState};
use crate::hub_core::pipelines::Scope;
use crate::pipeline_api::{self, Readable};

/// The hub's streams as the caller of one request reads them.
pub struct HubStreams {
    state: Arc<GatewayState>,
    caller: CallerContext,
}

impl HubStreams {
    pub fn new(state: Arc<GatewayState>, caller: CallerContext) -> Self {
        Self { state, caller }
    }
}

/// What a person is told when `what` couldn't be read; the hub logs why.
fn unread(what: &str) -> impl FnOnce(eyre::Report) -> String + '_ {
    move |e| {
        tracing::warn!(target: "library", error = %format!("{e:#}"), "reading {what} for a built-in feed failed");
        format!("The hub couldn't read {what} just now; it tries again when it next changes.")
    }
}

#[async_trait]
impl Streams for HubStreams {
    async fn frame(&self, stream: Stream) -> Result<Frame, String> {
        let now = Utc::now();
        let floor = || PersonFloor::of(&self.state, &self.caller);
        match stream {
            Stream::Sessions => floor()?
                .working(now)
                .await
                .map(|work| sessions(&work))
                .map_err(unread("what runs now")),
            Stream::Needs => floor()?
                .needs()
                .await
                .map(|asks| needs(&asks))
                .map_err(unread("what waits on you")),
            Stream::Plans => floor()?
                .usage(now)
                .await
                .map(|usage| plans(&usage, now))
                .map_err(unread("your plans' usage")),
            Stream::Pipelines => pipeline_api::readable_by(&self.state, self.caller.clone())
                .await
                .map(|found| pipelines(&found, |agent| agent_name(&self.state, agent))),
            Stream::Agenda => {
                let parts = Parts::of_hub().ok_or("This hub keeps no calendars.")?;
                let person = crate::desk_conversations::desk_person(&self.state, &self.caller)
                    .map_err(|e| e.to_string())?;
                calendars::agenda(&parts, &person, now)
                    .await
                    .map(|read| agenda(&read))
            }
            Stream::Timeline => floor()?
                .lanes(now)
                .await
                .map(|lanes| timeline(&lanes))
                .map_err(unread("today's work")),
            Stream::Activity => {
                let desk = floor()?
                    .desk()
                    .ok_or("Activity is kept for the person whose Desk this hub is.")?;
                let pages = futures::future::try_join_all(
                    [
                        crew::Filter::All,
                        crew::Filter::NeedsYou,
                        crew::Filter::Manager,
                    ]
                    .map(|filter| desk.activity(filter, None, ACTIVITY_READ)),
                )
                .await
                .map_err(unread("what happened"))?;
                Ok(activity(pages.into_iter().flat_map(|page| page.events)))
            }
        }
    }
}

/// How many of the newest entries each of the Activity log's filters reads.
const ACTIVITY_READ: i64 = 100;

fn stamp(at: DateTime<Utc>) -> Value {
    json!(at.to_rfc3339())
}

/// What runs now: who, what it's doing, and whether it waits on work of its
/// own, as the Floor's tiles say it.
fn sessions(working: &[Work]) -> Frame {
    Stream::Sessions.frame(working.iter().map(|work| {
        let (state, tone) = match &work.background {
            Some(waiting) => (
                format!(
                    "Waiting on {} background {}",
                    waiting.count,
                    match waiting.count {
                        1 => "task",
                        _ => "tasks",
                    }
                ),
                "warn",
            ),
            None => ("Working".to_string(), "accent"),
        };
        vec![
            json!(work.who.name),
            json!(work
                .gist
                .as_ref()
                .map_or(work.what.as_str(), |gist| gist.now.as_str())),
            json!(state),
            json!(tone),
            stamp(work.since),
        ]
    }))
}

/// What waits on the person, oldest first.
fn needs(asks: &[Need]) -> Frame {
    Stream::Needs.frame(asks.iter().map(|need| {
        vec![
            json!(need.who.name),
            json!(match need.kind {
                NeedKind::Approval => "Approval",
                NeedKind::Question => "Question",
            }),
            json!(need.ask),
            json!(need.why),
            stamp(need.since),
        ]
    }))
}

const fn plan_name(kind: PlanKind) -> &'static str {
    match kind {
        PlanKind::Claude => "Claude",
        PlanKind::Chatgpt => "ChatGPT",
    }
}

const MINUTES_A_DAY: u32 = 1440;

/// "5-hour window", "Weekly", else "3-hour" or "2-day", as the Floor's plan
/// cards say it.
fn window_label(minutes: u32) -> String {
    match minutes {
        300 => "5-hour window".into(),
        10_080 => "Weekly".into(),
        m if m % MINUTES_A_DAY == 0 => format!("{}-day", m / MINUTES_A_DAY),
        m if m % 60 == 0 => format!("{}-hour", m / 60),
        m => format!("{m}-minute"),
    }
}

/// How full a window is, as the Floor colours it.
fn fullness(used: f64) -> &'static str {
    match used {
        u if u < 60.0 => "good",
        u if u < 90.0 => "warn",
        _ => "bad",
    }
}

/// How much of `window` is used at `now`, and when it resets: nothing used
/// once it has reset since it was read.
fn used_now(window: &Window, now: DateTime<Utc>) -> (f64, Option<DateTime<Utc>>) {
    match window.resets_at {
        Some(at) if at <= now => (0.0, None),
        resets => ((window.used_percent * 10.0).round() / 10.0, resets),
    }
}

/// Each window of each of the person's plans: how full it is now, and when
/// it resets. Two plans of a kind are told apart by "(2)".
fn plans(usage: &UsageView, now: DateTime<Utc>) -> Frame {
    let windows: Vec<(PlanKind, &Window)> = usage
        .readings
        .iter()
        .flat_map(|reading| reading.windows.iter().map(move |w| (reading.kind, w)))
        .collect();
    let labels = windows
        .iter()
        .fold(Vec::<String>::new(), |mut taken, (kind, window)| {
            let label = format!("{} · {}", plan_name(*kind), window_label(window.minutes));
            taken.push(free_name(&label, &taken));
            taken
        });
    Stream::Plans.frame(windows.iter().zip(labels).map(|((_, window), label)| {
        let (used, resets) = used_now(window, now);
        vec![
            json!(label),
            json!(window_label(window.minutes)),
            json!(used),
            json!(100),
            resets.map_or(Value::Null, stamp),
            json!(fullness(used)),
        ]
    }))
}

/// The name agent `id` goes by, as Desk shows it.
fn agent_name(state: &GatewayState, id: &str) -> String {
    state.registry.get(id).map_or_else(
        || workforce_desk::crew::shown_name(id, None, false),
        |service| crate::desk_crew::name_of(&service),
    )
}

/// Whose pipeline it is, in plain words, an agent's by `named`.
fn whose(scope: &Scope, named: impl Fn(&str) -> String) -> String {
    match scope {
        Scope::User(_) => "Yours".into(),
        Scope::Global => "Everyone's".into(),
        Scope::Agent(agent) => format!("{}'s", named(agent)),
    }
}

/// Each pipeline the person may read: how many of its items are still
/// moving through its lanes and how many reached its end or left it.
fn pipelines(found: &[Readable], named: impl Fn(&str) -> String) -> Frame {
    Stream::Pipelines.frame(found.iter().map(|pipeline| {
        let ends = pipeline.def.ends();
        let (moving, finished) =
            pipeline
                .counts
                .columns
                .iter()
                .fold((0, 0), |(moving, finished), (column, n)| {
                    match pipeline.def.is_lane(column) && !ends.contains(&column.as_str()) {
                        true => (moving + n, finished),
                        false => (moving, finished + n),
                    }
                });
        vec![
            json!(pipeline.def.name),
            json!(whose(&pipeline.scope, &named)),
            json!(moving),
            json!(finished),
            json!(pipeline.counts.items),
            json!(pipeline.counts.last_moved_at),
        ]
    }))
}

/// What the person's shown calendars hold, in time order: a timed event's
/// instants, an all-day one's dates at midnight UTC, so they never shift
/// with the zone they're drawn in.
fn agenda(read: &Agenda) -> Frame {
    Stream::Agenda.frame(read.read.occurrences.iter().map(|o| {
        let calendar = read.calendars.iter().find(|c| c.id == o.calendar);
        let (start, end, all_day) = match &o.when {
            When::Timed { start, end, .. } => (stamp(*start), stamp(*end), false),
            When::AllDay { date, until } => {
                (json!(date.to_string()), json!(until.to_string()), true)
            }
        };
        vec![
            start,
            end,
            json!(all_day),
            json!(o.title),
            calendar.map_or(Value::Null, |c| json!(c.name)),
            calendar.map_or(Value::Null, |c| json!(c.colour)),
            match o.location.is_empty() {
                true => Value::Null,
                false => json!(o.location),
            },
        ]
    }))
}

/// Where a party's row opens on Desk: its session, or its agent's
/// conversation.
fn party_link(kind: PartyKind, id: &str) -> Option<String> {
    match kind {
        PartyKind::Session => Some(format!("desk://session/{id}")),
        PartyKind::Agent | PartyKind::Manager => Some(format!("desk://agent/{id}")),
        PartyKind::You | PartyKind::Desk => None,
    }
}

/// Each stretch of each lane but an agent's turn's, which is that agent's
/// work: whether it is working, waiting on the person, running in the
/// background or done, and where its lane opens.
fn timeline(lanes: &[Lane]) -> Frame {
    let shown = lanes.iter().filter(|lane| !lane.who.is_agent_turn());
    Stream::Timeline.frame(shown.flat_map(|lane| {
        let key = match lane.who.kind {
            PartyKind::Session => format!("session:{}", lane.who.id),
            _ => format!("agent:{}", lane.who.id),
        };
        let link = party_link(lane.who.kind, &lane.who.id);
        lane.spans.iter().map(move |span| {
            let (state, tone) = match (span.kind, span.to) {
                (SpanKind::Working, None) => ("Working", "accent"),
                (SpanKind::Working, Some(_)) => ("Done", "good"),
                (SpanKind::Waiting, _) => ("Waiting on you", "warn"),
                (SpanKind::Background, _) => ("Background work", "default"),
            };
            vec![
                json!(key),
                json!(lane.who.name),
                json!(state),
                json!(tone),
                stamp(span.from),
                span.to.map_or(Value::Null, stamp),
                link.as_ref().map_or(Value::Null, |l| json!(l)),
            ]
        })
    }))
}

/// Who an entry is about, as Desk's Activity leads with them: whoever acted
/// when it was the boss, the person or Desk itself, or nobody else is
/// named; else who it is about.
fn lead(event: &Event) -> &Party {
    match (&event.actor.kind, &event.subject) {
        (PartyKind::Manager | PartyKind::You | PartyKind::Desk, _) | (_, None) => &event.actor,
        (_, Some(subject)) => subject,
    }
}

/// An entry's dot, as Desk's Activity colours it.
fn event_tone(event: &Event) -> &'static str {
    use crew::Kind::{
        Answered, Approved, Continued, Delivered, Denied, Failed, Finished, Interrupted, Limit,
        NeedsYou, Paused, Question, Quiet, Replied, Stopped,
    };
    match (&event.actor.kind, event.kind) {
        (PartyKind::Manager, _) => "accent",
        (PartyKind::You, _) => "default",
        (_, Paused | NeedsYou | Question) => "warn",
        (_, Delivered) if event.approval_id.is_some() => "warn",
        (_, Delivered | Quiet | Stopped | Interrupted) => "default",
        (_, Continued) => "accent",
        (_, Finished | Answered | Approved | Replied) => "good",
        (_, Failed | Limit | Denied) => "bad",
        _ => "accent",
    }
}

/// Where an entry opens: the room message it's about, else the ticket, else
/// whoever it leads with, else whoever it's about.
fn event_link(event: &Event) -> Option<String> {
    let message = match (&event.place, event.message) {
        (Some(Place::Room { room, .. }), Some(message)) => {
            Some(format!("desk://room/{room}/msg/{message}"))
        }
        _ => None,
    };
    message
        .or_else(|| event.ticket.map(|ticket| format!("desk://ticket/{ticket}")))
        .or_else(|| {
            std::iter::once(lead(event))
                .chain(&event.subject)
                .find_map(|party| party_link(party.kind, &party.id))
        })
}

/// An entry's text as Desk's Activity says it: with whom it's about after
/// it when it leads with someone else and doesn't name them.
fn event_text(event: &Event) -> String {
    let text = event.text.trim();
    match &event.subject {
        Some(other) if other.id != lead(event).id && !text.contains(other.name.as_str()) => {
            format!("{text} · {}", other.name)
        }
        _ => text.to_string(),
    }
}

/// What happened, newest first and each entry once, with the filter it
/// shows under.
fn activity(events: impl Iterator<Item = Event>) -> Frame {
    let mut events: Vec<Event> = events.collect();
    events.sort_by(|a, b| b.at.cmp(&a.at).then_with(|| b.id.cmp(&a.id)));
    events.dedup_by(|a, b| a.id == b.id);
    Stream::Activity.frame(events.iter().map(|event| {
        let party = lead(event);
        let filter = match (&event.actor.kind, event.kind) {
            (_, crew::Kind::NeedsYou | crew::Kind::Question) => Some(NEEDS_YOU),
            (PartyKind::Manager, _) => Some(BOSS),
            _ => None,
        };
        vec![
            stamp(event.at),
            json!(match party.kind {
                PartyKind::You => "You",
                _ => party.name.as_str(),
            }),
            json!(event_text(event)),
            event.reason.as_ref().map_or(Value::Null, |r| json!(r)),
            json!(event.kind.as_str()),
            json!(event_tone(event)),
            filter.map_or(Value::Null, |f| json!(f)),
            event_link(event).map_or(Value::Null, |l| json!(l)),
        ]
    }))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use chrono::{TimeDelta, TimeZone};
    use serde_json::Value;

    use super::*;

    fn at(minute: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 23, 9, minute, 0).unwrap()
    }

    fn column(frame: &Frame, key: &str) -> Vec<Value> {
        let i = frame.columns.iter().position(|c| c.key == key).unwrap();
        frame.rows.iter().map(|row| row[i].clone()).collect()
    }

    fn work(json: Value) -> Work {
        serde_json::from_value(json).unwrap()
    }

    #[test]
    fn what_runs_says_who_what_and_whether_it_waits_on_its_own_work() {
        let since = at(5).to_rfc3339();
        let base = json!({
            "who": { "kind": "session", "id": "s1", "name": "Fix the login loop", "engine": "claude" },
            "what": "Working on it",
            "place": { "kind": "session" },
            "since": since,
            "heardAt": since,
            "endedAt": null,
            "outcome": null,
            "background": null,
            "gist": { "purpose": null, "now": "Running the tests", "at": since },
        });
        let mut waiting = base.clone();
        waiting["who"]["name"] = json!("Release notes");
        waiting["gist"] = Value::Null;
        waiting["background"] = json!({ "count": 2, "since": since });
        let frame = sessions(&[work(base), work(waiting)]);
        assert_eq!(
            column(&frame, "name"),
            [json!("Fix the login loop"), json!("Release notes")]
        );
        assert_eq!(
            column(&frame, "doing"),
            [json!("Running the tests"), json!("Working on it")]
        );
        assert_eq!(
            column(&frame, "state"),
            [json!("Working"), json!("Waiting on 2 background tasks")]
        );
        assert_eq!(column(&frame, "tone"), [json!("accent"), json!("warn")]);
        assert_eq!(column(&frame, "since")[0], json!("2026-12-23T09:05:00Z"));
        assert_eq!(frame.nulled, 0);
    }

    #[test]
    fn what_waits_says_who_asks_what() {
        let need: Need = serde_json::from_value(json!({
            "id": "n1",
            "kind": "approval",
            "who": { "kind": "agent", "id": "atlas", "name": "Atlas", "engine": null },
            "ask": "Run the migration on staging?",
            "why": "It changes the orders table.",
            "options": null,
            "since": at(1).to_rfc3339(),
            "place": { "kind": "dm" },
            "answer": { "kind": "terminal" },
        }))
        .unwrap();
        let frame = needs(&[need]);
        assert_eq!(
            frame.rows,
            [vec![
                json!("Atlas"),
                json!("Approval"),
                json!("Run the migration on staging?"),
                json!("It changes the orders table."),
                json!("2026-12-23T09:01:00Z"),
            ]]
        );
    }

    #[test]
    fn the_agenda_gives_each_event_its_calendar_and_whole_days_as_dates() {
        use crate::calendars::combined::Combined;
        use crate::calendars::recur::Occurrence;
        use crate::calendars::{Calendar, Source};
        use chrono::NaiveDate;
        use uuid::Uuid;

        let calendar = Calendar {
            id: Uuid::new_v4(),
            owner: "person-1".into(),
            source: Source::Desk,
            name: "Personal".into(),
            colour: 3,
            shown: true,
            writable: true,
            agent: "desk".into(),
            position: 0,
            created_at: at(0),
            updated_at: at(0),
        };
        let event = |title: &str, when: When, calendar: Uuid, location: &str| Occurrence {
            key: title.into(),
            calendar,
            id: title.into(),
            occurrence: None,
            series: None,
            title: title.into(),
            when,
            location: location.into(),
            notes: String::new(),
            busy: true,
            recurring: false,
            attendees: Vec::new(),
            link: None,
            editable: true,
            revision: Some(1),
            uid: None,
            organizer: None,
            also: None,
            elsewhere: Vec::new(),
        };
        let day = |d| NaiveDate::from_ymd_opt(2026, 12, d).unwrap();
        let read = Agenda {
            calendars: vec![calendar.clone()],
            read: Combined {
                occurrences: vec![
                    event(
                        "Christmas Eve",
                        When::AllDay {
                            date: day(24),
                            until: day(25),
                        },
                        calendar.id,
                        "",
                    ),
                    event(
                        "Dentist",
                        When::Timed {
                            start: at(30),
                            end: at(50),
                            zone: None,
                        },
                        calendar.id,
                        "High Street",
                    ),
                    event(
                        "Elsewhere",
                        When::Timed {
                            start: at(55),
                            end: at(59),
                            zone: None,
                        },
                        Uuid::new_v4(),
                        "",
                    ),
                ],
                problems: Vec::new(),
                cut: false,
            },
        };
        let frame = agenda(&read);
        assert_eq!(
            frame.rows,
            [
                vec![
                    json!("2026-12-24T00:00:00Z"),
                    json!("2026-12-25T00:00:00Z"),
                    json!(true),
                    json!("Christmas Eve"),
                    json!("Personal"),
                    json!(3),
                    Value::Null,
                ],
                vec![
                    json!("2026-12-23T09:30:00Z"),
                    json!("2026-12-23T09:50:00Z"),
                    json!(false),
                    json!("Dentist"),
                    json!("Personal"),
                    json!(3),
                    json!("High Street"),
                ],
                vec![
                    json!("2026-12-23T09:55:00Z"),
                    json!("2026-12-23T09:59:00Z"),
                    json!(false),
                    json!("Elsewhere"),
                    Value::Null,
                    Value::Null,
                    Value::Null,
                ],
            ]
        );
        assert_eq!(frame.nulled, 0);
    }

    #[test]
    fn windows_are_named_as_the_floor_names_them() {
        assert_eq!(window_label(300), "5-hour window");
        assert_eq!(window_label(10_080), "Weekly");
        assert_eq!(window_label(2880), "2-day");
        assert_eq!(window_label(180), "3-hour");
        assert_eq!(window_label(45), "45-minute");
    }

    #[test]
    fn a_window_that_reset_since_it_was_read_is_empty() {
        let window = |used_percent, resets_at| Window {
            used_percent,
            resets_at,
            minutes: 300,
        };
        assert_eq!(
            used_now(&window(42.36, Some(at(30))), at(10)),
            (42.4, Some(at(30)))
        );
        assert_eq!(used_now(&window(97.0, Some(at(5))), at(10)), (0.0, None));
        assert_eq!(used_now(&window(12.0, None), at(10)), (12.0, None));
        assert_eq!(
            [10.0, 60.0, 89.9, 90.0].map(fullness),
            ["good", "warn", "warn", "bad"]
        );
    }

    #[test]
    fn a_pipeline_counts_what_moves_and_what_finished() {
        let def: crate::pipeline::PipelineDefinition = serde_json::from_value(json!({
            "name": "Releases",
            "collection": "releases",
            "lanes": [{ "id": "build", "label": "Build" }, { "id": "ship", "label": "Ship" }, { "id": "live", "label": "Live" }],
            "exits": [{ "id": "dropped", "label": "Dropped" }],
            "events": {},
        }))
        .unwrap();
        let counts = crate::pipeline::Counts {
            items: 9,
            columns: BTreeMap::from([
                ("build".to_string(), 3),
                ("ship".to_string(), 2),
                ("live".to_string(), 3),
                ("dropped".to_string(), 1),
            ]),
            unplaced: 0,
            last_moved_at: Some((at(0) + TimeDelta::minutes(7)).to_rfc3339()),
        };
        let readable = |scope| Readable {
            scope,
            id: "releases".into(),
            def: def.clone(),
            version: 1,
            counts: counts.clone(),
        };
        let frame = pipelines(
            &[
                readable(Scope::Global),
                readable(Scope::Agent("atlas".into())),
                readable(Scope::User("person-1".into())),
            ],
            |agent| format!("{agent} (named)"),
        );
        assert_eq!(
            frame.rows[0],
            [
                json!("Releases"),
                json!("Everyone's"),
                json!(5),
                json!(4),
                json!(9),
                json!("2026-12-23T09:07:00Z"),
            ]
        );
        assert_eq!(
            column(&frame, "place"),
            [
                json!("Everyone's"),
                json!("atlas (named)'s"),
                json!("Yours")
            ]
        );
    }

    #[test]
    fn a_lane_gives_each_stretch_its_state_and_opens_where_it_ran() {
        let lanes: Vec<Lane> = serde_json::from_value(json!([
            {
                "who": { "kind": "session", "id": "5b0e6a4c-0000-4000-8000-000000000001", "name": "Fix the login", "engine": "claude" },
                "spans": [
                    { "kind": "working", "from": at(0).to_rfc3339(), "to": at(10).to_rfc3339() },
                    { "kind": "waiting", "from": at(10).to_rfc3339(), "to": at(20).to_rfc3339() },
                    { "kind": "working", "from": at(20).to_rfc3339(), "to": null },
                ],
            },
            {
                "who": { "kind": "agent", "id": "atlas", "name": "Atlas", "engine": null },
                "spans": [{ "kind": "background", "from": at(5).to_rfc3339(), "to": null }],
            },
            {
                "who": { "kind": "session", "id": "5b0e6a4c-0000-4000-8000-000000000002", "name": "at-dm-d4774cbb6c89-2e", "engine": "claude" },
                "spans": [{ "kind": "working", "from": at(6).to_rfc3339(), "to": null }],
            },
        ]))
        .unwrap();
        let frame = timeline(&lanes);
        assert_eq!(
            column(&frame, "state"),
            [
                json!("Done"),
                json!("Waiting on you"),
                json!("Working"),
                json!("Background work")
            ]
        );
        assert_eq!(
            column(&frame, "tone"),
            [
                json!("good"),
                json!("warn"),
                json!("accent"),
                json!("default")
            ]
        );
        assert_eq!(
            column(&frame, "lane"),
            [
                json!("session:5b0e6a4c-0000-4000-8000-000000000001"),
                json!("session:5b0e6a4c-0000-4000-8000-000000000001"),
                json!("session:5b0e6a4c-0000-4000-8000-000000000001"),
                json!("agent:atlas")
            ]
        );
        assert_eq!(column(&frame, "to")[2], Value::Null);
        assert_eq!(column(&frame, "from")[1], json!("2026-12-23T09:10:00Z"));
        assert_eq!(
            column(&frame, "link")[0],
            json!("desk://session/5b0e6a4c-0000-4000-8000-000000000001")
        );
        assert_eq!(column(&frame, "link")[3], json!("desk://agent/atlas"));
        assert_eq!(column(&frame, "who")[3], json!("Atlas"));
        assert_eq!(frame.nulled, 0);
    }

    fn event(id: &str, minute: u32, kind: &str, actor: Value, subject: Value) -> Event {
        serde_json::from_value(json!({
            "id": id,
            "at": at(minute).to_rfc3339(),
            "kind": kind,
            "actor": actor,
            "subject": subject,
            "text": format!(" {kind} "),
        }))
        .unwrap()
    }

    #[test]
    fn what_happened_leads_with_whom_desk_does_newest_first_and_each_once() {
        let atlas = json!({ "kind": "agent", "id": "atlas", "name": "Atlas" });
        let boss = json!({ "kind": "manager", "id": "desk-boss", "name": "Desk" });
        let session = json!({ "kind": "session", "id": "s1", "name": "Fix the login" });
        let you = json!({ "kind": "you", "id": "you", "name": "Ann" });
        let mut asked = event("e1", 1, "needs_you", atlas.clone(), atlas.clone());
        asked.approval_id = Some("a1".into());
        let mut allowed = event("e2", 2, "approved", boss.clone(), atlas.clone());
        allowed.reason = Some("It only reads.".into());
        let room = uuid::Uuid::from_u128(7);
        let message = uuid::Uuid::from_u128(8);
        let mut replied = event("e3", 3, "replied", atlas.clone(), session.clone());
        replied.place = Some(Place::Room { room, thread: None });
        replied.message = Some(message);
        let ticket = uuid::Uuid::from_u128(9);
        let ticketed =
            event("e4", 4, "assigned", you.clone(), session.clone()).about_ticket(ticket, None);
        let failed = event("e5", 5, "failed", session.clone(), Value::Null);
        let delivered = event("e6", 6, "delivered", atlas.clone(), session.clone());
        let summary = event(
            "e7",
            7,
            "summary",
            json!({ "kind": "desk", "id": "desk", "name": "Desk" }),
            Value::Null,
        );
        let frame = activity(
            [
                asked.clone(),
                allowed.clone(),
                replied,
                ticketed,
                failed,
                delivered,
                summary,
                asked,
                allowed,
            ]
            .into_iter(),
        );
        assert_eq!(
            column(&frame, "kind"),
            [
                json!("summary"),
                json!("delivered"),
                json!("failed"),
                json!("assigned"),
                json!("replied"),
                json!("approved"),
                json!("needs_you")
            ]
        );
        assert_eq!(
            column(&frame, "who"),
            [
                json!("Desk"),
                json!("Fix the login"),
                json!("Fix the login"),
                json!("You"),
                json!("Fix the login"),
                json!("Desk"),
                json!("Atlas")
            ]
        );
        assert_eq!(
            column(&frame, "tone"),
            [
                json!("accent"),
                json!("default"),
                json!("bad"),
                json!("default"),
                json!("good"),
                json!("accent"),
                json!("warn")
            ]
        );
        assert_eq!(
            column(&frame, "filter"),
            [
                Value::Null,
                Value::Null,
                Value::Null,
                Value::Null,
                Value::Null,
                json!(BOSS),
                json!(NEEDS_YOU)
            ]
        );
        assert_eq!(
            column(&frame, "link"),
            [
                Value::Null,
                json!("desk://session/s1"),
                json!("desk://session/s1"),
                json!(format!("desk://ticket/{ticket}")),
                json!(format!("desk://room/{room}/msg/{message}")),
                json!("desk://agent/desk-boss"),
                json!("desk://agent/atlas")
            ]
        );
        assert_eq!(
            column(&frame, "text"),
            [
                json!("summary"),
                json!("delivered"),
                json!("failed"),
                json!("assigned · Fix the login"),
                json!("replied"),
                json!("approved · Atlas"),
                json!("needs_you")
            ]
        );
        assert_eq!(column(&frame, "reason")[5], json!("It only reads."));
        assert_eq!(column(&frame, "at")[0], json!("2026-12-23T09:07:00Z"));
    }

    #[test]
    fn what_the_person_did_opens_whom_it_was_about() {
        let you = json!({ "kind": "you", "id": "you", "name": "Ann" });
        let session = json!({ "kind": "session", "id": "s1", "name": "Fix the login" });
        let mut stopped = event("e1", 1, "stopped", you, session);
        stopped.text = "You stopped Fix the login".into();
        let frame = activity([stopped].into_iter());
        assert_eq!(column(&frame, "who"), [json!("You")]);
        assert_eq!(column(&frame, "text"), [json!("You stopped Fix the login")]);
        assert_eq!(column(&frame, "link"), [json!("desk://session/s1")]);
    }

    #[test]
    fn a_delivery_waiting_on_an_approval_waits_on_the_person() {
        let atlas = json!({ "kind": "agent", "id": "atlas", "name": "Atlas" });
        let mut held = event("e1", 1, "delivered", atlas.clone(), atlas.clone());
        held.approval_id = Some("a1".into());
        let frame = activity(
            [
                held,
                event("e2", 2, "paused", atlas.clone(), atlas.clone()),
                event("e3", 3, "continued", atlas.clone(), atlas.clone()),
                event("e4", 4, "started", atlas.clone(), atlas),
            ]
            .into_iter(),
        );
        assert_eq!(
            column(&frame, "tone"),
            [
                json!("accent"),
                json!("accent"),
                json!("warn"),
                json!("warn")
            ]
        );
    }
}
