//! §14 and §3.2: a boss switched off and on again, and one that leaves its
//! scope and comes back. Each switch on brings what the classic boss held
//! for a minute; each scope has a conversation and a DM of its own.

use workforce_common::channels::desk::dm_thread_channel;
use workforce_desk::open_item::{NewItem, OpenKind};

use super::*;
use crate::boss::store::{ItemKind, PauseWhy};
use crate::boss::{channels, conversation};

/// The scope of a boss that oversees the group `acme`.
const ACME: &str = "group = \"acme\"\n";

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

/// A boss that oversees `acme`, on a hub started over what it left behind
/// in the scope before: main, on its DM, with a thread of its own session on
/// `row-1`, retired when `retired`. No sweep of this hub ever runs that
/// main, so none retires its thread or lifts its pause as a test goes
/// (VEL-153). The hub, main and the thread, the boss's scope just left.
async fn left_behind(
    dir: &Path,
    pool: PostgresPool,
    kept: &Kept,
    retired: bool,
) -> (Hub, Conversation, Conversation) {
    let (overseer, llm) = agent(dir, BOSS, "ok").await;
    write_config(&overseer, &conversing(ACME));
    let sessions = overseer.sessions.as_ref();
    let dm = sessions.get_or_create(DESK_CHANNEL, PERSON, BOSS).unwrap();
    sessions.save(&dm).unwrap();
    let bosses = Bosses::local(Arc::clone(&kept.store));
    let main = kept
        .store
        .ensure(dm.id.parse().unwrap(), &BossKey::main(BOSS, PERSON))
        .await
        .unwrap();
    let thread = channels::legacy(&bosses, sessions, &main, None, "row-1").await;
    if retired {
        let now = channels::retire(&bosses, main.id).await.unwrap();
        assert_eq!(now.iter().map(|c| c.id).collect::<Vec<_>>(), [thread.id]);
    }

    let hub = Hub::over(dir, pool, kept, overseer, Arc::new(llm), FAST).await;
    hub.d
        .change_layout(|l| l.create("acme", "Acme", &[], None))
        .await
        .unwrap();
    hub.ready().await;
    (hub, main, thread)
}

/// Main set aside takes its open thread with it: moved once, never set
/// aside on its own, and paused.
#[tokio::test(flavor = "multi_thread")]
async fn main_set_aside_takes_its_open_thread_with_it_once() {
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let (hub, main, thread) = left_behind(dir.path(), pool, &kept, false).await;
        let store = kept.store.as_ref();

        // And again, as every sweep after hands it back.
        for _ in 0..2 {
            let left = store.conversation(main.id).await.unwrap().unwrap();
            assert!(conversation::set_aside(&left), "{}", left.key.scope);
            assert_eq!(left.pause.as_ref().map(|p| p.why), Some(PauseWhy::Config));
            let moved = moved_once(&left, store, thread.id).await;
            assert!(moved.child.is_some_and(|k| !k.is_retired()));
            assert_eq!(moved.pause.map(|p| p.why), Some(PauseWhy::Config));
            hub.ready().await;
        }
    })
    .await;
}

/// A thread retired before its boss leaves its scope moves with main once,
/// and what reaches it after is given to no turn, while the boss is away or
/// once it is back, though the thread isn't paused. The same kind of notice
/// is given to a thread that isn't retired: a helper's.
#[tokio::test(flavor = "multi_thread")]
async fn a_retired_thread_moves_with_main_as_its_boss_leaves_its_scope_and_takes_no_turn() {
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let (hub, main, thread) = left_behind(dir.path(), pool, &kept, true).await;
        let store = kept.store.as_ref();
        let left = store.conversation(main.id).await.unwrap().unwrap();
        assert!(conversation::set_aside(&left), "{}", left.key.scope);
        assert_eq!(left.pause.as_ref().map(|p| p.why), Some(PauseWhy::Config));

        let late = "Ticket 7 finished late.";
        hub.record(&thread, NoticeKind::TurnEnd, late).await;
        for scope in [ACME, ""] {
            write_config(&hub.overseer, &conversing(scope));
            hub.ready().await;
            hub.replica().woken(thread.id).await.unwrap();
            let given = kept.inbox(thread.id).await[0].gives;
            assert_eq!(given, 0, "{scope:?}: given to no turn");
            let moved = moved_once(&left, store, thread.id).await;
            assert!(moved.child.is_some_and(|k| k.is_retired()));
            assert_eq!(moved.pause, None);
        }

        // A helper's thread, as no sweep retires one under the test.
        let back = hub.conversation().await;
        let sessions = hub.overseer.sessions.as_ref();
        let session = sessions
            .get_or_create(&dm_thread_channel("row-2"), PERSON, BOSS)
            .unwrap();
        let helper = store
            .ensure_helper(session.id.parse().unwrap(), &back, Uuid::new_v4(), "row-2")
            .await
            .unwrap();
        let control = "Ticket 8 finished late.";
        hub.record(&helper, NoticeKind::TurnEnd, control).await;
        hub.replica().woken(helper.id).await.unwrap();
        assert_eq!(kept.inbox(helper.id).await[0].gives, 1, "given to its turn");
        let sent = hub.sent().await;
        assert!(sent.iter().any(|round| round.contains(control)), "{sent:?}");
        assert!(!sent.iter().any(|round| round.contains(late)), "{sent:?}");
    })
    .await;
}

/// A thread is its boss's to run only under the scope it oversees now: one
/// set aside with its main never is. None here is retired or paused.
#[tokio::test(flavor = "multi_thread")]
async fn a_thread_is_run_only_under_the_scope_its_boss_oversees_now() {
    on_postgres(|pool, kept| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::start(dir.path(), pool, &kept, &conversing("")).await;
        let hands = HubHands::new(&hub.crew, hub.bosses.clone());
        let main = hub.conversation().await;
        let child = kept
            .store
            .ensure_child(Uuid::new_v4(), &main, None, "row-1")
            .await
            .unwrap();
        assert_eq!(child.pause, None);
        assert!(child.child.as_ref().is_some_and(|k| !k.is_retired()));
        let aside = BossKey {
            scope: format!(
                "{}{}{}",
                main.key.scope,
                conversation::SET_ASIDE,
                main.id.simple()
            ),
            ..main.key.clone()
        };
        let thread = |of: &BossKey| Conversation {
            key: of.child(None, "row-1"),
            ..child.clone()
        };

        let acme = BossKey {
            scope: "acme".into(),
            ..main.key.clone()
        };
        assert!(hands.conversing(&thread(&main.key)));
        assert!(!hands.conversing(&thread(&aside)), "set aside");

        hub.d
            .change_layout(|l| l.create("acme", "Acme", &[], None))
            .await
            .unwrap();
        write_config(&hub.overseer, &conversing(ACME));
        assert!(hands.conversing(&thread(&acme)));
        assert!(!hands.conversing(&thread(&main.key)), "of the scope left");
        assert!(!hands.conversing(&thread(&aside)), "set aside");
    })
    .await;
}

/// The thread `id` is on `row-1` of `left`, its main set aside, moved with
/// it once: as it reads now.
async fn moved_once(left: &Conversation, store: &dyn BossStore, id: Uuid) -> Conversation {
    let moved = store.conversation(id).await.unwrap().unwrap();
    assert_eq!(moved.key, left.key.child(None, "row-1"));
    assert_eq!(
        moved.key.scope.matches(conversation::SET_ASIDE).count(),
        1,
        "{}",
        moved.key.scope
    );
    moved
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
    })
    .await;
}
