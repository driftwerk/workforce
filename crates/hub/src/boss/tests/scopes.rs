//! §14 and §3.2: a boss switched off and on again, and one that leaves its
//! scope and comes back. Each switch on brings what the classic boss held
//! for a minute; each scope has a conversation and a DM of its own.

use workforce_desk::open_item::{NewItem, OpenKind};

use super::*;
use crate::boss::conversation;
use crate::boss::store::{ChannelState, ItemKind, PauseWhy};

/// The person's conversation with the boss over `scope`.
async fn of_scope(store: &dyn BossStore, scope: &str) -> Option<Conversation> {
    store
        .find(&BossKey {
            agent: BOSS.into(),
            person: PERSON.into(),
            scope: scope.into(),
        })
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn each_switch_on_brings_the_classic_boss_s_work_for_a_minute_and_no_longer() {
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::start(dir.path(), pool, &kept, &conversing("")).await;
        let store = kept.store.as_ref();
        let c = hub.conversation().await;
        let ask = |text: &'static str| {
            let d = hub.d.clone();
            async move {
                d.store()
                    .item_open(&NewItem::ask(BOSS, OpenKind::Ask, None, text))
                    .await
                    .unwrap();
            }
        };
        let asks = async || -> Vec<String> {
            store
                .items(c.id, false)
                .await
                .unwrap()
                .into_iter()
                .filter(|i| i.kind == ItemKind::Ask)
                .map(|i| i.title)
                .collect()
        };

        ask("Which region should the export run in?").await;
        hub.ready().await;
        assert_eq!(
            asks().await,
            ["Which region should the export run in?"],
            "within the minute"
        );

        kept.earlier(c.id, std::time::Duration::from_secs(61)).await;
        ask("Should the old export be deleted?").await;
        hub.ready().await;
        assert_eq!(asks().await.len(), 1, "a minute on, the classic boss's own");

        write_config(
            &hub.overseer,
            "[oversight]\nenabled = true\nlevel = \"act\"\n",
        );
        hub.ready().await;
        let off = store.conversation(c.id).await.unwrap().unwrap();
        assert_eq!(off.pause.map(|p| p.why), Some(PauseWhy::Config));

        write_config(&hub.overseer, &conversing(""));
        hub.ready().await;
        let on = store.conversation(c.id).await.unwrap().unwrap();
        assert_eq!(on.pause, None, "the same conversation goes on");
        assert_eq!(
            asks().await.len(),
            2,
            "brought what it held again: {:?}",
            asks().await
        );
        hub.ready().await;
        assert_eq!(asks().await.len(), 2, "once");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_boss_that_leaves_its_scope_and_comes_back_has_a_conversation_and_dm_each_time() {
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::start(dir.path(), pool, &kept, &conversing("")).await;
        let store = kept.store.as_ref();
        let sessions = &hub.overseer.sessions;
        let dm = || sessions.find(DESK_CHANNEL, PERSON).unwrap().unwrap();
        let main = hub.conversation().await;
        hub.record(&main, NoticeKind::TurnEnd, "Ticket 1 finished.")
            .await;

        hub.d
            .change_layout(|l| l.create("acme", "Acme", &[], None))
            .await
            .unwrap();
        write_config(&hub.overseer, &conversing("group = \"acme\"\n"));
        hub.ready().await;
        let acme = of_scope(store, "acme")
            .await
            .expect("a conversation of its own");
        assert_ne!(acme.id, main.id);
        assert_eq!(dm().id, acme.id.to_string(), "in a DM of its own");
        assert!(sessions
            .get(&main.id.to_string())
            .unwrap()
            .unwrap()
            .is_sealed());
        let left = store.conversation(main.id).await.unwrap().unwrap();
        assert!(
            left.key.scope.starts_with("main#left-"),
            "{}",
            left.key.scope
        );
        assert_eq!(left.pause.map(|p| p.why), Some(PauseWhy::Config));
        assert!(
            store.pending(main.id, 10).await.unwrap().is_empty(),
            "handed back"
        );
        assert_eq!(of_scope(store, "main").await, None);

        store.stop_person(PERSON, true).await.unwrap();
        write_config(&hub.overseer, &conversing(""));
        hub.ready().await;
        let back = of_scope(store, "main").await.expect("a new one for main");
        assert!(![main.id, acme.id].contains(&back.id));
        assert_eq!(dm().id, back.id.to_string());
        assert_eq!(
            back.pause.map(|p| p.why),
            Some(PauseWhy::GlobalStop),
            "made while the person has stopped them all"
        );

        store.stop_person(PERSON, false).await.unwrap();
        hub.ready().await;
        let pauses = async |id: Uuid| {
            store
                .conversation(id)
                .await
                .unwrap()
                .unwrap()
                .pause
                .map(|p| p.why)
        };
        assert_eq!(pauses(back.id).await, None);
        assert_eq!(
            pauses(acme.id).await,
            Some(PauseWhy::Config),
            "set aside, it stays so"
        );
        assert_eq!(pauses(main.id).await, Some(PauseWhy::Config));
    })
    .await;
}

/// A boss that leaves its scope sets main aside with its threads beside
/// it: each thread moves with main once, never set aside on its own. Only
/// the test sweeps: the hub's own first sweep could retire the thread before
/// its boss leaves, which
/// [`a_thread_retired_before_its_boss_leaves_moves_unpaused_and_runs_no_turn`]
/// covers.
#[tokio::test(flavor = "multi_thread")]
async fn a_boss_that_leaves_its_scope_sets_main_aside_with_its_threads_once() {
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::stopped(dir.path(), pool, &kept, &conversing("")).await;
        let store = kept.store.as_ref();
        let main = hub.conversation().await;
        let thread = store
            .ensure_child(Uuid::new_v4(), &main, None, "row-1")
            .await
            .unwrap();

        hub.d
            .change_layout(|l| l.create("acme", "Acme", &[], None))
            .await
            .unwrap();
        write_config(&hub.overseer, &conversing("group = \"acme\"\n"));
        hub.ready().await;

        let left = store.conversation(main.id).await.unwrap().unwrap();
        assert!(conversation::set_aside(&left), "{}", left.key.scope);
        let moved = store.conversation(thread.id).await.unwrap().unwrap();
        assert_eq!(moved.key, left.key.child(None, "row-1"));
        assert_eq!(
            moved.key.scope.matches(conversation::SET_ASIDE).count(),
            1,
            "{}",
            moved.key.scope
        );
        assert_eq!(
            moved.pause.as_ref().map(|p| p.why),
            Some(PauseWhy::Config),
            "{moved:?}"
        );
    })
    .await;
}

/// A sweep of a boss over its scope retires the threads of main's DM. One
/// retired just before its boss leaves moves with main and is not paused,
/// as only main's children not archived are. It runs no turn for want of a
/// pause: its boss no longer runs its family, so the runner refuses it.
#[tokio::test(flavor = "multi_thread")]
async fn a_thread_retired_before_its_boss_leaves_moves_unpaused_and_runs_no_turn() {
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::stopped(dir.path(), pool, &kept, &conversing("")).await;
        let store = kept.store.as_ref();
        let main = hub.conversation().await;
        let thread = store
            .ensure_child(Uuid::new_v4(), &main, None, "row-1")
            .await
            .unwrap();
        hub.ready().await;
        let retired = store.conversation(thread.id).await.unwrap().unwrap();
        assert_eq!(
            retired.child.map(|k| k.state),
            Some(ChannelState::Archived),
            "retired by the sweep"
        );

        hub.d
            .change_layout(|l| l.create("acme", "Acme", &[], None))
            .await
            .unwrap();
        write_config(&hub.overseer, &conversing("group = \"acme\"\n"));
        hub.ready().await;

        let left = store.conversation(main.id).await.unwrap().unwrap();
        assert!(conversation::set_aside(&left), "{}", left.key.scope);
        assert_eq!(left.pause.as_ref().map(|p| p.why), Some(PauseWhy::Config));
        let moved = store.conversation(thread.id).await.unwrap().unwrap();
        assert_eq!(moved.key, left.key.child(None, "row-1"));
        assert_eq!(moved.pause, None, "{moved:?}");

        // Woken for something new, the thread is refused by the runner that
        // runs the boss's conversation of the scope it is over now.
        let acme = of_scope(store, "acme").await.expect("its own");
        let (late, heard) = ("Ticket 1 finished late.", "Ticket 2 finished.");
        hub.record(&moved, NoticeKind::TurnEnd, late).await;
        hub.record(&acme, NoticeKind::TurnEnd, heard).await;
        let runner = hub.replica();
        runner.woken(moved.id).await.unwrap();
        runner.woken(acme.id).await.unwrap();
        eventually("the boss's own conversation run", async || {
            let rows = kept.inbox(acme.id).await;
            rows.iter().all(|r| r.state == "done").then_some(())
        })
        .await;
        let rows = kept.inbox(moved.id).await;
        assert!(
            matches!(rows.as_slice(), [r] if r.state == "pending" && r.gives == 0),
            "{rows:?}"
        );
        let sent = hub.sent().await;
        assert!(sent.iter().any(|body| body.contains(heard)));
        assert!(!sent.iter().any(|body| body.contains(late)));
    })
    .await;
}

/// What the conversation `id` is paused for.
async fn paused_for(store: &dyn BossStore, id: Uuid) -> Option<PauseWhy> {
    let c = store.conversation(id).await.unwrap().unwrap();
    c.pause.map(|p| p.why)
}

/// Two sweeps overlap: one read main while its boss still ran it, and
/// readies it only after the other set it aside, whole.
#[tokio::test(flavor = "multi_thread")]
async fn a_sweep_that_read_main_before_it_was_set_aside_lifts_no_pause_of_its_threads() {
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::stopped(dir.path(), pool, &kept, &conversing("")).await;
        let store = kept.store.as_ref();
        let read_before = hub.conversation().await;
        let thread = store
            .ensure_child(Uuid::new_v4(), &read_before, None, "row-1")
            .await
            .unwrap();

        hub.d
            .change_layout(|l| l.create("acme", "Acme", &[], None))
            .await
            .unwrap();
        write_config(&hub.overseer, &conversing("group = \"acme\"\n"));
        hub.ready().await;
        assert_eq!(
            paused_for(store, thread.id).await,
            Some(PauseWhy::Config),
            "the other sweep paused it"
        );

        conversation::readied(&hub.crew, &hub.bosses, &read_before)
            .await
            .unwrap();
        assert_eq!(
            paused_for(store, thread.id).await,
            Some(PauseWhy::Config),
            "and the late one leaves it so"
        );
        assert_eq!(
            paused_for(store, read_before.id).await,
            Some(PauseWhy::Config)
        );
    })
    .await;
}

/// Two sweeps overlap: one readies main while the other is part way through
/// setting it aside, held there by a lock on main's row.
#[tokio::test(flavor = "multi_thread")]
async fn a_sweep_readying_main_as_another_sets_it_aside_lifts_no_pause_of_its_threads() {
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::stopped(dir.path(), pool, &kept, &conversing("")).await;
        let store = kept.store.as_ref();
        let main = hub.conversation().await;
        let thread = store
            .ensure_child(Uuid::new_v4(), &main, None, "row-1")
            .await
            .unwrap();

        let mut client = kept.rows.get().await.unwrap();
        let row = client.transaction().await.unwrap();
        row.execute(
            "SELECT 1 FROM conversations WHERE id = $1 FOR NO KEY UPDATE",
            &[&main.id],
        )
        .await
        .unwrap();

        let leaving = tokio::spawn({
            let (bosses, main) = (hub.bosses.clone(), main.clone());
            async move {
                conversation::switched_off(&bosses, &main, true)
                    .await
                    .unwrap();
            }
        });
        eventually(
            "the one setting main aside waiting on its row",
            async || {
                row.query_one(
                    "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE NOT granted \
                 AND pg_backend_pid() = ANY(pg_blocking_pids(pid)))",
                    &[],
                )
                .await
                .unwrap()
                .get::<_, bool>(0)
                .then_some(())
            },
        )
        .await;

        let readying = tokio::spawn({
            let (crew, bosses) = (Arc::clone(&hub.crew), hub.bosses.clone());
            let main = main.clone();
            async move {
                conversation::readied(&crew, &bosses, &main).await.unwrap();
            }
        });
        eventually("the one readying main done, or waiting too", async || {
            // Asked outside the transaction, which would see one answer
            // for as long as it lasts.
            let waiting: i64 = kept
                .rows
                .get()
                .await
                .unwrap()
                .query_one(
                    "SELECT count(*) FROM pg_stat_activity \
                     WHERE datname = current_database() AND wait_event_type = 'Lock'",
                    &[],
                )
                .await
                .unwrap()
                .get(0);
            (readying.is_finished() || waiting >= 2).then_some(())
        })
        .await;
        row.commit().await.unwrap();
        leaving.await.unwrap();
        readying.await.unwrap();

        let left = store.conversation(main.id).await.unwrap().unwrap();
        assert!(conversation::set_aside(&left), "{}", left.key.scope);
        assert_eq!(left.pause.map(|p| p.why), Some(PauseWhy::Config));
        assert_eq!(
            paused_for(store, thread.id).await,
            Some(PauseWhy::Config),
            "paused with its main"
        );
    })
    .await;
}

/// A boss switched to classic and back has its threads go on with its main.
#[tokio::test(flavor = "multi_thread")]
async fn a_boss_switched_back_on_has_its_threads_go_on_with_main() {
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::stopped(dir.path(), pool, &kept, &conversing("")).await;
        let store = kept.store.as_ref();
        let main = hub.conversation().await;
        let thread = store
            .ensure_child(Uuid::new_v4(), &main, None, "row-1")
            .await
            .unwrap();

        conversation::switched_off(&hub.bosses, &main, false)
            .await
            .unwrap();
        for id in [main.id, thread.id] {
            assert_eq!(paused_for(store, id).await, Some(PauseWhy::Config));
        }

        let off = store.conversation(main.id).await.unwrap().unwrap();
        conversation::readied(&hub.crew, &hub.bosses, &off)
            .await
            .unwrap();
        for id in [main.id, thread.id] {
            assert_eq!(paused_for(store, id).await, None);
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn sweeps_making_the_conversation_at_once_make_one_and_set_none_aside() {
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::start(dir.path(), pool, &kept, &conversing("")).await;

        futures::future::join_all((0..8).map(|_| hub.ready())).await;

        let theirs = kept.store.of_person(PERSON).await.unwrap();
        assert!(
            matches!(theirs.as_slice(), [c] if c.key == BossKey::main(BOSS, PERSON) && c.pause.is_none()),
            "{theirs:?}"
        );
        let watches = kept
            .store
            .children(theirs[0].id, true)
            .await
            .unwrap()
            .into_iter()
            .filter(|c| c.child.as_ref().is_some_and(|k| k.watch))
            .count();
        assert_eq!(watches, 1, "and one Watch beside it");
    })
    .await;
}
