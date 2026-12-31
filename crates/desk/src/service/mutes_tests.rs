//! Muting a session and a project on a running Desk: said live, kept over
//! a restart, and covering what starts in the project later.

use std::path::Path;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;
use workforce_postgres::test_support::with_test_pool;
use workforce_postgres::PostgresPool;

use super::tests::{new_session, options};
use super::{Desk, Floor};
use crate::model::DeskEvent;
use crate::mutes::{MuteFor, MuteOf, MutedBy};
use crate::store::{build_pool, DeskStore};

async fn start(pool: &PostgresPool, dir: &Path) -> Desk {
    DeskStore::migrate(pool).await.unwrap();
    Desk::start(
        DeskStore::from_pool(pool.clone()),
        options(dir),
        Floor::default(),
        Default::default(),
    )
    .await
    .unwrap()
}

/// The sessions `events` said since last looked at, and whether each is
/// muted.
fn said(events: &mut tokio::sync::broadcast::Receiver<DeskEvent>) -> Vec<(uuid::Uuid, bool)> {
    std::iter::from_fn(|| events.try_recv().ok())
        .filter_map(|e| match e {
            DeskEvent::Session { session } => Some((session.id, session.muted.is_some())),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn a_muted_session_says_so_at_once_and_after_a_restart() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = start(&pool, dir.path()).await;
        let one = new_session(&d, dir.path()).await;
        let two = new_session(&d, dir.path()).await;
        assert_eq!(d.view(one.id).unwrap().muted, None);
        assert!(serde_json::to_value(&one).unwrap().get("muted").is_none());

        let mut events = d.events();
        let now = d
            .mute(MuteOf::Session(one.id), MuteFor::Always)
            .await
            .unwrap();
        assert_eq!(now.sessions.len(), 1);
        assert_eq!(said(&mut events), [(one.id, true)], "only what changed");
        assert!(d.muted(one.id).is_some());
        assert!(d.muted(two.id).is_none());
        let row = serde_json::to_value(d.view(one.id).unwrap()).unwrap();
        assert_eq!(row["muted"], json!({ "by": "session" }));

        d.mute(MuteOf::Session(two.id), MuteFor::Hour)
            .await
            .unwrap();
        d.persisted().await;
        let again = start(&pool, dir.path()).await;
        assert_eq!(again.muted(one.id).unwrap().until, None);
        assert!(again.muted(two.id).unwrap().until.is_some());

        let mut events = again.events();
        again
            .mute(MuteOf::Session(one.id), MuteFor::Off)
            .await
            .unwrap();
        assert_eq!(said(&mut events), [(one.id, false)]);
    })
    .await;
}

#[tokio::test]
async fn a_muted_project_covers_its_worktrees_and_the_sessions_that_start_in_them() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (repo, tree, other) = (
            dir.path().join("site"),
            dir.path().join("site-new-branch"),
            dir.path().join("other"),
        );
        for d in [&repo, &other] {
            std::fs::create_dir_all(d).unwrap();
            crate::worktree::test_repo(d).await;
        }
        let d = start(&pool, dir.path()).await;
        let main = new_session(&d, &repo).await;
        let elsewhere = new_session(&d, &other).await;
        let now = d
            .mute(MuteOf::ProjectOf(main.id), MuteFor::Always)
            .await
            .unwrap();
        assert_eq!(now.projects.len(), 1);
        assert!(now.sessions.is_empty());
        assert_eq!(d.muted(main.id).unwrap().by, MutedBy::Project);
        assert!(d.muted(elsewhere.id).is_none());

        let made = tokio::process::Command::new("git")
            .args(["worktree", "add", "-q", "-b", "new-branch"])
            .arg(&tree)
            .current_dir(&repo)
            .status()
            .await
            .unwrap();
        assert!(made.success());
        let later = new_session(&d, &tree).await;
        assert!(later.muted.is_some(), "muted from its first word");

        // One click turns one of them back on, and leaves the rest.
        d.mute(MuteOf::Session(later.id), MuteFor::Off)
            .await
            .unwrap();
        assert!(d.muted(later.id).is_none());
        assert!(d.muted(main.id).is_some());

        d.mute(
            MuteOf::Project(tree.to_string_lossy().into_owned()),
            MuteFor::Off,
        )
        .await
        .unwrap();
        assert!(d.muted(main.id).is_none(), "any folder of it names it");
        assert!(d.mutes().projects.is_empty());
    })
    .await;
}

#[tokio::test]
async fn the_mutes_are_set_and_read_over_the_api() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = start(&pool, dir.path()).await;
        let s = new_session(&d, dir.path()).await;
        let call = |method: &'static str, body: Value| {
            let app = crate::api::sessions_router(d.clone(), crate::testing::allow_all());
            async move {
                let request = Request::builder()
                    .method(method)
                    .uri("/api/desk/mutes")
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap();
                let response = app.oneshot(request).await.unwrap();
                let status = response.status();
                let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
                    .await
                    .unwrap();
                (
                    status,
                    serde_json::from_slice::<Value>(&bytes).unwrap_or_default(),
                )
            }
        };
        let (status, now) = call(
            "PUT",
            json!({ "of": { "session": s.id }, "for": "tomorrow" }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{now}");
        assert_eq!(now["sessions"][0]["id"], json!(s.id));
        assert!(now["sessions"][0]["until"].is_string());
        assert_eq!(call("GET", Value::Null).await.1, now);

        for (of, how, want) in [
            (json!({ "session": s.id }), json!("off"), StatusCode::OK),
            (
                json!({ "project_of": s.id }),
                json!({ "minutes": 90 }),
                StatusCode::OK,
            ),
            (
                json!({ "project_of": s.id }),
                json!({ "minutes": 0 }),
                StatusCode::BAD_REQUEST,
            ),
            (
                json!({ "project": "site" }),
                json!("hour"),
                StatusCode::BAD_REQUEST,
            ),
            (
                json!({ "session": uuid::Uuid::new_v4() }),
                json!("hour"),
                StatusCode::NOT_FOUND,
            ),
        ] {
            let (status, said) = call("PUT", json!({ "of": of, "for": how })).await;
            assert_eq!(status, want, "{of} {how}: {said}");
        }
    })
    .await;
}
