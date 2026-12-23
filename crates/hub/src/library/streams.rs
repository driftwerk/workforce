//! The built-in feeds' data, read from the hub's own floor, plans and
//! pipelines as the person on Desk reads them there, and shaped as frames.

use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use workforce_common::usage::{PlanKind, Window};
use workforce_desk::floor::{Need, NeedKind, Work};

use super::builtin::{Stream, Streams};
use super::{free_name, Frame};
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
        }
    }
}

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
}
