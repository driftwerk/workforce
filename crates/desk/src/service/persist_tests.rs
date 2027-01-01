//! What a session's change writes is neither lost nor undone by an older
//! one: when the hub stops, when the database refuses it, and when it is
//! written beside others (VEL-190).

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::Utc;
use uuid::Uuid;
use workforce_postgres::test_support::with_test_pool;
use workforce_postgres::PostgresPool;

use super::end_asked;
use super::given_tests::asking;
use super::lifecycle::Hidden;
use super::terminals::{TerminalPatch, TerminalRecord, TerminalState};
use super::tests::{desk, eventually, new_session};
use super::{Desk, DeskError, Persist};
use crate::boss_notice::{Addressed, BossNotices, Listening, Noticed};
use crate::crew::{By, Party};
use crate::memory_store::Memory;
use crate::model::{Engine, SessionPatch, SessionState};
use crate::store::{build_pool, told_later, LostCommit};

/// Gives up for a moment's reason: what failed is worth trying again.
const PASSING: &str = "40001";
/// Refuses what it was asked to write, however often it is asked.
const REFUSING: &str = "P0001";
/// Has no room on its disk to write it.
const FULL: &str = "53100";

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

/// Refuses every delete of a session's record, and nothing else.
async fn refuse_deletes(pool: &PostgresPool) {
    refuse(pool, Some(Uuid::new_v4()), REFUSING).await;
    sql(pool, "UPDATE refusing SET deletes = TRUE").await;
}

/// Returns once something sent to be written is held or refused.
async fn left_unwritten(d: &Desk) {
    eventually("something left unwritten", async || {
        (!d.flush(Duration::from_millis(300)).await).then_some(())
    })
    .await;
}

/// Has the longest wait for a write be over, without waiting it.
pub(super) async fn wait_over() {
    // Its caller has yet to begin waiting: a moment after it is sent.
    tokio::time::sleep(Duration::from_millis(200)).await;
    tokio::time::pause();
    tokio::time::advance(super::persist::NOW_WAIT + Duration::from_secs(1)).await;
    tokio::time::resume();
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
        for (n, r) in terminals.iter().enumerate() {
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
            // Written as it goes: the queue is never long.
            if n % 50 == 49 {
                d.persisted().await;
            }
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
            if n % 20 == 19 {
                d.persisted().await;
            }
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

/// Whoever may still hear of it, it is kept, and they hear it once it is.
#[tokio::test]
async fn a_refused_removal_is_written_once_it_can_be() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, id) = watched(&pool, dir.path()).await;

        refuse_deletes(&pool).await;
        let written = d
            .forget_as(id, None, Memory::Forget, |_, _| Ok(()))
            .await
            .unwrap();
        assert!(!d.flush(Duration::from_secs(5)).await);
        assert!(kept_name(&d, id).await.is_some(), "refused");
        allow(&pool).await;
        assert!(d.flush(Duration::from_secs(5)).await);
        assert_eq!(kept_name(&d, id).await, None);
        written.await.expect("told it is written");
    })
    .await;
}

/// Closes session `id`, which runs here.
async fn close(d: &Desk, id: Uuid) {
    drop(d.0.state.lock().live.remove(&id));
    d.change(id, |r, _| r.state = SessionState::Closed);
    d.persisted().await;
}

#[tokio::test]
async fn a_removal_refused_past_the_wait_is_said_so_and_its_undo_stands() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, id) = watched(&pool, dir.path()).await;
        close(&d, id).await;

        refuse_deletes(&pool).await;
        let removing = tokio::spawn({
            let d = d.clone();
            async move { d.remove_closed(id).await }
        });
        left_unwritten(&d).await;
        wait_over().await;
        let kept = removing
            .await
            .unwrap()
            .unwrap()
            .expect("what brings it back");
        assert!(kept.unwritten);

        d.restore_removed(&kept).await.unwrap();
        allow(&pool).await;
        assert!(d.flush(Duration::from_secs(5)).await);
        assert!(kept_name(&d, id).await.is_some(), "removed after its undo");
        assert!(d.0.store.hidden().await.unwrap().is_empty());
        assert_eq!(d.view(id).unwrap().state, SessionState::Closed);
    })
    .await;
}

#[tokio::test]
async fn a_removal_held_past_the_wait_is_undone_after_it_is_written() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, id) = watched(&pool, dir.path()).await;
        close(&d, id).await;

        let mut client = pool.get().await.unwrap();
        let held = client.transaction().await.unwrap();
        held.batch_execute("LOCK TABLE hidden_sessions IN EXCLUSIVE MODE")
            .await
            .unwrap();
        let removing = tokio::spawn({
            let d = d.clone();
            async move { d.remove_closed(id).await }
        });
        left_unwritten(&d).await;
        wait_over().await;
        let kept = removing
            .await
            .unwrap()
            .unwrap()
            .expect("what brings it back");
        assert!(kept.unwritten);

        let restoring = tokio::spawn({
            let d = d.clone();
            async move { d.restore_removed(&kept).await }
        });
        eventually("back on Desk", async || d.view(id).ok()).await;
        held.commit().await.unwrap();
        restoring.await.unwrap().unwrap();
        assert!(d.flush(Duration::from_secs(5)).await);
        assert!(kept_name(&d, id).await.is_some(), "removed after its undo");
        assert!(d.0.store.hidden().await.unwrap().is_empty());
    })
    .await;
}

/// The registry's copy may be older than what the removal kept.
#[tokio::test]
async fn an_undone_removal_brings_back_what_was_kept_not_an_older_copy() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, id) = watched(&pool, dir.path()).await;
        let before = kept_name(&d, id).await;
        // Neither its last changes nor its removal are written.
        refuse(&pool, Some(id), REFUSING).await;
        sql(&pool, "UPDATE refusing SET deletes = TRUE").await;
        rename(&d, id, "renamed last");
        close(&d, id).await;
        let removing = tokio::spawn({
            let d = d.clone();
            async move { d.remove_closed(id).await }
        });
        eventually("its removal sent", async || {
            d.0.state.lock().forgotten.contains(&id).then_some(())
        })
        .await;
        wait_over().await;
        let kept = removing
            .await
            .unwrap()
            .unwrap()
            .expect("what brings it back");
        assert!(kept.unwritten);
        assert_eq!(kept_name(&d, id).await, before, "an older copy");
        // Its record can be written again, and still not deleted.
        sql(
            &pool,
            "UPDATE refusing SET session = '00000000-0000-0000-0000-000000000000'",
        )
        .await;

        // Tracked again already, as another session.
        let mut twin = crate::store::tests::record_fixture("twin");
        twin.engine = kept.engine;
        twin.cli_session_id = Some(kept.cli_session_id.clone());
        let twin_id = twin.id;
        d.0.state.lock().records.insert(twin_id, twin);
        assert!(matches!(
            d.restore_removed(&kept).await,
            Err(DeskError::Conflict(_))
        ));
        assert!(d.view(id).is_err());
        d.0.state.lock().records.remove(&twin_id);

        let back = d.restore_removed(&kept).await.unwrap();
        assert_eq!(
            (back.name.as_str(), back.state),
            ("renamed last", SessionState::Closed)
        );
        allow(&pool).await;
        assert!(d.flush(Duration::from_secs(5)).await);
        assert_eq!(kept_name(&d, id).await.as_deref(), Some("renamed last"));
    })
    .await;
}

/// Keeps, in the transaction it is given, what it is told happened.
#[derive(Default)]
struct Inbox(String);

#[async_trait]
impl BossNotices for Inbox {
    async fn listening(&self) -> Option<Box<dyn Listening>> {
        Some(Box::new(Self::default()))
    }
}

#[async_trait]
impl Listening for Inbox {
    async fn address(&self, noticed: Noticed<'_>) -> Option<Box<dyn Addressed>> {
        match noticed {
            Noticed::Session(change) => Some(Box::new(Self(format!("{:?}", change.happened)))),
            _ => None,
        }
    }
}

#[async_trait]
impl Addressed for Inbox {
    async fn record(&self, tx: &tokio_postgres::Transaction<'_>) -> eyre::Result<()> {
        tx.execute("INSERT INTO inbox (said) VALUES ($1)", &[&self.0])
            .await?;
        Ok(())
    }
}

#[tokio::test]
async fn a_boss_hears_of_a_refused_change_a_newer_one_was_saved_over() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, id) = watched(&pool, dir.path()).await;
        d.change(id, |r, _| r.state = SessionState::Working);
        d.persisted().await;
        sql(
            &pool,
            "CREATE TABLE inbox (n BIGSERIAL, said TEXT);
             ALTER TABLE sessions ADD CONSTRAINT never_done CHECK (state <> 'done') NOT VALID;",
        )
        .await;
        d.store()
            .notice_bosses_with(std::sync::Arc::new(Inbox::default()));

        d.change(id, |r, _| {
            r.state = SessionState::Done;
            r.last_reply = Some("All green.".into());
        });
        d.change(id, |r, _| r.state = SessionState::Working);
        assert!(d.flush(Duration::from_secs(5)).await);
        let client = pool.get().await.unwrap();
        let said: Vec<String> = client
            .query("SELECT said FROM inbox ORDER BY n", &[])
            .await
            .unwrap()
            .iter()
            .map(|row| row.get(0))
            .collect();
        assert_eq!(said, ["[Finished]"]);
    })
    .await;
}

/// The inbox itself refuses it: told once it takes it, or let go when it
/// never will, holding up neither the queue nor a stop.
#[tokio::test]
async fn a_notice_its_inbox_refuses_is_told_later_or_let_go_when_it_never_can_be() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, id) = watched(&pool, dir.path()).await;
        d.change(id, |r, _| r.state = SessionState::Working);
        d.persisted().await;
        sql(
            &pool,
            "CREATE TABLE inbox (n BIGSERIAL, said TEXT);
             CREATE TABLE inbox_refusing (code TEXT NOT NULL);
             CREATE FUNCTION inbox_written() RETURNS trigger LANGUAGE plpgsql AS $$
             DECLARE refused TEXT;
             BEGIN
                 SELECT code INTO refused FROM inbox_refusing LIMIT 1;
                 IF refused IS NOT NULL THEN
                     RAISE EXCEPTION 'refused by the test' USING ERRCODE = refused;
                 END IF;
                 RETURN NEW;
             END $$;
             CREATE TRIGGER inbox_written BEFORE INSERT ON inbox
                 FOR EACH ROW EXECUTE FUNCTION inbox_written();
             ALTER TABLE sessions ADD CONSTRAINT never_done CHECK (state <> 'done') NOT VALID;",
        )
        .await;
        d.store()
            .notice_bosses_with(std::sync::Arc::new(Inbox::default()));

        for (code, waits, told) in [(PASSING, true, 1), (FULL, true, 1), (REFUSING, false, 0)] {
            sql(
                &pool,
                &format!("DELETE FROM inbox; INSERT INTO inbox_refusing VALUES ('{code}')"),
            )
            .await;
            d.change(id, |r, _| {
                r.state = SessionState::Done;
                r.last_reply = Some("All green.".into());
            });
            d.change(id, |r, _| r.state = SessionState::Working);
            let (asked, limit) = (std::time::Instant::now(), Duration::from_secs(5));
            assert_eq!(d.flush(limit).await, !waits, "{code}");
            assert!(asked.elapsed() < limit, "{code}: a stop waits for it");
            sql(&pool, "DELETE FROM inbox_refusing").await;
            assert!(d.flush(Duration::from_secs(5)).await, "{code}");
            let said: i64 = pool
                .get()
                .await
                .unwrap()
                .query_one("SELECT count(*) FROM inbox", &[])
                .await
                .unwrap()
                .get(0);
            assert_eq!(said, told, "{code}");
        }
    })
    .await;
}

/// A session that changes hands each time who hears of it is looked up: its
/// next boss hears, and is woken.
#[derive(Clone, Default)]
struct HandedOn {
    looked_up: Arc<AtomicUsize>,
    woken: Arc<parking_lot::Mutex<Vec<String>>>,
    boss: String,
}

#[async_trait]
impl BossNotices for HandedOn {
    async fn listening(&self) -> Option<Box<dyn Listening>> {
        Some(Box::new(self.clone()))
    }
}

#[async_trait]
impl Listening for HandedOn {
    async fn address(&self, noticed: Noticed<'_>) -> Option<Box<dyn Addressed>> {
        let Noticed::Session(_) = noticed else {
            return None;
        };
        let n = self.looked_up.fetch_add(1, Ordering::SeqCst);
        Some(Box::new(Self {
            boss: format!("boss {n}"),
            ..self.clone()
        }))
    }
}

#[async_trait]
impl Addressed for HandedOn {
    async fn record(&self, tx: &tokio_postgres::Transaction<'_>) -> eyre::Result<()> {
        tx.execute("INSERT INTO inbox (boss) VALUES ($1)", &[&self.boss])
            .await?;
        Ok(())
    }

    async fn recorded(&self, tx: &tokio_postgres::Transaction<'_>) -> eyre::Result<bool> {
        let told = tx
            .query_opt("SELECT 1 FROM inbox WHERE boss = $1", &[&self.boss])
            .await?;
        Ok(told.is_some())
    }

    async fn committed(&self) {
        self.woken.lock().push(self.boss.clone());
    }
}

/// The answer to a commit is lost, and the session has another boss by the
/// next try: told with the change or after it was refused, one boss hears of
/// it, and is woken. One that was never written is told all the same.
#[tokio::test]
async fn a_notice_whose_commit_was_lost_is_told_once_though_the_session_changed_hands() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, id) = watched(&pool, dir.path()).await;
        d.change(id, |r, _| r.state = SessionState::Working);
        d.persisted().await;
        sql(&pool, "CREATE TABLE inbox (n BIGSERIAL, boss TEXT)").await;
        let bosses = HandedOn::default();
        d.store().notice_bosses_with(Arc::new(bosses.clone()));

        for refused in [false, true] {
            if refused {
                sql(
                    &pool,
                    "ALTER TABLE sessions ADD CONSTRAINT never_done \
                     CHECK (state <> 'done') NOT VALID",
                )
                .await;
            }
            for lost in [LostCommit::Written, LostCommit::Unwritten] {
                sql(&pool, "DELETE FROM inbox").await;
                bosses.woken.lock().clear();
                let before = bosses.looked_up.load(Ordering::SeqCst);
                *d.store().lose_commit.lock() = Some(lost);
                d.change(id, |r, _| {
                    r.state = SessionState::Done;
                    r.last_reply = Some("All green.".into());
                });
                d.change(id, |r, _| r.state = SessionState::Working);
                eventually("all written", async || {
                    d.flush(Duration::from_secs(5)).await.then_some(())
                })
                .await;
                let at = format!("refused {refused}, {lost:?}");
                assert_eq!(*d.store().lose_commit.lock(), None, "{at}: lost");
                let looked_up = bosses.looked_up.load(Ordering::SeqCst) - before;
                assert!(looked_up >= 2, "{at}: tried again");
                let client = pool.get().await.unwrap();
                let told: Vec<String> = client
                    .query("SELECT boss FROM inbox ORDER BY n", &[])
                    .await
                    .unwrap()
                    .iter()
                    .map(|row| row.get(0))
                    .collect();
                assert_eq!(told.len(), 1, "{at}: {told:?}");
                assert_eq!(*bosses.woken.lock(), told, "{at}");
            }
        }
    })
    .await;
}

/// Bosses of whom one's conversation can't be read while `unreadable`
/// says so: the others hear without it.
struct OneUnread(PostgresPool);

#[async_trait]
impl BossNotices for OneUnread {
    async fn listening(&self) -> Option<Box<dyn Listening>> {
        Some(Box::new(Inbox::default()))
    }

    async fn all_listening(&self) -> eyre::Result<Option<Box<dyn Listening>>> {
        let client = self.0.get().await?;
        match client.execute("SELECT read_conversation()", &[]).await {
            Err(e) => {
                let e = eyre::Report::from(e);
                match told_later(&e) {
                    true => Err(e),
                    false => Ok(self.listening().await),
                }
            }
            Ok(_) => Ok(self.listening().await),
        }
    }
}

/// A boss that can't be looked up now is told later with the others; one
/// that never can be keeps none of them from hearing.
#[tokio::test]
async fn a_kept_notice_waits_for_a_boss_that_cant_be_looked_up_now() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, id) = watched(&pool, dir.path()).await;
        d.change(id, |r, _| r.state = SessionState::Working);
        d.persisted().await;
        sql(
            &pool,
            "CREATE TABLE inbox (n BIGSERIAL, said TEXT);
             CREATE TABLE unreadable (code TEXT NOT NULL);
             CREATE FUNCTION read_conversation() RETURNS void LANGUAGE plpgsql AS $$
             DECLARE refused TEXT;
             BEGIN
                 SELECT code INTO refused FROM unreadable LIMIT 1;
                 IF refused IS NOT NULL THEN
                     RAISE EXCEPTION 'refused by the test' USING ERRCODE = refused;
                 END IF;
             END $$;
             ALTER TABLE sessions ADD CONSTRAINT never_done CHECK (state <> 'done') NOT VALID;",
        )
        .await;
        d.store()
            .notice_bosses_with(std::sync::Arc::new(OneUnread(pool.clone())));

        for (code, waits) in [(PASSING, true), (FULL, true), (REFUSING, false)] {
            sql(
                &pool,
                &format!("DELETE FROM inbox; INSERT INTO unreadable VALUES ('{code}')"),
            )
            .await;
            d.change(id, |r, _| {
                r.state = SessionState::Done;
                r.last_reply = Some("All green.".into());
            });
            d.change(id, |r, _| r.state = SessionState::Working);
            assert_eq!(d.flush(Duration::from_secs(5)).await, !waits, "{code}");
            sql(&pool, "DELETE FROM unreadable").await;
            assert!(d.flush(Duration::from_secs(5)).await, "{code}");
            let said: i64 = pool
                .get()
                .await
                .unwrap()
                .query_one("SELECT count(*) FROM inbox", &[])
                .await
                .unwrap()
                .get(0);
            assert_eq!(said, 1, "{code}: told once");
        }

        // A session lost with the hub is told of once, as the hub starts:
        // a boss that can't be looked up then keeps no other from hearing.
        sql(
            &pool,
            &format!("DELETE FROM inbox; INSERT INTO unreadable VALUES ('{PASSING}')"),
        )
        .await;
        d.0.state.lock().lost_at_start = [id].into();
        d.tell_bosses_lost().await;
        let said: i64 = pool
            .get()
            .await
            .unwrap()
            .query_one("SELECT count(*) FROM inbox", &[])
            .await
            .unwrap()
            .get(0);
        assert_eq!(said, 1, "the others hear");
    })
    .await;
}

/// Nothing is saved of a session once it is forgotten, so none runs under
/// its id again.
#[tokio::test]
async fn a_start_named_as_a_forgotten_session_is_refused() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, id) = watched(&pool, dir.path()).await;
        d.forget(id).await.unwrap();
        assert!(d.flush(Duration::from_secs(5)).await);
        assert_eq!(kept_name(&d, id).await, None);

        let new = || asking(dir.path(), "again", "Fix the login");
        assert!(matches!(
            d.create_handed(new(), id).await,
            Err(DeskError::Conflict(_))
        ));
        assert!(matches!(
            d.start_session(new(), Some(id), None, None, false, false)
                .await,
            Err(DeskError::Conflict(_))
        ));
        assert!(d.view(id).is_err());
        assert!(d.flush(Duration::from_secs(5)).await);
        assert_eq!(kept_name(&d, id).await, None);
    })
    .await;
}

/// The next start comes while the one that failed is still being undone.
#[tokio::test]
async fn a_failed_starts_delete_comes_before_the_next_start_under_its_id() {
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
        // A prompt that never went in is let go only once the test says.
        sql(
            &pool,
            "CREATE FUNCTION prompt_dropped() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN
                 PERFORM pg_advisory_xact_lock(190);
                 RETURN OLD;
             END $$;
             CREATE TRIGGER prompt_dropped BEFORE DELETE ON session_prompts
                 FOR EACH ROW EXECUTE FUNCTION prompt_dropped();",
        )
        .await;
        let client = pool.get().await.unwrap();
        client
            .batch_execute("SELECT pg_advisory_lock(190)")
            .await
            .unwrap();

        // Written down, it fails as it launches: its file can't be made.
        let hook = crate::claude::SessionFiles::of(&dir.path().join("run"), id).hook;
        std::fs::create_dir_all(&hook).unwrap();
        let failing = tokio::spawn(start("unstarted"));
        eventually("its undoing", async || {
            let waiting: i64 = client
                .query_one(
                    "SELECT count(*) FROM pg_locks WHERE locktype = 'advisory' \
                     AND objid = 190 AND NOT granted AND database = \
                     (SELECT oid FROM pg_database WHERE datname = current_database())",
                    &[],
                )
                .await
                .unwrap()
                .get(0);
            (waiting > 0).then_some(())
        })
        .await;
        assert!(d.view(id).is_err());
        // Asked on the test's own connection: the undoing holds two more.
        eventually("its record deleted", async || {
            let kept = client
                .query_opt("SELECT 1 FROM sessions WHERE id = $1", &[&id])
                .await
                .unwrap();
            kept.is_none().then_some(())
        })
        .await;
        std::fs::remove_dir(&hook).unwrap();

        let starting = tokio::spawn(start("written"));
        client
            .batch_execute("SELECT pg_advisory_unlock(190)")
            .await
            .unwrap();
        assert!(failing.await.unwrap().is_err());
        starting.await.unwrap().unwrap();
        assert!(d.flush(Duration::from_secs(5)).await);
        assert_eq!(kept_name(&d, id).await.as_deref(), Some("written"));
        assert!(d.0.store.charge(id).await.unwrap().is_some(), "its charge");
        assert!(d.charge_of(id).is_some(), "its charge, on Desk");
        let prompts: i64 = client
            .query_one(
                "SELECT count(*) FROM session_prompts WHERE session = $1",
                &[&id],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(prompts, 1, "its prompt");
    })
    .await;
}

/// A closed session isn't in the hub's memory after its restart.
#[tokio::test]
async fn a_start_named_as_a_closed_session_is_refused_and_leaves_it() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = watched(&pool, dir.path()).await;
        let mut closed = crate::store::tests::record_fixture("closed before");
        closed.state = SessionState::Closed;
        d.0.store.put(&closed).await.unwrap();
        // Were it started, it would fail: its prompt can't be kept.
        sql(&pool, "ALTER TABLE session_prompts RENAME TO prompts_gone").await;
        let new = asking(dir.path(), "again", "Fix the login");
        assert!(matches!(
            d.start_session(new, Some(closed.id), None, None, false, false)
                .await,
            Err(DeskError::Conflict(_))
        ));
        assert!(d.flush(Duration::from_secs(5)).await);
        assert_eq!(
            kept_name(&d, closed.id).await.as_deref(),
            Some("closed before")
        );
    })
    .await;
}

/// Written down first, and failed after: the record goes with it.
#[tokio::test]
async fn a_named_start_that_fails_once_written_down_leaves_no_record() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = watched(&pool, dir.path()).await;
        let id = Uuid::new_v4();
        // Its prompt can't be kept.
        sql(&pool, "ALTER TABLE session_prompts RENAME TO prompts_gone").await;
        let new = asking(dir.path(), "unstarted", "Fix the login");
        assert!(d.create_handed(new, id).await.is_err());
        assert_eq!(names_written(&pool, id).await, ["unstarted"]);
        sql(&pool, "ALTER TABLE prompts_gone RENAME TO session_prompts").await;
        assert!(d.flush(Duration::from_secs(5)).await);
        assert_eq!(kept_name(&d, id).await, None);
    })
    .await;
}

/// What a failed start left is still to be deleted: a next one under its
/// id, which may fail before it writes anything, doesn't call that off.
#[tokio::test]
async fn a_delete_still_refused_after_a_failed_start_outlives_the_next_start() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = watched(&pool, dir.path()).await;
        let id = Uuid::new_v4();
        refuse_deletes(&pool).await;
        // Written down, it fails as its prompt can't be kept.
        sql(&pool, "ALTER TABLE session_prompts RENAME TO prompts_gone").await;
        let new = asking(dir.path(), "unstarted", "Fix the login");
        assert!(d.create_handed(new, id).await.is_err());
        sql(&pool, "ALTER TABLE prompts_gone RENAME TO session_prompts").await;
        assert_eq!(kept_name(&d, id).await.as_deref(), Some("unstarted"));

        // Its group is gone, which is found before it is written down.
        let again = || {
            let mut new = asking(dir.path(), "again", "Fix the login");
            new.group = Some("g-gone".into());
            d.start_session(new, Some(id), None, None, false, false)
        };
        assert!(matches!(again().await, Err(DeskError::Internal(_))));
        allow(&pool).await;
        assert!(d.flush(Duration::from_secs(5)).await);
        assert_eq!(kept_name(&d, id).await, None, "what the first one left");
        assert!(matches!(again().await, Err(DeskError::Invalid(_))));
    })
    .await;
}

/// The sessions whose asked end is kept.
async fn ends_kept(d: &Desk) -> Vec<Uuid> {
    let kept = end_asked::kept(&d.0.store).await.unwrap();
    kept.into_keys().collect()
}

/// A hub started before the record of a close is written still needs to
/// know it was asked, whatever else is asked meanwhile.
#[tokio::test]
async fn what_was_asked_is_kept_until_the_record_of_the_end_is_written() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, id) = watched(&pool, dir.path()).await;
        let other = new_session(&d, dir.path()).await.id;
        d.persisted().await;

        refuse(&pool, Some(id), REFUSING).await;
        d.end(id, Some(By::you())).await.unwrap();
        assert!(!d.flush(Duration::from_secs(5)).await);
        assert_eq!(ends_kept(&d).await, [id]);
        d.stop_saved(other, Some(By::you())).await.unwrap();
        eventually("the other one stopping", async || {
            (d.view(other).unwrap().state == SessionState::Stopped).then_some(())
        })
        .await;
        eventually("the other's request going", async || {
            d.persisted().await;
            (ends_kept(&d).await == [id]).then_some(())
        })
        .await;

        let kept = d.0.store.get(id).await.unwrap().unwrap();
        assert!(kept.state.is_running(), "the registry has it running");
        let next = desk(pool.clone(), dir.path()).await;
        assert_eq!(next.view(id).unwrap().state, SessionState::Closed);
        assert!(!next.restore_offer().iter().any(|o| o.id == id));

        allow(&pool).await;
        assert!(next.flush(Duration::from_secs(5)).await);
        assert!(d.flush(Duration::from_secs(5)).await);
        assert!(ends_kept(&d).await.is_empty());
        let kept = d.0.store.get(id).await.unwrap().unwrap();
        assert_eq!(kept.state, SessionState::Closed);
    })
    .await;
}

#[tokio::test]
async fn a_session_started_again_is_asked_nothing_though_its_end_was_never_written() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, id) = watched(&pool, dir.path()).await;

        refuse(&pool, Some(id), REFUSING).await;
        d.stop_saved(id, Some(By::you())).await.unwrap();
        eventually("it stopping", async || {
            (d.view(id).unwrap().state == SessionState::Stopped).then_some(())
        })
        .await;
        assert!(!d.flush(Duration::from_secs(5)).await);
        assert_eq!(ends_kept(&d).await, [id]);

        d.resume(id, None, None).await.unwrap();
        assert!(!d.flush(Duration::from_secs(5)).await, "still refused");
        assert!(ends_kept(&d).await.is_empty());
    })
    .await;
}

/// The removal of a closed session, neither of them written, and its undo.
#[tokio::test]
async fn an_undone_removal_leaves_nothing_asked_of_the_session() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let (d, id) = watched(&pool, dir.path()).await;
        refuse(&pool, Some(id), REFUSING).await;
        sql(&pool, "UPDATE refusing SET deletes = TRUE").await;
        d.end(id, Some(By::you())).await.unwrap();
        let removing = tokio::spawn({
            let d = d.clone();
            async move { d.remove_closed(id).await }
        });
        eventually("its removal sent", async || {
            d.0.state.lock().forgotten.contains(&id).then_some(())
        })
        .await;
        wait_over().await;
        let kept = removing
            .await
            .unwrap()
            .unwrap()
            .expect("what brings it back");
        assert!(kept.unwritten);
        assert!(!d.flush(Duration::from_secs(5)).await);
        assert_eq!(ends_kept(&d).await, [id], "the registry has it running");

        allow(&pool).await;
        d.restore_removed(&kept).await.unwrap();
        assert!(d.flush(Duration::from_secs(5)).await);
        assert!(ends_kept(&d).await.is_empty());
        let kept = d.0.store.get(id).await.unwrap().unwrap();
        assert_eq!(kept.state, SessionState::Closed);
    })
    .await;
}
