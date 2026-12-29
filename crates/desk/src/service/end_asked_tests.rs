//! A close or a stop asked for as the hub stops, before the session's
//! process has ended or once the hub has let go of it: the next hub still
//! does it.

use super::tests::{eventually, new_session, options};
use super::*;
use crate::store::build_pool;
use workforce_postgres::test_support::with_test_database;
use workforce_postgres::PostgresConfig;

#[derive(Clone, Copy)]
enum Ask {
    Close,
    Stop,
}

/// When an asked session's process ends.
#[derive(Clone, Copy, PartialEq)]
enum Ends {
    WhileAway,
    /// It is deaf to the hang-up, and still there when the next hub starts.
    NotByItself,
    /// As deaf, and asked only once the stopping hub had let go of its
    /// sessions, while it still answered. It is gone once that is answered.
    AskedLate,
}

/// Two hubs over one holder: what `ask` asked of the first `asked` sessions
/// reached their processes, and the first hub stopped before any had ended.
/// One more session was left alone.
struct Restarted {
    second: Desk,
    asked: Vec<(Uuid, u32)>,
    other: (Uuid, u32),
    holder: Holder,
    stop_holder: CancellationToken,
    _holder_dir: tempfile::TempDir,
    _dir: tempfile::TempDir,
}

fn runs(pid: u32) -> bool {
    // SAFETY: kill with no signal only asks.
    unsafe { libc::kill(pid as i32, 0) == 0 }
}

/// Stays up through a hang-up and a SIGTERM, saying which it is and that it
/// was hung up on, until it is told to leave (or half a minute has gone by).
fn deaf_cli(dir: &Path) -> PathBuf {
    let path = dir.join("deaf-cli");
    let dir = dir.display();
    workforce_common::executable::write(
        &path,
        format!(
            "#!/bin/sh\n\
             trap ': > \"{dir}/hung-up.'$$'\"' HUP\n\
             trap '' TERM\n\
             : > \"{dir}/up.$$\"\n\
             n=0\n\
             while [ $n -lt 600 ] && [ ! -e \"{dir}/leave.$$\" ]; do\n\
             n=$((n + 1)); sleep 0.05 & wait $!\n\
             done\n"
        ),
    )
    .unwrap();
    path
}

async fn there(what: &str, path: PathBuf) {
    eventually(what, async || path.exists().then_some(())).await;
}

async fn restarted(config: PostgresConfig, asked: usize, ask: Ask, ends: Ends) -> Restarted {
    let (holder_dir, socket, stop_holder) = crate::holder::tests::holder().await;
    let dir = tempfile::tempdir().unwrap();
    let cli = deaf_cli(dir.path());
    let mut opts = options(dir.path());
    opts.programs = crate::testing::programs(cli.clone(), cli);
    opts.holder = Some(HolderOptions {
        socket: socket.clone(),
        token: crate::holder::tests::TOKEN.into(),
    });

    // The first hub has a runtime of its own: once it has stopped, nothing
    // it had begun goes on, as nothing outlives the hub's process.
    let mut sessions = tokio::task::spawn_blocking({
        let (config, opts, at) = (config.clone(), opts.clone(), dir.path().to_path_buf());
        move || {
            let runtime = tokio::runtime::Runtime::new().unwrap();
            let sessions = runtime.block_on(first_hub(config, opts, &at, asked, ask, ends));
            runtime.shutdown_background();
            sessions
        }
    })
    .await
    .unwrap();
    let other = sessions.pop().unwrap();

    let holder = Holder::connect(&socket, crate::holder::tests::TOKEN)
        .await
        .unwrap();
    for (_, pid) in &sessions {
        assert!(
            ends == Ends::AskedLate || runs(*pid),
            "it ended before the hub had stopped"
        );
        if ends == Ends::WhileAway {
            std::fs::write(dir.path().join(format!("leave.{pid}")), "").unwrap();
        }
    }
    if ends == Ends::WhileAway {
        eventually("the asked ones ending while the hub is away", async || {
            let held = holder.list().await.unwrap();
            (held.iter().filter(|h| !h.exited).count() == 1).then_some(())
        })
        .await;
    }

    let second = Desk::start(
        DeskStore::from_pool(build_pool(&config).unwrap()),
        opts,
        Default::default(),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    Restarted {
        second,
        asked: sessions,
        other,
        holder,
        stop_holder,
        _holder_dir: holder_dir,
        _dir: dir,
    }
}

/// Starts `asked` sessions and one more, asks the first ones to end, and
/// stops once each has been hung up on (or stops first, and is gone once it
/// has answered): every session, the last left alone.
async fn first_hub(
    config: PostgresConfig,
    opts: Options,
    dir: &Path,
    asked: usize,
    ask: Ask,
    ends: Ends,
) -> Vec<(Uuid, u32)> {
    let pool = build_pool(&config).unwrap();
    DeskStore::migrate(&pool).await.unwrap();
    let cancel = CancellationToken::new();
    let first = Desk::start(
        DeskStore::from_pool(pool),
        opts,
        Default::default(),
        cancel.clone(),
    )
    .await
    .unwrap();
    let mut sessions = Vec::new();
    for n in 0..=asked {
        let s = new_session(&first, dir).await;
        first.change(s.id, |r, _| {
            r.cli_session_id = Some(format!("cli-{n}"));
            r.state = SessionState::Idle;
        });
        let pid = first.attach(s.id).unwrap().pid().unwrap();
        there("a session's program", dir.join(format!("up.{pid}"))).await;
        sessions.push((s.id, pid));
    }
    first.persisted().await;
    if ends == Ends::AskedLate {
        cancel.cancel();
        eventually("the first hub letting go", async || {
            first.0.state.lock().live.is_empty().then_some(())
        })
        .await;
        for (id, _) in &sessions[..asked] {
            let answer = match ask {
                Ask::Close => first.end(*id, Some(By::you())).await,
                Ask::Stop => first.stop_saved(*id, Some(By::you())).await,
            };
            if let Err(e) = answer {
                panic!("a stopping hub refused it: {e}");
            }
        }
        return sessions;
    }
    for (id, _) in &sessions[..asked] {
        let (first, id) = (first.clone(), *id);
        // Each by itself, as they come: a close waits for its process.
        tokio::spawn(async move {
            match ask {
                Ask::Close => drop(first.end(id, Some(By::you())).await),
                Ask::Stop => drop(first.stop(id, Some(By::you()))),
            }
        });
    }
    for (_, pid) in &sessions[..asked] {
        there("the hang-up", dir.join(format!("hung-up.{pid}"))).await;
    }
    cancel.cancel();
    sessions
}

impl Restarted {
    /// Each asked session is `state`, not running, not offered back and with
    /// no process left; the other was taken back as it was.
    async fn ended_as(self, state: SessionState) {
        let d = &self.second;
        for (id, pid) in &self.asked {
            if let Ok(v) = d.view(*id) {
                let now = d.attach(*id).ok().and_then(|pty| pty.pid());
                assert!(
                    !v.live,
                    "it runs after the restart, as {:?}: pid {now:?}, {pid} when it was asked to end",
                    v.state
                );
            }
            assert!(
                !d.restore_offer().iter().any(|o| o.id == *id),
                "it is offered back"
            );
        }
        d.persisted().await;
        for (id, pid) in &self.asked {
            let kept = d.0.store.get(*id).await.unwrap().unwrap();
            assert_eq!(kept.state, state);
            assert!(!kept.restore_offer, "it would be offered back");
            eventually("its process ending", async || (!runs(*pid)).then_some(())).await;
        }
        let (other, pid) = self.other;
        assert!(d.view(other).unwrap().live, "the other was taken back");
        assert_eq!(d.attach(other).unwrap().pid(), Some(pid), "as it was");
        eventually("the other being all that runs", async || {
            let held = self.holder.list().await.unwrap();
            let running: Vec<_> = held.iter().filter(|h| !h.exited).map(|h| h.pid).collect();
            (running == [Some(pid)]).then_some(())
        })
        .await;
        self.stop_holder.cancel();
    }
}

#[tokio::test]
async fn a_close_whose_process_ends_while_the_hub_is_away_is_a_close() {
    with_test_database(|config| async move {
        restarted(config, 1, Ask::Close, Ends::WhileAway)
            .await
            .ended_as(SessionState::Closed)
            .await;
    })
    .await;
}

#[tokio::test]
async fn a_close_whose_process_is_still_there_at_the_next_start_is_a_close() {
    with_test_database(|config| async move {
        restarted(config, 1, Ask::Close, Ends::NotByItself)
            .await
            .ended_as(SessionState::Closed)
            .await;
    })
    .await;
}

#[tokio::test]
async fn a_stop_whose_process_ends_while_the_hub_is_away_is_a_stop() {
    with_test_database(|config| async move {
        restarted(config, 1, Ask::Stop, Ends::WhileAway)
            .await
            .ended_as(SessionState::Stopped)
            .await;
    })
    .await;
}

#[tokio::test]
async fn a_stop_whose_process_is_still_there_at_the_next_start_is_a_stop() {
    with_test_database(|config| async move {
        restarted(config, 1, Ask::Stop, Ends::NotByItself)
            .await
            .ended_as(SessionState::Stopped)
            .await;
    })
    .await;
}

#[tokio::test]
async fn a_close_asked_of_a_hub_that_let_go_of_its_sessions_is_a_close() {
    with_test_database(|config| async move {
        restarted(config, 1, Ask::Close, Ends::AskedLate)
            .await
            .ended_as(SessionState::Closed)
            .await;
    })
    .await;
}

#[tokio::test]
async fn a_stop_asked_of_a_hub_that_let_go_of_its_sessions_is_a_stop() {
    with_test_database(|config| async move {
        restarted(config, 1, Ask::Stop, Ends::AskedLate)
            .await
            .ended_as(SessionState::Stopped)
            .await;
    })
    .await;
}

#[tokio::test]
async fn two_sessions_closed_at_the_same_moment_are_both_closed_by_the_next_hub() {
    with_test_database(|config| async move {
        restarted(config, 2, Ask::Close, Ends::WhileAway)
            .await
            .ended_as(SessionState::Closed)
            .await;
    })
    .await;
}

fn close_asked(terminal: Uuid) -> end_asked::EndAsked {
    end_asked::EndAsked {
        close: true,
        terminal: Some(terminal),
        at: Utc::now(),
    }
}

/// What is kept of the ends asked for, once every save so far is through.
async fn kept(d: &Desk) -> Option<Value> {
    d.persisted().await;
    let entry = d.0.store.state(end_asked::END_ASKED).await.unwrap();
    entry.map(|e| e.value)
}

#[tokio::test]
async fn a_request_left_for_another_process_or_a_removed_session_ends_nothing() {
    with_test_database(|config| async move {
        let (_holder_dir, socket, stop_holder) = crate::holder::tests::holder().await;
        let dir = tempfile::tempdir().unwrap();
        let mut opts = options(dir.path());
        opts.holder = Some(HolderOptions {
            socket,
            token: crate::holder::tests::TOKEN.into(),
        });
        let pool = build_pool(&config).unwrap();
        DeskStore::migrate(&pool).await.unwrap();
        let cancel = CancellationToken::new();
        let first = Desk::start(
            DeskStore::from_pool(pool.clone()),
            opts.clone(),
            Default::default(),
            cancel.clone(),
        )
        .await
        .unwrap();
        let s = new_session(&first, dir.path()).await;
        first.change(s.id, |r, _| r.state = SessionState::Idle);
        let pid = first.attach(s.id).unwrap().pid();
        first.persisted().await;
        // As left by a hub that started the session again without knowing
        // of the request, and for a session that is gone.
        let left = HashMap::from([
            (s.id, close_asked(Uuid::new_v4())),
            (Uuid::new_v4(), close_asked(Uuid::new_v4())),
        ]);
        let store = &first.0.store;
        store
            .put_state(end_asked::END_ASKED, &serde_json::json!(left))
            .await
            .unwrap();
        cancel.cancel();
        eventually("the first hub letting go", async || {
            first.0.state.lock().live.is_empty().then_some(())
        })
        .await;

        let second = Desk::start(
            DeskStore::from_pool(pool),
            opts,
            Default::default(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let v = second.view(s.id).unwrap();
        assert!(v.live, "taken back, as {:?}", v.state);
        assert_eq!(second.attach(s.id).unwrap().pid(), pid, "as it was");
        assert_eq!(kept(&second).await, Some(serde_json::json!({})));
        stop_holder.cancel();
    })
    .await;
}

#[tokio::test]
async fn a_session_ends_though_its_request_cannot_be_saved() {
    with_test_database(|config| async move {
        let dir = tempfile::tempdir().unwrap();
        let pool = build_pool(&config).unwrap();
        let d = super::tests::desk(pool.clone(), dir.path()).await;
        let s = new_session(&d, dir.path()).await;
        d.persisted().await;
        let mut client = pool.get().await.unwrap();
        let tx = client.transaction().await.unwrap();
        tx.batch_execute("LOCK TABLE state IN ACCESS EXCLUSIVE MODE")
            .await
            .unwrap();
        d.stop(s.id, None).unwrap();
        eventually("the session stopping", async || {
            (d.view(s.id).unwrap().state == SessionState::Stopped).then_some(())
        })
        .await;
        tx.rollback().await.unwrap();
        // And once its end is recorded, nothing is asked of it any more.
        eventually("the request going", async || {
            (kept(&d).await == Some(serde_json::json!({}))).then_some(())
        })
        .await;
    })
    .await;
}

#[tokio::test]
async fn a_stop_that_is_part_of_a_restart_is_not_kept() {
    with_test_database(|config| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = super::tests::desk(build_pool(&config).unwrap(), dir.path()).await;
        let s = new_session(&d, dir.path()).await;
        d.stop_to_start_again(s.id).unwrap();
        assert_eq!(kept(&d).await, None, "a hub started now brings it back");
    })
    .await;
}
