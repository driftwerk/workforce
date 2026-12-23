//! End to end: a promise to tell a person when their pull requests merge.
//! It is kept in Postgres, only its person sees or calls it off, and once
//! GitHub says it's true the poller tells them in their conversation with
//! the agent, with the notification's mark, and the ledger holds it.
#![cfg(feature = "postgres")]

// The API tests' support, of which this test needs the gateway and tokens.
#[allow(dead_code)]
#[path = "api/support.rs"]
mod support;

use std::net::SocketAddr;
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{TimeDelta, Utc};
use serde_json::{json, Value};
use workforce_common::channels::desk::{DeliveryKind, DESK_CHANNEL};
use workforce_common::session_postgres::PostgresSessionStore;
use workforce_core::desk::Importance;
use workforce_hub::notices::promises::poll::{GithubRead, JobSeen, Poller, Readers, Unread};
use workforce_hub::notices::promises::{Condition, Tracker, MAX_WAITING};
use workforce_hub::notices::{Limits, Made, NewPromise, PromiseState};
use workforce_hub::serve::{AgentService, Compose};
use workforce_identity::types::{Identity, IdentityRole};
use workforce_postgres::test_support::with_test_pool;

use support::{serve, token_for, Gateway};

/// Limits the test's promises don't reach.
const ROOMY: Limits = Limits {
    per_hour: 10,
    important_per_hour: 3,
};

/// GitHub, as the test has it: every pull request merged.
struct Merged;

#[async_trait]
impl Readers for Merged {
    async fn github(
        &self,
        _: &AgentService,
        _: &str,
        read: GithubRead<'_>,
    ) -> Result<Value, Unread> {
        match read {
            GithubRead::Pull { number, .. } => {
                Ok(json!({ "number": number, "state": "closed", "merged": true }))
            }
            _ => Err(Unread::Other("not asked".into())),
        }
    }

    async fn ticket(
        &self,
        _: &AgentService,
        _: &str,
        _: Tracker,
        _: &str,
    ) -> Result<String, Unread> {
        Err(Unread::Other("not asked".into()))
    }

    async fn job(
        &self,
        _: &AgentService,
        _: &str,
        _: &str,
        _: u64,
    ) -> Result<Option<JobSeen>, Unread> {
        Err(Unread::Other("not asked".into()))
    }
}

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

#[tokio::test(flavor = "multi_thread")]
async fn a_promise_is_its_persons_alone_and_is_told_once_it_comes_true() {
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
    let agent = scout.agent_id.as_str().to_string();
    let gateway = Gateway::new(vec![(agent.as_str(), Arc::clone(&scout))], None);
    let other = Identity::new("Other", IdentityRole::Member);
    gateway
        .state
        .identity_store
        .as_ref()
        .expect("the gateway's identities")
        .create(&other)
        .unwrap();
    let (person, token, theirs) = (
        gateway.admin.id.to_string(),
        token_for(&gateway.admin),
        token_for(&other),
    );
    scout
        .sessions
        .get_or_create(DESK_CHANNEL, &person, &agent)
        .unwrap();
    let addr = serve(Arc::clone(&gateway.state)).await;

    let at = Utc::now();
    let promise = |title: &str, numbers: &[u64]| NewPromise {
        owner: person.clone(),
        agent_id: agent.clone(),
        title: title.into(),
        body: "Ready to ship.".into(),
        open: None,
        importance: Importance::Normal,
        condition: Condition::Prs {
            repo: "acme/web".into(),
            numbers: numbers.to_vec(),
        },
        target: None,
        at,
        expires_at: at + TimeDelta::hours(72),
    };
    let made = |m: Made| match m {
        Made::New(p) => *p,
        other => panic!("not made: {other:?}"),
    };
    let merged = made(
        store
            .make(&promise("All merged", &[412, 413]), MAX_WAITING, ROOMY)
            .await
            .unwrap(),
    );
    let dropped = made(
        store
            .make(&promise("Called off", &[414]), MAX_WAITING, ROOMY)
            .await
            .unwrap(),
    );
    let get = reqwest::Method::GET;
    let post = reqwest::Method::POST;

    // Only its person sees it, or calls it off.
    let (status, mine) = call(addr, &token, get.clone(), "/api/desk/promises").await;
    assert_eq!(status, 200, "{mine}");
    let listed = mine["promises"].as_array().unwrap();
    assert_eq!(listed.len(), 2);
    let all_merged = listed
        .iter()
        .find(|p| p["title"] == "All merged")
        .expect("listed");
    assert_eq!(
        (&all_merged["condition"], &all_merged["state"]),
        (
            &json!({ "prs": { "repo": "acme/web", "numbers": [412, 413] } }),
            &json!("waiting")
        )
    );
    let (_, others) = call(addr, &theirs, get.clone(), "/api/desk/promises").await;
    assert_eq!(others["promises"], json!([]));
    let cancel = |id: uuid::Uuid| format!("/api/desk/promises/{id}/cancel");
    let (status, _) = call(addr, &theirs, post.clone(), &cancel(dropped.id)).await;
    assert_eq!(status, 404, "another person can't call it off");
    let (status, cancelled) = call(addr, &token, post.clone(), &cancel(dropped.id)).await;
    assert_eq!(status, 200, "{cancelled}");
    assert_eq!(cancelled["promise"]["state"], json!("cancelled"));

    // GitHub says both merged: it is told once, where they talk to the agent.
    Poller::new(
        Arc::clone(&store),
        Arc::clone(&gateway.state.registry),
        Arc::new(Merged),
    )
    .pass()
    .await
    .unwrap();
    let told = store.promise(&person, merged.id).await.unwrap().unwrap();
    assert_eq!(told.state, PromiseState::Told);
    let notice_id = told.notice_id.expect("told with a notification");
    let [notice] = store
        .states(&person, &[notice_id])
        .await
        .unwrap()
        .try_into()
        .unwrap();
    assert_eq!((notice.title.as_str(), notice.held), ("All merged", None));
    let dm = scout
        .sessions
        .find(DESK_CHANNEL, &person)
        .unwrap()
        .expect("their conversation with the agent");
    let dm = scout.sessions.get(&dm.id).unwrap().expect("its messages");
    let marks: Vec<_> = dm
        .messages
        .iter()
        .filter_map(|m| m.desk.as_ref())
        .filter(|d| d.delivery == Some(DeliveryKind::Notification))
        .collect();
    let [mark] = marks.try_into().unwrap();
    let shown = mark.notification.as_ref().unwrap();
    assert_eq!(shown.id, notice_id);
    assert!(shown.body.contains("Ready to ship."));
    assert_eq!(
        store
            .promise(&person, dropped.id)
            .await
            .unwrap()
            .unwrap()
            .state,
        PromiseState::Cancelled,
        "a promise called off is never told"
    );

    let (_, listed) = call(addr, &token, get, "/api/desk/promises").await;
    assert_eq!(
        listed["promises"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["state"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["told", "cancelled"]
    );
}
