use serde_json::Value;
use workforce_common::channels::desk::DeskSpeech;

use super::*;
use crate::serve::testing::{chatgpt_service, mock_llm_config, service_on_mock_llm};
use crate::serve::Compose as _;

const EVERY: [Unsaid; 7] = [
    Unsaid::Unreadable,
    Unsaid::NothingToSay,
    Unsaid::NoModel,
    Unsaid::Refused,
    Unsaid::Busy,
    Unsaid::Failed,
    Unsaid::Silent,
];

fn voice(provider: &str, model: Option<&str>) -> DeskSpeech {
    DeskSpeech {
        provider: provider.into(),
        model: model.map(str::to_string),
    }
}

/// The messages each call to `server` was sent, in order.
async fn asked(server: &wiremock::MockServer) -> Vec<Vec<Value>> {
    server
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter_map(|r| serde_json::from_slice::<Value>(&r.body).ok())
        .filter_map(|body| body["messages"].as_array().cloned())
        .collect()
}

#[test]
fn the_words_are_written_by_the_voice_rules_for_the_voice_that_says_them() {
    for (provider, model) in [("kokoro", None), ("fish_audio", Some("s2-pro"))] {
        let said = voice(provider, model);
        let system = system(&said, false);
        assert!(
            system.starts_with(&voice_mode_directive(provider, model, DESK_CHANNEL)),
            "{provider}: {system}"
        );
        assert!(system.ends_with(SAYING), "{provider}");
    }
    assert!(system(&voice("fish_audio", Some("s2-pro")), false).contains("[excited]"));
    assert!(system(&voice("kokoro", None), false).contains("No voice directions"));
}

#[test]
fn words_said_in_brief_are_a_few_sentences_by_the_same_rules() {
    let said = voice("kokoro", None);
    let brief = system(&said, true);
    assert!(brief.starts_with(&system(&said, false)), "{brief}");
    assert!(brief.ends_with(BRIEF), "{brief}");
    assert!(!system(&said, false).contains(BRIEF));
}

#[tokio::test]
async fn the_agents_cheap_model_says_them_again_from_at_most_the_words_said() {
    let dir = tempfile::tempdir().unwrap();
    let (service, server) = service_on_mock_llm(dir.path()).await;
    let long = "a".repeat(SAID_CHARS + 50);
    let spoken = aloud(&service, None, &long, &voice("kokoro", None), false).await;
    assert_eq!(spoken.unwrap(), "done");
    let system = system(&voice("kokoro", None), false);
    let calls = asked(&server).await;
    let said: Vec<_> = calls
        .iter()
        .filter(|m| m[0]["content"].as_str() == Some(system.as_str()))
        .collect();
    let [messages] = said.as_slice() else {
        panic!("{calls:?}");
    };
    assert_eq!(
        messages[1]["content"].as_str().map(|c| c.chars().count()),
        Some(SAID_CHARS)
    );
}

/// A service whose model answers every call with `status` and `body`, tried
/// once, and the server answering for it.
async fn answering(
    dir: &std::path::Path,
    status: u16,
    body: serde_json::Value,
) -> (Arc<AgentService>, wiremock::MockServer) {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let (mut config, _) = mock_llm_config(dir, |_| {}).await;
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(status).set_body_json(body))
        .mount(&server)
        .await;
    config.llm.api_key = Some(server.uri());
    config.llm.retry = Some(workforce_common::settings::RetryConfig {
        max_retries: 0,
        initial_backoff_ms: 1,
        max_backoff_ms: 1,
        retry_overloaded: false,
        retry_rate_limited: false,
        ..Default::default()
    });
    let service = AgentService::from_config(config, None).await.unwrap();
    (service, server)
}

#[tokio::test]
async fn a_model_that_says_nothing_says_nothing_aloud() {
    let dir = tempfile::tempdir().unwrap();
    let (service, _model) = answering(
        dir.path(),
        200,
        serde_json::json!({
            "id": "c1", "object": "chat.completion", "model": "mock",
            "choices": [{"index": 0, "message": {"role": "assistant", "content": "  "}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 10, "completion_tokens": 1, "total_tokens": 11}
        }),
    )
    .await;
    let spoken = aloud(&service, None, "PR merged.", &voice("kokoro", None), false).await;
    assert_eq!(spoken, Err(Unsaid::Silent));
}

#[tokio::test]
async fn a_failed_model_says_why_by_what_its_provider_answered() {
    for (status, why) in [
        (401, Unsaid::Refused),
        (402, Unsaid::Refused),
        (429, Unsaid::Busy),
        (500, Unsaid::Busy),
        (400, Unsaid::Failed),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (service, _model) = answering(
            dir.path(),
            status,
            serde_json::json!({ "error": { "message": "sk-secret refused" } }),
        )
        .await;
        let spoken = aloud(&service, None, "PR merged.", &voice("kokoro", None), false).await;
        assert_eq!(spoken, Err(why), "{status}");
    }
}

#[tokio::test]
async fn a_person_with_no_plan_for_the_model_is_told_so_without_asking_it() {
    let dir = tempfile::tempdir().unwrap();
    let server = wiremock::MockServer::start().await;
    let service = chatgpt_service(dir.path(), &server, |_| {}).await;
    let spoken = aloud(
        &service,
        Some("alice"),
        "PR merged.",
        &voice("kokoro", None),
        false,
    )
    .await;
    assert_eq!(spoken, Err(Unsaid::NoModel));
    assert!(server
        .received_requests()
        .await
        .unwrap_or_default()
        .is_empty());
}

#[test]
fn every_reason_is_listed_once() {
    let place = |unsaid: Unsaid| match unsaid {
        Unsaid::Unreadable => 0,
        Unsaid::NothingToSay => 1,
        Unsaid::NoModel => 2,
        Unsaid::Refused => 3,
        Unsaid::Busy => 4,
        Unsaid::Failed => 5,
        Unsaid::Silent => 6,
    };
    assert!(EVERY.iter().copied().map(place).eq(0..EVERY.len()));
}

#[test]
fn every_reason_has_its_own_code_and_plain_words_desk_can_show() {
    let codes: std::collections::HashSet<_> = EVERY.iter().map(|u| u.code()).collect();
    assert_eq!(codes.len(), EVERY.len());
    for unsaid in EVERY {
        let said = unsaid.said();
        assert!(said.len() <= 200 && said.ends_with('.'), "{said}");
        assert!(
            !said.contains(['_', '{', '}', '`', '\n'])
                && !said.chars().any(|c| c.is_ascii_digit())
                && !said.to_lowercase().contains("hub"),
            "{said}"
        );
        let status = unsaid.status();
        assert!(
            status.is_client_error() || status.is_server_error(),
            "{status}"
        );
        assert!(
            ![401, 403, 404, 408, 429].contains(&status.as_u16()),
            "{unsaid:?} would read as another refusal: {status}"
        );
    }
}

#[tokio::test]
async fn a_reason_answers_with_its_words_and_its_code() {
    for unsaid in EVERY {
        let response = unsaid.into_response();
        assert_eq!(response.status(), unsaid.status());
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap(),
            serde_json::json!({ "error": unsaid.said(), "code": unsaid.code() })
        );
    }
}

#[test]
fn a_model_failure_is_busy_refused_or_failed_by_its_kind() {
    use ErrorKind::*;
    for (kind, why) in [
        (RateLimited, Unsaid::Busy),
        (Overloaded, Unsaid::Busy),
        (ServerError, Unsaid::Busy),
        (Timeout, Unsaid::Busy),
        (FirstTokenTimeout, Unsaid::Busy),
        (StreamStalled, Unsaid::Busy),
        (Auth, Unsaid::Refused),
        (Billing, Unsaid::Refused),
        (SubscriptionUnavailable, Unsaid::Refused),
        (ContextOverflow, Unsaid::Failed),
        (ClientError, Unsaid::Failed),
        (Unsupported, Unsaid::Failed),
        (Unknown, Unsaid::Failed),
    ] {
        assert_eq!(Unsaid::from(kind.clone()), why, "{kind:?}");
    }
}
