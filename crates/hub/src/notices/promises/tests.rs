use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use chrono::{SubsecRound, TimeDelta, Utc};
use serde_json::{json, Value};
use workforce_agent::tools::ToolResult;
use workforce_common::channels::desk::{DeliveryKind, DeskNotification, DeskPlace, DESK_CHANNEL};
use workforce_core::desk::Importance;

use super::poll::{GithubRead, JobSeen, Poller, Readers, Unread};
use super::*;
use crate::agent_registry::AgentRegistry;
use crate::boss::BossStore as _;
use crate::notices::{Filter, Held, Limits, MemoryNotices, NewNotice, NoticePrefs};
use crate::serve::testing::plain_service;
use crate::serve::AgentService;

const OWNER: &str = "ann";

/// Limits no test's promises reach.
const ROOMY: Limits = Limits {
    per_hour: crate::notices::MAX_PER_HOUR,
    important_per_hour: crate::notices::MAX_IMPORTANT_PER_HOUR,
};

/// Runs `test` on a memory store, and on a Postgres one when it has one.
async fn each_store<F, Fut>(test: F)
where
    F: Fn(Arc<dyn NoticeStore>) -> Fut,
    Fut: Future<Output = ()>,
{
    test(Arc::new(MemoryNotices::default())).await;
    #[cfg(feature = "postgres")]
    workforce_postgres::test_support::with_test_pool(
        crate::notices::postgres::PostgresNotices::build_pool,
        |pool| async move {
            test(Arc::new(
                crate::notices::postgres::PostgresNotices::with_pool(pool)
                    .await
                    .unwrap(),
            ))
            .await;
        },
    )
    .await;
}

fn prs(numbers: &[u64]) -> Condition {
    Condition::Prs {
        repo: "acme/web".into(),
        numbers: numbers.to_vec(),
    }
}

fn new(agent: &str, title: &str, condition: Condition) -> NewPromise {
    let at = Utc::now();
    NewPromise {
        owner: OWNER.into(),
        agent_id: agent.into(),
        title: title.into(),
        body: "on main".into(),
        open: None,
        importance: Importance::Normal,
        condition,
        target: None,
        at,
        expires_at: at + TimeDelta::hours(DEFAULT_HOURS),
    }
}

fn made(m: Made) -> Promise {
    match m {
        Made::New(p) => *p,
        other => panic!("not made: {other:?}"),
    }
}

#[test]
fn conditions_are_checked_and_kept_in_one_form() {
    assert_eq!(
        Condition::Prs {
            repo: "Acme/Web".into(),
            numbers: vec![415, 412, 412],
        }
        .normalised(),
        Ok(Condition::Prs {
            repo: "acme/web".into(),
            numbers: vec![412, 415],
        })
    );
    for refused in [
        prs(&[]),
        prs(&(1..=21).collect::<Vec<_>>()),
        prs(&[0, 3]),
        Condition::Prs {
            repo: "web".into(),
            numbers: vec![1],
        },
        Condition::Ci {
            repo: "acme/web".into(),
            run_id: Some(7),
            branch: Some("main".into()),
        },
        Condition::Ci {
            repo: "acme/web".into(),
            run_id: None,
            branch: Some("  ".into()),
        },
        Condition::Ticket {
            tracker: Tracker::Linear,
            id: " ".into(),
            state: "Done".into(),
        },
        Condition::Check {
            prompt: "is it deployed?".into(),
            every_minutes: 1,
        },
    ] {
        assert!(refused.clone().normalised().is_err(), "{refused:?}");
    }
    let when: Condition =
        serde_json::from_value(json!({ "check": { "prompt": "is it up?" } })).unwrap();
    assert_eq!(
        when,
        Condition::Check {
            prompt: "is it up?".into(),
            every_minutes: DEFAULT_EVERY_MINUTES,
        }
    );
    assert_eq!(keyed(&key(uuid::Uuid::nil())), Some(uuid::Uuid::nil()));
    assert_eq!(keyed("prs-merged:412"), None);
}

#[tokio::test]
async fn a_promise_made_twice_is_one_and_only_its_person_cancels_it() {
    each_store(|store| async move {
        let first = made(
            store
                .make(&new("sage", "All merged", prs(&[412, 413])), 3, ROOMY)
                .await
                .unwrap(),
        );
        assert!(first.waiting());
        assert_eq!(
            store
                .make(&new("sage", "All merged", prs(&[412, 413])), 3, ROOMY)
                .await
                .unwrap(),
            Made::Exists(Box::new(first.clone()))
        );
        let other = made(
            store
                .make(&new("sage", "Just one", prs(&[412])), 3, ROOMY)
                .await
                .unwrap(),
        );
        made(
            store
                .make(&new("scout", "All merged", prs(&[412, 413])), 3, ROOMY)
                .await
                .unwrap(),
        );
        made(
            store
                .make(&new("sage", "Third", prs(&[9])), 3, ROOMY)
                .await
                .unwrap(),
        );
        assert_eq!(
            store
                .make(&new("sage", "Fourth", prs(&[10])), 3, ROOMY)
                .await
                .unwrap(),
            Made::Full
        );

        assert_eq!(
            store
                .cancel_promise("bob", None, first.id, "no", Utc::now())
                .await
                .unwrap(),
            None,
            "never another person's"
        );
        assert_eq!(
            store
                .cancel_promise(OWNER, Some("scout"), first.id, "no", Utc::now())
                .await
                .unwrap(),
            None,
            "never another agent's"
        );
        let cancelled = store
            .cancel_promise(OWNER, Some("sage"), first.id, "called off", Utc::now())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (cancelled.state, cancelled.outcome.as_deref()),
            (PromiseState::Cancelled, Some("called off"))
        );
        assert_eq!(
            store
                .cancel_promise(OWNER, None, first.id, "again", Utc::now())
                .await
                .unwrap(),
            None
        );

        let listed: Vec<Uuid> = store
            .promises(OWNER, Some("sage"), 10)
            .await
            .unwrap()
            .iter()
            .map(|p| p.id)
            .collect();
        assert_eq!(listed.len(), 3);
        assert_eq!(listed.last(), Some(&first.id), "the ended come last");
        assert!(listed.contains(&other.id));
        assert_eq!(store.promises(OWNER, None, 10).await.unwrap().len(), 4);
        assert!(store.promises("bob", None, 10).await.unwrap().is_empty());
        assert!(store.promise("bob", first.id).await.unwrap().is_none());
        assert_ne!(
            made(
                store
                    .make(&new("sage", "All merged", prs(&[412, 413])), 3, ROOMY)
                    .await
                    .unwrap()
            )
            .id,
            first.id,
            "an ended promise made again waits anew"
        );
    })
    .await;
}

#[tokio::test]
async fn a_promise_waiting_for_what_one_waits_for_already_is_that_one() {
    each_store(|store| async move {
        let check = |prompt: &str, every_minutes| Condition::Check {
            prompt: prompt.into(),
            every_minutes,
        };
        let make = |title: &str, condition| {
            let store = Arc::clone(&store);
            let new = new("sage", title, condition);
            async move { store.make(&new, MAX_WAITING, ROOMY).await.unwrap() }
        };
        let merged = made(make("All merged", prs(&[412, 413])).await);
        assert_eq!(
            make("Both PRs are in", prs(&[412, 413])).await,
            Made::Exists(Box::new(merged)),
            "the same pull requests, whatever it is called"
        );
        let live = made(make("v2 is live", check("Is v2 live on prod?", 15)).await);
        assert_eq!(
            make("Deploy done", check("is v2   live on PROD?", 10)).await,
            Made::Exists(Box::new(live)),
            "the same check, asked again however often, in any case and spacing"
        );
        made(
            make(
                "v2 is live",
                check("Has the v2 deploy reached staging?", 15),
            )
            .await,
        );
        made(make("v3 is live", check("Is v3 live on prod?", 15)).await);
        made(make("One merged", prs(&[412])).await);
        assert_eq!(
            store.promises(OWNER, Some("sage"), 10).await.unwrap().len(),
            5,
            "a check asking something else is its own, whatever it is called"
        );
    })
    .await;
}

#[tokio::test]
async fn making_a_promise_counts_toward_the_hourly_limit_and_its_ending_passes_it() {
    each_store(|store| async move {
        let limits = Limits {
            per_hour: 2,
            important_per_hour: 1,
        };
        let important = NewPromise {
            importance: Importance::Important,
            ..new("sage", "Shipped", prs(&[1]))
        };
        let first = made(store.make(&important, MAX_WAITING, limits).await.unwrap());
        assert_eq!(
            store
                .make(
                    &NewPromise {
                        title: "Shipped too".into(),
                        condition: prs(&[4]),
                        ..important.clone()
                    },
                    MAX_WAITING,
                    limits
                )
                .await
                .unwrap(),
            Made::Limited,
            "an important one counts as important"
        );
        assert_eq!(
            store.make(&important, MAX_WAITING, limits).await.unwrap(),
            Made::Exists(Box::new(first.clone())),
            "a retry is never refused"
        );
        made(
            store
                .make(&new("sage", "Merged", prs(&[2])), MAX_WAITING, limits)
                .await
                .unwrap(),
        );
        assert_eq!(
            store
                .make(&new("sage", "Third", prs(&[3])), MAX_WAITING, limits)
                .await
                .unwrap(),
            Made::Limited
        );
        made(
            store
                .make(&new("scout", "Theirs", prs(&[3])), MAX_WAITING, limits)
                .await
                .unwrap(),
        );
        let notice = |key: &str, exempt| NewNotice {
            owner: OWNER.into(),
            agent_id: "sage".into(),
            key: key.into(),
            holds: crate::notices::NAMED_KEY_HOLDS,
            title: "Merged".into(),
            body: String::new(),
            open: None,
            item: None,
            importance: Importance::Normal,
            held: None,
            exempt,
            at: Utc::now(),
        };
        let taken = |admitted| match admitted {
            crate::notices::Admitted::Taken(n) => n,
            other => panic!("not taken: {other:?}"),
        };
        assert_eq!(
            taken(
                store
                    .admit(&notice("key:after", false), limits)
                    .await
                    .unwrap()
            )
            .held,
            Some(Held::Limited),
            "the promises made spent the hour"
        );
        let ending = taken(
            store
                .admit(&notice(&format!("key:{}", key(first.id)), true), limits)
                .await
                .unwrap(),
        );
        assert_eq!(ending.held, None, "a promise's own ending still pops up");
        store
            .end_promise(
                first.id,
                PromiseState::Told,
                "shipped",
                Some(ending.id),
                Utc::now(),
            )
            .await
            .unwrap();
        let roomier = Limits {
            per_hour: 3,
            ..limits
        };
        assert_eq!(
            taken(
                store
                    .admit(&notice("key:once", false), roomier)
                    .await
                    .unwrap()
            )
            .held,
            None,
            "a promise and its ending count once"
        );
    })
    .await;
}

#[tokio::test]
async fn a_due_promise_is_taken_once_until_let_go_and_ends_once() {
    each_store(|store| async move {
        let p = made(
            store
                .make(&new("sage", "All merged", prs(&[412])), 5, ROOMY)
                .await
                .unwrap(),
        );
        let now = (Utc::now() + TimeDelta::seconds(1)).trunc_subsecs(6);
        let taken = store.take_due(now, TimeDelta::minutes(3), 8).await.unwrap();
        assert_eq!(taken.iter().map(|t| t.id).collect::<Vec<_>>(), [p.id]);
        assert!(store
            .take_due(now, TimeDelta::minutes(3), 8)
            .await
            .unwrap()
            .is_empty());
        store.again(p.id, 2, now).await.unwrap();
        let [again] = store
            .take_due(now, TimeDelta::minutes(3), 8)
            .await
            .unwrap()
            .try_into()
            .unwrap();
        assert_eq!(again.failures, 2);
        let notice = Uuid::new_v4();
        let ended = store
            .end_promise(p.id, PromiseState::Told, "merged", Some(notice), now)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (ended.state, ended.notice_id, ended.ended_at),
            (PromiseState::Told, Some(notice), Some(now))
        );
        assert_eq!(
            store
                .end_promise(p.id, PromiseState::Failed, "late", None, now)
                .await
                .unwrap(),
            None,
            "one taker ends it"
        );
        assert!(store
            .take_due(now + TimeDelta::hours(1), TimeDelta::minutes(3), 8)
            .await
            .unwrap()
            .is_empty());
    })
    .await;
}

#[tokio::test]
async fn a_merge_moves_promises_without_doubling_one_and_ended_ones_are_pruned() {
    each_store(|store| async move {
        let mine = |owner: &str, title: &str, number: u64| NewPromise {
            owner: owner.into(),
            ..new("sage", title, prs(&[number]))
        };
        made(store.make(&mine("old", "Both", 1), 5, ROOMY).await.unwrap());
        made(
            store
                .make(&mine("old", "Only old", 2), 5, ROOMY)
                .await
                .unwrap(),
        );
        let kept = made(store.make(&mine("new", "Both", 1), 5, ROOMY).await.unwrap());
        assert_eq!(store.held("old").await.unwrap(), 2);
        store.reassign("old", "new").await.unwrap();
        let theirs = store.promises("new", None, 10).await.unwrap();
        assert_eq!(theirs.len(), 2);
        assert!(theirs.iter().any(|p| p.id == kept.id));
        assert_eq!(store.held("old").await.unwrap(), 0);

        let ended = theirs.iter().find(|p| p.id != kept.id).unwrap();
        let long_ago = Utc::now() - crate::notices::KEPT - TimeDelta::hours(1);
        store
            .end_promise(ended.id, PromiseState::Told, "merged", None, long_ago)
            .await
            .unwrap()
            .unwrap();
        store.prune(Utc::now()).await.unwrap();
        assert_eq!(
            store
                .promises("new", None, 10)
                .await
                .unwrap()
                .iter()
                .map(|p| p.id)
                .collect::<Vec<_>>(),
            [kept.id],
            "a waiting promise is never pruned"
        );
        store.forget("new").await.unwrap();
        assert!(store.promises("new", None, 10).await.unwrap().is_empty());
    })
    .await;
}

#[tokio::test]
async fn a_merge_folds_a_check_asking_the_same_into_the_one_waiting_and_names_its_job() {
    each_store(|store| async move {
        let asking = |owner: &str, title: &str, prompt: &str| {
            let store = Arc::clone(&store);
            let new = NewPromise {
                owner: owner.into(),
                ..new(
                    "sage",
                    title,
                    Condition::Check {
                        prompt: prompt.into(),
                        every_minutes: 15,
                    },
                )
            };
            async move { made(store.make(&new, 5, ROOMY).await.unwrap()) }
        };
        let doubled = asking("old", "v2 is live", "Is v2 live on prod?").await;
        store.checked_by(doubled.id, "job-v2").await.unwrap();
        let other = asking("old", "Deploy check", "Is v3 live on prod?").await;
        store.checked_by(other.id, "job-v3").await.unwrap();
        let kept = asking("new", "V2 shipped", "is v2  live on prod?").await;
        let theirs = asking("new", "Deploy check", "Is v4 live on prod?").await;
        assert_eq!(
            store.reassign("old", "new").await.unwrap(),
            ["job-v2"],
            "the folded promise's check job is named, to be removed"
        );
        let mut ids = store
            .promises("new", None, 10)
            .await
            .unwrap()
            .iter()
            .map(|p| p.id)
            .collect::<Vec<_>>();
        ids.sort();
        let mut want = vec![kept.id, other.id, theirs.id];
        want.sort();
        assert_eq!(
            ids, want,
            "a check asking something else moves, whatever it is called"
        );
        assert_eq!(store.held("old").await.unwrap(), 0);
    })
    .await;
}

/// Readers that answer as the test says.
#[derive(Default)]
struct Fake {
    github: Mutex<HashMap<String, Result<Value, Unread>>>,
    ticket: Mutex<Option<Result<String, Unread>>>,
    job: Mutex<Option<Result<Option<JobSeen>, Unread>>>,
}

fn read_key(read: GithubRead<'_>) -> String {
    match read {
        GithubRead::Pull { number, .. } => format!("pull:{number}"),
        GithubRead::Run { run_id, .. } => format!("run:{run_id}"),
        GithubRead::Runs { branch, .. } => format!("runs:{branch}"),
    }
}

impl Fake {
    fn says(&self, read: GithubRead<'_>, got: Result<Value, Unread>) {
        self.github.lock().unwrap().insert(read_key(read), got);
    }

    fn pull(&self, number: u64, state: &str, merged: bool) {
        self.says(
            GithubRead::Pull {
                repo: "acme/web",
                number,
            },
            Ok(json!({ "number": number, "state": state, "merged": merged })),
        );
    }
}

#[async_trait]
impl Readers for Fake {
    async fn github(
        &self,
        _: &AgentService,
        _: &str,
        read: GithubRead<'_>,
    ) -> Result<Value, Unread> {
        self.github
            .lock()
            .unwrap()
            .get(&read_key(read))
            .cloned()
            .unwrap_or_else(|| Err(Unread::Other("not said".into())))
    }

    async fn ticket(
        &self,
        _: &AgentService,
        _: &str,
        _: Tracker,
        _: &str,
    ) -> Result<String, Unread> {
        self.ticket
            .lock()
            .unwrap()
            .clone()
            .unwrap_or_else(|| Err(Unread::Other("not said".into())))
    }

    async fn job(
        &self,
        _: &AgentService,
        _: &str,
        _: &str,
        _: u64,
    ) -> Result<Option<JobSeen>, Unread> {
        self.job
            .lock()
            .unwrap()
            .clone()
            .unwrap_or_else(|| Err(Unread::Other("not said".into())))
    }
}

struct Hub {
    store: Arc<dyn NoticeStore>,
    service: Arc<AgentService>,
    fake: Arc<Fake>,
    poller: Poller,
    _dir: tempfile::TempDir,
}

impl Hub {
    async fn on(store: Arc<dyn NoticeStore>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let service = plain_service(dir.path()).await;
        service
            .sessions
            .get_or_create(DESK_CHANNEL, OWNER, service.agent_id.as_str())
            .unwrap();
        let fake = Arc::new(Fake::default());
        let poller = Poller::new(
            Arc::clone(&store),
            Arc::new(AgentRegistry::single(Arc::clone(&service))),
            Arc::clone(&fake) as Arc<dyn Readers>,
        );
        Self {
            store,
            service,
            fake,
            poller,
            _dir: dir,
        }
    }

    async fn memory() -> Self {
        Self::on(Arc::new(MemoryNotices::default())).await
    }

    async fn promise(&self, title: &str, condition: Condition) -> Promise {
        self.promise_as(new(self.service.agent_id.as_str(), title, condition))
            .await
    }

    async fn promise_as(&self, new: NewPromise) -> Promise {
        made(self.store.make(&new, MAX_WAITING, ROOMY).await.unwrap())
    }

    async fn now(&self, id: Uuid) -> Promise {
        self.store.promise(OWNER, id).await.unwrap().unwrap()
    }

    /// Makes waiting promise `id` due now, and passes.
    async fn pass_on(&self, id: Uuid) {
        self.store
            .again(id, self.now(id).await.failures, Utc::now())
            .await
            .unwrap();
        self.poller.pass().await.unwrap();
    }

    fn told(&self) -> Vec<DeskNotification> {
        self.service
            .sessions
            .find(DESK_CHANNEL, OWNER)
            .unwrap()
            .map(|dm| {
                dm.messages
                    .into_iter()
                    .filter_map(|m| m.desk)
                    .filter(|d| d.delivery == Some(DeliveryKind::Notification))
                    .filter_map(|d| d.notification)
                    .collect()
            })
            .unwrap_or_default()
    }
}

#[tokio::test]
async fn all_prs_merged_waits_for_the_last_and_then_tells_once() {
    let hub = Hub::memory().await;
    let p = hub
        .promise("All three PRs are merged", prs(&[412, 413]))
        .await;
    hub.fake.pull(412, "closed", true);
    hub.fake.pull(413, "open", false);
    hub.poller.pass().await.unwrap();
    assert!(hub.now(p.id).await.waiting());
    assert!(hub.told().is_empty());

    hub.fake.pull(413, "closed", true);
    hub.pass_on(p.id).await;
    let ended = hub.now(p.id).await;
    assert_eq!(ended.state, PromiseState::Told);
    let [shown] = hub.told().try_into().unwrap();
    assert_eq!(
        (shown.title.as_str(), Some(shown.id)),
        ("All three PRs are merged", ended.notice_id)
    );
    assert!(shown.body.contains("#412, #413"), "{}", shown.body);
    hub.poller.pass().await.unwrap();
    assert_eq!(hub.told().len(), 1, "an ended promise is never told again");
}

#[tokio::test]
async fn a_pr_closed_unmerged_tells_them_it_failed() {
    let hub = Hub::memory().await;
    let p = hub.promise("Merged", prs(&[412, 413])).await;
    hub.fake.pull(412, "open", false);
    hub.fake.pull(413, "closed", false);
    hub.poller.pass().await.unwrap();
    let ended = hub.now(p.id).await;
    assert_eq!(ended.state, PromiseState::Failed);
    let [shown] = hub.told().try_into().unwrap();
    assert_eq!(shown.title, "I couldn't tell you: Merged");
    assert_eq!(shown.importance, Importance::Important);
    assert!(shown.body.contains("#413"), "{}", shown.body);
}

#[tokio::test]
async fn github_not_connected_tells_them_at_once() {
    let hub = Hub::memory().await;
    let p = hub.promise("Merged", prs(&[412])).await;
    hub.fake.says(
        GithubRead::Pull {
            repo: "acme/web",
            number: 412,
        },
        Err(Unread::NotConnected),
    );
    hub.poller.pass().await.unwrap();
    assert_eq!(hub.now(p.id).await.state, PromiseState::Failed);
    let [shown] = hub.told().try_into().unwrap();
    assert_eq!(shown.title, "I couldn't tell you: Merged");
    assert!(
        shown.body.contains("GitHub isn't connected"),
        "{}",
        shown.body
    );
}

#[tokio::test]
async fn failed_reads_back_off_and_six_in_a_row_fail_it() {
    let hub = Hub::memory().await;
    let p = hub.promise("Merged", prs(&[412])).await;
    hub.fake.says(
        GithubRead::Pull {
            repo: "acme/web",
            number: 412,
        },
        Err(Unread::RateLimited(None)),
    );
    hub.poller.pass().await.unwrap();
    let limited = hub.now(p.id).await;
    assert_eq!(limited.failures, 0, "a rate limit is no failed read");
    assert!(limited.next_at > Utc::now() + TimeDelta::minutes(4));
    hub.fake.says(
        GithubRead::Pull {
            repo: "acme/web",
            number: 412,
        },
        Err(Unread::Other("boom".into())),
    );
    for _ in 0..5 {
        hub.pass_on(p.id).await;
        assert!(hub.now(p.id).await.waiting());
    }
    assert_eq!(hub.now(p.id).await.failures, 5);
    hub.pass_on(p.id).await;
    assert_eq!(hub.now(p.id).await.state, PromiseState::Failed);
    assert_eq!(hub.told().len(), 1);
}

#[tokio::test]
async fn a_ci_run_that_finishes_tells_them_green_or_red() {
    for (conclusion, said) in [("success", "success"), ("failure", "failure")] {
        let hub = Hub::memory().await;
        let run = Condition::Ci {
            repo: "acme/web".into(),
            run_id: Some(77),
            branch: None,
        };
        let p = hub.promise("CI done", run).await;
        let read = GithubRead::Run {
            repo: "acme/web",
            run_id: 77,
        };
        hub.fake.says(
            read,
            Ok(json!({ "run": { "status": "in_progress" }, "jobs": [] })),
        );
        hub.poller.pass().await.unwrap();
        assert!(hub.now(p.id).await.waiting());
        hub.fake.says(
            read,
            Ok(json!({ "run": { "status": "completed", "conclusion": conclusion }, "jobs": [] })),
        );
        hub.pass_on(p.id).await;
        assert_eq!(hub.now(p.id).await.state, PromiseState::Told);
        let [shown] = hub.told().try_into().unwrap();
        assert_eq!(shown.title, "CI done");
        assert!(shown.body.contains(said), "{}", shown.body);
    }
}

#[test]
fn a_branchs_ci_is_done_when_its_newest_push_finished_after_the_promise() {
    let since = Utc::now();
    let at = |minutes: i64| (since + TimeDelta::minutes(minutes)).to_rfc3339();
    let runs = |runs: Value| json!({ "runs": runs });
    let old = runs(json!([
        { "name": "CI", "status": "completed", "conclusion": "success", "created_at": at(-30), "updated_at": at(-20) }
    ]));
    assert_eq!(poll::finished_runs(&old, since), None, "an earlier push's");
    let going = runs(json!([
        { "name": "CI", "status": "in_progress", "created_at": at(1), "updated_at": at(2) },
        { "name": "Lint", "status": "completed", "conclusion": "success", "created_at": at(1), "updated_at": at(2) },
        { "name": "CI", "status": "completed", "conclusion": "failure", "created_at": at(-30), "updated_at": at(-20) }
    ]));
    assert_eq!(poll::finished_runs(&going, since), None);
    let red = runs(json!([
        { "name": "CI", "status": "completed", "conclusion": "failure", "created_at": at(1), "updated_at": at(9) },
        { "name": "Lint", "status": "completed", "conclusion": "success", "created_at": at(1), "updated_at": at(2) },
        { "name": "CI", "status": "completed", "conclusion": "success", "created_at": at(-30), "updated_at": at(-20) }
    ]));
    assert_eq!(
        poll::finished_runs(&red, since).as_deref(),
        Some("red (CI failure)")
    );
    let green = runs(json!([
        { "name": "CI", "status": "completed", "conclusion": "success", "created_at": at(1), "updated_at": at(9) }
    ]));
    assert_eq!(poll::finished_runs(&green, since).as_deref(), Some("green"));
}

#[tokio::test]
async fn a_ticket_and_a_job_are_told_when_they_get_there() {
    let hub = Hub::memory().await;
    let ticket = hub
        .promise(
            "Ticket done",
            Condition::Ticket {
                tracker: Tracker::Linear,
                id: "DW-932".into(),
                state: "done".into(),
            },
        )
        .await;
    let job = hub
        .promise(
            "Job ran",
            Condition::Job {
                job_id: "j-1".into(),
                runs: 3,
            },
        )
        .await;
    *hub.fake.ticket.lock().unwrap() = Some(Ok("In Progress".into()));
    *hub.fake.job.lock().unwrap() = Some(Ok(Some(JobSeen {
        runs: 3,
        enabled: true,
        latest: Some((Utc::now() - TimeDelta::days(1), true)),
    })));
    hub.poller.pass().await.unwrap();
    assert!(hub.now(ticket.id).await.waiting() && hub.now(job.id).await.waiting());
    *hub.fake.ticket.lock().unwrap() = Some(Ok("Done".into()));
    *hub.fake.job.lock().unwrap() = Some(Ok(Some(JobSeen {
        runs: 4,
        enabled: true,
        latest: Some((Utc::now(), false)),
    })));
    hub.pass_on(ticket.id).await;
    hub.pass_on(job.id).await;
    assert_eq!(hub.now(ticket.id).await.state, PromiseState::Told);
    assert_eq!(hub.now(job.id).await.state, PromiseState::Told);
    let told = hub.told();
    assert_eq!(told.len(), 2);
    assert!(told
        .iter()
        .any(|n| n.title == "Job ran" && n.body.contains("failed")));
}

#[tokio::test]
async fn an_expired_promise_tells_them_it_stopped_waiting() {
    let hub = Hub::memory().await;
    let at = Utc::now() - TimeDelta::hours(3);
    let p = hub
        .promise_as(NewPromise {
            at,
            expires_at: at + TimeDelta::hours(2),
            ..new(hub.service.agent_id.as_str(), "Deployed", prs(&[412]))
        })
        .await;
    hub.poller.pass().await.unwrap();
    let ended = hub.now(p.id).await;
    assert_eq!(ended.state, PromiseState::Failed);
    let [shown] = hub.told().try_into().unwrap();
    assert_eq!(shown.title, "Stopped waiting: Deployed, after 2 hours");
    assert_eq!(shown.importance, Importance::Important);
}

#[tokio::test]
async fn a_promise_kept_is_not_held_by_the_hourly_limit_but_is_by_the_mute() {
    let hub = Hub::memory().await;
    let agent = hub.service.agent_id.as_str().to_string();
    hub.store
        .set_prefs(
            OWNER,
            &agent,
            &NoticePrefs {
                per_hour: 1,
                ..NoticePrefs::default()
            },
        )
        .await
        .unwrap();
    let spent = NewNotice {
        owner: OWNER.into(),
        agent_id: agent.clone(),
        key: "key:spent".into(),
        holds: crate::notices::NAMED_KEY_HOLDS,
        title: "Earlier".into(),
        body: String::new(),
        open: None,
        item: None,
        importance: Importance::Normal,
        held: None,
        exempt: false,
        at: Utc::now(),
    };
    let limits = hub.store.prefs(OWNER, &agent).await.unwrap().limits();
    hub.store.admit(&spent, limits).await.unwrap();
    let over = NewNotice {
        key: "key:over".into(),
        ..spent.clone()
    };
    assert!(matches!(
        hub.store.admit(&over, limits).await.unwrap(),
        crate::notices::Admitted::Taken(n) if n.held == Some(Held::Limited)
    ));

    let p = hub.promise("Merged", prs(&[412])).await;
    hub.fake.pull(412, "closed", true);
    hub.poller.pass().await.unwrap();
    let ended = hub.now(p.id).await;
    let [notice] = hub
        .store
        .states(OWNER, &[ended.notice_id.unwrap()])
        .await
        .unwrap()
        .try_into()
        .unwrap();
    assert_eq!(notice.held, None, "exempt from the limit");
    assert_eq!(hub.told().len(), 1);

    hub.store
        .set_prefs(
            OWNER,
            &agent,
            &NoticePrefs {
                muted: true,
                ..NoticePrefs::default()
            },
        )
        .await
        .unwrap();
    let muted = hub.promise("Also merged", prs(&[412])).await;
    hub.poller.pass().await.unwrap();
    let ended = hub.now(muted.id).await;
    assert_eq!(ended.state, PromiseState::Told, "kept in their history");
    let [notice] = hub
        .store
        .states(OWNER, &[ended.notice_id.unwrap()])
        .await
        .unwrap()
        .try_into()
        .unwrap();
    assert_eq!(notice.held, Some(Held::Muted));
    assert_eq!(hub.told().len(), 1, "nothing more popped up");
}

#[tokio::test]
async fn a_promise_that_reaches_them_nowhere_waits_to_be_told_again() {
    let hub = Hub::memory().await;
    let p = hub
        .promise_as(NewPromise {
            owner: "bob".into(),
            ..new(hub.service.agent_id.as_str(), "Merged", prs(&[412]))
        })
        .await;
    hub.fake.pull(412, "closed", true);
    hub.poller.pass().await.unwrap();
    let still = hub.store.promise("bob", p.id).await.unwrap().unwrap();
    assert!(still.waiting(), "no Desk and no Slack: not ended untold");
    assert!(still.next_at > Utc::now() + TimeDelta::minutes(4));
}

#[tokio::test]
async fn a_promise_whose_agent_is_gone_pops_up_once_through_another_agent_after_a_few_passes() {
    each_store(|store| async move {
        let hub = Hub::on(store).await;
        let p = hub.promise_as(new("gone", "Merged", prs(&[412]))).await;
        let unreached = hub
            .promise_as(NewPromise {
                owner: "bob".into(),
                ..new("gone", "Theirs", prs(&[9]))
            })
            .await;
        let bobs = || async {
            hub.store
                .promise("bob", unreached.id)
                .await
                .unwrap()
                .unwrap()
        };
        for pass in 0..6 {
            hub.store
                .again(unreached.id, bobs().await.failures, Utc::now())
                .await
                .unwrap();
            hub.pass_on(p.id).await;
            assert_eq!(hub.now(p.id).await.waiting(), pass < 5);
        }
        let ended = hub.now(p.id).await;
        let why = agent_gone("gone");
        assert_eq!(
            (ended.state, ended.outcome.as_deref()),
            (PromiseState::Failed, Some(why.as_str()))
        );
        hub.poller.pass().await.unwrap();
        let ledger = |owner: &'static str| {
            let store = Arc::clone(&hub.store);
            async move {
                store
                    .list(
                        owner,
                        &Filter {
                            limit: 10,
                            ..Filter::default()
                        },
                    )
                    .await
                    .unwrap()
            }
        };
        let [told] = ledger(OWNER).await.try_into().unwrap();
        assert_eq!(Some(told.id), ended.notice_id);
        assert_eq!(
            (
                told.agent_id.as_str(),
                told.title.as_str(),
                told.body.as_str()
            ),
            ("gone", "I couldn't tell you: Merged", why.as_str())
        );
        assert_eq!((told.importance, told.held), (Importance::Important, None));
        let [popped] = hub.told().try_into().unwrap();
        assert_eq!(
            (popped.id, popped.title.as_str()),
            (told.id, told.title.as_str()),
            "it pops up in their DM with an agent still here"
        );
        let unreached = bobs().await;
        assert_eq!(unreached.state, PromiseState::Failed);
        let [kept] = ledger("bob").await.try_into().unwrap();
        assert_eq!(Some(kept.id), unreached.notice_id);
        assert!(kept.unseen(), "with no DM anywhere it waits in History");
    })
    .await;
}

#[tokio::test]
async fn the_boss_sees_its_open_promises_a_line_each_main_all_and_a_child_its_own() {
    let hub = Hub::memory().await;
    let agent = hub.service.agent_id.as_str().to_string();
    let thread = crate::boss::person::told_target(Some("row-7".into()));
    let in_main = hub.promise("All merged", prs(&[412, 413])).await;
    let in_child = hub
        .promise_as(NewPromise {
            target: Some(thread.clone()),
            ..new(&agent, "Deployed", prs(&[9]))
        })
        .await;
    let ended = hub.promise("Old", prs(&[10])).await;
    hub.store
        .end_promise(ended.id, PromiseState::Told, "merged", None, Utc::now())
        .await
        .unwrap();
    hub.promise_as(new("scout", "Not the boss's", prs(&[11])))
        .await;
    let lines = |made_in: Option<DeskPlace>| {
        let store = Arc::clone(&hub.store);
        let agent = agent.clone();
        async move {
            open_lines(
                store.as_ref(),
                &agent,
                OWNER,
                made_in.as_ref(),
                chrono_tz::UTC,
            )
            .await
            .unwrap()
        }
    };
    let all = lines(None).await;
    assert_eq!(all.len(), 2, "{all:?}");
    assert!(all.iter().any(|l| l.contains("\"All merged\"")
        && l.contains(&in_main.id.to_string())
        && l.contains("#412, #413")));
    let [own] = lines(Some(thread.place)).await.try_into().unwrap();
    assert!(
        own.starts_with("- \"Deployed\"") && own.contains(&in_child.id.to_string()),
        "{own}"
    );
    assert!(lines(Some(
        crate::boss::person::told_target(Some("row-8".into())).place
    ))
    .await
    .is_empty());
    let main = crate::boss::store::MemoryBossStore::default()
        .ensure(Uuid::new_v4(), &crate::boss::BossKey::main(&agent, OWNER))
        .await
        .unwrap();
    let child = |anchor: &str| crate::boss::store::Conversation {
        child: Some(crate::boss::store::Child {
            parent: main.id,
            item: None,
            anchor: anchor.into(),
            state: crate::boss::store::ChannelState::Open,
            done_at: None,
            archived_at: None,
            watch: false,
            helper: false,
            starts: 0,
            retired_at: None,
            retired_item: None,
        }),
        ..main.clone()
    };
    let given = |c: crate::boss::store::Conversation| {
        let store = Arc::clone(&hub.store);
        async move { crate::boss::runner::promised(Some(store.as_ref()), &c, chrono_tz::UTC).await }
    };
    let to_main = given(main.clone()).await.flatten().unwrap();
    assert!(
        to_main.contains(&in_main.id.to_string()) && to_main.contains(&in_child.id.to_string()),
        "{to_main}"
    );
    let to_child = given(child("row-7")).await.flatten().unwrap();
    assert!(
        to_child.contains(&in_child.id.to_string()) && !to_child.contains(&in_main.id.to_string()),
        "{to_child}"
    );
    assert_eq!(
        given(child("row-8")).await,
        Some(None),
        "nothing waits: nothing said"
    );
    assert_eq!(
        crate::boss::runner::promised(None, &main, chrono_tz::UTC).await,
        None,
        "a hub that keeps no notifications"
    );
}

#[tokio::test]
async fn the_boss_is_told_when_older_promises_wait_beyond_those_it_sees() {
    let hub = Hub::memory().await;
    let agent = hub.service.agent_id.as_str().to_string();
    for n in 0..=MAX_WAITING {
        let older = new(
            &agent,
            &format!("Merged {n}"),
            prs(&[u64::try_from(n).unwrap()]),
        );
        made(
            hub.store
                .make(&older, MAX_WAITING + 1, ROOMY)
                .await
                .unwrap(),
        );
    }
    let lines = open_lines(hub.store.as_ref(), &agent, OWNER, None, chrono_tz::UTC)
        .await
        .unwrap();
    assert_eq!(lines.len(), MAX_WAITING + 1);
    assert_eq!(lines.last().map(String::as_str), Some(OLDER_WAIT));
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn two_replicas_racing_on_one_promise_tell_it_once() {
    workforce_postgres::test_support::with_test_pool(
        crate::notices::postgres::PostgresNotices::build_pool,
        |pool| async move {
            let replica = |pool| async move {
                Arc::new(
                    crate::notices::postgres::PostgresNotices::with_pool(pool)
                        .await
                        .unwrap(),
                ) as Arc<dyn NoticeStore>
            };
            let a = Hub::on(replica(pool.clone()).await).await;
            let b_store = replica(pool).await;
            let b = Poller::new(
                Arc::clone(&b_store),
                Arc::new(AgentRegistry::single(Arc::clone(&a.service))),
                Arc::clone(&a.fake) as Arc<dyn Readers>,
            );
            let p = a.promise("All merged", prs(&[412])).await;
            a.fake.pull(412, "closed", true);
            let (first, second) = tokio::join!(a.poller.pass(), b.pass());
            assert_eq!(first.unwrap() + second.unwrap(), 1, "one taker");
            let ended = b_store.promise(OWNER, p.id).await.unwrap().unwrap();
            assert_eq!(ended.state, PromiseState::Told);
            assert_eq!(a.told().len(), 1);
            assert_eq!(
                a.store
                    .list(
                        OWNER,
                        &crate::notices::Filter {
                            limit: 10,
                            ..crate::notices::Filter::default()
                        }
                    )
                    .await
                    .unwrap()
                    .len(),
                1
            );
        },
    )
    .await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn a_promise_made_before_a_restart_is_kept_after_it() {
    workforce_postgres::test_support::with_test_pool(
        crate::notices::postgres::PostgresNotices::build_pool,
        |pool| async move {
            let store = |pool| async move {
                Arc::new(
                    crate::notices::postgres::PostgresNotices::with_pool(pool)
                        .await
                        .unwrap(),
                ) as Arc<dyn NoticeStore>
            };
            let before = Hub::on(store(pool.clone()).await).await;
            let p = before.promise("All merged", prs(&[412])).await;
            let Hub { service, _dir, .. } = before;

            let store = store(pool).await;
            let fake = Arc::new(Fake::default());
            fake.pull(412, "closed", true);
            Poller::new(
                Arc::clone(&store),
                Arc::new(AgentRegistry::single(Arc::clone(&service))),
                fake as Arc<dyn Readers>,
            )
            .pass()
            .await
            .unwrap();
            let ended = store.promise(OWNER, p.id).await.unwrap().unwrap();
            assert_eq!(ended.state, PromiseState::Told);
            assert!(ended.notice_id.is_some());
        },
    )
    .await;
}

#[tokio::test]
async fn a_promises_ending_is_never_limited_so_its_key_always_holds() {
    each_store(|store| async move {
        let limits = crate::notices::Limits {
            per_hour: 1,
            important_per_hour: 1,
        };
        let notice = |key: &str, exempt| NewNotice {
            owner: OWNER.into(),
            agent_id: "sage".into(),
            key: key.into(),
            holds: crate::notices::NAMED_KEY_HOLDS,
            title: "Merged".into(),
            body: String::new(),
            open: None,
            item: None,
            importance: Importance::Important,
            held: None,
            exempt,
            at: Utc::now(),
        };
        store
            .admit(&notice("key:spent", false), limits)
            .await
            .unwrap();
        let ending = notice(&format!("key:{}", key(Uuid::new_v4())), true);
        let crate::notices::Admitted::Taken(told) = store.admit(&ending, limits).await.unwrap()
        else {
            panic!("an ending is taken")
        };
        assert_eq!(told.held, None, "over the limit, an ending still pops up");
        assert_eq!(
            store.admit(&ending, limits).await.unwrap(),
            crate::notices::Admitted::Duplicate(told.id),
            "told twice, it is one notification"
        );
    })
    .await;
}

#[tokio::test]
async fn a_jobs_run_seen_only_elsewhere_is_told_without_saying_how_it_went() {
    let hub = Hub::memory().await;
    let job = hub
        .promise(
            "Job ran",
            Condition::Job {
                job_id: "j-1".into(),
                runs: 3,
            },
        )
        .await;
    *hub.fake.job.lock().unwrap() = Some(Ok(Some(JobSeen {
        runs: 4,
        enabled: true,
        latest: Some((job.created_at - TimeDelta::hours(1), false)),
    })));
    hub.poller.pass().await.unwrap();
    assert_eq!(hub.now(job.id).await.state, PromiseState::Told);
    let [told] = hub.told().try_into().unwrap();
    assert!(told.body.contains("Its run finished."), "{}", told.body);
    assert!(!told.body.contains("failed"), "{}", told.body);
}

#[tokio::test]
async fn a_check_whose_job_is_gone_tells_them_and_one_switched_off_at_its_end_waits() {
    let hub = Hub::memory().await;
    let check = Condition::Check {
        prompt: "Is v2 live?".into(),
        every_minutes: 15,
    };
    let gone = hub.promise("Live", check.clone()).await;
    hub.store.checked_by(gone.id, "j-1").await.unwrap();
    *hub.fake.job.lock().unwrap() = Some(Ok(None));
    hub.poller.pass().await.unwrap();
    let ended = hub.now(gone.id).await;
    assert_eq!(ended.state, PromiseState::Failed);
    assert!(ended.outcome.unwrap().contains("removed"));
    let [told] = hub.told().try_into().unwrap();
    assert!(told.title.starts_with("I couldn't tell you: Live"));

    let at = Utc::now() - TimeDelta::hours(2);
    let ending = hub
        .promise_as(NewPromise {
            at,
            expires_at: Utc::now() + TimeDelta::minutes(10),
            ..new(hub.service.agent_id.as_str(), "Live soon", check)
        })
        .await;
    hub.store.checked_by(ending.id, "j-2").await.unwrap();
    *hub.fake.job.lock().unwrap() = Some(Ok(Some(JobSeen {
        runs: 8,
        enabled: false,
        latest: None,
    })));
    hub.poller.pass().await.unwrap();
    let waits = hub.now(ending.id).await;
    assert!(
        waits.waiting(),
        "its job ran out with it: it ends as expired"
    );
    assert!(waits.next_at <= waits.expires_at);
}

/// A tracker tool as the person's agent has it, answering `got`.
struct FakeTracker {
    name: &'static str,
    got: ToolResult,
}

#[async_trait]
impl workforce_agent::tools::Tool for FakeTracker {
    fn name(&self) -> &str {
        self.name
    }
    fn description(&self) -> &str {
        "a fake tracker tool"
    }
    fn input_schema(&self) -> Value {
        json!({ "type": "object" })
    }
    async fn execute(&self, input: Value) -> eyre::Result<ToolResult> {
        let asked = match self.name {
            "linear.issue_get" => &input["identifier"],
            _ => &input["issue_key"],
        };
        assert_eq!(asked, "DW-932");
        Ok(self.got.clone())
    }
}

#[tokio::test]
async fn a_ticket_is_read_through_the_agents_own_linear_or_jira_tool() {
    let dir = tempfile::tempdir().unwrap();
    let service = plain_service(dir.path()).await;
    let readers = poll::AsPerson;
    let read = |tracker| readers.ticket(&service, OWNER, tracker, "DW-932");
    assert_eq!(read(Tracker::Linear).await, Err(Unread::NotConnected));

    service.tools.register(Arc::new(FakeTracker {
        name: "linear.issue_get",
        got: ToolResult::success(
            json!({ "issue": { "identifier": "DW-932", "state": { "name": "In Review" } } }),
            0,
        ),
    }));
    service.tools.register(Arc::new(FakeTracker {
        name: "jira.get_issue",
        got: ToolResult::success(json!({ "key": "DW-932", "status": "Done" }), 0),
    }));
    assert_eq!(read(Tracker::Linear).await, Ok("In Review".into()));
    assert_eq!(read(Tracker::Jira).await, Ok("Done".into()));

    service.tools.register(Arc::new(FakeTracker {
        name: "jira.get_issue",
        got: ToolResult::failure("Issue 'DW-932' not found", 0),
    }));
    assert_eq!(
        read(Tracker::Jira).await,
        Err(Unread::Other("Issue 'DW-932' not found".into()))
    );
    service.tools.register(Arc::new(FakeTracker {
        name: "linear.issue_get",
        got: ToolResult::success(json!({ "issue": { "identifier": "DW-932" } }), 0),
    }));
    assert!(matches!(read(Tracker::Linear).await, Err(Unread::Other(_))));
}
