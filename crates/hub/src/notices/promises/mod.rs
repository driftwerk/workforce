//! Promises: "notify me when…" kept by the hub, never by the model. An
//! agent makes one with `notify` `when`, and from then on it is a row: every
//! replica's [`poll::Poller`] reads its condition as the person until it is
//! true, fails or expires, and then tells them, once, through `notify`'s own
//! send path under the key `promise:<id>`. Every end but a cancel is told
//! (§12.4): a promise is never silently dropped.

pub mod poll;
#[cfg(test)]
mod tests;

use std::ops::RangeInclusive;

use chrono::{DateTime, TimeDelta, Utc};
use eyre::Result;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use uuid::Uuid;
use workforce_agent::runner::with_desk;
use workforce_common::channels::desk::{DeskPlace, DeskScope, DeskTarget};
use workforce_core::desk::{Importance, NoticeOpen};

use super::send::{send, send_agentless, Reach, Sending, Sent};
use super::{changed, NoticeStore, TITLE_MAX};
use crate::hosts::SchedulerHost;

/// How long a promise waits when the agent doesn't say, and at most, in
/// hours.
pub const DEFAULT_HOURS: i64 = 72;
pub const HOURS: RangeInclusive<i64> = 1..=14 * 24;
/// The most pull requests one promise waits on.
pub const MAX_PRS: usize = 20;
/// The most promises one agent keeps waiting for one person: their endings
/// pass the hourly limit, so this bounds how many it may tell at once.
pub const MAX_WAITING: usize = 20;
/// How often a `check` promise's job looks, by default and within what.
pub const DEFAULT_EVERY_MINUTES: u32 = 15;
pub const EVERY_MINUTES: RangeInclusive<u32> = 5..=24 * 60;
/// The longest `check` prompt kept.
pub const PROMPT_MAX: usize = 2000;
/// The longest ticket id, ticket state or job id kept.
const NAME_MAX: usize = 64;
/// The longest branch kept.
const BRANCH_MAX: usize = 255;
/// How often a promise's condition is read.
const LOOK_EVERY: TimeDelta = TimeDelta::minutes(1);

/// Which tracker a ticket is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Tracker {
    Linear,
    Jira,
}

impl Tracker {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Linear => "Linear",
            Self::Jira => "Jira",
        }
    }
}

/// What a promise waits for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Condition {
    /// Every one of these pull requests merged.
    Prs { repo: String, numbers: Vec<u64> },
    /// A workflow run, or the next runs on a branch, finished.
    Ci {
        repo: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        run_id: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        branch: Option<String>,
    },
    /// A ticket in this state.
    Ticket {
        tracker: Tracker,
        id: String,
        state: String,
    },
    /// The job's next run finished: `runs` is how many it had finished when
    /// the promise was made.
    Job {
        job_id: String,
        #[serde(default)]
        runs: u64,
    },
    /// Anything else: a scheduler job asks the agent every `every_minutes`.
    Check {
        prompt: String,
        #[serde(default = "default_every")]
        every_minutes: u32,
    },
}

const fn default_every() -> u32 {
    DEFAULT_EVERY_MINUTES
}

/// `s` trimmed, when it is something of at most `max` characters.
fn named(what: &str, s: &str, max: usize) -> Result<String, String> {
    let s = s.trim();
    match s.is_empty() || s.chars().count() > max {
        true => Err(format!("Say the {what}, in at most {max} characters.")),
        false => Ok(s.to_string()),
    }
}

/// A GitHub repository as `owner/name`, in one case.
fn repo(r: &str) -> Result<String, String> {
    workforce_desk::goal::github_repo(r)
        .map(|(owner, name)| format!("{owner}/{name}").to_lowercase())
        .ok_or_else(|| "Say the repository as owner/name (acme/web).".into())
}

/// `s` as two wordings of the same thing compare: its words, in one case.
fn folded(s: &str) -> String {
    s.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

impl Condition {
    /// Whether waiting for `self` is waiting for what `other` is: the same
    /// condition, or checks asking the same, however often and whatever
    /// the case and spacing of their asking.
    pub fn waits_as(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Check { prompt: a, .. }, Self::Check { prompt: b, .. }) => {
                folded(a) == folded(b)
            }
            (a, b) => a == b,
        }
    }

    /// This, checked, in the one form the same promise always takes.
    pub fn normalised(self) -> Result<Self, String> {
        match self {
            Self::Prs {
                repo: r,
                mut numbers,
            } => {
                numbers.sort_unstable();
                numbers.dedup();
                match numbers.first() {
                    Some(&first) if first > 0 && numbers.len() <= MAX_PRS => Ok(Self::Prs {
                        repo: repo(&r)?,
                        numbers,
                    }),
                    _ => Err(format!("Say 1 to {MAX_PRS} pull request numbers.")),
                }
            }
            Self::Ci {
                repo: r,
                run_id,
                branch,
            } => match (
                run_id.filter(|n| *n > 0),
                branch.filter(|b| !b.trim().is_empty()),
            ) {
                (Some(run), None) => Ok(Self::Ci {
                    repo: repo(&r)?,
                    run_id: Some(run),
                    branch: None,
                }),
                (None, Some(b)) => Ok(Self::Ci {
                    repo: repo(&r)?,
                    run_id: None,
                    branch: Some(named("branch", &b, BRANCH_MAX)?),
                }),
                _ => Err("For ci, say one of run_id or branch.".into()),
            },
            Self::Ticket { tracker, id, state } => Ok(Self::Ticket {
                tracker,
                id: named("ticket's id", &id, NAME_MAX)?,
                state: named("state to wait for", &state, NAME_MAX)?,
            }),
            Self::Job { job_id, runs } => Ok(Self::Job {
                job_id: named("job's id", &job_id, NAME_MAX)?,
                runs,
            }),
            Self::Check {
                prompt,
                every_minutes,
            } => match EVERY_MINUTES.contains(&every_minutes) {
                true => Ok(Self::Check {
                    prompt: named("check's prompt", &prompt, PROMPT_MAX)?,
                    every_minutes,
                }),
                false => Err(format!(
                    "every_minutes is {} to {}.",
                    EVERY_MINUTES.start(),
                    EVERY_MINUTES.end()
                )),
            },
        }
    }

    /// What it waits for, in a few words.
    pub fn what(&self) -> String {
        match self {
            Self::Prs { repo, numbers } => {
                let listed = numbers
                    .iter()
                    .map(|n| format!("#{n}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                match numbers.len() {
                    1 => format!("PR {listed} in {repo} to merge"),
                    _ => format!("PRs {listed} in {repo} all to merge"),
                }
            }
            Self::Ci {
                repo,
                run_id: Some(run),
                ..
            } => format!("CI run {run} in {repo} to finish"),
            Self::Ci { repo, branch, .. } => format!(
                "the next CI on {} in {repo} to finish",
                branch.as_deref().unwrap_or("?")
            ),
            Self::Ticket { tracker, id, state } => {
                format!("{} ticket {id} to be {state}", tracker.name())
            }
            Self::Job { job_id, .. } => format!("job {job_id}'s next run to finish"),
            Self::Check {
                prompt,
                every_minutes,
            } => format!(
                "a check every {every_minutes} minutes: {}",
                workforce_desk::crew::one_line(prompt, 120)
            ),
        }
    }

    /// How often a promise waiting on it is looked at: a `check` as often
    /// as its job looks, to see that the job still does.
    pub fn every(&self) -> TimeDelta {
        match self {
            Self::Check { every_minutes, .. } => TimeDelta::minutes(i64::from(*every_minutes)),
            _ => LOOK_EVERY,
        }
    }
}

/// Where a promise stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromiseState {
    Waiting,
    /// It came true and the person was told.
    Told,
    /// It can't come true, or stopped waiting: the person was told so.
    Failed,
    /// The person or the agent called it off.
    Cancelled,
}

impl PromiseState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Waiting => "waiting",
            Self::Told => "told",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        [Self::Waiting, Self::Told, Self::Failed, Self::Cancelled]
            .into_iter()
            .find(|state| state.as_str() == s)
    }
}

/// A promise, as the hub keeps it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Promise {
    pub id: Uuid,
    pub owner: String,
    pub agent_id: String,
    pub title: String,
    pub body: String,
    pub open: Option<NoticeOpen>,
    pub importance: Importance,
    pub condition: Condition,
    /// The Desk place it was asked from, where it is told.
    pub target: Option<DeskTarget>,
    pub state: PromiseState,
    /// What ended it, in words.
    pub outcome: Option<String>,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    pub next_at: DateTime<Utc>,
    pub lease_until: Option<DateTime<Utc>>,
    /// Reads in a row that failed.
    pub failures: i32,
    /// The notification that told it.
    pub notice_id: Option<Uuid>,
    /// The scheduler job that checks a `check` promise.
    pub job_id: Option<String>,
    pub ended_at: Option<DateTime<Utc>>,
}

impl Promise {
    pub fn waiting(&self) -> bool {
        self.state == PromiseState::Waiting
    }

    /// Whether `new` is the same promise: its person's, and waiting as
    /// this does ([`Self::waits_alike`]).
    pub fn same(&self, new: &NewPromise) -> bool {
        self.owner == new.owner && self.waits_alike(&new.agent_id, &new.title, &new.condition)
    }

    /// Whether a promise of `agent_id`'s under `title`, waiting for
    /// `condition`, waits as this does: for what it waits for
    /// ([`Condition::waits_as`]), or as a check under the same title,
    /// however each is worded in case and spacing.
    pub fn waits_alike(&self, agent_id: &str, title: &str, condition: &Condition) -> bool {
        let checks = matches!(
            (&self.condition, condition),
            (Condition::Check { .. }, Condition::Check { .. })
        );
        self.agent_id == agent_id
            && (self.condition.waits_as(condition)
                || (checks && folded(&self.title) == folded(title)))
    }

    /// How long it waits, in hours.
    pub fn hours(&self) -> i64 {
        (self.expires_at - self.created_at).num_hours()
    }

    /// The promise as the agent and Desk see it.
    pub fn listed(&self) -> Value {
        json!({
            "promise_id": self.id,
            "agent_id": self.agent_id,
            "title": self.title,
            "waits_on": self.condition.what(),
            "state": self.state,
            "outcome": self.outcome,
            "since": self.created_at.to_rfc3339(),
            "until": self.expires_at.to_rfc3339(),
            "ended_at": self.ended_at.map(|at| at.to_rfc3339()),
            "failed_reads": self.failures,
        })
    }
}

/// A promise to keep.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewPromise {
    pub owner: String,
    pub agent_id: String,
    pub title: String,
    pub body: String,
    pub open: Option<NoticeOpen>,
    pub importance: Importance,
    pub condition: Condition,
    pub target: Option<DeskTarget>,
    pub at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
}

impl NewPromise {
    /// It as a waiting promise.
    pub fn promise(&self) -> Promise {
        Promise {
            id: Uuid::new_v4(),
            owner: self.owner.clone(),
            agent_id: self.agent_id.clone(),
            title: self.title.clone(),
            body: self.body.clone(),
            open: self.open.clone(),
            importance: self.importance,
            condition: self.condition.clone(),
            target: self.target.clone(),
            state: PromiseState::Waiting,
            outcome: None,
            created_at: self.at,
            expires_at: self.expires_at,
            next_at: self.at,
            lease_until: None,
            failures: 0,
            notice_id: None,
            job_id: None,
            ended_at: None,
        }
    }
}

/// What making a promise came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Made {
    New(Box<Promise>),
    /// The same promise waits already.
    Exists(Box<Promise>),
    /// The agent has as many waiting for the person as it may.
    Full,
    /// Made, it would put the agent over its hourly limit: making one counts
    /// as a notification, as its ending passes the limit.
    Limited,
}

/// How a promise ends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ending {
    /// It came true, with what was found, in words, when there's more to say.
    Told(Option<String>),
    /// It can't come true, for this reason.
    Failed(String),
    /// It waited as long as it may.
    Expired,
    /// Someone called it off, so.
    Cancelled(String),
}

impl Ending {
    pub const fn state(&self) -> PromiseState {
        match self {
            Self::Told(_) => PromiseState::Told,
            Self::Failed(_) | Self::Expired => PromiseState::Failed,
            Self::Cancelled(_) => PromiseState::Cancelled,
        }
    }

    /// What ended `p`, in words.
    pub fn outcome(&self, p: &Promise) -> String {
        match self {
            Self::Told(said) => said.clone().unwrap_or_else(|| "it happened".into()),
            Self::Failed(why) => why.clone(),
            Self::Expired => format!("stopped waiting after {} hours", p.hours()),
            Self::Cancelled(by) => by.clone(),
        }
    }

    /// What `p`'s person is told of it: nothing when it was called off.
    fn notice(&self, p: &Promise) -> Option<Sending> {
        let titled = |prefix: &str, rest: &str| {
            format!("{prefix}{}{rest}", p.title)
                .chars()
                .take(TITLE_MAX)
                .collect::<String>()
        };
        let (title, body, open, importance) = match self {
            Self::Cancelled(_) => return None,
            Self::Told(said) => (
                p.title.clone(),
                [Some(p.body.as_str()), said.as_deref()]
                    .into_iter()
                    .flatten()
                    .filter(|part| !part.is_empty())
                    .collect::<Vec<_>>()
                    .join("\n"),
                p.open.clone(),
                p.importance,
            ),
            Self::Failed(why) => (
                titled("I couldn't tell you: ", ""),
                why.clone(),
                None,
                Importance::Important,
            ),
            Self::Expired => (
                titled("Stopped waiting: ", &format!(", after {} hours", p.hours())),
                format!(
                    "It hadn't happened when I stopped: I was waiting for {}.",
                    p.condition.what()
                ),
                None,
                Importance::Important,
            ),
        };
        Some(Sending {
            title,
            body: body.chars().take(super::BODY_MAX).collect(),
            open,
            importance,
            key: Some(key(p.id)),
            exempt: true,
        })
    }
}

/// The `notify` key that tells promise `id`.
pub fn key(id: Uuid) -> String {
    format!("promise:{id}")
}

/// The promise a `notify` key tells, if it names one.
pub fn keyed(key: &str) -> Option<Uuid> {
    key.trim().strip_prefix("promise:")?.trim().parse().ok()
}

/// What ending a promise came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Finished {
    /// The notification that told it, when one was sent.
    pub sent: Option<Sent>,
    /// It as it ended; `None` when something else ended it first.
    pub ended: Option<Promise>,
}

/// Ends `p` as `ending` says at `at`: tells its person first, through
/// `notify`'s send path where `p` was asked from (its key makes a second
/// telling the same notification), and only then ends it, so a promise is
/// never ended untold. An error leaves it waiting, to be told again.
pub(crate) async fn finish(
    store: &dyn NoticeStore,
    reach: Reach<'_>,
    jobs: Option<&dyn SchedulerHost>,
    p: &Promise,
    ending: Ending,
    at: DateTime<Utc>,
) -> Result<Finished> {
    let sent = match ending.notice(p) {
        Some(sending) => {
            let told = send(store, reach, &p.owner, sending, at);
            Some(match p.target.clone() {
                Some(target) => {
                    let place = DeskScope {
                        target,
                        owner: p.owner.clone(),
                        attended: false,
                        relayed: false,
                        relayed_by: None,
                    };
                    with_desk(Some(place), told).await?
                }
                None => told.await?,
            })
        }
        None => None,
    };
    let ended = ended(store, jobs, p, &ending, sent.as_ref().map(Sent::id), at).await?;
    Ok(Finished { sent, ended })
}

/// Ends `p`, whose agent is gone from the hub, as one that can't come true,
/// told first through the first of `carriers` its person has a Desk DM
/// with, else only in their ledger, so it too is never ended untold. Quiet
/// hours are read in `tz` when its person's settings name no time zone.
pub(crate) async fn finish_agentless(
    store: &dyn NoticeStore,
    carriers: &[std::sync::Arc<crate::serve::AgentService>],
    p: &Promise,
    tz: chrono_tz::Tz,
    at: DateTime<Utc>,
) -> Result<Option<Promise>> {
    let ending = Ending::Failed(agent_gone(&p.agent_id));
    let told = match ending.notice(p) {
        Some(sending) => {
            Some(send_agentless(store, carriers, &p.owner, &p.agent_id, tz, sending, at).await?)
        }
        None => None,
    };
    ended(store, None, p, &ending, told, at).await
}

/// Why a promise whose agent `agent_id` was removed ends.
pub(crate) fn agent_gone(agent_id: &str) -> String {
    format!(
        "{agent_id}, the agent that promised it, was removed from this hub, so nothing watches \
         for it any more."
    )
}

/// Ends `p` as `ending` says at `at`, told by notification `told`, and
/// settles it: it as it ended, or `None` when something else ended it first.
async fn ended(
    store: &dyn NoticeStore,
    jobs: Option<&dyn SchedulerHost>,
    p: &Promise,
    ending: &Ending,
    told: Option<Uuid>,
    at: DateTime<Utc>,
) -> Result<Option<Promise>> {
    let ended = store
        .end_promise(p.id, ending.state(), &ending.outcome(p), told, at)
        .await?;
    if let Some(ended) = &ended {
        settled(ended, jobs).await;
    }
    Ok(ended)
}

/// What follows `p`'s end: its check job goes, and its person's Desks hear.
pub(crate) async fn settled(p: &Promise, jobs: Option<&dyn SchedulerHost>) {
    if let (Some(job), Some(jobs)) = (p.job_id.as_deref(), jobs) {
        jobs.remove_job(job).await;
    }
    changed(&p.owner).await;
}

/// The promises `agent_id` waits on for `owner`, a line each, for the
/// boss's every round: those made in `made_in` when it names a Desk place,
/// else all of them, with what each promised, waits on, and since and until
/// when, in `tz`. One read, bounded by [`MAX_WAITING`].
pub(crate) async fn open_lines(
    store: &dyn NoticeStore,
    agent_id: &str,
    owner: &str,
    made_in: Option<&DeskPlace>,
    tz: chrono_tz::Tz,
) -> Result<Vec<String>> {
    let at = |t: DateTime<Utc>| t.with_timezone(&tz).format("%a %d %b %H:%M").to_string();
    let read = store
        .promises(owner, Some(agent_id), MAX_WAITING + 1)
        .await?;
    let more = made_in.is_none() && read.iter().filter(|p| p.waiting()).count() > MAX_WAITING;
    Ok(read
        .iter()
        .take(MAX_WAITING)
        .filter(|p| p.waiting())
        .filter(|p| made_in.is_none_or(|place| p.target.as_ref().map(|t| &t.place) == Some(place)))
        .map(|p| {
            format!(
                "- \"{}\" (promise_id {}): waiting for {}, since {}, until {}",
                p.title,
                p.id,
                p.condition.what(),
                at(p.created_at),
                at(p.expires_at)
            )
        })
        .chain(more.then(|| OLDER_WAIT.to_string()))
        .collect())
}

/// What ends the boss's list of open promises when more wait than it shows,
/// made before at most [`MAX_WAITING`] could.
const OLDER_WAIT: &str = "- older ones wait too: action promises lists them";

/// How long promise `p` may still be told after it expired, when it can't
/// reach the person anywhere: past it, it ends untold.
const UNREACHABLE_FOR: TimeDelta = TimeDelta::days(1);

/// Whether `p` expired long enough ago that, still unable to reach its
/// person, it ends untold.
fn unreachable(p: &Promise, at: DateTime<Utc>) -> bool {
    at >= p.expires_at + UNREACHABLE_FOR
}
