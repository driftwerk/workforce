//! A session's turns run as its owner: whoever may see a session may stop
//! its turn, and only the owner may run one in it.

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use workforce_identity::types::{Identity, IdentityRole};

use workforce_hub::gateway::router;

use crate::support::{agent_on_mock_llm, agent_service, send, token_for, Gateway, GATEWAY_TOKEN};

fn post(path: &str, bearer: &str) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri(path)
        .header(header::AUTHORIZATION, format!("Bearer {bearer}"))
        .body(Body::empty())
        .unwrap()
}

#[tokio::test]
async fn an_administrator_stops_but_never_runs_a_turn_in_anothers_session() {
    let data = tempfile::tempdir().unwrap();
    let service = agent_service(data.path()).await;
    let gateway = Gateway::new(vec![("default", service.clone())], None);
    let alice = Identity::new("Alice", IdentityRole::Member);
    let bob = Identity::new("Bob", IdentityRole::Member);
    let mut session = service
        .sessions
        .get_or_create("rest", &alice.id.to_string(), "default")
        .unwrap();
    let message_id = session.add_user_message("what is in my notes?", None);
    session.add_assistant_message("three things", 0);
    service.sessions.save(&session).unwrap();
    let call = |action: String, bearer: String| {
        let app = router(gateway.state.clone());
        async move { send(app, post(&action, &bearer)).await }
    };
    let retry = format!("/api/sessions/{}/messages/{message_id}/retry", session.id);
    let stop = format!("/api/sessions/{}/stop", session.id);

    for admin in [gateway.admin_token(), GATEWAY_TOKEN.to_string()] {
        let (status, _, text) = call(retry.clone(), admin.clone()).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{text}");
        let (status, _, text) = call(stop.clone(), admin).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert!(
            text.contains("\"stopped\":false"),
            "no turn was live: {text}"
        );
    }
    for action in [&retry, &stop] {
        let (status, _, text) = call(action.clone(), token_for(&bob)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{action}: {text}");
    }
    let (status, _, text) = call(stop, token_for(&alice)).await;
    assert_eq!(status, StatusCode::OK, "the owner stops their own: {text}");

    let kept = service.sessions.get(&session.id).unwrap().unwrap();
    assert_eq!(
        kept.messages.len(),
        session.messages.len(),
        "no refused retry truncated the owner's history"
    );
}

/// A command that ran is never kept, so one kept in a conversation was
/// words to the agent; retried, it is words again.
#[tokio::test]
async fn a_retried_message_runs_no_command() {
    let data = tempfile::tempdir().unwrap();
    let (service, llm) = agent_on_mock_llm(data.path()).await;
    // A retry isn't streamed, unlike the turns that mock answers.
    wiremock::Mock::given(wiremock::matchers::path("/v1/chat/completions"))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "c1", "object": "chat.completion", "model": "mock",
                "choices": [{"index": 0, "finish_reason": "stop",
                             "message": {"role": "assistant", "content": "done"}}],
                "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}
            })),
        )
        .with_priority(1)
        .mount(&llm)
        .await;
    let gateway = Gateway::new(vec![("default", service.clone())], None);
    let alice = Identity::new("Alice", IdentityRole::Member);
    let mut session = service
        .sessions
        .get_or_create("rest", &alice.id.to_string(), "default")
        .unwrap();
    let message_id = session.add_user_message("cmd: help", None);
    service.sessions.save(&session).unwrap();

    let retry = format!("/api/sessions/{}/messages/{message_id}/retry", session.id);
    let app = router(gateway.state.clone());
    let (status, _, text) = send(app, post(&retry, &token_for(&alice))).await;

    assert_eq!(status, StatusCode::OK, "{text}");
    assert!(text.contains("done"), "the agent answered: {text}");
    let asked = llm.received_requests().await.unwrap();
    let given = asked.iter().any(|request| {
        let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
        body["messages"].as_array().unwrap().iter().any(|message| {
            message["role"] == "user" && message["content"].to_string().contains("cmd: help")
        })
    });
    assert!(given, "the agent was given it as words");
}
