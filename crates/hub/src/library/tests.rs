use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use chrono::{TimeDelta, TimeZone, Utc};
use serde_json::{json, Value};
use uuid::Uuid;
use workforce_agent::runner::CURRENT_USER_ID;
use workforce_agent::tools::registry::ToolRegistry;
use workforce_agent::tools::{Reach, Tool, ToolResult};
use workforce_wasm_runtime::SkillManifest;

use super::feed::{self, FeedSpec, Ran, Refresh};
use super::frame::{self, ColumnType, Frame, Select};
use super::ops::{self, Ask};
use super::refresh::{self, Runner};
use super::tools::{LibraryTool, Parts, NAMES};
use super::*;

const ANN: &str = "6f1c2a3b-4d5e-4f60-8a1b-2c3d4e5f6a7b";
const BOB: &str = "7a2d3b4c-5e6f-4a71-9b2c-3d4e5f6a7b8c";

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
            .list(ANN, &filter)
            .await
            .unwrap()
            .into_iter()
            .map(|e| e.id)
            .collect::<Vec<_>>()
    };
    assert_eq!(listed(Filter::default()).await, vec![first.id]);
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
        next_at: at(20),
    };
    assert!(store.settle(first.id, 1, &failed).await.unwrap());
    assert!(!store.settle(first.id, 1, &failed).await.unwrap());
    let kept = store.snapshots(&[first.id]).await.unwrap().remove(0);
    assert_eq!(
        (kept.failures, kept.frame.is_some(), kept.next_at),
        (2, true, at(20))
    );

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
    store.reassign(BOB, ANN).await.unwrap();
    let mut names: Vec<String> = store
        .list(ANN, &Filter::default())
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
    saved(store, &draft(ANN, "Hub errors", spec("fake.read")), 14).await;
    store.forget(ANN).await.unwrap();
    assert_eq!(store.held(ANN).await.unwrap(), 0);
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

fn manifest(tool: &str, hosts: &[&str], calls: &[&str]) -> SkillManifest {
    serde_json::from_value(json!({
        "name": "shape", "version": "1.0.0", "description": "d",
        "tools": [{ "name": tool, "description": "d" }],
        "allowed_hosts": hosts,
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
    let pure = |_: &str| Some(manifest("group", &[], &["fake.read"]));
    let online = |_: &str| Some(manifest("group", &["api.example.com"], &[]));
    let writes = |_: &str| Some(manifest("group", &[], &["fake.write"]));
    assert!(feed::reads_only(&tools, &pure, "shape.group", &json!({})));
    assert!(!feed::reads_only(&tools, &pure, "shape.other", &json!({})));
    assert!(!feed::reads_only(
        &tools,
        &online,
        "shape.group",
        &json!({})
    ));
    assert!(!feed::reads_only(
        &tools,
        &writes,
        "shape.group",
        &json!({})
    ));
}

/// Runs a feed's tool straight from a registry, the person's own bank
/// tools marking what they read as sealed.
struct Direct(Arc<ToolRegistry>);

#[async_trait]
impl Runner for Direct {
    fn tools(&self, agent: &str) -> Option<Arc<ToolRegistry>> {
        (agent == "atlas").then(|| Arc::clone(&self.0))
    }

    async fn run(
        &self,
        agent: &str,
        _owner: &str,
        spec: &FeedSpec,
        inputs: BTreeMap<String, Frame>,
        inputs_sealed: Vec<String>,
    ) -> Result<Ran, String> {
        let tools = self.tools(agent).ok_or_else(|| refresh::gone(agent))?;
        let tool = tools.get(&spec.source.tool).ok_or("no such tool")?;
        let mut args = spec.source.args.clone();
        if !inputs.is_empty() {
            args["inputs"] = serde_json::to_value(&inputs).unwrap();
        }
        let got = tool.execute(args).await.map_err(|e| e.to_string())?;
        let mut sealed = inputs_sealed;
        if spec.source.tool.starts_with("bank.") {
            sealed.push("bank".into());
        }
        Ok(Ran {
            frame: frame::take(&got.output, spec.select.as_ref())?,
            sealed_scopes: sealed,
        })
    }
}

struct Fixture {
    store: Arc<MemoryLibrary>,
    parts: Parts,
    asked: Arc<Mutex<Vec<Value>>>,
}

fn fixture() -> Fixture {
    let store = Arc::new(MemoryLibrary::default());
    let tools = Arc::new(ToolRegistry::new());
    let asked = Arc::new(Mutex::new(Vec::new()));
    let points =
        json!({ "data": [{ "day": "2026-12-21", "n": 4 }, { "day": "2026-12-22", "n": "7" }] });
    for (name, reads, answer) in [
        ("fake.read", true, points),
        ("fake.write", false, json!({})),
        (
            "bank.balances",
            true,
            json!({ "columns": [{ "key": "gbp", "label": "GBP", "type": "number" }], "rows": [[24310]] }),
        ),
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
        runner: Arc::new(Direct(tools)),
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
        .list(ANN, &Filter::default())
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
    assert_eq!(gone.error.as_deref(), Some(ops::NOT_YOURS));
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
    let theirs = ops::read_feeds(store, BOB, &asks, at(2)).await.unwrap();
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

    let own = ops::read_feeds(store, ANN, &asks, at(3)).await.unwrap();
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
            "library.list" | "library.get" | "library.preview_feed"
        );
        assert_eq!(
            tool.reach(&json!({})) == Some(Reach::Reads),
            reads,
            "{}",
            tool.name()
        );
    }
    assert_eq!(NAMES.len(), LibraryTool::all("atlas", None).len());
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
