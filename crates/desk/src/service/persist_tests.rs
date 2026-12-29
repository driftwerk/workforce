//! What a session's change writes is neither lost nor undone by an older
//! one: when the hub stops, when the database refuses it, and when it is
//! written beside others (VEL-190).

use std::path::Path;
use std::time::Duration;

use uuid::Uuid;
use workforce_postgres::test_support::with_test_pool;
use workforce_postgres::PostgresPool;

use super::given_tests::asking;
use super::tests::{desk, eventually, new_session};
use super::{Desk, DeskError};
use crate::model::SessionPatch;
use crate::store::build_pool;

/// Gives up for a moment's reason: what failed is worth trying again.
const PASSING: &str = "40001";
/// Refuses what it was asked to write, however often it is asked.
const REFUSING: &str = "P0001";

/// Has the database refuse every write of a session's record that
/// [`refuse`] names, and keep the names it was given in `names_written`.
async fn watch_writes(pool: &PostgresPool) {
    sql(
        pool,
        "CREATE TABLE refusing (session UUID, code TEXT NOT NULL);
         CREATE TABLE names_written (n BIGSERIAL, session UUID, name TEXT);
         CREATE FUNCTION session_written() RETURNS trigger LANGUAGE plpgsql AS $$
         DECLARE refused TEXT;
         BEGIN
             SELECT code INTO refused FROM refusing
                 WHERE session IS NULL OR session = NEW.id LIMIT 1;
             IF refused IS NOT NULL THEN
                 RAISE EXCEPTION 'refused by the test' USING ERRCODE = refused;
             END IF;
             INSERT INTO names_written (session, name) VALUES (NEW.id, NEW.name);
             RETURN NEW;
         END $$;
         CREATE TRIGGER session_written BEFORE INSERT OR UPDATE ON sessions
             FOR EACH ROW EXECUTE FUNCTION session_written();",
    )
    .await;
}

async fn sql(pool: &PostgresPool, sql: &str) {
    pool.get().await.unwrap().batch_execute(sql).await.unwrap();
}

/// Refuses `session`'s writes (everyone's, when none is named) with `code`.
async fn refuse(pool: &PostgresPool, session: Option<Uuid>, code: &str) {
    let client = pool.get().await.unwrap();
    client
        .execute("INSERT INTO refusing VALUES ($1, $2)", &[&session, &code])
        .await
        .unwrap();
}

async fn allow(pool: &PostgresPool) {
    sql(pool, "DELETE FROM refusing").await;
}

/// The names `session`'s record was written with, in order, each run of the
/// same one once.
async fn names_written(pool: &PostgresPool, session: Uuid) -> Vec<String> {
    let client = pool.get().await.unwrap();
    let mut names: Vec<String> = client
        .query(
            "SELECT name FROM names_written WHERE session = $1 ORDER BY n",
            &[&session],
        )
        .await
        .unwrap()
        .iter()
        .map(|row| row.get(0))
        .collect();
    names.dedup();
    names
}

fn rename(d: &Desk, id: Uuid, name: &str) {
    let patch = SessionPatch {
        name: Some(name.into()),
        ..SessionPatch::default()
    };
    d.update(id, patch).unwrap();
}

async fn kept_name(d: &Desk, id: Uuid) -> Option<String> {
    d.0.store.get(id).await.unwrap().map(|r| r.name)
}

async fn becomes(d: &Desk, id: Uuid, name: &str) {
    eventually(&format!("{name} kept"), async || {
        (kept_name(d, id).await.as_deref() == Some(name)).then_some(())
    })
    .await;
}

/// A desk whose database's writes are watched, running one session.
async fn watched(pool: &PostgresPool, dir: &Path) -> (Desk, Uuid) {
    let d = desk(pool.clone(), dir).await;
    let s = new_session(&d, dir).await;
    d.persisted().await;
    watch_writes(pool).await;
    (d, s.id)
}

#[tokio::test]
async fn a_stop_waits_for_what_is_still_to_be_written_but_not_for_ever() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, id) = watched(&pool, dir.path()).await;

        let mut client = pool.get().await.unwrap();
        let held = client.transaction().await.unwrap();
        held.batch_execute("LOCK TABLE sessions IN EXCLUSIVE MODE")
            .await
            .unwrap();
        rename(&d, id, "last words");
        assert!(
            !d.flush(Duration::from_millis(300)).await,
            "it says what it couldn't write in time"
        );
        let flushing = tokio::spawn({
            let d = d.clone();
            async move { d.flush(Duration::from_secs(20)).await }
        });
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!flushing.is_finished(), "still to be written");
        held.commit().await.unwrap();
        assert!(flushing.await.unwrap());
        assert_eq!(kept_name(&d, id).await.as_deref(), Some("last words"));
    })
    .await;
}

#[tokio::test]
async fn a_save_the_database_gave_up_for_a_moment_is_written_again_in_order() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, id) = watched(&pool, dir.path()).await;

        refuse(&pool, Some(id), PASSING).await;
        rename(&d, id, "one");
        rename(&d, id, "two");
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(kept_name(&d, id).await.as_deref(), Some("auth-fix"));
        allow(&pool).await;
        becomes(&d, id, "two").await;
        assert_eq!(names_written(&pool, id).await, ["one", "two"]);
    })
    .await;
}

#[tokio::test]
async fn a_refused_save_holds_up_no_other_and_is_written_once_it_can_be() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, id) = watched(&pool, dir.path()).await;
        let other = new_session(&d, dir.path()).await.id;

        refuse(&pool, Some(id), REFUSING).await;
        rename(&d, id, "one");
        rename(&d, id, "two");
        rename(&d, other, "theirs");
        becomes(&d, other, "theirs").await;
        assert!(
            !d.flush(Duration::from_secs(5)).await,
            "a stop says it is still refused"
        );
        allow(&pool).await;
        becomes(&d, id, "two").await;
        assert_eq!(names_written(&pool, id).await, ["two"], "never the older");
    })
    .await;
}

#[tokio::test]
async fn a_refused_save_never_brings_a_forgotten_session_back() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, id) = watched(&pool, dir.path()).await;

        refuse(&pool, Some(id), REFUSING).await;
        rename(&d, id, "one");
        d.persisted().await;
        d.forget(id).await.unwrap();
        allow(&pool).await;
        assert!(d.flush(Duration::from_secs(5)).await);
        assert_eq!(kept_name(&d, id).await, None);
    })
    .await;
}

/// A session named before it starts is written down before its process is,
/// in its place among its other writes.
#[tokio::test]
async fn a_named_start_writes_no_older_copy_over_a_change_made_meanwhile() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = watched(&pool, dir.path()).await;
        d.change_layout(|l| l.create("g-acme", "Acme", &[], None))
            .await
            .unwrap();
        let id = Uuid::new_v4();
        let mut new = asking(dir.path(), "first name", "Fix the login");
        new.group = Some("g-acme".into());

        // Held where it is put in its group, before it is written down.
        let placing = d.0.layout_write.lock().await;
        let starting = tokio::spawn({
            let d = d.clone();
            async move { d.create_handed(new, id).await }
        });
        eventually("its record", async || d.view(id).ok()).await;
        rename(&d, id, "second name");
        d.persisted().await;
        drop(placing);

        assert_eq!(starting.await.unwrap().unwrap().name, "second name");
        d.persisted().await;
        assert_eq!(names_written(&pool, id).await, ["second name"]);
    })
    .await;
}

#[tokio::test]
async fn a_named_start_that_cant_be_written_down_fails_and_leaves_nothing() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = watched(&pool, dir.path()).await;
        let id = Uuid::new_v4();
        for code in [PASSING, REFUSING] {
            refuse(&pool, Some(id), code).await;
            let new = asking(dir.path(), "unwritten", "Fix the login");
            assert!(matches!(
                d.create_handed(new, id).await,
                Err(DeskError::Internal(_))
            ));
            allow(&pool).await;
            assert!(d.flush(Duration::from_secs(5)).await);
            assert!(d.view(id).is_err());
            assert_eq!(kept_name(&d, id).await, None, "{code}");
        }
        let new = asking(dir.path(), "written", "Fix the login");
        assert_eq!(d.create_handed(new, id).await.unwrap().id, id);
    })
    .await;
}
