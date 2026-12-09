//! A devbox session's `recall`, `recall_read` and `brief`, carried to the
//! Mac by Desk's native side and answered there for its group alone.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;
use workforce_postgres::test_support::with_test_pool;

use super::*;
use crate::desk_crew::tests::{desk, eventually, machine_desk_kept_elsewhere, new_session};
use crate::remote_mcp::testing::fixture;

const STEP: Option<Duration> = Some(Duration::from_secs(30));

async fn send(app: &Router, uri: &str, bearer: &str, body: Option<Value>) -> (StatusCode, Value) {
    let builder = Request::builder()
        .method(if body.is_some() { "POST" } else { "GET" })
        .uri(uri)
        .header("authorization", format!("Bearer {bearer}"))
        .header("content-type", "application/json");
    let resp = app
        .clone()
        .oneshot(
            builder
                .body(Body::from(body.map(|b| b.to_string()).unwrap_or_default()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// Desk's native side: each call the devbox queued, handed to the Mac as
/// devbox's, and the Mac's answer posted back. What it handed over is kept.
fn courier(
    relay: Router,
    served: Router,
    token: String,
    carried: Arc<Mutex<Vec<Value>>>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            let (_, calls) = send(&relay, "/api/desk/memory/relay", &token, None).await;
            for c in calls.as_array().cloned().unwrap_or_default() {
                let body = json!({
                    "id": c["id"], "machine": "devbox", "tool": c["tool"],
                    "session": c["session"], "sessionId": c["sessionId"],
                    "project": c["project"], "input": c["input"],
                });
                carried.lock().unwrap().push(body.clone());
                let (_, answer) =
                    send(&served, "/api/desk/memory/served", &token, Some(body)).await;
                let id = c["id"].as_str().unwrap_or_default();
                send(
                    &relay,
                    &format!("/api/desk/memory/relay/{id}"),
                    &token,
                    Some(answer),
                )
                .await;
            }
        }
    })
}

#[tokio::test]
async fn a_devbox_session_reads_desks_memory_through_the_mac() {
    with_test_pool(workforce_desk::store::build_pool, |mac_pool| async move {
        with_test_pool(
            workforce_desk::store::build_pool,
            |devbox_pool| async move {
                devbox_reads_memory(mac_pool, devbox_pool).await;
            },
        )
        .await;
    })
    .await;
}

async fn devbox_reads_memory(
    mac_pool: workforce_postgres::PostgresPool,
    devbox_pool: workforce_postgres::PostgresPool,
) {
    let (mac_dir, devbox_dir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let state = fixture(false).state;
    let token = state.auth_token.clone();
    let home_desk = desk(mac_pool, mac_dir.path()).await;
    let served = home_routes(Arc::clone(&state), HomeMemory::new(home_desk.clone()));

    let there = machine_desk_kept_elsewhere(devbox_pool, devbox_dir.path()).await;
    let machine = MachineMemory::new(Arc::default());
    there.carried_with(Arc::clone(&machine) as _);
    let relay = machine_routes(Arc::clone(&state), Arc::clone(&machine));
    let session = new_session(&there, devbox_dir.path(), "vel-15").await;
    let item = format!("session:devbox/{}", session.id);
    home_desk
        .change_layout(|l| l.create("g-acme", "Acme", std::slice::from_ref(&item), None))
        .await
        .unwrap();

    let carried: Arc<Mutex<Vec<Value>>> = Arc::default();
    let poller = courier(
        relay.clone(),
        served.clone(),
        token.clone(),
        Arc::clone(&carried),
    );
    eventually("Desk polling", async || {
        machine.pickup.polling().then_some(())
    })
    .await;
    let call = |tool: &'static str, input: Value| {
        let there = there.clone();
        async move { there.line_call(session.id, tool, &input, STEP).await }
    };

    // Its brief is the Mac's: none was handed to it.
    let brief = call("brief", json!({})).await.unwrap();
    assert_eq!(brief["brief"], Value::Null, "{brief}");
    assert!(
        brief["note"]
            .as_str()
            .unwrap()
            .contains("No work was handed"),
        "{brief}"
    );
    // Its recall is searched on the Mac.
    let found = call("recall", json!({ "query": "date picker" })).await;
    let found = found.unwrap();
    assert_eq!(found["found"], 0, "{found}");
    let e = call("recall_read", json!({ "ref": "x-0" }))
        .await
        .unwrap_err();
    assert!(e.starts_with("Nothing you may read"), "{e}");

    // Carried as devbox's, with what its hub knows of it.
    let first = carried.lock().unwrap()[0].clone();
    assert_eq!(first["machine"], "devbox");
    assert_eq!(first["tool"], "brief");
    assert_eq!(first["sessionId"], session.id.to_string());
    assert!(!first["project"].as_str().unwrap().is_empty());

    // A call that doesn't parse is refused on the devbox, never carried.
    let before = carried.lock().unwrap().len();
    let e = call("recall", json!({ "reach": "everything", "query": "x" }))
        .await
        .unwrap_err();
    assert!(e.contains("reach is"), "{e}");
    assert_eq!(carried.lock().unwrap().len(), before);

    // Once devbox runs another group's session too, none of its sessions
    // reads Desk's memory.
    let other = format!("session:devbox/{}", uuid::Uuid::new_v4());
    home_desk
        .change_layout(|l| l.create("g-globex", "Globex", std::slice::from_ref(&other), None))
        .await
        .unwrap();
    let e = call("recall", json!({ "query": "date picker" }))
        .await
        .unwrap_err();
    assert!(e.contains("more than one group"), "{e}");

    // The same call handed over again is never served twice.
    let (status, _) = send(&served, "/api/desk/memory/served", &token, Some(first)).await;
    assert_eq!(status, StatusCode::CONFLICT);
    poller.abort();

    // With no Desk carrying, a session hears so at once.
    let idle = MachineMemory::new(Arc::default());
    let asker = Asker {
        session: session.id,
        name: "vel-15".into(),
        project: "/p".into(),
    };
    let started = Instant::now();
    let e = idle.memory(&asker, "brief", &json!({})).await.unwrap_err();
    assert!(e.contains("isn't connected to this machine"), "{e}");
    assert!(started.elapsed() < Duration::from_secs(2));
    let seen = Arc::new(crate::desk_crew::relay::NativeSeen::default());
    seen.mark();
    let e = MachineMemory::new(seen)
        .memory(&asker, "brief", &json!({}))
        .await
        .unwrap_err();
    assert!(e.contains("needs an update"), "{e}");
}

/// Only Desk's native side, with the hub's own token in its header, reaches
/// either end; the Mac takes only a memory call that names its machine,
/// session and project.
#[tokio::test]
async fn only_desk_itself_carries_memory_calls() {
    let state = fixture(false).state;
    let token = state.auth_token.clone();
    let machine = MachineMemory::new(Arc::default());
    let relay = machine_routes(Arc::clone(&state), Arc::clone(&machine));
    for (bearer, uri) in [
        ("someone-else", "/api/desk/memory/relay"),
        (token.as_str(), "/api/desk/memory/relay?token=x"),
    ] {
        let (status, _) = send(&relay, uri, bearer, None).await;
        assert!(
            matches!(status, StatusCode::UNAUTHORIZED | StatusCode::BAD_REQUEST),
            "{uri}: {status}"
        );
    }
    let id = uuid::Uuid::new_v4();
    let (status, _) = send(
        &relay,
        &format!("/api/desk/memory/relay/{id}"),
        &token,
        Some(json!({ "ok": {} })),
    )
    .await;
    assert_eq!(status, StatusCode::GONE);
}

#[tokio::test]
async fn the_mac_takes_only_a_memory_call_it_can_place() {
    with_test_pool(workforce_desk::store::build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let state = fixture(false).state;
        let token = state.auth_token.clone();
        let served = home_routes(
            Arc::clone(&state),
            HomeMemory::new(desk(pool, dir.path()).await),
        );
        let call = |tool: &str, machine: &str, project: &str| {
            json!({
                "id": uuid::Uuid::new_v4(), "machine": machine, "tool": tool,
                "session": "vel-15", "sessionId": uuid::Uuid::new_v4(),
                "project": project, "input": { "query": "x" },
            })
        };
        for bad in [
            call("linear", "devbox", "/p"),
            call("tell", "devbox", "/p"),
            call("recall", "../devbox", "/p"),
            call("recall", "devbox", ""),
        ] {
            let (status, _) = send(
                &served,
                "/api/desk/memory/served",
                &token,
                Some(bad.clone()),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}");
        }
        let (status, _) = send(
            &served,
            "/api/desk/memory/served",
            "someone-else",
            Some(call("recall", "devbox", "/p")),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, answer) = send(
            &served,
            "/api/desk/memory/served",
            &token,
            Some(call("brief", "devbox", "/p")),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(answer["ok"]["note"].is_string(), "{answer}");
    })
    .await;
}
