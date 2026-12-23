//! Calendars: a person's own Desk calendars, and the calendars they keep
//! elsewhere (each Google account's, calendar links), seen together. Desk
//! calendars and what links last gave are kept here, shared by every
//! replica; Google is read when asked. Everything is its owner's alone.

pub mod acts;
pub mod caldav;
pub mod combined;
pub mod free;
pub mod icloud;
pub mod ics;
pub mod mac;
pub mod memory;
pub mod ops;
#[cfg(feature = "postgres")]
pub mod postgres;
pub mod recur;
pub mod refresh;
#[cfg(feature = "postgres")]
pub mod routes;
pub mod sources;
pub mod tools;
pub mod when;

#[cfg(test)]
mod tests;

use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, TimeDelta, Utc};
use eyre::Result;
use serde::{Deserialize, Serialize};
use uuid::Uuid;
use workforce_common::channels::desk::DeskSignal;
use workforce_common::settings::WorkforceConfig;

use crate::identity_lifecycle::OwnedRows;

use acts::{Acted, Ended};
pub use memory::MemoryCalendars;
use recur::Event;
use when::When;

/// The colour slots a calendar can take: Desk's `--series1..8`.
pub const COLOURS: std::ops::RangeInclusive<i16> = 1..=8;
pub const MAX_NAME: usize = 80;

/// Where a calendar's events come from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Source {
    Desk,
    Google {
        account: String,
        calendar: String,
    },
    Ics {
        url: String,
        every_secs: i32,
    },
    /// A calendar of the Mac Desk runs on, by its EventKit identifier, and
    /// the account the Mac keeps it in (iCloud, Google, Exchange…).
    Mac {
        source: String,
        calendar: String,
    },
    /// An iCloud calendar of the Apple ID `account`, by its CalDAV address.
    Caldav {
        account: String,
        calendar: String,
    },
}

impl Source {
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::Desk => "desk",
            Self::Google { .. } => "google",
            Self::Ics { .. } => "ics",
            Self::Mac { .. } => "mac",
            Self::Caldav { .. } => "caldav",
        }
    }

    /// Whether what it shows is fetched in the background and kept.
    pub const fn fetched(&self) -> bool {
        matches!(self, Self::Ics { .. } | Self::Caldav { .. })
    }

    /// Where it comes from, in words.
    pub fn place(&self) -> String {
        match self {
            Self::Desk => "Desk calendar".into(),
            Self::Google { account, .. } => format!("Google · {account}"),
            Self::Ics { .. } => "Calendar link (.ics), read-only".into(),
            Self::Mac { source, .. } => format!("This Mac · {source}"),
            Self::Caldav { account, .. } => format!("iCloud · {account}"),
        }
    }

    /// The heading it's listed under.
    pub fn group(&self) -> String {
        match self {
            Self::Desk => "Desk".into(),
            Self::Google { account, .. } => format!("Google · {account}"),
            Self::Ics { .. } => "Subscribed".into(),
            Self::Mac { .. } => "This Mac".into(),
            Self::Caldav { account, .. } => format!("iCloud · {account}"),
        }
    }

    fn parts(&self) -> (String, String, Option<i32>) {
        match self {
            Self::Desk => (String::new(), String::new(), None),
            Self::Google { account, calendar } => (account.clone(), calendar.clone(), None),
            Self::Ics { url, every_secs } => (String::new(), url.clone(), Some(*every_secs)),
            Self::Mac { source, calendar } => (source.clone(), calendar.clone(), None),
            Self::Caldav { account, calendar } => (account.clone(), calendar.clone(), None),
        }
    }

    fn from_parts(kind: &str, account: String, remote: String, every: Option<i32>) -> Option<Self> {
        match kind {
            "desk" => Some(Self::Desk),
            "google" => Some(Self::Google {
                account,
                calendar: remote,
            }),
            "ics" => Some(Self::Ics {
                url: remote,
                every_secs: every.unwrap_or(refresh::DEFAULT_EVERY_SECS),
            }),
            "mac" => Some(Self::Mac {
                source: account,
                calendar: remote,
            }),
            "caldav" => Some(Self::Caldav {
                account,
                calendar: remote,
            }),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Calendar {
    pub id: Uuid,
    pub owner: String,
    pub source: Source,
    pub name: String,
    pub colour: i16,
    pub shown: bool,
    pub writable: bool,
    pub agent: String,
    pub position: i32,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewCalendar {
    pub owner: String,
    pub source: Source,
    pub name: String,
    pub colour: i16,
    pub writable: bool,
    pub agent: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct Change {
    pub name: Option<String>,
    pub colour: Option<i16>,
    pub shown: Option<bool>,
    /// The agent it reads with, moved by connecting it again.
    #[serde(skip)]
    pub agent: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SavedView {
    pub id: Uuid,
    #[serde(skip)]
    pub owner: String,
    pub name: String,
    pub calendars: Vec<Uuid>,
    pub position: i32,
}

/// One event of a Desk calendar as kept: a series, or one occurrence of a
/// series changed on its own (`series`, `occurrence`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Kept {
    pub id: Uuid,
    pub calendar: Uuid,
    pub series: Option<Uuid>,
    pub occurrence: Option<DateTime<Utc>>,
    pub title: String,
    pub notes: String,
    pub location: String,
    pub when: When,
    pub busy: bool,
    pub rrule: Option<String>,
    pub skipped: Vec<DateTime<Utc>>,
    pub revision: i32,
}

/// One change to a Desk calendar's events; a list of them is kept whole or
/// not at all.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Write {
    Insert(Kept),
    /// Keeps `Kept` in place of the event with its id, when that is still
    /// at `Kept::revision`.
    Update(Kept),
    Delete(Uuid),
    Skip {
        series: Uuid,
        key: DateTime<Utc>,
    },
    /// Changes nothing, and lets the rest be made only while the event
    /// `id` is still at `revision`.
    Check {
        id: Uuid,
        revision: i32,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refused {
    Already(String),
    NameTaken(String),
    Missing,
    Changed,
}

impl Refused {
    pub fn said(&self) -> String {
        match self {
            Self::Already(name) => format!("{name} is already in your calendars."),
            Self::NameTaken(name) => {
                format!("You already have a view called \"{name}\"; choose another name.")
            }
            Self::Missing => "There's no such calendar or event of yours.".into(),
            Self::Changed => "It changed meanwhile; here it is now.".into(),
        }
    }
}

/// What a calendar link last gave.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    pub calendar: Uuid,
    pub events: Option<Vec<Event>>,
    /// Why the last fetch failed, or (with no failures) a note on what it
    /// gave.
    pub error: Option<String>,
    pub failures: i32,
    pub fetched_at: Option<DateTime<Utc>>,
    pub next_at: DateTime<Utc>,
    pub etag: Option<String>,
    pub modified: Option<String>,
}

/// A link taken to be fetched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Due {
    pub calendar: Calendar,
    pub failures: i32,
    pub etag: Option<String>,
    pub modified: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Settled {
    Fetched {
        events: Vec<Event>,
        /// What to say beside them, such as time zones read as UTC.
        note: Option<String>,
        etag: Option<String>,
        modified: Option<String>,
        /// What a CalDAV calendar's resources now are; a link has none.
        items: Option<Vec<Item>>,
        at: DateTime<Utc>,
        next_at: DateTime<Utc>,
    },
    Unchanged {
        at: DateTime<Utc>,
        next_at: DateTime<Utc>,
    },
    Failed {
        error: String,
        next_at: DateTime<Utc>,
    },
}

/// One occurrence of a Mac calendar as Desk.app last sent it: the Mac
/// expands repeats itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mirrored {
    /// The iCalendar UID, which the same event has in every calendar app.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uid: Option<String>,
    /// The original start of an occurrence of a repeating event.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub occurrence: Option<DateTime<Utc>>,
    pub event: Event,
}

impl Mirrored {
    /// What names it among its calendar's: its event and its start.
    pub fn key(&self) -> String {
        format!(
            "{}/{}",
            self.event.id,
            self.occurrence
                .unwrap_or_else(|| self.event.when.key())
                .timestamp()
        )
    }
}

/// The stretch of a Mac calendar Desk.app last sent, and when.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Synced {
    pub calendar: Uuid,
    pub from: DateTime<Utc>,
    pub to: DateTime<Utc>,
    pub at: DateTime<Utc>,
}

/// One resource of a CalDAV calendar as last fetched: where it is, its
/// version, the UID of the event it holds, and the time zones it names
/// that aren't known.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Item {
    pub href: String,
    pub etag: String,
    pub uid: String,
    #[serde(default)]
    pub unknown: Vec<String>,
}

#[async_trait]
/// Its [`OwnedRows`] hand on calendars and views: a view name the one
/// merged into has taken gets the next free one, and a calendar they
/// already have stays theirs.
pub trait CalendarStore: OwnedRows {
    /// The owner's calendars, in order.
    async fn calendars(&self, owner: &str) -> Result<Vec<Calendar>>;
    /// Adds a calendar last in the owner's order; a link's data is due at
    /// once.
    async fn add(&self, new: &NewCalendar, at: DateTime<Utc>) -> Result<Result<Calendar, Refused>>;
    async fn change(
        &self,
        owner: &str,
        id: Uuid,
        change: &Change,
        at: DateTime<Utc>,
    ) -> Result<Option<Calendar>>;
    /// Removes the owner's calendar, its events and what its link gave,
    /// and takes it out of their views; whether it was there.
    async fn remove(&self, owner: &str, id: Uuid) -> Result<bool>;
    /// The events of `calendars` that may fall within `[from, to)`: those
    /// that do, give or take a day, every series that starts before `to`,
    /// and the changed occurrences of those series.
    async fn events(
        &self,
        calendars: &[Uuid],
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> Result<Vec<Kept>>;
    /// The event `id` of `calendar`, with its changed occurrences when it
    /// is a series.
    async fn series(&self, calendar: Uuid, id: Uuid) -> Result<Vec<Kept>>;
    /// Makes `writes` to the owner's Desk calendar `calendar`, all or none;
    /// what was inserted or updated, as kept.
    async fn apply(
        &self,
        owner: &str,
        calendar: Uuid,
        writes: &[Write],
        at: DateTime<Utc>,
    ) -> Result<Result<Vec<Kept>, Refused>>;
    async fn views(&self, owner: &str) -> Result<Vec<SavedView>>;
    /// Keeps a view: a new one when `id` is none.
    async fn save_view(
        &self,
        owner: &str,
        id: Option<Uuid>,
        name: &str,
        calendars: &[Uuid],
        at: DateTime<Utc>,
    ) -> Result<Result<SavedView, Refused>>;
    async fn remove_view(&self, owner: &str, id: Uuid) -> Result<bool>;
    async fn snapshots(&self, calendars: &[Uuid]) -> Result<Vec<Snapshot>>;
    /// Takes up to `limit` links due at `at`, each kept from every other
    /// taker for `lease`.
    async fn take_due(&self, at: DateTime<Utc>, lease: TimeDelta, limit: usize)
        -> Result<Vec<Due>>;
    /// Keeps how a fetch ended and lets the link go; whether what it shows
    /// changed.
    async fn settle(&self, calendar: Uuid, settled: &Settled) -> Result<bool>;
    /// Makes a fetched calendar due at `at`, without waiting for its turn.
    async fn due_now(&self, calendar: Uuid, at: DateTime<Utc>) -> Result<()>;
    /// The resources a CalDAV calendar last gave.
    async fn items(&self, calendar: Uuid) -> Result<Vec<Item>>;
    /// Every owner's calendars of `kind` on this hub.
    async fn every(&self, kind: &str) -> Result<Vec<Calendar>>;
    /// Keeps `events` as all a Mac calendar shows over `synced`; whether
    /// that changed what it shows.
    async fn mirror(&self, synced: &Synced, events: &[Mirrored]) -> Result<bool>;
    /// The kept occurrences of `calendars` that may fall within
    /// `[from, to)`, give or take a day, each with its calendar.
    async fn mirrored(
        &self,
        calendars: &[Uuid],
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> Result<Vec<(Uuid, Mirrored)>>;
    /// The kept occurrence of a Mac calendar its [`Mirrored::key`] names.
    async fn mirrored_at(&self, calendar: Uuid, key: &str) -> Result<Option<Mirrored>>;
    /// When each of `calendars` was last sent from the Mac.
    async fn synced(&self, calendars: &[Uuid]) -> Result<Vec<Synced>>;
    /// Keeps a change the owner made on the screen, on their calendar
    /// `acted.calendar`; whether that calendar is theirs.
    async fn keep_act(&self, owner: &str, acted: &Acted) -> Result<bool>;
    /// The owner's change `id`.
    async fn act(&self, owner: &str, id: Uuid) -> Result<Option<Acted>>;
    /// Keeps how the change `id`, still waiting for the person, ended;
    /// whether it was still waiting.
    async fn end_act(&self, id: Uuid, ended: &Ended, at: DateTime<Utc>) -> Result<bool>;
    /// Takes the owner's change `id`, done at or after `since` and not yet
    /// taken back, to take back: first-wins, so it is taken back once.
    async fn take_undo(
        &self,
        owner: &str,
        id: Uuid,
        since: DateTime<Utc>,
        at: DateTime<Utc>,
    ) -> Result<Option<Acted>>;
    /// Gives the change `id` back to be taken back, when taking it back
    /// failed for a reason that may pass.
    async fn untake_undo(&self, id: Uuid) -> Result<()>;
    /// Ends as failed, saying `said`, every change still waiting that was
    /// asked before `stale`, and forgets every change made before
    /// `before`: the owners of those ended.
    async fn tidy_acts(
        &self,
        stale: DateTime<Utc>,
        said: &str,
        before: DateTime<Utc>,
    ) -> Result<Vec<String>>;
}

/// Tells every Desk of `owner` their calendars changed.
pub(crate) async fn changed(owner: &str) {
    if let Some(push) = crate::session_push::installed() {
        push.signal(DeskSignal::Calendars, Some(owner)).await;
    }
}

static INSTALLED: tokio::sync::OnceCell<Arc<dyn CalendarStore>> =
    tokio::sync::OnceCell::const_new();

pub fn installed() -> Option<Arc<dyn CalendarStore>> {
    INSTALLED.get().cloned()
}

/// Opens the hub's calendars once: Postgres when it is on, else this
/// process's memory.
pub async fn install(config: &WorkforceConfig) -> Option<Arc<dyn CalendarStore>> {
    when::keep_hub_zone(config.timezone.as_deref());
    INSTALLED
        .get_or_try_init(|| open(config))
        .await
        .inspect_err(|e| {
            tracing::warn!(target: "calendars", error = %format!("{e:#}"), "calendars are unavailable");
        })
        .ok()
        .cloned()
}

async fn open(config: &WorkforceConfig) -> Result<Arc<dyn CalendarStore>> {
    #[cfg(feature = "postgres")]
    if let Some(pg) = config.postgres.as_ref().filter(|p| p.enabled) {
        return Ok(Arc::new(postgres::PostgresCalendars::new(pg).await?));
    }
    let _ = config;
    Ok(Arc::new(MemoryCalendars::default()))
}
