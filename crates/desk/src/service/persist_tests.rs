//! What a session's change writes is neither lost nor undone by an older
//! one: when the hub stops, when the database refuses it, and when it is
//! written beside others (VEL-190).

use std::path::Path;
use std::time::Duration;

use chrono::Utc;
use uuid::Uuid;
use workforce_postgres::test_support::with_test_pool;
use workforce_postgres::PostgresPool;

use super::given_tests::asking;
use super::lifecycle::Hidden;
use super::terminals::{TerminalPatch, TerminalRecord, TerminalState};
use super::tests::{desk, eventually, new_session};
use super::{Desk, DeskError, Persist};
use crate::crew::{By, Party};
use crate::memory_store::Memory;
use crate::model::{Engine, SessionPatch, SessionState};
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
        "CREATE TABLE refusing (session UUID, code TEXT NOT NULL, deletes BOOLEAN DEFAULT FALSE);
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
             FOR EACH ROW EXECUTE FUNCTION session_written();
         CREATE FUNCTION session_deleted() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
             IF EXISTS (SELECT 1 FROM refusing WHERE deletes) THEN
                 RAISE EXCEPTION 'refused by the test';
             END IF;
             RETURN NULL;
         END $$;
         CREATE TRIGGER session_deleted AFTER DELETE ON sessions
             FOR EACH STATEMENT EXECUTE FUNCTION session_deleted();",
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
        .execute(
            "INSERT INTO refusing (session, code) VALUES ($1, $2)",
            &[&session, &code],
        )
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

fn terminal_named(name: &str) -> TerminalRecord {
    let now = Utc::now();
    TerminalRecord {
        id: Uuid::new_v4(),
        name: name.into(),
        cwd: "/".into(),
        env: Default::default(),
        shell: "/bin/sh".into(),
        state: TerminalState::Exited,
        exit_code: None,
        created_at: now,
        updated_at: now,
    }
}

/// Keeps `r` as a terminal that isn't running.
fn keep_terminal(d: &Desk, r: &TerminalRecord) {
    d.0.state.lock().terminals.insert(r.id, r.clone());
    d.persist(Persist::Terminal(Box::new(r.clone())));
}

fn rename_terminal(d: &Desk, id: Uuid, name: String) -> Result<(), DeskError> {
    d.update_terminal(id, TerminalPatch { name: Some(name) })
        .map(drop)
}

#[tokio::test]
async fn a_terminal_changed_twice_at_once_is_kept_as_it_was_left() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let terminals: Vec<_> = (0..1500).map(|n| terminal_named(&n.to_string())).collect();
        for r in &terminals {
            keep_terminal(&d, r);
            let together = std::sync::Barrier::new(6);
            std::thread::scope(|s| {
                for thread in 0..6 {
                    let (d, together) = (&d, &together);
                    s.spawn(move || {
                        together.wait();
                        rename_terminal(d, r.id, format!("by {thread}")).unwrap();
                    });
                }
            });
        }
        d.persisted().await;
        let kept = d.0.store.terminals().await.unwrap();
        let older: Vec<_> = kept
            .iter()
            .filter(|t| d.terminal(t.id).unwrap().name != t.name)
            .map(|t| t.id)
            .collect();
        assert_eq!(kept.len(), terminals.len());
        assert!(older.is_empty(), "{} kept an older name", older.len());
    })
    .await;
}

#[tokio::test]
async fn a_terminal_changed_as_it_is_closed_stays_closed() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        for n in 0..300 {
            let r = terminal_named(&n.to_string());
            keep_terminal(&d, &r);
            let together = std::sync::Barrier::new(2);
            std::thread::scope(|s| {
                s.spawn(|| {
                    together.wait();
                    for _ in 0..20 {
                        let _ = rename_terminal(&d, r.id, "renamed".into());
                    }
                });
                together.wait();
                d.close_terminal(r.id).unwrap();
            });
        }
        d.persisted().await;
        assert_eq!(d.terminals().len(), 0, "back on Desk");
        assert_eq!(d.0.store.terminals().await.unwrap().len(), 0, "still kept");
    })
    .await;
}

/// Its removal takes a while to be written: what is said of its CLI
/// session meanwhile stands.
#[tokio::test]
async fn a_cli_session_tracked_again_while_its_removal_is_written_stays_tracked() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, id) = watched(&pool, dir.path()).await;
        drop(d.0.state.lock().live.remove(&id));
        d.change(id, |r, _| r.state = SessionState::Closed);
        let cli = d.record(id).unwrap().cli_session_id.unwrap();

        let ending = d.run_lock(id);
        let held = ending.lock().await;
        let removing = tokio::spawn({
            let d = d.clone();
            async move { d.remove_closed(id).await }
        });
        eventually("its removal", async || {
            d.is_hidden(Engine::Claude, &cli).then_some(())
        })
        .await;
        d.unhide(Engine::Claude, &cli);
        drop(held);
        assert!(removing.await.unwrap().unwrap().is_some());
        d.persisted().await;
        assert!(d.0.store.hidden().await.unwrap().is_empty());
        assert_eq!(kept_name(&d, id).await, None);
    })
    .await;
}

/// The record of a start that failed goes, but never that of one started
/// since under the same id.
#[tokio::test]
async fn a_delete_refused_after_a_failed_start_spares_the_next_start() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = watched(&pool, dir.path()).await;
        let id = Uuid::new_v4();
        refuse(&pool, Some(id), REFUSING).await;
        sql(&pool, "UPDATE refusing SET deletes = TRUE").await;
        let new = asking(dir.path(), "unwritten", "Fix the login");
        assert!(d.create_handed(new, id).await.is_err());
        allow(&pool).await;

        let new = asking(dir.path(), "written", "Fix the login");
        d.create_handed(new, id).await.unwrap();
        assert!(d.flush(Duration::from_secs(5)).await);
        assert_eq!(kept_name(&d, id).await.as_deref(), Some("written"));
    })
    .await;
}

/// Hiding a CLI session and tracking it again: the last said stands,
/// whichever of the two was refused at first.
#[tokio::test]
async fn a_refused_hide_or_unhide_never_undoes_the_one_after_it() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = watched(&pool, dir.path()).await;
        let hide = |cli: &str| Persist::Forget {
            ids: vec![],
            hidden: vec![Hidden {
                engine: Engine::Claude,
                cli_session_id: cli.into(),
                name: cli.into(),
                cwd: "/".into(),
                hidden_at: Utc::now(),
            }],
            memory: Memory::Keep,
            done: None,
        };
        let unhide = |cli: &str| Persist::Unhide(Engine::Claude, cli.into());

        sql(&pool, "ALTER TABLE hidden_sessions RENAME TO hidden_gone").await;
        d.persist(unhide("hidden last"));
        d.persist(hide("tracked last"));
        assert!(!d.flush(Duration::from_secs(5)).await);
        // Together, so neither is tried again between the two.
        let mut client = pool.get().await.unwrap();
        let back = client.transaction().await.unwrap();
        back.batch_execute("ALTER TABLE hidden_gone RENAME TO hidden_sessions")
            .await
            .unwrap();
        d.persist(hide("hidden last"));
        d.persist(unhide("tracked last"));
        back.commit().await.unwrap();
        assert!(d.flush(Duration::from_secs(5)).await);
        let hidden = d.0.store.hidden().await.unwrap();
        let hidden: Vec<_> = hidden.iter().map(|h| h.cli_session_id.as_str()).collect();
        assert_eq!(hidden, ["hidden last"]);
    })
    .await;
}

/// A boss's start that failed leaves a delete of its charge too: it spares
/// the charge the next start under the same id is written with.
#[tokio::test]
async fn a_delete_refused_after_a_failed_start_spares_the_next_ones_charge() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = watched(&pool, dir.path()).await;
        d.change_layout(|l| l.create("g-acme", "Acme", &[], None))
            .await
            .unwrap();
        let id = Uuid::new_v4();
        let start = |name: &str| {
            let mut new = asking(dir.path(), name, "Fix the login");
            new.group = Some("g-acme".into());
            let d = d.clone();
            async move {
                let sarah = Party::manager("sarah", "Sarah");
                let by = By::manager("sarah", "Sarah", "The build is red.");
                d.start_session(new, Some(id), Some(&sarah), Some(by), false, false)
                    .await
            }
        };
        refuse(&pool, Some(id), REFUSING).await;
        sql(&pool, "UPDATE refusing SET deletes = TRUE").await;
        assert!(start("unwritten").await.is_err());
        allow(&pool).await;

        // Held where it is put in its group, its charge just written.
        let placing = d.0.layout_write.lock().await;
        let starting = tokio::spawn(start("written"));
        eventually("its charge", async || d.0.store.charge(id).await.unwrap()).await;
        d.persisted().await;
        drop(placing);
        starting.await.unwrap().unwrap();
        assert!(d.flush(Duration::from_secs(5)).await);
        assert!(d.0.store.charge(id).await.unwrap().is_some());
    })
    .await;
}

#[tokio::test]
async fn a_resume_that_fails_undoes_only_what_it_changed() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, id) = watched(&pool, dir.path()).await;
        drop(d.0.state.lock().live.remove(&id));
        d.change(id, |r, _| r.state = SessionState::Stopped);
        d.persisted().await;

        // Held where its prompt is kept, which then fails.
        let mut client = pool.get().await.unwrap();
        let held = client.transaction().await.unwrap();
        held.batch_execute("ALTER TABLE session_prompts RENAME TO prompts_gone")
            .await
            .unwrap();
        let resuming = tokio::spawn({
            let d = d.clone();
            async move { d.resume(id, Some("Go on".into()), None).await }
        });
        eventually("its start", async || {
            (d.view(id).unwrap().state == SessionState::Starting).then_some(())
        })
        .await;
        rename(&d, id, "renamed meanwhile");
        held.commit().await.unwrap();
        assert!(resuming.await.unwrap().is_err());

        let v = d.view(id).unwrap();
        assert_eq!(
            (v.name.as_str(), v.state, v.last_prompt),
            ("renamed meanwhile", SessionState::Stopped, None)
        );
        d.persisted().await;
        assert_eq!(
            kept_name(&d, id).await.as_deref(),
            Some("renamed meanwhile")
        );
    })
    .await;
}
