//! The plan guard: the budget of background work on a subscription.
//!
//! A dollar ceiling means nothing on a person's Claude or ChatGPT plan, but
//! the plan's own windows are real. Here is what the hub knows of them and
//! what it does with that:
//!
//! - **What is read.** Each call on a plan reports its windows: Claude Code's
//!   `rate_limit_event` (`unifiedWindows`, the windows the plan has, by
//!   name; only `five_hour` and `seven_day` have a known length, so a model's
//!   own weekly window is not read), ChatGPT's rate-limit headers (`primary`
//!   and `secondary`, each with its length), and, on the person's own hub,
//!   what this Mac's Claude Code and Codex report. Only windows a plan
//!   reports are read: a plan with no five-hour window has none here.
//! - **Pause.** Background work ([`workforce_common::work_use`]) waits while
//!   any live window of the plan its next turn would run on is at
//!   `[budget.plan] pause_at_percent` or more. It goes on once a newer
//!   reading is under, or the window's reset has passed: background work
//!   that waits makes no calls, so the reset is what frees it when nothing
//!   else reads the plan. With no reading at all, it runs.
//! - **Runaway.** A unit of background work using far more than its usual
//!   share of the plan, or far more turns, in the last hour is stopped
//!   ([`Admission::Stopped`](super::cost_governor::Admission::Stopped)), and
//!   its owner told once, by what stops it (a job is turned off).
//! - **Share.** What each call moved a plan's windows by is counted toward
//!   the work it was made for: the move since the account's last reading,
//!   from any source, so the person's own use between two of a job's calls
//!   is not the job's. Figures are "about": two calls at once share a move.
//!
//! The person's own turns are never held here. Readings, and the person's
//! word that stopped work goes on, are kept in the install's store, so every
//! hub instance reads the same plan, restarted or new; each instance reads
//! them again at most every [`READ_EVERY`]. With no reading at all, nothing
//! is held until there is one.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use parking_lot::Mutex;
use workforce_common::settings::PlanGuardConfig;
use workforce_common::subscription::SubscriptionKind;
use workforce_common::telemetry::TelemetryStore;
use workforce_common::usage::{self, account_key, PlanKind, PlanReading, Window, SEVEN_DAY};
#[cfg(test)]
use workforce_common::work_use::Allowed;
use workforce_common::work_use::{self, Work, WorkUseRow};

use super::logins::resolve::{Credential, Login};

/// How long a unit of work's last hour and week are trusted before they
/// are read again.
/// The threshold of work already under way: it never holds it.
pub const NEVER_PAUSES: f64 = f64::INFINITY;

const STATS_TTL: Duration = Duration::from_secs(30);

/// How long what the store keeps is trusted here before it is read again.
pub const READ_EVERY: Duration = Duration::from_secs(30);

/// How long a reading that didn't move a whole point goes unwritten.
const WRITE_EVERY: Duration = Duration::from_secs(60);

/// How long a runaway that nothing else turns off stays stopped.
pub const RUNAWAY_HOLD: chrono::Duration = chrono::Duration::hours(1);

/// The usual is read over this many hours before the last one.
const USUAL_HOURS: i64 = 7 * 24;

/// How a plan wait's reason begins, so what reads a skipped turn's reason
/// can tell a wait from a refusal.
pub const WAITS_PREFIX: &str = "Background work is waiting:";

/// How many times `runaway_min_percent` new work (no usual yet) may use in
/// an hour before it is a runaway: with nothing to compare, only a lot is.
const NEW_WORK_FLOOR: f64 = 3.0;

/// The fewest hours work must have run on a plan to have a usual on it, when
/// it ran more on other plans: fewer, and it is new on that plan.
const USUAL_MIN_HOURS: u32 = 3;

/// A plan's windows as last read.
#[derive(Debug, Clone, PartialEq)]
struct Book {
    plan: PlanKind,
    windows: Vec<Window>,
    at: DateTime<Utc>,
}

/// Where a plan stands: its fullest live window.
#[derive(Debug, Clone, PartialEq)]
pub struct PlanStanding {
    pub plan: PlanKind,
    pub used_percent: f64,
    pub window_minutes: u32,
    pub resets_at: Option<DateTime<Utc>>,
}

impl PlanStanding {
    /// "your weekly Claude plan is at 83%".
    pub fn says(&self) -> String {
        format!(
            "your {} {} plan is at {}",
            window_words(self.window_minutes),
            plan_words(self.plan),
            points(self.used_percent)
        )
    }
}

/// "83%": a share of a window as every plan word says it, whole points.
pub fn points(share: f64) -> String {
    format!("{}%", share.floor() as i64)
}

/// "weekly", "five-hour", "3-hour", "2-day".
pub fn window_words(minutes: u32) -> String {
    match minutes {
        10_080 => "weekly".into(),
        300 => "five-hour".into(),
        m if m % 1_440 == 0 => format!("{}-day", m / 1_440),
        m if m % 60 == 0 => format!("{}-hour", m / 60),
        m => format!("{m}-minute"),
    }
}

/// "Claude", "ChatGPT".
pub fn plan_words(plan: PlanKind) -> &'static str {
    match plan {
        PlanKind::Claude => "Claude",
        PlanKind::Chatgpt => "ChatGPT",
    }
}

/// The plan a subscription login draws on.
pub fn plan_of(kind: SubscriptionKind) -> PlanKind {
    match kind {
        SubscriptionKind::Claude => PlanKind::Claude,
        SubscriptionKind::ChatGpt => PlanKind::Chatgpt,
    }
}

/// When `w`, read at `read_at`, stops counting: its reset, or (with no reset
/// said) its length after it was read.
fn lapses(w: &Window, read_at: DateTime<Utc>) -> DateTime<Utc> {
    w.resets_at
        .unwrap_or_else(|| read_at + chrono::Duration::minutes(i64::from(w.minutes)))
}

/// Background work on a plan held by the threshold: where the plan stands,
/// the threshold, and when the window holding it lapses.
#[derive(Debug, Clone, PartialEq)]
pub struct Held {
    pub standing: PlanStanding,
    pub threshold: f64,
    pub until: DateTime<Utc>,
}

/// What background work did, and why the guard says what it does.
#[derive(Debug, Clone, PartialEq)]
pub enum Verdict {
    Proceed,
    /// Waits: its plan is past the threshold.
    Waits(String),
    /// Stopped as a runaway. `first`: this check stopped it (tell the
    /// person); else it was stopped before.
    Stopped {
        why: String,
        first: bool,
    },
}

/// One unit of work's use in the last hour against its usual.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Rate {
    pub hour_share: f64,
    pub usual_share: f64,
    pub hour_turns: u64,
    pub usual_turns: f64,
    /// The plan and window its share is of.
    pub of: Option<(PlanKind, u32)>,
}

/// What calls of one work moved of a plan, by window: (plan, minutes, points).
type Moved = Vec<(PlanKind, u32, f64)>;

/// A work's rate as last read: when, and from when it counted.
type CachedRate = (Instant, Option<DateTime<Utc>>, Rate);

/// A runaway stopped: when, until when, and why.
#[derive(Debug, Clone, PartialEq)]
pub struct Stop {
    pub at: DateTime<Utc>,
    pub until: DateTime<Utc>,
    pub why: String,
}

/// The guard's state: what is known of each plan, when each key was last
/// read from the store and last written to it, what each call moved and is
/// not yet counted, the runaways stopped, and when the person last let each
/// unit of work go on (with when that was read).
pub struct PlanGuard {
    books: Mutex<HashMap<String, Book>>,
    read: Mutex<HashMap<String, Instant>>,
    written: Mutex<HashMap<String, (Vec<Window>, Instant)>>,
    unclaimed: Mutex<HashMap<(String, String), Moved>>,
    stops: Mutex<HashMap<String, Stop>>,
    released: Mutex<HashMap<String, (Option<DateTime<Utc>>, Instant)>>,
    rates: Mutex<HashMap<String, CachedRate>>,
    store: parking_lot::RwLock<Option<Arc<dyn TelemetryStore>>>,
}

static GLOBAL: LazyLock<Arc<PlanGuard>> = LazyLock::new(|| Arc::new(PlanGuard::new()));

impl Default for PlanGuard {
    fn default() -> Self {
        Self::new()
    }
}

impl PlanGuard {
    pub fn new() -> Self {
        Self {
            books: Mutex::new(HashMap::new()),
            read: Mutex::new(HashMap::new()),
            written: Mutex::new(HashMap::new()),
            unclaimed: Mutex::new(HashMap::new()),
            stops: Mutex::new(HashMap::new()),
            released: Mutex::new(HashMap::new()),
            rates: Mutex::new(HashMap::new()),
            store: parking_lot::RwLock::new(None),
        }
    }

    /// The hub's.
    pub fn global() -> Arc<Self> {
        Arc::clone(&GLOBAL)
    }

    /// Keep what background work uses in `store`: the first store given
    /// is kept (a hub has one; a test process composes many).
    pub fn keep_in(&self, store: Arc<dyn TelemetryStore>) {
        let mut kept = self.store.write();
        if kept.is_none() {
            *kept = Some(store);
        }
    }

    /// The store what background work uses is kept in.
    pub fn store(&self) -> Option<Arc<dyn TelemetryStore>> {
        self.store.read().clone()
    }

    /// The keys `login`'s readings are kept under: the login, and the plan's
    /// account where that can be told.
    fn keys_of(login: &Login) -> Vec<String> {
        let plan = plan_of(login.kind);
        let mut keys = vec![login_key(login)];
        let account = match &login.credential {
            Credential::ChatGpt(auth) => auth.account_id().and_then(|id| account_key(plan, &[id])),
            Credential::Pooled(id) => super::logins::install_pool::of(&login.slot.vault)
                .and_then(|pool| pool.plan_key(id)),
            Credential::Token(_) => None,
        };
        keys.extend(account.map(|a| account_book(&a)));
        keys
    }

    /// The freshest reading under any of `keys`, the store's included.
    fn freshest(&self, keys: &[String]) -> Option<Book> {
        self.refresh(keys);
        let books = self.books.lock();
        keys.iter()
            .filter_map(|k| books.get(k))
            .max_by_key(|b| b.at)
            .cloned()
    }

    /// A call on `login` read its plan's `windows` at `at`: kept, and what
    /// moved since the plan was last read is the call's, to be counted
    /// toward the background work it is for when it is served. The person's
    /// own calls move nothing any work is counted for.
    pub fn observe(&self, login: &Login, windows: &[Window], at: DateTime<Utc>) {
        if windows.is_empty() {
            return;
        }
        let keys = Self::keys_of(login);
        let plan = plan_of(login.kind);
        let moved = self
            .freshest(&keys)
            .filter(|before| before.at <= at)
            .map(|before| moved(&before, windows))
            .unwrap_or_default();
        if let (false, Some(work)) = (moved.is_empty(), work_use::current()) {
            let mut unclaimed = self.unclaimed.lock();
            let mine = unclaimed.entry((login_key(login), work.key)).or_default();
            for (minutes, share) in moved {
                match mine
                    .iter_mut()
                    .find(|(p, m, _)| *p == plan && *m == minutes)
                {
                    Some(entry) => entry.2 += share,
                    None => mine.push((plan, minutes, share)),
                }
            }
        }
        self.keep(&keys, plan, windows, at);
    }

    /// This computer's own CLI read `plan`'s windows for the account known
    /// by `account` (as [`account_key`] gives it): kept, its use no work's.
    pub fn observe_account(
        &self,
        plan: PlanKind,
        account: &str,
        windows: &[Window],
        at: DateTime<Utc>,
    ) {
        if windows.is_empty() {
            return;
        }
        self.keep(&[account_book(account)], plan, windows, at);
    }

    fn keep(&self, keys: &[String], plan: PlanKind, windows: &[Window], at: DateTime<Utc>) {
        let kept: Vec<&String> = {
            let mut books = self.books.lock();
            keys.iter()
                .filter(|key| {
                    let newer = books.get(*key).is_none_or(|b| b.at <= at);
                    if newer {
                        books.insert(
                            (*key).clone(),
                            Book {
                                plan,
                                windows: windows.to_vec(),
                                at,
                            },
                        );
                    }
                    newer
                })
                .collect()
        };
        let Some(store) = self.store() else {
            return;
        };
        for key in kept.into_iter().filter(|key| self.owes_write(key, windows)) {
            let reading = PlanReading {
                key: key.clone(),
                plan,
                windows: windows.to_vec(),
                at,
            };
            match store.keep_plan_reading(&reading) {
                Ok(()) => {
                    self.written
                        .lock()
                        .insert(key.clone(), (reading.windows, Instant::now()));
                }
                Err(e) => tracing::warn!(error = %e, key = %key, "Failed to keep a plan reading"),
            }
        }
    }

    /// Whether `windows` under `key` say something the store wasn't told:
    /// a window crossed a whole point, or reset, or nothing was written for
    /// [`WRITE_EVERY`].
    fn owes_write(&self, key: &str, windows: &[Window]) -> bool {
        self.written
            .lock()
            .get(key)
            .is_none_or(|(before, at)| at.elapsed() >= WRITE_EVERY || moved_on(before, windows))
    }

    /// Reads again from the store the readings of `keys` not read for
    /// [`READ_EVERY`]; one newer than this instance's replaces it. A store
    /// that can't be read leaves what is known here.
    fn refresh(&self, keys: &[String]) {
        let stale: Vec<String> = {
            let read = self.read.lock();
            keys.iter()
                .filter(|k| read.get(*k).is_none_or(|at| at.elapsed() >= READ_EVERY))
                .cloned()
                .collect()
        };
        self.reread(stale);
    }

    /// Reads `keys`' readings again from the store, now.
    fn reread(&self, stale: Vec<String>) {
        let Some(store) = self.store().filter(|_| !stale.is_empty()) else {
            return;
        };
        match store.plan_readings(&stale) {
            Ok(readings) => {
                let now = Instant::now();
                self.read
                    .lock()
                    .extend(stale.into_iter().map(|key| (key, now)));
                let mut books = self.books.lock();
                for r in readings {
                    if books.get(&r.key).is_none_or(|b| b.at < r.at) {
                        books.insert(
                            r.key,
                            Book {
                                plan: r.plan,
                                windows: r.windows,
                                at: r.at,
                            },
                        );
                    }
                }
            }
            Err(e) => tracing::warn!(error = %e, "Reading the kept plan readings failed"),
        }
    }

    /// A call on `login` was served: what it moved is counted toward the
    /// background work it was for, if any.
    pub fn served(&self, login: &Login, payer: &str) {
        let Some(work) = work_use::current() else {
            return;
        };
        let moved = self
            .unclaimed
            .lock()
            .remove(&(login_key(login), work.key.clone()));
        let (Some(moved), Some(store)) = (moved, self.store()) else {
            return;
        };
        let now = Utc::now();
        for (plan, minutes, share) in moved {
            let row = WorkUseRow::share(&work, Some(payer), plan.as_str(), minutes, share, now);
            if let Err(e) = store.record_work_use(&row) {
                tracing::warn!(error = %e, work = %work.key, "Failed to keep a background work's plan share");
            }
        }
    }

    /// `login`'s plan's fullest live window at `now`, if it has been read,
    /// and when that window lapses.
    fn fullest(&self, login: &Login, now: DateTime<Utc>) -> Option<(PlanStanding, DateTime<Utc>)> {
        let book = self.freshest(&Self::keys_of(login))?;
        book.windows
            .iter()
            .map(|w| (w, lapses(w, book.at)))
            .filter(|(_, until)| *until > now)
            .max_by(|(a, _), (b, _)| a.used_percent.total_cmp(&b.used_percent))
            .map(|(w, until)| {
                (
                    PlanStanding {
                        plan: book.plan,
                        used_percent: w.used_percent,
                        window_minutes: w.minutes,
                        resets_at: w.resets_at,
                    },
                    until,
                )
            })
    }

    /// Whether the freshest reading of `login`'s plan, from any instance,
    /// was taken after `noted` with room at `now` in every plan window, one
    /// whose reset passed [`usage::RESET_GRACE`] ago begun again, as reads
    /// wait for the provider: what ends a cooldown whose refusal was heard
    /// at `noted`. A ChatGPT
    /// workspace's members each have limits of their own, so only the
    /// login's own readings say.
    pub fn room_since(&self, login: &Login, noted: DateTime<Utc>, now: DateTime<Utc>) -> bool {
        let keys = match login.credential {
            Credential::ChatGpt(_) => vec![login_key(login)],
            Credential::Token(_) | Credential::Pooled(_) => Self::keys_of(login),
        };
        let settled = now - usage::RESET_GRACE;
        self.freshest(&keys)
            .is_some_and(|book| book.at > noted && has_room(&usage::as_of(&book.windows, settled)))
    }

    /// Where `login`'s plan stands at `now`: its fullest live window, if it
    /// has been read.
    pub fn standing(&self, login: &Login, now: DateTime<Utc>) -> Option<PlanStanding> {
        self.fullest(login, now).map(|(standing, _)| standing)
    }

    /// Whether `threshold` holds background work on `login` at `now`. A
    /// hold is never judged on a reading kept here alone: it is read again,
    /// so a drop seen by another instance lifts it here at once.
    pub fn holds(&self, threshold: f64, login: &Login, now: DateTime<Utc>) -> Option<Held> {
        let held = || {
            self.fullest(login, now)
                .filter(|(standing, _)| standing.used_percent >= threshold)
                .map(|(standing, until)| Held {
                    standing,
                    threshold,
                    until,
                })
        };
        held().and_then(|_| {
            self.reread(Self::keys_of(login));
            held()
        })
    }

    /// Whether background `work` runs its next turn, which would run on
    /// `login` (`None`: not on a plan, or none could be told). A runaway is
    /// judged by what the person said of it ([`Work::allowed`]).
    pub fn check(
        &self,
        cfg: &PlanGuardConfig,
        threshold: f64,
        work: &Work,
        login: Option<&Login>,
        now: DateTime<Utc>,
    ) -> Verdict {
        let allowed = work.allowed;
        if !cfg.enabled {
            return Verdict::Proceed;
        }
        let since = [allowed.resumed_at, self.released_at(&work.key)]
            .into_iter()
            .flatten()
            .max();
        if let Some(stop) = self.stopped(&work.key, since, now) {
            return Verdict::Stopped {
                why: stop.why,
                first: false,
            };
        }
        if let Some(held) = login
            .filter(|_| !allowed.past_limit(now))
            .and_then(|l| self.holds(threshold, l, now))
        {
            return Verdict::Waits(waits_why(&held));
        }
        let rate = self.rate(work, since, now);
        match runaway(cfg, work, &rate, allowed.hourly_limit) {
            Some(why) => Verdict::Stopped {
                why: self.stop(&work.key, why, now).why,
                first: true,
            },
            None => Verdict::Proceed,
        }
    }

    /// Stops `key` as a runaway at `now`, for `why`, for [`RUNAWAY_HOLD`]
    /// unless the person resumes it first.
    pub fn stop(&self, key: &str, why: String, now: DateTime<Utc>) -> Stop {
        let stop = Stop {
            at: now,
            until: now + RUNAWAY_HOLD,
            why,
        };
        self.stops.lock().insert(key.to_string(), stop.clone());
        stop
    }

    /// `work`'s stop as a runaway, while it lasts: until its hold lapses,
    /// or the person resumes it after it was stopped.
    fn stopped(
        &self,
        key: &str,
        resumed_at: Option<DateTime<Utc>>,
        now: DateTime<Utc>,
    ) -> Option<Stop> {
        let mut stops = self.stops.lock();
        match stops.get(key) {
            Some(stop) if stop.until > now && resumed_at.is_none_or(|r| r < stop.at) => {
                Some(stop.clone())
            }
            Some(_) => {
                stops.remove(key);
                None
            }
            None => None,
        }
    }

    /// Whether `key` is stopped as a runaway now.
    pub fn is_stopped(&self, key: &str) -> bool {
        self.stop_of(key, Utc::now()).is_some()
    }

    /// `key`'s stop as a runaway at `now`, while it lasts.
    pub fn stop_of(&self, key: &str, now: DateTime<Utc>) -> Option<Stop> {
        self.stopped(key, None, now)
    }

    /// Lets `key` go on if the stop it is under began `at`: an answer to an
    /// older stop never lets go of a newer one. Whether it did.
    pub fn release_stop(&self, key: &str, at: DateTime<Utc>) -> bool {
        let now = Utc::now();
        let released = {
            let mut stops = self.stops.lock();
            let current = stops.get(key).is_some_and(|s| s.at == at && s.until > now);
            current && stops.remove(key).is_some()
        };
        if released {
            self.resumed(key, now);
        }
        released
    }

    /// Lets `work` go on: the person resumed it. What it did before now is
    /// not held against it.
    pub fn release(&self, key: &str) {
        self.stops.lock().remove(key);
        self.resumed(key, Utc::now());
    }

    fn resumed(&self, key: &str, at: DateTime<Utc>) {
        self.rates.lock().remove(key);
        self.released
            .lock()
            .insert(key.to_string(), (Some(at), Instant::now()));
        if let Some(store) = self.store() {
            if let Err(e) = store.keep_work_resumed(key, at) {
                tracing::warn!(error = %e, work = %key, "Failed to keep a background work's resume");
            }
        }
    }

    /// When the person last let `key` go on, here or on any instance: read
    /// again from the store at most every [`READ_EVERY`], and on every check
    /// while it stands stopped here, so a release elsewhere lifts it at once.
    fn released_at(&self, key: &str) -> Option<DateTime<Utc>> {
        let known = self.released.lock().get(key).copied();
        let here = known.and_then(|(at, _)| at);
        let stopped = self.stops.lock().contains_key(key);
        match (known, self.store()) {
            (Some((_, read)), _) if !stopped && read.elapsed() < READ_EVERY => here,
            (_, None) => here,
            (_, Some(store)) => {
                let kept = store.work_resumed(key).unwrap_or_else(|e| {
                    tracing::warn!(error = %e, work = %key, "Reading a background work's resume failed");
                    None
                });
                let at = here.max(kept);
                self.released
                    .lock()
                    .insert(key.to_string(), (at, Instant::now()));
                at
            }
        }
    }

    /// A turn of `work` began, billed to `payer`, on `plan` when it runs on
    /// one.
    pub fn began(&self, work: &Work, payer: Option<&str>, plan: Option<PlanKind>) {
        let Some(store) = self.store() else {
            return;
        };
        let row = WorkUseRow::turn(work, payer, plan.map(PlanKind::as_str), Utc::now());
        if let Err(e) = store.record_work_use(&row) {
            tracing::warn!(error = %e, work = %work.key, "Failed to keep a background work's turn");
        }
        // The next check reads it: a loop is caught on the turn that makes it one.
        self.rates.lock().remove(&work.key);
    }

    /// `work`'s last hour (from `since`, when later) against its usual,
    /// cached for [`STATS_TTL`].
    fn rate(&self, work: &Work, since: Option<DateTime<Utc>>, now: DateTime<Utc>) -> Rate {
        if let Some((at, of, rate)) = self.rates.lock().get(&work.key) {
            if at.elapsed() < STATS_TTL && *of == since {
                return rate.clone();
            }
        }
        let Some(store) = self.store() else {
            return Rate::default();
        };
        // Summed in the store: the hour (from `since`, when later), and the
        // week before it.
        let hour_ago = now - chrono::Duration::hours(1);
        let hour_from = since.map_or(hour_ago, |s| s.max(hour_ago));
        let read = store
            .work_use_sums(hour_from, now, Some(&work.key), None, None)
            .and_then(|hour| {
                let from = now - chrono::Duration::hours(USUAL_HOURS + 1);
                let before = store.work_use_sums(from, hour_ago, Some(&work.key), None, None)?;
                let turn_hours = store.work_turn_hours(from, hour_ago, &work.key)?;
                Ok((hour, before, turn_hours))
            });
        let rate = match read {
            Ok((hour, before, turn_hours)) => rate_from(&hour, &before, turn_hours),
            Err(e) => {
                // Fails open: a broken store never stops work.
                tracing::warn!(error = %e, work = %work.key, "Reading a background work's use failed");
                return Rate::default();
            }
        };
        self.rates
            .lock()
            .insert(work.key.clone(), (Instant::now(), since, rate.clone()));
        rate
    }
}

/// Whether `windows` have room in every window of the plan's own (a week
/// or shorter), and say at least one.
pub fn has_room(windows: &[Window]) -> bool {
    let plan: Vec<&Window> = windows.iter().filter(|w| w.minutes <= SEVEN_DAY).collect();
    !plan.is_empty() && plan.iter().all(|w| w.used_percent < 100.0)
}

/// The key a login's readings are kept under.
fn login_key(login: &Login) -> String {
    format!("login:{}:{}", login.kind.label(), login.key.fingerprint)
}

/// The key an account's readings are kept under.
fn account_book(account: &str) -> String {
    format!("account:{account}")
}

/// What `windows` moved since `before`, per window length: a window that
/// reset since counts from nothing.
fn moved(before: &Book, windows: &[Window]) -> Vec<(u32, f64)> {
    windows
        .iter()
        .filter_map(|w| {
            let prior = before.windows.iter().find(|b| b.minutes == w.minutes)?;
            let same = match (prior.resets_at, w.resets_at) {
                (Some(a), Some(b)) => (a - b).num_seconds().abs() < 120,
                _ => true,
            };
            let delta = if same {
                w.used_percent - prior.used_percent
            } else {
                w.used_percent
            };
            (delta > 0.0).then_some((w.minutes, delta))
        })
        .collect()
}

/// Whether `now` says something `before` didn't: a window crossed a whole
/// point (so no limit is crossed unwritten), reset, or came or went.
fn moved_on(before: &[Window], now: &[Window]) -> bool {
    before.len() != now.len()
        || now.iter().any(|w| {
            before
                .iter()
                .find(|b| b.minutes == w.minutes)
                .is_none_or(|b| {
                    b.resets_at != w.resets_at || b.used_percent.floor() != w.used_percent.floor()
                })
        })
}

fn waits_why(held: &Held) -> String {
    let until = held.standing.resets_at.map_or_else(String::new, |r| {
        format!(", or until it resets at {}", r.format("%a %H:%M UTC"))
    });
    format!(
        "{WAITS_PREFIX} {}, and background work pauses from {} so the plan is left for you. It goes on by itself once usage is under that{until}.",
        held.standing.says(),
        points(held.threshold)
    )
}

/// `rows` of one unit of work over the last hour and the week before it.
/// What it did in the hour before `since` (the person resumed it then) is
/// neither the hour's nor its usual. [`rate_from`], summed here as the store
/// sums them.
pub fn rate_of(rows: &[WorkUseRow], since: Option<DateTime<Utc>>, now: DateTime<Utc>) -> Rate {
    let hour_ago = now - chrono::Duration::hours(1);
    let (hour, before): (Vec<_>, Vec<_>) = rows
        .iter()
        .filter(|r| r.at < hour_ago || since.is_none_or(|s| r.at >= s))
        .cloned()
        .partition(|r| r.at >= hour_ago);
    let turn_hours = turn_hours_of(&before);
    rate_from(&sums_of(hour), &sums_of(before), turn_hours)
}

/// The clock hours `rows`' turns began in, on any plan, as the store counts
/// them.
fn turn_hours_of(rows: &[WorkUseRow]) -> u32 {
    let hours: std::collections::HashSet<i64> = rows
        .iter()
        .filter(|r| r.window_minutes.is_none() && r.turns > 0)
        .map(|r| r.at.timestamp().div_euclid(3_600))
        .collect();
    u32::try_from(hours.len()).unwrap_or(u32::MAX)
}

/// `rows` summed by work and plan window, as the store sums them.
fn sums_of(rows: Vec<WorkUseRow>) -> Vec<work_use::WorkUseSum> {
    use std::collections::HashSet;
    let mut sums: Vec<(work_use::WorkUseSum, HashSet<i64>)> = Vec::new();
    for r in rows {
        let hour = r.at.timestamp().div_euclid(3_600);
        match sums.iter_mut().find(|(s, _)| {
            s.row.work == r.work && s.row.plan == r.plan && s.row.window_minutes == r.window_minutes
        }) {
            Some((s, hours)) => {
                s.row.at = s.row.at.min(r.at);
                s.row.share += r.share;
                s.row.turns += r.turns;
                s.row.tokens += r.tokens;
                hours.insert(hour);
            }
            None => sums.push((
                work_use::WorkUseSum { row: r, hours: 0 },
                HashSet::from([hour]),
            )),
        }
    }
    sums.into_iter()
        .map(|(mut s, hours)| {
            s.hours = hours.len() as u32;
            s
        })
        .collect()
}

/// One unit of work's last hour against its usual: what it uses in an hour
/// it runs in, so a job that runs once a day is held to its own run, not to
/// a day of nothing. Its share is of the hour's plan, over the hours it ran
/// on that plan: work that ran in other hours, on another plan, and barely on
/// this one has no usual on it yet. `turn_hours` is the hours its turns
/// began in before the last, across every plan it ran on.
pub fn rate_from(
    hour: &[work_use::WorkUseSum],
    before: &[work_use::WorkUseSum],
    turn_hours: u32,
) -> Rate {
    let longest = |sums: &[work_use::WorkUseSum]| {
        sums.iter()
            .filter_map(|s| Some((s.row.plan.clone()?, s.row.window_minutes?, s.row.share)))
            .max_by(|(_, a, a_share), (_, b, b_share)| a.cmp(b).then(a_share.total_cmp(b_share)))
            .map(|(plan, minutes, _)| (plan, minutes))
    };
    let of = longest(hour).or_else(|| longest(before));
    let of_plan = |s: &&work_use::WorkUseSum| {
        of.as_ref()
            .is_some_and(|(plan, _)| s.row.plan.as_deref() == Some(plan.as_str()))
    };
    let on_window = |sums: &[work_use::WorkUseSum]| -> (f64, u32) {
        sums.iter()
            .filter(of_plan)
            .filter(|s| {
                of.as_ref()
                    .is_some_and(|(_, minutes)| s.row.window_minutes == Some(*minutes))
            })
            .fold((0.0, 0), |(share, hours), s| {
                (share + s.row.share, hours.max(s.hours))
            })
    };
    let turned = || {
        before
            .iter()
            .filter(|s| s.row.window_minutes.is_none() && s.row.turns > 0)
    };
    let capped = |h: u32| h.min(USUAL_HOURS as u32);
    // The hours its turns began in, on any plan (an hour with turns on two
    // counts once), else the most it was read in on one.
    let hours = match turn_hours {
        0 => before.iter().map(|s| s.hours).max().unwrap_or(0),
        h => h,
    };
    let hours = capped(hours);
    let (usual_total, moved_hours) = on_window(before);
    let plan_hours = capped(
        turned()
            .filter(of_plan)
            .map(|s| s.hours)
            .max()
            .unwrap_or(0)
            .max(moved_hours),
    );
    let elsewhere: u32 = turned()
        .filter(|s| s.row.plan.is_some() && !of_plan(s))
        .map(|s| s.hours)
        .sum();
    let usual_share = match plan_hours {
        h if h < USUAL_MIN_HOURS.min(elsewhere) => 0.0,
        0 => 0.0,
        h => usual_total / f64::from(h),
    };
    let turns_of = |sums: &[work_use::WorkUseSum]| -> u64 {
        sums.iter().map(|s| u64::from(s.row.turns)).sum()
    };
    let usual_turns = match hours {
        0 => 0.0,
        h => turns_of(before) as f64 / f64::from(h),
    };
    Rate {
        hour_share: on_window(hour).0,
        usual_share,
        hour_turns: turns_of(hour),
        usual_turns,
        of: of.and_then(|(plan, minutes)| PlanKind::parse(&plan).map(|p| (p, minutes))),
    }
}

/// Why `rate` makes `work` a runaway, if it does.
fn runaway(cfg: &PlanGuardConfig, work: &Work, rate: &Rate, limit: Option<f64>) -> Option<String> {
    let multiple = cfg.runaway_multiple.max(1.0);
    let of = rate
        .of
        .map(|(plan, minutes)| format!("your {} {} plan", window_words(minutes), plan_words(plan)));
    let what = work_words(work);
    let share = |p: f64| format!("{}%", (p * 10.0).round() / 10.0);
    let times = |now: f64, usual: f64| {
        if usual > 0.0 {
            format!(", about {}× its usual", (now / usual).round() as i64)
        } else {
            String::new()
        }
    };
    let floor = cfg.runaway_min_percent.max(0.0);
    let by_share = match limit {
        Some(limit) => rate.hour_share >= limit.max(0.0) && rate.hour_share > 0.0,
        // New work has no usual to be far past: held to a higher floor.
        None if rate.usual_share <= 0.0 => rate.hour_share >= NEW_WORK_FLOOR * floor.max(0.1),
        None => {
            rate.hour_share >= floor
                && rate.hour_share > 0.0
                && rate.hour_share >= multiple * rate.usual_share
        }
    };
    if by_share {
        let of = of.unwrap_or_else(|| "your plan".into());
        let past = match limit {
            Some(limit) => format!(", past the {} an hour you allowed it", share(limit)),
            None => times(rate.hour_share, rate.usual_share),
        };
        return Some(format!(
            "{what} used {} of {of} in the last hour{past}. I've paused it.",
            share(rate.hour_share)
        ));
    }
    // Turns are its measure only where the person set no share an hour;
    // new work is held to a higher floor, as for its share.
    let floor = u64::from(cfg.runaway_turns_per_hour);
    let floor = match rate.usual_turns <= 0.0 {
        true => (floor as f64 * NEW_WORK_FLOOR) as u64,
        false => floor,
    };
    let by_turns = limit.is_none()
        && floor > 0
        && rate.hour_turns >= floor
        && (rate.usual_turns <= 0.0 || rate.hour_turns as f64 >= multiple * rate.usual_turns);
    by_turns.then(|| {
        format!(
            "{what} began {} turns in the last hour{}. I've paused it.",
            rate.hour_turns,
            times(rate.hour_turns as f64, rate.usual_turns)
        )
    })
}

/// "Your 'email check' job", "Atlas's own turns".
pub fn work_words(work: &Work) -> String {
    use workforce_common::work_use::WorkKind;
    match work.kind() {
        WorkKind::Job => format!("Your '{}' job", work.label),
        WorkKind::Monitor => format!("Your '{}' monitor", work.label),
        _ => work.label.clone(),
    }
}

/// What the person can do about a stopped runaway, in words an agent acts on.
pub fn stopped_choices(work: &Work) -> String {
    use workforce_common::work_use::WorkKind;
    match work.kind() {
        WorkKind::Job => "Resume it, keep it paused, or raise its limit (say how much of the plan an hour it may use).".into(),
        WorkKind::Monitor => "Turn it back on, keep it off, or change what it watches.".into(),
        _ => "It goes on by itself in an hour.".into(),
    }
}

/// What a recurring job would use of the person's plan, said before it is
/// made or made to run more often.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct PlanEstimate {
    /// In words: "Runs about 144 times a day ≈ 4% of your weekly Claude plan
    /// a day (28% a week), going by its past runs."
    pub text: String,
    /// Points of the plan's longest window a day, when there is anything to
    /// go by.
    pub per_day_percent: Option<f64>,
    pub window_minutes: Option<u32>,
    /// At least `[budget.plan] notable_daily_percent` a day: say so.
    pub expensive: bool,
}

impl PlanEstimate {
    /// From a week of `rows`: the share a run of `job_id` took (a turn is a
    /// run), else a run of any of `agent`'s jobs, times `runs_per_day`.
    pub fn of(
        rows: &[WorkUseRow],
        plan: PlanKind,
        agent: &str,
        job_id: Option<&str>,
        runs_per_day: f64,
        notable: f64,
    ) -> Self {
        let ours = |r: &&WorkUseRow| r.plan.as_deref().is_none_or(|p| p == plan.as_str());
        let own = job_id.map(|id| format!("job:{id}"));
        let of_job: Vec<WorkUseRow> = rows
            .iter()
            .filter(ours)
            .filter(|r| Some(&r.work) == own.as_ref())
            .cloned()
            .collect();
        let of_agent: Vec<WorkUseRow> = rows
            .iter()
            .filter(ours)
            .filter(|r| r.agent_id == agent && r.work.starts_with("job:"))
            .cloned()
            .collect();
        let per_run = |rows: Vec<WorkUseRow>| -> Option<(u32, f64)> {
            let used = work_use::fold(rows);
            let turns: u64 = used.iter().map(|u| u.turns).sum();
            let longest = used
                .iter()
                .flat_map(|u| u.shares.iter())
                .map(|s| s.window_minutes)
                .max()?;
            let share: f64 = used
                .iter()
                .flat_map(|u| u.shares.iter())
                .filter(|s| s.window_minutes == longest)
                .map(|s| s.share)
                .sum();
            (turns > 0).then(|| (longest, share / turns as f64))
        };
        let runs = match runs_per_day {
            r if r >= 10.0 => format!("about {r:.0} times a day"),
            r if r >= 1.0 => format!("about {r:.1} times a day"),
            r => format!("about {:.1} times a week", r * 7.0),
        };
        let (from, found) = match per_run(of_job) {
            Some(found) => ("its past runs", Some(found)),
            None => ("this agent's other jobs", per_run(of_agent)),
        };
        let Some((minutes, share)) = found else {
            return Self {
                text: format!(
                    "Runs {runs} on your {} plan; there are no past runs to say how much of it yet.",
                    plan_words(plan)
                ),
                per_day_percent: None,
                window_minutes: None,
                expensive: false,
            };
        };
        let per_day = share * runs_per_day;
        let window = window_words(minutes);
        let mut text = format!(
            "Runs {runs} ≈ {} of your {window} {} plan a day",
            percent(per_day),
            plan_words(plan)
        );
        if minutes >= 2 * 1_440 {
            let days = f64::from(minutes) / 1_440.0;
            text.push_str(&format!(
                " ({} a {})",
                percent(per_day * days),
                match minutes {
                    10_080 => "week".to_string(),
                    _ => format!("{window} window"),
                }
            ));
        }
        text.push_str(&format!(", going by {from}."));
        Self {
            text,
            per_day_percent: Some(per_day),
            window_minutes: Some(minutes),
            expensive: per_day >= notable,
        }
    }
}

fn percent(p: f64) -> String {
    match p {
        p if p < 0.1 => "under 0.1%".into(),
        p if p < 10.0 => format!("{p:.1}%"),
        p => format!("{p:.0}%"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_jobs_estimate_goes_by_its_past_runs_else_the_agents_other_jobs() {
        let now = Utc::now();
        let old = Work::job("atlas", "j1", "email check");
        let mut rows = Vec::new();
        for _ in 0..10 {
            rows.push(WorkUseRow::turn(&old, Some("p"), Some("claude"), now));
            rows.push(WorkUseRow::share(
                &old,
                Some("p"),
                "claude",
                10_080,
                0.03,
                now,
            ));
            rows.push(WorkUseRow::share(&old, Some("p"), "claude", 300, 0.5, now));
        }
        // Every 10 minutes, from the agent's other job: 0.03 a run.
        let new = PlanEstimate::of(&rows, PlanKind::Claude, "atlas", None, 144.0, 5.0);
        assert_eq!(
            new.text,
            "Runs about 144 times a day ≈ 4.3% of your weekly Claude plan a day (30% a week), \
             going by this agent's other jobs."
        );
        assert!(!new.expensive);
        let busy = PlanEstimate::of(&rows, PlanKind::Claude, "atlas", Some("j1"), 288.0, 5.0);
        assert!(
            busy.text.ends_with("going by its past runs."),
            "{}",
            busy.text
        );
        assert!(busy.expensive);
        let none = PlanEstimate::of(&[], PlanKind::Chatgpt, "atlas", None, 0.5, 5.0);
        assert_eq!(
            none.text,
            "Runs about 3.5 times a week on your ChatGPT plan; there are no past runs to say how much of it yet."
        );
        assert_eq!(none.per_day_percent, None);
    }

    fn at(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().to_utc()
    }

    fn login(token: &str) -> Login {
        super::super::logins::test_support::claude_login(token)
    }

    fn week(used: f64, reset: &str) -> Window {
        Window {
            used_percent: used,
            resets_at: Some(at(reset)),
            minutes: 10_080,
        }
    }

    fn cfg() -> PlanGuardConfig {
        PlanGuardConfig::default()
    }

    #[test]
    fn background_waits_past_the_threshold_and_goes_on_once_under_or_reset() {
        let guard = PlanGuard::new();
        let l = login("aa");
        let job = Work::job("atlas", "j1", "email check");
        let now = at("2026-11-19T10:00:00Z");
        assert_eq!(
            guard.check(&cfg(), 80.0, &job, Some(&l), now),
            Verdict::Proceed,
            "nothing read: it runs"
        );
        guard.observe(&l, &[week(83.0, "2026-11-23T09:00:00Z")], now);
        match guard.check(&cfg(), 80.0, &job, Some(&l), now) {
            Verdict::Waits(why) => {
                assert!(why.contains("your weekly Claude plan is at 83%"), "{why}");
                assert!(why.contains("pauses from 80%"), "{why}");
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(
            guard.check(&cfg(), 90.0, &job, Some(&l), now),
            Verdict::Proceed,
            "configurable"
        );
        // Past the reset, with nothing read since: it goes on.
        let after = at("2026-11-23T09:00:01Z");
        assert_eq!(
            guard.check(&cfg(), 80.0, &job, Some(&l), after),
            Verdict::Proceed
        );
        // A newer, lower reading frees it too.
        guard.observe(
            &l,
            &[week(40.0, "2026-11-30T09:00:00Z")],
            at("2026-11-23T10:00:00Z"),
        );
        assert_eq!(
            guard.check(&cfg(), 80.0, &job, Some(&l), at("2026-11-23T10:00:00Z")),
            Verdict::Proceed
        );
        assert_eq!(
            guard.check(&cfg(), 80.0, &job, None, now),
            Verdict::Proceed,
            "not on a plan"
        );
        let mut off = cfg();
        off.enabled = false;
        guard.observe(
            &l,
            &[week(99.0, "2026-11-30T09:00:00Z")],
            at("2026-11-23T11:00:00Z"),
        );
        assert_eq!(
            guard.check(&off, 80.0, &job, Some(&l), at("2026-11-23T11:00:00Z")),
            Verdict::Proceed
        );
    }

    #[test]
    fn the_threshold_holds_from_its_share_until_the_window_lapses_and_waits_with_it() {
        let guard = PlanGuard::new();
        let l = login("ab");
        let job = Work::job("atlas", "j1", "email check");
        let now = at("2026-11-19T10:00:00Z");
        assert_eq!(guard.holds(80.0, &l, now), None, "nothing read");
        guard.observe(&l, &[week(79.9, "2026-11-23T09:00:00Z")], now);
        assert_eq!(guard.holds(80.0, &l, now), None, "under");
        guard.observe(
            &l,
            &[
                week(80.0, "2026-11-23T09:00:00Z"),
                Window {
                    used_percent: 30.0,
                    resets_at: None,
                    minutes: 300,
                },
            ],
            now,
        );
        let held = guard.holds(80.0, &l, now).unwrap();
        assert_eq!(
            (held.standing.used_percent, held.threshold, held.until),
            (80.0, 80.0, at("2026-11-23T09:00:00Z"))
        );
        assert!(matches!(
            guard.check(&cfg(), 80.0, &job, Some(&l), now),
            Verdict::Waits(_)
        ));
        assert_eq!(
            guard.holds(80.0, &l, at("2026-11-23T09:00:00Z")),
            None,
            "its window reset"
        );
        let unsaid = login("ac");
        guard.observe(
            &unsaid,
            &[Window {
                used_percent: 90.0,
                resets_at: None,
                minutes: 300,
            }],
            now,
        );
        assert_eq!(
            guard.holds(80.0, &unsaid, now).unwrap().until,
            now + chrono::Duration::hours(5),
            "a window with no reset said lapses its length after it was read"
        );
        assert_eq!(
            guard.check(
                &cfg(),
                80.0,
                &job,
                Some(&unsaid),
                now + chrono::Duration::hours(5)
            ),
            Verdict::Proceed
        );
    }

    #[test]
    fn a_reading_older_than_the_one_kept_never_replaces_it() {
        let guard = PlanGuard::new();
        let l = login("bb");
        guard.observe(
            &l,
            &[week(85.0, "2026-11-23T09:00:00Z")],
            at("2026-11-19T10:00:00Z"),
        );
        guard.observe(
            &l,
            &[week(10.0, "2026-11-23T09:00:00Z")],
            at("2026-11-19T09:00:00Z"),
        );
        let s = guard.standing(&l, at("2026-11-19T10:00:00Z")).unwrap();
        assert_eq!(s.used_percent, 85.0);
    }

    #[test]
    fn what_a_call_moved_is_its_own_and_the_persons_use_between_is_not() {
        let guard = PlanGuard::new();
        let store: Arc<dyn TelemetryStore> =
            Arc::new(workforce_common::persistence::SqliteStore::in_memory().unwrap());
        guard.keep_in(Arc::clone(&store));
        let l = login("cc");
        let reset = "2026-11-23T09:00:00Z";
        guard.observe(&l, &[week(10.0, reset)], at("2026-11-19T09:00:00Z"));
        let job = Work::job("atlas", "j1", "email check");
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        rt.block_on(work_use::within(job.clone(), async {
            guard.observe(&l, &[week(12.0, reset)], at("2026-11-19T09:05:00Z"));
            guard.served(&l, "p1");
        }));
        // An interactive call moves it too: never the job's.
        guard.observe(&l, &[week(15.0, reset)], at("2026-11-19T09:06:00Z"));
        guard.served(&l, "p1");
        // The person's call read mid-turn (served only at its end), then a
        // job's call served: the job takes only what its own call moved.
        guard.observe(&l, &[week(18.0, reset)], at("2026-11-19T09:07:00Z"));
        rt.block_on(work_use::within(job.clone(), async {
            guard.observe(&l, &[week(18.5, reset)], at("2026-11-19T09:08:00Z"));
            guard.served(&l, "p1");
        }));
        guard.served(&l, "p1");
        let rows = store
            .work_use_rows(
                at("2026-01-01T00:00:00Z"),
                Utc::now(),
                None,
                Some(&job.key),
                None,
            )
            .unwrap();
        let used = work_use::fold(rows);
        assert_eq!(used[0].longest_share().unwrap().share, 2.5);
    }

    #[test]
    fn a_daily_job_is_held_to_its_own_run_and_new_work_to_a_higher_floor() {
        let job = Work::job("atlas", "daily", "morning brief");
        let now = at("2026-11-19T10:00:00Z");
        // A week of one 3.5% run a day, with a subagent's turn beside it.
        let mut rows = Vec::new();
        for d in 1..=6 {
            let t = now - chrono::Duration::days(d);
            rows.push(WorkUseRow::share(&job, Some("p"), "claude", 10_080, 3.5, t));
            rows.push(WorkUseRow::turn(&job, Some("p"), Some("claude"), t));
            rows.push(WorkUseRow::turn(&job, Some("p"), Some("claude"), t));
        }
        let mut today = rows.clone();
        let t = now - chrono::Duration::minutes(10);
        today.push(WorkUseRow::share(&job, Some("p"), "claude", 10_080, 3.6, t));
        today.push(WorkUseRow::turn(&job, Some("p"), Some("claude"), t));
        let rate = rate_of(&today, None, now);
        assert!((rate.usual_share - 3.5).abs() < 0.01, "{rate:?}");
        assert!(
            runaway(&cfg(), &job, &rate, None).is_none(),
            "its usual run"
        );
        // Run ten times over in the hour: a runaway.
        let mut looped = rows;
        looped.push(WorkUseRow::share(
            &job,
            Some("p"),
            "claude",
            10_080,
            36.0,
            t,
        ));
        assert!(runaway(&cfg(), &job, &rate_of(&looped, None, now), None).is_some());
        // New work: 4% in its first hour is not yet a runaway; 9% is.
        let new = Work::job("atlas", "new", "fresh");
        let first = |share| {
            rate_of(
                &[
                    WorkUseRow::share(&new, Some("p"), "claude", 10_080, share, t),
                    WorkUseRow::turn(&new, Some("p"), Some("claude"), t),
                ],
                None,
                now,
            )
        };
        assert!(runaway(&cfg(), &new, &first(4.0), None).is_none());
        assert!(runaway(&cfg(), &new, &first(9.0), None).is_some());
        // A limit the person set replaces the turns floor too.
        let mut busy = vec![];
        for _ in 0..400 {
            busy.push(WorkUseRow::turn(&new, Some("p"), Some("claude"), t));
        }
        let busy = rate_of(&busy, None, now);
        assert!(runaway(&cfg(), &new, &busy, None).is_some());
        assert!(runaway(&cfg(), &new, &busy, Some(5.0)).is_none());
    }

    fn rows_for(
        job: &Work,
        hour_share: f64,
        hour_turns: u32,
        now: DateTime<Utc>,
    ) -> Vec<WorkUseRow> {
        let mut rows = Vec::new();
        // A week of 0.1 points and 6 turns an hour.
        for h in 2..=(7 * 24) {
            let t = now - chrono::Duration::hours(h);
            rows.push(WorkUseRow::share(job, Some("p"), "claude", 10_080, 0.1, t));
            for _ in 0..6 {
                rows.push(WorkUseRow::turn(job, Some("p"), Some("claude"), t));
            }
        }
        let t = now - chrono::Duration::minutes(10);
        rows.push(WorkUseRow::share(
            job,
            Some("p"),
            "claude",
            10_080,
            hour_share,
            t,
        ));
        for _ in 0..hour_turns {
            rows.push(WorkUseRow::turn(job, Some("p"), Some("claude"), t));
        }
        rows
    }

    fn rate_of_all(rows: &[WorkUseRow], now: DateTime<Utc>) -> Rate {
        rate_of(rows, None, now)
    }

    #[test]
    fn a_job_using_far_more_than_its_usual_is_a_runaway_said_in_plain_words() {
        let job = Work::job("atlas", "j1", "email check");
        let now = at("2026-11-19T10:00:00Z");
        let rate = rate_of_all(&rows_for(&job, 4.0, 6, now), now);
        assert!((rate.usual_share - 0.1).abs() < 0.01, "{rate:?}");
        let why = runaway(&cfg(), &job, &rate, None).unwrap();
        assert_eq!(
            why,
            "Your 'email check' job used 4% of your weekly Claude plan in the last hour, about 40× its usual. I've paused it."
        );
        let usual = rate_of_all(&rows_for(&job, 0.1, 6, now), now);
        assert!(runaway(&cfg(), &job, &usual, None).is_none());
        // Under the floor nothing is a runaway, however far past its usual.
        let small = rate_of_all(&rows_for(&job, 2.0, 6, now), now);
        assert!(runaway(&cfg(), &job, &small, None).is_none());
        // A limit the person raised replaces the usual.
        assert!(runaway(&cfg(), &job, &rate, Some(5.0)).is_none());
        let past = runaway(&cfg(), &job, &rate, Some(3.0)).unwrap();
        assert!(
            past.contains("past the 3% an hour you allowed it"),
            "{past}"
        );
        // Turns alone: a loop that moves nothing measurable.
        let looping = rate_of_all(&rows_for(&job, 0.0, 200, now), now);
        let why = runaway(&cfg(), &job, &looping, None).unwrap();
        assert!(
            why.contains("began 200 turns in the last hour, about 33× its usual"),
            "{why}"
        );
    }

    #[test]
    fn a_runaway_is_told_once_and_stays_stopped_until_released() {
        let guard = PlanGuard::new();
        let store: Arc<dyn TelemetryStore> =
            Arc::new(workforce_common::persistence::SqliteStore::in_memory().unwrap());
        guard.keep_in(Arc::clone(&store));
        let job = Work::job("atlas", "j1", "email check");
        for _ in 0..370 {
            guard.began(&job, Some("p"), None);
        }
        let now = Utc::now();
        let first = guard.check(&cfg(), 80.0, &job, None, now);
        assert!(
            matches!(first, Verdict::Stopped { first: true, .. }),
            "{first:?}"
        );
        let again = guard.check(&cfg(), 80.0, &job, None, now);
        assert!(
            matches!(again, Verdict::Stopped { first: false, .. }),
            "{again:?}"
        );
        // Resumed: what it did before is not held against it.
        guard.release(&job.key);
        assert_eq!(
            guard.check(&cfg(), 80.0, &job, None, Utc::now()),
            Verdict::Proceed
        );
        // Another instance on the same store honours that resume.
        let other = PlanGuard::new();
        other.keep_in(Arc::clone(&store));
        assert_eq!(
            other.check(&cfg(), 80.0, &job, None, Utc::now()),
            Verdict::Proceed
        );
        // A job resumed (kept on the job itself, across restarts) likewise,
        // where nothing else says so.
        let elsewhere: Arc<dyn TelemetryStore> =
            Arc::new(workforce_common::persistence::SqliteStore::in_memory().unwrap());
        let other = PlanGuard::new();
        other.keep_in(Arc::clone(&elsewhere));
        for _ in 0..370 {
            other.began(&job, Some("p"), None);
        }
        let resumed = job.clone().allowing(Allowed {
            resumed_at: Some(Utc::now()),
            ..Allowed::default()
        });
        assert_eq!(
            other.check(&cfg(), 80.0, &resumed, None, Utc::now()),
            Verdict::Proceed
        );
        assert!(matches!(
            other.check(&cfg(), 80.0, &job, None, Utc::now()),
            Verdict::Stopped { first: true, .. }
        ));
        // The same guard, the job turned back on after it was stopped: it
        // goes on at once.
        let back_on = job.clone().allowing(Allowed {
            resumed_at: Some(Utc::now() + chrono::Duration::seconds(1)),
            ..Allowed::default()
        });
        assert_eq!(
            other.check(
                &cfg(),
                80.0,
                &back_on,
                None,
                Utc::now() + chrono::Duration::seconds(2)
            ),
            Verdict::Proceed
        );
        // A stop nothing else ends lapses after an hour.
        assert!(other
            .stopped(&job.key, None, Utc::now() + chrono::Duration::minutes(61))
            .is_none());
    }

    #[test]
    fn only_a_reading_with_room_taken_after_a_refusal_ends_it_on_every_instance() {
        let store: Arc<dyn TelemetryStore> =
            Arc::new(workforce_common::persistence::SqliteStore::in_memory().unwrap());
        let (a, b) = (PlanGuard::new(), PlanGuard::new());
        a.keep_in(Arc::clone(&store));
        b.keep_in(Arc::clone(&store));
        let l = login(&format!("room-since-{}", uuid::Uuid::new_v4()));
        let noted = Utc::now();
        let minutes = chrono::Duration::minutes;
        assert!(!b.room_since(&l, noted, Utc::now()), "nothing read");
        a.observe(
            &l,
            &[week(40.0, "2099-11-23T09:00:00Z")],
            noted - minutes(1),
        );
        assert!(
            !a.room_since(&l, noted, Utc::now()),
            "read before the refusal"
        );
        a.observe(
            &l,
            &[week(100.0, "2099-11-23T09:00:00Z")],
            noted + minutes(1),
        );
        let fresh = PlanGuard::new();
        fresh.keep_in(Arc::clone(&store));
        assert!(
            !fresh.room_since(&l, noted, Utc::now()),
            "read since, still full"
        );
        a.observe(
            &l,
            &[
                week(40.0, "2099-11-23T09:00:00Z"),
                Window {
                    used_percent: 100.0,
                    resets_at: None,
                    minutes: 43_200,
                },
            ],
            noted + minutes(2),
        );
        let fresh = PlanGuard::new();
        fresh.keep_in(Arc::clone(&store));
        assert!(
            fresh.room_since(&l, noted, Utc::now()),
            "room in every plan window since"
        );
        assert!(
            !fresh.room_since(&l, noted + minutes(2), Utc::now()),
            "not taken after it"
        );
        assert!(!has_room(&[]), "a reading of no window says nothing");
        let resets = noted + minutes(4);
        a.observe(
            &l,
            &[Window {
                used_percent: 100.0,
                resets_at: Some(resets),
                minutes: 300,
            }],
            noted + minutes(3),
        );
        assert!(!a.room_since(&l, noted, resets), "full on its reset");
        assert!(
            !a.room_since(
                &l,
                noted,
                resets + usage::RESET_GRACE - chrono::Duration::seconds(1)
            ),
            "a moment for the provider first"
        );
        assert!(
            a.room_since(&l, noted, resets + usage::RESET_GRACE),
            "its window began again since"
        );
    }

    #[test]
    fn every_instance_on_one_store_reads_the_same_plan() {
        let store: Arc<dyn TelemetryStore> =
            Arc::new(workforce_common::persistence::SqliteStore::in_memory().unwrap());
        let (a, b) = (PlanGuard::new(), PlanGuard::new());
        a.keep_in(Arc::clone(&store));
        b.keep_in(Arc::clone(&store));
        let l = login("shared-readings");
        let now = Utc::now();
        assert_eq!(a.standing(&l, now), None, "nothing read anywhere yet");
        a.observe(&l, &[week(96.0, "2099-11-23T09:00:00Z")], now);
        let standing = b.standing(&l, now).expect("read by the other instance");
        assert_eq!(standing.used_percent, 96.0);
        assert!(b.holds(95.0, &l, now).is_some());
        let restarted = PlanGuard::new();
        restarted.keep_in(Arc::clone(&store));
        assert_eq!(
            restarted.standing(&l, now).map(|s| s.used_percent),
            Some(96.0),
            "a restart is never blind"
        );
        // An older reading never replaces a newer one.
        restarted.observe(
            &l,
            &[week(10.0, "2099-11-23T09:00:00Z")],
            now - chrono::Duration::minutes(5),
        );
        let fresh = PlanGuard::new();
        fresh.keep_in(Arc::clone(&store));
        assert_eq!(fresh.standing(&l, now).map(|s| s.used_percent), Some(96.0));
    }

    #[test]
    fn a_reading_is_written_at_once_when_it_crosses_a_whole_point_or_resets() {
        let reset = "2099-11-23T09:00:00Z";
        let before = [week(94.6, reset)];
        assert!(moved_on(&before, &[week(95.3, reset)]), "a limit crossed");
        assert!(!moved_on(&before, &[week(94.9, reset)]));
        assert!(moved_on(&before, &[week(94.6, "2099-11-30T09:00:00Z")]));
        assert!(moved_on(&before, &[]));
    }

    #[test]
    fn the_person_letting_work_past_the_limit_lifts_only_the_threshold() {
        let guard = PlanGuard::new();
        let l = login("past-limit");
        let now = Utc::now();
        guard.observe(&l, &[week(96.0, "2099-11-23T09:00:00Z")], now);
        let boss = Work::coordination("atlas", "p", "Atlas");
        assert!(matches!(
            guard.check(&cfg(), 95.0, &boss, Some(&l), now),
            Verdict::Waits(_)
        ));
        let going_on = boss.clone().allowing(Allowed {
            past_limit_until: Some(now + chrono::Duration::hours(1)),
            ..Allowed::default()
        });
        assert_eq!(
            guard.check(&cfg(), 95.0, &going_on, Some(&l), now),
            Verdict::Proceed
        );
        assert!(
            matches!(
                guard.check(
                    &cfg(),
                    95.0,
                    &going_on,
                    Some(&l),
                    now + chrono::Duration::hours(2)
                ),
                Verdict::Waits(_)
            ),
            "until it lapses"
        );
    }

    /// A week of a boss on Claude, 0.4 points and 6 turns an hour, then
    /// `chatgpt` hours on ChatGPT before the last of 0.5 points, and in the
    /// last hour `hour_share` of the ChatGPT week.
    fn switched(boss: &Work, chatgpt: i64, hour_share: f64, now: DateTime<Utc>) -> Vec<WorkUseRow> {
        let mut rows = Vec::new();
        for h in 2..=(7 * 24) {
            let t = now - chrono::Duration::hours(h);
            let (plan, share) = match h <= chatgpt + 1 {
                true => ("chatgpt", 0.5),
                false => ("claude", 0.4),
            };
            rows.push(WorkUseRow::share(boss, Some("p"), plan, 10_080, share, t));
            rows.extend((0..6).map(|_| WorkUseRow::turn(boss, Some("p"), Some(plan), t)));
        }
        let t = now - chrono::Duration::minutes(10);
        rows.push(WorkUseRow::share(
            boss,
            Some("p"),
            "chatgpt",
            10_080,
            hour_share,
            t,
        ));
        rows.extend((0..6).map(|_| WorkUseRow::turn(boss, Some("p"), Some("chatgpt"), t)));
        rows
    }

    #[test]
    fn a_boss_new_on_a_plan_is_held_to_new_works_floor_not_a_near_zero_usual() {
        let boss = Work::boss("atlas", "p", "Atlas");
        let now = at("2026-11-24T17:14:00Z");
        let rate = rate_of_all(&switched(&boss, 1, 3.5, now), now);
        assert_eq!(rate.of, Some((PlanKind::Chatgpt, 10_080)));
        assert_eq!(rate.usual_share, 0.0, "{rate:?}");
        assert!(runaway(&cfg(), &boss, &rate, None).is_none());
        let heavy = rate_of_all(&switched(&boss, 1, 9.5, now), now);
        assert_eq!(
            runaway(&cfg(), &boss, &heavy, None).unwrap(),
            "Atlas's own turns used 9.5% of your weekly ChatGPT plan in the last hour. I've paused it."
        );
    }

    #[test]
    fn a_plans_usual_is_over_the_hours_it_was_used_in() {
        let boss = Work::boss("atlas", "p", "Atlas");
        let now = at("2026-11-24T17:14:00Z");
        let rate = rate_of_all(&switched(&boss, 4, 3.5, now), now);
        assert!((rate.usual_share - 0.5).abs() < 1e-9, "{rate:?}");
        assert!(runaway(&cfg(), &boss, &rate, None).is_none());
        let looped = rate_of_all(&switched(&boss, 4, 5.5, now), now);
        assert!(runaway(&cfg(), &boss, &looped, None)
            .unwrap()
            .contains("about 11× its usual"));
    }

    #[test]
    fn an_hour_on_two_plans_is_judged_on_the_one_used_most() {
        let boss = Work::boss("atlas", "p", "Atlas");
        let now = at("2026-11-24T17:14:00Z");
        let mut rows = switched(&boss, 0, 0.5, now);
        rows.push(WorkUseRow::share(
            &boss,
            Some("p"),
            "claude",
            10_080,
            0.2,
            now - chrono::Duration::minutes(50),
        ));
        assert_eq!(
            rate_of_all(&rows, now).of,
            Some((PlanKind::Chatgpt, 10_080))
        );
        rows.push(WorkUseRow::share(
            &boss,
            Some("p"),
            "claude",
            10_080,
            0.6,
            now - chrono::Duration::minutes(40),
        ));
        let rate = rate_of_all(&rows, now);
        assert_eq!(rate.of, Some((PlanKind::Claude, 10_080)));
        assert!((rate.usual_share - 0.4).abs() < 1e-9, "{rate:?}");
    }

    #[test]
    fn a_loop_on_a_plan_new_to_the_work_is_still_a_runaway() {
        let boss = Work::boss("atlas", "p", "Atlas");
        let now = at("2026-11-24T17:14:00Z");
        let mut rows = switched(&boss, 1, 1.0, now);
        let t = now - chrono::Duration::minutes(5);
        rows.extend((0..200).map(|_| WorkUseRow::turn(&boss, Some("p"), Some("chatgpt"), t)));
        assert!(runaway(&cfg(), &boss, &rate_of_all(&rows, now), None)
            .unwrap()
            .contains("began 206 turns in the last hour, about 34× its usual"));
    }

    /// `runs` past runs of `job`, one a `every` apart, each `share` of the
    /// Claude week over 2 turns, then `hour_share` in the last hour.
    fn runs_of(
        job: &Work,
        runs: i64,
        every: chrono::Duration,
        share: f64,
        hour_share: f64,
        now: DateTime<Utc>,
    ) -> Rate {
        let run = |t: DateTime<Utc>, share: f64| {
            [
                WorkUseRow::share(job, Some("p"), "claude", 10_080, share, t),
                WorkUseRow::turn(job, Some("p"), Some("claude"), t),
                WorkUseRow::turn(job, Some("p"), Some("claude"), t),
            ]
        };
        let rows: Vec<WorkUseRow> = (1..=runs)
            .flat_map(|r| run(now - every * r as i32, share))
            .chain(run(now - chrono::Duration::minutes(10), hour_share))
            .collect();
        rate_of_all(&rows, now)
    }

    #[test]
    fn rare_work_keeps_its_usual_on_the_one_plan_it_runs_on() {
        let weekly = Work::job("atlas", "weekly", "weekly digest");
        let now = at("2026-11-24T17:14:00Z");
        let week = chrono::Duration::days(6);
        let looped = runs_of(&weekly, 1, week, 0.5, 8.0, now);
        assert!((looped.usual_share - 0.5).abs() < 1e-9, "{looped:?}");
        assert!(runaway(&cfg(), &weekly, &looped, None)
            .unwrap()
            .contains("about 16× its usual"));
        let heavy = runs_of(&weekly, 1, week, 9.0, 9.5, now);
        assert!(runaway(&cfg(), &weekly, &heavy, None).is_none());
        let daily = Work::job("atlas", "daily", "morning brief");
        let second_day = runs_of(&daily, 1, chrono::Duration::days(1), 3.5, 3.6, now);
        assert!(
            (second_day.usual_share - 3.5).abs() < 1e-9,
            "{second_day:?}"
        );
        assert!(runaway(&cfg(), &daily, &second_day, None).is_none());
    }

    #[test]
    fn a_plans_usual_is_over_the_hours_it_ran_on_it_not_the_hours_its_reading_moved() {
        let job = Work::job("atlas", "j1", "inbox check");
        let now = at("2026-11-24T17:14:00Z");
        let mut rows = Vec::new();
        for h in 2..=31 {
            let t = now - chrono::Duration::hours(h);
            rows.push(WorkUseRow::turn(&job, Some("p"), Some("chatgpt"), t));
            if h % 3 == 0 {
                rows.push(WorkUseRow::share(
                    &job,
                    Some("p"),
                    "chatgpt",
                    10_080,
                    1.0,
                    t,
                ));
            }
        }
        rows.push(WorkUseRow::share(
            &job,
            Some("p"),
            "chatgpt",
            10_080,
            1.0,
            now - chrono::Duration::minutes(10),
        ));
        let rate = rate_of_all(&rows, now);
        assert!((rate.usual_share - 1.0 / 3.0).abs() < 1e-9, "{rate:?}");
    }

    #[test]
    fn an_hour_with_turns_on_two_plans_counts_once_toward_the_usual_turns() {
        let job = Work::job("atlas", "j1", "inbox check");
        let now = at("2026-11-24T17:14:00Z");
        let mut rows = Vec::new();
        for h in 2..=25 {
            let t = now - chrono::Duration::hours(h);
            for plan in [Some("claude"), Some("chatgpt"), None] {
                rows.extend((0..2).map(|_| WorkUseRow::turn(&job, Some("p"), plan, t)));
            }
        }
        rows.push(WorkUseRow::turn(
            &job,
            Some("p"),
            Some("claude"),
            now - chrono::Duration::minutes(10),
        ));
        let rate = rate_of_all(&rows, now);
        assert!((rate.usual_turns - 6.0).abs() < 1e-9, "{rate:?}");
    }

    /// `job`'s turns, one an hour for the week before the last hour: on
    /// ChatGPT for the latest 100 hours, on Claude for the 68 before, and a
    /// second on Claude in the latest hour on ChatGPT.
    fn hopped(job: &Work, now: DateTime<Utc>) -> Vec<WorkUseRow> {
        let mut rows: Vec<_> = (2..=USUAL_HOURS + 1)
            .map(|h| {
                let plan = if h <= 101 { "chatgpt" } else { "claude" };
                WorkUseRow::turn(job, Some("p"), Some(plan), now - chrono::Duration::hours(h))
            })
            .collect();
        rows.push(WorkUseRow::turn(
            job,
            Some("p"),
            Some("claude"),
            now - chrono::Duration::hours(2),
        ));
        rows
    }

    #[test]
    fn work_that_hopped_plans_is_usual_over_every_hour_it_ran() {
        let job = Work::job("atlas", "j1", "inbox check");
        let now = at("2026-11-24T17:14:00Z");
        let rate = rate_of_all(&hopped(&job, now), now);
        // 169 turns in 168 hours: not over the 100 on its busiest plan, and
        // the hour on two plans counted once.
        assert!((rate.usual_turns - 169.0 / 168.0).abs() < 1e-9, "{rate:?}");
    }

    #[test]
    fn the_store_counts_the_hours_of_work_that_hopped_plans_as_the_guard_does() {
        let guard = PlanGuard::new();
        let store: Arc<dyn TelemetryStore> =
            Arc::new(workforce_common::persistence::SqliteStore::in_memory().unwrap());
        guard.keep_in(Arc::clone(&store));
        let job = Work::job("atlas", "j1", "inbox check");
        let now = Utc::now();
        for row in hopped(&job, now) {
            store.record_work_use(&row).unwrap();
        }
        let rate = guard.rate(&job, None, now);
        assert!((rate.usual_turns - 169.0 / 168.0).abs() < 1e-9, "{rate:?}");
    }

    #[test]
    fn a_stop_is_released_only_by_an_answer_to_it() {
        let guard = PlanGuard::new();
        let store: Arc<dyn TelemetryStore> =
            Arc::new(workforce_common::persistence::SqliteStore::in_memory().unwrap());
        guard.keep_in(Arc::clone(&store));
        let boss = Work::boss("atlas", "p", "Atlas");
        assert_eq!(guard.stop_of(&boss.key, Utc::now()), None);
        for _ in 0..370 {
            guard.began(&boss, Some("p"), None);
        }
        let now = Utc::now();
        assert!(matches!(
            guard.check(&cfg(), 80.0, &boss, None, now),
            Verdict::Stopped { first: true, .. }
        ));
        let stop = guard.stop_of(&boss.key, now).unwrap();
        assert_eq!((stop.at, stop.until), (now, now + RUNAWAY_HOLD));
        assert!(
            stop.why.starts_with("Atlas's own turns began 370 turns"),
            "{}",
            stop.why
        );
        assert!(!guard.release_stop(&boss.key, now - chrono::Duration::seconds(1)));
        assert!(guard.is_stopped(&boss.key), "an older stop's answer");
        assert!(guard.release_stop(&boss.key, stop.at));
        assert!(!guard.is_stopped(&boss.key));
        assert!(!guard.release_stop(&boss.key, stop.at), "already gone");
        assert_eq!(
            guard.check(&cfg(), 80.0, &boss, None, Utc::now()),
            Verdict::Proceed
        );
    }

    #[test]
    fn windows_are_named_as_the_person_says_them() {
        assert_eq!(window_words(10_080), "weekly");
        assert_eq!(window_words(300), "five-hour");
        assert_eq!(window_words(180), "3-hour");
        assert_eq!(window_words(2_880), "2-day");
    }
}
