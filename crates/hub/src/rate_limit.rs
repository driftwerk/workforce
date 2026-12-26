//! The limits on signing in, pairing a device and expensive signed-in actions.
//!
//! Each sign-in and pairing limit decides over a [`Bucket`] from a
//! [`LimitStore`], which every hub instance shares when Postgres is on, so
//! more instances never mean more guesses. [`IdentityActionLimiter`] bounds
//! what a signed-in person costs, and is each instance's own.

use std::net::IpAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use dashmap::DashMap;

pub mod buckets;
#[cfg(feature = "postgres")]
pub mod postgres;

pub use buckets::LimitStore;
use buckets::{Bucket, BucketId, Decision, Moment, Verdict};

use crate::refusals::Refusal;

/// Rate limiter configuration.
#[derive(Debug, Clone)]
pub struct RateLimitConfig {
    /// Maximum failed attempts before lockout.
    pub max_attempts: u32,
    /// Sliding window duration.
    pub window: Duration,
    /// Lockout duration after exceeding max_attempts. `None` refuses only
    /// until the oldest attempt leaves the window.
    pub lockout: Option<Duration>,
    /// Exempt loopback addresses (127.0.0.1, ::1).
    pub exempt_loopback: bool,
}

fn normalise_email(email: &str) -> String {
    email.trim().to_ascii_lowercase()
}

/// The account a password login names, as limits and logs hold it: a keyed
/// digest of its normalised email, never the email itself, which can't be
/// matched to an email without the key, and a fixed size however long the
/// email.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub struct AccountDigest([u8; 32]);

impl AccountDigest {
    pub fn of(key: &[u8; 32], email: &str) -> Self {
        Self(*blake3::keyed_hash(key, normalise_email(email).as_bytes()).as_bytes())
    }
}

impl std::fmt::Display for AccountDigest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.iter().try_for_each(|byte| write!(f, "{byte:02x}"))
    }
}

/// Whom a limit counts against.
struct LimitKey {
    name: String,
    loopback: bool,
}

impl LimitKey {
    fn address(client: IpAddr) -> Self {
        Self {
            name: client.to_string(),
            loopback: client.is_loopback(),
        }
    }

    /// `account`, as `client` alone tries it.
    fn credential(client: IpAddr, account: &AccountDigest) -> Self {
        Self {
            name: format!("{client} {account}"),
            loopback: client.is_loopback(),
        }
    }

    fn person(person: &str) -> Self {
        Self {
            name: person.to_string(),
            loopback: false,
        }
    }
}

/// Sliding-window limiter over one kind of key in a [`LimitStore`].
struct RateLimiter {
    config: RateLimitConfig,
    store: Arc<LimitStore>,
    kind: &'static str,
    /// What a lockout beginning is counted as.
    lockout: Option<Refusal>,
}

impl RateLimiter {
    fn new(
        store: &Arc<LimitStore>,
        kind: &'static str,
        config: RateLimitConfig,
        lockout: Option<Refusal>,
    ) -> Self {
        Self {
            config,
            store: Arc::clone(store),
            kind,
            lockout,
        }
    }

    /// Counts the lockout `decision` begins, if it does: on whichever instance
    /// gets there first, and once.
    fn count(&self, decision: &Decision) {
        if let Some(lockout) = self.lockout.filter(|_| decision.begins_lockout()) {
            lockout.count();
        }
    }

    /// Check whether `key` is allowed to make a request.
    /// Returns `Ok(())` if allowed, `Err(retry_after_secs)` if rate limited.
    ///
    /// An unknown key is always allowed and never gets a bucket. Buckets are
    /// created solely by [`Self::record_failure`] and
    /// [`Self::check_and_record`], so an unauthenticated caller cannot grow
    /// the store by probing keys that never fail.
    async fn check(&self, key: &LimitKey) -> Verdict {
        let Some(id) = self.id(key) else {
            return Ok(());
        };
        self.held(&id)?;
        let (Some(bucket), now) = self.store.read(&id).await else {
            return Ok(());
        };
        let decision = self.config.check(bucket, now);
        if decision.keep.is_some() {
            let locked = self
                .store
                .update(&id, &|bucket, now| self.config.check(bucket, now))
                .await;
            self.count(&locked);
        }
        self.answer(&id, decision.verdict)
    }

    /// Check `key` and count this request against it unless it is refused, so
    /// every request spends from the window rather than only failures. For
    /// keys a caller can't mint at will, such as its own client address.
    async fn check_and_record(&self, key: &LimitKey) -> Verdict {
        match self.id(key) {
            Some(id) => {
                self.held(&id)?;
                let decision = self
                    .store
                    .update(&id, &|bucket, now| self.config.spend(bucket, now))
                    .await;
                self.count(&decision);
                self.answer(&id, decision.verdict)
            }
            None => Ok(()),
        }
    }

    /// Record a failed attempt for `key`.
    async fn record_failure(&self, key: &LimitKey) {
        if let Some(id) = self.id(key) {
            self.store
                .update(&id, &|bucket, now| self.config.fail(bucket, now))
                .await;
        }
    }

    /// Refuses while a lockout this instance has seen lasts.
    fn held(&self, id: &BucketId) -> Verdict {
        self.store
            .held(id)
            .map_or(Ok(()), |wait| Err(whole_secs(wait)))
    }

    /// `verdict`, remembered here when it is a lockout.
    fn answer(&self, id: &BucketId, verdict: Verdict) -> Verdict {
        verdict.inspect_err(|secs| {
            if self.config.lockout.is_some() {
                self.store.hold(id, Duration::from_secs(*secs));
            }
        })
    }

    /// The bucket of `key`; `None` when this limit exempts it.
    fn id(&self, key: &LimitKey) -> Option<BucketId> {
        (!(self.config.exempt_loopback && key.loopback))
            .then(|| self.store.id(self.kind, &key.name))
    }
}

impl RateLimitConfig {
    /// Whether `bucket` may make one more request at `now`, locking it out
    /// once its window is full.
    fn check(&self, bucket: Bucket, now: Moment) -> Decision {
        let bucket = self.standing(bucket, now);
        if let Some(until) = bucket.locked_until {
            return refused(None, until.since(now));
        }
        if bucket.times.len() < self.max_attempts as usize {
            return Decision {
                keep: None,
                verdict: Ok(()),
            };
        }
        match (self.lockout, bucket.times.first()) {
            (Some(lockout), _) => {
                let until = now.after(lockout);
                let locked = Bucket {
                    locked_until: Some(until),
                    ..bucket
                };
                refused(Some((locked, until)), lockout)
            }
            (None, oldest) => refused(
                None,
                oldest.map_or(self.window, |at| at.after(self.window).since(now)),
            ),
        }
    }

    /// [`Self::check`], counting the request when it is allowed.
    fn spend(&self, bucket: Bucket, now: Moment) -> Decision {
        let decision = self.check(bucket.clone(), now);
        match decision.verdict {
            Ok(()) => self.fail(bucket, now),
            Err(_) => decision,
        }
    }

    /// One more attempt against `bucket`, which a lockout already running
    /// ignores. No more are kept than it takes to fill the window.
    fn fail(&self, bucket: Bucket, now: Moment) -> Decision {
        let mut bucket = self.standing(bucket, now);
        let keep = bucket.locked_until.is_none().then(|| {
            bucket.times.push(now);
            let spare = bucket
                .times
                .len()
                .saturating_sub(self.max_attempts as usize);
            bucket.times.drain(..spare);
            (bucket, now.after(self.window))
        });
        Decision {
            keep,
            verdict: Ok(()),
        }
    }

    /// `bucket` without a lockout that is over, nor the attempts that led to
    /// it or have left the window.
    fn standing(&self, bucket: Bucket, now: Moment) -> Bucket {
        match bucket.locked_until {
            Some(until) if now < until => bucket,
            Some(_) => Bucket::default(),
            None => Bucket {
                times: bucket
                    .times
                    .into_iter()
                    .filter(|at| now.since(*at) < self.window)
                    .collect(),
                ..bucket
            },
        }
    }
}

fn refused(keep: Option<(Bucket, Moment)>, wait: Duration) -> Decision {
    Decision {
        keep,
        verdict: Err(whole_secs(wait)),
    }
}

/// `wait` in seconds, rounded up, and never none.
fn whole_secs(wait: Duration) -> u64 {
    (wait.as_secs() + u64::from(wait.subsec_nanos() > 0)).max(1)
}

/// Sliding-window limiter keyed on a caller identity (string), used to
/// throttle expensive **authenticated** operations like chat, vault writes,
/// and session mutations (audit finding F4, 2026-05-15).
///
/// Distinct from [`RateLimiter`]: it throttles successful operations, not
/// failed attempts, on hot paths where each instance keeping its own count
/// costs less than sharing one.
pub struct IdentityActionLimiter {
    entries: DashMap<String, Vec<Instant>>,
    max_per_window: u32,
    window: Duration,
}

impl IdentityActionLimiter {
    pub fn new(max_per_window: u32, window: Duration) -> Self {
        Self {
            entries: DashMap::new(),
            max_per_window,
            window,
        }
    }

    /// Atomically check the cap and record this request. Returns
    /// `Err(retry_after_secs)` when the caller has exceeded their budget;
    /// the caller should respond `429 Too Many Requests`.
    pub fn check_and_record(&self, identity: &str) -> Result<(), u64> {
        let now = Instant::now();
        let mut entry = self.entries.entry(identity.to_string()).or_default();
        self.verdict(&mut entry, now).inspect(|()| entry.push(now))
    }

    fn verdict(&self, attempts: &mut Vec<Instant>, now: Instant) -> Result<(), u64> {
        let window_start = now - self.window;
        attempts.retain(|t| *t > window_start);
        if attempts.len() < self.max_per_window as usize {
            return Ok(());
        }
        let oldest = attempts.iter().min().copied().unwrap_or(now);
        Err((oldest + self.window)
            .saturating_duration_since(now)
            .as_secs()
            .max(1))
    }

    /// Drop entries whose entire window has elapsed. Called periodically
    /// by the cleanup task spawned at startup.
    pub fn cleanup(&self) {
        let now = Instant::now();
        let window_start = now - self.window;
        self.entries.retain(|_id, attempts| {
            attempts.retain(|t| *t > window_start);
            !attempts.is_empty()
        });
    }
}

pub type SharedActionLimiter = Arc<IdentityActionLimiter>;

/// How a [`Backoff`] grows and forgives.
#[derive(Debug, Clone)]
pub struct BackoffConfig {
    /// The lockout after the first strike.
    pub first: Duration,
    /// The longest lockout any number of strikes earns.
    pub max: Duration,
    /// One strike is forgiven for each of these that passes after the last.
    pub forgive_every: Duration,
}

impl BackoffConfig {
    /// The lockout `strikes` earn: `first`, doubling with each strike after
    /// it, never past `max`.
    fn lockout(&self, strikes: u32) -> Duration {
        match strikes {
            0 => Duration::ZERO,
            n => self
                .first
                .saturating_mul(1u32.checked_shl(n - 1).unwrap_or(u32::MAX))
                .min(self.max),
        }
    }

    /// The strikes still standing `since` the last of `strikes`.
    fn standing(&self, strikes: u32, since: Duration) -> u32 {
        let forgiven = since.as_nanos() / self.forgive_every.as_nanos().max(1);
        strikes.saturating_sub(u32::try_from(forgiven).unwrap_or(u32::MAX))
    }

    /// One more strike against `bucket`, after forgiving what time has.
    fn strike(&self, bucket: Bucket, now: Moment) -> Decision {
        let standing = bucket
            .times
            .last()
            .map_or(0, |last| self.standing(bucket.strikes, now.since(*last)));
        let strikes = standing.saturating_add(1);
        let until = now.after(self.lockout(strikes));
        Decision {
            keep: Some((
                Bucket {
                    times: vec![now],
                    strikes,
                    locked_until: Some(until),
                },
                until.max(now.after(self.forgive_every.saturating_mul(strikes))),
            )),
            verdict: Ok(()),
        }
    }
}

/// Exponential backoff over one kind of key in a [`LimitStore`]: each failure
/// locks the key out for twice as long as the one before, up to a ceiling,
/// and strikes are forgiven as time passes. A refused attempt is no strike,
/// so whoever keeps failing at every expiry holds the lockout near
/// `forgive_every`, not at its ceiling.
///
/// The first lockouts last seconds and say nothing, so a failure counts as an
/// account locked out from its [`Self::REPEATED`]th strike on.
struct Backoff {
    config: BackoffConfig,
    store: Arc<LimitStore>,
    kind: &'static str,
}

impl Backoff {
    const REPEATED: u32 = 8;

    /// `Err(retry_after_secs)` while `key` is locked out.
    async fn check(&self, key: &str) -> Verdict {
        let (bucket, now) = self.store.read(&self.store.id(self.kind, key)).await;
        bucket
            .and_then(|bucket| bucket.locked_until)
            .filter(|until| now < *until)
            .map_or(Ok(()), |until| Err(whole_secs(until.since(now))))
    }

    async fn record_failure(&self, key: &str) {
        let struck = self
            .store
            .update(&self.store.id(self.kind, key), &|bucket, now| {
                self.config.strike(bucket, now)
            })
            .await;
        if struck
            .keep
            .is_some_and(|(bucket, _)| bucket.strikes >= Self::REPEATED)
        {
            Refusal::AccountLockout.count();
        }
    }

    /// Clear every strike against `key`.
    async fn forget(&self, key: &str) {
        self.store.forget(&self.store.id(self.kind, key)).await;
    }
}

/// How password sign-in is limited; see [`LoginLimits`].
#[derive(Debug, Clone)]
pub struct LoginLimitsConfig {
    /// Failures per client address and account.
    pub credentials: RateLimitConfig,
    /// The backoff per account, from any address.
    pub accounts: BackoffConfig,
    /// Failures per client address.
    pub addresses: RateLimitConfig,
    /// How long an account is known where it signed in.
    pub remember_for: Duration,
}

impl Default for LoginLimitsConfig {
    /// Ten failures in five minutes for one account at one address, which
    /// leaves ample room for typos; an account's lockout runs from a second
    /// to fifteen minutes, one strike forgiven every five; an address may
    /// fail thirty times in fifteen minutes; an account is known where it
    /// signed in for thirty days.
    fn default() -> Self {
        Self {
            credentials: RateLimitConfig {
                max_attempts: 10,
                window: Duration::from_secs(300),
                lockout: Some(Duration::from_secs(300)),
                exempt_loopback: true,
            },
            accounts: BackoffConfig {
                first: Duration::from_secs(1),
                max: Duration::from_secs(900),
                forgive_every: Duration::from_secs(300),
            },
            addresses: RateLimitConfig {
                max_attempts: 30,
                window: Duration::from_secs(900),
                lockout: Some(Duration::from_secs(900)),
                exempt_loopback: true,
            },
            remember_for: Duration::from_secs(30 * 24 * 3600),
        }
    }
}

/// The limits on password sign-in: failures per account at one address,
/// which no sign-in lifts; failures per client address, which catch one
/// password tried across many accounts; and a backoff per account from any
/// address. An account skips the last two at the addresses it last signed in
/// from, so nobody can lock a person out of the places they use.
pub struct LoginLimits {
    credentials: RateLimiter,
    accounts: Backoff,
    addresses: RateLimiter,
    store: Arc<LimitStore>,
    remember_for: Duration,
}

impl LoginLimits {
    pub fn new(store: &Arc<LimitStore>, config: LoginLimitsConfig) -> Self {
        Self {
            credentials: RateLimiter::new(
                store,
                "sign_in_credential",
                config.credentials,
                Some(Refusal::CredentialLockout),
            ),
            accounts: Backoff {
                config: config.accounts,
                store: Arc::clone(store),
                kind: "sign_in_account",
            },
            addresses: RateLimiter::new(
                store,
                "sign_in_address",
                config.addresses,
                Some(Refusal::AddressLockout),
            ),
            store: Arc::clone(store),
            remember_for: config.remember_for,
        }
    }

    /// Whether `client` may try a password for `account` now. Where the
    /// account signed in before, only its failures there hold it back: only
    /// its own password opens that pair, so nobody else at the address can
    /// spend it.
    pub async fn check(&self, client: IpAddr, account: &AccountDigest) -> Verdict {
        let pair = LimitKey::credential(client, account);
        self.credentials.check(&pair).await?;
        if self.knows(&pair).await {
            return Ok(());
        }
        self.addresses.check(&LimitKey::address(client)).await?;
        self.accounts.check(&account.to_string()).await
    }

    /// `client` gave a wrong password, or named no account.
    pub async fn failed(&self, client: IpAddr, account: &AccountDigest) {
        self.credentials
            .record_failure(&LimitKey::credential(client, account))
            .await;
        self.addresses
            .record_failure(&LimitKey::address(client))
            .await;
        self.accounts.record_failure(&account.to_string()).await;
    }

    /// `client` signed in to `account`.
    pub async fn succeeded(&self, client: IpAddr, account: &AccountDigest) {
        self.accounts.forget(&account.to_string()).await;
        self.store
            .update(
                &self.known(&LimitKey::credential(client, account)),
                &|_, now| Decision {
                    keep: Some((
                        Bucket {
                            times: vec![now],
                            ..Bucket::default()
                        },
                        now.after(self.remember_for),
                    )),
                    verdict: Ok(()),
                },
            )
            .await;
    }

    async fn knows(&self, pair: &LimitKey) -> bool {
        let (bucket, now) = self.store.read(&self.known(pair)).await;
        bucket
            .and_then(|bucket| bucket.times.last().copied())
            .is_some_and(|at| now.since(at) < self.remember_for)
    }

    /// The bucket that says an account signed in from an address.
    fn known(&self, pair: &LimitKey) -> BucketId {
        self.store.id("sign_in_known", &pair.name)
    }
}

/// How pairing a device is limited; see [`PairingLimits`].
#[derive(Debug, Clone)]
pub struct PairingLimitsConfig {
    pub requests: RateLimitConfig,
    pub polls: RateLimitConfig,
    pub approvals: RateLimitConfig,
    pub invites: RateLimitConfig,
}

impl Default for PairingLimitsConfig {
    /// Thirty codes asked for or guessed a minute, five polls a second (ten
    /// clients behind one address polling every two seconds), ten approvals or
    /// missed lookups in ten minutes, and ten invitations: well above any
    /// person connecting their own devices, far below sweeping 12-character
    /// codes.
    fn default() -> Self {
        Self {
            requests: RateLimitConfig {
                max_attempts: 30,
                window: Duration::from_secs(60),
                lockout: Some(Duration::from_secs(300)),
                exempt_loopback: true,
            },
            polls: RateLimitConfig {
                max_attempts: 300,
                window: Duration::from_secs(60),
                lockout: Some(Duration::from_secs(60)),
                exempt_loopback: true,
            },
            approvals: RateLimitConfig {
                max_attempts: 10,
                window: Duration::from_secs(600),
                lockout: None,
                exempt_loopback: false,
            },
            invites: RateLimitConfig {
                max_attempts: 10,
                window: Duration::from_secs(600),
                lockout: None,
                exempt_loopback: false,
            },
        }
    }
}

/// Every limit on pairing a device, in one place. Per client address: codes
/// asked for and codes guessed share one budget, and status polls have a
/// roomier one of their own; per person: approvals and rejections, and the
/// invitations their computers give.
pub struct PairingLimits {
    requests: RateLimiter,
    polls: RateLimiter,
    approvals: RateLimiter,
    invites: RateLimiter,
}

impl PairingLimits {
    pub fn new(store: &Arc<LimitStore>, config: PairingLimitsConfig) -> Self {
        Self {
            requests: RateLimiter::new(
                store,
                "pairing_request",
                config.requests,
                Some(Refusal::PairingRequestLockout),
            ),
            polls: RateLimiter::new(
                store,
                "pairing_poll",
                config.polls,
                Some(Refusal::PairingPollLockout),
            ),
            approvals: RateLimiter::new(store, "pairing_approval", config.approvals, None),
            invites: RateLimiter::new(store, "pairing_invite", config.invites, None),
        }
    }

    /// A device at `client` asks for a code.
    pub async fn ask(&self, client: IpAddr) -> Verdict {
        self.requests
            .check_and_record(&LimitKey::address(client))
            .await
    }

    /// A device at `client` polls a code's status. A client locked out for
    /// guessing codes can't poll either.
    pub async fn poll(&self, client: IpAddr) -> Verdict {
        let client = LimitKey::address(client);
        self.requests.check(&client).await?;
        self.polls.check_and_record(&client).await
    }

    /// `client` named a code that doesn't exist or has expired.
    pub async fn miss(&self, client: IpAddr) {
        self.requests
            .record_failure(&LimitKey::address(client))
            .await;
    }

    /// A computer of `person`'s invites their phone.
    pub async fn invite(&self, person: &str) -> Verdict {
        self.invites
            .check_and_record(&LimitKey::person(person))
            .await
    }

    /// `person` approves or turns down a code.
    pub async fn approve(&self, person: &str) -> Verdict {
        self.approvals
            .check_and_record(&LimitKey::person(person))
            .await
    }

    /// `person` looks a code up before approving it. Only a lookup that
    /// misses spends from the approval budget (see [`Self::missed_lookup`]),
    /// so reloading the page never does, but guessing does.
    pub async fn look_up(&self, person: &str) -> Verdict {
        self.approvals.check(&LimitKey::person(person)).await
    }

    /// `person` looked up a code that doesn't exist or has expired.
    pub async fn missed_lookup(&self, person: &str) {
        let _ = self
            .approvals
            .check_and_record(&LimitKey::person(person))
            .await;
    }
}

/// A limiter whose stale buckets are dropped periodically.
#[async_trait]
pub trait Sweep: Send + Sync + 'static {
    async fn sweep(&self);
}

#[async_trait]
impl Sweep for IdentityActionLimiter {
    async fn sweep(&self) {
        self.cleanup()
    }
}

/// Spawn a background task that periodically cleans up stale limiter entries.
pub fn spawn_cleanup_task<L: Sweep>(limiter: Arc<L>) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(60));
        loop {
            interval.tick().await;
            limiter.sweep().await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: Duration = Duration::from_secs(3600);

    fn window(max_attempts: u32, lockout: Option<Duration>) -> RateLimitConfig {
        RateLimitConfig {
            max_attempts,
            window: Duration::from_secs(60),
            lockout,
            exempt_loopback: true,
        }
    }

    fn at(secs: u64) -> Moment {
        Moment::default().after(Duration::from_secs(secs))
    }

    /// `config` over the attempts of one key made at `secs`, each spending.
    fn spent(config: &RateLimitConfig, secs: impl IntoIterator<Item = u64>) -> Bucket {
        secs.into_iter().fold(Bucket::default(), |bucket, sec| {
            let decision = config.spend(bucket.clone(), at(sec));
            decision.keep.map_or(bucket, |(kept, _)| kept)
        })
    }

    #[test]
    fn a_full_window_locks_out_and_a_refusal_never_extends_it() {
        let config = window(3, Some(Duration::from_secs(300)));
        let full = spent(&config, [0, 1, 2]);
        assert!(full.locked_until.is_none());

        let refused = config.spend(full, at(10));
        assert!(refused.begins_lockout());
        assert_eq!(refused.verdict, Err(300));
        let (locked, expires) = refused.keep.unwrap();
        assert_eq!((locked.locked_until, expires), (Some(at(310)), at(310)));

        let again = config.spend(locked.clone(), at(200));
        assert!(again.keep.is_none() && !again.begins_lockout());
        assert_eq!(again.verdict, Err(110));
        assert!(config.fail(locked.clone(), at(200)).keep.is_none());

        let after = config.spend(locked, at(310));
        assert_eq!(after.verdict, Ok(()));
        assert_eq!(after.keep.unwrap().0.times, [at(310)]);
    }

    #[test]
    fn attempts_leave_the_window_one_by_one() {
        let config = window(3, Some(HOUR));
        let bucket = spent(&config, [0, 30, 59]);
        assert!(config.check(bucket.clone(), at(59)).verdict.is_err());
        assert_eq!(config.check(bucket, at(60)).verdict, Ok(()));
    }

    #[test]
    fn without_a_lockout_a_refusal_lasts_until_the_oldest_attempt_leaves() {
        let config = window(2, None);
        let bucket = spent(&config, [0, 40]);
        let refused = config.spend(bucket.clone(), at(45));
        assert!(refused.keep.is_none());
        assert_eq!(refused.verdict, Err(15));
        assert_eq!(config.spend(bucket, at(60)).verdict, Ok(()));
    }

    #[test]
    fn failures_past_the_limit_keep_only_the_newest_that_fill_the_window() {
        let config = window(3, Some(HOUR));
        let bucket = (0..10).fold(Bucket::default(), |bucket, sec| {
            config.fail(bucket, at(sec)).keep.unwrap().0
        });
        assert_eq!(bucket.times, [at(7), at(8), at(9)]);
        assert!(config.check(bucket, at(9)).verdict.is_err());
    }

    fn backoff_config() -> BackoffConfig {
        LoginLimitsConfig::default().accounts
    }

    #[test]
    fn a_backoff_doubles_from_its_first_lockout_to_its_ceiling() {
        let config = backoff_config();
        let lockouts: Vec<u64> = (0..=12).map(|n| config.lockout(n).as_secs()).collect();
        assert_eq!(
            lockouts,
            [0, 1, 2, 4, 8, 16, 32, 64, 128, 256, 512, 900, 900]
        );
        assert_eq!(config.lockout(u32::MAX), config.max);
    }

    #[test]
    fn a_backoff_forgives_a_strike_for_each_quiet_spell() {
        let config = backoff_config();
        assert_eq!(config.standing(5, Duration::from_secs(299)), 5);
        assert_eq!(config.standing(5, Duration::from_secs(600)), 3);
        assert_eq!(config.standing(5, Duration::from_secs(1_000_000)), 0);
    }

    #[test]
    fn whoever_fails_at_every_expiry_holds_an_account_near_its_forgiveness_not_its_ceiling() {
        let config = backoff_config();
        let (strikes, lockouts): (Vec<u32>, Vec<Duration>) =
            std::iter::successors(Some((Bucket::default(), at(0))), |(bucket, now)| {
                let (struck, _) = config.strike(bucket.clone(), *now).keep.unwrap();
                let expiry = struck.locked_until.unwrap();
                Some((struck, expiry))
            })
            .skip(1)
            .take(200)
            .map(|(bucket, expiry)| (bucket.strikes, expiry.since(bucket.times[0])))
            .unzip();
        let sustained = lockouts[100..].iter().max().unwrap();
        assert!(*sustained <= config.forgive_every * 2, "{sustained:?}");
        assert!(*sustained < config.max, "{sustained:?}");
        assert!(
            strikes[100..].iter().all(|n| *n >= Backoff::REPEATED),
            "one who never stops keeps being counted: {strikes:?}"
        );
    }

    #[test]
    fn a_strike_is_kept_until_it_is_forgiven_and_its_lockout_is_over() {
        let config = backoff_config();
        let (one, expires) = config.strike(Bucket::default(), at(0)).keep.unwrap();
        assert_eq!((one.strikes, one.locked_until), (1, Some(at(1))));
        assert_eq!(expires, at(300));
        let (two, expires) = config.strike(one, at(10)).keep.unwrap();
        assert_eq!((two.strikes, two.locked_until), (2, Some(at(12))));
        assert_eq!(expires, at(610));
    }

    #[test]
    fn an_account_digest_normalises_its_email_and_never_holds_it() {
        let digest = account("  Person@Example.COM ");
        assert_eq!(digest, account("person@example.com"));
        let shown = digest.to_string();
        assert_eq!(shown.len(), 64);
        assert!(shown.chars().all(|c| c.is_ascii_hexdigit()));
        assert!(!format!("{digest:?}").contains("example"));
    }

    #[test]
    fn an_account_digest_depends_on_its_key() {
        assert_ne!(
            AccountDigest::of(&[1; 32], "member@example.com"),
            AccountDigest::of(&[2; 32], "member@example.com")
        );
    }

    fn account(email: &str) -> AccountDigest {
        AccountDigest::of(&[7; 32], email)
    }

    fn ip(address: &str) -> IpAddr {
        address.parse().unwrap()
    }

    fn login_config() -> LoginLimitsConfig {
        LoginLimitsConfig {
            credentials: window(5, Some(HOUR)),
            accounts: BackoffConfig {
                first: Duration::from_secs(60),
                ..backoff_config()
            },
            addresses: window(3, Some(HOUR)),
            remember_for: HOUR,
        }
    }

    fn pairing_config() -> PairingLimitsConfig {
        PairingLimitsConfig {
            requests: window(3, Some(HOUR)),
            polls: window(20, Some(HOUR)),
            approvals: window(2, None),
            invites: window(2, None),
        }
    }

    /// What the limits promise, asked of two hub instances, `a` and `b`,
    /// whose stores hold the same buckets.
    mod contract {
        use super::*;

        pub async fn every_promise(a: Arc<LimitStore>, b: Arc<LimitStore>) {
            let logins = [&a, &b].map(|store| LoginLimits::new(store, login_config()));
            one_address_trying_many_accounts_is_locked_out_of_all_of_them(&logins).await;
            an_account_backs_off_everywhere_but_where_it_signed_in(&logins).await;
            a_known_address_still_has_its_own_failures_counted(&logins).await;
            let pairing = [&a, &b].map(|store| PairingLimits::new(store, pairing_config()));
            polls_never_spend_the_request_budget(&pairing).await;
            guessing_codes_locks_out_asking_and_polling(&pairing).await;
            only_approvals_and_missed_lookups_spend_the_approval_budget(&pairing).await;
            loopback_is_exempt(&logins, &pairing).await;
        }

        async fn one_address_trying_many_accounts_is_locked_out_of_all_of_them(
            [a, b]: &[LoginLimits; 2],
        ) {
            let sprayer = ip("203.0.113.9");
            for (n, hub) in [a, b, a].into_iter().enumerate() {
                let account = account(&format!("person{n}@example.com"));
                assert!(hub.check(sprayer, &account).await.is_ok());
                hub.failed(sprayer, &account).await;
            }
            let fresh = account("fresh@example.com");
            for hub in [a, b] {
                assert!(hub.check(sprayer, &fresh).await.is_err());
                assert!(hub.check(ip("203.0.113.10"), &fresh).await.is_ok());
            }
        }

        async fn an_account_backs_off_everywhere_but_where_it_signed_in([a, b]: &[LoginLimits; 2]) {
            let (home, elsewhere) = (ip("198.51.100.4"), ip("203.0.113.20"));
            let member = account("member@example.com");

            a.succeeded(home, &member).await;
            a.failed(elsewhere, &member).await;
            for hub in [a, b] {
                assert!(hub.check(elsewhere, &member).await.is_err());
                assert!(hub.check(ip("192.0.2.1"), &member).await.is_err());
                assert!(hub.check(home, &member).await.is_ok());
            }

            b.succeeded(home, &member).await;
            assert!(
                a.check(elsewhere, &member).await.is_ok(),
                "a sign-in anywhere clears the account's strikes"
            );

            for n in 0..3 {
                b.failed(home, &account(&format!("colleague{n}@example.com")))
                    .await;
            }
            assert!(a.check(home, &account("new@example.com")).await.is_err());
            assert!(a.check(home, &member).await.is_ok());
        }

        async fn a_known_address_still_has_its_own_failures_counted([a, b]: &[LoginLimits; 2]) {
            let office = ip("198.51.100.77");
            let (member, colleague) = (account("m@example.com"), account("c@example.com"));
            a.succeeded(office, &member).await;
            a.succeeded(office, &colleague).await;
            for hub in [a, b, a, b, a] {
                assert!(hub.check(office, &member).await.is_ok());
                hub.failed(office, &member).await;
            }
            for hub in [a, b] {
                assert!(hub.check(office, &member).await.is_err());
                assert!(hub.check(office, &colleague).await.is_ok());
            }
        }

        async fn polls_never_spend_the_request_budget([a, b]: &[PairingLimits; 2]) {
            let client = ip("203.0.113.4");
            assert!(a.ask(client).await.is_ok());
            for n in 0..20 {
                let hub = if n % 2 == 0 { a } else { b };
                assert!(hub.poll(client).await.is_ok(), "poll {n}");
            }
            assert!(a.poll(client).await.is_err());
            assert!(b.poll(client).await.is_err());
            assert!(b.ask(client).await.is_ok());
            assert!(a.ask(client).await.is_ok());
            assert!(b.ask(client).await.is_err());
        }

        async fn guessing_codes_locks_out_asking_and_polling([a, b]: &[PairingLimits; 2]) {
            let client = ip("203.0.113.5");
            for hub in [a, b, a] {
                assert!(hub.poll(client).await.is_ok());
                hub.miss(client).await;
            }
            for hub in [a, b] {
                assert!(hub.poll(client).await.is_err());
                assert!(hub.ask(client).await.is_err());
                assert!(hub.poll(ip("203.0.113.6")).await.is_ok());
            }
        }

        async fn only_approvals_and_missed_lookups_spend_the_approval_budget(
            [a, b]: &[PairingLimits; 2],
        ) {
            for _ in 0..10 {
                assert!(a.look_up("alice").await.is_ok());
            }
            a.missed_lookup("alice").await;
            assert!(b.approve("alice").await.is_ok());
            for hub in [a, b] {
                assert!(hub.look_up("alice").await.is_err());
                assert!(hub.approve("alice").await.is_err());
                assert!(hub.look_up("bob").await.is_ok());
            }
        }

        async fn loopback_is_exempt([login, _]: &[LoginLimits; 2], [pair, _]: &[PairingLimits; 2]) {
            let local = ip("::1");
            for n in 0..10 {
                login
                    .failed(local, &account(&format!("l{n}@example.com")))
                    .await;
                assert!(pair.ask(local).await.is_ok());
            }
            assert!(login
                .check(local, &account("fresh2@example.com"))
                .await
                .is_ok());
        }
    }

    #[tokio::test]
    async fn one_instance_keeps_every_promise_in_memory() {
        let store = Arc::new(LimitStore::in_memory());
        contract::every_promise(Arc::clone(&store), store).await;
    }

    #[tokio::test]
    async fn checking_an_unknown_key_keeps_nothing() {
        let store = Arc::new(LimitStore::in_memory());
        let logins = LoginLimits::new(&store, login_config());
        let pairing = PairingLimits::new(&store, pairing_config());
        let client = ip("203.0.113.9");
        assert!(logins
            .check(client, &account("ghost@example.com"))
            .await
            .is_ok());
        assert!(pairing.look_up("nobody").await.is_ok());
        assert_eq!(store.local_len(), 0);
    }

    #[tokio::test]
    async fn sweeping_drops_only_what_no_longer_matters() {
        let spent = Duration::from_millis(1);
        let store = Arc::new(LimitStore::in_memory());
        let stale = LoginLimits::new(
            &store,
            LoginLimitsConfig {
                credentials: RateLimitConfig {
                    window: spent,
                    ..window(5, Some(spent))
                },
                accounts: BackoffConfig {
                    first: spent,
                    max: spent,
                    forgive_every: spent,
                },
                addresses: RateLimitConfig {
                    window: spent,
                    ..window(5, Some(spent))
                },
                remember_for: spent,
            },
        );
        stale
            .failed(ip("203.0.113.9"), &account("a@example.com"))
            .await;
        stale
            .succeeded(ip("203.0.113.9"), &account("b@example.com"))
            .await;
        PairingLimits::new(&store, pairing_config())
            .miss(ip("203.0.113.9"))
            .await;
        assert_eq!(store.local_len(), 5);

        tokio::time::sleep(Duration::from_millis(5)).await;
        store.sweep().await;
        assert_eq!(store.local_len(), 1);
    }

    #[tokio::test]
    async fn a_lockout_and_a_persistent_failure_are_counted() {
        let store = Arc::new(LimitStore::in_memory());
        let pairing = PairingLimits::new(&store, pairing_config());
        let counted = Refusal::PairingRequestLockout.counted();
        for _ in 0..4 {
            let _ = pairing.ask(ip("203.0.113.9")).await;
        }
        assert!(Refusal::PairingRequestLockout.counted() > counted);

        let logins = LoginLimits::new(&store, login_config());
        let counted = Refusal::AccountLockout.counted();
        for _ in 0..Backoff::REPEATED {
            logins
                .failed(ip("203.0.113.9"), &account("member@example.com"))
                .await;
        }
        assert!(Refusal::AccountLockout.counted() > counted);
    }

    #[test]
    fn the_poll_budget_covers_several_clients_behind_one_address() {
        let ten_clients_polling_every_two_seconds = 10 * 30;
        assert!(
            PairingLimitsConfig::default().polls.max_attempts
                >= ten_clients_polling_every_two_seconds
        );
    }

    /// A shared store that errors, or never answers.
    struct Unreachable {
        hangs: bool,
    }

    impl Unreachable {
        async fn answer<T>(&self) -> eyre::Result<T> {
            if self.hangs {
                std::future::pending::<()>().await;
            }
            Err(eyre::eyre!("connection refused"))
        }
    }

    #[async_trait]
    impl buckets::SharedBuckets for Unreachable {
        async fn read(&self, _: &BucketId) -> eyre::Result<(Option<Bucket>, Moment)> {
            self.answer().await
        }
        async fn update(&self, _: &BucketId, _: &buckets::Decide<'_>) -> eyre::Result<Decision> {
            self.answer().await
        }
        async fn forget(&self, _: &BucketId) -> eyre::Result<()> {
            self.answer().await
        }
        async fn sweep(&self) -> eyre::Result<()> {
            self.answer().await
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_instance_that_cannot_reach_the_shared_store_still_limits() {
        for hangs in [false, true] {
            let shared = Arc::new(Unreachable { hangs });
            let store = Arc::new(LimitStore::shared(shared, b"secret"));
            contract::every_promise(Arc::clone(&store), store).await;
        }
    }

    /// A shared store that says every key is full, then fails to lock it.
    struct FullButReadOnly;

    #[async_trait]
    impl buckets::SharedBuckets for FullButReadOnly {
        async fn read(&self, _: &BucketId) -> eyre::Result<(Option<Bucket>, Moment)> {
            let full = Bucket {
                times: vec![at(100); 10],
                ..Bucket::default()
            };
            Ok((Some(full), at(100)))
        }
        async fn update(&self, _: &BucketId, _: &buckets::Decide<'_>) -> eyre::Result<Decision> {
            Err(eyre::eyre!("canceling statement due to lock timeout"))
        }
        async fn forget(&self, _: &BucketId) -> eyre::Result<()> {
            Ok(())
        }
        async fn sweep(&self) -> eyre::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn a_refusal_stands_though_its_lockout_could_not_be_kept() {
        let store = Arc::new(LimitStore::shared(Arc::new(FullButReadOnly), b"secret"));
        let pairing = PairingLimits::new(&store, pairing_config());
        for _ in 0..3 {
            assert!(pairing.poll(ip("203.0.113.9")).await.is_err());
        }
        assert!(!store.is_adrift(), "one key failing leaves the rest shared");
    }

    /// A shared store that answers a read late and refuses everything else.
    struct LateReads;

    #[async_trait]
    impl buckets::SharedBuckets for LateReads {
        async fn read(&self, _: &BucketId) -> eyre::Result<(Option<Bucket>, Moment)> {
            tokio::time::sleep(buckets::SHARED_TIMEOUT / 2).await;
            Ok((None, at(100)))
        }
        async fn update(&self, _: &BucketId, _: &buckets::Decide<'_>) -> eyre::Result<Decision> {
            Err(eyre::eyre!("connection refused"))
        }
        async fn forget(&self, _: &BucketId) -> eyre::Result<()> {
            Err(eyre::eyre!("connection refused"))
        }
        async fn sweep(&self) -> eyre::Result<()> {
            Ok(())
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_answer_asked_for_before_the_store_was_lost_does_not_find_it() {
        let store = LimitStore::shared(Arc::new(LateReads), b"secret");
        let id = store.id("test", "key");
        let lose = async {
            for _ in 0..buckets::FAILURES {
                store.forget(&id).await;
            }
            assert!(store.is_adrift());
        };
        tokio::join!(store.read(&id), lose);
        assert!(store.is_adrift());
    }

    #[tokio::test(start_paused = true)]
    async fn a_shared_store_that_keeps_hanging_is_left_alone_a_while() {
        let hanging = Arc::new(Unreachable { hangs: true });
        let store = Arc::new(LimitStore::shared(hanging, b"secret"));
        let pairing = PairingLimits::new(&store, pairing_config());
        let started = tokio::time::Instant::now();
        for person in ["alice", "bob", "carol", "dave", "erin"] {
            assert!(pairing.approve(person).await.is_ok());
        }
        assert_eq!(
            started.elapsed(),
            buckets::SHARED_TIMEOUT * buckets::FAILURES
        );
        assert!(store.is_adrift());
    }

    #[cfg(feature = "postgres")]
    mod across_instances {
        use super::*;
        use crate::rate_limit::postgres::PostgresBuckets;
        use workforce_postgres::test_support::with_test_pool;
        use workforce_postgres::PostgresPool;

        const SECRET: &[u8] = b"a signing secret both instances hold";

        /// Two hub instances over one database.
        async fn instances(pool: &PostgresPool) -> [Arc<LimitStore>; 2] {
            let open = || async {
                let buckets = PostgresBuckets::with_pool(pool.clone()).await.unwrap();
                let store = LimitStore::shared(Arc::new(buckets), SECRET);
                Arc::new(store.with_timeout(Duration::from_secs(30)))
            };
            [open().await, open().await]
        }

        async fn count(pool: &PostgresPool) -> i64 {
            pool.get()
                .await
                .unwrap()
                .query_one("SELECT count(*) FROM buckets", &[])
                .await
                .unwrap()
                .get(0)
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn two_instances_keep_every_promise_as_one() {
            with_test_pool(PostgresBuckets::build_pool, |pool| async move {
                let [a, b] = instances(&pool).await;
                contract::every_promise(Arc::clone(&a), Arc::clone(&b)).await;
                assert!(!a.is_adrift() && !b.is_adrift());
            })
            .await;
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn racing_instances_share_one_budget() {
            with_test_pool(PostgresBuckets::build_pool, |pool| async move {
                let stores = instances(&pool).await;
                let limits = stores.each_ref().map(|store| {
                    PairingLimits::new(
                        store,
                        PairingLimitsConfig {
                            requests: window(10, Some(HOUR)),
                            ..pairing_config()
                        },
                    )
                });
                for round in 0..5 {
                    let client = ip(&format!("203.0.113.{round}"));
                    let asked =
                        futures::future::join_all((0..40).map(|n| limits[n % 2].ask(client))).await;
                    let allowed = asked.iter().filter(|verdict| verdict.is_ok()).count();
                    assert_eq!(allowed, 10, "round {round}");
                }
                assert!(!stores.iter().any(|store| store.is_adrift()));
            })
            .await;
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn a_client_locked_out_costs_the_database_nothing_more() {
            with_test_pool(PostgresBuckets::build_pool, |pool| async move {
                let [a, b] = instances(&pool).await;
                let limits = [&a, &b].map(|store| PairingLimits::new(store, pairing_config()));
                let client = ip("203.0.113.9");
                for _ in 0..4 {
                    let _ = limits[0].ask(client).await;
                }
                assert!(limits[1].ask(client).await.is_err());

                pool.get()
                    .await
                    .unwrap()
                    .batch_execute("DROP TABLE buckets")
                    .await
                    .unwrap();
                for hub in limits.iter().cycle().take(10) {
                    assert!(hub.ask(client).await.is_err());
                    assert!(hub.poll(client).await.is_err());
                }
                assert!(!a.is_adrift() && !b.is_adrift(), "neither was asked");
            })
            .await;
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn nothing_in_the_database_names_anyone() {
            with_test_pool(PostgresBuckets::build_pool, |pool| async move {
                let [a, _] = instances(&pool).await;
                let client = ip("203.0.113.9");
                let limits = LoginLimits::new(&a, login_config());
                limits.failed(client, &account("member@example.com")).await;
                limits
                    .succeeded(client, &account("member@example.com"))
                    .await;
                PairingLimits::new(&a, pairing_config())
                    .missed_lookup("a-person")
                    .await;

                let rows = pool
                    .get()
                    .await
                    .unwrap()
                    .query("SELECT kind, key FROM buckets", &[])
                    .await
                    .unwrap();
                assert_eq!(rows.len(), 4);
                for row in rows {
                    let (kind, key): (String, Vec<u8>) = (row.get("kind"), row.get("key"));
                    assert_eq!(key.len(), 32, "{kind}");
                    for name in ["203.0.113.9", "a-person"] {
                        assert_ne!(key, blake3::hash(name.as_bytes()).as_bytes());
                    }
                }
            })
            .await;
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn an_unknown_key_writes_nothing_and_a_sweep_keeps_what_matters() {
            with_test_pool(PostgresBuckets::build_pool, |pool| async move {
                let [a, b] = instances(&pool).await;
                let limits = PairingLimits::new(&a, pairing_config());
                assert!(limits.look_up("nobody").await.is_ok());
                assert_eq!(count(&pool).await, 0);

                limits.miss(ip("203.0.113.1")).await;
                pool.get()
                    .await
                    .unwrap()
                    .execute("UPDATE buckets SET expires_at = 1", &[])
                    .await
                    .unwrap();
                limits.miss(ip("203.0.113.2")).await;
                b.sweep().await;
                assert_eq!(count(&pool).await, 1);
            })
            .await;
        }
    }

    // ── F4: IdentityActionLimiter ──────────────────────────────────────

    fn action_limiter(max: u32, window_secs: u64) -> IdentityActionLimiter {
        IdentityActionLimiter::new(max, Duration::from_secs(window_secs))
    }

    #[test]
    fn action_limiter_allows_under_cap() {
        let lim = action_limiter(3, 60);
        assert!(lim.check_and_record("alice").is_ok());
        assert!(lim.check_and_record("alice").is_ok());
        assert!(lim.check_and_record("alice").is_ok());
    }

    #[test]
    fn action_limiter_rejects_at_cap() {
        let lim = action_limiter(2, 60);
        assert!(lim.check_and_record("alice").is_ok());
        assert!(lim.check_and_record("alice").is_ok());
        match lim.check_and_record("alice") {
            Err(retry_after) => assert!(retry_after > 0),
            Ok(()) => panic!("Expected rate limit"),
        }
    }

    #[test]
    fn action_limiter_isolates_identities() {
        let lim = action_limiter(1, 60);
        assert!(lim.check_and_record("alice").is_ok());
        // Bob has his own bucket even though alice exhausted hers.
        assert!(lim.check_and_record("bob").is_ok());
        assert!(lim.check_and_record("alice").is_err());
        assert!(lim.check_and_record("bob").is_err());
    }

    #[test]
    fn action_limiter_cleanup_drops_empty_buckets() {
        let lim = action_limiter(10, 0); // window=0 → everything is stale
        lim.check_and_record("alice").ok();
        std::thread::sleep(Duration::from_millis(2));
        lim.cleanup();
        assert!(lim.entries.is_empty());
    }
}
