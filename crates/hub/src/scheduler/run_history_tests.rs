//! Run history on the shared store: two hubs on one database, and a hub
//! started afresh on it.

use tower::ServiceExt;
use workforce_agent::runner::CURRENT_USER_ID;
use workforce_agent::tools::Tool;
use workforce_postgres::test_support::with_test_pool;
use workforce_postgres::PostgresPool;

use super::tests::{hourly, reminder_payload, test_service};
use super::*;
use crate::monitor::wire::register_sweep;
use crate::notices::promises;
use crate::scheduler_store::postgres::{build_pool, run_migrations, PostgresJobStore};
use crate::scheduler_store::{jobs_file_path, run_log_path, JobChange, JobStore, RUNS_KEPT};
use crate::scheduler_tool::SchedulerTool;

/// A hub's scheduler for the agent every hub here shares, with a workspace of
/// its own and the jobs loaded as at boot.
async fn hub(pool: &PostgresPool) -> Arc<Scheduler> {
    let sched = Arc::new(Scheduler::new(test_service().await));
    let store = PostgresJobStore::of_agent(pool.clone(), "atlas", &sched.data_dir)
        .await
        .unwrap();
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

/// What the admin API of the hub `sched` is on answers an administrator.
async fn over_http(sched: &Arc<Scheduler>, path: &str) -> serde_json::Value {
    let config = workforce_common::settings::WorkforceConfig::default();
    let mut state = crate::state::HubState::for_tests(config);
    state.scheduler = Some(Arc::clone(sched));
    let administrator = crate::gateway::CallerContext {
        is_admin: true,
        ..Default::default()
    };
    let request = axum::http::Request::get(path)
        .extension(administrator)
        .body(axum::body::Body::empty())
        .unwrap();
    let answer = crate::api::router(Arc::new(state))
        .oneshot(request)
        .await
        .unwrap();
    assert_eq!(answer.status(), axum::http::StatusCode::OK, "{path}");
    let body = axum::body::to_bytes(answer.into_body(), usize::MAX)
        .await
        .unwrap();
    serde_json::from_slice(&body).unwrap()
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
            other.current_jobs().await;
            for path in [
                format!("/scheduler/{id}/history"),
                "/scheduler/history".into(),
            ] {
                let answer = over_http(other, &path).await;
                assert_eq!(answer["history"].as_array().unwrap().len(), 2, "{path}");
            }
        }
        assert!(
            !run_log_path(&jobs_file_path(&a.data_dir)).exists(),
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
        let log = run_log_path(&jobs_file_path(&b.data_dir));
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

/// The log an earlier build left keeps no run of a job that is gone, such as
/// one forgotten on the other hub while this one was down.
#[tokio::test(flavor = "multi_thread")]
async fn an_old_run_log_drops_the_runs_of_gone_jobs_at_boot() {
    with_pool(|pool| async move {
        let a = hub(&pool).await;
        let id = add_job(&a, "nightly", "ann").await;
        let tmp = tempfile::tempdir().unwrap();
        let log = run_log_path(&jobs_file_path(tmp.path()));
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        let logged = [run(&id, "kept"), run("gone", "private")]
            .map(|run| serde_json::to_string(&run).unwrap() + "\n")
            .concat();
        std::fs::write(&log, logged).unwrap();

        PostgresJobStore::of_agent(pool.clone(), "atlas", tmp.path())
            .await
            .unwrap();
        let left = std::fs::read_to_string(&log).unwrap();
        assert!(!left.contains("private") && left.contains("kept"), "{left}");

        PostgresJobStore::of_agent(pool, "borealis", tmp.path())
            .await
            .unwrap();
        let left = std::fs::read_to_string(&log).unwrap();
        assert!(left.is_empty(), "every job of the agent's is gone: {left}");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_job_removed_on_the_other_hub_takes_its_runs_with_it() {
    with_pool(|pool| async move {
        let a = hub(&pool).await;
        let id = add_job(&a, "nightly", "ann").await;
        a.push_history(run(&id, "done")).await;
        assert_eq!(rows(&pool).await, 1);
        let b = hub(&pool).await;
        assert!(b.remove_job(&id).await);
        assert_eq!(rows(&pool).await, 0);
    })
    .await;
}

/// A run that ends while its job is being deleted waits for the deletion, and
/// is then not kept, which is no failure.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_that_ends_while_its_job_is_deleted_waits_and_is_not_kept() {
    with_pool(|pool| async move {
        let a = hub(&pool).await;
        let id = add_job(&a, "nightly", "ann").await;
        let mut conn = pool.get().await.unwrap();
        let deleting = conn.transaction().await.unwrap();
        deleting
            .execute("DELETE FROM jobs WHERE id = $1", &[&id])
            .await
            .unwrap();
        let store = PostgresJobStore::new(pool.clone(), "atlas".into());
        let late = run(&id, "late");
        let keeping = tokio::spawn(async move { store.record_run(&late).await });

        let watcher = pool.get().await.unwrap();
        let waits = async {
            loop {
                let waiting: i64 = watcher
                    .query_one(
                        "SELECT count(*) FROM pg_stat_activity
                         WHERE datname = current_database() AND wait_event_type = 'Lock'",
                        &[],
                    )
                    .await
                    .unwrap()
                    .get(0);
                if waiting > 0 {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(10), waits)
            .await
            .expect("the run waits for the deletion");
        deleting.commit().await.unwrap();
        keeping.await.unwrap().expect("not kept, and no failure");
        assert_eq!(rows(&pool).await, 0);
    })
    .await;
}

/// A hub that boots registers the monitor sweep over the one already there,
/// so its history outlives the restart; extra ones go, and one that failed
/// until it was switched off is replaced by one that runs.
#[tokio::test(flavor = "multi_thread")]
async fn a_restart_keeps_the_monitor_sweep_and_its_runs() {
    with_pool(|pool| async move {
        let a = hub(&pool).await;
        let sweep = register_sweep(a.as_ref()).await.unwrap();
        a.push_history(run(&sweep, "swept")).await;
        a.add_job("monitor-sweep", hourly(), JobPayload::MonitorSweep)
            .await
            .unwrap();

        let restarted = hub(&pool).await;
        assert_eq!(register_sweep(restarted.as_ref()).await.unwrap(), sweep);
        assert_eq!(restarted.current_jobs().await.len(), 1);
        let runs = a.job_run_history(&sweep).await.unwrap();
        assert_eq!(outputs(&runs), ["swept"]);

        let anns = restarted
            .add_job_owned(
                "monitor-sweep",
                None,
                hourly(),
                reminder_payload(),
                Some("ann".into()),
                None,
            )
            .await
            .unwrap();
        restarted.disable_with_notice(&sweep, "it failed").await;
        let revived = register_sweep(restarted.as_ref()).await.unwrap();
        assert!(revived != sweep && revived != anns, "never a person's job");
        let jobs = restarted.current_jobs().await;
        assert!(jobs.len() == 1 && jobs[0].enabled, "{jobs:?}");
        assert!(matches!(jobs[0].payload, JobPayload::MonitorSweep));
        assert_eq!(jobs[0].creator_identity_id, None);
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
        for _ in 0..RUNS_KEPT {
            a.push_history(run(&bobs, "bob's output")).await;
        }
        b.current_jobs().await;

        let tool = SchedulerTool::new(b).with_admin_policy(crate::authz::never_admin());
        let ask = |input| CURRENT_USER_ID.scope("ann".to_string(), tool.execute(input));
        let all = ask(serde_json::json!({ "action": "history" }))
            .await
            .unwrap();
        assert_eq!(all.output["count"], 1, "nor is ann's crowded out");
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
        fire(&a, &id).await;
        let waiting = promises::poll::seen(a.as_ref(), &id, 1).await.unwrap();
        assert_eq!((waiting.runs, waiting.latest), (1, None), "not asked yet");
        let latest = promises::poll::seen(a.as_ref(), &id, 0)
            .await
            .unwrap()
            .latest;
        assert!(latest.is_some());
        let conn = pool.get().await.unwrap();
        conn.batch_execute("DROP TABLE job_runs").await.unwrap();
        drop(conn);

        let job = promises::poll::seen(a.as_ref(), &id, 0).await;
        assert_eq!(
            job.expect("a promise still sees its job").latest,
            None,
            "only how its run went is unknown"
        );
        assert!(a.run_history().await.is_err());
        assert!(a.job_run_history(&id).await.is_err());
        let (status, _) = crate::api::run_history_answer(a.job_run_history(&id).await);
        assert_eq!(status, axum::http::StatusCode::INTERNAL_SERVER_ERROR);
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
