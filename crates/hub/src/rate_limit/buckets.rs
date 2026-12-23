//! Where the sign-in and pairing limits keep what they hold against each key
//! (DW-788).
//!
//! With `[postgres]` on, every hub instance shares one row per key, so a
//! limit is one budget however many instances answer. Without it there is one
//! instance, and its memory holds them. A request the database doesn't answer
//! in [`SHARED_TIMEOUT`] is limited on the instance's memory, and after
//! [`FAILURES`] in a row they all are for [`RETRY_AFTER`].

use std::future::Future;
use std::sync::atomic::{AtomicI64, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use dashmap::DashMap;
use eyre::{eyre, Result};
use tokio::sync::Mutex;
use tracing::{debug, info, warn};

/// How long a limit waits for the shared store, and before that for its turn
/// at a key, before using this instance's memory.
pub const SHARED_TIMEOUT: Duration = Duration::from_millis(500);

/// How many failures in a row mean the shared store is lost, not slow once.
pub const FAILURES: u32 = 3;

/// How long a lost shared store is left alone.
pub const RETRY_AFTER: Duration = Duration::from_secs(5);

/// How long a sweep of the shared store may take, off any request.
const SWEEP_TIMEOUT: Duration = Duration::from_secs(30);

/// `Err(retry_after_secs)` when a limit refuses.
pub type Verdict = Result<(), u64>;

/// A point in time on a store's own clock, in microseconds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Moment(pub(super) i64);

impl Moment {
    /// How long after `earlier` this is; zero when it isn't.
    pub fn since(self, earlier: Self) -> Duration {
        Duration::from_micros(u64::try_from(self.0.saturating_sub(earlier.0)).unwrap_or(0))
    }

    pub fn after(self, wait: Duration) -> Self {
        Self(
            self.0
                .saturating_add(i64::try_from(wait.as_micros()).unwrap_or(i64::MAX)),
        )
    }
}

/// What a limit holds against one key.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Bucket {
    /// When the attempts still counted were made, oldest first.
    pub times: Vec<Moment>,
    /// The strikes standing at the last of `times`.
    pub strikes: u32,
    pub locked_until: Option<Moment>,
}

/// What a limit makes of a bucket: the bucket to keep and when it stops
/// mattering, or `None` to leave it as it is, and the answer.
pub struct Decision {
    pub keep: Option<(Bucket, Moment)>,
    pub verdict: Verdict,
}

impl Decision {
    /// Whether this is the refusal that locks a key out: a refusal changes a
    /// bucket for nothing else.
    pub fn begins_lockout(&self) -> bool {
        self.keep.is_some() && self.verdict.is_err()
    }
}

/// A limit's decision over a key's bucket, empty when it has none, at a
/// moment on the store's clock.
pub type Decide<'a> = dyn Fn(Bucket, Moment) -> Decision + Send + Sync + 'a;

/// Which bucket: a kind of limit and the digest of its key.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct BucketId {
    pub kind: &'static str,
    pub key: [u8; 32],
}

/// Buckets every hub instance shares.
#[async_trait]
pub trait SharedBuckets: Send + Sync {
    /// The bucket of `id`, if it has one, and the time.
    async fn read(&self, id: &BucketId) -> Result<(Option<Bucket>, Moment)>;
    /// What `decide` made of the bucket of `id`, once kept, with no other
    /// instance deciding over it meanwhile.
    async fn update(&self, id: &BucketId, decide: &Decide<'_>) -> Result<Decision>;
    async fn forget(&self, id: &BucketId) -> Result<()>;
    /// Drops every bucket that has stopped mattering.
    async fn sweep(&self) -> Result<()>;
}

/// One instance's buckets.
struct LocalBuckets {
    started: Instant,
    entries: DashMap<BucketId, (Bucket, Moment)>,
}

impl LocalBuckets {
    fn new() -> Self {
        Self {
            started: Instant::now(),
            entries: DashMap::new(),
        }
    }

    fn now(&self) -> Moment {
        Moment::default().after(self.started.elapsed())
    }

    fn read(&self, id: &BucketId) -> (Option<Bucket>, Moment) {
        let bucket = self.entries.get(id).map(|entry| entry.0.clone());
        (bucket, self.now())
    }

    fn update(&self, id: &BucketId, decide: &Decide<'_>) -> Decision {
        use dashmap::mapref::entry::Entry;
        let entry = self.entries.entry(id.clone());
        let bucket = match &entry {
            Entry::Occupied(held) => held.get().0.clone(),
            Entry::Vacant(_) => Bucket::default(),
        };
        let decision = decide(bucket, self.now());
        if let Some(kept) = &decision.keep {
            entry.insert(kept.clone());
        }
        decision
    }

    fn sweep(&self) {
        let now = self.now();
        self.entries.retain(|_id, (_, expires)| *expires > now);
    }
}

/// The buckets of every sign-in and pairing limit.
pub struct LimitStore {
    shared: Option<Arc<dyn SharedBuckets>>,
    local: LocalBuckets,
    digest_key: [u8; 32],
    timeout: Duration,
    /// Whose turn it is to change each shared bucket, so a flood on one key
    /// takes one connection and leaves the rest to everyone else.
    turns: DashMap<BucketId, Arc<Mutex<()>>>,
    /// The shared store's failures since it last answered.
    failures: AtomicU32,
    /// When, on the local clock, the lost shared store may be asked again;
    /// zero while it isn't lost.
    adrift_until: AtomicI64,
}

impl LimitStore {
    /// This instance's memory alone.
    pub fn in_memory() -> Self {
        Self::over(None, [0; 32])
    }

    /// `shared`, its keys digested under `secret`, which every instance must
    /// hold alike.
    pub fn shared(shared: Arc<dyn SharedBuckets>, secret: &[u8]) -> Self {
        Self::over(
            Some(shared),
            blake3::derive_key("workforce rate limit buckets v1", secret),
        )
    }

    fn over(shared: Option<Arc<dyn SharedBuckets>>, digest_key: [u8; 32]) -> Self {
        Self {
            shared,
            local: LocalBuckets::new(),
            digest_key,
            timeout: SHARED_TIMEOUT,
            turns: DashMap::new(),
            failures: AtomicU32::new(0),
            adrift_until: AtomicI64::new(0),
        }
    }

    /// The store `config` calls for: shared in Postgres when it is on.
    pub async fn open(
        config: &workforce_common::settings::WorkforceConfig,
        secret: &[u8],
    ) -> Result<Self> {
        #[cfg(feature = "postgres")]
        if let Some(pg) = config.postgres.as_ref().filter(|p| p.enabled) {
            info!("Sharing sign-in and pairing limits in Postgres");
            return Ok(Self::shared(
                Arc::new(super::postgres::PostgresBuckets::new(pg).await?),
                secret,
            ));
        }
        let _ = (config, secret);
        Ok(Self::in_memory())
    }

    /// The bucket of `kind` for `key`.
    pub fn id(&self, kind: &'static str, key: &str) -> BucketId {
        BucketId {
            kind,
            key: *blake3::keyed_hash(&self.digest_key, key.as_bytes()).as_bytes(),
        }
    }

    pub async fn read(&self, id: &BucketId) -> (Option<Bucket>, Moment) {
        self.ask(|shared| shared.read(id))
            .await
            .unwrap_or_else(|| self.local.read(id))
    }

    pub async fn update(&self, id: &BucketId, decide: &Decide<'_>) -> Decision {
        self.update_shared(id, decide)
            .await
            .unwrap_or_else(|| self.local.update(id, decide))
    }

    async fn update_shared(&self, id: &BucketId, decide: &Decide<'_>) -> Option<Decision> {
        self.shared.as_ref()?;
        let turn = Arc::clone(&self.turns.entry(id.clone()).or_default());
        let _mine = tokio::time::timeout(self.timeout, turn.lock()).await.ok()?;
        self.ask(|shared| shared.update(id, decide)).await
    }

    /// Refuses `id` here for `wait` more without asking the shared store, for
    /// a lockout nothing can lift early. A client that goes on asking then
    /// costs the database nothing, and stays refused if it can't be reached.
    pub fn hold(&self, id: &BucketId, wait: Duration) {
        if self.shared.is_some() {
            let until = self.local.now().after(wait);
            let locked = Bucket {
                locked_until: Some(until),
                ..Bucket::default()
            };
            self.local.entries.insert(id.clone(), (locked, until));
        }
    }

    /// How much longer [`Self::hold`] refuses `id`.
    pub fn held(&self, id: &BucketId) -> Option<Duration> {
        let (bucket, now) = self.local.read(id);
        bucket?
            .locked_until
            .filter(|until| now < *until)
            .map(|until| until.since(now))
    }

    pub async fn forget(&self, id: &BucketId) {
        self.local.entries.remove(id);
        self.ask(|shared| shared.forget(id)).await;
    }

    /// The shared store's answer; `None` without one, when it fails or takes
    /// too long, and while it is lost. Losing it and finding it again are each
    /// logged once.
    async fn ask<'a, T, F>(&'a self, ask: impl FnOnce(&'a dyn SharedBuckets) -> F) -> Option<T>
    where
        F: Future<Output = Result<T>>,
    {
        let shared = self.shared.as_deref()?;
        let adrift_until = self.adrift_until.load(Ordering::Relaxed);
        if self.local.now().0 < adrift_until {
            return None;
        }
        match within(self.timeout, ask(shared)).await {
            Ok(answer) => {
                self.failures.store(0, Ordering::Relaxed);
                // An answer asked for before the store was lost doesn't find it.
                let found = adrift_until != 0
                    && self
                        .adrift_until
                        .compare_exchange(adrift_until, 0, Ordering::Relaxed, Ordering::Relaxed)
                        .is_ok();
                if found {
                    info!("Sign-in and pairing limits are shared with the other instances again");
                }
                Some(answer)
            }
            Err(e) => {
                if self.failures.fetch_add(1, Ordering::Relaxed) + 1 < FAILURES {
                    debug!(
                        error = %format!("{e:#}"),
                        "A sign-in or pairing limit used this instance's memory"
                    );
                    return None;
                }
                let retry = self.local.now().after(RETRY_AFTER);
                if self.adrift_until.swap(retry.0, Ordering::Relaxed) == 0 {
                    warn!(
                        error = %format!("{e:#}"),
                        "Sign-in and pairing limits can't reach the database: this instance \
                         limits on its own until it can"
                    );
                }
                None
            }
        }
    }
}

async fn within<T>(limit: Duration, answer: impl Future<Output = Result<T>>) -> Result<T> {
    tokio::time::timeout(limit, answer)
        .await
        .unwrap_or_else(|_| Err(eyre!("no answer in {limit:?}")))
}

#[async_trait]
impl super::Sweep for LimitStore {
    async fn sweep(&self) {
        self.local.sweep();
        self.turns.retain(|_id, turn| Arc::strong_count(turn) > 1);
        if let Some(shared) = &self.shared {
            if let Err(e) = within(SWEEP_TIMEOUT, shared.sweep()).await {
                warn!(error = %format!("{e:#}"), "Spent sign-in and pairing limits weren't swept");
            }
        }
    }
}

#[cfg(test)]
impl LimitStore {
    pub(super) fn with_timeout(self, timeout: Duration) -> Self {
        Self { timeout, ..self }
    }

    pub(super) fn is_adrift(&self) -> bool {
        self.adrift_until.load(Ordering::Relaxed) != 0
    }

    pub(super) fn local_len(&self) -> usize {
        self.local.entries.len()
    }
}
