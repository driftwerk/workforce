//! End to end: what an agent keeps sealed to a person, through Desk's
//! routes on the agent's hub. The list is the person's own, opened for them
//! alone; another person neither sees nor forgets it; forgetting all takes
//! their data key with it (DW-965).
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
use workforce_common::seal::Scopes;
use workforce_common::session_postgres::PostgresSessionStore;
use workforce_hub::sealed::Owner;
use workforce_hub::serve::{AgentService, Compose};
use workforce_identity::types::{Identity, IdentityRole};
use workforce_postgres::test_support::with_test_pool;

use support::{serve, token_for, Gateway};

async fn call(addr: SocketAddr, token: &str, method: reqwest::Method, path: &str) -> (u16, Value) {
    let response = reqwest::Client::new()
        .request(method, format!("http://{addr}{path}"))
        .bearer_auth(token)
        .send()
        .await
        .unwrap();
    let status = response.status().as_u16();
    (status, response.json().await.unwrap_or(Value::Null))
}

/// What the hub says it has on a person's Desk link.
async fn features(addr: SocketAddr, token: &str) -> Value {
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws/desk?token={token}"))
            .await
            .expect("the link connects");
    let frame = tokio::time::timeout(Duration::from_secs(10), socket.next())
        .await
        .expect("a frame in time")
        .expect("a frame")
        .expect("a readable frame");
    serde_json::from_str::<Value>(frame.to_text().unwrap()).unwrap()["features"].take()
}

fn contents(listed: &Value) -> Vec<String> {
    listed["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["content"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_person_lists_and_forgets_only_what_is_sealed_to_them() {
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
    std::fs::write(dir.path().join("vault-key.txt"), "a vault passphrase").unwrap();
    let mut config = workforce_common::settings::WorkforceConfig::default();
    config.hub.data_dir = dir.path().to_string_lossy().into_owned();
    config.memory.db_path = dir.path().join("memory.db").to_string_lossy().into_owned();
    config.llm.api_key = Some("test-key".into());
    config.sessions.backend = "postgres".into();
    config.postgres = Some(pg);
    workforce_hub::sealed::install(&config).await;
    let sealed = workforce_hub::sealed::installed().expect("sealed memory on Postgres");
    let scout = AgentService::from_config(config, None).await.unwrap();
    let gateway = Gateway::new(vec![("scout", Arc::clone(&scout))], None);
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
    let owner = Owner {
        identity: person,
        agent: scout.agent_id.to_string(),
    };
    let seal = |name: &str| Scopes::from([name.to_string()]);
    let rent = sealed
        .keep(&owner, &seal("bank"), "rent leaves NatWest on the 3rd")
        .await
        .unwrap()
        .unwrap();
    sealed
        .keep(
            &owner,
            &seal("private"),
            "the dentist visit is about an abscess",
        )
        .await
        .unwrap()
        .unwrap();
    let addr = serve(Arc::clone(&gateway.state)).await;
    let (get, delete) = (reqwest::Method::GET, reqwest::Method::DELETE);
    let mine = "/api/desk/agents/scout/sealed";
    assert!(
        features(addr, &token)
            .await
            .as_array()
            .unwrap()
            .contains(&json!("desk.sealed")),
        "the link says the hub keeps sealed memory"
    );

    let (status, listed) = call(addr, &token, get.clone(), mine).await;
    assert_eq!(status, 200, "{listed}");
    assert_eq!(contents(&listed).len(), 2);
    assert_eq!(listed["items"][1]["scopes"], json!(["bank"]));
    assert_eq!(listed["full"], false);

    let (_, others) = call(addr, &theirs, get.clone(), mine).await;
    assert!(
        contents(&others).is_empty(),
        "another person's list is theirs"
    );
    let one = format!("{mine}/{}", rent.id);
    let (status, _) = call(addr, &theirs, delete.clone(), &one).await;
    assert_eq!(status, 404, "another person can't forget it");
    let (status, _) = call(addr, &theirs, delete.clone(), mine).await;
    assert_eq!(status, 200);
    assert_eq!(
        contents(&call(addr, &token, get.clone(), mine).await.1).len(),
        2
    );

    let (status, _) = call(addr, &token, get.clone(), "/api/desk/agents/nobody/sealed").await;
    assert_eq!(status, 404);
    let (status, _) = call(addr, &token, delete.clone(), &format!("{mine}/not-an-id")).await;
    assert_eq!(status, 400);

    let (status, forgot) = call(addr, &token, delete.clone(), &one).await;
    assert_eq!((status, &forgot["forgotten"]), (200, &json!(1)));
    assert_eq!(
        contents(&call(addr, &token, get.clone(), mine).await.1),
        ["the dentist visit is about an abscess"]
    );
    let (status, all) = call(addr, &token, delete.clone(), mine).await;
    assert_eq!((status, &all["forgotten"]), (200, &json!(1)));
    assert!(contents(&call(addr, &token, get, mine).await.1).is_empty());
}
