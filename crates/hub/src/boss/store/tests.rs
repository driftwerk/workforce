use std::collections::HashSet;
use std::time::Duration;

use chrono::{DateTime, Utc};
use uuid::Uuid;

use workforce_common::session::reassigned_channel;

use super::*;
use crate::boss::work::asks;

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
        digest: None,
    }
}

/// A watch on a pull request no other is on.
fn watch(conversation: Uuid, next_poll_at: DateTime<Utc>) -> Watch {
    static NUMBER: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(1);
    let now = exact(Utc::now());
    Watch {
        id: Uuid::new_v4(),
        conversation,
        kind: WatchKind::Pr,
        repo: Some("driftwerk/workforce".into()),
        number: Some(NUMBER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)),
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
        name: None,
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
        carries: 0,
        carry_at: None,
        replied_at: None,
        work: Vec::new(),
        work_rev: 0,
        created_at: now,
        updated_at: now,
        done_at: None,
        held_by: None,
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
    store.owe_import(made.id).await.unwrap();
    assert!(
        store.mark_imported(made.id).await.unwrap(),
        "owed again once handed back"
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

    let group = conversation(store, &person, "group").await;
    assert!(
        store.rescope(made.id, "group").await.is_err(),
        "a key is one conversation's"
    );
    store.rescope(group.id, "group#left").await.unwrap();
    assert_eq!(
        store.find(&group.key).await.unwrap(),
        None,
        "out of its key's way"
    );
    store.rescope(made.id, "group").await.unwrap();
    assert_eq!(
        store.find(&group.key).await.unwrap().map(|c| c.id),
        Some(made.id)
    );
    assert!(store.rescope(Uuid::new_v4(), "main").await.is_err());
}

pub(super) async fn phones_in(store: &dyn BossStore) {
    let c = conversation(store, &unique("the-person"), "main").await.id;
    let phone = Uuid::new_v4();
    let record = async |dedupe: &str, phone| {
        let n = notice(c, NoticeKind::PersonElsewhere, dedupe);
        let kept = workforce_desk::phone::speaking(phone, store.record(&n)).await;
        kept.unwrap().unwrap()
    };
    let (theirs, said) = (
        record("theirs", None).await,
        record("said", Some(phone)).await,
    );
    let again = record("again", Some(phone)).await;
    store.give(c, &[theirs], "c:1").await.unwrap();
    assert!(store.phones_in(c).await.unwrap().is_empty());
    store.give(c, &[said, again], "c:1").await.unwrap();
    assert_eq!(store.phones_in(c).await.unwrap(), [phone], "once each");
    store.settle(c, "c:1").await.unwrap();
    assert!(store.phones_in(c).await.unwrap().is_empty(), "it is over");
    store.release(c, None).await.unwrap();
    assert!(store.phones_in(c).await.unwrap().is_empty());
}

pub(super) async fn taken_back(store: &dyn BossStore) {
    let c = conversation(store, &unique("the-person"), "main").await.id;
    let record = async |dedupe: &str| {
        let n = notice(c, NoticeKind::Person, dedupe);
        store.record(&n).await.unwrap().unwrap()
    };
    let (first, joined, waits) = (
        record("dm:1").await,
        record("dm:2").await,
        record("dm:3").await,
    );
    store.give(c, &[first], "c:1").await.unwrap();
    store.give(c, &[joined], "c:1:1").await.unwrap();
    let given = async |turn: &str| -> Vec<i64> {
        let given = store.given(c, turn).await.unwrap();
        given.iter().map(|n| n.seq).collect()
    };
    let take = async |dedupe: &str| store.take_back(c, dedupe, "Stopped.").await.unwrap();
    assert_eq!(given("c:1").await, [first, joined]);
    assert!(given("c:11").await.is_empty());
    assert!(!take("dm:1").await, "a turn has it");
    assert!(take("dm:3").await);
    assert!(!take("dm:3").await, "once");
    assert!(!take("dm:4").await, "never said");
    let kept = store.noticed(c, "dm:3").await.unwrap().unwrap();
    assert_eq!(
        (kept.seq, kept.state, kept.note.as_deref()),
        (waits, NoticeState::Done, Some("Stopped."))
    );
    assert!(store.pending(c, 10).await.unwrap().is_empty());
    store.settle(c, "c:1").await.unwrap();
    assert_eq!(given("c:1").await, [first, joined], "settled since too");
}

pub(super) async fn heard(store: &dyn BossStore) {
    let person = unique("the-person");
    let c = conversation(store, &person, "main").await.id;
    let other = conversation(store, &person, "group").await.id;
    let record = async |conversation: Uuid, kind: NoticeKind, dedupe: &str| {
        store
            .record(&notice(conversation, kind, dedupe))
            .await
            .unwrap()
            .unwrap()
    };
    let ended = record(c, NoticeKind::TurnEnd, "ended").await;
    store.give(c, &[ended], "c:1").await.unwrap();
    assert!(!store.heard(c, "c:1").await.unwrap(), "a session's turn");

    let words = record(c, NoticeKind::Person, "words").await;
    assert!(
        !store.heard(c, "c:2").await.unwrap(),
        "pending: not heard yet"
    );
    store.give(c, &[words], "c:2").await.unwrap();
    assert!(store.heard(c, "c:2").await.unwrap());
    store.settle(c, "c:2").await.unwrap();
    assert!(store.heard(c, "c:2").await.unwrap(), "still, once done");
    assert!(!store.heard(c, "c:1").await.unwrap(), "that turn alone");
    assert!(
        !store.heard(other, "c:2").await.unwrap(),
        "that conversation alone"
    );
    let more = record(c, NoticeKind::Person, "more").await;
    store.give(c, &[more], "c:3:1").await.unwrap();
    assert!(
        store.heard(c, "c:3").await.unwrap(),
        "given to a follow-up of it"
    );
    assert!(!store.heard(c, "c:31").await.unwrap());
    for turn in ["c:1", "c:3:1"] {
        store.settle(c, turn).await.unwrap();
    }

    let words = record(c, NoticeKind::Person, "words 4").await;
    let ended = record(c, NoticeKind::TurnEnd, "ended 4").await;
    store.give(c, &[words], "c:4").await.unwrap();
    store.give(c, &[ended], "c:4:1").await.unwrap();
    assert!(
        !store.heard(c, "c:4").await.unwrap(),
        "a follow-up of it wasn't theirs"
    );
    store.withdraw(c, "c:4:1").await.unwrap();
    assert!(
        store.heard(c, "c:4").await.unwrap(),
        "theirs alone: the follow-up never reached it"
    );
    store.give(c, &[ended], "c:4:1").await.unwrap();
    for turn in ["c:4", "c:4:1"] {
        store.settle(c, turn).await.unwrap();
    }
    assert!(!store.heard(c, "c:4").await.unwrap(), "nor once done");
    store.regive(c, "c:4", "c:5:answering").await.unwrap();
    assert!(
        !store.heard(c, "c:5").await.unwrap(),
        "nor the turn that answers for it"
    );

    assert_eq!(
        store.release(c, None).await.unwrap(),
        2,
        "both go back when that turn is lost"
    );
    store.give(c, &[words, ended], "c:55").await.unwrap();
    assert!(!store.heard(c, "c:55").await.unwrap(), "nor the next");
    store.settle(c, "c:55").await.unwrap();
    let late = record(c, NoticeKind::Person, "late").await;
    store.give(c, &[late], "c:55").await.unwrap();
    assert_eq!(
        store.release(c, None).await.unwrap(),
        1,
        "what a turn settled itself stays done"
    );

    let ended = record(c, NoticeKind::TurnEnd, "ended 6").await;
    let words = record(c, NoticeKind::Person, "words 6").await;
    store.give(c, &[ended, words], "c:6").await.unwrap();
    assert!(!store.heard(c, "c:6").await.unwrap(), "given both at once");

    let ended = record(c, NoticeKind::TurnEnd, "ended 7").await;
    let words = record(c, NoticeKind::Person, "words 7").await;
    store.give(c, &[ended], "c:7").await.unwrap();
    store.give(c, &[words], "c:7:1").await.unwrap();
    assert!(
        !store.heard(c, "c:7").await.unwrap(),
        "whichever came first"
    );

    let words = record(c, NoticeKind::Person, "words 8").await;
    store.give(c, &[words], "c:8").await.unwrap();
    store.settle(c, "c:8").await.unwrap();
    store.regive(c, "c:8", "c:9:answering").await.unwrap();
    assert!(
        store.heard(c, "c:9").await.unwrap(),
        "answering for a turn given theirs alone"
    );

    let words = record(c, NoticeKind::Person, "words 10").await;
    store.give(c, &[words], "c:10").await.unwrap();
    store.release(c, Some("c:10")).await.unwrap();
    store.give(c, &[words], "c:11").await.unwrap();
    assert!(
        store.heard(c, "c:11").await.unwrap(),
        "given again, still theirs alone"
    );

    let ended = record(c, NoticeKind::TurnEnd, "ended 12").await;
    let words = record(c, NoticeKind::Person, "words 12").await;
    store.give(c, &[ended, words], "c:12").await.unwrap();
    store.release(c, Some("c:12")).await.unwrap();
    store.give(c, &[words], "c:13").await.unwrap();
    assert!(
        !store.heard(c, "c:13").await.unwrap(),
        "what went back with them still waits"
    );
    store.release(c, Some("c:13")).await.unwrap();
    store.give(c, &[ended], "c:14").await.unwrap();
    store.settle(c, "c:14").await.unwrap();
    store.give(c, &[words], "c:15").await.unwrap();
    assert!(
        !store.heard(c, "c:15").await.unwrap(),
        "nor once another turn was given it"
    );

    let at = exact(store.now().await.unwrap());
    let slot = roundup_notice(c, "noon");
    assert!(store
        .open_roundup(c, "noon", at, Some(&slot))
        .await
        .unwrap());
    let due = store.noticed(c, &slot.dedupe).await.unwrap().unwrap().seq;
    let words = record(c, NoticeKind::Person, "words 16").await;
    store.give(c, &[due, words], "c:16").await.unwrap();
    store.release(c, Some("c:16")).await.unwrap();
    let id = store.roundup_at(c, "noon").await.unwrap().unwrap().id;
    let claim = store.claim_roundup(id).await.unwrap().unwrap();
    assert!(store.tell_roundup(id, claim, "row", &[]).await.unwrap());
    store.give(c, &[words], "c:17").await.unwrap();
    assert!(
        !store.heard(c, "c:17").await.unwrap(),
        "nor once the hub was done with it"
    );
}

pub(super) async fn asks(store: &dyn BossStore) {
    let person = unique("kingsley");
    let c = conversation(store, &person, "main").await.id;
    let other = conversation(store, &person, "group").await.id;
    let record = async |conversation: Uuid, kind: NoticeKind, dedupe: &str| {
        store
            .record(&notice(conversation, kind, dedupe))
            .await
            .unwrap()
            .unwrap()
    };
    let a = record(c, NoticeKind::Asked, "a").await;
    let ended = record(c, NoticeKind::TurnEnd, "ended").await;
    let b = record(c, NoticeKind::Asked, "b").await;
    record(other, NoticeKind::Asked, "a").await;
    let open = async || {
        store
            .open_asks(c, 40)
            .await
            .unwrap()
            .into_iter()
            .map(|n| n.seq)
            .collect::<Vec<_>>()
    };
    assert_eq!(open().await, [a, b], "its asks alone, oldest first");
    assert_eq!(store.open_asks(c, 1).await.unwrap()[0].seq, a);

    let now = Utc::now();
    assert!(store.claim_ask(c, a, now).await.unwrap());
    assert!(
        !store.claim_ask(c, a, now - minutes(1)).await.unwrap(),
        "claimed by one replica"
    );
    assert!(!store.claim_ask(other, b, now).await.unwrap());
    assert!(
        !store.claim_ask(c, ended, now).await.unwrap(),
        "only a question is claimed"
    );
    assert_eq!(open().await, [a, b], "claimed, not yet looked past");
    assert!(
        store
            .claim_ask(c, a, Utc::now() + minutes(1))
            .await
            .unwrap(),
        "a claim lapses"
    );

    assert!(store.mark_waited(c, a).await.unwrap());
    assert!(!store.mark_waited(c, a).await.unwrap(), "looked past once");
    assert!(!store.mark_waited(c, ended).await.unwrap());
    assert!(
        !store
            .claim_ask(c, a, Utc::now() + minutes(1))
            .await
            .unwrap(),
        "looked past, never claimed again"
    );
    assert_eq!(open().await, [b]);
    let marked = store.pending(c, 40).await.unwrap();
    let of = |seq: i64| marked.iter().find(|n| n.seq == seq).unwrap();
    assert!(of(a).waited_at.is_some() && of(a).wait_claimed_at.is_some());
    assert!(of(b).waited_at.is_none() && of(b).wait_claimed_at.is_none());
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
    assert_eq!(
        store.release(c, Some("t0")).await.unwrap(),
        0,
        "a late release never returns another turn's"
    );
    assert_eq!(store.release(c, Some("t1")).await.unwrap(), 2);
    let again = store.pending(c, 40).await.unwrap();
    assert!(again.iter().all(|n| n.gives == 1 && n.given_turn.is_none()));
    assert_eq!(store.give(c, &[a], "t2").await.unwrap(), [a]);
    assert_eq!(store.give(c, &[b], "t3").await.unwrap(), [b]);
    assert_eq!(
        store.release(c, None).await.unwrap(),
        2,
        "a stale claim returns every turn's"
    );
    assert_eq!(store.give(c, &[a], "t4").await.unwrap(), [a]);
    assert_eq!(store.settle(c, "t4").await.unwrap(), 1);
    let left = store.pending(c, 40).await.unwrap();
    assert_eq!(left.iter().map(|n| n.seq).collect::<Vec<_>>(), [b]);
    assert_eq!(left[0].gives, 2, "given twice, so it may have been seen");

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

    let waiting = |age| async move {
        store
            .waiting(age)
            .await
            .unwrap()
            .into_iter()
            .map(|c| c.id)
            .collect::<Vec<_>>()
    };
    assert!(waiting(Duration::from_secs(60)).await.is_empty());
    assert_eq!(waiting(Duration::ZERO).await, [c, other]);
    store.pause(c, PauseWhy::Stop, None).await.unwrap();
    assert_eq!(
        waiting(Duration::ZERO).await,
        [other],
        "a paused conversation runs no turns"
    );
    store.resume(c, &[PauseWhy::Stop]).await.unwrap();

    assert_eq!(store.hand_back(other, "runtime off").await.unwrap(), 1);
    assert!(store.pending(other, 40).await.unwrap().is_empty());
    assert_eq!(waiting(Duration::ZERO).await, [c]);
    assert_eq!(store.prune(Utc::now() - minutes(1)).await.unwrap(), 0);
    assert_eq!(
        store.prune(Utc::now() + minutes(1)).await.unwrap(),
        2,
        "the settled one and the one handed back"
    );
    assert_eq!(store.pending(c, 40).await.unwrap().len(), 2);

    let quiet = conversation(store, &person, "quiet").await.id;
    for event in ["opened", "told", "notes"] {
        store
            .record(&NewNotice {
                dedupe: format!("channel:{}:{event}:{}", Uuid::new_v4(), Uuid::new_v4()),
                ..notice(quiet, NoticeKind::Channel, event)
            })
            .await
            .unwrap();
    }
    assert!(
        !waiting(Duration::ZERO).await.contains(&quiet),
        "what needs nothing of main waits for its next turn"
    );
    store
        .record(&NewNotice {
            dedupe: format!("channel:{}:needs:{}", Uuid::new_v4(), Uuid::new_v4()),
            ..notice(quiet, NoticeKind::Channel, "needs")
        })
        .await
        .unwrap();
    assert!(waiting(Duration::ZERO).await.contains(&quiet));

    let lost = conversation(store, &person, "lost").await.id;
    let held = store
        .record(&notice(lost, NoticeKind::TurnEnd, "held"))
        .await
        .unwrap()
        .unwrap();
    store.give(lost, &[held], "l1").await.unwrap();
    assert!(
        waiting(Duration::ZERO).await.contains(&lost),
        "what a turn lost with its replica was given waits for another"
    );
    assert!(!waiting(Duration::from_secs(60)).await.contains(&lost));
    assert_eq!(
        store.withdraw(lost, "l0").await.unwrap(),
        0,
        "only its turn's"
    );
    assert_eq!(store.withdraw(lost, "l1").await.unwrap(), 1);
    let back = store.pending(lost, 40).await.unwrap();
    assert_eq!(
        (back[0].gives, back[0].given_turn.as_deref()),
        (0, None),
        "never reached the boss, so never seen"
    );
}

pub(super) async fn regives(store: &dyn BossStore) {
    let c = conversation(store, &unique("kingsley"), "main").await.id;
    let mut seqs = Vec::new();
    for (kind, dedupe) in [
        (NoticeKind::Person, "asked"),
        (NoticeKind::Person, "asked more"),
        (NoticeKind::TurnEnd, "ended"),
        (NoticeKind::Person, "later"),
    ] {
        seqs.push(
            store
                .record(&notice(c, kind, dedupe))
                .await
                .unwrap()
                .unwrap(),
        );
    }
    store.give(c, &seqs[..1], "c:1").await.unwrap();
    store.give(c, &seqs[1..3], "c:1:1").await.unwrap();
    store.give(c, &seqs[3..], "c:10").await.unwrap();
    assert_eq!(
        store.regive(c, "c:1", "c:2:answering").await.unwrap(),
        0,
        "only what was settled"
    );
    for turn in ["c:1", "c:1:1", "c:10"] {
        store.settle(c, turn).await.unwrap();
    }
    assert_eq!(
        store.regive(c, "c:1", "c:2:answering").await.unwrap(),
        2,
        "the person's words of the turn and its follow-ups, never another turn's"
    );
    let given = store
        .person_words(c, Utc::now() - minutes(5))
        .await
        .unwrap();
    assert_eq!(
        given
            .iter()
            .filter(|n| n.state == NoticeState::Given)
            .map(|n| (n.seq, n.given_turn.as_deref()))
            .collect::<Vec<_>>(),
        [
            (seqs[0], Some("c:2:answering")),
            (seqs[1], Some("c:2:answering"))
        ]
    );
    assert_eq!(store.settle(c, "c:2:answering").await.unwrap(), 2);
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
    assert_eq!(
        store
            .open_watch(
                &Watch {
                    id: Uuid::new_v4(),
                    note: "again".into(),
                    ..due.clone()
                },
                2
            )
            .await
            .unwrap(),
        Opened::Exists(due.clone()),
        "one wait on the same thing"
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
    assert!(
        store
            .open_watch(
                &Watch {
                    conversation: c,
                    ..theirs.clone()
                },
                50
            )
            .await
            .is_err(),
        "another conversation's watch is never this one's"
    );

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

    store.polled(due.id, 2, Duration::ZERO).await.unwrap();
    let polled = store.take_due_watches(lease, 10).await.unwrap();
    assert_eq!(polled.len(), 1);
    assert_eq!((polled[0].id, polled[0].failures), (due.id, 2));
    assert!(polled[0].polled_at.is_some());

    assert!(store
        .end_watch(
            due.id,
            "green",
            true,
            &notice(other, NoticeKind::WatchEnd, "w")
        )
        .await
        .is_err());
    let ended = notice(c, NoticeKind::WatchEnd, "watch-end");
    let seq = store
        .end_watch(due.id, "green", true, &ended)
        .await
        .unwrap();
    assert!(seq.is_some());
    assert_eq!(
        store
            .end_watch(due.id, "green", true, &ended)
            .await
            .unwrap(),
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
    assert_eq!(recorded[0].ended_well, Some(true), "kept with its notice");
    assert_eq!(store.prune(Utc::now() - minutes(1)).await.unwrap(), 0);
    assert_eq!(
        store.prune(Utc::now() + minutes(1)).await.unwrap(),
        1,
        "the ended watch, not its pending notice"
    );
    assert_eq!(store.pending(c, 40).await.unwrap().len(), 1);
    assert_eq!(
        store.watches(c).await.unwrap(),
        std::slice::from_ref(&later)
    );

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
    let elsewhere = conversation(store, &unique("sam"), "main").await.id;
    assert!(
        store
            .add_item(&WorkItem {
                parent: Some(goal.id),
                ..item(elsewhere, "under another's goal", 0)
            })
            .await
            .is_err(),
        "a parent is its own conversation's"
    );
    assert!(
        store
            .add_item(&WorkItem {
                conversation: elsewhere,
                ..goal.clone()
            })
            .await
            .is_err(),
        "another conversation's item is never this one's"
    );
    let selfish = item(c, "its own parent", 0);
    assert!(store
        .add_item(&WorkItem {
            parent: Some(selfish.id),
            ..selfish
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

    let finished = exact(Utc::now() - minutes(1));
    let done = store
        .save_item(&WorkItem {
            due_at: Some(finished),
            state: ItemState::Done,
            ..tasks[0].clone()
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        store
            .fire_due(done.id, finished, &notice(c, NoticeKind::Due, "due-c"))
            .await
            .unwrap(),
        None,
        "a finished item is never due"
    );
}

/// A reply is kept at its latest, only on the items it names, through
/// saves of theirs, until it is forgotten.
pub(super) async fn replies(store: &dyn BossStore) {
    let c = conversation(store, &unique("kingsley"), "main").await.id;
    let (ask, other) = (
        store.add_item(&item(c, "Draw the board", 0)).await.unwrap(),
        store.add_item(&item(c, "And the epics", 1)).await.unwrap(),
    );
    let replied_at = |id| async move { store.item(id).await.unwrap().unwrap().replied_at };
    let (earlier, later) = (exact(Utc::now() - minutes(5)), exact(Utc::now()));
    store.replied(&[ask.id], later).await.unwrap();
    store.replied(&[ask.id], earlier).await.unwrap();
    assert_eq!(replied_at(ask.id).await, Some(later), "kept at its latest");
    assert_eq!(replied_at(other.id).await, None, "only on the items named");
    store
        .save_item(&WorkItem {
            title: "Draw the whole board".into(),
            ..store.item(ask.id).await.unwrap().unwrap()
        })
        .await
        .unwrap();
    assert_eq!(replied_at(ask.id).await, Some(later), "a save keeps it");
    store.unreplied(&[ask.id, other.id]).await.unwrap();
    assert_eq!(replied_at(ask.id).await, None, "forgotten");
    store.replied(&[], later).await.unwrap();
}

pub(super) async fn carries(store: &dyn BossStore) {
    let c = conversation(store, &unique("kingsley"), "main").await.id;
    let ask = store
        .add_item(&item(c, "Clean up the board", 0))
        .await
        .unwrap();
    let past = exact(Utc::now() - minutes(1));
    assert!(store.carry(ask.id, None, past).await.unwrap());
    assert!(
        !store.carry(ask.id, None, exact(Utc::now())).await.unwrap(),
        "owed once until taken"
    );
    let later = store.add_item(&item(c, "Later", 1)).await.unwrap();
    store
        .carry(later.id, None, exact(Utc::now() + minutes(30)))
        .await
        .unwrap();
    let owed = store.carried_items(10).await.unwrap();
    assert!(owed
        .iter()
        .any(|i| i.id == ask.id && i.carry_at == Some(past)));
    assert!(!owed.iter().any(|i| i.id == later.id), "not yet");

    let back = notice(c, NoticeKind::CarryOn, "carry-1");
    let seq = store.fire_carry(ask.id, past, Some(&back)).await.unwrap();
    assert!(seq.is_some());
    assert_eq!(
        store.fire_carry(ask.id, past, Some(&back)).await.unwrap(),
        None,
        "taken once"
    );
    let kept = store.item(ask.id).await.unwrap().unwrap();
    assert_eq!((kept.carries, kept.carry_at), (1, None));
    assert_eq!(store.pending(c, 10).await.unwrap()[0].seq, seq.unwrap());

    store
        .save_item(&WorkItem {
            title: "Clean up the whole board".into(),
            ..kept.clone()
        })
        .await
        .unwrap();
    assert_eq!(
        store.item(ask.id).await.unwrap().unwrap().carries,
        1,
        "the boss's edits never touch how often it came back"
    );

    assert!(store.carry(ask.id, None, past).await.unwrap());
    assert_eq!(store.fire_carry(ask.id, past, None).await.unwrap(), None);
    let let_be = store.item(ask.id).await.unwrap().unwrap();
    assert_eq!(
        (let_be.carries, let_be.carry_at),
        (1, None),
        "let be without a notice, it isn't counted"
    );

    let left = store.add_item(&item(c, "Left", 2)).await.unwrap();
    assert!(store.carry(left.id, None, past).await.unwrap());
    let (at, why) = (exact(Utc::now()), "the person: they were told");
    assert!(
        !store.leave_to_person(left.id, at, why).await.unwrap(),
        "owed at another time"
    );
    let closed = |state| WorkItem {
        state,
        ..left.clone()
    };
    store.save_item(&closed(ItemState::Done)).await.unwrap();
    assert!(
        !store.leave_to_person(left.id, past, why).await.unwrap(),
        "closed meanwhile, it stays closed"
    );
    store.save_item(&closed(ItemState::Open)).await.unwrap();
    assert!(store.leave_to_person(left.id, past, why).await.unwrap());
    let left = store.item(left.id).await.unwrap().unwrap();
    assert_eq!(
        (left.state, left.holder, left.carries, left.carry_at),
        (ItemState::Waiting, Holder::Person, 0, None)
    );
    assert_eq!(left.waits_on.as_deref(), Some(why));

    store
        .save_item(&WorkItem {
            state: ItemState::Done,
            ..let_be
        })
        .await
        .unwrap();
    assert!(
        !store.carry(ask.id, None, past).await.unwrap(),
        "a closed item never comes back"
    );
    let elsewhere = conversation(store, &unique("sam"), "main").await.id;
    let later_at = store
        .item(later.id)
        .await
        .unwrap()
        .unwrap()
        .carry_at
        .unwrap();
    assert!(
        store
            .fire_carry(
                later.id,
                later_at,
                Some(&notice(elsewhere, NoticeKind::CarryOn, "x"))
            )
            .await
            .is_err(),
        "a notice is its item's conversation's"
    );
    assert!(store.pending(elsewhere, 10).await.unwrap().is_empty());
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
    assert_eq!(store.people().await.unwrap(), {
        let mut people = vec![(kingsley.clone(), 3), (sam.clone(), 1)];
        people.sort();
        people
    });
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
    assert_eq!(store.people().await.unwrap(), [(sam, 1)]);
}

/// Stopped for a message, a conversation is paused unless the person said
/// more since; one they stopped already stays so.
async fn stops_unless_said_since(store: &dyn BossStore) {
    let c = conversation(store, &Uuid::new_v4().to_string(), "")
        .await
        .id;
    let records = async |kind, dedupe: &str| {
        let recorded = store.record(&notice(c, kind, dedupe)).await;
        recorded.unwrap().unwrap()
    };
    let stops = async |seq| store.stop_unless_said_since(c, seq).await.unwrap();
    let paused = async || {
        let now = store.conversation(c).await.unwrap().unwrap();
        now.pause.map(|p| p.why)
    };
    let on = records(NoticeKind::Person, "m1").await;
    records(NoticeKind::TurnEnd, "e1").await;
    assert!(stops(on).await, "nothing of theirs since");
    assert_eq!(paused().await, Some(PauseWhy::Stop));
    store.resume(c, &[PauseWhy::Stop]).await.unwrap();

    let since = records(NoticeKind::Person, "m2").await;
    assert!(!stops(on).await);
    assert_eq!(paused().await, None);
    assert!(stops(since).await, "they said no more than that");
    assert!(stops(on).await, "it is stopped already");
    assert_eq!(paused().await, Some(PauseWhy::Stop));
    store.resume(c, &[PauseWhy::Stop]).await.unwrap();

    store.give(c, &[since], "t1").await.unwrap();
    assert!(stops(on).await, "a turn has what they said");
}

pub(super) async fn stops(store: &dyn BossStore) {
    let (kingsley, sam) = (unique("kingsley"), unique("sam"));
    let whys = async |id: Uuid| {
        let c = store.conversation(id).await.unwrap().unwrap();
        (c.pause.map(|p| p.why), c.beneath.map(|p| p.why))
    };
    let sorted = |mut ids: Vec<Uuid>| {
        ids.sort();
        ids
    };
    let ids = |changed: Vec<Conversation>| sorted(changed.into_iter().map(|c| c.id).collect());
    let main = conversation(store, &kingsley, "main").await;
    let stopped = conversation(store, &kingsley, "group-a").await;
    let held = conversation(store, &kingsley, "group-b").await;
    let limited = conversation(store, &kingsley, "group-c").await;
    let sams = conversation(store, &sam, "main").await;
    let reset = exact(Utc::now() + minutes(30));
    store.pause(stopped.id, PauseWhy::Stop, None).await.unwrap();
    store.pause(held.id, PauseWhy::Config, None).await.unwrap();
    store
        .pause(limited.id, PauseWhy::Limit, Some(reset))
        .await
        .unwrap();
    assert_eq!(store.person_stopped(&kingsley).await.unwrap(), None);
    assert!(
        store
            .stop_person(&kingsley, false)
            .await
            .unwrap()
            .is_empty(),
        "nothing to lift"
    );

    let changed = store.stop_person(&kingsley, true).await.unwrap();
    assert_eq!(
        ids(changed),
        sorted(vec![main.id, stopped.id, held.id, limited.id]),
        "it outranks every other pause"
    );
    assert_eq!(whys(main.id).await, (Some(PauseWhy::GlobalStop), None));
    assert_eq!(
        whys(stopped.id).await,
        (Some(PauseWhy::GlobalStop), Some(PauseWhy::Stop)),
        "the person's own stop kept beneath it"
    );
    let since = store
        .person_stopped(&kingsley)
        .await
        .unwrap()
        .expect("stopped");
    assert!(
        store.stop_person(&kingsley, true).await.unwrap().is_empty(),
        "once"
    );
    assert_eq!(
        store.person_stopped(&kingsley).await.unwrap(),
        Some(since),
        "since the first"
    );
    assert_eq!(whys(sams.id).await, (None, None), "theirs alone");
    assert_eq!(
        store.pause(main.id, PauseWhy::Stop, None).await.unwrap(),
        Pausing::Outranked,
        "a turn cut by it is never stopped by the person for it"
    );
    assert_eq!(whys(main.id).await, (Some(PauseWhy::GlobalStop), None));
    let handed = conversation(store, &kingsley, "group-f").await;
    assert_eq!(
        store
            .pause(handed.id, PauseWhy::Config, None)
            .await
            .unwrap(),
        Pausing::Outranked
    );
    assert_eq!(
        whys(handed.id).await,
        (Some(PauseWhy::GlobalStop), Some(PauseWhy::Config)),
        "handed back while it lasts, held so beneath it"
    );
    assert_eq!(
        store
            .lapsed()
            .await
            .unwrap()
            .iter()
            .find(|c| c.id == limited.id),
        None,
        "what is beneath it never lapses"
    );
    assert_eq!(
        store
            .resume(stopped.id, &[PauseWhy::Stop, PauseWhy::Failing])
            .await
            .unwrap(),
        None,
        "a conversation's own resume never lifts it"
    );
    assert_eq!(
        whys(stopped.id).await,
        (Some(PauseWhy::GlobalStop), None),
        "but lifts the person's own stop beneath it"
    );
    let made = conversation(store, &kingsley, "group-d").await;
    let pause = made.pause.expect("made while stopped");
    assert_eq!((pause.why, pause.at), (PauseWhy::GlobalStop, since));
    assert_eq!(conversation(store, &sam, "group-d").await.pause, None);

    let lifted = store.stop_person(&kingsley, false).await.unwrap();
    assert_eq!(
        ids(lifted),
        sorted(vec![
            main.id, stopped.id, held.id, limited.id, made.id, handed.id
        ])
    );
    assert_eq!(store.person_stopped(&kingsley).await.unwrap(), None);
    for id in [main.id, stopped.id, made.id] {
        assert_eq!(whys(id).await, (None, None), "nothing else held them");
    }
    assert_eq!(whys(held.id).await, (Some(PauseWhy::Config), None));
    assert_eq!(whys(handed.id).await, (Some(PauseWhy::Config), None));
    let back = store
        .conversation(limited.id)
        .await
        .unwrap()
        .unwrap()
        .pause
        .expect("its limit back");
    assert_eq!((back.why, back.until), (PauseWhy::Limit, Some(reset)));
    assert_eq!(conversation(store, &kingsley, "group-e").await.pause, None);

    store.stop_person(&kingsley, true).await.unwrap();
    store.stop_person(&sam, true).await.unwrap();
    let to = unique("kingsley-new");
    store.reassign_person(&kingsley, &to, "x").await.unwrap();
    assert_eq!(
        store.person_stopped(&kingsley).await.unwrap(),
        None,
        "a stop is the person's own"
    );
    assert_eq!(store.person_stopped(&to).await.unwrap(), None);
    assert_eq!(
        whys(main.id).await,
        (None, None),
        "stopped as the one they are now"
    );
    assert_eq!(whys(held.id).await, (Some(PauseWhy::Config), None));
    store.stop_person(&to, true).await.unwrap();
    let other = unique("kingsley-other");
    let elsewhere = conversation(store, &other, "elsewhere").await;
    store.reassign_person(&other, &to, "y").await.unwrap();
    assert!(store
        .of_person(&to)
        .await
        .unwrap()
        .iter()
        .all(|c| c.pause.as_ref().map(|p| p.why) == Some(PauseWhy::GlobalStop)));
    assert_eq!(whys(elsewhere.id).await, (Some(PauseWhy::GlobalStop), None));
    store.forget_person(&sam).await.unwrap();
    assert_eq!(
        store.person_stopped(&sam).await.unwrap(),
        None,
        "forgotten with them"
    );
    assert_eq!(conversation(store, &sam, "main").await.pause, None);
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
    assert_eq!(
        Stop.over(Some(GlobalStop)),
        Pausing::Outranked,
        "resuming one conversation never undoes the global stop"
    );
    assert!(Config.goes_beneath(Some(GlobalStop)));
    assert!(
        !Stop.goes_beneath(Some(GlobalStop)),
        "the stop of all is one"
    );
    assert!(!Config.goes_beneath(Some(Stop)));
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

pub(super) async fn running_sessions(store: &dyn BossStore) {
    let (here, there, gone) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let holds = Duration::from_secs(60);
    let running = async || store.running().await.unwrap();
    store
        .seen_running(&[here, gone], "replica-a", holds)
        .await
        .unwrap();
    store
        .seen_running(&[there], "machine:devbox", holds)
        .await
        .unwrap();
    store
        .seen_running(&[here], "replica-b", holds)
        .await
        .unwrap();
    assert_eq!(
        running().await,
        HashSet::from([here, there, gone]),
        "by any holder, each once"
    );
    store.seen_running(&[], "replica-b", holds).await.unwrap();
    assert_eq!(
        running().await,
        HashSet::from([here, there, gone]),
        "a holder that stops running a session leaves another's stamp of it"
    );
    store
        .seen_running(&[here], "replica-a", holds)
        .await
        .unwrap();
    assert_eq!(
        running().await,
        HashSet::from([here, there]),
        "what a holder no longer runs, and only its own"
    );
    store
        .seen_running(&[gone], "replica-c", Duration::from_millis(500))
        .await
        .unwrap();
    assert!(running().await.contains(&gone));
    tokio::time::sleep(Duration::from_millis(1_500)).await;
    assert_eq!(
        running().await,
        HashSet::from([here, there]),
        "a stamp no one renews ages out"
    );
}

pub(super) async fn tally(store: &dyn BossStore) {
    let c = conversation(store, &unique("kingsley"), BossKey::MAIN).await;
    let other = conversation(store, &unique("sam"), BossKey::MAIN).await;
    assert_eq!(store.tally(c.id).await.unwrap(), Tally::default());

    for dedupe in ["a", "b", "c"] {
        store
            .record(&notice(c.id, NoticeKind::TurnEnd, dedupe))
            .await
            .unwrap();
    }
    store
        .record(&notice(other.id, NoticeKind::TurnEnd, "x"))
        .await
        .unwrap();
    store
        .record(&NewNotice {
            dedupe: format!("channel:{}:notes:{}", Uuid::new_v4(), Uuid::new_v4()),
            ..notice(c.id, NoticeKind::Channel, "notes")
        })
        .await
        .unwrap();
    let first: Vec<i64> = store
        .pending(c.id, 1)
        .await
        .unwrap()
        .iter()
        .map(|n| n.seq)
        .collect();
    store.give(c.id, &first, "turn-1").await.unwrap();

    store
        .open_watch(&watch(c.id, Utc::now()), 50)
        .await
        .unwrap();
    let ended = watch(c.id, Utc::now());
    store.open_watch(&ended, 50).await.unwrap();
    assert!(store.cancel_watch(c.id, ended.id, "done").await.unwrap());

    store.add_item(&item(c.id, "Ship A", 0)).await.unwrap();
    let done = store.add_item(&item(c.id, "Ship B", 1)).await.unwrap();
    store
        .save_item(&WorkItem {
            state: ItemState::Done,
            ..done
        })
        .await
        .unwrap();

    assert_eq!(
        store.tally(c.id).await.unwrap(),
        Tally {
            pending: 2,
            given: 1,
            open_work: 1,
            open_watches: 1,
        }
    );
}

pub(super) async fn slack_threads(store: &dyn BossStore) {
    let c = conversation(store, &unique("kingsley"), "main").await.id;
    let (workspace, channel) = ("T1", unique("D0KINGSLEY"));
    let now = store.now().await.unwrap();
    let lapsed_before = now - minutes(1);
    assert_eq!(store.slack_thread(c).await.unwrap(), None);
    assert!(
        store
            .claim_slack_thread(Uuid::new_v4(), workspace, &channel, lapsed_before)
            .await
            .is_err(),
        "a thread is a conversation's"
    );

    let claimed = store
        .claim_slack_thread(c, workspace, &channel, lapsed_before)
        .await
        .unwrap()
        .expect("claimed");
    assert_eq!(
        store
            .claim_slack_thread(c, workspace, &channel, lapsed_before)
            .await
            .unwrap(),
        None,
        "claimed once while its claim holds"
    );
    let opening = store.slack_thread(c).await.unwrap().unwrap();
    assert_eq!((opening.ts.as_deref(), opening.claimed_at), (None, claimed));
    assert_eq!(
        store
            .slack_thread_at(workspace, &channel, "1.1")
            .await
            .unwrap(),
        None,
        "not found by a thread before it is opened"
    );

    let lapsed = store
        .claim_slack_thread(c, workspace, &channel, exact(Utc::now()) + minutes(1))
        .await
        .unwrap()
        .expect("a claim never finished lapses");
    assert!(
        !store.open_slack_thread(c, claimed, "1.1").await.unwrap(),
        "the lapsed claim opens nothing"
    );
    assert!(store.open_slack_thread(c, lapsed, "1.2").await.unwrap());
    assert!(
        !store.open_slack_thread(c, lapsed, "1.3").await.unwrap(),
        "opened once"
    );
    assert_eq!(
        store
            .claim_slack_thread(c, workspace, &channel, exact(Utc::now()) + minutes(1))
            .await
            .unwrap(),
        None,
        "an opened thread is never claimed again"
    );
    let open = store.slack_thread(c).await.unwrap().unwrap();
    assert_eq!(open.ts.as_deref(), Some("1.2"));
    assert_eq!(
        store
            .slack_thread_at(workspace, &channel, "1.2")
            .await
            .unwrap(),
        Some(open.clone())
    );
    assert_eq!(
        store.slack_thread_at("T2", &channel, "1.2").await.unwrap(),
        None
    );

    assert!(
        !store
            .drop_slack_thread(&SlackThread {
                ts: None,
                ..open.clone()
            })
            .await
            .unwrap(),
        "dropped only as read"
    );
    assert!(store.drop_slack_thread(&open).await.unwrap());
    assert!(
        !store.drop_slack_thread(&open).await.unwrap(),
        "dropped once"
    );
    assert_eq!(store.slack_thread(c).await.unwrap(), None);

    let again = store
        .claim_slack_thread(c, workspace, &channel, lapsed_before)
        .await
        .unwrap()
        .expect("claimed anew");
    assert!(store.open_slack_thread(c, again, "1.4").await.unwrap());
    let person = store.conversation(c).await.unwrap().unwrap().key.person;
    store.forget_person(&person).await.unwrap();
    assert_eq!(
        store
            .slack_thread_at(workspace, &channel, "1.4")
            .await
            .unwrap(),
        None,
        "gone with its conversation"
    );
}

fn slack_wrote(conversation: Uuid, key: &str, said_at: DateTime<Utc>) -> NewSlackLine {
    NewSlackLine {
        conversation,
        key: key.into(),
        said_at: exact(said_at),
        workspace: "T1".into(),
        channel: "D1".into(),
        thread: "1.1".into(),
        done: SlackDone::Wrote {
            id: key.into(),
            text: format!("words {key}"),
            files: vec![SharedFile {
                id: "F1".into(),
                name: "shot.png".into(),
                mimetype: "image/png".into(),
                size: 4,
                url: Some("https://files.example.com/F1".into()),
            }],
        },
    }
}

pub(super) async fn slack_line(store: &dyn BossStore) {
    let c = conversation(store, &unique("kingsley"), "main").await.id;
    let lease = Duration::from_secs(60);
    let now = Utc::now();
    let (one, two) = (Uuid::new_v4(), Uuid::new_v4());
    assert!(
        store
            .put_line(&slack_wrote(Uuid::new_v4(), "a", now))
            .await
            .is_err(),
        "it is a conversation's"
    );
    assert_eq!(store.take_line(c, one, lease).await.unwrap(), None);

    let first = slack_wrote(c, "first", now);
    let edit = NewSlackLine {
        done: SlackDone::Edited {
            id: "edit".into(),
            text: "newer words".into(),
        },
        ..slack_wrote(c, "edit", now + minutes(1))
    };
    let delete = NewSlackLine {
        done: SlackDone::Deleted { id: "first".into() },
        ..slack_wrote(c, "delete", now + minutes(2))
    };
    for line in [&delete, &first, &edit] {
        assert!(store.put_line(line).await.unwrap());
        assert!(!store.put_line(line).await.unwrap(), "kept once");
    }
    let later = store.now().await.unwrap() + minutes(1);
    let waiting = async || store.lines_waiting(later).await.unwrap().contains(&c);
    assert!(waiting().await);
    assert!(!store
        .lines_waiting(later - minutes(10))
        .await
        .unwrap()
        .contains(&c));

    let taken = store.take_line(c, one, lease).await.unwrap().unwrap();
    assert_eq!(taken.line, first, "the oldest by when it was said");
    assert_eq!((taken.tries, taken.holder), (1, one));
    assert_eq!((&taken.missed, taken.unfetched_since), (&None, None));
    assert!(!waiting().await, "while a claim holds");
    let oldest = store.line_waits(c).await.unwrap().unwrap();
    assert!(oldest.held);
    assert!(oldest.since <= taken.taken_in_at);
    assert_eq!(
        store.take_line(c, two, lease).await.unwrap(),
        None,
        "nothing goes ahead of what is being given"
    );
    for begun in 1..=2 {
        let counted = store.fetching_line(taken.id, one).await.unwrap();
        assert_eq!(counted, Some(begun));
    }
    assert_eq!(store.fetching_line(taken.id, two).await.unwrap(), None);
    let missed = ["shot.png is missing".to_string()];
    let shot = [SessionAttachment::from_artifact(
        "shot.png",
        "image/png",
        "a1",
    )];
    assert!(store
        .note_line(taken.id, one, &missed, Some(&shot))
        .await
        .unwrap());
    assert!(store.leave_line(taken.id, one, true).await.unwrap());
    assert!(!store.leave_line(taken.id, one, true).await.unwrap());
    assert!(waiting().await, "let go");
    let waits = store.line_waits(c).await.unwrap().unwrap();
    assert_eq!((waits.held, waits.since), (false, oldest.since));

    // A claim that lapsed is another's to make, and no longer its holder's.
    let lapsing = store
        .take_line(c, one, Duration::ZERO)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(lapsing.tries, 1, "a try left isn't counted");
    assert_eq!(lapsing.missed.as_deref(), Some(&missed[..]));
    assert_eq!(lapsing.fetched.as_deref(), Some(&shot[..]));
    assert!(lapsing.unfetched_since.is_some());
    assert!(!store.renew_line(taken.id, one, lease).await.unwrap());
    let retaken = store.take_line(c, two, lease).await.unwrap().unwrap();
    assert_eq!((retaken.id, retaken.tries), (taken.id, 2));
    assert!(!store.renew_line(taken.id, one, lease).await.unwrap());
    assert!(!store.note_line(taken.id, one, &[], None).await.unwrap());
    assert!(!store.leave_line(taken.id, one, false).await.unwrap());
    assert!(!store.drop_line(taken.id, one).await.unwrap());
    assert!(store.renew_line(taken.id, two, lease).await.unwrap());
    // Counted unless let go of, and Slack was reached.
    assert_eq!(store.fetching_line(taken.id, two).await.unwrap(), Some(3));
    assert!(store.leave_line(taken.id, two, false).await.unwrap());
    let retaken = store.take_line(c, two, lease).await.unwrap().unwrap();
    assert_eq!((retaken.id, retaken.unfetched_since), (taken.id, None));
    assert_eq!(store.fetching_line(taken.id, two).await.unwrap(), Some(3));
    assert!(store.drop_line(taken.id, two).await.unwrap());

    for next in [&edit, &delete] {
        let taken = store.take_line(c, one, lease).await.unwrap().unwrap();
        assert_eq!(&taken.line, next);
        assert!(store.drop_line(taken.id, one).await.unwrap());
    }
    assert_eq!(store.take_line(c, one, lease).await.unwrap(), None);
    assert_eq!(store.line_waits(c).await.unwrap(), None);

    assert!(store.put_line(&first).await.unwrap());
    let person = store.conversation(c).await.unwrap().unwrap().key.person;
    store.forget_person(&person).await.unwrap();
    assert!(!waiting().await, "gone with its conversation");
}

fn held(conversation: Uuid, about: &str, at: DateTime<Utc>) -> Held {
    Held {
        id: Uuid::new_v4(),
        conversation,
        kind: HeldKind::Finished,
        keeping: Keeping::Hold,
        about: Some(about.into()),
        text: format!("{about} finished"),
        card: None,
        at: exact(at),
        roundup: None,
        settled_at: None,
    }
}

fn roundup_notice(conversation: Uuid, slot: &str) -> NewNotice {
    notice(
        conversation,
        NoticeKind::Roundup,
        &format!("roundup:{slot}"),
    )
}

pub(super) async fn update_settings(store: &dyn BossStore) {
    let c = conversation(store, &unique("the-person"), "main").await.id;
    assert_eq!(store.update_settings(c).await.unwrap(), None);
    let map = |v: serde_json::Value| -> serde_json::Map<String, serde_json::Value> {
        serde_json::from_value(v).unwrap()
    };
    let quiet = map(serde_json::json!({ "needs_you": "ask", "roundup": "2h" }));
    let set = store
        .set_update_settings(c, None, &quiet, SetBy::Desk)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (set.settings.clone(), set.updated_by),
        (quiet.clone(), SetBy::Desk)
    );
    assert_eq!(store.update_settings(c).await.unwrap(), Some(set.clone()));

    let notes = map(serde_json::json!({ "working_notes": "off" }));
    assert_eq!(
        store
            .set_update_settings(c, None, &notes, SetBy::Chat)
            .await
            .unwrap(),
        None,
        "it has some now: another change came first"
    );
    assert_eq!(
        store
            .set_update_settings(c, Some(&notes), &notes, SetBy::Chat)
            .await
            .unwrap(),
        None,
        "they aren't those"
    );
    let reordered = map(serde_json::json!({ "roundup": "2h", "needs_you": "ask" }));
    let changed = store
        .set_update_settings(c, Some(&reordered), &notes, SetBy::Chat)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(changed.settings, notes, "the row is replaced, never merged");
    assert_eq!(changed.updated_by, SetBy::Chat);
    assert!(changed.updated_at >= set.updated_at);

    assert!(
        store
            .set_update_settings(Uuid::new_v4(), None, &notes, SetBy::Desk)
            .await
            .is_err(),
        "settings are a conversation's"
    );
    assert!(store.drop_update_settings(c).await.unwrap());
    assert!(
        !store.drop_update_settings(c).await.unwrap(),
        "dropped once"
    );
    assert_eq!(store.update_settings(c).await.unwrap(), None);
    assert_eq!(
        store
            .set_update_settings(c, Some(&notes), &quiet, SetBy::Desk)
            .await
            .unwrap(),
        None,
        "dropped meanwhile"
    );

    store
        .set_update_settings(c, None, &notes, SetBy::Desk)
        .await
        .unwrap()
        .unwrap();
    let person = store.conversation(c).await.unwrap().unwrap().key.person;
    store.forget_person(&person).await.unwrap();
    assert_eq!(
        store.update_settings(c).await.unwrap(),
        None,
        "gone with its conversation"
    );
}

/// What a conversation is owed is said in it once, `owe` owing it as a
/// release's migration does.
async fn owed<F>(store: &dyn BossStore, owe: impl Fn(Uuid) -> F)
where
    F: std::future::Future<Output = ()>,
{
    const V1: &str = "updates:v1";
    let person = unique("the-person");
    let (c, fresh, also) = (
        conversation(store, &person, "main").await.id,
        conversation(store, &person, "group-a").await.id,
        conversation(store, &person, "group-b").await.id,
    );
    owe(c).await;
    owe(also).await;
    let ids = |owed: Vec<Conversation>| owed.into_iter().map(|c| c.id).collect::<Vec<_>>();
    let (first, second) = (c.min(also), c.max(also));
    assert_eq!(
        ids(store.owed(V1, None, 10).await.unwrap()),
        [first, second]
    );
    assert_eq!(ids(store.owed(V1, None, 1).await.unwrap()), [first]);
    assert_eq!(
        ids(store.owed(V1, Some(first), 10).await.unwrap()),
        [second],
        "read on past the last read"
    );
    assert!(store.owed(V1, Some(second), 10).await.unwrap().is_empty());
    assert!(store.owed("updates:v2", None, 10).await.unwrap().is_empty());
    let line = |conversation| notice(conversation, NoticeKind::Preference, V1);
    assert!(
        !store.pay(V1, &line(fresh)).await.unwrap(),
        "one made since owes nothing"
    );
    assert!(store.pending(fresh, 10).await.unwrap().is_empty());
    assert!(store.pay(V1, &line(c)).await.unwrap());
    assert!(!store.pay(V1, &line(c)).await.unwrap(), "said once");
    assert_eq!(
        store
            .pending(c, 10)
            .await
            .unwrap()
            .iter()
            .map(|n| n.notice.dedupe.as_str())
            .collect::<Vec<_>>(),
        [V1]
    );
    assert_eq!(ids(store.owed(V1, None, 10).await.unwrap()), [also]);
}

pub(super) async fn holds(store: &dyn BossStore) {
    let person = unique("the-person");
    let c = conversation(store, &person, "main").await.id;
    let other = conversation(store, &person, "group-a").await.id;
    let now = store.now().await.unwrap();
    let first = held(c, "session:7f3a", now - minutes(5));
    let card = Held {
        kind: HeldKind::NeedsYou,
        keeping: Keeping::Keep,
        about: Some("item:42".into()),
        card: Some(serde_json::json!({ "title": "Which region?", "buttons": ["eu", "us"] })),
        ..held(c, "item:42", now - minutes(1))
    };
    assert!(store.hold(&first).await.unwrap());
    assert!(!store.hold(&first).await.unwrap(), "one row per id");
    assert!(store.hold(&card).await.unwrap());
    assert!(
        store
            .hold(&Held {
                conversation: other,
                ..first.clone()
            })
            .await
            .is_err(),
        "an id is never another conversation's"
    );
    assert!(store
        .hold(&held(Uuid::new_v4(), "session:x", now))
        .await
        .is_err());
    let again = Held {
        id: Uuid::new_v4(),
        text: "Still: which region?".into(),
        ..card.clone()
    };
    assert!(
        !store.hold(&again).await.unwrap(),
        "one open card per thing that needs the person"
    );
    let same_session = Held {
        id: Uuid::new_v4(),
        at: now - minutes(3),
        ..first.clone()
    };
    assert!(
        store.hold(&same_session).await.unwrap(),
        "words are each kept"
    );
    assert!(store
        .hold(&Held {
            id: Uuid::new_v4(),
            conversation: other,
            ..again.clone()
        })
        .await
        .unwrap());
    assert_eq!(
        store.held(c).await.unwrap(),
        [first.clone(), same_session.clone(), card.clone()]
    );

    assert_eq!(store.settle_held(c, "item:42").await.unwrap(), 1);
    assert_eq!(
        store.settle_held(c, "item:42").await.unwrap(),
        0,
        "settled once"
    );
    assert!(
        store.hold(&again).await.unwrap(),
        "once settled, the next is a new one"
    );
    assert_eq!(store.settle_held(c, "item:42").await.unwrap(), 1);
    assert_eq!(store.settle_held(other, "session:7f3a").await.unwrap(), 0);
    assert_eq!(store.held(c).await.unwrap(), [first.clone(), same_session]);

    let person_gone = store.conversation(c).await.unwrap().unwrap().key.person;
    store.forget_person(&person_gone).await.unwrap();
    assert!(
        store.hold(&held(c, "session:y", now)).await.is_err(),
        "gone with its conversation"
    );
}

pub(super) async fn roundups(store: &dyn BossStore) {
    let c = conversation(store, &unique("the-person"), "main").await.id;
    let other = conversation(store, &unique("the-person"), "main").await.id;
    let now = exact(store.now().await.unwrap());
    let (noon_at, two_at) = (now - minutes(180), now - minutes(60));
    let (noon, two) = (&noon_at.to_rfc3339(), &two_at.to_rfc3339());

    assert!(store
        .open_roundup(c, noon, noon_at, Some(&roundup_notice(other, noon)))
        .await
        .is_err());
    assert!(store
        .open_roundup(c, noon, noon_at, Some(&roundup_notice(c, noon)))
        .await
        .unwrap());
    assert!(
        !store
            .open_roundup(c, noon, noon_at, Some(&roundup_notice(c, "again")))
            .await
            .unwrap(),
        "one row per slot"
    );
    assert_eq!(
        store
            .pending(c, 40)
            .await
            .unwrap()
            .iter()
            .map(|n| n.notice.dedupe.as_str())
            .collect::<Vec<_>>(),
        [format!("roundup:{noon}")],
        "its notice recorded once, with it"
    );
    for (slot, notice) in [
        ("skipped", None),
        (two.as_str(), Some(roundup_notice(c, two))),
    ] {
        assert!(
            !store
                .open_roundup(c, slot, two_at, notice.as_ref())
                .await
                .unwrap(),
            "{slot}: none other is made while one is still to go"
        );
    }
    assert!(store.roundups(other, 10).await.unwrap().is_empty());

    let first = held(c, "session:7f3a", now - minutes(30));
    let second = held(c, "session:91c2", now - minutes(20));
    let others = held(other, "session:03bd", now);
    for h in [&first, &second, &others] {
        store.hold(h).await.unwrap();
    }
    let noon_slot = store.roundup_at(c, noon).await.unwrap().unwrap();
    assert_eq!(store.roundup_at(other, noon).await.unwrap(), None);
    assert!(
        !store
            .tell_roundup(noon_slot.id, now, "row-x", &[])
            .await
            .unwrap(),
        "no claim on a due roundup"
    );
    let boss = store
        .claim_roundup(noon_slot.id)
        .await
        .unwrap()
        .expect("its boss claims it");
    assert_eq!(
        store.claim_roundup(noon_slot.id).await.unwrap(),
        None,
        "claimed once"
    );
    assert!(
        store.release_roundup(noon_slot.id, boss).await.unwrap(),
        "its post failed"
    );
    assert!(!store.release_roundup(noon_slot.id, boss).await.unwrap());
    let boss = store
        .claim_roundup(noon_slot.id)
        .await
        .unwrap()
        .expect("due again, claimed again");
    assert!(store
        .tell_roundup(noon_slot.id, boss, "row-noon", &[first.id, others.id])
        .await
        .unwrap());
    assert!(
        !store
            .tell_roundup(noon_slot.id, boss, "row-y", &[])
            .await
            .unwrap(),
        "told once"
    );
    assert!(store
        .open_roundup(c, "skipped", two_at - minutes(60), None)
        .await
        .unwrap());
    assert!(
        store.pending(c, 40).await.unwrap().is_empty(),
        "a skipped slot says nothing"
    );
    assert!(store
        .open_roundup(c, two, two_at, Some(&roundup_notice(c, two)))
        .await
        .unwrap());
    let slots = |r: Vec<RoundupSlot>| r.into_iter().map(|r| (r.slot, r.state)).collect::<Vec<_>>();
    assert_eq!(
        slots(store.roundups(c, 10).await.unwrap()),
        [
            (two.clone(), RoundupState::Due),
            ("skipped".to_string(), RoundupState::Skipped),
            (noon.clone(), RoundupState::Told),
        ],
        "latest due first"
    );
    assert_eq!(store.roundups(c, 1).await.unwrap().len(), 1);
    assert_eq!(
        store
            .pending(c, 40)
            .await
            .unwrap()
            .iter()
            .map(|n| n.notice.dedupe.as_str())
            .collect::<Vec<_>>(),
        [format!("roundup:{two}")],
        "a told roundup's notice never given is done with it"
    );
    let told = store.roundup_at(c, noon).await.unwrap().unwrap();
    assert_eq!(told.state, RoundupState::Told);
    assert_eq!(told.row_id.as_deref(), Some("row-noon"));
    assert!(told.by_boss && told.told_at.is_some());
    assert_eq!(store.held(c).await.unwrap(), std::slice::from_ref(&second));
    assert_eq!(
        store.held(other).await.unwrap(),
        std::slice::from_ref(&others),
        "another conversation's row is never folded"
    );

    let late = |conversations: Vec<Conversation>| {
        conversations
            .into_iter()
            .map(|l| l.id)
            .filter(|id| [c, other].contains(id))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        late(
            store
                .late_roundups(two_at + minutes(10), now - minutes(10))
                .await
                .unwrap()
        ),
        [c],
        "late: due and not told"
    );
    assert!(late(
        store
            .late_roundups(two_at - minutes(10), now - minutes(10))
            .await
            .unwrap()
    )
    .is_empty());
    assert!(
        store
            .claim_roundups(&[other], two_at + minutes(10), now - minutes(10), 10)
            .await
            .unwrap()
            .is_empty(),
        "only the conversations named are claimed"
    );
    assert!(store
        .open_roundup(
            other,
            "stuck",
            noon_at,
            Some(&roundup_notice(other, "stuck"))
        )
        .await
        .unwrap());
    let claimed = store
        .claim_roundups(&[c], two_at + minutes(10), now - minutes(10), 1)
        .await
        .unwrap();
    assert_eq!(
        claimed.len(),
        1,
        "an earlier late roundup no one here posts never keeps ours waiting: {claimed:?}"
    );
    let posting = &claimed[0];
    assert_eq!(
        (posting.slot.as_str(), posting.state),
        (two.as_str(), RoundupState::Posting)
    );
    let claim = posting.claimed_at.expect("claimed");
    assert!(
        store
            .claim_roundups(&[c], two_at + minutes(10), claim - minutes(1), 10)
            .await
            .unwrap()
            .is_empty(),
        "a claim that holds is never taken again"
    );
    assert_eq!(
        store.claim_roundup(posting.id).await.unwrap(),
        None,
        "the boss is too late once a replica posts it"
    );
    let retaken = store
        .claim_roundups(&[c], two_at + minutes(10), claim + minutes(1), 10)
        .await
        .unwrap();
    assert_eq!(retaken.len(), 1, "a lapsed claim is taken again");
    let again = retaken[0].claimed_at.expect("claimed again");
    assert!(
        !store
            .tell_roundup(posting.id, claim, "row-lapsed", &[second.id])
            .await
            .unwrap(),
        "a lapsed claim tells nothing"
    );
    let answered = held(c, "item:9", now);
    store.hold(&answered).await.unwrap();
    store.settle_held(c, "item:9").await.unwrap();
    assert!(store
        .tell_roundup(posting.id, again, "row-two", &[second.id, answered.id])
        .await
        .unwrap());
    let plain = store.roundup_at(c, two).await.unwrap().unwrap();
    assert_eq!((plain.state, plain.by_boss), (RoundupState::Told, false));
    assert!(store.held(c).await.unwrap().is_empty());

    let open = held(c, "session:open", now - minutes(60 * 24 * 40));
    store.hold(&open).await.unwrap();
    assert!(store
        .open_roundup(c, "now:1", now, Some(&roundup_notice(c, "now:1")))
        .await
        .unwrap());
    assert_eq!(
        store.prune(now + minutes(1)).await.unwrap(),
        8,
        "three roundups told or skipped, the two rows folded into them, the one settled, and \
         the two notices done with them"
    );
    assert_eq!(
        slots(store.roundups(c, 10).await.unwrap()),
        [("now:1".to_string(), RoundupState::Due)],
        "told and skipped roundups go, a due one stays"
    );
    assert_eq!(
        store.held(c).await.unwrap(),
        std::slice::from_ref(&open),
        "an open row is never pruned"
    );
    assert!(
        store
            .tell_roundup(noon_slot.id, boss, "row-z", &[])
            .await
            .is_ok_and(|t| !t),
        "nothing left to tell"
    );

    let person = store.conversation(c).await.unwrap().unwrap().key.person;
    store.forget_person(&person).await.unwrap();
    assert_eq!(
        store.roundup_at(c, "now:1").await.unwrap(),
        None,
        "gone with its conversation"
    );
    assert!(store.held(c).await.unwrap().is_empty());
}

/// Which of `ours` owe a roundup.
async fn owing(store: &dyn BossStore, ours: &[Uuid]) -> Vec<Uuid> {
    store
        .owing_roundups()
        .await
        .unwrap()
        .into_iter()
        .map(|c| c.id)
        .filter(|id| ours.contains(id))
        .collect()
}

pub(super) async fn owing_roundups(store: &dyn BossStore) {
    let person = unique("the-person");
    let quiet = conversation(store, &person, "main").await.id;
    let busy = conversation(store, &person, "group-a").await.id;
    let holding = conversation(store, &person, "group-b").await.id;
    let ours = [quiet, busy, holding];
    store
        .record(&notice(quiet, NoticeKind::Person, "hello"))
        .await
        .unwrap();
    assert!(
        owing(store, &ours).await.is_empty(),
        "the person's words are no session's doing"
    );

    store
        .record(&notice(busy, NoticeKind::TurnEnd, "t1"))
        .await
        .unwrap();
    store
        .record(&notice(busy, NoticeKind::Person, "and"))
        .await
        .unwrap();
    store
        .hold(&held(holding, "session:9", Utc::now()))
        .await
        .unwrap();
    assert_eq!(owing(store, &ours).await, [busy, holding]);

    let now = store.now().await.unwrap();
    let activity = store
        .activity(busy, now - minutes(60), now + minutes(1))
        .await
        .unwrap();
    assert_eq!(
        activity
            .iter()
            .map(|n| n.notice.dedupe.as_str())
            .collect::<Vec<_>>(),
        ["t1"]
    );
    assert!(store
        .activity(busy, now, now + minutes(1))
        .await
        .unwrap()
        .is_empty());

    assert!(store
        .open_roundup(busy, "after", now + minutes(1), None)
        .await
        .unwrap());
    assert_eq!(
        owing(store, &ours).await,
        [holding],
        "what came before its last roundup is owed none"
    );
}

pub(super) async fn open_cap(store: &dyn BossStore) {
    use crate::boss::channels::MAX_OPEN;
    let main = conversation(store, &unique("kingsley"), "main").await;
    for n in 0..MAX_OPEN - 2 {
        store
            .ensure_child(Uuid::new_v4(), &main, None, &format!("row-{n}"))
            .await
            .unwrap();
    }
    let racing = futures::future::join_all((0..5).map(|n| {
        let main = main.clone();
        async move {
            store
                .ensure_child(
                    Uuid::new_v4(),
                    &main,
                    Some(Uuid::new_v4()),
                    &format!("race-{n}"),
                )
                .await
        }
    }))
    .await;
    assert_eq!(
        racing.iter().filter(|r| r.is_ok()).count(),
        2,
        "the cap holds however many open one at once"
    );
    assert_eq!(
        store.children(main.id, false).await.unwrap().len(),
        MAX_OPEN
    );
    let first = store.children(main.id, false).await.unwrap()[0].clone();
    assert_eq!(
        store
            .ensure_child(Uuid::new_v4(), &main, None, &first.child.unwrap().anchor)
            .await
            .unwrap()
            .id,
        first.id,
        "a full family still finds the children it has"
    );
    store
        .set_channel_state(first.id, ChannelState::Done)
        .await
        .unwrap();
    assert!(
        store
            .ensure_child(Uuid::new_v4(), &main, None, "after")
            .await
            .is_ok(),
        "a done child makes room"
    );
}

pub(super) async fn children(store: &dyn BossStore) {
    let person = unique("kingsley");
    let main = conversation(store, &person, "g-acme").await;
    let work = Uuid::new_v4();
    let channel = store
        .ensure_child(Uuid::new_v4(), &main, Some(work), "row-1")
        .await
        .unwrap();
    assert_eq!(channel.key.scope, format!("g-acme/w:{work}"));
    assert_eq!(channel.key.family(), "g-acme");
    assert_eq!(channel.root(), main.id);
    assert_eq!(main.root(), main.id);
    assert_eq!(
        channel.child,
        Some(Child {
            parent: main.id,
            item: Some(work),
            anchor: "row-1".into(),
            state: ChannelState::Open,
            done_at: None,
            archived_at: None,
            watch: false,
            helper: false,
            starts: 0,
            retired_at: None,
            retired_item: None,
        })
    );
    assert_eq!(
        store
            .ensure_child(Uuid::new_v4(), &main, Some(work), "row-2")
            .await
            .unwrap(),
        channel,
        "one channel per piece of work"
    );
    let thread = store
        .ensure_child(Uuid::new_v4(), &main, None, "row-3")
        .await
        .unwrap();
    assert_eq!(thread.key.scope, "g-acme/t:row-3");
    assert_eq!(thread.key.family(), "g-acme");
    assert!(
        store
            .ensure_child(Uuid::new_v4(), &channel, None, "row-4")
            .await
            .is_err(),
        "families are one level deep"
    );
    assert!(
        store
            .ensure_child(channel.id, &main, None, "row-5")
            .await
            .is_err(),
        "an id is one key's"
    );

    assert_eq!(
        store.children(main.id, false).await.unwrap(),
        [channel.clone(), thread.clone()]
    );
    let done = store
        .set_channel_state(channel.id, ChannelState::Done)
        .await
        .unwrap()
        .unwrap()
        .child
        .unwrap();
    assert_eq!(done.state, ChannelState::Done);
    let done_at = done.done_at.expect("done from now");
    let archived = store
        .set_channel_state(channel.id, ChannelState::Archived)
        .await
        .unwrap()
        .unwrap()
        .child
        .unwrap();
    assert_eq!(
        (archived.done_at, archived.archived_at.is_some()),
        (Some(done_at), true),
        "done from when it was done first"
    );
    assert_eq!(
        store.children(main.id, false).await.unwrap(),
        std::slice::from_ref(&thread)
    );
    assert_eq!(store.children(main.id, true).await.unwrap().len(), 2);
    let reopened = store
        .set_channel_state(channel.id, ChannelState::Open)
        .await
        .unwrap()
        .unwrap()
        .child
        .unwrap();
    assert_eq!((reopened.done_at, reopened.archived_at), (None, None));
    assert_eq!(
        store
            .set_channel_state(main.id, ChannelState::Done)
            .await
            .unwrap(),
        None,
        "a main conversation is no channel"
    );

    let pauses = async || {
        let mut found = Vec::new();
        for id in [main.id, channel.id, thread.id] {
            let c = store.conversation(id).await.unwrap().unwrap();
            found.push(c.pause.map(|p| p.why));
        }
        found
    };
    let off = [Some(PauseWhy::Config); 3];
    let before = store.conversation(main.id).await.unwrap().unwrap();
    store.switch_off(&before, None).await.unwrap();
    assert_eq!(pauses().await, off, "a main and its children at once");
    assert_eq!(
        store.switch_on(&before).await.unwrap(),
        None,
        "handed back since it was read"
    );
    assert_eq!(pauses().await, off);
    let read = store.conversation(main.id).await.unwrap().unwrap();
    let mut lifted = store.switch_on(&read).await.unwrap().unwrap();
    lifted.sort_unstable();
    let mut family = [main.id, channel.id, thread.id];
    family.sort_unstable();
    assert_eq!(lifted, family);
    assert_eq!(pauses().await, [None; 3]);

    store.rescope(main.id, "g-acme#left-1").await.unwrap();
    let moved = store.conversation(channel.id).await.unwrap().unwrap();
    assert_eq!(moved.key.scope, format!("g-acme#left-1/w:{work}"));
    assert_eq!(moved.key.family(), "g-acme#left-1");
    let main = store.conversation(main.id).await.unwrap().unwrap();
    let fresh = conversation(store, &person, "g-acme").await;
    let theirs = store
        .ensure_child(Uuid::new_v4(), &fresh, Some(work), "row-1")
        .await
        .unwrap();
    assert_ne!(theirs.id, channel.id, "a main set aside keeps its children");
    assert_eq!(
        store
            .ensure_child(Uuid::new_v4(), &main, Some(work), "row-1")
            .await
            .unwrap()
            .id,
        channel.id
    );

    store.stop_person(&person, true).await.unwrap();
    let stopped = store
        .ensure_child(Uuid::new_v4(), &fresh, None, "row-9")
        .await
        .unwrap();
    assert_eq!(
        stopped.pause.map(|p| p.why),
        Some(PauseWhy::GlobalStop),
        "a child made while the person stopped all is stopped too"
    );
    assert_eq!(store.forget_person(&person).await.unwrap(), 6);
    assert_eq!(store.conversation(theirs.id).await.unwrap(), None);
}

/// What [`BossStore::retire`] tells main of a retired child's notice left
/// undone: the person's words, under a key of their own.
fn retire_told_main(child: &Conversation, left: &Notice) -> Option<NewNotice> {
    (left.notice.kind == NoticeKind::Person).then(|| NewNotice {
        conversation: child.root(),
        dedupe: format!("told:{}", left.notice.dedupe),
        ..left.notice.clone()
    })
}

/// Before when a replica's claim to give the person a question lapsed, as
/// a sweep's five minutes have it now.
fn claims_lapsed() -> DateTime<Utc> {
    Utc::now() - chrono::Duration::minutes(5)
}

/// What [`BossStore::retire`] tells `main` of the work that came back: to
/// carry on, then what the person stopped.
fn came_back(main: Uuid) -> impl Fn(&[WorkItem], &[WorkItem]) -> Option<NewNotice> + Send + Sync {
    move |carried: &[WorkItem], stopped: &[WorkItem]| {
        let titles = |items: &[WorkItem]| {
            items
                .iter()
                .map(|i| i.title.as_str())
                .collect::<std::collections::BTreeSet<_>>()
                .into_iter()
                .collect::<Vec<_>>()
                .join(", ")
        };
        (!carried.is_empty() || !stopped.is_empty()).then(|| NewNotice {
            text: match stopped.is_empty() {
                true => titles(carried),
                false => format!("{} | stopped: {}", titles(carried), titles(stopped)),
            },
            ..notice(main, NoticeKind::Channel, "came-back")
        })
    }
}

async fn stopped_channels_work_waits_on_the_person(store: &dyn BossStore) {
    let main = conversation(store, &unique("person"), "main").await;
    let running = store
        .add_item(&item(main.id, "Billing export", 0))
        .await
        .unwrap();
    let stopped = store
        .add_item(&WorkItem {
            state: ItemState::Doing,
            ..item(main.id, "Invoice mail", 1)
        })
        .await
        .unwrap();
    for (work, row) in [(&running, "row-run"), (&stopped, "row-stop")] {
        let channel = store
            .ensure_child(Uuid::new_v4(), &main, Some(work.id), row)
            .await
            .unwrap();
        assert!(store.hand(work.id, channel.id).await.unwrap());
        if work.id == stopped.id {
            store.pause(channel.id, PauseWhy::Stop, None).await.unwrap();
        }
    }

    let retired = store
        .retire(
            main.id,
            "retired",
            &[],
            claims_lapsed(),
            &retire_told_main,
            &came_back(main.id),
        )
        .await
        .unwrap();
    assert_eq!(retired.len(), 2);
    let now = store.item(stopped.id).await.unwrap().unwrap();
    assert_eq!(
        (now.state, now.waits_on.as_deref(), now.held_by),
        (ItemState::Waiting, Some(STOPPED_WAITS_ON), None),
        "what the person stopped is main's, waiting on them"
    );
    let now = store.item(running.id).await.unwrap().unwrap();
    assert_eq!((now.state, now.held_by), (ItemState::Open, None));
    assert_eq!(
        store
            .noticed(main.id, "came-back")
            .await
            .unwrap()
            .unwrap()
            .notice
            .text,
        "Billing export | stopped: Invoice mail",
        "main told to carry on only what the person didn't stop"
    );
}

pub(super) async fn retirements(store: &dyn BossStore) {
    let main = store
        .ensure(
            Uuid::new_v4(),
            &BossKey::main(unique("unserved"), unique("person")),
        )
        .await
        .unwrap();
    let session = Uuid::new_v4();
    let goal = store
        .add_item(&item(main.id, "Billing export", 0))
        .await
        .unwrap();
    let task = store
        .add_item(&WorkItem {
            parent: Some(goal.id),
            holder: Holder::Session(session),
            ..item(main.id, "CSV writer", 0)
        })
        .await
        .unwrap();
    let extra = store
        .add_item(&item(main.id, "Invoice mail", 1))
        .await
        .unwrap();
    let old = store
        .add_item(&WorkItem {
            state: ItemState::Done,
            ..item(main.id, "Old fix", 2)
        })
        .await
        .unwrap();
    let shipped = store
        .add_item(&WorkItem {
            state: ItemState::Done,
            ..item(main.id, "Release 4.2", 3)
        })
        .await
        .unwrap();
    let follow_up = store
        .add_item(&WorkItem {
            parent: Some(shipped.id),
            ..item(main.id, "Release notes", 0)
        })
        .await
        .unwrap();
    let watch = store
        .ensure_watch(Uuid::new_v4(), &main, "watch-row")
        .await
        .unwrap();
    let ask = Uuid::new_v4();
    let helper = store
        .ensure_helper(Uuid::new_v4(), &main, ask, "row-ask")
        .await
        .unwrap();
    let channel = store
        .ensure_child(Uuid::new_v4(), &main, Some(goal.id), "row-goal")
        .await
        .unwrap();
    assert!(store.hand(goal.id, channel.id).await.unwrap());
    assert!(store.hand(extra.id, channel.id).await.unwrap());
    assert!(store.hand(shipped.id, channel.id).await.unwrap());
    store
        .charge("ask:asked", channel.id, main.id)
        .await
        .unwrap();
    let thread = store
        .ensure_child(Uuid::new_v4(), &main, None, "row-thread")
        .await
        .unwrap();
    let finished = store
        .ensure_child(Uuid::new_v4(), &main, Some(old.id), "row-old")
        .await
        .unwrap();
    store
        .set_channel_state(finished.id, ChannelState::Archived)
        .await
        .unwrap();
    let phone = Uuid::new_v4();
    workforce_desk::phone::speaking(
        Some(phone),
        store.record(&notice(channel.id, NoticeKind::Person, "dm:m1")),
    )
    .await
    .unwrap();
    store
        .record(&notice(channel.id, NoticeKind::TurnEnd, "turn:1"))
        .await
        .unwrap();
    let lapsed_before = store.now().await.unwrap() - minutes(1);
    for (c, ts) in [(&channel, "1.1"), (&finished, "1.2")] {
        let claimed = store
            .claim_slack_thread(c.id, "T1", &unique("D0PERSON"), lapsed_before)
            .await
            .unwrap()
            .unwrap();
        assert!(store.open_slack_thread(c.id, claimed, ts).await.unwrap());
    }

    assert!(store.retire_due(main.id, claims_lapsed()).await.unwrap());
    let retired = store
        .retire(
            main.id,
            "retired",
            &[],
            claims_lapsed(),
            &retire_told_main,
            &came_back(main.id),
        )
        .await
        .unwrap();
    assert!(
        !store.retire_due(main.id, claims_lapsed()).await.unwrap(),
        "none left to retire"
    );
    let ids: HashSet<Uuid> = retired.iter().map(|c| c.id).collect();
    assert_eq!(
        ids,
        HashSet::from([channel.id, thread.id, finished.id]),
        "every channel and plain thread, closed ones too; never the Watch or a helper"
    );
    for (c, was) in [
        (&channel, Some(goal.id)),
        (&thread, None),
        (&finished, Some(old.id)),
    ] {
        let now = store.conversation(c.id).await.unwrap().unwrap();
        assert_eq!(retired.iter().find(|r| r.id == c.id), Some(&now));
        let k = now.child.unwrap();
        assert_eq!(k.state, ChannelState::Archived);
        assert!(k.is_retired() && k.archived_at.is_some());
        assert_eq!((k.item, k.retired_item), (None, was), "its work let go");
    }
    for c in [&watch, &helper] {
        assert_eq!(
            store.conversation(c.id).await.unwrap().unwrap(),
            *c,
            "left as it was"
        );
    }
    let retired_rows = async || {
        let (children, _) = crate::boss::channels::family(store, &main.key.person, &main.key.agent)
            .await
            .unwrap();
        crate::boss::channels::retired(&children)
            .into_keys()
            .collect::<HashSet<_>>()
    };
    assert_eq!(
        retired_rows().await,
        HashSet::from(["row-goal", "row-old"].map(String::from)),
        "the retired work channels' rows, never a plain thread's, the Watch's or a helper's"
    );
    let (others, _) = crate::boss::channels::family(store, &main.key.person, "another-boss")
        .await
        .unwrap();
    assert!(crate::boss::channels::retired(&others).is_empty());
    for i in [goal.id, task.id, extra.id, shipped.id, follow_up.id] {
        assert_eq!(
            store.item(i).await.unwrap().unwrap().held_by,
            None,
            "main's again"
        );
    }
    for charged in [session.to_string(), "ask:asked".to_string()] {
        assert_eq!(
            store
                .charged_to(&charged)
                .await
                .unwrap()
                .map(|c| c.conversation),
            Some(main.id),
            "{charged} is main's"
        );
    }
    let tally = store.tally(channel.id).await.unwrap();
    assert_eq!(
        (tally.pending, tally.given),
        (0, 0),
        "nothing left waiting on it"
    );
    let told = store.noticed(main.id, "told:dm:m1").await.unwrap().unwrap();
    assert_eq!(
        (told.notice.text.as_str(), told.phone),
        ("notice dm:m1", Some(phone)),
        "the person's words reach main, from the phone they came from"
    );
    assert_eq!(
        store
            .noticed(main.id, "came-back")
            .await
            .unwrap()
            .unwrap()
            .notice
            .text,
        "Billing export, Invoice mail, Release notes",
        "one notice of the open work that came back, what is under other open work in it"
    );
    for (c, closes) in [(&channel, true), (&thread, false), (&finished, false)] {
        assert_eq!(
            store.claim_owed(c.id, CLOSING_LINE).await.unwrap(),
            closes,
            "a last line owed where an open child has a Slack thread"
        );
    }
    store.owe_again(channel.id, CLOSING_LINE).await.unwrap();
    assert!(store.claim_owed(channel.id, CLOSING_LINE).await.unwrap());
    assert!(
        !store.claim_owed(channel.id, CLOSING_LINE).await.unwrap(),
        "claimed once"
    );
    store.owe_again(channel.id, CLOSING_LINE).await.unwrap();
    assert!(
        store.claim_owed(channel.id, CLOSING_LINE).await.unwrap(),
        "owed again"
    );

    assert!(
        store
            .retire(
                main.id,
                "retired",
                &[],
                claims_lapsed(),
                &retire_told_main,
                &came_back(main.id)
            )
            .await
            .unwrap()
            .is_empty(),
        "retired once"
    );
    assert_eq!(
        store
            .set_channel_state(channel.id, ChannelState::Open)
            .await
            .unwrap(),
        None,
        "never opened again as a channel"
    );
    store
        .record(&notice(
            thread.id,
            NoticeKind::Person,
            "thread:row-thread:m2",
        ))
        .await
        .unwrap();
    assert!(
        store.retire_due(main.id, claims_lapsed()).await.unwrap(),
        "what reached it after is due"
    );
    let drained = store
        .retire(
            main.id,
            "retired",
            &[],
            claims_lapsed(),
            &retire_told_main,
            &came_back(main.id),
        )
        .await
        .unwrap();
    assert_eq!(
        drained.iter().map(|c| c.id).collect::<Vec<_>>(),
        vec![thread.id],
        "what reached it after is drained to main"
    );
    assert!(store
        .noticed(main.id, "told:thread:row-thread:m2")
        .await
        .unwrap()
        .is_some());
    for c in [&channel, &thread] {
        assert!(
            !store.claim_owed(c.id, CLOSING_LINE).await.unwrap(),
            "its last line owed once"
        );
    }

    let freed = store
        .ensure_helper(Uuid::new_v4(), &main, goal.id, "row-again")
        .await
        .unwrap();
    assert_eq!(
        freed.child.as_ref().and_then(|k| k.helps()),
        Some(goal.id),
        "its work free for a helper"
    );
    let other = Uuid::new_v4();
    let adopted = store
        .ensure_helper(thread.id, &main, other, "row-thread")
        .await
        .unwrap();
    let k = adopted.child.unwrap();
    assert_eq!(adopted.id, thread.id, "a retired thread is adopted");
    store
        .ensure_helper(Uuid::new_v4(), &main, Uuid::new_v4(), "row-old")
        .await
        .unwrap();
    assert_eq!(
        retired_rows().await,
        HashSet::from(["row-goal".to_string()]),
        "a row a helper stands on is the helper's"
    );
    assert_eq!(
        (k.helps(), k.state, k.retired_at, k.archived_at),
        (Some(other), ChannelState::Open, None, None)
    );
    assert!(
        store
            .ensure_helper(main.id, &main, Uuid::new_v4(), "row-main")
            .await
            .is_err(),
        "a main conversation is never adopted"
    );
    let still = store.conversation(main.id).await.unwrap().unwrap();
    assert_eq!((still.key, still.child), (main.key.clone(), None));
    assert!(
        store
            .retire(
                main.id,
                "retired",
                &[],
                claims_lapsed(),
                &retire_told_main,
                &came_back(main.id)
            )
            .await
            .unwrap()
            .is_empty(),
        "a helper is never retired"
    );

    store
        .set_channel_state(watch.id, ChannelState::Done)
        .await
        .unwrap();
    let watching = store
        .ensure_watch(Uuid::new_v4(), &main, "watch-row")
        .await
        .unwrap();
    assert_eq!(watching.id, watch.id);
    assert_eq!(
        watching.child.map(|k| (k.state, k.done_at)),
        Some((ChannelState::Open, None)),
        "a closed Watch is opened again"
    );
}

pub(super) async fn families(store: &dyn BossStore) {
    let person = unique("kingsley");
    let to = unique("sam");
    let main = conversation(store, &person, "main").await;
    let channel = store
        .ensure_child(Uuid::new_v4(), &main, Some(Uuid::new_v4()), "row-1")
        .await
        .unwrap();
    assert_eq!(
        store.of_person(&person).await.unwrap(),
        std::slice::from_ref(&main),
        "a person's conversations are their main ones"
    );
    assert!(store.people().await.unwrap().contains(&(person.clone(), 1)));
    store
        .record(&notice(channel.id, NoticeKind::TurnEnd, "t1"))
        .await
        .unwrap();
    assert_eq!(
        owing(store, &[main.id, channel.id]).await,
        vec![main.id],
        "a child's roundup is its main's"
    );
    let now = store.now().await.unwrap();
    let (since, until) = (
        now - chrono::Duration::hours(1),
        now + chrono::Duration::minutes(1),
    );
    let activity = store.activity(main.id, since, until).await.unwrap();
    assert_eq!(
        activity
            .iter()
            .map(|n| n.notice.conversation)
            .collect::<Vec<_>>(),
        vec![channel.id],
        "main's roundup tells its children's doings"
    );
    assert!(store
        .activity(channel.id, since, until)
        .await
        .unwrap()
        .iter()
        .all(|n| n.notice.conversation == channel.id));

    conversation(store, &to, "main").await;
    store.reassign_person(&person, &to, "t1").await.unwrap();
    let main = store.conversation(main.id).await.unwrap().unwrap();
    let moved = store.conversation(channel.id).await.unwrap().unwrap();
    assert_eq!(main.key.scope, reassigned_channel("main", "t1"));
    assert_eq!(
        (moved.key.person.as_str(), moved.key.family()),
        (to.as_str(), main.key.scope.as_str()),
        "a child stays in its main's family"
    );
}

async fn held_by(store: &dyn BossStore, item: Uuid) -> Option<Uuid> {
    store.item(item).await.unwrap().unwrap().held_by
}

pub(super) async fn archiving(store: &dyn BossStore) {
    let main = conversation(store, &unique("kingsley"), "main").await;
    let ticketed = store
        .add_item(&WorkItem {
            ticket: Some("DW-1".into()),
            ..item(main.id, "Billing export", 0)
        })
        .await
        .unwrap();
    let plain = store.add_item(&item(main.id, "Invoices", 1)).await.unwrap();
    let off = store.add_item(&item(main.id, "Refunds", 2)).await.unwrap();
    let child = |item: Option<Uuid>, anchor: &'static str| {
        let main = main.clone();
        async move {
            let c = store
                .ensure_child(Uuid::new_v4(), &main, item, anchor)
                .await
                .unwrap();
            store
                .set_channel_state(c.id, ChannelState::Done)
                .await
                .unwrap()
                .unwrap()
        }
    };
    let billing = child(Some(ticketed.id), "row-1").await;
    let invoices = child(Some(plain.id), "row-2").await;
    let thread = child(None, "row-3").await;
    let refunds = child(Some(off.id), "row-4").await;
    store
        .pause(refunds.id, PauseWhy::Channels, None)
        .await
        .unwrap();
    let state = |id: Uuid| async move {
        store
            .conversation(id)
            .await
            .unwrap()
            .unwrap()
            .child
            .unwrap()
    };
    let week_ago = store.now().await.unwrap() - chrono::Duration::days(7);

    store.archive_due(week_ago).await.unwrap();
    for c in [&billing, &invoices, &thread, &refunds] {
        assert_eq!(
            state(c.id).await.state,
            ChannelState::Done,
            "none is due yet"
        );
    }
    let week = chrono::Duration::days(7);
    let archives = |c: &Conversation, item: &WorkItem| {
        let c = c.clone();
        let item = item.clone();
        async move {
            store
                .conversation(c.id)
                .await
                .unwrap()
                .unwrap()
                .archives_at(Some(&item), week)
        }
    };
    assert_eq!(
        archives(&invoices, &plain).await,
        state(invoices.id).await.done_at.map(|at| at + week),
        "a week after it was done"
    );
    assert_eq!(
        archives(&refunds, &off).await,
        None,
        "never while channels are off"
    );

    store
        .save_item(&WorkItem {
            state: ItemState::Done,
            ..ticketed.clone()
        })
        .await
        .unwrap();
    let closed = store.item(ticketed.id).await.unwrap().unwrap();
    let now = store.now().await.unwrap();
    assert!(
        archives(&billing, &closed)
            .await
            .is_some_and(|at| at <= now),
        "due as its ticketed work closed"
    );
    store.archive_due(week_ago).await.unwrap();
    store.archive_due(week_ago).await.unwrap();
    let archived = state(billing.id).await;
    assert_eq!(archived.state, ChannelState::Archived, "its ticket closed");
    assert!(archived.archived_at.is_some());
    assert_eq!(state(invoices.id).await.state, ChannelState::Done);

    let later = store.now().await.unwrap() + minutes(1);
    store.archive_due(later).await.unwrap();
    assert_eq!(state(invoices.id).await.state, ChannelState::Archived);
    assert_eq!(state(thread.id).await.state, ChannelState::Archived);
    assert_eq!(
        state(refunds.id).await.state,
        ChannelState::Done,
        "a child paused while channels are off keeps its place"
    );
}

pub(super) async fn charges(store: &dyn BossStore) {
    let person = unique("kingsley");
    let main = conversation(store, &person, "main").await;
    let other = conversation(store, &unique("sam"), "main").await;
    let session = Uuid::new_v4();
    let goal = store
        .add_item(&WorkItem {
            holder: Holder::Session(session),
            ..item(main.id, "Billing export", 0)
        })
        .await
        .unwrap();
    let other_goal = store.add_item(&item(main.id, "Invoices", 3)).await.unwrap();
    let channel = store
        .ensure_child(Uuid::new_v4(), &main, Some(goal.id), "row-1")
        .await
        .unwrap();

    assert_eq!(store.charged_to(&session.to_string()).await.unwrap(), None);
    let charged = store
        .charge(&session.to_string(), main.id, main.id)
        .await
        .unwrap();
    assert_eq!((charged.conversation, charged.root), (main.id, main.id));
    assert_eq!(
        store
            .charge(&session.to_string(), channel.id, main.id)
            .await
            .unwrap(),
        charged,
        "a session is charged to one conversation"
    );

    assert!(
        !store.hand(goal.id, other.id).await.unwrap(),
        "another family's"
    );
    assert!(!store.hand(Uuid::new_v4(), channel.id).await.unwrap());
    assert!(store.hand(goal.id, channel.id).await.unwrap());
    assert_eq!(held_by(store, goal.id).await, Some(channel.id));
    assert_eq!(
        store
            .charged_to(&session.to_string())
            .await
            .unwrap()
            .map(|c| c.conversation),
        Some(channel.id),
        "its session goes with it"
    );
    store.charge("ask:1", channel.id, main.id).await.unwrap();
    assert_eq!(
        store
            .charges_of(channel.id)
            .await
            .unwrap()
            .iter()
            .map(|c| c.session.clone())
            .collect::<Vec<_>>(),
        vec![session.to_string(), "ask:1".to_string()],
        "a conversation's charges, oldest first"
    );
    assert_eq!(store.charges_of(main.id).await.unwrap(), Vec::new());
    let task = store
        .add_item(&WorkItem {
            parent: Some(goal.id),
            holder: Holder::Session(Uuid::new_v4()),
            ..item(main.id, "Semicolons for DE", 1)
        })
        .await
        .unwrap();
    assert_eq!(
        held_by(store, task.id).await,
        Some(channel.id),
        "work under it is acted on where it is"
    );
    let same_session = store
        .add_item(&WorkItem {
            parent: Some(task.id),
            holder: Holder::Session(session),
            ..item(main.id, "Quote the fields", 2)
        })
        .await
        .unwrap();
    assert_eq!(
        store
            .save_item(&WorkItem {
                title: "Billing export v2".into(),
                held_by: Some(channel.id),
                ..goal.clone()
            })
            .await
            .unwrap()
            .map(|i| i.title),
        Some("Billing export v2".into())
    );
    assert_eq!(
        held_by(store, goal.id).await,
        Some(channel.id),
        "a save never moves who acts on it"
    );
    assert_eq!(
        store.save_item(&goal).await.unwrap(),
        None,
        "nor goes through once another conversation took it meanwhile"
    );

    let ask = store
        .add_item(&WorkItem {
            held_by: Some(channel.id),
            ..item(main.id, "Asked in the channel", 2)
        })
        .await
        .unwrap();
    assert_eq!(ask.held_by, Some(channel.id), "added where it is acted on");
    let under_main = store
        .add_item(&WorkItem {
            parent: Some(other_goal.id),
            held_by: Some(channel.id),
            ..item(main.id, "Under main's", 4)
        })
        .await
        .unwrap();
    assert_eq!(
        under_main.held_by, None,
        "work under another is acted on where its parent is"
    );

    let due_at = Utc::now() - chrono::Duration::minutes(1);
    let due = store
        .add_item(&WorkItem {
            held_by: Some(channel.id),
            due_at: Some(due_at),
            ..item(main.id, "Due in the channel", 3)
        })
        .await
        .unwrap();
    let told = crate::boss::work::due_notice(&due, due_at);
    assert_eq!(told.conversation, channel.id, "due where it is acted on");
    assert!(
        store
            .fire_due(
                due.id,
                due_at,
                &NewNotice {
                    conversation: main.id,
                    ..told.clone()
                }
            )
            .await
            .is_err(),
        "never told to another conversation"
    );
    assert!(store
        .fire_due(due.id, due_at, &told)
        .await
        .unwrap()
        .is_some());

    assert!(
        store.hand(goal.id, main.id).await.unwrap(),
        "work two of whose items are on one session"
    );
    assert_eq!(held_by(store, goal.id).await, None);
    assert_eq!(held_by(store, task.id).await, None);
    assert_eq!(held_by(store, same_session.id).await, None);
    store
        .save_item(&WorkItem {
            state: ItemState::Done,
            ..store.item(same_session.id).await.unwrap().unwrap()
        })
        .await
        .unwrap();
    assert_eq!(
        store
            .charged_to(&session.to_string())
            .await
            .unwrap()
            .map(|c| c.conversation),
        Some(main.id)
    );
    store
        .set_channel_state(channel.id, ChannelState::Done)
        .await
        .unwrap();
    assert!(
        !store.hand(goal.id, channel.id).await.unwrap(),
        "only an open channel takes work"
    );

    let asked = crate::boss::channels::ask_key(Uuid::new_v4());
    store.charge(&asked, channel.id, main.id).await.unwrap();
    let running = Uuid::new_v4();
    store
        .charge(&running.to_string(), channel.id, main.id)
        .await
        .unwrap();
    store
        .seen_running(&[running], "hub-a", Duration::from_secs(600))
        .await
        .unwrap();
    let later = store.now().await.unwrap() + minutes(1);
    store.prune(later).await.unwrap();
    assert!(
        store
            .charged_to(&session.to_string())
            .await
            .unwrap()
            .is_some(),
        "a session open work is held by stays charged"
    );
    assert_eq!(
        store.charged_to(&asked).await.unwrap(),
        None,
        "an old ask is let go"
    );
    assert!(
        store
            .charged_to(&running.to_string())
            .await
            .unwrap()
            .is_some(),
        "a session a hub sees running stays charged"
    );
    store
        .save_item(&WorkItem {
            state: ItemState::Done,
            ..store.item(goal.id).await.unwrap().unwrap()
        })
        .await
        .unwrap();
    store.prune(later).await.unwrap();
    assert_eq!(
        store.charged_to(&session.to_string()).await.unwrap(),
        None,
        "a session done with is let go"
    );
}

fn kept_turn(session: Uuid, ended_at: DateTime<Utc>, reply: &str) -> NewDigest {
    let ended_at = exact(ended_at);
    NewDigest {
        id: NewDigest::id_of(session, ended_at),
        session,
        ended_at,
        outcome: Outcome::Finished,
        reply: reply.into(),
        facts: Facts {
            label: "retry budget".into(),
            headline: "It shipped.".into(),
            prs: vec!["#620".into()],
            ..Facts::default()
        },
    }
}

fn card(headline: &str) -> Digest {
    Digest {
        headline: headline.into(),
        did: vec!["Opened a pull request".into()],
        ..Digest::default()
    }
}

async fn digests(store: &dyn BossStore) {
    let c = conversation(store, &unique("kingsley"), "main").await;
    let session = Uuid::new_v4();
    let now = Utc::now();
    let first = kept_turn(session, now - minutes(2), "First turn.");
    let second = kept_turn(session, now - minutes(1), "Second turn, ünïcode.");
    assert!(store.record_digest(&first).await.unwrap());
    assert!(!store.record_digest(&first).await.unwrap(), "kept once");
    assert!(store.record_digest(&second).await.unwrap());
    let told = NewNotice {
        digest: Some(first.id),
        ..notice(c.id, NoticeKind::TurnEnd, &unique("t"))
    };
    store.record(&told).await.unwrap();
    let unkept = NewNotice {
        digest: Some(Uuid::new_v4()),
        ..notice(c.id, NoticeKind::TurnEnd, &unique("t"))
    };
    assert!(store.record(&unkept).await.is_err(), "a turn not kept");

    let [got] = store
        .digests(&[first.id])
        .await
        .unwrap()
        .try_into()
        .unwrap();
    assert_eq!(got.turn, first);
    assert_eq!(got.state, DigestState::Pending);
    assert_eq!(got.reply_chars, 11);
    assert_eq!(
        store.digests(&[second.id]).await.unwrap()[0].reply_chars,
        21,
        "characters, not bytes"
    );
    let notices = store.digest_notices(first.id).await.unwrap();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].notice.digest, Some(first.id));
    let ids = |ds: Vec<TurnDigest>| ds.into_iter().map(|d| d.turn.id).collect::<Vec<_>>();
    assert_eq!(
        ids(store.digests_of(session, 5).await.unwrap()),
        [second.id, first.id]
    );
    assert_eq!(
        ids(store.digests_of(session, 1).await.unwrap()),
        [second.id]
    );
    let other = kept_turn(Uuid::new_v4(), now, "Other.");
    store.record_digest(&other).await.unwrap();
    let mut latest = ids(store
        .latest_digests(&[session, other.session, Uuid::new_v4()])
        .await
        .unwrap());
    latest.sort();
    let mut want = vec![second.id, other.id];
    want.sort();
    assert_eq!(latest, want, "the newest of each");

    let stale = Duration::from_secs(60);
    let claimed = store.claim_digests(10, stale).await.unwrap();
    let mine: Vec<&TurnDigest> = claimed
        .iter()
        .filter(|d| [first.id, second.id, other.id].contains(&d.turn.id))
        .collect();
    assert_eq!(mine.len(), 3);
    assert!(mine
        .iter()
        .all(|d| d.state == DigestState::Digesting && d.attempts == 1));
    assert!(
        store
            .claim_digests(10, stale)
            .await
            .unwrap()
            .iter()
            .all(|d| ![first.id, second.id, other.id].contains(&d.turn.id)),
        "a fresh claim holds"
    );
    let claim = |id: Uuid| {
        mine.iter()
            .find(|d| d.turn.id == id)
            .unwrap()
            .claimed_at
            .unwrap()
    };
    assert_eq!(
        store
            .finish_digest(first.id, claim(first.id), Some(&card("It shipped PR 620.")))
            .await
            .unwrap(),
        Some(DigestState::Ready)
    );
    assert_eq!(
        store
            .finish_digest(first.id, claim(first.id), None)
            .await
            .unwrap(),
        None,
        "a claim finished is finished"
    );
    let [ready] = store
        .digests(&[first.id])
        .await
        .unwrap()
        .try_into()
        .unwrap();
    assert_eq!(ready.digest, Some(card("It shipped PR 620.")));
    assert_eq!(
        store
            .finish_digest(second.id, claim(second.id), None)
            .await
            .unwrap(),
        Some(DigestState::Pending),
        "tried again"
    );
    let again = store.claim_digests(10, stale).await.unwrap();
    let [retry] = again
        .into_iter()
        .filter(|d| d.turn.id == second.id)
        .collect::<Vec<_>>()
        .try_into()
        .unwrap();
    assert_eq!(retry.attempts, DIGEST_ATTEMPTS);
    assert_eq!(
        store
            .finish_digest(second.id, retry.claimed_at.unwrap(), None)
            .await
            .unwrap(),
        Some(DigestState::Plain),
        "left plain past its attempts"
    );

    let lost = store
        .claim_digests(10, Duration::ZERO)
        .await
        .unwrap()
        .into_iter()
        .find(|d| d.turn.id == other.id)
        .expect("a stale claim is taken again");
    assert_eq!(lost.attempts, 2);
    assert_eq!(
        store
            .finish_digest(other.id, claim(other.id), Some(&card("Late.")))
            .await
            .unwrap(),
        None,
        "the lost claim's card is not kept"
    );

    store.prune(Utc::now() + minutes(1)).await.unwrap();
    assert!(store
        .digests(&[first.id, second.id])
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        store.digests(&[other.id]).await.unwrap().len(),
        1,
        "a turn whose card may still come is kept"
    );
}

async fn watch_children(store: &dyn BossStore) {
    let main = conversation(store, &unique("kingsley"), "main").await;
    let id = Uuid::new_v4();
    let watch = store.ensure_watch(id, &main, "watch-row").await.unwrap();
    assert_eq!(watch.id, id);
    let child = watch.child.clone().unwrap();
    assert!(child.watch && !child.is_thread());
    assert_eq!((child.parent, child.item), (main.id, None));
    assert_eq!(
        store
            .ensure_watch(Uuid::new_v4(), &main, "watch-row")
            .await
            .unwrap(),
        watch,
        "one Watch a family"
    );
    for n in 0..crate::boss::channels::MAX_OPEN {
        store
            .ensure_child(
                Uuid::new_v4(),
                &main,
                Some(Uuid::new_v4()),
                &format!("row-{n}"),
            )
            .await
            .unwrap();
    }
    assert!(
        store
            .ensure_child(Uuid::new_v4(), &main, Some(Uuid::new_v4()), "row-over")
            .await
            .is_err(),
        "Watch takes no channel's room, and the cap holds"
    );
    assert!(store
        .children(main.id, false)
        .await
        .unwrap()
        .contains(&watch));
}

/// A request's work wait changes only from the read it was last changed
/// to: a write, or a close, made from a read before that changes nothing,
/// a jsonb read back as written or not; one made from it does.
async fn rewaits(store: &dyn BossStore) {
    let c = conversation(store, &unique("sam"), "main").await.id;
    let ask = store.add_item(&item(c, "Rerun", 0)).await.unwrap();
    let session = Uuid::new_v4().to_string();
    let waiting = WorkWait {
        waits_on: Some("the sessions at work for it".into()),
        due_at: Some(exact(Utc::now() + minutes(60))),
        due_told_at: None,
        carry_at: None,
        work: vec![Waited {
            session: session.clone(),
            since: exact(Utc::now()),
            ended: None,
            told: None,
            told_end: None,
            behind: None,
            tied: true,
            unclear: false,
            line: Some(Uuid::new_v4()),
        }],
    };
    assert!(store.rewait(&ask, &waiting).await.unwrap());
    let read = store.item(ask.id).await.unwrap().unwrap();
    assert_eq!(
        (read.work_wait(), read.work_rev),
        (waiting.clone(), ask.work_rev + 1)
    );
    let ended = WorkWait {
        work: vec![Waited {
            ended: Some("end:1".into()),
            ..waiting.work[0].clone()
        }],
        ..waiting.clone()
    };
    assert!(
        !store.rewait(&ask, &ended).await.unwrap(),
        "a stale read changes nothing"
    );
    assert!(
        !store
            .close_item(&ask, "done", exact(Utc::now()))
            .await
            .unwrap(),
        "nor closes it"
    );
    assert!(store.rewait(&read, &ended).await.unwrap());
    let back = store.item(ask.id).await.unwrap().unwrap();
    assert!(store.rewait(&back, &waiting).await.unwrap());
    assert!(
        !store.rewait(&read, &ended).await.unwrap(),
        "a read from before the last change is stale, though its wait reads alike"
    );
    let now = store.item(ask.id).await.unwrap().unwrap();
    assert_eq!(
        (now.work_wait(), now.work_rev),
        (waiting.clone(), read.work_rev + 2)
    );
    let at = exact(Utc::now());
    assert!(store.close_item(&now, "done", at).await.unwrap());
    let closed = store.item(ask.id).await.unwrap().unwrap();
    assert_eq!(
        (closed.state, closed.evidence.as_deref(), closed.done_at),
        (ItemState::Done, Some("done"), Some(at))
    );
    assert!(
        !store.rewait(&closed, &waiting).await.unwrap(),
        "a closed one waits on nothing"
    );
}

/// An ask at Act fully is checked once while it is asked again within its
/// window, the window running from its last ask; anew once that passed,
/// or once pruned.
async fn asks_checked(store: &dyn BossStore) {
    let hour = Duration::from_secs(60 * 60);
    let matter = unique("matter");
    assert!(store.check_ask(&matter, hour).await.unwrap(), "first asked");
    assert!(
        !store.check_ask(&matter, hour).await.unwrap(),
        "asked again"
    );
    let other = unique("matter");
    assert!(
        store.check_ask(&other, hour).await.unwrap(),
        "another matter"
    );
    tokio::time::sleep(Duration::from_millis(10)).await;
    assert!(
        store.check_ask(&matter, Duration::ZERO).await.unwrap(),
        "its window passed"
    );
    assert!(
        !store.check_ask(&matter, hour).await.unwrap(),
        "asked again since"
    );
    store.prune(Utc::now() + minutes(1)).await.unwrap();
    assert!(store.check_ask(&matter, hour).await.unwrap(), "pruned");
}

async fn work_names(store: &dyn BossStore) {
    let main = conversation(store, &unique("ann"), "main").await;
    let added = store
        .add_item(&item(main.id, "Why is the export slow?", 0))
        .await
        .unwrap();
    assert_eq!(added.name, None, "none until it is named");
    let named = store
        .name_item(added.id, main.id, "Slow export")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (named.name.as_deref(), named.title.as_str()),
        (Some("Slow export"), "Why is the export slow?"),
        "named, its title as it was"
    );
    assert_eq!(store.item(added.id).await.unwrap().unwrap(), named);
    assert_eq!(
        store
            .name_item(added.id, Uuid::new_v4(), "Not theirs")
            .await
            .unwrap(),
        None,
        "another conversation's item is none of its to name"
    );
    let renamed = store
        .save_item(&WorkItem {
            name: Some("Export speed".into()),
            ..named.clone()
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(renamed.name.as_deref(), Some("Export speed"));
    let unnamed = store
        .save_item(&WorkItem {
            name: None,
            ..renamed
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(store.item(added.id).await.unwrap().unwrap(), unnamed);
    assert_eq!(unnamed.name, None);
    let given = store
        .add_item(&WorkItem {
            name: Some("Docs".into()),
            ..item(main.id, "Write the docs", 1)
        })
        .await
        .unwrap();
    assert_eq!(given.name.as_deref(), Some("Docs"));
}

async fn unheld_items_forgotten(store: &dyn BossStore) {
    let main = conversation(store, &unique("ann"), "main").await;
    let loose = store.add_item(&item(main.id, "Loose", 0)).await.unwrap();
    assert!(store.forget_unheld(loose.id).await.unwrap());
    assert_eq!(store.item(loose.id).await.unwrap(), None, "forgotten");
    assert!(!store.forget_unheld(loose.id).await.unwrap(), "once");

    let goal = store.add_item(&item(main.id, "Goal", 1)).await.unwrap();
    store
        .add_item(&WorkItem {
            parent: Some(goal.id),
            ..item(main.id, "Task", 0)
        })
        .await
        .unwrap();
    let helper = store
        .ensure_helper(Uuid::new_v4(), &main, Uuid::new_v4(), "row-1")
        .await
        .unwrap();
    let held = store.add_item(&item(main.id, "Held", 2)).await.unwrap();
    assert!(store.hand(held.id, helper.id).await.unwrap());
    let helped = store.add_item(&item(main.id, "Helped", 3)).await.unwrap();
    store
        .ensure_helper(Uuid::new_v4(), &main, helped.id, "row-2")
        .await
        .unwrap();
    for kept in [goal.id, held.id, helped.id] {
        assert!(!store.forget_unheld(kept).await.unwrap());
        assert!(store.item(kept).await.unwrap().is_some());
    }
}

async fn helper_threads(store: &dyn BossStore) {
    let main = conversation(store, &unique("ann"), "main").await;
    let (ask, another) = (Uuid::new_v4(), Uuid::new_v4());
    let id = Uuid::new_v4();
    let helper = store.ensure_helper(id, &main, ask, "row-1").await.unwrap();
    assert_eq!(
        store
            .ensure_helper(id, &main, another, "row-1")
            .await
            .unwrap(),
        helper,
        "the helper on a thread is its helper for another ask there too"
    );
}

async fn watch_lanes(store: &dyn BossStore) {
    let main = conversation(store, &unique("the-person"), "main").await;
    let watch = store
        .ensure_watch(Uuid::new_v4(), &main, "watch-row")
        .await
        .unwrap();
    let helper = Uuid::new_v4();
    store
        .record(&notice(watch.id, NoticeKind::TurnEnd, "twice"))
        .await
        .unwrap();
    let given = store
        .record(&notice(main.id, NoticeKind::TurnEnd, "given"))
        .await
        .unwrap()
        .unwrap();
    store.give(main.id, &[given], "turn-1").await.unwrap();
    let for_watch = [
        notice(main.id, NoticeKind::TurnEnd, "ended"),
        notice(main.id, NoticeKind::Due, "due"),
        notice(main.id, NoticeKind::Plan, "plan"),
        notice(
            main.id,
            NoticeKind::Channel,
            &format!("channel:{helper}:tell_main:k"),
        ),
    ];
    let for_main = [
        notice(main.id, NoticeKind::Person, "dm:m1"),
        notice(main.id, NoticeKind::Preference, "preference"),
        notice(
            main.id,
            NoticeKind::Channel,
            &format!("channel:{helper}:wrote:dm:m2"),
        ),
    ];
    let settled = [
        notice(main.id, NoticeKind::TurnEnd, "twice"),
        NewNotice {
            about: Some(crate::boss::channels::about(watch.id)),
            ..notice(
                main.id,
                NoticeKind::Channel,
                &format!("channel:{}:needs:a", watch.id),
            )
        },
    ];
    for n in for_watch.iter().chain(&for_main).chain(&settled) {
        store.record(n).await.unwrap().unwrap();
    }

    assert_eq!(store.hand_to_watch(main.id, watch.id).await.unwrap(), 4);
    let dedupes = |of: Uuid| async move {
        store
            .pending(of, 50)
            .await
            .unwrap()
            .into_iter()
            .map(|n| n.notice.dedupe)
            .collect::<HashSet<String>>()
    };
    assert_eq!(
        dedupes(main.id).await,
        for_main
            .iter()
            .map(|n| n.dedupe.clone())
            .collect::<HashSet<String>>(),
        "the person's lane stays"
    );
    assert_eq!(
        dedupes(watch.id).await,
        for_watch
            .iter()
            .map(|n| n.dedupe.clone())
            .chain(["twice".to_string()])
            .collect::<HashSet<String>>(),
        "Watch's lane is Watch's, beside what it had"
    );
    for n in &settled {
        let left = store.noticed(main.id, &n.dedupe).await.unwrap().unwrap();
        assert_eq!(
            left.state,
            NoticeState::Done,
            "{}: Watch has it, or said it itself",
            n.dedupe
        );
    }
    let kept = store.noticed(main.id, "given").await.unwrap().unwrap();
    assert_eq!(
        (kept.state, kept.given_turn.as_deref()),
        (NoticeState::Given, Some("turn-1")),
        "what a turn has in hand stays with it"
    );
    let ended = store.noticed(watch.id, "ended").await.unwrap().unwrap();
    assert_eq!(ended.notice.conversation, watch.id);
    assert_eq!(
        store.hand_to_watch(main.id, watch.id).await.unwrap(),
        0,
        "handed once"
    );
    assert_eq!(dedupes(watch.id).await.len(), for_watch.len() + 1);

    let slot = roundup_notice(main.id, "noon");
    let at = exact(store.now().await.unwrap());
    assert!(store
        .open_roundup(main.id, "noon", at, Some(&slot))
        .await
        .unwrap());
    assert_eq!(store.hand_to_watch(main.id, watch.id).await.unwrap(), 1);
    let id = store.roundup_at(main.id, "noon").await.unwrap().unwrap().id;
    let claim = store.claim_roundup(id).await.unwrap().unwrap();
    assert!(store.tell_roundup(id, claim, "row", &[]).await.unwrap());
    assert_eq!(
        store
            .noticed(watch.id, &slot.dedupe)
            .await
            .unwrap()
            .unwrap()
            .state,
        NoticeState::Done,
        "a roundup the hub told is done in Watch too"
    );
}

async fn helper_children(store: &dyn BossStore) {
    let main = conversation(store, &unique("kingsley"), "main").await;
    let (ask, other) = (Uuid::new_v4(), Uuid::new_v4());
    let id = Uuid::new_v4();
    let helper = store.ensure_helper(id, &main, ask, "row-1").await.unwrap();
    assert_eq!(helper.id, id);
    let child = helper.child.clone().unwrap();
    assert!(child.helper && !child.is_thread() && !child.is_channel());
    assert_eq!((child.parent, child.helps()), (main.id, Some(ask)));
    assert_eq!(helper.key, main.key.helper(ask));
    assert!(
        !helper.key.scope.contains("/w:") && !helper.key.scope.contains("/t:"),
        "a build before helpers finds it of no family it runs: {}",
        helper.key.scope
    );
    assert_eq!(helper.key.family(), main.key.scope);
    assert_eq!(
        store
            .ensure_helper(Uuid::new_v4(), &main, ask, "row-1")
            .await
            .unwrap(),
        helper,
        "one helper an ask"
    );
    assert_eq!(
        store.conversation(id).await.unwrap().unwrap(),
        helper,
        "read back a helper"
    );

    let thread = store
        .ensure_child(Uuid::new_v4(), &main, None, "row-2")
        .await
        .unwrap();
    let adopted = store
        .ensure_helper(thread.id, &main, other, "row-2")
        .await
        .unwrap();
    assert_eq!(adopted.id, thread.id, "the thread on its row is adopted");
    assert_eq!(adopted.key, main.key.helper(other), "marked as a helper");
    assert_eq!(
        store.conversation(thread.id).await.unwrap().unwrap(),
        adopted
    );
    assert_eq!(adopted.child.unwrap().helps(), Some(other));

    let work = Uuid::new_v4();
    store
        .ensure_child(Uuid::new_v4(), &main, Some(work), "row-3")
        .await
        .unwrap();
    assert!(
        store
            .ensure_helper(Uuid::new_v4(), &main, work, "row-4")
            .await
            .is_err(),
        "a channel's work has no helper"
    );
    assert!(
        store
            .ensure_helper(Uuid::new_v4(), &helper, Uuid::new_v4(), "row-5")
            .await
            .is_err(),
        "a helper starts none"
    );
    let open = store.children(main.id, false).await.unwrap().len();
    for n in open..crate::boss::channels::MAX_OPEN {
        store
            .ensure_helper(Uuid::new_v4(), &main, Uuid::new_v4(), &format!("full-{n}"))
            .await
            .unwrap();
    }
    assert!(
        store
            .ensure_helper(Uuid::new_v4(), &main, Uuid::new_v4(), "row-over")
            .await
            .is_err(),
        "helpers count toward the cap while open"
    );
    store
        .set_channel_state(helper.id, ChannelState::Archived)
        .await
        .unwrap();
    assert!(
        store
            .ensure_helper(Uuid::new_v4(), &main, Uuid::new_v4(), "row-after")
            .await
            .is_ok(),
        "a closed one counts no more"
    );
}

/// Records the `asked` notice `dedupe` in `conversation`, from `phone`,
/// given to a turn that ended with it unanswered: its seq.
async fn taken_unanswered(
    store: &dyn BossStore,
    conversation: Uuid,
    dedupe: &str,
    phone: Option<Uuid>,
) -> i64 {
    let asked = notice(conversation, NoticeKind::Asked, dedupe);
    let seq = workforce_desk::phone::speaking(phone, store.record(&asked))
        .await
        .unwrap()
        .unwrap();
    let turn = format!("turn:{dedupe}");
    assert_eq!(
        store.give(conversation, &[seq], &turn).await.unwrap(),
        [seq]
    );
    store.settle(conversation, &turn).await.unwrap();
    seq
}

/// The `asked` notices of `conversation` not looked past, by key.
async fn open_asked(store: &dyn BossStore, conversation: Uuid) -> HashSet<String> {
    store
        .open_asks(conversation, 10)
        .await
        .unwrap()
        .into_iter()
        .map(|n| n.notice.dedupe)
        .collect()
}

async fn unanswered_questions_go_to_main(store: &dyn BossStore) {
    let main = conversation(store, &unique("person"), "main").await;
    let channel = store
        .ensure_child(Uuid::new_v4(), &main, None, "row-asks")
        .await
        .unwrap();
    let phone = Uuid::new_v4();
    taken_unanswered(store, channel.id, "asked:taken", Some(phone)).await;
    let answered = taken_unanswered(store, channel.id, "asked:answered", None).await;
    let looked = taken_unanswered(store, channel.id, "asked:looked", None).await;
    assert!(store.mark_waited(channel.id, looked).await.unwrap());
    let unfinished = store
        .record(&notice(channel.id, NoticeKind::Asked, "asked:unfinished"))
        .await
        .unwrap()
        .unwrap();
    assert!(store.mark_waited(channel.id, unfinished).await.unwrap());
    let given = store
        .record(&notice(channel.id, NoticeKind::Asked, "asked:given"))
        .await
        .unwrap()
        .unwrap();
    assert!(store
        .claim_ask(channel.id, given, Utc::now())
        .await
        .unwrap());
    assert!(store.mark_waited(channel.id, given).await.unwrap());
    store
        .record(&notice(channel.id, NoticeKind::Asked, "asked:pending"))
        .await
        .unwrap()
        .unwrap();
    let asked = store
        .noticed(channel.id, "asked:taken")
        .await
        .unwrap()
        .unwrap();

    let retired = store
        .retire(
            main.id,
            "retired",
            &[answered],
            claims_lapsed(),
            &retire_told_main,
            &came_back(main.id),
        )
        .await
        .unwrap();
    assert_eq!(
        retired.iter().map(|c| c.id).collect::<Vec<_>>(),
        [channel.id]
    );
    assert_eq!(
        open_asked(store, channel.id).await,
        HashSet::new(),
        "all it was asked looked past"
    );
    let moved = store
        .noticed(main.id, "asked:taken")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (moved.state, moved.notice.at, moved.notice.text, moved.phone),
        (
            NoticeState::Pending,
            asked.notice.at,
            asked.notice.text,
            Some(phone)
        ),
        "a question a turn took and left unanswered is main's, as it was asked"
    );
    assert_eq!(
        open_asked(store, main.id).await,
        HashSet::from([
            "asked:taken".to_string(),
            "asked:pending".to_string(),
            "asked:unfinished".to_string(),
        ]),
        "one looked past that no turn finished too; never one answered, finished or given the person"
    );
    assert!(
        !store.retire_due(main.id, claims_lapsed()).await.unwrap(),
        "none left to retire"
    );

    taken_unanswered(store, channel.id, "asked:late", None).await;
    assert!(
        store.retire_due(main.id, claims_lapsed()).await.unwrap(),
        "a question a retired channel's turn left unanswered is due"
    );
    let again = store
        .retire(
            main.id,
            "retired",
            &[],
            claims_lapsed(),
            &retire_told_main,
            &came_back(main.id),
        )
        .await
        .unwrap();
    assert_eq!(again.iter().map(|c| c.id).collect::<Vec<_>>(), [channel.id]);
    assert!(open_asked(store, main.id).await.contains("asked:late"));
    assert!(!store.retire_due(main.id, claims_lapsed()).await.unwrap());

    let ask = store
        .add_item(&item(main.id, "Audit the migrations", 0))
        .await
        .unwrap();
    let helper = store
        .ensure_helper(Uuid::new_v4(), &main, ask.id, "row-helper")
        .await
        .unwrap();
    let starts = helper.child.as_ref().unwrap().starts;
    taken_unanswered(store, helper.id, "asked:helper", None).await;
    let settled = taken_unanswered(store, helper.id, "asked:helper-answered", None).await;
    let told = told_main(main.id);
    let (_, said) = store
        .end_helper(
            helper.id,
            starts,
            "ended",
            &[settled],
            claims_lapsed(),
            &told,
        )
        .await
        .unwrap()
        .unwrap();
    assert!(said, "main asked what the helper left unanswered");
    assert_eq!(open_asked(store, helper.id).await, HashSet::new());
    let open = open_asked(store, main.id).await;
    assert!(open.contains("asked:helper"));
    assert!(
        !open.contains("asked:helper-answered"),
        "never one answered"
    );
    let (_, again) = store
        .end_helper(helper.id, starts, "ended", &[], claims_lapsed(), &told)
        .await
        .unwrap()
        .unwrap();
    assert!(!again, "asked once");
}

/// A question a replica claimed to give the person is left where it was
/// asked as its channel retires or its helper ends, and nothing is due
/// while the claim holds; once it lapses the channel is retired again, the
/// helper is among those left to end again, and main is asked it.
async fn a_claimed_question_waits_for_its_claim_to_lapse(store: &dyn BossStore) {
    let main = conversation(store, &unique("person"), "main").await;
    let channel = store
        .ensure_child(Uuid::new_v4(), &main, None, "row-claimed")
        .await
        .unwrap();
    let ask = store
        .add_item(&item(main.id, "Audit the migrations", 0))
        .await
        .unwrap();
    let helper = store
        .ensure_helper(Uuid::new_v4(), &main, ask.id, "row-claimed-helper")
        .await
        .unwrap();
    let starts = helper.child.as_ref().unwrap().starts;
    for (at, dedupe) in [
        (channel.id, "asked:claimed"),
        (helper.id, "asked:claimed-helper"),
    ] {
        let seq = store
            .record(&notice(at, NoticeKind::Asked, dedupe))
            .await
            .unwrap()
            .unwrap();
        assert!(store.claim_ask(at, seq, Utc::now()).await.unwrap());
    }
    let untold = |_: &Notice| -> Option<NewNotice> { None };

    let retired = store
        .retire(
            main.id,
            "retired",
            &[],
            claims_lapsed(),
            &retire_told_main,
            &came_back(main.id),
        )
        .await
        .unwrap();
    assert_eq!(
        retired.iter().map(|c| c.id).collect::<Vec<_>>(),
        [channel.id]
    );
    store
        .end_helper(helper.id, starts, "ended", &[], claims_lapsed(), &untold)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        open_asked(store, main.id).await,
        HashSet::new(),
        "main isn't asked them"
    );
    assert_eq!(
        open_asked(store, channel.id).await,
        HashSet::from(["asked:claimed".to_string()]),
        "left to the replica giving it"
    );
    assert_eq!(
        open_asked(store, helper.id).await,
        HashSet::from(["asked:claimed-helper".to_string()])
    );
    assert!(!store.retire_due(main.id, claims_lapsed()).await.unwrap());
    assert_eq!(
        store.helpers_left(main.id, claims_lapsed()).await.unwrap(),
        Vec::new()
    );

    let lapsed = Utc::now() + chrono::Duration::minutes(1);
    assert!(
        store.retire_due(main.id, lapsed).await.unwrap(),
        "due once the claim lapses"
    );
    assert_eq!(
        store
            .helpers_left(main.id, lapsed)
            .await
            .unwrap()
            .iter()
            .map(|c| c.id)
            .collect::<Vec<_>>(),
        [helper.id]
    );
    let again = store
        .retire(
            main.id,
            "retired",
            &[],
            lapsed,
            &retire_told_main,
            &came_back(main.id),
        )
        .await
        .unwrap();
    assert_eq!(again.iter().map(|c| c.id).collect::<Vec<_>>(), [channel.id]);
    store
        .end_helper(helper.id, starts, "ended", &[], lapsed, &untold)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        open_asked(store, main.id).await,
        HashSet::from([
            "asked:claimed".to_string(),
            "asked:claimed-helper".to_string()
        ]),
        "main is asked them once the claims lapse"
    );
    assert!(!store.retire_due(main.id, lapsed).await.unwrap());
    assert_eq!(
        store.helpers_left(main.id, lapsed).await.unwrap(),
        Vec::new()
    );
}

/// What a helper's end tells main of what it left undone, in a test: all
/// but its briefs.
fn told_main(main: Uuid) -> impl Fn(&Notice) -> Option<NewNotice> + Send + Sync {
    move |n: &Notice| {
        (!n.notice.dedupe.starts_with("brief:")).then(|| NewNotice {
            conversation: main,
            dedupe: format!("wrote:{}", n.notice.dedupe),
            ..n.notice.clone()
        })
    }
}

/// A helper of `main`'s started on a request of its own.
async fn started_helper(store: &dyn BossStore, main: &Conversation) -> (Conversation, WorkItem) {
    let ask = item(main.id, "Audit the migrations", 0);
    let ask = store.add_item(&ask).await.unwrap();
    let helper = store
        .ensure_helper(Uuid::new_v4(), main, ask.id, "row-1")
        .await
        .unwrap();
    let brief = notice(helper.id, NoticeKind::Handed, "brief:1");
    let started = store
        .start_helper(helper.id, 0, ask.id, std::slice::from_ref(&brief))
        .await
        .unwrap()
        .unwrap();
    (started, ask)
}

/// Work main takes from a helper brings the session on it along only once
/// that helper has no other open work on that session, whichever way main
/// takes it; the helper's end brings every session.
async fn a_session_stays_where_open_work_it_holds_is(store: &dyn BossStore) {
    let main = conversation(store, &unique("person"), "main").await;
    let (helper, _) = started_helper(store, &main).await;
    let (shared, last) = (Uuid::new_v4(), Uuid::new_v4());
    let mut added = Vec::new();
    for (title, session) in [
        ("Fix the export", shared),
        ("Fix the import", shared),
        ("Fix the report", shared),
        ("Count the rows", last),
        ("List the tables", last),
    ] {
        let on_it = WorkItem {
            held_by: Some(helper.id),
            holder: Holder::Session(session),
            ..item(main.id, title, 1)
        };
        added.push(store.add_item(&on_it).await.unwrap());
    }
    for session in [shared, last] {
        store
            .charge(&session.to_string(), helper.id, main.id)
            .await
            .unwrap();
    }
    let hears = async |session: Uuid| {
        let charge = store.charged_to(&session.to_string()).await.unwrap();
        charge.unwrap().conversation
    };
    let done = |i: &WorkItem| WorkItem {
        state: ItemState::Done,
        ..i.clone()
    };

    store.save_item(&done(&added[0])).await.unwrap().unwrap();
    let handed = store.hand_from(added[0].id, Some(helper.id), main.id).await;
    assert!(handed.unwrap());
    assert_eq!(held_by(store, added[0].id).await, None);
    assert_eq!(hears(shared).await, helper.id, "at work on two more");

    let taken = store.save_taken(&done(&added[1])).await.unwrap().unwrap();
    assert_eq!((taken.state, taken.held_by), (ItemState::Done, None));
    assert_eq!(hears(shared).await, helper.id, "at work on one more");

    store.save_taken(&done(&added[2])).await.unwrap().unwrap();
    assert_eq!(hears(shared).await, main.id, "at work on none of its");

    assert_eq!(hears(last).await, helper.id);
    store
        .end_helper(
            helper.id,
            1,
            "ended",
            &[],
            claims_lapsed(),
            &told_main(main.id),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(hears(last).await, main.id, "its end brings all of it");
}

/// The person's words a helper leaves as it ends, or that come after, are
/// each an ask of main's, once: one answered or dropped is told main no
/// more, nor one main took back and closed, and one the helper marked done
/// with no answer that reached them is open again.
async fn words_an_ended_helper_left_are_asks_of_mains(store: &dyn BossStore) {
    let main = conversation(store, &unique("person"), "main").await;
    let (helper, _) = started_helper(store, &main).await;
    let ask_of = |dedupe: &str| asks::ask_id(helper.id, dedupe);
    let seq = |dedupe: &'static str| async move {
        store
            .record(&notice(helper.id, NoticeKind::Person, dedupe))
            .await
            .unwrap()
            .unwrap()
    };
    for (dedupe, state, shown) in [
        ("dm:taken", ItemState::Done, asks::ANSWERED),
        ("dm:worked", ItemState::Done, "PR 12 merged"),
        ("dm:dropped", ItemState::Dropped, "they took it back"),
        ("dm:moved", ItemState::Done, "PR 12 merged"),
    ] {
        let taken = seq(dedupe).await;
        store.give(helper.id, &[taken], "turn-1").await.unwrap();
        let given = store.noticed(helper.id, dedupe).await.unwrap().unwrap();
        asks::track(store, &helper, &[given]).await.unwrap();
        let ask = ask_of(dedupe);
        store.replied(&[ask], Utc::now()).await.unwrap();
        if dedupe == "dm:moved" {
            assert!(store.hand(ask, main.id).await.unwrap(), "main took it back");
        }
        let open = store.item(ask).await.unwrap().unwrap();
        store
            .save_item(&WorkItem {
                state,
                evidence: Some(shown.into()),
                done_at: Some(exact(Utc::now())),
                ..open
            })
            .await
            .unwrap()
            .unwrap();
    }
    seq("dm:left").await;

    let told = told_main(main.id);
    let end = || store.end_helper(helper.id, 1, "ended", &[], claims_lapsed(), &told);
    end().await.unwrap().unwrap();
    let left = store.item(ask_of("dm:left")).await.unwrap().unwrap();
    assert_eq!(
        (left.conversation, left.held_by, left.kind, left.state),
        (main.id, None, ItemKind::Ask, ItemState::Open),
        "main's to answer"
    );
    assert_eq!(left.title, "notice dm:left");
    assert_eq!(left.source.as_deref(), Some("asked:dm:left"));
    assert_eq!(left.replied_at, None);
    let kept = store.item(ask_of("dm:taken")).await.unwrap().unwrap();
    assert_eq!(kept.state, ItemState::Done, "answered already");
    let dropped = store.item(ask_of("dm:dropped")).await.unwrap().unwrap();
    assert_eq!(dropped.state, ItemState::Dropped, "closed on purpose");
    let moved = store.item(ask_of("dm:moved")).await.unwrap().unwrap();
    assert_eq!(moved.state, ItemState::Done, "main closed it itself");
    let worked = store.item(ask_of("dm:worked")).await.unwrap().unwrap();
    assert!(asks::unreplied(&worked), "owed its answer: {worked:?}");
    assert_eq!(
        (worked.held_by, worked.evidence, worked.done_at),
        (None, None, None)
    );
    for (dedupe, is_told) in [
        ("dm:taken", false),
        ("dm:dropped", false),
        ("dm:moved", false),
        ("dm:worked", true),
        ("dm:left", true),
    ] {
        let to_main = store.noticed(main.id, &format!("wrote:{dedupe}")).await;
        assert_eq!(
            to_main.unwrap().is_some(),
            is_told,
            "main is told only of words still owed: {dedupe}"
        );
    }

    seq("dm:late").await;
    end().await.unwrap().unwrap();
    end().await.unwrap().unwrap();
    let open = store.items(main.id, true).await.unwrap();
    let open: HashSet<Uuid> = open
        .iter()
        .filter(|i| asks::is_ask(i))
        .map(|i| i.id)
        .collect();
    let owed = ["dm:worked", "dm:left", "dm:late"].map(ask_of);
    assert_eq!(open, HashSet::from(owed));
}

/// A turn that runs on past the end of its helper leaves the work it adds
/// to main: nothing hands back what a helper that ended is given later.
async fn work_added_for_an_ended_helper_is_mains(store: &dyn BossStore) {
    let main = conversation(store, &unique("person"), "main").await;
    let (helper, ask) = started_helper(store, &main).await;
    let its = |title: &str| WorkItem {
        held_by: Some(helper.id),
        ..item(main.id, title, 1)
    };
    let before = store.add_item(&its("Count the rows")).await.unwrap();
    assert_eq!(before.held_by, Some(helper.id), "its own while it runs");

    let told = told_main(main.id);
    store
        .end_helper(helper.id, 1, "ended", &[], claims_lapsed(), &told)
        .await
        .unwrap()
        .unwrap();
    let goal = store.add_item(&its("List the tables")).await.unwrap();
    assert_eq!(goal.held_by, None, "main's once it ended");
    let step = WorkItem {
        parent: Some(goal.id),
        ..its("List the indexes")
    };
    store.add_item(&step).await.unwrap();
    for id in [ask.id, before.id, goal.id, step.id] {
        assert_eq!(held_by(store, id).await, None);
    }
}

async fn helper_starts_and_ends(store: &dyn BossStore) {
    let main = conversation(store, &unique("kingsley"), "main").await;
    let ask = store
        .add_item(&item(main.id, "Audit the migrations", 0))
        .await
        .unwrap();
    let step_of = |title: &str, at| WorkItem {
        parent: Some(ask.id),
        ..item(main.id, title, at)
    };
    let step = store
        .add_item(&step_of("List the tables", 0))
        .await
        .unwrap();
    let moved = store.add_item(&step_of("Count the rows", 1)).await.unwrap();
    let helper = store
        .ensure_helper(Uuid::new_v4(), &main, ask.id, "row-1")
        .await
        .unwrap();
    let elsewhere = store
        .ensure_child(Uuid::new_v4(), &main, Some(Uuid::new_v4()), "row-0")
        .await
        .unwrap();
    let (id, ask_id) = (helper.id, ask.id);
    let starts = |c: &Conversation| c.child.as_ref().unwrap().starts;
    let state = |c: &Conversation| c.child.as_ref().unwrap().state;
    let brief = |n: &str| notice(id, NoticeKind::Handed, &format!("brief:{n}"));
    let told = told_main(main.id);
    assert_eq!(starts(&helper), 0);
    store.pause(id, PauseWhy::Stop, None).await.unwrap();
    let started = store
        .start_helper(id, 0, ask_id, &[brief("1")])
        .await
        .unwrap()
        .unwrap();
    assert_eq!((starts(&started), state(&started)), (1, ChannelState::Open));
    assert!(started.pause.is_none(), "its stop lifted with its start");
    assert_eq!(held_by(store, ask_id).await, Some(id), "handed its request");
    assert_eq!(held_by(store, step.id).await, Some(id), "and its steps");
    for (seen, why) in [
        (0, "started once from what was read"),
        (1, "never started again while at work on its request"),
    ] {
        assert!(
            store
                .start_helper(id, seen, ask_id, &[brief("again")])
                .await
                .unwrap()
                .is_none(),
            "{why}"
        );
    }
    assert!(store.noticed(id, "brief:again").await.unwrap().is_none());
    let words = notice(id, NoticeKind::Person, "dm:m1");
    for (new, why) in [(true, "given it at work"), (false, "and once")] {
        assert_eq!(store.record_open(&words).await.unwrap(), Some(new), "{why}");
    }
    store
        .record(&notice(id, NoticeKind::Handed, "main:t1"))
        .await
        .unwrap()
        .unwrap();
    let watched = watch(id, Utc::now() + minutes(10));
    store.open_watch(&watched, 2).await.unwrap();
    store
        .end_watch(
            watched.id,
            "merged",
            true,
            &notice(id, NoticeKind::WatchEnd, "watch_end:w"),
        )
        .await
        .unwrap()
        .unwrap();
    assert!(store.hand(moved.id, elsewhere.id).await.unwrap());

    let (ended, said) = store
        .end_helper(id, 1, "ended", &[], claims_lapsed(), &told)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(state(&ended), ChannelState::Archived);
    assert!(said, "main told the person's words it left");
    for (left, carried) in [("dm:m1", true), ("main:t1", true), ("brief:1", false)] {
        assert_eq!(
            store
                .noticed(main.id, &format!("wrote:{left}"))
                .await
                .unwrap()
                .is_some(),
            carried,
            "{left} told main as its end words it"
        );
    }
    assert_eq!(
        held_by(store, ask_id).await,
        None,
        "its request main's again"
    );
    assert_eq!(held_by(store, step.id).await, None, "and its steps");
    assert_eq!(
        held_by(store, moved.id).await,
        Some(elsewhere.id),
        "a step handed elsewhere stays there"
    );
    assert_eq!(
        store
            .noticed(main.id, "wrote:watch_end:w")
            .await
            .unwrap()
            .and_then(|n| n.ended_well),
        Some(true),
        "a watch's end told main as well as it ended"
    );
    for (family, dedupe, heard, why) in [
        (main.id, "dm:m1", Some(id), "its ended helper heard them"),
        (main.id, "wrote:dm:m1", None, "main is none beside itself"),
        (
            Uuid::new_v4(),
            "dm:m1",
            None,
            "another family heard nothing",
        ),
    ] {
        assert_eq!(
            store.noticed_beside(family, dedupe).await.unwrap(),
            heard,
            "{why}"
        );
    }
    let late = notice(id, NoticeKind::Person, "dm:late");
    assert_eq!(store.record_open(&late).await.unwrap(), None);
    assert!(
        store.noticed(id, "dm:late").await.unwrap().is_none(),
        "an ended helper is given nothing"
    );
    assert!(store.pending(id, 10).await.unwrap().is_empty());
    let (_, again) = store
        .end_helper(id, 1, "ended", &[], claims_lapsed(), &told)
        .await
        .unwrap()
        .unwrap();
    assert!(!again, "ended again, main told nothing twice");

    let left_be = |why: &'static str| async move {
        let now = store.conversation(id).await.unwrap().unwrap();
        assert_eq!(state(&now), ChannelState::Open, "{why}");
        assert_eq!(held_by(store, ask_id).await, Some(id), "{why}");
        assert_eq!(store.pending(id, 10).await.unwrap().len(), 1, "{why}");
        now
    };
    store
        .start_helper(id, 1, ask_id, &[brief("2")])
        .await
        .unwrap()
        .unwrap();
    assert!(
        store
            .end_helper(id, 1, "ended", &[], claims_lapsed(), &told)
            .await
            .unwrap()
            .is_none(),
        "an end read while it had ended"
    );
    let open = left_be("started again after an end read while it had ended").await;
    store.hand_back(id, "answered").await.unwrap();
    store
        .start_helper(id, starts(&open), ask_id, &[brief("3")])
        .await
        .unwrap()
        .unwrap();
    assert!(
        store
            .end_helper(id, starts(&open), "ended", &[], claims_lapsed(), &told)
            .await
            .unwrap()
            .is_none(),
        "an end read while it was open"
    );
    let now = left_be("started again after an end read while it was open").await;
    assert!(
        store
            .start_helper(id, starts(&now), Uuid::new_v4(), &[brief("4")])
            .await
            .is_err(),
        "no request to hand it"
    );
    assert_eq!(
        starts(&store.conversation(id).await.unwrap().unwrap()),
        starts(&now),
        "left as it was"
    );

    let channel = store
        .ensure_child(Uuid::new_v4(), &main, Some(Uuid::new_v4()), "row-2")
        .await
        .unwrap();
    assert!(store
        .start_helper(channel.id, 0, ask_id, &[brief("5")])
        .await
        .unwrap()
        .is_none());
    assert!(store
        .end_helper(channel.id, 0, "ended", &[], claims_lapsed(), &told)
        .await
        .unwrap()
        .is_none());
    assert_eq!(
        state(&store.conversation(channel.id).await.unwrap().unwrap()),
        ChannelState::Open,
        "a channel is no helper"
    );

    let other = store
        .add_item(&item(main.id, "Check the indexes", 1))
        .await
        .unwrap();
    let closed = store
        .ensure_helper(Uuid::new_v4(), &main, other.id, "row-3")
        .await
        .unwrap();
    store
        .set_channel_state(closed.id, ChannelState::Done)
        .await
        .unwrap();
    store
        .archive_due(store.now().await.unwrap() + chrono::Duration::days(1))
        .await
        .unwrap();
    assert_eq!(
        state(&store.conversation(closed.id).await.unwrap().unwrap()),
        ChannelState::Done,
        "a helper an older build closed is left for main to end"
    );
}

/// The turn of a helper that was stopped pauses it as it stood then: one
/// ended or started again since is left as it is, the person's own Stop of
/// it too.
async fn stops_a_helper_as_started(store: &dyn BossStore) {
    let main = conversation(store, &unique("kingsley"), "main").await;
    let ask = store
        .add_item(&item(main.id, "Audit the migrations", 0))
        .await
        .unwrap();
    let helper = store
        .ensure_helper(Uuid::new_v4(), &main, ask.id, "row-1")
        .await
        .unwrap();
    let id = helper.id;
    let starts = async |seen: i64| {
        let brief = notice(id, NoticeKind::Handed, &format!("brief:{seen}"));
        let started = store
            .start_helper(id, seen, ask.id, std::slice::from_ref(&brief))
            .await;
        assert!(started.unwrap().is_some());
    };
    let paused = async || {
        let now = store.conversation(id).await.unwrap().unwrap();
        now.pause.map(|p| p.why)
    };
    starts(0).await;
    assert!(store.stop_helper(id, 1).await.unwrap());
    assert_eq!(paused().await, Some(PauseWhy::Stop));

    let told = told_main(main.id);
    let ended = store
        .end_helper(id, 1, "ended", &[], claims_lapsed(), &told)
        .await
        .unwrap();
    assert!(ended.is_some());
    store.resume(id, &[PauseWhy::Stop]).await.unwrap();
    assert!(!store.stop_helper(id, 1).await.unwrap(), "it has ended");
    assert_eq!(paused().await, None);

    starts(1).await;
    assert!(!store.stop_helper(id, 1).await.unwrap(), "started again");
    assert_eq!(paused().await, None);
    store.pause(id, PauseWhy::Stop, None).await.unwrap();
    assert!(!store.stop_helper(id, 1).await.unwrap());
    assert_eq!(paused().await, Some(PauseWhy::Stop), "the person's own");
    assert!(!store.stop_helper(main.id, 0).await.unwrap(), "no helper");
}

/// The person's words recorded for one helper are given no other of its
/// family, nor start one that never started, which is put by for no ask.
async fn words_heard_beside_reach_no_other_helper(store: &dyn BossStore) {
    let main = conversation(store, &unique("kingsley"), "main").await;
    let theirs = store
        .add_item(&item(main.id, "Audit the migrations", 0))
        .await
        .unwrap();
    let helper = store
        .ensure_helper(Uuid::new_v4(), &main, theirs.id, "row-1")
        .await
        .unwrap();
    store
        .start_helper(helper.id, 0, theirs.id, &[])
        .await
        .unwrap()
        .unwrap();
    let words = |to| notice(to, NoticeKind::Person, "thread:row-2:m3");
    assert_eq!(
        store.record_open(&words(helper.id)).await.unwrap(),
        Some(true)
    );

    let reply = store
        .add_item(&item(main.id, "Use the staging data", 1))
        .await
        .unwrap();
    let other = store
        .ensure_helper(Uuid::new_v4(), &main, reply.id, "row-2")
        .await
        .unwrap();
    assert_eq!(
        store.record_open(&words(other.id)).await.unwrap(),
        None,
        "given no other helper"
    );
    assert!(
        store
            .start_helper(other.id, 0, reply.id, &[words(other.id)])
            .await
            .unwrap()
            .is_none(),
        "nor start one"
    );
    let put_by = store.conversation(other.id).await.unwrap().unwrap();
    let child = put_by.child.unwrap();
    assert_eq!((child.state, child.item), (ChannelState::Archived, None));
    assert!(store
        .noticed(other.id, "thread:row-2:m3")
        .await
        .unwrap()
        .is_none());
    assert!(
        store.forget_unheld(reply.id).await.unwrap(),
        "the ask it was for is forgotten while nothing holds it"
    );
}

async fn helper_starts_and_ends_racing(store: &dyn BossStore) {
    let main = conversation(store, &unique("kingsley"), "main").await;
    let ask = store
        .add_item(&item(main.id, "Audit the migrations", 0))
        .await
        .unwrap();
    let helper = store
        .ensure_helper(Uuid::new_v4(), &main, ask.id, "row-1")
        .await
        .unwrap();
    let id = helper.id;
    let brief = notice(id, NoticeKind::Handed, "brief:1");
    let (one, two) = tokio::join!(
        store.start_helper(id, 0, ask.id, std::slice::from_ref(&brief)),
        store.start_helper(id, 0, ask.id, std::slice::from_ref(&brief))
    );
    let started = [one.unwrap(), two.unwrap()];
    assert_eq!(started.iter().flatten().count(), 1, "started once");
    let now = store.conversation(id).await.unwrap().unwrap();
    assert_eq!(now.child.as_ref().unwrap().starts, 1);

    let told = told_main(main.id);
    for n in 0..8 {
        let words = notice(id, NoticeKind::Person, &format!("dm:m{n}"));
        let (recorded, ended) = tokio::join!(
            store.record(&words),
            store.end_helper(id, 1, "ended", &[], claims_lapsed(), &told)
        );
        recorded.unwrap().unwrap();
        assert!(ended.unwrap().is_some());
        store
            .end_helper(id, 1, "ended", &[], claims_lapsed(), &told)
            .await
            .unwrap();
        assert!(
            store
                .noticed(main.id, &format!("wrote:dm:m{n}"))
                .await
                .unwrap()
                .is_some(),
            "the person's words {n}, written as it ended, are main's"
        );
    }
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

    contract!(
        conversations,
        inbox,
        asks,
        watches,
        work,
        replies,
        carries,
        regives,
        transcripts,
        people,
        tally,
        running_sessions,
        stops,
        stops_unless_said_since,
        slack_threads,
        slack_line,
        update_settings,
        heard,
        phones_in,
        taken_back,
        holds,
        roundups,
        owing_roundups,
        children,
        families,
        retirements,
        unanswered_questions_go_to_main,
        stopped_channels_work_waits_on_the_person,
        a_claimed_question_waits_for_its_claim_to_lapse,
        open_cap,
        archiving,
        charges,
        digests,
        work_added_for_an_ended_helper_is_mains,
        words_an_ended_helper_left_are_asks_of_mains,
        a_session_stays_where_open_work_it_holds_is,
        watch_children,
        watch_lanes,
        helper_children,
        helper_threads,
        unheld_items_forgotten,
        helper_starts_and_ends,
        stops_a_helper_as_started,
        helper_starts_and_ends_racing,
        words_heard_beside_reach_no_other_helper,
        work_names,
        asks_checked,
        rewaits
    );

    #[tokio::test]
    async fn owed() {
        let store = MemoryBossStore::default();
        super::owed(&store, |c| {
            store.owe(c, "updates:v1");
            async {}
        })
        .await;
    }
}

#[cfg(feature = "postgres")]
mod postgres {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    use workforce_common::settings::WorkforceConfig;
    use workforce_postgres::{PostgresConfig, PostgresPool};

    use super::super::postgres::{record_in, PostgresBossStore};
    use super::*;

    /// Runs `test` on a fresh database, with the install's config naming it.
    async fn on_database<F, Fut>(test: F)
    where
        F: FnOnce(PostgresPool, WorkforceConfig) -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        let ran = Arc::new(AtomicBool::new(false));
        let reached = Arc::clone(&ran);
        let seen: Arc<parking_lot::Mutex<Option<PostgresConfig>>> = Arc::default();
        let keep = Arc::clone(&seen);
        workforce_postgres::test_support::with_test_pool(
            move |config| {
                *keep.lock() = Some(config.clone());
                PostgresBossStore::build_pool(config)
            },
            |pool| async move {
                let mut config = WorkforceConfig::default();
                config.postgres = seen.lock().clone();
                test(pool, config).await;
                reached.store(true, Ordering::SeqCst);
            },
        )
        .await;
        assert!(
            ran.load(Ordering::SeqCst) || std::env::var("WORKFORCE_SKIP_POSTGRES_TESTS").is_ok(),
            "the Postgres test body ran"
        );
    }

    /// Runs `test` on two stores over one fresh database, as two replicas
    /// hold them.
    async fn on_postgres<F, Fut>(test: F)
    where
        F: FnOnce(
            Arc<PostgresBossStore>,
            Arc<PostgresBossStore>,
            PostgresPool,
            WorkforceConfig,
        ) -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        on_database(|pool, config| async move {
            let a = PostgresBossStore::with_pool(pool.clone())
                .await
                .expect("store");
            let b = PostgresBossStore::with_pool(pool.clone())
                .await
                .expect("the migration is idempotent");
            test(Arc::new(a), Arc::new(b), pool, config).await;
        })
        .await;
    }

    macro_rules! contract {
        ($($name:ident),+) => {$(
            #[tokio::test(flavor = "multi_thread")]
            async fn $name() {
                on_postgres(|store, _, _, _| async move { super::$name(&*store).await }).await;
            }
        )+};
    }

    /// Two replicas asked the same ask at Act fully at once check it once.
    #[tokio::test(flavor = "multi_thread")]
    async fn replicas_asked_at_once_check_an_ask_once() {
        on_postgres(|a, b, _, _| async move {
            let hour = Duration::from_secs(60 * 60);
            for _ in 0..20 {
                let matter = unique("matter");
                let (one, two) =
                    tokio::join!(a.check_ask(&matter, hour), b.check_ask(&matter, hour));
                assert!(one.unwrap() ^ two.unwrap(), "one of them checks it");
            }
        })
        .await;
    }

    /// Two replicas taking at once the person's reply sent again, once the
    /// helper on another thread it was given to ended, start no helper for
    /// it, nor leave an ask of it on main's list (DW-1231 §3.1).
    #[tokio::test(flavor = "multi_thread")]
    async fn replicas_racing_a_reply_sent_again_start_no_helper_for_it() {
        use workforce_common::channels::desk::dm_thread_channel;
        use workforce_common::session::{InMemorySessionStore, SessionMessage, SessionStore};

        use crate::boss::work::{asks, blank};
        use crate::boss::{helpers, person, Bosses};

        on_postgres(|a, b, _, _| async move {
            let sessions = InMemorySessionStore::new();
            let main = conversation(&*a, &unique("person"), "main").await;
            let replicas = [
                Bosses::local(a.clone() as Arc<dyn BossStore>),
                Bosses::local(b.clone() as Arc<dyn BossStore>),
            ];
            let asked = |id: &str, title: &str| {
                let (dedupe, now) = (format!("dm:{id}"), Utc::now());
                WorkItem {
                    kind: ItemKind::Ask,
                    title: title.into(),
                    source: Some(format!("asked:{dedupe}")),
                    ..blank(asks::ask_id(main.id, &dedupe), main.id, now, now)
                }
            };
            let first = a
                .add_item(&asked("m1", "Why is the export slow?"))
                .await
                .unwrap();
            let second = a.add_item(&asked("m2", "And the import?")).await.unwrap();
            let (helper, _) = helpers::start(
                &replicas[0],
                &sessions,
                &main,
                &first,
                "",
                None,
                chrono_tz::UTC,
            )
            .await
            .unwrap();
            assert!(helpers::tell(
                &replicas[0],
                &main,
                &helper,
                "Take this too.",
                Some(&second)
            )
            .await
            .unwrap());

            let parent = person::row_id(main.id, "m2");
            let thread: Uuid = sessions
                .get_or_create(
                    &dm_thread_channel(&parent),
                    &main.key.person,
                    &main.key.agent,
                )
                .unwrap()
                .id
                .parse()
                .unwrap();
            let text = "Use the staging data.";
            let heard = NewNotice {
                conversation: thread,
                kind: NoticeKind::Person,
                source: "desk".into(),
                about: None,
                dedupe: format!("thread:{parent}:m3"),
                text: text.into(),
                at: Utc::now(),
                digest: None,
            };
            let shown = SessionMessage::user(text, Some("m3"), None, None);
            let on_row = |replica: usize| {
                helpers::on_row(
                    &replicas[replica],
                    &sessions,
                    &main,
                    (thread, &parent),
                    (&heard, &shown),
                    chrono_tz::UTC,
                )
            };
            let (given, _) = on_row(0).await.unwrap().unwrap();
            assert_eq!(
                given.id, helper.id,
                "the helper holding its ask is given it"
            );
            assert!(helpers::ended(&replicas[1], &helper).await.unwrap());

            let (one, two) = tokio::join!(on_row(0), on_row(1));
            let heard_by = [one, two].map(|r| r.unwrap().map(|(c, _)| c.id));
            assert_eq!(heard_by, [Some(helper.id); 2], "where it was heard");
            let started: Vec<Conversation> = a
                .children(main.id, true)
                .await
                .unwrap()
                .into_iter()
                .filter(helpers::is_helper)
                .collect();
            assert_eq!(started.len(), 1, "no helper started for it: {started:?}");
            assert_eq!(
                a.item(asks::ask_id(thread, &heard.dedupe)).await.unwrap(),
                None,
                "no ask of it is left on main's list"
            );
        })
        .await;
    }

    /// Two replicas taking the person's replies in a new thread at once,
    /// the same reply or two first ones, start one helper there, holding
    /// every ask made of them (DW-1231 §3.1).
    #[tokio::test(flavor = "multi_thread")]
    async fn replicas_racing_replies_in_a_thread_start_one_helper() {
        use workforce_common::channels::desk::dm_thread_channel;
        use workforce_common::session::{InMemorySessionStore, SessionMessage, SessionStore};

        use crate::boss::{helpers, Bosses};

        on_postgres(|a, b, _, _| async move {
            let sessions = InMemorySessionStore::new();
            let main = conversation(&*a, &unique("person"), "main").await;
            let replicas = [
                Bosses::local(a.clone() as Arc<dyn BossStore>),
                Bosses::local(b.clone() as Arc<dyn BossStore>),
            ];
            let rounds = 6;
            for round in 0..rounds {
                let parent = format!("row-{round}");
                let thread: Uuid = sessions
                    .get_or_create(
                        &dm_thread_channel(&parent),
                        &main.key.person,
                        &main.key.agent,
                    )
                    .unwrap()
                    .id
                    .parse()
                    .unwrap();
                let said = |id: &str| {
                    let text = format!("Reply {id} on {parent}");
                    (
                        NewNotice {
                            conversation: thread,
                            kind: NoticeKind::Person,
                            source: "desk".into(),
                            about: None,
                            dedupe: format!("thread:{parent}:{id}"),
                            text: text.clone(),
                            at: Utc::now(),
                            digest: None,
                        },
                        SessionMessage::user(&text, Some(id), None, None),
                    )
                };
                let (x, y) = match round % 2 {
                    0 => (said("m1"), said("m1")),
                    _ => (said("m1"), said("m2")),
                };
                let (one, two) = tokio::join!(
                    helpers::on_row(
                        &replicas[0],
                        &sessions,
                        &main,
                        (thread, &parent),
                        (&x.0, &x.1),
                        chrono_tz::UTC,
                    ),
                    helpers::on_row(
                        &replicas[1],
                        &sessions,
                        &main,
                        (thread, &parent),
                        (&y.0, &y.1),
                        chrono_tz::UTC,
                    ),
                );
                let (one, two) = (one.unwrap().unwrap(), two.unwrap().unwrap());
                assert_eq!((one.0.id, two.0.id), (thread, thread), "{parent}");
                assert!(one.1 || two.1, "{parent}: one of them started it");
                assert!(
                    a.noticed(thread, &x.0.dedupe).await.unwrap().is_some()
                        || a.noticed(thread, &y.0.dedupe).await.unwrap().is_some(),
                    "{parent}: the helper was given a reply as it started"
                );
            }
            let started: Vec<Conversation> = a
                .children(main.id, true)
                .await
                .unwrap()
                .into_iter()
                .filter(helpers::is_helper)
                .collect();
            assert_eq!(started.len(), rounds, "one a thread: {started:?}");
            let loose: Vec<WorkItem> = a
                .items(main.id, true)
                .await
                .unwrap()
                .into_iter()
                .filter(|i| i.held_by.is_none())
                .collect();
            assert!(loose.is_empty(), "every ask made is held: {loose:?}");
        })
        .await;
    }

    contract!(
        conversations,
        inbox,
        asks,
        watches,
        work,
        replies,
        carries,
        regives,
        transcripts,
        people,
        tally,
        running_sessions,
        stops,
        stops_unless_said_since,
        slack_threads,
        slack_line,
        update_settings,
        heard,
        phones_in,
        taken_back,
        holds,
        roundups,
        owing_roundups,
        children,
        families,
        retirements,
        unanswered_questions_go_to_main,
        stopped_channels_work_waits_on_the_person,
        a_claimed_question_waits_for_its_claim_to_lapse,
        open_cap,
        archiving,
        charges,
        digests,
        work_added_for_an_ended_helper_is_mains,
        words_an_ended_helper_left_are_asks_of_mains,
        a_session_stays_where_open_work_it_holds_is,
        watch_children,
        watch_lanes,
        helper_children,
        helper_threads,
        unheld_items_forgotten,
        helper_starts_and_ends,
        stops_a_helper_as_started,
        helper_starts_and_ends_racing,
        words_heard_beside_reach_no_other_helper,
        work_names,
        asks_checked,
        rewaits
    );

    #[tokio::test(flavor = "multi_thread")]
    async fn two_replicas_claim_each_turn_once_and_make_one_watch() {
        on_postgres(|a, b, _, _| async move {
            let session = Uuid::new_v4();
            let now = Utc::now();
            let turns: Vec<NewDigest> = (0..6)
                .map(|n| kept_turn(session, now - minutes(n), "A turn."))
                .collect();
            for t in &turns {
                a.record_digest(t).await.unwrap();
            }
            let stale = Duration::from_secs(60);
            let (one, two) = tokio::join!(a.claim_digests(6, stale), b.claim_digests(6, stale));
            let ids: Vec<Uuid> = one
                .unwrap()
                .into_iter()
                .chain(two.unwrap())
                .map(|d| d.turn.id)
                .filter(|id| turns.iter().any(|t| t.id == *id))
                .collect();
            let once: HashSet<Uuid> = ids.iter().copied().collect();
            assert_eq!(ids.len(), 6, "every turn claimed");
            assert_eq!(once.len(), 6, "none twice");

            let main = conversation(&*a, &unique("kingsley"), "main").await;
            let (x, y) = tokio::join!(
                a.ensure_watch(Uuid::new_v4(), &main, "watch-row"),
                b.ensure_watch(Uuid::new_v4(), &main, "watch-row"),
            );
            assert_eq!(x.unwrap(), y.unwrap(), "one Watch");

            let ask = Uuid::new_v4();
            let (x, y) = tokio::join!(
                a.ensure_helper(Uuid::new_v4(), &main, ask, "row-1"),
                b.ensure_helper(Uuid::new_v4(), &main, ask, "row-1"),
            );
            assert_eq!(x.unwrap(), y.unwrap(), "one helper an ask");
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn two_replicas_retire_a_family_once_and_tell_main_once() {
        on_postgres(|a, b, _, _| async move {
            let main = conversation(&*a, &unique("person"), "main").await;
            let mut held = Vec::new();
            for n in 0..4 {
                let work = a
                    .add_item(&item(main.id, &format!("Work {n}"), n))
                    .await
                    .unwrap();
                let channel = a
                    .ensure_child(Uuid::new_v4(), &main, Some(work.id), &format!("row-{n}"))
                    .await
                    .unwrap();
                assert!(a.hand(work.id, channel.id).await.unwrap());
                held.push(channel.id);
            }
            let back = came_back(main.id);
            let (x, y) = tokio::join!(
                a.retire(
                    main.id,
                    "retired",
                    &[],
                    claims_lapsed(),
                    &retire_told_main,
                    &back
                ),
                b.retire(
                    main.id,
                    "retired",
                    &[],
                    claims_lapsed(),
                    &retire_told_main,
                    &back
                ),
            );
            let mut ids: Vec<Uuid> = x
                .unwrap()
                .into_iter()
                .chain(y.unwrap())
                .map(|c| c.id)
                .collect();
            ids.sort();
            held.sort();
            assert_eq!(ids, held, "each retired by one replica, once");
            assert_eq!(
                a.noticed(main.id, "came-back")
                    .await
                    .unwrap()
                    .unwrap()
                    .notice
                    .text,
                "Work 0, Work 1, Work 2, Work 3",
                "main told once of all that came back"
            );
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn two_replicas_make_one_child_and_charge_one_conversation() {
        on_postgres(|a, b, _, _| async move {
            let main = conversation(&*a, &unique("kingsley"), "main").await;
            let work = Some(Uuid::new_v4());
            let (one, two) = tokio::join!(
                a.ensure_child(Uuid::new_v4(), &main, work, "row-1"),
                b.ensure_child(Uuid::new_v4(), &main, work, "row-2"),
            );
            assert_eq!(one.unwrap(), two.unwrap(), "one channel");
            let (x, y) = (
                a.ensure_child(Uuid::new_v4(), &main, None, "row-3")
                    .await
                    .unwrap(),
                a.ensure_child(Uuid::new_v4(), &main, None, "row-4")
                    .await
                    .unwrap(),
            );
            let (one, two) = tokio::join!(
                a.charge("session-1", x.id, main.id),
                b.charge("session-1", y.id, main.id),
            );
            let (one, two) = (one.unwrap(), two.unwrap());
            assert_eq!(one, two, "one conversation acts on a session");
            assert!([x.id, y.id].contains(&one.conversation));
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_helper_ending_as_its_request_is_taken_never_deadlocks_nor_takes_it_back() {
        on_postgres(|a, b, _, _| async move {
            let main = conversation(&*a, &unique("kingsley"), "main").await;
            let ask = a
                .add_item(&WorkItem {
                    id: sorted(0xff),
                    ..item(main.id, "Audit the migrations", 0)
                })
                .await
                .unwrap();
            let mut steps = Vec::new();
            for n in 0..6 {
                let step = WorkItem {
                    id: sorted(0),
                    parent: Some(ask.id),
                    ..item(main.id, &format!("Step {n}"), n)
                };
                steps.push(a.add_item(&step).await.unwrap().id);
            }
            let helper = a
                .ensure_helper(Uuid::new_v4(), &main, ask.id, "row-1")
                .await
                .unwrap();
            let channel = a
                .ensure_child(Uuid::new_v4(), &main, Some(Uuid::new_v4()), "row-2")
                .await
                .unwrap();
            let told = told_main(main.id);
            for n in 0..40 {
                let brief = notice(helper.id, NoticeKind::Handed, &format!("brief:{n}"));
                a.start_helper(helper.id, n, ask.id, std::slice::from_ref(&brief))
                    .await
                    .unwrap()
                    .unwrap();
                let elsewhere = (n % 2 == 1).then_some(channel.id);
                let (ended, taken) = tokio::join!(
                    a.end_helper(helper.id, n + 1, "ended", &[], claims_lapsed(), &told),
                    async {
                        match elsewhere {
                            Some(to) => b.hand(ask.id, to).await,
                            None => b.hand_from(ask.id, Some(helper.id), main.id).await,
                        }
                    }
                );
                assert!(ended.unwrap().is_some(), "ended, round {n}");
                assert!(
                    taken.unwrap() || elsewhere.is_none(),
                    "the channel took it, round {n}"
                );
                for id in std::iter::once(ask.id).chain(steps.iter().copied()) {
                    assert_eq!(held_by(&*a, id).await, elsewhere, "round {n}");
                }
                a.hand(ask.id, main.id).await.unwrap();
            }
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn work_handed_to_a_helper_as_it_ends_is_never_left_with_it() {
        on_postgres(|a, b, _, _| async move {
            let main = conversation(&*a, &unique("kingsley"), "main").await;
            let ask = a
                .add_item(&item(main.id, "Audit the migrations", 0))
                .await
                .unwrap();
            let helper = a
                .ensure_helper(Uuid::new_v4(), &main, ask.id, "row-1")
                .await
                .unwrap();
            let told = told_main(main.id);
            for n in 0..40 {
                let brief = notice(helper.id, NoticeKind::Handed, &format!("brief:{n}"));
                a.start_helper(helper.id, n, ask.id, std::slice::from_ref(&brief))
                    .await
                    .unwrap()
                    .unwrap();
                let more = a
                    .add_item(&item(main.id, &format!("Count the rows {n}"), 0))
                    .await
                    .unwrap();
                let (ended, handed) = tokio::join!(
                    a.end_helper(helper.id, n + 1, "ended", &[], claims_lapsed(), &told),
                    b.hand(more.id, helper.id)
                );
                assert!(ended.unwrap().is_some(), "ended, round {n}");
                handed.unwrap();
                for id in [ask.id, more.id] {
                    assert_eq!(held_by(&*a, id).await, None, "round {n}");
                }
            }
        })
        .await;
    }

    /// Work added to a helper once its end has read what it holds, and
    /// before that end is kept, waits for it, and is main's.
    #[tokio::test(flavor = "multi_thread")]
    async fn work_added_to_a_helper_as_it_ends_is_never_left_with_it() {
        on_postgres(|a, b, pool, _| async move {
            let main = conversation(&*a, &unique("person"), "main").await;
            let (helper, ask) = started_helper(&*a, &main).await;
            let step = WorkItem {
                held_by: Some(helper.id),
                ..item(main.id, "Count the rows", 1)
            };

            // Its end has read what it holds and waits to hand back the ask.
            let mut client = pool.get().await.unwrap();
            let tx = client.transaction().await.unwrap();
            let lock = "SELECT 1 FROM boss.work_items WHERE id = $1 FOR UPDATE";
            tx.execute(lock, &[&ask.id]).await.unwrap();
            let (store, id, told) = (Arc::clone(&a), helper.id, told_main(main.id));
            let ending = tokio::spawn(async move {
                store
                    .end_helper(id, 1, "ended", &[], claims_lapsed(), &told)
                    .await
            });
            waits_on_a_lock(&pool, 1, || false).await;
            let (store, its) = (Arc::clone(&b), step.clone());
            let adding = tokio::spawn(async move { store.add_item(&its).await });
            waits_on_a_lock(&pool, 2, || adding.is_finished()).await;
            tx.commit().await.unwrap();

            assert!(ending.await.unwrap().unwrap().is_some());
            adding.await.unwrap().unwrap();
            for id in [ask.id, step.id] {
                assert_eq!(held_by(&*a, id).await, None);
            }
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_question_asked_of_a_helper_as_it_ends_reaches_main() {
        on_postgres(|a, b, _, _| async move {
            let main = conversation(&*a, &unique("person"), "main").await;
            let ask = a
                .add_item(&item(main.id, "Audit the migrations", 0))
                .await
                .unwrap();
            let helper = a
                .ensure_helper(Uuid::new_v4(), &main, ask.id, "row-1")
                .await
                .unwrap();
            let told = |n: &Notice| {
                (n.notice.kind == NoticeKind::Asked && n.waited_at.is_none()).then(|| NewNotice {
                    conversation: main.id,
                    ..n.notice.clone()
                })
            };
            for n in 0..40 {
                let brief = notice(helper.id, NoticeKind::Handed, &format!("brief:{n}"));
                a.start_helper(helper.id, n, ask.id, std::slice::from_ref(&brief))
                    .await
                    .unwrap()
                    .unwrap();
                let asked = notice(helper.id, NoticeKind::Asked, &format!("asked:{n}"));
                let (ended, recorded) = tokio::join!(
                    a.end_helper(helper.id, n + 1, "ended", &[], claims_lapsed(), &told),
                    b.record(&asked)
                );
                assert!(ended.unwrap().is_some(), "ended, round {n}");
                recorded.unwrap().unwrap();
                a.end_helper(helper.id, n + 1, "ended", &[], claims_lapsed(), &told)
                    .await
                    .unwrap()
                    .unwrap();
                assert!(
                    a.noticed(main.id, &asked.dedupe).await.unwrap().is_some(),
                    "main asked it, round {n}"
                );
                assert_eq!(
                    a.open_asks(helper.id, 10).await.unwrap(),
                    Vec::new(),
                    "round {n}"
                );
            }
        })
        .await;
    }

    /// Waits until `n` statements wait on a lock of the database `on` is
    /// on, or `done` says there is nothing more to wait for.
    async fn waits_on_a_lock(on: &PostgresPool, n: i64, done: impl Fn() -> bool) {
        let watching = on.get().await.unwrap();
        for _ in 0..1000 {
            let waiting: i64 = watching
                .query_one(
                    "SELECT count(*) FROM pg_stat_activity \
                     WHERE datname = current_database() AND wait_event_type = 'Lock'",
                    &[],
                )
                .await
                .unwrap()
                .get(0);
            if waiting >= n || done() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("{n} never waited on a lock");
    }

    /// Replies on several requests lock them by id, however they lie in the
    /// table: one that waits for the first holds none after it, so another
    /// can't wait on it in turn.
    #[tokio::test(flavor = "multi_thread")]
    async fn replies_on_several_requests_lock_them_in_one_order() {
        on_postgres(|a, _, pool, _| async move {
            let main = conversation(&*a, &unique("person"), "main").await;
            for unreplied in [false, true] {
                // The later one by id lies first in the table.
                let mut ids = Vec::new();
                for first in [0xff, 0] {
                    let ask = WorkItem {
                        id: sorted(first),
                        ..item(main.id, "Audit the migrations", 0)
                    };
                    ids.push(a.add_item(&ask).await.unwrap().id);
                }
                let [later, earlier] = ids[..] else {
                    panic!("two requests")
                };
                let mut client = pool.get().await.unwrap();
                let tx = client.transaction().await.unwrap();
                let lock = "SELECT 1 FROM boss.work_items WHERE id = $1 FOR UPDATE";
                tx.execute(lock, &[&earlier]).await.unwrap();
                let (store, both) = (Arc::clone(&a), [later, earlier]);
                let replying = tokio::spawn(async move {
                    match unreplied {
                        false => store.replied(&both, Utc::now()).await,
                        true => store.unreplied(&both).await,
                    }
                });
                waits_on_a_lock(&pool, 1, || false).await;
                let free = tx.execute(&format!("{lock} NOWAIT"), &[&later]).await;
                assert!(free.is_ok(), "the later one is locked first: {free:?}");
                tx.commit().await.unwrap();
                replying.await.unwrap().unwrap();
                for id in [later, earlier] {
                    let kept = a.item(id).await.unwrap().unwrap();
                    assert_eq!(kept.replied_at.is_none(), unreplied);
                }
            }
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn hands_of_nested_work_at_once_never_deadlock() {
        on_postgres(|a, b, _, _| async move {
            let main = conversation(&*a, &unique("kingsley"), "main").await;
            let goal = a
                .add_item(&WorkItem {
                    id: sorted(0xff),
                    ..item(main.id, "Billing export", 0)
                })
                .await
                .unwrap();
            let task = a
                .add_item(&WorkItem {
                    id: sorted(0x80),
                    parent: Some(goal.id),
                    ..item(main.id, "Semicolons for DE", 0)
                })
                .await
                .unwrap();
            let mut steps = Vec::new();
            for n in 0..6 {
                let step = WorkItem {
                    id: sorted(0),
                    parent: Some(task.id),
                    holder: Holder::Session(Uuid::new_v4()),
                    ..item(main.id, &format!("Step {n}"), n)
                };
                steps.push(a.add_item(&step).await.unwrap().id);
            }
            let mut channels = Vec::new();
            for row in ["row-1", "row-2"] {
                let channel = a
                    .ensure_child(Uuid::new_v4(), &main, Some(Uuid::new_v4()), row)
                    .await
                    .unwrap();
                channels.push(channel.id);
            }
            for n in 0..40 {
                let (to_goal, to_task) = (channels[n % 2], channels[1 - n % 2]);
                let (whole, part) =
                    tokio::join!(a.hand(goal.id, to_goal), b.hand(task.id, to_task));
                assert!(whole.unwrap() && part.unwrap(), "both handed, round {n}");
                let holder = held_by(&*a, task.id).await;
                for id in &steps {
                    assert_eq!(held_by(&*a, *id).await, holder, "round {n}");
                }
                a.hand(goal.id, main.id).await.unwrap();
            }
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_live_turn_on_a_helpers_inbox_as_it_ends_never_deadlocks() {
        on_postgres(|a, b, _, _| async move {
            let main = conversation(&*a, &unique("kingsley"), "main").await;
            let ask = a
                .add_item(&item(main.id, "Audit the migrations", 0))
                .await
                .unwrap();
            let helper = a
                .ensure_helper(Uuid::new_v4(), &main, ask.id, "row-1")
                .await
                .unwrap();
            let id = helper.id;
            let told = told_main(main.id);
            for n in 0..ROUNDS {
                let brief = notice(id, NoticeKind::Handed, &format!("brief:{n}"));
                let starts = i64::try_from(n).unwrap();
                a.start_helper(id, starts, ask.id, std::slice::from_ref(&brief))
                    .await
                    .unwrap()
                    .unwrap();
                let mut left = Vec::new();
                for m in 0..8 {
                    let kind = [NoticeKind::Person, NoticeKind::TurnEnd][m % 2];
                    let words = notice(id, kind, &format!("left:{n}:{m}"));
                    let seq = a.record(&words).await.unwrap().unwrap();
                    left.push((seq, words.dedupe));
                }
                let seqs: Vec<i64> = left.iter().map(|(seq, _)| *seq).collect();
                for seq in seqs.iter().rev() {
                    a.give(id, &[*seq], "scrambled").await.unwrap();
                    a.release(id, Some("scrambled")).await.unwrap();
                }

                let turn = format!("turn-{n}");
                let (ended, ran) = tokio::join!(
                    a.end_helper(id, starts + 1, "ended", &[], claims_lapsed(), &told),
                    async {
                        b.give(id, &seqs, &turn).await?;
                        match n % 4 {
                            0 => b.settle(id, &turn).await,
                            1 => b.release(id, Some(turn.as_str())).await,
                            2 => b.withdraw(id, &turn).await,
                            _ => {
                                b.settle(id, &turn).await?;
                                b.regive(id, &turn, &format!("{turn}:again")).await
                            }
                        }
                    }
                );
                assert!(ended.unwrap().is_some(), "ended, round {n}");
                ran.unwrap();
                a.end_helper(id, starts + 1, "ended", &[], claims_lapsed(), &told)
                    .await
                    .unwrap();
                for (_, dedupe) in &left {
                    let notice = a.noticed(id, dedupe).await.unwrap().unwrap();
                    assert_eq!(notice.state, NoticeState::Done, "{dedupe}");
                    let to_main = a
                        .noticed(main.id, &format!("wrote:{dedupe}"))
                        .await
                        .unwrap();
                    assert_eq!(
                        to_main.is_some(),
                        notice.note.as_deref() == Some("ended"),
                        "{dedupe} is main's once the end left it done"
                    );
                }
            }
        })
        .await;
    }

    /// A hand to Watch that fails on the unique dedupe is handed again,
    /// once: the failure forced, the retry alone is what this shows.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_hand_to_watch_raced_by_watch_s_own_record_is_handed_again() {
        on_postgres(|store, _, pool, _| async move {
            let main = conversation(&*store, &unique("the-person"), "main").await;
            let watch = store
                .ensure_watch(Uuid::new_v4(), &main, "watch-row")
                .await
                .unwrap();
            store
                .record(&notice(main.id, NoticeKind::TurnEnd, "ended"))
                .await
                .unwrap();
            pool.get()
                .await
                .unwrap()
                .batch_execute(
                    "CREATE SEQUENCE boss.raced; \
                     CREATE FUNCTION boss.raced() RETURNS trigger LANGUAGE plpgsql AS $$ \
                     BEGIN \
                         IF nextval('boss.raced') = 1 THEN \
                             INSERT INTO boss.inbox (conversation, kind, source, about, dedupe, text, at) \
                             VALUES (NEW.conversation, NEW.kind, NEW.source, NEW.about, NEW.dedupe, NEW.text, NEW.at); \
                         END IF; \
                         RETURN NEW; \
                     END $$; \
                     CREATE TRIGGER raced BEFORE UPDATE ON boss.inbox FOR EACH ROW \
                     WHEN (OLD.conversation <> NEW.conversation) EXECUTE FUNCTION boss.raced();",
                )
                .await
                .unwrap();

            assert_eq!(store.hand_to_watch(main.id, watch.id).await.unwrap(), 1);
            let raced: i64 = pool
                .get()
                .await
                .unwrap()
                .query_one("SELECT last_value FROM boss.raced", &[])
                .await
                .unwrap()
                .get(0);
            assert_eq!(raced, 2, "raced once, then handed again");
            assert!(store.pending(main.id, 10).await.unwrap().is_empty());
            let handed = store.pending(watch.id, 10).await.unwrap();
            assert_eq!(handed.len(), 1, "{handed:?}");
            assert_eq!(handed[0].notice.dedupe, "ended");
        })
        .await;
    }

    /// Watch's own record of a notice, committed while main's is being
    /// handed to it, fails that hand on the unique dedupe: handed again, it
    /// settles, main's done and Watch's the one it hears.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_hand_to_watch_raced_by_a_committed_record_of_watch_s_settles() {
        on_postgres(|store, _, pool, _| async move {
            let main = conversation(&*store, &unique("the-person"), "main").await;
            let watch = store
                .ensure_watch(Uuid::new_v4(), &main, "watch-row")
                .await
                .unwrap();
            store
                .record(&notice(main.id, NoticeKind::TurnEnd, "ended"))
                .await
                .unwrap();
            // Its own connection, out of the pool: dropped, as when the test
            // fails, it closes, and the lock the hand waits on goes with it.
            let gate = deadpool_postgres::Object::take(pool.get().await.unwrap());
            gate.batch_execute(
                "CREATE SEQUENCE boss.raced; \
                 CREATE FUNCTION boss.raced() RETURNS trigger LANGUAGE plpgsql AS $$ \
                 BEGIN \
                     IF nextval('boss.raced') = 1 THEN \
                         PERFORM pg_advisory_lock(4242); \
                         PERFORM pg_advisory_unlock(4242); \
                     END IF; \
                     RETURN NEW; \
                 END $$; \
                 CREATE TRIGGER raced BEFORE UPDATE ON boss.inbox FOR EACH ROW \
                 WHEN (OLD.conversation <> NEW.conversation) EXECUTE FUNCTION boss.raced(); \
                 SELECT pg_advisory_lock(4242);",
            )
            .await
            .unwrap();

            let handing = tokio::spawn({
                let store = Arc::clone(&store);
                async move { store.hand_to_watch(main.id, watch.id).await }
            });
            let waiting = async {
                loop {
                    let waits: bool = gate
                        .query_one(
                            "SELECT EXISTS (SELECT 1 FROM pg_locks \
                             WHERE locktype = 'advisory' AND objid = 4242 AND NOT granted \
                             AND database = (SELECT oid FROM pg_database \
                                 WHERE datname = current_database()))",
                            &[],
                        )
                        .await
                        .unwrap()
                        .get(0);
                    if waits {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
            };
            tokio::time::timeout(std::time::Duration::from_secs(30), waiting)
                .await
                .expect("the hand reached the row it moves");
            store
                .record(&notice(watch.id, NoticeKind::TurnEnd, "ended"))
                .await
                .unwrap();
            gate.batch_execute("SELECT pg_advisory_unlock(4242)")
                .await
                .unwrap();

            let handed = tokio::time::timeout(std::time::Duration::from_secs(30), handing)
                .await
                .expect("the hand ends once let go")
                .unwrap()
                .unwrap();
            assert_eq!(handed, 0, "Watch had it");
            let raced: bool = gate
                .query_one("SELECT is_called FROM boss.raced", &[])
                .await
                .unwrap()
                .get(0);
            assert!(raced, "the hand reached the trigger");
            assert!(store.pending(main.id, 10).await.unwrap().is_empty());
            let heard = store.pending(watch.id, 10).await.unwrap();
            assert_eq!(heard.len(), 1, "{heard:?}");
            assert_eq!(heard[0].notice.dedupe, "ended");
        })
        .await;
    }

    /// Owes `conversation` `what` in `pool`'s store, as V011 owes those
    /// made before it.
    async fn owe(pool: &PostgresPool, conversation: Uuid, what: &str) {
        pool.get()
            .await
            .unwrap()
            .execute(
                "INSERT INTO boss.owed (conversation, what) VALUES ($1, $2)",
                &[&conversation, &what],
            )
            .await
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn owed() {
        on_postgres(|store, _, pool, _| async move {
            super::owed(&*store, |c| {
                let pool = pool.clone();
                async move { owe(&pool, c, "updates:v1").await }
            })
            .await;
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn two_replicas_say_what_is_owed_once() {
        on_postgres(|a, b, pool, _| async move {
            let person = unique("the-person");
            let mut ids = Vec::new();
            for round in 0..ROUNDS {
                let c = conversation(&*a, &person, &format!("group-{round}"))
                    .await
                    .id;
                owe(&pool, c, "updates:v1").await;
                ids.push(c);
            }
            let ids = Arc::new(ids);
            let paid = raced(&a, &b, move |store, round| {
                let c = ids[round];
                async move {
                    store
                        .pay(
                            "updates:v1",
                            &notice(c, NoticeKind::Preference, "updates:v1"),
                        )
                        .await
                        .unwrap()
                        .then_some(())
                }
            })
            .await;
            assert!(once_each(&paid), "said once each");
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn two_replicas_never_both_change_the_persons_settings_from_the_same_ones() {
        on_postgres(|a, b, _, _| async move {
            let person = unique("the-person");
            let mut ids = Vec::new();
            for round in 0..ROUNDS {
                ids.push(
                    conversation(&*a, &person, &format!("group-{round}"))
                        .await
                        .id,
                );
            }
            let ids = Arc::new(ids);
            let set = raced(&a, &b, move |store, round| {
                let c = ids[round];
                async move {
                    let mut settings = serde_json::Map::new();
                    settings.insert("roundup".into(), serde_json::json!("2h"));
                    store
                        .set_update_settings(c, None, &settings, SetBy::Chat)
                        .await
                        .unwrap()
                        .map(drop)
                }
            })
            .await;
            assert!(
                once_each(&set),
                "one of them, the other told it came second"
            );
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn two_replicas_never_both_give_a_slack_line() {
        on_postgres(|a, b, _, _| async move {
            let c = conversation(&*a, &unique("kingsley"), "main").await.id;
            let now = Utc::now();
            for round in 0..ROUNDS {
                let line = slack_wrote(c, &format!("m-{round:02}"), now + minutes(round as i64));
                a.put_line(&line).await.unwrap();
            }
            let mut given = Vec::new();
            for _ in 0..ROUNDS {
                let lease = Duration::from_secs(60);
                let (x, y) = tokio::join!(
                    a.take_line(c, Uuid::new_v4(), lease),
                    b.take_line(c, Uuid::new_v4(), lease),
                );
                let mut taken: Vec<SlackLine> =
                    [x.unwrap(), y.unwrap()].into_iter().flatten().collect();
                assert_eq!(taken.len(), 1, "one of them");
                let taken = taken.remove(0);
                assert!(b.drop_line(taken.id, taken.holder).await.unwrap());
                given.push(taken.line.key);
            }
            assert!(given.is_sorted(), "in order: {given:?}");
        })
        .await;
    }

    const ROUNDS: usize = 20;

    /// A new id that sorts by `first`.
    fn sorted(first: u8) -> Uuid {
        let mut id = *Uuid::new_v4().as_bytes();
        id[0] = first;
        Uuid::from_bytes(id)
    }

    /// Runs `once` on both replicas at the same time, `ROUNDS` times; what
    /// each round's two calls returned.
    async fn raced<T, F, Fut>(
        a: &Arc<PostgresBossStore>,
        b: &Arc<PostgresBossStore>,
        once: F,
    ) -> Vec<[T; 2]>
    where
        T: Send + 'static,
        F: Fn(Arc<PostgresBossStore>, usize) -> Fut,
        Fut: std::future::Future<Output = T> + Send + 'static,
    {
        let mut rounds = Vec::with_capacity(ROUNDS);
        for round in 0..ROUNDS {
            let (x, y) = tokio::join!(
                tokio::spawn(once(Arc::clone(a), round)),
                tokio::spawn(once(Arc::clone(b), round))
            );
            rounds.push([x.expect("replica a"), y.expect("replica b")]);
        }
        rounds
    }

    fn once_each<T>(rounds: &[[Option<T>; 2]]) -> bool {
        rounds
            .iter()
            .all(|[x, y]| usize::from(x.is_some()) + usize::from(y.is_some()) == 1)
    }

    /// Channels switched off and on again on two replicas at once: each
    /// channel's work comes back to main by one of them, and each channel's
    /// pause is lifted by one, which alone tells it so.
    #[tokio::test(flavor = "multi_thread")]
    async fn two_replicas_switch_each_channel_once() {
        on_postgres(|a, b, _, _| async move {
            let main = conversation(&*a, &unique("kingsley"), "main").await;
            let mut channels = Vec::with_capacity(ROUNDS);
            for round in 0..ROUNDS {
                let work = a
                    .add_item(&item(main.id, &format!("work {round}"), round as i32))
                    .await
                    .unwrap();
                let child = a
                    .ensure_child(
                        Uuid::new_v4(),
                        &main,
                        Some(work.id),
                        &format!("row-{round}"),
                    )
                    .await
                    .unwrap();
                assert!(a.hand(work.id, child.id).await.unwrap());
                a.pause(child.id, PauseWhy::Channels, None).await.unwrap();
                channels.push((work.id, child.id));
            }
            let channels = Arc::new(channels);
            let back = raced(&a, &b, {
                let channels = Arc::clone(&channels);
                move |store, round| {
                    let (work, child) = channels[round];
                    async move {
                        store
                            .hand_from(work, Some(child), main.id)
                            .await
                            .unwrap()
                            .then_some(())
                    }
                }
            })
            .await;
            assert!(once_each(&back), "each comes back to main once");
            let lifted = raced(&a, &b, {
                let channels = Arc::clone(&channels);
                move |store, round| {
                    let (_, child) = channels[round];
                    async move { store.resume(child, &[PauseWhy::Channels]).await.unwrap() }
                }
            })
            .await;
            assert!(once_each(&lifted), "each is told it is back once");
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn two_replicas_open_a_conversations_thread_once() {
        on_postgres(|a, b, _, _| async move {
            let person = unique("kingsley");
            let mut ids = Vec::with_capacity(ROUNDS);
            for round in 0..ROUNDS {
                ids.push(conversation(&*a, &person, &format!("g{round}")).await.id);
            }
            let ids = Arc::new(ids);
            let claims = raced(&a, &b, {
                let ids = Arc::clone(&ids);
                move |store, round| {
                    let id = ids[round];
                    async move {
                        let lapsed_before = store.now().await.unwrap() - minutes(1);
                        store
                            .claim_slack_thread(id, "T1", "D0KINGSLEY", lapsed_before)
                            .await
                            .unwrap()
                    }
                }
            })
            .await;
            assert!(once_each(&claims), "one replica opens each thread");
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn two_replicas_each_change_a_conversation_once() {
        on_postgres(|a, b, _, _| async move {
            let person = unique("kingsley");
            let ensured = raced(&a, &b, |store, round| {
                let key = BossKey::main("desk", format!("{person}-{round}"));
                async move { store.ensure(Uuid::new_v4(), &key).await.unwrap().id }
            })
            .await;
            assert!(
                ensured.iter().all(|[x, y]| x == y),
                "one conversation per key"
            );

            let ids: Vec<Uuid> = ensured.iter().map(|[id, _]| *id).collect();
            let ids = Arc::new(ids);
            let imported = raced(&a, &b, {
                let ids = Arc::clone(&ids);
                move |store, round| {
                    let id = ids[round];
                    async move { store.mark_imported(id).await.unwrap().then_some(()) }
                }
            })
            .await;
            assert!(once_each(&imported), "imported once");

            for id in ids.iter() {
                a.pause(*id, PauseWhy::Stop, None).await.unwrap();
            }
            let resumed = raced(&a, &b, {
                let ids = Arc::clone(&ids);
                move |store, round| {
                    let id = ids[round];
                    async move { store.resume(id, &[PauseWhy::Stop]).await.unwrap() }
                }
            })
            .await;
            assert!(once_each(&resumed), "\"Back\" is said by one replica");

            let failed = raced(&a, &b, {
                let ids = Arc::clone(&ids);
                move |store, round| {
                    let id = ids[round];
                    async move { store.failed(id, "overloaded").await.unwrap() }
                }
            })
            .await;
            assert!(failed.iter().all(|[x, y]| {
                let mut counts = [*x, *y];
                counts.sort_unstable();
                counts == [1, 2]
            }));
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn two_replicas_tell_each_end_and_due_once_and_keep_the_cap() {
        on_postgres(|a, b, _, _| async move {
            let c = conversation(&*a, &unique("kingsley"), "main").await.id;
            let ends: Vec<Watch> = (0..ROUNDS).map(|_| watch(c, Utc::now())).collect();
            for w in &ends {
                a.open_watch(w, ROUNDS + 1).await.unwrap();
            }
            let ends = Arc::new(ends);
            let ended = raced(&a, &b, {
                let ends = Arc::clone(&ends);
                move |store, round| {
                    let w = ends[round].id;
                    let told = notice(c, NoticeKind::WatchEnd, &format!("end-{round}"));
                    async move { store.end_watch(w, "green", true, &told).await.unwrap() }
                }
            })
            .await;
            assert!(once_each(&ended), "a watch's end is told once");

            let due_at = exact(Utc::now() - minutes(1));
            let items: Vec<WorkItem> = (0..ROUNDS)
                .map(|round| WorkItem {
                    due_at: Some(due_at),
                    ..item(c, &format!("check {round}"), 0)
                })
                .collect();
            for i in &items {
                a.add_item(i).await.unwrap();
            }
            let items = Arc::new(items);
            let fired = raced(&a, &b, {
                let items = Arc::clone(&items);
                move |store, round| {
                    let id = items[round].id;
                    let told = notice(c, NoticeKind::Due, &format!("due-{round}"));
                    async move { store.fire_due(id, due_at, &told).await.unwrap() }
                }
            })
            .await;
            assert!(once_each(&fired), "an item's due time is told once");

            for round in 0..ROUNDS {
                let open = |store: &Arc<PostgresBossStore>| {
                    let store = Arc::clone(store);
                    tokio::spawn(async move {
                        match store.open_watch(&watch(c, Utc::now()), 1).await.unwrap() {
                            Opened::New(opened) => Some(opened),
                            _ => None,
                        }
                    })
                };
                let (x, y) = tokio::join!(open(&a), open(&b));
                let opened = [x.unwrap(), y.unwrap()];
                assert!(once_each(std::slice::from_ref(&opened)), "round {round}");
                for w in opened.iter().flatten() {
                    let told = notice(c, NoticeKind::WatchEnd, &w.id.to_string());
                    a.end_watch(w.id, "done", true, &told).await.unwrap();
                }
            }
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn two_replicas_make_each_roundup_once_and_post_each_late_one_once() {
        on_postgres(|a, b, _, _| async move {
            let person = unique("the-person");
            let mut ids = Vec::with_capacity(ROUNDS);
            for round in 0..ROUNDS {
                ids.push(conversation(&*a, &person, &format!("g{round}")).await.id);
            }
            let ids = Arc::new(ids);
            let now = exact(a.now().await.unwrap());
            let made = raced(&a, &b, {
                let ids = Arc::clone(&ids);
                move |store, round| {
                    let c = ids[round];
                    let due_at = now - minutes(i64::try_from(ROUNDS - round).unwrap());
                    let slot = match round % 2 {
                        0 => due_at.to_rfc3339(),
                        _ => format!("now:{}", Uuid::new_v4()),
                    };
                    async move {
                        let told = roundup_notice(c, &slot);
                        store
                            .open_roundup(c, &slot, due_at, Some(&told))
                            .await
                            .unwrap()
                            .then_some(())
                    }
                }
            })
            .await;
            assert!(
                once_each(&made),
                "one roundup still to go, whether both make its time's slot or each its own"
            );
            for c in ids.iter() {
                assert_eq!(a.pending(*c, 10).await.unwrap().len(), 1, "one notice");
            }

            let claimed = raced(&a, &b, {
                let ids = Arc::clone(&ids);
                move |store, _| {
                    let ids = Arc::clone(&ids);
                    async move {
                        store
                            .claim_roundups(&ids, now, now - minutes(10), 1)
                            .await
                            .unwrap()
                            .pop()
                            .map(|r| r.id)
                    }
                }
            })
            .await;
            let claimed: Vec<Uuid> = claimed.iter().flatten().flatten().copied().collect();
            assert_eq!(claimed.len(), ROUNDS, "every late roundup is claimed");
            assert_eq!(
                claimed.iter().collect::<HashSet<_>>().len(),
                ROUNDS,
                "each by one replica"
            );
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_boss_and_a_replica_never_both_claim_one_roundup() {
        on_postgres(|a, b, _, _| async move {
            let person = unique("the-person");
            let now = exact(a.now().await.unwrap());
            for round in 0..ROUNDS {
                let c = conversation(&*a, &person, &format!("g{round}")).await.id;
                let slot = format!("now:{round}");
                assert!(a
                    .open_roundup(c, &slot, now - minutes(20), Some(&roundup_notice(c, &slot)))
                    .await
                    .unwrap());
                let id = a.roundup_at(c, &slot).await.unwrap().unwrap().id;
                let (boss, claimed) = tokio::join!(
                    tokio::spawn({
                        let a = Arc::clone(&a);
                        async move { a.claim_roundup(id).await.unwrap().is_some() }
                    }),
                    tokio::spawn({
                        let b = Arc::clone(&b);
                        async move {
                            b.claim_roundups(&[c], now, now - minutes(10), 1)
                                .await
                                .unwrap()
                        }
                    })
                );
                let claimed = claimed.expect("replica b").iter().any(|r| r.id == id);
                assert_ne!(
                    boss.expect("replica a"),
                    claimed,
                    "round {round}: one taker"
                );
            }
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_notice_commits_with_its_source_on_any_search_path() {
        on_postgres(|store, _, pool, _| async move {
            let c = conversation(&*store, "matt", "main").await.id;
            let mut client = pool.get().await.unwrap();
            let tx = client.transaction().await.unwrap();
            tx.batch_execute("SET LOCAL search_path TO public")
                .await
                .unwrap();
            record_in(&*tx, &notice(c, NoticeKind::Delivery, "rolled-back"))
                .await
                .unwrap();
            drop(tx);
            assert!(
                store.pending(c, 40).await.unwrap().is_empty(),
                "a notice goes with its source's transaction"
            );
            let tx = client.transaction().await.unwrap();
            tx.batch_execute("SET LOCAL search_path TO public")
                .await
                .unwrap();
            record_in(&*tx, &notice(c, NoticeKind::Delivery, "kept"))
                .await
                .unwrap();
            tx.commit().await.unwrap();
            assert_eq!(store.pending(c, 40).await.unwrap().len(), 1);
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_identity_lifecycle_never_makes_the_store() {
        on_database(|_, config| async move {
            assert!(super::super::people(&config).await.unwrap().is_empty());
            assert_eq!(
                super::super::forget_people(&config, &["kingsley".into()])
                    .await
                    .unwrap(),
                0
            );
            let pg = config.postgres.as_ref().expect("postgres");
            assert!(PostgresBossStore::existing(pg).await.unwrap().is_none());
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_identity_lifecycle_reaches_the_kept_store() {
        on_postgres(|store, _, _, config| async move {
            let (slack, kingsley) = (unique("slack:U1"), unique("kingsley"));
            let moved = conversation(&*store, &slack, "main").await;
            let theirs = conversation(&*store, &kingsley, "main").await;
            let names = |name: &str| vec![name.to_string()];
            assert_eq!(super::super::people(&config).await.unwrap(), {
                let mut people = vec![(kingsley.clone(), 1), (slack.clone(), 1)];
                people.sort();
                people
            });
            assert_eq!(
                super::super::reassign_people(&config, &names(&slack), &kingsley, "slack")
                    .await
                    .unwrap(),
                1
            );
            let scopes: Vec<(Uuid, String)> = super::super::of_people(&config, &names(&kingsley))
                .await
                .unwrap()
                .into_iter()
                .map(|c| (c.id, c.key.scope))
                .collect();
            assert_eq!(
                scopes,
                [
                    (moved.id, reassigned_channel("main", "slack")),
                    (theirs.id, "main".into())
                ]
            );
            assert_eq!(
                super::super::forget_people(&config, &names(&kingsley))
                    .await
                    .unwrap(),
                2
            );
            assert!(super::super::people(&config).await.unwrap().is_empty());
        })
        .await;
    }
}
