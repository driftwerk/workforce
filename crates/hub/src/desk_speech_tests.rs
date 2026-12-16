use serde_json::Value;
use workforce_common::channels::desk::DeskSpeech;

use super::*;
use crate::serve::testing::{mock_llm_config, service_on_mock_llm};
use crate::serve::Compose as _;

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

#[tokio::test]
async fn a_model_that_says_nothing_says_nothing_aloud() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let dir = tempfile::tempdir().unwrap();
    let (mut config, _) = mock_llm_config(dir.path(), |_| {}).await;
    let silent = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "c1", "object": "chat.completion", "model": "mock",
            "choices": [{"index": 0, "message": {"role": "assistant", "content": "  "}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 10, "completion_tokens": 1, "total_tokens": 11}
        })))
        .mount(&silent)
        .await;
    config.llm.api_key = Some(silent.uri());
    let service = AgentService::from_config(config, None).await.unwrap();
    let spoken = aloud(&service, None, "PR merged.", &voice("kokoro", None), false).await;
    assert!(spoken.is_err(), "{spoken:?}");
}
