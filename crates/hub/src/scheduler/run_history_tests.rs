//! Run history on the shared store: two hubs on one database, and a hub
//! started afresh on it.

use workforce_agent::runner::CURRENT_USER_ID;
use workforce_agent::tools::Tool;
use workforce_postgres::test_support::with_test_pool;
use workforce_postgres::PostgresPool;

use super::tests::{hourly, reminder_payload, test_service};
use super::*;
use crate::scheduler_store::postgres::{build_pool, run_migrations, PostgresJobStore};
use crate::scheduler_store::{run_log_path, JobChange, JobStore, RUNS_KEPT};
use crate::scheduler_tool::SchedulerTool;

/// A hub's scheduler for the agent every hub here shares, with a workspace of
/// its own and the jobs loaded as at boot.
async fn hub(pool: &PostgresPool) -> Arc<Scheduler> {
    let sched = Arc::new(Scheduler::new(test_service().await));
    let store = PostgresJobStore::new(pool.clone(), "atlas".into())
        .with_old_run_log(run_log_path(&sched.data_dir));
    assert!(sched
        .store
        .set(Arc::new(store) as Arc<dyn JobStore>)
        .is_ok());
    sched.load_jobs().await.unwrap();
    sched.set_ready();
    sched
}

async fn with_pool<F, Fut>(test: F)
where
    F: FnOnce(PostgresPool) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    with_test_pool(build_pool, |pool| async move {
        run_migrations(&pool).await.expect("migrations");
        test(pool).await;
    })
    .await;
}

async fn add_job(sched: &Scheduler, name: &str, owner: &str) -> String {
    sched
        .add_job_owned(
            name,
            None,
            hourly(),
            reminder_payload(),
            Some(owner.into()),
            None,
        )
        .await
        .unwrap()
}

/// Make the job due in the store, and tick `sched` so it runs there.
async fn fire(sched: &Scheduler, id: &str) {
    let mut jobs = sched.jobs.write().await;
    sched.reload_from_shared_store(&mut jobs).await;
    let job = jobs.iter_mut().find(|job| job.id == id).unwrap();
    job.next_run = Some(Utc::now() - chrono::Duration::seconds(1));
    let due = job.clone();
    sched
        .persist_change(&jobs, JobChange::Fields(&due, &["next_run"]))
        .await;
    drop(jobs);
    sched.tick().await;
}

fn run(job_id: &str, output: &str) -> JobRunRecord {
    JobRunRecord {
        job_id: job_id.into(),
        job_name: "nightly".into(),
        started_at: Utc::now(),
        finished_at: Utc::now(),
        duration_ms: 7,
        success: true,
        output: output.into(),
        delivered: true,
        note: None,
    }
}

fn outputs(runs: &[JobRunRecord]) -> Vec<&str> {
    runs.iter().map(|run| run.output.as_str()).collect()
}

async fn rows(pool: &PostgresPool) -> i64 {
    let conn = pool.get().await.unwrap();
    conn.query_one("SELECT count(*) FROM job_runs", &[])
        .await
        .unwrap()
        .get(0)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_run_is_seen_by_the_other_hub_and_after_a_restart() {
    with_pool(|pool| async move {
        let (a, b) = (hub(&pool).await, hub(&pool).await);
        let id = add_job(&a, "nightly", "ann").await;
        fire(&a, &id).await;
        fire(&a, &id).await;

        let ran = a.job_run_history(&id).await.unwrap();
        assert_eq!(ran.len(), 2);
        assert!(ran[0].finished_at <= ran[1].started_at, "oldest first");
        let ran = serde_json::to_value(&ran).unwrap();
        let ids = [id.clone()];

        let restarted = hub(&pool).await;
        for other in [&b, &restarted] {
            let seen = other.job_run_history(&id).await.unwrap();
            assert_eq!(serde_json::to_value(&seen).unwrap(), ran);
            let all = other.run_history().await.unwrap();
            assert_eq!(serde_json::to_value(&all).unwrap(), ran);
            let outcomes = other.recent_outcomes(&ids, 12).await.unwrap();
            assert_eq!(outcomes[&id].considered, 2);
        }
        assert!(
            !run_log_path(&a.data_dir).exists(),
            "a shared history is not also logged on the hub that ran it"
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn each_job_keeps_its_own_latest_runs() {
    with_pool(|pool| async move {
        let (a, b) = (hub(&pool).await, hub(&pool).await);
        let quiet = add_job(&a, "quiet", "ann").await;
        let busy = add_job(&a, "busy", "ann").await;
        a.push_history(run(&quiet, "quiet")).await;
        for n in 0..RUNS_KEPT + 3 {
            a.push_history(run(&busy, &n.to_string())).await;
        }

        let kept = b.job_run_history(&busy).await.unwrap();
        assert_eq!(kept.len(), RUNS_KEPT);
        assert_eq!(outputs(&kept)[0], "3");
        assert_eq!(outputs(&kept)[RUNS_KEPT - 1], (RUNS_KEPT + 2).to_string());
        assert_eq!(rows(&pool).await, RUNS_KEPT as i64 + 1, "the rest are gone");

        let own = b.job_run_history(&quiet).await.unwrap();
        assert_eq!(outputs(&own), ["quiet"], "a busy job never pushes it out");
        assert_eq!(b.run_history().await.unwrap().len(), RUNS_KEPT);
        let ids = [quiet.clone(), busy.clone()];
        let outcomes = b.recent_outcomes(&ids, 12).await.unwrap();
        assert_eq!(
            (outcomes[&quiet].considered, outcomes[&busy].considered),
            (1, 12)
        );
    })
    .await;
}

/// A person deleted on one hub leaves none of their runs' output behind: not
/// the kept runs, not the old log on that hub, and not a run that ends on the
/// other hub afterwards.
#[tokio::test(flavor = "multi_thread")]
async fn a_forgotten_jobs_runs_go_and_a_late_one_is_not_kept() {
    with_pool(|pool| async move {
        let (a, b) = (hub(&pool).await, hub(&pool).await);
        let id = add_job(&a, "nightly", "ann").await;
        let other = add_job(&a, "other", "bob").await;
        a.push_history(run(&id, "private")).await;
        a.push_history(run(&other, "kept")).await;
        let log = run_log_path(&b.data_dir);
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        let logged = [run(&id, "private"), run(&other, "kept")]
            .map(|run| serde_json::to_string(&run).unwrap() + "\n")
            .concat();
        std::fs::write(&log, logged).unwrap();

        assert_eq!(b.forget_jobs(std::slice::from_ref(&id)).await, 1);
        a.push_history(run(&id, "late")).await;
        assert!(a.job_run_history(&id).await.unwrap().is_empty());
        assert_eq!(outputs(&a.run_history().await.unwrap()), ["kept"]);
        let left = std::fs::read_to_string(&log).unwrap();
        assert!(!left.contains("private") && left.contains("kept"), "{left}");
    })
    .await;
}

/// The run and the deletion race: whichever is first, nothing is left.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_that_ends_while_its_job_is_deleted_leaves_nothing() {
    with_pool(|pool| async move {
        let a = hub(&pool).await;
        let id = add_job(&a, "nightly", "ann").await;
        let mut conn = pool.get().await.unwrap();
        let deleting = conn.transaction().await.unwrap();
        deleting
            .execute("DELETE FROM jobs WHERE id = $1", &[&id])
            .await
            .unwrap();
        let ((), deleted) = tokio::join!(a.push_history(run(&id, "late")), deleting.commit());
        deleted.unwrap();
        assert_eq!(rows(&pool).await, 0);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn on_the_other_hub_a_member_reads_only_the_runs_of_jobs_they_may_see() {
    with_pool(|pool| async move {
        let (a, b) = (hub(&pool).await, hub(&pool).await);
        let anns = add_job(&a, "anns", "ann").await;
        let bobs = add_job(&a, "bobs", "bob").await;
        a.push_history(run(&anns, "ann's output")).await;
        a.push_history(run(&bobs, "bob's output")).await;
        b.current_jobs().await;

        let tool = SchedulerTool::new(b).with_admin_policy(crate::authz::never_admin());
        let ask = |input| CURRENT_USER_ID.scope("ann".to_string(), tool.execute(input));
        let all = ask(serde_json::json!({ "action": "history" }))
            .await
            .unwrap();
        assert_eq!(all.output["count"], 1);
        assert_eq!(all.output["runs"][0]["output"], "ann's output");
        let own = ask(serde_json::json!({ "action": "history", "job_id": anns }))
            .await
            .unwrap();
        assert_eq!(own.output["count"], 1);
        let refused = ask(serde_json::json!({ "action": "history", "job_id": bobs }))
            .await
            .unwrap();
        assert!(!refused.success);
        assert!(!refused.output.to_string().contains("bob's output"));
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn runs_are_kept_per_agent_with_their_note_and_without_nuls() {
    with_pool(|pool| async move {
        let a = hub(&pool).await;
        let id = add_job(&a, "nightly", "ann").await;
        a.push_history(JobRunRecord {
            note: Some(RAN_FRESH_BY_POLICY.into()),
            ..run(&id, "bin\0ary")
        })
        .await;

        let kept = a.job_run_history(&id).await.unwrap().remove(0);
        assert_eq!(kept.output, "binary");
        assert_eq!(kept.note.as_deref(), Some(RAN_FRESH_BY_POLICY));
        assert_eq!(
            (kept.duration_ms, kept.success, kept.delivered),
            (7, true, true)
        );

        let another = PostgresJobStore::new(pool, "borealis".into());
        assert!(another.runs(None).await.unwrap().is_empty());
        assert!(another.runs(Some(&id)).await.unwrap().is_empty());
        assert!(another.latest_runs(&[id], 12).await.unwrap().is_empty());
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_history_that_cannot_be_read_is_said_never_shown_as_no_runs() {
    with_pool(|pool| async move {
        let a = hub(&pool).await;
        let id = add_job(&a, "nightly", "ann").await;
        let conn = pool.get().await.unwrap();
        conn.batch_execute("DROP TABLE job_runs").await.unwrap();
        drop(conn);

        assert!(a.run_history().await.is_err());
        assert!(a.job_run_history(&id).await.is_err());
        let ids = [id.clone()];
        assert!(a.recent_outcomes(&ids, 12).await.is_err());
        let tool = SchedulerTool::new(a).with_admin_policy(crate::authz::never_admin());
        for input in [
            serde_json::json!({ "action": "history" }),
            serde_json::json!({ "action": "history", "job_id": id }),
        ] {
            let answer = CURRENT_USER_ID
                .scope("ann".to_string(), tool.execute(input))
                .await
                .unwrap();
            assert!(!answer.success);
            assert!(answer.error.unwrap().contains("can't be read"));
        }
    })
    .await;
}
