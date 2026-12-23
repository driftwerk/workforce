//! When the hub-wide code indexing pass is due, kept where every replica
//! and every restart sees it (DW-1004).
//!
//! The pass used to run on a sleep started at boot, so each restart put it
//! off another full interval, and a replica that was not leader when its
//! sleep ended waited another. Now the time of the last completed pass is
//! kept in a slot — one row in the telemetry schema on `[postgres]`, shared
//! by the replicas; a file under the data dir on a hub without Postgres,
//! which is single-instance — and the leader checks every [`CHECK_EVERY`]
//! whether a pass is due, claiming the slot before it runs one.
//!
//! The claim is a lease, renewed while the pass runs: no other replica
//! starts a pass meanwhile, and a pass whose hub died is claimed again once
//! the lease runs out. A failed pass is not counted as completed and is
//! tried again after [`RETRY_AFTER`], not at once.
//!
//! A verified GitHub push asks for a pass on whichever replica it reaches
//! ([`PassSchedule::request`], DW-774): the leader's next check finds it due,
//! at most once every [`REQUEST_SPACING`], and one pass serves every push
//! made before it was claimed, unless it left a repo unindexed
//! ([`PassSchedule::served`]).

use std::collections::BTreeSet;
use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use eyre::{Context, Result};
use tracing::{debug, info, warn};

use super::global_index::{PassReport, TargetOutcome};
use super::pass_state::PassRunOutcome;

/// How often the leader asks whether a pass is due: so soon after boot and
/// soon after taking leadership.
pub const CHECK_EVERY: Duration = Duration::from_secs(60);

/// How long a claim holds the slot without being renewed. A pass renews it
/// every fifth of this; a hub that dies mid-pass leaves it to run out.
pub const LEASE: Duration = Duration::from_secs(10 * 60);

/// How long after a failed pass the next is tried (never longer than the
/// interval itself).
pub const RETRY_AFTER: Duration = Duration::from_secs(30 * 60);

/// How long after a completed pass a requested one may start (never longer
/// than the interval itself), so that steady pushes don't run passes back to
/// back.
pub const REQUEST_SPACING: Duration = Duration::from_secs(5 * 60);

/// How long after a draining hub stops its pass the slot frees: past the
/// repo lease it leaves behind going stale, so the next leader's pass indexes
/// that repo rather than skipping it.
pub const DRAIN_HANDOFF: Duration =
    Duration::from_secs(workforce_codebase_knowledge::lease::STALE_THRESHOLD.as_secs() + 30);

/// Pool size for the slot's own pool: running the telemetry migrations holds
/// one connection for their lock and asks for another.
const SLOT_POOL_SIZE: usize = 2;

/// What the slot keeps: when a pass last completed, when the next may be
/// claimed (a running pass's lease, or a failed one's backoff), and whether
/// one was requested that no completed pass has served.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SlotState {
    pub last_completed_at: Option<DateTime<Utc>>,
    pub not_before: Option<DateTime<Utc>>,
    pub requested: bool,
}

/// The shared record of the pass. Every time is the caller's.
#[async_trait]
pub trait PassSlot: Send + Sync {
    async fn state(&self) -> Result<SlotState>;

    /// Ask for a pass. Leaves a running pass's claim and a failed one's
    /// backoff as they are.
    async fn request(&self, now: DateTime<Utc>) -> Result<()>;

    /// Take the slot for `token` until `lease_until` when it is free
    /// (`not_before <= now`) and no pass has completed after
    /// `completed_before`, or after `requested_completed_before` when one is
    /// requested. Returns the requests made so far, for [`Self::completed`];
    /// `None` when not due or held.
    async fn claim(
        &self,
        token: &str,
        now: DateTime<Utc>,
        lease_until: DateTime<Utc>,
        completed_before: DateTime<Utc>,
        requested_completed_before: DateTime<Utc>,
    ) -> Result<Option<i64>>;

    /// Hold the slot until `lease_until`, if `token` still holds it.
    async fn renew(&self, token: &str, lease_until: DateTime<Utc>) -> Result<bool>;

    /// A pass completed at `at`, serving the first `served` requests.
    /// Frees the slot if `token` still holds it.
    async fn completed(&self, token: &str, at: DateTime<Utc>, served: i64) -> Result<()>;

    /// No pass completed: free the slot from `retry_at`, if `token` still
    /// holds it.
    async fn release(&self, token: &str, retry_at: DateTime<Utc>) -> Result<()>;
}

/// What one check did.
#[derive(Debug)]
pub enum Tick {
    /// This replica is not the leader.
    NotLeader,
    /// No pass is due, a failed one is backing off, or another replica's
    /// pass holds the slot.
    NotDue,
    /// A pass ran and completed.
    Completed(PassReport),
    /// A pass ran and failed; not counted, tried again later.
    Failed(String),
    /// A pass started on this hub by hand was already running.
    Busy,
    /// The slot could not be read or claimed.
    SlotError(String),
    /// The hub is draining: the pass was stopped and the slot freed after
    /// [`DRAIN_HANDOFF`], so the next leader need not wait out the lease. Not
    /// counted as completed.
    Stopped,
}

/// The clock the schedule reads: given, so that a test can say.
pub type Clock = Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>;

pub struct PassSchedule {
    slot: Arc<dyn PassSlot>,
    interval: Duration,
    clock: Clock,
    /// The requests this hub's last completed pass had seen, and the repos
    /// that failed in it.
    last_failed: parking_lot::Mutex<(i64, BTreeSet<String>)>,
}

impl PassSchedule {
    pub fn new(slot: Arc<dyn PassSlot>, interval: Duration) -> Self {
        Self::with_clock(slot, interval, Arc::new(Utc::now))
    }

    pub fn with_clock(slot: Arc<dyn PassSlot>, interval: Duration, clock: Clock) -> Self {
        Self {
            slot,
            interval,
            clock,
            last_failed: parking_lot::Mutex::default(),
        }
    }

    /// The slot on `[postgres]` when it is enabled, else in a file under
    /// the data dir; logs when the last pass completed and the next is due.
    pub async fn open(
        config: &workforce_common::settings::WorkforceConfig,
        interval: Duration,
    ) -> Result<Self> {
        let slot: Arc<dyn PassSlot> = match config.postgres.clone().filter(|p| p.enabled) {
            Some(pg) => PostgresPassSlot::open(pg).await?,
            None => Arc::new(LocalPassSlot::open(
                PathBuf::from(&config.hub.data_dir)
                    .join("knowledge")
                    .join("pass_slot.json"),
            )?),
        };
        let schedule = Self::new(slot, interval);
        let state = schedule.slot.state().await?;
        let due = state
            .last_completed_at
            .map(|at| {
                at + chrono_dur(if state.requested {
                    REQUEST_SPACING.min(interval)
                } else {
                    interval
                })
            })
            .max(state.not_before);
        info!(
            last_completed_at = ?state.last_completed_at,
            next_due_at = ?due,
            requested = state.requested,
            interval_secs = interval.as_secs(),
            "knowledge maintenance schedule opened",
        );
        Ok(schedule)
    }

    /// Ask for a pass, on any replica: the leader runs it.
    pub async fn request(&self) -> Result<()> {
        self.slot.request((self.clock)()).await
    }

    /// Whether a pass is requested that no completed pass has served.
    pub async fn requested(&self) -> Result<bool> {
        Ok(self.slot.state().await?.requested)
    }

    /// How many of the `requests` made before a completed pass it serves: all
    /// of them, or none when it skipped a repo another run was indexing, or a
    /// repo failed that hadn't in the last pass for the same requests. The
    /// next pass tries those again; a repo that fails twice for them is left
    /// to the scheduled passes.
    fn served(&self, report: &PassReport, requests: i64) -> i64 {
        let failed = report
            .targets
            .iter()
            .filter(|t| t.outcome.is_failure())
            .map(|t| t.id.clone())
            .collect();
        let (last_requests, last_failed) =
            std::mem::replace(&mut *self.last_failed.lock(), (requests, failed));
        let serves = report.targets.iter().all(|t| match t.outcome {
            TargetOutcome::Indexed { .. } => true,
            TargetOutcome::AlreadyIndexing => false,
            TargetOutcome::PullFailed { .. } | TargetOutcome::IndexFailed { .. } => {
                last_requests == requests && last_failed.contains(&t.id)
            }
        });
        if serves {
            requests
        } else {
            0
        }
    }

    /// One check: when leader and a pass is due, claim the slot, run `pass`
    /// renewing the claim alongside it, and record how it came out.
    pub async fn tick<F, Fut>(&self, is_leader: bool, pass: F) -> Tick
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<PassRunOutcome>>,
    {
        self.tick_until(is_leader, std::future::pending::<()>(), pass)
            .await
    }

    /// [`Self::tick`], stopping the pass and freeing the slot when `stop`
    /// finishes first (the hub draining).
    pub async fn tick_until<S, F, Fut>(&self, is_leader: bool, stop: S, pass: F) -> Tick
    where
        S: Future<Output = ()>,
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<PassRunOutcome>>,
    {
        if !is_leader {
            return Tick::NotLeader;
        }
        tokio::pin!(stop);
        // Already draining: claim nothing, start nothing.
        if futures::FutureExt::now_or_never(&mut stop).is_some() {
            return Tick::Stopped;
        }
        let token = uuid::Uuid::new_v4().simple().to_string();
        let now = (self.clock)();
        let requests = match self
            .slot
            .claim(
                &token,
                now,
                now + chrono_dur(LEASE),
                now - chrono_dur(self.interval),
                now - chrono_dur(REQUEST_SPACING.min(self.interval)),
            )
            .await
        {
            Ok(Some(requests)) => requests,
            Ok(None) => {
                debug!("knowledge maintenance pass not due");
                return Tick::NotDue;
            }
            Err(e) => return Tick::SlotError(format!("{e:#}")),
        };
        info!("knowledge maintenance pass due — claimed, starting");

        let renew_every = LEASE / 5;
        let mut renew =
            tokio::time::interval_at(tokio::time::Instant::now() + renew_every, renew_every);
        let mut pass = Box::pin(pass());
        // The renewal shares this task with the pass, so it relies on the
        // pass yielding at least once a lease; indexing awaits its I/O and
        // runs parsing on blocking threads, well inside that.
        let ended = loop {
            tokio::select! {
                biased;
                _ = &mut stop => break None,
                out = &mut pass => break Some(out),
                _ = renew.tick() => {
                    let until = (self.clock)() + chrono_dur(LEASE);
                    match self.slot.renew(&token, until).await {
                        Ok(true) => {}
                        Ok(false) => warn!(
                            "knowledge maintenance pass lost its claim on the schedule; finishing anyway",
                        ),
                        Err(e) => warn!(error = %e, "renewing the knowledge maintenance claim failed"),
                    }
                }
            }
        };
        let Some(outcome) = ended else {
            // Dropped first, so the repo lease's heartbeat stops before the
            // hand-off is counted from now. Not at once: that repo's lease
            // stays fresh for STALE_THRESHOLD, and a pass reaching it sooner
            // would skip it and still count as completed.
            drop(pass);
            self.release(&token, (self.clock)() + chrono_dur(DRAIN_HANDOFF))
                .await;
            info!("knowledge maintenance pass stopped — hub draining; slot freed");
            return Tick::Stopped;
        };

        let at = (self.clock)();
        match outcome {
            Ok(PassRunOutcome::Completed(report)) => {
                let served = self.served(&report, requests);
                if let Err(e) = self.slot.completed(&token, at, served).await {
                    warn!(error = %e, "recording the completed knowledge maintenance pass failed");
                }
                Tick::Completed(report)
            }
            Ok(PassRunOutcome::AlreadyInFlight { .. }) | Ok(PassRunOutcome::Started { .. }) => {
                self.release(&token, at + chrono_dur(CHECK_EVERY)).await;
                Tick::Busy
            }
            Err(e) => {
                let wait = RETRY_AFTER.min(self.interval);
                self.release(&token, at + chrono_dur(wait)).await;
                Tick::Failed(format!("{e:#}"))
            }
        }
    }

    async fn release(&self, token: &str, retry_at: DateTime<Utc>) {
        if let Err(e) = self.slot.release(token, retry_at).await {
            warn!(error = %e, "freeing the knowledge maintenance claim failed; it runs out on its own");
        }
    }
}

fn chrono_dur(d: Duration) -> chrono::Duration {
    // Clamped so that adding it to a time cannot overflow.
    chrono::Duration::from_std(d)
        .unwrap_or(chrono::Duration::MAX)
        .min(chrono::Duration::days(100 * 365))
}

/// The hub's one [`PassSchedule`], opened by whichever of the leader's check
/// and a push comes first; a failed opening is tried again by the next.
pub struct SharedPassSchedule {
    config: workforce_common::settings::WorkforceConfig,
    interval: Duration,
    opened: tokio::sync::OnceCell<PassSchedule>,
}

impl SharedPassSchedule {
    pub fn new(config: workforce_common::settings::WorkforceConfig, interval: Duration) -> Self {
        Self {
            config,
            interval,
            opened: tokio::sync::OnceCell::new(),
        }
    }

    pub async fn get(&self) -> Result<&PassSchedule> {
        self.opened
            .get_or_try_init(|| PassSchedule::open(&self.config, self.interval))
            .await
    }
}

/// The slot as one row of the telemetry schema, shared by the replicas.
pub struct PostgresPassSlot {
    pool: workforce_common::postgres::PostgresPool,
}

impl PostgresPassSlot {
    /// A pool of its own on `pg`, the telemetry migrations run.
    pub async fn open(pg: workforce_common::postgres::PostgresConfig) -> Result<Arc<Self>> {
        use workforce_common::postgres::PostgresConfig;
        use workforce_common::telemetry_postgres::PostgresTelemetryStore;
        let pool = PostgresTelemetryStore::build_pool(&PostgresConfig {
            pool_size: SLOT_POOL_SIZE,
            ..pg
        })
        .context("building the knowledge maintenance schedule's pool")?;
        Self::with_pool(pool).await
    }

    /// On a pool whose `search_path` holds the telemetry schema.
    pub async fn with_pool(pool: workforce_common::postgres::PostgresPool) -> Result<Arc<Self>> {
        workforce_common::telemetry_postgres::run_telemetry_migrations(&pool)
            .await
            .context("ensuring the knowledge maintenance schedule exists")?;
        Ok(Arc::new(Self { pool }))
    }
}

#[async_trait]
impl PassSlot for PostgresPassSlot {
    async fn state(&self) -> Result<SlotState> {
        let conn = self.pool.get().await?;
        let row = conn
            .query_opt(
                "SELECT last_completed_at, not_before, requests > requests_served
                 FROM knowledge_pass_slot",
                &[],
            )
            .await
            .context("reading the knowledge maintenance schedule")?;
        Ok(row
            .map(|r| SlotState {
                last_completed_at: r.get(0),
                not_before: Some(r.get(1)),
                requested: r.get(2),
            })
            .unwrap_or_default())
    }

    async fn request(&self, now: DateTime<Utc>) -> Result<()> {
        let conn = self.pool.get().await?;
        conn.execute(
            "INSERT INTO knowledge_pass_slot (only_one, not_before, requests, updated_at)
             VALUES (1, $1, 1, $1)
             ON CONFLICT (only_one) DO UPDATE SET
                 requests = knowledge_pass_slot.requests + 1,
                 updated_at = EXCLUDED.updated_at",
            &[&now],
        )
        .await
        .context("requesting a knowledge maintenance pass")?;
        Ok(())
    }

    async fn claim(
        &self,
        token: &str,
        now: DateTime<Utc>,
        lease_until: DateTime<Utc>,
        completed_before: DateTime<Utc>,
        requested_completed_before: DateTime<Utc>,
    ) -> Result<Option<i64>> {
        let conn = self.pool.get().await?;
        let row = conn
            .query_opt(
                "INSERT INTO knowledge_pass_slot (only_one, claimed_by, not_before, updated_at)
                 VALUES (1, $1, $3, $2)
                 ON CONFLICT (only_one) DO UPDATE SET
                     claimed_by = EXCLUDED.claimed_by,
                     not_before = EXCLUDED.not_before,
                     updated_at = EXCLUDED.updated_at
                 WHERE knowledge_pass_slot.not_before <= $2
                   AND (knowledge_pass_slot.last_completed_at IS NULL
                        OR knowledge_pass_slot.last_completed_at <= $4
                        OR (knowledge_pass_slot.requests > knowledge_pass_slot.requests_served
                            AND knowledge_pass_slot.last_completed_at <= $5))
                 RETURNING requests",
                &[
                    &token,
                    &now,
                    &lease_until,
                    &completed_before,
                    &requested_completed_before,
                ],
            )
            .await
            .context("claiming the knowledge maintenance schedule")?;
        Ok(row.map(|r| r.get(0)))
    }

    async fn renew(&self, token: &str, lease_until: DateTime<Utc>) -> Result<bool> {
        let conn = self.pool.get().await?;
        let n = conn
            .execute(
                "UPDATE knowledge_pass_slot SET not_before = $2, updated_at = now()
                 WHERE claimed_by = $1",
                &[&token, &lease_until],
            )
            .await
            .context("renewing the knowledge maintenance claim")?;
        Ok(n == 1)
    }

    async fn completed(&self, token: &str, at: DateTime<Utc>, served: i64) -> Result<()> {
        let conn = self.pool.get().await?;
        // Every right-hand side reads the row as it was: the claim is freed
        // only if it is still this pass's.
        conn.execute(
            "UPDATE knowledge_pass_slot SET
                 last_completed_at = $2,
                 requests_served = GREATEST(requests_served, $3),
                 not_before = CASE WHEN claimed_by = $1 THEN $2 ELSE not_before END,
                 claimed_by = CASE WHEN claimed_by = $1 THEN NULL ELSE claimed_by END,
                 updated_at = now()",
            &[&token, &at, &served],
        )
        .await
        .context("recording the completed knowledge maintenance pass")?;
        Ok(())
    }

    async fn release(&self, token: &str, retry_at: DateTime<Utc>) -> Result<()> {
        let conn = self.pool.get().await?;
        conn.execute(
            "UPDATE knowledge_pass_slot SET claimed_by = NULL, not_before = $2, updated_at = now()
             WHERE claimed_by = $1",
            &[&token, &retry_at],
        )
        .await
        .context("freeing the knowledge maintenance claim")?;
        Ok(())
    }
}

/// The slot on a hub without Postgres, which runs one instance: claims are
/// held in memory, and when the last pass completed and whether one is
/// requested are kept in a file, so a restart does not put the next off.
pub struct LocalPassSlot {
    path: PathBuf,
    inner: parking_lot::Mutex<LocalState>,
}

#[derive(Default)]
struct LocalState {
    state: SlotState,
    claimed_by: Option<String>,
    requests: i64,
    served: i64,
}

#[derive(Default, serde::Serialize, serde::Deserialize)]
struct LocalFile {
    last_completed_at: Option<DateTime<Utc>>,
    #[serde(default)]
    requested: bool,
}

impl LocalPassSlot {
    /// Reads `path` when it is there; an unreadable file counts as no pass
    /// completed, so one runs.
    pub fn open(path: PathBuf) -> Result<Self> {
        let kept = match std::fs::read(&path) {
            Ok(bytes) => match serde_json::from_slice::<LocalFile>(&bytes) {
                Ok(kept) => kept,
                Err(e) => {
                    warn!(path = %path.display(), error = %e, "unreadable knowledge maintenance schedule; a pass will run");
                    LocalFile::default()
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => LocalFile::default(),
            Err(e) => {
                return Err(e).with_context(|| format!("reading {}", path.display()));
            }
        };
        Ok(Self {
            path,
            inner: parking_lot::Mutex::new(LocalState {
                state: SlotState {
                    last_completed_at: kept.last_completed_at,
                    not_before: None,
                    requested: kept.requested,
                },
                claimed_by: None,
                requests: i64::from(kept.requested),
                served: 0,
            }),
        })
    }

    fn write(&self, state: &SlotState) -> Result<()> {
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        let tmp = self.path.with_extension("json.tmp");
        let body = serde_json::to_vec(&LocalFile {
            last_completed_at: state.last_completed_at,
            requested: state.requested,
        })?;
        std::fs::write(&tmp, body).with_context(|| format!("writing {}", tmp.display()))?;
        std::fs::rename(&tmp, &self.path)
            .with_context(|| format!("replacing {}", self.path.display()))?;
        Ok(())
    }
}

#[async_trait]
impl PassSlot for LocalPassSlot {
    async fn state(&self) -> Result<SlotState> {
        Ok(self.inner.lock().state)
    }

    async fn request(&self, _now: DateTime<Utc>) -> Result<()> {
        let mut inner = self.inner.lock();
        let requested = SlotState {
            requested: true,
            ..inner.state
        };
        self.write(&requested)?;
        inner.state = requested;
        inner.requests += 1;
        Ok(())
    }

    async fn claim(
        &self,
        token: &str,
        now: DateTime<Utc>,
        lease_until: DateTime<Utc>,
        completed_before: DateTime<Utc>,
        requested_completed_before: DateTime<Utc>,
    ) -> Result<Option<i64>> {
        let mut inner = self.inner.lock();
        let free = inner.state.not_before.is_none_or(|t| t <= now);
        let due = inner.state.last_completed_at.is_none_or(|t| {
            t <= completed_before || (inner.state.requested && t <= requested_completed_before)
        });
        if !(free && due) {
            return Ok(None);
        }
        inner.state.not_before = Some(lease_until);
        inner.claimed_by = Some(token.to_string());
        Ok(Some(inner.requests))
    }

    async fn renew(&self, token: &str, lease_until: DateTime<Utc>) -> Result<bool> {
        let mut inner = self.inner.lock();
        if inner.claimed_by.as_deref() != Some(token) {
            return Ok(false);
        }
        inner.state.not_before = Some(lease_until);
        Ok(true)
    }

    async fn completed(&self, token: &str, at: DateTime<Utc>, served: i64) -> Result<()> {
        let mut inner = self.inner.lock();
        inner.state.last_completed_at = Some(at);
        inner.served = inner.served.max(served);
        inner.state.requested = inner.requests > inner.served;
        if inner.claimed_by.as_deref() == Some(token) {
            inner.claimed_by = None;
            inner.state.not_before = Some(at);
        }
        self.write(&inner.state)
    }

    async fn release(&self, token: &str, retry_at: DateTime<Utc>) -> Result<()> {
        let mut inner = self.inner.lock();
        if inner.claimed_by.as_deref() == Some(token) {
            inner.claimed_by = None;
            inner.state.not_before = Some(retry_at);
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "pass_schedule_tests.rs"]
mod tests;
