//! `GET`/`PUT /api/agents/{id}/sentinel-asks`: everyone the agent is listed
//! to sees whether it acts on its own; its owner and admins flip it, as does
//! the hub's own token, and read what it did on its own. Anyone it isn't
//! listed to finds no agent.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Method, Request, StatusCode};
use serde_json::{json, Value};

use workforce_common::admin::AuditOutcome;
use workforce_common::settings::{AccessMode, AgentAccessConfig, AgentConfig, WorkforceConfig};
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
    /// Lists the agent to its owner alone, so the outsider no longer sees it.
    fn listed_to_its_owner_alone(&self) {
        self.gateway.state.access_gate.upsert(
            "scout".into(),
            AgentAccessConfig {
                mode: AccessMode::Allowlist,
                allow: vec![self.owner.id.to_string()],
                ..Default::default()
            },
        );
    }

    async fn call(&self, method: Method, bearer: &str, body: Option<Value>) -> (StatusCode, Value) {
        self.call_at(PATH, method, bearer, body).await
    }

    async fn call_at(
        &self,
        path: &str,
        method: Method,
        bearer: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header(header::AUTHORIZATION, format!("Bearer {bearer}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
            .unwrap();
        let (status, _, text) = send(router(Arc::clone(&self.gateway.state)), request).await;
        (status, serde_json::from_str(&text).unwrap_or(Value::Null))
    }
}

#[tokio::test]
async fn its_owner_and_an_admin_flip_it_and_no_one_else_does() {
    let fx = fixture().await;
    let owner = token_for(&fx.owner);

    let (status, shown) = fx.call(Method::GET, &owner, None).await;
    assert_eq!(status, StatusCode::OK, "{shown}");
    assert_eq!(shown["asks"], "dangerous");
    assert_eq!(shown["can_change"], true);
    assert_eq!(shown["never"].as_array().unwrap().len(), 6);
    assert!(shown["still_asked_by"].is_array());

    let outsider = token_for(&fx.outsider);
    let (status, _) = fx
        .call(Method::PUT, &outsider, Some(json!({"asks": "risky"})))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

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

/// Where an ask from its jobs and monitors opens is shown beside what it
/// asks, set on its own by its owner, and refused to anyone else; a body
/// that changes nothing is refused.
#[tokio::test]
async fn its_owner_sets_where_its_asks_open_and_what_it_asks_is_kept() {
    let fx = fixture().await;
    let owner = token_for(&fx.owner);

    let (_, shown) = fx.call(Method::GET, &owner, None).await;
    assert_eq!(shown["asks_in"], "boss");

    let (status, _) = fx
        .call(
            Method::PUT,
            &token_for(&fx.outsider),
            Some(json!({"asks_in": "agent"})),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, _) = fx
        .call(Method::PUT, &owner, Some(json!({"asks": "risky"})))
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = fx
        .call(Method::PUT, &owner, Some(json!({"asks_in": "agent"})))
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (_, shown) = fx.call(Method::GET, &owner, None).await;
    assert_eq!(
        (&shown["asks"], &shown["asks_in"]),
        (&json!("risky"), &json!("agent"))
    );

    let (status, said) = fx.call(Method::PUT, &owner, Some(json!({}))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{said}");
    let (status, _) = fx
        .call(Method::PUT, &owner, Some(json!({"asks_in": "slack"})))
        .await;
    assert!(status.is_client_error(), "{status}");
    let (_, shown) = fx.call(Method::GET, &owner, None).await;
    assert_eq!(shown["asks_in"], "agent");
}

#[tokio::test]
async fn its_owner_and_an_admin_read_what_it_did_on_its_own_and_no_one_else_does() {
    let fx = fixture().await;
    let scout = fx.gateway.state.registry.get("scout").unwrap();
    let detail = json!({"signal": "`web.fetch` would send to docs.example", "read": "web.search", "session": "desk:s1"});
    scout
        .telemetry_store
        .record_audit(
            "scout",
            workforce_hub::sentinel_asks::RAN_ON_ITS_OWN,
            "web.fetch",
            Some(&detail.to_string()),
            AuditOutcome::Success,
        )
        .unwrap();
    let ran = format!("{PATH}/ran");

    for bearer in [token_for(&fx.owner), fx.gateway.admin_token()] {
        let (status, page) = fx.call_at(&ran, Method::GET, &bearer, None).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        let [row] = page["rows"].as_array().unwrap().as_slice() else {
            panic!("one call: {page}")
        };
        assert_eq!(row["tool"], "web.fetch");
        assert_eq!(row["signal"], "`web.fetch` would send to docs.example");
        assert_eq!(row["read"], "web.search");
        assert!(row["at"].is_string() && row["id"].is_string(), "{row}");
        assert!(row.get("session").is_none(), "{row}");
        assert_eq!(page["next"], Value::Null);
    }

    let outsider = token_for(&fx.outsider);
    let (status, _) = fx.call_at(&ran, Method::GET, &outsider, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "listed to them, not theirs");
    fx.listed_to_its_owner_alone();
    let (status, _) = fx.call_at(&ran, Method::GET, &outsider, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = fx
        .call_at(
            &format!("{ran}?before=soon"),
            Method::GET,
            &token_for(&fx.owner),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn everyone_it_is_listed_to_sees_it_and_only_its_owner_or_an_admin_flips_it() {
    let fx = fixture().await;
    let outsider = token_for(&fx.outsider);

    let (status, shown) = fx.call(Method::GET, &outsider, None).await;
    assert_eq!(status, StatusCode::OK, "{shown}");
    assert_eq!(shown["asks"], "dangerous");
    assert_eq!(shown["can_change"], false);
    assert_eq!(shown["never"].as_array().unwrap().len(), 6);
    assert_eq!(shown["still_asked_by"], json!([]));
    let (status, refused) = fx
        .call(Method::PUT, &outsider, Some(json!({"asks": "risky"})))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{refused}");
    let (_, shown) = fx.call(Method::GET, &token_for(&fx.owner), None).await;
    assert_eq!(shown["asks"], "dangerous", "a refused flip changes nothing");

    fx.listed_to_its_owner_alone();
    let (status, _) = fx.call(Method::GET, &outsider, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = fx
        .call(Method::PUT, &outsider, Some(json!({"asks": "risky"})))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, shown) = fx.call(Method::GET, &token_for(&fx.owner), None).await;
    assert_eq!(status, StatusCode::OK, "{shown}");
    assert_eq!(shown["can_change"], true);
}
