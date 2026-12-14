//! A close the person asked their boss for happens (DW-868): the boss
//! tried five times to close a session the person asked it to clean up,
//! refused each time for what only its own judgement holds a session for
//! (a turn that ended minutes ago, a question to the person they had
//! already answered, a hold on their directive), then told them to close
//! it by hand.
//!
//! - Asked by the person, a session closes whatever its own close would
//!   wait for, and what it waited on them for closes with it.
//! - Mid-turn, it closes by itself once the turn ends.
//! - With no names, a cleanup closes every session the boss runs whose
//!   turn is over, and says what became of each.
//! - The boss settles a question the person answered anywhere.

use super::conversing::{conversing, with_stores, Boss};
use super::*;
use uuid::Uuid;
use workforce_desk::charge::How;
use workforce_desk::crew::Party;
use workforce_desk::hold_store::{Hold, Until};
use workforce_desk::model::{SessionState, SessionView};
use workforce_desk::open_item::{NewItem, OpenKind};

/// A session in `dir` the boss started, its turn just ended.
async fn rested(b: &Boss, base: &Path, name: &str) -> SessionView {
    let s = new_session(&b.d, base, name).await;
    let url = hook_url(base, s.id).await;
    hook(
        &url,
        json!({"hook_event_name": "SessionStart", "session_id": format!("cc-{name}")}),
    )
    .await;
    let boss = Party::manager("desk", &super::super::name_of(&b.overseer));
    b.d.take_on(s.id, &boss, How::Started, &Default::default(), &By::you())
        .await
        .unwrap();
    hook(
        &url,
        json!({"hook_event_name": "Stop", "last_assistant_message": "Shipped it."}),
    )
    .await;
    eventually("its turn to end", async || {
        b.d.view(s.id)
            .ok()
            .filter(|v| v.state == SessionState::Done)
    })
    .await
}

/// `s`, its next turn under way.
async fn working(b: &Boss, base: &Path, s: &SessionView) {
    hook(
        &hook_url(base, s.id).await,
        json!({"hook_event_name": "UserPromptSubmit", "prompt": "one more check"}),
    )
    .await;
    eventually("its turn to start", async || {
        b.d.view(s.id)
            .ok()
            .filter(|v| v.state == SessionState::Working)
    })
    .await;
}

fn close(s: &SessionView, person_asked: bool) -> Value {
    json!({ "action": "close", "session_id": s.id.to_string(), "person_asked": person_asked,
        "reason": "The person asked to clean up the sessions." })
}

async fn closed(d: &Desk, id: Uuid) {
    eventually("it closed", async || {
        d.view(id)
            .map_or(true, |v| v.state == SessionState::Closed)
            .then_some(())
    })
    .await;
}

fn is_open(d: &Desk, id: Uuid) -> bool {
    d.view(id).is_ok_and(|v| v.state != SessionState::Closed)
}

/// A question to the person about `s`, still open.
async fn asked_of_person(d: &Desk, s: &SessionView) -> workforce_desk::open_item::OpenItem {
    d.store()
        .item_open(&NewItem::ask(
            "desk",
            OpenKind::Ask,
            Some(s.id),
            "Which Metabase key should it use?",
        ))
        .await
        .unwrap();
    d.store()
        .items_not_closed(Some("desk"))
        .await
        .unwrap()
        .into_iter()
        .find(|i| i.session == Some(s.id))
        .unwrap()
}

async fn boss(
    dir: &Path,
    pool: workforce_postgres::PostgresPool,
    store: Arc<dyn crate::boss::BossStore>,
) -> Boss {
    let b = Boss::new(dir, pool, store, &conversing("full", "")).await;
    b.d.boss_bounds_with(workforce_desk::charge::Bounds {
        home: dir.to_path_buf(),
        ..Default::default()
    });
    b
}

#[tokio::test(flavor = "multi_thread")]
async fn asked_by_the_person_a_session_whose_turn_just_ended_closes() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let b = boss(&base, pool, store).await;
        let s = rested(&b, &base, "metrics").await;

        let own = b.call("crew.control", close(&s, false)).await.unwrap_err();
        assert!(own.contains("rested"), "{own}");
        assert!(own.contains("person_asked: true"), "{own}");
        assert!(is_open(&b.d, s.id));

        let asked = b.call("crew.control", close(&s, true)).await;
        assert!(asked.is_ok(), "{asked:?}");
        closed(&b.d, s.id).await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn asked_by_the_person_a_session_waiting_on_an_answered_question_closes_and_the_question_with_it(
) {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let b = boss(&base, pool, store).await;
        *b.crew.close_settle.lock() = chrono::Duration::zero();
        let s = rested(&b, &base, "metrics").await;
        let question = asked_of_person(&b.d, &s).await;

        let own = b.call("crew.control", close(&s, false)).await.unwrap_err();
        assert!(own.contains("waits on the person"), "{own}");
        assert!(is_open(&b.d, s.id));

        b.call("crew.control", close(&s, true)).await.unwrap();
        closed(&b.d, s.id).await;
        let open = b.d.store().items_not_closed(Some("desk")).await.unwrap();
        assert!(!open.iter().any(|i| i.id == question.id), "{open:?}");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn asked_by_the_person_a_session_held_on_their_directive_closes_and_its_hold_ends() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let b = boss(&base, pool, store).await;
        *b.crew.close_settle.lock() = chrono::Duration::zero();
        let s = rested(&b, &base, "metrics").await;
        let question = asked_of_person(&b.d, &s).await;
        let directive =
            b.d.store()
                .directive_own(&question.owner, "main", "Releases need my OK")
                .await
                .unwrap()
                .unwrap();
        b.d.store()
            .hold_put(&Hold {
                session: s.id,
                boss: "desk".into(),
                owner: question.owner.clone(),
                directive_id: directive.id,
                question: question.id,
                until: Until::Condition("CI green at the head".into()),
            })
            .await
            .unwrap();

        let own = b.call("crew.control", close(&s, false)).await.unwrap_err();
        assert!(own.contains("held on the person's directive"), "{own}");
        assert!(is_open(&b.d, s.id));

        b.call("crew.control", close(&s, true)).await.unwrap();
        closed(&b.d, s.id).await;
        assert_eq!(b.d.store().hold_of(s.id).await.unwrap(), None);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn asked_by_the_person_mid_turn_a_session_closes_by_itself_once_its_turn_ends() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let b = boss(&base, pool, store).await;
        let s = rested(&b, &base, "metrics").await;
        working(&b, &base, &s).await;

        let r = b
            .call(
                "crew.control",
                json!({ "action": "close", "session_ids": [s.id.to_string()], "person_asked": true,
                    "reason": "The person asked to close it." }),
            )
            .await
            .unwrap();
        let said = r["done"][0].as_str().unwrap_or_default();
        assert!(said.contains("as soon as that turn ends"), "{r}");
        assert_eq!(b.d.view(s.id).unwrap().state, SessionState::Working);
        let kept = b.d.store().close_asked_all().await.unwrap();
        assert_eq!(kept.iter().map(|k| k.session).collect::<Vec<_>>(), [s.id]);

        hook(
            &hook_url(&base, s.id).await,
            json!({"hook_event_name": "Stop", "last_assistant_message": "Checked."}),
        )
        .await;
        closed(&b.d, s.id).await;
        assert!(b.d.store().close_asked_all().await.unwrap().is_empty());
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cleanup_the_person_asked_for_closes_every_session_whose_turn_is_over() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let b = boss(&base, pool, store).await;
        let web = rested(&b, &base, "web").await;
        let api = rested(&b, &base, "api").await;
        let busy = rested(&b, &base, "busy").await;
        working(&b, &base, &busy).await;
        let theirs = new_session(&b.d, &base, "theirs").await;

        let unasked = b
            .call(
                "crew.control",
                json!({ "action": "close", "reason": "Tidying up." }),
            )
            .await;
        assert!(unasked.is_err(), "{unasked:?}");

        let r = b
            .call(
                "crew.control",
                json!({ "action": "close", "person_asked": true,
                    "reason": "The person asked to clean up the sessions." }),
            )
            .await
            .unwrap();
        assert_eq!(r["done"].as_array().map(Vec::len), Some(2), "{r}");
        assert_eq!(r["not_done"].as_array().map(Vec::len), Some(0), "{r}");
        for s in [&web, &api] {
            closed(&b.d, s.id).await;
        }
        assert_eq!(b.d.view(busy.id).unwrap().state, SessionState::Working);
        assert!(is_open(&b.d, theirs.id));
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_boss_settles_a_question_the_person_answered_elsewhere() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let b = boss(&base, pool, store).await;
        let s = rested(&b, &base, "metrics").await;
        let question = asked_of_person(&b.d, &s).await;

        let open = b
            .call("crew.ask_person", json!({ "action": "open" }))
            .await
            .unwrap();
        assert!(
            open.as_str()
                .is_some_and(|o| o.contains(&question.id.to_string())),
            "{open}"
        );
        let settled = b
            .call(
                "crew.ask_person",
                json!({ "action": "settle", "item_id": question.id.to_string(),
                    "answer": "Use the read-only key." }),
            )
            .await;
        assert!(settled.is_ok(), "{settled:?}");
        let still = b.d.store().items_not_closed(Some("desk")).await.unwrap();
        assert!(!still.iter().any(|i| i.id == question.id), "{still:?}");
    })
    .await;
}
