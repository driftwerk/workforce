//! Postgres backend for [`JobStore`]: one row per job in the `scheduler`
//! schema, per-change writes so concurrent hub instances only ever touch the
//! rows they mutated. Pool + migrations are process-wide and memoised; each
//! agent's store scopes queries by `agent_id`. Each job's latest runs are
//! rows of their own (`job_runs`), deleted with the job.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use chrono::Utc;
use eyre::{Context, Result};
use tokio::sync::{Mutex, OnceCell};
use tracing::debug;
use workforce_common::pg_text::strip_nuls_str;
use workforce_postgres::{
    MigrationRun, MigrationRunner, MigrationSet, PostgresConfig, PostgresError, PostgresPool,
};

use super::{JobChange, JobStore, RUNS_KEPT};
use crate::hub_core::schedules::{MadeUnder, RunsOwned};
use crate::scheduler::{JobRunRecord, RunsOf, ScheduledJob};

// Own directory, NOT a subdir of `migrations/`: the approvals store embeds
// that whole tree, and refinery's embed is recursive — a shared parent put
// this V001 into the approvals migration set and broke its runner.
mod embedded {
    refinery::embed_migrations!("migrations_scheduler");
}

pub const SCHEMA: &str = "scheduler";

pub fn build_pool(config: &PostgresConfig) -> Result<PostgresPool, PostgresError> {
    PostgresPool::from_config_with_session_init(config, &["SET search_path TO scheduler, public"])
}

static SCHEDULER_POOL: OnceCell<PostgresPool> = OnceCell::const_new();

/// The process-wide scheduler pool: built and migrated once, shared by every
/// agent's store. Fails closed — an unreachable Postgres is an error here,
/// never a silent file fall-back.
pub async fn shared_pool(config: &PostgresConfig) -> Result<PostgresPool> {
    SCHEDULER_POOL
        .get_or_try_init(|| async {
            let pool = build_pool(config).context("building scheduler pool")?;
            run_migrations(&pool).await?;
            Ok::<_, eyre::Report>(pool)
        })
        .await
        .cloned()
}

pub async fn run_migrations(pool: &PostgresPool) -> Result<()> {
    let set = MigrationSet::new(
        SCHEMA,
        Box::new(EmbeddedSchedulerMigrations) as Box<dyn MigrationRun>,
    );
    MigrationRunner::run(pool, &[set])
        .await
        .context("running scheduler migrations")
}

struct EmbeddedSchedulerMigrations;

#[async_trait]
impl MigrationRun for EmbeddedSchedulerMigrations {
    async fn run(&self, client: &mut tokio_postgres::Client) -> Result<(), PostgresError> {
        workforce_postgres::run_embedded(embedded::migrations::runner(), client).await?;
        Ok(())
    }
}

pub struct PostgresJobStore {
    pool: PostgresPool,
    agent_id: String,
    /// Locked while it is rewritten, so two rewrites never undo each other.
    old_run_log: Option<Mutex<PathBuf>>,
}

impl PostgresJobStore {
    pub fn new(pool: PostgresPool, agent_id: String) -> Self {
        Self {
            pool,
            agent_id,
            old_run_log: None,
        }
    }

    /// The store of the agent whose files are in `workspace`, with the run log
    /// an earlier build, or the file backend, left there. Nothing is added to
    /// that log, and as in the table, a run goes with its job: at once when it
    /// is forgotten here, and now, as the store is made, when Postgres holds
    /// no such job: it went on another instance, or was never moved there.
    pub async fn of_agent(pool: PostgresPool, agent_id: &str, workspace: &Path) -> Result<Self> {
        let mut store = Self::new(pool, agent_id.to_string());
        let log = super::run_log_path(&super::jobs_file_path(workspace));
        if log.exists() {
            let held: HashSet<String> = store.load_all().await?.into_iter().map(|j| j.id).collect();
            super::drop_jobs_from_run_log(&log, |id| !held.contains(id));
        }
        store.old_run_log = Some(Mutex::new(log));
        Ok(store)
    }

    /// Made before the change it goes with is committed, so one that fails
    /// is made again with it.
    async fn rewrite_old_run_log(
        &self,
        keep: impl FnMut(&mut JobRunRecord) -> bool + Send,
    ) -> Result<()> {
        match &self.old_run_log {
            Some(log) => super::rewrite_run_log(&log.lock().await, keep),
            None => Ok(()),
        }
    }

    async fn upsert<C: deadpool_postgres::GenericClient>(
        &self,
        client: &C,
        job: &ScheduledJob,
    ) -> Result<()> {
        let definition = serde_json::to_value(job).context("encode job")?;
        client
            .execute(
                "INSERT INTO jobs (agent_id, id, definition, created_at, updated_at)
             VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT (agent_id, id) DO UPDATE SET
                 definition = EXCLUDED.definition,
                 updated_at = EXCLUDED.updated_at",
                &[
                    &self.agent_id,
                    &job.id,
                    &definition,
                    &job.created_at,
                    &Utc::now(),
                ],
            )
            .await?;
        Ok(())
    }

    /// Write `fields` onto the stored row, and nothing when there is no row:
    /// a job a peer removed (an identity's jobs deleted, say) is never brought
    /// back by a write from a copy that predates the removal, such as the
    /// leader's bookkeeping after a run that started before it.
    /// With `while_set`, only while that boolean field of the stored row is
    /// still true.
    async fn update_fields<C: deadpool_postgres::GenericClient>(
        &self,
        client: &C,
        job: &ScheduledJob,
        fields: &[&str],
        while_set: Option<&str>,
    ) -> Result<()> {
        let definition = serde_json::to_value(job).context("encode job")?;
        let written = super::part_of(&definition, fields);
        client
            .execute(
                "UPDATE jobs SET definition = definition || $3, updated_at = $4
                 WHERE agent_id = $1 AND id = $2
                   AND ($5::text IS NULL OR definition -> $5::text = 'true'::jsonb)",
                &[&self.agent_id, &job.id, &written, &Utc::now(), &while_set],
            )
            .await?;
        Ok(())
    }
}

/// The columns [`run_of`] reads.
const RUN: &str = "job_id, job_name, started_at, finished_at, duration_ms, success, output, \
                   delivered, note, owner";

fn run_of(row: &tokio_postgres::Row) -> Result<JobRunRecord> {
    Ok(JobRunRecord {
        job_id: row.try_get("job_id")?,
        job_name: row.try_get("job_name")?,
        started_at: row.try_get("started_at")?,
        finished_at: row.try_get("finished_at")?,
        duration_ms: u64::try_from(row.try_get::<_, i64>("duration_ms")?)?,
        success: row.try_get("success")?,
        output: row.try_get("output")?,
        delivered: row.try_get("delivered")?,
        note: row.try_get("note")?,
        owner: row.try_get("owner")?,
    })
}

#[async_trait]
impl JobStore for PostgresJobStore {
    async fn load_all(&self) -> Result<Vec<ScheduledJob>> {
        let conn = self.pool.get().await?;
        let rows = conn
            .query(
                "SELECT definition FROM jobs WHERE agent_id = $1 ORDER BY created_at, id",
                &[&self.agent_id],
            )
            .await?;
        rows.into_iter()
            .map(|r| serde_json::from_value(r.get(0)).context("decode job"))
            .collect()
    }

    async fn persist(&self, all: &[ScheduledJob], change: JobChange<'_>) -> Result<()> {
        let mut conn = self.pool.get().await?;
        match change {
            JobChange::Upserted(job) => self.upsert(&conn, job).await,
            JobChange::Fields(job, fields) => self.update_fields(&conn, job, fields, None).await,
            JobChange::FieldsWhile(job, fields, flag) => {
                self.update_fields(&conn, job, fields, Some(flag)).await
            }
            JobChange::Merged { jobs, names, to } => {
                let tx = conn.transaction().await?;
                // Locked by id, as an erase locks them.
                let mut jobs: Vec<_> = jobs.iter().collect();
                jobs.sort_by(|(a, _), (b, _)| a.id.cmp(&b.id));
                for (job, fields) in jobs {
                    self.update_fields(&tx, job, fields, None).await?;
                }
                tx.execute(
                    "UPDATE job_runs SET owner = $3 WHERE agent_id = $1 AND owner = ANY($2)",
                    &[&self.agent_id, &names, &to],
                )
                .await?;
                self.rewrite_old_run_log(|run| change.keeps(run)).await?;
                tx.commit().await?;
                Ok(())
            }
            JobChange::Erased { jobs, names } => {
                let tx = conn.transaction().await?;
                // One a peer has moved on since `jobs` was read stays.
                let mut theirs = Vec::new();
                for row in tx
                    .query(
                        "SELECT definition FROM jobs WHERE agent_id = $1 AND id = ANY($2)
                         ORDER BY id FOR UPDATE",
                        &[&self.agent_id, &jobs],
                    )
                    .await?
                {
                    let job: ScheduledJob =
                        serde_json::from_value(row.try_get(0)?).context("decode job")?;
                    if job.owned_by(names) {
                        theirs.push(job.id);
                    }
                }
                tx.execute(
                    "DELETE FROM jobs WHERE agent_id = $1 AND id = ANY($2)",
                    &[&self.agent_id, &theirs],
                )
                .await?;
                tx.execute(
                    "DELETE FROM job_runs WHERE agent_id = $1 AND owner = ANY($2)",
                    &[&self.agent_id, &names],
                )
                .await?;
                let gone = JobChange::Erased {
                    jobs: &theirs,
                    names,
                };
                self.rewrite_old_run_log(|run| gone.keeps(run)).await?;
                tx.commit().await?;
                Ok(())
            }
            JobChange::Removed(ids) => {
                conn.execute(
                    "DELETE FROM jobs WHERE agent_id = $1 AND id = ANY($2)",
                    &[&self.agent_id, &ids],
                )
                .await?;
                Ok(())
            }
            JobChange::Replaced => {
                let tx = conn.transaction().await?;
                for job in all {
                    self.upsert(&tx, job).await?;
                }
                tx.commit().await?;
                Ok(())
            }
        }
    }

    fn is_shared(&self) -> bool {
        true
    }

    /// The job's row is locked against deletion while its run is kept, so a
    /// run that ends as its job is deleted on another instance is either
    /// deleted with it or never kept.
    async fn record_run(&self, run: &JobRunRecord) -> Result<()> {
        let (name, output) = (strip_nuls_str(&run.job_name), strip_nuls_str(&run.output));
        let (name, output) = (name.into_owned(), output.into_owned());
        let mut conn = self.pool.get().await?;
        let tx = conn.transaction().await?;
        let kept = tx
            .execute(
                "INSERT INTO job_runs (agent_id, job_id, job_name, started_at, finished_at,
                     duration_ms, success, output, delivered, note, owner)
                 SELECT agent_id, id, $3::text, $4::timestamptz, $5::timestamptz,
                     $6::bigint, $7::boolean, $8::text, $9::boolean, $10::text, $11::text
                 FROM jobs WHERE agent_id = $1 AND id = $2
                 FOR KEY SHARE",
                &[
                    &self.agent_id,
                    &run.job_id,
                    &name,
                    &run.started_at,
                    &run.finished_at,
                    &i64::try_from(run.duration_ms)?,
                    &run.success,
                    &output,
                    &run.delivered,
                    &run.note,
                    &run.owner,
                ],
            )
            .await?;
        if kept > 0 {
            tx.execute(
                "DELETE FROM job_runs WHERE agent_id = $1 AND job_id = $2 AND id <= (
                     SELECT id FROM job_runs WHERE agent_id = $1 AND job_id = $2
                     ORDER BY id DESC OFFSET $3 LIMIT 1)",
                &[&self.agent_id, &run.job_id, &(RUNS_KEPT as i64)],
            )
            .await?;
        } else {
            debug!(job_id = %run.job_id, "Run not kept: its job is gone");
        }
        tx.commit().await.context("keeping a job's run")
    }

    async fn runs(&self) -> Result<Vec<JobRunRecord>> {
        let conn = self.pool.get().await?;
        let rows = conn
            .query(
                &format!(
                    "SELECT {RUN} FROM job_runs WHERE agent_id = $1
                     ORDER BY id DESC LIMIT $2"
                ),
                &[&self.agent_id, &(RUNS_KEPT as i64)],
            )
            .await?;
        rows.iter().rev().map(run_of).collect()
    }

    async fn latest_runs(&self, asked: &[RunsOf], n: usize) -> Result<Vec<JobRunRecord>> {
        let jobs: Vec<&str> = asked.iter().map(|asked| asked.job_id.as_str()).collect();
        let (anyones, owners): (Vec<bool>, Vec<Option<&str>>) = asked
            .iter()
            .map(|asked| match &asked.made_under {
                MadeUnder::Anyone => (true, None),
                MadeUnder::Owner(owner) => (false, owner.as_deref()),
            })
            .unzip();
        let conn = self.pool.get().await?;
        let rows = conn
            .query(
                &format!(
                    "SELECT {RUN} FROM unnest($2::text[], $3::boolean[], $4::text[])
                         AS asked (job, anyones, made_under)
                     CROSS JOIN LATERAL (
                         SELECT id, {RUN} FROM job_runs
                         WHERE agent_id = $1 AND job_id = asked.job
                             AND (asked.anyones OR owner IS NOT DISTINCT FROM asked.made_under)
                         ORDER BY id DESC LIMIT $5) AS latest
                     ORDER BY latest.id"
                ),
                &[&self.agent_id, &jobs, &anyones, &owners, &i64::try_from(n)?],
            )
            .await?;
        rows.iter().map(run_of).collect()
    }

    async fn runs_owned(&self) -> Result<Vec<RunsOwned>> {
        let conn = self.pool.get().await?;
        let rows = conn
            .query(
                "SELECT job_id, owner, count(*) FROM job_runs
                 WHERE agent_id = $1 AND owner IS NOT NULL
                 GROUP BY job_id, owner",
                &[&self.agent_id],
            )
            .await?;
        let mut counts = super::RunCounts::new();
        for row in rows {
            let runs = usize::try_from(row.try_get::<_, i64>(2)?)?;
            counts.insert((row.try_get(0)?, row.try_get(1)?), runs);
        }
        if let Some(log) = &self.old_run_log {
            super::count_logged(&log.lock().await, &mut counts)?;
        }
        Ok(super::runs_owned(counts))
    }

    /// The kept runs went with their jobs' rows; what is left is the old log.
    async fn forget_runs(&self, jobs: &[String]) {
        if let Some(log) = &self.old_run_log {
            super::drop_jobs_from_run_log(&log.lock().await, |id| jobs.iter().any(|job| job == id));
        }
    }
}

/// Backfill one agent's `jobs.json` into Postgres. `ON CONFLICT DO NOTHING`:
/// idempotent, and never clobbers a row the live store has since updated.
/// Returns `(copied, skipped)`.
pub async fn migrate_jobs_file(
    pool: &PostgresPool,
    agent_id: &str,
    jobs_file: &std::path::Path,
) -> Result<(usize, usize)> {
    if !jobs_file.exists() {
        return Ok((0, 0));
    }
    let content = std::fs::read_to_string(jobs_file)
        .with_context(|| format!("reading {}", jobs_file.display()))?;
    let jobs: Vec<ScheduledJob> = serde_json::from_str(&content)
        .with_context(|| format!("parsing {}", jobs_file.display()))?;
    let conn = pool.get().await?;
    let mut copied = 0usize;
    for job in &jobs {
        let definition = serde_json::to_value(job).context("encode job")?;
        let affected = conn
            .execute(
                "INSERT INTO jobs (agent_id, id, definition, created_at, updated_at)
                 VALUES ($1, $2, $3, $4, $5)
                 ON CONFLICT (agent_id, id) DO NOTHING",
                &[
                    &agent_id,
                    &job.id,
                    &definition,
                    &job.created_at,
                    &Utc::now(),
                ],
            )
            .await?;
        copied += affected as usize;
    }
    Ok((copied, jobs.len() - copied))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scheduler::{JobPayload, Schedule};
    use workforce_postgres::test_support::{now_micros, with_test_pool};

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
            created_at: now_micros(),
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

    async fn with_store<F, Fut>(test: F)
    where
        F: FnOnce(PostgresJobStore, PostgresPool) -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        with_test_pool(build_pool, |pool| async move {
            run_migrations(&pool).await.expect("migrations");
            test(PostgresJobStore::new(pool.clone(), "agent-a".into()), pool).await;
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn upsert_remove_load_round_trip() {
        with_store(|store, _pool| async move {
            let a = job("a", "one");
            let mut b = job("b", "two");
            store.persist(&[], JobChange::Upserted(&a)).await.unwrap();
            store.persist(&[], JobChange::Upserted(&b)).await.unwrap();
            assert_eq!(store.load_all().await.unwrap().len(), 2);

            b.name = "two-renamed".into();
            store.persist(&[], JobChange::Upserted(&b)).await.unwrap();
            let loaded = store.load_all().await.unwrap();
            assert_eq!(
                loaded.iter().find(|j| j.id == "b").unwrap().name,
                "two-renamed"
            );

            store
                .persist(&[], JobChange::Removed(&["a".to_string()]))
                .await
                .unwrap();
            let left = store.load_all().await.unwrap();
            assert_eq!(left.len(), 1);
            assert_eq!(left[0].id, "b");
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_synced_definition_keeps_the_rows_bookkeeping_and_identities() {
        with_store(|store, _pool| async move {
            // The leader fired the 09:52 slot and advanced the row.
            let mut fired = job("wf", "workflow-schedule:pr-review:0");
            fired.next_run = Some(now_micros() + chrono::Duration::minutes(15));
            fired.last_run = Some(now_micros());
            fired.run_count = 7;
            fired.enabled = false;
            store
                .persist(&[], JobChange::Upserted(&fired))
                .await
                .unwrap();

            // A booting follower syncs from its load-time copy: still at the
            // 09:52 occurrence, and naming an identity the row no longer does.
            let mut stale = job("wf", "workflow-schedule:pr-review:0");
            stale.next_run = Some(now_micros() - chrono::Duration::seconds(20));
            stale.description = Some("refreshed".into());
            stale.run_as_identity_id = Some("identity-1".into());
            store
                .persist(&[], JobChange::Fields(&stale, &["description", "payload"]))
                .await
                .unwrap();

            let loaded = store.load_all().await.unwrap();
            let row = loaded.iter().find(|j| j.id == "wf").unwrap();
            assert_eq!(
                row.next_run, fired.next_run,
                "the fired slot stays advanced"
            );
            assert_eq!(row.last_run, fired.last_run);
            assert_eq!(row.run_count, 7);
            assert!(!row.enabled, "a refresh never re-enables");
            assert_eq!(row.description.as_deref(), Some("refreshed"));
            assert_eq!(row.run_as_identity_id, None);
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_erase_leaves_a_job_that_moved_on_since_it_was_read() {
        with_store(|store, _pool| async move {
            for (id, owner) in [("moved", "bob"), ("own", "ann")] {
                let mut owned = job(id, id);
                owned.creator_identity_id = Some(owner.into());
                store
                    .persist(&[], JobChange::Upserted(&owned))
                    .await
                    .unwrap();
            }
            let read = ["moved".to_string(), "own".to_string()];
            let erased = JobChange::Erased {
                jobs: &read,
                names: &["ann".to_string()],
            };
            store.persist(&[], erased).await.unwrap();
            let left = store.load_all().await.unwrap();
            assert!(left.len() == 1 && left[0].id == "moved", "{left:?}");
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_fields_write_never_brings_back_a_removed_job() {
        with_store(|store, _pool| async move {
            let fired = job("j", "hourly");
            store
                .persist(&[], JobChange::Upserted(&fired))
                .await
                .unwrap();
            store
                .persist(&[], JobChange::Removed(&["j".to_string()]))
                .await
                .unwrap();
            store
                .persist(&[], JobChange::Fields(&fired, &["last_run", "run_count"]))
                .await
                .unwrap();
            assert!(store.load_all().await.unwrap().is_empty());
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_fields_write_changes_those_fields_and_keeps_the_rest_of_the_row() {
        with_store(|store, _pool| async move {
            let mut fired = job("j", "hourly");
            fired.last_run = Some(now_micros());
            fired.run_count = 7;
            store
                .persist(&[], JobChange::Upserted(&fired))
                .await
                .unwrap();

            let mut stale = job("j", "renamed");
            stale.visibility = Some("global".into());
            store
                .persist(&[], JobChange::Fields(&stale, &["name"]))
                .await
                .unwrap();

            let loaded = store.load_all().await.unwrap();
            let row = loaded.iter().find(|j| j.id == "j").unwrap();
            assert_eq!(row.name, "renamed");
            assert_eq!(row.visibility, None, "a field not named is not written");
            assert_eq!((row.run_count, row.last_run), (7, fired.last_run));
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_fields_write_clears_a_suspension_hold_as_well_as_setting_it() {
        with_store(|store, _pool| async move {
            let mut held = job("j", "hourly");
            held.enabled = false;
            held.paused_by_suspension = true;
            store
                .persist(&[], JobChange::Upserted(&held))
                .await
                .unwrap();

            held.enabled = true;
            held.paused_by_suspension = false;
            store
                .persist(
                    &[],
                    JobChange::Fields(&held, &["enabled", "paused_by_suspension"]),
                )
                .await
                .unwrap();

            let row = store.load_all().await.unwrap().remove(0);
            assert!(row.enabled && !row.paused_by_suspension);
        })
        .await;
    }

    /// A release read before a person paused the job by hand elsewhere does
    /// not switch it back on: the write waits on the stored hold.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_guarded_write_lands_only_while_its_flag_is_still_set() {
        with_store(|store, _pool| async move {
            let mut held = job("j", "hourly");
            held.enabled = false;
            held.paused_by_suspension = true;
            store
                .persist(&[], JobChange::Upserted(&held))
                .await
                .unwrap();
            let mut paused_by_hand = held.clone();
            paused_by_hand.paused_by_suspension = false;
            store
                .persist(
                    &[],
                    JobChange::Fields(&paused_by_hand, &["paused_by_suspension"]),
                )
                .await
                .unwrap();

            let mut released = held.clone();
            released.enabled = true;
            released.paused_by_suspension = false;
            let fields = ["enabled", "paused_by_suspension"];
            store
                .persist(
                    &[],
                    JobChange::FieldsWhile(&released, &fields, "paused_by_suspension"),
                )
                .await
                .unwrap();
            assert!(!store.load_all().await.unwrap()[0].enabled);

            store
                .persist(&[], JobChange::Upserted(&held))
                .await
                .unwrap();
            store
                .persist(
                    &[],
                    JobChange::FieldsWhile(&released, &fields, "paused_by_suspension"),
                )
                .await
                .unwrap();
            assert!(store.load_all().await.unwrap()[0].enabled);
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn replaced_upserts_all_without_deleting_others() {
        with_store(|store, _pool| async move {
            let other = job("kept", "untouched");
            store
                .persist(&[], JobChange::Upserted(&other))
                .await
                .unwrap();
            let bulk = vec![job("x", "ex"), job("y", "why")];
            store.persist(&bulk, JobChange::Replaced).await.unwrap();
            let ids: Vec<String> = store
                .load_all()
                .await
                .unwrap()
                .into_iter()
                .map(|j| j.id)
                .collect();
            assert_eq!(ids.len(), 3, "bulk write never deletes");
            assert!(ids.contains(&"kept".to_string()));
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stores_are_scoped_per_agent() {
        with_store(|store, pool| async move {
            store
                .persist(&[], JobChange::Upserted(&job("a", "mine")))
                .await
                .unwrap();
            let theirs = PostgresJobStore::new(pool, "agent-b".into());
            assert!(theirs.load_all().await.unwrap().is_empty());
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn migrate_jobs_file_is_idempotent_and_never_clobbers() {
        with_store(|store, pool| async move {
            let tmp = tempfile::tempdir().unwrap();
            let path = tmp.path().join("jobs.json");
            let jobs = vec![job("a", "one"), job("b", "two")];
            std::fs::write(&path, serde_json::to_string(&jobs).unwrap()).unwrap();

            let (copied, skipped) = migrate_jobs_file(&pool, "agent-a", &path).await.unwrap();
            assert_eq!((copied, skipped), (2, 0));
            let (copied, skipped) = migrate_jobs_file(&pool, "agent-a", &path).await.unwrap();
            assert_eq!((copied, skipped), (0, 2), "re-run inserts nothing");

            // A live update after the backfill survives a re-run.
            let mut renamed = jobs[0].clone();
            renamed.name = "one-live".into();
            store
                .persist(&[], JobChange::Upserted(&renamed))
                .await
                .unwrap();
            migrate_jobs_file(&pool, "agent-a", &path).await.unwrap();
            let loaded = store.load_all().await.unwrap();
            assert_eq!(
                loaded.iter().find(|j| j.id == "a").unwrap().name,
                "one-live"
            );

            let missing = tmp.path().join("absent.json");
            assert_eq!(
                migrate_jobs_file(&pool, "agent-a", &missing).await.unwrap(),
                (0, 0)
            );
        })
        .await;
    }
}
