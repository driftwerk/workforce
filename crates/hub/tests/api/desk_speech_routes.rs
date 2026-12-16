//! `POST /api/desk/agents/{agent}/speech`: an agent's words as they are to
//! be heard, for whoever may reach the agent, written by its cheap model
//! under the voice rules.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use workforce_hub::agent_registry::AgentRegistry;
use workforce_hub::gateway::{router, GatewayState};
use workforce_hub::serve::Compose as _;
use workforce_identity::sqlite::SqliteIdentityStore;

use crate::support::{send, GatewayParts, GATEWAY_TOKEN};

const SAID: &str = "Release four is out, and the safe library updates are merged.";

/// A hub with `scout`, whose model answers every call with [`SAID`].
async fn hub(data: &std::path::Path) -> (Arc<GatewayState>, wiremock::MockServer) {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "c1", "object": "chat.completion", "model": "mock",
            "choices": [{"index": 0, "message": {"role": "assistant", "content": SAID}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}
        })))
        .mount(&server)
        .await;
    let mut config = workforce_common::settings::WorkforceConfig::default();
    config.hub.data_dir = data.to_string_lossy().to_string();
    config.memory.db_path = data.join("memory.db").to_string_lossy().into_owned();
    config.llm.provider = "ollama".into();
    config.llm.api_key = Some(server.uri());
    config.llm.default_model = "mock".into();
    let scout = workforce_hub::serve::AgentService::from_config(config, None)
        .await
        .unwrap();
    let registry = AgentRegistry::from_parts([("scout".to_string(), scout)].into(), "scout".into());
    let state = GatewayParts::new(
        registry,
        Arc::new(SqliteIdentityStore::in_memory().unwrap()),
        data.join("skills"),
    )
    .state();
    (state, server)
}

async fn ask(
    state: &Arc<GatewayState>,
    agent: &str,
    token: Option<&str>,
    body: Value,
) -> (StatusCode, Value) {
    let request = Request::builder()
        .method("POST")
        .uri(format!("/api/desk/agents/{agent}/speech"))
        .header(header::CONTENT_TYPE, "application/json");
    let request = match token {
        Some(token) => request.header(header::AUTHORIZATION, format!("Bearer {token}")),
        None => request,
    };
    let (status, _, text) = send(
        router(Arc::clone(state)),
        request.body(Body::from(body.to_string())).unwrap(),
    )
    .await;
    (status, serde_json::from_str(&text).unwrap_or(Value::Null))
}

/// What the agent's model was asked to say aloud, past whatever else its
/// service asks it.
async fn asked_to_say(server: &wiremock::MockServer) -> Vec<Value> {
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter_map(|r| serde_json::from_slice::<Value>(&r.body).ok())
        .filter(|body| {
            body["messages"][0]["content"]
                .as_str()
                .is_some_and(|system| system.contains("SAYING IT ALOUD"))
        })
        .collect()
}

fn words(text: &str) -> Value {
    json!({ "text": text, "voice": { "provider": "fish_audio", "model": "s2-pro" } })
}

#[tokio::test]
async fn the_agents_words_come_back_as_they_are_to_be_heard() {
    let data = tempfile::tempdir().unwrap();
    let (state, server) = hub(data.path()).await;
    let (status, body) = ask(
        &state,
        "scout",
        Some(GATEWAY_TOKEN),
        words("Released **v4** (`release/4`); merged #631."),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!({ "speech": SAID }));
    let asked = asked_to_say(&server).await;
    let [asked] = asked.as_slice() else {
        panic!("{asked:?}");
    };
    let system = asked["messages"][0]["content"].as_str().unwrap();
    assert!(system.contains("VOICE MODE ACTIVE"), "{system}");
    assert!(system.contains("Say exact values exactly"), "{system}");
    assert!(
        system.contains("[excited]"),
        "the voice's own directions: {system}"
    );
    assert!(!system.contains("IN BRIEF"), "{system}");
    assert_eq!(
        asked["messages"][1]["content"],
        "Released **v4** (`release/4`); merged #631."
    );
}

#[tokio::test]
async fn a_roundup_asked_for_in_brief_is_said_in_a_few_sentences() {
    let data = tempfile::tempdir().unwrap();
    let (state, server) = hub(data.path()).await;
    let mut roundup = words("Since 09:00: merged #631, #632; CI red on main; 3 tickets moved.");
    roundup["brief"] = json!(true);
    let (status, body) = ask(&state, "scout", Some(GATEWAY_TOKEN), roundup).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let asked = asked_to_say(&server).await;
    let [asked] = asked.as_slice() else {
        panic!("{asked:?}");
    };
    let system = asked["messages"][0]["content"].as_str().unwrap();
    assert!(system.contains("Say exact values exactly"), "{system}");
    assert!(system.contains("IN BRIEF"), "{system}");
}

#[tokio::test]
async fn nothing_is_said_for_no_words_no_agent_or_no_one() {
    let data = tempfile::tempdir().unwrap();
    let (state, server) = hub(data.path()).await;
    let (status, body) = ask(&state, "scout", Some(GATEWAY_TOKEN), words("  ")).await;
    assert_eq!(
        (status, body),
        (
            StatusCode::BAD_REQUEST,
            json!({ "error": "nothing_to_say" })
        )
    );
    let (status, _) = ask(&state, "nobody", Some(GATEWAY_TOKEN), words("Hi.")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = ask(&state, "scout", None, words("Hi.")).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(asked_to_say(&server).await.is_empty());
}
