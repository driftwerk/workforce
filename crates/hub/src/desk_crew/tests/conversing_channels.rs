//! A boss that runs as one conversation keeps its channels with
//! `crew.channel` (DW-927 §4.3): main opens one for a piece of work, tells
//! it, takes its work back and closes it, and makes a thread a channel; a
//! channel tells main and does nothing only main does.

use std::future::Future;

use chrono::{DateTime, Utc};
use deadpool_postgres::Transaction;
use tokio_postgres::types::ToSql;
use uuid::Uuid;
use workforce_desk::open_item::{ClosedBy, NewItem, OpenKind};
use workforce_postgres::PostgresPool;

use super::conversing::{conversing, with_stores};
use super::decides_at_once::asked as requested;
use super::*;
use crate::boss::store::postgres::record_in;
use crate::boss::store::{
    ChannelState, Conversation, Holder, NewNotice, Notice, NoticeKind, PauseWhy, PersonCloses,
    WorkItem,
};
use crate::boss::{BossKey, BossStore};

/// `tool` called with `input` in a running turn of the conversation `at`.
async fn call(boss: &AgentService, at: Uuid, tool: &str, input: Value) -> Result<String, String> {
    let t = boss
        .tools
        .get(tool)
        .unwrap_or_else(|| panic!("{tool} isn't registered"));
    let r = workforce_agent::runner::CURRENT_SESSION_ID
        .scope(at.to_string(), t.execute(input))
        .await
        .unwrap();
    match r.success {
        true => Ok(r.output.as_str().unwrap_or_default().to_string()),
        false => Err(r.error.unwrap_or_default()),
    }
}

/// The notice kept for `at` of `text`, said by a turn of `by` to `to`, the
/// key `dedupe` makes of that turn's words: found whichever turn of `by`
/// said it and whether or not a turn of `at` took it since, as the boss
/// runs turns of both meanwhile.
async fn said_to(
    store: &dyn BossStore,
    at: Uuid,
    (by, to): (Uuid, Uuid),
    text: &str,
    dedupe: impl Fn(&str) -> String,
) -> Notice {
    let by = store.conversation(by).await.unwrap().unwrap();
    let said = Uuid::new_v5(&to, text.as_bytes());
    for turns in (0..=by.turns).rev() {
        let turn = Conversation {
            turns,
            ..by.clone()
        }
        .latest_turn();
        if let Some(n) = store
            .noticed(at, &dedupe(&format!("{turn}:{said}")))
            .await
            .unwrap()
        {
            return n;
        }
    }
    panic!("{text:?} was never told")
}

/// The one child of `main` beside the Watch that stands with channels on.
async fn child(store: &dyn BossStore, main: &Conversation) -> Conversation {
    let children: Vec<Conversation> = store
        .children(main.id, true)
        .await
        .unwrap()
        .into_iter()
        .filter(|c| !c.child.as_ref().is_some_and(|k| k.watch))
        .collect();
    assert_eq!(children.len(), 1, "{children:?}");
    children.into_iter().next().unwrap()
}

/// What `act` gives, begun while `tx`'s writes are under way: they commit
/// once it waits on them, or once it ends without waiting.
async fn crossing<T>(tx: Transaction<'_>, act: impl Future<Output = T>) -> T {
    crossing_with(tx, act, "SELECT 1", &[]).await
}

/// [`crossing`], `tx` writing `then` once `act` waits on it: `tx` in turn
/// waits on whatever `act` locked first.
async fn crossing_with<T>(
    tx: Transaction<'_>,
    act: impl Future<Output = T>,
    then: &str,
    with: &[&(dyn ToSql + Sync)],
) -> T {
    let ended = std::cell::Cell::new(false);
    let acting = async {
        let given = act.await;
        ended.set(true);
        given
    };
    let committing = async {
        while !ended.get() {
            let waits: bool = tx
                .query_one(
                    "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE NOT granted \
                     AND pg_backend_pid() = ANY(pg_blocking_pids(pid)))",
                    &[],
                )
                .await
                .unwrap()
                .get(0);
            if waits {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        tx.execute(then, with)
            .await
            .expect("neither waits on the other");
        tx.commit().await.unwrap();
    };
    let both = async { tokio::join!(acting, committing).0 };
    tokio::time::timeout(std::time::Duration::from_secs(30), both)
        .await
        .expect("it ends once what it waits on commits")
}

#[tokio::test(flavor = "multi_thread")]
async fn main_opens_tells_takes_back_and_closes_a_channel_that_tells_it_back() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let (boss, _crew, _d, _llm) =
            overseeing_conversing(dir.path(), pool, &conversing("act", ""), Arc::clone(&store))
                .await;
        let dm = boss
            .sessions
            .get_or_create(DESK_CHANNEL, PERSON, "desk")
            .unwrap();
        crate::boss::channels::shows(boss.sessions.as_ref(), &dm.id).unwrap();
        let main = store
            .ensure(dm.id.parse().unwrap(), &BossKey::main("desk", PERSON))
            .await
            .unwrap();
        store.begin_turn(main.id).await.unwrap();
        let channel = |input: Value| call(&boss, main.id, crate::boss::channels::NAME, input);

        call(
            &boss,
            main.id,
            "crew.work",
            json!({ "action": "add", "kind": "goal", "title": "Billing export" }),
        )
        .await
        .unwrap();
        let goal = store.items(main.id, false).await.unwrap()[0].clone();
        assert_eq!(
            channel(json!({ "action": "list" })).await.unwrap(),
            "You have no channels."
        );
        let opened = channel(json!({ "action": "open", "item": goal.id.to_string() }))
            .await
            .unwrap();
        assert!(opened.starts_with("#Billing export (channel "), "{opened}");
        let billing = child(store.as_ref(), &main).await;
        store.begin_turn(billing.id).await.unwrap();
        let named = json!(billing.id.to_string());
        assert!(channel(json!({ "action": "list" }))
            .await
            .unwrap()
            .contains(&format!("#Billing export (channel {}", billing.id)));

        channel(json!({ "action": "tell", "channel": named, "text": "Semicolons for DE." }))
            .await
            .unwrap();
        let given = said_to(
            store.as_ref(),
            billing.id,
            (main.id, billing.id),
            "Semicolons for DE.",
            |key| format!("main:{key}"),
        )
        .await;
        assert_eq!(
            (given.notice.kind, given.notice.text.as_str()),
            (NoticeKind::Handed, "Main: Semicolons for DE.")
        );

        let beside = |input: Value| call(&boss, billing.id, crate::boss::channels::NAME, input);
        assert!(
            beside(json!({ "action": "open", "item": goal.id.to_string() }))
                .await
                .unwrap_err()
                .starts_with("Only your main conversation does that")
        );
        beside(json!({ "action": "tell", "text": "This changes the release plan.", "wake": true }))
            .await
            .unwrap();
        let told = said_to(
            store.as_ref(),
            main.id,
            (billing.id, billing.id),
            "This changes the release plan.",
            |key| format!("channel:{}:tell_main:{key}", billing.id),
        )
        .await;
        assert_eq!(told.notice.kind, NoticeKind::Channel);
        assert!(
            told.notice.text.contains("tells you")
                && told.notice.text.contains("This changes the release plan."),
            "{told:?}"
        );
        beside(json!({ "action": "tell", "text": "The staging deploy went out." }))
            .await
            .unwrap();
        let noted = said_to(
            store.as_ref(),
            main.id,
            (billing.id, billing.id),
            "The staging deploy went out.",
            |key| format!("channel:{}:notes:{key}", billing.id),
        )
        .await;
        assert!(
            noted.notice.text.contains("notes for you")
                && !crate::boss::channels::wakes(&noted.notice),
            "news main need not act on now rides along: {noted:?}"
        );

        assert!(channel(json!({ "action": "close", "channel": named }))
            .await
            .unwrap_err()
            .contains("is still open"));
        channel(json!({ "action": "take", "item": goal.id.to_string() }))
            .await
            .unwrap();
        assert_eq!(store.item(goal.id).await.unwrap().unwrap().held_by, None);
        call(
            &boss,
            main.id,
            "crew.work",
            json!({ "action": "drop", "id": goal.id.to_string(), "why": "Not needed." }),
        )
        .await
        .unwrap();
        channel(json!({ "action": "close", "channel": named }))
            .await
            .unwrap();
        assert_eq!(
            child(store.as_ref(), &main).await.child.map(|c| c.state),
            Some(ChannelState::Done)
        );
        assert!(
            channel(json!({ "action": "tell", "channel": named, "text": "One more thing." }))
                .await
                .unwrap_err()
                .starts_with("Not told: #Billing export is closed"),
            "a closed channel isn't woken"
        );
        assert_eq!(
            channel(json!({ "action": "close", "channel": named }))
                .await
                .unwrap(),
            "#Billing export is closed already."
        );
    })
    .await;
}

/// A channel is closed once main took its work back, the work staying open
/// in main as it was; while the channel still acts on it, it isn't.
#[tokio::test(flavor = "multi_thread")]
async fn a_channel_whose_open_work_was_taken_back_is_closed_and_the_work_stays() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let (boss, _crew, _d, _llm) =
            overseeing_conversing(dir.path(), pool, &conversing("act", ""), Arc::clone(&store))
                .await;
        let dm = boss
            .sessions
            .get_or_create(DESK_CHANNEL, PERSON, "desk")
            .unwrap();
        crate::boss::channels::shows(boss.sessions.as_ref(), &dm.id).unwrap();
        let main = store
            .ensure(dm.id.parse().unwrap(), &BossKey::main("desk", PERSON))
            .await
            .unwrap();
        store.begin_turn(main.id).await.unwrap();
        let channel = |input: Value| call(&boss, main.id, crate::boss::channels::NAME, input);
        let now = store.now().await.unwrap();
        let session = Uuid::new_v4();
        let add = |title: &str, parent: Option<Uuid>| WorkItem {
            title: title.into(),
            parent,
            holder: Holder::Session(session),
            due_at: Some(now + chrono::Duration::days(3)),
            ..crate::boss::work::blank(Uuid::new_v4(), main.id, now, now)
        };
        let goal = store.add_item(&add("Billing export", None)).await.unwrap();
        let task = store
            .add_item(&add("Semicolons for DE", Some(goal.id)))
            .await
            .unwrap();
        let on = json!(goal.id.to_string());
        channel(json!({ "action": "open", "item": on }))
            .await
            .unwrap();
        let billing = child(store.as_ref(), &main).await;
        let named = json!(billing.id.to_string());
        let state = || async {
            child(store.as_ref(), &main)
                .await
                .child
                .map(|c| c.state)
                .unwrap()
        };

        assert!(channel(json!({ "action": "close", "channel": named }))
            .await
            .unwrap_err()
            .contains("is still open"));
        assert_eq!(state().await, ChannelState::Open);

        channel(json!({ "action": "take", "item": on }))
            .await
            .unwrap();
        channel(json!({ "action": "close", "channel": named }))
            .await
            .unwrap();
        assert_eq!(state().await, ChannelState::Done);
        for was in [&goal, &task] {
            let kept = store.item(was.id).await.unwrap().unwrap();
            assert!(kept.state.is_open(), "{kept:?}");
            assert_eq!(
                (kept.held_by, kept.parent, kept.due_at),
                (None, was.parent, was.due_at)
            );
        }
    })
    .await;
}

/// A channel is archived as it is closed, or once done, when asked: never
/// while it holds open work or a question unanswered. A plain close leaves
/// it done; an archived one keeps its messages and opens again.
#[tokio::test(flavor = "multi_thread")]
async fn a_channel_is_archived_at_once_unless_it_holds_open_work_or_a_question() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let (boss, crew, _d, _llm) =
            overseeing_conversing(dir.path(), pool, &conversing("act", ""), Arc::clone(&store))
                .await;
        let dm = boss
            .sessions
            .get_or_create(DESK_CHANNEL, PERSON, "desk")
            .unwrap();
        crate::boss::channels::shows(boss.sessions.as_ref(), &dm.id).unwrap();
        let main = store
            .ensure(dm.id.parse().unwrap(), &BossKey::main("desk", PERSON))
            .await
            .unwrap();
        store.begin_turn(main.id).await.unwrap();
        let channel = |input: Value| call(&boss, main.id, crate::boss::channels::NAME, input);
        let now = store.now().await.unwrap();
        let add = |title: &str| WorkItem {
            title: title.into(),
            ..crate::boss::work::blank(Uuid::new_v4(), main.id, now, now)
        };
        let goal = store.add_item(&add("Billing export")).await.unwrap();
        let docs = store.add_item(&add("Docs")).await.unwrap();
        let on = json!(goal.id.to_string());
        channel(json!({ "action": "open", "item": on }))
            .await
            .unwrap();
        let billing = child(store.as_ref(), &main).await;
        let named = json!(billing.id.to_string());
        let close = || channel(json!({ "action": "close", "channel": named }));
        let archive = || channel(json!({ "action": "close", "channel": named, "archive": true }));
        let take = |item: Uuid| channel(json!({ "action": "take", "item": item.to_string() }));
        let state = || async {
            child(store.as_ref(), &main)
                .await
                .child
                .map(|c| c.state)
                .unwrap()
        };
        let mut session = boss.sessions.get(&billing.id.to_string()).unwrap().unwrap();
        session.add_assistant_message("The CSV writer is done.", 6);
        boss.sessions.save(&session).unwrap();

        assert!(archive()
            .await
            .unwrap_err()
            .contains("still holds “Billing export”"));
        assert_eq!(state().await, ChannelState::Open, "its own work is open");
        take(goal.id).await.unwrap();
        assert!(store.hand(docs.id, billing.id).await.unwrap());
        assert!(archive().await.unwrap_err().contains("still holds “Docs”"));
        assert_eq!(state().await, ChannelState::Open, "other work it holds is");
        take(docs.id).await.unwrap();

        let desk = crew.desk().store();
        let new = NewItem::ask("desk", OpenKind::Ask, None, "Commas or semicolons?");
        let asked = desk.item_open(&new).await.unwrap().item().clone();
        crate::boss::channels::asked(store.as_ref(), &billing, asked.id)
            .await
            .unwrap();
        assert!(archive().await.unwrap_err().contains("still unanswered"));
        assert_eq!(state().await, ChannelState::Open, "the person was asked");

        close().await.unwrap();
        assert_eq!(state().await, ChannelState::Done, "a plain close");
        assert!(close().await.unwrap().ends_with("is closed already."));
        assert!(archive().await.unwrap_err().contains("still unanswered"));
        assert_eq!(state().await, ChannelState::Done, "nor once it is done");
        desk.item_close(asked.id, ClosedBy::Person, "Semicolons.")
            .await
            .unwrap();

        let notice = NewNotice {
            conversation: billing.id,
            kind: NoticeKind::Asked,
            source: "desk".into(),
            about: None,
            dedupe: format!("asked:{}:1", Uuid::new_v4()),
            text: "Which branch?".into(),
            at: now,
            digest: None,
        };
        let seq = store.record(&notice).await.unwrap().unwrap();
        assert!(archive().await.unwrap_err().contains("still unanswered"));
        assert_eq!(state().await, ChannelState::Done, "a session asked it");
        assert!(store.mark_waited(billing.id, seq).await.unwrap());

        archive().await.unwrap();
        assert_eq!(state().await, ChannelState::Archived);
        assert!(archive().await.unwrap().ends_with("is archived already."));
        let listed = store.children(main.id, false).await.unwrap();
        assert!(
            listed.iter().all(|c| c.id != billing.id),
            "gone from the list"
        );
        let read = || channel(json!({ "action": "read", "channel": named }));
        assert!(read().await.unwrap().contains("The CSV writer is done."));

        channel(json!({ "action": "open", "item": on }))
            .await
            .unwrap();
        assert_eq!(state().await, ChannelState::Open, "opened again");
        assert!(read().await.unwrap().contains("The CSV writer is done."));
        take(goal.id).await.unwrap();
        archive().await.unwrap();
        assert_eq!(state().await, ChannelState::Archived, "closed and archived");
    })
    .await;
}

/// A question the person was given about a session charged to a channel
/// keeps the channel from being archived, open or done, until it is
/// answered; one about a session that isn't doesn't.
#[tokio::test(flavor = "multi_thread")]
async fn a_channel_is_not_archived_over_a_question_about_its_session() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let (boss, crew, d, _llm) =
            overseeing_conversing(dir.path(), pool, &conversing("act", ""), Arc::clone(&store))
                .await;
        let dm = boss
            .sessions
            .get_or_create(DESK_CHANNEL, PERSON, "desk")
            .unwrap();
        crate::boss::channels::shows(boss.sessions.as_ref(), &dm.id).unwrap();
        let main = store
            .ensure(dm.id.parse().unwrap(), &BossKey::main("desk", PERSON))
            .await
            .unwrap();
        store.begin_turn(main.id).await.unwrap();
        let channel = |input: Value| call(&boss, main.id, crate::boss::channels::NAME, input);
        let now = store.now().await.unwrap();
        let goal = store
            .add_item(&WorkItem {
                title: "Billing export".into(),
                ..crate::boss::work::blank(Uuid::new_v4(), main.id, now, now)
            })
            .await
            .unwrap();
        let on = json!(goal.id.to_string());
        channel(json!({ "action": "open", "item": on }))
            .await
            .unwrap();
        let billing = child(store.as_ref(), &main).await;
        channel(json!({ "action": "take", "item": on }))
            .await
            .unwrap();
        let named = json!(billing.id.to_string());
        let archive = || channel(json!({ "action": "close", "channel": named, "archive": true }));
        let state = || async {
            child(store.as_ref(), &main)
                .await
                .child
                .map(|c| c.state)
                .unwrap()
        };

        // Sessions on the Desk: a question about one that is gone is closed.
        let its = new_session(&d, dir.path(), "billing").await;
        let other = new_session(&d, dir.path(), "docs").await;
        store
            .charge(&its.id.to_string(), billing.id, main.id)
            .await
            .unwrap();
        let desk = crew.desk().store();
        let ask = |session: Uuid, text: &'static str| async move {
            let new = NewItem::ask("desk", OpenKind::Ask, Some(session), text);
            let opened = desk.item_open(&new).await.unwrap();
            opened.item().id
        };
        let unrelated = ask(other.id, "Publish the docs?").await;
        let asked = ask(its.id, "Commas or semicolons?").await;
        assert_eq!(
            store
                .charged_to(&crate::boss::channels::ask_key(asked))
                .await
                .unwrap(),
            None,
            "only its session ties the question to the channel"
        );

        assert!(archive().await.unwrap_err().contains("still unanswered"));
        assert_eq!(state().await, ChannelState::Open, "while it is open");
        channel(json!({ "action": "close", "channel": named }))
            .await
            .unwrap();
        assert!(archive().await.unwrap_err().contains("still unanswered"));
        assert_eq!(state().await, ChannelState::Done, "nor once it is done");

        desk.item_close(asked, ClosedBy::Person, "Semicolons.")
            .await
            .unwrap();
        let waiting = desk.items_not_closed(Some("desk")).await.unwrap();
        assert!(
            waiting.iter().any(|i| i.id == unrelated),
            "the other session's question still waits"
        );
        archive().await.unwrap();
        assert_eq!(state().await, ChannelState::Archived);
    })
    .await;
}

/// Work being handed to a channel as it is closed goes back to main with
/// the rest: none stays with a closed channel.
#[tokio::test(flavor = "multi_thread")]
async fn work_on_its_way_to_a_channel_as_it_closes_comes_back_to_main() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let (boss, _crew, _d, _llm) = overseeing_conversing(
            dir.path(),
            pool.clone(),
            &conversing("act", ""),
            Arc::clone(&store),
        )
        .await;
        let dm = boss
            .sessions
            .get_or_create(DESK_CHANNEL, PERSON, "desk")
            .unwrap();
        crate::boss::channels::shows(boss.sessions.as_ref(), &dm.id).unwrap();
        let main = store
            .ensure(dm.id.parse().unwrap(), &BossKey::main("desk", PERSON))
            .await
            .unwrap();
        store.begin_turn(main.id).await.unwrap();
        let channel = |input: Value| call(&boss, main.id, crate::boss::channels::NAME, input);
        let now = store.now().await.unwrap();
        let add = |title: &str| WorkItem {
            title: title.into(),
            ..crate::boss::work::blank(Uuid::new_v4(), main.id, now, now)
        };
        let goal = store.add_item(&add("Billing export")).await.unwrap();
        let docs = store.add_item(&add("Docs")).await.unwrap();
        let on = json!(goal.id.to_string());
        channel(json!({ "action": "open", "item": on }))
            .await
            .unwrap();
        let billing = child(store.as_ref(), &main).await;
        channel(json!({ "action": "take", "item": on }))
            .await
            .unwrap();
        let named = json!(billing.id.to_string());

        let mut client = pool.get().await.unwrap();
        let tx = client.transaction().await.unwrap();
        tx.execute(
            "UPDATE boss.work_items SET held_by = $2 WHERE id = $1",
            &[&docs.id, &billing.id],
        )
        .await
        .unwrap();
        crossing(tx, channel(json!({ "action": "close", "channel": named })))
            .await
            .unwrap();

        let closed = child(store.as_ref(), &main).await;
        assert_eq!(closed.child.map(|c| c.state), Some(ChannelState::Done));
        assert_eq!(
            store.item(docs.id).await.unwrap().unwrap().held_by,
            None,
            "open work stayed with a closed channel"
        );
    })
    .await;
}

/// Work handed to a channel that is being closed stays where it is.
#[tokio::test(flavor = "multi_thread")]
async fn work_is_not_handed_to_a_channel_that_is_closing() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let (boss, _crew, _d, _llm) = overseeing_conversing(
            dir.path(),
            pool.clone(),
            &conversing("act", ""),
            Arc::clone(&store),
        )
        .await;
        let dm = boss
            .sessions
            .get_or_create(DESK_CHANNEL, PERSON, "desk")
            .unwrap();
        crate::boss::channels::shows(boss.sessions.as_ref(), &dm.id).unwrap();
        let main = store
            .ensure(dm.id.parse().unwrap(), &BossKey::main("desk", PERSON))
            .await
            .unwrap();
        store.begin_turn(main.id).await.unwrap();
        let channel = |input: Value| call(&boss, main.id, crate::boss::channels::NAME, input);
        let now = store.now().await.unwrap();
        let add = |title: &str| WorkItem {
            title: title.into(),
            ..crate::boss::work::blank(Uuid::new_v4(), main.id, now, now)
        };
        let goal = store.add_item(&add("Billing export")).await.unwrap();
        let docs = store.add_item(&add("Docs")).await.unwrap();
        let on = json!(goal.id.to_string());
        channel(json!({ "action": "open", "item": on }))
            .await
            .unwrap();
        let billing = child(store.as_ref(), &main).await;
        channel(json!({ "action": "take", "item": on }))
            .await
            .unwrap();
        let named = json!(billing.id.to_string());

        let mut client = pool.get().await.unwrap();
        let tx = client.transaction().await.unwrap();
        tx.execute(
            "SELECT 1 FROM boss.conversations WHERE id = $1 FOR UPDATE",
            &[&billing.id],
        )
        .await
        .unwrap();
        tx.execute(
            "UPDATE boss.conversations SET channel_state = 'done', done_at = now() WHERE id = $1",
            &[&billing.id],
        )
        .await
        .unwrap();
        let hand = json!({ "action": "hand", "item": docs.id.to_string(), "channel": named });
        let handed = crossing(tx, channel(hand)).await;

        assert_eq!(
            store.item(docs.id).await.unwrap().unwrap().held_by,
            None,
            "open work went to a closed channel"
        );
        assert!(handed.unwrap_err().contains("is closed"));
    })
    .await;
}

/// A question being saved as its channel is archived stops that: the look
/// before it couldn't see the question, and none is left where no sweep
/// finds it.
#[tokio::test(flavor = "multi_thread")]
async fn a_question_on_its_way_to_a_channel_stops_it_being_archived() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let (boss, _crew, _d, _llm) = overseeing_conversing(
            dir.path(),
            pool.clone(),
            &conversing("act", ""),
            Arc::clone(&store),
        )
        .await;
        let dm = boss
            .sessions
            .get_or_create(DESK_CHANNEL, PERSON, "desk")
            .unwrap();
        crate::boss::channels::shows(boss.sessions.as_ref(), &dm.id).unwrap();
        let main = store
            .ensure(dm.id.parse().unwrap(), &BossKey::main("desk", PERSON))
            .await
            .unwrap();
        store.begin_turn(main.id).await.unwrap();
        let channel = |input: Value| call(&boss, main.id, crate::boss::channels::NAME, input);
        let now = store.now().await.unwrap();
        let add = |title: &str| WorkItem {
            title: title.into(),
            ..crate::boss::work::blank(Uuid::new_v4(), main.id, now, now)
        };
        let goal = store.add_item(&add("Billing export")).await.unwrap();
        let on = json!(goal.id.to_string());
        channel(json!({ "action": "open", "item": on }))
            .await
            .unwrap();
        let billing = child(store.as_ref(), &main).await;
        channel(json!({ "action": "take", "item": on }))
            .await
            .unwrap();
        let named = json!(billing.id.to_string());
        channel(json!({ "action": "close", "channel": named }))
            .await
            .unwrap();

        let mut client = pool.get().await.unwrap();
        let tx = client.transaction().await.unwrap();
        let notice = NewNotice {
            conversation: billing.id,
            kind: NoticeKind::Asked,
            source: "desk".into(),
            about: None,
            dedupe: format!("asked:{}:1", Uuid::new_v4()),
            text: "Which branch?".into(),
            at: now,
            digest: None,
        };
        let kept = record_in(&*tx, &notice).await.unwrap();
        assert!(kept.is_some(), "saved, and not committed yet");
        let archive = json!({ "action": "close", "channel": named, "archive": true });
        let archived = crossing(tx, channel(archive)).await;

        let after = child(store.as_ref(), &main).await;
        assert_ne!(
            after.child.map(|c| c.state),
            Some(ChannelState::Archived),
            "archived over a question"
        );
        assert!(archived.unwrap_err().contains("still unanswered"));
    })
    .await;
}

/// A boss's own channel: the boss `desk` conversing over `store`, its main
/// conversation, and a channel for work main took back, held so its boss's
/// turns take nothing up meanwhile.
struct Kept {
    boss: Arc<AgentService>,
    crew: Arc<CrewHub>,
    d: Desk,
    main: Conversation,
    billing: Conversation,
    _dir: tempfile::TempDir,
    _llm: wiremock::MockServer,
}

impl Kept {
    async fn new(pool: PostgresPool, store: &Arc<dyn BossStore>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let (boss, crew, d, llm) =
            overseeing_conversing(dir.path(), pool, &conversing("act", ""), Arc::clone(store))
                .await;
        let dm = boss
            .sessions
            .get_or_create(DESK_CHANNEL, PERSON, "desk")
            .unwrap();
        crate::boss::channels::shows(boss.sessions.as_ref(), &dm.id).unwrap();
        let main = store
            .ensure(dm.id.parse().unwrap(), &BossKey::main("desk", PERSON))
            .await
            .unwrap();
        store.begin_turn(main.id).await.unwrap();
        let billing = store
            .ensure_child(Uuid::new_v4(), &main, None, "row-1")
            .await
            .unwrap();
        store.pause(billing.id, PauseWhy::Stop, None).await.unwrap();
        Self {
            boss,
            crew,
            d,
            main,
            billing,
            _dir: dir,
            _llm: llm,
        }
    }

    async fn archive(&self) -> Result<String, String> {
        let named = self.billing.id.to_string();
        let input = json!({ "action": "close", "channel": named, "archive": true });
        call(&self.boss, self.main.id, crate::boss::channels::NAME, input).await
    }

    /// Where the channel stands on `store`.
    async fn state(&self, store: &dyn BossStore) -> ChannelState {
        let c = store.conversation(self.billing.id).await.unwrap().unwrap();
        c.child.unwrap().state
    }

    /// A notice of `kind` for the channel, keyed `dedupe`.
    fn told(&self, kind: NoticeKind, dedupe: &str) -> NewNotice {
        NewNotice {
            conversation: self.billing.id,
            kind,
            source: "desk".into(),
            about: None,
            dedupe: dedupe.into(),
            text: "Which branch?".into(),
            at: Utc::now(),
            digest: None,
        }
    }
}

/// A question a session asked that this Desk can't show.
fn unseen_ask() -> String {
    format!("asked:{}:1", Uuid::new_v4())
}

/// A question that waited behind a channel's archiving brings it back.
#[tokio::test(flavor = "multi_thread")]
async fn a_question_blocked_behind_an_archive_brings_the_channel_back() {
    with_stores(|pool, store| async move {
        let k = Kept::new(pool.clone(), &store).await;
        store.close(k.billing.id).await.unwrap();
        let mut client = pool.get().await.unwrap();
        let tx = client.transaction().await.unwrap();
        tx.execute(
            "SELECT 1 FROM boss.conversations WHERE id = $1 FOR UPDATE",
            &[&k.billing.id],
        )
        .await
        .unwrap();
        tx.execute(
            "UPDATE boss.conversations SET channel_state = 'archived', archived_at = now() \
             WHERE id = $1",
            &[&k.billing.id],
        )
        .await
        .unwrap();
        let ask = k.told(NoticeKind::Asked, &unseen_ask());
        crossing(tx, store.record(&ask)).await.unwrap().unwrap();
        assert_eq!(k.state(store.as_ref()).await, ChannelState::Done);
    })
    .await;
}

/// A question whose archived channel couldn't be brought back isn't kept
/// either, so it is told again rather than left there unseen.
#[tokio::test(flavor = "multi_thread")]
async fn a_question_is_kept_only_with_its_channel_brought_back() {
    with_stores(|pool, store| async move {
        let k = Kept::new(pool.clone(), &store).await;
        let archived = ChannelState::Archived;
        store
            .set_channel_state(k.billing.id, archived)
            .await
            .unwrap();
        let client = pool.get().await.unwrap();
        client
            .batch_execute(
                "CREATE FUNCTION boss.stuck() RETURNS trigger LANGUAGE plpgsql AS \
                     $$ BEGIN RAISE EXCEPTION 'stuck'; END $$; \
                 CREATE TRIGGER stuck BEFORE UPDATE ON boss.conversations FOR EACH ROW \
                     WHEN (OLD.channel_state = 'archived') EXECUTE FUNCTION boss.stuck();",
            )
            .await
            .unwrap();
        let ask = k.told(NoticeKind::Asked, &unseen_ask());
        assert!(store.record(&ask).await.is_err());
        assert_eq!(
            store.open_asks(k.billing.id, 10).await.unwrap(),
            Vec::new(),
            "a question left in an archived channel"
        );
        client
            .batch_execute("DROP TRIGGER stuck ON boss.conversations")
            .await
            .unwrap();
        assert!(store.record(&ask).await.unwrap().is_some(), "told again");
        assert_eq!(k.state(store.as_ref()).await, ChannelState::Done);
    })
    .await;
}

/// A question being saved as the sweep archives its channel stops that.
#[tokio::test(flavor = "multi_thread")]
async fn a_question_on_its_way_stops_the_sweep_archiving_its_channel() {
    with_stores(|pool, store| async move {
        let k = Kept::new(pool.clone(), &store).await;
        store.close(k.billing.id).await.unwrap();
        let later = store.now().await.unwrap() + chrono::Duration::minutes(1);
        let mut client = pool.get().await.unwrap();
        let tx = client.transaction().await.unwrap();
        let ask = k.told(NoticeKind::Asked, &unseen_ask());
        record_in(&*tx, &ask).await.unwrap().unwrap();
        let archived = crossing(tx, store.archive_due(k.billing.id, later)).await;
        assert!(!archived.unwrap(), "archived over a question");
        assert_eq!(k.state(store.as_ref()).await, ChannelState::Done);
    })
    .await;
}

/// The sweep leaves a done channel whose question to the person, or whose
/// session's, Desk still has open, and archives it once that is answered.
#[tokio::test(flavor = "multi_thread")]
async fn the_sweep_archives_no_channel_over_a_question_desk_has_open() {
    with_stores(|pool, store| async move {
        let k = Kept::new(pool.clone(), &store).await;
        store.close(k.billing.id).await.unwrap();
        let desk = k.crew.desk().store();
        let new = NewItem::ask("desk", OpenKind::Ask, None, "Commas or semicolons?");
        let asked = desk.item_open(&new).await.unwrap().item().id;
        crate::boss::channels::asked(store.as_ref(), &k.billing, asked)
            .await
            .unwrap();
        pool.get()
            .await
            .unwrap()
            .execute(
                "UPDATE boss.conversations SET done_at = now() - interval '8 days' WHERE id = $1",
                &[&k.billing.id],
            )
            .await
            .unwrap();
        let bosses = crate::boss::Bosses::local(Arc::clone(&store));
        let hands = crate::boss::hands::HubHands::new(&k.crew, bosses);
        let sweep = || crate::boss::channels::archive(store.as_ref(), &hands);
        sweep().await.unwrap();
        assert_eq!(
            k.state(store.as_ref()).await,
            ChannelState::Done,
            "archived over a question"
        );
        desk.item_close(asked, ClosedBy::Person, "Semicolons.")
            .await
            .unwrap();
        sweep().await.unwrap();
        assert_eq!(k.state(store.as_ref()).await, ChannelState::Archived);
    })
    .await;
}

/// Asked to archive one the person archived already, its boss leaves it as
/// it is, whatever is in it: it is never brought back to done.
#[tokio::test(flavor = "multi_thread")]
async fn a_channel_archived_already_stays_archived_when_its_boss_archives_it() {
    with_stores(|pool, store| async move {
        let k = Kept::new(pool, &store).await;
        let ask = k.told(NoticeKind::Asked, &unseen_ask());
        store.record(&ask).await.unwrap().unwrap();
        store
            .set_channel_state(k.billing.id, ChannelState::Archived)
            .await
            .unwrap();
        assert!(k.archive().await.unwrap().ends_with("is archived already."));
        assert_eq!(k.state(store.as_ref()).await, ChannelState::Archived);
    })
    .await;
}

/// The person opening a channel, work handed to it, as its boss archives it
/// is never undone: it stays open, with that work.
#[tokio::test(flavor = "multi_thread")]
async fn a_channel_the_person_opens_as_its_boss_archives_it_stays_open() {
    with_stores(|pool, store| async move {
        let k = Kept::new(pool.clone(), &store).await;
        let docs = store.add_item(&work_of(&k.main, "Docs")).await.unwrap();
        assert_eq!(store.close(k.billing.id).await.unwrap(), None);
        let mut client = pool.get().await.unwrap();
        let tx = client.transaction().await.unwrap();
        tx.execute(
            "UPDATE boss.conversations SET channel_state = 'open', done_at = NULL WHERE id = $1",
            &[&k.billing.id],
        )
        .await
        .unwrap();
        tx.execute(
            "UPDATE boss.work_items SET held_by = $2 WHERE id = $1",
            &[&docs.id, &k.billing.id],
        )
        .await
        .unwrap();
        let refused = crossing(tx, k.archive()).await.unwrap_err();
        assert!(refused.contains("still holds “Docs”"), "{refused}");
        assert_eq!(k.state(store.as_ref()).await, ChannelState::Open);
        let docs = store.item(docs.id).await.unwrap().unwrap();
        assert_eq!(docs.held_by, Some(k.billing.id));
    })
    .await;
}

/// An open channel its boss may not archive after all, a question on its
/// way to it, keeps its work, closed work too, and its sessions.
#[tokio::test(flavor = "multi_thread")]
async fn an_archive_refused_part_way_leaves_the_channel_all_it_had() {
    with_stores(|pool, store| async move {
        let k = Kept::new(pool.clone(), &store).await;
        let s = new_session(&k.d, k._dir.path(), "billing").await;
        let docs = WorkItem {
            holder: Holder::Session(s.id),
            ..work_of(&k.main, "Docs")
        };
        let docs = store.add_item(&docs).await.unwrap();
        assert!(store.hand(docs.id, k.billing.id).await.unwrap());
        let done = WorkItem {
            state: crate::boss::store::ItemState::Done,
            ..store.item(docs.id).await.unwrap().unwrap()
        };
        store.save_item(&done).await.unwrap().unwrap();

        let mut client = pool.get().await.unwrap();
        let tx = client.transaction().await.unwrap();
        let ask = k.told(NoticeKind::Asked, &unseen_ask());
        record_in(&*tx, &ask).await.unwrap().unwrap();
        let refused = crossing(tx, k.archive()).await.unwrap_err();
        assert!(refused.contains("still unanswered"), "{refused}");
        assert_eq!(k.state(store.as_ref()).await, ChannelState::Open);
        let docs = store.item(docs.id).await.unwrap().unwrap();
        assert_eq!(docs.held_by, Some(k.billing.id), "its closed work");
        let charge = store.charged_to(&s.id.to_string()).await.unwrap().unwrap();
        assert_eq!(charge.conversation, k.billing.id, "its session");
    })
    .await;
}

/// A session that isn't on this hub's Desk may wait on a permission
/// request: neither the boss nor the sweep archives its channel until it
/// was charged, and the channel done, a while ago.
#[tokio::test(flavor = "multi_thread")]
async fn a_channel_is_not_archived_over_a_session_this_desk_cannot_see_for_a_while() {
    with_stores(|pool, store| async move {
        let k = Kept::new(pool.clone(), &store).await;
        assert_eq!(store.close(k.billing.id).await.unwrap(), None);
        let elsewhere = Uuid::new_v4().to_string();
        store
            .charge(&elsewhere, k.billing.id, k.main.id)
            .await
            .unwrap();
        let bosses = crate::boss::Bosses::local(Arc::clone(&store));
        let hands = crate::boss::hands::HubHands::new(&k.crew, bosses);
        let waits = || async {
            let c = store.conversation(k.billing.id).await.unwrap().unwrap();
            crate::boss::runner::Hands::awaits(&hands, &c)
                .await
                .unwrap()
        };
        let at = |sql: &'static str| {
            let pool = pool.clone();
            async move {
                let client = pool.get().await.unwrap();
                client.execute(sql, &[&k.billing.id]).await.unwrap()
            }
        };
        // Ahead, so a slow run is never past its patience.
        at("UPDATE boss.charges SET since = now() + interval '1 hour' WHERE conversation = $1")
            .await;
        assert!(waits().await, "charged just now");
        let refused = k.archive().await.unwrap_err();
        assert!(refused.contains("isn't on this Desk"), "{refused}");
        assert_eq!(k.state(store.as_ref()).await, ChannelState::Done);

        at("UPDATE boss.charges SET since = now() - interval '2 days' WHERE conversation = $1")
            .await;
        at("UPDATE boss.conversations SET done_at = now() + interval '1 hour' WHERE id = $1").await;
        assert!(waits().await, "done just now");
        at("UPDATE boss.conversations SET done_at = now() - interval '2 days' WHERE id = $1").await;
        assert!(!waits().await, "its patience is up");
        k.archive().await.unwrap();
        assert_eq!(k.state(store.as_ref()).await, ChannelState::Archived);
    })
    .await;
}

/// A channel isn't archived over a permission request, told it or pending
/// in Desk, nor over the person's words no turn has taken up.
#[tokio::test(flavor = "multi_thread")]
async fn a_channel_is_not_archived_over_a_request_or_words_not_taken_up() {
    with_stores(|pool, store| async move {
        let k = Kept::new(pool, &store).await;
        for (kind, dedupe, why) in [
            (NoticeKind::Request, "request:1", "permission request"),
            (NoticeKind::Person, "dm:1", "hasn't been picked up"),
        ] {
            let seq = store.record(&k.told(kind, dedupe)).await.unwrap().unwrap();
            let refused = k.archive().await.unwrap_err();
            assert!(refused.contains(why), "{refused}");
            assert_eq!(k.state(store.as_ref()).await, ChannelState::Open);
            store.give(k.billing.id, &[seq], "turn-1").await.unwrap();
            store.settle(k.billing.id, "turn-1").await.unwrap();
        }
        let base = std::fs::canonicalize(k._dir.path()).unwrap();
        let s = new_session(&k.d, &base, "billing").await;
        let url = hook_url(&base, s.id).await;
        let _asks = requested(&url, "rm -rf build");
        eventually("the request", async || k.d.view(s.id).unwrap().pending).await;
        store
            .charge(&s.id.to_string(), k.billing.id, k.main.id)
            .await
            .unwrap();
        let refused = k.archive().await.unwrap_err();
        assert!(refused.contains("permission request"), "{refused}");
        assert_eq!(k.state(store.as_ref()).await, ChannelState::Open);
    })
    .await;
}

/// A person's family, on `store`: main, an open channel for `Billing
/// export`, which it acts on, and another with nothing yet.
async fn family(store: &dyn BossStore) -> (Conversation, Conversation, WorkItem, Conversation) {
    let main = store
        .ensure(Uuid::new_v4(), &BossKey::main("desk", PERSON))
        .await
        .unwrap();
    let goal = store
        .add_item(&work_of(&main, "Billing export"))
        .await
        .unwrap();
    let billing = store
        .ensure_child(Uuid::new_v4(), &main, Some(goal.id), "row-1")
        .await
        .unwrap();
    assert!(store.hand(goal.id, billing.id).await.unwrap());
    let goal = store.item(goal.id).await.unwrap().unwrap();
    let thread = store
        .ensure_child(Uuid::new_v4(), &main, None, "row-2")
        .await
        .unwrap();
    (main, billing, goal, thread)
}

/// Open work of `main`'s called `title`.
fn work_of(main: &Conversation, title: &str) -> WorkItem {
    let now = Utc::now();
    WorkItem {
        title: title.into(),
        ..crate::boss::work::blank(Uuid::new_v4(), main.id, now, now)
    }
}

/// Work added for a channel as it closes is main's: none stays with a
/// closed channel.
#[tokio::test(flavor = "multi_thread")]
async fn work_added_for_a_channel_that_is_closing_is_mains() {
    with_stores(|pool, store| async move {
        let (main, billing, _, _) = family(store.as_ref()).await;
        let mut client = pool.get().await.unwrap();
        let tx = client.transaction().await.unwrap();
        tx.execute(
            "SELECT 1 FROM boss.conversations WHERE id = $1 FOR UPDATE",
            &[&billing.id],
        )
        .await
        .unwrap();
        tx.execute(
            "UPDATE boss.conversations SET channel_state = 'done', done_at = now() WHERE id = $1",
            &[&billing.id],
        )
        .await
        .unwrap();
        let docs = WorkItem {
            held_by: Some(billing.id),
            ..work_of(&main, "Docs")
        };
        crossing(tx, store.add_item(&docs)).await.unwrap();
        assert_eq!(store.item(docs.id).await.unwrap().unwrap().held_by, None);
    })
    .await;
}

/// Work main hands on from a channel as it closes stays where it was
/// handed.
#[tokio::test(flavor = "multi_thread")]
async fn work_handed_on_from_a_channel_as_it_closes_stays_there() {
    with_stores(|pool, store| async move {
        let (main, billing, _, thread) = family(store.as_ref()).await;
        let docs = store.add_item(&work_of(&main, "Docs")).await.unwrap();
        assert!(store.hand(docs.id, billing.id).await.unwrap());
        let mut client = pool.get().await.unwrap();
        let tx = client.transaction().await.unwrap();
        tx.execute(
            "UPDATE boss.work_items SET held_by = $2 WHERE id = $1",
            &[&docs.id, &thread.id],
        )
        .await
        .unwrap();
        crossing(tx, store.close_for_person(billing.id, &DONE))
            .await
            .unwrap();
        assert_eq!(
            store.item(docs.id).await.unwrap().unwrap().held_by,
            Some(thread.id)
        );
    })
    .await;
}

/// The person's close of a channel, with nothing there settled or told.
const DONE: PersonCloses = PersonCloses {
    to: ChannelState::Done,
    settled: Vec::new(),
    told: None,
};
const ARCHIVED: PersonCloses = PersonCloses {
    to: ChannelState::Archived,
    settled: Vec::new(),
    told: None,
};

/// A question a session is asking in a channel as the person archives it is
/// asked of main: none stays in the archived channel.
#[tokio::test(flavor = "multi_thread")]
async fn a_question_asked_as_the_person_archives_its_channel_is_mains() {
    with_stores(|pool, store| async move {
        let (main, billing, _, _) = family(store.as_ref()).await;
        let mut client = pool.get().await.unwrap();
        let tx = client.transaction().await.unwrap();
        tx.execute(
            "INSERT INTO boss.inbox (conversation, kind, source, dedupe, text, at) \
             VALUES ($1, 'asked', 'desk', 'asked:late', 'Which branch?', now())",
            &[&billing.id],
        )
        .await
        .unwrap();
        let archived = crossing(tx, store.close_for_person(billing.id, &ARCHIVED)).await;
        assert!(archived.unwrap());
        assert_eq!(store.open_asks(billing.id, 10).await.unwrap(), Vec::new());
        let asked = store.open_asks(main.id, 10).await.unwrap();
        assert_eq!(asked.len(), 1);
        assert_eq!(asked[0].notice.dedupe, "asked:late");
    })
    .await;
}

/// A channel opened again, with work, as the person archives it is
/// archived with none: closing and archiving are one step.
#[tokio::test(flavor = "multi_thread")]
async fn a_channel_opened_again_as_the_person_archives_it_keeps_no_work() {
    with_stores(|pool, store| async move {
        let (_, billing, goal, _) = family(store.as_ref()).await;
        store.close_for_person(billing.id, &DONE).await.unwrap();
        let mut client = pool.get().await.unwrap();
        let tx = client.transaction().await.unwrap();
        tx.execute(
            "UPDATE boss.conversations SET channel_state = 'open', done_at = NULL WHERE id = $1",
            &[&billing.id],
        )
        .await
        .unwrap();
        tx.execute(
            "UPDATE boss.work_items SET held_by = $2 WHERE id = $1",
            &[&goal.id, &billing.id],
        )
        .await
        .unwrap();
        crossing(tx, store.close_for_person(billing.id, &ARCHIVED))
            .await
            .unwrap();
        let now = store.conversation(billing.id).await.unwrap().unwrap();
        assert_eq!(now.child.map(|c| c.state), Some(ChannelState::Archived));
        assert_eq!(store.item(goal.id).await.unwrap().unwrap().held_by, None);
    })
    .await;
}

/// Work with more under it handed on, or given back by a close, as another
/// change locks the same rows by id: neither waits on the other for good.
#[tokio::test(flavor = "multi_thread")]
async fn work_is_locked_in_one_order_by_a_hand_and_by_a_close() {
    with_stores(|pool, store| async move {
        let (main, billing, _, thread) = family(store.as_ref()).await;
        for closes in [false, true] {
            let mut ids = [Uuid::new_v4(), Uuid::new_v4()];
            ids.sort_unstable();
            // The one locked first is added last, under the other.
            let [first, last] = ids;
            for (id, parent) in [(last, None), (first, Some(last))] {
                let added = WorkItem {
                    id,
                    parent,
                    held_by: Some(billing.id),
                    ..work_of(&main, "Docs")
                };
                store.add_item(&added).await.unwrap();
            }
            let mut client = pool.get().await.unwrap();
            let tx = client.transaction().await.unwrap();
            let lock = "SELECT 1 FROM boss.work_items WHERE id = $1 FOR NO KEY UPDATE";
            tx.execute(lock, &[&first]).await.unwrap();
            let act = async {
                match closes {
                    true => store.close_for_person(billing.id, &DONE).await,
                    false => store.hand(last, thread.id).await,
                }
            };
            assert!(crossing_with(tx, act, lock, &[&last]).await.unwrap());
            let to = (!closes).then_some(thread.id);
            for id in ids {
                assert_eq!(store.item(id).await.unwrap().unwrap().held_by, to);
            }
        }
    })
    .await;
}

/// What a close writes once it holds the channel: its work main's.
const GIVES_BACK: &str = "UPDATE boss.work_items SET held_by = NULL WHERE held_by = $1";

/// A channel closing as its work comes due or is carried on: neither waits
/// on the other for good, and the notice isn't lost.
#[tokio::test(flavor = "multi_thread")]
async fn a_channel_closing_as_its_work_comes_due_or_is_carried_on_never_deadlocks() {
    with_stores(|pool, store| async move {
        let (main, billing, _, _) = family(store.as_ref()).await;
        let at = store.now().await.unwrap() - chrono::Duration::minutes(1);
        let docs = WorkItem {
            due_at: Some(at),
            ..work_of(&main, "Docs")
        };
        let docs = store.add_item(&docs).await.unwrap();
        let due = docs.due_at.unwrap();
        assert!(store.carry(docs.id, at).await.unwrap());
        let carried = store.item(docs.id).await.unwrap().unwrap();
        let carry = carried.carry_at.unwrap();
        let notice = |to: Uuid, kind: NoticeKind, dedupe: &str| NewNotice {
            conversation: to,
            kind,
            source: "hub".into(),
            about: None,
            dedupe: dedupe.into(),
            text: "“Docs” is due.".into(),
            at,
            digest: None,
        };
        for fires_due in [true, false] {
            assert!(store.hand(docs.id, billing.id).await.unwrap());
            let mut client = pool.get().await.unwrap();
            let tx = client.transaction().await.unwrap();
            tx.execute(
                "SELECT 1 FROM boss.conversations WHERE id = $1 FOR UPDATE",
                &[&billing.id],
            )
            .await
            .unwrap();
            let fire = |to: Uuid| {
                let store = Arc::clone(&store);
                let due_notice = notice(to, NoticeKind::Due, "due:1");
                let carry_notice = notice(to, NoticeKind::CarryOn, "carry:1");
                async move {
                    match fires_due {
                        true => store.fire_due(docs.id, due, &due_notice).await,
                        false => store.fire_carry(docs.id, carry, Some(&carry_notice)).await,
                    }
                }
            };
            let fired = crossing_with(tx, fire(billing.id), GIVES_BACK, &[&billing.id]).await;
            assert!(
                fired
                    .unwrap_err()
                    .to_string()
                    .contains("for another conversation"),
                "it is main's by then"
            );
            assert!(
                fire(main.id).await.unwrap().is_some(),
                "and told main at the next look"
            );
        }
    })
    .await;
}

/// A thread made a channel as it is closed: neither waits on the other for
/// good.
#[tokio::test(flavor = "multi_thread")]
async fn a_thread_made_a_channel_as_it_closes_never_deadlocks() {
    with_stores(|pool, store| async move {
        let (main, _, _, thread) = family(store.as_ref()).await;
        let session = Uuid::new_v4();
        let docs = WorkItem {
            holder: Holder::Session(session),
            ..work_of(&main, "Docs")
        };
        let docs = store.add_item(&docs).await.unwrap();
        assert!(store.hand(docs.id, thread.id).await.unwrap());
        let mut client = pool.get().await.unwrap();
        let tx = client.transaction().await.unwrap();
        // As a promotion begins, and goes on.
        tx.execute(
            "SELECT 1 FROM boss.conversations WHERE id = $1 FOR UPDATE",
            &[&main.id],
        )
        .await
        .unwrap();
        let promotes = "UPDATE boss.conversations SET item = $2 WHERE id = $1";
        let closed = crossing_with(
            tx,
            store.close_for_person(thread.id, &DONE),
            promotes,
            &[&thread.id, &docs.id],
        )
        .await;
        assert!(closed.unwrap());
        let thread = store.conversation(thread.id).await.unwrap().unwrap();
        let child = thread.child.unwrap();
        assert_eq!(
            (child.item, child.state),
            (Some(docs.id), ChannelState::Done)
        );
    })
    .await;
}

/// What the person writes in a closed channel opens it again: their ask is
/// that channel's to answer, not main's.
#[tokio::test(flavor = "multi_thread")]
async fn the_persons_words_in_a_closed_channel_open_it_again() {
    with_stores(|_pool, store| async move {
        let (_, _, _, thread) = family(store.as_ref()).await;
        store.close_for_person(thread.id, &DONE).await.unwrap();
        let words = NewNotice {
            conversation: thread.id,
            kind: NoticeKind::Person,
            source: "desk".into(),
            about: None,
            dedupe: "dm:late".into(),
            text: "One more thing: use semicolons.".into(),
            at: Utc::now(),
            digest: None,
        };
        store.record(&words).await.unwrap().unwrap();
        let given = store.pending(thread.id, 10).await.unwrap();
        crate::boss::work::asks::track(store.as_ref(), &thread, &given)
            .await
            .unwrap();
        let now = store.conversation(thread.id).await.unwrap().unwrap();
        assert_eq!(now.child.map(|c| c.state), Some(ChannelState::Open));
        let ask = crate::boss::work::asks::ask_id(thread.id, "dm:late");
        assert_eq!(
            store.item(ask).await.unwrap().unwrap().held_by,
            Some(thread.id)
        );
    })
    .await;
}

/// The offer to move the person's words to a channel waits on nothing: it
/// names the channel for Desk to draw, goes at once, and is never counted
/// as waiting on them, restated or listed in a roundup.
#[tokio::test(flavor = "multi_thread")]
async fn an_offer_to_move_words_names_its_channel_and_waits_on_nothing() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let (boss, crew, _d, _llm) =
            overseeing_conversing(dir.path(), pool, &conversing("act", ""), Arc::clone(&store))
                .await;
        let mut dm = boss
            .sessions
            .get_or_create(DESK_CHANNEL, PERSON, "desk")
            .unwrap();
        let words = dm.add_user_message("Use semicolons for the export.", None);
        boss.sessions.save(&dm).unwrap();
        crate::boss::channels::shows(boss.sessions.as_ref(), &dm.id).unwrap();
        let main = store
            .ensure(dm.id.parse().unwrap(), &BossKey::main("desk", PERSON))
            .await
            .unwrap();
        store.begin_turn(main.id).await.unwrap();
        let channel = |input: Value| call(&boss, main.id, crate::boss::channels::NAME, input);
        call(
            &boss,
            main.id,
            "crew.work",
            json!({ "action": "add", "kind": "goal", "title": "Billing export" }),
        )
        .await
        .unwrap();
        let goal = store.items(main.id, false).await.unwrap()[0].clone();
        channel(json!({ "action": "open", "item": goal.id.to_string() }))
            .await
            .unwrap();
        let billing = child(store.as_ref(), &main).await;
        let offered = channel(json!({
            "action": "move",
            "channel": billing.id.to_string(),
            "message": words,
        }))
        .await
        .unwrap();
        assert!(offered.starts_with("Offered to move it"), "{offered}");

        let open = crew
            .desk()
            .store()
            .items_not_closed(Some("desk"))
            .await
            .unwrap();
        let offer = open
            .iter()
            .find(|i| i.is_offer())
            .expect("the offer is an open item");
        assert!(!offer.waits_on_answer());
        let drawn = serde_json::to_value(offer.mention()).unwrap();
        assert_eq!(
            (drawn["kind"].clone(), drawn["channel"].clone()),
            (json!("move"), json!(billing.id))
        );
        let late = offer.opened_at + chrono::Duration::days(1);
        let minute = chrono::Duration::minutes(1);
        assert!(!offer.due(late, minute, minute), "never restated");
        let bosses = crew.bosses().unwrap().clone();
        let hands = crate::boss::hands::HubHands::new(&crew, bosses);
        let beside = crate::boss::runner::Hands::beside(&hands, &main, offer.opened_at - minute)
            .await
            .unwrap();
        assert!(
            beside.waiting.iter().all(|i| i.id != offer.id),
            "no roundup counts it as waiting on the person"
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn main_hands_work_to_a_channel_and_reads_it_and_a_thread_tells_main_nothing() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let (boss, _crew, _d, _llm) =
            overseeing_conversing(dir.path(), pool, &conversing("act", ""), Arc::clone(&store))
                .await;
        let dm = boss
            .sessions
            .get_or_create(DESK_CHANNEL, PERSON, "desk")
            .unwrap();
        crate::boss::channels::shows(boss.sessions.as_ref(), &dm.id).unwrap();
        let main = store
            .ensure(dm.id.parse().unwrap(), &BossKey::main("desk", PERSON))
            .await
            .unwrap();
        store.begin_turn(main.id).await.unwrap();
        let channel = |input: Value| call(&boss, main.id, crate::boss::channels::NAME, input);
        for title in ["Billing export", "Docs"] {
            call(
                &boss,
                main.id,
                "crew.work",
                json!({ "action": "add", "kind": "goal", "title": title }),
            )
            .await
            .unwrap();
        }
        let items = store.items(main.id, false).await.unwrap();
        let (goal, docs) = (items[0].clone(), items[1].clone());
        channel(json!({ "action": "open", "item": goal.id.to_string() }))
            .await
            .unwrap();
        let billing = child(store.as_ref(), &main).await;
        let named = json!(billing.id.to_string());

        assert_eq!(
            channel(json!({ "action": "hand", "item": docs.id.to_string(), "channel": named }))
                .await
                .unwrap(),
            "Handed “Docs”, and its sessions, to #Billing export."
        );
        assert_eq!(
            store.item(docs.id).await.unwrap().unwrap().held_by,
            Some(billing.id)
        );

        let mut session = boss.sessions.get(&billing.id.to_string()).unwrap().unwrap();
        session.add_assistant_message("The CSV writer is done.", 6);
        boss.sessions.save(&session).unwrap();
        let read = channel(json!({ "action": "read", "channel": named }))
            .await
            .unwrap();
        assert!(
            read.starts_with("#Billing export:")
                && read.contains("the boss there: The CSV writer is done."),
            "{read}"
        );
        assert!(
            channel(json!({ "action": "read", "channel": named, "since": "yesterday" }))
                .await
                .unwrap_err()
                .starts_with("since is a time")
        );

        let thread = store
            .ensure_child(Uuid::new_v4(), &main, None, "row-1")
            .await
            .unwrap();
        store.begin_turn(thread.id).await.unwrap();
        assert!(call(
            &boss,
            thread.id,
            crate::boss::channels::NAME,
            json!({ "action": "tell", "text": "The person wants this in the release." }),
        )
        .await
        .unwrap_err()
        .starts_with("Not told: a thread of your DM is the person's own place"));
        assert_eq!(
            store
                .pending(main.id, 10)
                .await
                .unwrap()
                .iter()
                .filter(|n| n.notice.text.contains("release"))
                .count(),
            0,
            "a thread tells main nothing"
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_thread_is_made_the_channel_for_a_piece_of_work() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let (boss, _crew, _d, _llm) =
            overseeing_conversing(dir.path(), pool, &conversing("act", ""), Arc::clone(&store))
                .await;
        let dm = boss
            .sessions
            .get_or_create(DESK_CHANNEL, PERSON, "desk")
            .unwrap();
        crate::boss::channels::shows(boss.sessions.as_ref(), &dm.id).unwrap();
        let main = store
            .ensure(dm.id.parse().unwrap(), &BossKey::main("desk", PERSON))
            .await
            .unwrap();
        store.begin_turn(main.id).await.unwrap();
        call(
            &boss,
            main.id,
            "crew.work",
            json!({ "action": "add", "kind": "goal", "title": "Docs" }),
        )
        .await
        .unwrap();
        let docs = store.items(main.id, false).await.unwrap()[0].clone();
        let thread = store
            .ensure_child(Uuid::new_v4(), &main, None, "row-1")
            .await
            .unwrap();

        let made = call(
            &boss,
            main.id,
            crate::boss::channels::NAME,
            json!({ "action": "promote", "channel": thread.id.to_string(), "item": docs.id.to_string() }),
        )
        .await
        .unwrap();
        assert!(made.contains("now the channel for “Docs”"), "{made}");
        assert_eq!(
            child(store.as_ref(), &main).await.child.and_then(|c| c.item),
            Some(docs.id)
        );
        assert_eq!(
            store.item(docs.id).await.unwrap().unwrap().held_by,
            Some(thread.id)
        );

        store.hand(docs.id, main.id).await.unwrap();
        call(
            &boss,
            main.id,
            crate::boss::channels::NAME,
            json!({ "action": "promote", "channel": thread.id.to_string(), "item": docs.id.to_string() }),
        )
        .await
        .unwrap();
        assert_eq!(
            store.item(docs.id).await.unwrap().unwrap().held_by,
            Some(thread.id),
            "promoting again finishes a promotion that stopped before its work was handed"
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_group_boss_keeps_no_channels() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let (boss, _crew, _d, _llm) =
            overseeing_conversing(dir.path(), pool, &conversing("act", ""), Arc::clone(&store))
                .await;
        let key = BossKey {
            scope: "team-billing".into(),
            ..BossKey::main("desk", PERSON)
        };
        let group = store.ensure(Uuid::new_v4(), &key).await.unwrap();
        store.begin_turn(group.id).await.unwrap();

        for action in ["list", "open"] {
            assert!(
                call(
                    &boss,
                    group.id,
                    crate::boss::channels::NAME,
                    json!({ "action": action, "item": "abc" })
                )
                .await
                .unwrap_err()
                .starts_with("Channels are kept beside your main conversation"),
                "{action}"
            );
        }
        assert_eq!(store.children(group.id, true).await.unwrap(), Vec::new());
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn with_channels_off_main_opens_none_and_keeps_its_work() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let config = format!(
            "{}[oversight.updates]\nchannels = \"off\"\n",
            conversing("act", "")
        );
        let (boss, _crew, _d, _llm) =
            overseeing_conversing(dir.path(), pool, &config, Arc::clone(&store)).await;
        let dm = boss
            .sessions
            .get_or_create(DESK_CHANNEL, PERSON, "desk")
            .unwrap();
        let main = store
            .ensure(dm.id.parse().unwrap(), &BossKey::main("desk", PERSON))
            .await
            .unwrap();
        store.begin_turn(main.id).await.unwrap();
        call(
            &boss,
            main.id,
            "crew.work",
            json!({ "action": "add", "kind": "goal", "title": "Billing export" }),
        )
        .await
        .unwrap();
        let goal = store.items(main.id, false).await.unwrap()[0].clone();
        let refused = call(
            &boss,
            main.id,
            crate::boss::channels::NAME,
            json!({ "action": "open", "item": goal.id.to_string() }),
        )
        .await
        .unwrap_err();
        assert!(refused.contains("Work channels are off"), "{refused}");
        assert!(store.children(main.id, true).await.unwrap().is_empty());
    })
    .await;
}

/// A person whose Desk hasn't said it shows channels keeps the threads of
/// their DM alone: their boss opens none for its work until it does.
#[tokio::test(flavor = "multi_thread")]
async fn main_opens_no_channel_until_the_persons_desk_shows_them() {
    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let (boss, _crew, _d, _llm) =
            overseeing_conversing(dir.path(), pool, &conversing("act", ""), Arc::clone(&store))
                .await;
        let dm = boss
            .sessions
            .get_or_create(DESK_CHANNEL, PERSON, "desk")
            .unwrap();
        let main = store
            .ensure(dm.id.parse().unwrap(), &BossKey::main("desk", PERSON))
            .await
            .unwrap();
        store.begin_turn(main.id).await.unwrap();
        call(
            &boss,
            main.id,
            "crew.work",
            json!({ "action": "add", "kind": "goal", "title": "Billing export" }),
        )
        .await
        .unwrap();
        let goal = store.items(main.id, false).await.unwrap()[0].clone();
        let open = json!({ "action": "open", "item": goal.id.to_string() });
        let refused = call(&boss, main.id, crate::boss::channels::NAME, open.clone())
            .await
            .unwrap_err();
        assert!(
            refused.contains(crate::boss::channels::UNSHOWN),
            "{refused}"
        );
        assert!(store.children(main.id, true).await.unwrap().is_empty());

        crate::boss::channels::shows(boss.sessions.as_ref(), &dm.id).unwrap();
        call(&boss, main.id, crate::boss::channels::NAME, open)
            .await
            .unwrap();
        assert_eq!(
            child(store.as_ref(), &main).await.child.unwrap().item,
            Some(goal.id)
        );
    })
    .await;
}

/// Desk's channel routes, asked with real tokens: a person lists, opens,
/// marks done and stops their own channels alone.
#[tokio::test(flavor = "multi_thread")]
async fn desk_lists_opens_and_stops_only_the_callers_own_channels() {
    use crate::remote_mcp::testing::fixture_with_devices;
    use workforce_identity::store::IdentityStore;
    use workforce_identity::types::{Identity, IdentityRole};

    with_stores(|pool, store| async move {
        let dir = tempfile::tempdir().unwrap();
        let (boss, crew, _d, _llm) =
            overseeing_conversing(dir.path(), pool, &conversing("act", ""), Arc::clone(&store))
                .await;
        let (fx, _devices) = fixture_with_devices(false);
        let ann = Identity::new("Ann", IdentityRole::Member);
        let bob = Identity::new("Bob", IdentityRole::Member);
        fx.identities.create(&ann).unwrap();
        fx.identities.create(&bob).unwrap();
        let jwt = crate::jwt::JwtConfig::new("a-test-secret-of-at-least-32-bytes!!".into(), 3600)
            .unwrap();
        let state = Arc::new(GatewayState {
            jwt_config: Some(jwt.clone()),
            ..Arc::try_unwrap(fx.state)
                .ok()
                .expect("the fixture's only handle")
        });
        let sign_in = |who: &Identity| {
            crate::jwt::generate_token_with_identity(
                &jwt,
                &who.display_name,
                who.role,
                Some(who.id.to_string()),
            )
            .unwrap()
        };
        let (ann_jwt, bob_jwt) = (sign_in(&ann), sign_in(&bob));
        let app = crate::boss::state::routes(Arc::clone(&state), Some(Arc::clone(&crew)));
        let send = |method: &'static str, path: String, bearer: &str, body: Option<Value>| {
            let app = app.clone();
            let bearer = bearer.to_string();
            async move {
                let req = Request::builder()
                    .method(method)
                    .uri(path)
                    .header("authorization", format!("Bearer {bearer}"))
                    .header("content-type", "application/json");
                let body = body.map_or_else(Body::empty, |b| Body::from(b.to_string()));
                let res = app.oneshot(req.body(body).unwrap()).await.unwrap();
                let status = res.status();
                let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
                    .await
                    .unwrap();
                (
                    status,
                    serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null),
                )
            }
        };
        let list = "/api/desk/conversations/desk/channels".to_string();
        let dm = boss
            .sessions
            .get_or_create(DESK_CHANNEL, &ann.id.to_string(), "desk")
            .unwrap();
        let anns = store
            .ensure(
                dm.id.parse().unwrap(),
                &BossKey::main("desk", ann.id.to_string()),
            )
            .await
            .unwrap();

        let opening = || {
            send(
                "POST",
                list.clone(),
                &ann_jwt,
                Some(json!({ "title": "Billing export" })),
            )
        };
        let (status, refused) = opening().await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
        assert_eq!(refused["said"], crate::boss::channels::UNSHOWN);
        crate::boss::channels::shows(boss.sessions.as_ref(), &dm.id).unwrap();
        let (status, opened) = opening().await;
        assert_eq!(status, StatusCode::OK, "{opened}");
        let id = opened["conversation"].as_str().unwrap().to_string();
        let (status, read) = send("GET", list.clone(), &ann_jwt, None).await;
        assert_eq!(status, StatusCode::OK, "{read}");
        assert_eq!(
            read["conversations"].as_array().unwrap().len(),
            1,
            "a channel is no main of its own: {read}"
        );
        let channels = read["conversations"][0]["channels"].as_array().unwrap();
        assert_eq!(channels.len(), 1, "{read}");
        assert_eq!(channels[0]["title"], "Billing export");
        assert_eq!(channels[0]["channel_state"], "open");
        assert_eq!(read["conversations"][0]["conversation"], json!(anns.id));
        let (status, again) = send(
            "POST",
            list.clone(),
            &ann_jwt,
            Some(json!({ "title": "Invoice import" })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "a channel beside main: {again}");
        assert_ne!(again["conversation"], opened["conversation"]);
        let (running, off): (Uuid, Uuid) = (
            id.parse().unwrap(),
            again["conversation"].as_str().unwrap().parse().unwrap(),
        );
        store
            .pause(off, crate::boss::store::PauseWhy::Channels, None)
            .await
            .unwrap();
        let seq = store
            .record(&crate::boss::store::NewNotice {
                conversation: running,
                kind: NoticeKind::Person,
                source: "desk".into(),
                about: None,
                dedupe: "dm:running".into(),
                text: "Carry on with the export.".into(),
                at: chrono::Utc::now(),
                digest: None,
            })
            .await
            .unwrap()
            .unwrap();
        store.give(running, &[seq], "turn-1").await.unwrap();
        let banner = "/api/desk/boss/desk".to_string();
        let (status, read) = send("GET", format!("{banner}/state"), &ann_jwt, None).await;
        assert_eq!(status, StatusCode::OK, "{read}");
        let main = store.conversation(anns.id).await.unwrap().unwrap();
        let shown = read["conversations"].as_array().unwrap();
        assert_eq!(
            shown.len(),
            1,
            "main alone, neither its channel off nor its running one: {read}"
        );
        assert_eq!(shown[0]["scope"], BossKey::MAIN);
        assert_eq!(shown[0]["paused"], Value::Null, "main's own pause: none");
        assert_eq!(shown[0]["failures"], main.failures);

        let (status, read) = send("GET", list.clone(), &bob_jwt, None).await;
        assert_eq!(status, StatusCode::OK, "{read}");
        assert_eq!(read["conversations"], json!([]), "Bob has none");
        for (method, path, body) in [
            ("POST", format!("{list}/{id}/stop"), None),
            ("POST", format!("{list}/{id}/resume"), None),
            (
                "POST",
                format!("{list}/{id}/state"),
                Some(json!({ "state": "done" })),
            ),
            (
                "POST",
                format!("{list}/{id}/move"),
                Some(json!({ "message": "m-1" })),
            ),
        ] {
            let (status, read) = send(method, path.clone(), &bob_jwt, body).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "Bob's {path}: {read}");
        }
        let channel: Uuid = id.parse().unwrap();
        assert_eq!(
            store.conversation(channel).await.unwrap().unwrap().pause,
            None,
            "nothing of Bob's asking stopped Ann's"
        );

        let own: Uuid = opened["item"].as_str().unwrap().parse().unwrap();
        let docs = store.add_item(&work_of(&anns, "Docs")).await.unwrap();
        assert!(store.hand(docs.id, channel).await.unwrap());
        for state in ["archived", "done"] {
            let asked = NewNotice {
                conversation: channel,
                kind: NoticeKind::Asked,
                source: "desk".into(),
                about: None,
                dedupe: format!("asked:{}:1", Uuid::new_v4()),
                text: "Which branch?".into(),
                at: Utc::now(),
                digest: None,
            };
            store.record(&asked).await.unwrap().unwrap();
            let (status, read) = send(
                "POST",
                format!("{list}/{id}/state"),
                &ann_jwt,
                Some(json!({ "state": state })),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "never refused: {read}");
            assert_eq!(read["channel_state"], state);
            for item in [own, docs.id] {
                let kept = store.item(item).await.unwrap().unwrap();
                assert!(kept.state.is_open(), "{kept:?}");
                assert_eq!(kept.held_by, None, "open work stayed in a {state} channel");
            }
            assert_eq!(store.open_asks(channel, 10).await.unwrap(), Vec::new());
            assert!(
                store
                    .open_asks(anns.id, 10)
                    .await
                    .unwrap()
                    .iter()
                    .any(|n| n.notice.dedupe == asked.dedupe),
                "a question left in a {state} channel"
            );
        }
        let (_, listed) = send("GET", list.clone(), &ann_jwt, None).await;
        let row = &listed["conversations"][0]["channels"][0];
        let done = store.conversation(channel).await.unwrap().unwrap();
        let at = |v: &Value| v.as_str().and_then(|t| t.parse::<DateTime<Utc>>().ok());
        assert_eq!(at(&row["opened_at"]), Some(done.created_at), "{row}");
        assert_eq!(
            at(&row["archives_at"]),
            done.child
                .and_then(|c| c.done_at)
                .map(|d| d + crate::boss::channels::ARCHIVE_AFTER),
            "a done channel with no ticket is archived a week after: {row}"
        );
        for unsaid in ["ticket_title", "slack"] {
            assert_eq!(row[unsaid], Value::Null, "{unsaid} in {row}");
        }
        let (status, read) = send(
            "POST",
            format!("{list}/{id}/state"),
            &ann_jwt,
            Some(json!({ "state": "gone" })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{read}");
        let (status, _) = send("POST", format!("{list}/{id}/stop"), &ann_jwt, None).await;
        assert_eq!(status, StatusCode::OK);
        let paused = || async {
            store
                .conversation(channel)
                .await
                .unwrap()
                .unwrap()
                .pause
                .map(|p| p.why)
        };
        assert_eq!(paused().await, Some(PauseWhy::Stop));
        let (_, listed) = send("GET", list.clone(), &ann_jwt, None).await;
        let row = &listed["conversations"][0]["channels"][0];
        assert_eq!(row["paused"], "stop", "{row}");
        assert_eq!(row["resumable"], true, "{row}");
        assert!(
            row["paused_said"]
                .as_str()
                .is_some_and(|s| s.starts_with("Paused: you stopped me.")),
            "a pause says why: {row}"
        );
        let (status, read) = send("GET", format!("{banner}/state"), &ann_jwt, None).await;
        assert_eq!(status, StatusCode::OK, "{read}");
        let shown = read["conversations"].as_array().unwrap();
        assert_eq!(shown.len(), 1, "main's banner alone: {read}");
        assert_eq!(shown[0]["scope"], BossKey::MAIN);
        assert_eq!(
            shown[0]["paused"],
            Value::Null,
            "the channel's stop isn't main's"
        );
        let (status, read) = send("POST", format!("{banner}/resume"), &ann_jwt, None).await;
        assert_eq!(status, StatusCode::OK, "{read}");
        let channel_scope = store
            .conversation(channel)
            .await
            .unwrap()
            .unwrap()
            .key
            .scope;
        assert!(
            read["resumed"]
                .as_array()
                .unwrap()
                .contains(&json!({ "scope": channel_scope, "why": "stop" })),
            "main's Resume lifts its channel's stop: {read}"
        );
        assert_eq!(paused().await, None);
        let (status, _) = send("POST", format!("{list}/{id}/stop"), &ann_jwt, None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(paused().await, Some(PauseWhy::Stop));
        let resume = |of: Uuid| send("POST", format!("{list}/{of}/resume"), &ann_jwt, None);
        let (status, read) = resume(anns.id).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "main is no channel: {read}");
        let (status, read) = resume(channel).await;
        assert_eq!(status, StatusCode::OK, "{read}");
        assert_eq!(read["resumed"], "stop");
        assert_eq!(paused().await, None, "its Stop is lifted");
        assert_eq!(resume(channel).await.1["resumed"], Value::Null);
        store
            .pause(channel, PauseWhy::Channels, None)
            .await
            .unwrap();
        let stays = resume(channel).await.1;
        assert_eq!(stays["resumed"], Value::Null);
        assert_eq!(
            stays["said"], "It stays paused until the setting that paused it changes back.",
            "{stays}"
        );
        assert_eq!(
            paused().await,
            Some(PauseWhy::Channels),
            "channels off holds it still"
        );
        store.resume(channel, &[PauseWhy::Channels]).await.unwrap();
        let (status, _) = send("POST", format!("{list}/{id}/stop"), &ann_jwt, None).await;
        assert_eq!(status, StatusCode::OK);
        let ann = store.conversation(channel).await.unwrap().unwrap().key;
        let person = ann.person;
        store.stop_person(&person, true).await.unwrap();
        assert_eq!(resume(channel).await.1["resumed"], Value::Null);
        store.stop_person(&person, false).await.unwrap();
        assert_eq!(
            paused().await,
            Some(PauseWhy::Stop),
            "its Stop stays beneath the person's stop of everything"
        );
        let (status, read) = send(
            "POST",
            format!("{list}/{id}/move"),
            &ann_jwt,
            Some(json!({ "message": "no-such-row" })),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{read}");
    })
    .await;
}
