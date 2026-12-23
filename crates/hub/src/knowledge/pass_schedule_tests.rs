//! DW-1004: the pass is due by when the last one completed, across restarts
//! and replicas, not by when a hub booted.

use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, TimeZone, Utc};

use super::*;
use crate::knowledge::global_index::PassReport;
use crate::knowledge::pass_state::PassRunOutcome;

const INTERVAL: Duration = Duration::from_secs(4 * 60 * 60);

fn mins(n: i64) -> chrono::Duration {
    chrono::Duration::minutes(n)
}

fn t0() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 23, 2, 35, 0).unwrap()
}

/// A clock the test moves.
#[derive(Clone)]
struct TestClock(Arc<parking_lot::Mutex<DateTime<Utc>>>);

impl TestClock {
    fn at(t: DateTime<Utc>) -> Self {
        Self(Arc::new(parking_lot::Mutex::new(t)))
    }
    fn set(&self, t: DateTime<Utc>) {
        *self.0.lock() = t;
    }
    fn clock(&self) -> Clock {
        let inner = Arc::clone(&self.0);
        Arc::new(move || *inner.lock())
    }
}

/// A replica: its own schedule over its own handle on the shared slot, as a
/// freshly booted hub has.
fn replica(slot: Arc<dyn PassSlot>, clock: &TestClock) -> PassSchedule {
    PassSchedule::with_clock(slot, INTERVAL, clock.clock())
}

fn report() -> PassReport {
    PassReport {
        mode: "incremental",
        target_count: 0,
        duration_ms: 0,
        targets: vec![],
    }
}

/// A pass that counts its runs and completes.
async fn completes(runs: &AtomicUsize) -> Result<PassRunOutcome> {
    runs.fetch_add(1, Ordering::SeqCst);
    Ok(PassRunOutcome::Completed(report()))
}

/// A pass that counts its runs and fails.
async fn fails(runs: &AtomicUsize) -> Result<PassRunOutcome> {
    runs.fetch_add(1, Ordering::SeqCst);
    Err(eyre::eyre!("enumerating targets failed"))
}

/// Runs `test` with two handles on one Postgres slot (two replicas), the
/// telemetry tables made; passes over only when Postgres tests are skipped.
async fn with_postgres<F, Fut>(test: F)
where
    F: FnOnce(Arc<dyn PassSlot>, Arc<dyn PassSlot>) -> Fut,
    Fut: Future<Output = ()>,
{
    use workforce_common::telemetry_postgres::PostgresTelemetryStore;
    let ran = Arc::new(AtomicBool::new(false));
    let reached = Arc::clone(&ran);
    workforce_postgres::test_support::with_test_pool(
        PostgresTelemetryStore::build_pool,
        |pool| async move {
            let a: Arc<dyn PassSlot> = PostgresPassSlot::with_pool(pool.clone()).await.unwrap();
            let b: Arc<dyn PassSlot> = PostgresPassSlot::with_pool(pool).await.unwrap();
            test(a, b).await;
            reached.store(true, Ordering::SeqCst);
        },
    )
    .await;
    assert!(ran.load(Ordering::SeqCst) || std::env::var("WORKFORCE_SKIP_POSTGRES_TESTS").is_ok());
}

/// A pass completed by one replica, then both replaced: the new hub runs
/// the next as soon as it is due, not a full interval after its boot.
#[tokio::test(flavor = "multi_thread")]
async fn a_restart_does_not_put_off_a_pass_that_is_due() {
    with_postgres(|slot_a, slot_b| async move {
        let clock = TestClock::at(t0());
        let runs = AtomicUsize::new(0);
        let a = replica(slot_a, &clock);
        assert!(matches!(
            a.tick(true, || completes(&runs)).await,
            Tick::Completed(_)
        ));
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        drop(a);

        // A new hub booted 3h59m later: not yet due.
        clock.set(t0() + mins(4 * 60 - 1));
        let b = replica(slot_b, &clock);
        assert!(matches!(
            b.tick(true, || completes(&runs)).await,
            Tick::NotDue
        ));
        // Its first check once due runs one, though it booted a minute ago.
        clock.set(t0() + mins(4 * 60 + 1));
        assert!(matches!(
            b.tick(true, || completes(&runs)).await,
            Tick::Completed(_)
        ));
        assert_eq!(runs.load(Ordering::SeqCst), 2);
    })
    .await;
}

/// A restart minutes after a pass starts none.
#[tokio::test(flavor = "multi_thread")]
async fn a_restart_shortly_after_a_pass_does_not_start_another() {
    with_postgres(|slot_a, slot_b| async move {
        let clock = TestClock::at(t0());
        let runs = AtomicUsize::new(0);
        let a = replica(slot_a, &clock);
        assert!(matches!(
            a.tick(true, || completes(&runs)).await,
            Tick::Completed(_)
        ));
        drop(a);

        clock.set(t0() + mins(5));
        let b = replica(slot_b, &clock);
        assert!(matches!(
            b.tick(true, || completes(&runs)).await,
            Tick::NotDue
        ));
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        assert_eq!(
            b.slot.state().await.unwrap().last_completed_at,
            Some(t0()),
            "the completed pass is what the new hub reads",
        );
    })
    .await;
}

/// Leadership moves from A to B between passes: B runs the next when due.
#[tokio::test(flavor = "multi_thread")]
async fn a_change_of_leader_does_not_skip_a_pass() {
    with_postgres(|slot_a, slot_b| async move {
        let clock = TestClock::at(t0());
        let runs = AtomicUsize::new(0);
        let a = replica(slot_a, &clock);
        let b = replica(slot_b, &clock);
        assert!(matches!(
            a.tick(true, || completes(&runs)).await,
            Tick::Completed(_)
        ));
        assert!(matches!(
            b.tick(false, || completes(&runs)).await,
            Tick::NotLeader
        ));

        clock.set(t0() + mins(4 * 60 + 1));
        assert!(matches!(
            a.tick(false, || completes(&runs)).await,
            Tick::NotLeader
        ));
        assert!(matches!(
            b.tick(true, || completes(&runs)).await,
            Tick::Completed(_)
        ));
        assert_eq!(runs.load(Ordering::SeqCst), 2);
    })
    .await;
}

/// While one replica's pass runs, the other starts none, even as leader.
#[tokio::test(flavor = "multi_thread")]
async fn one_pass_at_a_time_across_the_fleet() {
    with_postgres(|slot_a, slot_b| async move {
        let clock = TestClock::at(t0());
        let runs_a = AtomicUsize::new(0);
        let runs_b = AtomicUsize::new(0);
        let a = replica(slot_a, &clock);
        let b = replica(slot_b, &clock);
        let (b_ref, clock_ref, runs_a_ref, runs_b_ref) = (&b, &clock, &runs_a, &runs_b);
        let tick = a
            .tick(true, move || async move {
                runs_a_ref.fetch_add(1, Ordering::SeqCst);
                clock_ref.set(t0() + mins(9));
                assert!(matches!(
                    b_ref.tick(true, || completes(runs_b_ref)).await,
                    Tick::NotDue
                ));
                Ok(PassRunOutcome::Completed(report()))
            })
            .await;
        assert!(matches!(tick, Tick::Completed(_)));
        assert_eq!(runs_a.load(Ordering::SeqCst), 1);
        assert_eq!(runs_b.load(Ordering::SeqCst), 0);
        // Completed at t0+9m: B's next check starts none either.
        assert!(matches!(
            b.tick(true, || completes(&runs_b)).await,
            Tick::NotDue
        ));
        assert_eq!(runs_b.load(Ordering::SeqCst), 0);
    })
    .await;
}

/// A failed pass is not counted, and is retried after the backoff, not at
/// the next check.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_pass_is_not_completed_and_does_not_retry_at_once() {
    with_postgres(|slot_a, slot_b| async move {
        let clock = TestClock::at(t0());
        let runs = AtomicUsize::new(0);
        let a = replica(slot_a, &clock);
        assert!(matches!(
            a.tick(true, || fails(&runs)).await,
            Tick::Failed(_)
        ));
        assert_eq!(a.slot.state().await.unwrap().last_completed_at, None);

        let b = replica(slot_b, &clock);
        clock.set(t0() + mins(1));
        assert!(matches!(
            a.tick(true, || completes(&runs)).await,
            Tick::NotDue
        ));
        assert!(matches!(
            b.tick(true, || completes(&runs)).await,
            Tick::NotDue
        ));
        assert_eq!(runs.load(Ordering::SeqCst), 1);

        clock.set(t0() + chrono_dur(RETRY_AFTER) + chrono::Duration::seconds(1));
        assert!(matches!(
            b.tick(true, || completes(&runs)).await,
            Tick::Completed(_)
        ));
        assert_eq!(runs.load(Ordering::SeqCst), 2);
    })
    .await;
}

/// A hub that died mid-pass holds the slot until its lease runs out; then
/// the next leader runs the pass, and the dead claim can no longer renew.
#[tokio::test(flavor = "multi_thread")]
async fn an_interrupted_pass_is_claimed_again_once_its_lease_runs_out() {
    with_postgres(|slot_a, slot_b| async move {
        let lease = chrono_dur(LEASE);
        assert!(slot_a
            .claim("dead", t0(), t0() + lease, t0() - chrono_dur(INTERVAL))
            .await
            .unwrap());

        let clock = TestClock::at(t0() + lease - chrono::Duration::seconds(1));
        let runs = AtomicUsize::new(0);
        let b = replica(slot_b, &clock);
        assert!(matches!(
            b.tick(true, || completes(&runs)).await,
            Tick::NotDue
        ));
        clock.set(t0() + lease + chrono::Duration::seconds(1));
        assert!(matches!(
            b.tick(true, || completes(&runs)).await,
            Tick::Completed(_)
        ));
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        assert!(!slot_a.renew("dead", t0() + lease * 2).await.unwrap());
        assert_eq!(
            slot_a.state().await.unwrap().last_completed_at,
            Some(t0() + lease + chrono::Duration::seconds(1)),
        );
    })
    .await;
}

/// Without Postgres: a restart reads when the last pass completed from the
/// file, so it neither starts one too soon nor puts a due one off.
#[tokio::test]
async fn a_hub_without_postgres_keeps_the_time_across_restarts() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("knowledge").join("pass_slot.json");
    let clock = TestClock::at(t0());
    let runs = AtomicUsize::new(0);

    let first = replica(Arc::new(LocalPassSlot::open(path.clone()).unwrap()), &clock);
    assert!(matches!(
        first.tick(true, || completes(&runs)).await,
        Tick::Completed(_)
    ));
    drop(first);

    clock.set(t0() + mins(5));
    let second = replica(Arc::new(LocalPassSlot::open(path.clone()).unwrap()), &clock);
    assert!(matches!(
        second.tick(true, || completes(&runs)).await,
        Tick::NotDue
    ));
    drop(second);

    clock.set(t0() + mins(4 * 60 + 1));
    let third = replica(Arc::new(LocalPassSlot::open(path).unwrap()), &clock);
    assert!(matches!(
        third.tick(true, || completes(&runs)).await,
        Tick::Completed(_)
    ));
    assert_eq!(runs.load(Ordering::SeqCst), 2);
}

/// Without Postgres a failed pass backs off too.
#[tokio::test]
async fn a_hub_without_postgres_backs_off_after_a_failed_pass() {
    let dir = tempfile::tempdir().unwrap();
    let clock = TestClock::at(t0());
    let runs = AtomicUsize::new(0);
    let hub = replica(
        Arc::new(LocalPassSlot::open(dir.path().join("pass_slot.json")).unwrap()),
        &clock,
    );
    assert!(matches!(
        hub.tick(true, || fails(&runs)).await,
        Tick::Failed(_)
    ));
    clock.set(t0() + mins(1));
    assert!(matches!(
        hub.tick(true, || completes(&runs)).await,
        Tick::NotDue
    ));
    clock.set(t0() + chrono_dur(RETRY_AFTER) + chrono::Duration::seconds(1));
    assert!(matches!(
        hub.tick(true, || completes(&runs)).await,
        Tick::Completed(_)
    ));
    assert_eq!(runs.load(Ordering::SeqCst), 2);
}

/// A draining hub stops its pass and frees the slot once the repo lease it
/// leaves would be stale: the next leader runs one then rather than waiting
/// out the 10-minute claim, and nothing is counted.
#[tokio::test(flavor = "multi_thread")]
async fn a_draining_hub_frees_the_slot_for_the_next_leader() {
    with_postgres(|slot_a, slot_b| async move {
        let clock = TestClock::at(t0());
        let runs = AtomicUsize::new(0);
        let a = replica(slot_a, &clock);
        let b = replica(slot_b, &clock);
        // The drain begins once the pass is running.
        let (drain, drained) = tokio::sync::oneshot::channel::<()>();
        let tick = a
            .tick_until(
                true,
                async move {
                    let _ = drained.await;
                },
                move || async move {
                    let _ = drain.send(());
                    std::future::pending::<Result<PassRunOutcome>>().await
                },
            )
            .await;
        assert!(matches!(tick, Tick::Stopped));
        assert_eq!(a.slot.state().await.unwrap().last_completed_at, None);

        // Not while the stopped pass's repo lease may still be fresh.
        clock.set(t0() + mins(1));
        assert!(matches!(
            b.tick(true, || completes(&runs)).await,
            Tick::NotDue
        ));
        clock.set(t0() + chrono_dur(DRAIN_HANDOFF) + chrono::Duration::seconds(1));
        assert!(matches!(
            b.tick(true, || completes(&runs)).await,
            Tick::Completed(_)
        ));
        assert_eq!(runs.load(Ordering::SeqCst), 1);
    })
    .await;
}

/// A hub already draining when its check comes claims nothing and starts
/// no pass, so the next leader is not put off.
#[tokio::test]
async fn a_hub_already_draining_claims_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let slot: Arc<dyn PassSlot> =
        Arc::new(LocalPassSlot::open(dir.path().join("pass_slot.json")).unwrap());
    let clock = TestClock::at(t0());
    let runs = AtomicUsize::new(0);
    let hub = replica(Arc::clone(&slot), &clock);
    let tick = hub
        .tick_until(true, std::future::ready(()), || completes(&runs))
        .await;
    assert!(matches!(tick, Tick::Stopped));
    assert_eq!(runs.load(Ordering::SeqCst), 0);
    assert_eq!(slot.state().await.unwrap(), SlotState::default());
}
