use std::sync::Arc;

use chrono::{DateTime, Duration, SubsecRound, Utc};
use serde_json::{json, Value};
use uuid::Uuid;
use workforce_agent::runner::CURRENT_SESSION_ID;
use workforce_agent::tools::{Tool, ToolResult};

use super::*;
use crate::boss::store::{MemoryBossStore, Notice, NoticeState, PauseWhy};
use crate::boss::BossKey;
use crate::desk_crew::deliver::theirs_mark;

async fn conversation(store: &dyn BossStore) -> Conversation {
    store
        .ensure(
            Uuid::new_v4(),
            &BossKey::main("desk", format!("kingsley-{}", Uuid::new_v4().simple())),
        )
        .await
        .unwrap()
}

async fn call_as(
    store: &Arc<dyn BossStore>,
    agent: &str,
    session: Option<Uuid>,
    input: Value,
) -> ToolResult {
    let tool = WorkTool::new(Arc::clone(store), agent);
    match session {
        Some(id) => CURRENT_SESSION_ID
            .scope(id.to_string(), tool.execute(input))
            .await
            .unwrap(),
        None => tool.execute(input).await.unwrap(),
    }
}

/// What the boss is told of a call: its result, or why it was refused.
async fn call(store: &Arc<dyn BossStore>, c: &Conversation, input: Value) -> (bool, String) {
    let r = call_as(store, "desk", Some(c.id), input).await;
    let said = match r.success {
        true => r.output.as_str().unwrap_or_default().to_string(),
        false => r.error.unwrap_or_default(),
    };
    (r.success, said)
}

async fn titled(store: &dyn BossStore, c: &Conversation, title: &str) -> WorkItem {
    store
        .items(c.id, false)
        .await
        .unwrap()
        .into_iter()
        .find(|i| i.title == title)
        .unwrap_or_else(|| panic!("no item {title:?}"))
}

fn item(conversation: Uuid, title: &str, parent: Option<Uuid>, position: i32) -> WorkItem {
    let now = Utc::now().trunc_subsecs(6);
    WorkItem {
        title: title.into(),
        parent,
        position,
        ..blank(Uuid::new_v4(), conversation, now, now)
    }
}

/// The 15.1 shape: a goal with three chained tasks, kept to the end.
pub(super) async fn a_goal_is_kept_to_its_end(store: Arc<dyn BossStore>) {
    let c = conversation(store.as_ref()).await;
    let (ok, said) = call(
        &store,
        &c,
        json!({
            "action": "add", "kind": "goal", "title": "Ship A, B and C in order",
            "detail": "Merge each when green.",
            "tasks": [{ "title": "A" }, { "title": "B", "ticket": "DW-2" }, { "title": "C" }]
        }),
    )
    .await;
    assert!(ok, "{said}");
    let goal = titled(store.as_ref(), &c, "Ship A, B and C in order").await;
    let a = titled(store.as_ref(), &c, "A").await;
    let b = titled(store.as_ref(), &c, "B").await;
    assert_eq!(goal.kind, ItemKind::Goal);
    assert_eq!(
        (
            a.parent,
            a.position,
            a.kind,
            b.position,
            b.ticket.as_deref()
        ),
        (Some(goal.id), 0, ItemKind::Task, 1, Some("DW-2"))
    );

    let session = Uuid::new_v4();
    let (ok, said) = call(
        &store,
        &c,
        json!({ "action": "update", "id": handle(a.id), "state": "doing", "holder": format!("session:{session}"), "pr": "driftwerk/workforce#10" }),
    )
    .await;
    assert!(
        ok && said.contains(&format!("held by session {session}")),
        "an item is named by its handle: {said}"
    );

    let (ok, said) = call(&store, &c, json!({ "action": "list" })).await;
    assert!(ok, "{said}");
    let (g, first, last) = (
        said.find("- “Ship A, B and C in order” [open] goal")
            .unwrap(),
        said.find("  - “A” [doing] task").unwrap(),
        said.find("  - “C” [open] task").unwrap(),
    );
    assert!(g < first && first < last, "{said}");
    assert!(
        said.contains("PR driftwerk/workforce#10") && said.contains("4 open"),
        "{said}"
    );

    let (ok, said) = call(
        &store,
        &c,
        json!({ "action": "done", "id": a.id.to_string() }),
    )
    .await;
    assert!(
        !ok && said.contains("evidence"),
        "a task is done only with evidence: {said}"
    );
    let (ok, said) = call(
        &store,
        &c,
        json!({ "action": "update", "id": a.id.to_string(), "state": "done" }),
    )
    .await;
    assert!(!ok && said.contains("action done"), "{said}");
    let (ok, said) = call(
        &store,
        &c,
        json!({ "action": "done", "id": goal.id.to_string(), "evidence": "all merged" }),
    )
    .await;
    assert!(
        !ok && said.contains("Still open under") && said.contains("“B”"),
        "{said}"
    );

    let (ok, said) = call(
        &store,
        &c,
        json!({ "action": "done", "id": a.id.to_string(), "evidence": "PR #10 merged, checks green" }),
    )
    .await;
    assert!(ok, "{said}");
    assert!(said.contains("Next under its goal: “B”"), "{said}");
    let a = titled(store.as_ref(), &c, "A").await;
    assert_eq!(a.state, ItemState::Done);
    assert_eq!(a.evidence.as_deref(), Some("PR #10 merged, checks green"));
    assert!(a.done_at.is_some());

    let (ok, said) = call(&store, &c, json!({ "action": "list" })).await;
    assert!(
        ok && said.contains("“A” [done]") && said.contains("shown by: PR #10 merged"),
        "a goal's closed task shows beside the rest: {said}"
    );
    let (ok, said) = call(
        &store,
        &c,
        json!({ "action": "list", "id": handle(goal.id) }),
    )
    .await;
    assert!(ok, "{said}");
    let at = |t: &str| said.find(t).unwrap_or_else(|| panic!("{t}: {said}"));
    assert!(
        at("- “Ship A, B and C in order”") < at("Merge each when green.")
            && at("Merge each when green.") < at("  - “A” [done]")
            && at("  - “A” [done]") < at("  - “B” [open]"),
        "the goal read whole by its handle, with its closed task: {said}"
    );
    let (ok, said) = call(&store, &c, json!({ "action": "list", "id": handle(b.id) })).await;
    assert!(
        ok && said.contains("“B” [open]") && !said.contains("“A”") && !said.contains("“Ship"),
        "one item, without the rest: {said}"
    );

    let (ok, said) = call(
        &store,
        &c,
        json!({ "action": "drop", "id": goal.id.to_string(), "why": "The person called it off." }),
    )
    .await;
    assert!(ok && said.contains("And the 2 open under it."), "{said}");
    for t in ["B", "C"] {
        assert_eq!(
            titled(store.as_ref(), &c, t).await.state,
            ItemState::Dropped
        );
    }
    assert_eq!(
        titled(store.as_ref(), &c, "A").await.state,
        ItemState::Done,
        "what was done stays done"
    );
    let (_, said) = call(&store, &c, json!({ "action": "list" })).await;
    assert_eq!(said, "Your work list is empty.");
    let (_, said) = call(&store, &c, json!({ "action": "list", "all": true })).await;
    assert!(said.contains("why: The person called it off."), "{said}");

    let (ok, said) = call(
        &store,
        &c,
        json!({ "action": "update", "id": goal.id.to_string(), "state": "open" }),
    )
    .await;
    assert!(ok, "{said}");
    let goal = titled(store.as_ref(), &c, "Ship A, B and C in order").await;
    assert_eq!(
        (goal.state, goal.evidence, goal.done_at),
        (ItemState::Open, None, None)
    );
}

pub(super) async fn what_is_refused_is_said(store: Arc<dyn BossStore>) {
    let c = conversation(store.as_ref()).await;
    let (_, _) = call(
        &store,
        &c,
        json!({ "action": "add", "kind": "goal", "title": "G", "tasks": [{ "title": "T" }] }),
    )
    .await;
    let goal = titled(store.as_ref(), &c, "G").await;
    let task = titled(store.as_ref(), &c, "T").await;
    for (input, says) in [
        (json!({ "action": "nope" }), "action is"),
        (json!({ "action": "add" }), "title"),
        (json!({ "action": "add", "title": "  " }), "can't be empty"),
        (
            json!({ "action": "add", "title": "x", "kind": "chore" }),
            "kind is",
        ),
        (
            json!({ "action": "add", "title": "x", "holder": "someone" }),
            "holder is",
        ),
        (
            json!({ "action": "add", "title": "x", "due_at": "at four" }),
            "due_at is",
        ),
        (
            json!({ "action": "add", "title": "x", "tasks": [{ "title": "y" }] }),
            "goal's",
        ),
        (
            json!({ "action": "add", "title": "x", "parent": Uuid::new_v4().to_string() }),
            "No item",
        ),
        (
            json!({ "action": "add", "title": "x".repeat(201) }),
            "at most 200",
        ),
        (
            json!({ "action": "update", "id": goal.id.to_string() }),
            "Say what changes",
        ),
        (json!({ "action": "update", "id": "seven" }), "its handle"),
        (
            json!({ "action": "update", "id": goal.id.to_string(), "parent": task.id.to_string() }),
            "under itself",
        ),
        (json!({ "action": "done" }), "Say which item"),
        (
            json!({ "action": "add", "title": "x", "tasks": (0..51).map(|n| json!({ "title": n.to_string() })).collect::<Vec<_>>() }),
            "tasks are a goal's",
        ),
        (
            json!({ "action": "add", "kind": "goal", "title": "x", "tasks": (0..51).map(|n| json!({ "title": n.to_string() })).collect::<Vec<_>>() }),
            "at most 50 tasks",
        ),
        (
            json!({ "action": "add", "title": "x", "watch": Uuid::new_v4().to_string() }),
            "No watch",
        ),
    ] {
        let (ok, said) = call(&store, &c, input.clone()).await;
        assert!(!ok && said.contains(says), "{input}: {said}");
    }
    let (ok, _) = call(
        &store,
        &c,
        json!({ "action": "update", "id": task.id.to_string(), "ticket": "DW-9" }),
    )
    .await;
    assert!(ok);
    let (ok, _) = call(
        &store,
        &c,
        json!({ "action": "update", "id": task.id.to_string(), "ticket": null }),
    )
    .await;
    assert!(ok);
    assert_eq!(
        titled(store.as_ref(), &c, "T").await.ticket,
        None,
        "null clears it"
    );

    let (ok, said) = call(
        &store,
        &c,
        json!({ "action": "add", "title": "  two\n lines  " }),
    )
    .await;
    assert!(ok, "{said}");
    titled(store.as_ref(), &c, "two lines").await;

    let (ok, _) = call(
        &store,
        &c,
        json!({ "action": "add", "title": "Q", "kind": "promise" }),
    )
    .await;
    assert!(ok);
    let q = titled(store.as_ref(), &c, "Q").await;
    let (ok, _) = call(
        &store,
        &c,
        json!({ "action": "done", "id": q.id.to_string() }),
    )
    .await;
    assert!(ok, "a promise is done without evidence");
    let (ok, said) = call(
        &store,
        &c,
        json!({ "action": "update", "id": q.id.to_string(), "kind": "task" }),
    )
    .await;
    assert!(
        !ok && said.contains("reopen it to change its kind"),
        "a done item's kind stays, so done's evidence rule holds: {said}"
    );
    let (ok, said) = call(
        &store,
        &c,
        json!({ "action": "drop", "id": q.id.to_string() }),
    )
    .await;
    assert!(!ok && said.contains("is done"), "{said}");
    assert_eq!(titled(store.as_ref(), &c, "Q").await.state, ItemState::Done);

    let (ok, _) = call(
        &store,
        &c,
        json!({ "action": "add", "kind": "goal", "title": "H", "tasks": [{ "title": "U" }] }),
    )
    .await;
    assert!(ok);
    let h = titled(store.as_ref(), &c, "H").await;
    let u = titled(store.as_ref(), &c, "U").await;
    let (ok, _) = call(
        &store,
        &c,
        json!({ "action": "done", "id": u.id.to_string(), "evidence": "merged" }),
    )
    .await;
    assert!(ok);
    let (ok, _) = call(
        &store,
        &c,
        json!({ "action": "done", "id": h.id.to_string(), "evidence": "all merged" }),
    )
    .await;
    assert!(ok);
    let (ok, said) = call(
        &store,
        &c,
        json!({ "action": "update", "id": u.id.to_string(), "state": "open" }),
    )
    .await;
    assert!(
        !ok && said.contains("“H” is done: reopen it first"),
        "nothing open stays under a closed goal: {said}"
    );
    let (ok, said) = call(
        &store,
        &c,
        json!({ "action": "update", "id": h.id.to_string(), "parent": u.id.to_string() }),
    )
    .await;
    assert!(!ok, "{said}");

    let other = conversation(store.as_ref()).await;
    let (ok, said) = call(
        &store,
        &other,
        json!({ "action": "done", "id": task.id.to_string(), "evidence": "x" }),
    )
    .await;
    assert!(
        !ok && said.contains("No item"),
        "another conversation's item: {said}"
    );
    let r = call_as(&store, "lattice", Some(c.id), json!({ "action": "list" })).await;
    assert!(!r.success, "another agent's conversation");
    let r = call_as(&store, "desk", None, json!({ "action": "list" })).await;
    assert!(!r.success, "a turn that isn't a boss conversation's");

    let full = conversation(store.as_ref()).await;
    for n in 0..OPEN_MAX - 1 {
        store
            .add_item(&item(full.id, &format!("item {n}"), None, n as i32))
            .await
            .unwrap();
    }
    let (ok, said) = call(
        &store,
        &full,
        json!({ "action": "add", "kind": "goal", "title": "G", "tasks": [{ "title": "T" }] }),
    )
    .await;
    assert!(!ok && said.contains("at most 200"), "{said}");
    let (ok, said) = call(
        &store,
        &full,
        json!({ "action": "add", "title": "the last one" }),
    )
    .await;
    assert!(ok, "{said}");
}

/// A time a couple of seconds from now, as the boss writes one, and a wait
/// until it has passed.
fn soon() -> (String, std::time::Duration) {
    (
        (Utc::now() + Duration::seconds(3)).to_rfc3339(),
        std::time::Duration::from_millis(3_200),
    )
}

pub(super) async fn a_due_item_comes_back_once(store: Arc<dyn BossStore>) {
    let c = conversation(store.as_ref()).await;
    let (ok, said) = call(
        &store,
        &c,
        json!({ "action": "add", "title": "x", "due_at": when(Utc::now() - Duration::minutes(1)) }),
    )
    .await;
    assert!(!ok && said.contains("passed"), "{said}");
    let (due, wait) = soon();
    let (ok, said) = call(
        &store,
        &c,
        json!({ "action": "add", "kind": "promise", "title": "Check the deploy", "due_at": due }),
    )
    .await;
    assert!(ok, "{said}");
    let (ok, _) = call(
        &store,
        &c,
        json!({ "action": "add", "title": "Later", "due_at": when(Utc::now() + Duration::hours(1)) }),
    )
    .await;
    assert!(ok);
    let item = titled(store.as_ref(), &c, "Check the deploy").await;
    assert!(told_due(&store).await.is_empty(), "not before its time");
    tokio::time::sleep(wait).await;

    let (one, two) = tokio::join!(told_due(&store), told_due(&store));
    let told: Vec<(Uuid, i64)> = one.into_iter().chain(two).collect();
    assert_eq!(told.len(), 1, "once, however many sweep: {told:?}");
    assert_eq!(told[0].0, c.id);
    assert!(told_due(&store).await.is_empty());
    let pending = store.pending(c.id, 40).await.unwrap();
    assert_eq!(pending.len(), 1);
    let n = &pending[0];
    assert_eq!(
        (n.notice.kind, n.state, n.notice.about.clone()),
        (
            NoticeKind::Due,
            NoticeState::Pending,
            Some(format!("item:{}", item.id))
        )
    );
    assert!(
        n.notice.text.contains("“Check the deploy”"),
        "{}",
        n.notice.text
    );

    let (due, wait) = soon();
    let (ok, _) = call(
        &store,
        &c,
        json!({ "action": "update", "id": item.id.to_string(), "due_at": due }),
    )
    .await;
    assert!(ok);
    tokio::time::sleep(wait).await;
    assert_eq!(
        told_due(&store).await.len(),
        1,
        "a new time comes back again"
    );

    let (due, wait) = soon();
    let (ok, _) = call(
        &store,
        &c,
        json!({ "action": "update", "id": item.id.to_string(), "due_at": due }),
    )
    .await;
    assert!(ok);
    let (ok, _) = call(
        &store,
        &c,
        json!({ "action": "done", "id": item.id.to_string() }),
    )
    .await;
    assert!(ok, "a promise is done without evidence");
    tokio::time::sleep(wait).await;
    assert!(
        told_due(&store).await.is_empty(),
        "a closed item never comes back"
    );
}

#[tokio::test]
async fn a_piece_of_work_is_named_apart_from_its_title_and_renamed() {
    let store: Arc<dyn BossStore> = Arc::new(MemoryBossStore::default());
    let c = conversation(store.as_ref()).await;
    let (ok, said) = call(
        &store,
        &c,
        json!({ "action": "add", "title": "Make the   nightly export faster", "name": "Faster\n export" }),
    )
    .await;
    assert!(ok, "{said}");
    let added = titled(store.as_ref(), &c, "Make the nightly export faster").await;
    assert_eq!(added.name.as_deref(), Some("Faster export"), "on one line");
    assert_eq!(name_of(&added), "Faster export");

    let (ok, said) = call(
        &store,
        &c,
        json!({ "action": "update", "id": handle(added.id), "name": "x".repeat(NAME_MAX + 1) }),
    )
    .await;
    assert_eq!(
        (ok, said.as_str()),
        (false, "name is at most 60 characters.")
    );
    let (ok, said) = call(
        &store,
        &c,
        json!({ "action": "update", "id": handle(added.id), "name": "Export speed" }),
    )
    .await;
    assert!(ok && said.contains("named Export speed"), "{said}");
    let renamed = store.item(added.id).await.unwrap().unwrap();
    assert_eq!(
        (renamed.name.as_deref(), renamed.title.as_str()),
        (Some("Export speed"), "Make the nightly export faster")
    );

    let (ok, said) = call(
        &store,
        &c,
        json!({ "action": "update", "id": handle(added.id), "name": null }),
    )
    .await;
    assert!(ok, "{said}");
    let unnamed = store.item(added.id).await.unwrap().unwrap();
    assert_eq!(unnamed.name, None);
    assert_eq!(name_of(&unnamed), "Make the nightly export faster");
    assert_eq!(
        name_of(&WorkItem {
            title: "y".repeat(100),
            ..unnamed
        })
        .chars()
        .count(),
        48,
        "an unnamed one is shown by the start of its title"
    );
}

#[test]
fn a_name_is_a_few_words_on_one_line() {
    assert_eq!(
        work_name("  Slow\n  export "),
        Ok("Slow export".to_string())
    );
    assert_eq!(
        work_name(" \n "),
        Err("name it in a few words (name).".to_string())
    );
    assert_eq!(work_name(&"x".repeat(NAME_MAX)), Ok("x".repeat(NAME_MAX)));
    assert_eq!(
        work_name(&"x".repeat(NAME_MAX + 1)),
        Err("name is at most 60 characters.".to_string())
    );
}

#[tokio::test]
async fn a_session_started_for_the_persons_request_names_it_once_and_keeps_its_title() {
    let store: Arc<dyn BossStore> = Arc::new(MemoryBossStore::default());
    let c = conversation(store.as_ref()).await;
    store.begin_turn(c.id).await.unwrap();
    let c = store.conversation(c.id).await.unwrap().unwrap();
    let words = "Fix the flaky login test, it fails on CI.";
    let seq = store
        .record(&NewNotice {
            conversation: c.id,
            kind: NoticeKind::Person,
            source: "desk".into(),
            about: None,
            dedupe: "dm:m1".into(),
            text: words.into(),
            at: Utc::now().trunc_subsecs(6),
            digest: None,
        })
        .await
        .unwrap()
        .unwrap();
    store.give(c.id, &[seq], &c.latest_turn()).await.unwrap();
    let given: Vec<Notice> = store
        .person_words(c.id, Utc::now() - Duration::hours(1))
        .await
        .unwrap();
    asks::track(store.as_ref(), &c, &given).await.unwrap();
    let ask = asks::ask_id(c.id, "dm:m1");

    for unnamed in [None, Some("  ")] {
        assert_eq!(
            asks::named_for_start(store.as_ref(), &c, unnamed).await,
            Err(asks::UNNAMED.to_string()),
            "{unnamed:?}"
        );
    }
    assert_eq!(
        asks::named_for_start(store.as_ref(), &c, Some("x".repeat(NAME_MAX + 1).as_str())).await,
        Err("Not started: name is at most 60 characters.".to_string())
    );
    assert_eq!(store.item(ask).await.unwrap().unwrap().name, None);

    asks::named_for_start(store.as_ref(), &c, Some("Flaky login test"))
        .await
        .unwrap();
    let named = store.item(ask).await.unwrap().unwrap();
    assert_eq!(
        (named.name.as_deref(), named.title.as_str()),
        (Some("Flaky login test"), words),
        "named, their words its title still"
    );
    asks::named_for_start(store.as_ref(), &c, None)
        .await
        .unwrap();
    asks::named_for_start(store.as_ref(), &c, Some("Another name"))
        .await
        .unwrap();
    assert_eq!(
        store.item(ask).await.unwrap().unwrap().name.as_deref(),
        Some("Flaky login test"),
        "a named request needs no name again, and keeps its own"
    );

    let quiet = conversation(store.as_ref()).await;
    assert_eq!(
        asks::named_for_start(store.as_ref(), &quiet, None).await,
        Ok(()),
        "a start for no request of theirs needs no name"
    );
}

/// The person's words to `c`, as their DM gives them, given to a turn.
async fn asked(store: &dyn BossStore, c: &Conversation, id: &str, words: &str) -> WorkItem {
    let seq = store
        .record(&NewNotice {
            conversation: c.id,
            kind: NoticeKind::Person,
            source: "desk".into(),
            about: None,
            dedupe: format!("dm:{id}"),
            text: words.into(),
            at: Utc::now().trunc_subsecs(6),
            digest: None,
        })
        .await
        .unwrap()
        .unwrap();
    let given = store.pending(c.id, 40).await.unwrap();
    let given: Vec<Notice> = given.into_iter().filter(|n| n.seq == seq).collect();
    asks::track(store, c, &given).await.unwrap();
    asks::track(store, c, &given).await.unwrap();
    store
        .item(asks::ask_id(c.id, &format!("dm:{id}")))
        .await
        .unwrap()
        .expect("their words are an ask on the list")
}

/// The 14 Dec shape: the person asks for a clean-up and the boss's turn
/// ends with it open and nothing it waits on.
pub(super) async fn an_ask_left_open_comes_back_until_the_person_is_told(
    store: Arc<dyn BossStore>,
) {
    let c = conversation(store.as_ref()).await;
    let ask = asked(
        store.as_ref(),
        &c,
        "m1",
        "ok cancel ACM-464\nand close duplicates and stale ones after checking",
    )
    .await;
    assert_eq!(
        (ask.kind, ask.state, &ask.holder, ask.title.as_str()),
        (
            ItemKind::Ask,
            ItemState::Open,
            &Holder::Boss,
            "ok cancel ACM-464"
        )
    );
    assert!(ask.detail.contains("close duplicates"), "{}", ask.detail);
    assert_eq!(
        store.items(c.id, false).await.unwrap().len(),
        1,
        "one ask however often its words are given"
    );

    let mut times_back = 0;
    loop {
        let stuck = asks::after_turn(store.as_ref(), &c).await.unwrap();
        let ask = store.item(ask.id).await.unwrap().unwrap();
        if times_back == asks::CARRIES_MAX {
            assert_eq!(stuck, std::slice::from_ref(&ask));
            assert_eq!(
                (ask.state, &ask.holder),
                (ItemState::Open, &Holder::Boss),
                "the boss's until the person is told"
            );
            let words = asks::stuck(&ask);
            assert!(
                words.contains("“ok cancel ACM-464”") && words.contains("came back to it 3 times"),
                "{words}"
            );
            let swept = asks::tell_carried(store.as_ref(), 10, &HashSet::new())
                .await
                .unwrap();
            assert!(swept.told.is_empty(), "the boss is given it no more");
            assert_eq!(swept.given_up, [(c.id, ask.id)]);
            let again = asks::after_turn(store.as_ref(), &c).await.unwrap();
            assert_eq!(
                asks::stuck_event(&again[0]),
                asks::stuck_event(&ask),
                "one telling, however often it is tried"
            );
            assert!(asks::left_to_person(store.as_ref(), &ask).await.unwrap());
            assert!(!asks::left_to_person(store.as_ref(), &ask).await.unwrap());
            let ask = store.item(ask.id).await.unwrap().unwrap();
            assert_eq!(
                (ask.state, &ask.holder, ask.carries, ask.carry_at),
                (ItemState::Waiting, &Holder::Person, 0, None)
            );
            assert!(ask.waits_on.is_some_and(|w| w.contains("3 times")));
            break;
        }
        assert!(stuck.is_empty());
        let owed = ask.carry_at.expect("owed back to the boss");
        let wait = owed - store.now().await.unwrap();
        assert!(
            wait > Duration::minutes(4_i64.pow(times_back as u32)) - Duration::seconds(5),
            "further apart each time: {wait}"
        );
        assert!(
            asks::after_turn(store.as_ref(), &c)
                .await
                .unwrap()
                .is_empty()
                && store.item(ask.id).await.unwrap().unwrap().carry_at == Some(owed),
            "a turn that ends meanwhile leaves its time as it is"
        );
        store.fire_carry(ask.id, owed, None).await.unwrap();
        store
            .carry(ask.id, Utc::now().trunc_subsecs(6) - Duration::seconds(1))
            .await
            .unwrap();
        let (one, two) = tokio::join!(told_carried(&store), told_carried(&store));
        let told: Vec<(Uuid, i64)> = one.into_iter().chain(two).collect();
        assert_eq!(told.len(), 1, "once, however many sweep: {told:?}");
        times_back += 1;
        let back = store.pending(c.id, 40).await.unwrap();
        let back = back.last().unwrap();
        assert_eq!(
            (back.notice.kind, back.notice.about.clone()),
            (NoticeKind::CarryOn, Some(format!("item:{}", ask.id)))
        );
        assert!(
            back.notice
                .text
                .contains("The words you end this turn with reach no one"),
            "a turn a notice starts is told its closing words reach no one: {}",
            back.notice.text
        );
        assert!(
            back.notice.text.contains("ok cancel ACM-464")
                && back.notice.text.contains("close duplicates")
                && back.notice.text.contains(&format!("Time {times_back} of")),
            "{}",
            back.notice.text
        );
    }
    assert!(
        asks::after_turn(store.as_ref(), &c)
            .await
            .unwrap()
            .is_empty(),
        "told once: it waits on the person now"
    );
    let (ok, said) = call(
        &store,
        &c,
        json!({ "action": "update", "id": handle(ask.id), "state": "doing", "holder": "boss", "waits_on": null }),
    )
    .await;
    assert!(ok, "{said}");
    assert!(
        asks::after_turn(store.as_ref(), &c)
            .await
            .unwrap()
            .is_empty(),
        "taken back by the boss, it is never said stuck again at once"
    );
    let afresh = store.item(ask.id).await.unwrap().unwrap();
    assert_eq!(afresh.carries, 0);
    let owed = afresh.carry_at.expect("it comes back afresh");
    assert!(owed - store.now().await.unwrap() <= Duration::minutes(1));
    store.fire_carry(ask.id, owed, None).await.unwrap();

    store
        .carry(ask.id, Utc::now().trunc_subsecs(6) - Duration::seconds(1))
        .await
        .unwrap();
    store.pause(c.id, PauseWhy::Stop, None).await.unwrap();
    assert!(
        told_carried(&store).await.is_empty(),
        "a paused conversation is carried nothing"
    );
    store.resume(c.id, &[PauseWhy::Stop]).await.unwrap();
    assert_eq!(
        told_carried(&store).await.len(),
        1,
        "it comes back once the pause is lifted"
    );

    let phone = Uuid::new_v4();
    let mark = theirs_mark(Some(phone), "m9");
    let theirs = asked(store.as_ref(), &c, &mark, "and the docs?").await;
    let due = Utc::now().trunc_subsecs(6) - Duration::seconds(1);
    store.carry(theirs.id, due).await.unwrap();
    let told = told_carried(&store).await;
    let seqs: Vec<i64> = told.iter().map(|(_, seq)| *seq).collect();
    let pending = store.pending(c.id, 40).await.unwrap();
    let back: Vec<_> = pending
        .iter()
        .filter(|n| seqs.contains(&n.seq))
        .map(|n| (n.notice.about.clone(), n.phone))
        .collect();
    assert_eq!(
        back,
        [(Some(format!("item:{}", theirs.id)), Some(phone))],
        "what a phone asked comes back as that phone's"
    );

    let thanks = asked(store.as_ref(), &c, "m2", "thanks").await;
    store
        .carry(
            thanks.id,
            Utc::now().trunc_subsecs(6) - Duration::seconds(1),
        )
        .await
        .unwrap();
    asks::answered(store.as_ref(), &c, "dm:m2", "Reacted 👍")
        .await
        .unwrap();
    assert!(
        told_carried(&store).await.is_empty(),
        "an ask answered before its time is let be"
    );
    let thanks = store.item(thanks.id).await.unwrap().unwrap();
    assert_eq!(
        (thanks.state, thanks.carries, thanks.carry_at),
        (ItemState::Done, 0, None)
    );

    for (id, held) in [
        (
            "m3",
            json!({ "state": "waiting", "waits_on": "ACM-10's review" }),
        ),
        (
            "m4",
            json!({ "holder": format!("session:{}", Uuid::new_v4()) }),
        ),
    ] {
        let ask = asked(store.as_ref(), &c, id, "fix it").await;
        let mut input = json!({ "action": "update", "id": handle(ask.id) });
        input
            .as_object_mut()
            .unwrap()
            .extend(held.as_object().unwrap().clone());
        let (ok, said) = call(&store, &c, input).await;
        assert!(ok, "{said}");
        asks::after_turn(store.as_ref(), &c).await.unwrap();
        assert_eq!(
            store.item(ask.id).await.unwrap().unwrap().carry_at,
            None,
            "an ask with what it waits on said never comes back"
        );
    }
}

/// The 14 Dec shape: the boss tells the person its progress and its turn
/// ends. Only its saying it is done closes their asks.
pub(super) async fn an_ask_is_closed_only_when_the_boss_says_it_is_done(store: Arc<dyn BossStore>) {
    let c = conversation(store.as_ref()).await;
    let begun = store.begin_turn(c.id).await.unwrap();
    let turn = crate::boss::newer_word::turn_id(c.id, begun);
    for (id, words, give) in [
        ("m1", "is the reporting work finished now?", turn.clone()),
        ("m2", "and the release?", format!("{turn}:1")),
        ("m3", "start the Backlog sweep", turn.clone()),
        ("m4", "from an earlier turn", format!("{turn}0")),
        ("m5", "review the pull request", turn.clone()),
    ] {
        let seq = store
            .record(&NewNotice {
                conversation: c.id,
                kind: NoticeKind::Person,
                source: "desk".into(),
                about: None,
                dedupe: format!("dm:{id}"),
                text: words.into(),
                at: Utc::now().trunc_subsecs(6),
                digest: None,
            })
            .await
            .unwrap()
            .unwrap();
        store.give(c.id, &[seq], &give).await.unwrap();
    }
    let given: Vec<Notice> = store
        .person_words(c.id, Utc::now() - Duration::hours(1))
        .await
        .unwrap();
    asks::track(store.as_ref(), &c, &given).await.unwrap();
    let ask = |id: &str| asks::ask_id(c.id, &format!("dm:{id}"));
    let sweep = store.item(ask("m3")).await.unwrap().unwrap();
    store
        .save_item(&WorkItem {
            state: ItemState::Doing,
            ..sweep
        })
        .await
        .unwrap();
    let review = store.item(ask("m5")).await.unwrap().unwrap();
    store
        .save_item(&WorkItem {
            state: ItemState::Doing,
            holder: Holder::Session(Uuid::new_v4()),
            ..review
        })
        .await
        .unwrap();

    let c = store.conversation(c.id).await.unwrap().unwrap();
    assert_eq!(
        asks::told_with(store.as_ref(), &c, "Told the person.".into(), false, None).await,
        "Told the person.",
        "progress closes nothing"
    );
    assert!(asks::after_turn(store.as_ref(), &c)
        .await
        .unwrap()
        .is_empty());
    for (id, owed) in [
        ("m1", true),
        ("m2", true),
        ("m3", true),
        ("m4", true),
        ("m5", false),
    ] {
        let item = store.item(ask(id)).await.unwrap().unwrap();
        assert!(item.state.is_open(), "{id}");
        assert_eq!(
            item.carry_at.is_some(),
            owed,
            "{id}: left open after progress, it comes back unless a session holds it"
        );
    }

    let said = asks::told_with(store.as_ref(), &c, "Told the person.".into(), true, None).await;
    assert!(
        said.starts_with("Told the person. Closed as answered: ask ")
            && [ask("m1"), ask("m2"), ask("m3")]
                .iter()
                .all(|id| said.contains(&handle(*id))),
        "{said}"
    );
    for (id, state) in [
        ("m1", ItemState::Done),
        ("m2", ItemState::Done),
        ("m3", ItemState::Done),
        ("m4", ItemState::Open),
        ("m5", ItemState::Doing),
    ] {
        assert_eq!(
            store.item(ask(id)).await.unwrap().unwrap().state,
            state,
            "{id}: of this turn and held by the boss, of another turn, or a session's"
        );
    }
    assert_eq!(
        asks::told_with(store.as_ref(), &c, "Told the person.".into(), true, None).await,
        "Told the person.",
        "closed once"
    );
}

/// The 19 Dec shape: the boss closed the person's ask as answered though
/// its answer never reached them. Only a reply that reached them where they
/// asked, after they asked, lets it close.
pub(super) async fn an_ask_closes_only_once_a_reply_reached_the_person(store: Arc<dyn BossStore>) {
    let c = conversation(store.as_ref()).await;
    let ask = asked(store.as_ref(), &c, "m1", "draw me the work by status").await;
    let done = |ask: &WorkItem| json!({ "action": "done", "id": handle(ask.id) });
    let (ok, said) = call(&store, &c, done(&ask)).await;
    assert!(!ok && said == asks::UNREPLIED, "{said}");
    assert!(
        said.contains("with crew.tell_person") && said.contains("Only in a turn given their words"),
        "a turn without their words is never told its closing words reach them: {said}"
    );
    assert!(store.item(ask.id).await.unwrap().unwrap().state.is_open());

    asks::replied(store.as_ref(), &c, Some("p-1"))
        .await
        .unwrap();
    let (ok, said) = call(&store, &c, done(&ask)).await;
    assert!(!ok, "a reply in another thread isn't one to them: {said}");

    asks::told_with(
        store.as_ref(),
        &c,
        "Told the person.".into(),
        false,
        Some(crate::boss::person::DM),
    )
    .await;
    let replied = store.item(ask.id).await.unwrap().unwrap();
    assert!(
        replied.replied_at.is_some(),
        "a word of progress is a reply"
    );
    let (ok, said) = call(&store, &c, done(&ask)).await;
    assert!(ok, "{said}");
    assert_eq!(
        store.item(ask.id).await.unwrap().unwrap().state,
        ItemState::Done
    );

    let later = asked(store.as_ref(), &c, "m2", "and the epics?").await;
    assert_eq!(
        later.replied_at, None,
        "a reply before they asked isn't one"
    );
    let (ok, _) = call(&store, &c, done(&later)).await;
    assert!(!ok);
    let (ok, said) = call(
        &store,
        &c,
        json!({ "action": "drop", "id": handle(later.id), "why": "they took it back" }),
    )
    .await;
    assert!(ok, "dropping one asks no reply: {said}");

    let (ok, _) = call(
        &store,
        &c,
        json!({ "action": "add", "kind": "ask", "title": "ask Sam for access" }),
    )
    .await;
    assert!(ok);
    let own = titled(store.as_ref(), &c, "ask Sam for access").await;
    let (ok, said) = call(&store, &c, done(&own)).await;
    assert!(
        ok,
        "an ask the boss made itself owes the person no reply: {said}"
    );
}

/// The asks one sweep brings back, skipping nothing.
async fn told_carried(store: &Arc<dyn BossStore>) -> Vec<(Uuid, i64)> {
    asks::tell_carried(store.as_ref(), 10, &HashSet::new())
        .await
        .unwrap()
        .told
}

/// An ask of `c`'s replied to by a turn that left the sessions `sessions`
/// at work, waiting on them ([`asks::wait_on_work`]).
async fn waiting_on(
    store: &dyn BossStore,
    c: &Conversation,
    id: &str,
    sessions: &[String],
) -> WorkItem {
    let ask = asked(store, c, id, "is the nightly build green?").await;
    store
        .replied(&[ask.id], store.now().await.unwrap())
        .await
        .unwrap();
    let replied = store.item(ask.id).await.unwrap().unwrap();
    asks::wait_on_work(store, &[replied], sessions)
        .await
        .unwrap();
    store.item(ask.id).await.unwrap().unwrap()
}

/// The notice `heard_by` is given that session `of`, as named, did `kind`.
async fn ended(store: &dyn BossStore, heard_by: Uuid, kind: NoticeKind, of: &str) -> Vec<Notice> {
    let seq = store
        .record(&NewNotice {
            conversation: heard_by,
            kind,
            source: "crew".into(),
            about: Some(format!("session:{of}")),
            dedupe: format!("end:{of}:{}", Uuid::new_v4()),
            text: "A session finished its turn.".into(),
            at: store.now().await.unwrap(),
            digest: None,
        })
        .await
        .unwrap()
        .unwrap();
    store
        .pending(heard_by, 40)
        .await
        .unwrap()
        .into_iter()
        .filter(|n| n.seq == seq)
        .collect()
}

/// DW-1302 §7.2: answered stays answered. A request replied to by a turn
/// that left a session at work isn't given back to the boss while it runs.
/// Once a turn of the family hears that session's turn end, fail or ask,
/// named however it was, the request waits on nothing before that turn
/// runs, so its reply closes it, and is owed back when it was due should
/// the turn never end; once the turn ends it comes back in its time, when
/// the person wasn't told since. Another session's end changes nothing,
/// and each end releases it once. One with no reply comes back as ever.
pub(super) async fn a_replied_ask_comes_back_only_once_its_work_ends_unanswered(
    store: Arc<dyn BossStore>,
) {
    let c = conversation(store.as_ref()).await;
    let watch = store
        .ensure_watch(Uuid::new_v4(), &c, "watch-row")
        .await
        .unwrap();
    let session = Uuid::new_v4();
    let waiting = waiting_on(store.as_ref(), &c, "m1", &[session.to_string()]).await;
    let unreplied = asked(store.as_ref(), &c, "m2", "and are the docs up?").await;
    asks::after_turn(store.as_ref(), &c).await.unwrap();
    assert!(
        store
            .item(waiting.id)
            .await
            .unwrap()
            .unwrap()
            .carry_at
            .is_none(),
        "not given back while it runs"
    );
    assert!(
        waiting.due_at.unwrap() - store.now().await.unwrap() > Duration::minutes(60),
        "due after the longest wait should it never end"
    );
    assert!(
        !asks::closed_by_reply(&c, &waiting),
        "no reply closes it yet"
    );
    assert!(
        store
            .item(unreplied.id)
            .await
            .unwrap()
            .unwrap()
            .carry_at
            .unwrap()
            - store.now().await.unwrap()
            < Duration::minutes(2),
        "one with no reply comes back as ever"
    );

    let other = ended(
        store.as_ref(),
        watch.id,
        NoticeKind::TurnEnd,
        &Uuid::new_v4().to_string(),
    )
    .await;
    assert!(asks::work_ended(store.as_ref(), &watch, &other)
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        store.item(waiting.id).await.unwrap().unwrap().waits_on,
        waiting.waits_on,
        "another session's end changes nothing"
    );

    let named = format!("claude/{}", session.to_string().to_uppercase());
    let asked_of = ended(store.as_ref(), watch.id, NoticeKind::Asked, &named).await;
    let released = asks::work_ended(store.as_ref(), &watch, &asked_of)
        .await
        .unwrap();
    assert_eq!(
        released.len(),
        1,
        "its session asked something, however named"
    );
    let back = store.item(waiting.id).await.unwrap().unwrap();
    assert_eq!((back.waits_on.as_deref(), back.due_at), (None, None));
    assert_eq!(
        back.carry_at, waiting.due_at,
        "owed when it was due, should the turn never end"
    );
    assert!(
        asks::closed_by_reply(&c, &back),
        "the turn that heard it closes it by its reply"
    );
    assert!(
        asks::work_ended(store.as_ref(), &watch, &asked_of)
            .await
            .unwrap()
            .is_empty(),
        "once, the end heard again"
    );

    let untold = |_: &WorkItem, _: DateTime<Utc>| false;
    asks::settle(store.as_ref(), &released, &untold)
        .await
        .unwrap();
    let owed = store.item(waiting.id).await.unwrap().unwrap();
    assert!(owed.state.is_open());
    assert!(
        owed.carry_at.unwrap() - store.now().await.unwrap() < Duration::minutes(2),
        "unanswered and untold: back in its time"
    );
}

/// DW-1302 §7.2: a request whose work ended and whose person was told of it
/// since its wait began, by Watch as much as main, is closed as replied,
/// never given back to be told again; nor is one the turn that heard the
/// end answered. One whose other session still runs is never closed, and
/// one whose hearing turn was never kept waits on its work again, so the
/// end given again releases it again.
pub(super) async fn a_replied_ask_whose_person_heard_its_work_end_is_closed(
    store: Arc<dyn BossStore>,
) {
    use workforce_common::channels::desk::DeskMark;
    use workforce_common::channels::DESK_CHANNEL;
    use workforce_common::session::{
        InMemorySessionStore, MessageRole, SessionMessage, SessionStore,
    };
    let sessions = InMemorySessionStore::new();
    let person = format!("person-{}", Uuid::new_v4().simple());
    let dm = sessions
        .get_or_create(DESK_CHANNEL, &person, "desk")
        .unwrap();
    let c = store
        .ensure(dm.id.parse().unwrap(), &BossKey::main("desk", person))
        .await
        .unwrap();
    let watch = store
        .ensure_watch(Uuid::new_v4(), &c, "watch-row")
        .await
        .unwrap();
    let [one, two, three, four] = [(); 4].map(|_| Uuid::new_v4().to_string());
    let told_of = waiting_on(store.as_ref(), &c, "m1", std::slice::from_ref(&one)).await;
    let still = waiting_on(store.as_ref(), &c, "m2", &[one.clone(), two]).await;
    let answered = waiting_on(store.as_ref(), &c, "m3", std::slice::from_ref(&three)).await;

    let end = ended(store.as_ref(), watch.id, NoticeKind::TurnEnd, &one).await;
    let released = asks::work_ended(store.as_ref(), &watch, &end)
        .await
        .unwrap();
    assert_eq!(released.len(), 2);
    let finished = SessionMessage {
        id: Uuid::new_v4().to_string(),
        role: MessageRole::Assistant,
        content: "The nightly build finished green.".into(),
        timestamp: Utc::now(),
        desk: Some(DeskMark {
            told: true,
            turn: Some(format!("{}:1", watch.id)),
            ..DeskMark::default()
        }),
        ..SessionMessage::user("", None, None, None)
    };
    crate::boss::dm::keep_once(&sessions, c.id, &finished).unwrap();
    let told = |ask: &WorkItem, since: DateTime<Utc>| {
        crate::boss::dm::told_since(&sessions, &c, asks::thread(ask).as_deref(), since)
    };
    asks::settle(store.as_ref(), &released, &told)
        .await
        .unwrap();
    let closed = store.item(told_of.id).await.unwrap().unwrap();
    assert_eq!(
        (closed.state, closed.evidence.as_deref()),
        (ItemState::Done, Some(asks::REPLIED)),
        "the person heard: closed as replied"
    );
    assert!(
        store.item(still.id).await.unwrap().unwrap().state.is_open(),
        "its other session still runs: never closed"
    );

    let heard = ended(store.as_ref(), c.id, NoticeKind::Failed, &three).await;
    let released = asks::work_ended(store.as_ref(), &c, &heard).await.unwrap();
    let replied_to = store.item(answered.id).await.unwrap().unwrap();
    assert!(
        asks::closed_by_reply(&c, &replied_to),
        "released before the turn that heard it runs, its reply closes it"
    );
    asks::told_naming(
        store.as_ref(),
        &c,
        "The run failed on a flaky test; rerunning it.".into(),
        true,
        None,
        &[answered.id],
    )
    .await;
    let untold = |_: &WorkItem, _: DateTime<Utc>| false;
    asks::settle(store.as_ref(), &released, &untold)
        .await
        .unwrap();
    assert_eq!(
        store.item(answered.id).await.unwrap().unwrap().state,
        ItemState::Done,
        "closed by the reply of the turn that heard it, it is let be"
    );

    let unkept = waiting_on(store.as_ref(), &c, "m4", std::slice::from_ref(&four)).await;
    let heard = ended(store.as_ref(), c.id, NoticeKind::TurnEnd, &four).await;
    let released = asks::work_ended(store.as_ref(), &c, &heard).await.unwrap();
    asks::unrelease(store.as_ref(), &released).await.unwrap();
    let again = store.item(unkept.id).await.unwrap().unwrap();
    assert_eq!(
        (again.waits_on, again.due_at, again.carry_at),
        (unkept.waits_on, unkept.due_at, None),
        "its hearing turn never kept: waiting on its work as it was"
    );
    assert_eq!(
        asks::work_ended(store.as_ref(), &c, &heard).await.unwrap(),
        released,
        "the end given again releases it again"
    );
}

/// DW-1302 §7.2: a request whose work is never heard to end is released
/// when it was due, with no due notice of its own, and comes back to the
/// boss from then on as any, given up on its most times back.
pub(super) async fn a_replied_ask_whose_work_never_ends_comes_back_when_due(
    store: Arc<dyn BossStore>,
) {
    let c = conversation(store.as_ref()).await;
    let ask = asked(store.as_ref(), &c, "m1", "is the nightly build green?").await;
    store
        .replied(&[ask.id], store.now().await.unwrap())
        .await
        .unwrap();
    let waits_on = format!(
        "the work your reply to them left going on, in session {}",
        Uuid::new_v4()
    );
    let due = Utc::now().trunc_subsecs(6) - Duration::seconds(1);
    assert!(store.wait_on_work(ask.id, &waits_on, due).await.unwrap());
    let swept = tell_due(store.as_ref(), 100, &HashSet::new())
        .await
        .unwrap();
    assert!(
        swept.told.iter().all(|(of, _)| *of != c.id) && swept.failed.is_empty(),
        "no due notice: {swept:?}"
    );
    let released = store.item(ask.id).await.unwrap().unwrap();
    assert_eq!((released.waits_on, released.due_at), (None, None));
    assert!(released.carry_at.is_some_and(|at| at <= Utc::now()));
    assert!(store
        .pending(c.id, 40)
        .await
        .unwrap()
        .iter()
        .all(|n| n.notice.kind != NoticeKind::Due));

    assert_eq!(told_carried(&store).await.len(), 1, "back to main now");
    for _ in 1..asks::CARRIES_MAX {
        store
            .carry(ask.id, Utc::now().trunc_subsecs(6) - Duration::seconds(1))
            .await
            .unwrap();
        assert_eq!(told_carried(&store).await.len(), 1);
    }
    let stuck = asks::after_turn(store.as_ref(), &c).await.unwrap();
    assert_eq!(
        stuck.iter().map(|a| a.id).collect::<Vec<_>>(),
        [ask.id],
        "given up as ever, for the person to be told"
    );
}

/// The turn given to answer the person's words a turn heard and left
/// unanswered closes their asks when it says it is done, though the words
/// were given to the turn before it.
pub(super) async fn the_turn_answering_for_an_unanswered_one_closes_its_asks(
    store: Arc<dyn BossStore>,
) {
    use crate::boss::closing::BossTurn;
    use crate::boss::newer_word::turn_id;
    let c = conversation(store.as_ref()).await;
    let first = turn_id(c.id, store.begin_turn(c.id).await.unwrap());
    let ask = asked(store.as_ref(), &c, "m1", "is the release out?").await;
    let given: Vec<i64> = store
        .person_words(c.id, Utc::now() - Duration::hours(1))
        .await
        .unwrap()
        .iter()
        .map(|n| n.seq)
        .collect();
    store.give(c.id, &given, &first).await.unwrap();
    let again = turn_id(c.id, store.begin_turn(c.id).await.unwrap());
    let c = store.conversation(c.id).await.unwrap().unwrap();
    assert_eq!(
        asks::told_with(store.as_ref(), &c, "Told the person.".into(), true, None).await,
        "Told the person.",
        "a turn of its own answers only its own"
    );

    let unanswered = BossTurn::new(first, &[]);
    let (in_turn, of) = (Arc::clone(&store), c.clone());
    let said = crate::boss::hands::within_boss_turn(
        Some(BossTurn::answering_for(
            again,
            &unanswered,
            vec!["dm:m1".into()],
        )),
        async move {
            asks::told_with(in_turn.as_ref(), &of, "Told the person.".into(), true, None).await
        },
    )
    .await;
    assert!(said.contains(&handle(ask.id)), "{said}");
    assert_eq!(
        store.item(ask.id).await.unwrap().unwrap().state,
        ItemState::Done
    );
}

/// The 11 Dec shape: the classic boss's 375 open items brought over, past
/// what a list keeps of the boss's own.
pub(super) async fn a_full_imported_list_never_blocks_an_ask(store: Arc<dyn BossStore>) {
    let c = conversation(store.as_ref()).await;
    for n in 0..OPEN_MAX + 175 {
        store
            .add_item(&WorkItem {
                source: Some(format!("open_item:{n}")),
                ..item(c.id, &format!("classic {n}"), None, n as i32)
            })
            .await
            .unwrap();
    }
    let ask = asked(store.as_ref(), &c, "m1", "clean up the Todo board").await;
    assert!(ask.state.is_open(), "the person's ask is kept");
    let (ok, said) = call(
        &store,
        &c,
        json!({ "action": "add", "kind": "goal", "title": "Sweep the board", "parent": handle(ask.id), "tasks": [{ "title": "Duplicates" }] }),
    )
    .await;
    assert!(ok && !said.contains("Space is short"), "{said}");

    for n in 2..SPACE_SHORT {
        store
            .add_item(&item(c.id, &format!("own {n}"), None, n as i32))
            .await
            .unwrap();
    }
    let (ok, said) = call(&store, &c, json!({ "action": "add", "title": "one more" })).await;
    assert!(
        ok && said.contains(&format!(
            "Space is short: {} of the {OPEN_MAX}",
            SPACE_SHORT + 1
        )),
        "{said}"
    );
    assert!(
        regiven(&store.items(c.id, false).await.unwrap()).contains("Space is short"),
        "the index says it too"
    );
    for n in SPACE_SHORT + 1..OPEN_MAX {
        store
            .add_item(&item(c.id, &format!("own {n}"), None, n as i32))
            .await
            .unwrap();
    }
    let (ok, said) = call(&store, &c, json!({ "action": "add", "title": "past it" })).await;
    assert!(
        !ok && said.contains("at most 200") && said.contains("asks are kept"),
        "{said}"
    );
    let later = asked(store.as_ref(), &c, "m2", "and the Backlog too").await;
    assert!(
        later.state.is_open(),
        "an ask is kept however full the list"
    );
}

/// The due notices one sweep records, skipping nothing.
async fn told_due(store: &Arc<dyn BossStore>) -> Vec<(Uuid, i64)> {
    tell_due(store.as_ref(), 10, &HashSet::new())
        .await
        .unwrap()
        .told
}

pub(super) async fn the_list_is_given_again_as_an_index(store: Arc<dyn BossStore>) {
    let c = conversation(store.as_ref()).await;
    let (ok, _) = call(&store, &c, json!({ "action": "add", "kind": "goal", "title": "G", "tasks": [{ "title": "A" }, { "title": "B" }] })).await;
    assert!(ok);
    let (ok, _) = call(&store, &c, json!({ "action": "add", "title": "Gone" })).await;
    assert!(ok);
    let a = titled(store.as_ref(), &c, "A").await;
    let gone = titled(store.as_ref(), &c, "Gone").await;
    call(
        &store,
        &c,
        json!({ "action": "done", "id": a.id.to_string(), "evidence": "merged" }),
    )
    .await;
    call(
        &store,
        &c,
        json!({ "action": "drop", "id": gone.id.to_string() }),
    )
    .await;

    let block = regiven(&store.items(c.id, false).await.unwrap());
    assert!(block.starts_with(INDEX), "{block}");
    let goal = titled(store.as_ref(), &c, "G").await;
    let b = titled(store.as_ref(), &c, "B").await;
    for shown in [
        format!("- {} [open] G · you · 1 closed", handle(goal.id)),
        format!("  - {} [open] B · you", handle(b.id)),
        "1 closed item under no open item".to_string(),
    ] {
        assert!(block.contains(&shown), "{shown}: {block}");
    }
    assert!(
        !block.contains(&handle(a.id)) && !block.contains("Gone") && !block.contains("[done]"),
        "never a closed item: {block}"
    );
}

#[test]
fn what_came_from_classic_and_went_untouched_is_archived_with_why() {
    let now = Utc::now().trunc_subsecs(6);
    let c = Uuid::new_v4();
    let at = |days: i64| now - Duration::days(days);
    let classic =
        |source: &str, kind: ItemKind, holder: Holder, parent: Option<Uuid>, created: i64| {
            WorkItem {
                kind,
                holder,
                state: ItemState::Waiting,
                source: Some(source.into()),
                created_at: at(created),
                updated_at: at(1),
                ..item(c, source, parent, 0)
            }
        };
    let question = |name: &str, created: i64| {
        classic(
            &format!("open_item:{name}"),
            ItemKind::Ask,
            Holder::Person,
            None,
            created,
        )
    };
    let old_question = question("old question", 30);
    let fresh_question = question("fresh question", 2);
    let held_up = question("a question with work under it", 30);
    let own_under = WorkItem {
        created_at: at(30),
        ..item(c, "the boss's own", Some(held_up.id), 1)
    };
    let touched = WorkItem {
        updated_at: now - Duration::hours(1),
        ..question("touched since", 30)
    };
    let done = WorkItem {
        state: ItemState::Done,
        ..question("done already", 30)
    };
    let checked_later = WorkItem {
        due_at: Some(now + Duration::days(1)),
        ..question("a check to come", 30)
    };
    let order = classic("open_item:order", ItemKind::Promise, Holder::Boss, None, 30);
    let plan = classic("plan:1", ItemKind::Goal, Holder::Boss, None, 30);
    let ticket = classic("ticket:1", ItemKind::Task, Holder::Boss, Some(plan.id), 30);
    let ask = WorkItem {
        source: Some("asked:dm:1".into()),
        kind: ItemKind::Ask,
        created_at: at(30),
        updated_at: at(30),
        ..item(c, "an old ask", None, 0)
    };
    let items = [
        old_question,
        fresh_question,
        held_up,
        own_under,
        touched,
        done,
        checked_later,
        order,
        plan,
        ticket,
        ask,
    ];

    let archived = stale::archived(&items, Some(at(1)), now);
    let sources: Vec<&str> = archived
        .iter()
        .filter_map(|i| i.source.as_deref())
        .collect();
    assert_eq!(sources, ["open_item:old question"]);
    assert!(archived.iter().all(|i| {
        i.state == ItemState::Dropped
            && i.done_at == Some(now)
            && i.evidence.as_deref().is_some_and(|e| {
                e.starts_with("Archived: brought from the classic boss and untouched since")
            })
    }));

    let long_after = stale::archived(&items, Some(at(1)), now + Duration::days(7));
    let long_after: Vec<&str> = long_after
        .iter()
        .filter_map(|i| i.source.as_deref())
        .collect();
    assert!(
        long_after.contains(&"open_item:touched since"),
        "a touched item goes stale from its last touch: {long_after:?}"
    );
    for kept in ["open_item:order", "plan:1", "ticket:1", "asked:dm:1"] {
        assert!(
            !long_after.contains(&kept),
            "{kept}: what the person asked for is never archived"
        );
    }
    assert!(
        stale::archived(&items, None, now).is_empty(),
        "with no import time, an item's own last change is its touch"
    );
}

#[test]
fn a_tree_keeps_its_order_and_an_orphan_stands_at_the_top() {
    let c = Uuid::new_v4();
    let goal = item(c, "goal", None, 0);
    let second = item(c, "second", Some(goal.id), 1);
    let first = WorkItem {
        detail: "two\nlines".into(),
        ..item(c, "first", Some(goal.id), 0)
    };
    let orphan = item(c, "orphan", Some(Uuid::new_v4()), 0);
    let shown = render(&[goal.clone(), first, second, orphan], SHOWN_MAX).join("\n");
    let lines: Vec<&str> = shown.lines().collect();
    assert!(lines[0].starts_with("- “goal”"), "{shown}");
    assert!(lines[1].starts_with("  - “first”"), "{shown}");
    assert_eq!(lines[2], "    two lines");
    assert!(lines[3].starts_with("  - “second”"), "{shown}");
    assert!(lines[4].starts_with("- “orphan”"), "{shown}");
}

#[test]
fn an_open_goal_shows_only_its_latest_closed_items() {
    let c = Uuid::new_v4();
    let goal = item(c, "goal", None, 0);
    let now = Utc::now();
    let closed = (0..CLOSED_SHOWN + 2).map(move |n| WorkItem {
        state: ItemState::Done,
        done_at: Some(now + Duration::minutes(n as i64)),
        ..item(c, &format!("done {n}"), Some(goal.id), n as i32)
    });
    let open = item(c, "open", Some(goal.id), 99);
    let items: Vec<WorkItem> = std::iter::once(goal)
        .chain(closed)
        .chain(std::iter::once(open))
        .collect();
    let shown: Vec<String> = current(&items).into_iter().map(|i| i.title).collect();
    assert_eq!(shown.len(), 1 + CLOSED_SHOWN + 1, "{shown:?}");
    assert!(
        !shown.contains(&"done 0".to_string()) && !shown.contains(&"done 1".to_string()),
        "{shown:?}"
    );
    let long = WorkItem {
        detail: "d".repeat(TEXT_MAX),
        evidence: Some("e".repeat(TEXT_MAX)),
        state: ItemState::Done,
        ..item(c, "long", None, 0)
    };
    assert!(render(&[long], SHOWN_MAX).concat().chars().count() < 3 * SHOWN_MAX);
}

#[test]
fn the_floor_is_shown_what_the_boss_is_given_as_a_tree() {
    let c = Uuid::new_v4();
    let goal = item(c, "goal", None, 0);
    let session = Uuid::new_v4();
    let held = WorkItem {
        holder: Holder::Session(session),
        state: ItemState::Waiting,
        waits_on: Some("w".repeat(WAITS_MAX)),
        ..item(c, "held", Some(goal.id), 1)
    };
    let first = WorkItem {
        state: ItemState::Done,
        evidence: Some("e".repeat(TEXT_MAX)),
        ..item(c, "first", Some(goal.id), 0)
    };
    let orphan = WorkItem {
        holder: Holder::Outside("the design team".into()),
        ..item(c, "orphan", Some(Uuid::new_v4()), 0)
    };
    let closed = WorkItem {
        state: ItemState::Dropped,
        ..item(c, "closed", None, 0)
    };
    let (tree, more) = shown(&[goal, first, held, orphan, closed], FLOOR_MAX);
    assert_eq!(more, 0);
    let titles = |items: &[ShownItem]| items.iter().map(|i| i.title.clone()).collect::<Vec<_>>();
    assert_eq!(
        titles(&tree),
        ["goal", "orphan"],
        "a closed top item is left out"
    );
    assert_eq!(titles(&tree[0].children), ["first", "held"]);
    assert_eq!(tree[0].children[1].holder, ShownHolder::Session { session });
    let clipped = |text: &Option<String>| text.as_ref().unwrap().chars().count() <= SHOWN_MAX;
    assert!(clipped(&tree[0].children[1].waits_on));
    assert!(clipped(&tree[0].children[0].evidence));
    assert_eq!(
        serde_json::to_value(&tree[1].holder).unwrap(),
        json!({ "kind": "outside", "who": "the design team" })
    );
}

/// Each title of `items` and under them, in their order.
fn every_title(items: &[ShownItem]) -> Vec<String> {
    items
        .iter()
        .flat_map(|i| [vec![i.title.clone()], every_title(&i.children)].concat())
        .collect()
}

#[test]
fn the_floor_is_shown_a_long_list_cut_in_its_order_and_told_how_many_more() {
    let c = Uuid::new_v4();
    let goals: Vec<WorkItem> = (0..3)
        .map(|n| item(c, &format!("goal {n}"), None, n))
        .collect();
    let tasks: Vec<WorkItem> = goals
        .iter()
        .flat_map(|g| (0..2).map(|n| item(c, &format!("{} task {n}", g.title), Some(g.id), n)))
        .collect();
    let all: Vec<WorkItem> = goals.into_iter().chain(tasks).collect();
    let (tree, more) = shown(&all, 4);
    assert_eq!(
        every_title(&tree),
        ["goal 0", "goal 0 task 0", "goal 0 task 1", "goal 1"],
        "a goal before its tasks, in their order"
    );
    assert_eq!(more, 5);
    assert_eq!(shown(&all, all.len()).1, 0);
    assert!(shown(&all, 0).0.is_empty());
}

#[test]
fn an_item_a_session_holds_is_shown_past_the_cut_under_its_goal() {
    let c = Uuid::new_v4();
    let held_by = |item: WorkItem| WorkItem {
        holder: Holder::Session(Uuid::new_v4()),
        ..item
    };
    let early = item(c, "early", None, 0);
    let goal = item(c, "goal", None, 1);
    let skipped = item(c, "skipped", Some(goal.id), 0);
    let first = held_by(item(c, "first", Some(goal.id), 1));
    let second = held_by(item(c, "second", Some(goal.id), 2));
    let finished = WorkItem {
        state: ItemState::Done,
        ..held_by(item(c, "finished", Some(goal.id), 3))
    };
    let late = item(c, "late", None, 2);
    let lone = held_by(item(c, "lone", None, 3));
    let all = [early, goal, skipped, first, second, finished, late, lone];
    let (tree, more) = shown(&all, 1);
    assert_eq!(
        every_title(&tree),
        ["early", "goal", "first", "second", "lone"],
        "each held item with the goal it stands under, once, in their order"
    );
    assert_eq!(more, 3, "skipped, finished and late");
    let (tree, more) = shown(&all, 0);
    assert_eq!(every_title(&tree), ["goal", "first", "second", "lone"]);
    assert_eq!(more, 4);
    let (tree, more) = shown(&all, 3);
    assert_eq!(
        every_title(&tree),
        ["early", "goal", "skipped", "first", "second", "lone"],
        "a held item within the cut takes its room"
    );
    assert_eq!(more, 2);
}

#[test]
fn a_held_item_in_a_loop_of_parents_is_counted_not_climbed_forever() {
    let c = Uuid::new_v4();
    let one = item(c, "one", None, 0);
    let two = WorkItem {
        holder: Holder::Session(Uuid::new_v4()),
        ..item(c, "two", Some(one.id), 0)
    };
    let one = WorkItem {
        parent: Some(two.id),
        ..one
    };
    assert_eq!(shown(&[one, two], FLOOR_MAX), (Vec::new(), 2));
}

#[test]
fn a_due_notice_is_one_per_item_and_time() {
    let check = item(Uuid::new_v4(), "check", None, 0);
    let at = Utc::now();
    assert_eq!(due_notice(&check, at).dedupe, due_notice(&check, at).dedupe);
    assert_ne!(
        due_notice(&check, at).dedupe,
        due_notice(&check, at + Duration::minutes(5)).dedupe
    );
    assert_eq!(due_notice(&check, at).at, at);
    assert!(
        due_notice(&check, at).text.contains("<<<OWN_DATA_"),
        "its item is fenced as the boss's own data"
    );
}

#[tokio::test]
async fn a_save_lost_to_another_conversation_names_who_took_it() {
    let store: Arc<dyn BossStore> = Arc::new(MemoryBossStore::default());
    let main = conversation(store.as_ref()).await;
    let goal = store
        .add_item(&item(main.id, "Billing export", None, 0))
        .await
        .unwrap();
    let thread = store
        .ensure_child(Uuid::new_v4(), &main, None, "row-1")
        .await
        .unwrap();
    let channel = store
        .ensure_child(Uuid::new_v4(), &main, Some(goal.id), "row-2")
        .await
        .unwrap();
    assert!(store.hand(goal.id, thread.id).await.unwrap());
    let read = store.item(goal.id).await.unwrap().unwrap();
    assert!(store.hand(goal.id, channel.id).await.unwrap());

    assert_eq!(store.save_item(&read).await.unwrap(), None);
    let tool = WorkTool::new(Arc::clone(&store), "desk");
    assert_eq!(
        tool.unsaved(&thread, &read).await,
        "Not changed: #Billing export acts on “Billing export”; tell the person it is in hand there."
    );
    assert!(tool
        .unsaved(&main, &read)
        .await
        .starts_with("“Billing export” changed meanwhile"));
}

mod memory {
    use super::*;

    macro_rules! contract {
        ($($name:ident),+) => {$(
            #[tokio::test]
            async fn $name() {
                super::$name(Arc::new(MemoryBossStore::default())).await;
            }
        )+};
    }

    contract!(
        a_goal_is_kept_to_its_end,
        what_is_refused_is_said,
        a_due_item_comes_back_once,
        the_list_is_given_again_as_an_index,
        an_ask_left_open_comes_back_until_the_person_is_told,
        an_ask_is_closed_only_when_the_boss_says_it_is_done,
        the_turn_answering_for_an_unanswered_one_closes_its_asks,
        an_ask_closes_only_once_a_reply_reached_the_person,
        a_replied_ask_comes_back_only_once_its_work_ends_unanswered,
        a_replied_ask_whose_person_heard_its_work_end_is_closed,
        a_replied_ask_whose_work_never_ends_comes_back_when_due,
        a_full_imported_list_never_blocks_an_ask
    );
}

#[cfg(feature = "postgres")]
mod postgres {
    use std::sync::atomic::{AtomicBool, Ordering};

    use workforce_desk::assignment::Assignment;
    use workforce_desk::crew::{By, Party};
    use workforce_desk::open_item::{NewItem, OpenKind};
    use workforce_desk::plan::{Draft, DraftTicket};
    use workforce_desk::NewPlan;
    use workforce_postgres::test_support::with_test_pool;

    use super::*;
    use crate::boss::store::postgres::PostgresBossStore;

    /// A reply one replica keeps answers the ask on another: nothing of it
    /// is held in a replica.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_reply_kept_on_one_replica_answers_the_ask_on_another() {
        let ran = Arc::new(AtomicBool::new(false));
        let reached = Arc::clone(&ran);
        with_test_pool(PostgresBossStore::build_pool, |pool| async move {
            let one: Arc<dyn BossStore> = Arc::new(
                PostgresBossStore::with_pool(pool.clone())
                    .await
                    .expect("store"),
            );
            let other: Arc<dyn BossStore> =
                Arc::new(PostgresBossStore::with_pool(pool).await.expect("store"));
            let c = conversation(one.as_ref()).await;
            let ask = asked(one.as_ref(), &c, "m1", "is the release out?").await;
            let done = json!({ "action": "done", "id": handle(ask.id) });
            assert!(!call(&other, &c, done.clone()).await.0);
            asks::replied(one.as_ref(), &c, None).await.unwrap();
            assert!(!asks::unreplied(
                &other.item(ask.id).await.unwrap().unwrap()
            ));
            let (ok, said) = call(&other, &c, done).await;
            assert!(ok, "{said}");
            reached.store(true, Ordering::SeqCst);
        })
        .await;
        assert!(
            ran.load(Ordering::SeqCst) || std::env::var("WORKFORCE_SKIP_POSTGRES_TESTS").is_ok(),
            "the Postgres test body ran"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn postgres_keeps_the_work_list() {
        let ran = Arc::new(AtomicBool::new(false));
        let reached = Arc::clone(&ran);
        with_test_pool(PostgresBossStore::build_pool, |pool| async move {
            let store: Arc<dyn BossStore> =
                Arc::new(PostgresBossStore::with_pool(pool).await.expect("store"));
            a_goal_is_kept_to_its_end(Arc::clone(&store)).await;
            what_is_refused_is_said(Arc::clone(&store)).await;
            a_due_item_comes_back_once(Arc::clone(&store)).await;
            the_list_is_given_again_as_an_index(Arc::clone(&store)).await;
            an_ask_left_open_comes_back_until_the_person_is_told(Arc::clone(&store)).await;
            an_ask_is_closed_only_when_the_boss_says_it_is_done(Arc::clone(&store)).await;
            the_turn_answering_for_an_unanswered_one_closes_its_asks(Arc::clone(&store)).await;
            an_ask_closes_only_once_a_reply_reached_the_person(Arc::clone(&store)).await;
            a_replied_ask_comes_back_only_once_its_work_ends_unanswered(Arc::clone(&store)).await;
            a_replied_ask_whose_person_heard_its_work_end_is_closed(Arc::clone(&store)).await;
            a_replied_ask_whose_work_never_ends_comes_back_when_due(Arc::clone(&store)).await;
            a_full_imported_list_never_blocks_an_ask(store).await;
            reached.store(true, Ordering::SeqCst);
        })
        .await;
        assert!(
            ran.load(Ordering::SeqCst) || std::env::var("WORKFORCE_SKIP_POSTGRES_TESTS").is_ok(),
            "the Postgres test body ran"
        );
    }

    /// The 1 Dec shape of a classic boss: an ask, a promise with its
    /// chase, a proposed plan of two tickets, and an order a session holds.
    #[tokio::test(flavor = "multi_thread")]
    async fn classic_state_is_brought_over_once() {
        let ran = Arc::new(AtomicBool::new(false));
        let reached = Arc::clone(&ran);
        with_test_pool(workforce_desk::store::build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let d = crate::desk_crew::tests::desk(pool, dir.path()).await;
            let folder = dir.path().to_string_lossy().into_owned();
            d.store()
                .item_open(&NewItem::ask(
                    "desk",
                    OpenKind::Ask,
                    None,
                    "Which branch should the fix go on?\nmain is frozen today.",
                ))
                .await
                .unwrap();
            d.store()
                .item_open(&NewItem::ask(
                    "allan",
                    OpenKind::Ask,
                    None,
                    "Not this boss's",
                ))
                .await
                .unwrap();
            let chase = (Utc::now() + Duration::hours(2)).trunc_subsecs(6);
            d.store()
                .item_open(&NewItem {
                    done_when: Some("merged".into()),
                    due_at: Some(chase),
                    dedupe_key: "promise:pr-620".into(),
                    ..NewItem::ask(
                        "desk",
                        OpenKind::Promise,
                        None,
                        "I'll tell you when PR #620 merges",
                    )
                })
                .await
                .unwrap();
            let plan = d
                .propose_plan(
                    NewPlan {
                        draft: Draft {
                            goal: "Make the suite green".into(),
                            tickets: ["Fix the flaky test", "Turn the check back on"]
                                .into_iter()
                                .map(|title| DraftTicket {
                                    title: title.into(),
                                    folder: folder.clone(),
                                    ..Default::default()
                                })
                                .collect(),
                        },
                        board: None,
                        parallel: None,
                        engine: workforce_desk::engine::Engine::Claude,
                        group: None,
                        budget: None,
                        result: None,
                        goal_ticket: None,
                    },
                    &Party::manager("desk", "Desk"),
                    &By::manager("desk", "Desk", "Sam asked for a green suite."),
                )
                .await
                .unwrap();
            let session = Uuid::new_v4();
            d.store()
                .assignment_reserve(&Assignment::new("desk", session, "Rebase onto main"), None)
                .await
                .unwrap();

            let classic = Classic::read(&d, "desk").await.unwrap();
            let store = MemoryBossStore::default();
            let c = conversation(&store).await;
            assert_eq!(import(&store, &c, &classic).await.unwrap(), 6);
            let items = store.items(c.id, false).await.unwrap();
            assert_eq!(items.len(), 6, "{items:#?}");
            let by = |title: &str| items.iter().find(|i| i.title == title).unwrap();

            let ask = by("Which branch should the fix go on?");
            assert_eq!(
                (ask.kind, ask.state, &ask.holder, ask.waits_on.as_deref()),
                (
                    ItemKind::Ask,
                    ItemState::Waiting,
                    &Holder::Person,
                    Some("the person's answer")
                )
            );
            assert!(
                ask.detail.contains("main is frozen today."),
                "{}",
                ask.detail
            );
            let promise = by("I'll tell you when PR #620 merges");
            assert_eq!(
                (promise.kind, &promise.holder, promise.due_at),
                (ItemKind::Promise, &Holder::Boss, Some(chase))
            );
            assert!(promise.detail.contains("Done when: merged"));
            let goal = by("Make the suite green");
            assert_eq!(
                (goal.kind, goal.state, goal.source.clone()),
                (
                    ItemKind::Goal,
                    ItemState::Waiting,
                    Some(format!("plan:{}", plan.summary.plan.id))
                )
            );
            assert_eq!(
                goal.waits_on.as_deref(),
                Some("the person's approval of the plan")
            );
            let tasks: Vec<&WorkItem> =
                items.iter().filter(|i| i.parent == Some(goal.id)).collect();
            assert_eq!(
                tasks
                    .iter()
                    .map(|t| (t.title.as_str(), t.position))
                    .collect::<Vec<_>>(),
                [("Fix the flaky test", 0), ("Turn the check back on", 1)]
            );
            assert!(tasks
                .iter()
                .all(|t| t.ticket.is_some() && t.kind == ItemKind::Task));
            let order = by("Rebase onto main");
            assert_eq!(
                (order.state, &order.holder, order.evidence.as_deref()),
                (
                    ItemState::Dropped,
                    &Holder::Session(session),
                    Some("Closed upstream: its session was closed before this list began.")
                ),
                "its session isn't open on Desk"
            );
            let open = Classic {
                sessions: HashSet::from([session]),
                ..classic.clone()
            };
            let held = work_of(c.id, &open, Utc::now())
                .into_iter()
                .find(|i| i.title == "Rebase onto main")
                .unwrap();
            assert_eq!(
                (held.state, held.evidence),
                (ItemState::Doing, None),
                "an order whose session is open is still owed"
            );
            assert!(!items.iter().any(|i| i.title == "Not this boss's"));
            let c = store.conversation(c.id).await.unwrap().unwrap();
            assert!(c.reseed, "the list is owed whole to its first turn");
            assert!(
                regiven(&store.items(c.id, false).await.unwrap()).contains("Make the suite green")
            );

            store.set_reseed(c.id, false).await.unwrap();
            assert_eq!(import(&store, &c, &classic).await.unwrap(), 0, "once");
            assert!(!store.conversation(c.id).await.unwrap().unwrap().reseed);
            store.mark_imported(c.id).await.unwrap();
            let c = store.conversation(c.id).await.unwrap().unwrap();
            d.store()
                .item_open(&NewItem::ask("desk", OpenKind::Ask, None, "Asked later"))
                .await
                .unwrap();
            let later = Classic::read(&d, "desk").await.unwrap();
            assert_eq!(
                import(&store, &c, &later).await.unwrap(),
                0,
                "not once it is marked"
            );

            with_test_pool(PostgresBossStore::build_pool, |pool| async move {
                let store = PostgresBossStore::with_pool(pool).await.expect("store");
                let c = conversation(&store).await;
                let (one, two) =
                    tokio::join!(import(&store, &c, &classic), import(&store, &c, &classic));
                assert!(one.is_ok() && two.is_ok(), "{one:?} {two:?}");
                let items = store.items(c.id, false).await.unwrap();
                assert_eq!(items.len(), 6, "two replicas at once, one copy");
                let goal = items.iter().find(|i| i.kind == ItemKind::Goal).unwrap();
                assert_eq!(
                    items.iter().filter(|i| i.parent == Some(goal.id)).count(),
                    2
                );
                assert_eq!(import(&store, &c, &classic).await.unwrap(), 0);
                reached.store(true, Ordering::SeqCst);
            })
            .await;
        })
        .await;
        assert!(
            ran.load(Ordering::SeqCst) || std::env::var("WORKFORCE_SKIP_POSTGRES_TESTS").is_ok(),
            "the Postgres test body ran"
        );
    }

    #[test]
    fn an_import_names_the_same_ids_every_time() {
        let c = Uuid::new_v4();
        let classic = Classic {
            assignments: vec![Assignment::new("desk", Uuid::new_v4(), "Rebase\nthen push")],
            ..Classic::default()
        };
        let now = Utc::now();
        let (one, two) = (work_of(c, &classic, now), work_of(c, &classic, now));
        assert_eq!(one, two);
        assert_eq!(one[0].title, "Rebase");
        assert_eq!(one[0].detail, "Rebase\nthen push");
        assert_ne!(work_of(Uuid::new_v4(), &classic, now)[0].id, one[0].id);
    }
}

/// Kingsley's list on 12 Dec: 25 goals of 14 tasks each, half of them
/// closed, so 200 open and 175 closed; every text at its limit when
/// `at_limits`.
fn sized_list(at_limits: bool) -> Vec<WorkItem> {
    let c = Uuid::new_v4();
    let now = Utc::now().trunc_subsecs(6);
    let said = |typical: &str, max: usize| match at_limits {
        true => "w".repeat(max),
        false => typical.to_string(),
    };
    (0..25)
        .flat_map(|g| {
            let goal = WorkItem {
                kind: ItemKind::Goal,
                title: said(
                    &format!("Ship the export pipeline rework, phase {g}, and its docs"),
                    TITLE_MAX,
                ),
                detail: said(
                    "Kingsley asked for it in order, merged when green, one ticket at a time.",
                    TEXT_MAX,
                ),
                state: ItemState::Doing,
                ..item(c, "", None, g)
            };
            let tasks = (0..14).map(move |t| {
                let closed = t < 7;
                WorkItem {
                    title: said(
                        &format!(
                            "DW-{} make the export write its rows in batches of {t}",
                            900 + g * 14 + t
                        ),
                        TITLE_MAX,
                    ),
                    detail: said(
                        "The session holds the branch; CI runs the full suite; Kingsley reviews.",
                        TEXT_MAX,
                    ),
                    state: match closed {
                        true => ItemState::Done,
                        false => ItemState::Waiting,
                    },
                    holder: match (at_limits, t % 3) {
                        (true, _) => Holder::Outside("o".repeat(REF_MAX)),
                        (false, 0) => Holder::Session(Uuid::new_v4()),
                        (false, 1) => Holder::Person,
                        _ => Holder::Boss,
                    },
                    ticket: Some(said(&format!("DW-{}", 900 + g * 14 + t), REF_MAX)),
                    pr: Some(said(&format!("driftwerk/workforce#{}", 600 + t), REF_MAX)),
                    waits_on: (!closed)
                        .then(|| said("CI on the PR, then Kingsley's word", WAITS_MAX)),
                    evidence: closed
                        .then(|| said("driftwerk/workforce#612 merged, CI green", TEXT_MAX)),
                    done_at: closed.then_some(now),
                    ..item(c, "", Some(goal.id), t)
                }
            });
            std::iter::once(goal.clone())
                .chain(tasks)
                .collect::<Vec<_>>()
        })
        .collect()
}

#[test]
fn a_full_list_is_given_again_as_a_bounded_index_of_what_is_most_urgent() {
    for at_limits in [false, true] {
        let items = sized_list(at_limits);
        let given = regiven(&items);
        let tokens = workforce_common::session::estimate_tokens(&given);
        assert!(
            given.chars().count() <= INDEX_CHARS && tokens <= 2_000,
            "{} characters, {tokens} tokens",
            given.chars().count()
        );
        assert!(given.starts_with(INDEX) && given.contains(INDEX_READS));
        assert!(
            items
                .iter()
                .filter(|i| !i.state.is_open())
                .all(|i| !given.contains(&handle(i.id))),
            "never a closed item"
        );
        let shown: Vec<&WorkItem> = items
            .iter()
            .filter(|i| given.contains(&format!("- {} [", handle(i.id))))
            .collect();
        assert!(
            shown
                .iter()
                .all(|i| resolved(&items, &handle(i.id)) == Ok(i.id)),
            "each handle shown names its item"
        );
        let least = shown.iter().map(|i| urgency(i)).max().unwrap();
        assert!(
            items
                .iter()
                .filter(|i| i.state.is_open() && urgency(i) < least)
                .all(|i| shown.iter().any(|s| s.id == i.id)),
            "nothing is shown before all that is more urgent is"
        );
        assert_eq!(
            shown.iter().map(|i| urgency(i)).min(),
            items
                .iter()
                .filter(|i| i.state.is_open())
                .map(urgency)
                .min()
        );
        assert_eq!(
            given.matches(" · 7 closed").count(),
            shown.iter().filter(|i| i.kind == ItemKind::Goal).count(),
            "{given}"
        );
        assert!(
            given.contains(&format!(
                "{} more open items not shown: crew.work list reads them.",
                200 - shown.len()
            )),
            "{given}"
        );
        assert_eq!(regiven(&items), given, "the same every time");
    }
}

#[test]
fn an_index_past_its_bounds_is_cut_in_its_order_and_says_how_many_more() {
    let c = Uuid::new_v4();
    let many: Vec<WorkItem> = (0..OPEN_MAX as i32 + 50)
        .map(|n| item(c, &"w".repeat(TITLE_MAX), None, n))
        .collect();
    let given = regiven(&many);
    assert!(given.chars().count() <= INDEX_CHARS);
    assert!(given.contains(&handle(many[0].id)) && !given.contains(&handle(many[OPEN_MAX].id)));
    let shown = many
        .iter()
        .filter(|i| given.contains(&handle(i.id)))
        .count();
    assert!(
        given.contains(&format!(
            "{} more open items not shown: crew.work list reads them.",
            many.len() - shown
        )),
        "{given}"
    );
    let entries = || ["one", "two", "three"].map(String::from).to_vec();
    assert_eq!(
        cut(entries(), 2, 100),
        (vec!["one".into(), "two".into()], 1)
    );
    assert_eq!(
        cut(entries(), 9, 8),
        (vec!["one".into(), "two".into()], 1),
        "each with its newline"
    );
    assert_eq!(cut(entries(), 9, 3), (Vec::<String>::new(), 3));
}

#[test]
fn the_person_s_asks_and_promises_and_what_waits_on_them_come_before_what_is_being_done() {
    let c = Uuid::new_v4();
    let plain = item(c, "Tidy the docs", None, 0);
    let doing = WorkItem {
        state: ItemState::Doing,
        ..plain.clone()
    };
    assert_eq!((urgency(&plain), urgency(&doing)), (2, 1));
    for theirs in [
        WorkItem {
            kind: ItemKind::Ask,
            ..plain.clone()
        },
        WorkItem {
            kind: ItemKind::Promise,
            ..doing.clone()
        },
        WorkItem {
            holder: Holder::Person,
            ..plain.clone()
        },
    ] {
        assert_eq!(urgency(&theirs), 0, "{theirs:?}");
    }
}

#[test]
fn an_urgent_item_kept_without_its_parent_is_shown_as_a_root_of_its_own() {
    let c = Uuid::new_v4();
    let goals: Vec<WorkItem> = (0..60)
        .map(|n| item(c, &format!("{n} {}", "g".repeat(TITLE_MAX)), None, n))
        .collect();
    let ask = WorkItem {
        kind: ItemKind::Ask,
        ..item(c, "Ship the export", Some(goals[59].id), 0)
    };
    let items: Vec<WorkItem> = goals.iter().cloned().chain([ask.clone()]).collect();
    let given = regiven(&items);
    assert!(!given.contains(&handle(goals[59].id)), "its parent is cut");
    assert!(
        given
            .lines()
            .any(|l| l.starts_with(&format!("- {} [", handle(ask.id)))),
        "the ask is kept, unindented: {given}"
    );
}

#[test]
fn an_index_line_is_one_line_with_its_title_and_holder_cut() {
    let c = Uuid::new_v4();
    let long = WorkItem {
        title: format!("{}\n{}", "t".repeat(100), "u".repeat(99)),
        holder: Holder::Outside("o".repeat(REF_MAX)),
        ..item(c, "", None, 0)
    };
    let line = indexed(1, &long, Some(3));
    assert!(!line.contains('\n'), "{line}");
    assert_eq!(
        line,
        format!(
            "  - {} [open] {}… · {}… · 3 closed",
            handle(long.id),
            "t".repeat(INDEX_TITLE - 1),
            "o".repeat(INDEX_WHO - 1)
        )
    );
    assert!(regiven(&[]).contains("Nothing is open on it."));
}

#[test]
fn a_handle_names_the_one_item_whose_id_it_starts() {
    let c = Uuid::new_v4();
    let at = |n: u128| WorkItem {
        id: Uuid::from_u128(n),
        ..item(c, &format!("item {n}"), None, 0)
    };
    let (one, two, three) = (
        at(0xabcd_0001 << 96),
        at(0xabcd_0002 << 96),
        at(0xabcd_0002 << 96 | 1),
    );
    let items = [one.clone(), two.clone(), three.clone()];
    assert_eq!(resolved(&items, &handle(one.id)), Ok(one.id));
    assert_eq!(resolved(&items, "ABCD0001"), Ok(one.id), "in either case");
    assert_eq!(resolved(&items, &three.id.to_string()), Ok(three.id));
    let shared = resolved(&items, &handle(two.id)).unwrap_err();
    assert!(
        shared.contains(&two.id.to_string()) && shared.contains(&three.id.to_string()),
        "{shared}"
    );
    assert!(resolved(&items, "ffffffff")
        .unwrap_err()
        .contains("No item ffffffff"));
    assert!(
        resolved(&items, "abcd").unwrap_err().contains("its handle"),
        "never less than a handle"
    );
    assert!(resolved(&items, "").is_err());
    assert!(
        resolved(&items, &one.id.to_string().to_uppercase()) == Ok(one.id),
        "a whole id in any case"
    );
    let crowd: Vec<WorkItem> = (0..AMBIGUOUS_SHOWN as u128 + 5)
        .map(|n| at(0xabcd_0003 << 96 | n))
        .collect();
    let said = resolved(&crowd, &handle(crowd[0].id)).unwrap_err();
    assert!(
        said.contains(&format!("{} items", crowd.len()))
            && said.matches("“item ").count() == AMBIGUOUS_SHOWN,
        "{said}"
    );
}

/// An ask is replied to only by a word of the boss's that reached the
/// person after they asked it.
#[test]
fn an_ask_is_replied_to_only_by_a_word_since_its_words() {
    let asked = item(Uuid::nil(), "Draw the release flow", None, 0);
    let replied = |at| WorkItem {
        replied_at: Some(at),
        ..asked.clone()
    };
    assert!(!asks::replied_since(&asked), "no reply at all");
    assert!(asks::replied_since(&replied(asked.created_at)));
    assert!(asks::replied_since(&replied(
        asked.created_at + Duration::seconds(5)
    )));
    assert!(
        !asks::replied_since(&replied(asked.created_at - Duration::seconds(5))),
        "a reply before they asked it answers something else"
    );
}

#[test]
fn an_ask_is_answered_whole_only_by_a_finishing_tell_its_helper_s_a_reply_or_a_reaction() {
    let closed = |evidence: &str| WorkItem {
        state: ItemState::Done,
        evidence: Some(evidence.into()),
        ..item(Uuid::nil(), "Draw the release flow", None, 0)
    };
    for evidence in [
        asks::ANSWERED.to_string(),
        asks::HELPER_ANSWERED.to_string(),
        asks::REPLIED.to_string(),
        asks::reacted("👍"),
    ] {
        assert!(asks::answered_whole(&closed(&evidence)), "{evidence}");
    }
    assert!(
        !asks::answered_whole(&closed("PR 12 merged")),
        "marked done with crew.work, it told them nothing"
    );
    let dropped = WorkItem {
        state: ItemState::Dropped,
        ..closed(asks::ANSWERED)
    };
    assert!(!asks::answered_whole(&dropped));
}
