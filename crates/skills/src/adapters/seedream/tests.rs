use base64::Engine as _;
use serde_json::{json, Value};
use wiremock::matchers::{body_partial_json, header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};
use workforce_agent::runner::{CURRENT_AGENT_ID, CURRENT_USER_ID};
use workforce_agent::tools::image_gen::parse_generated_images;
use workforce_agent::tools::ToolResult;
use workforce_agent::turn_journal::ToolCall;

use super::*;
use crate::adapters::media::account::Net;
use crate::adapters::media::ledger::{OnDisk, LEDGER};
use crate::adapters::media::stage::stage;
use crate::adapters::media::tools::{tool_names, MediaSkill};
use crate::adapters::test_support::{assert_read_write_partition, fresh_agent_id, People};

const PNG: &[u8] = b"\x89PNG\r\nmade by a fake provider";
const ONE: &str = "fake-ark-key-one";
const TWO: &str = "fake-ark-key-two";

struct Fake {
    server: MockServer,
    skill: MediaSkill,
    agent: String,
    paid: tempfile::TempDir,
}

fn b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

impl Fake {
    async fn new() -> Self {
        let server = MockServer::start().await;
        Mock::given(path("/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "data": [
                { "id": "seedream-9", "name": "seedream", "domain": "ImageGeneration", "status": "Published" },
                { "id": "seedream-1", "domain": "ImageGeneration", "status": "Retiring" },
                { "id": "bare-seedream-8" },
                { "id": "seedance-9", "domain": "VideoGeneration" },
                { "id": "painter-3", "domain": "ImageGeneration" },
            ]})))
            .mount(&server)
            .await;
        let store = People::new(&[
            ("skills/seedream/workspaces/studio/api_key", ONE),
            (
                "skills/seedream/workspaces/studio/image_model",
                "seedream-9",
            ),
            ("skills/seedream/workspaces/games/api_key", TWO),
        ]);
        let net = Net::fake(&server.uri()).unwrap();
        Self {
            skill: MediaSkill::with_store(&CONNECTOR, store, None, net),
            server,
            agent: fresh_agent_id("seedream"),
            paid: tempfile::tempdir().unwrap(),
        }
    }

    async fn answers(&self, answer: ResponseTemplate, times: u64) {
        Mock::given(method("POST"))
            .and(path("/images/generations"))
            .respond_with(answer)
            .expect(times)
            .mount(&self.server)
            .await;
    }

    async fn call(&self, tool: &str, input: Value) -> ToolResult {
        let tools = self.skill.tools();
        let tool = tools.iter().find(|t| t.name() == tool).unwrap();
        let run = CURRENT_USER_ID.scope("robin".to_string(), tool.execute(input));
        let run = LEDGER.scope(std::sync::Arc::new(OnDisk::at(self.paid.path())), run);
        CURRENT_AGENT_ID
            .scope(self.agent.clone(), run)
            .await
            .unwrap()
    }

    /// An image `who` has in the conversation, by its artifact id.
    fn photo(&self, who: &str, bytes: &[u8]) -> String {
        let media = Media {
            bytes: bytes.to_vec(),
            mime: "image/png",
        };
        let kept = CURRENT_AGENT_ID.sync_scope(self.agent.clone(), || {
            CURRENT_USER_ID.sync_scope(who.to_string(), || stage("x.photo", "photo", media))
        });
        kept.unwrap().id.as_str().to_string()
    }

    /// The body of the one request that made something.
    async fn sent(&self) -> Value {
        let all = self.server.received_requests().await.unwrap();
        let made: Vec<_> = all.iter().filter(|r| r.method.as_str() == "POST").collect();
        assert_eq!(made.len(), 1);
        serde_json::from_slice(&made[0].body).unwrap()
    }
}

fn made(images: &[&[u8]]) -> ResponseTemplate {
    let data: Vec<Value> = images
        .iter()
        .map(|i| json!({ "b64_json": b64(i) }))
        .collect();
    ResponseTemplate::new(200).set_body_json(json!({ "data": data }))
}

fn ask() -> Value {
    json!({ "workspace": "studio", "prompt": "A red kite over hills" })
}

fn error(result: &ToolResult) -> String {
    assert!(!result.success, "{:?}", result.output);
    result.error.clone().unwrap_or_default()
}

#[test]
fn every_tool_is_sorted() {
    assert_read_write_partition(tool_names(&CONNECTOR), READ_TOOLS, WRITE_TOOLS);
}

#[tokio::test]
async fn an_image_is_made_with_the_accounts_model_and_delivered() {
    let f = Fake::new().await;
    Mock::given(method("POST"))
        .and(path("/images/generations"))
        .and(header("authorization", format!("Bearer {ONE}").as_str()))
        .and(body_partial_json(json!({
            "model": "seedream-9", "response_format": "b64_json", "watermark": false,
        })))
        .respond_with(made(&[PNG]))
        .expect(1)
        .mount(&f.server)
        .await;
    let done = f.call("seedream.image", ask()).await;
    assert!(done.success, "{:?}", done.error);
    let shown = parse_generated_images(&done.output);
    assert_eq!(shown.len(), 1);
    assert_eq!(
        shown[0].filename.as_deref(),
        Some("a-red-kite-over-hills.png")
    );
    assert!(f.sent().await.get("image").is_none());
}

#[tokio::test]
async fn an_edit_carries_the_callers_own_image() {
    let f = Fake::new().await;
    f.answers(made(&[PNG]), 1).await;
    let mine = f.photo("robin", PNG);
    let theirs = f.photo("sam", PNG);

    let mut input = ask();
    input["images"] = json!([theirs]);
    assert!(!f.call("seedream.image", input.clone()).await.success);
    input["images"] = json!([mine]);
    let done = f.call("seedream.image", input).await;
    assert!(done.success, "{:?}", done.error);
    assert_eq!(
        f.sent().await["image"],
        format!("data:image/png;base64,{}", b64(PNG))
    );
}

#[tokio::test]
async fn only_seedreams_image_models_are_listed() {
    let f = Fake::new().await;
    let listed = f
        .call("seedream.models", json!({ "workspace": "studio" }))
        .await
        .output;
    let ids: Vec<&str> = listed["models"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["seedream-9", "seedream-1", "bare-seedream-8"]);
    assert!(listed["models"][1]["about"]
        .as_str()
        .unwrap()
        .contains("retired"));
    assert_eq!(listed["defaults"]["images"], "seedream-9");
}

#[tokio::test]
async fn an_account_with_no_default_is_told_the_models_and_nothing_is_sent() {
    let f = Fake::new().await;
    f.answers(made(&[PNG]), 0).await;
    let mut input = ask();
    input["workspace"] = json!("games");
    let why = error(&f.call("seedream.image", input).await);
    assert!(why.contains("seedream-9"), "{why}");
}

#[tokio::test]
async fn a_set_keeps_what_was_made_and_says_what_was_not() {
    let f = Fake::new().await;
    for (at, bytes) in [
        ("/files/1", PNG),
        ("/files/2", &b"<html>"[..]),
        ("/files/3", PNG),
    ] {
        Mock::given(path(at))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(bytes))
            .mount(&f.server)
            .await;
    }
    let url = |n: u8| json!({ "url": format!("{}/files/{n}", f.server.uri()) });
    let answer = json!({ "data": [
        url(1),
        { "error": { "code": "OutputImageSensitiveContentDetected", "message": format!("not allowed: {ONE}") } },
        url(2),
        url(3),
    ]});
    f.answers(ResponseTemplate::new(200).set_body_json(answer), 1)
        .await;
    let mut input = ask();
    input["set"] = json!(4);
    let done = f.call("seedream.image", input).await;
    assert!(done.success, "{:?}", done.error);
    assert_eq!(parse_generated_images(&done.output).len(), 2);
    let missing = done.output["not_made"].to_string();
    assert_eq!(done.output["not_made"].as_array().unwrap().len(), 2);
    assert!(missing.contains("not allowed") && !missing.contains(ONE));
    for why in done.output["not_made"].as_array().unwrap() {
        let why = why.as_str().unwrap();
        assert!(why.contains("EXTERNAL_UNTRUSTED_CONTENT"), "{why}");
    }
    assert!(
        !missing.contains("/files/"),
        "no address is shown: {missing}"
    );
    let sent = f.sent().await;
    assert_eq!(sent["response_format"], "url");
    assert_eq!(sent["sequential_image_generation"], "auto");
    assert_eq!(sent["sequential_image_generation_options"]["max_images"], 4);
}

#[tokio::test]
async fn a_refusal_is_told_in_its_words_without_the_key() {
    for (status, code) in [(401, "AuthenticationError"), (404, "ModelNotOpen")] {
        let f = Fake::new().await;
        let body = json!({ "error": { "code": code, "message": format!("no: {ONE}") } });
        f.answers(ResponseTemplate::new(status).set_body_json(body), 1)
            .await;
        let done = f.call("seedream.image", ask()).await;
        let why = error(&done);
        assert!(why.contains("no: [hidden]") && !why.contains(ONE), "{why}");
        assert!(done.rate_limited.is_none());
    }
}

#[tokio::test]
async fn a_busy_provider_is_a_rate_limit_and_a_limit_the_person_set_is_not() {
    for (code, limited) in [("ServerOverloaded", true), ("SetLimitExceeded", false)] {
        let f = Fake::new().await;
        let body = json!({ "error": { "code": code, "message": "limit" } });
        f.answers(ResponseTemplate::new(429).set_body_json(body), 1)
            .await;
        let done = f.call("seedream.image", ask()).await;
        assert!(!done.success);
        assert_eq!(done.rate_limited.is_some(), limited, "{code}");
    }
}

#[tokio::test]
async fn a_server_error_is_never_sent_again_by_itself() {
    let f = Fake::new().await;
    f.answers(ResponseTemplate::new(500), 1).await;
    assert!(error(&f.call("seedream.image", ask()).await).contains("may have been made"));
    // Nor when it says what it would have used anyway.
    for (key, value) in [
        ("prompt", ask()["prompt"].clone()),
        ("watermark", json!(false)),
        ("set", json!(1)),
    ] {
        let mut same = ask();
        same[key] = value;
        let again = error(&f.call("seedream.image", same).await);
        assert!(again.contains("wasn't sent again"), "{key}: {again}");
    }
}

/// An image is compared by what it is, and not by the id it goes by here.
#[tokio::test]
async fn a_request_is_told_from_others_by_what_is_sent() {
    let f = Fake::new().await;
    f.answers(ResponseTemplate::new(500), 4).await;
    let with = |key: &str, value: Value| {
        let mut input = ask();
        input[key] = value;
        input
    };
    let of = |bytes: &[u8]| with("images", json!([f.photo("robin", bytes)]));
    let other: &[u8] = b"\x89PNG\r\nanother picture";
    for (input, sent) in [
        (of(PNG), true),
        (of(PNG), false),
        (of(other), true),
        (with("size", json!("4K")), true),
        (with("prompt", json!("A red kite\nover hills")), true),
        (with("prompt", json!("A red  kite\nover hills ")), false),
    ] {
        let said = error(&f.call("seedream.image", input.clone()).await);
        let wanted = match sent {
            true => "may have been made",
            false => "wasn't sent again",
        };
        assert!(said.contains(wanted), "{input}: {said}");
    }
    for (key, value) in [
        ("set", json!("2")),
        ("watermark", json!("true")),
        ("size", json!(2048)),
        ("images", json!([{ "artifact_id": "art_1" }])),
    ] {
        let refused = error(&f.call("seedream.image", with(key, value)).await);
        assert!(refused.contains("nothing was sent"), "{key}: {refused}");
    }
}

/// Codex waits ten minutes for a coding round's call: enough for one image,
/// and not for a set.
#[tokio::test]
async fn a_set_is_not_sent_for_a_caller_that_gives_up_before_it_could_be_made() {
    let f = Fake::new().await;
    f.answers(made(&[PNG]), 1).await;
    let within = |input: Value| {
        ToolCall::new(None, input.clone())
            .given_up_after(Duration::from_secs(600))
            .scope(f.call("seedream.image", input))
    };
    let mut set = ask();
    set["set"] = json!(4);
    let refused = within(set).await;
    assert!(error(&refused).contains("nothing was sent"));
    let one = within(ask()).await;
    assert!(one.success, "{:?}", one.error);
}
