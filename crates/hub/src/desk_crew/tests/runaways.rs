//! A boss's own turns stopped as a runaway are asked of the person at once,
//! with Resume (DW-758, 24 Nov: a boss switched to ChatGPT was stopped at
//! "62× its usual" and stayed paused for hours, nobody told).
//!
//! - However the stop was made, the person is asked once, in the DM.
//! - Resume, answered by Desk, lets the boss's own turns go on at once.
//! - Left, it stays stopped; its ask closes once the stop ends.

use workforce_common::work_use::Work;
use workforce_desk::open_item::{ClosedBy, OpenItem, OpenState};

use super::plans::{hub_with, ACTS};
use super::*;

const WHY: &str = "Desk's own turns began 400 turns in the last hour. I've paused it.";

/// A running crew on a hub, and a person of their own whose boss's own
/// turns nothing else shares.
async fn crew_for(
    dir: &Path,
    pool: workforce_postgres::PostgresPool,
) -> (Arc<AgentService>, Arc<CrewHub>, Desk, Work) {
    let (overseer, state, d, _llm) = hub_with(dir, pool, ACTS).await;
    let crew = CrewHub::start(
        Arc::clone(&state),
        d.clone(),
        FAST,
        CancellationToken::new(),
    );
    let owner = uuid::Uuid::new_v4().to_string();
    let work = Work::boss(overseer.agent_id.as_str(), &owner, "Desk");
    (overseer, crew, d, work)
}

/// One of the boss's own wakes for `work`'s person. Whether it ran.
async fn own_wake(crew: &CrewHub, overseer: &Arc<AgentService>, work: &Work) -> bool {
    crew.run_turn_with(
        overseer,
        owner_of(work),
        DESK_CHANNEL,
        "Notices: DES-1 is waiting.",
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
        let (overseer, crew, d, work) = crew_for(dir.path(), pool).await;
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
        let (overseer, crew, d, work) = crew_for(dir.path(), pool).await;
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
    })
    .await;
}
