//! Keeping promises, on every replica: each pass takes the waiting
//! promises due with `FOR UPDATE SKIP LOCKED` and leases them past its
//! reads, so no two replicas read one at once. Their conditions are read
//! as their person outside that transaction, and a promise ends with an
//! update only a waiting one passes. Nothing is held in a process and
//! nothing runs on a timer per promise: a restart loses nothing, and the
//! next pass on any replica picks every one up.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, TimeDelta, Utc};
use eyre::Result;
use futures::StreamExt;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;
use workforce_agent::runner::CURRENT_USER_ID;
use workforce_skills::adapters::github::allowance::{reading, reading_or};

use super::{
    finish, finish_agentless, unreachable, Condition, Ending, Promise, PromiseState, Tracker,
};
use crate::agent_registry::AgentRegistry;
use crate::boss::store::WatchKind;
use crate::boss::watch::{ended, MAX_FAILED_READS};
use crate::desk_crew::github::{self, GithubError};
use crate::hosts::SchedulerHost;
use crate::hub_core::schedules::ScheduledJob;
use crate::notices::send::Reach;
use crate::notices::NoticeStore;
use crate::scheduler::schedule_visible_to;
use crate::serve::AgentService;

/// How long after a failed read, or a telling that reached nobody, the
/// next try is.
const BACKOFF: TimeDelta = TimeDelta::minutes(5);
/// How often each replica looks for promises due.
const PASS: Duration = Duration::from_secs(30);
/// How long a taken promise is kept from every other replica's pass.
const LEASE: TimeDelta = TimeDelta::minutes(3);
/// The longest one condition's reads may take: well inside [`LEASE`].
const READ_FOR: Duration = Duration::from_secs(60);
/// Promises taken, and looked at at once, at a time.
const BATCH: usize = 8;

/// Why a condition couldn't be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unread {
    /// The person's connection to it isn't there.
    NotConnected,
    /// Refused for its rate limit: not before this, when it says.
    RateLimited(Option<Duration>),
    Other(String),
}

/// Why GitHub couldn't be read, as a promise's reads say it.
fn unread(e: GithubError) -> Unread {
    match e {
        GithubError::NotConnected => Unread::NotConnected,
        GithubError::RateLimited { retry_after, .. } => Unread::RateLimited(retry_after),
        e @ (GithubError::NotFound | GithubError::Other(_)) => Unread::Other(e.to_string()),
    }
}

/// A read on GitHub.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GithubRead<'a> {
    Pull {
        repo: &'a str,
        number: u64,
    },
    Run {
        repo: &'a str,
        run_id: u64,
    },
    /// A branch's latest workflow runs.
    Runs {
        repo: &'a str,
        branch: &'a str,
    },
}

/// A scheduler job, as a promise on it reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JobSeen {
    /// How many runs it has finished.
    pub runs: u64,
    pub enabled: bool,
    /// When its latest run in the history finished, and whether it
    /// succeeded; `None` too when that wasn't asked, can't be read or isn't
    /// theirs to know.
    pub latest: Option<(DateTime<Utc>, bool)>,
}

/// Where conditions are read, as their person, through their agent.
#[async_trait]
pub trait Readers: Send + Sync {
    /// GitHub's answer to `read`, as the adapter gives it, unfenced.
    async fn github(
        &self,
        service: &AgentService,
        owner: &str,
        read: GithubRead<'_>,
    ) -> Result<Value, Unread>;
    /// The name of the state ticket `id` is in.
    async fn ticket(
        &self,
        service: &AgentService,
        owner: &str,
        tracker: Tracker,
        id: &str,
    ) -> Result<String, Unread>;
    /// Job `job_id` of `service`'s, as every replica sees it; `None` when
    /// it is gone. How its latest run went is read only once it has finished
    /// more than `after` runs, and only where `owner` may see it.
    async fn job(
        &self,
        service: &AgentService,
        owner: &str,
        job_id: &str,
        after: u64,
    ) -> Result<Option<JobSeen>, Unread>;
}

/// The readers of this hub: GitHub with the person's own key, as the
/// boss's watches read it; a ticket through the agent's own Linear or Jira
/// tool, run as the person; a job from the shared scheduler store.
pub struct AsPerson;

#[async_trait]
impl Readers for AsPerson {
    async fn github(
        &self,
        service: &AgentService,
        owner: &str,
        read: GithubRead<'_>,
    ) -> Result<Value, Unread> {
        let (name, input) = match read {
            GithubRead::Pull { repo, number } => {
                (github::PR, json!({ "repo": repo, "number": number }))
            }
            GithubRead::Run { repo, run_id } => {
                (github::CI, json!({ "repo": repo, "run_id": run_id }))
            }
            GithubRead::Runs { repo, branch } => {
                (github::CI, json!({ "repo": repo, "branch": branch }))
            }
        };
        let fetch = github::fetch(
            service.vault.clone(),
            service.global_vault.clone(),
            &service.config,
            &service.tools,
            name,
            &input,
        );
        CURRENT_USER_ID
            .scope(owner.to_string(), reading_or(github::PROMISES, fetch))
            .await
            .map_err(unread)
    }

    async fn ticket(
        &self,
        service: &AgentService,
        owner: &str,
        tracker: Tracker,
        id: &str,
    ) -> Result<String, Unread> {
        let (tool, input) = match tracker {
            Tracker::Linear => ("linear.issue_get", json!({ "identifier": id })),
            Tracker::Jira => ("jira.get_issue", json!({ "issue_key": id })),
        };
        let tool = service.tools.get(tool).ok_or(Unread::NotConnected)?;
        let got = CURRENT_USER_ID
            .scope(owner.to_string(), tool.execute(input))
            .await
            .map_err(|e| Unread::Other(format!("{e:#}")))?;
        if !got.success {
            return Err(match got.rate_limited {
                Some(limited) => {
                    Unread::RateLimited(limited.retry_after_secs.map(Duration::from_secs))
                }
                None => Unread::Other(got.error.unwrap_or_else(|| "it failed".into())),
            });
        }
        let state = match tracker {
            Tracker::Linear => &got.output["issue"]["state"]["name"],
            Tracker::Jira => &got.output["status"],
        };
        state
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| Unread::Other(format!("{} said no state for {id}", tracker.name())))
    }

    async fn job(
        &self,
        service: &AgentService,
        owner: &str,
        job_id: &str,
        after: u64,
    ) -> Result<Option<JobSeen>, Unread> {
        let jobs = service
            .scheduler
            .as_ref()
            .ok_or_else(|| Unread::Other("this agent has no scheduler".into()))?;
        Ok(seen(jobs.as_ref(), owner, job_id, after).await)
    }
}

/// The job `job_id` as `jobs` has it now; `None` when it is gone. How its
/// latest run went is read only once it has finished more than `after` runs,
/// and only where `person` may see it. Whether they are an administrator
/// isn't known here, so one is told no more than anyone else would be.
pub(crate) async fn seen(
    jobs: &dyn SchedulerHost,
    person: &str,
    job_id: &str,
    after: u64,
) -> Option<JobSeen> {
    let job = jobs
        .current_jobs()
        .await
        .into_iter()
        .find(|j| j.id == job_id)?;
    let latest = if job.run_count > after && schedule_visible_to(&job, Some(person), false) {
        latest_run(jobs, &job).await
    } else {
        None
    };
    Some(JobSeen {
        runs: job.run_count,
        enabled: job.enabled,
        latest,
    })
}

/// When the latest run of `job` under its owner finished, and whether it
/// succeeded. "Its run finished" is still true without it, so a history that
/// can't be read ends no promise.
async fn latest_run(jobs: &dyn SchedulerHost, job: &ScheduledJob) -> Option<(DateTime<Utc>, bool)> {
    match jobs.latest_runs(&[job.runs_shown(false)], 1).await {
        Ok(runs) => runs.last().map(|run| (run.finished_at, run.success)),
        Err(e) => {
            let error = format!("{e:#}");
            tracing::warn!(target: "notices", job_id = %job.id, error, "a job's latest run couldn't be read");
            None
        }
    }
}

/// What a look at a promise decided.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Step {
    End(Ending),
    /// Look again at `at`, with `failures` reads in a row failed.
    Again {
        failures: i32,
        at: DateTime<Utc>,
    },
}

/// What the reads of `p`'s condition found at `now`: an end, or not yet.
async fn read(
    readers: &dyn Readers,
    service: &AgentService,
    p: &Promise,
    now: DateTime<Utc>,
) -> Result<Option<Ending>, Unread> {
    let owner = p.owner.as_str();
    match &p.condition {
        Condition::Prs { repo, numbers } => {
            let mut open = false;
            for &number in numbers {
                let got = readers
                    .github(service, owner, GithubRead::Pull { repo, number })
                    .await?;
                match ended(WatchKind::Pr, true, None, &github::shaped(github::PR, &got)) {
                    Some(end) if !end.well => {
                        return Ok(Some(Ending::Failed(format!(
                            "PR #{number} in {repo} was closed without merging."
                        ))))
                    }
                    Some(_) => {}
                    None => open = true,
                }
            }
            Ok((!open).then(|| {
                let listed: Vec<String> = numbers.iter().map(|n| format!("#{n}")).collect();
                Ending::Told(Some(format!("Merged in {repo}: {}.", listed.join(", "))))
            }))
        }
        Condition::Ci {
            repo,
            run_id: Some(run_id),
            ..
        } => {
            let got = readers
                .github(
                    service,
                    owner,
                    GithubRead::Run {
                        repo,
                        run_id: *run_id,
                    },
                )
                .await?;
            let run_id = i64::try_from(*run_id).ok();
            Ok(ended(
                WatchKind::Run,
                false,
                run_id,
                &github::shaped(github::CI, &got),
            )
            .map(|end| {
                Ending::Told(Some(format!(
                    "CI run {} in {repo}: {}.",
                    run_id.unwrap_or_default(),
                    end.said
                )))
            }))
        }
        Condition::Ci {
            repo,
            branch: Some(branch),
            ..
        } => {
            let got = readers
                .github(service, owner, GithubRead::Runs { repo, branch })
                .await?;
            Ok(finished_runs(&got, p.created_at)
                .map(|said| Ending::Told(Some(format!("CI on {branch} in {repo}: {said}.")))))
        }
        Condition::Ci { .. } => Ok(Some(Ending::Failed(
            "it names neither a CI run nor a branch.".into(),
        ))),
        Condition::Ticket { tracker, id, state } => {
            let now = readers.ticket(service, owner, *tracker, id).await?;
            Ok(now
                .trim()
                .eq_ignore_ascii_case(state)
                .then(|| Ending::Told(Some(format!("{id} is {} now.", now.trim())))))
        }
        Condition::Job { job_id, runs } => {
            Ok(match readers.job(service, owner, job_id, *runs).await? {
                None => Some(Ending::Failed(format!(
                    "job {job_id} no longer exists, so it won't run again."
                ))),
                Some(seen) if seen.runs > *runs => Some(Ending::Told(Some(
                    match seen
                        .latest
                        .filter(|(finished, _)| *finished >= p.created_at)
                        .map(|(_, succeeded)| succeeded)
                    {
                        Some(true) => "Its run finished and succeeded.",
                        Some(false) => "Its run finished and failed.",
                        None => "Its run finished.",
                    }
                    .into(),
                ))),
                Some(seen) if !seen.enabled => Some(Ending::Failed(format!(
                    "job {job_id} was switched off before it ran again."
                ))),
                Some(_) => None,
            })
        }
        Condition::Check { .. } => {
            let Some(job_id) = p.job_id.as_deref() else {
                return Ok((now >= p.created_at + p.condition.every()).then(|| {
                    Ending::Failed("its check was never set up, so nothing checks it.".into())
                }));
            };
            let ends_soon = now + p.condition.every() >= p.expires_at;
            Ok(match readers.job(service, owner, job_id, u64::MAX).await? {
                None => Some(Ending::Failed(
                    "the job that checked it was removed, so nothing checks it any more.".into(),
                )),
                Some(seen) if !seen.enabled && !ends_soon => Some(Ending::Failed(
                    "the job that checked it was switched off, so nothing checks it any more."
                        .into(),
                )),
                Some(_) => None,
            })
        }
    }
}

/// How long after the newest run on a branch another run counts as of the
/// same push: a push starts each of its workflows at once.
const SAME_PUSH: TimeDelta = TimeDelta::minutes(5);

/// What the runs of a branch's newest push say, once every one of them
/// completed after `since`, from the adapter's list of the branch's runs
/// (`got`, newest first): green when all succeeded, else which didn't.
/// Runs that finished before `since` are an earlier push's.
pub(super) fn finished_runs(got: &Value, since: DateTime<Utc>) -> Option<String> {
    let at = |run: &Value, field: &str| {
        run[field]
            .as_str()
            .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
            .map(|t| t.with_timezone(&Utc))
    };
    let runs = got["runs"].as_array()?;
    let newest = runs.iter().filter_map(|r| at(r, "created_at")).max()?;
    let push: Vec<&Value> = runs
        .iter()
        .filter(|r| at(r, "created_at").is_some_and(|t| t > newest - SAME_PUSH))
        .collect();
    let done = push
        .iter()
        .all(|r| r["status"].as_str() == Some("completed"));
    let after = push
        .iter()
        .filter_map(|r| at(r, "updated_at"))
        .max()
        .is_some_and(|t| t >= since);
    (done && after).then(|| {
        let failed: Vec<String> = push
            .iter()
            .filter(|r| r["conclusion"].as_str() != Some("success"))
            .map(|r| {
                format!(
                    "{} {}",
                    r["name"].as_str().unwrap_or("a workflow"),
                    r["conclusion"].as_str().unwrap_or("?")
                )
            })
            .collect();
        match failed.is_empty() {
            true => "green".into(),
            false => format!("red ({})", failed.join(", ")),
        }
    })
}

/// What `p`'s reads (`found`) decide at `now`.
fn judged(p: &Promise, now: DateTime<Utc>, found: Result<Option<Ending>, Unread>) -> Step {
    let again = |failures, at: DateTime<Utc>| Step::Again {
        failures,
        at: at.min(p.expires_at),
    };
    match found {
        Ok(Some(ending)) => Step::End(ending),
        Ok(None) => again(0, now + p.condition.every()),
        Err(Unread::NotConnected) => Step::End(Ending::Failed(format!(
            "{} isn't connected for you here, so I can't check it. Connect it and ask me again.",
            source(&p.condition)
        ))),
        Err(Unread::RateLimited(after)) => again(
            p.failures,
            now + after
                .and_then(|d| TimeDelta::from_std(d).ok())
                .unwrap_or(BACKOFF)
                .max(p.condition.every()),
        ),
        Err(Unread::Other(e)) if p.failures + 1 >= MAX_FAILED_READS => {
            Step::End(Ending::Failed(format!(
                "I couldn't read it {MAX_FAILED_READS} times in a row, so I stopped waiting: {}",
                workforce_desk::crew::one_line(&e, 300)
            )))
        }
        Err(Unread::Other(_)) => again(p.failures + 1, now + BACKOFF),
    }
}

/// Where `condition` is read.
const fn source(condition: &Condition) -> &'static str {
    match condition {
        Condition::Ticket { tracker, .. } => tracker.name(),
        Condition::Job { .. } | Condition::Check { .. } => "The scheduler",
        Condition::Prs { .. } | Condition::Ci { .. } => "GitHub",
    }
}

/// Keeps every replica's promises: reads their conditions and tells them.
pub struct Poller {
    store: Arc<dyn NoticeStore>,
    agents: Arc<AgentRegistry>,
    readers: Arc<dyn Readers>,
}

impl Poller {
    /// The poller of this hub, reading as its agents' people.
    pub fn of_hub(store: Arc<dyn NoticeStore>, agents: Arc<AgentRegistry>) -> Self {
        Self::new(store, agents, Arc::new(AsPerson))
    }

    pub fn new(
        store: Arc<dyn NoticeStore>,
        agents: Arc<AgentRegistry>,
        readers: Arc<dyn Readers>,
    ) -> Self {
        Self {
            store,
            agents,
            readers,
        }
    }

    /// Looks for promises due every 30 seconds until `cancel`.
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
                    tracing::warn!(target: "notices", error = %format!("{e:#}"), "promises couldn't be polled");
                }
            }
        });
    }

    /// Looks at every promise due, a batch at a time; how many.
    pub async fn pass(&self) -> Result<usize> {
        let mut looked = 0;
        loop {
            let taken = self.store.take_due(Utc::now(), LEASE, BATCH).await?;
            let n = taken.len();
            futures::stream::iter(taken)
                .for_each_concurrent(BATCH, |p| async move {
                    let id = p.id;
                    if let Err(e) = self.look_at(p).await {
                        tracing::warn!(target: "notices", error = %format!("{e:#}"), promise = %id, "a promise couldn't be looked at");
                    }
                })
                .await;
            looked += n;
            if n < BATCH {
                return Ok(looked);
            }
        }
    }

    async fn look_at(&self, p: Promise) -> Result<()> {
        let now = Utc::now();
        let Some(service) = self.agents.get(&p.agent_id) else {
            return self.agentless(&p, now).await;
        };
        let step = match now >= p.expires_at {
            true => Step::End(Ending::Expired),
            false => {
                let reader = github::since(github::PROMISES, p.created_at);
                let looked = reading(reader, read(self.readers.as_ref(), &service, &p, now));
                let found = tokio::time::timeout(READ_FOR, looked)
                    .await
                    .unwrap_or_else(|_| Err(Unread::Other("it didn't answer in time".into())));
                if let Err(e) = &found {
                    tracing::info!(target: "notices", promise = %p.id, error = ?e, "a promise's read failed");
                }
                judged(&p, now, found)
            }
        };
        match step {
            Step::Again { failures, at } => self.store.again(p.id, failures, at).await,
            Step::End(ending) => {
                let reach = Reach {
                    service: &service,
                    voice: None,
                };
                let told = finish(
                    self.store.as_ref(),
                    reach,
                    service.scheduler.as_deref(),
                    &p,
                    ending,
                    now,
                )
                .await;
                match told {
                    Ok(_) => Ok(()),
                    Err(e) if unreachable(&p, now) => {
                        tracing::warn!(target: "notices", promise = %p.id, error = %format!("{e:#}"), "a promise's person couldn't be reached since it expired; it ends untold");
                        self.end_untold(&p, &format!("it couldn't reach you: {e:#}"), now)
                            .await
                    }
                    Err(e) => {
                        tracing::warn!(target: "notices", promise = %p.id, error = %format!("{e:#}"), "a promise couldn't be told; it waits to be told again");
                        self.store.again(p.id, p.failures, now + BACKOFF).await
                    }
                }
            }
        }
    }

    /// `p`, whose agent isn't on this hub: looked at again, a few times, as
    /// one replica may not have loaded it yet, then ended, its person told
    /// once that it was through another agent, the hub's default first.
    async fn agentless(&self, p: &Promise, now: DateTime<Utc>) -> Result<()> {
        match p.failures + 1 >= MAX_FAILED_READS {
            true => {
                let tz = self
                    .agents
                    .host()
                    .map_or(chrono_tz::UTC, |host| host.config.user_timezone());
                let default = self.agents.default_id();
                let mut carriers = self.agents.all_services();
                carriers.sort_by_cached_key(|service| {
                    let id = service.agent_id.as_str();
                    (id != default, id.to_string())
                });
                finish_agentless(self.store.as_ref(), &carriers, p, tz, now)
                    .await
                    .map(drop)
            }
            false => self.store.again(p.id, p.failures + 1, now + BACKOFF).await,
        }
    }

    async fn end_untold(&self, p: &Promise, why: &str, now: DateTime<Utc>) -> Result<()> {
        if let Some(ended) = self
            .store
            .end_promise(p.id, PromiseState::Failed, why, None, now)
            .await?
        {
            let jobs = self
                .agents
                .get(&p.agent_id)
                .and_then(|service| service.scheduler.clone());
            super::settled(&ended, jobs.as_deref()).await;
        }
        Ok(())
    }
}
