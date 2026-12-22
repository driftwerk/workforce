//! Notifications an agent sends the person it works for with `notify`, and
//! how each person wants each agent's: the ledger of every one (who it was
//! for, which agent, what happened to it and when) and the settings the
//! hub enforces for every computer (the mute, quiet hours, the hourly
//! limits, the Slack and voice copies). Kept in Postgres, so every replica
//! reads and writes the same; a hub without it keeps them in this process.

mod memory;
#[cfg(feature = "postgres")]
pub mod postgres;
pub mod promises;
#[cfg(feature = "postgres")]
pub(crate) mod routes;
pub(crate) mod send;

#[cfg(test)]
mod tests;

use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, NaiveTime, TimeDelta, Timelike, Utc};
use eyre::Result;
use serde::{Deserialize, Serialize};
use uuid::Uuid;
use workforce_common::channels::desk::DeskSignal;
use workforce_common::settings::WorkforceConfig;
use workforce_core::desk::{Importance, NoticeOpen};

pub use memory::MemoryNotices;
pub use promises::{Made, NewPromise, Promise, PromiseState};

/// What a hub whose History holds reminders, and lets the person delete
/// from it, says on its link.
pub const HISTORY_FEATURE: &str = "desk.notices.history";

/// The longest title a notification keeps.
pub const TITLE_MAX: usize = 120;
/// The longest body a notification keeps.
pub const BODY_MAX: usize = 1000;
/// How long a notification is kept.
pub const KEPT: TimeDelta = TimeDelta::days(30);
/// How long a key the agent named makes a notification sent again one.
pub const NAMED_KEY_HOLDS: TimeDelta = TimeDelta::hours(24);
/// How long the same notification, unkeyed, sent again is one.
pub const SAME_HOLDS: TimeDelta = TimeDelta::minutes(10);
/// The window the hourly limits count in.
pub const LIMIT_WINDOW: TimeDelta = TimeDelta::hours(1);

/// Why a notification was kept but not popped up.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Held {
    /// It came in the person's quiet hours.
    Quiet,
    /// The person muted the agent's notifications.
    Muted,
    /// The agent was over its hourly limit.
    Limited,
}

impl Held {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Quiet => "quiet",
            Self::Muted => "muted",
            Self::Limited => "limited",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        [Self::Quiet, Self::Muted, Self::Limited]
            .into_iter()
            .find(|h| h.as_str() == s)
    }

    /// Whether one held so still counts toward the agent's hourly limit:
    /// one held for the quiet hours was sent; a muted or limited one wasn't.
    pub const fn counted(self) -> bool {
        matches!(self, Self::Quiet)
    }

    /// Whether one held so waits for the person in their history.
    pub const fn waits(self) -> bool {
        matches!(self, Self::Quiet)
    }

    /// Whether one held so keeps its key: one over the limit reached nobody,
    /// so the same sent again later may.
    pub const fn keyed(self) -> bool {
        !matches!(self, Self::Limited)
    }
}

/// What has happened to a notification since it was sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Unseen,
    /// Seen in the history, or marked seen there, without opening it.
    Seen,
    Opened,
    Dismissed,
}

impl State {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unseen => "unseen",
            Self::Seen => "seen",
            Self::Opened => "opened",
            Self::Dismissed => "dismissed",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        [Self::Unseen, Self::Seen, Self::Opened, Self::Dismissed]
            .into_iter()
            .find(|state| state.as_str() == s)
    }

    /// The state `action` leaves it in, when it moves it: the first Open or
    /// Dismiss wins, and seen only marks one nobody acted on.
    pub const fn after(self, action: Action) -> Option<Self> {
        match (self, action) {
            (Self::Unseen | Self::Seen, Action::Opened) => Some(Self::Opened),
            (Self::Unseen | Self::Seen, Action::Dismissed) => Some(Self::Dismissed),
            (Self::Unseen, Action::Seen) => Some(Self::Seen),
            _ => None,
        }
    }
}

/// What a row of a person's History is: a notification an agent sent with
/// `notify`, or a reminder that fired.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    #[default]
    Notification,
    Reminder,
    /// The popup of an item of the person's Needs you list.
    NeedsYou,
}

impl Kind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Notification => "notification",
            Self::Reminder => "reminder",
            Self::NeedsYou => "needs_you",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        [Self::Notification, Self::Reminder, Self::NeedsYou]
            .into_iter()
            .find(|kind| kind.as_str() == s)
    }
}

/// What the person did with a notification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Opened,
    Dismissed,
    Seen,
}

/// One notification, as the ledger keeps it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Notice {
    pub id: Uuid,
    pub owner: String,
    pub agent_id: String,
    pub kind: Kind,
    pub title: String,
    pub body: String,
    pub open: Option<NoticeOpen>,
    pub importance: Importance,
    pub held: Option<Held>,
    pub state: State,
    pub acted_at: Option<DateTime<Utc>>,
    /// The computer it was opened or dismissed on.
    pub acted_on: Option<String>,
    /// Where in the person's conversation with the agent it was saved.
    pub session_id: Option<String>,
    pub message_id: Option<String>,
    pub created_at: DateTime<Utc>,
    /// When the person deleted it from their History: kept until pruned, so
    /// the agent's limit and its own list of what it sent stand.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub removed_at: Option<DateTime<Utc>>,
    /// The item of the person's Needs you list it pops up.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item: Option<Uuid>,
}

impl Notice {
    /// A reminder that fired at `at` saying `text`, from `agent_id` to
    /// `owner`, as History keeps it: its first line the title, the rest its
    /// body, each within what a notification keeps, with what looks like a
    /// secret redacted and bank details masked.
    pub fn reminder(owner: &str, agent_id: &str, text: &str, at: DateTime<Utc>) -> Self {
        let text = workforce_common::financial::scrubbed(text.trim());
        let (title, body) = text.split_once('\n').unwrap_or((&text, ""));
        let within = |s: &str, most: usize| s.trim().chars().take(most).collect::<String>();
        Self {
            id: Uuid::new_v4(),
            owner: owner.to_string(),
            agent_id: agent_id.to_string(),
            kind: Kind::Reminder,
            title: within(title, TITLE_MAX),
            body: within(body, BODY_MAX),
            open: None,
            importance: Importance::Normal,
            held: None,
            state: State::Unseen,
            acted_at: None,
            acted_on: None,
            session_id: None,
            message_id: None,
            created_at: at,
            removed_at: None,
            item: None,
        }
    }

    /// Whether the person's History shows it: they haven't deleted it.
    pub fn listed(&self) -> bool {
        self.removed_at.is_none()
    }

    /// Whether it waits for the person: it is in their History, nobody has
    /// seen or acted on it, and it was sent or held for their quiet hours.
    pub fn unseen(&self) -> bool {
        self.listed() && self.state == State::Unseen && self.held.is_none_or(Held::waits)
    }

    /// Whether it counts toward its agent's hourly limit: a notification
    /// the agent sent, deleted from History or not.
    pub fn counted(&self) -> bool {
        self.kind == Kind::Notification && self.held.is_none_or(Held::counted)
    }
}

/// A notification to take into the ledger.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewNotice {
    pub owner: String,
    pub agent_id: String,
    /// What makes one sent again the same, while it holds.
    pub key: String,
    pub holds: TimeDelta,
    pub title: String,
    pub body: String,
    pub open: Option<NoticeOpen>,
    pub importance: Importance,
    /// Held already, by the person's mute or quiet hours.
    pub held: Option<Held>,
    /// The end of a promise the person asked for: never held for the
    /// hourly limits.
    pub exempt: bool,
    /// The item of the person's Needs you list it pops up.
    pub item: Option<Uuid>,
    pub at: DateTime<Utc>,
}

impl NewNotice {
    /// What holds it back, with `sent` and `important` already counted in
    /// the last hour: the person's mute, else `limits` (never for an
    /// exempt one), else their quiet hours, so quiet hours never lift the
    /// limit.
    pub fn held_after(&self, limits: Limits, sent: u64, important: u64) -> Option<Held> {
        match self.held {
            Some(Held::Muted) => Some(Held::Muted),
            held if self.exempt => held,
            held => limits
                .exceeded(self.importance, sent, important)
                .then_some(Held::Limited)
                .or(held),
        }
    }

    /// It as the ledger keeps it, held as `held`: one over the limit by its
    /// title alone, so an agent that keeps sending can't fill the ledger.
    pub fn kept(&self, held: Option<Held>) -> Notice {
        let limited = held == Some(Held::Limited);
        Notice {
            id: Uuid::new_v4(),
            owner: self.owner.clone(),
            agent_id: self.agent_id.clone(),
            kind: match self.item {
                Some(_) => Kind::NeedsYou,
                None => Kind::Notification,
            },
            title: self.title.clone(),
            body: if limited {
                String::new()
            } else {
                self.body.clone()
            },
            open: self.open.clone().filter(|_| !limited),
            importance: self.importance,
            held,
            state: State::Unseen,
            acted_at: None,
            acted_on: None,
            session_id: None,
            message_id: None,
            created_at: self.at,
            removed_at: None,
            item: self.item,
        }
    }
}

/// How many notifications an agent may send a person in an hour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub per_hour: u32,
    /// Of those, how many may be important.
    pub important_per_hour: u32,
}

impl Limits {
    /// Whether one of `importance` is over the limits, with `sent` and
    /// `important` already counted in the last hour.
    pub const fn exceeded(self, importance: Importance, sent: u64, important: u64) -> bool {
        sent >= self.per_hour as u64
            || (matches!(importance, Importance::Important)
                && important >= self.important_per_hour as u64)
    }
}

/// What the ledger made of a notification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Admitted {
    /// Taken, held as it says.
    Taken(Box<Notice>),
    /// The same was taken already, as this one.
    Duplicate(Uuid),
}

/// Quiet hours in the person's own time: from is in them, until isn't, and
/// they may run over midnight.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuietHours {
    pub from: NaiveTime,
    pub until: NaiveTime,
}

impl QuietHours {
    pub fn contains(self, at: NaiveTime) -> bool {
        let minutes = |t: NaiveTime| t.hour() * 60 + t.minute();
        let (from, until, at) = (minutes(self.from), minutes(self.until), minutes(at));
        match from <= until {
            true => (from..until).contains(&at),
            false => at >= from || at < until,
        }
    }
}

pub const DEFAULT_PER_HOUR: u32 = 10;
pub const MAX_PER_HOUR: u32 = 60;
pub const DEFAULT_IMPORTANT_PER_HOUR: u32 = 3;
pub const MAX_IMPORTANT_PER_HOUR: u32 = 10;

/// How a person wants one agent's notifications, as the hub enforces them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct NoticePrefs {
    pub muted: bool,
    /// A copy to the person's Slack DM with the agent.
    pub slack_copy: bool,
    /// Said on the voice device a turn came from.
    pub voice_copy: bool,
    pub quiet: Option<QuietHours>,
    /// Important ones pass the quiet hours.
    pub quiet_important_through: bool,
    pub per_hour: u32,
    pub important_per_hour: u32,
    /// The IANA time zone the quiet hours are in; the agent's when unsaid.
    pub time_zone: Option<String>,
}

impl Default for NoticePrefs {
    fn default() -> Self {
        Self {
            muted: false,
            slack_copy: false,
            voice_copy: true,
            quiet: None,
            quiet_important_through: false,
            per_hour: DEFAULT_PER_HOUR,
            important_per_hour: DEFAULT_IMPORTANT_PER_HOUR,
            time_zone: None,
        }
    }
}

impl NoticePrefs {
    /// These, with the limits within what a person may set and a time zone
    /// that names one.
    pub fn clamped(self) -> Self {
        let per_hour = self.per_hour.clamp(1, MAX_PER_HOUR);
        Self {
            per_hour,
            important_per_hour: self
                .important_per_hour
                .clamp(1, MAX_IMPORTANT_PER_HOUR)
                .min(per_hour),
            time_zone: self
                .time_zone
                .filter(|tz| tz.parse::<chrono_tz::Tz>().is_ok()),
            ..self
        }
    }

    pub const fn limits(&self) -> Limits {
        Limits {
            per_hour: self.per_hour,
            important_per_hour: self.important_per_hour,
        }
    }
}

/// What holds a notification of `importance` back at `local`, the person's
/// own time, as `prefs` say: their mute, else their quiet hours, which an
/// important one passes when they let it.
pub fn held_by(prefs: &NoticePrefs, importance: Importance, local: NaiveTime) -> Option<Held> {
    let passes = importance == Importance::Important && prefs.quiet_important_through;
    match prefs.quiet {
        _ if prefs.muted => Some(Held::Muted),
        Some(quiet) if quiet.contains(local) && !passes => Some(Held::Quiet),
        _ => None,
    }
}

/// What makes a notification sent again the same, and for how long: the
/// key the agent named, else what it says and where it opens.
pub fn key_of(
    named: Option<&str>,
    title: &str,
    body: &str,
    open: Option<&NoticeOpen>,
) -> (String, TimeDelta) {
    match named.map(str::trim).filter(|k| !k.is_empty()) {
        Some(key) => (format!("key:{key}"), NAMED_KEY_HOLDS),
        None => {
            let open = open.map(|o| serde_json::to_string(o).unwrap_or_default());
            let said = format!("{title}\n{body}\n{}", open.unwrap_or_default());
            (
                format!("same:{}", blake3::hash(said.as_bytes()).to_hex()),
                SAME_HOLDS,
            )
        }
    }
}

/// Which of a person's notifications a history page holds.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Show {
    #[default]
    All,
    Unseen,
    Important,
    Held,
}

impl Show {
    pub fn holds(self, notice: &Notice) -> bool {
        match self {
            Self::All => true,
            Self::Unseen => notice.unseen(),
            Self::Important => notice.importance == Importance::Important,
            Self::Held => notice.held.is_some(),
        }
    }
}

/// Where a history page starts: past the notification sent at `at` with `id`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Before {
    pub at: DateTime<Utc>,
    pub id: Uuid,
}

impl Before {
    /// Whether `notice` comes after it, newest first.
    pub fn precedes(self, notice: &Notice) -> bool {
        (notice.created_at, notice.id) < (self.at, self.id)
    }
}

/// A page of a person's history.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Filter {
    pub agent: Option<String>,
    /// Only these agents', when said.
    pub among: Option<Vec<String>>,
    pub kind: Option<Kind>,
    pub show: Show,
    pub before: Option<Before>,
    /// With those the person deleted from their History, as the agent that
    /// sent them still sees them.
    pub removed: bool,
    pub limit: usize,
}

impl Filter {
    pub fn holds(&self, notice: &Notice) -> bool {
        self.agent.as_ref().is_none_or(|a| *a == notice.agent_id)
            && self
                .among
                .as_ref()
                .is_none_or(|a| a.contains(&notice.agent_id))
            && self.kind.is_none_or(|k| k == notice.kind)
            && (self.removed || notice.listed())
            && self.show.holds(notice)
            && self.before.is_none_or(|b| b.precedes(notice))
    }
}

#[async_trait]
pub trait NoticeStore: Send + Sync {
    /// Takes `notice` into the ledger, unless the same was taken while its
    /// key holds, held as [`NewNotice::held_after`] says for the agent's
    /// last hour: the promises it made, and the notifications it sent but
    /// their endings, which the making counted. One taker at a time per
    /// person and agent, on every replica.
    async fn admit(&self, notice: &NewNotice, limits: Limits) -> Result<Admitted>;
    /// Keeps `notice` as it is, outside any key or limit: a reminder that
    /// fired. Once per id: a firing made again keeps its first row.
    async fn record(&self, notice: &Notice) -> Result<()>;
    /// Notes where in the conversation notification `id` was saved.
    async fn placed(&self, id: Uuid, session_id: &str, message_id: &str) -> Result<()>;
    /// Takes back notification `id` of `owner`, which reached them nowhere,
    /// with its key, so sending it again is not a duplicate.
    async fn withdraw(&self, owner: &str, id: Uuid) -> Result<()>;
    /// `owner`'s popups of Needs you items nobody has opened or dismissed
    /// yet: each one's id and its item's.
    async fn open_items(&self, owner: &str) -> Result<Vec<(Uuid, Uuid)>>;
    /// `owner`'s notifications among `ids`.
    async fn states(&self, owner: &str, ids: &[Uuid]) -> Result<Vec<Notice>>;
    /// A page of `owner`'s notifications, newest first.
    async fn list(&self, owner: &str, filter: &Filter) -> Result<Vec<Notice>>;
    /// How many of `owner`'s notifications (from `agent`, when one is
    /// given) wait for them.
    async fn unseen(&self, owner: &str, agent: Option<&str>) -> Result<u64>;
    /// Notes what `owner` did with notification `id`, on computer `on`:
    /// it as it now stands, and whether it moved; `None` when it is none of
    /// theirs.
    async fn act(
        &self,
        owner: &str,
        id: Uuid,
        action: Action,
        on: Option<&str>,
        at: DateTime<Utc>,
    ) -> Result<Option<(Notice, bool)>>;
    /// Marks every one of `owner`'s (from `agent`, when named) seen; how
    /// many it marked.
    async fn seen_all(&self, owner: &str, agent: Option<&str>, at: DateTime<Utc>) -> Result<u64>;
    /// Deletes `owner`'s notification `id` from their History at `at`;
    /// whether it was there.
    async fn remove(&self, owner: &str, id: Uuid, at: DateTime<Utc>) -> Result<bool>;
    /// Deletes every one of `owner`'s (from `agent`, when named) from their
    /// History at `at`; how many it deleted.
    async fn remove_all(&self, owner: &str, agent: Option<&str>, at: DateTime<Utc>) -> Result<u64>;
    async fn prefs(&self, owner: &str, agent_id: &str) -> Result<NoticePrefs>;
    async fn set_prefs(&self, owner: &str, agent_id: &str, prefs: &NoticePrefs) -> Result<()>;
    /// Deletes notifications older than [`KEPT`] at `now`, keys that no
    /// longer hold, and promises that ended longer than [`KEPT`] ago; how
    /// many notifications went.
    async fn prune(&self, now: DateTime<Utc>) -> Result<u64>;
    /// Everyone with notifications, settings or promises, and how many rows
    /// each.
    async fn people(&self) -> Result<Vec<(String, u64)>>;
    /// How many rows `owner` has.
    async fn held(&self, owner: &str) -> Result<u64>;
    /// Moves what `from` has to `into`, keeping `into`'s own settings for an
    /// agent both set, and `into`'s own of a promise both wait on
    /// ([`promises::Promise::waits_alike`]); the check jobs of the promises
    /// it folded away, which nothing waits on any more.
    async fn reassign(&self, from: &str, into: &str) -> Result<Vec<String>>;
    /// Deletes everything `owner` has.
    async fn forget(&self, owner: &str) -> Result<()>;
    /// Keeps `new`, unless the same promise ([`promises::Promise::same`])
    /// waits already, its agent has `most` waiting for them, or
    /// making it would put the agent over `limits`: it counts as the one
    /// notification its ending is. Under [`NoticeStore::admit`]'s taker.
    async fn make(&self, new: &NewPromise, most: usize, limits: Limits) -> Result<Made>;
    /// `owner`'s promise `id`.
    async fn promise(&self, owner: &str, id: Uuid) -> Result<Option<Promise>>;
    /// `owner`'s promises (from `agent`, when named): the waiting ones
    /// first, newest first, then the ended ones, latest ended first.
    async fn promises(
        &self,
        owner: &str,
        agent: Option<&str>,
        limit: usize,
    ) -> Result<Vec<Promise>>;
    /// Notes the scheduler job that checks promise `id`.
    async fn checked_by(&self, id: Uuid, job_id: &str) -> Result<()>;
    /// Takes up to `limit` waiting promises due at `at`, each kept from
    /// every other taker for `lease`: one taker at a time, on every replica.
    async fn take_due(
        &self,
        at: DateTime<Utc>,
        lease: TimeDelta,
        limit: usize,
    ) -> Result<Vec<Promise>>;
    /// Lets waiting promise `id` go, to be looked at again at `next_at`,
    /// with `failures` reads in a row failed.
    async fn again(&self, id: Uuid, failures: i32, next_at: DateTime<Utc>) -> Result<()>;
    /// Ends promise `id` as `state` says, when it still waits: it as it
    /// ended, or `None` when something else ended it first.
    async fn end_promise(
        &self,
        id: Uuid,
        state: PromiseState,
        outcome: &str,
        notice_id: Option<Uuid>,
        at: DateTime<Utc>,
    ) -> Result<Option<Promise>>;
    /// Cancels `owner`'s waiting promise `id` (`agent`'s, when named): it as
    /// it ended, or `None` when there's no such waiting promise of theirs.
    async fn cancel_promise(
        &self,
        owner: &str,
        agent: Option<&str>,
        id: Uuid,
        outcome: &str,
        at: DateTime<Utc>,
    ) -> Result<Option<Promise>>;
}

/// Tells every Desk of `owner`'s that their notifications or promises
/// changed.
pub(crate) async fn changed(owner: &str) {
    if let Some(push) = crate::session_push::installed() {
        push.signal(DeskSignal::Notices, Some(owner)).await;
    }
}

/// How often notifications past [`KEPT`] are deleted.
const PRUNE_EVERY: std::time::Duration = std::time::Duration::from_secs(3600);

static INSTALLED: tokio::sync::OnceCell<Arc<dyn NoticeStore>> = tokio::sync::OnceCell::const_new();

/// The hub's store, once [`install`] opened it.
pub fn installed() -> Option<Arc<dyn NoticeStore>> {
    INSTALLED.get().cloned()
}

/// Opens the hub's store once: Postgres when it is on, else this process's
/// memory. From then on it deletes what is past [`KEPT`], on every replica
/// alike (a delete by age, so running it twice is harmless). `None` when
/// Postgres is on but the store can't be opened (said in the log).
pub async fn install(config: &WorkforceConfig) -> Option<Arc<dyn NoticeStore>> {
    INSTALLED
        .get_or_try_init(|| async {
            let store = open(config).await?;
            let pruned = Arc::clone(&store);
            tokio::spawn(async move {
                let mut every = tokio::time::interval(PRUNE_EVERY);
                loop {
                    every.tick().await;
                    if let Err(e) = pruned.prune(Utc::now()).await {
                        tracing::warn!(target: "notices", error = %format!("{e:#}"), "pruning old notifications failed");
                    }
                }
            });
            Ok::<_, eyre::Report>(store)
        })
        .await
        .inspect_err(|e| {
            tracing::warn!(target: "notices", error = %format!("{e:#}"), "notification store unavailable; agents can't notify anyone");
        })
        .ok()
        .cloned()
}

async fn open(config: &WorkforceConfig) -> Result<Arc<dyn NoticeStore>> {
    #[cfg(feature = "postgres")]
    if let Some(pg) = config.postgres.as_ref().filter(|p| p.enabled) {
        return Ok(Arc::new(postgres::PostgresNotices::new(pg).await?));
    }
    let _ = config;
    Ok(Arc::new(MemoryNotices::default()))
}
