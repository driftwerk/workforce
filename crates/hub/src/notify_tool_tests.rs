use chrono::{TimeDelta, Timelike};
use serde_json::{json, Value};
use workforce_agent::runner::{with_desk, CURRENT_USER_ID};
use workforce_common::channels::desk::{
    DeliveryKind, DeskPlace, DeskScope, DeskTarget, DESK_CHANNEL,
};
use workforce_common::session::Session;

use super::*;
use crate::notices::{MemoryNotices, NoticePrefs, PromiseState, QuietHours, State};
use crate::serve::testing::{plain_service, SentToSlack};

struct Fixture {
    tool: NotifyTool,
    scheduler: Arc<Scheduler>,
    store: Arc<dyn NoticeStore>,
    service: Arc<crate::serve::AgentService>,
    _dir: tempfile::TempDir,
}

async fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let service = plain_service(dir.path()).await;
    let store: Arc<dyn NoticeStore> = Arc::new(MemoryNotices::default());
    let scheduler = Arc::new(Scheduler::new(Arc::clone(&service)));
    Fixture {
        tool: NotifyTool::new(Arc::clone(&scheduler), Arc::clone(&store)),
        scheduler,
        store,
        service,
        _dir: dir,
    }
}

fn dm_scope(owner: &str) -> DeskScope {
    DeskScope {
        target: DeskTarget::of_turn(&DeskPlace::Dm { thread: None }, DESK_CHANNEL, None, false),
        owner: owner.into(),
        attended: true,
        relayed: false,
        relayed_by: None,
    }
}

impl Fixture {
    /// The tool's result for `input`, run as `owner` in `desk`.
    async fn run(&self, owner: Option<&str>, desk: Option<DeskScope>, input: Value) -> ToolResult {
        let call = with_desk(desk, self.tool.execute(input));
        match owner {
            Some(owner) => CURRENT_USER_ID.scope(owner.into(), call).await,
            None => call.await,
        }
        .unwrap()
    }

    async fn send(&self, owner: &str, input: Value) -> ToolResult {
        self.run(Some(owner), Some(dm_scope(owner)), input).await
    }

    fn dm(&self, owner: &str) -> Option<Session> {
        self.service.sessions.find(DESK_CHANNEL, owner).unwrap()
    }

    fn notifications(&self, owner: &str) -> Vec<workforce_common::session::SessionMessage> {
        self.dm(owner)
            .map(|dm| {
                dm.messages
                    .into_iter()
                    .filter(|m| {
                        m.desk.as_ref().and_then(|d| d.delivery) == Some(DeliveryKind::Notification)
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    async fn prefer(&self, owner: &str, prefs: NoticePrefs) {
        self.store
            .set_prefs(owner, self.service.agent_id.as_str(), &prefs)
            .await
            .unwrap();
    }

    async fn notice(&self, owner: &str, id: &str) -> Notice {
        let id = uuid::Uuid::parse_str(id).unwrap();
        self.store
            .states(owner, &[id])
            .await
            .unwrap()
            .pop()
            .expect("in the ledger")
    }
}

fn status(result: &ToolResult) -> (&str, &str) {
    assert!(result.success, "{:?}", result.error);
    (
        result.output["status"].as_str().unwrap(),
        result.output["id"].as_str().unwrap(),
    )
}

#[tokio::test]
async fn a_notification_lands_in_the_persons_conversation_with_its_mark_and_ledger_row() {
    let fx = fixture().await;
    let slack = SentToSlack::on(&fx.service).await;
    let result = fx
        .send(
            "ann",
            json!({
                "title": "All three PRs are merged",
                "body": "#412, #413 and #415 landed.",
                "open": { "url": "https://github.com/acme/web/pull/412" },
                "importance": "important",
            }),
        )
        .await;
    let (said, id) = status(&result);
    assert_eq!(said, "delivered");
    let [message] = fx.notifications("ann").try_into().unwrap();
    assert_eq!(
        message.content,
        "\u{1f514} Notification: All three PRs are merged\n#412, #413 and #415 landed."
    );
    let mark = message.desk.unwrap();
    let shown = mark.notification.unwrap();
    assert_eq!(shown.id.to_string(), id);
    assert_eq!(
        (shown.title.as_str(), shown.importance),
        ("All three PRs are merged", Importance::Important)
    );
    assert!(!mark.note && mark.weight.is_none() && mark.said.is_none());
    let kept = fx.notice("ann", id).await;
    assert_eq!(kept.state, State::Unseen);
    assert_eq!(kept.message_id.as_deref(), Some(message.id.as_str()));
    assert!(slack.sent().is_empty(), "no Slack copy unless asked");
}

#[tokio::test]
async fn nobody_in_scope_means_no_notification() {
    let fx = fixture().await;
    let result = fx.run(None, None, json!({ "title": "hello" })).await;
    assert!(!result.success);
    assert!(result.error.unwrap().contains("Nobody to notify"));
}

#[tokio::test]
async fn what_it_says_and_where_it_opens_are_checked_before_anything_is_sent() {
    let fx = fixture().await;
    for (input, why) in [
        (json!({ "title": " " }), "Missing 'title'"),
        (json!({ "title": "x".repeat(TITLE_MAX + 1) }), "'title'"),
        (
            json!({ "title": "x", "body": "y".repeat(BODY_MAX + 1) }),
            "'body'",
        ),
        (
            json!({ "title": "x", "open": { "url": "javascript:alert(1)" } }),
            "https or http",
        ),
    ] {
        let result = fx.send("ann", input).await;
        assert!(!result.success);
        assert!(result.error.unwrap().contains(why), "{why}");
    }
    assert!(fx.dm("ann").is_none());
}

#[tokio::test]
async fn the_same_key_notifies_once() {
    let fx = fixture().await;
    let input = json!({ "title": "Deployed", "key": "deploy:42" });
    let first = fx.send("ann", input.clone()).await;
    let again = fx.send("ann", input).await;
    let (said, id) = status(&first);
    assert_eq!((said, status(&again)), ("delivered", ("duplicate", id)));
    assert_eq!(fx.notifications("ann").len(), 1);
}

#[tokio::test]
async fn a_hub_restarted_after_saving_notifies_once_and_desk_drains_what_was_saved() {
    let fx = fixture().await;
    let input = json!({ "title": "Merged", "key": "prs:412" });
    let first = fx.send("ann", input.clone()).await;
    let id = status(&first).1.to_string();
    let restarted = NotifyTool::new(
        Arc::new(Scheduler::new(Arc::clone(&fx.service))),
        Arc::clone(&fx.store),
    );
    let again = CURRENT_USER_ID
        .scope(
            "ann".into(),
            with_desk(Some(dm_scope("ann")), restarted.execute(input)),
        )
        .await
        .unwrap();
    assert_eq!(status(&again), ("duplicate", id.as_str()));
    let [saved] = fx.notifications("ann").try_into().unwrap();
    assert_eq!(
        saved
            .desk
            .and_then(|d| d.notification)
            .map(|n| n.id.to_string()),
        Some(id)
    );
}

#[tokio::test]
async fn a_muted_agent_is_told_and_nothing_pops_up_but_history_keeps_it() {
    let fx = fixture().await;
    fx.prefer(
        "ann",
        NoticePrefs {
            muted: true,
            ..NoticePrefs::default()
        },
    )
    .await;
    let result = fx.send("ann", json!({ "title": "Build green" })).await;
    let (said, id) = status(&result);
    assert_eq!(said, "muted");
    assert!(result.output["message"]
        .as_str()
        .unwrap()
        .contains("in the conversation"));
    assert!(fx.notifications("ann").is_empty());
    assert_eq!(fx.notice("ann", id).await.held, Some(Held::Muted));
}

#[tokio::test]
async fn in_quiet_hours_it_waits_unless_important_ones_may_pass() {
    let fx = fixture().await;
    let now = Utc::now().time();
    let quiet = QuietHours {
        from: (now - TimeDelta::hours(1)).with_second(0).unwrap(),
        until: (now + TimeDelta::hours(1)).with_second(0).unwrap(),
    };
    fx.prefer(
        "ann",
        NoticePrefs {
            quiet: Some(quiet),
            quiet_important_through: true,
            time_zone: Some("UTC".into()),
            ..NoticePrefs::default()
        },
    )
    .await;
    let quietly = fx.send("ann", json!({ "title": "FYI" })).await;
    let (said, id) = status(&quietly);
    assert_eq!(said, "held");
    assert_eq!(fx.notice("ann", id).await.held, Some(Held::Quiet));
    assert!(fx.notifications("ann").is_empty());
    let urgent = fx
        .send(
            "ann",
            json!({ "title": "Prod is down", "importance": "important" }),
        )
        .await;
    assert_eq!(status(&urgent).0, "delivered");
    assert_eq!(fx.notifications("ann").len(), 1);
}

#[tokio::test]
async fn over_the_hourly_limit_the_agent_is_told_to_stop() {
    let fx = fixture().await;
    fx.prefer(
        "ann",
        NoticePrefs {
            per_hour: 2,
            ..NoticePrefs::default()
        },
    )
    .await;
    for i in 0..2 {
        let sent = fx.send("ann", json!({ "title": format!("n{i}") })).await;
        assert_eq!(status(&sent).0, "delivered");
    }
    let over = fx.send("ann", json!({ "title": "n2" })).await;
    assert_eq!(status(&over).0, "limited");
    assert_eq!(fx.notifications("ann").len(), 2);
}

#[tokio::test]
async fn a_turn_with_no_desk_place_reaches_the_persons_dm_when_they_have_one() {
    let fx = fixture().await;
    fx.service
        .sessions
        .get_or_create(DESK_CHANNEL, "ann", fx.service.agent_id.as_str())
        .unwrap();
    let result = fx
        .run(Some("ann"), None, json!({ "title": "Job done" }))
        .await;
    assert_eq!(status(&result).0, "delivered");
    assert_eq!(fx.notifications("ann").len(), 1);
}

#[tokio::test]
async fn a_turn_run_as_someone_else_than_its_desk_place_reaches_its_own_person() {
    let fx = fixture().await;
    fx.service
        .sessions
        .get_or_create(DESK_CHANNEL, "bob", fx.service.agent_id.as_str())
        .unwrap();
    let result = fx
        .run(
            Some("bob"),
            Some(dm_scope("ann")),
            json!({ "title": "Yours" }),
        )
        .await;
    assert_eq!(status(&result).0, "delivered");
    assert!(fx.notifications("ann").is_empty(), "never ann's");
    assert_eq!(fx.notifications("bob").len(), 1);
}

#[tokio::test]
async fn with_no_desk_it_goes_to_slack_and_a_copy_goes_there_when_asked() {
    let fx = fixture().await;
    let slack = SentToSlack::on(&fx.service).await;
    let result = fx
        .run(
            Some("ann"),
            None,
            json!({ "title": "Done", "open": { "url": "https://example.com/r" } }),
        )
        .await;
    assert_eq!(status(&result).0, "delivered");
    assert!(result.output["message"]
        .as_str()
        .unwrap()
        .contains("another way"));
    assert!(fx.dm("ann").is_none());
    let [(_, _, text)] = slack.sent().try_into().unwrap();
    assert_eq!(
        text,
        "\u{1f514} *Notification:* Done\nhttps://example.com/r"
    );

    fx.prefer(
        "bob",
        NoticePrefs {
            slack_copy: true,
            ..NoticePrefs::default()
        },
    )
    .await;
    let both = fx.send("bob", json!({ "title": "Both" })).await;
    assert_eq!(status(&both).0, "delivered");
    assert_eq!(fx.notifications("bob").len(), 1);
    assert_eq!(slack.sent().len(), 2);
}

#[tokio::test]
async fn reaching_nowhere_fails_and_leaves_it_free_to_send_again() {
    let fx = fixture().await;
    let input = json!({ "title": "Lost", "key": "lost" });
    let result = fx.run(Some("ann"), None, input.clone()).await;
    assert!(!result.success);
    assert!(result.error.unwrap().contains("same key is safe"));
    let kept = fx
        .store
        .list(
            "ann",
            &Filter {
                limit: 10,
                ..Filter::default()
            },
        )
        .await
        .unwrap();
    assert!(kept.is_empty());
    assert_eq!(status(&fx.send("ann", input).await).0, "delivered");
}

#[tokio::test]
async fn list_shows_the_agent_what_it_sent_this_person_lately() {
    let fx = fixture().await;
    status(&fx.send("ann", json!({ "title": "one" })).await);
    status(&fx.send("bob", json!({ "title": "theirs" })).await);
    let result = fx.send("ann", json!({ "action": "list" })).await;
    assert!(result.success);
    let titles: Vec<&str> = result.output["notifications"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n["title"].as_str().unwrap())
        .collect();
    assert_eq!(titles, ["one"]);
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn two_replicas_running_the_same_job_notify_once() {
    let fx = fixture().await;
    let service = Arc::clone(&fx.service);
    let delivered = workforce_postgres::test_support::with_test_pool(
        crate::notices::postgres::PostgresNotices::build_pool,
        |pool| async move {
            let replica = |pool| {
                let service = Arc::clone(&service);
                async move {
                    NotifyTool::new(
                        Arc::new(Scheduler::new(service)),
                        Arc::new(
                            crate::notices::postgres::PostgresNotices::with_pool(pool)
                                .await
                                .unwrap(),
                        ),
                    )
                }
            };
            let (a, b) = (replica(pool.clone()).await, replica(pool).await);
            let input = json!({ "title": "All merged", "key": "prs-merged:412-413" });
            let (first, second) = tokio::join!(
                CURRENT_USER_ID.scope(
                    "ann".into(),
                    with_desk(Some(dm_scope("ann")), a.execute(input.clone())),
                ),
                CURRENT_USER_ID.scope(
                    "ann".into(),
                    with_desk(Some(dm_scope("ann")), b.execute(input.clone())),
                ),
            );
            let mut said: Vec<String> = [first.unwrap(), second.unwrap()]
                .iter()
                .map(|r| status(r).0.to_string())
                .collect();
            said.sort();
            assert_eq!(said, ["delivered", "duplicate"]);
        },
    );
    delivered.await;
    if std::env::var("WORKFORCE_SKIP_POSTGRES_TESTS").is_err() {
        assert_eq!(fx.notifications("ann").len(), 1);
    }
}

fn promised(result: &ToolResult) -> uuid::Uuid {
    assert!(result.success, "{:?}", result.error);
    assert_eq!(result.output["status"], "waiting");
    result.output["promise_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap()
}

fn when_merged(title: &str) -> Value {
    json!({
        "action": "when",
        "title": title,
        "when": { "prs": { "repo": "acme/web", "numbers": [413, 412] } },
    })
}

#[tokio::test]
async fn when_keeps_one_promise_the_agent_lists_and_cancels() {
    let fx = fixture().await;
    let first = promised(&fx.send("ann", when_merged("All merged")).await);
    let again = promised(&fx.send("ann", when_merged("All merged")).await);
    assert_eq!(first, again, "a retry makes no second promise");
    let kept = fx.store.promise("ann", first).await.unwrap().unwrap();
    assert_eq!(
        kept.expires_at - kept.created_at,
        TimeDelta::hours(crate::notices::promises::DEFAULT_HOURS)
    );
    assert_eq!(
        kept.target,
        Some(dm_scope("ann").target),
        "told where it was asked"
    );
    promised(&fx.send("bob", when_merged("Theirs")).await);

    let listed = fx.send("ann", json!({ "action": "promises" })).await;
    let titles: Vec<&str> = listed.output["promises"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["title"].as_str().unwrap())
        .collect();
    assert_eq!(titles, ["All merged"]);
    assert!(listed.output["promises"][0]["waits_on"]
        .as_str()
        .unwrap()
        .contains("#412, #413"));

    let theirs = fx
        .send("bob", json!({ "action": "cancel", "promise_id": first }))
        .await;
    assert!(!theirs.success, "never another person's");
    let cancelled = fx
        .send("ann", json!({ "action": "cancel", "promise_id": first }))
        .await;
    assert!(cancelled.success, "{:?}", cancelled.error);
    assert_eq!(
        fx.store.promise("ann", first).await.unwrap().unwrap().state,
        PromiseState::Cancelled
    );
    assert!(fx.notifications("ann").is_empty(), "a cancel tells nothing");
}

/// A promise is kept after the turn, a check by a job with all the person's
/// powers: a talk makes neither, while the person's own turn does.
#[tokio::test]
async fn a_talk_promises_nothing_and_leaves_no_job() {
    let fx = fixture().await;
    let checked = json!({
        "action": "when",
        "title": "The deploy is live",
        "when": { "check": { "prompt": "Is v2 live on prod?", "every_minutes": 15 } },
    });
    for asked in [when_merged("All merged"), checked.clone()] {
        let refused = workforce_agent::runner::CURRENT_SESSION_KEY
            .scope(
                workforce_agent::talk::testing::new_channel("ann"),
                fx.send("ann", asked),
            )
            .await;
        assert!(!refused.success, "{:?}", refused.output);
    }
    let listed = fx.send("ann", json!({ "action": "promises" })).await;
    assert_eq!(listed.output["promises"], json!([]));
    assert!(fx.scheduler.list_jobs().await.is_empty());
    promised(&fx.send("ann", checked).await);
    assert_eq!(fx.scheduler.list_jobs().await.len(), 1);
}

#[tokio::test]
async fn when_checks_what_it_waits_for_before_promising() {
    let fx = fixture().await;
    for (input, why) in [
        (
            json!({ "action": "when", "title": "x" }),
            "Say what to wait for",
        ),
        (
            json!({ "action": "when", "title": "x", "hours": 0,
                    "when": { "prs": { "repo": "acme/web", "numbers": [1] } } }),
            "'hours'",
        ),
        (
            json!({ "action": "when", "title": "x", "hours": 337,
                    "when": { "prs": { "repo": "acme/web", "numbers": [1] } } }),
            "'hours'",
        ),
        (
            json!({ "action": "when", "title": "x",
                    "when": { "prs": { "repo": "acme/web", "numbers": (1..=21).collect::<Vec<u64>>() } } }),
            "1 to 20",
        ),
        (
            json!({ "action": "when", "title": "x",
                    "when": { "prs": { "repo": "web", "numbers": [1] } } }),
            "owner/name",
        ),
        (
            json!({ "action": "when", "title": "x",
                    "when": { "job": { "job_id": "nope" } } }),
            "no job",
        ),
        (
            json!({ "action": "when",
                    "when": { "prs": { "repo": "acme/web", "numbers": [1] } } }),
            "Missing 'title'",
        ),
    ] {
        let result = fx.send("ann", input).await;
        assert!(!result.success, "{why}");
        assert!(result.error.unwrap().contains(why), "{why}");
    }
    assert!(fx.store.promises("ann", None, 10).await.unwrap().is_empty());
}

#[tokio::test]
async fn a_check_job_keeps_its_promise_with_notify_and_then_stops() {
    let fx = fixture().await;
    let mut resolved = (*fx.service.resolved.snapshot()).clone();
    resolved.background.light = Some("small-model".into());
    fx.service.resolved.store(resolved);
    let id = promised(
        &fx.send(
            "ann",
            json!({
                "action": "when",
                "title": "The deploy is live",
                "when": { "check": { "prompt": "Is v2 live on prod?", "every_minutes": 15 } },
                "hours": 2,
            }),
        )
        .await,
    );
    let p = fx.store.promise("ann", id).await.unwrap().unwrap();
    let job = fx
        .scheduler
        .get_job(p.job_id.as_deref().expect("its check job"))
        .await
        .expect("the job is kept");
    assert_eq!(job.creator_identity_id.as_deref(), Some("ann"));
    assert_eq!(job.alarm.ring, Some(false));
    assert_eq!(job.max_runs, Some(9));
    assert_eq!(job.expires_at, Some(p.expires_at));
    let crate::scheduler::JobPayload::AgentTurn {
        message,
        agent_owns_delivery,
        model,
        max_rounds,
        ..
    } = &job.payload
    else {
        panic!("an agent turn")
    };
    assert!(*agent_owns_delivery);
    assert_eq!(
        (model.clone(), *max_rounds),
        (Some("small-model".to_string()), Some(8)),
        "each look runs on the light model, in a few rounds at most"
    );
    assert!(message.contains(&format!("promise:{id}")), "{message}");
    assert_eq!(
        p.next_at, p.created_at,
        "the poller looks that its job still checks"
    );

    let key = format!("promise:{id}");
    let told = fx
        .send(
            "ann",
            json!({ "title": "anything", "body": "v2.3 is live", "key": key }),
        )
        .await;
    assert_eq!(status(&told).0, "delivered");
    let kept = fx.store.promise("ann", id).await.unwrap().unwrap();
    assert_eq!(kept.state, PromiseState::Told);
    let [message] = fx.notifications("ann").try_into().unwrap();
    let shown = message.desk.unwrap().notification.unwrap();
    assert_eq!(Some(shown.id), kept.notice_id);
    assert_eq!(shown.title, "The deploy is live");
    assert!(shown.body.contains("v2.3 is live"));
    assert!(
        fx.scheduler.get_job(&job.id).await.is_none(),
        "its check stops"
    );

    let late = fx
        .send("ann", json!({ "title": "again", "key": key }))
        .await;
    assert!(!late.success);
    assert!(late.error.unwrap().contains("ended already"));
    let not_theirs = fx
        .send("bob", json!({ "title": "again", "key": key }))
        .await;
    assert!(!not_theirs.success, "never another person's promise");
    assert_eq!(fx.notifications("ann").len(), 1);
}

/// A promise on a job counts the runs it waits past as every replica's
/// shared store has them, not as this replica last loaded them: a run
/// another replica made before the promise never tells it.
#[tokio::test]
async fn when_a_job_runs_counts_the_runs_another_replica_made() {
    let (scheduler, jobs) = crate::scheduler::tests::follower().await;
    let store: Arc<dyn NoticeStore> = Arc::new(MemoryNotices::default());
    let tool = NotifyTool::new(Arc::clone(&scheduler), Arc::clone(&store));
    let id = scheduler
        .add_job_owned(
            "nightly",
            None,
            crate::scheduler::tests::hourly(),
            crate::scheduler::tests::reminder_payload(),
            Some("ann".into()),
            None,
        )
        .await
        .unwrap();
    let mut peer = scheduler.get_job(&id).await.unwrap();
    peer.run_count = 7;
    jobs.merge(&peer, &["run_count"]);
    assert_eq!(scheduler.get_job(&id).await.unwrap().run_count, 0);

    let made = CURRENT_USER_ID
        .scope(
            "ann".into(),
            tool.execute(json!({
                "action": "when",
                "title": "Nightly ran",
                "when": { "job": { "job_id": id } },
            })),
        )
        .await
        .unwrap();
    let p = store
        .promise("ann", promised(&made))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        p.condition,
        Condition::Job {
            job_id: id,
            runs: 7
        }
    );
}

/// Every promise's ending passes the hourly limit, so making one counts as
/// the notification its ending is: "promise, then tell it" in a loop can't
/// get round the limit, and a promise kept is never counted twice.
#[tokio::test]
async fn promising_and_telling_in_a_loop_stays_within_the_hourly_limit() {
    let fx = fixture().await;
    let per_hour = NoticePrefs::default().per_hour as usize;
    let check = |title: String| {
        json!({
            "action": "when",
            "title": title,
            "when": { "check": { "prompt": "Is it true?" } },
        })
    };
    for n in 0..per_hour {
        let key = promises::key(promised(&fx.send("ann", check(format!("Round {n}"))).await));
        let told = fx.send("ann", json!({ "title": "true", "key": key })).await;
        assert_eq!(status(&told).0, "delivered", "its ending is exempt");
    }
    assert_eq!(fx.notifications("ann").len(), per_hour);
    let over = fx.send("ann", check("One more".into())).await;
    assert!(
        !over.success
            && over
                .error
                .as_deref()
                .is_some_and(|e| e.contains("hourly limit")),
        "{:?}",
        over.error
    );
    let after = fx.send("ann", json!({ "title": "and this" })).await;
    assert_eq!(status(&after).0, "limited");
    assert_eq!(fx.notifications("ann").len(), per_hour);
}

#[tokio::test]
async fn an_agent_keeps_at_most_so_many_promises_waiting_for_one_person() {
    let fx = fixture().await;
    fx.prefer(
        "ann",
        NoticePrefs {
            per_hour: crate::notices::MAX_PER_HOUR,
            ..NoticePrefs::default()
        },
    )
    .await;
    let merged = |n: usize| {
        json!({
            "action": "when",
            "title": format!("Merged {n}"),
            "when": { "prs": { "repo": "acme/web", "numbers": [n + 1] } },
        })
    };
    for n in 0..MAX_WAITING {
        promised(&fx.send("ann", merged(n)).await);
    }
    let over = fx.send("ann", merged(MAX_WAITING)).await;
    assert!(!over.success);
    assert!(over.error.unwrap().contains("the most at once"));
    promised(&fx.send("ann", merged(0)).await);
    promised(&fx.send("bob", when_merged("Theirs")).await);
}
