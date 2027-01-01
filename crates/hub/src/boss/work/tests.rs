use std::sync::Arc;

use chrono::{Duration, SubsecRound, Utc};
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
    asked_in(store, c, &format!("dm:{id}"), words).await
}

/// The person's words to `c`, keyed `dedupe` as where they said them gives
/// them, given to a turn.
async fn asked_in(store: &dyn BossStore, c: &Conversation, dedupe: &str, words: &str) -> WorkItem {
    let seq = store
        .record(&NewNotice {
            conversation: c.id,
            kind: NoticeKind::Person,
            source: "desk".into(),
            about: None,
            dedupe: dedupe.into(),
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
        .item(asks::ask_id(c.id, dedupe))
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
            .carry(
                ask.id,
                None,
                Utc::now().trunc_subsecs(6) - Duration::seconds(1),
            )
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
        let turn = format!("carries:{times_back}");
        store.give(c.id, &[back.seq], &turn).await.unwrap();
        let on = asks::messages_of(store.as_ref(), c.id, &turn).await;
        let asked = ask
            .source
            .as_deref()
            .and_then(|s| s.strip_prefix("asked:dm:"));
        assert_eq!(on.unwrap(), Vec::from_iter(asked), "what it carries on");
        store.release(c.id, Some(&turn)).await.unwrap();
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
        .carry(
            ask.id,
            None,
            Utc::now().trunc_subsecs(6) - Duration::seconds(1),
        )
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
    store.carry(theirs.id, None, due).await.unwrap();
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
            None,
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

/// Main's word on something else is no reply to what a helper has, nor to
/// what the person wrote to one that ended: main says which it answers.
pub(super) async fn main_replies_by_name_to_what_a_helper_has_or_left(store: Arc<dyn BossStore>) {
    let main = conversation(store.as_ref()).await;
    let ask = asked(store.as_ref(), &main, "m1", "why is the export slow?").await;
    let helper = store
        .ensure_helper(Uuid::new_v4(), &main, ask.id, "row-1")
        .await
        .unwrap();
    let notice = |kind, dedupe: &str, text: &str| NewNotice {
        conversation: helper.id,
        kind,
        source: "desk".into(),
        about: None,
        dedupe: dedupe.into(),
        text: text.into(),
        at: Utc::now().trunc_subsecs(6),
        digest: None,
    };
    let brief = notice(NoticeKind::Handed, "helper:brief:1", "Find why.");
    store
        .start_helper(helper.id, 0, ask.id, std::slice::from_ref(&brief))
        .await
        .unwrap()
        .unwrap();
    let tells = |done: bool, named: Vec<Uuid>| {
        let (store, main) = (Arc::clone(&store), main.clone());
        async move {
            let (said, place) = (
                "Told the person.".to_string(),
                Some(crate::boss::person::DM),
            );
            asks::told_naming(store.as_ref(), &main, said, done, place, &named).await
        }
    };
    let replied = |id: Uuid| {
        let store = Arc::clone(&store);
        async move { !asks::unreplied(&store.item(id).await.unwrap().unwrap()) }
    };
    tells(false, Vec::new()).await;
    assert!(!replied(ask.id).await, "its helper has yet to answer it");
    tells(false, vec![ask.id]).await;
    assert!(replied(ask.id).await, "main answered it itself, by name");

    let words = notice(NoticeKind::Person, "dm:m2", "and the import?");
    store.record(&words).await.unwrap().unwrap();
    let told = |left: &Notice| {
        (left.notice.kind == NoticeKind::Person).then(|| NewNotice {
            conversation: main.id,
            kind: NoticeKind::Channel,
            ..left.notice.clone()
        })
    };
    store
        .end_helper(helper.id, 1, "ended", &[], Utc::now(), &told)
        .await
        .unwrap()
        .unwrap();
    let left = asks::ask_id(helper.id, "dm:m2");
    tells(true, Vec::new()).await;
    assert!(!replied(left).await, "said of something else");
    let done = json!({ "action": "done", "id": handle(left) });
    let (ok, said) = call(&store, &main, done.clone()).await;
    assert!(!ok && said == asks::UNREPLIED, "{said}");

    let said = tells(false, vec![left]).await;
    assert_eq!(said, "Told the person.", "progress closes nothing");
    let (ok, said) = call(&store, &main, done).await;
    assert!(ok, "{said}");
}

/// The Watch's answer that finishes a request main holds and names it closes
/// it, as one a helper handed back is main's while the Watch sees to it;
/// never one it doesn't name, only reports on, or a helper has.
pub(super) async fn the_watch_closes_a_request_of_main_s_it_names(store: Arc<dyn BossStore>) {
    let main = conversation(store.as_ref()).await;
    let back = asked(store.as_ref(), &main, "m1", "why is the export slow?").await;
    let other = asked(store.as_ref(), &main, "m2", "and the import?").await;
    let helped = asked(store.as_ref(), &main, "m3", "is the release out?").await;
    let helper = store
        .ensure_helper(Uuid::new_v4(), &main, helped.id, "row-1")
        .await
        .unwrap();
    assert!(store.hand(helped.id, helper.id).await.unwrap());
    let watch = store
        .ensure_watch(Uuid::new_v4(), &main, "watch-row")
        .await
        .unwrap();
    let tells = |done: bool, named: Vec<Uuid>| {
        let (store, watch) = (Arc::clone(&store), watch.clone());
        async move {
            let (said, place) = (
                "Told the person.".to_string(),
                Some(crate::boss::person::DM),
            );
            asks::told_naming(store.as_ref(), &watch, said, done, place, &named).await
        }
    };
    let kept = |id: Uuid| {
        let store = Arc::clone(&store);
        async move { store.item(id).await.unwrap().unwrap() }
    };

    for (done, named) in [
        (true, Vec::new()),
        (false, vec![back.id]),
        (true, vec![helped.id]),
    ] {
        assert_eq!(tells(done, named).await, "Told the person.");
    }
    for ask in [&back, &other, &helped] {
        assert!(kept(ask.id).await.state.is_open(), "{}", ask.title);
    }

    let said = tells(true, vec![back.id]).await;

    let closed = format!("Closed as answered: ask {}.", handle(back.id));
    assert_eq!(said, format!("Told the person. {closed}"));
    assert!(asks::answered_whole(&kept(back.id).await));
    assert!(kept(other.id).await.state.is_open(), "it named the one");
}

/// Main answered what its helper has itself and marked it done, the helper
/// having marked it so first or not: it is main's from then on, so nothing
/// of that helper's opens it again. What it only changes stays with the
/// helper.
pub(super) async fn what_main_closes_of_a_helper_s_is_main_s(store: Arc<dyn BossStore>) {
    for helper_first in [false, true] {
        main_closes_a_helper_s(&store, helper_first).await;
    }
}

async fn main_closes_a_helper_s(store: &Arc<dyn BossStore>, helper_first: bool) {
    let main = conversation(store.as_ref()).await;
    let ask = asked(store.as_ref(), &main, "m1", "is the release out?").await;
    let helper = store
        .ensure_helper(Uuid::new_v4(), &main, ask.id, "row-1")
        .await
        .unwrap();
    let brief = NewNotice {
        conversation: helper.id,
        kind: NoticeKind::Handed,
        source: "desk".into(),
        about: None,
        dedupe: "helper:brief:1".into(),
        text: "Find out.".into(),
        at: Utc::now().trunc_subsecs(6),
        digest: None,
    };
    let helper = store
        .start_helper(helper.id, 0, ask.id, std::slice::from_ref(&brief))
        .await
        .unwrap()
        .unwrap();
    let id = handle(ask.id);
    let done = json!({ "action": "done", "id": id });
    store.replied(&[ask.id], Utc::now()).await.unwrap();
    if helper_first {
        let (ok, said) = call(store, &helper, done.clone()).await;
        assert!(ok, "{said}");
    }
    let named = json!({ "action": "update", "id": id, "name": "The release" });
    let (ok, said) = call(store, &main, named).await;
    assert!(ok, "{said}");
    let kept = store.item(ask.id).await.unwrap().unwrap();
    assert_eq!(kept.held_by, Some(helper.id), "its helper's still");

    let (ok, said) = call(store, &main, done).await;

    assert!(ok, "{said}");
    assert_eq!(said.starts_with("Already done"), helper_first, "{said}");
    let closed = store.item(ask.id).await.unwrap().unwrap();
    assert_eq!((closed.state, closed.held_by), (ItemState::Done, None));
    assert!(closed.replied_at.is_some(), "main's reply is kept");
    let bosses = crate::boss::Bosses::local(Arc::clone(store));
    crate::boss::helpers::failed(&bosses, &helper, "its model failed")
        .await
        .unwrap();
    let after = store.item(ask.id).await.unwrap().unwrap();
    assert_eq!((after.state, after.held_by), (ItemState::Done, None));
    assert!(after.replied_at.is_some());
}

/// Main answered what a helper gave back without naming it, so no reply is
/// kept on it: when it comes back, it is told how to close it without
/// telling the person again. One with a reply kept is marked done.
pub(super) async fn an_ask_answered_unnamed_closes_without_another_tell(store: Arc<dyn BossStore>) {
    let main = conversation(store.as_ref()).await;
    let words = NewNotice {
        conversation: Uuid::new_v4(),
        kind: NoticeKind::Person,
        source: "desk".into(),
        about: None,
        dedupe: "dm:m1".into(),
        text: "why is the export slow?".into(),
        at: Utc::now().trunc_subsecs(6),
        digest: None,
    };
    let left = asks::asked(words.conversation, main.id, &words, Utc::now()).unwrap();
    let left = store.add_item(&left).await.unwrap();
    let own = asked(store.as_ref(), &main, "m2", "and the import?").await;
    let dm = Some(crate::boss::person::DM);
    let told = "Told the person.".to_string();
    asks::told_with(store.as_ref(), &main, told, false, dm).await;

    let past = Utc::now().trunc_subsecs(6) - Duration::seconds(1);
    for ask in [&left, &own] {
        store.carry(ask.id, None, past).await.unwrap();
    }
    told_carried(&store).await;
    let back = store.pending(main.id, 40).await.unwrap();
    let back = |ask: &WorkItem| {
        let about = Some(format!("item:{}", ask.id));
        let carried = back.iter().find(|n| n.notice.about == about);
        carried.expect("it came back").notice.text.clone()
    };
    let done = |ask: &WorkItem| json!({ "action": "done", "id": handle(ask.id) });

    let said = back(&left);
    assert!(
        said.contains("already, drop it with crew.work, saying so in why"),
        "{said}"
    );
    let (ok, refused) = call(&store, &main, done(&left)).await;
    assert!(!ok && refused == asks::UNREPLIED, "{refused}");
    assert!(refused.contains("already, drop it instead"), "{refused}");
    let why = "I told them the whole answer already";
    let drop = json!({ "action": "drop", "id": handle(left.id), "why": why });
    let (ok, said) = call(&store, &main, drop).await;
    assert!(ok, "closed with no other tell: {said}");
    let closed = store.item(left.id).await.unwrap().unwrap();
    assert_eq!(
        (closed.state, closed.evidence.as_deref()),
        (ItemState::Dropped, Some(why))
    );

    let said = back(&own);
    assert!(
        said.contains("already, mark it done with crew.work and tell them nothing more"),
        "{said}"
    );
    let (ok, said) = call(&store, &main, done(&own)).await;
    assert!(ok, "{said}");
}

/// The asks one sweep brings back, skipping nothing.
async fn told_carried(store: &Arc<dyn BossStore>) -> Vec<(Uuid, i64)> {
    asks::tell_carried(store.as_ref(), 10, &HashSet::new())
        .await
        .unwrap()
        .told
}

/// `c` as it stands once a turn of its was given the person's words
/// `ids`, and that turn's id.
async fn given_words(
    store: &dyn BossStore,
    c: &Conversation,
    ids: &[&str],
) -> (Conversation, String) {
    let turn = crate::boss::newer_word::turn_id(c.id, store.begin_turn(c.id).await.unwrap());
    gives_words(store, c, ids, &turn).await;
    (store.conversation(c.id).await.unwrap().unwrap(), turn)
}

/// Gives the person's words `ids` to `c` as `give`.
async fn gives_words(store: &dyn BossStore, c: &Conversation, ids: &[&str], give: &str) {
    let dedupes: Vec<String> = ids.iter().map(|id| format!("dm:{id}")).collect();
    let seqs: Vec<i64> = store
        .person_words(c.id, Utc::now() - Duration::hours(1))
        .await
        .unwrap()
        .iter()
        .filter(|n| dedupes.contains(&n.notice.dedupe))
        .map(|n| n.seq)
        .collect();
    store.give(c.id, &seqs, give).await.unwrap();
}

/// The person's request `id` to `c`, given to a turn that set the sessions
/// `sessions` to work for it, named as each call named it.
async fn set_to_work_for(
    store: &dyn BossStore,
    c: &Conversation,
    id: &str,
    sessions: &[&str],
) -> WorkItem {
    let ask = asked(store, c, id, "is the nightly build green?").await;
    let (c, _) = given_words(store, c, &[id]).await;
    for session in sessions {
        waits::set_going(store, &c, waits::Going::of(session, None)).await;
    }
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

/// What `then` comes to run in `turn`, as a conversation's runner runs it.
async fn in_turn<F>(turn: &Arc<crate::boss::closing::BossTurn>, then: F) -> F::Output
where
    F: std::future::Future + Send + 'static,
    F::Output: Send + 'static,
{
    crate::boss::hands::within_boss_turn(Some(Arc::clone(turn)), then).await
}

/// The boss telling the person `text` about `about`, in the turn in scope,
/// once it reached them.
async fn tells_about(store: &Arc<dyn BossStore>, c: &Conversation, text: &str, about: &str) {
    waits::told(
        store.as_ref(),
        c,
        (text, None, false),
        (&[], false),
        None,
        Some(about),
    )
    .await;
}

/// The released requests `turn` heard the work of end, given `given` as
/// `give`.
async fn hears(
    store: &dyn BossStore,
    turn: &crate::boss::closing::BossTurn,
    c: &Conversation,
    given: &[Notice],
    give: &str,
) {
    let released = waits::work_ended(store, c, given, give, waits::unlined)
        .await
        .unwrap();
    turn.work(|w| w.release(released));
}

/// What `turn` settles of what it heard end ([`waits::settle`]): the
/// requests to close as replied.
async fn settled(store: &dyn BossStore, turn: &crate::boss::closing::BossTurn) -> Vec<Uuid> {
    let released = turn.work(|w| w.take_released(|_| true));
    waits::settle(store, &released)
        .await
        .unwrap()
        .iter()
        .map(|a| a.id)
        .collect()
}

/// DW-1302 §7.2: answered stays answered. A request whose turn set a
/// session to work for it waits on that work from the moment it was sent,
/// so no reply of that turn or the one after closes it, and it isn't given
/// back to the boss while it runs, nor once that session asks something,
/// which holds its work. Once a turn of the family, Watch as much as main,
/// hears that session's turn end, named however it was, the request waits
/// on nothing and is owed back when it was due; settled unanswered, it
/// comes back in its time. Another session's end changes nothing, and each
/// end releases it once. One no work was set going for comes back as ever.
pub(super) async fn a_request_set_to_work_comes_back_only_once_its_work_ends_unanswered(
    store: Arc<dyn BossStore>,
) {
    let c = conversation(store.as_ref()).await;
    let watch = store
        .ensure_watch(Uuid::new_v4(), &c, "watch-row")
        .await
        .unwrap();
    let session = Uuid::new_v4();
    let unreplied = asked(store.as_ref(), &c, "m2", "and are the docs up?").await;
    let named = format!("claude/{session}");
    let waiting = set_to_work_for(store.as_ref(), &c, "m1", &[named.as_str()]).await;
    store
        .replied(&[waiting.id], store.now().await.unwrap())
        .await
        .unwrap();
    let waiting = store.item(waiting.id).await.unwrap().unwrap();
    assert_eq!(
        store.item(unreplied.id).await.unwrap().unwrap().waits_on,
        None,
        "never given to the turn: let be"
    );
    asks::after_turn(store.as_ref(), &c).await.unwrap();
    assert!(
        waits::work_waited(&waiting) && waiting.carry_at.is_none(),
        "not given back while it runs: {waiting:?}"
    );
    assert!(
        waiting.due_at.unwrap() - store.now().await.unwrap() > Duration::minutes(60),
        "due after the longest wait should it never end"
    );
    assert!(
        !asks::closed_by_reply(&c, &waiting),
        "no reply closes it while its work runs"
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
        "one with no work set going comes back as ever"
    );

    let other = ended(
        store.as_ref(),
        watch.id,
        NoticeKind::TurnEnd,
        &format!("claude/{}", Uuid::new_v4()),
    )
    .await;
    assert!(
        waits::work_ended(store.as_ref(), &watch, &other, "w:1", waits::unlined)
            .await
            .unwrap()
            .is_empty()
    );
    let unnamed = ended(
        store.as_ref(),
        watch.id,
        NoticeKind::TurnEnd,
        &session.to_string(),
    )
    .await;
    assert!(
        waits::work_ended(store.as_ref(), &watch, &unnamed, "w:1", waits::unlined)
            .await
            .unwrap()
            .is_empty(),
        "the same id on another engine is another session"
    );
    let as_named = format!("claude/{}", session.to_string().to_uppercase());
    let asked_of = ended(store.as_ref(), watch.id, NoticeKind::Asked, &as_named).await;
    assert!(
        waits::work_ended(store.as_ref(), &watch, &asked_of, "w:1", waits::unlined)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        store.item(waiting.id).await.unwrap().unwrap(),
        waiting,
        "another session's end, and its own session's question, change nothing"
    );
    let end = ended(store.as_ref(), watch.id, NoticeKind::TurnEnd, &as_named).await;
    let released = waits::work_ended(store.as_ref(), &watch, &end, "w:2", waits::unlined)
        .await
        .unwrap();
    assert_eq!(released.len(), 1, "its session's turn ended, however named");
    let back = store.item(waiting.id).await.unwrap().unwrap();
    assert_eq!((back.waits_on.as_deref(), back.due_at), (None, None));
    assert_eq!(back.carry_at, waiting.due_at, "owed when it was due");
    assert!(
        waits::work_ended(store.as_ref(), &watch, &end, "w:3", waits::unlined)
            .await
            .unwrap()
            .is_empty(),
        "once, the end heard again"
    );

    assert!(waits::settle(store.as_ref(), &released)
        .await
        .unwrap()
        .is_empty());
    let owed = store.item(waiting.id).await.unwrap().unwrap();
    assert!(owed.state.is_open());
    assert!(
        owed.carry_at.unwrap() - store.now().await.unwrap() < Duration::minutes(2),
        "unanswered: back in its time"
    );
}

/// DW-1302 §7.2: a request whose work all ended closes as replied once
/// the person was told what it came to: by a turn that answers it, or as
/// each of its sessions' outcome was told, by the turns that heard them
/// end, one at a time. One whose one session's outcome was never told is
/// owed back, though another's was; one closed by a tell meanwhile is let
/// be. A turn that set work going for one request alone ties that work to
/// it, and the end of another's work leaves it waiting.
pub(super) async fn a_request_whose_work_ended_closes_once_its_outcomes_are_told(
    store: Arc<dyn BossStore>,
) {
    use crate::boss::closing::BossTurn;
    let c = conversation(store.as_ref()).await;
    let [one, two, three, four, five] = [(); 5].map(|_| Uuid::new_v4().to_string());
    let both_told = set_to_work_for(store.as_ref(), &c, "m1", &[one.as_str(), two.as_str()]).await;
    let one_told =
        set_to_work_for(store.as_ref(), &c, "m2", &[three.as_str(), four.as_str()]).await;
    let closed_by_tell = set_to_work_for(store.as_ref(), &c, "m3", &[five.as_str()]).await;

    let partial = ended(store.as_ref(), c.id, NoticeKind::TurnEnd, &one).await;
    let first = BossTurn::new("t:1".into(), &[]);
    hears(store.as_ref(), &first, &c, &partial, "t:1").await;
    let (kept, at, short) = (Arc::clone(&store), c.clone(), one[..8].to_string());
    in_turn(&first, async move {
        tells_about(&kept, &at, "The first build finished green.", &short).await;
    })
    .await;
    assert!(settled(store.as_ref(), &first).await.is_empty());
    let narrowed = store.item(both_told.id).await.unwrap().unwrap();
    assert!(
        waits::work_waited(&narrowed) && narrowed.due_at == both_told.due_at,
        "its other session still runs: {narrowed:?}"
    );

    let ends = [
        ended(store.as_ref(), c.id, NoticeKind::Failed, &two).await,
        ended(store.as_ref(), c.id, NoticeKind::TurnEnd, &three).await,
        ended(store.as_ref(), c.id, NoticeKind::TurnEnd, &four).await,
        ended(store.as_ref(), c.id, NoticeKind::TurnEnd, &five).await,
    ]
    .concat();
    let last = BossTurn::new("t:2".into(), &[]);
    hears(store.as_ref(), &last, &c, &ends, "t:2").await;
    let (kept, at, (two, four)) = (Arc::clone(&store), c.clone(), (two.clone(), four.clone()));
    in_turn(&last, async move {
        let about = format!("session:{two}");
        tells_about(
            &kept,
            &at,
            "The second build failed on a flaky test.",
            &about,
        )
        .await;
        tells_about(&kept, &at, "The docs are up.", &four).await;
    })
    .await;
    asks::told_naming(
        store.as_ref(),
        &c,
        "The release is out.".into(),
        true,
        None,
        &[closed_by_tell.id],
    )
    .await;
    assert_eq!(
        settled(store.as_ref(), &last).await,
        [both_told.id],
        "each of its outcomes told, named however a boss names them: to be closed as replied"
    );
    let owed = store.item(one_told.id).await.unwrap().unwrap();
    assert!(
        owed.state.is_open() && owed.carry_at.is_some() && owed.waits_on.is_none(),
        "one session's outcome never told: owed back, {owed:?}"
    );
    assert_eq!(
        store.item(closed_by_tell.id).await.unwrap().unwrap().state,
        ItemState::Done,
        "closed by a tell meanwhile, it is let be"
    );

    let mine = asked(store.as_ref(), &c, "m4", "rerun the nightly build").await;
    let (theirs, s1, s2) = (
        asked(store.as_ref(), &c, "m5", "and the docs build").await,
        Uuid::new_v4().to_string(),
        Uuid::new_v4().to_string(),
    );
    for (id, session) in [("m4", &s1), ("m5", &s2)] {
        let (c, _) = given_words(store.as_ref(), &c, &[id]).await;
        waits::set_going(store.as_ref(), &c, waits::Going::of(session, None)).await;
    }
    let end = ended(store.as_ref(), c.id, NoticeKind::TurnEnd, &s1).await;
    let released = waits::work_ended(store.as_ref(), &c, &end, "t:3", waits::unlined)
        .await
        .unwrap();
    assert_eq!(
        released.iter().map(|r| r.ask).collect::<Vec<_>>(),
        [mine.id]
    );
    assert!(
        waits::work_waited(&store.item(theirs.id).await.unwrap().unwrap()),
        "its own session still runs"
    );
}

/// DW-1302 §7.2: a request answered as part of its work ended closes on
/// that answer only once the rest of its work is told too: its last end
/// heard untold, it is owed back.
pub(super) async fn a_request_answered_at_a_partial_end_is_owed_its_last_outcome(
    store: Arc<dyn BossStore>,
) {
    use crate::boss::closing::BossTurn;
    let c = conversation(store.as_ref()).await;
    let [one, two] = [(); 2].map(|_| Uuid::new_v4().to_string());
    let ask = set_to_work_for(store.as_ref(), &c, "m1", &[one.as_str(), two.as_str()]).await;
    let first = BossTurn::new("t:1".into(), &[]);
    let end = ended(store.as_ref(), c.id, NoticeKind::TurnEnd, &one).await;
    hears(store.as_ref(), &first, &c, &end, "t:1").await;
    waits::reply_told(
        store.as_ref(),
        &c,
        &first,
        (&[ask.id], None),
        "The first build finished green.",
    )
    .await;
    assert!(settled(store.as_ref(), &first).await.is_empty());

    let last = BossTurn::new("t:2".into(), &[]);
    let end = ended(store.as_ref(), c.id, NoticeKind::TurnEnd, &two).await;
    hears(store.as_ref(), &last, &c, &end, "t:2").await;
    assert!(
        settled(store.as_ref(), &last).await.is_empty(),
        "answered only as its first work ended: not closed"
    );
    let owed = store.item(ask.id).await.unwrap().unwrap();
    assert!(
        owed.state.is_open() && owed.waits_on.is_none() && owed.carry_at.is_some(),
        "owed back, still to be told how its last work came out: {owed:?}"
    );
}

/// DW-1302 §7.2: the end a turn hears of a request's work, and what it
/// told of it, count only once that turn is kept: in a follow-up it never
/// took, or a turn never kept, the work is put back to going on as it
/// was, and the end given again releases it again. An end heard in a
/// follow-up it took settles it by what the turn told. An end given again
/// once its work ended by it, still untold, as after a crash, releases it
/// again; one made before the work was set going ends nothing.
pub(super) async fn the_end_of_work_counts_only_in_a_turn_that_heard_it(store: Arc<dyn BossStore>) {
    use crate::boss::closing::BossTurn;
    let c = conversation(store.as_ref()).await;
    let session = Uuid::new_v4().to_string();
    let stale = ended(store.as_ref(), c.id, NoticeKind::TurnEnd, &session).await;
    tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    let ask = set_to_work_for(store.as_ref(), &c, "m1", &[session.as_str()]).await;
    assert!(
        waits::work_ended(store.as_ref(), &c, &stale, "t:0", waits::unlined)
            .await
            .unwrap()
            .is_empty(),
        "an end made before the work was set going is of other work"
    );
    let end = ended(store.as_ref(), c.id, NoticeKind::TurnEnd, &session).await;

    let turn = BossTurn::new("t:1".into(), &[]);
    hears(store.as_ref(), &turn, &c, &end, "t:1:1").await;
    let untaken = turn.work(|w| w.take_released(|r| r.give == "t:1:1"));
    assert_eq!(untaken.len(), 1);
    waits::unrelease(store.as_ref(), &untaken).await.unwrap();
    let again = store.item(ask.id).await.unwrap().unwrap();
    assert_eq!(
        (again.waits_on.as_deref(), again.due_at, again.carry_at),
        (ask.waits_on.as_deref(), ask.due_at, None),
        "a follow-up never taken: going on as it was"
    );

    let released = waits::work_ended(store.as_ref(), &c, &end, "t:2", waits::unlined)
        .await
        .unwrap();
    assert_eq!(released.len(), 1, "the end given again ends it again");
    let regiven: Vec<Notice> = end
        .iter()
        .map(|n| Notice {
            gives: 2,
            ..n.clone()
        })
        .collect();
    hears(store.as_ref(), &turn, &c, &regiven, "t:1:2").await;
    let (kept, at, about) = (Arc::clone(&store), c.clone(), session.clone());
    in_turn(&turn, async move {
        tells_about(&kept, &at, "The nightly build finished green.", &about).await;
    })
    .await;
    assert_eq!(
        settled(store.as_ref(), &turn).await,
        [ask.id],
        "its end given again, its turn lost before it settled: released again, its outcome told"
    );
}

/// DW-1302 §7.2: a turn that heard a request's work end and set a session
/// going again, Watch's as much as main's, the same one or another, leaves
/// the request waiting on it, though it told the person how it came out:
/// that work may be its, and what it comes to is still owed. An outcome a
/// reply answered at a partial end is kept for when the rest of its work
/// ends.
pub(super) async fn a_request_whose_work_is_set_going_again_waits_on_it_again(
    store: Arc<dyn BossStore>,
) {
    use crate::boss::closing::BossTurn;
    let c = conversation(store.as_ref()).await;
    let watch = store
        .ensure_watch(Uuid::new_v4(), &c, "watch-row")
        .await
        .unwrap();
    let [rerun, other] = [(); 2].map(|_| Uuid::new_v4().to_string());
    let again = set_to_work_for(store.as_ref(), &c, "m1", &[rerun.as_str()]).await;
    let elsewhere = set_to_work_for(store.as_ref(), &c, "m2", &[other.as_str()]).await;
    for (session, sent_to) in [
        (&rerun, rerun.clone()),
        (&other, Uuid::new_v4().to_string()),
    ] {
        let end = ended(store.as_ref(), watch.id, NoticeKind::Failed, session).await;
        let turn = BossTurn::new(format!("w:{session}"), &[]);
        hears(store.as_ref(), &turn, &watch, &end, "w").await;
        let (kept, at, about) = (Arc::clone(&store), watch.clone(), session.clone());
        in_turn(&turn, async move {
            tells_about(
                &kept,
                &at,
                "The nightly build failed on a flaky test.",
                &about,
            )
            .await;
            waits::set_going(kept.as_ref(), &at, waits::Going::of(&sent_to, None)).await;
        })
        .await;
        assert!(
            settled(store.as_ref(), &turn).await.is_empty(),
            "set going again: still owed"
        );
    }
    for (id, sent) in [(again.id, &rerun), (elsewhere.id, &other)] {
        let waiting = store.item(id).await.unwrap().unwrap();
        let going: Vec<_> = waiting.work.iter().filter(|w| w.ended.is_none()).collect();
        assert!(
            waits::work_waited(&waiting)
                && waiting.carry_at.is_none()
                && matches!(going.as_slice(), [w] if w.told.is_none())
                && waiting
                    .work
                    .iter()
                    .all(|w| w.ended.is_some() == w.told.is_some() && w.tied)
                && (id != again.id || going.iter().any(|w| &w.session == sent)),
            "waiting on the work set going again, what it told kept: {waiting:?}"
        );
    }

    let [one, two] = [(); 2].map(|_| Uuid::new_v4().to_string());
    let both = set_to_work_for(store.as_ref(), &c, "m3", &[one.as_str(), two.as_str()]).await;
    let first = BossTurn::new("t:1".into(), &[]);
    let end = ended(store.as_ref(), c.id, NoticeKind::TurnEnd, &one).await;
    hears(store.as_ref(), &first, &c, &end, "t:1").await;
    waits::reply_told(
        store.as_ref(),
        &c,
        &first,
        (&[both.id], None),
        "The first build finished green.",
    )
    .await;
    assert!(settled(store.as_ref(), &first).await.is_empty());
    let last = BossTurn::new("t:2".into(), &[]);
    let end = ended(store.as_ref(), c.id, NoticeKind::TurnEnd, &two).await;
    hears(store.as_ref(), &last, &c, &end, "t:2").await;
    let (kept, at) = (Arc::clone(&store), c.clone());
    in_turn(&last, async move {
        tells_about(&kept, &at, "The docs build finished green.", &two).await;
    })
    .await;
    assert_eq!(
        settled(store.as_ref(), &last).await,
        [both.id],
        "its first outcome answered by a reply, its last told: to be closed"
    );
}

/// The re-review's shape: a turn given two requests hears the work of one
/// end, sets another session going beside them both, and says nothing to
/// either. That work is kept by both, tied to neither, as either may be
/// its; the outcome of the ended work is still owed, so once the new work
/// ends, told of, each comes back to the boss rather than closing.
pub(super) async fn work_set_going_after_an_end_keeps_the_outcome_still_owed(
    store: Arc<dyn BossStore>,
) {
    use crate::boss::closing::BossTurn;
    let c = conversation(store.as_ref()).await;
    let [x, y] = [(); 2].map(|_| Uuid::new_v4().to_string());
    let ask = set_to_work_for(store.as_ref(), &c, "m1", &[x.as_str()]).await;
    let beside = asked(store.as_ref(), &c, "m2", "and who owns the docs?").await;
    let (c, id) = given_words(store.as_ref(), &c, &["m1", "m2"]).await;
    let turn = BossTurn::new(id, &[]);
    let end = ended(store.as_ref(), c.id, NoticeKind::TurnEnd, &x).await;
    hears(store.as_ref(), &turn, &c, &end, "t").await;
    let (kept, at, going) = (Arc::clone(&store), c.clone(), y.clone());
    in_turn(&turn, async move {
        waits::set_going(kept.as_ref(), &at, waits::Going::of(&going, None)).await;
    })
    .await;
    let both = store.item(ask.id).await.unwrap().unwrap();
    assert_eq!(
        both.work
            .iter()
            .map(|w| (w.session.as_str(), w.ended.is_some()))
            .collect::<Vec<_>>(),
        [(x.as_str(), true), (y.as_str(), false)],
        "the ended work's outcome is still owed: {both:?}"
    );
    assert!(
        turn.work(|w| w.take_ending(true, Utc::now())).is_empty(),
        "tied to neither and told neither: kept by both"
    );
    assert!(settled(store.as_ref(), &turn).await.is_empty());
    assert!(waits::work_waited(
        &store.item(beside.id).await.unwrap().unwrap()
    ));

    let last = BossTurn::new("t:2".into(), &[]);
    let end = ended(store.as_ref(), c.id, NoticeKind::TurnEnd, &y).await;
    hears(store.as_ref(), &last, &c, &end, "t:2").await;
    let (kept, at, about) = (Arc::clone(&store), c.clone(), y.clone());
    in_turn(&last, async move {
        tells_about(&kept, &at, "The docs build finished green.", &about).await;
    })
    .await;
    assert!(
        settled(store.as_ref(), &last).await.is_empty(),
        "its first work's outcome never told, and the work told of tied to neither: none closed"
    );
    for id in [ask.id, beside.id] {
        let owed = store.item(id).await.unwrap().unwrap();
        assert!(
            owed.state.is_open() && owed.waits_on.is_none() && owed.carry_at.is_some(),
            "owed back, to be answered: {owed:?}"
        );
    }
}

/// Work the turn set going for two requests, tied to neither, whose
/// outcome the person is told of in a word about its session kept for the
/// roundup: neither closes, each comes back once with what they were told,
/// and the boss closes each with crew.work done, telling them nothing
/// more.
pub(super) async fn a_request_told_of_untied_work_comes_back_and_closes_quietly(
    store: Arc<dyn BossStore>,
) {
    use crate::boss::closing::BossTurn;
    let c = conversation(store.as_ref()).await;
    let asks = [
        asked(store.as_ref(), &c, "m1", "rerun the nightly build").await,
        asked(store.as_ref(), &c, "m2", "and the docs build").await,
    ];
    let (c, id) = given_words(store.as_ref(), &c, &["m1", "m2"]).await;
    let session = Uuid::new_v4().to_string();
    let turn = BossTurn::new(id, &[]);
    let (kept, at, going) = (Arc::clone(&store), c.clone(), session.clone());
    in_turn(&turn, async move {
        waits::set_going(kept.as_ref(), &at, waits::Going::of(&going, None)).await;
    })
    .await;
    waits::turn_left(store.as_ref(), &turn, true).await.unwrap();

    let watch = store
        .ensure_watch(Uuid::new_v4(), &c, "watch-row")
        .await
        .unwrap();
    let end = ended(store.as_ref(), watch.id, NoticeKind::TurnEnd, &session).await;
    let heard = BossTurn::new("w:1".into(), &[]);
    hears(store.as_ref(), &heard, &watch, &end, "w:1").await;
    let told = "The nightly and the docs builds are both green.";
    let (kept, at, about) = (Arc::clone(&store), watch.clone(), session.clone());
    in_turn(&heard, async move {
        tells_about(&kept, &at, told, &about).await;
    })
    .await;
    assert!(
        settled(store.as_ref(), &heard).await.is_empty(),
        "tied to neither: neither closes"
    );
    for ask in &asks {
        let owed = store.item(ask.id).await.unwrap().unwrap();
        assert!(
            owed.state.is_open() && owed.waits_on.is_none() && owed.carry_at.is_some(),
            "{owed:?}"
        );
        let now = Utc::now().trunc_subsecs(6) - Duration::seconds(1);
        assert!(store.carry(ask.id, owed.carry_at, now).await.unwrap());
    }
    told_carried(&store).await;
    let back: Vec<Notice> = store
        .pending(c.id, 40)
        .await
        .unwrap()
        .into_iter()
        .filter(|n| n.notice.kind == NoticeKind::CarryOn)
        .collect();
    for ask in &asks {
        let about = format!("item:{}", ask.id);
        let notices: Vec<&Notice> = back
            .iter()
            .filter(|n| n.notice.about.as_deref() == Some(about.as_str()))
            .collect();
        assert!(
            matches!(notices.as_slice(), [n] if n.notice.text.contains(told)
                && n.notice.text
                    .contains("If that answers it, mark it done with crew.work and tell them nothing more")),
            "back once, saying what they were told: {notices:?}"
        );
        let (ok, said) = call(
            &store,
            &c,
            json!({ "action": "done", "id": ask.id.to_string() }),
        )
        .await;
        assert!(ok, "closed without telling them again: {said}");
        assert_eq!(
            store.item(ask.id).await.unwrap().unwrap().state,
            ItemState::Done
        );
    }
}

/// Two ends of a request's work heard at once, on two replicas, both
/// count: the request waits on nothing once both are in, released once.
pub(super) async fn ends_of_a_requests_work_heard_at_once_both_count(store: Arc<dyn BossStore>) {
    let c = conversation(store.as_ref()).await;
    let [one, two] = [(); 2].map(|_| Uuid::new_v4().to_string());
    let ask = set_to_work_for(store.as_ref(), &c, "m1", &[one.as_str(), two.as_str()]).await;
    let ends = [
        ended(store.as_ref(), c.id, NoticeKind::TurnEnd, &one).await,
        ended(store.as_ref(), c.id, NoticeKind::TurnEnd, &two).await,
    ];
    let (first, second) = tokio::join!(
        waits::work_ended(store.as_ref(), &c, &ends[0], "a", waits::unlined),
        waits::work_ended(store.as_ref(), &c, &ends[1], "b", waits::unlined),
    );
    let released = [first.unwrap(), second.unwrap()].concat();
    assert_eq!(released.len(), 2, "both ends count: {released:?}");
    let now = store.item(ask.id).await.unwrap().unwrap();
    assert!(now.work.iter().all(|w| w.ended.is_some()), "{now:?}");
    assert_eq!((now.waits_on, now.carry_at), (None, ask.due_at));
    assert_eq!(
        waits::settle(store.as_ref(), &released)
            .await
            .unwrap()
            .len(),
        0,
        "released once, its outcomes untold: owed back"
    );

    let [three, four] = [(); 2].map(|_| Uuid::new_v4().to_string());
    let both = set_to_work_for(store.as_ref(), &c, "m2", &[three.as_str(), four.as_str()]).await;
    let at_once = [
        ended(store.as_ref(), c.id, NoticeKind::TurnEnd, &three).await,
        ended(store.as_ref(), c.id, NoticeKind::TurnEnd, &four).await,
    ]
    .concat();
    let released = waits::work_ended(store.as_ref(), &c, &at_once, "c", waits::unlined)
        .await
        .unwrap();
    assert_eq!(
        released.iter().map(|r| r.ask).collect::<Vec<_>>(),
        [both.id, both.id],
        "two ends given at once each count"
    );
    assert!(!waits::work_waited(
        &store.item(both.id).await.unwrap().unwrap()
    ));
}

/// Work counted from before its call was sent ends by an end made before
/// that call answered: the session was quick, not at other work.
pub(super) async fn work_ended_before_its_call_answered_ends_it(store: Arc<dyn BossStore>) {
    let c = conversation(store.as_ref()).await;
    let session = Uuid::new_v4().to_string();
    let ask = asked(store.as_ref(), &c, "m1", "rerun the nightly build").await;
    let (c, _) = given_words(store.as_ref(), &c, &["m1"]).await;
    let sent = store.now().await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    let quick = ended(store.as_ref(), c.id, NoticeKind::TurnEnd, &session).await;
    let going = waits::Going::of(&session, None).map(|g| g.since(Some(sent)));
    waits::set_going(store.as_ref(), &c, going).await;
    let released = waits::work_ended(store.as_ref(), &c, &quick, "t:1", waits::unlined)
        .await
        .unwrap();
    assert_eq!(released.iter().map(|r| r.ask).collect::<Vec<_>>(), [ask.id]);
}

/// DW-1302 §7.2: work sent behind the turn its session is in waits past
/// that turn's end, heard once or given again, and ends with the turn
/// after it.
pub(super) async fn work_sent_behind_a_sessions_turn_ends_with_the_turn_after(
    store: Arc<dyn BossStore>,
) {
    let c = conversation(store.as_ref()).await;
    let session = Uuid::new_v4().to_string();
    let ask = asked(store.as_ref(), &c, "m1", "rerun the nightly build").await;
    let (c, _) = given_words(store.as_ref(), &c, &["m1"]).await;
    let going = waits::Going::of(&session, None).map(|g| g.behind(true));
    waits::set_going(store.as_ref(), &c, going).await;
    let current = ended(store.as_ref(), c.id, NoticeKind::TurnEnd, &session).await;
    for give in ["t:1", "t:2"] {
        assert!(
            waits::work_ended(store.as_ref(), &c, &current, give, waits::unlined)
                .await
                .unwrap()
                .is_empty(),
            "the end of the turn it went in behind is not its"
        );
    }
    assert!(waits::work_waited(
        &store.item(ask.id).await.unwrap().unwrap()
    ));
    let its_own = ended(store.as_ref(), c.id, NoticeKind::TurnEnd, &session).await;
    let released = waits::work_ended(store.as_ref(), &c, &its_own, "t:3", waits::unlined)
        .await
        .unwrap();
    assert_eq!(released.iter().map(|r| r.ask).collect::<Vec<_>>(), [ask.id]);
}

/// A request come back to the boss to carry on waits on the work its turn
/// sets going for it, as one the person's words gave it does; one a helper
/// holds is closed as replied once Watch, hearing its work end, told what
/// answers it.
pub(super) async fn work_set_going_for_a_request_come_back_or_helped_holds_it(
    store: Arc<dyn BossStore>,
) {
    use crate::boss::closing::BossTurn;
    let c = conversation(store.as_ref()).await;
    let ask = asked(store.as_ref(), &c, "m1", "is the nightly build green?").await;
    let given = carried_on(store.as_ref(), &c, &[ask.id]).await;
    let turn = BossTurn::new("t:1".into(), &given);
    let session = Uuid::new_v4().to_string();
    let (kept, at, going) = (Arc::clone(&store), c.clone(), session.clone());
    in_turn(&turn, async move {
        waits::set_going(kept.as_ref(), &at, waits::Going::of(&going, None)).await;
    })
    .await;
    assert!(
        waits::work_waited(&store.item(ask.id).await.unwrap().unwrap()),
        "come back to carry on: it waits on its work"
    );
    assert!(
        turn.work(|w| w.take_ending(true, Utc::now())).is_empty(),
        "come back alone, it is that work's"
    );

    let helper = helped_with(store.as_ref(), &c, ask.id, "row-1").await;
    let watch = store
        .ensure_watch(Uuid::new_v4(), &c, "watch-row")
        .await
        .unwrap();
    let end = ended(store.as_ref(), watch.id, NoticeKind::TurnEnd, &session).await;
    let heard = BossTurn::new("w:1".into(), &[]);
    hears(store.as_ref(), &heard, &watch, &end, "w:1").await;
    waits::reply_told(
        store.as_ref(),
        &watch,
        &heard,
        (&[ask.id], None),
        "The nightly build is green.",
    )
    .await;
    let answered = waits::settle(store.as_ref(), &heard.work(|w| w.take_released(|_| true)))
        .await
        .unwrap();
    assert_eq!(
        answered
            .iter()
            .map(|a| (a.id, a.held_by))
            .collect::<Vec<_>>(),
        [(ask.id, Some(helper.id))],
        "its helper holds it: Watch's answer closes it all the same"
    );
    let bosses = crate::boss::Bosses::local(Arc::clone(&store));
    let now = store.now().await.unwrap();
    for answer in answered {
        crate::boss::reply::closed_as_replied(&bosses, &watch, answer, now)
            .await
            .unwrap();
    }
    assert_eq!(
        store.item(ask.id).await.unwrap().unwrap().state,
        ItemState::Done
    );
    let told = format!(
        "channel:{}:{}:{}",
        helper.id,
        crate::boss::channels::Event::Answered.as_str(),
        ask.id
    );
    assert!(
        store
            .pending(c.id, 40)
            .await
            .unwrap()
            .iter()
            .any(|n| n.notice.dedupe == told),
        "main is told its helper's request was answered"
    );
}

/// The `carry_on` notices of `asks`, come back to `c`'s boss, as given.
async fn carried_on(store: &dyn BossStore, c: &Conversation, asks: &[Uuid]) -> Vec<Notice> {
    let mut seqs = Vec::new();
    for ask in asks {
        let seq = store
            .record(&NewNotice {
                conversation: c.id,
                kind: NoticeKind::CarryOn,
                source: "hub".into(),
                about: Some(format!("item:{ask}")),
                dedupe: format!("carry_on:{ask}:1"),
                text: "Not finished.".into(),
                at: Utc::now(),
                digest: None,
            })
            .await
            .unwrap();
        seqs.extend(seq);
    }
    store
        .pending(c.id, 40)
        .await
        .unwrap()
        .into_iter()
        .filter(|n| seqs.contains(&n.seq))
        .collect()
}

/// The request of the person's words `id` said to another conversation,
/// on `c`'s list: one `c`'s word naming none never replies to.
async fn left_ask(store: &dyn BossStore, c: &Conversation, id: &str, words: &str) -> WorkItem {
    let words = NewNotice {
        conversation: Uuid::new_v4(),
        kind: NoticeKind::Person,
        source: "desk".into(),
        about: None,
        dedupe: format!("dm:{id}"),
        text: words.into(),
        at: Utc::now().trunc_subsecs(6),
        digest: None,
    };
    let left = asks::asked(words.conversation, c.id, &words, Utc::now()).unwrap();
    store.add_item(&left).await.unwrap()
}

/// The session a turn of `c`, given `asks` come back to carry on as
/// `give`, sets going for them.
async fn going_for(
    store: &Arc<dyn BossStore>,
    c: &Conversation,
    give: &str,
    asks: &[Uuid],
) -> String {
    use crate::boss::closing::BossTurn;
    let session = Uuid::new_v4().to_string();
    let given = carried_on(store.as_ref(), c, asks).await;
    let turn = BossTurn::new(give.into(), &given);
    let (kept, at, going) = (Arc::clone(store), c.clone(), session.clone());
    in_turn(&turn, async move {
        waits::set_going(kept.as_ref(), &at, waits::Going::of(&going, None)).await;
    })
    .await;
    for ask in asks {
        assert!(waits::work_waited(
            &store.item(*ask).await.unwrap().unwrap()
        ));
    }
    session
}

/// The helper of `c`, anchored at `row`, that `ask` is handed to.
async fn helped_with(
    store: &dyn BossStore,
    c: &Conversation,
    ask: Uuid,
    row: &str,
) -> Conversation {
    let helper = store
        .ensure_helper(Uuid::new_v4(), c, ask, row)
        .await
        .unwrap();
    assert!(store.hand(ask, helper.id).await.unwrap());
    helper
}

/// Asserts `ask`, in the case `case`, was told no reply: open, unreplied
/// and owed back.
async fn owed_back(store: &dyn BossStore, ask: Uuid, case: &str) {
    let back = store.item(ask).await.unwrap().unwrap();
    assert!(
        back.state.is_open() && asks::unreplied(&back) && back.carry_at.is_some(),
        "no reply on it: owed back to be named, case {case}: {back:?}"
    );
}

/// Main telling the person of a session's ended work, or replying to the
/// request it came back with, naming none, is no reply on one of that
/// work's a helper holds, or one of words said to another: neither is
/// replied to nor closed, and each comes back for main to name.
pub(super) async fn main_telling_unnamed_of_work_held_or_left_replies_to_none(
    store: Arc<dyn BossStore>,
) {
    use crate::boss::closing::BossTurn;
    let c = conversation(store.as_ref()).await;
    let cases = [(true, false), (false, false), (true, true), (false, true)];
    for (n, (held, replies)) in cases.into_iter().enumerate() {
        let id = format!("m{n}");
        let ask = match held {
            true => asked(store.as_ref(), &c, &id, "is the build green?").await,
            false => left_ask(store.as_ref(), &c, &id, "and the docs build?").await,
        }
        .id;
        let session = going_for(&store, &c, &format!("t:{n}"), &[ask]).await;
        if held {
            helped_with(store.as_ref(), &c, ask, &format!("row-{n}")).await;
        }

        let end = ended(store.as_ref(), c.id, NoticeKind::TurnEnd, &session).await;
        let give = format!("t:{n}:heard");
        let heard = BossTurn::new(give.clone(), &[]);
        hears(store.as_ref(), &heard, &c, &end, &give).await;
        let said = "The build finished green.";
        match replies {
            true => waits::reply_told(store.as_ref(), &c, &heard, (&[ask], None), said).await,
            false => {
                let (kept, at, about) =
                    (Arc::clone(&store), c.clone(), format!("session:{session}"));
                in_turn(&heard, async move {
                    tells_about(&kept, &at, said, &about).await;
                })
                .await;
            }
        }
        assert!(settled(store.as_ref(), &heard).await.is_empty(), "case {n}");
        owed_back(store.as_ref(), ask, &n.to_string()).await;
    }
}

/// Main telling the person of a session's ended work is a reply on the
/// requests it names, a helper's too, but on no other of that work's that
/// a word naming none is no reply on: one a helper holds, of words said to
/// another, or of theirs said elsewhere than it told them. Those come back
/// for main to name.
pub(super) async fn main_naming_requests_of_work_replies_to_those_alone(store: Arc<dyn BossStore>) {
    use crate::boss::closing::BossTurn;
    let c = conversation(store.as_ref()).await;
    let tells =
        |give: &'static str, session: String, asks: Vec<Uuid>, place: Option<&'static str>| {
            let (store, c) = (Arc::clone(&store), c.clone());
            async move {
                let turn = BossTurn::new(give.into(), &[]);
                let end = ended(store.as_ref(), c.id, NoticeKind::TurnEnd, &session).await;
                hears(store.as_ref(), &turn, &c, &end, give).await;
                let about = format!("session:{session}");
                let (kept, at) = (Arc::clone(&store), c.clone());
                in_turn(&turn, async move {
                    let named = !asks.is_empty();
                    waits::told(
                        kept.as_ref(),
                        &at,
                        ("The build finished green.", None, false),
                        (&asks, named),
                        place,
                        Some(about.as_str()),
                    )
                    .await;
                })
                .await;
                settled(store.as_ref(), &turn).await
            }
        };
    let replied = |ask: Uuid| {
        let store = Arc::clone(&store);
        async move { !asks::unreplied(&store.item(ask).await.unwrap().unwrap()) }
    };

    let named = asked(store.as_ref(), &c, "m1", "is the nightly build green?").await;
    let held = asked(store.as_ref(), &c, "m2", "and the docs build?").await;
    let session = Uuid::new_v4().to_string();
    let (given, _) = given_words(store.as_ref(), &c, &["m1", "m2"]).await;
    waits::set_going(store.as_ref(), &given, waits::Going::of(&session, None)).await;
    helped_with(store.as_ref(), &c, held.id, "row-1").await;
    let closing = tells("t:1", session, vec![named.id], None).await;
    assert_eq!(closing, [named.id], "held by a helper and not named");
    assert!(replied(named.id).await);
    owed_back(store.as_ref(), held.id, "held").await;

    let own = asked(store.as_ref(), &c, "m3", "is the release out?").await;
    let left = left_ask(store.as_ref(), &c, "m4", "and the changelog?").await;
    let session = going_for(&store, &c, "t:2", &[own.id, left.id]).await;
    let closing = tells("t:3", session, vec![own.id], None).await;
    assert_eq!(closing, [own.id], "said to another and not named");
    owed_back(store.as_ref(), left.id, "left").await;

    let elsewhere = asked_in(store.as_ref(), &c, "thread:p1:m5", "is the deploy done?").await;
    let session = going_for(&store, &c, "t:4", &[elsewhere.id]).await;
    let dm = Some(crate::boss::person::DM);
    let closing = tells("t:5", session, Vec::new(), dm).await;
    assert!(closing.is_empty(), "said in a thread, told in the DM");
    owed_back(store.as_ref(), elsewhere.id, "elsewhere").await;

    let helped = asked(store.as_ref(), &c, "m6", "is the backup done?").await;
    let session = going_for(&store, &c, "t:6", &[helped.id]).await;
    helped_with(store.as_ref(), &c, helped.id, "row-2").await;
    assert_eq!(
        tells("t:7", session, vec![helped.id], None).await,
        [helped.id],
        "named, a helper's is answered: to be closed as replied"
    );
    assert!(replied(helped.id).await);
}

/// Main telling the person of a session's ended work, naming none, tells
/// the outcome of the work it set going for a task of its own, which is no
/// ask of the person's words: that task's work is told, to be closed.
pub(super) async fn main_telling_unnamed_of_its_own_tasks_work_tells_it(store: Arc<dyn BossStore>) {
    use crate::boss::closing::BossTurn;
    let c = conversation(store.as_ref()).await;
    let session = Uuid::new_v4().to_string();
    let now = store.now().await.unwrap();
    let task = store
        .add_item(&blank(Uuid::new_v4(), c.id, now, now))
        .await
        .unwrap();
    let waiting = waits::waiting_on(
        &session,
        now - Duration::seconds(1),
        now + Duration::hours(2),
    );
    assert!(store.rewait(&task, &waiting).await.unwrap());
    let end = ended(store.as_ref(), c.id, NoticeKind::TurnEnd, &session).await;
    let heard = BossTurn::new("t:1".into(), &[]);
    hears(store.as_ref(), &heard, &c, &end, "t:1").await;
    let (kept, at, about) = (Arc::clone(&store), c.clone(), format!("session:{session}"));
    in_turn(&heard, async move {
        tells_about(&kept, &at, "The build finished green.", &about).await;
    })
    .await;
    let told = store.item(task.id).await.unwrap().unwrap();
    assert!(
        !told.work.is_empty()
            && told
                .work
                .iter()
                .all(|w| w.ended.is_some() && w.told.is_some()),
        "its own work's outcome is told: {told:?}"
    );
}

/// Of the person's requests a kept turn served more than one with the
/// work it set going, each it gave any words to, if only to hold them on,
/// keeps waiting on that work: the one its words named alone is tied to
/// it. Once one is tied, one given no words at all was never that work's
/// and comes back to be answered, come back to carry on or not; holding
/// them all off, naming none, it lets go of none, as either may be its.
pub(super) async fn work_set_going_beside_a_request_given_no_words_is_let_go(
    store: Arc<dyn BossStore>,
) {
    use crate::boss::closing::BossTurn;
    let c = conversation(store.as_ref()).await;
    let named = asked(store.as_ref(), &c, "m1", "rerun the nightly build").await;
    let beside = asked(store.as_ref(), &c, "m2", "and who owns the docs?").await;
    let (c, id) = given_words(store.as_ref(), &c, &["m1", "m2"]).await;
    let turn = BossTurn::new(id, &[]);
    let (kept, at) = (Arc::clone(&store), c.clone());
    let (session, naming) = (Uuid::new_v4().to_string(), named.id);
    in_turn(&turn, async move {
        waits::set_going(kept.as_ref(), &at, waits::Going::of(&session, None)).await;
        let held_off = ("On it: checking the failed CI run now.", None, false);
        waits::told(kept.as_ref(), &at, held_off, (&[], false), None, None).await;
        let said = ("I asked the build session to rerun it.", None, false);
        waits::told(kept.as_ref(), &at, said, (&[naming], true), None, None).await;
    })
    .await;
    waits::turn_left(store.as_ref(), &turn, true).await.unwrap();
    let tied = |ask: &WorkItem| waits::work_waited(ask) && ask.work.iter().all(|w| w.tied);
    assert!(tied(&store.item(named.id).await.unwrap().unwrap()));
    let held = store.item(beside.id).await.unwrap().unwrap();
    assert!(
        waits::work_waited(&held) && held.work.iter().all(|w| !w.tied),
        "held off, it waits, tied to nothing: {held:?}"
    );

    let c = conversation(store.as_ref()).await;
    let held = [
        asked(store.as_ref(), &c, "m3", "rerun the nightly build").await,
        asked(store.as_ref(), &c, "m4", "and the docs build").await,
    ];
    let (c, id) = given_words(store.as_ref(), &c, &["m3", "m4"]).await;
    let turn = BossTurn::new(id, &[]);
    let (kept, at, session) = (Arc::clone(&store), c.clone(), Uuid::new_v4().to_string());
    in_turn(&turn, async move {
        waits::set_going(kept.as_ref(), &at, waits::Going::of(&session, None)).await;
        let held_off = ("On it: checking the failed CI run now.", None, false);
        waits::told(kept.as_ref(), &at, held_off, (&[], false), None, None).await;
    })
    .await;
    assert!(
        turn.work(|w| w.take_ending(true, Utc::now())).is_empty(),
        "held off both, naming neither: neither let go"
    );
    for ask in &held {
        let waiting = store.item(ask.id).await.unwrap().unwrap();
        assert!(
            waits::work_waited(&waiting) && waiting.carry_at.is_none(),
            "{waiting:?}"
        );
    }

    let c = conversation(store.as_ref()).await;
    let carried = [
        asked(store.as_ref(), &c, "m5", "rerun the nightly build").await,
        asked(store.as_ref(), &c, "m6", "and the docs build").await,
    ];
    let ids: Vec<Uuid> = carried.iter().map(|a| a.id).collect();
    let given = carried_on(store.as_ref(), &c, &ids).await;
    let turn = BossTurn::new("t:carried".into(), &given);
    let (kept, at) = (Arc::clone(&store), c.clone());
    let (session, naming) = (Uuid::new_v4().to_string(), ids[0]);
    in_turn(&turn, async move {
        waits::set_going(kept.as_ref(), &at, waits::Going::of(&session, None)).await;
        let said = ("On it: checking the nightly run now.", None, false);
        waits::told(kept.as_ref(), &at, said, (&[naming], true), None, None).await;
    })
    .await;
    waits::turn_left(store.as_ref(), &turn, true).await.unwrap();
    assert!(tied(&store.item(ids[0]).await.unwrap().unwrap()));
    let let_go = store.item(ids[1]).await.unwrap().unwrap();
    assert!(
        let_go.waits_on.is_none() && let_go.work.is_empty() && let_go.carry_at.is_some(),
        "come back to carry on, given no words beside the one named: let go, owed back, {let_go:?}"
    );
}

/// DW-1302 §7.2: a request whose work is never heard to end, due while a
/// session of it is still at work, or one the hub can't tell is, is due
/// again later; once none is, it
/// is released with no due notice of its own, comes back to the boss
/// saying its work was never heard to end, and from then on as any, given
/// up on its most times back.
pub(super) async fn a_request_whose_work_never_ends_comes_back_when_due(store: Arc<dyn BossStore>) {
    let c = conversation(store.as_ref()).await;
    let ask = asked(store.as_ref(), &c, "m1", "is the nightly build green?").await;
    let due = Utc::now().trunc_subsecs(6) - Duration::seconds(1);
    let session = Uuid::new_v4().to_string();
    let waiting = waits::waiting_on(&session, due - Duration::hours(1), due);
    assert!(store.rewait(&ask, &waiting).await.unwrap());
    let asked_of = std::sync::Mutex::new(Vec::new());
    let swept = tell_due(store.as_ref(), 100, &HashSet::new(), |sessions| {
        asked_of.lock().unwrap().push(sessions);
        async { Some(true) }
    })
    .await
    .unwrap();
    assert!(swept.failed.is_empty(), "{swept:?}");
    assert_eq!(*asked_of.lock().unwrap(), [vec![session.clone()]]);
    let still = store.item(ask.id).await.unwrap().unwrap();
    assert!(
        waits::work_waited(&still)
            && still.due_at.unwrap() - Utc::now() > Duration::minutes(60)
            && still.carry_at.is_none(),
        "its session still at work: due again later, {still:?}"
    );

    let waiting = waits::waiting_on(&session, due - Duration::hours(1), due);
    assert!(store
        .rewait(
            &still,
            &crate::boss::store::WorkWait {
                due_at: waiting.due_at,
                ..still.work_wait()
            }
        )
        .await
        .unwrap());
    let unknown = tell_due(store.as_ref(), 100, &HashSet::new(), |_| async { None })
        .await
        .unwrap();
    assert!(unknown.failed.is_empty(), "{unknown:?}");
    let put_off = store.item(ask.id).await.unwrap().unwrap();
    assert!(
        waits::work_waited(&put_off) && put_off.due_at > waiting.due_at,
        "whether it is at work unknown, it isn't ended: put off, {put_off:?}"
    );
    assert!(store
        .rewait(
            &put_off,
            &crate::boss::store::WorkWait {
                due_at: waiting.due_at,
                ..put_off.work_wait()
            }
        )
        .await
        .unwrap());
    let swept = tell_due(store.as_ref(), 100, &HashSet::new(), |_| async {
        Some(false)
    })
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

    let back = || async {
        told_carried(&store)
            .await
            .iter()
            .filter(|(of, _)| *of == c.id)
            .count()
    };
    assert_eq!(back().await, 1, "back to main now");
    let carried: Vec<Notice> = store
        .pending(c.id, 40)
        .await
        .unwrap()
        .into_iter()
        .filter(|n| n.notice.kind == NoticeKind::CarryOn)
        .collect();
    assert!(
        carried.iter().any(|n| n.notice.text.starts_with(
            "Back from its work: the person asked this, and the work you set going for it wasn't heard to end"
        )),
        "{carried:?}"
    );
    assert!(
        store.item(ask.id).await.unwrap().unwrap().work.is_empty(),
        "back to carry on, the work it waited on is forgotten"
    );
    for _ in 1..asks::CARRIES_MAX {
        store
            .carry(
                ask.id,
                None,
                Utc::now().trunc_subsecs(6) - Duration::seconds(1),
            )
            .await
            .unwrap();
        assert_eq!(back().await, 1);
    }
    let stuck = asks::after_turn(store.as_ref(), &c).await.unwrap();
    assert_eq!(
        stuck.iter().map(|a| a.id).collect::<Vec<_>>(),
        [ask.id],
        "given up as ever, for the person to be told"
    );
}

/// DW-1302 §7.2: work still at work when due is put off no further than
/// [`waits::WORK_RUNS_MAX`] from when it was set going; past that, the
/// request comes back to the boss all the same, saying its work still runs,
/// without its sessions being looked at again.
pub(super) async fn work_running_past_its_most_comes_back_all_the_same(store: Arc<dyn BossStore>) {
    let c = conversation(store.as_ref()).await;
    let ask = asked(store.as_ref(), &c, "m1", "is the nightly build green?").await;
    let now = Utc::now().trunc_subsecs(6);
    let session = Uuid::new_v4().to_string();
    let since = now - waits::WORK_RUNS_MAX + Duration::minutes(10);
    let waiting = waits::waiting_on(&session, since, now - Duration::seconds(1));
    assert!(store.rewait(&ask, &waiting).await.unwrap());
    let asked_of = std::sync::Mutex::new(0);
    let skipping = HashSet::new();
    let sweep = || {
        tell_due(store.as_ref(), 100, &skipping, |sessions: Vec<String>| {
            *asked_of.lock().unwrap() += usize::from(sessions.contains(&session));
            async { Some(true) }
        })
    };
    assert!(sweep().await.unwrap().failed.is_empty());
    let put_off = store.item(ask.id).await.unwrap().unwrap();
    assert!(
        waits::work_waited(&put_off) && put_off.due_at == Some(since + waits::WORK_RUNS_MAX),
        "still at work: put off to its most, no further, {put_off:?}"
    );

    let long = waits::waiting_on(
        &session,
        now - waits::WORK_RUNS_MAX - Duration::minutes(1),
        now - Duration::seconds(1),
    );
    assert!(store.rewait(&put_off, &long).await.unwrap());
    assert!(sweep().await.unwrap().failed.is_empty());
    assert_eq!(
        *asked_of.lock().unwrap(),
        1,
        "past its most, not looked at again"
    );
    let back = store.item(ask.id).await.unwrap().unwrap();
    assert!(
        back.waits_on.is_none() && back.carry_at.is_some(),
        "back to the boss: {back:?}"
    );
    told_carried(&store).await;
    let carried: Vec<Notice> = store
        .pending(c.id, 40)
        .await
        .unwrap()
        .into_iter()
        .filter(|n| n.notice.kind == NoticeKind::CarryOn)
        .collect();
    assert!(
        carried.iter().any(|n| n
            .notice
            .text
            .contains("has run for over 4 hours without being heard to end")),
        "{carried:?}"
    );
}

/// Work added to a request's is due no sooner than the longest wait from
/// when it was set going, nor sooner than the request was due already.
pub(super) async fn a_request_given_more_work_is_due_after_the_last_of_it(
    store: Arc<dyn BossStore>,
) {
    let c = conversation(store.as_ref()).await;
    let ask = asked(store.as_ref(), &c, "m1", "is the nightly build green?").await;
    let (c, _) = given_words(store.as_ref(), &c, &["m1"]).await;
    let [first, second, third] = [(); 3].map(|_| Uuid::new_v4().to_string());
    let soon = Utc::now().trunc_subsecs(6) + Duration::minutes(1);
    assert!(store
        .rewait(&ask, &waits::waiting_on(&first, Utc::now(), soon))
        .await
        .unwrap());
    waits::set_going(store.as_ref(), &c, waits::Going::of(&second, None)).await;
    let later = store.item(ask.id).await.unwrap().unwrap();
    assert!(
        later.work.len() == 2 && later.due_at.unwrap() - Utc::now() > Duration::minutes(60),
        "due after the longest wait from its last work: {later:?}"
    );
    let far = later.due_at.unwrap() + Duration::hours(3);
    assert!(store
        .rewait(
            &later,
            &crate::boss::store::WorkWait {
                due_at: Some(far),
                ..later.work_wait()
            }
        )
        .await
        .unwrap());
    waits::set_going(store.as_ref(), &c, waits::Going::of(&third, None)).await;
    let still = store.item(ask.id).await.unwrap().unwrap();
    assert_eq!(
        (still.work.len(), still.due_at),
        (3, Some(far)),
        "due later already: no sooner"
    );
}

/// A request whose work wait another replica changes between its read and
/// its write is read again, and changed from what it is then.
pub(super) async fn a_request_changed_meanwhile_is_read_again(store: Arc<dyn BossStore>) {
    let c = conversation(store.as_ref()).await;
    let ask = asked(store.as_ref(), &c, "m1", "is the nightly build green?").await;
    let (at, due) = (Utc::now(), Utc::now().trunc_subsecs(6) + Duration::hours(1));
    let [first, second] = [(); 2].map(|_| Uuid::new_v4().to_string());
    let reads = std::sync::atomic::AtomicUsize::new(0);
    let changed = waits::rewaited(store.as_ref(), ask.id, |item| {
        if reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
            let meanwhile = waits::waiting_on(&first, at, due);
            let elsewhere = tokio::task::block_in_place(|| {
                tokio::runtime::Handle::current().block_on(store.rewait(item, &meanwhile))
            });
            assert!(elsewhere.unwrap(), "another replica's change");
        }
        let more = waits::waiting_on(&second, at, due);
        Some(crate::boss::store::WorkWait {
            work: item.work.iter().cloned().chain(more.work.clone()).collect(),
            ..more
        })
    })
    .await
    .unwrap();
    let (was, now) = changed.expect("changed");
    assert_eq!(
        reads.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "read again once"
    );
    let sessions = |i: &WorkItem| i.work.iter().map(|w| w.session.clone()).collect::<Vec<_>>();
    assert_eq!(sessions(&was), std::slice::from_ref(&first));
    let stored = store.item(ask.id).await.unwrap().unwrap();
    assert_eq!(sessions(&stored), [first, second]);
    assert_eq!(
        (stored.work_wait(), stored.work_rev),
        (now.work_wait(), now.work_rev)
    );
}

/// A save of a request from a read before its work wait changed neither
/// sets nor lets go of that wait; a wait on something else said in its
/// place replaces it.
pub(super) async fn a_save_leaves_a_requests_work_wait_as_it_stands(store: Arc<dyn BossStore>) {
    let c = conversation(store.as_ref()).await;
    let ask = asked(store.as_ref(), &c, "m1", "is the nightly build green?").await;
    let due = Utc::now().trunc_subsecs(6) + Duration::hours(2);
    let session = Uuid::new_v4().to_string();
    let waiting = waits::waiting_on(&session, Utc::now(), due);
    assert!(store.rewait(&ask, &waiting).await.unwrap());
    let saved = store
        .save_item(&WorkItem {
            detail: "the nightly one".into(),
            ..ask.clone()
        })
        .await
        .unwrap()
        .unwrap();
    assert!(
        waits::work_waited(&saved) && saved.due_at == Some(due),
        "a stale save lets no wait go: {saved:?}"
    );
    let other = asked(store.as_ref(), &c, "m2", "and the docs?").await;
    let read = WorkItem {
        waits_on: saved.waits_on.clone(),
        due_at: saved.due_at,
        ..other.clone()
    };
    let saved_other = store.save_item(&read).await.unwrap().unwrap();
    assert_eq!(
        (saved_other.waits_on, saved_other.due_at),
        (None, None),
        "nor sets one"
    );
    let replaced = store
        .save_item(&WorkItem {
            waits_on: Some("the deploy".into()),
            due_at: None,
            ..saved
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(replaced.waits_on.as_deref(), Some("the deploy"));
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
    tell_due(store.as_ref(), 10, &HashSet::new(), |_| async { None })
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
fn a_request_back_from_work_partly_told_says_whose_outcome_is_owed() {
    let now = Utc::now().trunc_subsecs(6);
    let waited = |session: &str, told: Option<&str>| crate::boss::store::Waited {
        session: session.into(),
        since: now,
        ended: Some("e".into()),
        told: told.map(Into::into),
        told_end: told.map(|_| "e".into()),
        behind: None,
        tied: false,
        unclear: false,
        line: None,
    };
    let ask = |work| WorkItem {
        work,
        ..blank(Uuid::new_v4(), Uuid::new_v4(), now, now)
    };
    let partly = asks::carry_notice(
        &ask(vec![waited("s1", Some("green")), waited("s2", None)]),
        now,
    );
    assert!(
        partly
            .text
            .contains("weren't told what the work of s2 came to")
            && partly.text.contains("s1: green")
            && !partly
                .text
                .contains("They were told what it came to, as below"),
        "{}",
        partly.text
    );
    let wholly = asks::carry_notice(
        &ask(vec![
            waited("s1", Some("green")),
            waited("s2", Some("pass")),
        ]),
        now,
    );
    assert!(
        wholly
            .text
            .contains("They were told what it came to, as below")
            && wholly.text.contains("s1: green")
            && wholly.text.contains("s2: pass"),
        "{}",
        wholly.text
    );
    let going = crate::boss::store::Waited {
        ended: None,
        ..waited("s2", None)
    };
    let owed = asks::carry_notice(&ask(vec![waited("s1", None), going]), now);
    assert!(
        owed.text
            .contains("still owed what the ended work of s1 came to"),
        "{}",
        owed.text
    );
    let again = asks::carry_notice(
        &ask(vec![
            waited("s1", Some("green")),
            waited("s1", Some("green")),
            waited("s2", None),
        ]),
        now,
    );
    assert_eq!(
        again.text.matches("s1: green").count(),
        1,
        "what was told of a session once: {}",
        again.text
    );
    let rerun = asks::carry_notice(
        &ask(vec![waited("s1", Some("green")), waited("s1", None)]),
        now,
    );
    assert!(
        rerun.text.contains(
            "weren't told what the work of the latest run of s1 (an earlier run was told) came \
             to;"
        ) && rerun.text.contains("s1: green"),
        "{}",
        rerun.text
    );
    let reruns = asks::carry_notice(
        &ask(vec![
            waited("s1", None),
            waited("s1", Some("green")),
            waited("s1", None),
        ]),
        now,
    );
    assert!(
        reruns.text.contains(
            "weren't told what the work of the latest run and an earlier run of s1 (the rest \
             were told) came to;"
        ),
        "{}",
        reruns.text
    );
    let earlier = asks::carry_notice(
        &ask(vec![waited("s1", None), waited("s1", Some("pass"))]),
        now,
    );
    assert!(
        earlier.text.contains(
            "weren't told what the work of an earlier run of s1 (its latest run was told) came \
             to;"
        ),
        "{}",
        earlier.text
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

    #[tokio::test(flavor = "multi_thread")]
    async fn a_request_changed_meanwhile_is_read_again() {
        super::a_request_changed_meanwhile_is_read_again(Arc::new(MemoryBossStore::default()))
            .await;
    }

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
        a_request_set_to_work_comes_back_only_once_its_work_ends_unanswered,
        a_request_whose_work_ended_closes_once_its_outcomes_are_told,
        a_request_answered_at_a_partial_end_is_owed_its_last_outcome,
        the_end_of_work_counts_only_in_a_turn_that_heard_it,
        a_request_whose_work_is_set_going_again_waits_on_it_again,
        work_set_going_after_an_end_keeps_the_outcome_still_owed,
        a_request_told_of_untied_work_comes_back_and_closes_quietly,
        ends_of_a_requests_work_heard_at_once_both_count,
        work_sent_behind_a_sessions_turn_ends_with_the_turn_after,
        work_ended_before_its_call_answered_ends_it,
        work_set_going_for_a_request_come_back_or_helped_holds_it,
        main_telling_unnamed_of_work_held_or_left_replies_to_none,
        main_naming_requests_of_work_replies_to_those_alone,
        main_telling_unnamed_of_its_own_tasks_work_tells_it,
        work_set_going_beside_a_request_given_no_words_is_let_go,
        a_request_whose_work_never_ends_comes_back_when_due,
        work_running_past_its_most_comes_back_all_the_same,
        a_request_given_more_work_is_due_after_the_last_of_it,
        a_save_leaves_a_requests_work_wait_as_it_stands,
        main_replies_by_name_to_what_a_helper_has_or_left,
        the_watch_closes_a_request_of_main_s_it_names,
        an_ask_answered_unnamed_closes_without_another_tell,
        what_main_closes_of_a_helper_s_is_main_s,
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
            a_request_set_to_work_comes_back_only_once_its_work_ends_unanswered(Arc::clone(&store))
                .await;
            a_request_whose_work_ended_closes_once_its_outcomes_are_told(Arc::clone(&store)).await;
            a_request_answered_at_a_partial_end_is_owed_its_last_outcome(Arc::clone(&store)).await;
            the_end_of_work_counts_only_in_a_turn_that_heard_it(Arc::clone(&store)).await;
            a_request_whose_work_is_set_going_again_waits_on_it_again(Arc::clone(&store)).await;
            work_set_going_after_an_end_keeps_the_outcome_still_owed(Arc::clone(&store)).await;
            a_request_told_of_untied_work_comes_back_and_closes_quietly(Arc::clone(&store)).await;
            ends_of_a_requests_work_heard_at_once_both_count(Arc::clone(&store)).await;
            work_sent_behind_a_sessions_turn_ends_with_the_turn_after(Arc::clone(&store)).await;
            work_ended_before_its_call_answered_ends_it(Arc::clone(&store)).await;
            work_set_going_for_a_request_come_back_or_helped_holds_it(Arc::clone(&store)).await;
            main_telling_unnamed_of_work_held_or_left_replies_to_none(Arc::clone(&store)).await;
            main_naming_requests_of_work_replies_to_those_alone(Arc::clone(&store)).await;
            main_telling_unnamed_of_its_own_tasks_work_tells_it(Arc::clone(&store)).await;
            work_set_going_beside_a_request_given_no_words_is_let_go(Arc::clone(&store)).await;
            a_request_whose_work_never_ends_comes_back_when_due(Arc::clone(&store)).await;
            work_running_past_its_most_comes_back_all_the_same(Arc::clone(&store)).await;
            a_request_given_more_work_is_due_after_the_last_of_it(Arc::clone(&store)).await;
            a_request_changed_meanwhile_is_read_again(Arc::clone(&store)).await;
            a_save_leaves_a_requests_work_wait_as_it_stands(Arc::clone(&store)).await;
            main_replies_by_name_to_what_a_helper_has_or_left(Arc::clone(&store)).await;
            the_watch_closes_a_request_of_main_s_it_names(Arc::clone(&store)).await;
            an_ask_answered_unnamed_closes_without_another_tell(Arc::clone(&store)).await;
            what_main_closes_of_a_helper_s_is_main_s(Arc::clone(&store)).await;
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

/// DW-1308's table of a request's work wait, run against a store.
mod table {
    use super::*;

    /// What a request's work wait meets, in the table below: sessions and
    /// requests are named by their place.
    #[derive(Debug, Clone, Copy)]
    enum Event {
        /// A turn begins, given the person's words of `given` and `carried`
        /// come back to carry on.
        Turn {
            given: &'static [usize],
            carried: &'static [usize],
        },
        /// The boss closes a request.
        Close(usize),
        /// A call sets session `s` to work, by a line message the hub reads
        /// when `line`, behind the turn it is in when `behind`.
        SendTo { s: usize, line: bool, behind: bool },
        /// The line message last sent session `s` goes in.
        GoesIn(usize),
        /// That message goes in as the next event happens, too near it to
        /// tell which came first.
        GoesInNext(usize),
        /// A tell of `text` to `to`, those given when none, which names them
        /// when `named`, about session `about`.
        Tell {
            to: &'static [usize],
            named: bool,
            text: &'static str,
            about: Option<usize>,
        },
        /// The turn's closing words to those it was given.
        Reply(&'static str),
        /// The person's words of the requests `given` are given the turn in
        /// a follow-up it takes.
        Gives(&'static [usize]),
        /// Session `s`'s turn ends.
        End(usize),
        /// The last end of session `s` is given again.
        Again(usize),
        /// Session `s`'s turn ends, heard by a follow-up of the turn.
        FollowUp(usize),
        /// The turn's run takes its follow-up in.
        TakenIn,
        /// The turn never takes its follow-up.
        NotTaken,
        /// The turn ends, kept.
        TurnEnd,
        /// The turn ends unkept.
        Fails,
        /// `minutes` pass, then what is due comes due, `at_work` finding its
        /// sessions so.
        Due { minutes: i64, at_work: Option<bool> },
    }
    use Event::*;

    /// What became of a request.
    #[derive(Debug, Clone, PartialEq)]
    enum Became {
        /// It waits on its work.
        Waits,
        /// It is closed.
        Closes,
        /// It comes back to the boss once, with what the person was told of
        /// its work, if anything.
        Back(Option<&'static str>),
        /// Nothing holds it: it was never set waiting.
        Open,
    }

    const HOLDING: &str = "On it: checking that now.";

    /// The give of a follow-up of the turn.
    const FOLLOW_UP: &str = "follow-up";

    /// The words of the table's tells, as a request keeps them.
    const TOLD: [&str; 3] = [
        "The build is green.",
        "The tests pass.",
        "Fixed and merged.",
    ];

    /// Three of the person's requests and the boss's turns, as the table's
    /// events leave them, by the code the runner and the crew tools run.
    struct World {
        store: Arc<dyn BossStore>,
        c: Conversation,
        asks: [Uuid; 3],
        sessions: [String; 3],
        lines: std::collections::BTreeMap<usize, Uuid>,
        went_in: waits::WentIn,
        turn: Arc<crate::boss::closing::BossTurn>,
        given: Vec<Uuid>,
        clock: chrono::DateTime<Utc>,
        ends: std::collections::BTreeMap<usize, Notice>,
    }

    impl World {
        async fn new() -> Self {
            let store: Arc<dyn BossStore> = Arc::new(MemoryBossStore::default());
            let c = conversation(store.as_ref()).await;
            let mut asks = [Uuid::nil(); 3];
            for (m, ask) in asks.iter_mut().enumerate() {
                let words = format!("rerun build {m}");
                *ask = asked(store.as_ref(), &c, &format!("m{m}"), &words).await.id;
            }
            Self {
                store,
                c,
                asks,
                sessions: [(); 3].map(|_| Uuid::new_v4().to_string()),
                lines: std::collections::BTreeMap::new(),
                went_in: waits::WentIn::new(),
                turn: crate::boss::closing::BossTurn::new("t:0".into(), &[]),
                given: Vec::new(),
                clock: Utc::now(),
                ends: std::collections::BTreeMap::new(),
            }
        }

        fn ids(&self, of: &[usize]) -> Vec<Uuid> {
            of.iter().map(|&at| self.asks[at]).collect()
        }

        /// A new end of session `s`'s turn, as given.
        async fn ending(&self, s: usize) -> Notice {
            let session = &self.sessions[s];
            let seq = self
                .store
                .record(&NewNotice {
                    conversation: self.c.id,
                    kind: NoticeKind::TurnEnd,
                    source: "crew".into(),
                    about: Some(format!("session:{session}")),
                    dedupe: format!("end:{session}:{}", Uuid::new_v4()),
                    text: "A session finished its turn.".into(),
                    at: self.clock,
                    digest: None,
                })
                .await
                .unwrap()
                .unwrap();
            let pending = self.store.pending(self.c.id, 40).await.unwrap();
            let end = pending.into_iter().find(|n| n.seq == seq).unwrap();
            Notice {
                gives: end.gives + 1,
                ..end
            }
        }

        /// Has the turn hear `end`, given it as `give`.
        async fn hears(&mut self, s: usize, end: Notice, give: &str) {
            let went_in = self.went_in.clone();
            let heard = (std::slice::from_ref(&end), give);
            let store = Arc::clone(&self.store);
            waits::hear_ends(store.as_ref(), &self.c, &self.turn, heard, |_| async move {
                went_in
            })
            .await
            .unwrap();
            self.ends.insert(s, end);
        }

        async fn apply(&mut self, event: Event) {
            self.clock += Duration::minutes(1);
            let store = Arc::clone(&self.store);
            let store = store.as_ref();
            match event {
                Turn { given, carried } => {
                    let words: Vec<String> = given.iter().map(|m| format!("m{m}")).collect();
                    let words: Vec<&str> = words.iter().map(String::as_str).collect();
                    let (c, id) = given_words(store, &self.c, &words).await;
                    self.c = c;
                    self.turn = crate::boss::closing::BossTurn::new(id, &[]);
                    let carried = self.ids(carried);
                    self.turn.work(|w| w.carried(carried));
                    self.given = self.ids(given);
                }
                Gives(given) => {
                    let words: Vec<String> = given.iter().map(|m| format!("m{m}")).collect();
                    let words: Vec<&str> = words.iter().map(String::as_str).collect();
                    let give = format!("{}:1", self.turn.id());
                    gives_words(store, &self.c, &words, &give).await;
                    self.given.extend(self.ids(given));
                }
                Close(at) => {
                    let ask = store.item(self.asks[at]).await.unwrap().unwrap();
                    let now = store.now().await.unwrap();
                    assert!(store.close_item(&ask, "done", now).await.unwrap());
                }
                SendTo { s, line, behind } => {
                    let line = line.then(Uuid::new_v4);
                    if let Some(line) = line {
                        self.lines.insert(s, line);
                        self.went_in.insert(line, None);
                    }
                    let going = waits::Going::of(&self.sessions[s], None)
                        .map(|g| g.line(line).behind(behind));
                    let (kept, at) = (Arc::clone(&self.store), self.c.clone());
                    in_turn(&self.turn, async move {
                        waits::set_going(kept.as_ref(), &at, going).await;
                    })
                    .await;
                }
                GoesIn(s) => {
                    self.went_in.insert(self.lines[&s], Some(self.clock));
                }
                GoesInNext(s) => {
                    let next = self.clock + Duration::minutes(1);
                    self.went_in.insert(self.lines[&s], Some(next));
                }
                Tell {
                    to,
                    named,
                    text,
                    about,
                } => {
                    let asks = self.ids(to);
                    let about = about.map(|s| self.sessions[s].clone());
                    let (kept, at) = (Arc::clone(&self.store), self.c.clone());
                    in_turn(&self.turn, async move {
                        let told = (text, None, false);
                        waits::told(
                            kept.as_ref(),
                            &at,
                            told,
                            (&asks, named),
                            None,
                            about.as_deref(),
                        )
                        .await;
                    })
                    .await;
                }
                Reply(text) => {
                    waits::reply_told(store, &self.c, &self.turn, (&self.given, None), text).await
                }
                End(s) => {
                    let end = self.ending(s).await;
                    let give = self.turn.id().to_string();
                    self.hears(s, end, &give).await;
                }
                Again(s) => {
                    let end = Notice {
                        gives: self.ends[&s].gives + 1,
                        ..self.ends[&s].clone()
                    };
                    let give = self.turn.id().to_string();
                    self.hears(s, end, &give).await;
                }
                FollowUp(s) => {
                    let end = self.ending(s).await;
                    self.hears(s, end, FOLLOW_UP).await;
                }
                TakenIn => self.turn.work(|w| w.handed(FOLLOW_UP)),
                NotTaken => waits::untaken(store, &self.turn, FOLLOW_UP).await.unwrap(),
                TurnEnd | Fails => {
                    let kept = matches!(event, TurnEnd);
                    if !kept {
                        let give = self.turn.id().to_string();
                        waits::untaken(store, &self.turn, &give).await.unwrap();
                    }
                    for ask in waits::turn_left(store, &self.turn, kept).await.unwrap() {
                        let now = store.now().await.unwrap();
                        assert!(store.close_item(&ask, "answered", now).await.unwrap());
                    }
                }
                Due { minutes, at_work } => {
                    self.clock += Duration::minutes(minutes);
                    let back = Duration::minutes(minutes);
                    for id in self.asks {
                        let earlier = |ask: &WorkItem| {
                            waits::work_waited(ask).then(|| crate::boss::store::WorkWait {
                                due_at: ask.due_at.map(|due| due - back),
                                work: ask
                                    .work
                                    .iter()
                                    .map(|w| crate::boss::store::Waited {
                                        since: w.since - back,
                                        ..w.clone()
                                    })
                                    .collect(),
                                ..ask.work_wait()
                            })
                        };
                        let moved = waits::rewaited(store, id, earlier).await.unwrap();
                        let now = store.now().await.unwrap();
                        if let Some((_, due)) =
                            moved.filter(|(_, ask)| ask.due_at.is_some_and(|d| d <= now))
                        {
                            waits::come_due(store, &due, |_| async move { at_work })
                                .await
                                .unwrap();
                        }
                    }
                }
            }
        }

        async fn became(&self, at: usize) -> Became {
            let ask = self.store.item(self.asks[at]).await.unwrap().unwrap();
            match (ask.state.is_open(), waits::work_waited(&ask), ask.carry_at) {
                (false, ..) => Became::Closes,
                (true, true, _) => Became::Waits,
                (true, false, Some(_)) => Became::Back(
                    TOLD.iter()
                        .copied()
                        .find(|t| ask.work.iter().any(|w| w.told.as_deref() == Some(*t))),
                ),
                (true, false, None) => Became::Open,
            }
        }
    }

    fn tell(to: &'static [usize], named: bool, text: &'static str, about: Option<usize>) -> Event {
        Tell {
            to,
            named,
            text,
            about,
        }
    }

    fn about(s: usize, text: &'static str) -> Event {
        tell(&[], false, text, Some(s))
    }

    const fn given(given: &'static [usize]) -> Event {
        Turn {
            given,
            carried: &[],
        }
    }

    const NOTICES: Event = Turn {
        given: &[],
        carried: &[],
    };

    const fn send(s: usize) -> Event {
        SendTo {
            s,
            line: false,
            behind: false,
        }
    }

    const fn lined(s: usize) -> Event {
        SendTo {
            s,
            line: true,
            behind: false,
        }
    }

    const fn behind(s: usize) -> Event {
        SendTo {
            s,
            line: false,
            behind: true,
        }
    }

    /// DW-1308: each row's events, run by the code the runner and the crew
    /// tools run against a store, leave each request as its rules say.
    #[tokio::test]
    async fn a_requests_work_wait_waits_closes_or_comes_back_as_its_rules_say() {
        let (green, pass, fixed) = (TOLD[0], TOLD[1], TOLD[2]);
        let rows: &[(&str, &[Event], &[Became])] = &[
            (
                "one request, its work told: it closes",
                &[
                    given(&[0]),
                    send(0),
                    Reply(HOLDING),
                    TurnEnd,
                    NOTICES,
                    End(0),
                    about(0, green),
                    TurnEnd,
                ],
                &[Became::Closes],
            ),
            (
                "F3: set going again, its second end told, not its first: it comes back",
                &[
                    given(&[0]),
                    send(0),
                    TurnEnd,
                    NOTICES,
                    End(0),
                    send(1),
                    TurnEnd,
                    NOTICES,
                    End(1),
                    about(1, pass),
                    TurnEnd,
                ],
                &[Became::Back(Some(pass))],
            ),
            (
                "F3: told of both ends, it closes",
                &[
                    given(&[0]),
                    send(0),
                    TurnEnd,
                    NOTICES,
                    End(0),
                    about(0, green),
                    send(1),
                    TurnEnd,
                    NOTICES,
                    End(1),
                    about(1, pass),
                    TurnEnd,
                ],
                &[Became::Closes],
            ),
            (
                "F3: its work ended, set going again beside another: both wait",
                &[
                    given(&[0]),
                    send(0),
                    TurnEnd,
                    given(&[1]),
                    End(0),
                    send(1),
                    TurnEnd,
                ],
                &[Became::Waits, Became::Waits],
            ),
            (
                "F3: that work told of, both come back, the first end still owed",
                &[
                    given(&[0]),
                    send(0),
                    TurnEnd,
                    given(&[1]),
                    End(0),
                    send(1),
                    TurnEnd,
                    NOTICES,
                    End(1),
                    about(1, pass),
                    TurnEnd,
                ],
                &[Became::Back(Some(pass)), Became::Back(Some(pass))],
            ),
            (
                "F4: answered at a partial end, it is owed its last outcome",
                &[
                    given(&[0]),
                    send(0),
                    send(1),
                    TurnEnd,
                    NOTICES,
                    End(0),
                    about(0, green),
                    TurnEnd,
                    NOTICES,
                    End(1),
                    TurnEnd,
                ],
                &[Became::Back(Some(green))],
            ),
            (
                "F4: told its last outcome too, it closes",
                &[
                    given(&[0]),
                    send(0),
                    send(1),
                    TurnEnd,
                    NOTICES,
                    End(0),
                    about(0, green),
                    TurnEnd,
                    NOTICES,
                    End(1),
                    about(1, pass),
                    TurnEnd,
                ],
                &[Became::Closes],
            ),
            (
                "F6: two carried, a send named for one: the other, given no words, is let go",
                &[
                    Turn {
                        given: &[],
                        carried: &[0, 1],
                    },
                    send(0),
                    tell(&[0], true, HOLDING, None),
                    TurnEnd,
                ],
                &[Became::Waits, Became::Back(None)],
            ),
            (
                "F6: two carried, a send naming neither: both wait",
                &[
                    Turn {
                        given: &[],
                        carried: &[0, 1],
                    },
                    send(0),
                    TurnEnd,
                ],
                &[Became::Waits, Became::Waits],
            ),
            (
                "M1: two requests, a holding reply only: both wait, and both come back",
                &[given(&[0, 1]), send(0), Reply(HOLDING), TurnEnd],
                &[Became::Waits, Became::Waits],
            ),
            (
                "M1: their work ends untold",
                &[
                    given(&[0, 1]),
                    send(0),
                    Reply(HOLDING),
                    TurnEnd,
                    NOTICES,
                    End(0),
                    TurnEnd,
                ],
                &[Became::Back(None), Became::Back(None)],
            ),
            (
                "rule 3: the other answered, the one given no words is let go",
                &[
                    Turn {
                        given: &[0],
                        carried: &[1],
                    },
                    send(0),
                    tell(&[0], true, fixed, None),
                    TurnEnd,
                ],
                &[Became::Waits, Became::Back(None)],
            ),
            (
                "rule 3: the other answered unnamed, the one given no words is let go",
                &[
                    Turn {
                        given: &[0],
                        carried: &[1],
                    },
                    send(0),
                    Reply(fixed),
                    TurnEnd,
                ],
                &[Became::Waits, Became::Back(None)],
            ),
            (
                "rule 2: the one a reply answers is named: told of its work, it closes",
                &[
                    Turn {
                        given: &[0],
                        carried: &[1],
                    },
                    send(0),
                    Reply(fixed),
                    TurnEnd,
                    NOTICES,
                    End(0),
                    about(0, green),
                    TurnEnd,
                ],
                &[Became::Closes, Became::Back(None)],
            ),
            (
                "M3: running past due while at work, it waits",
                &[
                    given(&[0]),
                    send(0),
                    TurnEnd,
                    Due {
                        minutes: 120,
                        at_work: Some(true),
                    },
                ],
                &[Became::Waits],
            ),
            (
                "M3: running past its most, it comes back all the same",
                &[
                    given(&[0]),
                    send(0),
                    TurnEnd,
                    Due {
                        minutes: 120,
                        at_work: Some(true),
                    },
                    Due {
                        minutes: 180,
                        at_work: Some(true),
                    },
                ],
                &[Became::Back(None)],
            ),
            (
                "M3: due, none of it at work, it comes back",
                &[
                    given(&[0]),
                    send(0),
                    TurnEnd,
                    Due {
                        minutes: 120,
                        at_work: Some(false),
                    },
                ],
                &[Became::Back(None)],
            ),
            (
                "M3: work added late, it is due after the last of it",
                &[
                    given(&[0]),
                    send(0),
                    TurnEnd,
                    Due {
                        minutes: 30,
                        at_work: Some(false),
                    },
                    Turn {
                        given: &[],
                        carried: &[0],
                    },
                    send(1),
                    TurnEnd,
                    Due {
                        minutes: 40,
                        at_work: Some(false),
                    },
                ],
                &[Became::Waits],
            ),
            (
                "H2-A: two kept by S, a tell about S: neither closes, both come back told",
                &[
                    given(&[0, 1]),
                    send(0),
                    Reply(HOLDING),
                    TurnEnd,
                    NOTICES,
                    End(0),
                    about(0, green),
                    TurnEnd,
                ],
                &[Became::Back(Some(green)), Became::Back(Some(green))],
            ),
            (
                "H2-B: carried A, new B named in a holding tell: A let go, B closes told",
                &[
                    Turn {
                        given: &[1],
                        carried: &[0],
                    },
                    send(0),
                    tell(&[1], true, HOLDING, None),
                    TurnEnd,
                    NOTICES,
                    End(0),
                    about(0, fixed),
                    TurnEnd,
                ],
                &[Became::Back(None), Became::Closes],
            ),
            (
                "H2-B: a holding reply naming neither: both wait, both come back told",
                &[
                    Turn {
                        given: &[1],
                        carried: &[0],
                    },
                    send(0),
                    Reply(HOLDING),
                    TurnEnd,
                    NOTICES,
                    End(0),
                    about(0, fixed),
                    TurnEnd,
                ],
                &[Became::Back(Some(fixed)), Became::Back(Some(fixed))],
            ),
            (
                "H2: a tell naming both ties neither",
                &[
                    given(&[0, 1]),
                    send(0),
                    tell(&[0, 1], true, HOLDING, None),
                    TurnEnd,
                    NOTICES,
                    End(0),
                    about(0, green),
                    TurnEnd,
                ],
                &[Became::Back(Some(green)), Became::Back(Some(green))],
            ),
            (
                "H3: a machine's session the hub can't tell is at work: it waits",
                &[
                    given(&[0]),
                    send(0),
                    TurnEnd,
                    Due {
                        minutes: 120,
                        at_work: None,
                    },
                ],
                &[Became::Waits],
            ),
            (
                "H3: past its most, unknown or not, it comes back",
                &[
                    given(&[0]),
                    send(0),
                    TurnEnd,
                    Due {
                        minutes: 120,
                        at_work: None,
                    },
                    Due {
                        minutes: 180,
                        at_work: None,
                    },
                ],
                &[Became::Back(None)],
            ),
            (
                "M-a: steered into a turn that ends with no call, that end is not its",
                &[given(&[0]), lined(0), TurnEnd, NOTICES, End(0), TurnEnd],
                &[Became::Waits],
            ),
            (
                "M-a: the end of the turn it went in at the idle is",
                &[
                    given(&[0]),
                    lined(0),
                    TurnEnd,
                    NOTICES,
                    End(0),
                    GoesIn(0),
                    End(0),
                    about(0, green),
                    TurnEnd,
                ],
                &[Became::Closes],
            ),
            (
                "M-a: what went in before its turn ended counts that end",
                &[
                    given(&[0]),
                    lined(0),
                    GoesIn(0),
                    TurnEnd,
                    NOTICES,
                    End(0),
                    TurnEnd,
                ],
                &[Became::Back(None)],
            ),
            (
                "rule 2: carried two, one closed before the send: the other's alone",
                &[
                    Turn {
                        given: &[],
                        carried: &[0, 1],
                    },
                    Close(1),
                    send(0),
                    TurnEnd,
                    NOTICES,
                    End(0),
                    about(0, green),
                    TurnEnd,
                ],
                &[Became::Closes, Became::Closes],
            ),
            (
                "same session set going again, its first end untold: it comes back",
                &[
                    given(&[0]),
                    send(0),
                    TurnEnd,
                    NOTICES,
                    End(0),
                    send(0),
                    TurnEnd,
                    NOTICES,
                    End(0),
                    about(0, pass),
                    TurnEnd,
                ],
                &[Became::Back(Some(pass))],
            ),
            (
                "same session set going again for another named: the first's end still owed",
                &[
                    given(&[0]),
                    send(0),
                    TurnEnd,
                    Turn {
                        given: &[],
                        carried: &[1],
                    },
                    End(0),
                    send(0),
                    tell(&[1], true, HOLDING, None),
                    TurnEnd,
                ],
                &[Became::Back(None), Became::Waits],
            ),
            (
                "answered alone at its last end, an earlier end untold: it comes back",
                &[
                    given(&[0]),
                    send(0),
                    send(1),
                    TurnEnd,
                    NOTICES,
                    End(0),
                    TurnEnd,
                    NOTICES,
                    End(1),
                    tell(&[0], false, fixed, None),
                    TurnEnd,
                ],
                &[Became::Back(Some(fixed))],
            ),
            (
                "told in a turn that then fails: heard again, it closes, told once",
                &[
                    given(&[0]),
                    send(0),
                    TurnEnd,
                    NOTICES,
                    End(0),
                    tell(&[0], true, green, None),
                    Fails,
                    NOTICES,
                    Again(0),
                    TurnEnd,
                ],
                &[Became::Closes],
            ),
            (
                "a failed turn lets go of nothing it set going",
                &[
                    Turn {
                        given: &[],
                        carried: &[0, 1],
                    },
                    send(0),
                    tell(&[0], true, HOLDING, None),
                    Fails,
                ],
                &[Became::Waits, Became::Waits],
            ),
            (
                "an end heard in a follow-up never taken goes on",
                &[
                    given(&[0]),
                    send(0),
                    TurnEnd,
                    NOTICES,
                    FollowUp(0),
                    NotTaken,
                    TurnEnd,
                ],
                &[Became::Waits],
            ),
            (
                "the same end given again to a turn that tells it: it closes",
                &[
                    given(&[0]),
                    send(0),
                    TurnEnd,
                    NOTICES,
                    End(0),
                    TurnEnd,
                    NOTICES,
                    Again(0),
                    about(0, green),
                    TurnEnd,
                ],
                &[Became::Closes],
            ),
            (
                "H1: told of an end in a follow-up never taken: that end comes back untold",
                &[
                    given(&[0]),
                    send(0),
                    TurnEnd,
                    NOTICES,
                    FollowUp(0),
                    about(0, green),
                    NotTaken,
                    TurnEnd,
                    NOTICES,
                    Again(0),
                    TurnEnd,
                ],
                &[Became::Back(None)],
            ),
            (
                "H1: told of S, then the follow-up with S's end read, nothing more: owed",
                &[
                    given(&[0]),
                    send(0),
                    TurnEnd,
                    NOTICES,
                    FollowUp(0),
                    about(0, green),
                    TakenIn,
                    TurnEnd,
                ],
                &[Became::Back(None)],
            ),
            (
                "H1: told of S once the follow-up with S's end was read: it closes",
                &[
                    given(&[0]),
                    send(0),
                    TurnEnd,
                    NOTICES,
                    FollowUp(0),
                    TakenIn,
                    about(0, green),
                    TurnEnd,
                ],
                &[Became::Closes],
            ),
            (
                "H1: a turn that fails after a follow-up's tell keeps nothing of it",
                &[
                    given(&[0]),
                    send(0),
                    TurnEnd,
                    NOTICES,
                    FollowUp(0),
                    TakenIn,
                    about(0, green),
                    Fails,
                    NOTICES,
                    Again(0),
                    TurnEnd,
                ],
                &[Became::Back(None)],
            ),
            (
                "H1: a follow-up's tell, the follow-up then never taken: nothing kept",
                &[
                    given(&[0]),
                    send(0),
                    TurnEnd,
                    NOTICES,
                    FollowUp(0),
                    TakenIn,
                    about(0, green),
                    NotTaken,
                    TurnEnd,
                    NOTICES,
                    Again(0),
                    TurnEnd,
                ],
                &[Became::Back(None)],
            ),
            (
                "a session sent again while at work: the first run's end, untold, is owed",
                &[
                    given(&[0]),
                    lined(0),
                    GoesIn(0),
                    Gives(&[1]),
                    lined(0),
                    tell(&[1], true, HOLDING, None),
                    TurnEnd,
                    NOTICES,
                    End(0),
                    TurnEnd,
                    NOTICES,
                    GoesIn(0),
                    End(0),
                    about(0, fixed),
                    TurnEnd,
                ],
                &[Became::Back(None), Became::Closes],
            ),
            (
                "a session sent again into the turn it is in: that turn's end is both's",
                &[
                    given(&[0]),
                    lined(0),
                    GoesIn(0),
                    lined(0),
                    GoesIn(0),
                    TurnEnd,
                    NOTICES,
                    End(0),
                    about(0, green),
                    TurnEnd,
                ],
                &[Became::Closes],
            ),
            (
                "a session sent again into the turn it is in, unlined: the second waits till due",
                &[
                    given(&[0]),
                    send(0),
                    send(0),
                    TurnEnd,
                    NOTICES,
                    End(0),
                    about(0, green),
                    TurnEnd,
                    Due {
                        minutes: 120,
                        at_work: Some(false),
                    },
                ],
                &[Became::Back(Some(green))],
            ),
            (
                "sent again behind the turn it runs: each turn's end told, it closes",
                &[
                    given(&[0]),
                    send(0),
                    behind(0),
                    TurnEnd,
                    NOTICES,
                    End(0),
                    about(0, green),
                    TurnEnd,
                    NOTICES,
                    End(0),
                    about(0, pass),
                    TurnEnd,
                ],
                &[Became::Closes],
            ),
            (
                "sent again behind the turn it runs: the second turn's end untold, owed",
                &[
                    given(&[0]),
                    send(0),
                    behind(0),
                    TurnEnd,
                    NOTICES,
                    End(0),
                    about(0, green),
                    TurnEnd,
                    NOTICES,
                    End(0),
                    TurnEnd,
                ],
                &[Became::Back(Some(green))],
            ),
            (
                "letting go of a run keeps the request's other run of that session",
                &[
                    given(&[0, 1]),
                    send(0),
                    send(1),
                    TurnEnd,
                    Turn {
                        given: &[2],
                        carried: &[0],
                    },
                    send(0),
                    tell(&[2], true, HOLDING, None),
                    TurnEnd,
                    NOTICES,
                    End(0),
                    about(0, green),
                    TurnEnd,
                    NOTICES,
                    End(1),
                    TurnEnd,
                ],
                &[
                    Became::Back(Some(green)),
                    Became::Back(Some(green)),
                    Became::Closes,
                ],
            ),
            (
                "back when due, its session sent again: it waits on the new run alone",
                &[
                    given(&[0]),
                    send(0),
                    send(0),
                    send(0),
                    TurnEnd,
                    Due {
                        minutes: 120,
                        at_work: Some(false),
                    },
                    Turn {
                        given: &[],
                        carried: &[0],
                    },
                    send(0),
                    TurnEnd,
                    NOTICES,
                    End(0),
                    about(0, green),
                    TurnEnd,
                ],
                &[Became::Closes],
            ),
            (
                "a run whose end was too near to tell, ended with a later run: it comes back",
                &[
                    given(&[0]),
                    lined(0),
                    TurnEnd,
                    NOTICES,
                    GoesInNext(0),
                    End(0),
                    TurnEnd,
                    Due {
                        minutes: 4,
                        at_work: Some(true),
                    },
                    Turn {
                        given: &[],
                        carried: &[0],
                    },
                    lined(0),
                    GoesIn(0),
                    TurnEnd,
                    NOTICES,
                    End(0),
                    about(0, green),
                    TurnEnd,
                ],
                &[Became::Back(Some(green))],
            ),
            (
                "a session sent again and again: each end told, its last run's end untold, back",
                &[
                    given(&[0]),
                    send(0),
                    send(0),
                    send(0),
                    send(0),
                    TurnEnd,
                    NOTICES,
                    End(0),
                    about(0, green),
                    TurnEnd,
                    NOTICES,
                    End(0),
                    about(0, green),
                    send(0),
                    TurnEnd,
                    NOTICES,
                    End(0),
                    about(0, green),
                    TurnEnd,
                    NOTICES,
                    End(0),
                    about(0, green),
                    send(0),
                    TurnEnd,
                    NOTICES,
                    End(0),
                    about(0, green),
                    TurnEnd,
                    NOTICES,
                    End(0),
                    TurnEnd,
                ],
                &[Became::Back(Some(green))],
            ),
            (
                "a session sent five times, each of its five ends told: it closes",
                &[
                    given(&[0]),
                    send(0),
                    send(0),
                    send(0),
                    send(0),
                    send(0),
                    TurnEnd,
                    NOTICES,
                    End(0),
                    about(0, green),
                    TurnEnd,
                    NOTICES,
                    End(0),
                    about(0, green),
                    TurnEnd,
                    NOTICES,
                    End(0),
                    about(0, green),
                    TurnEnd,
                    NOTICES,
                    End(0),
                    about(0, green),
                    TurnEnd,
                    NOTICES,
                    End(0),
                    about(0, green),
                    TurnEnd,
                ],
                &[Became::Closes],
            ),
            (
                "a run made unclear by an end too near, then named: never tied, it comes back",
                &[
                    given(&[0, 1]),
                    lined(0),
                    GoesInNext(0),
                    FollowUp(0),
                    tell(&[0], true, HOLDING, None),
                    TurnEnd,
                    NOTICES,
                    End(0),
                    about(0, green),
                    TurnEnd,
                ],
                &[Became::Back(Some(green)), Became::Back(None)],
            ),
            (
                "sent twice behind its turn, each of three ends told: it closes",
                &[
                    given(&[0]),
                    send(0),
                    behind(0),
                    behind(0),
                    TurnEnd,
                    NOTICES,
                    End(0),
                    about(0, green),
                    TurnEnd,
                    NOTICES,
                    End(0),
                    about(0, green),
                    TurnEnd,
                    NOTICES,
                    End(0),
                    about(0, green),
                    TurnEnd,
                ],
                &[Became::Closes],
            ),
            (
                "sent twice behind its turn, two of three ends told: it waits",
                &[
                    given(&[0]),
                    send(0),
                    behind(0),
                    behind(0),
                    TurnEnd,
                    NOTICES,
                    End(0),
                    about(0, green),
                    TurnEnd,
                    NOTICES,
                    End(0),
                    about(0, green),
                    TurnEnd,
                ],
                &[Became::Waits],
            ),
            (
                "sent three times, two of its ends told: it waits",
                &[
                    given(&[0]),
                    send(0),
                    send(0),
                    send(0),
                    TurnEnd,
                    NOTICES,
                    End(0),
                    about(0, green),
                    TurnEnd,
                    NOTICES,
                    End(0),
                    about(0, green),
                    TurnEnd,
                ],
                &[Became::Waits],
            ),
            (
                "told in a turn that then fails, its end lost: a later end is untold",
                &[
                    given(&[0]),
                    send(0),
                    TurnEnd,
                    NOTICES,
                    End(0),
                    tell(&[0], true, green, None),
                    Fails,
                    NOTICES,
                    End(0),
                    TurnEnd,
                ],
                &[Became::Back(None)],
            ),
            (
                "M1: told of its ended work, set going again beside another: it waits told",
                &[
                    given(&[0]),
                    send(0),
                    TurnEnd,
                    given(&[1]),
                    End(0),
                    about(0, green),
                    send(1),
                    Reply(fixed),
                    TurnEnd,
                ],
                &[Became::Waits, Became::Waits],
            ),
            (
                "M1: that work ended untold, it comes back with what they were told",
                &[
                    given(&[0]),
                    send(0),
                    TurnEnd,
                    given(&[1]),
                    End(0),
                    about(0, green),
                    send(1),
                    Reply(fixed),
                    TurnEnd,
                    NOTICES,
                    End(1),
                    TurnEnd,
                ],
                &[Became::Back(Some(green)), Became::Back(None)],
            ),
            (
                "M2: its session sent again once a follow-up gives another, named: still its",
                &[
                    given(&[0]),
                    send(0),
                    Gives(&[1]),
                    send(0),
                    tell(&[1], true, HOLDING, None),
                    TurnEnd,
                    NOTICES,
                    End(0),
                    about(0, green),
                    TurnEnd,
                ],
                &[Became::Closes, Became::Closes],
            ),
            (
                "M2: its session set going again beside another named: still its",
                &[
                    given(&[0]),
                    send(0),
                    TurnEnd,
                    Turn {
                        given: &[1],
                        carried: &[0],
                    },
                    send(0),
                    tell(&[1], true, HOLDING, None),
                    TurnEnd,
                    NOTICES,
                    End(0),
                    about(0, green),
                    TurnEnd,
                ],
                &[Became::Closes, Became::Closes],
            ),
            (
                "an end too near its line message to tell: due soon, it comes back",
                &[
                    given(&[0]),
                    lined(0),
                    TurnEnd,
                    NOTICES,
                    GoesInNext(0),
                    End(0),
                    TurnEnd,
                    Due {
                        minutes: 4,
                        at_work: Some(false),
                    },
                ],
                &[Became::Back(None)],
            ),
            (
                "an end too near its line message to tell, its session at work: it waits",
                &[
                    given(&[0]),
                    lined(0),
                    TurnEnd,
                    NOTICES,
                    GoesInNext(0),
                    End(0),
                    TurnEnd,
                    Due {
                        minutes: 4,
                        at_work: Some(true),
                    },
                ],
                &[Became::Waits],
            ),
        ];
        for &(row, events, became) in rows {
            let mut world = World::new().await;
            for event in events {
                world.apply(*event).await;
            }
            let mut now = Vec::new();
            for at in 0..became.len() {
                now.push(world.became(at).await);
            }
            assert_eq!(now, became, "{row}");
        }
    }
}
