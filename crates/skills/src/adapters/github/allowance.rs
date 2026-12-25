//! What GitHub allows each key, kept for every client of the process in one
//! [`Ledger`]: one key's allowance is everyone's who calls with it, however
//! many clients are built for it.
//!
//! - **Read from GitHub's answers.** Each answer's `x-ratelimit-*` headers
//!   say what is left of its allowance (`core`, `search`, `graphql`, …)
//!   until when; `rate_limit` is never asked. An answer come late, of an
//!   earlier window or saying more is left than one before it, never raises
//!   what is left.
//! - **Held off.** An allowance GitHub said is spent, or a refusal for its
//!   rate limit (until its `Retry-After`, else [`REFUSED_MS`]), sends
//!   nothing until it is over, a spent one a few seconds' spread past its
//!   reset: a refused caller is told when to try, never sent again
//!   meanwhile.
//! - **Slowed.** Below half of its limit, background reads are paced so
//!   what is left above [`RESERVE`] lasts until the reset, up to [`BURST`]
//!   requests ahead. The pace holds a read back only before it starts
//!   ([`reading`]), so one read of several requests is whole or never
//!   sent. At the reserve, background requests wait for the reset, which is
//!   left to people's own turns. A write is never held for either.
//! - **Conditional.** A GET goes with its last answer's ETag, and a 304,
//!   which GitHub doesn't count, is answered with that answer.
//! - **Shared.** A background reader may take an answer up to its
//!   [`Reader::max_age`] old, one read of a URL at a time answering all
//!   who wait on it. Never for a person's turn, nor a merge's check.
//! - **Counted.** Every request by its [`Reader::caller`]: sent, answered
//!   unchanged, shared, or held.
//!
//! Each replica keeps its own ledger; GitHub's headers bring it up to date
//! on its next answer.

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use parking_lot::Mutex;
use reqwest::header::HeaderMap;
use workforce_agent::tools::RateLimitedError;

use super::client::header_u64;

/// Below this share of its limit (one in ten), an allowance is left to
/// people's own turns.
const RESERVE: u64 = 10;
/// Below this share of its limit (one in two), background readers are
/// paced.
const SLOW: u64 = 2;
/// How many background requests may go at once while they are paced: one
/// read of a pull request is a few.
const BURST: i64 = 8;
/// How far past a reset the wait is spread, in milliseconds.
const SPREAD_MS: i64 = 5_000;
/// How far apart two answers may say an allowance resets and still speak
/// of one window, in milliseconds.
const SAME_WINDOW_MS: i64 = 5_000;
/// How long a refusal for the rate limit that names no wait holds, in
/// milliseconds: GitHub asks for at least a minute.
const REFUSED_MS: i64 = 60_000;
/// How long past its reset an allowance is remembered, in milliseconds.
const FORGOTTEN_MS: i64 = 60 * 60_000;
/// The most answers kept by their ETags, and their most bytes.
const KEPT_MOST: usize = 1_024;
const KEPT_BYTES: usize = 32 * 1024 * 1024;

/// Who reads GitHub, as a task's requests are counted and admitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reader {
    /// Who the requests are counted as.
    pub caller: &'static str,
    /// Desk's own background reading, held off first as the allowance
    /// runs low.
    pub background: bool,
    /// How old an answer kept may be and still be given; zero, every read
    /// asks GitHub.
    pub max_age: Duration,
}

impl Reader {
    /// What a call no one named is: an agent's own tool call.
    pub const AGENTS: Self = Self::foreground("agents");

    /// A reader on a person's turn: never held for the reserve, never given
    /// an answer kept.
    pub const fn foreground(caller: &'static str) -> Self {
        Self {
            caller,
            background: false,
            max_age: Duration::ZERO,
        }
    }

    /// Desk's reading on its own, taking an answer up to `max_age` old.
    pub const fn background(caller: &'static str, max_age: Duration) -> Self {
        Self {
            caller,
            background: true,
            max_age,
        }
    }

    /// The reader given nothing kept longer than `age` ago, nor longer ago
    /// than it already takes.
    pub fn within(self, age: Duration) -> Self {
        Self {
            max_age: self.max_age.min(age),
            ..self
        }
    }

    /// The reader writing: never held for the reserve or the pace, as what
    /// it does was asked for, and counted as it is.
    pub(crate) const fn writing(self) -> Self {
        Self {
            background: false,
            ..self
        }
    }
}

/// One read of a task's: who makes it, and whether a request of it was
/// sent yet, past which the pace never holds it.
struct Reading {
    reader: Reader,
    started: AtomicBool,
}

tokio::task_local! {
    static READING: Reading;
}

/// Runs `f`, one read, with its GitHub requests made as `reader`.
pub async fn reading<F: Future>(reader: Reader, f: F) -> F::Output {
    let read = Reading {
        reader,
        started: AtomicBool::new(false),
    };
    READING.scope(read, f).await
}

/// Runs `f`, one read, as the reader already named, else as `reader`.
pub async fn reading_or<F: Future>(reader: Reader, f: F) -> F::Output {
    let named = READING.try_with(|r| r.reader).unwrap_or(reader);
    reading(named, f).await
}

/// Who this task reads GitHub as.
pub(crate) fn reader() -> Reader {
    READING.try_with(|r| r.reader).unwrap_or(Reader::AGENTS)
}

/// Whether this task's read has sent a request already.
fn started() -> bool {
    READING
        .try_with(|r| r.started.load(Ordering::Relaxed))
        .unwrap_or(false)
}

/// Notes that this task's read has sent a request.
fn start() {
    let _ = READING.try_with(|r| r.started.store(true, Ordering::Relaxed));
}

/// Whether `headers` speak of the allowance `at` is counted against: they
/// name none, or name it.
pub(crate) fn speaks_of(at: &Target, headers: &HeaderMap) -> bool {
    headers
        .get("x-ratelimit-resource")
        .and_then(|v| v.to_str().ok())
        .is_none_or(|r| r == at.resource)
}

/// The allowance a request to `path` (under the API's base) is counted
/// against.
pub(crate) fn resource_of(path: &str) -> &'static str {
    let path = path.split('?').next().unwrap_or_default();
    match path {
        "/graphql" => "graphql",
        p if p.starts_with("/search/code") => "code_search",
        p if p.starts_with("/search/") => "search",
        _ => "core",
    }
}

/// One allowance of one key, as GitHub last said.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Window {
    limit: u64,
    remaining: u64,
    /// When it resets, in Unix milliseconds.
    reset_ms: i64,
    /// Nothing is sent before then: GitHub said to wait.
    held_until_ms: Option<i64>,
    /// When the next background request is due at the pace, in Unix
    /// milliseconds.
    next_background_ms: i64,
}

impl Window {
    /// Whether a request by `reader` may be sent at `now_ms`, counted
    /// against the background pace when it is one and held to it unless
    /// its read is `started`; else how many seconds to wait.
    fn admit(&mut self, reader: Reader, started: bool, now_ms: i64) -> Result<(), u64> {
        let wait = |until_ms: i64| ((until_ms - now_ms).max(0) as u64).div_ceil(1_000);
        let resets = self.reset_ms > now_ms;
        let spread = self.reset_ms + now_ms.rem_euclid(SPREAD_MS);
        let held = self.held_until_ms.filter(|u| *u > now_ms);
        let spent = (self.remaining == 0 && resets).then_some(spread);
        if let Some(until) = held.max(spent) {
            return Err(wait(until));
        }
        if !reader.background || self.limit == 0 || !resets {
            return Ok(());
        }
        let reserve = self.limit / RESERVE;
        if self.remaining <= reserve {
            return Err(wait(spread));
        }
        if self.remaining >= self.limit / SLOW {
            return Ok(());
        }
        let pace = (self.reset_ms - now_ms) / (self.remaining - reserve) as i64;
        let due = self.next_background_ms.max(now_ms);
        let ahead = (BURST - 1) * pace;
        if !started && due - now_ms > ahead {
            return Err(wait(due - ahead));
        }
        self.next_background_ms = due + pace;
        Ok(())
    }

    /// The window after an answer with `headers`: what they say of the
    /// allowance, unless they are of an earlier window or say more is left
    /// of this one than was; a new window starts its pace afresh.
    fn after(self, headers: &HeaderMap) -> Self {
        let number = |name: &str| header_u64(headers, name);
        let (Some(remaining), Some(reset)) =
            (number("x-ratelimit-remaining"), number("x-ratelimit-reset"))
        else {
            return self;
        };
        let limit = number("x-ratelimit-limit").unwrap_or(self.limit);
        let reset_ms = reset as i64 * 1_000;
        match reset_ms - self.reset_ms {
            gap if gap.abs() <= SAME_WINDOW_MS => Self {
                limit,
                remaining: remaining.min(self.remaining),
                ..self
            },
            gap if gap < 0 => self,
            _ => Self {
                limit,
                remaining,
                reset_ms,
                next_background_ms: 0,
                ..self
            },
        }
    }

    /// The window once GitHub refused a request at `now_ms` for its rate
    /// limit, saying to wait `secs` (else [`REFUSED_MS`]).
    fn refused(self, secs: Option<u64>, now_ms: i64) -> Self {
        let until = now_ms + secs.map_or(REFUSED_MS, |s| s as i64 * 1_000);
        Self {
            held_until_ms: Some(self.held_until_ms.map_or(until, |u| u.max(until))),
            ..self
        }
    }

    /// Whether it is still worth remembering at `now_ms`.
    fn remembered(&self, now_ms: i64) -> bool {
        self.reset_ms + FORGOTTEN_MS > now_ms || self.held_until_ms.is_some_and(|u| u > now_ms)
    }
}

/// How one caller's requests went.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Count {
    /// Sent and counted by GitHub.
    pub sent: u64,
    /// Sent and answered unchanged (a 304), which GitHub doesn't count.
    pub unchanged: u64,
    /// Answered from what another read just got, never sent.
    pub shared: u64,
    /// Not sent: the allowance was spent, or kept for people's turns.
    pub held: u64,
}

/// Where a request goes: the key it goes with (a non-secret stand-in), the
/// allowance it counts against, and its whole URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Target {
    pub key: String,
    pub resource: &'static str,
    pub url: String,
}

impl Target {
    fn window(&self) -> (String, &'static str) {
        (self.key.clone(), self.resource)
    }

    fn kept(&self) -> String {
        format!("{} {}", self.key, self.url)
    }
}

/// An answer's body as GitHub sent it.
pub(crate) type Body = Arc<[u8]>;

/// An answer kept by its ETag.
#[derive(Debug, Clone)]
struct Kept {
    etag: String,
    body: Body,
    /// When GitHub last said it, in Unix milliseconds.
    at_ms: i64,
    /// When it was last given.
    used: u64,
}

/// When a key last wrote: by the ledger's tick, and in Unix milliseconds.
#[derive(Debug, Clone, Copy)]
struct Wrote {
    tick: u64,
    at_ms: i64,
}

#[derive(Debug, Default)]
struct State {
    windows: HashMap<(String, &'static str), Window>,
    kept: HashMap<String, Kept>,
    kept_bytes: usize,
    wrote: HashMap<String, Wrote>,
    tick: u64,
    counts: BTreeMap<&'static str, Count>,
}

impl State {
    fn count(&mut self, caller: &'static str, f: impl FnOnce(&mut Count)) {
        f(self.counts.entry(caller).or_default());
    }

    fn tick(&mut self) -> u64 {
        self.tick += 1;
        self.tick
    }

    fn forget(&mut self, id: &str) {
        if let Some(gone) = self.kept.remove(id) {
            self.kept_bytes -= gone.body.len();
        }
    }

    /// Keeps `kept` under `id`, the least lately given going past
    /// [`KEPT_MOST`] or [`KEPT_BYTES`].
    fn keep(&mut self, id: String, kept: Kept) {
        if kept.body.len() > KEPT_BYTES / 4 {
            return;
        }
        self.forget(&id);
        self.kept_bytes += kept.body.len();
        self.kept.insert(id, kept);
        while self.kept.len() > KEPT_MOST || self.kept_bytes > KEPT_BYTES {
            let Some(oldest) = self
                .kept
                .iter()
                .min_by_key(|(_, k)| k.used)
                .map(|(id, _)| id.clone())
            else {
                break;
            };
            self.forget(&oldest);
        }
    }
}

/// What the process knows of GitHub's allowances, answers and requests.
#[derive(Debug, Default)]
pub struct Ledger {
    state: Mutex<State>,
    reading: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

/// The ledger every client of the process shares.
static SHARED: LazyLock<Arc<Ledger>> = LazyLock::new(Default::default);

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// The one read of a URL being made: its turn, given up however the read
/// ends.
struct Turn<'a> {
    ledger: &'a Ledger,
    id: String,
    turn: Arc<tokio::sync::Mutex<()>>,
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        let mut reading = self.ledger.reading.lock();
        if reading
            .get(&self.id)
            .is_some_and(|t| Arc::ptr_eq(t, &self.turn) && Arc::strong_count(t) <= 2)
        {
            reading.remove(&self.id);
        }
    }
}

impl Ledger {
    /// The ledger every client of the process shares.
    pub fn shared() -> Arc<Self> {
        Arc::clone(&SHARED)
    }

    /// Whether `reader` may send a request to `at` now, as part of this
    /// task's read: refused as a rate limit, with how long to wait, when it
    /// may not.
    pub(crate) fn admit(&self, at: &Target, reader: Reader) -> Result<(), RateLimitedError> {
        let started = started();
        let mut state = self.state.lock();
        let admitted = state
            .windows
            .get_mut(&at.window())
            .map_or(Ok(()), |w| w.admit(reader, started, now_ms()));
        if admitted.is_ok() {
            start();
        }
        admitted.map_err(|secs| {
            state.count(reader.caller, |c| c.held += 1);
            let why = match reader.background {
                true => "Desk's own reads wait while GitHub's allowance runs low",
                false => "GitHub said this key must wait before it asks again",
            };
            RateLimitedError::new(
                format!("GitHub API rate limited: {why}, so nothing was sent"),
                Some(secs),
            )
        })
    }

    /// Takes in GitHub's answer to `at` with `status` and `headers`,
    /// counted for `reader`: what they say of its allowance only when they
    /// name it as the one `at` was counted against.
    pub(crate) fn answered(&self, at: &Target, reader: Reader, status: u16, headers: &HeaderMap) {
        let now = now_ms();
        let mut state = self.state.lock();
        if speaks_of(at, headers) {
            if !state.windows.contains_key(&at.window()) {
                state.windows.retain(|_, w| w.remembered(now));
            }
            let window = state.windows.entry(at.window()).or_default();
            *window = window.after(headers);
        }
        state.count(reader.caller, |c| match status {
            304 => c.unchanged += 1,
            _ => c.sent += 1,
        });
    }

    /// GitHub refused a request to `at` for its rate limit, saying to wait
    /// `secs`: nothing more goes to its allowance until then.
    pub(crate) fn refused(&self, at: &Target, secs: Option<u64>) {
        let now = now_ms();
        let mut state = self.state.lock();
        let window = state.windows.entry(at.window()).or_default();
        *window = window.refused(secs, now);
    }

    /// A mark of when a read was asked, for [`Self::keep`] to tell whether
    /// its key wrote since.
    pub(crate) fn asked(&self) -> u64 {
        self.state.lock().tick()
    }

    /// The ETag and answer kept for `at`, given to `reader` as is when it
    /// is within its `max_age`.
    pub(crate) fn kept(&self, at: &Target, reader: Reader) -> Found {
        let now = now_ms();
        let mut state = self.state.lock();
        let used = state.tick();
        let Some(kept) = state.kept.get_mut(&at.kept()) else {
            return Found::None;
        };
        kept.used = used;
        let age = Duration::from_millis((now - kept.at_ms).max(0) as u64);
        let found = match age < reader.max_age {
            true => Found::Fresh(Arc::clone(&kept.body)),
            false => Found::Stale {
                etag: kept.etag.clone(),
                body: Arc::clone(&kept.body),
            },
        };
        if matches!(found, Found::Fresh(_)) {
            state.count(reader.caller, |c| c.shared += 1);
        }
        found
    }

    /// Keeps GitHub's answer `body` to `at`, with its `etag`, unless its
    /// key wrote after it was `asked`.
    pub(crate) fn keep(&self, at: &Target, asked: u64, etag: String, body: Body) {
        let mut state = self.state.lock();
        if state.wrote.get(&at.key).is_some_and(|w| w.tick > asked) {
            return;
        }
        let kept = Kept {
            etag,
            body,
            at_ms: now_ms(),
            used: state.tick(),
        };
        state.keep(at.kept(), kept);
    }

    /// GitHub said the answer kept for `at` still holds.
    pub(crate) fn still(&self, at: &Target) {
        if let Some(kept) = self.state.lock().kept.get_mut(&at.kept()) {
            kept.at_ms = now_ms();
        }
    }

    /// Forgets every answer kept for `key`, and any being read meanwhile:
    /// it wrote, so they may be old.
    pub(crate) fn wrote(&self, key: &str) {
        let now = now_ms();
        let mut state = self.state.lock();
        let tick = state.tick();
        state.wrote.retain(|_, w| w.at_ms + FORGOTTEN_MS > now);
        state
            .wrote
            .insert(key.to_string(), Wrote { tick, at_ms: now });
        let prefix = format!("{key} ");
        let gone: Vec<String> = state
            .kept
            .keys()
            .filter(|id| id.starts_with(&prefix))
            .cloned()
            .collect();
        for id in gone {
            state.forget(&id);
        }
    }

    /// Runs `read` of `at` as the one read of it at a time: whoever reads it
    /// meanwhile waits, then finds what it got.
    pub(crate) async fn one_at_a_time<T, F: Future<Output = T>>(
        &self,
        at: &Target,
        read: impl FnOnce() -> F,
    ) -> T {
        let id = at.kept();
        let turn = Arc::clone(self.reading.lock().entry(id.clone()).or_default());
        let turn = Turn {
            ledger: self,
            id,
            turn,
        };
        let _held = turn.turn.lock().await;
        read().await
    }

    /// Every caller's requests since this was last asked, starting afresh.
    pub fn take_counts(&self) -> BTreeMap<&'static str, Count> {
        std::mem::take(&mut self.state.lock().counts)
    }

    /// The least left of each allowance not yet reset, of its limit.
    pub fn lowest(&self) -> BTreeMap<&'static str, (u64, u64)> {
        let now = now_ms();
        let state = self.state.lock();
        state
            .windows
            .iter()
            .filter(|(_, w)| w.reset_ms > now && w.limit > 0)
            .fold(BTreeMap::new(), |mut low, ((_, resource), w)| {
                let entry = low.entry(*resource).or_insert((w.remaining, w.limit));
                if w.remaining < entry.0 {
                    *entry = (w.remaining, w.limit);
                }
                low
            })
    }
}

/// What is kept for a request.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Found {
    None,
    /// Within the reader's age: given as is, nothing sent.
    Fresh(Body),
    /// Older: asked again with its ETag, and given when GitHub says it
    /// holds.
    Stale {
        etag: String,
        body: Body,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::header::HeaderValue;

    const MIN: i64 = 60_000;

    fn window(limit: u64, remaining: u64, reset_ms: i64) -> Window {
        Window {
            limit,
            remaining,
            reset_ms,
            ..Window::default()
        }
    }

    fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
        pairs
            .iter()
            .map(|&(k, v)| {
                (
                    reqwest::header::HeaderName::from_static(k),
                    HeaderValue::from_str(v).unwrap(),
                )
            })
            .collect()
    }

    fn body(text: &str) -> Body {
        Arc::from(text.as_bytes())
    }

    const BACKGROUND: Reader = Reader::background("watches", Duration::ZERO);

    #[test]
    fn a_spent_allowance_holds_everyone_until_a_little_past_its_reset() {
        let now = 1_000 * MIN;
        let mut w = window(5_000, 0, now + 2 * MIN);
        for reader in [Reader::AGENTS, BACKGROUND] {
            let secs = w.admit(reader, false, now).unwrap_err();
            assert!((120..=125).contains(&secs), "{secs}");
        }
        assert_eq!(
            w.admit(Reader::AGENTS, false, now + 2 * MIN + 5_000),
            Ok(())
        );
    }

    #[test]
    fn a_refusal_holds_everyone_for_its_wait_else_a_minute() {
        let now = 1_000 * MIN;
        let mut told = Window::default().refused(Some(30), now);
        assert_eq!(told.admit(Reader::AGENTS, false, now), Err(30));
        assert_eq!(told.admit(Reader::AGENTS, false, now + 30_000), Ok(()));
        let mut untold = Window::default().refused(None, now);
        assert_eq!(untold.admit(Reader::AGENTS, false, now + 59_000), Err(1));
        assert_eq!(untold.admit(Reader::AGENTS, false, now + MIN), Ok(()));
        let longer = told.refused(Some(5), now);
        assert_eq!(longer.held_until_ms, Some(now + 30_000), "never shortened");
        let mut spent = window(5_000, 0, now + 2 * MIN + 1_000).refused(Some(121), now);
        let secs = spent.admit(Reader::AGENTS, false, now).unwrap_err();
        assert!((121..=126).contains(&secs), "spread past its reset: {secs}");
    }

    #[test]
    fn the_reserve_is_kept_for_peoples_turns() {
        let now = 1_000 * MIN;
        let mut w = window(5_000, 500, now + 30 * MIN);
        assert!(w.admit(BACKGROUND, false, now).is_err());
        assert_eq!(w.admit(Reader::AGENTS, false, now), Ok(()));
    }

    #[test]
    fn below_half_background_reads_are_paced_to_last_until_the_reset_a_few_at_once() {
        let now = 1_000 * MIN;
        let mut w = window(5_000, 2_000, now + 30 * MIN);
        let pace = 30 * MIN / 1_500;
        for _ in 0..BURST {
            assert_eq!(w.admit(BACKGROUND, false, now), Ok(()), "a few at once");
        }
        assert_eq!(w.admit(BACKGROUND, false, now), Err(2));
        assert_eq!(w.admit(Reader::AGENTS, false, now), Ok(()));
        assert_eq!(
            w.admit(BACKGROUND, false, now + 2 * pace),
            Ok(()),
            "as the pace frees one"
        );
        assert!(w.admit(BACKGROUND, false, now + 2 * pace).is_err());
        assert_eq!(
            w.admit(BACKGROUND, true, now + 2 * pace),
            Ok(()),
            "a read under way is never cut short"
        );
        assert!(
            w.admit(BACKGROUND, false, now + 3 * pace).is_err(),
            "it counted"
        );
        let mut low = window(5_000, 400, now + 30 * MIN);
        assert!(
            low.admit(BACKGROUND, true, now).is_err(),
            "the reserve holds all"
        );
        let mut plenty = window(5_000, 4_000, now + 30 * MIN);
        for _ in 0..100 {
            assert_eq!(plenty.admit(BACKGROUND, false, now), Ok(()));
        }
    }

    #[test]
    fn an_answer_says_what_is_left_until_when_never_more_than_was_said() {
        let said = |remaining: &str, reset: &str| {
            headers(&[
                ("x-ratelimit-limit", "5000"),
                ("x-ratelimit-remaining", remaining),
                ("x-ratelimit-reset", reset),
            ])
        };
        let w = Window::default().after(&said("4321", "1798212406"));
        assert_eq!(w, window(5_000, 4_321, 1_798_212_406_000));
        assert_eq!(w.after(&HeaderMap::new()), w, "an answer without them");
        assert_eq!(
            w.after(&said("4400", "1798212406")),
            w,
            "an answer come late"
        );
        assert_eq!(w.after(&said("10", "1798208806")), w, "an earlier window's");
        assert_eq!(
            w.after(&said("4999", "1798216006")),
            window(5_000, 4_999, 1_798_216_006_000),
            "the next window"
        );
    }

    #[test]
    fn each_request_counts_against_its_own_allowance() {
        assert_eq!(resource_of("/repos/a/b/pulls/1"), "core");
        assert_eq!(resource_of("/search/issues?q=x"), "search");
        assert_eq!(resource_of("/search/code"), "code_search");
        assert_eq!(resource_of("/graphql"), "graphql");
        assert_eq!(resource_of("/repos/a/graphql"), "core");
        assert_eq!(resource_of("/repos/a/b/contents/src/graphql"), "core");
    }

    fn target(key: &str, resource: &'static str, url: &str) -> Target {
        Target {
            key: key.into(),
            resource,
            url: url.into(),
        }
    }

    #[test]
    fn a_spent_search_allowance_never_holds_core() {
        let ledger = Ledger::default();
        let reset = (chrono::Utc::now().timestamp() + 60).to_string();
        let spent = headers(&[
            ("x-ratelimit-limit", "30"),
            ("x-ratelimit-remaining", "0"),
            ("x-ratelimit-reset", reset.as_str()),
        ]);
        let search = target("k", "search", "https://x/search/issues");
        ledger.answered(&search, Reader::AGENTS, 200, &spent);
        assert!(ledger.admit(&search, Reader::AGENTS).is_err());
        let core = target("k", "core", "https://x/repos/a/b");
        assert!(ledger.admit(&core, Reader::AGENTS).is_ok());
        let other = target("other", "search", "https://x/search/issues");
        assert!(ledger.admit(&other, Reader::AGENTS).is_ok());
        assert_eq!(
            ledger.take_counts().get("agents"),
            Some(&Count {
                sent: 1,
                held: 1,
                ..Count::default()
            })
        );
        assert!(ledger.take_counts().is_empty(), "taken afresh");
    }

    #[test]
    fn an_answer_naming_another_allowance_never_holds_this_one() {
        let ledger = Ledger::default();
        let reset = (chrono::Utc::now().timestamp() + 60).to_string();
        let spent = headers(&[
            ("x-ratelimit-resource", "dependency_snapshots"),
            ("x-ratelimit-remaining", "0"),
            ("x-ratelimit-reset", reset.as_str()),
        ]);
        let core = target(
            "k",
            "core",
            "https://x/repos/a/b/dependency-graph/snapshots",
        );
        ledger.answered(&core, Reader::AGENTS, 403, &spent);
        assert!(ledger.admit(&core, Reader::AGENTS).is_ok());
    }

    #[test]
    fn a_kept_answer_is_given_as_is_only_within_the_readers_age() {
        let ledger = Ledger::default();
        let at = target("k", "core", "https://x/repos/a/b/pulls/1");
        assert_eq!(ledger.kept(&at, Reader::AGENTS), Found::None);
        ledger.keep(&at, ledger.asked(), "\"e1\"".into(), body("1"));
        assert_eq!(
            ledger.kept(&at, Reader::AGENTS),
            Found::Stale {
                etag: "\"e1\"".into(),
                body: body("1")
            }
        );
        let watches = Reader::background("watches", Duration::from_secs(60));
        assert_eq!(ledger.kept(&at, watches), Found::Fresh(body("1")));
        assert!(
            matches!(
                ledger.kept(&at, watches.within(Duration::ZERO)),
                Found::Stale { .. }
            ),
            "nothing kept from before the reader began"
        );
        let elsewhere = target("other key", "core", "https://x/repos/a/b/pulls/1");
        assert_eq!(ledger.kept(&elsewhere, watches), Found::None);
        ledger.wrote("k");
        assert_eq!(
            ledger.kept(&at, watches),
            Found::None,
            "forgotten on a write"
        );
        assert_eq!(ledger.take_counts()["watches"].shared, 1);
    }

    #[test]
    fn an_answer_asked_before_its_key_wrote_is_never_kept() {
        let ledger = Ledger::default();
        let at = target("k", "core", "https://x/repos/a/b/labels");
        let asked = ledger.asked();
        ledger.wrote("k");
        ledger.keep(&at, asked, "\"e1\"".into(), body("[]"));
        assert_eq!(ledger.kept(&at, Reader::AGENTS), Found::None);
        ledger.keep(&at, ledger.asked(), "\"e2\"".into(), body("[]"));
        assert!(matches!(
            ledger.kept(&at, Reader::AGENTS),
            Found::Stale { .. }
        ));
    }

    #[test]
    fn the_least_lately_given_go_past_what_is_kept() {
        let mut state = State::default();
        for n in 0..=KEPT_MOST {
            let kept = Kept {
                etag: String::new(),
                body: body("1"),
                at_ms: 0,
                used: state.tick(),
            };
            state.keep(n.to_string(), kept);
        }
        assert_eq!(state.kept.len(), KEPT_MOST);
        assert!(!state.kept.contains_key("0"));
        assert_eq!(state.kept_bytes, KEPT_MOST);
    }

    #[test]
    fn an_allowance_long_since_reset_is_forgotten() {
        let ledger = Ledger::default();
        let said = |reset: i64| {
            let reset = reset.to_string();
            headers(&[
                ("x-ratelimit-limit", "5000"),
                ("x-ratelimit-remaining", "0"),
                ("x-ratelimit-reset", reset.as_str()),
            ])
        };
        let now = chrono::Utc::now().timestamp();
        let old = target("old key", "core", "u");
        ledger.answered(&old, Reader::AGENTS, 200, &said(now - 2 * 3_600));
        ledger.answered(
            &target("new key", "core", "u"),
            Reader::AGENTS,
            200,
            &said(now + 60),
        );
        let state = ledger.state.lock();
        assert!(!state.windows.contains_key(&old.window()));
        assert_eq!(state.windows.len(), 1);
    }

    #[test]
    fn the_lowest_left_of_each_allowance_is_said() {
        let ledger = Ledger::default();
        let reset = (chrono::Utc::now().timestamp() + 600).to_string();
        let left = |n: &'static str| {
            headers(&[
                ("x-ratelimit-limit", "5000"),
                ("x-ratelimit-remaining", n),
                ("x-ratelimit-reset", reset.as_str()),
            ])
        };
        ledger.answered(&target("a", "core", "u"), Reader::AGENTS, 200, &left("900"));
        ledger.answered(&target("b", "core", "u"), Reader::AGENTS, 200, &left("40"));
        assert_eq!(ledger.lowest().get("core"), Some(&(40, 5_000)));
    }

    #[tokio::test]
    async fn a_read_given_up_gives_up_its_turn() {
        let ledger = Ledger::default();
        let at = target("k", "core", "https://x/repos/a/b");
        let given_up = tokio::time::timeout(
            Duration::from_millis(10),
            ledger.one_at_a_time(&at, std::future::pending::<()>),
        )
        .await;
        assert!(given_up.is_err());
        assert!(ledger.reading.lock().is_empty());
        assert_eq!(ledger.one_at_a_time(&at, || async { 7 }).await, 7);
        assert!(ledger.reading.lock().is_empty());
    }

    #[tokio::test]
    async fn the_pace_holds_a_read_back_only_before_it_starts() {
        let ledger = Ledger::default();
        let at = target("k", "core", "https://x/repos/a/b/pulls/1");
        let reset = (chrono::Utc::now().timestamp() + 1_800).to_string();
        let low = headers(&[
            ("x-ratelimit-limit", "5000"),
            ("x-ratelimit-remaining", "2000"),
            ("x-ratelimit-reset", reset.as_str()),
        ]);
        ledger.answered(&at, BACKGROUND, 200, &low);
        let next = reading(BACKGROUND, async {
            for _ in 0..=BURST {
                ledger.admit(&at, BACKGROUND).expect("a read under way");
            }
            reading_or(BACKGROUND, async { ledger.admit(&at, BACKGROUND) }).await
        })
        .await;
        assert!(next.is_err(), "the next read waits for the pace");
        let write = reading(BACKGROUND, async {
            ledger.admit(&at, BACKGROUND.writing())
        })
        .await;
        assert!(write.is_ok(), "a write never waits for it");
    }

    #[tokio::test]
    async fn a_reader_named_is_kept_and_the_default_is_an_agents() {
        assert_eq!(reader(), Reader::AGENTS);
        let watches = Reader::background("watches", Duration::from_secs(20));
        let inner = reading(
            watches,
            reading_or(Reader::foreground("desk"), async { reader() }),
        )
        .await;
        assert_eq!(inner, watches);
        let desk = reading_or(Reader::foreground("desk"), async { reader() }).await;
        assert_eq!(desk.caller, "desk");
    }
}
