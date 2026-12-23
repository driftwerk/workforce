//! Persistence backend for the scheduler's job list and its run history.
//!
//! The file backend keeps today's per-agent `{workspace}/scheduler/jobs.json`
//! (whole-list atomic rewrite). The Postgres backend stores one row per job
//! and applies only the change each mutation actually made — so two hub
//! instances editing different jobs can never clobber each other, which the
//! whole-file model cannot avoid. Backend selection is `[scheduler_store]
//! backend = "file" (default) | "postgres"` — explicit opt-in, because the
//! Postgres path needs a `migrate-scheduler` backfill first.
//!
//! Run history lives where the jobs do: the file backend holds this
//! process's latest runs in memory (and appends each to
//! `{workspace}/scheduler/run-history.jsonl`), the Postgres backend keeps
//! each job's latest runs in a table every instance reads.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use eyre::{bail, Context, Result};
use tracing::warn;
use workforce_common::settings::WorkforceConfig;

use crate::hub_core::schedules::RunsOwned;
use crate::scheduler::{JobRunRecord, RunsOf, ScheduledJob};

/// The latest runs kept: of all an agent's jobs in the file backend's
/// memory, of each job in Postgres; and the most [`JobStore::runs`] answers.
pub const RUNS_KEPT: usize = 100;

#[cfg(feature = "postgres")]
pub mod postgres;

/// What a persist call actually changed. The file backend rewrites the full
/// list whatever it is, and the runs it changes; the Postgres backend applies
/// exactly this change.
pub enum JobChange<'a> {
    Upserted(&'a ScheduledJob),
    /// Only the named top-level fields of the job changed. A shared store
    /// writes those and keeps the rest of the row, so a write made from a
    /// snapshot a peer has since moved on from (an edit on a follower, the
    /// leader's bookkeeping after a long run) cannot take the peer's change
    /// back.
    Fields(&'a ScheduledJob, &'a [&'static str]),
    /// As [`Self::Fields`], written only while the stored row's flag (the
    /// last element) is still true: a suspension's hold must not switch off
    /// a job a peer switched off since, nor its release switch on one a
    /// person paused since.
    FieldsWhile(&'a ScheduledJob, &'a [&'static str], &'static str),
    /// Someone goes by the identity `to` now, and by none of `names`: the
    /// named fields of the jobs that named them, and the owner of every run
    /// that was theirs, all or nothing in a shared store. A run going when it
    /// happens, or queued behind one that is, is kept under the old name.
    Merged {
        jobs: &'a [(ScheduledJob, Vec<&'static str>)],
        names: &'a [String],
        to: &'a str,
    },
    Removed(&'a [String]),
    /// Someone who went by `names` is being deleted: `jobs`, which are theirs,
    /// go with their runs, and so does every run they owned of a job that has
    /// passed to someone else. All or nothing in a shared store.
    Erased {
        jobs: &'a [String],
        names: &'a [String],
    },
    /// A bulk rewrite (load-time caps backfill): every job in the list is
    /// upserted; nothing is deleted.
    Replaced,
}

impl JobChange<'_> {
    /// Whether it changes runs already kept, beyond those of a job that goes.
    fn rewrites_runs(&self) -> bool {
        matches!(self, Self::Merged { .. } | Self::Erased { .. })
    }

    /// Whether `run` is still kept after it, renaming its owner when it does.
    pub(crate) fn keeps(&self, run: &mut JobRunRecord) -> bool {
        let owned_by = |names: &[String]| {
            run.owner
                .as_ref()
                .is_some_and(|owner| names.contains(owner))
        };
        match self {
            Self::Merged { names, to, .. } => {
                if owned_by(names) {
                    run.owner = Some((*to).to_string());
                }
                true
            }
            Self::Erased { jobs, names } => !jobs.contains(&run.job_id) && !owned_by(names),
            _ => true,
        }
    }
}

#[async_trait]
pub trait JobStore: Send + Sync {
    async fn load_all(&self) -> Result<Vec<ScheduledJob>>;
    async fn persist(&self, all: &[ScheduledJob], change: JobChange<'_>) -> Result<()>;
    /// Whether other hub instances can write this store too — when true the
    /// scheduler periodically refreshes its in-memory list from it.
    fn is_shared(&self) -> bool;
    /// Keep `run`, dropping the oldest past [`RUNS_KEPT`]. A shared store
    /// keeps nothing for a job it no longer holds.
    async fn record_run(&self, run: &JobRunRecord) -> Result<()>;
    /// The latest [`RUNS_KEPT`] runs across all the agent's jobs, oldest first.
    async fn runs(&self) -> Result<Vec<JobRunRecord>>;
    /// The latest `n` of the runs each of `asked` names, oldest first.
    async fn latest_runs(&self, asked: &[RunsOf], n: usize) -> Result<Vec<JobRunRecord>>;
    /// How many kept runs each owner had of each job; those with no recorded
    /// owner are left out.
    async fn runs_owned(&self) -> Result<Vec<RunsOwned>>;
    /// Drop every run of `jobs`, which are being forgotten: a run's output is
    /// its person's.
    async fn forget_runs(&self, jobs: &[String]);
}

/// Today's behaviour: the whole job list as pretty JSON, written to a temp
/// file and renamed into place. Its runs are this process's own.
pub struct FileJobStore {
    path: PathBuf,
    /// Also held while the run log is written, so a rewrite of it loses no
    /// run appended meanwhile.
    runs: tokio::sync::Mutex<VecDeque<JobRunRecord>>,
}

impl FileJobStore {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            runs: tokio::sync::Mutex::default(),
        }
    }

    fn run_log(&self) -> PathBuf {
        run_log_path(&self.path)
    }
}

/// Where the file backend logs an agent's runs: beside its `jobs_file`.
pub fn run_log_path(jobs_file: &Path) -> PathBuf {
    jobs_file.with_file_name("run-history.jsonl")
}

/// On a line of its own, even after one that was cut short, so a run that
/// was logged whole can always be read back.
fn append_to_run_log(path: &Path, run: &JobRunRecord) -> Result<()> {
    use std::io::{Read, Seek, SeekFrom, Write};
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    let line = serde_json::to_string(run).context("encoding a run")?;
    std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .open(path)
        .and_then(|mut file| {
            let mut last = [b'\n'];
            if file.seek(SeekFrom::End(0))? > 0 {
                file.seek(SeekFrom::End(-1))?;
                file.read_exact(&mut last)?;
            }
            let break_first = if last == *b"\n" { "" } else { "\n" };
            writeln!(file, "{break_first}{line}")
        })
        .with_context(|| format!("appending to {}", path.display()))
}

/// The run log at `path`; `None` when there is none.
fn read_run_log(path: &Path) -> Result<Option<Vec<u8>>> {
    match std::fs::read(path) {
        Ok(raw) => Ok(Some(raw)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

/// How many runs there are, by job and owner.
type RunCounts = BTreeMap<(String, String), usize>;

/// Add the runs in the log at `path` that say whose they were to `counts`.
fn count_logged(path: &Path, counts: &mut RunCounts) -> Result<()> {
    let raw = read_run_log(path)?.unwrap_or_default();
    for line in raw.split(|byte| *byte == b'\n') {
        if let Ok(JobRunRecord {
            job_id,
            owner: Some(owner),
            ..
        }) = serde_json::from_slice(line)
        {
            *counts.entry((job_id, owner)).or_default() += 1;
        }
    }
    Ok(())
}

fn runs_owned(counts: RunCounts) -> Vec<RunsOwned> {
    counts
        .into_iter()
        .map(|((job_id, owner), runs)| RunsOwned {
            job_id,
            owner,
            runs,
        })
        .collect()
}

/// Rewrite the run log at `path` with only the runs `keep` admits, each as
/// `keep` leaves its owner; a line that is no run is kept.
fn rewrite_run_log(path: &Path, mut keep: impl FnMut(&mut JobRunRecord) -> bool) -> Result<()> {
    let Some(raw) = read_run_log(path)? else {
        return Ok(());
    };
    let mut kept = Vec::with_capacity(raw.len());
    for line in raw.split_inclusive(|byte| *byte == b'\n') {
        let Ok(mut run) = serde_json::from_slice::<JobRunRecord>(line) else {
            kept.extend_from_slice(line);
            continue;
        };
        let owner = run.owner.clone();
        if !keep(&mut run) {
            continue;
        }
        if run.owner == owner {
            kept.extend_from_slice(line);
        } else {
            serde_json::to_writer(&mut kept, &run).context("encoding a run")?;
            kept.push(b'\n');
        }
    }
    if kept == raw {
        return Ok(());
    }
    let staged = path.with_extension("jsonl.rewrite");
    workforce_common::private_fs::private_file_options()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&staged)
        .and_then(|mut file| std::io::Write::write_all(&mut file, &kept))
        .and_then(|()| std::fs::rename(&staged, path))
        .with_context(|| format!("rewriting {}", path.display()))
}

/// Take the runs of the `gone` jobs out of the run log at `path`; a failure
/// is only warned of.
fn drop_jobs_from_run_log(path: &Path, gone: impl Fn(&str) -> bool) {
    if let Err(e) = rewrite_run_log(path, |run| !gone(&run.job_id)) {
        warn!(error = %format!("{e:#}"), "Rewriting scheduler run history failed");
    }
}

#[async_trait]
impl JobStore for FileJobStore {
    async fn load_all(&self) -> Result<Vec<ScheduledJob>> {
        if !self.path.exists() {
            return Ok(Vec::new());
        }
        let content = std::fs::read_to_string(&self.path)
            .with_context(|| format!("reading {}", self.path.display()))?;
        serde_json::from_str(&content).with_context(|| format!("parsing {}", self.path.display()))
    }

    /// The runs a change takes are rewritten in the log first and in memory
    /// last, so one that fails between leaves the jobs as they were and can
    /// be made again whole.
    async fn persist(&self, all: &[ScheduledJob], change: JobChange<'_>) -> Result<()> {
        let mut runs = self.runs.lock().await;
        if change.rewrites_runs() {
            rewrite_run_log(&self.run_log(), |run| change.keeps(run))?;
        }
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        let json = serde_json::to_string_pretty(all).context("serializing jobs")?;
        let tmp = self.path.with_extension("json.tmp");
        std::fs::write(&tmp, json)
            .and_then(|()| std::fs::rename(&tmp, &self.path))
            .with_context(|| format!("writing {}", self.path.display()))?;
        runs.retain_mut(|run| change.keeps(run));
        Ok(())
    }

    fn is_shared(&self) -> bool {
        false
    }

    async fn record_run(&self, run: &JobRunRecord) -> Result<()> {
        let mut runs = self.runs.lock().await;
        runs.push_back(run.clone());
        let excess = runs.len().saturating_sub(RUNS_KEPT);
        runs.drain(..excess);
        if let Err(e) = append_to_run_log(&self.run_log(), run) {
            warn!(job_id = %run.job_id, error = %format!("{e:#}"), "Logging a scheduled job's run failed");
        }
        Ok(())
    }

    async fn runs(&self) -> Result<Vec<JobRunRecord>> {
        Ok(self.runs.lock().await.iter().cloned().collect())
    }

    async fn latest_runs(&self, asked: &[RunsOf], n: usize) -> Result<Vec<JobRunRecord>> {
        Ok(latest_of_each(self.runs.lock().await.iter(), asked, n))
    }

    /// Counted in the log, which also holds what is no longer in memory.
    async fn runs_owned(&self) -> Result<Vec<RunsOwned>> {
        let _writing = self.runs.lock().await;
        let mut counts = RunCounts::new();
        count_logged(&self.run_log(), &mut counts)?;
        Ok(runs_owned(counts))
    }

    async fn forget_runs(&self, jobs: &[String]) {
        let mut runs = self.runs.lock().await;
        runs.retain(|run| !jobs.contains(&run.job_id));
        drop_jobs_from_run_log(&self.run_log(), |id| jobs.iter().any(|job| job == id));
    }
}

/// The latest `n` of `runs`, given oldest first, that each of `asked` names.
pub(crate) fn latest_of_each<'a>(
    runs: impl DoubleEndedIterator<Item = &'a JobRunRecord>,
    asked: &[RunsOf],
    n: usize,
) -> Vec<JobRunRecord> {
    let mut taken: HashMap<&str, usize> = HashMap::new();
    let mut latest: Vec<JobRunRecord> = runs
        .rev()
        .filter(|run| asked.iter().any(|asked| asked.admits(run)))
        .filter(|run| {
            let of_its_job = taken.entry(run.job_id.as_str()).or_default();
            *of_its_job += 1;
            *of_its_job <= n
        })
        .cloned()
        .collect();
    latest.reverse();
    latest
}

/// The part of an encoded job a [`JobChange`] writes over an existing row:
/// its `fields`.
pub(crate) fn part_of(definition: &serde_json::Value, fields: &[&str]) -> serde_json::Value {
    definition
        .as_object()
        .map(|object| {
            object
                .iter()
                .filter(|(key, _)| fields.contains(&key.as_str()))
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect::<serde_json::Map<_, _>>()
        })
        .unwrap_or_default()
        .into()
}

/// Select and build the backend for one agent's scheduler. Fails closed: an
/// unknown backend or an unreachable Postgres is an error, never a silent
/// fall-back to the file.
pub async fn build_job_store(
    config: &WorkforceConfig,
    workspace: &Path,
    agent_id: &str,
) -> Result<Arc<dyn JobStore>> {
    match config.scheduler_store.backend.as_str() {
        "" | "file" => Ok(Arc::new(FileJobStore::new(jobs_file_path(workspace)))),
        "postgres" => build_postgres_job_store(config, workspace, agent_id).await,
        other => {
            bail!("unknown [scheduler_store] backend `{other}` — expected \"file\" or \"postgres\"")
        }
    }
}

/// The file backend's location — also the source the `migrate-scheduler`
/// backfill reads.
pub fn jobs_file_path(workspace: &Path) -> PathBuf {
    workspace.join("scheduler").join("jobs.json")
}

#[cfg(feature = "postgres")]
async fn build_postgres_job_store(
    config: &WorkforceConfig,
    workspace: &Path,
    agent_id: &str,
) -> Result<Arc<dyn JobStore>> {
    let pg = config
        .postgres
        .as_ref()
        .filter(|p| p.enabled)
        .ok_or_else(|| {
            eyre::eyre!(
                "[scheduler_store] backend = \"postgres\" requires [postgres] enabled = true"
            )
        })?;
    let pool = postgres::shared_pool(pg).await?;
    let store = postgres::PostgresJobStore::of_agent(pool, agent_id, workspace).await?;
    Ok(Arc::new(store))
}

#[cfg(not(feature = "postgres"))]
async fn build_postgres_job_store(
    _config: &WorkforceConfig,
    _workspace: &Path,
    _agent_id: &str,
) -> Result<Arc<dyn JobStore>> {
    bail!("[scheduler_store] backend = \"postgres\" but this build lacks the `postgres` feature")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hub_core::schedules::MadeUnder;
    use crate::scheduler::{JobPayload, Schedule};

    fn job(id: &str, name: &str) -> ScheduledJob {
        ScheduledJob {
            id: id.to_string(),
            name: name.to_string(),
            description: None,
            schedule: Schedule::Every {
                every_secs: 3600,
                anchor: None,
            },
            payload: JobPayload::SystemEvent {
                text: "test".to_string(),
                channel_id: None,
                thread_id: None,
                user_id: None,
            },
            enabled: true,
            created_at: chrono::Utc::now(),
            last_run: None,
            next_run: None,
            run_count: 0,
            is_reminder: false,
            delivery_failures: 0,
            creator_identity_id: None,
            run_as_identity_id: None,
            bill_to_identity_id: None,
            visibility: None,
            max_runs: None,
            budget_usd: None,
            expires_at: None,
            deliver_to: None,
            edited_by: None,
            paused_by_suspension: false,
            paused_by_plan: false,
            plan_resumed_at: None,
            plan_hourly_limit: None,
            alarm: Default::default(),
            reminder: None,
        }
    }

    #[tokio::test]
    async fn file_store_round_trips_and_handles_missing_file() {
        let tmp = tempfile::tempdir().unwrap();
        let store = FileJobStore::new(jobs_file_path(tmp.path()));
        assert!(store.load_all().await.unwrap().is_empty());

        let jobs = vec![job("a", "one"), job("b", "two")];
        store.persist(&jobs, JobChange::Replaced).await.unwrap();
        let loaded = store.load_all().await.unwrap();
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0].id, "a");
        assert_eq!(loaded[1].name, "two");
    }

    #[tokio::test]
    async fn file_store_fails_closed_on_corrupt_file() {
        let tmp = tempfile::tempdir().unwrap();
        let path = jobs_file_path(tmp.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "{ not json").unwrap();
        assert!(FileJobStore::new(path).load_all().await.is_err());
    }

    fn run(job_id: &str, output: &str) -> JobRunRecord {
        let now = chrono::Utc::now();
        JobRunRecord {
            job_id: job_id.into(),
            job_name: job_id.into(),
            started_at: now,
            finished_at: now,
            duration_ms: 1,
            success: true,
            output: output.into(),
            delivered: true,
            note: None,
            owner: None,
        }
    }

    fn outputs(runs: Vec<JobRunRecord>) -> Vec<String> {
        runs.into_iter().map(|run| run.output).collect()
    }

    /// The file backend's runs are this process's latest, across all jobs;
    /// every one is logged beside the jobs, and none is read back.
    #[tokio::test]
    async fn file_store_holds_its_latest_runs_and_logs_each() {
        let tmp = tempfile::tempdir().unwrap();
        let store = FileJobStore::new(jobs_file_path(tmp.path()));
        store.record_run(&run("quiet", "first")).await.unwrap();
        for n in 0..RUNS_KEPT {
            store
                .record_run(&run("busy", &n.to_string()))
                .await
                .unwrap();
        }
        assert_eq!(store.runs().await.unwrap().len(), RUNS_KEPT);
        let jobs = ["busy", "quiet"].map(RunsOf::every);
        assert_eq!(
            outputs(store.latest_runs(&jobs, 2).await.unwrap()),
            ["98", "99"]
        );

        let logged = std::fs::read_to_string(run_log_path(&jobs_file_path(tmp.path()))).unwrap();
        assert_eq!(logged.lines().count(), RUNS_KEPT + 1);
        let restarted = FileJobStore::new(jobs_file_path(tmp.path()));
        assert!(restarted.runs().await.unwrap().is_empty());
    }

    /// A line cut short in the middle of a character is kept as it is, and
    /// stops neither a count nor a rewrite.
    #[tokio::test]
    async fn a_damaged_line_in_the_run_log_stops_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let store = FileJobStore::new(jobs_file_path(tmp.path()));
        let anns = JobRunRecord {
            owner: Some("ann".into()),
            ..run("a", "ann's")
        };
        store.record_run(&anns).await.unwrap();
        let log = run_log_path(&jobs_file_path(tmp.path()));
        let mut raw = std::fs::read(&log).unwrap();
        raw.extend_from_slice(b"{\"output\":\"\xe2\x82");
        std::fs::write(&log, raw).unwrap();
        store.record_run(&anns).await.unwrap();
        assert_eq!(store.runs_owned().await.unwrap()[0].runs, 2);

        let names = ["ann".to_string()];
        let erased = JobChange::Erased {
            jobs: &[],
            names: &names,
        };
        store.persist(&[], erased).await.unwrap();
        assert_eq!(std::fs::read(&log).unwrap(), b"{\"output\":\"\xe2\x82\n");
    }

    #[test]
    fn the_latest_of_each_job_are_its_own_and_oldest_first() {
        let runs = [run("a", "1"), run("b", "2"), run("a", "3"), run("a", "4")];
        let asked = ["a", "b", "none"].map(RunsOf::every);
        assert_eq!(
            outputs(latest_of_each(runs.iter(), &asked, 2)),
            ["2", "3", "4"]
        );
        assert_eq!(outputs(latest_of_each(runs.iter(), &asked[1..], 2)), ["2"]);

        let under = |owner: Option<&str>| RunsOf {
            job_id: "a".into(),
            made_under: MadeUnder::Owner(owner.map(str::to_string)),
        };
        let mut runs = runs;
        runs[0].owner = Some("ann".into());
        runs[2].owner = Some("bob".into());
        let read = |owner| outputs(latest_of_each(runs.iter(), &[under(owner)], 1));
        assert_eq!(read(Some("ann")), ["1"], "later ones never crowd it out");
        assert_eq!(read(Some("bob")), ["3"]);
        assert_eq!(read(None), ["4"]);
        assert!(read(Some("cat")).is_empty());
    }

    #[tokio::test]
    async fn unknown_backend_fails_closed() {
        let mut config = WorkforceConfig::default();
        config.scheduler_store.backend = "mystery".into();
        let tmp = tempfile::tempdir().unwrap();
        assert!(build_job_store(&config, tmp.path(), "a").await.is_err());
    }
}
