//! A boss's own turns stopped as a runaway are asked of the person at once,
//! with Resume (DW-758, 24 Nov: a boss switched to ChatGPT was stopped at
//! "62× its usual" and stayed paused for hours, nobody told).
//!
//! - However the stop was made, the person is asked once, in the DM.
//! - Resume, answered by Desk, lets the boss's own turns go on at once.
//! - Left, it stays stopped; its ask closes once the stop ends, released or
//!   lapsed; parked, it and a plan-limit ask close all the same.
//! - The boss never settles it, nor a plan-limit or plan-ending ask.

use workforce_common::work_use::Work;
use workforce_desk::open_item::{ClosedBy, NewItem, OpenItem, OpenKind, OpenState};

use super::holds::call;
use super::plans::{hub_with, proposed, ACTS};
use super::*;

const WHY: &str = "Desk's own turns began 400 turns in the last hour. I've paused it.";

/// A running crew on a hub, its model, and a person of their own whose
/// boss's own turns nothing else shares.
async fn crew_for(
    dir: &Path,
    pool: workforce_postgres::PostgresPool,
) -> (
    Arc<AgentService>,
    Arc<CrewHub>,
    Desk,
    Work,
    wiremock::MockServer,
) {
    let (overseer, state, d, llm) = hub_with(dir, pool, ACTS).await;
    let crew = CrewHub::start(
        Arc::clone(&state),
        d.clone(),
        FAST,
        CancellationToken::new(),
    );
    let owner = uuid::Uuid::new_v4().to_string();
    let work = Work::boss(overseer.agent_id.as_str(), &owner, "Desk");
    (overseer, crew, d, work, llm)
}

/// One of the boss's own wakes for `work`'s person. Whether it ran.
async fn own_wake(crew: &CrewHub, overseer: &Arc<AgentService>, work: &Work) -> bool {
    wake_on(crew, overseer, work, "Notices: DES-1 is waiting.").await
}

/// The boss's own wake on `prompt` for `work`'s person. Whether it ran.
async fn wake_on(crew: &CrewHub, overseer: &Arc<AgentService>, work: &Work, prompt: &str) -> bool {
    crew.run_turn_with(
        overseer,
        owner_of(work),
        DESK_CHANNEL,
        prompt,
        0,
        None,
        None,
        None,
        None,
    )
    .await
    .is_ok()
}

/// The asks about `work`'s stops, open or not.
async fn asks(d: &Desk, work: &Work) -> Vec<OpenItem> {
    d.store()
        .items_keyed_from(&format!("runaway:{}:", work.key))
        .await
        .unwrap()
}

fn owner_of(work: &Work) -> &str {
    work.key.rsplit(':').next().unwrap()
}

/// The boss's DM with `work`'s person, the latest, where its posts go.
fn dm_of(overseer: &AgentService, work: &Work) -> Vec<String> {
    overseer
        .sessions
        .find(DESK_CHANNEL, owner_of(work))
        .unwrap()
        .map(|dm| dm.messages.into_iter().map(|m| m.content).collect())
        .unwrap_or_default()
}

fn told(overseer: &AgentService, work: &Work) -> usize {
    dm_of(overseer, work)
        .iter()
        .filter(|m| {
            m.starts_with(
                "**Needs you.** I paused Desk's own turns for using far more of your plan than usual.",
            )
        })
        .count()
}

/// A stop another check made (its first word taken) is still asked of the
/// person, once however often the boss wakes; Resume lets it go on at once,
/// and never reaches the boss.
#[tokio::test(flavor = "multi_thread")]
async fn a_boss_stopped_as_a_runaway_is_asked_once_and_resumed_by_the_person() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (overseer, crew, d, work, _llm) = crew_for(dir.path(), pool).await;
        let guard = overseer.cost_governor.plan_guard();
        guard.stop(&work.key, WHY.into(), chrono::Utc::now());
        assert!(!own_wake(&crew, &overseer, &work).await, "stopped");
        eventually("the person asked", async || {
            (told(&overseer, &work) == 1).then_some(())
        })
        .await;
        assert!(!own_wake(&crew, &overseer, &work).await);
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(told(&overseer, &work), 1, "asked once");
        let asked = asks(&d, &work).await;
        assert_eq!(asked.len(), 1);
        let ask = &asked[0];
        assert!(
            ask.text
                .starts_with(&format!("{WHY} It goes on by itself at "))
                && ask.text.ends_with(", or now if you resume it."),
            "{}",
            ask.text
        );
        assert_eq!(ask.options, ["Resume now", "Leave it"]);
        assert_eq!(
            ask.cant_decide.as_deref(),
            Some("Only you can resume work the plan guard paused.")
        );
        assert_eq!(
            ask.holding_up.as_deref(),
            Some("Desk's check-ins, notices and wake-ups")
        );
        let by_boss = call(
            &crew,
            "crew.close_item",
            json!({"item_id": ask.id.to_string(), "answer": "Resume now"}),
        )
        .await;
        assert_eq!(
            by_boss.error.as_deref(),
            Some("Only the person settles this.")
        );
        assert!(guard.is_stopped(&work.key), "the boss resumed nothing");
        assert_eq!(
            crew.answer_item(ask.id, "Resume now").await.unwrap(),
            "Resumed: it goes on with its next check-in or notice."
        );
        assert!(!guard.is_stopped(&work.key));
        assert!(own_wake(&crew, &overseer, &work).await, "goes on");
        assert!(
            !dm_of(&overseer, &work)
                .iter()
                .any(|m| m.contains("”: Resume now")),
            "the answer is Desk's, never the boss's"
        );
        assert_eq!(
            crew.answer_item(ask.id, "Leave it").await,
            Err(workforce_desk::crew::ItemRefused::Closed),
            "settled once"
        );
    })
    .await;
}

/// Left, the boss stays stopped, told when it goes on; a newer stop is
/// asked anew, and its ask closes once the stop ends.
#[tokio::test(flavor = "multi_thread")]
async fn a_boss_left_stopped_stays_stopped_and_its_ask_closes_when_the_stop_ends() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (overseer, crew, d, work, _llm) = crew_for(dir.path(), pool).await;
        let guard = overseer.cost_governor.plan_guard();
        let first = guard.stop(&work.key, WHY.into(), chrono::Utc::now());
        assert!(!own_wake(&crew, &overseer, &work).await);
        let ask = eventually("the person asked", async || {
            asks(&d, &work).await.into_iter().next()
        })
        .await;
        let left = crew.answer_item(ask.id, "Leave it").await.unwrap();
        assert!(
            left.starts_with("Left paused: it goes on by itself at "),
            "{left}"
        );
        assert!(guard.is_stopped(&work.key));
        assert!(!own_wake(&crew, &overseer, &work).await);

        let later = first.at + chrono::Duration::seconds(1);
        guard.stop(&work.key, WHY.into(), later);
        assert!(!own_wake(&crew, &overseer, &work).await);
        let newer = eventually("the newer stop asked", async || {
            asks(&d, &work)
                .await
                .into_iter()
                .find(|i| i.state != OpenState::Closed)
        })
        .await;
        assert_ne!(newer.id, ask.id);
        assert_eq!(
            crew.runaway_answer(&ask, "Leave it").as_deref(),
            Some(
                format!(
                    "It's still paused, under a newer stop: it goes on by itself at {}.",
                    super::super::plan_limit::at_time(
                        later + chrono::Duration::hours(1),
                        chrono::Utc::now(),
                        d.timezone()
                    )
                )
                .as_str()
            ),
            "an answer to the older stop"
        );
        guard.release(&work.key);
        let closed = eventually("its ask closed as its stop ended", async || {
            d.store()
                .open_item(newer.id)
                .await
                .unwrap()
                .filter(|i| i.state == OpenState::Closed)
        })
        .await;
        assert_eq!(
            (closed.closed_by, closed.closed_why.as_deref()),
            (Some(ClosedBy::Lapsed), Some("It went on by itself."))
        );
        assert_eq!(
            crew.runaway_answer(&newer, "Leave it").as_deref(),
            Some("It had already gone on.")
        );
    })
    .await;
}

/// A stop a check inside the boss's own turn makes is asked as that turn
/// ends, not at its next wake; one that lapses unanswered closes its ask, and
/// the boss goes on.
#[tokio::test(flavor = "multi_thread")]
async fn a_stop_made_in_a_turn_is_asked_as_it_ends_and_its_ask_closes_as_it_lapses() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (overseer, crew, d, work, llm) = crew_for(dir.path(), pool).await;
        let slow = "Notices: DES-2 is slow.";
        answers_after(&llm, slow, Duration::from_secs(2)).await;
        let turn = {
            let (crew, overseer, work) = (Arc::clone(&crew), Arc::clone(&overseer), work.clone());
            tokio::spawn(async move { wake_on(&crew, &overseer, &work, slow).await })
        };
        eventually("the turn asking the model", async || {
            llm.received_requests()
                .await?
                .iter()
                .any(|r| String::from_utf8_lossy(&r.body).contains(slow))
                .then_some(())
        })
        .await;
        let hold = chrono::Duration::hours(1);
        let stop = overseer.cost_governor.plan_guard().stop(
            &work.key,
            WHY.into(),
            chrono::Utc::now() - hold + chrono::Duration::seconds(4),
        );
        assert!(asks(&d, &work).await.is_empty(), "not asked mid-turn");
        turn.await.unwrap();
        eventually("asked as the turn ended", async || {
            (told(&overseer, &work) == 1).then_some(())
        })
        .await;
        let ask = asks(&d, &work).await.remove(0);
        tokio::time::sleep(
            (stop.until - chrono::Utc::now())
                .to_std()
                .unwrap_or_default(),
        )
        .await;
        let closed = eventually("its ask closed as its stop lapsed", async || {
            d.store()
                .open_item(ask.id)
                .await
                .unwrap()
                .filter(|i| i.state == OpenState::Closed)
        })
        .await;
        assert_eq!(closed.closed_by, Some(ClosedBy::Lapsed));
        assert!(own_wake(&crew, &overseer, &work).await, "goes on");
    })
    .await;
}

/// What the boss's own wake for `work`'s person failed with, and whether
/// that is the person's Stop.
async fn wake_failed(crew: &CrewHub, overseer: &Arc<AgentService>, work: &Work) -> (String, bool) {
    let ran = crew
        .run_turn_with(
            overseer,
            owner_of(work),
            DESK_CHANNEL,
            "Notices: DES-3 is waiting.",
            0,
            None,
            None,
            None,
            None,
        )
        .await;
    match ran {
        Ok(_) => panic!("it ran"),
        Err(e) => (format!("{e:#}"), super::super::deliver::stopped(&e)),
    }
}

/// The boss's DM with `work`'s person, kept: its session's id.
fn dm_kept(overseer: &AgentService, work: &Work) -> String {
    let dm = overseer
        .sessions
        .get_or_create(DESK_CHANNEL, owner_of(work), "desk")
        .unwrap();
    overseer.sessions.save(&dm).unwrap();
    dm.id
}

/// The person's Stop as the plan guard's word on a turn is still being
/// worked out is their Stop, though the guard holds the turn too.
#[tokio::test(flavor = "multi_thread")]
async fn a_turn_stopped_as_the_plan_guard_holds_it_was_stopped() {
    use crate::hub_core::live_turns::Control;
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (overseer, crew, _d, work, _llm) = crew_for(dir.path(), pool.clone()).await;
        let dm = dm_kept(&overseer, &work);
        // Asking the person of the guard's stop waits for the test.
        let items = pool.get().await.unwrap();
        items
            .batch_execute("BEGIN; LOCK TABLE boss_open_items IN EXCLUSIVE MODE")
            .await
            .unwrap();
        let guard = overseer.cost_governor.plan_guard();
        guard.stop(&work.key, WHY.into(), chrono::Utc::now());
        let turn = {
            let (crew, overseer, work) = (Arc::clone(&crew), Arc::clone(&overseer), work.clone());
            tokio::spawn(async move { wake_failed(&crew, &overseer, &work).await })
        };
        // It can't settle yet: a Stop that is still waited for has landed.
        eventually("the Stop landed", async || {
            let stop = overseer.live_turns.apply(&dm, Control::Cancel);
            tokio::time::timeout(Duration::from_millis(200), stop)
                .await
                .is_err()
                .then_some(())
        })
        .await;
        items.batch_execute("COMMIT").await.unwrap();
        let (why, stopped) = turn.await.unwrap();
        assert!(stopped, "{why}");
    })
    .await;
}

/// The person's Stop as a turn is still being set up is their Stop, not a
/// turn that didn't run.
#[tokio::test(flavor = "multi_thread")]
async fn a_turn_stopped_as_it_is_set_up_was_stopped() {
    use crate::hub_core::live_turns::{Applied, Control};
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (overseer, crew, _d, work, llm) = crew_for(dir.path(), pool).await;
        let dm = dm_kept(&overseer, &work);
        // Stopped as soon as it is live, long before it is set up.
        let stop = {
            let overseer = Arc::clone(&overseer);
            tokio::spawn(async move {
                while matches!(
                    overseer.live_turns.apply(&dm, Control::Cancel).await,
                    Applied::NotLive
                ) {
                    tokio::task::yield_now().await;
                }
            })
        };
        let (why, stopped) = wake_failed(&crew, &overseer, &work).await;
        assert!(stopped, "{why}");
        stop.await.unwrap();
        let asked = llm.received_requests().await.unwrap();
        let ran = asked
            .iter()
            .any(|r| String::from_utf8_lossy(&r.body).contains("DES-3 is waiting"));
        assert!(!ran, "stopped only once it ran");
    })
    .await;
}

/// What only the person settles (a runaway stop, a plan-limit pause, a
/// plan's ending) the boss can't close, with an answer or without.
#[tokio::test(flavor = "multi_thread")]
async fn the_boss_never_settles_what_only_the_person_can() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (overseer, crew, d, work, _llm) = crew_for(dir.path(), pool).await;
        let plan = uuid::Uuid::new_v4();
        let now = chrono::Utc::now();
        let stop = overseer
            .cost_governor
            .plan_guard()
            .stop(&work.key, WHY.into(), now);
        for key in [
            format!(
                "runaway:{}:{}",
                work.key,
                stop.at.timestamp_nanos_opt().unwrap()
            ),
            workforce_desk::plan::limit_key(plan, now, now + chrono::Duration::days(2)),
            workforce_desk::plan::ending_key(plan, workforce_desk::plan::Ending::End),
        ] {
            let mut new = NewItem::ask("desk", OpenKind::Ask, None, "Settle this?");
            new.dedupe_key = key.clone();
            let item = match d.store().item_open(&new).await.unwrap() {
                workforce_desk::open_item_store::Opened::New(i)
                | workforce_desk::open_item_store::Opened::Again(i) => i,
            };
            for input in [json!({"answer": "Yes"}), json!({"why": "It's done."})] {
                let mut input = input;
                input["item_id"] = json!(item.id.to_string());
                let refused = call(&crew, "crew.close_item", input).await;
                assert_eq!(
                    refused.error.as_deref(),
                    Some("Only the person settles this."),
                    "{key}"
                );
            }
            let kept = d.store().open_item(item.id).await.unwrap().unwrap();
            assert!(
                kept.closed_by.is_none_or(|by| by == ClosedBy::Lapsed),
                "{key}: {:?}",
                kept.closed_by
            );
        }
    })
    .await;
}

/// Parked asks the person never answered close as what held them ends: a
/// runaway's when its stop is released, a plan limit's when its plan isn't
/// paused by the limit.
#[tokio::test(flavor = "multi_thread")]
async fn parked_runaway_and_plan_limit_asks_close_when_what_held_them_ends() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (overseer, crew, d, work, _llm) = crew_for(dir.path(), pool).await;
        let guard = overseer.cost_governor.plan_guard();
        guard.stop(&work.key, WHY.into(), chrono::Utc::now());
        assert!(!own_wake(&crew, &overseer, &work).await);
        let runaway = eventually("the runaway asked", async || {
            asks(&d, &work).await.into_iter().next()
        })
        .await;
        let plan = proposed(&d, dir.path(), 1).await.summary.plan.id;
        let now = chrono::Utc::now();
        let mut new = NewItem::ask(
            "desk",
            OpenKind::Ask,
            None,
            "“Make the suite green” is paused.",
        );
        new.dedupe_key =
            workforce_desk::plan::limit_key(plan, now, now + chrono::Duration::days(2));
        new.options = vec!["Raise to 95%".into(), "Keep".into()];
        let limit = match d.store().item_open(&new).await.unwrap() {
            workforce_desk::open_item_store::Opened::New(i)
            | workforce_desk::open_item_store::Opened::Again(i) => i,
        };
        for id in [runaway.id, limit.id] {
            d.store()
                .item_said(id, chrono::Utc::now(), true)
                .await
                .unwrap();
        }
        assert_eq!(
            d.store()
                .open_item(runaway.id)
                .await
                .unwrap()
                .unwrap()
                .state,
            OpenState::Parked
        );
        guard.release(&work.key);
        for (id, why) in [
            (runaway.id, "It went on by itself."),
            (
                limit.id,
                "“Make the suite green” isn't paused by the plan limit any more.",
            ),
        ] {
            let closed = eventually("the parked ask closed", async || {
                d.store()
                    .open_item(id)
                    .await
                    .unwrap()
                    .filter(|i| i.state == OpenState::Closed)
            })
            .await;
            assert_eq!(
                (closed.closed_by, closed.closed_why.as_deref()),
                (Some(ClosedBy::Lapsed), Some(why))
            );
        }
    })
    .await;
}
