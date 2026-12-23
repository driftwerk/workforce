//! Run history on the shared store: two hubs on one database, and a hub
//! started afresh on it. What holds in files too is run on both.

use tower::ServiceExt;
use workforce_agent::runner::CURRENT_USER_ID;
use workforce_agent::tools::Tool;
use workforce_postgres::test_support::with_test_pool;
use workforce_postgres::PostgresPool;

use super::tests::{hourly, reminder_payload, run_under, test_service, turn_payload};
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

/// A run with no owner recorded, as an earlier build keeps them.
fn run(job_id: &str, output: &str) -> JobRunRecord {
    run_under(None, job_id, output)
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

        let ran = a.job_run_history(&RunsOf::every(&id)).await.unwrap();
        assert_eq!(ran.len(), 2);
        assert!(ran[0].finished_at <= ran[1].started_at, "oldest first");
        let ran = serde_json::to_value(&ran).unwrap();
        let ids = [RunsOf::every(&id)];

        let restarted = hub(&pool).await;
        for other in [&b, &restarted] {
            let seen = other.job_run_history(&RunsOf::every(&id)).await.unwrap();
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

        let kept = b.job_run_history(&RunsOf::every(&busy)).await.unwrap();
        assert_eq!(kept.len(), RUNS_KEPT);
        assert_eq!(outputs(&kept)[0], "3");
        assert_eq!(outputs(&kept)[RUNS_KEPT - 1], (RUNS_KEPT + 2).to_string());
        assert_eq!(rows(&pool).await, RUNS_KEPT as i64 + 1, "the rest are gone");

        let own = b.job_run_history(&RunsOf::every(&quiet)).await.unwrap();
        assert_eq!(outputs(&own), ["quiet"], "a busy job never pushes it out");
        assert_eq!(b.run_history().await.unwrap().len(), RUNS_KEPT);
        let ids = [&quiet, &busy].map(RunsOf::every);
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
        assert!(a
            .job_run_history(&RunsOf::every(&id))
            .await
            .unwrap()
            .is_empty());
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
        let runs = a.job_run_history(&RunsOf::every(&sweep)).await.unwrap();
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
        a.push_history(run_under(Some("ann"), &anns, "ann's output"))
            .await;
        for _ in 0..RUNS_KEPT {
            a.push_history(run_under(Some("bob"), &bobs, "bob's output"))
                .await;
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
            ..run_under(Some("ann"), &id, "bin\0ary")
        })
        .await;

        let kept = a
            .job_run_history(&RunsOf::every(&id))
            .await
            .unwrap()
            .remove(0);
        assert_eq!(kept.output, "binary");
        assert_eq!(kept.note.as_deref(), Some(RAN_FRESH_BY_POLICY));
        assert_eq!(kept.owner.as_deref(), Some("ann"));
        assert_eq!(
            (kept.duration_ms, kept.success, kept.delivered),
            (7, true, true)
        );

        let another = PostgresJobStore::new(pool, "borealis".into());
        assert!(another.runs().await.unwrap().is_empty());
        assert!(another
            .latest_runs(&[RunsOf::every(id)], 12)
            .await
            .unwrap()
            .is_empty());
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_history_that_cannot_be_read_is_said_never_shown_as_no_runs() {
    with_pool(|pool| async move {
        let a = hub(&pool).await;
        let id = add_job(&a, "nightly", "ann").await;
        fire(&a, &id).await;
        let waiting = promises::poll::seen(a.as_ref(), "ann", &id, 1)
            .await
            .unwrap();
        assert_eq!((waiting.runs, waiting.latest), (1, None), "not asked yet");
        let latest = promises::poll::seen(a.as_ref(), "ann", &id, 0)
            .await
            .unwrap()
            .latest;
        assert!(latest.is_some());
        let conn = pool.get().await.unwrap();
        conn.batch_execute("DROP TABLE job_runs").await.unwrap();
        drop(conn);

        let job = promises::poll::seen(a.as_ref(), "ann", &id, 0).await;
        assert_eq!(
            job.expect("a promise still sees its job").latest,
            None,
            "only how its run went is unknown"
        );
        assert!(a.run_history().await.is_err());
        assert!(a.job_run_history(&RunsOf::every(&id)).await.is_err());
        let (status, _) =
            crate::api::run_history_answer(a.job_run_history(&RunsOf::every(&id)).await);
        assert_eq!(status, axum::http::StatusCode::INTERNAL_SERVER_ERROR);
        let ids = [RunsOf::every(&id)];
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

/// The outputs `history` shows `person` on `sched`, newest first; with no
/// person, an administrator.
async fn shown(sched: &Arc<Scheduler>, person: Option<&str>, job_id: Option<&str>) -> Vec<String> {
    let policy = match person {
        Some(_) => crate::authz::never_admin(),
        None => crate::authz::always_admin(),
    };
    let tool = SchedulerTool::new(Arc::clone(sched)).with_admin_policy(policy);
    let answer = CURRENT_USER_ID
        .scope(
            person.unwrap_or("root").to_string(),
            tool.execute(serde_json::json!({ "action": "history", "job_id": job_id })),
        )
        .await
        .unwrap();
    assert!(answer.success, "{:?}", answer.error);
    answer.output["runs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|run| run["output"].as_str().unwrap().to_string())
        .collect()
}

fn names(name: &str) -> [String; 1] {
    [name.to_string()]
}

/// A job made on `a` passes from ann to bob on `b`: bob is shown the runs
/// made since, whether he asks for the job's or for every job's, and an
/// administrator all of them.
async fn a_new_owner_is_shown_only_what_ran_since(a: Arc<Scheduler>, b: Arc<Scheduler>) {
    let id = add_job(&a, "nightly", "ann").await;
    a.push_history(run(&id, "an earlier build's")).await;
    a.push_history(run_under(Some("ann"), &id, "ann's")).await;
    assert_eq!(shown(&a, Some("ann"), Some(&id)).await, ["ann's"]);

    let started = a.get_job(&id).await.unwrap();
    b.current_jobs().await;
    let ids = names(&id);
    let moved = b
        .reassign_jobs(Some(&ids), &names("ann"), "bob", Some("root"))
        .await
        .unwrap();
    assert_eq!(moved, ids);
    let midway = Box::pin(a.execute_job(&started)).await;
    assert_eq!(midway.owner.as_deref(), Some("ann"), "as it started");
    a.push_history(midway).await;
    a.current_jobs().await;
    for hub in [&a, &b] {
        for job in [Some(id.as_str()), None] {
            assert!(shown(hub, Some("bob"), job).await.is_empty());
            assert_eq!(shown(hub, None, job).await.len(), 3);
        }
        assert!(shown(hub, Some("ann"), None).await.is_empty());
    }

    a.push_history(run_under(Some("bob"), &id, "bob's")).await;
    let job = b.get_job(&id).await.unwrap();
    for hub in [&a, &b] {
        for job in [Some(id.as_str()), None] {
            assert_eq!(shown(hub, Some("bob"), job).await, ["bob's"]);
            let all = shown(hub, None, job).await;
            assert!(all.len() == 4 && all[0] == "bob's" && all[2] == "ann's");
        }
        for (is_admin, considered) in [(false, 1), (true, 4)] {
            let asked = [job.runs_shown(is_admin)];
            let outcomes = hub.recent_outcomes(&asked, 12).await.unwrap();
            assert_eq!(outcomes[&id].considered, considered);
        }
    }
}

/// Merged identities are one person: their runs stay theirs, on a job that
/// passed to someone else too.
async fn a_merged_person_keeps_their_runs(a: Arc<Scheduler>, b: Arc<Scheduler>) {
    let id = add_job(&a, "nightly", "ann").await;
    let other = add_job(&a, "other", "cat").await;
    a.push_history(run_under(Some("ann"), &id, "ann's")).await;
    a.push_history(run_under(Some("cat"), &other, "cat's"))
        .await;
    a.push_history(run_under(Some("ann"), &other, "ann's too"))
        .await;

    assert_eq!(
        b.reassign_jobs(None, &names("ann"), "anna", None)
            .await
            .unwrap(),
        names(&id)
    );
    a.current_jobs().await;
    for hub in [&a, &b] {
        assert_eq!(shown(hub, Some("anna"), Some(&id)).await, ["ann's"]);
        assert_eq!(shown(hub, Some("cat"), Some(&other)).await, ["cat's"]);
        let runs = hub.run_history().await.unwrap();
        let owners: Vec<_> = runs.iter().map(|run| run.owner.as_deref()).collect();
        assert_eq!(owners, [Some("anna"), Some("cat"), Some("anna")]);
    }
}

/// A job everyone may see shows them what it did for the owner it has, and
/// one nobody owns all it did.
async fn a_shared_job_shows_everyone_its_owners_runs(sched: Arc<Scheduler>) {
    let sweep = register_sweep(sched.as_ref()).await.unwrap();
    let shared = sched
        .add_job_owned(
            "shared",
            None,
            hourly(),
            turn_payload(),
            Some("ann".into()),
            Some(VISIBILITY_GLOBAL.into()),
        )
        .await
        .unwrap();
    sched.push_history(run(&sweep, "swept")).await;
    sched
        .push_history(run_under(Some("ann"), &shared, "ann's"))
        .await;
    assert_eq!(shown(&sched, Some("cat"), None).await, ["ann's", "swept"]);

    sched
        .reassign_jobs(Some(&names(&shared)), &names("ann"), "bob", Some("root"))
        .await
        .unwrap();
    assert_eq!(shown(&sched, Some("cat"), None).await, ["swept"]);
    sched
        .push_history(run_under(Some("bob"), &shared, "bob's"))
        .await;
    for person in ["ann", "bob", "cat"] {
        assert_eq!(shown(&sched, Some(person), None).await, ["bob's", "swept"]);
    }
}

/// Someone deleted leaves none of their runs, on a job that passed to someone
/// else either; that job, and the runs not known to be theirs, stay.
async fn a_deleted_persons_runs_go_from_every_job(a: Arc<Scheduler>, b: Arc<Scheduler>) {
    let own = add_job(&a, "own", "ann").await;
    let moved = add_job(&a, "moved", "ann").await;
    a.push_history(run_under(Some("ann"), &own, "ann's")).await;
    a.push_history(run(&moved, "an earlier build's")).await;
    a.push_history(run_under(Some("ann"), &moved, "ann's too"))
        .await;
    b.reassign_jobs(Some(&names(&moved)), &names("ann"), "bob", Some("root"))
        .await
        .unwrap();
    a.push_history(run_under(Some("bob"), &moved, "bob's"))
        .await;
    assert_eq!(shown(&b, None, None).await.len(), 4, "a move deletes none");

    let host: &dyn crate::hosts::SchedulerHost = &*b;
    let mut owned: Vec<_> = host
        .runs_owned()
        .await
        .unwrap()
        .into_iter()
        .map(|of| (of.job_id, of.owner, of.runs))
        .collect();
    owned.sort();
    let mut expected = [
        (own.clone(), "ann".to_string(), 1),
        (moved.clone(), "ann".to_string(), 1),
        (moved.clone(), "bob".to_string(), 1),
    ];
    expected.sort();
    assert_eq!(owned, expected);
    host.erase_person(&names("ann")).await.unwrap();
    let left = host.runs_owned().await.unwrap();
    assert!(left.len() == 1 && left[0].owner == "bob", "{left:?}");
    for hub in [&a, &b] {
        assert_eq!(
            shown(hub, None, None).await,
            ["bob's", "an earlier build's"]
        );
        let jobs = hub.current_jobs().await;
        assert!(jobs.len() == 1 && jobs[0].owner() == Some("bob"));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn runs_go_by_owner_in_postgres() {
    with_pool(|pool| async move {
        a_new_owner_is_shown_only_what_ran_since(hub(&pool).await, hub(&pool).await).await;
    })
    .await;
    with_pool(|pool| async move {
        a_merged_person_keeps_their_runs(hub(&pool).await, hub(&pool).await).await;
    })
    .await;
    with_pool(|pool| async move {
        a_shared_job_shows_everyone_its_owners_runs(hub(&pool).await).await;
    })
    .await;
    with_pool(|pool| async move {
        a_deleted_persons_runs_go_from_every_job(hub(&pool).await, hub(&pool).await).await;
    })
    .await;
}

/// What can't be stored whole is an error and changes nothing, so a merge or
/// a delete is run again rather than finished.
#[tokio::test(flavor = "multi_thread")]
async fn a_merge_or_delete_that_fails_changes_nothing_and_says_so() {
    with_pool(|pool| async move {
        let a = hub(&pool).await;
        let id = add_job(&a, "nightly", "ann").await;
        let conn = pool.get().await.unwrap();
        conn.batch_execute("DROP TABLE job_runs").await.unwrap();
        drop(conn);

        let merged = a.reassign_jobs(None, &names("ann"), "anna", None).await;
        assert!(merged.is_err());
        assert!(a.erase_person(&names("ann")).await.is_err());
        let kept = hub(&pool).await.get_job(&id).await.unwrap();
        assert_eq!(kept.owner(), Some("ann"));
    })
    .await;
}

/// In files, what fails part way is still there to be done again, whole.
#[tokio::test(flavor = "multi_thread")]
async fn a_delete_or_transfer_that_fails_in_files_is_finished_by_asking_again() {
    let sched = Scheduler::new(test_service().await);
    let jobs_file = jobs_file_path(&sched.data_dir);
    let log = run_log_path(&jobs_file);
    let erased = add_job(&sched, "erased", "ann").await;
    sched.push_history(run(&erased, "an earlier build's")).await;
    // A folder where the new copy is staged stops it being written.
    for blocked in [
        log.with_extension("jsonl.rewrite"),
        jobs_file.with_extension("json.tmp"),
    ] {
        std::fs::create_dir(&blocked).unwrap();
        assert!(sched.erase_person(&names("ann")).await.is_err());
        assert!(sched.get_job(&erased).await.is_some());
        std::fs::remove_dir(&blocked).unwrap();
    }
    sched.erase_person(&names("ann")).await.unwrap();
    assert!(sched.get_job(&erased).await.is_none());
    assert_eq!(std::fs::read_to_string(&log).unwrap(), "");

    let moved = add_job(&sched, "moved", "ann").await;
    let ids = names(&moved);
    let ann = names("ann");
    let transfer = || sched.reassign_jobs(Some(&ids), &ann, "bob", Some("root"));
    let blocked = jobs_file.with_extension("json.tmp");
    std::fs::create_dir(&blocked).unwrap();
    assert!(transfer().await.is_err());
    let job = sched.get_job(&moved).await.unwrap();
    assert_eq!(job.owner(), Some("ann"), "not moved until it is stored");
    std::fs::remove_dir(&blocked).unwrap();
    assert_eq!(transfer().await.unwrap(), ids);
    assert!(std::fs::read_to_string(&jobs_file).unwrap().contains("bob"));
}

/// A hub that syncs a workflow's schedule from the list it loaded earlier
/// doesn't give the job back to who had it then.
#[tokio::test(flavor = "multi_thread")]
async fn a_schedule_synced_from_an_older_copy_keeps_its_new_owner() {
    with_pool(|pool| async move {
        let a = hub(&pool).await;
        let id = add_job(&a, "synced", "ann").await;
        let b = hub(&pool).await;
        a.reassign_jobs(Some(&names(&id)), &names("ann"), "bob", Some("root"))
            .await
            .unwrap();
        let synced = b
            .upsert_job("synced", Some("synced"), hourly(), reminder_payload())
            .await
            .unwrap();
        assert_eq!(synced, id);
        let job = hub(&pool).await.get_job(&id).await.unwrap();
        assert_eq!(job.description.as_deref(), Some("synced"));
        assert_eq!(job.owner(), Some("bob"));
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn runs_go_by_owner_in_files() {
    let hub = || async { Arc::new(Scheduler::new(test_service().await)) };
    let a = hub().await;
    a_new_owner_is_shown_only_what_ran_since(Arc::clone(&a), a).await;
    let a = hub().await;
    let logged = |sched: &Scheduler| {
        std::fs::read_to_string(run_log_path(&jobs_file_path(&sched.data_dir))).unwrap()
    };
    a_merged_person_keeps_their_runs(Arc::clone(&a), Arc::clone(&a)).await;
    let log = logged(&a);
    assert!(
        log.contains(r#""anna""#) && !log.contains(r#""ann""#),
        "{log}"
    );
    a_shared_job_shows_everyone_its_owners_runs(hub().await).await;
    let a = hub().await;
    a_deleted_persons_runs_go_from_every_job(Arc::clone(&a), Arc::clone(&a)).await;
    let log = logged(&a);
    assert!(log.contains("bob's") && !log.contains("ann's"), "{log}");
}

/// A promise on a job that changed hands still sees that it ran, and says
/// how it went only to someone who may see that run.
#[tokio::test(flavor = "multi_thread")]
async fn a_promise_is_told_how_only_its_persons_run_went() {
    with_pool(|pool| async move {
        let a = hub(&pool).await;
        let id = add_job(&a, "nightly", "ann").await;
        fire(&a, &id).await;
        a.reassign_jobs(Some(&names(&id)), &names("ann"), "bob", Some("root"))
            .await
            .unwrap();
        for person in ["ann", "bob"] {
            let job = promises::poll::seen(a.as_ref(), person, &id, 0)
                .await
                .unwrap();
            assert_eq!((job.runs, job.latest), (1, None), "{person}");
        }
        fire(&a, &id).await;
        for (person, told) in [("ann", false), ("bob", true)] {
            let job = promises::poll::seen(a.as_ref(), person, &id, 1)
                .await
                .unwrap();
            assert_eq!((job.runs, job.latest.is_some()), (2, told), "{person}");
        }
    })
    .await;
}
