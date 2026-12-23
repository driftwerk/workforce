//! Desk's local agent as Desk's helper makes it: written to the config with
//! no owner, then given the computer's owner through the admin token. The
//! owner's paired Desk, never admin, reaches it through every per-agent
//! route only once it is theirs; another person's device never does. Its
//! switch follows the roster instead: every device it is listed to sees it,
//! and only its owner flips it.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{json, Value};
use workforce_identity::store::IdentityStore as _;
use workforce_identity::types::{Identity, IdentityRole};

use super::GatewayState;
use crate::remote_mcp::testing::{fixture_with_devices, pair_device, Fixture};
use crate::serve::{AgentService, Compose as _};

const DESK: &str = "desk";

/// The gateway's per-agent routes Desk calls by its paired device, each
/// gated on the caller reaching the agent.
const GATED: [&str; 15] = [
    "/api/agents/desk",
    "/api/agents/desk/reminders",
    "/api/agents/desk/tools",
    "/api/agents/desk/stats",
    "/api/agents/desk/heartbeat",
    "/api/agents/desk/settings",
    "/api/agents/desk/logins",
    "/api/agents/desk/memory/files",
    "/api/agents/desk/memory/tasks",
    "/api/agents/desk/memory/stats",
    "/api/agents/desk/memory/summary",
    "/api/agents/desk/slack",
    "/api/agents/desk/config",
    "/api/agents/desk/config/revisions",
    "/api/agents/desk/config/revisions/1",
];

/// A Desk hub: its local agent with no owner, the computer's owner (a
/// system admin, as Desk's helper makes them) and another person, each with
/// a Desk paired as pairing pairs one. Returns the hub, the owner's id and
/// each one's device bearer.
async fn desk_hub() -> (Arc<GatewayState>, String, [String; 2]) {
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = workforce_common::settings::WorkforceConfig::default();
    cfg.hub.data_dir = tmp.path().to_string_lossy().to_string();
    cfg.memory.db_path = tmp.path().join("memory.db").to_string_lossy().into_owned();
    cfg.llm.api_key = Some("test-key".into());
    cfg.agents = vec![workforce_common::settings::AgentConfig {
        id: DESK.into(),
        name: Some("Desk".into()),
        default: true,
        ..Default::default()
    }];
    std::mem::forget(tmp);
    let service = AgentService::from_config_with_scheduler(cfg, None)
        .await
        .unwrap()
        .0;
    let (fx, devices) = fixture_with_devices(false);
    let mut people = [
        Identity::new("Owner", IdentityRole::SystemAdmin),
        Identity::new("Other", IdentityRole::Member),
    ];
    let owner = people[0].id.to_string();
    let bearers = people.each_mut().map(|person| {
        fx.identities.create(person).unwrap();
        let (mut device, bearer) = pair_device(&fx, &devices, person, "Desk");
        device.scopes = crate::jwt::device_scopes();
        workforce_pairing::PairingStore::register_device(devices.as_ref(), &device).unwrap();
        bearer
    });
    let Fixture { state, .. } = fx;
    let state = Arc::new(GatewayState {
        registry: Arc::new(crate::agent_registry::AgentRegistry::from_parts(
            [(DESK.to_string(), service)].into(),
            DESK.to_string(),
        )),
        ..Arc::try_unwrap(state)
            .ok()
            .expect("the fixture's only handle")
    });
    (state, owner, bearers)
}

async fn ask(
    state: &Arc<GatewayState>,
    method: &str,
    uri: &str,
    token: &str,
    body: Option<Value>,
) -> StatusCode {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", format!("Bearer {token}"));
    let request = match body {
        Some(body) => request
            .header("content-type", "application/json")
            .body(Body::from(body.to_string())),
        None => request.body(Body::empty()),
    }
    .unwrap();
    crate::desk_attachments::tests::call(state, request).await.0
}

/// Each gated route's answer to `token`.
async fn answers(state: &Arc<GatewayState>, token: &str) -> Vec<(&'static str, StatusCode)> {
    let mut out = Vec::with_capacity(GATED.len());
    for route in GATED {
        out.push((route, ask(state, "GET", route, token, None).await));
    }
    out
}

/// Whether `/api/agents` lists Desk's local agent to `token`.
async fn listed(state: &Arc<GatewayState>, token: &str) -> bool {
    let request = Request::builder()
        .uri("/api/agents")
        .header("authorization", format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap();
    let (status, _, body) = crate::desk_attachments::tests::call(state, request).await;
    assert_eq!(status, StatusCode::OK);
    serde_json::from_slice::<Value>(&body).unwrap()["agents"]
        .as_array()
        .unwrap()
        .iter()
        .any(|agent| agent["id"] == DESK)
}

fn not_found(answers: &[(&'static str, StatusCode)]) -> Vec<&'static str> {
    answers
        .iter()
        .filter(|(_, status)| *status == StatusCode::NOT_FOUND)
        .map(|(route, _)| *route)
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn the_owners_desk_reaches_desks_local_agent_once_it_is_theirs() {
    let (state, owner, [mine, theirs]) = desk_hub().await;

    // Owned by no one, it is out of reach of a device, as any agent is.
    assert_eq!(not_found(&answers(&state, &mine).await), GATED);

    let given = json!({"owner_id": owner, "owner_type": "user"});
    assert_eq!(
        ask(
            &state,
            "PATCH",
            "/api/agents/desk",
            &mine,
            Some(given.clone())
        )
        .await,
        StatusCode::UNAUTHORIZED,
        "a device can't make an agent its own"
    );
    assert_eq!(
        ask(
            &state,
            "PATCH",
            "/api/agents/desk",
            "gateway-token",
            Some(given)
        )
        .await,
        StatusCode::OK
    );

    let reached = answers(&state, &mine).await;
    assert_eq!(not_found(&reached), Vec::<&str>::new(), "{reached:?}");
    for route in [
        "/api/agents/desk",
        "/api/agents/desk/reminders",
        "/api/agents/desk/config",
    ] {
        assert!(
            reached.contains(&(route, StatusCode::OK)),
            "{route}: {reached:?}"
        );
    }

    // Another person's device still can't tell the agent is there.
    assert_eq!(not_found(&answers(&state, &theirs).await), GATED);
}

#[tokio::test(flavor = "multi_thread")]
async fn every_device_desks_local_agent_is_listed_to_sees_its_switch_and_its_owner_alone_flips_it()
{
    const SWITCH: &str = "/api/agents/desk/sentinel-asks";
    let (state, owner, [mine, theirs]) = desk_hub().await;
    let risky = || Some(json!({"asks": "risky"}));

    for token in [&mine, &theirs] {
        assert!(listed(&state, token).await);
        assert_eq!(
            ask(&state, "GET", SWITCH, token, None).await,
            StatusCode::OK
        );
    }
    assert_eq!(
        ask(&state, "PUT", SWITCH, &theirs, risky()).await,
        StatusCode::FORBIDDEN
    );
    let given = json!({"owner_id": owner, "owner_type": "user"});
    assert_eq!(
        ask(
            &state,
            "PATCH",
            "/api/agents/desk",
            "gateway-token",
            Some(given)
        )
        .await,
        StatusCode::OK
    );

    assert!(listed(&state, &theirs).await);
    assert_eq!(
        ask(&state, "GET", SWITCH, &theirs, None).await,
        StatusCode::OK
    );
    assert_eq!(
        ask(&state, "PUT", SWITCH, &theirs, risky()).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        ask(&state, "GET", &format!("{SWITCH}/ran"), &theirs, None).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        ask(&state, "PUT", SWITCH, &mine, risky()).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        ask(&state, "GET", &format!("{SWITCH}/ran"), &mine, None).await,
        StatusCode::OK
    );
}
