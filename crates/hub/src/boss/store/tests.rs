use std::time::Duration;

use chrono::{DateTime, Utc};
use uuid::Uuid;

use workforce_common::session::reassigned_channel;

use super::*;

/// A time a store keeps exactly: Postgres keeps microseconds.
fn exact(at: DateTime<Utc>) -> DateTime<Utc> {
    DateTime::from_timestamp_micros(at.timestamp_micros()).expect("in range")
}

fn minutes(n: i64) -> chrono::Duration {
    chrono::Duration::minutes(n)
}

/// A name no other test's rows share, as they share one database.
fn unique(name: &str) -> String {
    format!("{name}-{}", Uuid::new_v4().simple())
}

async fn conversation(store: &dyn BossStore, person: &str, scope: &str) -> Conversation {
    store
        .ensure(
            Uuid::new_v4(),
            &BossKey {
                agent: "desk".into(),
                person: person.into(),
                scope: scope.into(),
            },
        )
        .await
        .unwrap()
}

fn notice(conversation: Uuid, kind: NoticeKind, dedupe: &str) -> NewNotice {
    NewNotice {
        conversation,
        kind,
        source: "desk".into(),
        about: Some(format!("session:{dedupe}")),
        dedupe: dedupe.into(),
        text: format!("notice {dedupe}"),
        at: exact(Utc::now()),
    }
}

fn watch(conversation: Uuid, next_poll_at: DateTime<Utc>) -> Watch {
    let now = exact(Utc::now());
    Watch {
        id: Uuid::new_v4(),
        conversation,
        kind: WatchKind::Pr,
        repo: Some("driftwerk/workforce".into()),
        number: Some(618),
        run_id: None,
        branch: None,
        until_merged: false,
        note: "merge if green".into(),
        session: Some(Uuid::new_v4()),
        item: None,
        created_at: now,
        due_at: None,
        expires_at: now + chrono::Duration::hours(72),
        next_poll_at: exact(next_poll_at),
        polled_at: None,
        failures: 0,
        ended_at: None,
        outcome: None,
    }
}

fn item(conversation: Uuid, title: &str, position: i32) -> WorkItem {
    let now = exact(Utc::now());
    WorkItem {
        id: Uuid::new_v4(),
        conversation,
        parent: None,
        position,
        kind: ItemKind::Task,
        title: title.into(),
        detail: String::new(),
        state: ItemState::Open,
        holder: Holder::Boss,
        ticket: Some("DW-901".into()),
        pr: None,
        watch: None,
        waits_on: None,
        due_at: None,
        due_told_at: None,
        evidence: None,
        source: None,
        created_at: now,
        updated_at: now,
        done_at: None,
    }
}

fn transcript(conversation: Uuid, engine: CliKind, turn: i64, body: &[u8]) -> Transcript {
    Transcript {
        conversation,
        engine,
        thread: format!("thread-{turn}"),
        body: body.to_vec(),
        sha256: vec![turn as u8; 32],
        size: 10 * turn,
        turn,
        kept_at: Utc::now(),
    }
}

async fn lapsed_has(store: &dyn BossStore, id: Uuid) -> bool {
    store.lapsed().await.unwrap().iter().any(|c| c.id == id)
}

pub(super) async fn conversations(store: &dyn BossStore) {
    let person = unique("kingsley");
    let key = BossKey::main("desk", person.as_str());
    let made = store.ensure(Uuid::new_v4(), &key).await.unwrap();
    assert_eq!(made.key, key);
    assert_eq!(
        store.ensure(Uuid::new_v4(), &key).await.unwrap(),
        made,
        "one conversation per key"
    );
    assert!(
        store
            .ensure(made.id, &BossKey::main("desk", unique("sam")))
            .await
            .is_err(),
        "an id is one key's"
    );
    assert_eq!(store.find(&key).await.unwrap(), Some(made.clone()));
    assert_eq!(
        store.conversation(made.id).await.unwrap(),
        Some(made.clone())
    );
    assert_eq!(store.conversation(Uuid::new_v4()).await.unwrap(), None);
    assert_eq!(
        store.of_person(&person).await.unwrap(),
        std::slice::from_ref(&made)
    );
    assert!(store.begin_turn(Uuid::new_v4()).await.is_err());

    assert_eq!(store.begin_turn(made.id).await.unwrap(), 1);
    assert_eq!(store.begin_turn(made.id).await.unwrap(), 2);

    let reset = exact(Utc::now() + chrono::Duration::days(2));
    assert_eq!(
        store
            .pause(made.id, PauseWhy::Plan, Some(reset))
            .await
            .unwrap(),
        Pausing::Paused
    );
    let later = reset + minutes(5);
    assert_eq!(
        store
            .pause(made.id, PauseWhy::Plan, Some(later))
            .await
            .unwrap(),
        Pausing::Renewed
    );
    let pause = store
        .conversation(made.id)
        .await
        .unwrap()
        .unwrap()
        .pause
        .unwrap();
    assert_eq!((pause.why, pause.until), (PauseWhy::Plan, Some(later)));
    assert_eq!(
        store.pause(made.id, PauseWhy::Stop, None).await.unwrap(),
        Pausing::Paused,
        "the person's stop outranks a limit"
    );
    assert_eq!(
        store
            .pause(made.id, PauseWhy::Plan, Some(reset))
            .await
            .unwrap(),
        Pausing::Outranked
    );
    assert_eq!(
        store.resume(made.id, &[PauseWhy::Plan]).await.unwrap(),
        None,
        "a plan's reset lifts no stop"
    );
    let lifted = store
        .resume(made.id, &[PauseWhy::Stop, PauseWhy::Runaway])
        .await
        .unwrap()
        .unwrap();
    assert_eq!((lifted.why, lifted.until), (PauseWhy::Stop, None));
    assert_eq!(store.resume(made.id, &PauseWhy::ALL).await.unwrap(), None);

    let passed = exact(Utc::now() - minutes(1));
    store
        .pause(made.id, PauseWhy::Budget, Some(passed))
        .await
        .unwrap();
    assert!(lapsed_has(store, made.id).await);
    store.resume(made.id, &[PauseWhy::Budget]).await.unwrap();
    assert!(!lapsed_has(store, made.id).await);

    store.go_on(made.id, Some(reset)).await.unwrap();
    store.set_reseed(made.id, true).await.unwrap();
    assert!(store.mark_imported(made.id).await.unwrap());
    assert!(
        !store.mark_imported(made.id).await.unwrap(),
        "imported once"
    );
    assert_eq!(store.failed(made.id, "429").await.unwrap(), 1);
    assert_eq!(store.failed(made.id, "overloaded").await.unwrap(), 2);
    let kept = store.conversation(made.id).await.unwrap().unwrap();
    assert_eq!(kept.go_on_until, Some(reset));
    assert!(kept.reseed);
    assert!(kept.imported_at.is_some());
    assert_eq!(kept.turns, 2);
    assert_eq!(
        (kept.failures, kept.last_failure.as_deref()),
        (2, Some("overloaded"))
    );
    assert_eq!(store.succeeded(made.id).await.unwrap(), 2);
    assert_eq!(store.succeeded(made.id).await.unwrap(), 0);
    let kept = store.conversation(made.id).await.unwrap().unwrap();
    assert_eq!((kept.failures, kept.last_failure), (0, None));
    assert!(store.go_on(Uuid::new_v4(), None).await.is_err());
}

pub(super) async fn inbox(store: &dyn BossStore) {
    let person = unique("kingsley");
    let c = conversation(store, &person, "main").await.id;
    let other = conversation(store, &person, "group").await.id;
    assert!(store
        .record(&notice(Uuid::new_v4(), NoticeKind::TurnEnd, "x"))
        .await
        .is_err());

    let first = notice(c, NoticeKind::TurnEnd, "a");
    let a = store.record(&first).await.unwrap().expect("new");
    assert_eq!(store.record(&first).await.unwrap(), None, "recorded once");
    let b = store
        .record(&notice(c, NoticeKind::WatchEnd, "b"))
        .await
        .unwrap()
        .unwrap();
    let elsewhere = store
        .record(&notice(other, NoticeKind::TurnEnd, "a"))
        .await
        .unwrap();
    assert!(elsewhere.is_some(), "dedupe is per conversation");

    let pending = store.pending(c, 40).await.unwrap();
    assert_eq!(pending.iter().map(|n| n.seq).collect::<Vec<_>>(), [a, b]);
    assert_eq!(pending[0].notice, first);
    assert_eq!(
        (pending[0].state, pending[0].gives),
        (NoticeState::Pending, 0)
    );
    assert_eq!(store.pending(c, 1).await.unwrap().len(), 1, "oldest first");

    assert_eq!(store.give(c, &[a, b], "t1").await.unwrap(), [a, b]);
    assert!(
        store.give(c, &[a], "t2").await.unwrap().is_empty(),
        "given once"
    );
    assert!(store.pending(c, 40).await.unwrap().is_empty());
    assert_eq!(store.settle(c, "t0").await.unwrap(), 0, "only its turn's");
    assert_eq!(store.release(c).await.unwrap(), 2);
    let again = store.pending(c, 40).await.unwrap();
    assert!(again.iter().all(|n| n.gives == 1 && n.given_turn.is_none()));
    assert_eq!(store.give(c, &[a], "t2").await.unwrap(), [a]);
    assert_eq!(store.settle(c, "t2").await.unwrap(), 1);
    let left = store.pending(c, 40).await.unwrap();
    assert_eq!(left.iter().map(|n| n.seq).collect::<Vec<_>>(), [b]);

    let said = store
        .record(&notice(c, NoticeKind::Person, "said"))
        .await
        .unwrap()
        .unwrap();
    let typed = store
        .record(&notice(c, NoticeKind::PersonElsewhere, "typed"))
        .await
        .unwrap()
        .unwrap();
    let before = store.now().await.unwrap();
    store.give(c, &[said], "t3").await.unwrap();
    let since = store.now().await.unwrap();
    let unseen = store.person_words(c, since).await.unwrap();
    assert_eq!(
        unseen.iter().map(|n| n.seq).collect::<Vec<_>>(),
        [typed],
        "given before the call counts as seen"
    );
    let unseen = store.person_words(c, before).await.unwrap();
    assert_eq!(
        unseen.iter().map(|n| n.seq).collect::<Vec<_>>(),
        [said, typed]
    );

    let waiting = |at| async move {
        store
            .waiting(at)
            .await
            .unwrap()
            .into_iter()
            .map(|c| c.id)
            .collect::<Vec<_>>()
    };
    assert!(waiting(Utc::now() - minutes(1)).await.is_empty());
    let soon = waiting(Utc::now() + minutes(1)).await;
    assert!(soon.contains(&c) && soon.contains(&other));

    assert_eq!(store.hand_back(other, "runtime off").await.unwrap(), 1);
    assert!(store.pending(other, 40).await.unwrap().is_empty());
    assert!(!waiting(Utc::now() + minutes(1)).await.contains(&other));
    assert_eq!(store.prune(Utc::now() - minutes(1)).await.unwrap(), 0);
    assert_eq!(
        store.prune(Utc::now() + minutes(1)).await.unwrap(),
        2,
        "the settled one and the one handed back"
    );
    assert_eq!(store.pending(c, 40).await.unwrap().len(), 2);
}

pub(super) async fn watches(store: &dyn BossStore) {
    let c = conversation(store, &unique("kingsley"), "main").await.id;
    let other = conversation(store, &unique("sam"), "main").await.id;
    let due = watch(c, Utc::now() - minutes(1));
    let Opened::New(opened) = store.open_watch(&due, 2).await.unwrap() else {
        panic!("opened");
    };
    assert_eq!(opened, due);
    assert_eq!(
        store.open_watch(&due, 2).await.unwrap(),
        Opened::Exists(due.clone())
    );
    let later = Watch {
        created_at: due.created_at + chrono::Duration::seconds(1),
        ..watch(c, Utc::now() + minutes(10))
    };
    store.open_watch(&later, 2).await.unwrap();
    let Opened::Full(open) = store.open_watch(&watch(c, Utc::now()), 2).await.unwrap() else {
        panic!("full");
    };
    assert_eq!(open, [due.clone(), later.clone()]);
    assert!(store
        .open_watch(&watch(Uuid::new_v4(), Utc::now()), 2)
        .await
        .is_err());
    let theirs = watch(other, Utc::now() - minutes(1));
    store.open_watch(&theirs, 2).await.unwrap();

    let lease = Duration::from_secs(60);
    let (one, two) = tokio::join!(
        store.take_due_watches(lease, 10),
        store.take_due_watches(lease, 10)
    );
    let mut taken: Vec<Uuid> = one
        .unwrap()
        .into_iter()
        .chain(two.unwrap())
        .map(|w| w.id)
        .collect();
    taken.sort();
    let mut expected = vec![due.id, theirs.id];
    expected.sort();
    assert_eq!(taken, expected, "each due watch taken once");
    assert!(store.take_due_watches(lease, 10).await.unwrap().is_empty());

    let next = exact(Utc::now() - minutes(1));
    store.polled(due.id, 2, next).await.unwrap();
    let polled = store.take_due_watches(lease, 10).await.unwrap();
    assert_eq!(polled.len(), 1);
    assert_eq!((polled[0].id, polled[0].failures), (due.id, 2));
    assert!(polled[0].polled_at.is_some());

    assert!(store
        .end_watch(due.id, "green", &notice(other, NoticeKind::WatchEnd, "w"))
        .await
        .is_err());
    let ended = notice(c, NoticeKind::WatchEnd, "watch-end");
    let seq = store.end_watch(due.id, "green", &ended).await.unwrap();
    assert!(seq.is_some());
    assert_eq!(
        store.end_watch(due.id, "green", &ended).await.unwrap(),
        None,
        "told once"
    );
    assert_eq!(
        store.watches(c).await.unwrap(),
        std::slice::from_ref(&later)
    );
    let recorded = store.pending(c, 40).await.unwrap();
    assert_eq!(recorded.len(), 1);
    assert_eq!((Some(recorded[0].seq), &recorded[0].notice), (seq, &ended));

    assert!(
        !store.cancel_watch(other, later.id, "ended").await.unwrap(),
        "only its own conversation's"
    );
    assert!(!store.cancel_watch(c, due.id, "ended").await.unwrap());
    assert!(store.cancel_watch(c, later.id, "ended").await.unwrap());
    assert!(!store.cancel_watch(c, later.id, "ended").await.unwrap());
    assert!(store.watches(c).await.unwrap().is_empty());
    assert_eq!(
        store.pending(c, 40).await.unwrap().len(),
        1,
        "the boss isn't told of its own end"
    );
}

pub(super) async fn work(store: &dyn BossStore) {
    let c = conversation(store, &unique("kingsley"), "main").await.id;
    let goal = WorkItem {
        kind: ItemKind::Goal,
        source: Some("plan:7".into()),
        ..item(c, "Ship A, B, C", 0)
    };
    assert_eq!(store.add_item(&goal).await.unwrap(), goal);
    assert_eq!(
        store
            .add_item(&WorkItem {
                id: Uuid::new_v4(),
                ..goal.clone()
            })
            .await
            .unwrap(),
        goal,
        "imported once"
    );
    let tasks: Vec<WorkItem> = ["C", "A", "B"]
        .iter()
        .zip([3, 1, 2])
        .map(|(title, position)| WorkItem {
            parent: Some(goal.id),
            ..item(c, title, position)
        })
        .collect();
    for task in &tasks {
        store.add_item(task).await.unwrap();
    }
    assert!(store
        .add_item(&WorkItem {
            parent: Some(Uuid::new_v4()),
            ..item(c, "orphan", 0)
        })
        .await
        .is_err());

    let titles = |items: Vec<WorkItem>| items.into_iter().map(|i| i.title).collect::<Vec<_>>();
    assert_eq!(
        titles(store.items(c, false).await.unwrap()),
        ["Ship A, B, C", "A", "B", "C"]
    );

    let session = Uuid::new_v4();
    let a = WorkItem {
        state: ItemState::Done,
        holder: Holder::Session(session),
        evidence: Some("PR #10 merged".into()),
        done_at: Some(exact(Utc::now())),
        ..tasks[1].clone()
    };
    let saved = store.save_item(&a).await.unwrap().unwrap();
    assert_eq!(
        (&saved.state, &saved.holder, &saved.evidence),
        (&a.state, &a.holder, &a.evidence)
    );
    assert!(saved.updated_at >= a.created_at);
    assert_eq!(store.item(a.id).await.unwrap(), Some(saved));
    assert_eq!(
        titles(store.items(c, true).await.unwrap()),
        ["Ship A, B, C", "B", "C"]
    );
    assert_eq!(
        store
            .save_item(&WorkItem {
                conversation: Uuid::new_v4(),
                ..a.clone()
            })
            .await
            .unwrap(),
        None
    );

    let due_at = exact(Utc::now() - minutes(1));
    let b = WorkItem {
        due_at: Some(due_at),
        ..tasks[2].clone()
    };
    store.save_item(&b).await.unwrap();
    let not_yet = WorkItem {
        due_at: Some(exact(Utc::now() + minutes(30))),
        ..tasks[0].clone()
    };
    store.save_item(&not_yet).await.unwrap();
    let due = store.due_items(10).await.unwrap();
    assert_eq!(due.iter().map(|i| i.id).collect::<Vec<_>>(), [b.id]);
    let told = notice(c, NoticeKind::Due, "due-b");
    assert!(store.fire_due(b.id, due_at, &told).await.unwrap().is_some());
    assert_eq!(
        store.fire_due(b.id, due_at, &told).await.unwrap(),
        None,
        "told once"
    );
    assert!(store.due_items(10).await.unwrap().is_empty());

    tokio::time::sleep(Duration::from_millis(20)).await;
    let rearmed = exact(Utc::now());
    let b = store.item(b.id).await.unwrap().unwrap();
    store
        .save_item(&WorkItem {
            due_at: Some(rearmed),
            ..b.clone()
        })
        .await
        .unwrap();
    assert!(
        store
            .due_items(10)
            .await
            .unwrap()
            .iter()
            .any(|i| i.id == b.id),
        "a later due_at is owed again"
    );
    assert!(store
        .fire_due(b.id, rearmed, &notice(c, NoticeKind::Due, "due-b-2"))
        .await
        .unwrap()
        .is_some());
    let kept = store.item(b.id).await.unwrap().unwrap();
    assert!(kept.due_told_at >= Some(rearmed));
    assert!(!kept.due_by(Utc::now()));
}

pub(super) async fn transcripts(store: &dyn BossStore) {
    let c = conversation(store, &unique("kingsley"), "main").await.id;
    assert!(store
        .keep_transcript(&transcript(Uuid::new_v4(), CliKind::Codex, 1, b"x"))
        .await
        .is_err());
    assert!(store
        .keep_transcript(&transcript(c, CliKind::ClaudeCode, 2, b"two"))
        .await
        .unwrap());
    assert!(
        !store
            .keep_transcript(&transcript(c, CliKind::ClaudeCode, 1, b"one"))
            .await
            .unwrap(),
        "an older turn never overwrites"
    );
    assert!(store
        .keep_transcript(&transcript(c, CliKind::ClaudeCode, 2, b"two again"))
        .await
        .unwrap());
    assert!(store
        .keep_transcript(&transcript(c, CliKind::Codex, 1, b"codex"))
        .await
        .unwrap());
    let kept = store
        .transcript(c, CliKind::ClaudeCode)
        .await
        .unwrap()
        .unwrap();
    let expected = transcript(c, CliKind::ClaudeCode, 2, b"two again");
    assert_eq!(
        Transcript {
            kept_at: kept.kept_at,
            ..expected
        },
        kept
    );
    assert_eq!(
        store
            .transcript(c, CliKind::Codex)
            .await
            .unwrap()
            .unwrap()
            .body,
        b"codex"
    );
}

pub(super) async fn people(store: &dyn BossStore) {
    let (slack, kingsley, sam) = (unique("slack:U1"), unique("kingsley"), unique("sam"));
    let moved = conversation(store, &slack, "group-a").await;
    let clash = conversation(store, &slack, "main").await;
    let theirs = conversation(store, &kingsley, "main").await;
    assert_eq!(store.reassign_person(&slack, &slack, "x").await.unwrap(), 0);
    assert_eq!(
        store
            .reassign_person(&slack, &kingsley, "slack")
            .await
            .unwrap(),
        2
    );
    let mut scopes: Vec<(Uuid, String)> = store
        .of_person(&kingsley)
        .await
        .unwrap()
        .into_iter()
        .map(|c| (c.id, c.key.scope))
        .collect();
    scopes.sort();
    let mut expected = vec![
        (moved.id, "group-a".to_string()),
        (clash.id, reassigned_channel("main", "slack")),
        (theirs.id, "main".to_string()),
    ];
    expected.sort();
    assert_eq!(scopes, expected, "both kept, the moved one marked");

    store
        .record(&notice(theirs.id, NoticeKind::Person, "p"))
        .await
        .unwrap();
    store
        .open_watch(&watch(theirs.id, Utc::now()), 50)
        .await
        .unwrap();
    store.add_item(&item(theirs.id, "owed", 0)).await.unwrap();
    store
        .keep_transcript(&transcript(theirs.id, CliKind::ClaudeCode, 1, b"t"))
        .await
        .unwrap();
    let sams = conversation(store, &sam, "main").await;
    assert_eq!(store.forget_person(&kingsley).await.unwrap(), 3);
    assert!(store.of_person(&kingsley).await.unwrap().is_empty());
    assert!(store.pending(theirs.id, 40).await.unwrap().is_empty());
    assert!(store.watches(theirs.id).await.unwrap().is_empty());
    assert!(store.items(theirs.id, false).await.unwrap().is_empty());
    assert_eq!(
        store
            .transcript(theirs.id, CliKind::ClaudeCode)
            .await
            .unwrap(),
        None
    );
    assert_eq!(store.of_person(&sam).await.unwrap(), [sams]);
}

#[test]
fn a_pause_never_replaces_one_that_outranks_it() {
    use PauseWhy::*;
    assert_eq!(Plan.over(None), Pausing::Paused);
    assert_eq!(Plan.over(Some(Plan)), Pausing::Renewed);
    assert_eq!(Runaway.over(Some(Plan)), Pausing::Paused);
    assert_eq!(Config.over(Some(Budget)), Pausing::Paused);
    assert_eq!(Budget.over(Some(Config)), Pausing::Outranked);
    assert_eq!(GlobalStop.over(Some(Stop)), Pausing::Paused);
    for limit in [Plan, Limit, Budget, Runaway, Config] {
        assert_eq!(limit.over(Some(Stop)), Pausing::Outranked);
        assert_eq!(limit.over(Some(GlobalStop)), Pausing::Outranked);
    }
}

#[test]
fn a_holder_reads_back_as_written() {
    let session = Uuid::new_v4();
    for holder in [
        Holder::Session(session),
        Holder::Person,
        Holder::Boss,
        Holder::Outside("Matt".into()),
    ] {
        assert_eq!(Holder::parse(&holder.to_string()).unwrap(), holder);
    }
    for bad in ["", "session:nope", "outside:", "someone"] {
        assert!(Holder::parse(bad).is_err(), "{bad:?}");
    }
}

#[test]
fn an_item_is_due_once_per_due_time_while_open() {
    let now = Utc::now();
    let due = WorkItem {
        due_at: Some(now - minutes(1)),
        ..item(Uuid::new_v4(), "check back", 0)
    };
    assert!(due.due_by(now));
    assert!(!due.due_by(now - minutes(2)));
    assert!(!WorkItem {
        due_told_at: Some(now),
        ..due.clone()
    }
    .due_by(now));
    assert!(WorkItem {
        due_told_at: Some(now - minutes(5)),
        ..due.clone()
    }
    .due_by(now));
    assert!(!WorkItem {
        state: ItemState::Dropped,
        ..due
    }
    .due_by(now));
}

mod memory {
    use super::*;

    macro_rules! contract {
        ($($name:ident),+) => {$(
            #[tokio::test]
            async fn $name() {
                super::$name(&MemoryBossStore::default()).await;
            }
        )+};
    }

    contract!(conversations, inbox, watches, work, transcripts, people);
}

#[cfg(feature = "postgres")]
mod postgres {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    use super::super::postgres::{record_in, PostgresBossStore};
    use super::*;

    #[tokio::test(flavor = "multi_thread")]
    async fn postgres_keeps_the_boss_store_contract() {
        let ran = Arc::new(AtomicBool::new(false));
        let reached = Arc::clone(&ran);
        workforce_postgres::test_support::with_test_pool(
            PostgresBossStore::build_pool,
            |pool| async move {
                let store = PostgresBossStore::with_pool(pool.clone())
                    .await
                    .expect("store");
                PostgresBossStore::with_pool(pool.clone())
                    .await
                    .expect("the migration is idempotent");
                conversations(&store).await;
                inbox(&store).await;
                watches(&store).await;
                work(&store).await;
                transcripts(&store).await;
                people(&store).await;

                let c = conversation(&store, "matt", "main").await.id;
                let mut client = pool.get().await.unwrap();
                let tx = client.transaction().await.unwrap();
                record_in(&*tx, &notice(c, NoticeKind::Delivery, "rolled-back"))
                    .await
                    .unwrap();
                drop(tx);
                assert!(
                    store.pending(c, 40).await.unwrap().is_empty(),
                    "a notice goes with its source's transaction"
                );
                let tx = client.transaction().await.unwrap();
                record_in(&*tx, &notice(c, NoticeKind::Delivery, "kept"))
                    .await
                    .unwrap();
                tx.commit().await.unwrap();
                assert_eq!(store.pending(c, 40).await.unwrap().len(), 1);
                reached.store(true, Ordering::SeqCst);
            },
        )
        .await;
        assert!(
            ran.load(Ordering::SeqCst) || std::env::var("WORKFORCE_SKIP_POSTGRES_TESTS").is_ok(),
            "the Postgres test body ran"
        );
    }
}
