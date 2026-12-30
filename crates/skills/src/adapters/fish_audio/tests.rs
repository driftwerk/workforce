use serde_json::{json, Value};
use wiremock::matchers::{body_partial_json, header, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};
use workforce_agent::runner::CURRENT_AGENT_ID;
use workforce_agent::tools::image_gen::parse_generated_images;
use workforce_agent::tools::ToolResult;

use super::*;
use crate::adapters::media::account::{Access, Net};
use crate::adapters::media::ledger::{Ledger, OnDisk, LEDGER};
use crate::adapters::media::tools::{tool_names, MediaSkill};
use crate::adapters::test_support::{assert_read_write_partition, fresh_agent_id, People};

const KEY: &str = "fake-fish-key";

async fn provider(speech_ids: &[&str]) -> MockServer {
    let server = MockServer::start().await;
    listing(&server, speech_ids, None).await;
    server
}

fn listed(ids: &[&str]) -> ResponseTemplate {
    let speech = ids.iter().map(|id| {
        json!({ "id": format!("fish-audio/{id}"), "name": id, "architecture": { "output_modalities": ["speech"] } })
    });
    let heard = json!({ "id": "fish-audio/transcribe-9", "architecture": { "output_modalities": ["text"] } });
    let data: Vec<Value> = speech.chain([heard]).collect();
    ResponseTemplate::new(200).set_body_json(json!({ "data": data }))
}

async fn listing(server: &MockServer, ids: &[&str], times: Option<u64>) {
    let answer = Mock::given(path("/compat/v1/models")).respond_with(listed(ids));
    match times {
        Some(times) => answer.up_to_n_times(times).mount(server).await,
        None => answer.mount(server).await,
    }
}

fn skill(server: &MockServer) -> MediaSkill {
    let store = People::new(&[
        ("skills/fish_audio/workspaces/main/api_key", KEY),
        ("skills/fish_audio/workspaces/main/speech_model", "s9"),
    ]);
    MediaSkill::with_store(&CONNECTOR, store, None, Net::fake(&server.uri()).unwrap())
}

async fn call(skill: &MediaSkill, tool: &str, input: Value) -> ToolResult {
    let tool = skill
        .tools()
        .into_iter()
        .find(|t| t.name() == tool)
        .unwrap();
    let paid = tempfile::tempdir().unwrap();
    let ledger = std::sync::Arc::new(OnDisk::at(paid.path()));
    CURRENT_AGENT_ID
        .scope(
            fresh_agent_id("fish"),
            LEDGER.scope(ledger, tool.execute(input)),
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn speech_is_sent_with_the_accounts_model_and_kept() {
    let server = provider(&["s9"]).await;
    Mock::given(method("POST"))
        .and(path("/v1/tts"))
        .and(header("authorization", format!("Bearer {KEY}").as_str()))
        .and(header("model", "s9"))
        .and(body_partial_json(
            json!({ "text": "Hi", "reference_id": "voice1", "format": "mp3" }),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(&b"ID3\x04fish"[..]))
        .expect(1)
        .mount(&server)
        .await;
    let input = json!({ "text": "Hi", "voice_id": "voice1" });
    let made = call(&skill(&server), "fish_audio.speech", input).await;
    assert!(made.success, "{:?}", made.error);
    assert_eq!(made.output["model"], "s9");
    assert_eq!(parse_generated_images(&made.output).len(), 1);
}

#[tokio::test]
async fn a_model_fish_does_not_list_is_never_sent_as_it_would_be_billed_as_another() {
    let server = provider(&["s9"]).await;
    let input = json!({ "text": "Hi", "model": "s9-fre" });
    let refused = call(&skill(&server), "fish_audio.speech", input).await;
    let said = refused.error.unwrap_or_default();
    assert!(
        said.contains("nothing was sent") && said.contains("s9"),
        "{said}"
    );
    let sent = server.received_requests().await.unwrap();
    assert!(sent.iter().all(|r| r.url.path() != "/v1/tts"));
}

#[tokio::test]
async fn a_model_released_after_the_list_was_read_is_found() {
    let server = MockServer::start().await;
    listing(&server, &["s9"], Some(1)).await;
    listing(&server, &["s9", "s10"], None).await;
    Mock::given(path("/v1/tts"))
        .and(header("model", "s10"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(&b"ID3\x04fish"[..]))
        .expect(1)
        .mount(&server)
        .await;
    let skill = skill(&server);
    let before = call(&skill, "fish_audio.models", json!({})).await;
    assert_eq!(before.output["models"].as_array().unwrap().len(), 1);
    let input = json!({ "text": "Hi", "model": "s10" });
    let made = call(&skill, "fish_audio.speech", input).await;
    assert!(made.success, "{:?}", made.error);
}

/// It may be billed as another once it is retired. The agent hears of it in
/// this connector's words, and not in the provider's.
#[tokio::test]
async fn a_deprecated_model_is_said_to_be() {
    let server = MockServer::start().await;
    let model = |id: &str, description: &str| {
        json!({
            "id": format!("fish-audio/{id}"), "description": description,
            "architecture": { "output_modalities": ["speech"] },
        })
    };
    let data = json!([
        model(
            "s1",
            "Deprecated, retiring soon; billed as another after that."
        ),
        model("s2-free", "Deprecated: served with another."),
        model("s3", "The newest. Replaces the Deprecated ones."),
    ]);
    Mock::given(path("/compat/v1/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "data": data })))
        .mount(&server)
        .await;
    let listed = call(&skill(&server), "fish_audio.models", json!({})).await;
    let models = &listed.output["models"];
    assert_eq!(models[0]["note"], "Deprecated by Fish Audio");
    assert_eq!(models[1]["note"], "Deprecated by Fish Audio");
    assert!(models[2].get("note").is_none(), "{models}");
    let said = listed.output.to_string();
    assert!(!said.contains("billed as another"), "{said}");
}

/// It would be billed as another one, so a list read earlier won't do.
#[tokio::test]
async fn a_model_retired_since_the_list_was_read_is_not_sent() {
    for now in [ResponseTemplate::new(500), listed(&["s10"])] {
        let server = MockServer::start().await;
        listing(&server, &["s9"], Some(1)).await;
        Mock::given(path("/compat/v1/models"))
            .respond_with(now)
            .mount(&server)
            .await;
        let skill = skill(&server);
        let before = call(&skill, "fish_audio.models", json!({})).await;
        assert_eq!(before.output["models"][0]["id"], "s9");
        let refused = call(&skill, "fish_audio.speech", json!({ "text": "Hi" })).await;
        let said = refused.error.unwrap_or_default();
        assert!(said.contains("nothing was sent"), "{said}");
        let sent = server.received_requests().await.unwrap();
        assert!(sent.iter().all(|r| r.url.path() != "/v1/tts"));
    }
}

#[tokio::test]
async fn an_empty_balance_is_said() {
    let server = provider(&["s9"]).await;
    Mock::given(path("/v1/tts"))
        .respond_with(
            ResponseTemplate::new(402)
                .set_body_json(json!({ "status": 402, "message": "Insufficient balance" })),
        )
        .mount(&server)
        .await;
    let refused = call(
        &skill(&server),
        "fish_audio.speech",
        json!({ "text": "Hi" }),
    )
    .await;
    assert!(refused.error.unwrap_or_default().contains("no credit left"));
}

#[tokio::test]
async fn voices_are_searched_and_paged() {
    let server = provider(&["s9"]).await;
    Mock::given(path("/model"))
        .and(query_param("title", "narrator"))
        .and(query_param("self", "true"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "items": [{ "_id": "v1", "title": "Narrator" }], "has_more": true,
        })))
        .mount(&server)
        .await;
    let input = json!({ "search": "narrator", "mine": true });
    let found = call(&skill(&server), "fish_audio.voices", input)
        .await
        .output;
    assert_eq!(found["voices"][0]["voice_id"], "v1");
    assert_eq!(found["next_page"], 2);
}

#[tokio::test]
async fn a_key_is_checked_for_free_and_must_be_able_to_speak() {
    for (status, body, works) in [
        (
            200,
            json!({ "effective_scopes": [], "masked_key": "x" }),
            true,
        ),
        (200, json!({ "effective_scopes": ["tts:write"] }), true),
        (200, json!({ "effective_scopes": ["models:read"] }), false),
        (401, json!({ "message": "invalid" }), false),
    ] {
        let server = MockServer::start().await;
        Mock::given(path("/apikey/self"))
            .respond_with(ResponseTemplate::new(status).set_body_json(body))
            .mount(&server)
            .await;
        let net = Net::fake(&server.uri()).unwrap();
        let access = Access::given(&SERVICE, KEY, None, net).unwrap();
        assert_eq!((SERVICE.check)(&access).await.is_ok(), works);
    }
}

#[test]
fn every_tool_is_defined_and_sorted() {
    assert_read_write_partition(tool_names(&CONNECTOR), READ_TOOLS, WRITE_TOOLS);
    assert!(definition().validate().is_ok());
}

/// Spelling out what Fish would use anyway is the same request; a value of
/// one's own is another.
#[tokio::test]
async fn naming_a_usual_value_sends_nothing_more() {
    let server = provider(&["s9"]).await;
    Mock::given(method("POST"))
        .and(path("/v1/tts"))
        .respond_with(ResponseTemplate::new(500))
        .expect(2)
        .mount(&server)
        .await;
    let skill = skill(&server);
    let tools = skill.tools();
    let speech = tools.iter().find(|t| t.name() == "fish_audio.speech");
    let speech = speech.unwrap();
    let paid = tempfile::tempdir().unwrap();
    let ledger: std::sync::Arc<dyn Ledger> = std::sync::Arc::new(OnDisk::at(paid.path()));
    let agent = fresh_agent_id("fish");
    let ask = |also: Value| {
        let mut input = json!({ "text": "Hi", "voice_id": "voice1" });
        for (key, value) in also.as_object().unwrap() {
            input[key] = value.clone();
        }
        let doing = LEDGER.scope(ledger.clone(), speech.execute(input));
        CURRENT_AGENT_ID.scope(agent.clone(), doing)
    };
    let said = |result: ToolResult| result.error.expect("refused or failed");
    assert!(said(ask(json!({})).await.unwrap()).contains("may have been made"));
    for usual in [
        json!({ "format": "mp3" }),
        json!({ "speed": 1 }),
        json!({ "speed": 1.0 }),
        json!({ "temperature": 0.7 }),
        json!({ "format": "mp3", "speed": 1, "temperature": 0.7, "model": "s9" }),
    ] {
        let again = said(ask(usual.clone()).await.unwrap());
        assert!(again.contains("wasn't sent again"), "{usual}: {again}");
    }
    // One it would pass over unseen is refused, and not sent as another.
    for wrong in [
        json!({ "speed": "1" }),
        json!({ "format": 3 }),
        json!({ "voice_id": 7 }),
    ] {
        let refused = said(ask(wrong.clone()).await.unwrap());
        assert!(refused.contains("nothing was sent"), "{wrong}: {refused}");
    }
    let other = said(ask(json!({ "format": "wav" })).await.unwrap());
    assert!(!other.contains("wasn't sent again"), "{other}");
}
