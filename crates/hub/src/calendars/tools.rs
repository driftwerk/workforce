//! `calendar.*`: an agent reads the person's calendars together, finds
//! free time with them and their teammates, connects calendars, and makes,
//! changes and removes events. Every call is the turn's person's, about
//! their own calendars; a change to a calendar outside Desk waits for them.

use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use chrono::{NaiveDate, NaiveTime};
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;
use workforce_agent::tools::view::{ApprovalView, FieldKind, FieldSpec, Undo, ViewSpec};
use workforce_agent::tools::{Reach, Tool, ToolResult};

use super::free::{Slot, Wanted};
use super::ops::{self, reference, Adding, Edit, Fields, Parts, Removal, Scope, Teammates};
use super::recur::Occurrence;
use super::sources::READ_FOR;
use super::when::{hub_zone, instant, When, Window, Zone};
use super::{Calendar, Change, Source};

const OPS: [Op; 10] = [
    Op::List,
    Op::Events,
    Op::FreeTime,
    Op::Show,
    Op::Connect,
    Op::Change,
    Op::SaveView,
    Op::Create,
    Op::Update,
    Op::Delete,
];

const MAX_LISTED: usize = 300;
/// The most days one free-time card shows.
const MAX_SHOWN_DAYS: usize = 7;
/// What a desk calendar answers an invitation.
pub(super) const DESK_INVITES: &str = "A Desk calendar can't send invitations; put the event on \
a Google calendar to invite people.";
const HOLD_GUESTS: &str = "A hold has no guests; leave out `invite`.";
const NO_PERSON: &str =
    "Calendars are a person's: use them in a conversation with the person they're for.";
const UNAVAILABLE: &str = "This hub keeps no calendars right now.";
const OUTSIDE: &str = "It changes a calendar outside Desk, which other people may see.";
const REMOVING: &str =
    "Removing a calendar takes it off Desk, with every event of a Desk calendar.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Op {
    List,
    Events,
    FreeTime,
    Show,
    Connect,
    Change,
    SaveView,
    Create,
    Update,
    Delete,
}

impl Op {
    pub(super) const fn name(self) -> &'static str {
        match self {
            Self::List => "calendar.list",
            Self::Events => "calendar.events",
            Self::FreeTime => "calendar.free_time",
            Self::Show => "calendar.show",
            Self::Connect => "calendar.connect",
            Self::Change => "calendar.change",
            Self::SaveView => "calendar.save_view",
            Self::Create => "calendar.create_event",
            Self::Update => "calendar.update_event",
            Self::Delete => "calendar.delete_event",
        }
    }

    const fn reads(self) -> bool {
        matches!(
            self,
            Self::List | Self::Events | Self::FreeTime | Self::Show
        )
    }
}

/// The kind a reference claims, and the calendar's id.
fn referred(text: &str) -> Result<(Option<&str>, Uuid), String> {
    let (kind, id) = text
        .split_once(':')
        .map_or((None, text), |(k, id)| (Some(k), id));
    id.trim()
        .parse()
        .map(|id| (kind, id))
        .map_err(|_| format!("\"{text}\" isn't a calendar; calendar.list gives each one's `ref`."))
}

/// Whether a call writes to `calendar` without waiting for the person:
/// only when its reference says it is a Desk calendar.
fn of_desk(input: &Value) -> bool {
    input
        .get("calendar")
        .and_then(Value::as_str)
        .and_then(|r| referred(r).ok())
        .is_some_and(|(kind, _)| kind == Some("desk"))
}

pub struct CalendarTool {
    op: Op,
    agent: String,
    parts: Option<Parts>,
}

impl CalendarTool {
    pub fn all(agent: &str, parts: Option<Parts>) -> Vec<Self> {
        OPS.into_iter()
            .map(|op| Self::of(op, agent, parts.clone()))
            .collect()
    }

    /// The tool doing `op` for `agent`, on `parts`.
    pub(super) fn of(op: Op, agent: &str, parts: Option<Parts>) -> Self {
        Self {
            op,
            agent: agent.to_string(),
            parts,
        }
    }

    fn parts(&self) -> Result<Parts, String> {
        self.parts
            .clone()
            .or_else(Parts::of_hub)
            .ok_or_else(|| UNAVAILABLE.to_string())
    }
}

/// Registers `calendar.*` for `service`, on every hub.
pub fn register(service: &crate::serve::AgentService) {
    for tool in CalendarTool::all(service.agent_id.as_str(), None) {
        if !service.tools.has(tool.op.name()) {
            service.tools.register(Arc::new(tool));
        }
    }
}

const LIST: &str = "The person's calendars in Desk: each one's `ref` (what the other calendar \
tools take), name, where it comes from (Desk, a Google account, a subscribed link, this Mac, \
iCloud), whether it's shown and can be written to, and their saved views. `google: true` also \
lists the Google accounts they connected and each account's calendars; `mac: true` the calendars \
of the Mac Desk runs on (whatever accounts the Mac keeps: iCloud, Google, Exchange, subscribed); \
`icloud: true` the calendars of each Apple ID they connected. Each marks those already added.";

const EVENTS: &str = "What the person's calendars show between `from` and `to` (at most 92 days; \
dates or times like 2026-12-24T14:00, read in `zone`, an IANA name such as Europe/London, else \
the hub's). Every shown calendar, or those `calendars` names (refs) or the saved `view`. Repeating \
events come as their occurrences. A calendar that can't be read is said in `problems`.";

const FREE_TIME: &str = "Times when the person is free for `minutes` (default 60) between `from` \
and `to`, within working hours (`day_start`/`day_end`, default 09:00-17:00, in `zone`), weekdays \
unless `weekends`. Busy events on their shown calendars (or `calendars`) count. Add teammates by \
email in `people` and their Google free/busy counts too, read through the Google account \
`account` (default when left out); only when each slot is free for everyone is it given.";

const SHOW: &str = "Show free time right here in the conversation, live: this gives the line to \
put in your reply, on a line of its own and exactly as it is, and Desk draws a day strip there of \
the person's calendars and their teammates' busy times, with the times free for everyone to pick \
from. Takes what calendar.free_time takes, for at most 7 days, plus `calendar` (the ref a hold or \
invite goes on; else the person picks) and `title` (what a hold or invite is called). Its Hold and \
Send invite ask the person first, as other changes to their calendars do. Where the conversation \
isn't in Desk, the line is the free times in words.";

const CONNECT: &str = "Add a calendar to the person's Desk: `{desk: {name, colour}}` makes a new \
calendar kept in Desk; `{google: {account, calendar, name?, colour?}}` adds one of a connected \
Google account's calendars (with no `calendar`, it lists that account's calendars; connecting one \
already added moves it to this agent); `{ics: {url, name, every_secs?}}` subscribes to a calendar \
link (webcal, https), checked every 900, 3600 (default) or 86400 seconds; `{mac: {calendar, name?, \
colour?}}` adds a calendar of the Mac Desk runs on (calendar.list with mac: true shows them); \
`{icloud: {calendar, account?, name?, colour?}}` adds an iCloud calendar of one of their Apple IDs \
(`account`, when they connected several), once they connected iCloud in Desk (Calendars › Add a calendar › iCloud by password: never ask for the \
password in chat). Colours are 1 to 8.";

const CHANGE: &str = "Rename a calendar, give it another colour (1 to 8), show or hide it, or \
`remove: true` to take it off Desk (a Desk calendar's events go with it; a connected calendar's \
stay where they are).";

const SAVE_VIEW: &str = "Keep a named view of some of the person's calendars (their refs), shown \
together in Desk. Pass `id` to change one (only what's given changes), and `remove: true` to remove it.";

const CREATE: &str = "Put an event on one of the person's calendars. `when` is {start, end, \
zone?} with times (like 2026-12-24T14:00, read in `zone`, else the hub's), or {date, until} for \
whole days (until is the day after the last). `hold: true` keeps the time as busy, titled \
\"… (hold)\", with no guests. A Desk calendar can repeat it (`rrule`, like FREQ=WEEKLY;BYDAY=MO) \
and saves it at once; on a Google, Mac or iCloud calendar it waits for the person's go-ahead, and \
on Google `invite` sends \
invitations to those emails.";

const UPDATE: &str = "Change an event: give only what changes. For a repeating Desk event, \
`occurrence` (its start as calendar.events gives it) with `scope` this, following or all; \
`revision` stops it when the event changed meanwhile. On Google, `event` is the occurrence's id \
to change that one, or `series` with `scope: all` to change every occurrence. On a Mac or iCloud \
calendar, `event` with `occurrence` and `scope` as for Desk. Outside Desk it waits for the \
person's go-ahead.";

const DELETE: &str = "Remove an event. For a repeating Desk, Mac or iCloud event, `occurrence` \
with `scope` this, following or all; `revision` stops it when a Desk event changed meanwhile. On \
Google, `event` is the occurrence's id to remove that one, or `series` with `scope: all` to remove \
every occurrence. Outside Desk it waits for the person's go-ahead.";

const GOOGLE_FOLLOWING: &str = "On Google, change one occurrence (`event`, scope this) or every \
occurrence (`series`, scope all); \"this and following\" is for Desk calendars.";

const EVENT_VIEW: ViewSpec = ViewSpec {
    one: "add an event",
    many: "add {n} events",
    service: "your calendar",
    connection: &["/calendar"],
    fields: &[
        FieldSpec::new("Event", FieldKind::Text, &["/title"]),
        FieldSpec::new("Starts", FieldKind::Date, &["/when/start", "/when/date"]),
        FieldSpec::new("Ends", FieldKind::Date, &["/when/end", "/when/until"]),
        FieldSpec::new("Invites", FieldKind::Mono, &["/invite"]),
    ],
    undo: Undo::Undoable,
};

const UPDATE_VIEW: ViewSpec = ViewSpec {
    one: "change an event",
    many: "change {n} events",
    fields: &[
        FieldSpec::new("Event", FieldKind::Ref, &["/event"]),
        FieldSpec::new("Series", FieldKind::Ref, &["/series"]),
        FieldSpec::new("Which", FieldKind::Text, &["/scope"]),
        FieldSpec::new("Title", FieldKind::Text, &["/title"]),
        FieldSpec::new("Starts", FieldKind::Date, &["/when/start", "/when/date"]),
        FieldSpec::new("Ends", FieldKind::Date, &["/when/end", "/when/until"]),
        FieldSpec::new("Invites", FieldKind::Mono, &["/invite"]),
    ],
    ..EVENT_VIEW
};

const DELETE_VIEW: ViewSpec = ViewSpec {
    one: "remove an event",
    many: "remove {n} events",
    fields: &[
        FieldSpec::new("Event", FieldKind::Ref, &["/event"]),
        FieldSpec::new("Series", FieldKind::Ref, &["/series"]),
        FieldSpec::new("Which", FieldKind::Text, &["/scope"]),
    ],
    undo: Undo::Delete,
    ..EVENT_VIEW
};

const REMOVE_VIEW: ViewSpec = ViewSpec {
    one: "remove a calendar from Desk",
    many: "remove {n} calendars from Desk",
    service: "Desk",
    connection: &[],
    fields: &[FieldSpec::new("Calendar", FieldKind::Ref, &["/calendar"])],
    undo: Undo::Delete,
};

#[derive(Debug, Deserialize)]
struct ListInput {
    #[serde(default)]
    google: bool,
    #[serde(default)]
    mac: bool,
    #[serde(default)]
    icloud: bool,
}

#[derive(Debug, Deserialize)]
struct WindowInput {
    from: String,
    to: String,
    zone: Option<Zone>,
    calendars: Option<Vec<String>>,
    view: Option<Uuid>,
}

#[derive(Debug, Deserialize)]
struct FreeInput {
    #[serde(flatten)]
    window: WindowInput,
    minutes: Option<i64>,
    day_start: Option<NaiveTime>,
    day_end: Option<NaiveTime>,
    #[serde(default)]
    weekends: bool,
    #[serde(default)]
    people: Vec<String>,
    account: Option<String>,
}

impl FreeInput {
    fn wanted(&self) -> Wanted {
        let base = Wanted::default();
        Wanted {
            minutes: self.minutes.unwrap_or(base.minutes),
            day_start: self.day_start.unwrap_or(base.day_start),
            day_end: self.day_end.unwrap_or(base.day_end),
            weekends: self.weekends,
        }
    }

    fn teammates(&self) -> Teammates {
        Teammates {
            people: self.people.clone(),
            account: self.account.clone(),
        }
    }
}

#[derive(Debug, Deserialize)]
struct ShowInput {
    #[serde(flatten)]
    free: FreeInput,
    calendar: Option<String>,
    title: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ChangeInput {
    calendar: String,
    #[serde(flatten)]
    change: Change,
    #[serde(default)]
    remove: bool,
}

#[derive(Debug, Deserialize)]
struct ViewInput {
    id: Option<Uuid>,
    name: Option<String>,
    calendars: Option<Vec<String>>,
    #[serde(default)]
    remove: bool,
}

#[derive(Debug, Deserialize)]
struct EventInput {
    calendar: String,
    event: Option<String>,
    series: Option<String>,
    #[serde(flatten)]
    edit: Edit,
    #[serde(default)]
    invite: Vec<String>,
    #[serde(default)]
    hold: bool,
}

fn input<T: serde::de::DeserializeOwned>(value: &Value) -> Result<T, String> {
    serde_json::from_value(value.clone()).map_err(|e| format!("Those arguments don't fit: {e}."))
}

fn ids(refs: &[String]) -> Result<Vec<Uuid>, String> {
    refs.iter().map(|r| referred(r).map(|(_, id)| id)).collect()
}

fn window(given: &WindowInput) -> Result<Window, String> {
    let zone = given.zone.unwrap_or_else(hub_zone);
    Window::new(instant(&given.from, zone)?, instant(&given.to, zone)?, zone)
}

/// `given` with its `when`'s times read in its zone (else the hub's), and
/// that zone kept so a repeat holds its local time.
fn with_instants(given: &Value) -> Result<Value, String> {
    let mut given = given.clone();
    if let Some(when) = given
        .get_mut("when")
        .and_then(Value::as_object_mut)
        .filter(|w| w.contains_key("start"))
    {
        let zone = match when.get("zone").and_then(Value::as_str) {
            Some(name) => name.parse::<Zone>()?,
            None => hub_zone(),
        };
        for key in ["start", "end"] {
            if let Some(text) = when.get(key).and_then(Value::as_str) {
                let at = instant(text, zone)?;
                when.insert(key.into(), json!(at.to_rfc3339()));
            }
        }
        when.insert("zone".into(), json!(zone.name()));
    }
    Ok(given)
}

/// `fields` as a hold: busy, titled as one.
fn hold(fields: Fields) -> Fields {
    let title = fields
        .title
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map_or_else(|| "Hold".to_string(), |t| format!("{t} (hold)"));
    Fields {
        title: Some(title),
        busy: Some(true),
        ..fields
    }
}

/// `fields`, made a hold when `hold`: a hold has no guests.
pub(super) fn held_fields(fields: Fields, hold: bool, invite: &[String]) -> Result<Fields, String> {
    match (hold, invite.is_empty()) {
        (false, _) => Ok(fields),
        (true, true) => Ok(self::hold(fields)),
        (true, false) => Err(HOLD_GUESTS.into()),
    }
}

/// `ask` as the hold it asks for: busy, titled as a hold, with no guests.
fn held(ask: EventInput, op: Op) -> Result<EventInput, String> {
    match (ask.hold, op) {
        (false, _) => Ok(ask),
        (true, Op::Create) => Ok(EventInput {
            edit: Edit {
                fields: held_fields(ask.edit.fields, true, &ask.invite)?,
                ..ask.edit
            },
            ..ask
        }),
        (true, _) => Err("Only a new event can be a hold.".into()),
    }
}

/// The person's calendar `named` refers to, when it can be written to.
async fn writable(parts: &Parts, person: &str, named: &str) -> Result<Calendar, String> {
    let (claimed, id) = referred(named)?;
    let calendar = parts
        .store
        .calendars(person)
        .await
        .map_err(|e| super::sources::unread(&e))?
        .into_iter()
        .find(|c| c.id == id)
        .ok_or_else(|| {
            "There's no such calendar of yours; calendar.list gives them.".to_string()
        })?;
    if claimed.is_some_and(|k| k != calendar.source.kind()) {
        return Err(format!(
            "That calendar's ref is {}; use it as calendar.list gives it.",
            reference(&calendar)
        ));
    }
    match (&calendar.source, calendar.writable) {
        (Source::Ics { .. }, _) | (_, false) => {
            Err(format!("\"{}\" can only be read.", calendar.name))
        }
        _ => Ok(calendar),
    }
}

/// `text` as a quoted directive attribute's value: on one line, with no
/// quotes.
fn attribute(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .replace('"', "")
}

/// A free-time card, as `calendar.show` writes it for Desk to draw.
struct Card<'a> {
    window: &'a Window,
    wanted: Wanted,
    teammates: &'a Teammates,
    view: Option<Uuid>,
    calendars: Option<&'a [Calendar]>,
    target: Option<&'a Calendar>,
    title: Option<&'a str>,
}

impl Card<'_> {
    /// Its days in words.
    fn label(&self) -> String {
        let days: Vec<NaiveDate> = self.window.days().collect();
        match (days.first(), days.last()) {
            (Some(first), Some(last)) if first != last => format!(
                "Free time, {} – {}",
                first.format("%a %-d %b"),
                last.format("%a %-d %b")
            ),
            (Some(day), _) => format!("Free time, {}", day.format("%A %-d %B")),
            _ => "Free time".into(),
        }
    }

    /// The directive, every value quoted.
    fn line(&self) -> String {
        let clock = |t: NaiveTime| t.format("%H:%M").to_string();
        let ids = |cs: &[Calendar]| {
            cs.iter()
                .map(|c| c.id.to_string())
                .collect::<Vec<_>>()
                .join(",")
        };
        let attributes = [
            ("from", Some(self.window.from.to_rfc3339())),
            ("to", Some(self.window.to.to_rfc3339())),
            ("zone", Some(self.window.zone.name().to_string())),
            ("minutes", Some(self.wanted.minutes.to_string())),
            ("day_start", Some(clock(self.wanted.day_start))),
            ("day_end", Some(clock(self.wanted.day_end))),
            ("weekends", self.wanted.weekends.then(|| "true".to_string())),
            (
                "people",
                (!self.teammates.people.is_empty()).then(|| self.teammates.people.join(",")),
            ),
            ("account", self.teammates.account.as_deref().map(attribute)),
            ("view", self.view.map(|v| v.to_string())),
            ("calendars", self.calendars.map(ids)),
            ("calendar", self.target.map(reference)),
            (
                "title",
                self.title
                    .map(|t| {
                        attribute(t)
                            .chars()
                            .take(ops::MAX_TITLE)
                            .collect::<String>()
                    })
                    .filter(|t| !t.is_empty()),
            ),
        ];
        let written = attributes
            .into_iter()
            .filter_map(|(key, value)| value.map(|v| format!("{key}=\"{v}\"")))
            .collect::<Vec<_>>()
            .join(" ");
        format!(
            "::calendar[{}]{{{written}}}",
            crate::library::inline::label(&self.label())
        )
    }
}

/// `slot` in words, in `zone`.
fn slot_text(slot: Slot, zone: Zone) -> String {
    let local = |t: chrono::DateTime<chrono::Utc>| t.with_timezone(&zone.0);
    format!(
        "{} – {}",
        local(slot.start).format("%a %d %b %H:%M"),
        local(slot.end).format("%H:%M")
    )
}

/// Free time found, in words: the slots, and the teammates Google couldn't
/// see.
fn slots_said(found: &ops::Free, zone: Zone) -> String {
    let who = match found.teammates.is_empty() {
        true => "You're free",
        false => "Free for everyone",
    };
    let free = match found.slots.as_slice() {
        [] => format!("{who} at no time then."),
        slots => format!(
            "{who} ({zone}): {}.",
            slots
                .iter()
                .map(|s| slot_text(*s, zone))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    };
    std::iter::once(free)
        .chain(found.teammates.iter().filter_map(|t| t.problem.clone()))
        .collect::<Vec<_>>()
        .join(" ")
}

/// An occurrence as an agent reads it: its times in `zone`.
fn told(occurrence: &Occurrence, zone: Zone) -> Value {
    let mut v = serde_json::to_value(occurrence).unwrap_or_default();
    if let When::Timed { start, end, .. } = occurrence.when {
        v["local"] = json!({
            "start": start.with_timezone(&zone.0).format("%a %d %b %Y %H:%M").to_string(),
            "end": end.with_timezone(&zone.0).format("%H:%M").to_string(),
        });
    }
    v
}

/// Google's form of `when`: dates for whole days, times otherwise.
fn google_times(when: When) -> (String, String) {
    match when {
        When::Timed { start, end, .. } => (start.to_rfc3339(), end.to_rfc3339()),
        When::AllDay { date, until } => (
            date.format("%Y-%m-%d").to_string(),
            until.format("%Y-%m-%d").to_string(),
        ),
    }
}

impl CalendarTool {
    pub(super) async fn act(
        &self,
        person: &str,
        parts: &Parts,
        given: &Value,
    ) -> Result<Value, String> {
        let store = parts.store.as_ref();
        match self.op {
            Op::List => {
                let ask: ListInput = input(given)?;
                let mut listed = ops::listing(store, person)
                    .await
                    .map_err(ops::Refusal::said)?;
                if ask.google {
                    listed["google"] = json!(ops::google_accounts(parts, person, &self.agent)
                        .await
                        .map_err(ops::Refusal::said)?);
                }
                if ask.mac {
                    listed["mac"] = json!(super::mac::offer(parts, person)
                        .await
                        .map_err(ops::Refusal::said)?);
                }
                if ask.icloud {
                    listed["icloud"] = json!(super::icloud::accounts(&parts.icloud, store, person)
                        .await
                        .map_err(ops::Refusal::said)?);
                }
                Ok(listed)
            }
            Op::Events => {
                let ask: WindowInput = input(given)?;
                let window = window(&ask)?;
                let chosen = self.chosen(parts, person, &ask).await?;
                let read = ops::events(parts, &window, &chosen).await;
                Ok(json!({
                    "zone": window.zone,
                    "occurrences": read.occurrences.iter().take(MAX_LISTED).map(|o| told(o, window.zone)).collect::<Vec<_>>(),
                    "more": read.occurrences.len().saturating_sub(MAX_LISTED),
                    "problems": read.problems,
                    "cut": read.cut,
                }))
            }
            Op::FreeTime => {
                let ask: FreeInput = input(given)?;
                let window = window(&ask.window)?;
                let chosen = self.chosen(parts, person, &ask.window).await?;
                let found = ops::free(
                    parts,
                    person,
                    &self.agent,
                    &window,
                    ask.wanted(),
                    &chosen,
                    ask.teammates(),
                )
                .await
                .map_err(ops::Refusal::said)?;
                Ok(json!({
                    "zone": window.zone,
                    "slots": found.slots.iter().map(|s| json!({
                        "start": s.start,
                        "end": s.end,
                        "local": slot_text(*s, window.zone),
                    })).collect::<Vec<_>>(),
                    "unseen": found.teammates.iter().filter_map(|t| t.problem.as_deref()).collect::<Vec<_>>(),
                    "problems": found.read.problems,
                }))
            }
            Op::Show => self.show(person, parts, input(given)?).await,
            Op::Connect => {
                if let Some(account) = given
                    .pointer("/google/account")
                    .and_then(Value::as_str)
                    .filter(|_| given.pointer("/google/calendar").is_none())
                {
                    let found = ops::google_accounts(parts, person, &self.agent)
                        .await
                        .map_err(ops::Refusal::said)?
                        .into_iter()
                        .find(|a| a.account == account)
                        .ok_or_else(|| ops::not_connected(account))?;
                    return Ok(json!({
                        "account": found,
                        "said": "Connect one of these with google: {account, calendar}.",
                    }));
                }
                let adding: Adding = input(given)?;
                let added = ops::add(parts, person, &self.agent, adding)
                    .await
                    .map_err(ops::Refusal::said)?;
                Ok(json!({
                    "calendar": ops::shown(&added, None),
                    "said": format!("Added \"{}\" to Desk.", added.name),
                }))
            }
            Op::Change => {
                let ask: ChangeInput = input(given)?;
                let (_, id) = referred(&ask.calendar)?;
                if ask.remove {
                    ops::remove(store, person, id)
                        .await
                        .map_err(ops::Refusal::said)?;
                    return Ok(json!({ "said": "Removed from Desk." }));
                }
                let changed = ops::change(store, person, id, ask.change)
                    .await
                    .map_err(ops::Refusal::said)?;
                Ok(json!({ "calendar": ops::shown(&changed, None) }))
            }
            Op::SaveView => {
                let ask: ViewInput = input(given)?;
                match (ask.remove, ask.id) {
                    (true, Some(id)) => {
                        ops::remove_view(store, person, id)
                            .await
                            .map_err(ops::Refusal::said)?;
                        Ok(json!({ "said": "Removed the view." }))
                    }
                    (true, None) => Err("Say which view to remove (`id`).".into()),
                    (false, Some(id)) => {
                        let calendars = ask.calendars.as_deref().map(ids).transpose()?;
                        let view = ops::change_view(
                            store,
                            person,
                            id,
                            ask.name.as_deref(),
                            calendars.as_deref(),
                        )
                        .await
                        .map_err(ops::Refusal::said)?;
                        Ok(json!({ "view": view }))
                    }
                    (false, None) => {
                        let name = ask.name.unwrap_or_default();
                        let calendars = ids(ask.calendars.as_deref().unwrap_or_default())?;
                        let view = ops::save_view(store, person, None, &name, &calendars)
                            .await
                            .map_err(ops::Refusal::said)?;
                        Ok(json!({ "view": view }))
                    }
                }
            }
            Op::Create | Op::Update | Op::Delete => self.write(person, parts, given).await,
        }
    }

    async fn chosen(
        &self,
        parts: &Parts,
        person: &str,
        ask: &WindowInput,
    ) -> Result<Vec<Calendar>, String> {
        let named = ask.calendars.as_deref().map(ids).transpose()?;
        ops::chosen(parts.store.as_ref(), person, ask.view, named.as_deref())
            .await
            .map_err(ops::Refusal::said)
    }

    /// The calendar a write is for and what it asks, checked against the
    /// person's own calendars: and the scope the call named, if it did.
    async fn writing(
        &self,
        person: &str,
        parts: &Parts,
        given: &Value,
    ) -> Result<(Calendar, EventInput, Option<Scope>), String> {
        let ask = held(input::<EventInput>(&with_instants(given)?)?, self.op)?;
        let scope = given.get("scope").map(|_| ask.edit.scope);
        let calendar = writable(parts, person, &ask.calendar).await?;
        Ok((calendar, ask, scope))
    }

    /// The line that shows free time in this conversation: the card's
    /// directive in Desk, else the free times in words.
    async fn show(&self, person: &str, parts: &Parts, ask: ShowInput) -> Result<Value, String> {
        let window = window(&ask.free.window)?;
        if window.days().count() > MAX_SHOWN_DAYS {
            return Err(format!(
                "Show at most {MAX_SHOWN_DAYS} days at a time; calendar.free_time reads longer."
            ));
        }
        let wanted = ask.free.wanted().checked()?;
        let teammates = ask.free.teammates().checked().map_err(ops::Refusal::said)?;
        let chosen = self.chosen(parts, person, &ask.free.window).await?;
        let target = match &ask.calendar {
            Some(r) => Some(writable(parts, person, r).await?),
            None => None,
        };
        if workforce_agent::runner::current_desk().is_some() {
            let card = Card {
                window: &window,
                wanted,
                teammates: &teammates,
                view: ask.free.window.view,
                calendars: ask
                    .free
                    .window
                    .calendars
                    .is_some()
                    .then_some(chosen.as_slice()),
                target: target.as_ref(),
                title: ask.title.as_deref(),
            };
            return Ok(json!({
                "line": card.line(),
                "said": "Put this line in your reply on a line of its own, exactly as it is: Desk \
                         draws the free time there, live, for the person to pick from.",
            }));
        }
        let found = ops::free(
            parts,
            person,
            &self.agent,
            &window,
            wanted,
            &chosen,
            teammates,
        )
        .await
        .map_err(ops::Refusal::said)?;
        Ok(json!({
            "line": slots_said(&found, window.zone),
            "said": "This conversation isn't in Desk, so the free time can't be drawn here: put \
                     this line in your reply.",
            "problems": found.read.problems,
        }))
    }

    async fn write(&self, person: &str, parts: &Parts, given: &Value) -> Result<Value, String> {
        let (calendar, ask, scope) = self.writing(person, parts, given).await?;
        match &calendar.source {
            Source::Desk => self.write_desk(person, parts, &calendar, ask).await,
            Source::Google { .. } => {
                self.write_google(person, parts, &calendar, ask, scope)
                    .await
            }
            Source::Mac { .. } | Source::Caldav { .. } => {
                self.write_elsewhere(person, parts, &calendar, ask).await
            }
            Source::Ics { .. } => Err(format!("\"{}\" can only be read.", calendar.name)),
        }
    }

    /// The person's calendar `given` writes to, when the write would be
    /// made as it is asked: what a write the person must first let go
    /// ahead is checked with before they are asked.
    pub(super) async fn checked(
        &self,
        person: &str,
        parts: &Parts,
        given: &Value,
    ) -> Result<Calendar, String> {
        let (calendar, ask, scope) = self.writing(person, parts, given).await?;
        match &calendar.source {
            Source::Google {
                account,
                calendar: remote,
            } => google_call(self.op, account, remote, &ask, scope).map(drop),
            Source::Mac {
                calendar: on_mac, ..
            } => super::mac::checked(on_mac, self.change(ask)?),
            Source::Caldav { .. } => self.change(ask).map(drop),
            Source::Desk | Source::Ics { .. } => Ok(()),
        }?;
        Ok(calendar)
    }

    /// The change to a Mac or iCloud event `ask` is.
    fn change(&self, ask: EventInput) -> Result<super::mac::Change, String> {
        invitable(&ask)?;
        let event = || {
            ask.event
                .clone()
                .ok_or_else(|| "Say which event (`event`).".to_string())
        };
        let Edit {
            fields,
            scope,
            occurrence,
            ..
        } = ask.edit.clone();
        Ok(match self.op {
            Op::Create => super::mac::Change::Create(fields),
            Op::Update => super::mac::Change::Update {
                event: event()?,
                fields,
                scope,
                occurrence,
            },
            _ => super::mac::Change::Delete {
                event: event()?,
                scope,
                occurrence,
            },
        })
    }

    /// A write to a Mac or iCloud calendar, which the person let go ahead.
    async fn write_elsewhere(
        &self,
        person: &str,
        parts: &Parts,
        calendar: &Calendar,
        ask: EventInput,
    ) -> Result<Value, String> {
        let change = self.change(ask)?;
        let said = match &calendar.source {
            Source::Mac { .. } => super::mac::write(parts, calendar, change).await?,
            _ => {
                super::icloud::write(&parts.icloud, parts.store.as_ref(), calendar, change).await?
            }
        };
        super::changed(person).await;
        Ok(json!({ "said": said }))
    }

    async fn write_desk(
        &self,
        person: &str,
        parts: &Parts,
        calendar: &Calendar,
        ask: EventInput,
    ) -> Result<Value, String> {
        if !ask.invite.is_empty() {
            return Err(DESK_INVITES.into());
        }
        let store = parts.store.as_ref();
        let event = || {
            ask.event
                .as_deref()
                .ok_or_else(|| "Say which event (`event`).".to_string())
                .and_then(|e| {
                    e.parse::<Uuid>()
                        .map_err(|_| format!("\"{e}\" isn't one of this calendar's events."))
                })
        };
        let zone = hub_zone();
        match self.op {
            Op::Create => {
                let made = ops::create_event(store, person, calendar.id, &ask.edit.fields)
                    .await
                    .map_err(ops::Refusal::said)?;
                Ok(
                    json!({ "occurrence": told(&made, zone), "said": format!("Put \"{}\" on {}.", made.title, calendar.name) }),
                )
            }
            Op::Update => {
                let changed = ops::edit_event(store, person, calendar.id, event()?, &ask.edit)
                    .await
                    .map_err(ops::Refusal::said)?;
                Ok(json!({ "occurrence": told(&changed, zone) }))
            }
            _ => {
                let removal = Removal {
                    scope: ask.edit.scope,
                    occurrence: ask.edit.occurrence,
                    revision: ask.edit.revision,
                };
                ops::delete_event(store, person, calendar.id, event()?, removal)
                    .await
                    .map_err(ops::Refusal::said)?;
                Ok(json!({ "said": "Removed the event." }))
            }
        }
    }

    /// Writes to the Google calendar `calendar` with the agent it reads
    /// with, whose connection holds its account. `scope` is the one the
    /// call named, if it did. A time given for every occurrence of a
    /// series, named by one of them, moves the series as that one moves.
    async fn write_google(
        &self,
        person: &str,
        parts: &Parts,
        calendar: &Calendar,
        ask: EventInput,
        scope: Option<Scope>,
    ) -> Result<Value, String> {
        let Source::Google {
            account,
            calendar: remote,
        } = &calendar.source
        else {
            return Err(format!("\"{}\" isn't a Google calendar.", calendar.name));
        };
        let (tool, mut args) = google_call(self.op, account, remote, &ask, scope)?;
        if let (Op::Update, Some(Scope::All), Some(event), Some(series), Some(when)) = (
            self.op,
            scope,
            &ask.event,
            &ask.series,
            ask.edit.fields.when,
        ) {
            let (start, end) =
                google_times(series_when(parts, calendar, event, series, when.checked()?).await?);
            args["start"] = json!(start);
            args["end"] = json!(end);
        }
        let done = parts
            .tools
            .write(&calendar.agent, person, tool, args)
            .await?;
        super::changed(person).await;
        Ok(json!({ "google": done, "said": "Done in Google Calendar." }))
    }
}

/// Whether `ask` can be made off Google: only Google sends invitations.
fn invitable(ask: &EventInput) -> Result<(), String> {
    match ask.invite.is_empty() {
        true => Ok(()),
        false => Err(
            "Invitations go out from Google calendars; put the event on one to invite people."
                .into(),
        ),
    }
}

/// The Google tool a write to the Google calendar `remote` of `account`
/// calls, and its arguments.
fn google_call(
    op: Op,
    account: &str,
    remote: &str,
    ask: &EventInput,
    scope: Option<Scope>,
) -> Result<(&'static str, Value), String> {
    let fields = &ask.edit.fields;
    if fields.rrule.is_some() {
        return Err(
            "Repeating events can be made on Desk calendars; on Google, make one event and \
             repeat it in Google Calendar."
                .into(),
        );
    }
    let mut args = json!({ "workspace": account, "calendar_id": remote });
    let mut put = |key: &str, value: Value| args[key] = value;
    if let Some(when) = fields.when {
        let (start, end) = google_times(when.checked()?);
        put("start", json!(start));
        put("end", json!(end));
    }
    if let Some(title) = &fields.title {
        put("summary", json!(title.trim()));
    }
    if let Some(notes) = &fields.notes {
        put("description", json!(notes));
    }
    if let Some(location) = &fields.location {
        put("location", json!(location));
    }
    if !ask.invite.is_empty() {
        put("attendees", json!(ask.invite));
        put("send_updates", json!("all"));
    }
    let event = || match (scope, &ask.event, &ask.series) {
        (Some(Scope::Following), _, _) => Err(GOOGLE_FOLLOWING.to_string()),
        (Some(Scope::All), _, Some(series)) | (_, None, Some(series)) => Ok(series.clone()),
        (_, Some(event), _) => Ok(event.clone()),
        (_, None, None) => Err("Say which event (`event`).".to_string()),
    };
    Ok(match op {
        Op::Create => {
            if fields.when.is_none() || fields.title.as_deref().is_none_or(|t| t.trim().is_empty())
            {
                return Err("Give the event a title and say when it is.".into());
            }
            ("google.calendar.create", args)
        }
        Op::Update => {
            args["event_id"] = json!(event()?);
            ("google.calendar.update", args)
        }
        _ => (
            "google.calendar.delete",
            json!({ "workspace": account, "calendar_id": remote, "event_id": event()? }),
        ),
    })
}

/// `when`, given the occurrence `event` of the Google series `series`, for
/// the whole series: moved and resized as that occurrence is.
async fn series_when(
    parts: &Parts,
    calendar: &Calendar,
    event: &str,
    series: &str,
    when: When,
) -> Result<When, String> {
    let read = |id: &str| {
        let id = id.to_string();
        async move {
            let found = super::sources::google_event(parts.tools.as_ref(), calendar, &id).await?;
            super::sources::google_when(&found)
                .ok_or_else(|| "Google gave that event with no time.".to_string())
        }
    };
    let (one, all) = futures::try_join!(read(event), read(series))?;
    Ok(when.moved_to(all.key() + (when.key() - one.key())))
}

#[async_trait]
impl Tool for CalendarTool {
    fn name(&self) -> &str {
        self.op.name()
    }

    fn description(&self) -> &str {
        match self.op {
            Op::List => LIST,
            Op::Events => EVENTS,
            Op::FreeTime => FREE_TIME,
            Op::Show => SHOW,
            Op::Connect => CONNECT,
            Op::Change => CHANGE,
            Op::SaveView => SAVE_VIEW,
            Op::Create => CREATE,
            Op::Update => UPDATE,
            Op::Delete => DELETE,
        }
    }

    fn input_schema(&self) -> Value {
        let text = json!({ "type": "string" });
        let calendar = json!({ "type": "string", "description": "The calendar's ref, as calendar.list gives it" });
        let refs = json!({ "type": "array", "items": { "type": "string" }, "description": "Calendar refs" });
        let window = json!({
            "from": { "type": "string", "description": "A date or time, like 2026-12-24 or 2026-12-24T09:00" },
            "to": { "type": "string" },
            "zone": { "type": "string", "description": "IANA time zone, like Europe/London" },
            "calendars": refs,
            "view": { "type": "string", "description": "A saved view's id" }
        });
        let when = json!({ "type": "object", "description": "{start, end, zone?} with times, or {date, until} for whole days", "properties": {
            "start": text, "end": text, "zone": text, "date": text, "until": text
        } });
        let event_fields = json!({
            "calendar": calendar,
            "title": text,
            "when": when,
            "notes": text,
            "location": text,
            "busy": { "type": "boolean", "description": "Whether it counts as busy (default true)" },
            "rrule": { "type": "string", "description": "Desk calendars: how it repeats, like FREQ=WEEKLY;BYDAY=MO; empty stops it repeating" },
            "invite": { "type": "array", "items": { "type": "string" }, "description": "Google calendars: emails to invite" },
            "event": text,
            "hold": { "type": "boolean", "description": "Keep the time as busy, titled as a hold, with no guests" },
            "series": { "type": "string", "description": "Google: the series id, with scope all, to change every occurrence" },
            "occurrence": { "type": "string", "description": "Desk: the occurrence's start, as calendar.events gives it" },
            "scope": { "type": "string", "enum": ["this", "following", "all"] },
            "revision": { "type": "integer" }
        });
        let pick = |keys: &[&str]| {
            Value::Object(
                keys.iter()
                    .filter_map(|k| event_fields.get(*k).map(|v| ((*k).to_string(), v.clone())))
                    .collect(),
            )
        };
        match self.op {
            Op::List => json!({ "type": "object", "properties": {
                "google": { "type": "boolean", "description": "Also list the connected Google accounts and their calendars" },
                "mac": { "type": "boolean", "description": "Also list the calendars of the Mac Desk runs on" },
                "icloud": { "type": "boolean", "description": "Also list each connected Apple ID's iCloud calendars" }
            } }),
            Op::Events => {
                json!({ "type": "object", "properties": window, "required": ["from", "to"] })
            }
            Op::FreeTime | Op::Show => {
                let mut props = window;
                props["minutes"] =
                    json!({ "type": "integer", "description": "How long, 5 to 1440 (default 60)" });
                props["day_start"] =
                    json!({ "type": "string", "description": "HH:MM (default 09:00)" });
                props["day_end"] =
                    json!({ "type": "string", "description": "HH:MM (default 17:00)" });
                props["weekends"] = json!({ "type": "boolean" });
                props["people"] = json!({ "type": "array", "items": { "type": "string" }, "description": "Teammates' emails" });
                props["account"] = json!({ "type": "string", "description": "The Google account to read their free/busy through" });
                if self.op == Op::Show {
                    props["calendar"] = json!({ "type": "string", "description": "The ref of the calendar a hold or invite goes on" });
                    props["title"] = json!({ "type": "string", "description": "What a hold or invite is called" });
                }
                json!({ "type": "object", "properties": props, "required": ["from", "to"] })
            }
            Op::Connect => json!({ "type": "object", "properties": {
                "desk": { "type": "object", "properties": { "name": text, "colour": { "type": "integer" } }, "required": ["name"] },
                "google": { "type": "object", "properties": { "account": text, "calendar": text, "name": text, "colour": { "type": "integer" } }, "required": ["account"] },
                "ics": { "type": "object", "properties": { "url": text, "name": text, "every_secs": { "type": "integer", "enum": [900, 3600, 86400] } }, "required": ["url", "name"] },
                "mac": { "type": "object", "properties": { "calendar": text, "name": text, "colour": { "type": "integer" } }, "required": ["calendar"] },
                "icloud": { "type": "object", "properties": { "calendar": text, "account": text, "name": text, "colour": { "type": "integer" } }, "required": ["calendar"] }
            } }),
            Op::Change => json!({ "type": "object", "properties": {
                "calendar": calendar,
                "name": text,
                "colour": { "type": "integer" },
                "shown": { "type": "boolean" },
                "remove": { "type": "boolean" }
            }, "required": ["calendar"] }),
            Op::SaveView => json!({ "type": "object", "properties": {
                "id": text, "name": text, "calendars": refs, "remove": { "type": "boolean" }
            } }),
            Op::Create => {
                json!({ "type": "object", "properties": pick(&["calendar", "title", "when", "notes", "location", "busy", "rrule", "invite", "hold"]), "required": ["calendar", "title", "when"] })
            }
            Op::Update => {
                json!({ "type": "object", "properties": pick(&["calendar", "event", "series", "occurrence", "scope", "revision", "title", "when", "notes", "location", "busy", "rrule", "invite"]), "required": ["calendar"] })
            }
            Op::Delete => {
                json!({ "type": "object", "properties": pick(&["calendar", "event", "series", "occurrence", "scope", "revision"]), "required": ["calendar"] })
            }
        }
    }

    fn reach(&self, _input: &Value) -> Option<Reach> {
        self.op.reads().then_some(Reach::Reads)
    }

    /// Events and free/busy are what others wrote: invitations, links.
    fn reads_outside_content(&self) -> bool {
        matches!(self.op, Op::Events | Op::FreeTime | Op::Show)
    }

    fn effect(&self, _input: &Value) -> workforce_core::computer::Effect {
        workforce_core::computer::Effect::None
    }

    fn soft_deadline(&self) -> Option<Duration> {
        Some(READ_FOR + Duration::from_secs(10))
    }

    fn approval_requirement_for(&self, input: &Value) -> Option<String> {
        match self.op {
            Op::Create | Op::Update | Op::Delete if !of_desk(input) => Some(OUTSIDE.into()),
            Op::Change if input.get("remove") == Some(&Value::Bool(true)) => Some(REMOVING.into()),
            _ => None,
        }
    }

    fn approval_view(&self, input: &Value) -> Option<ApprovalView> {
        match self.op {
            Op::Create => Some(EVENT_VIEW.render(input)),
            Op::Update => Some(UPDATE_VIEW.render(input)),
            Op::Delete => Some(DELETE_VIEW.render(input)),
            Op::Change => Some(REMOVE_VIEW.render(input)),
            _ => None,
        }
    }

    async fn execute(&self, given: Value) -> eyre::Result<ToolResult> {
        let started = Instant::now();
        let ms = || u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let Some(person) = crate::desk_jobs::current_person() else {
            return Ok(ToolResult::failure(NO_PERSON.to_string(), ms()));
        };
        let done = match self.parts() {
            Ok(parts) => self.act(&person, &parts, &given).await,
            Err(e) => Err(e),
        };
        Ok(match done {
            Ok(output) => ToolResult::success(output, ms()),
            Err(said) => ToolResult::failure(said, ms()),
        })
    }
}
