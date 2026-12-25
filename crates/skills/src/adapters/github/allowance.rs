//! What GitHub allows each key, kept for every client of the process in one
//! [`Ledger`]: one key's allowance is everyone's who calls with it, however
//! many clients are built for it.
//!
//! - **Read from GitHub's answers.** Each answer's `x-ratelimit-*` headers
//!   say what is left of its allowance (`core`, `search`, `graphql`, …)
//!   until when; `rate_limit` is never asked.
//! - **Held off.** An allowance GitHub said is spent, or a `Retry-After`,
//!   sends nothing until it resets, a few seconds' spread past it: a
//!   refused caller is told when to try, never sent again meanwhile.
//! - **Slowed.** Below half of its limit, background readers are spaced so
//!   what is left above [`RESERVE`] lasts until the reset; at the reserve
//!   they wait for the reset, which is left to people's own turns.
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
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use parking_lot::Mutex;
use reqwest::header::HeaderMap;
use serde_json::Value;
use workforce_agent::tools::RateLimitedError;

use crate::adapters::utils::retry_after_secs;

/// Below this share of its limit (one in ten), an allowance is left to
/// people's own turns.
const RESERVE: u64 = 10;
/// Below this share of its limit (one in two), background readers are
/// spaced out.
const SLOW: u64 = 2;
/// How far past a reset the wait is spread, in milliseconds.
const SPREAD_MS: i64 = 5_000;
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
}

tokio::task_local! {
    static READER: Reader;
}

/// Runs `f` with its GitHub requests made as `reader`.
pub async fn reading<F: Future>(reader: Reader, f: F) -> F::Output {
    READER.scope(reader, f).await
}

/// Runs `f` as `reader` unless a reader is already named.
pub async fn reading_or<F: Future>(reader: Reader, f: F) -> F::Output {
    match READER.try_with(|_| ()) {
        Ok(()) => f.await,
        Err(_) => reading(reader, f).await,
    }
}

/// Who this task reads GitHub as.
pub(crate) fn reader() -> Reader {
    READER.try_with(|r| *r).unwrap_or(Reader::AGENTS)
}

/// The allowance a request to `path` (under the API's base) is counted
/// against.
pub(crate) fn resource_of(path: &str) -> &'static str {
    let path = path.split('?').next().unwrap_or_default();
    match path {
        p if p.ends_with("/graphql") || p == "/graphql" => "graphql",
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
    /// No background read is sent before then.
    next_background_ms: i64,
}

impl Window {
    /// Whether a request by `reader` may be sent at `now_ms`, the next
    /// background one spaced when it may; else how many seconds to wait.
    fn admit(&mut self, reader: Reader, now_ms: i64) -> Result<(), u64> {
        let wait = |until_ms: i64| ((until_ms - now_ms).max(0) as u64).div_ceil(1_000);
        let resets = self.reset_ms > now_ms;
        let spread = self.reset_ms + now_ms.rem_euclid(SPREAD_MS);
        if let Some(until) = self.held_until_ms.filter(|u| *u > now_ms) {
            return Err(wait(until));
        }
        if self.remaining == 0 && resets {
            return Err(wait(spread));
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
        if self.next_background_ms > now_ms {
            return Err(wait(self.next_background_ms));
        }
        self.next_background_ms =
            now_ms + (self.reset_ms - now_ms) / (self.remaining - reserve) as i64;
        Ok(())
    }

    /// The window after an answer at `now_ms` with `status` and `headers`:
    /// what they say of the allowance, and how long GitHub said to wait.
    fn after(self, status: u16, headers: &HeaderMap, now_ms: i64) -> Self {
        let number = |name: &str| {
            headers
                .get(name)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.trim().parse::<u64>().ok())
        };
        let said = match (
            number("x-ratelimit-limit"),
            number("x-ratelimit-remaining"),
            number("x-ratelimit-reset"),
        ) {
            (limit, Some(remaining), Some(reset)) => Self {
                limit: limit.unwrap_or(self.limit),
                remaining,
                reset_ms: reset as i64 * 1_000,
                ..self
            },
            _ => self,
        };
        let refused = matches!(status, 403 | 429);
        match retry_after_secs(headers).filter(|_| refused) {
            Some(secs) => Self {
                held_until_ms: Some(now_ms + secs as i64 * 1_000),
                ..said
            },
            None => said,
        }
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

/// An answer kept by its ETag.
#[derive(Debug, Clone)]
struct Kept {
    etag: String,
    body: Value,
    bytes: usize,
    /// When GitHub last said it, in Unix milliseconds.
    at_ms: i64,
    /// When it was last given.
    used: u64,
}

#[derive(Debug, Default)]
struct State {
    windows: HashMap<(String, &'static str), Window>,
    kept: HashMap<String, Kept>,
    kept_bytes: usize,
    used: u64,
    counts: BTreeMap<&'static str, Count>,
}

impl State {
    fn count(&mut self, caller: &'static str, f: impl FnOnce(&mut Count)) {
        f(self.counts.entry(caller).or_default());
    }

    /// Keeps `kept` under `id`, the least lately given going past
    /// [`KEPT_MOST`] or [`KEPT_BYTES`].
    fn keep(&mut self, id: String, kept: Kept) {
        if kept.bytes > KEPT_BYTES / 4 {
            return;
        }
        self.kept_bytes += kept.bytes;
        if let Some(old) = self.kept.insert(id, kept) {
            self.kept_bytes -= old.bytes;
        }
        while self.kept.len() > KEPT_MOST || self.kept_bytes > KEPT_BYTES {
            let Some(oldest) = self
                .kept
                .iter()
                .min_by_key(|(_, k)| k.used)
                .map(|(id, _)| id.clone())
            else {
                break;
            };
            if let Some(gone) = self.kept.remove(&oldest) {
                self.kept_bytes -= gone.bytes;
            }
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

impl Ledger {
    /// The ledger every client of the process shares.
    pub fn shared() -> Arc<Self> {
        Arc::clone(&SHARED)
    }

    /// Whether `reader` may send a request to `at` now: refused as a rate
    /// limit, with how long to wait, when it may not.
    pub(crate) fn admit(&self, at: &Target, reader: Reader) -> Result<(), RateLimitedError> {
        let mut state = self.state.lock();
        let admitted = state
            .windows
            .get_mut(&at.window())
            .map_or(Ok(()), |w| w.admit(reader, now_ms()));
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
        let named = headers
            .get("x-ratelimit-resource")
            .and_then(|v| v.to_str().ok());
        let mut state = self.state.lock();
        if named.is_none_or(|r| r == at.resource) {
            let window = state.windows.entry(at.window()).or_default();
            *window = window.after(status, headers, now);
        }
        state.count(reader.caller, |c| match status {
            304 => c.unchanged += 1,
            _ => c.sent += 1,
        });
    }

    /// The ETag and answer kept for `at`, given to `reader` as is when it
    /// is within its `max_age`.
    pub(crate) fn kept(&self, at: &Target, reader: Reader) -> Found {
        let now = now_ms();
        let mut state = self.state.lock();
        state.used += 1;
        let used = state.used;
        let Some(kept) = state.kept.get_mut(&at.kept()) else {
            return Found::None;
        };
        kept.used = used;
        let age = Duration::from_millis((now - kept.at_ms).max(0) as u64);
        let found = match age < reader.max_age {
            true => Found::Fresh(kept.body.clone()),
            false => Found::Stale {
                etag: kept.etag.clone(),
                body: kept.body.clone(),
            },
        };
        if matches!(found, Found::Fresh(_)) {
            state.count(reader.caller, |c| c.shared += 1);
        }
        found
    }

    /// Keeps GitHub's answer `body` (of `bytes`) to `at`, with its `etag`.
    pub(crate) fn keep(&self, at: &Target, etag: String, body: Value, bytes: usize) {
        let mut state = self.state.lock();
        state.used += 1;
        let kept = Kept {
            etag,
            body,
            bytes,
            at_ms: now_ms(),
            used: state.used,
        };
        state.keep(at.kept(), kept);
    }

    /// GitHub said the answer kept for `at` still holds.
    pub(crate) fn still(&self, at: &Target) {
        if let Some(kept) = self.state.lock().kept.get_mut(&at.kept()) {
            kept.at_ms = now_ms();
        }
    }

    /// Forgets every answer kept for `key`: it wrote, so they may be old.
    pub(crate) fn wrote(&self, key: &str) {
        let mut state = self.state.lock();
        let prefix = format!("{key} ");
        let gone: Vec<String> = state
            .kept
            .keys()
            .filter(|id| id.starts_with(&prefix))
            .cloned()
            .collect();
        for id in gone {
            if let Some(k) = state.kept.remove(&id) {
                state.kept_bytes -= k.bytes;
            }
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
        let out = {
            let _held = turn.lock().await;
            read().await
        };
        let mut reading = self.reading.lock();
        if reading
            .get(&id)
            .is_some_and(|t| Arc::ptr_eq(t, &turn) && Arc::strong_count(t) <= 2)
        {
            reading.remove(&id);
        }
        out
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
    Fresh(Value),
    /// Older: asked again with its ETag, and given when GitHub says it
    /// holds.
    Stale {
        etag: String,
        body: Value,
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

    const BACKGROUND: Reader = Reader::background("watches", Duration::ZERO);

    #[test]
    fn a_spent_allowance_holds_everyone_until_a_little_past_its_reset() {
        let now = 1_000 * MIN;
        let mut w = window(5_000, 0, now + 2 * MIN);
        for reader in [Reader::AGENTS, BACKGROUND] {
            let secs = w.admit(reader, now).unwrap_err();
            assert!((120..=125).contains(&secs), "{secs}");
        }
        assert_eq!(w.admit(Reader::AGENTS, now + 2 * MIN + 5_000), Ok(()));
    }

    #[test]
    fn a_retry_after_holds_everyone_until_it_passes() {
        let now = 1_000 * MIN;
        let mut held = Window::default().after(429, &headers(&[("retry-after", "30")]), now);
        assert_eq!(held.admit(Reader::AGENTS, now), Err(30));
        assert_eq!(held.admit(Reader::AGENTS, now + 30_000), Ok(()));
        let ok = Window::default().after(200, &headers(&[("retry-after", "30")]), now);
        assert_eq!(ok.held_until_ms, None, "only a refusal says to wait");
    }

    #[test]
    fn the_reserve_is_kept_for_peoples_turns() {
        let now = 1_000 * MIN;
        let mut w = window(5_000, 500, now + 30 * MIN);
        assert!(w.admit(BACKGROUND, now).is_err());
        assert_eq!(w.admit(Reader::AGENTS, now), Ok(()));
    }

    #[test]
    fn below_half_background_reads_are_spaced_to_last_until_the_reset() {
        let now = 1_000 * MIN;
        let mut w = window(5_000, 2_000, now + 30 * MIN);
        assert_eq!(w.admit(BACKGROUND, now), Ok(()));
        let spacing = 30 * MIN / 1_500;
        assert_eq!(w.next_background_ms, now + spacing);
        assert_eq!(w.admit(BACKGROUND, now + 1), Err(2));
        assert_eq!(w.admit(Reader::AGENTS, now + 1), Ok(()));
        assert_eq!(w.admit(BACKGROUND, now + spacing), Ok(()));
        let mut plenty = window(5_000, 4_000, now + 30 * MIN);
        for _ in 0..100 {
            assert_eq!(plenty.admit(BACKGROUND, now), Ok(()));
        }
    }

    #[test]
    fn an_answer_says_what_is_left_until_when() {
        let w = Window::default().after(
            200,
            &headers(&[
                ("x-ratelimit-limit", "5000"),
                ("x-ratelimit-remaining", "4321"),
                ("x-ratelimit-reset", "1798212406"),
            ]),
            0,
        );
        assert_eq!(w, window(5_000, 4_321, 1_798_212_406_000));
        let unsaid = w.after(200, &HeaderMap::new(), 0);
        assert_eq!(unsaid, w, "an answer without them changes nothing");
    }

    #[test]
    fn each_request_counts_against_its_own_allowance() {
        assert_eq!(resource_of("/repos/a/b/pulls/1"), "core");
        assert_eq!(resource_of("/search/issues?q=x"), "search");
        assert_eq!(resource_of("/search/code"), "code_search");
        assert_eq!(resource_of("/graphql"), "graphql");
        assert_eq!(resource_of("/api/graphql"), "graphql");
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
        ledger.keep(&at, "\"e1\"".into(), serde_json::json!({"n": 1}), 10);
        assert_eq!(
            ledger.kept(&at, Reader::AGENTS),
            Found::Stale {
                etag: "\"e1\"".into(),
                body: serde_json::json!({"n": 1})
            }
        );
        let watches = Reader::background("watches", Duration::from_secs(60));
        assert_eq!(
            ledger.kept(&at, watches),
            Found::Fresh(serde_json::json!({"n": 1}))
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
    fn the_least_lately_given_go_past_what_is_kept() {
        let mut state = State::default();
        for n in 0..=KEPT_MOST {
            state.used += 1;
            let kept = Kept {
                etag: String::new(),
                body: Value::Null,
                bytes: 1,
                at_ms: 0,
                used: state.used,
            };
            state.keep(n.to_string(), kept);
        }
        assert_eq!(state.kept.len(), KEPT_MOST);
        assert!(!state.kept.contains_key("0"));
        assert_eq!(state.kept_bytes, KEPT_MOST);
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
