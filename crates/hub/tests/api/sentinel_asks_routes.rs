//! `GET`/`PUT /api/agents/{id}/sentinel-asks`: its owner and admins see and
//! flip whether the agent acts on its own, as does the hub's own token;
//! anyone else finds no agent.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Method, Request, StatusCode};
use serde_json::{json, Value};

use workforce_common::settings::{AgentConfig, WorkforceConfig};
use workforce_hub::gateway::router;
use workforce_hub::serve::{AgentService, Compose as _};
use workforce_identity::types::{Identity, IdentityRole};

use crate::support::{send, token_for, Gateway, GATEWAY_TOKEN};

const PATH: &str = "/api/agents/scout/sentinel-asks";

struct Fixture {
    gateway: Gateway,
    owner: Identity,
    outsider: Identity,
    _data: tempfile::TempDir,
}

async fn fixture() -> Fixture {
    let data = tempfile::tempdir().unwrap();
    let owner = Identity::new("Owner", IdentityRole::Member);
    let outsider = Identity::new("Outsider", IdentityRole::Member);
    let mut config = WorkforceConfig::default();
    config.hub.data_dir = data.path().to_string_lossy().to_string();
    config.memory.db_path = data.path().join("memory.db").to_string_lossy().into_owned();
    config.llm.api_key = Some("test-key".into());
    config.agents.push(AgentConfig {
        id: "scout".into(),
        default: true,
        owner_id: Some(owner.id.to_string()),
        ..Default::default()
    });
    let service = AgentService::from_config(config, None)
        .await
        .expect("test service");
    let gateway = Gateway::new(vec![("scout", service)], None);
    let identities = gateway.state.identity_store.as_ref().unwrap();
    identities.create(&owner).unwrap();
    identities.create(&outsider).unwrap();
    Fixture {
        gateway,
        owner,
        outsider,
        _data: data,
    }
}

impl Fixture {
    async fn call(&self, method: Method, bearer: &str, body: Option<Value>) -> (StatusCode, Value) {
        let request = Request::builder()
            .method(method)
            .uri(PATH)
            .header(header::AUTHORIZATION, format!("Bearer {bearer}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
            .unwrap();
        let (status, _, text) = send(router(Arc::clone(&self.gateway.state)), request).await;
        (status, serde_json::from_str(&text).unwrap_or(Value::Null))
    }
}

#[tokio::test]
async fn its_owner_and_an_admin_see_and_flip_it_and_no_one_else_does() {
    let fx = fixture().await;
    let owner = token_for(&fx.owner);

    let (status, shown) = fx.call(Method::GET, &owner, None).await;
    assert_eq!(status, StatusCode::OK, "{shown}");
    assert_eq!(shown["asks"], "dangerous");
    assert_eq!(shown["can_change"], true);
    assert_eq!(shown["never"].as_array().unwrap().len(), 6);
    assert!(shown["still_asked_by"].is_array());

    let outsider = token_for(&fx.outsider);
    let (status, _) = fx.call(Method::GET, &outsider, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = fx
        .call(Method::PUT, &outsider, Some(json!({"asks": "risky"})))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, _) = fx
        .call(Method::PUT, &owner, Some(json!({"asks": "risky"})))
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (_, shown) = fx.call(Method::GET, &owner, None).await;
    assert_eq!(shown["asks"], "risky");

    let (status, _) = fx
        .call(
            Method::PUT,
            &fx.gateway.admin_token(),
            Some(json!({"asks": "dangerous"})),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (_, shown) = fx.call(Method::GET, &owner, None).await;
    assert_eq!(shown["asks"], "dangerous");

    let (status, _) = fx
        .call(Method::PUT, GATEWAY_TOKEN, Some(json!({"asks": "risky"})))
        .await;
    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "the hub's own token flips it"
    );
    let (_, shown) = fx.call(Method::GET, &owner, None).await;
    assert_eq!(shown["asks"], "risky");

    let (status, _) = fx
        .call(Method::PUT, &owner, Some(json!({"asks": "sometimes"})))
        .await;
    assert!(status.is_client_error(), "{status}");
}
