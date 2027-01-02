//! What Desk knows of its sessions' pull requests on GitHub, read as the
//! person ([`super::github`]) and kept: closing and what the boss sees
//! inside a session read the same pull requests, by number or by branch.
//!
//! - **Kept.** A merged or closed pull request is read once, an open one
//!   again after [`PULL_AGAIN`] (once its checks finished, after
//!   [`SETTLED_AGAIN`], or [`DRAFT_AGAIN`] for a draft), a branch's list
//!   after [`BRANCH_AGAIN`], and what GitHub has nothing of for the person
//!   after [`MISSING_FOR`];
//!   the least lately used go past [`KEPT`]. The boss's own check
//!   ([`Freshness::Settled`]) believes only what is settled, and
//!   [`Freshness::Now`] reads it again whatever is kept.
//! - **Paced.** At most [`PACE`] reads a minute, the rest answered from
//!   what is kept, said with when it was read; the boss's own check on its
//!   turn is counted but never held to it.
//! - **Held off.** Not connected, nothing is read for
//!   [`NOT_CONNECTED_FOR`]. GitHub's rate limit is held by the allowance
//!   ledger ([`workforce_skills::adapters::github::allowance`]), the
//!   person's key's own, which a person's turn passes where Desk's own
//!   reads wait.
//! - **Once.** One read at a time of each: whoever asks for it meanwhile is
//!   given that read's answer, unless the rate limit held it, when each
//!   asks for itself.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::hash::Hash;
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use parking_lot::Mutex;
use serde_json::{json, Value};
use tokio::sync::watch;

use workforce_skills::adapters::github::allowance::{reading_or, Reader};

use super::github::{self, GithubError};
use super::{AgentService, CrewHub};

/// How long an open pull request's state is believed before it is read
/// again: GitHub's rate limit is everyone's, but a session waiting on its
/// CI is told within minutes ([`super::plan_watch`]).
const PULL_AGAIN: Duration = Duration::from_secs(5 * 60);
/// How long an open pull request whose checks finished, on a head GitHub
/// knew it could merge or not, is believed: what is left is its merge.
const SETTLED_AGAIN: Duration = Duration::from_secs(10 * 60);
/// How long a draft whose checks finished is believed: no one merges it
/// while it is one.
const DRAFT_AGAIN: Duration = Duration::from_secs(15 * 60);
/// How long a branch's pull requests are believed.
const BRANCH_AGAIN: Duration = Duration::from_secs(5 * 60);
/// How long GitHub having nothing there for the person is believed: a
/// pull request number named in the wrong repository isn't read again
/// every look, and one opened since is seen within it.
const MISSING_FOR: Duration = Duration::from_secs(60 * 60);
/// The most pull requests, and the most branches, kept.
const KEPT: usize = 512;
/// The most reads in [`PACE_WITHIN`].
const PACE: usize = 30;
const PACE_WITHIN: Duration = Duration::from_secs(60);
/// How long GitHub not connected is believed.
const NOT_CONNECTED_FOR: Duration = Duration::from_secs(10 * 60);
/// What the boss is told when GitHub is rate-limiting Desk and nothing of
/// the pull request is kept.
const RATE_LIMITED: &str =
    "GitHub is rate-limiting Desk, so this can't be checked now: try again later.";
/// What the boss is told when Desk has read GitHub as often as it does in
/// a minute and nothing of the pull request is kept.
const PACED: &str = "Desk has read GitHub as often as it does this minute: try again in a minute.";
/// The most failed checks named.
const FAILED_NAMED: usize = 5;

/// A pull request as GitHub last said.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct Pull {
    pub number: u64,
    pub open: bool,
    pub merged: bool,
    pub draft: bool,
    pub head: Option<String>,
    /// The branch it comes from, when that is its own repository's.
    pub branch: Option<String>,
    /// Its checks on its head overall: `success`, `failure`, `pending`,
    /// `none yet`, or none when they couldn't be read.
    pub checks: Option<String>,
    /// How many of its checks failed.
    pub failed: u64,
    /// The first [`FAILED_NAMED`] of them, as anyone with access named
    /// them.
    pub failed_names: Vec<String>,
    /// When it merged, as GitHub says.
    pub merged_at: Option<String>,
    pub url: Option<String>,
    /// GitHub's answer as the boss is shown it ([`github::shaped`]).
    pub said: Value,
}

impl Pull {
    /// Pull request `n` from GitHub's answer.
    fn of(n: u64, got: &Value) -> Self {
        let checks = &got["checks"];
        Self {
            number: got["number"].as_u64().unwrap_or(n),
            open: got["state"] == "open",
            merged: got["merged"] == true,
            draft: got["draft"] == true,
            head: text(&got["head_sha"]),
            branch: text(&got["head"]).filter(|_| got["head_repo"] == got["base_repo"]),
            checks: github::overall(checks).map(str::to_string),
            failed: checks["failure"].as_u64().unwrap_or(0),
            failed_names: checks["failed"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .take(FAILED_NAMED)
                .map(str::to_string)
                .collect(),
            merged_at: text(&got["merged_at"]),
            url: text(&got["html_url"]),
            said: github::shaped(github::PR, got),
        }
    }

    /// Whether GitHub was still working out if it can merge: open, with its
    /// mergeability said and not known yet.
    fn settling(&self) -> bool {
        self.open && self.said.get("mergeable").is_some_and(Value::is_null)
    }

    /// How long what GitHub said of it, open, is believed: longer once its
    /// checks finished, as what is left is its merge, longest for a draft.
    fn believed_for(&self) -> Duration {
        let finished = matches!(self.checks.as_deref(), Some("success" | "failure"));
        match (finished, self.draft) {
            (false, _) => PULL_AGAIN,
            (true, true) => DRAFT_AGAIN,
            (true, false) if self.settling() => PULL_AGAIN,
            (true, false) => SETTLED_AGAIN,
        }
    }
}

/// Whether what is kept of a pull request is believed, or it is read again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Freshness {
    /// What is kept, while it is believed.
    Kept,
    /// As the boss checks it: what is kept of one that merged, or of one
    /// read within [`PULL_AGAIN`] whose mergeability GitHub knew then;
    /// anything else, GitHub having had nothing there included, is read
    /// again.
    Settled,
    /// Read from GitHub now: before a merge, say.
    Now,
}

fn text(v: &Value) -> Option<String> {
    v.as_str().map(str::to_string)
}

/// One of a branch's pull requests, as GitHub lists it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Listed {
    number: u64,
    open: bool,
    merged: bool,
}

/// The branch's pull request that is its work: the newest open, else the
/// newest merged.
fn its_pull(listed: &[Listed]) -> Option<u64> {
    let newest = |f: fn(&Listed) -> bool| listed.iter().filter(|l| f(l)).map(|l| l.number).max();
    newest(|l| l.open).or_else(|| newest(|l| l.merged))
}

/// Why what is answered wasn't read from GitHub just now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Held {
    /// More reads this minute than Desk makes.
    Paced,
    /// GitHub is rate-limiting Desk.
    Limited,
}

/// What GitHub said, and when; `held` when it was kept, not read again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Seen<T> {
    pub value: T,
    pub at: DateTime<Utc>,
    pub held: Option<Held>,
}

impl<T> Seen<T> {
    /// Why it is as of when it was read, in words, in `tz`; none when it
    /// was read now.
    pub(crate) fn note(&self, tz: &chrono_tz::Tz) -> Option<String> {
        let at = self.at.with_timezone(tz).format("%H:%M");
        self.held.map(|h| match h {
            Held::Paced => format!("as of {at}"),
            Held::Limited => format!("GitHub is rate-limiting Desk; CI as of {at}"),
        })
    }

    fn map<U>(self, f: impl FnOnce(T) -> U) -> Seen<U> {
        Seen {
            value: f(self.value),
            at: self.at,
            held: self.held,
        }
    }
}

/// Why GitHub has nothing to answer with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Unseen {
    NotConnected,
    /// GitHub has nothing there that the person's key can see.
    NotFound,
    /// Nothing is kept, and nothing is read now.
    Held(Held),
    /// GitHub couldn't be read, in the words the boss is told.
    Failed(String),
}

type Answer<T> = Result<Seen<T>, Unseen>;

/// One answer kept: when it was read and last used.
#[derive(Debug, Clone)]
struct Kept<T> {
    value: T,
    read: Instant,
    at: DateTime<Utc>,
    used: Instant,
}

impl<T: Clone> Kept<T> {
    fn seen(&self, held: Option<Held>) -> Seen<T> {
        Seen {
            value: self.value.clone(),
            at: self.at,
            held,
        }
    }
}

/// What is known of GitHub between reads.
#[derive(Debug, Default)]
pub(crate) struct GithubSeen {
    pulls: Shelf<(String, u64), Pull>,
    branches: Shelf<(String, String), Vec<Listed>>,
    gate: Gate,
}

/// One kind of answer: what is kept of each (none where GitHub has
/// nothing there), and the reads of them being made, each to be answered
/// to whoever waits on it.
#[derive(Debug, Default)]
struct Shelf<K, T> {
    kept: HashMap<K, Kept<Option<T>>>,
    reading: HashMap<K, watch::Receiver<Option<Answer<T>>>>,
}

/// Where in what is known one kind of answer is.
type Side<K, T> = fn(&mut GithubSeen) -> (&mut Shelf<K, T>, &mut Gate);

fn pulls(s: &mut GithubSeen) -> (&mut Shelf<(String, u64), Pull>, &mut Gate) {
    (&mut s.pulls, &mut s.gate)
}

fn branches(s: &mut GithubSeen) -> (&mut Shelf<(String, String), Vec<Listed>>, &mut Gate) {
    (&mut s.branches, &mut s.gate)
}

/// A read being made of `key`: dropped before it is answered, it is no
/// longer waited on, and whoever waited reads it again.
struct Flight<'a, K: Eq + Hash, T> {
    seen: &'a Mutex<GithubSeen>,
    on: Side<K, T>,
    key: K,
    answer: watch::Sender<Option<Answer<T>>>,
    /// Its answer was given, and its place given up with it.
    landed: bool,
}

impl<K: Eq + Hash, T> Drop for Flight<'_, K, T> {
    fn drop(&mut self) {
        if !self.landed {
            (self.on)(&mut self.seen.lock()).0.reading.remove(&self.key);
        }
    }
}

/// Whether GitHub may be read now.
#[derive(Debug, Default)]
struct Gate {
    /// When each read of the last [`PACE_WITHIN`] was made.
    reads: VecDeque<Instant>,
    /// When GitHub was last found not connected.
    not_connected_at: Option<Instant>,
}

impl Gate {
    /// Whether GitHub may be read at `now`, counted when it may: held to
    /// the pace only when `paced`.
    fn open(&mut self, now: Instant, paced: bool) -> Result<(), Unseen> {
        if self
            .not_connected_at
            .is_some_and(|at| now.saturating_duration_since(at) < NOT_CONNECTED_FOR)
        {
            return Err(Unseen::NotConnected);
        }
        while self
            .reads
            .front()
            .is_some_and(|at| now.saturating_duration_since(*at) >= PACE_WITHIN)
        {
            self.reads.pop_front();
        }
        if paced && self.reads.len() >= PACE {
            return Err(Unseen::Held(Held::Paced));
        }
        self.reads.push_back(now);
        Ok(())
    }

    /// Takes in how a read made at `now` went: GitHub connected or not; a
    /// read the rate limit held gives its place in the pace back, as
    /// nothing was read.
    fn learn(&mut self, got: &Result<Value, GithubError>, now: Instant) {
        match got {
            Ok(_) => self.not_connected_at = None,
            Err(GithubError::NotConnected) => self.not_connected_at = Some(now),
            Err(GithubError::RateLimited { .. }) => {
                if let Some(at) = self.reads.iter().rposition(|at| *at == now) {
                    self.reads.remove(at);
                }
            }
            Err(GithubError::NotFound | GithubError::Other(_)) => {}
        }
    }
}

/// What `key` answers at `now`: what is kept when it is `fresh`, else
/// nothing when GitHub may be read now (held to the pace when `paced`),
/// else what is kept, said held.
fn kept_or_read<K: Eq + Hash, T: Clone>(
    kept: &mut HashMap<K, Kept<T>>,
    gate: &mut Gate,
    key: &K,
    fresh: impl Fn(&Kept<T>) -> bool,
    paced: bool,
    now: Instant,
) -> Result<Option<Seen<T>>, Unseen> {
    match kept.get_mut(key) {
        Some(k) if fresh(k) => {
            k.used = now;
            Ok(Some(k.seen(None)))
        }
        found => match (gate.open(now, paced), found) {
            (Ok(()), _) => Ok(None),
            (Err(Unseen::Held(h)), Some(k)) => {
                k.used = now;
                Ok(Some(k.seen(Some(h))))
            }
            (Err(e), _) => Err(e),
        },
    }
}

/// Keeps `value` under `key`, read at `now`, the least lately used going
/// past [`KEPT`].
fn keep<K: Eq + Hash + Clone, T: Clone>(
    map: &mut HashMap<K, Kept<T>>,
    key: K,
    value: T,
    now: Instant,
) -> Seen<T> {
    let kept = Kept {
        value,
        read: now,
        at: Utc::now(),
        used: now,
    };
    let seen = kept.seen(None);
    map.insert(key, kept);
    if map.len() > KEPT {
        if let Some(oldest) = map
            .iter()
            .min_by_key(|(_, k)| k.used)
            .map(|(k, _)| k.clone())
        {
            map.remove(&oldest);
        }
    }
    seen
}

/// What a failed read answers: GitHub rate-limiting Desk, what is kept
/// when anything is, said held.
fn failed<T>(kept: Option<Seen<T>>, error: GithubError) -> Result<Seen<T>, Unseen> {
    match (error, kept) {
        (GithubError::NotConnected, _) => Err(Unseen::NotConnected),
        (GithubError::RateLimited { .. }, Some(k)) => Ok(Seen {
            held: Some(Held::Limited),
            ..k
        }),
        (GithubError::RateLimited { .. }, None) => Err(Unseen::Held(Held::Limited)),
        (e, _) => Err(Unseen::Failed(e.to_string())),
    }
}

/// Whether `answer` is the rate limit holding a read: whoever waited on it
/// asks for itself, as a person's turn may be let through where Desk's own
/// reads are held.
fn limited<T>(answer: &Answer<T>) -> bool {
    matches!(
        answer,
        Ok(Seen {
            held: Some(Held::Limited),
            ..
        }) | Err(Unseen::Held(Held::Limited))
    )
}

/// What is kept answers: none, GitHub has nothing there.
fn found<T>(seen: Seen<Option<T>>) -> Answer<T> {
    match seen.value {
        Some(value) => Ok(Seen {
            value,
            at: seen.at,
            held: seen.held,
        }),
        None => Err(Unseen::NotFound),
    }
}

/// What `key` answers through `seen`, `on` its kind's shelf: what is kept
/// when it is `fresh`, else what `read` gets, made a `T` by `of`, when
/// GitHub may be read now (held to the pace when `paced`), else what is
/// kept, said held. GitHub having nothing there is kept too. One read of
/// `key` at a time: whoever asks meanwhile is given its answer, and reads
/// again when it is dropped unanswered.
async fn through<K, T, F>(
    seen: &Mutex<GithubSeen>,
    on: Side<K, T>,
    key: K,
    fresh: impl Fn(&Kept<Option<T>>) -> bool,
    read: impl FnOnce() -> F,
    of: impl FnOnce(&Value) -> T,
    paced: bool,
    now: Instant,
) -> Answer<T>
where
    K: Eq + Hash + Clone,
    T: Clone,
    F: Future<Output = Result<Value, GithubError>>,
{
    let answer = loop {
        let mut waiting = {
            let mut s = seen.lock();
            let (shelf, gate) = on(&mut s);
            match shelf.reading.get(&key) {
                Some(waiting) => waiting.clone(),
                None => {
                    if let Some(answer) =
                        kept_or_read(&mut shelf.kept, gate, &key, &fresh, paced, now)?
                    {
                        return found(answer);
                    }
                    let (answer, waiting) = watch::channel(None);
                    shelf.reading.insert(key.clone(), waiting);
                    break answer;
                }
            }
        };
        if let Ok(Some(answer)) = waiting.wait_for(Option::is_some).await.map(|a| a.clone()) {
            if !limited(&answer) {
                return answer;
            }
        }
    };
    let mut flight = Flight {
        seen,
        on,
        key,
        answer,
        landed: false,
    };
    let got = read().await;
    let answer = {
        let mut s = seen.lock();
        let (shelf, gate) = on(&mut s);
        gate.learn(&got, now);
        let answer = match got {
            Ok(got) => Ok(keep(
                &mut shelf.kept,
                flight.key.clone(),
                Some(of(&got)),
                now,
            )),
            Err(GithubError::NotFound) => Ok(keep(&mut shelf.kept, flight.key.clone(), None, now)),
            Err(e) => failed(shelf.kept.get(&flight.key).map(|k| k.seen(None)), e),
        }
        .and_then(found);
        shelf.reading.remove(&flight.key);
        flight.landed = true;
        answer
    };
    flight.answer.send_replace(Some(answer.clone()));
    answer
}

/// Whether what is `kept` is still believed at `now`: GitHub having
/// nothing there for [`MISSING_FOR`], else while it `holds` at its age.
fn believed<T>(kept: &Kept<Option<T>>, now: Instant, holds: impl Fn(&T, Duration) -> bool) -> bool {
    let age = now.saturating_duration_since(kept.read);
    kept.value
        .as_ref()
        .map_or(age < MISSING_FOR, |value| holds(value, age))
}

/// Pull request `n` of `repo`, through `seen`, read with `read` when GitHub
/// is to be read at `now`, whatever is kept when `freshness` says now.
pub(crate) async fn pull<R, F>(
    seen: &Mutex<GithubSeen>,
    read: &R,
    repo: &str,
    n: u64,
    freshness: Freshness,
    now: Instant,
) -> Answer<Pull>
where
    R: Fn(&'static str, Value) -> F,
    F: Future<Output = Result<Value, GithubError>>,
{
    let fresh = |k: &Kept<Option<Pull>>| match freshness {
        Freshness::Kept => believed(k, now, |p: &Pull, age| !p.open || age < p.believed_for()),
        Freshness::Settled => k.value.as_ref().is_some_and(|p| {
            p.merged || (now.saturating_duration_since(k.read) < PULL_AGAIN && !p.settling())
        }),
        Freshness::Now => false,
    };
    through(
        seen,
        pulls,
        (repo.to_string(), n),
        fresh,
        || read(github::PR, json!({ "repo": repo, "number": n })),
        |got| Pull::of(n, got),
        freshness == Freshness::Kept,
        now,
    )
    .await
}

/// The pull request that is `branch`'s work on `repo` (its newest open,
/// else its newest merged), through `seen`; none when it has neither.
pub(crate) async fn branch_pull<R, F>(
    seen: &Mutex<GithubSeen>,
    read: &R,
    repo: &str,
    branch: &str,
    now: Instant,
) -> Answer<Option<Pull>>
where
    R: Fn(&'static str, Value) -> F,
    F: Future<Output = Result<Value, GithubError>>,
{
    let listed = branch_list(seen, read, repo, branch, now).await?;
    let Some(n) = its_pull(&listed.value) else {
        return Ok(listed.map(|_| None));
    };
    seen.lock().listed(repo, n);
    let p = pull(seen, read, repo, n, Freshness::Kept, now).await?;
    Ok(Seen {
        at: p.at.min(listed.at),
        held: listed.held.or(p.held),
        value: Some(p.value),
    })
}

/// Every open pull request from `branch` on `repo`, as its list says,
/// through `seen`: one branch can have several, into different bases.
pub(crate) async fn branch_open<R, F>(
    seen: &Mutex<GithubSeen>,
    read: &R,
    repo: &str,
    branch: &str,
    now: Instant,
) -> Result<Vec<u64>, Unseen>
where
    R: Fn(&'static str, Value) -> F,
    F: Future<Output = Result<Value, GithubError>>,
{
    let listed = branch_list(seen, read, repo, branch, now).await?;
    Ok(listed
        .value
        .iter()
        .filter(|l| l.open)
        .map(|l| l.number)
        .collect())
}

/// `branch`'s pull requests on `repo`, through `seen`.
async fn branch_list<R, F>(
    seen: &Mutex<GithubSeen>,
    read: &R,
    repo: &str,
    branch: &str,
    now: Instant,
) -> Answer<Vec<Listed>>
where
    R: Fn(&'static str, Value) -> F,
    F: Future<Output = Result<Value, GithubError>>,
{
    let fresh = |k: &Kept<Option<Vec<Listed>>>| believed(k, now, |_, age| age < BRANCH_AGAIN);
    through(
        seen,
        branches,
        (repo.to_string(), branch.to_string()),
        fresh,
        || read(github::BRANCH, json!({ "repo": repo, "branch": branch })),
        listed_of,
        true,
        now,
    )
    .await
}

/// A branch's pull requests from GitHub's list of them.
fn listed_of(got: &Value) -> Vec<Listed> {
    got["pulls"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| {
            Some(Listed {
                number: p["number"].as_u64()?,
                open: p["state"] == "open",
                merged: !p["merged_at"].is_null(),
            })
        })
        .collect()
}

/// One of GitHub's reads being made.
type Reading = std::pin::Pin<Box<dyn Future<Output = Result<Value, GithubError>> + Send>>;

impl GithubSeen {
    /// The pull request that is `branch`'s work on `repo` as GitHub said
    /// within `within` of `now`, the branch's list and the pull request
    /// both: nothing is read for it.
    pub(crate) fn branch_kept(
        &self,
        repo: &str,
        branch: &str,
        now: Instant,
        within: Duration,
    ) -> Option<Pull> {
        let fresh = |read: Instant| now.saturating_duration_since(read) < within;
        let listed = self
            .branches
            .kept
            .get(&(repo.to_string(), branch.to_string()))
            .filter(|k| fresh(k.read))?;
        let n = its_pull(listed.value.as_deref()?)?;
        self.pulls
            .kept
            .get(&(repo.to_string(), n))
            .filter(|k| fresh(k.read))
            .and_then(|k| k.value.clone())
    }

    /// Pull request `n` of `repo` as GitHub last said, however long ago:
    /// nothing is read for it.
    pub(crate) fn pull_kept(&self, repo: &str, n: u64) -> Option<Pull> {
        self.pulls
            .kept
            .iter()
            .find(|((r, m), _)| *m == n && r.eq_ignore_ascii_case(repo))
            .and_then(|(_, k)| k.value.clone())
    }

    /// Forgets GitHub having had no pull request `n` of `repo`: a branch's
    /// list names it.
    fn listed(&mut self, repo: &str, n: u64) {
        let key = (repo.to_string(), n);
        if self.pulls.kept.get(&key).is_some_and(|k| k.value.is_none()) {
            self.pulls.kept.remove(&key);
        }
    }

    /// Forgets what GitHub said of `branch` of `repo` and of its pull
    /// request: both are read anew when next asked.
    pub(crate) fn forget_branch(&mut self, repo: &str, branch: &str) {
        let listed = self
            .branches
            .kept
            .remove(&(repo.to_string(), branch.to_string()));
        if let Some(n) = listed.and_then(|k| its_pull(k.value.as_deref()?)) {
            self.pulls.kept.remove(&(repo.to_string(), n));
        }
    }
}

impl CrewHub {
    /// How `service`'s GitHub reads are made: as the person, counted as
    /// `reader` unless the task names its own (a boss's turn); none without
    /// one, so nothing is read or learnt of GitHub for anyone.
    fn github_reader(
        &self,
        service: &Arc<AgentService>,
        reader: Reader,
    ) -> Option<impl Fn(&'static str, Value) -> Reading> {
        let person = self.person(Some(service))?;
        let service = Arc::clone(service);
        Some(move |name, input| -> Reading {
            let (person, service) = (person.clone(), Arc::clone(&service));
            Box::pin(async move {
                let fetch = github::fetch(
                    service.vault.clone(),
                    service.global_vault.clone(),
                    &service.config,
                    &service.tools,
                    name,
                    &input,
                );
                workforce_agent::runner::CURRENT_USER_ID
                    .scope(person, reading_or(reader, fetch))
                    .await
            })
        })
    }

    /// Pull request `n` of `repo` as GitHub says, read as the person: a
    /// merged or closed one once, an open one again after [`PULL_AGAIN`].
    pub(super) async fn pull(
        &self,
        service: &Arc<AgentService>,
        repo: &str,
        n: u64,
    ) -> Option<Pull> {
        let read = self.github_reader(service, github::PULLS)?;
        match pull(
            &self.github_seen,
            &read,
            repo,
            n,
            Freshness::Kept,
            Instant::now(),
        )
        .await
        {
            Ok(seen) => Some(seen.value),
            Err(e) => {
                tracing::info!(%repo, n, error = ?e, "a session's pull request couldn't be read");
                None
            }
        }
    }

    /// crew.github_pr for `service`'s boss: through what is kept when the
    /// person whose turn it is is the one Desk reads GitHub as, read again
    /// now when `fresh` asks; else read as them now, nothing kept.
    pub(super) async fn pr_tool(
        &self,
        service: &Arc<AgentService>,
        input: &Value,
    ) -> Result<Value, String> {
        let turn = workforce_agent::runner::CURRENT_USER_ID
            .try_with(Clone::clone)
            .ok();
        let read = self
            .github_reader(service, github::BOSS)
            .filter(|_| turn.is_some() && turn == self.person(Some(service)));
        let Some(read) = read else {
            return github::read(
                service.vault.clone(),
                service.global_vault.clone(),
                &service.config,
                &service.tools,
                github::PR,
                input,
            )
            .await
            .map_err(|e| e.to_string());
        };
        let (repo, n) = github::pull_named(input).map_err(|e| e.to_string())?;
        let freshness = match input["fresh"].as_bool() {
            Some(true) => Freshness::Now,
            _ => Freshness::Settled,
        };
        let asked = Utc::now();
        let seen = pull(
            &self.github_seen,
            &read,
            &repo,
            n,
            freshness,
            Instant::now(),
        )
        .await
        .map_err(|e| match e {
            Unseen::NotConnected => github::NOT_CONNECTED.to_string(),
            Unseen::NotFound => github::NOT_FOUND.to_string(),
            Unseen::Held(Held::Limited) => RATE_LIMITED.to_string(),
            Unseen::Held(Held::Paced) => PACED.to_string(),
            Unseen::Failed(said) => said,
        })?;
        let mut out = seen.value.said.clone();
        let tz = self.desk.timezone();
        if let Some(as_of) = seen.note(&tz).or_else(|| {
            (seen.value.open && seen.at < asked)
                .then(|| format!("as of {}", seen.at.with_timezone(&tz).format("%H:%M")))
        }) {
            out["as_of"] = json!(as_of);
        }
        Ok(out)
    }

    /// The pull request that is `branch`'s work on `repo`, as GitHub says,
    /// read as the person.
    pub(crate) async fn branch_pull(
        &self,
        service: &Arc<AgentService>,
        repo: &str,
        branch: &str,
    ) -> Result<Seen<Option<Pull>>, Unseen> {
        let read = self
            .github_reader(service, github::PULLS)
            .ok_or(Unseen::NotConnected)?;
        branch_pull(&self.github_seen, &read, repo, branch, Instant::now()).await
    }

    /// Every open pull request from `branch` on `repo`, as GitHub says,
    /// read as the person.
    pub(crate) async fn branch_open(
        &self,
        service: &Arc<AgentService>,
        repo: &str,
        branch: &str,
    ) -> Result<Vec<u64>, Unseen> {
        let read = self
            .github_reader(service, github::PULLS)
            .ok_or(Unseen::NotConnected)?;
        branch_open(&self.github_seen, &read, repo, branch, Instant::now()).await
    }

    /// The pull request that is `branch`'s work on `repo` as GitHub said
    /// within `within` of `now`: nothing is read for it.
    pub(super) fn branch_pull_kept(
        &self,
        repo: &str,
        branch: &str,
        now: Instant,
        within: Duration,
    ) -> Option<Pull> {
        self.github_seen
            .lock()
            .branch_kept(repo, branch, now, within)
    }

    /// Takes `p` as what GitHub says of pull request `n` of `repo` now.
    #[cfg(test)]
    pub(crate) fn pull_seen(&self, repo: &str, n: u64, p: Pull) {
        keep(
            &mut self.github_seen.lock().pulls.kept,
            (repo.to_string(), n),
            Some(p),
            Instant::now(),
        );
    }

    /// Takes GitHub as having no pull request `n` of `repo` for the person
    /// now.
    #[cfg(test)]
    pub(crate) fn pull_missing(&self, repo: &str, n: u64) {
        keep(
            &mut self.github_seen.lock().pulls.kept,
            (repo.to_string(), n),
            None,
            Instant::now(),
        );
    }

    /// Takes pull request `n`, open, as the one GitHub lists for `branch`
    /// of `repo` now.
    #[cfg(test)]
    pub(crate) fn branch_seen(&self, repo: &str, branch: &str, n: u64) {
        let listed = Listed {
            number: n,
            open: true,
            merged: false,
        };
        keep(
            &mut self.github_seen.lock().branches.kept,
            (repo.to_string(), branch.to_string()),
            Some(vec![listed]),
            Instant::now(),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::super::github::tests::{hub, no_writes};
    use super::*;
    use wiremock::matchers::{header, method, path, path_regex};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const MINUTE: Duration = Duration::from_secs(60);

    #[tokio::test]
    async fn every_open_pull_request_of_a_branch_is_told() {
        let seen = Mutex::new(GithubSeen::default());
        let read = |_: &'static str, _: Value| async {
            Ok::<Value, GithubError>(json!({"pulls": [
                {"number": 12, "state": "open"},
                {"number": 11, "state": "open"},
                {"number": 9, "state": "closed"},
            ]}))
        };
        let open = branch_open(&seen, &read, "acme/web", "fix", Instant::now()).await;
        assert_eq!(open, Ok(vec![12, 11]));
    }

    #[test]
    fn a_branchs_kept_pull_is_given_within_its_bound_until_forgotten() {
        let mut seen = GithubSeen::default();
        let t0 = Instant::now();
        let (repo, branch) = ("acme/web", "main");
        let listed = Listed {
            number: 7,
            open: true,
            merged: false,
        };
        let branch_key = (repo.to_string(), branch.to_string());
        keep(&mut seen.branches.kept, branch_key, Some(vec![listed]), t0);
        let p = Pull {
            number: 7,
            open: true,
            ..Default::default()
        };
        keep(
            &mut seen.pulls.kept,
            (repo.to_string(), 7),
            Some(p),
            t0 + MINUTE,
        );
        let kept = |seen: &GithubSeen, at, within| {
            seen.branch_kept(repo, branch, at, within).map(|p| p.number)
        };
        assert_eq!(kept(&seen, t0 + MINUTE, 2 * MINUTE), Some(7));
        assert_eq!(
            kept(&seen, t0 + 2 * MINUTE, 2 * MINUTE),
            None,
            "its branch's list read too long ago"
        );
        seen.forget_branch(repo, branch);
        assert_eq!(kept(&seen, t0 + MINUTE, 2 * MINUTE), None);
        assert!(seen.pulls.kept.is_empty(), "its pull request forgotten too");
    }

    async fn pr_at(server: &MockServer, n: u64, body: Value, times: u64) {
        Mock::given(method("GET"))
            .and(path(format!("/repos/acme/web/pulls/{n}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .expect(times)
            .mount(server)
            .await;
    }

    async fn the_rest(server: &MockServer) {
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn a_draft_still_checking_is_read_again_after_five_minutes_a_merged_one_never() {
        let server = MockServer::start().await;
        no_writes(&server).await;
        pr_at(
            &server,
            7,
            json!({"number": 7, "state": "open", "draft": true, "head": {"sha": "abc"}}),
            2,
        )
        .await;
        pr_at(
            &server,
            8,
            json!({"number": 8, "state": "closed", "merged": true, "merged_at": "2026-11-20T10:00:00Z"}),
            1,
        )
        .await;
        the_rest(&server).await;
        let h = hub(&server);
        let read = |name, input| h.fetch("ann", name, input);
        let seen = Mutex::new(GithubSeen::default());
        let t0 = Instant::now();
        let open = pull(&seen, &read, "acme/web", 7, Freshness::Kept, t0)
            .await
            .unwrap();
        assert!(open.value.open && open.value.draft && open.held.is_none());
        assert_eq!(open.value.head.as_deref(), Some("abc"));
        for at in [t0 + 4 * MINUTE, t0 + 6 * MINUTE] {
            pull(&seen, &read, "acme/web", 7, Freshness::Kept, at)
                .await
                .unwrap();
        }
        for at in [t0, t0 + 60 * MINUTE] {
            let merged = pull(&seen, &read, "acme/web", 8, Freshness::Kept, at)
                .await
                .unwrap();
            assert!(merged.value.merged && !merged.value.open);
        }
    }

    #[tokio::test]
    async fn what_github_has_nothing_of_is_read_again_after_an_hour_or_by_the_boss() {
        let server = MockServer::start().await;
        no_writes(&server).await;
        Mock::given(method("GET"))
            .and(path("/repos/acme/web/pulls/404"))
            .respond_with(ResponseTemplate::new(404).set_body_json(json!({"message": "Not Found"})))
            .expect(4)
            .mount(&server)
            .await;
        the_rest(&server).await;
        let h = hub(&server);
        let read = |name, input| h.fetch("ann", name, input);
        let seen = Mutex::new(GithubSeen::default());
        let t0 = Instant::now();
        for (freshness, at) in [
            (Freshness::Kept, t0),
            (Freshness::Kept, t0 + 50 * MINUTE),
            (Freshness::Settled, t0 + 50 * MINUTE),
            (Freshness::Now, t0 + 50 * MINUTE),
            (Freshness::Kept, t0 + 111 * MINUTE),
        ] {
            assert_eq!(
                pull(&seen, &read, "acme/web", 404, freshness, at).await,
                Err(Unseen::NotFound)
            );
        }
    }

    #[tokio::test]
    async fn an_open_pull_request_is_read_again_when_asked_fresh_or_while_its_mergeability_settles()
    {
        let server = MockServer::start().await;
        no_writes(&server).await;
        pr_at(
            &server,
            7,
            json!({"number": 7, "state": "open", "mergeable": true}),
            2,
        )
        .await;
        pr_at(
            &server,
            8,
            json!({"number": 8, "state": "open", "mergeable": null}),
            2,
        )
        .await;
        the_rest(&server).await;
        let h = hub(&server);
        let read = |name, input| h.fetch("ann", name, input);
        let seen = Mutex::new(GithubSeen::default());
        let t0 = Instant::now();
        for (n, freshness) in [
            (7, Freshness::Kept),
            (7, Freshness::Kept),
            (7, Freshness::Now),
            (8, Freshness::Settled),
            (8, Freshness::Settled),
        ] {
            let p = pull(&seen, &read, "acme/web", n, freshness, t0 + MINUTE)
                .await
                .unwrap();
            assert_eq!(p.value.said["number"], n);
        }
    }

    #[tokio::test]
    async fn the_boss_reads_again_a_closed_pull_request_never_a_merged_one() {
        let server = MockServer::start().await;
        no_writes(&server).await;
        pr_at(&server, 7, json!({"number": 7, "state": "closed"}), 2).await;
        pr_at(
            &server,
            8,
            json!({"number": 8, "state": "closed", "merged": true, "merged_at": "2026-12-01T10:00:00Z"}),
            1,
        )
        .await;
        the_rest(&server).await;
        let h = hub(&server);
        let read = |name, input| h.fetch("ann", name, input);
        let seen = Mutex::new(GithubSeen::default());
        let t0 = Instant::now();
        for (n, at) in [
            (7, t0),
            (7, t0 + 6 * MINUTE),
            (8, t0),
            (8, t0 + 60 * MINUTE),
        ] {
            pull(&seen, &read, "acme/web", n, Freshness::Settled, at)
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn a_branchs_list_naming_a_pull_request_github_had_nothing_of_reads_it_again() {
        let server = MockServer::start().await;
        no_writes(&server).await;
        Mock::given(method("GET"))
            .and(path("/repos/acme/web/pulls"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([
                {"number": 12, "state": "open", "merged_at": null},
            ])))
            .mount(&server)
            .await;
        pr_at(&server, 12, json!({"number": 12, "state": "open"}), 1).await;
        the_rest(&server).await;
        let h = hub(&server);
        let read = |name, input| h.fetch("ann", name, input);
        let seen = Mutex::new(GithubSeen::default());
        let t0 = Instant::now();
        keep(
            &mut seen.lock().pulls.kept,
            ("acme/web".to_string(), 12),
            None,
            t0,
        );
        let p = branch_pull(&seen, &read, "acme/web", "fix", t0 + MINUTE)
            .await
            .unwrap();
        assert_eq!(p.value.map(|p| p.number), Some(12));
    }

    #[tokio::test]
    async fn past_thirty_reads_a_minute_it_answers_from_what_is_kept() {
        let server = MockServer::start().await;
        no_writes(&server).await;
        Mock::given(method("GET"))
            .and(path_regex(r"^/repos/acme/web/pulls/\d+$"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"state": "open", "head": {"sha": "abc"}})),
            )
            .expect(32)
            .mount(&server)
            .await;
        the_rest(&server).await;
        let h = hub(&server);
        let read = |name, input| h.fetch("ann", name, input);
        let seen = Mutex::new(GithubSeen::default());
        let t0 = Instant::now();
        pull(&seen, &read, "acme/web", 1, Freshness::Kept, t0)
            .await
            .unwrap();
        let later = t0 + 6 * MINUTE;
        for n in 2..=31 {
            let p = pull(&seen, &read, "acme/web", n, Freshness::Kept, later)
                .await
                .unwrap();
            assert_eq!(p.held, None, "read {n}");
        }
        let kept = pull(&seen, &read, "acme/web", 1, Freshness::Kept, later)
            .await
            .unwrap();
        assert_eq!(kept.held, Some(Held::Paced));
        assert!(kept
            .note(&chrono_tz::UTC)
            .is_some_and(|n| n.starts_with("as of ")));
        assert_eq!(
            pull(&seen, &read, "acme/web", 32, Freshness::Kept, later).await,
            Err(Unseen::Held(Held::Paced))
        );
        let p = pull(&seen, &read, "acme/web", 1, Freshness::Kept, later + MINUTE)
            .await
            .unwrap();
        assert_eq!(p.held, None, "a minute on, it reads again");
    }

    /// GitHub refusing pull request 9 for its rate limit, as `limited`
    /// says, between two reads of it.
    async fn limits_every_read_until_github_says(limited: ResponseTemplate) {
        let server = MockServer::start().await;
        no_writes(&server).await;
        let pr = |template: ResponseTemplate| {
            Mock::given(method("GET"))
                .and(path("/repos/acme/web/pulls/9"))
                .respond_with(template)
        };
        let open = ResponseTemplate::new(200).set_body_json(json!({"number": 9, "state": "open"}));
        pr(open.clone())
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
        pr(limited).up_to_n_times(1).expect(1).mount(&server).await;
        pr(open).expect(0).mount(&server).await;
        Mock::given(method("GET"))
            .and(path("/repos/acme/web/pulls/10"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"state": "open"})))
            .expect(0)
            .mount(&server)
            .await;
        the_rest(&server).await;
        let h = hub(&server);
        let read = |name, input| h.fetch("ann", name, input);
        let seen = Mutex::new(GithubSeen::default());
        let t0 = Instant::now();
        pull(&seen, &read, "acme/web", 9, Freshness::Kept, t0)
            .await
            .unwrap();
        let limited = pull(
            &seen,
            &read,
            "acme/web",
            9,
            Freshness::Kept,
            t0 + 6 * MINUTE,
        )
        .await
        .unwrap();
        assert_eq!(limited.held, Some(Held::Limited));
        assert!(limited.value.open, "what was kept");
        assert!(limited
            .note(&chrono_tz::UTC)
            .is_some_and(|n| n.starts_with("GitHub is rate-limiting Desk; CI as of ")));
        assert_eq!(
            pull(
                &seen,
                &read,
                "acme/web",
                10,
                Freshness::Kept,
                t0 + 7 * MINUTE
            )
            .await,
            Err(Unseen::Held(Held::Limited))
        );
        let still = pull(
            &seen,
            &read,
            "acme/web",
            9,
            Freshness::Kept,
            t0 + 9 * MINUTE,
        )
        .await
        .unwrap();
        assert_eq!(
            still.held,
            Some(Held::Limited),
            "until GitHub's own wait is over, nothing is sent"
        );
    }

    #[test]
    fn one_whose_checks_finished_is_believed_longer_a_draft_longest() {
        let said = |mergeable: Value| json!({ "mergeable": mergeable });
        let open = |checks: &str, draft: bool, mergeable: Value| Pull {
            open: true,
            draft,
            checks: Some(checks.to_string()),
            said: said(mergeable),
            ..Pull::default()
        };
        assert_eq!(
            open("pending", false, json!(true)).believed_for(),
            PULL_AGAIN
        );
        assert_eq!(
            open("success", false, json!(true)).believed_for(),
            SETTLED_AGAIN
        );
        assert_eq!(
            open("failure", false, json!(false)).believed_for(),
            SETTLED_AGAIN
        );
        assert_eq!(
            open("success", false, Value::Null).believed_for(),
            PULL_AGAIN,
            "GitHub still working out whether it can merge"
        );
        assert_eq!(
            open("pending", true, json!(true)).believed_for(),
            PULL_AGAIN,
            "a draft's checks still run"
        );
        assert_eq!(
            open("success", true, json!(true)).believed_for(),
            DRAFT_AGAIN
        );
    }

    #[tokio::test]
    async fn a_rate_limit_stops_every_read_until_github_says() {
        let message = json!({"message": "You have exceeded a secondary rate limit"});
        limits_every_read_until_github_says(
            ResponseTemplate::new(429)
                .insert_header("retry-after", "120")
                .set_body_json(message),
        )
        .await;
    }

    #[tokio::test]
    async fn a_403_with_the_primary_limit_spent_stops_every_read_until_it_resets() {
        let reset = (Utc::now().timestamp() + 120).to_string();
        limits_every_read_until_github_says(
            ResponseTemplate::new(403)
                .insert_header("x-ratelimit-remaining", "0")
                .insert_header("x-ratelimit-reset", reset.as_str())
                .set_body_json(json!({"message": "API rate limit exceeded for user ID 1."})),
        )
        .await;
    }

    /// A read that counts itself in `reads` and answers pull request
    /// `number` open after `taking`.
    fn slow_read(
        reads: &std::sync::atomic::AtomicUsize,
        taking: Duration,
    ) -> impl Fn(&'static str, Value) -> Reading + '_ {
        move |_, input| {
            reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async move {
                tokio::time::sleep(taking).await;
                Ok(json!({"number": input["number"], "state": "open"}))
            })
        }
    }

    #[tokio::test]
    async fn two_asking_at_once_share_one_read() {
        let reads = std::sync::atomic::AtomicUsize::new(0);
        let read = slow_read(&reads, Duration::from_millis(100));
        let seen = Mutex::new(GithubSeen::default());
        let t0 = Instant::now();
        let (a, b) = tokio::join!(
            pull(&seen, &read, "acme/web", 4, Freshness::Kept, t0),
            pull(&seen, &read, "acme/web", 4, Freshness::Kept, t0)
        );
        assert_eq!(reads.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(a, b);
        assert!(a.unwrap().value.open);
        assert!(seen.lock().pulls.reading.is_empty());
        assert_eq!(seen.lock().gate.reads.len(), 1, "paced once");
    }

    #[tokio::test]
    async fn a_read_dropped_unanswered_is_made_by_whoever_waited() {
        let reads = std::sync::atomic::AtomicUsize::new(0);
        let read = slow_read(&reads, Duration::from_millis(100));
        let seen = Mutex::new(GithubSeen::default());
        let t0 = Instant::now();
        let dropped = tokio::time::timeout(
            Duration::from_millis(20),
            pull(&seen, &read, "acme/web", 4, Freshness::Kept, t0),
        );
        let waited = async {
            tokio::time::sleep(Duration::from_millis(5)).await;
            pull(&seen, &read, "acme/web", 4, Freshness::Kept, t0).await
        };
        let (dropped, waited) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(dropped, waited)
        })
        .await
        .expect("whoever waited isn't left waiting");
        assert!(dropped.is_err());
        assert!(waited.unwrap().value.open);
        assert_eq!(reads.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert!(seen.lock().pulls.reading.is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn with_no_person_nothing_is_read_or_learnt_of_github() {
        use super::super::tests::{agent, desk, hub, FAST, PERSON};
        workforce_postgres::test_support::with_test_pool(
            workforce_desk::store::build_pool,
            |pool| async move {
                let dir = tempfile::tempdir().unwrap();
                let (a, _llm) = agent(dir.path(), "desk", "ok").await;
                let d = desk(pool, dir.path()).await;
                let crew = CrewHub::start(
                    hub(std::slice::from_ref(&a)),
                    d,
                    FAST,
                    tokio_util::sync::CancellationToken::new(),
                );
                assert_eq!(
                    crew.branch_pull(&a, "acme/web", "fix").await,
                    Err(Unseen::NotConnected)
                );
                assert_eq!(crew.pull(&a, "acme/web", 7).await, None);
                {
                    let s = crew.github_seen.lock();
                    assert!(s.gate.not_connected_at.is_none() && s.gate.reads.is_empty());
                }
                let dm = a
                    .sessions
                    .get_or_create(workforce_common::channels::DESK_CHANNEL, PERSON, "desk")
                    .unwrap();
                a.sessions.save(&dm).unwrap();
                assert_eq!(
                    crew.branch_pull(&a, "acme/web", "fix").await,
                    Err(Unseen::NotConnected),
                    "the person's GitHub isn't connected"
                );
                assert_eq!(crew.github_seen.lock().gate.reads.len(), 1, "read as them");
            },
        )
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_bosss_pr_check_is_given_what_is_kept_for_its_person_and_read_now_when_fresh() {
        use super::super::tests::{agent, desk, hub, FAST, PERSON};
        use workforce_agent::runner::CURRENT_USER_ID;
        workforce_postgres::test_support::with_test_pool(
            workforce_desk::store::build_pool,
            |pool| async move {
                let dir = tempfile::tempdir().unwrap();
                let (a, _llm) = agent(dir.path(), "desk", "ok").await;
                let d = desk(pool, dir.path()).await;
                let crew = CrewHub::start(
                    hub(std::slice::from_ref(&a)),
                    d,
                    FAST,
                    tokio_util::sync::CancellationToken::new(),
                );
                let dm = a
                    .sessions
                    .get_or_create(workforce_common::channels::DESK_CHANNEL, PERSON, "desk")
                    .unwrap();
                a.sessions.save(&dm).unwrap();
                let said =
                    json!({"number": 7, "state": "open", "mergeable": true, "head_sha": "abc"});
                crew.pull_seen("acme/web", 7, Pull::of(7, &said));
                let check = |person: &str, input: Value| {
                    CURRENT_USER_ID.scope(person.to_string(), {
                        let (crew, a) = (Arc::clone(&crew), Arc::clone(&a));
                        async move { crew.pr_tool(&a, &input).await }
                    })
                };
                let ask = json!({"repo": "acme/web", "number": 7});

                let kept = check(PERSON, ask.clone()).await.unwrap();
                assert_eq!(
                    (kept["state"].as_str(), kept["head_sha"].as_str()),
                    (Some("open"), Some("abc"))
                );
                assert!(kept["as_of"]
                    .as_str()
                    .is_some_and(|n| n.starts_with("as of ")));
                assert_eq!(
                    check(
                        PERSON,
                        json!({"repo": "acme/web", "number": 7, "fresh": true})
                    )
                    .await,
                    Err(github::NOT_CONNECTED.to_string()),
                    "read from GitHub now"
                );
                assert_eq!(
                    check("someone-else", ask).await,
                    Err(github::NOT_CONNECTED.to_string()),
                    "another person's check is read as them, never from what is kept"
                );
            },
        )
        .await;
    }

    #[test]
    fn reads_the_rate_limit_held_never_use_up_the_pace() {
        let mut gate = Gate::default();
        let now = Instant::now();
        let held: Result<Value, GithubError> = Err(GithubError::RateLimited {
            retry_after: Some(MINUTE),
            said: String::new(),
        });
        for _ in 0..PACE * 2 {
            assert_eq!(gate.open(now, true), Ok(()));
            gate.learn(&held, now);
        }
        assert_eq!(gate.open(now, true), Ok(()), "a turn's read still goes");
    }

    #[test]
    fn the_boss_checking_on_its_turn_is_never_held_to_the_pace() {
        let mut gate = Gate::default();
        let now = Instant::now();
        for _ in 1..PACE {
            assert_eq!(gate.open(now, true), Ok(()));
        }
        assert_eq!(gate.open(now, false), Ok(()), "the boss's own check");
        assert_eq!(
            gate.open(now, true),
            Err(Unseen::Held(Held::Paced)),
            "counted all the same"
        );
        assert_eq!(gate.open(now, false), Ok(()), "and still never held");
    }

    #[tokio::test]
    async fn not_connected_is_believed_for_ten_minutes() {
        let server = MockServer::start().await;
        no_writes(&server).await;
        Mock::given(method("GET"))
            .and(header("authorization", "Bearer ann-token"))
            .respond_with(
                ResponseTemplate::new(401).set_body_json(json!({"message": "Bad credentials"})),
            )
            .expect(2)
            .mount(&server)
            .await;
        let h = hub(&server);
        let read = |name, input| h.fetch("ann", name, input);
        let seen = Mutex::new(GithubSeen::default());
        let t0 = Instant::now();
        for at in [t0, t0 + 9 * MINUTE, t0 + 10 * MINUTE] {
            assert_eq!(
                pull(&seen, &read, "acme/web", 3, Freshness::Kept, at).await,
                Err(Unseen::NotConnected),
                "{:?}",
                at - t0
            );
        }
    }

    #[tokio::test]
    async fn a_branchs_work_is_its_newest_open_pull_request_its_list_kept_five_minutes_and_known_without_a_read(
    ) {
        let server = MockServer::start().await;
        no_writes(&server).await;
        Mock::given(method("GET"))
            .and(path("/repos/acme/web/pulls"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([
                {"number": 11, "state": "closed", "merged_at": "2026-11-20T10:00:00Z"},
                {"number": 12, "state": "open", "merged_at": null},
                {"number": 10, "state": "closed", "merged_at": null},
            ])))
            .expect(2)
            .mount(&server)
            .await;
        pr_at(
            &server,
            12,
            json!({"number": 12, "state": "open", "head": {"sha": "abc"},
                   "html_url": "https://github.com/acme/web/pull/12"}),
            2,
        )
        .await;
        Mock::given(method("GET"))
            .and(path("/repos/acme/web/commits/abc/check-runs"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"check_runs": [
                    {"name": "Clippy", "status": "completed", "conclusion": "success"},
                    {"name": "Test (1/6)", "status": "completed", "conclusion": "failure"},
                ]})),
            )
            .mount(&server)
            .await;
        the_rest(&server).await;
        let h = hub(&server);
        let read = |name, input| h.fetch("ann", name, input);
        let seen = Mutex::new(GithubSeen::default());
        let t0 = Instant::now();
        assert_eq!(seen.lock().branch_kept("acme/web", "fix", t0, MINUTE), None);
        let got = branch_pull(&seen, &read, "acme/web", "fix", t0)
            .await
            .unwrap();
        let p = got.value.unwrap();
        assert_eq!(p.number, 12);
        assert_eq!(
            seen.lock().branch_kept("acme/web", "fix", t0, MINUTE),
            Some(p.clone())
        );
        assert_eq!(p.checks.as_deref(), Some("failure"));
        assert_eq!(
            (p.failed, p.failed_names),
            (1, vec!["Test (1/6)".to_string()])
        );
        assert_eq!(
            p.url.as_deref(),
            Some("https://github.com/acme/web/pull/12")
        );
        branch_pull(&seen, &read, "acme/web", "fix", t0 + 4 * MINUTE)
            .await
            .unwrap();
        branch_pull(&seen, &read, "acme/web", "fix", t0 + 6 * MINUTE)
            .await
            .unwrap();
    }

    #[test]
    fn a_branchs_work_is_its_newest_open_else_its_newest_merged() {
        let l = |number, open, merged| Listed {
            number,
            open,
            merged,
        };
        assert_eq!(
            its_pull(&[l(3, false, true), l(5, false, true), l(4, false, false)]),
            Some(5)
        );
        assert_eq!(its_pull(&[l(9, false, true), l(2, true, false)]), Some(2));
        assert_eq!(its_pull(&[l(1, false, false)]), None);
        assert_eq!(its_pull(&[]), None);
    }

    #[test]
    fn the_least_lately_used_go_past_what_is_kept() {
        let mut map = HashMap::new();
        let t0 = Instant::now();
        for n in 0..=KEPT as u64 {
            keep(&mut map, n, (), t0 + Duration::from_secs(n));
        }
        assert_eq!(map.len(), KEPT);
        assert!(!map.contains_key(&0));
    }
}
