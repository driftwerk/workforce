//! End to end: a person's notifications on an agent's hub. Their history and
//! settings are theirs alone; what they do with one on one Desk is told to
//! their other Desks' links, so those close it.
#![cfg(feature = "postgres")]

// The API tests' support, of which this test needs the gateway and tokens.
#[allow(dead_code)]
#[path = "api/support.rs"]
mod support;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use serde_json::{json, Value};
use workforce_common::session_postgres::PostgresSessionStore;
use workforce_core::desk::Importance;
use workforce_hub::notices::{Admitted, Limits, NewNotice, Notice, NAMED_KEY_HOLDS};
use workforce_hub::serve::{AgentService, Compose};
use workforce_hub::session_push::SessionPush;
use workforce_identity::types::{Identity, IdentityRole};
use workforce_postgres::test_support::with_test_pool;

use support::{serve, token_for, Gateway};

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn link(addr: SocketAddr, token: &str) -> Socket {
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws/desk?token={token}"))
            .await
            .expect("the link connects");
    let hello = next(&mut socket).await;
    assert!(
        hello["features"]
            .as_array()
            .unwrap()
            .contains(&json!("desk.notices")),
        "{hello}"
    );
    socket
}

async fn next(socket: &mut Socket) -> Value {
    let frame = tokio::time::timeout(Duration::from_secs(10), socket.next())
        .await
        .expect("a frame in time")
        .expect("a frame")
        .expect("a readable frame");
    serde_json::from_str(frame.to_text().unwrap()).unwrap()
}

async fn call(
    addr: SocketAddr,
    token: &str,
    method: reqwest::Method,
    path: &str,
    body: Option<Value>,
) -> (u16, Value) {
    let request = reqwest::Client::new()
        .request(method, format!("http://{addr}{path}"))
        .bearer_auth(token);
    let response = match body {
        Some(body) => request.json(&body),
        None => request,
    }
    .send()
    .await
    .unwrap();
    let status = response.status().as_u16();
    (status, response.json().await.unwrap_or(Value::Null))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_persons_notifications_and_settings_are_theirs_alone_and_acting_tells_their_desks() {
    let pg = std::sync::OnceLock::new();
    with_test_pool(
        |config| {
            let _ = pg.set(config.clone());
            PostgresSessionStore::build_pool(config)
        },
        |_| run(pg.get().cloned().expect("the test database")),
    )
    .await;
}

async fn run(pg: workforce_postgres::PostgresConfig) {
    let dir = tempfile::tempdir().unwrap();
    let mut config = workforce_common::settings::WorkforceConfig::default();
    config.hub.data_dir = dir.path().to_string_lossy().into_owned();
    config.memory.db_path = dir.path().join("memory.db").to_string_lossy().into_owned();
    config.llm.api_key = Some("test-key".into());
    config.sessions.backend = "postgres".into();
    config.postgres = Some(pg);
    let store = workforce_hub::notices::install(&config)
        .await
        .expect("the notification store");
    let scout = AgentService::from_config(config, None).await.unwrap();
    let gateway = Gateway::new(vec![("scout", Arc::clone(&scout))], None);
    workforce_hub::session_push::install(SessionPush::new(
        None,
        gateway.state.broadcast_tx.clone(),
    ));
    let other = Identity::new("Other", IdentityRole::Member);
    gateway
        .state
        .identity_store
        .as_ref()
        .unwrap()
        .create(&other)
        .unwrap();
    let (person, token, theirs) = (
        gateway.admin.id.to_string(),
        token_for(&gateway.admin),
        token_for(&other),
    );
    let addr = serve(Arc::clone(&gateway.state)).await;

    let sent = match store
        .admit(
            &NewNotice {
                owner: person.clone(),
                agent_id: "scout".into(),
                key: "key:prs".into(),
                holds: NAMED_KEY_HOLDS,
                title: "All three PRs are merged".into(),
                body: String::new(),
                open: None,
                importance: Importance::Important,
                held: None,
                exempt: false,
                at: chrono::Utc::now(),
            },
            Limits {
                per_hour: 10,
                important_per_hour: 3,
            },
        )
        .await
        .unwrap()
    {
        Admitted::Taken(notice) => notice,
        Admitted::Duplicate(id) => panic!("{id} was taken already"),
    };
    let id = sent.id.to_string();
    let get = reqwest::Method::GET;
    let post = reqwest::Method::POST;
    let put = reqwest::Method::PUT;

    // The history is the person's own.
    let (status, mine) = call(addr, &token, get.clone(), "/api/desk/notices", None).await;
    assert_eq!(status, 200, "{mine}");
    assert_eq!(
        (mine["notices"][0]["id"].as_str(), &mine["unseen"]),
        (Some(id.as_str()), &json!(1))
    );
    let (_, elsewhere) = call(
        addr,
        &token,
        get.clone(),
        "/api/desk/notices?agent=atlas",
        None,
    )
    .await;
    assert_eq!(
        (
            elsewhere["notices"].as_array().unwrap().len(),
            &elsewhere["unseen"]
        ),
        (0, &json!(0)),
        "counted for one agent"
    );
    let (_, others) = call(addr, &theirs, get.clone(), "/api/desk/notices", None).await;
    assert_eq!(
        (
            others["notices"].as_array().unwrap().len(),
            &others["unseen"]
        ),
        (0, &json!(0))
    );
    let (status, _) = call(
        addr,
        &theirs,
        post.clone(),
        &format!("/api/desk/notices/{id}/act"),
        Some(json!({ "action": "dismissed" })),
    )
    .await;
    assert_eq!(status, 404, "another person can't act on it");
    let (_, states) = call(
        addr,
        &theirs,
        post.clone(),
        "/api/desk/notices/state",
        Some(json!({ "ids": [id] })),
    )
    .await;
    assert_eq!(states["notices"], json!([]));

    // Opened on one Desk, the other's link is told, and it reads it opened.
    let mut laptop = link(addr, &token).await;
    let (status, opened) = call(
        addr,
        &token,
        post.clone(),
        &format!("/api/desk/notices/{id}/act"),
        Some(json!({ "action": "opened", "computer": "Studio Mac" })),
    )
    .await;
    assert_eq!(status, 200, "{opened}");
    assert_eq!(
        (
            &opened["moved"],
            &opened["notice"]["state"],
            &opened["notice"]["acted_on"]
        ),
        (&json!(true), &json!("opened"), &json!("Studio Mac"))
    );
    loop {
        if next(&mut laptop).await["type"] == "notices_changed" {
            break;
        }
    }
    let (_, states) = call(
        addr,
        &token,
        post.clone(),
        "/api/desk/notices/state",
        Some(json!({ "ids": [id] })),
    )
    .await;
    assert_eq!(states["notices"][0]["state"], json!("opened"));
    let (_, again) = call(
        addr,
        &token,
        post.clone(),
        &format!("/api/desk/notices/{id}/act"),
        Some(json!({ "action": "dismissed", "computer": "Laptop" })),
    )
    .await;
    assert_eq!(
        (&again["moved"], &again["notice"]["state"]),
        (&json!(false), &json!("opened"))
    );

    // Settings are each person's, for an agent the hub has.
    let prefs = "/api/desk/agents/scout/notice-prefs";
    let (status, _) = call(
        addr,
        &token,
        put.clone(),
        prefs,
        Some(json!({ "time_zone": "Mars/Base" })),
    )
    .await;
    assert_eq!(status, 400);
    let (status, saved) = call(
        addr,
        &token,
        put.clone(),
        prefs,
        Some(json!({ "muted": true, "per_hour": 500, "quiet": { "from": "22:00:00", "until": "07:00:00" }, "time_zone": "Europe/London" })),
    )
    .await;
    assert_eq!(status, 200, "{saved}");
    assert_eq!(
        (&saved["prefs"]["muted"], &saved["prefs"]["per_hour"]),
        (&json!(true), &json!(60))
    );
    let (_, read) = call(addr, &token, get.clone(), prefs, None).await;
    assert_eq!(read["prefs"], saved["prefs"]);
    let (_, defaults) = call(addr, &theirs, get.clone(), prefs, None).await;
    assert_eq!(
        (&defaults["prefs"]["muted"], &defaults["prefs"]["per_hour"]),
        (&json!(false), &json!(10))
    );
    let (status, _) = call(
        addr,
        &token,
        get.clone(),
        "/api/desk/agents/nobody/notice-prefs",
        None,
    )
    .await;
    assert_eq!(status, 404);

    // Paging needs both halves of where it starts.
    let (status, _) = call(
        addr,
        &token,
        get.clone(),
        "/api/desk/notices?before=2026-12-18T10:00:00Z",
        None,
    )
    .await;
    assert_eq!(status, 400);
    let (status, marked) = call(
        addr,
        &token,
        post.clone(),
        "/api/desk/notices/seen",
        Some(json!({})),
    )
    .await;
    assert_eq!(
        (status, &marked["marked"]),
        (200, &json!(0)),
        "nothing left unseen"
    );

    // A reminder that fired is in the history beside it, and either can be
    // deleted from it by the person alone; deleting tells their Desks.
    let fired = Notice::reminder(&person, "scout", "Stand-up\nRoom 4", chrono::Utc::now());
    store.record(&fired).await.unwrap();
    let (_, reminders) = call(
        addr,
        &token,
        get.clone(),
        "/api/desk/notices?kind=reminder",
        None,
    )
    .await;
    assert_eq!(
        (
            reminders["notices"].as_array().unwrap().len(),
            &reminders["notices"][0]["kind"],
            &reminders["notices"][0]["title"]
        ),
        (1, &json!("reminder"), &json!("Stand-up"))
    );
    let delete = reqwest::Method::DELETE;
    let one = format!("/api/desk/notices/{id}");
    let (status, _) = call(addr, &theirs, delete.clone(), &one, None).await;
    assert_eq!(status, 404, "another person can't delete it");
    let (status, _) = call(addr, &token, delete.clone(), &one, None).await;
    assert_eq!(status, 200);
    loop {
        if next(&mut laptop).await["type"] == "notices_changed" {
            break;
        }
    }
    let (status, _) = call(addr, &token, delete, &one, None).await;
    assert_eq!(status, 404, "deleted once");
    let (_, left) = call(addr, &token, get.clone(), "/api/desk/notices", None).await;
    assert_eq!(
        left["notices"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| n["id"].clone())
            .collect::<Vec<_>>(),
        [json!(fired.id)]
    );
    let (_, none) = call(
        addr,
        &theirs,
        post.clone(),
        "/api/desk/notices/clear",
        Some(json!({})),
    )
    .await;
    assert_eq!(
        none["removed"],
        json!(0),
        "another person clears only their own"
    );
    let (_, cleared) = call(
        addr,
        &token,
        post,
        "/api/desk/notices/clear",
        Some(json!({ "agent": "scout" })),
    )
    .await;
    assert_eq!(cleared["removed"], json!(1));
    let (_, empty) = call(addr, &token, get, "/api/desk/notices", None).await;
    assert_eq!(
        (empty["notices"].as_array().unwrap().len(), &empty["unseen"]),
        (0, &json!(0))
    );
}
