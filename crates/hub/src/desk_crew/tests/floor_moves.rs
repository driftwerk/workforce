//! What waits on the person outside agents' turns says the floor moved, as
//! it comes and as it goes.

use std::sync::atomic::{AtomicUsize, Ordering};

use tokio::sync::broadcast;
use workforce_desk::line::{Asked, LineKind};
use workforce_desk::model::DeskEvent;

use super::super::floor_moves::floor_moves_loop;
use super::plans::proposed;
use super::*;

/// How often the floor was said to move, `events` heard.
pub(super) fn counting(events: broadcast::Receiver<DeskEvent>) -> Arc<AtomicUsize> {
    let moves = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&moves);
    tokio::spawn(floor_moves_loop(
        events,
        CancellationToken::new(),
        move || {
            counted.fetch_add(1, Ordering::SeqCst);
        },
    ));
    moves
}

/// Waits until the floor was said to move since `was`.
pub(super) async fn moved(moves: &AtomicUsize, was: usize, what: &str) {
    eventually(what, async || {
        (moves.load(Ordering::SeqCst) > was).then_some(())
    })
    .await;
}

/// How often, once what already happened was heard.
pub(super) async fn settled(moves: &AtomicUsize) -> usize {
    tokio::time::sleep(Duration::from_millis(300)).await;
    moves.load(Ordering::SeqCst)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_sessions_question_to_the_person_moves_the_floor_as_it_is_asked_and_set_aside() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let s = new_session(&d, dir.path(), "acme-web").await;
        let moves = counting(d.events());
        let was = settled(&moves).await;
        let asked = d
            .line_call(
                s.id,
                "ask",
                &json!({"to": "you", "text": "Which branch?", "wait_seconds": 60}),
                Some(Duration::from_millis(10)),
            )
            .await
            .unwrap();
        moved(&moves, was, "the question said").await;
        let was = settled(&moves).await;
        let ask = serde_json::from_value(asked["id"].clone()).unwrap();
        let set = d.line_dismiss(ask).await.unwrap();
        assert_eq!(
            (set.kind, set.asked),
            (LineKind::Ask, Some(Asked::Dismissed))
        );
        moved(&moves, was, "its going said").await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_plan_to_approve_moves_the_floor() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let moves = counting(d.events());
        proposed(&d, dir.path(), 1).await;
        moved(&moves, 0, "the plan said").await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn letting_an_agent_hand_requests_moves_the_floor_and_one_not_linked_does_not() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let rule = workforce_desk::knows::Rule::new(&[], false, Default::default()).unwrap();
        d.store()
            .knows_rule_put("local/desk", &rule, chrono::Utc::now())
            .await
            .unwrap();
        let moves = counting(d.events());
        let was = settled(&moves).await;
        assert!(!d.hand_say("local/scout", true).await.unwrap());
        assert_eq!(settled(&moves).await, was);
        assert!(d.hand_say("local/desk", false).await.unwrap());
        moved(&moves, was, "the decision said").await;
    })
    .await;
}

#[tokio::test]
async fn missed_events_move_the_floor_and_a_windows_own_do_not() {
    let spend = || DeskEvent::Spend {
        session: uuid::Uuid::new_v4(),
    };
    let (events, heard) = broadcast::channel(2);
    for _ in 0..5 {
        events.send(spend()).unwrap();
    }
    let moves = counting(heard);
    moved(&moves, 0, "what was missed said").await;
    events.send(spend()).unwrap();
    assert_eq!(
        settled(&moves).await,
        1,
        "once, and none for what is no need"
    );
    events
        .send(DeskEvent::Removed {
            id: uuid::Uuid::new_v4(),
        })
        .unwrap();
    moved(&moves, 1, "a session's end said").await;
    let was = settled(&moves).await;
    let set = |key: &str| events.send(DeskEvent::Setting { key: key.into() });
    set("memory_paused").unwrap();
    assert_eq!(settled(&moves).await, was, "a setting is no need");
    set("hand:local/desk").unwrap();
    moved(&moves, was, "what an agent asks said").await;
    for kind in [Kind::NeedsYou, Kind::Resumed] {
        let was = settled(&moves).await;
        let note = workforce_desk::crew::Event::new(
            kind,
            workforce_desk::crew::Party::desk(),
            None,
            "acme-web is waiting for you",
        );
        events
            .send(DeskEvent::Activity {
                event: Box::new(note),
            })
            .unwrap();
        moved(&moves, was, "a session that stopped, or went on, said").await;
    }
}
