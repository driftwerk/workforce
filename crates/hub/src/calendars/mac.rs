//! The calendars of the Mac Desk runs on. Only Desk.app may read them
//! (macOS asks the person once, for Desk), so this hub asks Desk.app's
//! native side over the link it already polls: Desk.app takes the asks
//! from `GET /api/desk/calendars/mac/relay`, answers each at
//! `POST …/relay/{id}`, and says at `POST …/changed` when the Mac's
//! calendars changed. What each added calendar shows over a rolling window
//! is kept here, so agents read it while Desk's window is closed.
//!
//! The asks wait in this process: the Mac source is only ever on the hub
//! Desk runs on the Mac, which is one process, and every way in (Desk.app's
//! routes, the agents' tools) is refused on any other hub; what is kept of
//! each calendar is in the store, so nothing is lost on a restart.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::ops::{self, nearest_colour, Fields, Parts, Refusal, Scope};
use super::recur::{Attendee, Event};
use super::when::{When, Zone};
use super::{changed, Calendar, Mirrored, Source, Synced};
use crate::desk_pickup::{Limits, Pickup, Ticketed, Unsent};

const KIND: &str = "mac";
pub const BACK: TimeDelta = TimeDelta::days(30);
pub const AHEAD: TimeDelta = TimeDelta::days(400);
/// How long a calendar goes unsent before it says when it last was.
const STALE: TimeDelta = TimeDelta::hours(1);
/// How long a calendar goes before it is sent again unasked.
const RESEND: TimeDelta = TimeDelta::hours(24);
const KEEP_EVERY: Duration = Duration::from_secs(15 * 60);
/// How long Desk.app's poll waits for an ask.
pub const POLL_FOR: Duration = Duration::from_secs(25);
const ASK_FOR: Duration = Duration::from_secs(30);
const SEND_FOR: Duration = Duration::from_secs(120);
/// The largest answer Desk.app may post: a busy calendar's year.
pub const MOST_ANSWER: usize = 16 * 1024 * 1024;

const NOT_OPEN: &str = "Open Desk on your Mac: its calendars are reached through Desk while it's \
     open.";
pub const NOT_HERE: &str = "This hub isn't the one Desk runs on a Mac, so it has no Mac calendars.";

/// Which occurrences of a repeating event a change is for, as the Mac
/// names them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Span {
    This,
    Future,
}

/// What this hub asks Desk.app.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Ask {
    Calendars,
    Events {
        calendar: String,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    },
    Save {
        calendar: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        event: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        occurrence: Option<DateTime<Utc>>,
        /// Where that occurrence starts now, when it was moved off its date.
        #[serde(skip_serializing_if = "Option::is_none")]
        starts: Option<DateTime<Utc>>,
        span: Span,
        #[serde(skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        when: Option<When>,
        #[serde(skip_serializing_if = "Option::is_none")]
        notes: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        location: Option<String>,
    },
    Remove {
        calendar: String,
        event: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        occurrence: Option<DateTime<Utc>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        starts: Option<DateTime<Utc>>,
        span: Span,
    },
}

/// One ask as Desk.app takes it.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Call {
    pub id: Uuid,
    pub left_ms: u64,
    #[serde(flatten)]
    pub ask: Ask,
}

impl Ticketed for Call {
    fn ticket(&self) -> Uuid {
        self.id
    }

    fn left(&mut self, left: Duration) {
        self.left_ms = u64::try_from(left.as_millis()).unwrap_or(u64::MAX);
    }
}

/// What Desk.app answered.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Answer {
    Ok(Value),
    Error(String),
}

/// Whether Desk may read the Mac's calendars.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Access {
    Granted,
    /// macOS 14's "Add Events Only": Desk may add events but see none.
    WriteOnly,
    Denied,
    Restricted,
    NotAsked,
}

impl Access {
    /// Why Desk can't read the Mac's calendars, when it can't.
    pub const fn said(self) -> Option<&'static str> {
        match self {
            Self::Granted => None,
            Self::WriteOnly => Some(
                "Desk may only add events on this Mac, not see them. Choose Full Access for Desk \
                 in System Settings › Privacy & Security › Calendars.",
            ),
            Self::Denied => Some(
                "Calendar access is off for Desk. Turn it on in System Settings › Privacy & \
                 Security › Calendars.",
            ),
            Self::Restricted => Some(
                "This Mac's settings don't let apps see calendars; whoever manages the Mac can \
                 change that.",
            ),
            Self::NotAsked => Some(
                "Desk hasn't been allowed to see this Mac's calendars yet: choose This Mac in \
                 Calendars › Add a calendar, and allow it.",
            ),
        }
    }
}

/// A calendar of the Mac, as Desk.app lists it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct OnMac {
    pub id: String,
    pub name: String,
    pub source: String,
    pub kind: String,
    #[serde(default)]
    pub colour: Option<String>,
    pub writable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
struct Listed {
    access: Access,
    #[serde(default)]
    calendars: Vec<OnMac>,
}

/// One occurrence as Desk.app sends it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
struct Sent {
    id: String,
    #[serde(default)]
    uid: Option<String>,
    #[serde(default)]
    occurrence: Option<DateTime<Utc>>,
    title: String,
    when: When,
    #[serde(default)]
    location: Option<String>,
    #[serde(default)]
    notes: Option<String>,
    #[serde(default)]
    url: Option<String>,
    busy: bool,
    #[serde(default)]
    attendees: Vec<Attendee>,
}

impl From<Sent> for Mirrored {
    fn from(sent: Sent) -> Self {
        Self {
            uid: sent.uid.filter(|u| !u.is_empty()),
            occurrence: sent.occurrence,
            event: Event {
                id: sent.id,
                title: Some(sent.title.trim().to_string())
                    .filter(|t| !t.is_empty())
                    .unwrap_or_else(|| "Busy".into()),
                notes: sent.notes.unwrap_or_default().trim().to_string(),
                location: sent.location.unwrap_or_default().trim().to_string(),
                link: sent.url,
                when: sent.when,
                busy: sent.busy,
                rule: None,
                changed: Vec::new(),
                attendees: sent.attendees,
                revision: None,
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
struct Events {
    events: Vec<Sent>,
}

/// A Mac calendar as Desk offers it to add.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Offered {
    pub id: String,
    pub name: String,
    pub source: String,
    pub kind: String,
    pub colour: i16,
    pub writable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub added: Option<Uuid>,
}

/// Whether Desk may read the Mac's calendars, and those it may.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Offer {
    pub access: Access,
    pub calendars: Vec<Offered>,
}

/// The asks waiting for Desk.app, one resend of the Mac's calendars at a
/// time, and whether this hub may carry them at all.
pub struct Link {
    asks: Pickup<Call, Answer>,
    sending: tokio::sync::Mutex<()>,
    resending: AtomicBool,
    again: AtomicBool,
    here: fn() -> bool,
}

impl Default for Link {
    fn default() -> Self {
        Self::of(offered_here)
    }
}

impl Link {
    /// A link this hub carries while `here` says it is the Mac's.
    pub fn of(here: fn() -> bool) -> Self {
        Self {
            asks: Pickup::new(Limits {
                most_queued: 64,
                most_waiting: 128,
                most_taken: 16,
                poll_for: POLL_FOR,
            }),
            sending: tokio::sync::Mutex::new(()),
            resending: AtomicBool::new(false),
            again: AtomicBool::new(false),
            here,
        }
    }

    /// Whether this hub is the one Desk runs on a Mac: else nothing is
    /// queued here, nor taken.
    pub fn offered(&self) -> bool {
        (self.here)()
    }

    fn checked(&self) -> Result<(), String> {
        match self.offered() {
            true => Ok(()),
            false => Err(NOT_HERE.into()),
        }
    }

    /// Whether Desk.app is carrying asks now.
    pub fn carried(&self) -> bool {
        self.asks.polling()
    }

    /// The asks waiting, for Desk.app's poll.
    pub async fn take(&self) -> Vec<Call> {
        self.asks.take(POLL_FOR).await
    }

    /// Desk.app's answer to ask `id`; whether one waited for it.
    pub fn answer(&self, id: Uuid, answer: Answer) -> bool {
        self.asks.answer(id, answer)
    }

    async fn ask(&self, ask: Ask, wait: Duration) -> Result<Value, String> {
        self.checked()?;
        let call = Call {
            id: Uuid::new_v4(),
            left_ms: 0,
            ask,
        };
        match self.asks.send(call, wait).await {
            Ok(Answer::Ok(value)) => Ok(value),
            Ok(Answer::Error(said)) => Err(said),
            Err(Unsent::NotPolling) => Err(NOT_OPEN.into()),
            Err(Unsent::Full) => Err("Desk on your Mac is busy; try again in a moment.".into()),
            Err(Unsent::NotTaken) => Err(
                "Desk on your Mac didn't take it in time, so nothing was done; try again.".into(),
            ),
            Err(Unsent::Taken) => Err(
                "Desk on your Mac didn't say whether it was done; look in Calendar on the Mac \
                 before trying again."
                    .into(),
            ),
        }
    }
}

fn read<T: serde::de::DeserializeOwned>(value: Value) -> Result<T, String> {
    serde_json::from_value(value).map_err(|_| {
        "Desk on your Mac answered in a way this hub doesn't read; update Desk.".into()
    })
}

/// The Mac's calendars as Desk.app lists them, what it said logged.
async fn listed(link: &Link) -> Result<Listed, String> {
    let listed = link
        .ask(Ask::Calendars, ASK_FOR)
        .await
        .and_then(read::<Listed>);
    match &listed {
        Ok(l) => {
            tracing::info!(target: "calendars", access = ?l.access, calendars = l.calendars.len(), "the Mac's calendars were listed");
        }
        Err(said) => {
            tracing::warn!(target: "calendars", said, carried = link.carried(), "the Mac's calendars couldn't be listed");
        }
    }
    listed
}

/// What the Mac offers the owner to add.
pub async fn offer(parts: &Parts, owner: &str) -> Result<Offer, Refusal> {
    let listed = listed(&parts.mac).await.map_err(Refusal::Invalid)?;
    let added = parts
        .store
        .calendars(owner)
        .await
        .map_err(|e| Refusal::Broken(super::sources::unread(&e)))?;
    Ok(Offer {
        access: listed.access,
        calendars: listed
            .calendars
            .into_iter()
            .map(|c| Offered {
                added: added
                    .iter()
                    .find(
                        |a| matches!(&a.source, Source::Mac { calendar, .. } if *calendar == c.id),
                    )
                    .map(|a| a.id),
                colour: c.colour.as_deref().map_or(1, nearest_colour),
                id: c.id,
                name: c.name,
                source: c.source,
                kind: c.kind,
                writable: c.writable,
            })
            .collect(),
    })
}

/// The Mac calendar `wanted` (its identifier or its name), to add.
pub async fn calendar_of(parts: &Parts, wanted: &str) -> Result<OnMac, Refusal> {
    let listed = listed(&parts.mac).await.map_err(Refusal::Invalid)?;
    if let Some(said) = listed.access.said() {
        return Err(Refusal::Invalid(said.into()));
    }
    listed
        .calendars
        .into_iter()
        .find(|c| c.id == wanted || c.name.eq_ignore_ascii_case(wanted.trim()))
        .ok_or_else(|| Refusal::Missing(format!("This Mac has no calendar called \"{wanted}\".")))
}

/// Why a Mac calendar's events may be out of date, when they may.
pub fn stale(synced: Option<&Synced>, now: DateTime<Utc>, zone: Zone) -> Option<String> {
    match synced {
        None => Some(
            "Desk hasn't sent this calendar from the Mac yet; it will once Desk is open there."
                .into(),
        ),
        Some(s) if now - s.at > STALE => Some(format!(
            "Last sent from the Mac {}; open Desk there to bring it up to date.",
            s.at.with_timezone(&zone.0).format("%d %b %H:%M")
        )),
        Some(_) => None,
    }
}

/// Has Desk.app send what `calendars` show over the rolling window, and
/// keeps it; tells each owner whose calendars changed. One resend at a
/// time.
pub async fn send(parts: &Parts, calendars: &[Calendar]) {
    let _one = parts.mac.sending.lock().await;
    for calendar in calendars {
        let Source::Mac {
            calendar: on_mac, ..
        } = &calendar.source
        else {
            continue;
        };
        let at = Utc::now();
        let (from, to) = (at - BACK, at + AHEAD);
        let ask = Ask::Events {
            calendar: on_mac.clone(),
            from,
            to,
        };
        let sent = match parts.mac.ask(ask, SEND_FOR).await.and_then(read::<Events>) {
            Ok(sent) => sent,
            Err(said) => {
                tracing::info!(target: "calendars", calendar = %calendar.id, said, "a Mac calendar wasn't sent");
                continue;
            }
        };
        let events: Vec<Mirrored> = sent.events.into_iter().map(Mirrored::from).collect();
        let synced = Synced {
            calendar: calendar.id,
            from,
            to,
            at,
        };
        match parts.store.mirror(&synced, &events).await {
            Ok(true) => changed(&calendar.owner).await,
            Ok(false) => {}
            Err(e) => {
                tracing::warn!(target: "calendars", calendar = %calendar.id, error = %format!("{e:#}"), "a Mac calendar couldn't be kept");
            }
        }
    }
}

/// Has Desk.app send every Mac calendar on this hub.
pub async fn send_all(parts: &Parts) {
    match parts.store.every(KIND).await {
        Ok(calendars) => send(parts, &calendars).await,
        Err(e) => {
            tracing::warn!(target: "calendars", error = %format!("{e:#}"), "the Mac calendars couldn't be listed");
        }
    }
}

/// The Mac calendars not sent within [`RESEND`].
async fn due(parts: &Parts, now: DateTime<Utc>) -> eyre::Result<Vec<Calendar>> {
    let calendars = parts.store.every(KIND).await?;
    let ids: Vec<Uuid> = calendars.iter().map(|c| c.id).collect();
    let synced = parts.store.synced(&ids).await?;
    Ok(calendars
        .into_iter()
        .filter(|c| {
            synced
                .iter()
                .find(|s| s.calendar == c.id)
                .is_none_or(|s| now - s.at > RESEND)
        })
        .collect())
}

/// Keeps every Mac calendar sent at least daily while Desk.app is there,
/// until `cancel`, once this is the hub Desk runs on a Mac (which it may
/// become after the calendars start).
pub fn start(parts: &Parts, cancel: CancellationToken) {
    let parts = parts.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(KEEP_EVERY);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                () = cancel.cancelled() => return,
                _ = tick.tick() => {}
            }
            if !(parts.mac.offered() && parts.mac.carried()) {
                continue;
            }
            match due(&parts, Utc::now()).await {
                Ok(calendars) => send(&parts, &calendars).await,
                Err(e) => {
                    tracing::warn!(target: "calendars", error = %format!("{e:#}"), "the Mac calendars couldn't be listed");
                }
            }
        }
    });
}

/// A change to a Mac or iCloud event an agent asks for, once the person
/// let it go ahead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    Create(Fields),
    Update {
        event: String,
        fields: Fields,
        scope: Scope,
        occurrence: Option<DateTime<Utc>>,
    },
    Delete {
        event: String,
        scope: Scope,
        occurrence: Option<DateTime<Utc>>,
    },
}

/// Which occurrences `scope` at `occurrence` is, as the Mac names them.
fn span(scope: Scope, occurrence: Option<DateTime<Utc>>) -> (Option<DateTime<Utc>>, Span) {
    match (scope, occurrence) {
        (_, None) => (None, Span::This),
        (Scope::This, at) => (at, Span::This),
        (Scope::Following, at) => (at, Span::Future),
        (Scope::All, _) => (None, Span::Future),
    }
}

/// Where the occurrence `occurrence` of `event` starts as last sent, when
/// it was moved off its date: Desk.app looks for it there too.
async fn starts(
    parts: &Parts,
    calendar: Uuid,
    event: &str,
    occurrence: Option<DateTime<Utc>>,
) -> Option<DateTime<Utc>> {
    let at = occurrence?;
    let key = format!("{event}/{}", at.timestamp());
    match parts.store.mirrored_at(calendar, &key).await {
        Ok(kept) => kept
            .map(|m| m.event.when.key())
            .filter(|start| *start != at),
        Err(e) => {
            tracing::warn!(target: "calendars", %calendar, error = %format!("{e:#}"), "a Mac occurrence couldn't be looked up");
            None
        }
    }
}

fn ask_for(on_mac: &str, change: Change, moved: Option<DateTime<Utc>>) -> Result<Ask, String> {
    let checked = |fields: &Fields| -> Result<(), String> {
        match fields.rrule {
            Some(_) => Err(
                "Repeating events can be made on Desk calendars; on the Mac, make one event and \
                 repeat it in Calendar."
                    .into(),
            ),
            None => fields.when.map(When::checked).transpose().map(|_| ()),
        }
    };
    Ok(match change {
        Change::Create(fields) => {
            checked(&fields)?;
            let title = fields
                .title
                .as_deref()
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map(|t| t.chars().take(ops::MAX_TITLE).collect::<String>());
            if fields.when.is_none() || title.is_none() {
                return Err("Give the event a title and say when it is.".into());
            }
            Ask::Save {
                calendar: on_mac.into(),
                event: None,
                occurrence: None,
                starts: None,
                span: Span::This,
                title,
                when: fields.when,
                notes: fields.notes,
                location: fields.location,
            }
        }
        Change::Update {
            event,
            fields,
            scope,
            occurrence,
        } => {
            checked(&fields)?;
            if scope == Scope::All && occurrence.is_some() && fields.when.is_some() {
                return Err(
                    "To move every occurrence of a repeating Mac event, move it in Calendar on \
                     the Mac; here I can move this one, or this one and those after it."
                        .into(),
                );
            }
            let (occurrence, span) = span(scope, occurrence);
            Ask::Save {
                calendar: on_mac.into(),
                event: Some(event),
                starts: occurrence.and(moved),
                occurrence,
                span,
                title: fields.title.map(|t| t.trim().to_string()),
                when: fields.when,
                notes: fields.notes,
                location: fields.location,
            }
        }
        Change::Delete {
            event,
            scope,
            occurrence,
        } => {
            let (occurrence, span) = span(scope, occurrence);
            Ask::Remove {
                calendar: on_mac.into(),
                event,
                starts: occurrence.and(moved),
                occurrence,
                span,
            }
        }
    })
}

/// Whether `change` to the Mac calendar `on_mac` can be asked of Desk.app.
pub(super) fn checked(on_mac: &str, change: Change) -> Result<(), String> {
    ask_for(on_mac, change, None).map(drop)
}

/// Makes `change` to the Mac calendar `calendar` through Desk.app, then
/// keeps what it shows now; what was done.
pub async fn write(parts: &Parts, calendar: &Calendar, change: Change) -> Result<String, String> {
    let Source::Mac {
        calendar: on_mac, ..
    } = &calendar.source
    else {
        return Err("That isn't a Mac calendar.".into());
    };
    parts.mac.checked()?;
    if !parts.mac.carried() {
        return Err("Open Desk on your Mac to change its calendars.".into());
    }
    let (said, moved) = match &change {
        Change::Create(_) => ("Put it on the Mac's calendar.", None),
        Change::Update {
            event, occurrence, ..
        } => (
            "Changed it on the Mac's calendar.",
            starts(parts, calendar.id, event, *occurrence).await,
        ),
        Change::Delete {
            event, occurrence, ..
        } => (
            "Removed it from the Mac's calendar.",
            starts(parts, calendar.id, event, *occurrence).await,
        ),
    };
    parts
        .mac
        .ask(ask_for(on_mac, change, moved)?, ASK_FOR)
        .await?;
    send(parts, std::slice::from_ref(calendar)).await;
    Ok(said.into())
}

/// Whether this hub offers the Mac's calendars: it is the hub Desk runs on
/// a Mac.
pub fn offered_here() -> bool {
    cfg!(target_os = "macos") && crate::desk_driver::desk().is_some()
}

/// Desk.app said the Mac's calendars changed: has it send them all again,
/// once more after a resend under way rather than beside it.
pub fn resend(parts: &Parts) {
    let link = &parts.mac;
    link.again.store(true, Ordering::SeqCst);
    if link.resending.swap(true, Ordering::SeqCst) {
        return;
    }
    let parts = parts.clone();
    tokio::spawn(async move {
        while parts.mac.again.swap(false, Ordering::SeqCst) {
            send_all(&parts).await;
        }
        parts.mac.resending.store(false, Ordering::SeqCst);
        if parts.mac.again.load(Ordering::SeqCst) {
            resend(&parts);
        }
    });
}

pub(super) fn link() -> Arc<Link> {
    static LINK: std::sync::OnceLock<Arc<Link>> = std::sync::OnceLock::new();
    Arc::clone(LINK.get_or_init(|| Arc::new(Link::default())))
}
