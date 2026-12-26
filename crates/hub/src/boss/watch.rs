//! The waits a boss starts itself (`crew.watch`, DW-868 §6), for a boss that
//! runs as one conversation: a pull request, a CI run, a branch or a time,
//! kept in the boss store and polled on GitHub as the person, with their own
//! key, until it ends. Its end is a `watch_end` notice in the conversation,
//! recorded with the end in one transaction, so it is told exactly once.
//!
//! Every replica polls: each pass takes the watches due with
//! `FOR UPDATE SKIP LOCKED` and leases them past its reads, so no two
//! replicas read one watch at once. GitHub is read outside that
//! transaction, within a minute, well inside the lease.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use eyre::Result;
use futures::StreamExt;
use serde::Serialize;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use workforce_agent::runner::CURRENT_USER_ID;
use workforce_agent::security::external_content::{wrap_external_content, wrap_own_content};
use workforce_desk::store::DeskStore;

use super::store::{BossStore, Conversation, NewNotice, NoticeKind, Opened, Watch, WatchKind};
use super::{BossBus, BossKey, Bosses};
use crate::agent_registry::AgentRegistry;
use crate::desk_crew::github::{self, GithubError};
use workforce_skills::adapters::github::allowance::{reading, reading_or};

pub(crate) const WATCH: &str = "crew.watch";
pub(crate) const WATCHES: &str = "crew.watches";

/// The most watches open at once in one conversation: a runaway stop.
pub const MAX_OPEN: usize = 50;
/// How long a watch waits by default, and at most, in hours.
pub const DEFAULT_HOURS: i64 = 72;
pub const MAX_HOURS: i64 = 14 * 24;

/// Reads in a row that fail before a watch ends saying so: a repository or
/// number said wrongly never ends by itself.
pub(crate) const MAX_FAILED_READS: i32 = 6;

/// How often one watch is read on GitHub while what it waits on moves.
const EVERY: chrono::Duration = chrono::Duration::minutes(2);
/// How often a pull request whose checks are done is read while it waits
/// to merge.
const SETTLED: chrono::Duration = chrono::Duration::minutes(5);
/// How often a draft watched until it merges is read: no one merges it
/// while it is one, and it is read on to see it lifted.
const DRAFT: chrono::Duration = chrono::Duration::minutes(10);
/// How long after a failed read the next is.
const BACKOFF: chrono::Duration = chrono::Duration::minutes(5);
/// How often each replica looks for watches due.
const PASS: Duration = Duration::from_secs(30);
/// How long a taken watch is kept from every other replica's pass.
const LEASE: Duration = Duration::from_secs(180);
/// The longest one GitHub read may take: well inside [`LEASE`].
const READ_FOR: Duration = Duration::from_secs(60);
/// Watches taken, and read at once, at a time.
const BATCH: usize = 8;

const ENDED_BY_THE_BOSS: &str = "ended by the boss";

pub(crate) const WATCH_DESCRIPTION: &str = "Start a background wait that wakes you when it \
    ends, as you'd run `gh run watch` in the background: a pull request (repo, number) until \
    its checks are done, or with until_merged until it merges or closes; a CI run (repo, \
    run_id) until it completes; a branch (repo, branch) until a pull request is opened from it; \
    or a time (minutes from now). It is read on GitHub as the person, and its end comes to you \
    here as a notice with your note. Use it whenever work waits on CI, a review, a branch or a \
    time, instead of waiting to be told. hours is how long it may wait (72 by default, at most \
    336). At most 50 are open at once.";

pub(crate) const WATCHES_DESCRIPTION: &str = "Your open waits (crew.watch), each with its id, \
    what it waits on and your note; with end (a watch id), ends that one.";

pub(crate) fn schema(name: &str) -> Value {
    match name {
        WATCH => json!({ "type": "object", "properties": {
            "repo": { "type": "string", "description": "owner/name, for a pull request, a run or a branch" },
            "number": { "type": "integer", "description": "A pull request's number" },
            "until_merged": { "type": "boolean", "description": "Wait until the pull request merges or closes, not only until its checks are done" },
            "run_id": { "type": "integer", "description": "A workflow run's id" },
            "branch": { "type": "string", "description": "A branch, to wait until a pull request is opened from it" },
            "minutes": { "type": "integer", "description": "A time: this many minutes from now" },
            "note": { "type": "string", "description": "Why you wait and what you'll do when it ends: told back to you then" },
            "session_id": { "type": "string", "description": "The session the wait is for, if one" },
            "item_id": { "type": "string", "description": "The work item the wait is for, if one, by its handle or id" },
            "hours": { "type": "integer", "description": "How long it may wait: 72 by default, at most 336" }
        }, "required": ["note"] }),
        _ => json!({ "type": "object", "properties": {
            "end": { "type": "string", "description": "A watch id to end" }
        } }),
    }
}

/// What a watch asked for waits on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Asked {
    pub kind: WatchKind,
    pub repo: Option<String>,
    pub number: Option<i64>,
    pub run_id: Option<i64>,
    pub branch: Option<String>,
    pub minutes: Option<i64>,
}

/// What a watch asked for waits on, read from the tool's input.
pub(crate) fn asked(input: &Value) -> Result<Asked, String> {
    let int = |k: &str| input[k].as_i64().filter(|n| *n > 0);
    let text = |k: &str| {
        input[k]
            .as_str()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(String::from)
    };
    let repo = text("repo")
        .map(|r| {
            workforce_desk::goal::github_repo(&r)
                .map(|_| r.clone())
                .ok_or("Say the repository as owner/name (driftwerk/workforce).")
        })
        .transpose()?;
    let on = |kind| Asked {
        kind,
        repo: None,
        number: None,
        run_id: None,
        branch: None,
        minutes: None,
    };
    let in_repo = |asked: Asked, what: &str| match &repo {
        Some(r) => Ok(Asked {
            repo: Some(r.clone()),
            ..asked
        }),
        None => Err(format!("Say the {what}'s repository (repo, owner/name).")),
    };
    match (int("number"), int("run_id"), text("branch"), int("minutes")) {
        (Some(n), None, None, None) => in_repo(
            Asked {
                number: Some(n),
                ..on(WatchKind::Pr)
            },
            "pull request",
        ),
        (None, Some(run), None, None) => in_repo(
            Asked {
                run_id: Some(run),
                ..on(WatchKind::Run)
            },
            "run",
        ),
        (None, None, Some(b), None) => in_repo(
            Asked {
                branch: Some(b),
                ..on(WatchKind::Branch)
            },
            "branch",
        ),
        (None, None, None, Some(m)) => Ok(Asked {
            minutes: Some(m.min(MAX_HOURS * 60)),
            ..on(WatchKind::Time)
        }),
        _ => Err(
            "Say one thing to wait on: a pull request (repo, number), a CI run (repo, \
            run_id), a branch (repo, branch) or a time (minutes)."
                .into(),
        ),
    }
}

/// How a watch ended: what its boss is told, and whether it ended as it
/// was waited for (merged, green, a run's success, its time, a pull
/// request opened), which leaves the notice of it routine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Ended {
    pub said: String,
    pub well: bool,
}

impl Ended {
    fn well(said: impl Into<String>) -> Self {
        Self {
            said: said.into(),
            well: true,
        }
    }

    fn badly(said: impl Into<String>) -> Self {
        Self {
            said: said.into(),
            well: false,
        }
    }
}

/// How a pull request or a run ended, given what GitHub says of it now
/// (`got`, as the boss reads it), if it did.
pub(crate) fn ended(
    kind: WatchKind,
    until_merged: bool,
    run_id: Option<i64>,
    got: &Value,
) -> Option<Ended> {
    match kind {
        WatchKind::Pr => {
            if got["merged"].as_bool() == Some(true) {
                return Some(Ended::well("it merged"));
            }
            if got["state"].as_str() == Some("closed") {
                return Some(Ended::badly("it was closed without merging"));
            }
            if until_merged {
                return None;
            }
            let c = &got["checks"];
            checks_done(got).then(|| {
                let overall = c["overall"].as_str().unwrap_or("?");
                Ended {
                    said: format!(
                        "its checks are done: {overall} ({} passed, {} failed)",
                        c["success"].as_u64().unwrap_or(0),
                        c["failure"].as_u64().unwrap_or(0),
                    ),
                    well: overall == "success",
                }
            })
        }
        WatchKind::Run => {
            let run = &got["run"];
            if run["status"].as_str() != Some("completed") {
                return None;
            }
            let conclusion = run["conclusion"].as_str().unwrap_or("?");
            let lost = (conclusion == "failure" && lost_runner(got)).then(|| {
                format!(
                    ". A failed job has no failed step: likely a lost runner, so rerun the failed \
                     jobs (gh run rerun {} --failed) rather than fixing code",
                    run_id.unwrap_or_default()
                )
            });
            Some(Ended {
                said: format!(
                    "the run completed: {conclusion}{}",
                    lost.unwrap_or_default()
                ),
                well: conclusion == "success",
            })
        }
        WatchKind::Branch | WatchKind::Time => None,
    }
}

/// Whether a pull request's checks (`got`, as the boss reads it) all
/// finished: some reported, none pending.
fn checks_done(got: &Value) -> bool {
    let c = &got["checks"];
    c["total"].as_u64().unwrap_or(0) > 0 && c["pending"].as_u64() == Some(0)
}

/// How long until `w` is read again after GitHub said `said` of it (as the
/// boss reads it): soon while what it waits on moves; for a pull request
/// watched until it merges, longer once its checks are done, longest while
/// it is a draft.
fn next_read(w: &Watch, said: &Value) -> chrono::Duration {
    match w.kind {
        WatchKind::Pr if w.until_merged && said["draft"].as_bool() == Some(true) => DRAFT,
        WatchKind::Pr if w.until_merged && checks_done(said) => SETTLED,
        _ => EVERY,
    }
}

/// Whether a failed run's read shows that every job that failed did so
/// with no failed step: runners lost, not the code, so rerunning the failed
/// jobs is the fix. One real failure among them, and it isn't.
fn lost_runner(got: &Value) -> bool {
    // The jobs are fenced as data for the boss; their shape is read here.
    let named = got["named"].to_string().replace("\\\"", "\"");
    let failed = named.matches("\"failed_steps\":").count();
    failed > 0 && named.matches("\"failed_steps\":[]").count() == failed
}

/// The pull request opened from `branch`, as GitHub's list of them (`got`,
/// unfenced) shows it, if there is one: open, or opened since `since`. One
/// closed before, from a branch of the same name, isn't it.
fn opened_from(branch: &str, since: DateTime<Utc>, got: &Value) -> Option<Ended> {
    let new = |p: &Value| {
        p["created_at"]
            .as_str()
            .and_then(|at| DateTime::parse_from_rfc3339(at).ok())
            .is_some_and(|at| at >= since)
    };
    got["pulls"]
        .as_array()?
        .iter()
        .filter(|p| p["head"].as_str() == Some(branch))
        .find(|p| p["state"].as_str() == Some("open") || new(p))
        .map(|p| {
            let state = match p["merged_at"].is_null() {
                true => p["state"].as_str().unwrap_or("?"),
                false => "merged",
            };
            Ended::well(format!(
                "a pull request was opened from it: #{} ({state})",
                p["number"].as_u64().unwrap_or_default()
            ))
        })
}

/// What `w` waits on, in a few words.
pub(crate) fn what(w: &Watch) -> String {
    let repo = w.repo.as_deref().unwrap_or("?");
    match w.kind {
        WatchKind::Pr => {
            let until = match w.until_merged {
                true => "until it merges or closes",
                false => "until its checks are done",
            };
            format!("PR #{} in {repo}, {until}", w.number.unwrap_or_default())
        }
        WatchKind::Run => format!("CI run {} in {repo}", w.run_id.unwrap_or_default()),
        WatchKind::Branch => format!(
            "branch {} in {repo}, until a pull request is opened from it",
            w.branch.as_deref().unwrap_or("?")
        ),
        WatchKind::Time => match w.due_at {
            Some(at) => format!("a time, {}", at.format("%Y-%m-%d %H:%M UTC")),
            None => "a time".into(),
        },
    }
}

/// An open watch as the person's Floor shows it: what it waits on, with no
/// id of GitHub's or the hub's.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ShownWatch {
    pub kind: WatchKind,
    pub repo: Option<String>,
    pub number: Option<i64>,
    pub branch: Option<String>,
    pub until_merged: bool,
    /// The boss's own words: why it waits and what it does next.
    pub note: String,
    pub due_at: Option<DateTime<Utc>>,
    pub expires_at: DateTime<Utc>,
    /// Reads in a row that failed.
    pub failures: i32,
}

impl From<&Watch> for ShownWatch {
    fn from(w: &Watch) -> Self {
        Self {
            kind: w.kind,
            repo: w.repo.clone(),
            number: w.number,
            branch: w.branch.clone(),
            until_merged: w.until_merged,
            note: w.note.clone(),
            due_at: w.due_at,
            expires_at: w.expires_at,
            failures: w.failures,
        }
    }
}

/// What a look at a watch decided.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Step {
    /// It ended, so.
    End(Ended),
    /// Look again at `at`, with `failures` reads in a row failed.
    Again { failures: i32, at: DateTime<Utc> },
}

/// What a look at a watch needs.
#[derive(Debug, Clone, PartialEq)]
enum Look {
    Decided(Step),
    /// GitHub's word: the boss's read `name` of `input`.
    Read {
        name: &'static str,
        input: Value,
    },
}

/// Why GitHub wasn't read for a watch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Unread {
    /// The boss agent is no longer on this hub.
    NoBoss,
    Github(GithubError),
}

/// `w` looked at again at `at`, never past its expiry.
fn again(w: &Watch, failures: i32, at: DateTime<Utc>) -> Step {
    Step::Again {
        failures,
        at: at.min(w.expires_at),
    }
}

/// What a look at `w` at `now` needs.
fn look(w: &Watch, now: DateTime<Utc>) -> Look {
    if now >= w.expires_at {
        return Look::Decided(Step::End(Ended::badly(format!(
            "stopped waiting after {} hours: it hadn't ended",
            (w.expires_at - w.created_at).num_hours()
        ))));
    }
    let read = |name, input| Look::Read { name, input };
    match w.kind {
        WatchKind::Pr => read(github::PR, json!({ "repo": w.repo, "number": w.number })),
        WatchKind::Run => read(github::CI, json!({ "repo": w.repo, "run_id": w.run_id })),
        WatchKind::Branch => read(
            github::BRANCH,
            json!({ "repo": w.repo, "branch": w.branch }),
        ),
        WatchKind::Time => Look::Decided(match w.due_at.filter(|at| *at > now) {
            Some(at) => again(w, w.failures, at),
            None => Step::End(Ended::well("the time came")),
        }),
    }
}

/// What `w`'s read `name` (`read`, unfenced) at `now` decides, and what the
/// boss is told GitHub says when it ended.
fn judged(
    w: &Watch,
    now: DateTime<Utc>,
    name: &str,
    read: Result<Value, Unread>,
) -> (Step, Option<Value>) {
    let got = match read {
        Ok(got) => got,
        Err(Unread::NoBoss) if w.failures + 1 >= MAX_FAILED_READS => {
            return (
                Step::End(Ended::badly(
                    "its boss is no longer on this hub, so it stopped waiting",
                )),
                None,
            )
        }
        Err(Unread::Github(GithubError::NotConnected)) => {
            return (
                Step::End(Ended::badly(
                    "GitHub isn't connected for the person, so it can't be watched: tell them \
                     \"Connect GitHub to let me check.\"",
                )),
                None,
            )
        }
        Err(Unread::Github(GithubError::RateLimited { retry_after, .. })) => {
            let wait = retry_after
                .and_then(|d| chrono::Duration::from_std(d).ok())
                .unwrap_or(BACKOFF)
                .max(EVERY);
            return (again(w, w.failures, now + wait), None);
        }
        Err(Unread::Github(e)) if w.failures + 1 >= MAX_FAILED_READS => {
            return (
                Step::End(Ended::badly(format!(
                    "GitHub couldn't be read for it {MAX_FAILED_READS} times in a row, so it \
                     stopped waiting (check the repository and number): {}",
                    workforce_desk::crew::one_line(&e.to_string(), 300)
                ))),
                None,
            )
        }
        Err(Unread::NoBoss | Unread::Github(_)) => {
            return (again(w, w.failures + 1, now + BACKOFF), None)
        }
    };
    let said = github::shaped(name, &got);
    let end = match w.kind {
        WatchKind::Branch => w
            .branch
            .as_deref()
            .and_then(|b| opened_from(b, w.created_at, &got)),
        kind => ended(kind, w.until_merged, w.run_id, &said),
    };
    match end {
        Some(outcome) => (Step::End(outcome), Some(said)),
        None => (again(w, 0, now + next_read(w, &said)), None),
    }
}

/// The notice of `w`'s end, `outcome`, with what GitHub said (`said`): the
/// boss's own note fenced as its own data, GitHub's word as outside content.
fn notice(w: &Watch, outcome: &str, said: Option<&Value>, at: DateTime<Utc>) -> NewNotice {
    let text = [
        Some(format!(
            "Your watch on {} (watch_id {}) ended: {outcome}. Your note when you started it: {}",
            what(w),
            w.id,
            wrap_own_content(&w.note, "your own watch note").wrapped_content,
        )),
        said.map(|s| {
            format!(
                " GitHub now: {}",
                wrap_external_content(&s.to_string(), "GitHub").wrapped_content
            )
        }),
        w.session.map(|s| format!(" (for session_id {s})")),
        w.item.map(|i| format!(" (for work item {i})")),
    ]
    .into_iter()
    .flatten()
    .collect();
    NewNotice {
        conversation: w.conversation,
        kind: NoticeKind::WatchEnd,
        source: "hub".into(),
        about: Some(format!("watch:{}", w.id)),
        dedupe: format!("watch_end:{}", w.id),
        text,
        at,
        digest: None,
    }
}

/// GitHub, read as a boss's person.
#[async_trait]
pub(crate) trait Github: Send + Sync {
    /// The boss's read `name` of `input`, as `key`'s person through `key`'s
    /// agent's connection, unfenced.
    async fn fetch(&self, key: &BossKey, name: &str, input: &Value) -> Result<Value, Unread>;
}

/// GitHub as this hub's agents reach it: the person's own key, else one the
/// hub keeps for everyone, as any connector call of theirs reads it.
struct AsPerson(Arc<AgentRegistry>);

#[async_trait]
impl Github for AsPerson {
    async fn fetch(&self, key: &BossKey, name: &str, input: &Value) -> Result<Value, Unread> {
        let service = self.0.get(&key.agent).ok_or(Unread::NoBoss)?;
        let fetch = github::fetch(
            service.vault.clone(),
            service.global_vault.clone(),
            &service.config,
            &service.tools,
            name,
            input,
        );
        CURRENT_USER_ID
            .scope(key.person.clone(), reading_or(github::WATCHES, fetch))
            .await
            .map_err(Unread::Github)
    }
}

/// Polls every conversation's watches, on every replica.
pub struct Poller {
    store: Arc<dyn BossStore>,
    bus: Arc<dyn BossBus>,
    github: Arc<dyn Github>,
}

impl Poller {
    /// The poller of this hub, reading GitHub as its agents' people.
    pub fn of_hub(bosses: Bosses, agents: Arc<AgentRegistry>) -> Self {
        Self::new(bosses, Arc::new(AsPerson(agents)))
    }

    pub(crate) fn new(bosses: Bosses, github: Arc<dyn Github>) -> Self {
        Self {
            store: bosses.store,
            bus: bosses.bus,
            github,
        }
    }

    /// Looks for watches due every 30 seconds until `cancel`.
    pub fn spawn(self, cancel: CancellationToken) {
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(PASS);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    () = cancel.cancelled() => return,
                    _ = tick.tick() => {}
                }
                if let Err(e) = self.pass().await {
                    tracing::warn!(error = %format!("{e:#}"), "the boss's watches couldn't be polled");
                }
            }
        });
    }

    /// Looks at every watch due, a batch at a time; how many.
    pub(crate) async fn pass(&self) -> Result<usize> {
        let mut looked = 0;
        loop {
            let taken = self.store.take_due_watches(LEASE, BATCH).await?;
            let n = taken.len();
            futures::stream::iter(taken)
                .for_each_concurrent(BATCH, |w| async move {
                    let id = w.id;
                    if let Err(e) = self.look_at(w).await {
                        tracing::warn!(error = %format!("{e:#}"), watch = %id, "a boss's watch couldn't be looked at");
                    }
                })
                .await;
            looked += n;
            if n < BATCH {
                return Ok(looked);
            }
        }
    }

    async fn look_at(&self, w: Watch) -> Result<()> {
        let now = self.store.now().await?;
        let (step, said) = match look(&w, now) {
            Look::Decided(step) => (step, None),
            Look::Read { name, input } => {
                let reader = github::since(github::WATCHES, w.created_at);
                let read = reading(reader, self.read(w.conversation, name, &input)).await?;
                if let Err(e) = &read {
                    tracing::info!(watch = %w.id, error = ?e, "a boss's watch's read failed");
                }
                judged(&w, now, name, read)
            }
        };
        match step {
            Step::End(ended) => {
                let told = notice(&w, &ended.said, said.as_ref(), now);
                if self
                    .store
                    .end_watch(w.id, &ended.said, ended.well, &told)
                    .await?
                    .is_some()
                {
                    self.bus.kick(w.conversation).await;
                }
            }
            Step::Again { failures, at } => {
                let after = (at - now).to_std().unwrap_or_default();
                self.store.polled(w.id, failures, after).await?;
            }
        }
        Ok(())
    }

    /// GitHub's word on read `name` of `input`, as `conversation`'s person.
    async fn read(
        &self,
        conversation: Uuid,
        name: &str,
        input: &Value,
    ) -> Result<Result<Value, Unread>> {
        let key = self
            .store
            .conversation(conversation)
            .await?
            .ok_or_else(|| eyre::eyre!("no boss conversation {conversation}"))?
            .key;
        Ok(
            tokio::time::timeout(READ_FOR, self.github.fetch(&key, name, input))
                .await
                .unwrap_or_else(|_| {
                    Err(Unread::Github(GithubError::Other(
                        "GitHub didn't answer in time".into(),
                    )))
                }),
        )
    }
}

/// A watch said for the boss.
fn said(w: &Watch, tz: chrono_tz::Tz) -> Value {
    json!({
        "watch_id": w.id,
        "waits_on": what(w),
        "since": w.created_at.with_timezone(&tz).format("%H:%M").to_string(),
        "until": w.expires_at.with_timezone(&tz).format("%Y-%m-%d %H:%M").to_string(),
        "note": w.note,
        "session_id": w.session,
        "item_id": w.item,
    })
}

fn internal(e: eyre::Report) -> String {
    tracing::warn!(error = %format!("{e:#}"), "a boss's watches couldn't be read or kept");
    "Your watches couldn't be read or kept just now; try again in a moment.".into()
}

/// The conversation this turn of `boss` runs in.
async fn current(store: &dyn BossStore, boss: &str) -> Result<Conversation, String> {
    let found = super::this_turns(store).await.map_err(internal)?;
    found.filter(|c| c.key.agent == boss).ok_or_else(|| {
        "This turn isn't in your conversation, so there's nowhere to tell you when a wait ends."
            .into()
    })
}

/// `crew.watch` and `crew.watches` for `boss`, which runs as one
/// conversation; `session` is the session a wait is for, already checked
/// in its scope.
pub(crate) async fn tool(
    store: &dyn BossStore,
    boss: &str,
    name: &str,
    session: Option<Uuid>,
    input: &Value,
    tz: chrono_tz::Tz,
) -> Result<Value, String> {
    let c = current(store, boss).await?;
    match name {
        WATCH => start(store, &c, session, input, tz).await,
        _ => match input["end"].as_str() {
            Some(end) => {
                let id: Uuid = end
                    .trim()
                    .parse()
                    .map_err(|_| "Say which watch: its watch_id.")?;
                match store
                    .cancel_watch(c.id, id, ENDED_BY_THE_BOSS)
                    .await
                    .map_err(internal)?
                {
                    true => Ok(json!({ "ended": id })),
                    false => {
                        Err("That isn't one of your open watches; crew.watch with action list lists them.".into())
                    }
                }
            }
            None => {
                let open = store.watches(c.id).await.map_err(internal)?;
                Ok(json!({ "watches": open.iter().map(|w| said(w, tz)).collect::<Vec<_>>() }))
            }
        },
    }
}

async fn start(
    store: &dyn BossStore,
    c: &Conversation,
    session: Option<Uuid>,
    input: &Value,
    tz: chrono_tz::Tz,
) -> Result<Value, String> {
    let Asked {
        kind,
        repo,
        number,
        run_id,
        branch,
        minutes,
    } = asked(input)?;
    let note = input["note"].as_str().map(str::trim).unwrap_or_default();
    if note.is_empty() {
        return Err("Say in note why you wait and what you'll do when it ends.".into());
    }
    let item = match input["item_id"].as_str() {
        Some(said) => Some(super::work::resolved(
            &store.items(c.root(), false).await.map_err(internal)?,
            said.trim(),
        )?),
        None => None,
    };
    let until_merged = kind == WatchKind::Pr && input["until_merged"].as_bool().unwrap_or(false);
    let now = store.now().await.map_err(internal)?;
    let hours = input["hours"]
        .as_i64()
        .unwrap_or(DEFAULT_HOURS)
        .clamp(1, MAX_HOURS);
    let due_at = minutes.map(|m| now + chrono::Duration::minutes(m));
    let watch = Watch {
        id: Uuid::new_v4(),
        conversation: c.id,
        kind,
        repo,
        number,
        run_id,
        branch,
        until_merged,
        note: workforce_desk::crew::clip(note, 600),
        session,
        item,
        created_at: now,
        due_at,
        expires_at: (now + chrono::Duration::hours(hours))
            .max(due_at.map_or(now, |at| at + chrono::Duration::minutes(5))),
        next_poll_at: due_at.unwrap_or(now),
        polled_at: None,
        failures: 0,
        ended_at: None,
        outcome: None,
    };
    match store.open_watch(&watch, MAX_OPEN).await.map_err(internal)? {
        Opened::New(w) => Ok(json!({
            "started": said(&w, tz),
            "note": "You're told here when it ends.",
        })),
        Opened::Exists(w) => Ok(json!({
            "already": said(&w, tz),
            "note": "That wait is open already: you're told when it ends.",
        })),
        Opened::Full(open) => Err(format!(
            "You have {MAX_OPEN} waits open, the most at once; end one first (crew.watch with \
             action end). Open: {}",
            open.iter()
                .map(|w| format!("{} ({})", what(w), w.id))
                .collect::<Vec<_>>()
                .join("; ")
        )),
    }
}

/// Classic watch `w` as one of conversation `conversation`'s, keeping its id.
fn adopted(conversation: Uuid, w: &workforce_desk::boss_watch::Watch, now: DateTime<Utc>) -> Watch {
    use workforce_desk::boss_watch::WatchKind as Classic;
    let kind = match w.kind {
        Classic::Pr => WatchKind::Pr,
        Classic::Run => WatchKind::Run,
        Classic::Time => WatchKind::Time,
    };
    Watch {
        id: w.id,
        conversation,
        kind,
        repo: w.repo.clone(),
        number: w.number,
        run_id: w.run_id,
        branch: None,
        until_merged: w.until_merged,
        note: w.note.clone(),
        session: w.session,
        item: None,
        created_at: w.created_at,
        due_at: w.due_at,
        expires_at: w.expires_at,
        next_poll_at: match kind {
            WatchKind::Time => w.due_at.unwrap_or(now),
            _ => now,
        },
        polled_at: w.polled_at,
        failures: w.failures,
        ended_at: None,
        outcome: None,
    }
}

/// Moves the open classic watches of `c`'s boss and person into `c`, once
/// each ([`adopt_one`]). Run again, or on another replica at once, it moves
/// only what is left. How many it found to move.
pub(crate) async fn adopt(
    store: &dyn BossStore,
    desk: &DeskStore,
    c: &Conversation,
) -> Result<usize> {
    let mut moved = 0;
    for w in desk.watches_open(&c.key.agent, &c.key.person).await? {
        moved += usize::from(adopt_one(store, desk, c, &w).await?);
    }
    Ok(moved)
}

/// Moves classic watch `w` into `c` so only one poller ever tells it: a
/// copy with `w`'s id is opened here, held from this poller for a lease,
/// and `w` is then ended as moved. The copy is let go when `w` moved, and
/// ended untold when the classic poller ended `w` first and told it.
/// Whether `w` is in `c` now.
async fn adopt_one(
    store: &dyn BossStore,
    desk: &DeskStore,
    c: &Conversation,
    w: &workforce_desk::boss_watch::Watch,
) -> Result<bool> {
    let (agent, person) = (&c.key.agent, &c.key.person);
    let now = store.now().await?;
    let copy = adopted(c.id, w, now);
    let held = Watch {
        next_poll_at: now + chrono::Duration::from_std(LEASE)?,
        ..copy.clone()
    };
    let ours = matches!(
        store.open_watch(&held, usize::MAX).await?,
        Opened::New(o) | Opened::Exists(o) if o.id == w.id
    );
    match (ours, desk.watch_move(agent, person, w.id).await?) {
        (true, true) => {
            let after = (copy.next_poll_at - now).to_std().unwrap_or_default();
            store.polled(w.id, w.failures, after).await?;
            Ok(true)
        }
        (true, false) => {
            store
                .cancel_watch(c.id, w.id, "told by the classic boss")
                .await?;
            Ok(false)
        }
        // `c` waits on the same already: `w` ends in it.
        (false, moved) => Ok(moved),
    }
}

#[cfg(test)]
mod tests;
