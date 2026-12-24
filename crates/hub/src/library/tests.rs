use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use chrono::{TimeDelta, TimeZone, Utc};
use serde_json::{json, Value};
use uuid::Uuid;
use workforce_agent::runner::CURRENT_USER_ID;
use workforce_agent::tools::access::ToolAccessSnapshot;
use workforce_agent::tools::arguments::ArgumentValidation;
use workforce_agent::tools::dispatch::ToolGates;
use workforce_agent::tools::registry::ToolRegistry;
use workforce_agent::tools::{Reach, Tool, ToolResult};
use workforce_core::types::AgentId;
use workforce_wasm_runtime::SkillManifest;

use super::builtin::Stream;
use super::dashboard::{self, Area, Follow, Placement, Rect, Side, HERE};
use super::dashboard_tools::DashboardTool;
use super::feed::{self, FeedSpec, Ran, Refresh};
use super::frame::{self, ColumnType, Frame, Select};
use super::ops::{self, Ask};
use super::refresh::{self, Runner};
use super::tools::{LibraryTool, Parts};
use super::*;
use crate::monitor::GovernedInvoker;

const ANN: &str = "6f1c2a3b-4d5e-4f60-8a1b-2c3d4e5f6a7b";
const BOB: &str = "7a2d3b4c-5e6f-4a71-9b2c-3d4e5f6a7b8c";
const CAT: &str = "8b3e4c5d-6f7a-4b82-8c3d-4e5f6a7b8c9d";

fn at(minute: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 22, 12, minute, 0).unwrap()
}

fn draft(owner: &str, name: &str, spec: Value) -> Draft {
    Draft {
        id: None,
        owner: owner.into(),
        kind: Kind::Feed,
        name: name.into(),
        description: String::new(),
        shared: false,
        agent: "atlas".into(),
        spec,
        note: String::new(),
    }
}

fn spec(tool: &str) -> Value {
    json!({ "source": { "tool": tool, "args": {} }, "refresh": { "mode": "every", "every_secs": 60 } })
}

fn a_frame(n: i64) -> Frame {
    frame::take(
        &json!({ "columns": [{ "key": "n", "label": "N", "type": "number" }], "rows": [[n]] }),
        None,
    )
    .unwrap()
}

fn fetched(n: i64, sealed: &[&str], minute: u32) -> Settled {
    Settled::Fetched {
        frame: a_frame(n),
        sealed_scopes: sealed.iter().map(|s| s.to_string()).collect(),
        fetched_at: at(minute),
        next_at: at(minute + 1),
    }
}

async fn saved(store: &dyn LibraryStore, d: &Draft, minute: u32) -> Entry {
    store.save(d, at(minute)).await.unwrap().unwrap()
}

async fn saved_now(store: &dyn LibraryStore, d: &Draft) -> Entry {
    store.save(d, Utc::now()).await.unwrap().unwrap()
}

/// What every backend does alike.
async fn contract(store: &dyn LibraryStore) {
    let first = saved(store, &draft(ANN, "Hub errors", spec("fake.read")), 0).await;
    assert_eq!(
        (first.head, first.published, first.status()),
        (1, None, Status::Draft)
    );
    assert_eq!(
        store
            .save(&draft(ANN, "hub ERRORS", spec("fake.read")), at(0))
            .await
            .unwrap(),
        Err(Refused::NameTaken("hub ERRORS".into()))
    );
    let theirs = saved(store, &draft(BOB, "Hub errors", spec("fake.read")), 0).await;
    let second = saved(
        store,
        &Draft {
            id: Some(first.id),
            note: "wider".into(),
            ..draft(ANN, "Hub errors", spec("fake.other"))
        },
        1,
    )
    .await;
    assert_eq!((second.id, second.head), (first.id, 2));
    assert_eq!(
        store.version(first.id, 2).await.unwrap().unwrap().note,
        "wider"
    );
    assert_eq!(
        store.version(first.id, 1).await.unwrap().unwrap().spec,
        spec("fake.read")
    );
    assert_eq!(
        store
            .save(
                &Draft {
                    id: Some(theirs.id),
                    ..draft(ANN, "Not mine", spec("fake.read"))
                },
                at(1)
            )
            .await
            .unwrap(),
        Err(Refused::Missing)
    );

    let listed = |filter: Filter| async move {
        store
            .list(ANN, &filter, 200)
            .await
            .unwrap()
            .into_iter()
            .map(|e| e.id)
            .collect::<Vec<_>>()
    };
    assert_eq!(listed(Filter::default()).await, vec![first.id]);
    assert!(store
        .list(ANN, &Filter::default(), 0)
        .await
        .unwrap()
        .is_empty());
    let mut live: Vec<(Uuid, Value)> = store
        .live(&[first.id, theirs.id, Uuid::new_v4()])
        .await
        .unwrap()
        .into_iter()
        .map(|(e, spec)| (e.id, spec))
        .collect();
    live.sort_by_key(|(id, _)| *id);
    let mut expected = vec![
        (first.id, spec("fake.other")),
        (theirs.id, spec("fake.read")),
    ];
    expected.sort_by_key(|(id, _)| *id);
    assert_eq!(live, expected);
    assert_eq!(
        listed(Filter {
            search: Some("other".into()),
            ..Filter::default()
        })
        .await,
        vec![first.id]
    );
    assert!(listed(Filter {
        search: Some("nothing like it".into()),
        ..Filter::default()
    })
    .await
    .is_empty());
    assert!(listed(Filter {
        kind: Some(Kind::Widget),
        ..Filter::default()
    })
    .await
    .is_empty());
    assert!(listed(Filter {
        status: Some(Status::Published),
        ..Filter::default()
    })
    .await
    .is_empty());

    let published = store
        .publish(ANN, first.id, Some(1), at(2))
        .await
        .unwrap()
        .unwrap();
    assert_eq!((published.published, published.live()), (Some(1), 1));
    assert_eq!(
        listed(Filter {
            status: Some(Status::Published),
            ..Filter::default()
        })
        .await,
        vec![first.id]
    );
    assert!(store
        .publish(ANN, first.id, Some(3), at(2))
        .await
        .unwrap()
        .is_none());
    assert!(store
        .publish(BOB, first.id, None, at(2))
        .await
        .unwrap()
        .is_none());

    assert!(store
        .take_due(at(3), TimeDelta::minutes(2), 8)
        .await
        .unwrap()
        .is_empty());
    store.watch(&[first.id], BOB, at(10)).await.unwrap();
    let due = store
        .take_due(at(3), TimeDelta::minutes(2), 8)
        .await
        .unwrap();
    assert_eq!(due.len(), 1);
    assert_eq!(
        (due[0].entry.id, due[0].spec.clone(), due[0].failures),
        (first.id, spec("fake.read"), 0)
    );
    assert!(store
        .take_due(at(3), TimeDelta::minutes(2), 8)
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        store
            .take_due(at(6), TimeDelta::minutes(2), 8)
            .await
            .unwrap()
            .len(),
        1
    );

    assert!(!store
        .settle(first.id, 2, &fetched(1, &[], 6))
        .await
        .unwrap());
    assert!(store
        .settle(first.id, 1, &fetched(1, &[], 6))
        .await
        .unwrap());
    assert!(!store
        .settle(first.id, 1, &fetched(1, &[], 7))
        .await
        .unwrap());
    assert!(store
        .settle(first.id, 1, &fetched(2, &["bank"], 8))
        .await
        .unwrap());
    let kept = store.snapshots(&[first.id]).await.unwrap().remove(0);
    assert_eq!(
        (kept.frame, kept.sealed_scopes.clone()),
        (Some(a_frame(2)), vec!["bank".to_string()])
    );
    let failed = Settled::Failed {
        error: "Datadog said no".into(),
        needs_grant: None,
        next_at: at(20),
    };
    assert!(store.settle(first.id, 1, &failed).await.unwrap());
    assert!(!store.settle(first.id, 1, &failed).await.unwrap());
    let kept = store.snapshots(&[first.id]).await.unwrap().remove(0);
    assert_eq!(
        (kept.failures, kept.frame.is_some(), kept.next_at),
        (2, true, at(20))
    );
    let ungranted = Settled::Failed {
        error: "pr-board needs your OK before it can fetch this.".into(),
        needs_grant: Some("pr-board".into()),
        next_at: at(40),
    };
    assert!(store.settle(first.id, 1, &ungranted).await.unwrap());
    let kept = store.snapshots(&[first.id]).await.unwrap().remove(0);
    assert_eq!(
        (kept.needs_grant.as_deref(), kept.failures),
        (Some("pr-board"), 3)
    );
    assert_eq!(store.granted("other", None, at(30)).await.unwrap(), 0);
    assert_eq!(
        store.granted("pr-board", Some(BOB), at(30)).await.unwrap(),
        0,
        "a grant of someone else's leaves the owner's feeds waiting"
    );
    assert_eq!(
        store.granted("pr-board", Some(ANN), at(30)).await.unwrap(),
        1
    );
    let kept = store.snapshots(&[first.id]).await.unwrap().remove(0);
    assert_eq!((kept.next_at, kept.failures), (at(30), 0));
    assert_eq!(store.granted("pr-board", None, at(31)).await.unwrap(), 1);
    assert!(store.settle(first.id, 1, &failed).await.unwrap());
    let kept = store.snapshots(&[first.id]).await.unwrap().remove(0);
    assert_eq!((kept.needs_grant, kept.failures), (None, 1));
    assert_eq!(store.granted("pr-board", None, at(32)).await.unwrap(), 0);
    let waiting = Settled::Waiting {
        error: "Its input 'x' has no data yet".into(),
        next_at: at(21),
    };
    assert!(store.settle(first.id, 1, &waiting).await.unwrap());
    let kept = store.snapshots(&[first.id]).await.unwrap().remove(0);
    assert_eq!((kept.failures, kept.next_at), (1, at(21)));

    let back = store
        .publish(ANN, first.id, None, at(9))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(back.live(), 2);
    let kept = store.snapshots(&[first.id]).await.unwrap().remove(0);
    assert_eq!((kept.version, kept.next_at, kept.failures), (2, at(9), 0));
    assert_eq!(
        store.watchers(first.id, at(9)).await.unwrap(),
        vec![BOB.to_string()]
    );
    assert!(store.watchers(first.id, at(10)).await.unwrap().is_empty());
    assert_eq!(store.prune(at(11)).await.unwrap(), 1);

    let clash = saved(store, &draft(BOB, "Spend", spec("fake.read")), 12).await;
    saved(store, &draft(ANN, "Spend", spec("fake.read")), 12).await;
    let bobs = a_click(BOB, clash.id, 12);
    store.log_action(&bobs).await.unwrap();
    store.reassign(BOB, ANN).await.unwrap();
    assert_eq!(
        store
            .claim_undo(ANN, bobs.id, at(11), at(12))
            .await
            .unwrap()
            .map(|log| log.owner),
        Some(ANN.to_string()),
        "a merged person's clicks are the one they're merged into"
    );
    let mut names: Vec<String> = store
        .list(ANN, &Filter::default(), 200)
        .await
        .unwrap()
        .into_iter()
        .map(|e| e.name)
        .collect();
    names.sort();
    assert_eq!(
        names,
        ["Hub errors", "Hub errors (2)", "Spend", "Spend (2)"]
    );
    assert_eq!(store.entry(clash.id).await.unwrap().unwrap().owner, ANN);
    assert!(store.people().await.unwrap().iter().all(|(p, _)| p == ANN));
    assert!(store.held(ANN).await.unwrap() >= 4);

    assert!(store.delete(ANN, first.id, at(13)).await.unwrap());
    assert!(!store.delete(ANN, first.id, at(13)).await.unwrap());
    assert!(store.entry(first.id).await.unwrap().is_none());
    assert!(store.snapshots(&[first.id]).await.unwrap().is_empty());
    let quiet = saved(store, &draft(ANN, "Hub errors", spec("fake.read")), 14).await;
    store.publish(ANN, quiet.id, Some(1), at(14)).await.unwrap();
    store.watch(&[quiet.id], ANN, at(40)).await.unwrap();
    assert_eq!(
        store
            .take_due(at(15), TimeDelta::minutes(2), 8)
            .await
            .unwrap()
            .len(),
        1
    );
    saved(
        store,
        &Draft {
            id: Some(quiet.id),
            ..draft(ANN, "Hub errors", spec("fake.other"))
        },
        15,
    )
    .await;
    assert!(
        store
            .take_due(at(16), TimeDelta::minutes(2), 8)
            .await
            .unwrap()
            .is_empty(),
        "a draft saved while its published version is fetched keeps that fetch's lease"
    );
    store.due_now(&[quiet.id], at(1)).await.unwrap();
    store.due_now(&[quiet.id], at(30)).await.unwrap();
    assert_eq!(
        store.snapshots(&[quiet.id]).await.unwrap()[0].next_at,
        at(1),
        "a click makes a feed due at once, never later than it was"
    );

    let clicked = a_click(ANN, quiet.id, 16);
    store.log_action(&clicked).await.unwrap();
    assert!(store
        .claim_undo(BOB, clicked.id, at(10), at(17))
        .await
        .unwrap()
        .is_none());
    assert!(
        store
            .claim_undo(ANN, clicked.id, at(16), at(17))
            .await
            .unwrap()
            .is_none(),
        "a click made before the window can't be undone"
    );
    assert_eq!(
        store
            .claim_undo(ANN, clicked.id, at(10), at(17))
            .await
            .unwrap(),
        Some(clicked.clone())
    );
    assert!(
        store
            .claim_undo(ANN, clicked.id, at(10), at(17))
            .await
            .unwrap()
            .is_none(),
        "one taker undoes a click"
    );
    let left = vec![clicked.undo[1].clone()];
    store.undo_left(clicked.id, &left).await.unwrap();
    assert_eq!(
        store
            .claim_undo(ANN, clicked.id, at(10), at(18))
            .await
            .unwrap()
            .map(|log| log.undo),
        Some(left)
    );
    store.undo_left(clicked.id, &[]).await.unwrap();
    assert!(store
        .claim_undo(ANN, clicked.id, at(10), at(18))
        .await
        .unwrap()
        .is_none());
    let stale = a_click(ANN, quiet.id, 1);
    store.log_action(&stale).await.unwrap();
    assert!(store.prune(at(2)).await.unwrap() >= 1);
    assert!(
        store
            .claim_undo(ANN, stale.id, at(0), at(3))
            .await
            .unwrap()
            .is_none(),
        "a day's old clicks are pruned"
    );
    let link = feed::Link {
        hub: "team-example-com".into(),
        feed: Uuid::new_v4(),
    };
    let linked = saved(store, &draft(ANN, "Linked", feed::linked_spec(&link)), 15).await;
    store.watch(&[linked.id], ANN, at(40)).await.unwrap();
    assert!(
        store
            .take_due(at(16), TimeDelta::minutes(2), 8)
            .await
            .unwrap()
            .is_empty(),
        "a linked feed is read by Desk on its own hub, never fetched here"
    );
    store.forget(ANN).await.unwrap();
    assert_eq!(store.held(ANN).await.unwrap(), 0);
}

fn a_click(owner: &str, app: Uuid, minute: u32) -> ActionLog {
    let call = |tool: &str, id: i64| Call {
        tool: tool.into(),
        args: json!({ "id": id }),
    };
    ActionLog {
        id: Uuid::new_v4(),
        owner: owner.into(),
        app,
        version: 1,
        action: "explain".into(),
        agent: "atlas".into(),
        calls: vec![call("fake.write", 1), call("fake.write", 2)],
        undo: vec![call("fake.unwrite", 1), call("fake.unwrite", 2)],
        done_at: at(minute),
    }
}

#[test]
fn a_skills_failure_is_said_in_words_and_names_the_grant_it_waits_for() {
    let raw = "skill tool `pr-board.list` failed: has not been granted tool access (skill \
               reported: call `wasm_skill.ask_grant`)";
    let waiting = refresh::failed(
        raw.into(),
        refresh::Standing::Ungranted("pr-board".into()),
        at(1),
    );
    assert_eq!(waiting.needs_grant(), Some("pr-board"));
    let Settled::Failed { error, .. } = &waiting else {
        panic!("a failure settles failed");
    };
    assert_eq!(error, "pr-board needs your OK before it can fetch this.");
    let Settled::Failed {
        error, needs_grant, ..
    } = refresh::failed(
        raw.into(),
        refresh::Standing::Granted("pr-board".into()),
        at(1),
    )
    else {
        panic!("a failure settles failed");
    };
    assert_eq!(needs_grant, None);
    assert!(error.starts_with("pr-board couldn't fetch this.") && !error.contains("wasm_skill"));
    let Settled::Failed { error, .. } = refresh::failed(
        "Datadog said no".into(),
        refresh::Standing::NotASkill,
        at(1),
    ) else {
        panic!("a failure settles failed");
    };
    assert_eq!(error, "Datadog said no");
}

#[test]
fn only_a_feeds_owner_is_offered_the_grant_it_waits_for() {
    let waiting = Snapshot {
        feed: Uuid::new_v4(),
        version: 1,
        frame: None,
        fingerprint: None,
        error: Some("pr-board needs your OK before it can fetch this.".into()),
        needs_grant: Some("pr-board".into()),
        failures: 1,
        sealed_scopes: vec![],
        fetched_at: None,
        next_at: at(2),
    };
    let owner = ops::data(&waiting, at(1), true, None, true);
    assert_eq!(
        (owner["grant"].clone(), owner["error"].clone()),
        (
            json!("pr-board"),
            json!("pr-board needs your OK before it can fetch this.")
        )
    );
    let other = ops::data(&waiting, at(1), true, None, false);
    assert_eq!(
        (other["grant"].clone(), other["error"].clone()),
        (
            Value::Null,
            json!("pr-board needs its owner's OK before it can fetch this.")
        )
    );
}

#[tokio::test]
async fn the_memory_library_keeps_the_contract() {
    contract(&MemoryLibrary::default()).await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn the_postgres_library_keeps_the_contract() {
    workforce_postgres::test_support::with_test_pool(
        super::postgres::PostgresLibrary::build_pool,
        |pool| async move {
            contract(
                &super::postgres::PostgresLibrary::with_pool(pool)
                    .await
                    .unwrap(),
            )
            .await;
        },
    )
    .await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn two_replicas_never_take_the_same_feed() {
    workforce_postgres::test_support::with_test_pool(
        super::postgres::PostgresLibrary::build_pool,
        |pool| async move {
            let a = super::postgres::PostgresLibrary::with_pool(pool.clone())
                .await
                .unwrap();
            let b = super::postgres::PostgresLibrary::with_pool(pool)
                .await
                .unwrap();
            for n in 0..6 {
                let e = saved(&a, &draft(ANN, &format!("Feed {n}"), spec("fake.read")), 0).await;
                a.watch(&[e.id], ANN, at(30)).await.unwrap();
            }
            let (one, two) = tokio::join!(
                a.take_due(at(1), TimeDelta::minutes(2), 4),
                b.take_due(at(1), TimeDelta::minutes(2), 4)
            );
            let mut ids: Vec<Uuid> = one
                .unwrap()
                .into_iter()
                .chain(two.unwrap())
                .map(|d| d.entry.id)
                .collect();
            assert_eq!(ids.len(), 6);
            ids.sort();
            ids.dedup();
            assert_eq!(ids.len(), 6);
        },
    )
    .await;
}

#[test]
fn a_select_takes_typed_columns_and_nulls_what_does_not_fit() {
    let answer = json!({ "series": [{ "points": [
        [1_766_404_800, "12"], [1_766_404_860_000_i64, "n/a"], ["2026-12-22", 3.5]
    ] }] });
    let select: Select = serde_json::from_value(json!({
        "rows": "/series/0/points",
        "columns": [
            { "key": "at", "label": "Time", "type": "date", "at": "/0" },
            { "key": "errors", "type": "number", "at": "/1" }
        ]
    }))
    .unwrap();
    select.validate().unwrap();
    let f = frame::take(&answer, Some(&select)).unwrap();
    assert_eq!(f.columns[1].label, "errors");
    assert_eq!(f.rows[0], vec![json!("2025-12-22T12:00:00Z"), json!(12.0)]);
    assert_eq!(f.rows[1], vec![json!("2025-12-22T12:01:00Z"), Value::Null]);
    assert_eq!(f.rows[2], vec![json!("2026-12-22T00:00:00Z"), json!(3.5)]);
    assert_eq!((f.nulled, f.cut), (1, false));
    assert!(frame::take(&json!({}), Some(&select))
        .unwrap()
        .rows
        .is_empty());
}

#[test]
fn cells_become_their_columns_type_or_null() {
    use frame::cell_as;
    assert_eq!(cell_as(&json!(3), ColumnType::Text), json!("3"));
    assert_eq!(cell_as(&json!("yes"), ColumnType::Bool), json!(true));
    assert_eq!(cell_as(&json!("maybe"), ColumnType::Bool), Value::Null);
    assert_eq!(cell_as(&json!({ "a": 1 }), ColumnType::Text), Value::Null);
    assert_eq!(cell_as(&json!([1]), ColumnType::Number), Value::Null);
    assert_eq!(
        cell_as(&json!("2026-12-22T10:00:00+01:00"), ColumnType::Date),
        json!("2026-12-22T09:00:00Z")
    );
}

#[test]
fn a_frame_is_cut_to_its_limits_and_says_so() {
    let rows: Vec<Value> = (0..frame::MAX_ROWS + 5).map(|n| json!([n])).collect();
    let f = frame::take(
        &json!({ "columns": [{ "key": "n", "label": "N", "type": "number" }], "rows": rows }),
        None,
    )
    .unwrap();
    assert_eq!((f.rows.len(), f.cut), (frame::MAX_ROWS, true));
    let wide = "x".repeat(4000);
    let rows: Vec<Value> = (0..500).map(|_| json!([wide])).collect();
    let f = frame::take(
        &json!({ "columns": [{ "key": "t", "label": "T", "type": "text" }], "rows": rows }),
        None,
    )
    .unwrap();
    assert!(f.cut && serde_json::to_vec(&f).unwrap().len() <= frame::MAX_BYTES + 4096);
}

#[test]
fn a_frame_given_by_its_tool_is_checked_and_padded() {
    let f = frame::take(&json!({ "columns": [{ "key": "a", "label": "A", "type": "text" }, { "key": "b", "label": "B", "type": "bool" }], "rows": [["x"]] }), None)
        .unwrap();
    assert_eq!(f.rows[0], vec![json!("x"), Value::Null]);
    for bad in [
        json!({ "rows": [] }),
        json!({ "columns": [], "rows": [] }),
        json!({ "columns": [{ "key": "a b", "label": "A", "type": "text" }], "rows": [] }),
        json!({ "columns": [{ "key": "a", "label": "A", "type": "text" }, { "key": "a", "label": "A", "type": "text" }], "rows": [] }),
    ] {
        assert!(frame::take(&bad, None).is_err(), "{bad}");
    }
}

#[test]
fn equal_frames_have_equal_fingerprints() {
    assert_eq!(
        frame::fingerprint(&a_frame(1)),
        frame::fingerprint(&a_frame(1))
    );
    assert_ne!(
        frame::fingerprint(&a_frame(1)),
        frame::fingerprint(&a_frame(2))
    );
}

#[test]
fn a_feed_spec_is_checked_for_shape() {
    let ok = feed::parse(&json!({ "source": { "tool": "fake.read" } })).unwrap();
    assert_eq!(ok.refresh, Refresh::default());
    assert_eq!(ok.source.args, json!({}));
    for (bad, said) in [
        (json!({ "source": { "tool": " " } }), "names the tool"),
        (json!({ "source": { "tool": "x", "args": [1] } }), "`args`"),
        (
            json!({ "source": { "tool": "x", "inputs": { "a-b": Uuid::nil() } } }),
            "input's name",
        ),
        (
            json!({ "source": { "tool": "x" }, "refresh": { "mode": "live", "every_secs": 5 } }),
            "too often",
        ),
        (
            json!({ "source": { "tool": "x" }, "refresh": { "mode": "every", "every_secs": 30 } }),
            "too often",
        ),
        (
            json!({ "source": { "tool": "x" }, "select": { "rows": "data", "columns": [{ "key": "a", "type": "text" }] } }),
            "JSON pointer",
        ),
        (
            json!({ "source": { "tool": "x" }, "colour": "red" }),
            "isn't a feed",
        ),
    ] {
        let e = feed::parse(&bad).unwrap_err();
        assert!(e.contains(said), "{bad}: {e}");
    }
}

#[test]
fn a_failing_feed_waits_longer_each_time_up_to_an_hour() {
    let every = Refresh::Every { every_secs: 60 };
    assert_eq!(every.retry_at(0, at(0)), at(1));
    assert_eq!(every.retry_at(2, at(0)), at(4));
    assert_eq!(every.retry_at(30, at(0)), at(0) + feed::MAX_BACKOFF);
}

struct Fixed {
    name: &'static str,
    reads: bool,
    answer: Value,
    asked: Arc<Mutex<Vec<Value>>>,
}

#[async_trait]
impl Tool for Fixed {
    fn name(&self) -> &str {
        self.name
    }
    fn description(&self) -> &str {
        "fixed"
    }
    fn input_schema(&self) -> Value {
        json!({ "type": "object" })
    }
    fn reach(&self, _input: &Value) -> Option<Reach> {
        self.reads.then_some(Reach::Reads)
    }
    async fn execute(&self, input: Value) -> eyre::Result<ToolResult> {
        self.asked.lock().unwrap().push(input);
        Ok(ToolResult::success(self.answer.clone(), 1))
    }
}

fn manifest(tool: &str, hosts: &[&str], calls: &[&str], can: &[&str]) -> SkillManifest {
    serde_json::from_value(json!({
        "name": "shape", "version": "1.0.0", "description": "d",
        "tools": [{ "name": tool, "description": "d" }],
        "allowed_hosts": hosts,
        "capabilities": can,
        "permissions": calls.iter().map(|t| json!({ "tool": t, "description": "d" })).collect::<Vec<_>>()
    }))
    .unwrap()
}

#[test]
fn a_feed_reads_only_with_tools_that_only_read() {
    let tools = ToolRegistry::new();
    let asked = Arc::new(Mutex::new(Vec::new()));
    for (name, reads) in [("fake.read", true), ("fake.write", false)] {
        tools.register(Arc::new(Fixed {
            name,
            reads,
            answer: json!({}),
            asked: Arc::clone(&asked),
        }));
    }
    let none = |_: &str| None::<SkillManifest>;
    assert!(feed::reads_only(&tools, &none, "fake.read", &json!({})));
    assert!(!feed::reads_only(&tools, &none, "fake.write", &json!({})));
    assert!(feed::reads_only(
        &tools,
        &none,
        "datadog.metrics_query",
        &json!({})
    ));
    let skill = |hosts: &'static [&'static str],
                 calls: &'static [&'static str],
                 can: &'static [&'static str]| {
        move |_: &str| Some(manifest("group", hosts, calls, can))
    };
    let reads =
        |skill: &feed::Skills, name: &str| feed::reads_only(&tools, skill, name, &json!({}));
    let pure = skill(
        &[],
        &["datadog.metrics_query"],
        &["tools", "config", "http"],
    );
    assert!(reads(&pure, "shape.group"));
    assert!(!reads(&pure, "shape.other"));
    assert!(!reads(
        &skill(&["api.example.com"], &[], &["http"]),
        "shape.group"
    ));
    assert!(!reads(
        &skill(&[], &["fake.write"], &["tools"]),
        "shape.group"
    ));
    assert!(
        !reads(&skill(&[], &["fake.read"], &["tools"]), "shape.group"),
        "a skill may call a tool with arguments of its own, so only a tool that reads whatever \
         it's asked counts"
    );
    for keeps in ["store", "memory", "vault", "nats", "artifacts"] {
        let keeper = move |_: &str| Some(manifest("group", &[], &[], &[keeps]));
        assert!(!reads(&keeper, "shape.group"), "{keeps}");
    }
}

/// Denies every person but the one it names.
struct OnlyFor(&'static str);

impl workforce_agent::runner::CapabilityGate for OnlyFor {
    fn deny_reason(&self, user_id: &str, _: &str, tool: &str, _: &Value) -> Option<String> {
        (user_id != self.0).then(|| format!("{user_id} may not call {tool}"))
    }
}

/// Runs feeds through the gauntlet over a test registry, as the hub's
/// runner does over an agent's.
struct Governed {
    tools: Arc<ToolRegistry>,
    invoker: GovernedInvoker,
    held: Option<String>,
}

impl Governed {
    fn over(tools: Arc<ToolRegistry>, gate: Option<OnlyFor>, held: Option<&str>) -> Self {
        let gate: Option<Arc<dyn workforce_agent::runner::CapabilityGate>> =
            gate.map(|g| Arc::new(g) as _);
        let invoker = GovernedInvoker::new(
            Arc::clone(&tools),
            Arc::new(
                workforce_policy::engine::PolicyEngine::from_yaml(
                    "rules:\n  - name: allow-all\n    scope: global\n    tool: \"*\"\n    action: allow\n",
                )
                .unwrap(),
            ),
            Arc::new(move || ToolGates {
                agent_id: AgentId::new("atlas"),
                team_id: None,
                role: None,
                capability_gate: gate.clone(),
                permission_gate: None,
                surface_allows: None,
                on_its_own: false,
                computer_gate: None,
                arguments: ArgumentValidation::Off,
                content_guard: None,
                board_sync: false,
            }),
            Arc::new(ToolAccessSnapshot::default),
            None,
        )
        .from_origin(feed::ACTOR);
        Self {
            tools,
            invoker,
            held: held.map(str::to_string),
        }
    }
}

#[async_trait]
impl Runner for Governed {
    fn tools(&self, agent: &str) -> Option<Arc<ToolRegistry>> {
        (agent == "atlas").then(|| Arc::clone(&self.tools))
    }

    fn held(&self, _agent: &str, _owner: &str) -> Option<String> {
        self.held.clone()
    }

    async fn run(
        &self,
        agent: &str,
        owner: &str,
        spec: &FeedSpec,
        inputs: BTreeMap<String, Frame>,
        inputs_sealed: Vec<String>,
    ) -> Result<Ran, String> {
        self.tools(agent).ok_or_else(|| refresh::gone(agent))?;
        feed::run(
            &self.invoker,
            &|_: &str| None,
            owner,
            spec,
            inputs,
            inputs_sealed,
        )
        .await
    }
}

struct Fixture {
    store: Arc<MemoryLibrary>,
    parts: Parts,
    asked: Arc<Mutex<Vec<Value>>>,
}

fn fixture() -> Fixture {
    fixture_with(None, None)
}

fn fixture_with(gate: Option<OnlyFor>, held: Option<&str>) -> Fixture {
    let store = Arc::new(MemoryLibrary::default());
    let tools = Arc::new(ToolRegistry::new());
    let asked = Arc::new(Mutex::new(Vec::new()));
    let points =
        json!({ "data": [{ "day": "2026-12-21", "n": 4 }, { "day": "2026-12-22", "n": "7" }] });
    for (name, reads, answer) in [
        ("fake.read", true, points),
        ("fake.write", false, json!({ "explained": true })),
        ("fake.unwrite", false, json!({})),
        ("fake.pay", false, json!({ "paid": true })),
        (
            "bank.balances",
            true,
            json!({ "columns": [{ "key": "gbp", "label": "GBP", "type": "number" }], "rows": [[24310]] }),
        ),
        ("email.inbox", true, json!({ "messages": [] })),
        ("calendar.events", true, json!({ "occurrences": [] })),
    ] {
        tools.register(Arc::new(Fixed {
            name,
            reads,
            answer,
            asked: Arc::clone(&asked),
        }));
    }
    let skills: Arc<feed::Skills> = Arc::new(|_: &str| None);
    let parts = Parts {
        store: store.clone(),
        runner: Arc::new(Governed::over(tools, gate, held)),
        skills,
    };
    Fixture {
        store,
        parts,
        asked,
    }
}

impl Fixture {
    fn tool(&self, name: &str) -> LibraryTool {
        LibraryTool::all("atlas", Some(self.parts.clone()))
            .into_iter()
            .find(|t| t.name() == name)
            .unwrap()
    }

    async fn call(&self, person: &str, name: &str, input: Value) -> ToolResult {
        CURRENT_USER_ID
            .scope(person.into(), self.tool(name).execute(input))
            .await
            .unwrap()
    }
}

fn daily() -> Value {
    json!({
        "name": "Daily count",
        "source": { "tool": "fake.read", "args": { "days": 2 } },
        "select": { "rows": "/data", "columns": [
            { "key": "day", "label": "Day", "type": "date", "at": "/day" },
            { "key": "n", "label": "Count", "type": "number", "at": "/n" }
        ] },
        "refresh": { "mode": "live", "every_secs": 15 }
    })
}

#[tokio::test]
async fn an_agent_previews_defines_and_publishes_a_feed() {
    let fx = fixture();
    let preview = fx.call(ANN, "library.preview_feed", daily()).await;
    assert!(preview.success, "{:?}", preview.error);
    assert_eq!(preview.output["total_rows"], 2);
    assert_eq!(
        preview.output["rows"][1],
        json!(["2026-12-22T00:00:00Z", 7.0])
    );
    assert_eq!(fx.asked.lock().unwrap()[0], json!({ "days": 2 }));
    assert!(fx
        .store
        .list(ANN, &Filter::default(), 200)
        .await
        .unwrap()
        .is_empty());

    let made = fx.call(ANN, "library.define_feed", daily()).await;
    assert!(made.success, "{:?}", made.error);
    assert!(made.output["said"].as_str().unwrap().contains("draft"));
    let id = made.output["item"]["id"].as_str().unwrap().to_string();

    let again = fx.call(ANN, "library.define_feed", daily()).await;
    assert!(again.error.unwrap().contains("already a feed called"));

    let listed = fx
        .call(ANN, "library.list", json!({ "search": "daily" }))
        .await;
    assert_eq!(listed.output["items"][0]["id"], json!(id));
    assert!(
        fx.call(BOB, "library.list", json!({})).await.output["items"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert!(
        !fx.call(BOB, "library.get", json!({ "id": id }))
            .await
            .success
    );

    let published = fx.call(ANN, "library.publish", json!({ "id": id })).await;
    assert_eq!(published.output["item"]["status"], "published");
    let got = fx.call(ANN, "library.get", json!({ "id": id })).await;
    assert_eq!(got.output["spec"]["source"]["tool"], "fake.read");
    assert!(got.output["draft"].is_null());

    let gone = fx.call(BOB, "library.delete", json!({ "id": id })).await;
    assert!(gone.error.unwrap().contains("no such item of yours"));
    assert!(
        fx.call(ANN, "library.delete", json!({ "id": id }))
            .await
            .success
    );
}

#[tokio::test]
async fn a_feed_that_could_change_things_is_refused() {
    let fx = fixture();
    let write = json!({ "name": "Oops", "source": { "tool": "fake.write" } });
    let refused = fx.call(ANN, "library.define_feed", write).await;
    assert!(refused
        .error
        .unwrap()
        .contains("A feed only reads, and fake.write"));
    let missing = fx
        .call(
            ANN,
            "library.preview_feed",
            json!({ "source": { "tool": "nope.read" } }),
        )
        .await;
    assert!(missing.error.unwrap().contains("no tool called nope.read"));
    let itself = fx
        .call(
            ANN,
            "library.preview_feed",
            json!({ "source": { "tool": "library.list" } }),
        )
        .await;
    assert!(itself
        .error
        .unwrap()
        .contains("not from the Library itself"));
}

#[tokio::test]
async fn a_feed_s_inputs_are_the_owner_s_feeds_without_a_loop() {
    let fx = fixture();
    let store = fx.store.as_ref();
    let base = saved(store, &draft(ANN, "Base", spec("fake.read")), 0).await;
    let theirs = saved(store, &draft(BOB, "Theirs", spec("fake.read")), 0).await;
    let on = |inputs: Value| json!({ "source": { "tool": "fake.read", "inputs": inputs } });
    let tools = fx.parts.runner.tools("atlas").unwrap();
    let check = |spec: Value, id: Option<Uuid>| {
        let tools = Arc::clone(&tools);
        async move {
            let parsed = feed::parse(&spec).unwrap();
            feed::checked(store, &tools, &|_: &str| None, ANN, id, &parsed).await
        }
    };
    check(on(json!({ "base": base.id })), None).await.unwrap();
    assert!(check(on(json!({ "x": theirs.id })), None)
        .await
        .unwrap_err()
        .contains("isn't one of your feeds"));

    let mid = saved(store, &draft(ANN, "Mid", on(json!({ "base": base.id }))), 1).await;
    let top = saved(store, &draft(ANN, "Top", on(json!({ "mid": mid.id }))), 2).await;
    assert!(check(on(json!({ "top": top.id })), Some(base.id))
        .await
        .unwrap_err()
        .contains("loop back"));
    let four = saved(store, &draft(ANN, "Four", on(json!({ "top": top.id }))), 3).await;
    assert!(check(on(json!({ "four": four.id })), None)
        .await
        .unwrap_err()
        .contains("deeper"));
}

#[tokio::test]
async fn a_refresh_keeps_the_data_and_hands_inputs_on() {
    let fx = fixture();
    let store = fx.store.as_ref();
    let base = saved_now(store, &draft(ANN, "Balances", spec("bank.balances"))).await;
    let shaped = json!({ "source": { "tool": "fake.read", "inputs": { "money": base.id } }, "select": daily()["select"] });
    let top = saved_now(store, &draft(ANN, "Shaped", shaped)).await;
    let read = ops::read_feeds(
        store,
        &builtin::Unread,
        ANN,
        &[Ask {
            id: top.id,
            fingerprint: None,
        }],
        Utc::now(),
    )
    .await
    .unwrap();
    assert_eq!(read["feeds"][0]["refreshing"], true);
    let later = Utc::now() + TimeDelta::hours(1);
    let balances = Settled::Fetched {
        frame: a_frame(24310),
        sealed_scopes: vec!["bank".into()],
        fetched_at: Utc::now(),
        next_at: later,
    };
    store.settle(base.id, 1, &balances).await.unwrap();

    assert_eq!(
        refresh::pass(store, fx.parts.runner.as_ref())
            .await
            .unwrap(),
        1
    );
    let kept = store.snapshots(&[top.id]).await.unwrap().remove(0);
    assert_eq!(kept.frame.unwrap().rows.len(), 2);
    assert_eq!(kept.sealed_scopes, vec!["bank".to_string()]);
    assert_eq!(
        fx.asked.lock().unwrap()[0]["inputs"]["money"],
        serde_json::to_value(a_frame(24310)).unwrap()
    );
    assert!(
        refresh::pass(store, fx.parts.runner.as_ref())
            .await
            .unwrap()
            == 0
    );
}

#[tokio::test]
async fn a_feed_waits_briefly_for_its_inputs_and_keeps_its_last_data_when_it_fails() {
    let fx = fixture();
    let store = fx.store.as_ref();
    let base = saved_now(store, &draft(ANN, "Base", spec("fake.write"))).await;
    let top = saved_now(
        store,
        &draft(
            ANN,
            "Top",
            json!({ "source": { "tool": "fake.read", "inputs": { "base": base.id } } }),
        ),
    )
    .await;
    store
        .watch(&[top.id], ANN, Utc::now() + TimeDelta::minutes(2))
        .await
        .unwrap();
    refresh::pass(store, fx.parts.runner.as_ref())
        .await
        .unwrap();
    let kept = store.snapshots(&[top.id]).await.unwrap().remove(0);
    assert!(kept.error.unwrap().contains("'base' has no data yet"));
    assert!(kept.next_at <= Utc::now() + TimeDelta::seconds(15));
    assert_eq!(kept.failures, 0, "waiting isn't failing");

    assert!(store.delete(ANN, base.id, Utc::now()).await.unwrap());
    store
        .watch(&[top.id], ANN, Utc::now() + TimeDelta::minutes(2))
        .await
        .unwrap();
    refresh::refresh(
        store,
        fx.parts.runner.as_ref(),
        due_now(store, top.id).await,
    )
    .await
    .unwrap();
    let kept = store.snapshots(&[top.id]).await.unwrap().remove(0);
    assert!(kept.error.unwrap().contains("'base' was removed"));
    assert_eq!(kept.failures, 1);
    assert!(kept.next_at > Utc::now() + TimeDelta::seconds(15));
}

/// `id` taken as due now, as a pass would take it.
async fn due_now(store: &dyn LibraryStore, id: Uuid) -> Due {
    let (entry, spec) = store.live(&[id]).await.unwrap().remove(0);
    let failures = store.snapshots(&[id]).await.unwrap()[0].failures;
    Due {
        entry,
        spec,
        failures,
    }
}

#[tokio::test]
async fn a_read_watches_returns_only_what_changed_and_keeps_sealed_data_its_owner_s() {
    let fx = fixture();
    let store = fx.store.as_ref();
    let shared = saved(
        store,
        &Draft {
            shared: true,
            ..draft(ANN, "Errors", spec("fake.read"))
        },
        0,
    )
    .await;
    let bank = saved(
        store,
        &Draft {
            shared: true,
            ..draft(ANN, "Bank", spec("bank.balances"))
        },
        0,
    )
    .await;
    store
        .settle(shared.id, 1, &fetched(5, &[], 1))
        .await
        .unwrap();
    store
        .settle(bank.id, 1, &fetched(9, &["bank"], 1))
        .await
        .unwrap();

    let asks = [
        Ask {
            id: shared.id,
            fingerprint: None,
        },
        Ask {
            id: bank.id,
            fingerprint: None,
        },
    ];
    let theirs = ops::read_feeds(store, &builtin::Unread, BOB, &asks, at(2))
        .await
        .unwrap();
    assert_eq!(theirs["missing"], json!([bank.id]));
    assert_eq!(
        theirs["feeds"][0]["frame"],
        serde_json::to_value(a_frame(5)).unwrap()
    );
    assert_eq!(
        store.watchers(shared.id, at(2)).await.unwrap(),
        vec![BOB.to_string()]
    );
    assert!(store.watchers(bank.id, at(2)).await.unwrap().is_empty());

    let print = theirs["feeds"][0]["fingerprint"]
        .as_str()
        .unwrap()
        .to_string();
    let same = ops::read_feeds(
        store,
        &builtin::Unread,
        BOB,
        &[Ask {
            id: shared.id,
            fingerprint: Some(print),
        }],
        at(3),
    )
    .await
    .unwrap();
    assert!(same["feeds"][0]["frame"].is_null());
    assert_eq!(same["feeds"][0]["same"], true);

    let own = ops::read_feeds(store, &builtin::Unread, ANN, &asks, at(3))
        .await
        .unwrap();
    assert_eq!(own["feeds"].as_array().unwrap().len(), 2);

    let share = fx
        .call(ANN, "library.define_feed", json!({ "id": bank.id, "name": "Bank", "shared": true, "source": { "tool": "bank.balances" } }))
        .await;
    assert!(share.error.unwrap().contains("can't be shared"));
}

#[tokio::test]
async fn the_tools_need_a_person_and_change_nothing_on_this_computer() {
    let fx = fixture();
    let outside = fx.tool("library.list").execute(json!({})).await.unwrap();
    assert!(!outside.success);
    let slack = fx.call("slack-U123", "library.list", json!({})).await;
    assert!(!slack.success);
    for tool in LibraryTool::all("atlas", None) {
        assert_eq!(
            tool.effect(&json!({})),
            workforce_core::computer::Effect::None
        );
        let reads = matches!(
            tool.name(),
            "library.list" | "library.get" | "library.preview_feed" | "library.show"
        );
        assert_eq!(
            tool.reach(&json!({})) == Some(Reach::Reads),
            reads,
            "{}",
            tool.name()
        );
        assert_eq!(
            tool.reads_outside_content(),
            matches!(tool.name(), "library.get" | "library.preview_feed"),
            "{}",
            tool.name()
        );
    }
}

#[test]
fn a_name_taken_on_merge_gets_the_next_free_one() {
    assert_eq!(free_name("Spend", &[]), "Spend");
    assert_eq!(
        free_name("Spend", &["spend".into(), "Spend (2)".into()]),
        "Spend (3)"
    );
}

#[test]
fn the_library_signal_is_a_personal_frame() {
    assert_eq!(DeskSignal::Library.frame(), "library_changed");
    assert_eq!(
        DeskSignal::of_frame("library_changed"),
        Some(DeskSignal::Library)
    );
    assert!(DeskSignal::Library.personal());
}

#[test]
fn the_pipelines_signal_is_heard_by_everyone_who_may_read_a_pipeline() {
    assert_eq!(DeskSignal::Pipelines.frame(), "pipelines_changed");
    assert_eq!(DeskSignal::Pipelines.feature(), "desk.pipelines");
    assert_eq!(
        DeskSignal::of_frame("pipelines_changed"),
        Some(DeskSignal::Pipelines)
    );
    assert!(!DeskSignal::Pipelines.personal());
    assert!(DeskSignal::Pipelines.everyones());
    assert!(!DeskSignal::Floor.everyones());
}

/// A feed that counts by day with `fake.read`.
fn counted() -> Value {
    json!({ "source": { "tool": "fake.read" }, "select": daily()["select"] })
}

/// A feed `spec` of `owner`'s, saved and watched now.
async fn watched(store: &dyn LibraryStore, owner: &str, name: &str, spec: Value) -> Entry {
    let entry = saved_now(store, &draft(owner, name, spec)).await;
    store
        .watch(&[entry.id], owner, Utc::now() + TimeDelta::minutes(2))
        .await
        .unwrap();
    entry
}

#[tokio::test]
async fn a_refresh_asks_again_whether_its_tool_only_reads() {
    let fx = fixture();
    let store = fx.store.as_ref();
    let feed = watched(store, ANN, "Turned", spec("fake.write")).await;
    refresh::pass(store, fx.parts.runner.as_ref())
        .await
        .unwrap();
    let kept = store.snapshots(&[feed.id]).await.unwrap().remove(0);
    assert!(kept.error.unwrap().contains("may change things"));
    assert!(fx.asked.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_refresh_is_refused_what_its_owner_may_not_call() {
    let fx = fixture_with(Some(OnlyFor(ANN)), None);
    let store = fx.store.as_ref();
    let theirs = watched(store, BOB, "Errors", counted()).await;
    let mine = watched(store, ANN, "Errors", counted()).await;
    refresh::pass(store, fx.parts.runner.as_ref())
        .await
        .unwrap();
    let kept = store.snapshots(&[theirs.id, mine.id]).await.unwrap();
    let of = |id: Uuid| kept.iter().find(|s| s.feed == id).unwrap();
    assert!(of(theirs.id)
        .error
        .as_deref()
        .unwrap()
        .contains("may not call fake.read"));
    assert!(of(theirs.id).frame.is_none());
    assert!(of(mine.id).frame.is_some());
    assert_eq!(fx.asked.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_suspended_owner_s_feed_waits_without_running_or_failing() {
    let fx = fixture_with(None, Some("Its owner is suspended"));
    let store = fx.store.as_ref();
    let feed = watched(store, ANN, "Errors", spec("fake.read")).await;
    refresh::pass(store, fx.parts.runner.as_ref())
        .await
        .unwrap();
    let kept = store.snapshots(&[feed.id]).await.unwrap().remove(0);
    assert!(kept.error.unwrap().contains("suspended"));
    assert_eq!(kept.failures, 0);
    assert!(kept.next_at > Utc::now() + TimeDelta::minutes(4));
    assert!(fx.asked.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_feed_reading_the_bank_is_sealed_by_the_call_itself() {
    let fx = fixture();
    let store = fx.store.as_ref();
    let bank = watched(store, ANN, "Balances", spec("bank.balances")).await;
    refresh::pass(store, fx.parts.runner.as_ref())
        .await
        .unwrap();
    let kept = store.snapshots(&[bank.id]).await.unwrap().remove(0);
    assert!(kept.frame.is_some(), "{:?}", kept.error);
    assert_eq!(kept.sealed_scopes, vec!["bank".to_string()]);
}

#[tokio::test]
async fn only_a_changed_frame_tells_its_watchers() {
    let fx = fixture();
    let store = fx.store.as_ref();
    let feed = watched(store, ANN, "Errors", counted()).await;
    store
        .watch(&[feed.id], BOB, Utc::now() + TimeDelta::minutes(2))
        .await
        .unwrap();
    let mut told = refresh::refresh(
        store,
        fx.parts.runner.as_ref(),
        due_now(store, feed.id).await,
    )
    .await
    .unwrap();
    told.sort();
    let mut both = vec![ANN.to_string(), BOB.to_string()];
    both.sort();
    assert_eq!(told, both);
    let again = refresh::refresh(
        store,
        fx.parts.runner.as_ref(),
        due_now(store, feed.id).await,
    )
    .await
    .unwrap();
    assert!(again.is_empty());
    let kept = store.snapshots(&[feed.id]).await.unwrap().remove(0);
    assert!(kept.frame.is_some(), "{:?}", kept.error);
}

#[tokio::test]
async fn a_new_version_keeps_what_it_wasn_t_told_to_change() {
    let fx = fixture();
    let first = fx
        .call(
            ANN,
            "library.define_feed",
            json!({ "name": "Errors", "description": "Hub errors by hour", "shared": true, "source": { "tool": "fake.read" }, "select": daily()["select"] }),
        )
        .await;
    assert!(first.success, "{:?}", first.error);
    let id = first.output["item"]["id"].clone();
    let next = fx
        .call(
            ANN,
            "library.define_feed",
            json!({ "id": id, "name": "Errors", "source": { "tool": "fake.read", "args": { "days": 3 } }, "select": daily()["select"] }),
        )
        .await;
    assert!(next.success, "{:?}", next.error);
    assert_eq!(next.output["item"]["shared"], true);
    assert_eq!(next.output["item"]["description"], "Hub errors by hour");
    assert_eq!(next.output["item"]["version"], 2);
    let personal = fx
        .call(
            ANN,
            "library.define_feed",
            json!({ "name": "Money", "shared": true, "source": { "tool": "bank.balances" } }),
        )
        .await;
    assert!(personal.error.unwrap().contains("can't be shared"));
    let mail = fx
        .call(
            ANN,
            "library.define_feed",
            json!({ "name": "Mail", "shared": true, "source": { "tool": "email.inbox" }, "select": { "rows": "/messages", "columns": [{ "key": "subject", "type": "text", "at": "/subject" }] } }),
        )
        .await;
    assert!(mail.error.unwrap().contains("can't be shared"));
    let diary = fx
        .call(
            ANN,
            "library.define_feed",
            json!({ "name": "Diary", "shared": true, "source": { "tool": "calendar.events" }, "select": { "rows": "/occurrences", "columns": [{ "key": "title", "type": "text", "at": "/title" }] } }),
        )
        .await;
    assert!(diary.error.unwrap().contains("can't be shared"));
}

#[tokio::test]
async fn inputs_may_share_an_input_but_never_loop_once_published() {
    let fx = fixture();
    let store = fx.store.as_ref();
    let on = |inputs: Value| json!({ "source": { "tool": "fake.read", "inputs": inputs } });
    let tools = fx.parts.runner.tools("atlas").unwrap();
    let base = saved(store, &draft(ANN, "Base", spec("fake.read")), 0).await;
    let left = saved(store, &draft(ANN, "Left", on(json!({ "b": base.id }))), 0).await;
    let right = saved(store, &draft(ANN, "Right", on(json!({ "b": base.id }))), 0).await;
    let both = feed::parse(&on(json!({ "l": left.id, "r": right.id }))).unwrap();
    feed::checked(store, &tools, &|_: &str| None, ANN, None, &both)
        .await
        .unwrap();

    store.publish(ANN, left.id, Some(1), at(1)).await.unwrap();
    store.publish(ANN, right.id, Some(1), at(1)).await.unwrap();
    let left_next = saved(
        store,
        &Draft {
            id: Some(left.id),
            ..draft(ANN, "Left", on(json!({ "r": right.id })))
        },
        2,
    )
    .await;
    let right_next = saved(
        store,
        &Draft {
            id: Some(right.id),
            ..draft(ANN, "Right", on(json!({ "l": left.id })))
        },
        2,
    )
    .await;
    ops::publish(store, ANN, left.id, Some(left_next.head), false)
        .await
        .unwrap();
    let looped = ops::publish(store, ANN, right.id, Some(right_next.head), false)
        .await
        .unwrap_err();
    assert!(String::from(looped).contains("loop back"));
}

#[test]
fn every_widget_golden_validates_exactly_as_desk_does() {
    let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/widgets");
    let mut files: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|e| e == "json"))
        .collect();
    files.sort();
    assert!(files.len() >= 30, "the widget corpus is missing");
    for file in files {
        let body: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        let ours = match widget::validate(&body["input"]) {
            Ok(spec) => json!({ "ok": true, "spec": spec }),
            Err(error) => json!({ "ok": false, "error": error }),
        };
        assert_eq!(ours, body["result"], "{}", file.display());
        if let Ok(spec) = widget::validate(&body["input"]) {
            let kept = serde_json::to_value(&spec).unwrap();
            assert_eq!(widget::validate(&kept).unwrap(), spec, "{}", file.display());
        }
    }
}

#[test]
fn a_view_names_the_columns_it_reads() {
    let spec = widget::validate(&json!({ "parts": [
        { "feed": ANN, "view": { "kind": "chart", "chart": "bar", "x": "month", "y": ["in", "out"] } },
        { "feed": ANN, "view": { "kind": "stat", "value": "n", "tone": "mood" } },
        { "feed": BOB, "view": { "kind": "custom", "html": "<p>hi</p>" } }
    ] }))
    .unwrap();
    let columns: Vec<Vec<&str>> = spec.parts.iter().map(|p| p.view.columns()).collect();
    assert_eq!(
        columns,
        vec![vec!["month", "in", "out"], vec!["n", "mood"], vec![]]
    );
    assert_eq!(
        spec.feeds(),
        vec![Uuid::parse_str(ANN).unwrap(), Uuid::parse_str(BOB).unwrap()]
    );
}

fn a_widget(feed: Uuid, x: &str) -> Value {
    json!({
        "name": "Daily chart",
        "title": "Count per day",
        "parts": [{ "feed": feed, "view": { "kind": "chart", "chart": "line", "x": x, "y": ["n"] } }]
    })
}

#[tokio::test]
async fn an_agent_saves_a_widget_over_the_person_s_own_feeds() {
    let fx = fixture();
    let store = fx.store.as_ref();
    let made = fx.call(ANN, "library.define_feed", daily()).await;
    let feed = Uuid::parse_str(made.output["item"]["id"].as_str().unwrap()).unwrap();
    let theirs = saved(store, &draft(BOB, "Theirs", counted()), 0).await;

    let saved = fx
        .call(ANN, "library.save_widget", a_widget(feed, "day"))
        .await;
    assert!(saved.success, "{:?}", saved.error);
    assert!(saved.output["said"]
        .as_str()
        .unwrap()
        .contains("a draft until you publish it"));
    let id = saved.output["item"]["id"].as_str().unwrap().to_string();
    let kept = fx.call(ANN, "library.get", json!({ "id": id })).await;
    assert_eq!(kept.output["spec"]["parts"][0]["view"]["stacked"], false);
    assert_eq!(kept.output["entry"]["wired"][0]["name"], "Daily count");
    assert_eq!(kept.output["entry"]["wired"][0]["tool"], "fake.read");

    let missing = fx
        .call(ANN, "library.save_widget", a_widget(feed, "month"))
        .await;
    let said = missing.error.unwrap();
    assert!(said.contains("needs the column 'month'"), "{said}");
    assert!(said.contains("It gives day, n."), "{said}");

    let not_theirs = fx
        .call(ANN, "library.save_widget", json!({ "name": "Theirs", "parts": [{ "feed": theirs.id, "view": { "kind": "text", "text": "n" } }] }))
        .await;
    assert!(not_theirs.error.unwrap().contains("neither yours"));

    let invalid = fx
        .call(
            ANN,
            "library.save_widget",
            json!({ "name": "Bad", "parts": [] }),
        )
        .await;
    assert!(invalid.error.unwrap().contains("a widget needs \"parts\""));

    let mut sharing = a_widget(feed, "day");
    sharing["name"] = json!("Shared chart");
    sharing["shared"] = json!(true);
    let shared = fx.call(ANN, "library.save_widget", sharing).await;
    assert!(shared.error.unwrap().contains("isn't shared"));

    let again = fx
        .call(ANN, "library.save_widget", json!({ "id": id, "name": "Daily chart", "description": "Counts", "parts": a_widget(feed, "day")["parts"] }))
        .await;
    assert_eq!(again.output["item"]["version"], 2);
    let feed_as_widget = fx
        .call(
            ANN,
            "library.save_widget",
            json!({ "id": feed, "name": "Nope", "parts": a_widget(feed, "day")["parts"] }),
        )
        .await;
    assert!(feed_as_widget
        .error
        .unwrap()
        .contains("no such widget of yours"));
}

#[tokio::test]
async fn a_widget_over_a_feed_with_no_data_yet_is_kept_and_says_so() {
    let fx = fixture();
    let store = fx.store.as_ref();
    let raw = saved(store, &draft(ANN, "Raw", spec("bank.balances")), 0).await;
    let saved = fx
        .call(
            ANN,
            "library.save_widget",
            json!({ "name": "Balance", "parts": [
            { "feed": raw.id, "view": { "kind": "stat", "value": "gbp" } },
            { "feed": raw.id, "view": { "kind": "custom", "html": "<b>hi</b>" } }
        ] }),
        )
        .await;
    let said = saved.output["said"].as_str().unwrap().to_string();
    assert!(
        said.contains("\"Raw\" hasn't fetched any data yet"),
        "{said}"
    );
    assert_eq!(said.matches("hasn't fetched").count(), 1);

    store.settle(raw.id, 1, &fetched(3, &[], 1)).await.unwrap();
    let checked = fx
        .call(ANN, "library.save_widget", json!({ "name": "Other", "parts": [{ "feed": raw.id, "view": { "kind": "stat", "value": "gbp" } }] }))
        .await;
    assert!(checked.error.unwrap().contains("needs the column 'gbp'"));
}

#[tokio::test]
async fn the_list_says_what_each_item_is_wired_to_and_what_uses_it() {
    let fx = fixture();
    let store = fx.store.as_ref();
    let base = saved(store, &draft(ANN, "Base", counted()), 0).await;
    let shaped = saved(
        store,
        &draft(
            ANN,
            "Shaped",
            json!({ "source": { "tool": "fake.read", "inputs": { "base": base.id } } }),
        ),
        1,
    )
    .await;
    let made = fx
        .call(ANN, "library.save_widget", json!({ "name": "Chart", "parts": [{ "feed": base.id, "view": { "kind": "bars", "label": "day", "value": "n" } }] }))
        .await;
    assert!(made.success, "{:?}", made.error);
    let items = ops::list(store, ANN, &Filter::default()).await.unwrap();
    let item = |name: &str| {
        items
            .iter()
            .find(|i| i.entry.name == name)
            .unwrap()
            .json(true)
    };

    let chart = item("Chart");
    assert_eq!(
        chart["wired"],
        json!([{ "kind": "feed", "id": base.id, "name": "Base", "tool": "fake.read", "refresh": { "mode": "every", "every_secs": 3600 } }])
    );
    assert_eq!(chart["used_by"], json!([]));
    assert_eq!(chart["spec"]["parts"][0]["view"]["kind"], "bars");

    let base_item = item("Base");
    let users: Vec<&str> = base_item["used_by"]
        .as_array()
        .unwrap()
        .iter()
        .map(|u| u["name"].as_str().unwrap())
        .collect();
    assert_eq!(users.len(), 2);
    assert!(users.contains(&"Chart") && users.contains(&"Shaped"));
    assert_eq!(
        base_item["wired"][0],
        json!({ "kind": "tool", "tool": "fake.read", "refresh": { "mode": "every", "every_secs": 3600 } })
    );

    let shaped_item = item("Shaped");
    assert_eq!(shaped_item["wired"][1]["input"], "base");
    assert_eq!(shaped_item["wired"][1]["name"], "Base");

    store.delete(ANN, base.id, at(2)).await.unwrap();
    let after = ops::list(store, ANN, &Filter::default()).await.unwrap();
    let chart = after
        .iter()
        .find(|i| i.entry.name == "Chart")
        .unwrap()
        .json(false);
    assert_eq!(chart["wired"][0]["name"], Value::Null);
    assert!(chart.get("spec").is_none());
    assert!(after.iter().any(|i| i.entry.id == shaped.id));
}

/// One reader's streams, answering from what it was told.
struct Told(Vec<(Stream, Result<Frame, String>)>);

#[async_trait]
impl builtin::Streams for Told {
    async fn frame(&self, stream: Stream) -> std::result::Result<Frame, String> {
        self.0.iter().find(|(s, _)| *s == stream).map_or_else(
            || Err("Told nothing of it.".into()),
            |(_, frame)| frame.clone(),
        )
    }
}

fn with_builtins() -> builtin::Builtins {
    builtin::Builtins::over(Arc::new(MemoryLibrary::default()))
}

#[test]
fn every_built_in_widget_draws_its_own_streams_columns() {
    let ids: std::collections::BTreeSet<Uuid> =
        builtin::items().map(|(entry, _)| entry.id).collect();
    assert_eq!(ids.len(), Stream::ALL.len() * 2);
    for stream in Stream::ALL {
        let (feed, feed_spec) = builtin::item(stream.feed()).unwrap();
        assert_eq!(
            (feed.kind, feed.status(), feed.shared),
            (Kind::Feed, Status::Published, true)
        );
        assert_eq!(feed_spec, json!({ "stream": stream.key() }));
        assert_eq!(Stream::of(feed.id), Some(stream));
        let (entry, spec) = builtin::item(stream.widget()).unwrap();
        assert_eq!(
            (entry.kind, entry.status(), entry.agent.as_str()),
            (Kind::Widget, Status::Published, builtin::MADE_BY)
        );
        assert_eq!(Stream::of(entry.id), None);
        let widget = widget::validate(&spec).unwrap();
        assert_eq!(widget.feeds(), vec![stream.feed()]);
        let keys: Vec<String> = stream.columns().into_iter().map(|c| c.key).collect();
        for key in widget.parts.iter().flat_map(|part| part.view.columns()) {
            assert!(
                keys.iter().any(|k| k == key),
                "{key} isn't a column of {}",
                stream.key()
            );
        }
        assert!(builtin::is(feed.id) && builtin::is(entry.id));
    }
    assert!(!builtin::is(Uuid::new_v4()));
}

#[tokio::test]
async fn the_built_in_items_list_for_everyone_and_never_change() {
    let store = with_builtins();
    saved(&store, &draft(ANN, "Hub errors", spec("fake.read")), 0).await;
    let anns = store.list(ANN, &Filter::default(), 50).await.unwrap();
    assert_eq!(anns.len(), 1 + Stream::ALL.len() * 2);
    assert_eq!(anns[0].name, "Hub errors");
    let widgets: Vec<String> = store
        .list(
            BOB,
            &Filter {
                kind: Some(Kind::Widget),
                ..Default::default()
            },
            50,
        )
        .await
        .unwrap()
        .into_iter()
        .map(|e| e.name)
        .collect();
    assert_eq!(
        widgets,
        [
            "Work right now",
            "Needs you",
            "Plans and usage",
            "Pipeline runs",
            "Agenda",
            "Today's timeline",
            "Activity log"
        ]
    );
    let plans: Vec<String> = store
        .list(
            BOB,
            &Filter {
                search: Some("plan usage".into()),
                ..Default::default()
            },
            50,
        )
        .await
        .unwrap()
        .into_iter()
        .map(|e| e.name)
        .collect();
    assert_eq!(plans, ["Plan usage"]);
    assert_eq!(
        store.list(BOB, &Filter::default(), 3).await.unwrap().len(),
        3
    );

    let feed = Stream::Sessions.feed();
    assert_eq!(
        store.entry(feed).await.unwrap().unwrap().name,
        "Sessions right now"
    );
    assert_eq!(
        store.version(feed, 1).await.unwrap().unwrap().spec,
        json!({ "stream": "sessions" })
    );
    assert!(store.version(feed, 2).await.unwrap().is_none());
    let fixed = |refusal: ops::Refusal| match refusal {
        ops::Refusal::Invalid(said) => said,
        other => panic!("{other:?}"),
    };
    assert!(fixed(
        ops::publish(&store, ANN, feed, None, false)
            .await
            .unwrap_err()
    )
    .contains("\"Sessions right now\" comes with this hub"));
    assert!(fixed(
        ops::delete(&store, ANN, Stream::Needs.widget(), true)
            .await
            .unwrap_err()
    )
    .contains("can't be published, taken back to a draft or removed"));
    assert_eq!(
        store
            .save(
                &Draft {
                    id: Some(feed),
                    ..draft(ANN, "Mine now", spec("fake.read"))
                },
                at(1)
            )
            .await
            .unwrap(),
        Err(Refused::Missing)
    );
    store.watch(&[feed], ANN, at(5)).await.unwrap();
    assert!(store.watchers(feed, at(1)).await.unwrap().is_empty());
    assert!(store.snapshots(&[feed]).await.unwrap().is_empty());
    assert!(store
        .take_due(at(1), TimeDelta::minutes(2), 8)
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        store.entry(feed).await.unwrap().unwrap().status(),
        Status::Published
    );
}

#[tokio::test]
async fn a_built_in_feed_is_read_as_whoever_reads_it_and_says_what_moves_it() {
    let store = with_builtins();
    let feed = Stream::Sessions.feed();
    let ask = |fingerprint: Option<String>| {
        [Ask {
            id: feed,
            fingerprint,
        }]
    };
    let ann = Told(vec![(Stream::Sessions, Ok(a_frame(1)))]);
    let bob = Told(vec![(Stream::Sessions, Ok(a_frame(2)))]);

    let anns = ops::read_feeds(&store, &ann, ANN, &ask(None), at(1))
        .await
        .unwrap();
    assert_eq!(anns["missing"], json!([]));
    let read = &anns["feeds"][0];
    assert_eq!(read["frame"], serde_json::to_value(a_frame(1)).unwrap());
    assert_eq!(read["refreshing"], false);
    assert_eq!(read["sealed"], false);
    assert_eq!(read["signals"], json!(["floor_changed"]));
    assert_eq!(read["fingerprint"], json!(frame::fingerprint(&a_frame(1))));
    let bobs = ops::read_feeds(&store, &bob, BOB, &ask(None), at(1))
        .await
        .unwrap();
    assert_eq!(
        bobs["feeds"][0]["frame"],
        serde_json::to_value(a_frame(2)).unwrap()
    );

    let print = read["fingerprint"].as_str().unwrap().to_string();
    let same = ops::read_feeds(&store, &ann, ANN, &ask(Some(print)), at(2))
        .await
        .unwrap();
    assert_eq!(same["feeds"][0]["same"], true);
    assert!(same["feeds"][0]["frame"].is_null());

    let broken = Told(vec![(
        Stream::Sessions,
        Err("The hub couldn't read what runs now just now.".into()),
    )]);
    let failed = ops::read_feeds(&store, &broken, ANN, &ask(None), at(3))
        .await
        .unwrap();
    assert_eq!(
        failed["feeds"][0]["error"],
        "The hub couldn't read what runs now just now."
    );
    assert!(failed["feeds"][0]["frame"].is_null());

    let plans = ops::read_feeds(
        &store,
        &Told(vec![(Stream::Plans, Ok(a_frame(3)))]),
        ANN,
        &[Ask {
            id: Stream::Plans.feed(),
            fingerprint: None,
        }],
        at(3),
    )
    .await
    .unwrap();
    assert_eq!(plans["feeds"][0]["signals"], json!(["usage_changed"]));

    let viewed = ops::view(&store, &builtin::Unread, ANN, feed, None)
        .await
        .unwrap();
    assert_eq!(viewed["entry"]["builtin"], true);
    assert_eq!(
        viewed["entry"]["wired"],
        json!([{ "kind": "stream", "stream": "sessions" }])
    );
    assert_eq!(
        viewed["entry"]["used_by"],
        json!([{ "id": Stream::Sessions.widget(), "kind": "widget", "name": "Work right now" }])
    );
    assert!(viewed["data"]["error"]
        .as_str()
        .unwrap()
        .contains("read live as whoever looks at it"));
    let widget = ops::view(&store, &ann, ANN, Stream::Sessions.widget(), None)
        .await
        .unwrap();
    assert_eq!(widget["entry"]["wired"][0]["stream"], "sessions");
    assert_eq!(widget["entry"]["wired"][0]["name"], "Sessions right now");
    assert!(widget["data"].is_null());
}

#[tokio::test]
async fn an_agent_makes_a_widget_of_a_built_in_feed() {
    let fx = fixture();
    let parts = Parts {
        store: Arc::new(builtin::Builtins::over(fx.store.clone())),
        ..fx.parts.clone()
    };
    let save = LibraryTool::all("atlas", Some(parts))
        .into_iter()
        .find(|t| t.name() == "library.save_widget")
        .unwrap();
    let save_named = |name: &str, view: Value| {
        CURRENT_USER_ID.scope(
            ANN.into(),
            save.execute(
                json!({ "name": name, "parts": [{ "feed": Stream::Plans.feed(), "view": view }] }),
            ),
        )
    };
    let made = save_named(
        "Weekly only",
        json!({ "kind": "bars", "label": "window", "value": "used" }),
    )
    .await
    .unwrap();
    assert!(made.success, "{:?}", made.error);
    let missing = save_named("Costs", json!({ "kind": "text", "text": "cost" }))
        .await
        .unwrap();
    let said = missing.error.unwrap();
    assert!(said.contains("needs the column 'cost'"), "{said}");
    assert!(
        said.contains("label, window, used, max, resets_at, tone"),
        "{said}"
    );
}

#[tokio::test]
async fn a_widget_s_feeds_are_checked_again_as_it_is_published() {
    let fx = fixture();
    let store = fx.store.as_ref();
    let base = saved(
        store,
        &Draft {
            shared: true,
            ..draft(ANN, "Base", counted())
        },
        0,
    )
    .await;
    ops::publish(store, ANN, base.id, None, false)
        .await
        .unwrap();
    let made = fx
        .call(ANN, "library.save_widget", json!({ "name": "Chart", "shared": true, "parts": [{ "feed": base.id, "view": { "kind": "bars", "label": "day", "value": "n" } }] }))
        .await;
    assert!(made.success, "{:?}", made.error);
    let id = Uuid::parse_str(made.output["item"]["id"].as_str().unwrap()).unwrap();

    let mine = |items: &[ops::Listed]| {
        items
            .iter()
            .find(|i| i.entry.id == base.id)
            .map(|i| i.json(false)["mine"].clone())
    };
    let anns = ops::list(store, ANN, &Filter::default()).await.unwrap();
    assert_eq!(mine(&anns), Some(json!(true)));
    let bobs = ops::list(store, BOB, &Filter::default()).await.unwrap();
    assert_eq!(mine(&bobs), Some(json!(false)));

    saved(
        store,
        &Draft {
            id: Some(base.id),
            ..draft(ANN, "Base", counted())
        },
        1,
    )
    .await;
    let unshared = ops::publish(store, ANN, id, None, false).await.unwrap_err();
    assert!(String::from(unshared).contains("isn't shared"));

    store.delete(ANN, base.id, at(2)).await.unwrap();
    let gone = ops::publish(store, ANN, id, None, false).await.unwrap_err();
    assert!(String::from(gone).contains("neither yours"));
    assert!(ops::publish(store, ANN, id, None, true).await.is_ok());
}

#[test]
fn every_app_golden_validates_exactly_as_desk_does() {
    let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/apps");
    let mut files: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|e| e == "json"))
        .collect();
    files.sort();
    assert!(files.len() >= 20, "the app corpus is missing");
    for file in files {
        let body: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        let ours = match app::validate(&body["input"]) {
            Ok(spec) => json!({ "ok": true, "spec": spec }),
            Err(error) => json!({ "ok": false, "error": error }),
        };
        assert_eq!(ours, body["result"], "{}", file.display());
        if let Ok(spec) = app::validate(&body["input"]) {
            let kept = serde_json::to_value(&spec).unwrap();
            assert_eq!(app::validate(&kept).unwrap(), spec, "{}", file.display());
        }
    }
}

fn a_row(value: Value) -> serde_json::Map<String, Value> {
    value.as_object().unwrap().clone()
}

#[test]
fn a_click_fills_an_action_s_holes_and_nothing_else() {
    let row = a_row(json!({ "id": 7, "name": "Rent", "gone": null }));
    let form = a_row(json!({ "note": "hi" }));
    let result = json!({ "made": "x-1" });
    let bound = app::Bound {
        row: Some(&row),
        form: Some(&form),
        result: Some(&result),
    };
    assert_eq!(
        app::fill(
            &json!({
                "id": "{row.id}",
                "say": "{row.name} #{row.id}{row.gone}",
                "list": ["{form.note}", 3, "{result.made}"],
                "plain": "{other.x} {row.id"
            }),
            &bound
        )
        .unwrap(),
        json!({ "id": 7, "say": "Rent #7", "list": ["hi", 3, "x-1"], "plain": "{other.x} {row.id" })
    );
    assert!(app::fill(&json!("{row.missing}"), &bound)
        .unwrap_err()
        .contains("{row.missing}"));
}

#[test]
fn a_click_acts_on_the_rows_its_action_is_for() {
    let spec = app::validate(&json!({
        "parts": [
            { "feed": ANN, "view": { "kind": "stat", "value": "n" } },
            { "feed": ANN, "view": { "kind": "table", "columns": ["day", "n"] } }
        ],
        "actions": [
            { "name": "all", "label": "Refresh all", "tool": "fake.write" },
            { "name": "one", "label": "Explain", "tool": "fake.write", "for": "row", "args": { "d": "{row.day}" } },
            { "name": "many", "label": "Explain picked", "tool": "fake.write", "for": "picked" }
        ]
    }))
    .unwrap();
    assert_eq!(
        spec.actions.iter().map(|a| a.part).collect::<Vec<_>>(),
        vec![None, Some(2), Some(2)]
    );
    let rows: Vec<_> = (0..3).map(|n| a_row(json!({ "n": n }))).collect();
    let count = |name: &str, rows: &[serde_json::Map<String, Value>]| {
        app::rows_for(spec.action(name).unwrap(), rows).map(|r| r.len())
    };
    assert_eq!(count("all", &rows), Ok(1));
    assert_eq!(count("one", &rows[..1]), Ok(1));
    assert!(count("one", &rows)
        .unwrap_err()
        .contains("one row at a time"));
    assert_eq!(count("many", &rows), Ok(3));
    assert!(count("many", &[])
        .unwrap_err()
        .contains("Pick at least one"));
    let too_many: Vec<_> = (0..=app::MAX_PICKED)
        .map(|n| a_row(json!({ "n": n })))
        .collect();
    assert!(count("many", &too_many).unwrap_err().contains("at most"));
}

/// Asks every approval of `approver`, else of the person alone, keeping
/// what it was asked.
#[derive(Default)]
struct Asking {
    asked: Mutex<Vec<workforce_agent::runner::PendingApprovalCore>>,
    approver: Option<&'static str>,
}

impl workforce_agent::runner::ApprovalRouter for Asking {
    fn route(
        &self,
        ctx: &workforce_agent::runner::ApprovalRouteCtx<'_>,
    ) -> workforce_agent::runner::ApprovalDecision {
        workforce_agent::runner::ApprovalDecision::Routed(workforce_agent::runner::ApprovalRoute {
            approver_user_ids: vec![self.approver.unwrap_or(ctx.user_id).to_string()],
            allow_self_approval: true,
            ttl: std::time::Duration::from_secs(600),
        })
    }

    fn defer(&self, record: &workforce_agent::runner::PendingApprovalCore) -> eyre::Result<()> {
        self.asked.lock().unwrap().push(record.clone());
        Ok(())
    }
}

/// Runs an app's calls through the gauntlet over a test registry, as the
/// hub's actor does over an agent's: writes ask, everything else runs.
struct Clicking {
    invoker: GovernedInvoker,
    router: Arc<Asking>,
}

impl Clicking {
    fn over(tools: Arc<ToolRegistry>) -> Self {
        Self::asking(tools, None)
    }

    /// As [`Self::over`], with the hub naming `approver` for every ask.
    fn asking(tools: Arc<ToolRegistry>, approver: Option<&'static str>) -> Self {
        let invoker = GovernedInvoker::new(
            tools,
            Arc::new(
                workforce_policy::engine::PolicyEngine::from_yaml(
                    "rules:\n  - name: ask-writes\n    scope: global\n    tool: \"fake.write\"\n    action: ask\n  - name: ask-pay\n    scope: global\n    tool: \"fake.pay\"\n    action: ask\n  - name: allow-all\n    scope: global\n    tool: \"*\"\n    action: allow\n",
                )
                .unwrap(),
            ),
            Arc::new(|| ToolGates {
                agent_id: AgentId::new("atlas"),
                team_id: None,
                role: None,
                capability_gate: None,
                permission_gate: None,
                surface_allows: None,
                on_its_own: false,
                computer_gate: None,
                arguments: ArgumentValidation::Off,
                content_guard: None,
                board_sync: false,
            }),
            Arc::new(ToolAccessSnapshot::default),
            None,
        )
        .from_origin(act::ACTOR);
        Self {
            invoker,
            router: Arc::new(Asking {
                approver,
                ..Asking::default()
            }),
        }
    }
}

#[async_trait]
impl act::Actor for Clicking {
    async fn run(
        &self,
        agent: &str,
        person: &str,
        call: &Call,
        go_ahead: bool,
    ) -> Result<act::Ran, String> {
        if agent != "atlas" {
            return Err(refresh::gone(agent));
        }
        let router: &dyn workforce_agent::runner::ApprovalRouter = self.router.as_ref();
        let clicked = self.invoker.run_clicked(
            crate::monitor::ToolCall {
                owner: Some(person),
                actor: act::ACTOR,
                tool: &call.tool,
                input: call.args.clone(),
            },
            go_ahead,
            Some(router),
        );
        match act::in_their_dm(person, clicked).await {
            Ok(crate::monitor::Clicked::Ran(answer)) => Ok(act::Ran::Done(answer)),
            Ok(crate::monitor::Clicked::Asked { .. }) => Ok(act::Ran::Asked),
            Err(e) => Err(e.message().to_string()),
        }
    }
}

fn explain_app(feed: Uuid) -> Value {
    json!({
        "name": "Explain lines",
        "title": "Lines to explain",
        "parts": [{ "feed": feed, "view": { "kind": "table", "columns": ["day", "n"] } }],
        "actions": [
            {
                "name": "explain", "label": "Explain picked lines", "tool": "fake.write", "for": "picked",
                "args": { "day": "{row.day}", "n": "{row.n}", "note": "n is {row.n}" },
                "undo": { "tool": "fake.unwrite", "args": { "day": "{row.day}", "was": "{result.explained}" } }
            },
            { "name": "nudge", "label": "Nudge", "tool": "fake.unwrite" }
        ]
    })
}

fn two_lines() -> Vec<serde_json::Map<String, Value>> {
    vec![
        a_row(json!({ "day": "2026-12-21", "n": 4 })),
        a_row(json!({ "day": "2026-12-22", "n": 7 })),
    ]
}

fn a_click_on(version: i32, action: &str, rows: Vec<serde_json::Map<String, Value>>) -> act::Click {
    act::Click {
        version,
        action: action.into(),
        rows,
        form: serde_json::Map::new(),
    }
}

/// The calls a fake write was made with.
fn written(fx: &Fixture) -> Vec<Value> {
    fx.asked
        .lock()
        .unwrap()
        .iter()
        .filter(|input| input.get("note").is_some() || input.get("was").is_some())
        .cloned()
        .collect()
}

#[tokio::test]
async fn an_agent_saves_an_app_whose_actions_it_may_run() {
    let fx = fixture();
    let lines = fx.call(ANN, "library.define_feed", daily()).await;
    let feed: Uuid = serde_json::from_value(lines.output["item"]["id"].clone()).unwrap();
    let made = fx.call(ANN, "library.save_app", explain_app(feed)).await;
    assert!(made.success, "{:?}", made.error);
    let said = made.output["said"].as_str().unwrap();
    assert!(
        said.contains("\u{201c}Nudge\u{201d} can\u{2019}t be undone"),
        "{said}"
    );
    assert!(said.contains("Needs you"), "{said}");

    let with = |tool: &str, arg: &str| {
        let mut app = explain_app(feed);
        app["name"] = json!(format!("App {tool} {arg}"));
        app["actions"][0]["tool"] = json!(tool);
        app["actions"][0]["args"] = json!({ "x": arg });
        app
    };
    for (app, says) in [
        (with("library.delete", "1"), "can't run library.delete"),
        (with("nope.missing", "1"), "no tool called nope.missing"),
        (with("vault.get", "1"), "out of reach of a click"),
        (
            with("fake.write", "{row.amount}"),
            "binds the column 'amount'",
        ),
    ] {
        let error = fx.call(ANN, "library.save_app", app).await.error.unwrap();
        assert!(error.contains(says), "{error}");
    }

    let items = ops::list(fx.store.as_ref(), ANN, &Filter::default())
        .await
        .unwrap();
    let app = items
        .iter()
        .find(|i| i.entry.kind == Kind::App)
        .unwrap()
        .json(false);
    assert_eq!(app["wired"][0]["id"], json!(feed));
    assert_eq!(
        app["wired"][1],
        json!({ "kind": "action", "name": "explain", "label": "Explain picked lines", "tool": "fake.write", "for": "picked", "undo": "fake.unwrite" })
    );
    assert_eq!(app["wired"][2]["undo"], Value::Null);
}

#[tokio::test]
async fn a_click_on_a_published_app_is_the_go_ahead_and_can_be_undone() {
    let fx = fixture();
    let store = fx.store.as_ref();
    let lines = fx.call(ANN, "library.define_feed", daily()).await;
    let feed: Uuid = serde_json::from_value(lines.output["item"]["id"].clone()).unwrap();
    let made = fx.call(ANN, "library.save_app", explain_app(feed)).await;
    let id: Uuid = serde_json::from_value(made.output["item"]["id"].clone()).unwrap();
    ops::publish(store, ANN, id, None, false).await.unwrap();
    let actor = Clicking::over(fx.parts.runner.tools("atlas").unwrap());
    let later = Utc::now() + TimeDelta::hours(1);
    store
        .settle(
            feed,
            1,
            &Settled::Fetched {
                frame: a_frame(1),
                sealed_scopes: Vec::new(),
                fetched_at: Utc::now(),
                next_at: later,
            },
        )
        .await
        .unwrap();

    let missing = act::act(
        store,
        &actor,
        BOB,
        id,
        &a_click_on(1, "explain", two_lines()),
    )
    .await
    .unwrap_err();
    assert!(matches!(missing, ops::Refusal::Missing(_)));
    let wrong = act::act(store, &actor, ANN, id, &a_click_on(1, "nope", two_lines()))
        .await
        .unwrap_err();
    assert!(String::from(wrong).contains("no action called"));

    let done = act::act(
        store,
        &actor,
        ANN,
        id,
        &a_click_on(1, "explain", two_lines()),
    )
    .await
    .unwrap();
    assert_eq!(
        (done["done"].clone(), done["asked"].clone()),
        (json!(2), json!(0))
    );
    assert!(
        done["said"].as_str().unwrap().contains("is done for all 2"),
        "{done}"
    );
    assert_eq!(
        written(&fx),
        vec![
            json!({ "day": "2026-12-21", "n": 4, "note": "n is 4" }),
            json!({ "day": "2026-12-22", "n": 7, "note": "n is 7" })
        ]
    );
    assert!(
        actor.router.asked.lock().unwrap().is_empty(),
        "nobody was asked"
    );
    assert!(
        store.snapshots(&[feed]).await.unwrap()[0].next_at < later,
        "the app's feed is fetched again"
    );

    let click: Uuid = serde_json::from_value(done["undo"].clone()).unwrap();
    let undone = act::undo(store, &actor, ANN, click).await.unwrap();
    assert!(
        undone["said"]
            .as_str()
            .unwrap()
            .contains("undone for all 2"),
        "{undone}"
    );
    assert_eq!(
        written(&fx)[2..],
        [
            json!({ "day": "2026-12-21", "was": true }),
            json!({ "day": "2026-12-22", "was": true })
        ]
    );
    let again = act::undo(store, &actor, ANN, click).await.unwrap_err();
    assert!(String::from(again).contains("nothing to undo"));

    let nudged = act::act(store, &actor, ANN, id, &a_click_on(1, "nudge", Vec::new()))
        .await
        .unwrap();
    assert_eq!(
        (nudged["done"].clone(), nudged["undo"].clone()),
        (json!(1), Value::Null)
    );
}

#[tokio::test]
async fn a_click_on_a_draft_or_a_changed_version_waits_in_needs_you() {
    let fx = fixture();
    let store = fx.store.as_ref();
    let lines = fx.call(ANN, "library.define_feed", daily()).await;
    let feed: Uuid = serde_json::from_value(lines.output["item"]["id"].clone()).unwrap();
    let made = fx.call(ANN, "library.save_app", explain_app(feed)).await;
    let id: Uuid = serde_json::from_value(made.output["item"]["id"].clone()).unwrap();
    let actor = Clicking::over(fx.parts.runner.tools("atlas").unwrap());

    let drafted = act::act(
        store,
        &actor,
        ANN,
        id,
        &a_click_on(1, "explain", two_lines()),
    )
    .await
    .unwrap();
    assert_eq!(
        (drafted["done"].clone(), drafted["asked"].clone()),
        (json!(0), json!(2))
    );
    assert_eq!(drafted["undo"], Value::Null);
    assert!(drafted["said"].as_str().unwrap().contains("Needs you"));
    assert!(written(&fx).is_empty(), "nothing ran before its go-ahead");
    let asked = actor.router.asked.lock().unwrap().clone();
    assert_eq!(asked.len(), 2);
    assert!(asked.iter().all(|core| core.requester_user_id == ANN
        && core.session_key == workforce_common::channels::desk::DESK_CHANNEL
        && core.tool_name == "fake.write"));
    assert_eq!(asked[0].tool_input["note"], "n is 4");

    ops::publish(store, ANN, id, None, false).await.unwrap();
    let mut next = explain_app(feed);
    next["id"] = json!(id);
    fx.call(ANN, "library.save_app", next).await;
    let stale = act::act(
        store,
        &actor,
        ANN,
        id,
        &a_click_on(2, "explain", two_lines()[..1].to_vec()),
    )
    .await
    .unwrap();
    assert_eq!(
        stale["asked"],
        json!(1),
        "the version shown isn't the one published"
    );
    let published = act::act(
        store,
        &actor,
        ANN,
        id,
        &a_click_on(1, "explain", two_lines()[..1].to_vec()),
    )
    .await
    .unwrap();
    assert_eq!(published["done"], json!(1));
}

#[tokio::test]
async fn a_click_never_stands_in_for_an_approver_the_hub_names() {
    let fx = fixture();
    let store = fx.store.as_ref();
    let lines = fx.call(ANN, "library.define_feed", daily()).await;
    let feed: Uuid = serde_json::from_value(lines.output["item"]["id"].clone()).unwrap();
    let made = fx.call(ANN, "library.save_app", explain_app(feed)).await;
    let id: Uuid = serde_json::from_value(made.output["item"]["id"].clone()).unwrap();
    ops::publish(store, ANN, id, None, false).await.unwrap();
    let actor = Clicking::asking(fx.parts.runner.tools("atlas").unwrap(), Some(BOB));

    let clicked = act::act(
        store,
        &actor,
        ANN,
        id,
        &a_click_on(1, "explain", two_lines()[..1].to_vec()),
    )
    .await
    .unwrap();
    assert_eq!(
        (clicked["done"].clone(), clicked["asked"].clone()),
        (json!(0), json!(1))
    );
    assert!(written(&fx).is_empty(), "nothing ran before BOB's go-ahead");
    let asked = actor.router.asked.lock().unwrap().clone();
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].approver_user_ids, vec![BOB.to_string()]);
}

#[tokio::test]
async fn a_click_is_never_the_go_ahead_for_moving_money() {
    let fx = fixture();
    let store = fx.store.as_ref();
    let lines = fx.call(ANN, "library.define_feed", daily()).await;
    let feed: Uuid = serde_json::from_value(lines.output["item"]["id"].clone()).unwrap();
    let mut paying = explain_app(feed);
    paying["actions"][1] =
        json!({ "name": "pay", "label": "Pay", "tool": "fake.pay", "args": { "note": "pay" } });
    let made = fx.call(ANN, "library.save_app", paying).await;
    assert!(made.success, "{:?}", made.error);
    let id: Uuid = serde_json::from_value(made.output["item"]["id"].clone()).unwrap();
    ops::publish(store, ANN, id, None, false).await.unwrap();
    let actor = Clicking::over(fx.parts.runner.tools("atlas").unwrap());

    let paid = act::act(store, &actor, ANN, id, &a_click_on(1, "pay", Vec::new()))
        .await
        .unwrap();
    assert_eq!(
        (paid["done"].clone(), paid["asked"].clone()),
        (json!(0), json!(1))
    );
    assert!(written(&fx).is_empty(), "no money moved on a click alone");
    assert_eq!(actor.router.asked.lock().unwrap()[0].tool_name, "fake.pay");
}

#[tokio::test]
async fn someone_an_app_is_shared_with_clicks_only_the_version_they_are_shown() {
    let fx = fixture();
    let store = fx.store.as_ref();
    let mut shared_feed = daily();
    shared_feed["shared"] = json!(true);
    let lines = fx.call(ANN, "library.define_feed", shared_feed).await;
    let feed: Uuid = serde_json::from_value(lines.output["item"]["id"].clone()).unwrap();
    let mut shared_app = explain_app(feed);
    shared_app["shared"] = json!(true);
    let made = fx.call(ANN, "library.save_app", shared_app.clone()).await;
    assert!(made.success, "{:?}", made.error);
    let id: Uuid = serde_json::from_value(made.output["item"]["id"].clone()).unwrap();
    ops::publish(store, ANN, id, None, false).await.unwrap();
    shared_app["id"] = json!(id);
    fx.call(ANN, "library.save_app", shared_app).await;
    let actor = Clicking::over(fx.parts.runner.tools("atlas").unwrap());

    let draft = act::act(
        store,
        &actor,
        BOB,
        id,
        &a_click_on(2, "explain", two_lines()[..1].to_vec()),
    )
    .await
    .unwrap_err();
    assert!(String::from(draft).contains("open it again"));
    assert!(actor.router.asked.lock().unwrap().is_empty());
    assert!(written(&fx).is_empty());
}

fn a_widget_over(owner: &str, name: &str, feeds: &[Uuid]) -> Draft {
    let parts: Vec<Value> = feeds
        .iter()
        .map(|feed| json!({ "feed": feed, "view": { "kind": "text", "text": "n" } }))
        .collect();
    Draft {
        kind: Kind::Widget,
        ..draft(owner, name, json!({ "parts": parts }))
    }
}

fn quarters(name: &str) -> Plan {
    dashboard::blank(name, dashboard::preset("quarters").unwrap())
}

fn here(area: &str, item: Uuid) -> Placement {
    Placement {
        area: area.into(),
        hub: HERE.into(),
        item,
        follow: Follow::Published,
    }
}

fn area_ids(plan: &Plan) -> Vec<String> {
    plan.areas.iter().map(|a| a.id.clone()).collect()
}

/// What every backend does alike with dashboards.
async fn dashboard_contract(store: &dyn LibraryStore) {
    let lease = TimeDelta::minutes(2);
    let feed = saved(store, &draft(ANN, "Counts", spec("fake.read")), 0).await;
    let ticks = saved(
        store,
        &draft(
            ANN,
            "Ticks",
            json!({ "source": { "tool": "fake.read" }, "refresh": { "mode": "live", "every_secs": 15 } }),
        ),
        0,
    )
    .await;
    let base = saved(store, &draft(ANN, "Base", spec("fake.read")), 0).await;
    let shaped = saved(
        store,
        &draft(
            ANN,
            "Shaped",
            json!({ "source": { "tool": "fake.read", "inputs": { "base": base.id } },
                    "refresh": { "mode": "live", "every_secs": 15 } }),
        ),
        0,
    )
    .await;
    let chart = saved(
        store,
        &a_widget_over(ANN, "Chart", &[feed.id, ticks.id, shaped.id]),
        0,
    )
    .await;
    let private = saved(store, &draft(BOB, "Private", spec("fake.read")), 0).await;
    let theirs = saved(store, &a_widget_over(BOB, "Their chart", &[private.id]), 0).await;
    assert!(store.take_due(at(1), lease, 8).await.unwrap().is_empty());

    let plan = quarters("Money");
    let ids = area_ids(&plan);
    let plan = plan
        .placing(here(&ids[0], chart.id))
        .placing(here(&ids[1], theirs.id));
    let made = store
        .save_dashboard(ANN, None, &plan, at(1))
        .await
        .unwrap()
        .unwrap();
    assert_eq!((made.revision, made.placements.len()), (1, 2));
    let mut due: Vec<Uuid> = store
        .take_due(at(2), lease, 8)
        .await
        .unwrap()
        .into_iter()
        .map(|d| d.entry.id)
        .collect();
    due.sort();
    let mut scheduled = vec![feed.id, base.id];
    scheduled.sort();
    assert_eq!(
        due, scheduled,
        "a scheduled feed a dashboard shows is refreshed, and what it reads through; a live one \
         and another person's unshared one are not"
    );

    assert_eq!(
        store
            .save_dashboard(ANN, None, &quarters("money"), at(2))
            .await
            .unwrap(),
        Err(Clash::NameTaken("money".into()))
    );
    let bobs = store
        .save_dashboard(BOB, None, &quarters("Alpha"), at(2))
        .await
        .unwrap()
        .unwrap();
    let renamed = Plan {
        name: "Money and work".into(),
        ..made.plan()
    };
    let second = store
        .save_dashboard(ANN, Some((made.id, 1)), &renamed, at(3))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (
            second.revision,
            second.name.as_str(),
            second.created_at,
            second.updated_at
        ),
        (2, "Money and work", at(1), at(3))
    );
    match store
        .save_dashboard(ANN, Some((made.id, 1)), &made.plan(), at(4))
        .await
        .unwrap()
    {
        Err(Clash::Stale(now)) => assert_eq!(*now, second),
        other => panic!("a stale save is refused with the dashboard as it is: {other:?}"),
    }
    assert_eq!(
        store
            .save_dashboard(BOB, Some((made.id, 2)), &made.plan(), at(4))
            .await
            .unwrap(),
        Err(Clash::Missing)
    );
    assert_eq!(
        store.dashboard(ANN, made.id).await.unwrap(),
        Some(second.clone())
    );
    assert!(store.dashboard(BOB, made.id).await.unwrap().is_none());

    let elsewhere = Uuid::new_v4();
    let pinned = second.plan().placing(Placement {
        area: ids[2].clone(),
        hub: "team-hub".into(),
        item: elsewhere,
        follow: Follow::Version(3),
    });
    let third = store
        .save_dashboard(ANN, Some((made.id, 2)), &pinned, at(5))
        .await
        .unwrap()
        .unwrap();
    let kept = third
        .placements
        .iter()
        .find(|p| p.item == elsewhere)
        .unwrap();
    assert_eq!(
        (kept.hub.as_str(), kept.follow),
        ("team-hub", Follow::Version(3))
    );
    assert_eq!(third.areas, made.areas);
    assert_eq!(
        store.placing(&[chart.id, elsewhere]).await.unwrap(),
        vec![Placed {
            item: chart.id,
            dashboard: made.id,
            owner: ANN.into(),
            name: "Money and work".into(),
        }]
    );

    let alpha = store
        .save_dashboard(ANN, None, &quarters("Alpha"), at(6))
        .await
        .unwrap()
        .unwrap();
    let names = |owner: &'static str| async move {
        store
            .dashboards(owner)
            .await
            .unwrap()
            .into_iter()
            .map(|d| d.name)
            .collect::<Vec<_>>()
    };
    assert_eq!(names(ANN).await, ["Alpha", "Money and work"]);
    let before = store.held(ANN).await.unwrap();
    store.reassign(BOB, ANN).await.unwrap();
    assert_eq!(names(ANN).await, ["Alpha", "Alpha (2)", "Money and work"]);
    assert!(names(BOB).await.is_empty());
    assert!(store.held(ANN).await.unwrap() > before);
    assert_eq!(
        store.dashboard(ANN, bobs.id).await.unwrap().unwrap().owner,
        ANN
    );

    assert!(store.delete_dashboard(ANN, alpha.id).await.unwrap());
    assert!(!store.delete_dashboard(ANN, alpha.id).await.unwrap());
    store.forget(ANN).await.unwrap();
    assert!(names(ANN).await.is_empty());
    assert_eq!(store.held(ANN).await.unwrap(), 0);
}

#[tokio::test]
async fn the_memory_library_keeps_the_dashboard_contract() {
    dashboard_contract(&MemoryLibrary::default()).await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn the_postgres_library_keeps_the_dashboard_contract() {
    workforce_postgres::test_support::with_test_pool(
        super::postgres::PostgresLibrary::build_pool,
        |pool| async move {
            dashboard_contract(
                &super::postgres::PostgresLibrary::with_pool(pool)
                    .await
                    .unwrap(),
            )
            .await;
        },
    )
    .await;
}

#[test]
fn every_dashboard_layout_covers_its_grid() {
    for preset in &dashboard::PRESETS {
        assert!(
            dashboard::tiles(&dashboard::blank("x", preset).areas),
            "{}",
            preset.id
        );
    }
}

#[test]
fn a_dashboard_is_checked_before_it_is_kept() {
    let plan = quarters("  Money  ");
    let ids = area_ids(&plan);
    let item = Uuid::new_v4();
    let with_parked = Plan {
        areas: plan
            .areas
            .iter()
            .cloned()
            .chain([
                Area {
                    id: "kept".into(),
                    rect: None,
                },
                Area {
                    id: "gone".into(),
                    rect: None,
                },
            ])
            .collect(),
        ..plan.clone()
    }
    .placing(here("kept", item));
    let kept = with_parked.checked().unwrap();
    assert_eq!(kept.name, "Money");
    assert!(kept.areas.iter().any(|a| a.id == "kept"));
    assert!(!kept.areas.iter().any(|a| a.id == "gone"));

    let moved = |i: usize, rect: Rect| Plan {
        areas: plan
            .areas
            .iter()
            .enumerate()
            .map(|(n, a)| match n == i {
                true => Area {
                    id: a.id.clone(),
                    rect: Some(rect),
                },
                false => a.clone(),
            })
            .collect(),
        ..plan.clone()
    };
    let refused = |p: Plan| p.checked().unwrap_err();
    assert!(refused(Plan {
        areas: plan.areas[..3].to_vec(),
        ..plan.clone()
    })
    .contains("no gaps"));
    assert!(refused(moved(0, Rect::new(0, 0, 7, 6))).contains("no overlaps"));
    assert!(refused(moved(0, Rect::new(6, 6, 7, 6))).contains("exactly"));
    assert!(refused(Plan {
        areas: plan
            .areas
            .iter()
            .map(|a| Area {
                id: ids[0].clone(),
                rect: a.rect,
            })
            .collect(),
        ..plan.clone()
    })
    .contains("same id"));
    assert!(refused(plan.clone().placing(here("nowhere", item))).contains("no area \"nowhere\""));
    assert!(refused(Plan {
        placements: vec![here(&ids[0], item), here(&ids[0], Uuid::new_v4())],
        ..plan.clone()
    })
    .contains("same one"));
    assert!(refused(plan.clone().placing(Placement {
        hub: "Not A Hub".into(),
        ..here(&ids[0], item)
    }))
    .contains("can't name a hub"));
    assert!(refused(Plan {
        theme: "Night mode!".into(),
        ..plan.clone()
    })
    .contains("A theme is"));
    assert!(refused(Plan {
        name: " ".into(),
        ..plan.clone()
    })
    .contains("name"));
}

#[test]
fn a_new_layout_keeps_what_the_areas_show_and_parks_what_does_not_fit() {
    let plan = quarters("x");
    let ids = area_ids(&plan);
    let (one, two) = (Uuid::new_v4(), Uuid::new_v4());
    let plan = plan.placing(here(&ids[1], one)).placing(here(&ids[3], two));
    let halves = plan
        .clone()
        .laid_out_as(dashboard::preset("halves").unwrap());
    assert_eq!(
        halves.areas,
        vec![
            Area {
                id: ids[1].clone(),
                rect: Some(Rect::new(0, 0, 6, 12)),
            },
            Area {
                id: ids[3].clone(),
                rect: Some(Rect::new(6, 0, 6, 12)),
            },
        ]
    );
    let single = halves.laid_out_as(dashboard::preset("one").unwrap());
    assert_eq!(
        single.areas,
        vec![
            Area {
                id: ids[1].clone(),
                rect: Some(Rect::new(0, 0, 12, 12)),
            },
            Area {
                id: ids[3].clone(),
                rect: None,
            },
        ]
    );
    assert_eq!(single.placements.len(), 2);
    let back = single
        .clone()
        .checked()
        .unwrap()
        .laid_out_as(dashboard::preset("strip").unwrap());
    assert_eq!(back.areas.len(), 4);
    assert_eq!(back.areas[1].id, ids[3]);
    assert!(back.areas.iter().all(|a| a.rect.is_some()));
    assert!(back.checked().is_ok());
}

#[test]
fn an_item_goes_in_the_first_empty_area_else_beside_the_largest() {
    let plan = quarters("x");
    let ids = area_ids(&plan);
    let (same, first) = plan.free_area().unwrap();
    assert_eq!((same.areas.len(), first), (4, ids[0].clone()));
    let full = ids
        .iter()
        .fold(plan.clone(), |p, id| p.placing(here(id, Uuid::new_v4())));
    let (split, new) = full.free_area().unwrap();
    assert_eq!(split.areas.len(), 5);
    let rect = |p: &Plan, id: &str| p.areas.iter().find(|a| a.id == id).unwrap().rect;
    assert_eq!(rect(&split, &ids[0]), Some(Rect::new(0, 0, 3, 6)));
    assert_eq!(rect(&split, &new), Some(Rect::new(3, 0, 3, 6)));
    assert!(split.clone().checked().is_ok());

    let (below, low) = plan.split(&ids[0], Side::Top).unwrap();
    assert_eq!(rect(&below, &low), Some(Rect::new(0, 0, 6, 3)));
    assert_eq!(rect(&below, &ids[0]), Some(Rect::new(0, 3, 6, 3)));
    const THIN: dashboard::Preset = dashboard::Preset {
        id: "thin",
        name: "Thin",
        rects: &[Rect::new(0, 0, 1, 12), Rect::new(1, 0, 11, 12)],
    };
    let thin = dashboard::blank("thin", &THIN);
    assert!(thin.split(&thin.areas[0].id, Side::Left).is_none());
    assert!(plan.split("nowhere", Side::Left).is_none());
}

#[test]
fn a_placement_follows_the_published_version_or_one_version() {
    let item = Uuid::new_v4();
    let read = |follow: Value| {
        serde_json::from_value::<Placement>(
            json!({ "area": "a", "hub": "local", "item": item, "follow": follow }),
        )
    };
    assert_eq!(read(json!(3)).unwrap().follow, Follow::Version(3));
    assert_eq!(read(json!("4")).unwrap().follow, Follow::Version(4));
    assert_eq!(read(json!("published")).unwrap().follow, Follow::Published);
    assert!(read(json!(0)).is_err());
    assert!(read(json!("latest")).is_err());
    let defaulted: Placement =
        serde_json::from_value(json!({ "area": "a", "hub": "local", "item": item })).unwrap();
    assert_eq!(defaulted.follow, Follow::Published);
    assert_eq!(json!(Follow::Version(3)), json!("3"));
    assert_eq!(json!(Follow::Published), json!("published"));
}

async fn dash(fx: &Fixture, person: &str, name: &str, input: Value) -> ToolResult {
    let tool = DashboardTool::all(Some(Arc::clone(&fx.parts.store)))
        .into_iter()
        .find(|t| t.name() == name)
        .unwrap();
    CURRENT_USER_ID
        .scope(person.into(), tool.execute(input))
        .await
        .unwrap()
}

fn said(result: &ToolResult) -> String {
    result.output["said"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

#[tokio::test]
async fn an_agent_lays_out_a_dashboard_and_places_widgets_on_it() {
    let fx = fixture();
    let store = fx.store.as_ref();
    let base = saved(store, &draft(ANN, "Base", counted()), 0).await;
    let chart = saved(store, &a_widget_over(ANN, "Chart", &[base.id]), 0).await;
    let stat = saved(store, &a_widget_over(ANN, "Stat", &[base.id]), 0).await;

    let a_feed = dash(&fx, ANN, "dashboard.place", json!({ "item": base.id })).await;
    assert!(a_feed.error.unwrap().contains("is a feed"));
    let no_version = dash(
        &fx,
        ANN,
        "dashboard.place",
        json!({ "item": chart.id, "version": 0 }),
    )
    .await;
    assert!(no_version.error.unwrap().contains("no version 0"));
    let off_nothing = dash(&fx, ANN, "dashboard.remove", json!({ "item": chart.id })).await;
    assert!(off_nothing.error.unwrap().contains("no dashboards yet"));
    let in_no_area = dash(
        &fx,
        ANN,
        "dashboard.place",
        json!({ "item": chart.id, "area": "a-1" }),
    )
    .await;
    assert!(in_no_area.error.unwrap().contains("no dashboards yet"));
    assert!(store.dashboards(ANN).await.unwrap().is_empty());

    let first = dash(&fx, ANN, "dashboard.place", json!({ "item": chart.id })).await;
    assert!(first.success, "{:?}", first.error);
    assert_eq!(
        said(&first),
        "\"Chart\" is on the dashboard \"My dashboard\"."
    );
    let id = first.output["dashboard"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let corner = first.output["dashboard"]["shows"][0]["area"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(first.output["dashboard"]["shows"][0]["name"], "Chart");
    let again = dash(&fx, ANN, "dashboard.place", json!({ "item": chart.id })).await;
    assert_eq!(
        said(&again),
        "\"Chart\" is on the dashboard \"My dashboard\" already."
    );
    assert_eq!(
        again.output["dashboard"]["revision"],
        first.output["dashboard"]["revision"]
    );

    let second = dash(
        &fx,
        ANN,
        "dashboard.place",
        json!({ "item": stat.id, "dashboard": id }),
    )
    .await;
    let shows = second.output["dashboard"]["shows"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(shows.len(), 2);
    assert_ne!(shows[0]["area"], shows[1]["area"]);

    let beside = dash(
        &fx,
        ANN,
        "dashboard.place",
        json!({ "item": stat.id, "area": corner, "side": "right" }),
    )
    .await;
    assert!(beside.success, "{:?}", beside.error);
    assert_eq!(
        beside.output["dashboard"]["areas"]
            .as_array()
            .unwrap()
            .len(),
        5
    );
    assert_eq!(
        beside.output["dashboard"]["shows"]
            .as_array()
            .unwrap()
            .len(),
        2,
        "an item is shown once on a dashboard"
    );

    let narrowed = dash(
        &fx,
        ANN,
        "dashboard.save",
        json!({ "id": id, "layout": "one", "theme": "harbour" }),
    )
    .await;
    assert!(said(&narrowed).contains("1 of what it showed didn't fit"));
    assert_eq!(narrowed.output["dashboard"]["theme"], "harbour");
    let unknown = dash(
        &fx,
        ANN,
        "dashboard.save",
        json!({ "id": id, "layout": "grid" }),
    )
    .await;
    assert!(unknown.error.unwrap().contains("one, halves"));

    let off = dash(
        &fx,
        ANN,
        "dashboard.remove",
        json!({ "dashboard": id, "item": chart.id }),
    )
    .await;
    assert!(off.success, "{:?}", off.error);
    assert!(off.output["dashboard"]["shows"]
        .as_array()
        .unwrap()
        .iter()
        .all(|s| s["item"] != json!(chart.id)));

    let not_theirs = dash(
        &fx,
        BOB,
        "dashboard.remove",
        json!({ "dashboard": id, "item": stat.id }),
    )
    .await;
    assert_eq!(not_theirs.error.unwrap(), dashboard::MISSING);
    let unshared = dash(&fx, BOB, "dashboard.place", json!({ "item": stat.id })).await;
    assert!(unshared.error.unwrap().contains("no such item"));
    let listed = dash(&fx, BOB, "dashboard.list", json!({})).await;
    assert_eq!(listed.output["dashboards"], json!([]));

    let badly = dash(
        &fx,
        ANN,
        "dashboard.save",
        json!({ "name": "Second", "theme": "Not A Theme" }),
    )
    .await;
    assert!(badly.error.unwrap().contains("A theme is"));
    assert_eq!(store.dashboards(ANN).await.unwrap().len(), 1);
    let another = dash(
        &fx,
        ANN,
        "dashboard.save",
        json!({ "name": "Second", "theme": "harbour" }),
    )
    .await;
    assert!(another.success, "{:?}", another.error);
    assert_eq!(another.output["dashboard"]["theme"], "harbour");
    assert_eq!(another.output["dashboard"]["revision"], 1);
    let which = dash(&fx, ANN, "dashboard.place", json!({ "item": chart.id })).await;
    assert!(which.error.unwrap().contains("several dashboards"));
    let listed = dash(&fx, ANN, "dashboard.list", json!({})).await;
    assert_eq!(listed.output["dashboards"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn a_dashboard_saved_over_a_newer_one_gets_the_newer_one_back() {
    let fx = fixture();
    let store = fx.store.as_ref();
    let made = ops::new_dashboard(store, ANN, "Money", dashboard::preset("halves").unwrap())
        .await
        .unwrap();
    let renamed = ops::save_dashboard(
        store,
        ANN,
        Some((made.id, made.revision)),
        Plan {
            name: "Money and work".into(),
            ..made.plan()
        },
    )
    .await
    .unwrap();
    let ops::Kept::Saved(now) = renamed else {
        panic!("a save at the current revision is kept")
    };
    let stale = ops::save_dashboard(store, ANN, Some((made.id, made.revision)), made.plan())
        .await
        .unwrap();
    assert_eq!(stale, ops::Kept::Stale(now.clone()));
    assert_eq!(stale.json()["said"], dashboard::STALE);
    assert_eq!(stale.json()["stale"], true);
    let changed = ops::change_dashboard(store, ANN, made.id, |plan| {
        Ok(Plan {
            theme: "night".into(),
            ..plan
        })
    })
    .await
    .unwrap();
    assert_eq!(
        (
            changed.revision,
            changed.name.as_str(),
            changed.theme.as_str()
        ),
        (now.revision + 1, "Money and work", "night")
    );
    assert!(matches!(
        ops::save_dashboard(store, BOB, Some((made.id, 3)), made.plan()).await,
        Err(ops::Refusal::Missing(_))
    ));
    let bad = ops::save_dashboard(
        store,
        ANN,
        Some((made.id, changed.revision)),
        made.plan().placing(here(&made.areas[0].id, Uuid::new_v4())),
    )
    .await;
    assert!(matches!(bad, Err(ops::Refusal::Missing(_))));
}

#[tokio::test]
async fn a_shown_item_says_where_and_is_deleted_only_when_asked_anyway() {
    let fx = fixture();
    let store = fx.store.as_ref();
    let base = saved(store, &draft(ANN, "Base", counted()), 0).await;
    let chart = saved(store, &a_widget_over(ANN, "Chart", &[base.id]), 0).await;
    let placed = dash(&fx, ANN, "dashboard.place", json!({ "item": chart.id })).await;
    let board = placed.output["dashboard"]["id"].clone();

    let items = ops::list(store, ANN, &Filter::default()).await.unwrap();
    let used = items
        .iter()
        .find(|i| i.entry.id == chart.id)
        .unwrap()
        .json(false)["used_by"]
        .clone();
    assert_eq!(
        used,
        json!([{ "id": board, "kind": "dashboard", "name": "My dashboard" }])
    );

    let theirs = fx
        .call(BOB, "library.delete", json!({ "id": chart.id }))
        .await;
    let why = theirs.error.unwrap();
    assert!(why.contains("no such item of yours"), "{why}");
    let refused = fx
        .call(ANN, "library.delete", json!({ "id": chart.id }))
        .await;
    let why = refused.error.unwrap();
    assert!(why.contains("your dashboards \"My dashboard\""), "{why}");
    assert!(store.entry(chart.id).await.unwrap().is_some());
    let forced = fx
        .call(
            ANN,
            "library.delete",
            json!({ "id": chart.id, "force": true }),
        )
        .await;
    assert!(forced.success, "{:?}", forced.error);
    assert!(store.entry(chart.id).await.unwrap().is_none());
    assert_eq!(store.dashboards(ANN).await.unwrap()[0].placements.len(), 1);
}

#[tokio::test]
async fn a_version_is_placed_by_its_owner_and_the_live_one_by_others() {
    let fx = fixture();
    let store = fx.store.as_ref();
    let base = saved(store, &draft(ANN, "Base", counted()), 0).await;
    let widget = Draft {
        shared: true,
        ..a_widget_over(ANN, "Chart", &[base.id])
    };
    let first = saved(store, &widget, 0).await;
    saved(
        store,
        &Draft {
            id: Some(first.id),
            ..widget.clone()
        },
        1,
    )
    .await;
    store.publish(ANN, first.id, Some(1), at(2)).await.unwrap();
    let pinned = |v: i32| Placement {
        follow: Follow::Version(v),
        ..here("a", first.id)
    };
    assert!(ops::placeable(store, ANN, &pinned(2)).await.is_ok());
    assert!(
        String::from(ops::placeable(store, ANN, &pinned(3)).await.unwrap_err())
            .contains("no version 3")
    );
    assert!(ops::placeable(store, BOB, &pinned(1)).await.is_ok());
    assert!(
        String::from(ops::placeable(store, BOB, &pinned(2)).await.unwrap_err())
            .contains("its published version, 1")
    );
    let shown = ops::view(store, &builtin::Unread, BOB, first.id, Some(1))
        .await
        .unwrap();
    assert_eq!(shown["shown"]["version"], 1);
}

#[test]
fn the_dashboard_tools_change_nothing_on_this_computer() {
    for tool in DashboardTool::all(None) {
        assert_eq!(
            tool.effect(&json!({})),
            workforce_core::computer::Effect::None
        );
        assert_eq!(
            tool.reach(&json!({})) == Some(Reach::Reads),
            tool.name() == "dashboard.list",
            "{}",
            tool.name()
        );
    }
}

#[tokio::test]
async fn a_person_starts_with_the_overview_of_the_built_in_widgets() {
    let store = with_builtins();
    let started = ops::dashboards_from_overview(&store, ANN).await.unwrap();
    assert_eq!(started.len(), 1);
    let overview = &started[0];
    assert_eq!(overview.name, builtin::OVERVIEW);
    assert_eq!(overview.plan(), builtin::overview());
    assert_eq!(builtin::overview().checked().unwrap(), builtin::overview());
    assert_eq!(
        overview
            .placements
            .iter()
            .map(|p| (p.area.as_str(), p.hub.as_str(), p.item))
            .collect::<Vec<_>>(),
        [
            Stream::Sessions,
            Stream::Needs,
            Stream::Timeline,
            Stream::Activity,
            Stream::Plans,
            Stream::Pipelines
        ]
        .iter()
        .map(|s| (s.key(), HERE, s.widget()))
        .collect::<Vec<_>>()
    );
    assert!(dashboard::tiles(&overview.areas));
    for p in &overview.placements {
        ops::placeable(&store, BOB, p).await.unwrap();
    }

    let again = ops::dashboards_from_overview(&store, ANN).await.unwrap();
    assert_eq!(again, started);

    let money = ops::new_dashboard(&store, BOB, "Money", dashboard::preset("halves").unwrap())
        .await
        .unwrap();
    let theirs = ops::dashboards_from_overview(&store, BOB).await.unwrap();
    assert_eq!(theirs[0], money, "their own stays as it was");
    assert_eq!(theirs[1].plan(), builtin::overview());
    assert_eq!(
        ops::dashboards_from_overview(&store, BOB).await.unwrap(),
        theirs
    );

    let widget = ops::view(&store, &builtin::Unread, ANN, Stream::Plans.widget(), None)
        .await
        .unwrap();
    assert_eq!(
        widget["entry"]["used_by"],
        json!([{ "id": overview.id, "kind": "dashboard", "name": "Overview" }])
    );
    assert!(ops::delete(&store, ANN, Stream::Plans.widget(), true)
        .await
        .is_err());

    ops::delete_dashboard(&store, ANN, overview.id)
        .await
        .unwrap();
    assert!(
        ops::dashboards_from_overview(&store, ANN)
            .await
            .unwrap()
            .is_empty(),
        "an Overview removed never comes back"
    );
}

/// The Overview is given to someone once, whatever they had, and never
/// again; a dashboard of theirs by its name counts as it.
async fn start_contract(store: &dyn LibraryStore) {
    let plan = builtin::overview();
    let start = |owner: &'static str, minute| {
        let plan = plan.clone();
        async move {
            store
                .start_dashboards(owner, &plan, at(minute))
                .await
                .unwrap()
        }
    };
    let first = start(ANN, 1).await.expect("never had a dashboard");
    assert_eq!(first.name, plan.name);
    assert!(start(ANN, 2).await.is_none());
    assert!(store.delete_dashboard(ANN, first.id).await.unwrap());
    assert!(
        start(ANN, 3).await.is_none(),
        "removed, it never comes back"
    );

    let own = store
        .save_dashboard(
            BOB,
            None,
            &dashboard::blank("Money", dashboard::preset("halves").unwrap()),
            at(4),
        )
        .await
        .unwrap()
        .unwrap();
    assert!(start(BOB, 5).await.is_some(), "never given it");
    assert_eq!(store.dashboards(BOB).await.unwrap()[0], own);
    assert!(start(BOB, 5).await.is_none());

    let named = store
        .save_dashboard(
            CAT,
            None,
            &dashboard::blank("OVERVIEW", dashboard::preset("thirds").unwrap()),
            at(5),
        )
        .await
        .unwrap()
        .unwrap();
    assert!(start(CAT, 5).await.is_none(), "theirs is the Overview");
    assert_eq!(store.dashboards(CAT).await.unwrap(), vec![named.clone()]);
    assert!(store.delete_dashboard(CAT, named.id).await.unwrap());
    assert!(
        start(CAT, 5).await.is_none(),
        "theirs counted as given, it never comes back"
    );

    store.forget(ANN).await.unwrap();
    store.reassign(BOB, ANN).await.unwrap();
    assert!(
        start(ANN, 6).await.is_none(),
        "taken over with what they had"
    );
    store.forget(ANN).await.unwrap();
    assert!(start(ANN, 7).await.is_some(), "forgotten, they start again");
}

#[tokio::test]
async fn the_memory_library_starts_each_person_once() {
    start_contract(&MemoryLibrary::default()).await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn the_postgres_library_starts_each_person_once_on_every_replica() {
    workforce_postgres::test_support::with_test_pool(
        super::postgres::PostgresLibrary::build_pool,
        |pool| async move {
            let a = super::postgres::PostgresLibrary::with_pool(pool.clone())
                .await
                .unwrap();
            let b = super::postgres::PostgresLibrary::with_pool(pool)
                .await
                .unwrap();
            start_contract(&a).await;
            let plan = builtin::overview();
            let (one, two) = tokio::join!(
                a.start_dashboards(BOB, &plan, at(9)),
                b.start_dashboards(BOB, &plan, at(9))
            );
            assert_eq!(
                [one.unwrap(), two.unwrap()]
                    .iter()
                    .filter(|kept| kept.is_some())
                    .count(),
                1,
                "BOB's mark went with what they held, so one replica starts them"
            );
        },
    )
    .await;
}

/// `plan` with its placements in the order Postgres reads them back.
#[cfg(feature = "postgres")]
fn by_area(mut plan: Plan) -> Plan {
    plan.placements.sort_by(|a, b| a.area.cmp(&b.area));
    plan
}

/// Keeps `plan` as `owner`'s dashboard made at `minute`, as a hub from
/// before it knew who was given the Overview did.
#[cfg(feature = "postgres")]
async fn kept_before_given_was_known(
    pool: &workforce_postgres::PostgresPool,
    owner: &str,
    plan: &Plan,
    minute: u32,
) {
    let conn = pool.get().await.unwrap();
    let id = Uuid::new_v4();
    conn.execute(
        "INSERT INTO dashboards (id, owner, name, layout, theme, revision, created_at, updated_at) \
         VALUES ($1, $2, $3, $4, $5, 1, $6, $6)",
        &[
            &id,
            &owner,
            &plan.name,
            &serde_json::to_value(&plan.areas).unwrap(),
            &plan.theme,
            &at(minute),
        ],
    )
    .await
    .unwrap();
    for p in &plan.placements {
        conn.execute(
            "INSERT INTO placements (dashboard, area, hub, item, follow) VALUES ($1, $2, $3, $4, $5)",
            &[&id, &p.area, &p.hub, &p.item, &p.follow.to_string()],
        )
        .await
        .unwrap();
    }
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn the_postgres_library_gives_the_overview_once_to_whoever_had_dashboards_before_it() {
    const DAN: &str = "9c4f5d6e-7a8b-4c93-9d4e-5f6a7b8c9d0e";
    const EVE: &str = "0d5a6e7f-8b9c-4da4-8e5f-6a7b8c9d0e1f";
    const FAY: &str = "1e6b7f8a-9cad-4eb5-9f6a-7b8c9d0e1f2a";
    const GUS: &str = "2f7c8a9b-adbe-4fc6-8a7b-8c9d0e1f2a3b";
    workforce_postgres::test_support::with_test_pool(
        super::postgres::PostgresLibrary::build_pool,
        |pool| async move {
            super::postgres::PostgresLibrary::migrate(&pool, refinery::Target::Version(6))
                .await
                .unwrap();
            let money = || dashboard::blank("Money", dashboard::preset("halves").unwrap());
            let mut hand_made =
                dashboard::blank(builtin::OVERVIEW, dashboard::preset("thirds").unwrap());
            let streams = [Stream::Sessions, Stream::Needs, Stream::Plans];
            hand_made.areas = hand_made
                .areas
                .into_iter()
                .zip(streams)
                .map(|(area, stream)| Area {
                    id: stream.key().into(),
                    ..area
                })
                .collect();
            hand_made.placements = streams
                .iter()
                .map(|stream| Placement {
                    area: stream.key().into(),
                    hub: HERE.into(),
                    item: stream.widget(),
                    follow: Follow::Published,
                })
                .collect();
            let seeded = [
                (ANN, money(), 1),
                (
                    BOB,
                    dashboard::blank("Later", dashboard::preset("one").unwrap()),
                    3,
                ),
                (CAT, money(), 4),
                (CAT, hand_made, 5),
                (
                    DAN,
                    dashboard::blank("overview", dashboard::preset("halves").unwrap()),
                    6,
                ),
                (
                    EVE,
                    Plan {
                        name: "Mine".into(),
                        ..builtin::overview()
                    },
                    7,
                ),
                (
                    FAY,
                    dashboard::blank("Taken over", dashboard::preset("one").unwrap()),
                    8,
                ),
                (GUS, builtin::overview(), 10),
            ];
            for (owner, plan, minute) in seeded {
                kept_before_given_was_known(&pool, owner, &plan, minute).await;
            }
            for (owner, minute) in [
                (ANN, 1),
                (BOB, 2),
                (CAT, 4),
                (DAN, 6),
                (EVE, 7),
                (FAY, 9),
                (GUS, 10),
            ] {
                pool.get()
                    .await
                    .unwrap()
                    .execute(
                        "INSERT INTO dashboards_started (owner, at, overview) VALUES ($1, $2, $3)",
                        &[&owner, &at(minute), &builtin::EDITION],
                    )
                    .await
                    .unwrap();
            }
            let a = super::postgres::PostgresLibrary::with_pool(pool.clone())
                .await
                .unwrap();
            let b = super::postgres::PostgresLibrary::with_pool(pool)
                .await
                .unwrap();
            let mut before = BTreeMap::new();
            for owner in [ANN, BOB, CAT, DAN, EVE, FAY, GUS] {
                before.insert(owner, a.dashboards(owner).await.unwrap());
            }

            let (one, two) = tokio::join!(
                ops::dashboards_from_overview(&a, ANN),
                ops::dashboards_from_overview(&b, ANN)
            );
            let theirs = a.dashboards(ANN).await.unwrap();
            assert_eq!(theirs.len(), 2, "one replica gives it");
            assert_eq!(theirs[0], before[ANN][0], "their own stays as it was");
            assert_eq!(by_area(theirs[1].plan()), by_area(builtin::overview()));
            assert_eq!(
                [one.unwrap(), two.unwrap()],
                [theirs.clone(), theirs.clone()]
            );
            assert_eq!(
                ops::dashboards_from_overview(&b, ANN).await.unwrap(),
                theirs,
                "once"
            );
            assert!(a.delete_dashboard(ANN, theirs[1].id).await.unwrap());
            assert_eq!(
                ops::dashboards_from_overview(&a, ANN).await.unwrap(),
                before[ANN],
                "removed, it never comes back"
            );

            for owner in [BOB, CAT, DAN, EVE, FAY, GUS] {
                assert_eq!(
                    ops::dashboards_from_overview(&a, owner).await.unwrap(),
                    before[owner],
                    "{owner} was given it, or has one of their own, and it stays as it was"
                );
            }
            let next = builtin::EDITION + 1;
            let renewed = a
                .renew_dashboards(GUS, next, edition_themed, at(11))
                .await
                .unwrap()
                .expect("the Overview they were given is renewed");
            assert_eq!(renewed.id, before[GUS][0].id);
            for owner in [CAT, DAN] {
                assert!(a
                    .renew_dashboards(owner, next, edition_themed, at(11))
                    .await
                    .unwrap()
                    .is_none());
                assert_eq!(
                    a.dashboards(owner).await.unwrap(),
                    before[owner],
                    "{owner}'s own Overview is never renewed"
                );
            }
            for (owner, kept) in [(CAT, vec![before[CAT][0].clone()]), (DAN, Vec::new())] {
                let overview = before[owner]
                    .iter()
                    .find(|d| d.name.to_lowercase() == builtin::OVERVIEW.to_lowercase())
                    .unwrap();
                assert!(a.delete_dashboard(owner, overview.id).await.unwrap());
                assert_eq!(
                    ops::dashboards_from_overview(&b, owner).await.unwrap(),
                    kept,
                    "{owner}'s own Overview counted as given, so it never comes back"
                );
            }
        },
    )
    .await;
}

fn a_dashboard(plan: Plan) -> Dashboard {
    Dashboard {
        id: Uuid::new_v4(),
        owner: ANN.into(),
        name: plan.name,
        areas: plan.areas,
        placements: plan.placements,
        theme: plan.theme,
        revision: 3,
        created_at: at(0),
        updated_at: at(0),
    }
}

fn parked(plan: &Plan) -> Vec<(&str, Uuid)> {
    plan.areas
        .iter()
        .filter(|a| a.rect.is_none())
        .map(|a| {
            let item = plan.placements.iter().find(|p| p.area == a.id).unwrap();
            (a.id.as_str(), item.item)
        })
        .collect()
}

#[test]
fn an_overview_never_changed_is_laid_out_as_the_new_edition() {
    let first = builtin::overview_of(1);
    assert_eq!(builtin::overview_of(1).checked().unwrap(), first);
    let mut theirs = a_dashboard(Plan {
        theme: "dusk".into(),
        ..first
    });
    theirs.placements.reverse();
    let renewal = builtin::renewal(&[theirs.clone()], 1).unwrap();
    assert_eq!((renewal.id, renewal.revision), (theirs.id, 3));
    assert_eq!(
        renewal.plan,
        Plan {
            theme: "dusk".into(),
            ..builtin::overview()
        }
    );
    assert_eq!(
        builtin::renewal(&[a_dashboard(builtin::overview())], 1),
        None,
        "it already shows it all"
    );
    assert_eq!(
        builtin::renewal(&[a_dashboard(builtin::overview())], builtin::EDITION),
        None
    );
}

#[test]
fn an_overview_someone_changed_keeps_its_layout_and_has_the_new_widgets_kept_aside() {
    let mut changed = builtin::overview_of(1);
    changed.placements.retain(|p| p.area != "plans");
    let renewal = builtin::renewal(
        &[
            a_dashboard(dashboard::blank(
                "Money",
                dashboard::preset("halves").unwrap(),
            )),
            a_dashboard(Plan {
                name: "overview".into(),
                ..changed.clone()
            }),
        ],
        1,
    )
    .unwrap();
    assert_eq!(
        parked(&renewal.plan),
        [
            ("timeline", Stream::Timeline.widget()),
            ("activity", Stream::Activity.widget())
        ]
    );
    assert_eq!(renewal.plan.name, "overview");
    assert_eq!(
        renewal.plan.areas[..4],
        changed.areas[..],
        "its own areas stay where they were"
    );

    let mut shows_activity = changed.clone();
    shows_activity.placements.push(Placement {
        area: "plans".into(),
        hub: HERE.into(),
        item: Stream::Activity.widget(),
        follow: Follow::Published,
    });
    let renewal = builtin::renewal(&[a_dashboard(shows_activity)], 1).unwrap();
    assert_eq!(
        parked(&renewal.plan),
        [("timeline", Stream::Timeline.widget())]
    );

    let mut taken = changed.clone();
    taken.areas[2].id = "timeline".into();
    let renewal = builtin::renewal(&[a_dashboard(taken)], 1).unwrap();
    let kept = parked(&renewal.plan);
    assert_eq!(kept.len(), 2);
    assert!(kept[0].0.starts_with("a-") && kept[0].1 == Stream::Timeline.widget());
    assert_eq!(kept[1], ("activity", Stream::Activity.widget()));
    assert!(renewal.plan.clone().checked().is_ok());

    let mut full = changed.clone();
    let room = dashboard::MAX_AREAS - full.areas.len() - 1;
    for n in 0..room {
        full.areas.push(Area {
            id: format!("aside-{n}"),
            rect: None,
        });
        full.placements.push(Placement {
            area: format!("aside-{n}"),
            hub: HERE.into(),
            item: Uuid::new_v4(),
            follow: Follow::Published,
        });
    }
    let renewal = builtin::renewal(&[a_dashboard(full)], 1).unwrap();
    assert_eq!(renewal.plan.areas.len(), dashboard::MAX_AREAS);
    assert_eq!(
        parked(&renewal.plan).last(),
        Some(&("timeline", Stream::Timeline.widget()))
    );

    assert_eq!(
        builtin::renewal(
            &[a_dashboard(Plan {
                name: "Mine".into(),
                ..changed
            })],
            1
        ),
        None,
        "an Overview renamed or removed is given nothing"
    );
}

/// The Overview among `theirs` themed after edition `from`.
fn edition_themed(theirs: &[Dashboard], from: i32) -> Option<dashboard::Renewal> {
    let d = theirs.iter().find(|d| d.name == builtin::OVERVIEW)?;
    Some(dashboard::Renewal {
        id: d.id,
        revision: d.revision,
        plan: Plan {
            theme: format!("edition-{from}"),
            ..d.plan()
        },
    })
}

/// Someone is given an edition once, nothing comes back that they removed,
/// and an Overview of their own making is never touched.
async fn renew_contract(store: &dyn LibraryStore) {
    let next = builtin::EDITION + 1;
    let renew = |owner: &'static str, edition, minute| async move {
        store
            .renew_dashboards(owner, edition, edition_themed, at(minute))
            .await
            .unwrap()
    };
    assert!(renew(ANN, next, 1).await.is_none(), "never started");
    let first = store
        .start_dashboards(ANN, &builtin::overview(), at(2))
        .await
        .unwrap()
        .unwrap();
    assert!(
        renew(ANN, builtin::EDITION, 3).await.is_none(),
        "they started at it"
    );
    let renewed = renew(ANN, next, 4).await.expect("given the next edition");
    assert_eq!(
        (renewed.id, renewed.revision, renewed.theme),
        (
            first.id,
            first.revision + 1,
            format!("edition-{}", builtin::EDITION)
        )
    );
    assert!(renew(ANN, next, 5).await.is_none(), "once");

    assert!(store.delete_dashboard(ANN, first.id).await.unwrap());
    assert!(renew(ANN, next + 1, 6).await.is_none());
    assert!(
        store.dashboards(ANN).await.unwrap().is_empty(),
        "removed, it never comes back"
    );
    let remade = store
        .save_dashboard(ANN, None, &builtin::overview(), at(6))
        .await
        .unwrap()
        .unwrap();
    assert!(renew(ANN, next + 2, 6).await.is_none());
    assert_eq!(
        store.dashboards(ANN).await.unwrap(),
        vec![remade],
        "one they made again after removing theirs is their own"
    );

    let money = store
        .save_dashboard(
            CAT,
            None,
            &dashboard::blank("Money", dashboard::preset("halves").unwrap()),
            at(6),
        )
        .await
        .unwrap()
        .unwrap();
    let hand_made = store
        .save_dashboard(CAT, None, &builtin::overview(), at(6))
        .await
        .unwrap()
        .unwrap();
    assert!(store
        .start_dashboards(CAT, &builtin::overview(), at(6))
        .await
        .unwrap()
        .is_none());
    assert!(renew(CAT, next, 6).await.is_none());
    assert_eq!(
        store.dashboards(CAT).await.unwrap(),
        vec![money, hand_made],
        "their own Overview stays exactly as it was"
    );

    store
        .start_dashboards(BOB, &builtin::overview(), at(7))
        .await
        .unwrap()
        .unwrap();
    store.reassign(ANN, BOB).await.unwrap();
    assert!(
        renew(BOB, next + 1, 8).await.is_none(),
        "taken over at the later edition"
    );
    store.forget(BOB).await.unwrap();
    assert!(renew(BOB, next + 2, 9).await.is_none(), "forgotten");
}

#[tokio::test]
async fn the_memory_library_gives_each_person_an_edition_once() {
    renew_contract(&MemoryLibrary::default()).await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn the_postgres_library_gives_each_person_an_edition_once_on_every_replica() {
    workforce_postgres::test_support::with_test_pool(
        super::postgres::PostgresLibrary::build_pool,
        |pool| async move {
            let a = super::postgres::PostgresLibrary::with_pool(pool.clone())
                .await
                .unwrap();
            let b = super::postgres::PostgresLibrary::with_pool(pool.clone())
                .await
                .unwrap();
            renew_contract(&a).await;

            let earlier = |owner: &'static str| {
                let pool = pool.clone();
                async move {
                    pool.get()
                        .await
                        .unwrap()
                        .execute(
                            "UPDATE dashboards_started SET overview = 1 WHERE owner = $1",
                            &[&owner],
                        )
                        .await
                        .unwrap();
                }
            };
            let started = a
                .start_dashboards(ANN, &builtin::overview_of(1), at(10))
                .await
                .unwrap()
                .unwrap();
            earlier(ANN).await;
            let (one, two) = tokio::join!(
                a.renew_dashboards(ANN, builtin::EDITION, builtin::renewal, at(11)),
                b.renew_dashboards(ANN, builtin::EDITION, builtin::renewal, at(11))
            );
            let renewed: Vec<Dashboard> =
                [one.unwrap(), two.unwrap()].into_iter().flatten().collect();
            assert_eq!(renewed.len(), 1, "one replica renews them");
            assert_eq!(renewed[0].id, started.id);

            let store = builtin::Builtins::over(Arc::new(b));
            let theirs = ops::dashboards_from_overview(&store, ANN).await.unwrap();
            assert_eq!(by_area(theirs[0].plan()), by_area(builtin::overview()));

            let mut without = theirs[0].plan();
            without
                .placements
                .retain(|p| p.item != Stream::Timeline.widget());
            let kept = store
                .save_dashboard(
                    ANN,
                    Some((theirs[0].id, theirs[0].revision)),
                    &without,
                    at(12),
                )
                .await
                .unwrap()
                .unwrap();
            earlier(ANN).await;
            let again = ops::dashboards_from_overview(&store, ANN).await.unwrap();
            let plan = again[0].plan();
            let given = parked(&plan);
            assert_eq!(
                given.len(),
                1,
                "a person marked earlier is given what they lack once"
            );
            assert_eq!(given[0].1, Stream::Timeline.widget());
            assert_ne!(again[0].revision, kept.revision);
            let mut removed = again[0].plan();
            removed.areas.retain(|a| a.rect.is_some());
            removed
                .placements
                .retain(|p| p.item != Stream::Timeline.widget());
            store
                .save_dashboard(
                    ANN,
                    Some((again[0].id, again[0].revision)),
                    &removed,
                    at(13),
                )
                .await
                .unwrap()
                .unwrap();
            let last = ops::dashboards_from_overview(&store, ANN).await.unwrap();
            assert!(
                parked(&last[0].plan()).is_empty(),
                "removed, it never comes back"
            );

            assert!(store.delete_dashboard(ANN, last[0].id).await.unwrap());
            earlier(ANN).await;
            assert!(ops::dashboards_from_overview(&store, ANN)
                .await
                .unwrap()
                .is_empty());
            store
                .save_dashboard(
                    ANN,
                    None,
                    &dashboard::blank(builtin::OVERVIEW, dashboard::preset("halves").unwrap()),
                    at(14),
                )
                .await
                .unwrap()
                .unwrap();
            assert!(
                parked(&ops::dashboards_from_overview(&store, ANN).await.unwrap()[0].plan())
                    .is_empty(),
                "someone with no dashboards is given the edition too"
            );
        },
    )
    .await;
}

/// A published widget of Ann's over a feed of hers, both shared when
/// `shared`.
async fn a_shown_widget(fx: &Fixture, shared: bool) -> (Uuid, Entry) {
    let store = fx.store.as_ref();
    let feed = saved(
        store,
        &Draft {
            shared,
            ..draft(ANN, "Daily count", counted())
        },
        0,
    )
    .await;
    let widget = saved(
        store,
        &Draft {
            kind: Kind::Widget,
            shared,
            ..draft(ANN, "Daily [chart]", a_widget(feed.id, "day"))
        },
        1,
    )
    .await;
    let widget = store
        .publish(ANN, widget.id, Some(1), at(2))
        .await
        .unwrap()
        .unwrap();
    (feed.id, widget)
}

#[tokio::test]
async fn an_item_is_shown_by_a_line_desk_draws_and_elsewhere_by_its_name() {
    let fx = fixture();
    let store = fx.store.as_ref();
    let (feed, widget) = a_shown_widget(&fx, false).await;
    let newer = saved(
        store,
        &Draft {
            id: Some(widget.id),
            kind: Kind::Widget,
            ..draft(ANN, "Daily [chart]", a_widget(feed, "n"))
        },
        3,
    )
    .await;
    assert_eq!(newer.head, 2);

    let shown = inline::show(store, ANN, widget.id, None, true)
        .await
        .unwrap();
    assert_eq!(
        shown["line"],
        json!(format!(
            "::widget[Daily \\[chart\\]]{{id={} v=2}}",
            widget.id
        ))
    );
    let pinned = inline::show(store, ANN, widget.id, Some(1), true)
        .await
        .unwrap();
    assert!(pinned["line"].as_str().unwrap().ends_with(" v=1}"));
    assert!(matches!(
        inline::show(store, ANN, widget.id, Some(3), true).await,
        Err(ops::Refusal::Invalid(said)) if said.contains("no version 3")
    ));
    assert!(matches!(
        inline::show(store, ANN, feed, None, true).await,
        Err(ops::Refusal::Invalid(said)) if said.contains("a feed, which a widget shows")
    ));
    assert!(matches!(
        inline::show(store, BOB, widget.id, None, true).await,
        Err(ops::Refusal::Missing(_))
    ));

    let outside = fx
        .call(ANN, "library.show", json!({ "id": widget.id }))
        .await;
    assert!(outside.success, "{:?}", outside.error);
    assert_eq!(
        outside.output["line"],
        json!(format!(
            "Daily [chart] (in the Library in Desk: desk://library/{})",
            widget.id
        ))
    );
    assert!(outside.output["said"]
        .as_str()
        .unwrap()
        .contains("isn't in Desk"));
}

#[test]
fn a_directive_s_label_stays_on_one_line_with_its_brackets_escaped() {
    let entry = Entry {
        id: Uuid::nil(),
        owner: ANN.into(),
        kind: Kind::App,
        name: "Bank \\ lines\n[sorted]".into(),
        description: String::new(),
        shared: false,
        agent: "atlas".into(),
        head: 4,
        published: None,
        created_at: at(0),
        updated_at: at(0),
    };
    assert_eq!(
        inline::line(&entry, 4, true),
        format!(
            "::app[Bank \\\\ lines \\[sorted\\]]{{id={} v=4}}",
            Uuid::nil()
        )
    );
}

#[tokio::test]
async fn others_are_shown_what_is_published_and_its_owner_the_version_asked() {
    let fx = fixture();
    let store = fx.store.as_ref();
    let (feed, widget) = a_shown_widget(&fx, true).await;
    saved(
        store,
        &Draft {
            id: Some(widget.id),
            kind: Kind::Widget,
            shared: true,
            ..draft(ANN, "Daily [chart]", a_widget(feed, "n"))
        },
        3,
    )
    .await;

    let theirs = ops::view(store, &builtin::Unread, BOB, widget.id, Some(2))
        .await
        .unwrap();
    assert_eq!(theirs["entry"]["mine"], false);
    assert_eq!(theirs["shown"]["version"], 1);
    assert_eq!(theirs["shown"]["spec"]["parts"][0]["view"]["x"], "day");
    let shown = inline::show(store, BOB, widget.id, Some(2), true)
        .await
        .unwrap();
    assert!(shown["line"].as_str().unwrap().ends_with(" v=1}"));

    let own = ops::view(store, &builtin::Unread, ANN, widget.id, Some(2))
        .await
        .unwrap();
    assert_eq!(own["entry"]["mine"], true);
    assert_eq!(own["shown"]["version"], 2);
    assert_eq!(own["shown"]["spec"]["parts"][0]["view"]["x"], "n");
    assert!(ops::view(store, &builtin::Unread, ANN, widget.id, None)
        .await
        .unwrap()["shown"]
        .is_null());
}

fn a_copy(hub: &str, feed: Uuid) -> inline::CopyAsk {
    inline::CopyAsk {
        hub: hub.into(),
        name: "Release pipeline".into(),
        description: "Each stage of the release".into(),
        spec: json!({
            "title": "Hub release",
            "parts": [
                { "feed": feed, "view": { "kind": "stages", "name": "stage", "state": "state" } },
                { "feed": feed, "view": { "kind": "text", "text": "stage" } }
            ],
            "actions": [{ "name": "retry", "tool": "github.rerun" }]
        }),
        feeds: vec![inline::CopiedFeed {
            id: feed,
            name: "Release stages".into(),
        }],
    }
}

#[tokio::test]
async fn a_copy_links_its_feeds_to_their_hub_which_this_hub_never_fetches() {
    let fx = fixture();
    let store = fx.store.as_ref();
    let theirs = Uuid::new_v4();

    let copied = inline::copy(store, ANN, a_copy("team-example-com", theirs))
        .await
        .unwrap();
    assert_eq!(
        (copied.kind, copied.status()),
        (Kind::Widget, Status::Draft)
    );
    assert!(!copied.shared);
    let items = ops::list(store, ANN, &Filter::default()).await.unwrap();
    let linked = items.iter().find(|i| i.entry.kind == Kind::Feed).unwrap();
    assert_eq!(linked.entry.name, "Release stages");
    assert_eq!(linked.entry.status(), Status::Published);
    assert_eq!(
        linked.json(true)["wired"],
        json!([{ "kind": "linked", "hub": "team-example-com", "feed": theirs }])
    );
    let widget = items.iter().find(|i| i.entry.id == copied.id).unwrap();
    assert_eq!(widget.spec["parts"][0]["feed"], json!(linked.entry.id));
    assert_eq!(widget.spec["parts"][1]["feed"], json!(linked.entry.id));
    assert!(widget.spec.get("actions").is_none());
    assert_eq!(
        widget.wired[0]["linked"],
        json!({ "hub": "team-example-com", "feed": theirs })
    );

    store
        .watch(&[linked.entry.id], ANN, Utc::now() + TimeDelta::minutes(2))
        .await
        .unwrap();
    let board = ops::new_dashboard(store, ANN, "Team", dashboard::preset("one").unwrap())
        .await
        .unwrap();
    let area = board.areas[0].id.clone();
    ops::save_dashboard(
        store,
        ANN,
        Some((board.id, board.revision)),
        board.plan().placing(here(&area, copied.id)),
    )
    .await
    .unwrap();
    let fetched = watched(store, ANN, "Fetched", counted()).await;
    let due: Vec<Uuid> = store
        .take_due(Utc::now(), TimeDelta::minutes(2), 8)
        .await
        .unwrap()
        .into_iter()
        .map(|d| d.entry.id)
        .collect();
    assert_eq!(due, vec![fetched.id]);

    let again = inline::copy(store, ANN, a_copy("team-example-com", theirs))
        .await
        .unwrap();
    assert_eq!(again.name, "Release pipeline (2)");
    let feeds = store
        .list(
            ANN,
            &Filter {
                kind: Some(Kind::Feed),
                ..Filter::default()
            },
            200,
        )
        .await
        .unwrap();
    assert_eq!(feeds.len(), 2);
    assert!(ops::publish(store, ANN, linked.entry.id, None, false)
        .await
        .is_ok());
}

#[tokio::test]
async fn a_copy_is_of_a_widget_from_another_hub_and_names_each_feed() {
    let store = MemoryLibrary::default();
    let feed = Uuid::new_v4();
    for (hub, said) in [
        ("local", "on this hub already"),
        ("Team Hub", "can't name a hub"),
    ] {
        assert!(matches!(
            inline::copy(&store, ANN, a_copy(hub, feed)).await,
            Err(ops::Refusal::Invalid(s)) if s.contains(said)
        ));
    }
    let not_a_widget = inline::CopyAsk {
        spec: json!({ "parts": [] }),
        ..a_copy("team-example-com", feed)
    };
    assert!(matches!(
        inline::copy(&store, ANN, not_a_widget).await,
        Err(ops::Refusal::Invalid(s)) if s.contains("isn't a widget")
    ));
    assert!(store
        .list(ANN, &Filter::default(), 200)
        .await
        .unwrap()
        .is_empty());
    let unnamed = inline::CopyAsk {
        feeds: vec![inline::CopiedFeed {
            id: feed,
            name: "  ".into(),
        }],
        ..a_copy("team-example-com", feed)
    };
    inline::copy(&store, ANN, unnamed).await.unwrap();
    let feeds = Filter {
        kind: Some(Kind::Feed),
        ..Filter::default()
    };
    let listed = store.list(ANN, &feeds, 200).await.unwrap();
    assert_eq!(listed[0].name, "A feed from team-example-com");
}

#[tokio::test]
async fn a_linked_feed_is_made_only_by_a_copy_and_is_never_an_input() {
    let fx = fixture();
    let store = fx.store.as_ref();
    let linked = feed::linked_spec(&feed::Link {
        hub: "team-example-com".into(),
        feed: Uuid::new_v4(),
    });
    let mut asked = linked.clone();
    asked["name"] = json!("Sneaky");
    let refused = fx.call(ANN, "library.define_feed", asked).await;
    assert!(refused.error.unwrap().contains("made by copying a widget"));

    let kept = saved(store, &draft(ANN, "Linked", linked), 0).await;
    let on = json!({ "source": { "tool": "fake.read", "inputs": { "x": kept.id } } });
    let tools = fx.parts.runner.tools("atlas").unwrap();
    let parsed = feed::parse(&on).unwrap();
    assert!(
        feed::checked(store, &tools, &|_: &str| None, ANN, None, &parsed)
            .await
            .unwrap_err()
            .contains("can't be an input")
    );
}
