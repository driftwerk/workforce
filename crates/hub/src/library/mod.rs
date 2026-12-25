//! The Library: feeds, widgets and apps agents make for a person, each kept
//! as versions, a draft until published. A feed's latest data is kept
//! beside it, fetched by one replica at a time and shared by all of them,
//! and every Desk watching it is told when it changes.

pub mod act;
pub mod app;
pub mod builtin;
pub mod dashboard;
pub mod dashboard_tools;
pub mod feed;
pub mod frame;
pub mod inline;
pub mod memory;
pub mod ops;
#[cfg(feature = "postgres")]
pub mod postgres;
pub mod refresh;
#[cfg(feature = "postgres")]
pub mod routes;
#[cfg(feature = "postgres")]
pub mod streams;
pub mod tools;
pub mod widget;

#[cfg(test)]
mod tests;

use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, TimeDelta, Utc};
use eyre::Result;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;
use workforce_common::channels::desk::DeskSignal;
use workforce_common::settings::WorkforceConfig;

pub use dashboard::{Clash, Dashboard, Plan, Renew};
pub use frame::Frame;
pub use memory::MemoryLibrary;

/// What a hub whose apps' actions run with a click says on its link.
pub const APPS_FEATURE: &str = "desk.library_apps";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Feed,
    Widget,
    App,
}

impl Kind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Feed => "feed",
            Self::Widget => "widget",
            Self::App => "app",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        [Self::Feed, Self::Widget, Self::App]
            .into_iter()
            .find(|k| k.as_str() == s)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Draft,
    Published,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Entry {
    pub id: Uuid,
    pub owner: String,
    pub kind: Kind,
    pub name: String,
    pub description: String,
    pub shared: bool,
    pub agent: String,
    pub head: i32,
    pub published: Option<i32>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl Entry {
    pub const fn status(&self) -> Status {
        match self.published {
            Some(_) => Status::Published,
            None => Status::Draft,
        }
    }

    /// The version others see and feeds run: the published one, else the
    /// latest draft.
    pub fn live(&self) -> i32 {
        self.published.unwrap_or(self.head)
    }

    pub fn readable_by(&self, person: &str) -> bool {
        self.owner == person || self.shared
    }

    /// The version `reader` is shown when they ask for `asked`: its owner,
    /// any of theirs; everyone else, the live one.
    pub fn shown_version(&self, reader: &str, asked: i32) -> i32 {
        match self.owner == reader && (1..=self.head).contains(&asked) {
            true => asked,
            false => self.live(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Version {
    pub entry: Uuid,
    pub version: i32,
    pub spec: Value,
    pub note: String,
    pub agent: String,
    pub made_at: DateTime<Utc>,
}

/// One tool call an app's action makes, its templates bound.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Call {
    pub tool: String,
    pub args: Value,
}

/// What a person's click on an app's action did, kept while it can be
/// undone: the calls it made and, for those that ran, the calls that put
/// them back.
#[derive(Debug, Clone, PartialEq)]
pub struct ActionLog {
    pub id: Uuid,
    pub owner: String,
    pub app: Uuid,
    pub version: i32,
    pub action: String,
    pub agent: String,
    pub calls: Vec<Call>,
    pub undo: Vec<Call>,
    pub done_at: DateTime<Utc>,
}

/// A save: a new entry when `id` is none, else a new version of it.
#[derive(Debug, Clone, PartialEq)]
pub struct Draft {
    pub id: Option<Uuid>,
    pub owner: String,
    pub kind: Kind,
    pub name: String,
    pub description: String,
    pub shared: bool,
    pub agent: String,
    pub spec: Value,
    pub note: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refused {
    NameTaken(String),
    Missing,
}

impl Refused {
    pub fn said(&self, kind: Kind) -> String {
        match self {
            Self::NameTaken(name) => format!(
                "There's already a {} called \"{name}\"; pass its id to change it, or choose another name.",
                kind.as_str()
            ),
            Self::Missing => format!("There's no such {} of yours in the Library.", kind.as_str()),
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct Filter {
    pub kind: Option<Kind>,
    pub status: Option<Status>,
    pub search: Option<String>,
}

impl Filter {
    pub fn holds(&self, entry: &Entry, spec: &Value) -> bool {
        self.kind.is_none_or(|k| k == entry.kind)
            && self.status.is_none_or(|s| s == entry.status())
            && self.search.as_deref().is_none_or(|q| {
                let q = q.to_lowercase();
                [entry.name.as_str(), entry.description.as_str()]
                    .iter()
                    .any(|text| text.to_lowercase().contains(&q))
                    || spec.to_string().to_lowercase().contains(&q)
            })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Snapshot {
    pub feed: Uuid,
    pub version: i32,
    pub frame: Option<Frame>,
    pub fingerprint: Option<String>,
    pub error: Option<String>,
    /// The wasm skill whose tools grant its last run waited for.
    pub needs_grant: Option<String>,
    pub failures: i32,
    pub sealed_scopes: Vec<String>,
    pub fetched_at: Option<DateTime<Utc>>,
    pub next_at: DateTime<Utc>,
}

impl Snapshot {
    /// Whether a refresh is on its way: due, and someone watches it.
    pub fn refreshing(&self, at: DateTime<Utc>, watched: bool) -> bool {
        watched && self.next_at <= at
    }
}

impl Settled {
    /// The wasm skill whose tools grant it waits for, when it does.
    pub fn needs_grant(&self) -> Option<&str> {
        match self {
            Self::Failed { needs_grant, .. } => needs_grant.as_deref(),
            Self::Fetched { .. } | Self::Waiting { .. } => None,
        }
    }
}

/// A dashboard of `owner`'s on this hub placing `item`, one of this hub's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Placed {
    pub item: Uuid,
    pub dashboard: Uuid,
    pub owner: String,
    pub name: String,
}

/// A feed taken to be refreshed: its entry and the spec of the version due.
#[derive(Debug, Clone, PartialEq)]
pub struct Due {
    pub entry: Entry,
    pub spec: Value,
    pub failures: i32,
}

/// How a refresh ended.
#[derive(Debug, Clone, PartialEq)]
pub enum Settled {
    Fetched {
        frame: Frame,
        sealed_scopes: Vec<String>,
        fetched_at: DateTime<Utc>,
        next_at: DateTime<Utc>,
    },
    Failed {
        error: String,
        /// The wasm skill whose tools grant from the feed's owner it waits
        /// for, when that is why.
        needs_grant: Option<String>,
        next_at: DateTime<Utc>,
    },
    /// It couldn't run yet, through no fault of its own (its inputs have
    /// no data, its owner is suspended): not counted as a failure.
    Waiting {
        error: String,
        next_at: DateTime<Utc>,
    },
}

#[async_trait]
pub trait LibraryStore: crate::identity_lifecycle::OwnedRows {
    /// Keeps `draft` as the entry's newest version at `at`: a new entry, or
    /// the next version of the owner's entry `draft.id`. One saver at a time
    /// per entry, on every replica. A feed's data is due again at once.
    async fn save(&self, draft: &Draft, at: DateTime<Utc>) -> Result<Result<Entry, Refused>>;
    async fn entry(&self, id: Uuid) -> Result<Option<Entry>>;
    /// The entries of `ids` there are, each with its live version's spec.
    async fn live(&self, ids: &[Uuid]) -> Result<Vec<(Entry, Value)>>;
    async fn version(&self, id: Uuid, version: i32) -> Result<Option<Version>>;
    /// The first `limit` entries `reader` may read that `filter` holds,
    /// newest first.
    async fn list(&self, reader: &str, filter: &Filter, limit: usize) -> Result<Vec<Entry>>;
    /// Points the owner's entry `id` at `version` (`None`: back to draft).
    async fn publish(
        &self,
        owner: &str,
        id: Uuid,
        version: Option<i32>,
        at: DateTime<Utc>,
    ) -> Result<Option<Entry>>;
    /// Removes the owner's entry `id`; whether it was there.
    async fn delete(&self, owner: &str, id: Uuid, at: DateTime<Utc>) -> Result<bool>;
    async fn snapshots(&self, feeds: &[Uuid]) -> Result<Vec<Snapshot>>;
    /// `person` watches `feeds` until `until`.
    async fn watch(&self, feeds: &[Uuid], person: &str, until: DateTime<Utc>) -> Result<()>;
    /// Who watches `feed` at `at`.
    async fn watchers(&self, feed: Uuid, at: DateTime<Utc>) -> Result<Vec<String>>;
    /// Takes up to `limit` feeds due at `at` that someone watches, or that
    /// refresh on a schedule and a dashboard on this hub shows (with what
    /// they read through), each kept from every other taker for `lease`.
    async fn take_due(&self, at: DateTime<Utc>, lease: TimeDelta, limit: usize)
        -> Result<Vec<Due>>;
    /// Keeps how the refresh of `feed`'s `version` ended, and lets it go;
    /// whether its data changed. A refresh of a version since replaced
    /// keeps nothing.
    async fn settle(&self, feed: Uuid, version: i32, settled: &Settled) -> Result<bool>;
    /// Makes `feeds`' data due at `at`, unless it is due sooner.
    async fn due_now(&self, feeds: &[Uuid], at: DateTime<Utc>) -> Result<()>;
    /// Keeps what a click on an app's action did.
    async fn log_action(&self, log: &ActionLog) -> Result<()>;
    /// Takes `owner`'s click `id` to be undone at `at`, when it was made
    /// since `since` and nobody has taken it yet: on every replica, one
    /// taker at a time.
    async fn claim_undo(
        &self,
        owner: &str,
        id: Uuid,
        since: DateTime<Utc>,
        at: DateTime<Utc>,
    ) -> Result<Option<ActionLog>>;
    /// Gives click `id` back to be undone again, with only `left` to put
    /// back; with nothing left it stays undone.
    async fn undo_left(&self, id: Uuid, left: &[Call]) -> Result<()>;
    /// Deletes watches that ended, and clicks made, before `before`; how
    /// many.
    async fn prune(&self, before: DateTime<Utc>) -> Result<u64>;
    /// The feeds waiting for `skill`'s tools grant, `owner`'s alone when
    /// named, are due at `at`, their backoff forgotten; how many.
    async fn granted(&self, skill: &str, owner: Option<&str>, at: DateTime<Utc>) -> Result<u64>;
    /// The owner's dashboards, by name.
    async fn dashboards(&self, owner: &str) -> Result<Vec<Dashboard>>;
    async fn dashboard(&self, owner: &str, id: Uuid) -> Result<Option<Dashboard>>;
    /// Keeps `plan` at `at`: as a new dashboard of the owner's when `at_revision`
    /// is none, else as their dashboard `id` when it is still at `revision`.
    /// One saver at a time per owner, on every replica.
    async fn save_dashboard(
        &self,
        owner: &str,
        at_revision: Option<(Uuid, i32)>,
        plan: &Plan,
        at: DateTime<Utc>,
    ) -> Result<Result<Dashboard, Clash>>;
    /// Gives the owner `plan` at `at` as their Overview, once, on every
    /// replica: never again after they were given it, even once they removed
    /// it, and a dashboard of theirs already called by its name, in any case,
    /// is kept as it is and counts as given. The dashboard kept, if one was.
    async fn start_dashboards(
        &self,
        owner: &str,
        plan: &Plan,
        at: DateTime<Utc>,
    ) -> Result<Option<Dashboard>>;
    /// Brings the owner up to edition `edition` of the built-in dashboards,
    /// once, on every replica: when they were marked at an older one, what
    /// `renew` makes of the Overview they were given from it is kept at the
    /// revision it was read at, and they're marked at `edition` either way.
    /// Nothing for someone never started, nor for an Overview of their own
    /// making. The dashboard renewed, if one was.
    async fn renew_dashboards(
        &self,
        owner: &str,
        edition: i32,
        renew: Renew,
        at: DateTime<Utc>,
    ) -> Result<Option<Dashboard>>;
    /// Removes the owner's dashboard `id`; whether it was there.
    async fn delete_dashboard(&self, owner: &str, id: Uuid) -> Result<bool>;
    /// Every dashboard placing any of `items`, which are this hub's.
    async fn placing(&self, items: &[Uuid]) -> Result<Vec<Placed>>;
}

/// The name `name` takes when its owner already has it: "name (2)" and on.
pub fn free_name(name: &str, taken: &[String]) -> String {
    let lower: Vec<String> = taken.iter().map(|t| t.to_lowercase()).collect();
    (1..)
        .map(|n| match n {
            1 => name.to_string(),
            n => format!("{name} ({n})"),
        })
        .find(|candidate| !lower.contains(&candidate.to_lowercase()))
        .unwrap_or_else(|| name.to_string())
}

/// Tells every Desk of `people` that their Library, or what they watch in
/// it, changed.
pub(crate) async fn changed(people: &[String]) {
    if let Some(push) = crate::session_push::installed() {
        for person in people {
            push.signal(DeskSignal::Library, Some(person)).await;
        }
    }
}

/// `skill` may now call its tools for `owner` (for everyone, when none): the
/// feeds that waited for that are fetched again at once.
pub(crate) async fn granted(skill: &str, owner: Option<&str>) {
    let Some(store) = installed() else {
        return;
    };
    if let Err(e) = store.granted(skill, owner, Utc::now()).await {
        tracing::warn!(target: "library", %skill, error = %format!("{e:#}"), "the feeds waiting for a skill's grant weren't made due; they're fetched on their own schedule");
    }
}

const PRUNE_EVERY: std::time::Duration = std::time::Duration::from_secs(3600);
const KEPT_FOR: TimeDelta = TimeDelta::days(1);

static INSTALLED: tokio::sync::OnceCell<Arc<dyn LibraryStore>> = tokio::sync::OnceCell::const_new();

pub fn installed() -> Option<Arc<dyn LibraryStore>> {
    INSTALLED.get().cloned()
}

/// Opens the hub's Library once, its built-in items beside what it keeps:
/// Postgres when it is on, else this process's memory. From then on it
/// deletes old watches and clicks hourly on every replica alike (by age, so
/// twice is harmless).
pub async fn install(config: &WorkforceConfig) -> Option<Arc<dyn LibraryStore>> {
    INSTALLED
        .get_or_try_init(|| async {
            let store: Arc<dyn LibraryStore> = Arc::new(builtin::Builtins::over(open(config).await?));
            let pruned = Arc::clone(&store);
            tokio::spawn(async move {
                let mut every = tokio::time::interval(PRUNE_EVERY);
                loop {
                    every.tick().await;
                    if let Err(e) = pruned.prune(Utc::now() - KEPT_FOR).await {
                        tracing::warn!(target: "library", error = %format!("{e:#}"), "pruning old feed watches and clicks failed");
                    }
                }
            });
            Ok::<_, eyre::Report>(store)
        })
        .await
        .inspect_err(|e| {
            tracing::warn!(target: "library", error = %format!("{e:#}"), "the Library is unavailable; agents can't make feeds, widgets or apps");
        })
        .ok()
        .cloned()
}

async fn open(config: &WorkforceConfig) -> Result<Arc<dyn LibraryStore>> {
    #[cfg(feature = "postgres")]
    if let Some(pg) = config.postgres.as_ref().filter(|p| p.enabled) {
        return Ok(Arc::new(postgres::PostgresLibrary::new(pg).await?));
    }
    let _ = config;
    Ok(Arc::new(MemoryLibrary::default()))
}
