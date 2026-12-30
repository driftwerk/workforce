use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::Arc;

use base64::Engine as _;
use parking_lot::Mutex;
use serde_json::{json, Value};
use wiremock::matchers::{body_partial_json, header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};
use workforce_agent::artifacts::{
    global_store, ArtifactBody, ArtifactDescriptor, ArtifactHandle, ArtifactId, ArtifactStore,
};
use workforce_agent::runner::{
    ToolInvocation, CURRENT_AGENT_ID, CURRENT_ARTIFACT_STORE, CURRENT_USER_ID,
};
use workforce_agent::tools::image_gen::parse_generated_images;
use workforce_agent::tools::ToolResult;
use workforce_agent::turn_journal::{ends_within, ToolCall, TurnJournal};

use super::*;
use crate::adapters::media::account::Net;
use crate::adapters::media::ledger::{OnDisk, LEDGER};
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
        let run = LEDGER.scope(Arc::new(OnDisk::at(self.paid.path())), run);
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

/// What ByteDance said of an image it wouldn't make.
const WORDS: &str = "not allowed";

/// One image of an answer: at an address that serves `bytes`, or, with
/// none, refused.
async fn one_of(f: &Fake, n: usize, bytes: Option<&[u8]>) -> Value {
    let Some(bytes) = bytes else {
        return json!({ "error": {
            "code": "OutputImageSensitiveContentDetected", "message": format!("{WORDS}: {ONE}"),
        }});
    };
    Mock::given(path(format!("/files/{n}")))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(bytes))
        .mount(&f.server)
        .await;
    json!({ "url": format!("{}/files/{n}", f.server.uri()) })
}

/// The provider answers each request, `times` of them, with `images`.
async fn a_set_of(f: &Fake, images: &[Option<&[u8]>], times: u64) -> Value {
    let mut data = Vec::new();
    for (n, bytes) in images.iter().enumerate() {
        data.push(one_of(f, n, *bytes).await);
    }
    let answer = ResponseTemplate::new(200).set_body_json(json!({ "data": data }));
    f.answers(answer, times).await;
    let mut input = ask();
    input["set"] = json!(images.len().max(2));
    input
}

/// Bytes that are no image, so what was made is lost.
const BROKEN: &[u8] = b"<html>";

#[tokio::test]
async fn a_set_keeps_what_was_made_and_says_which_it_lost_and_which_were_refused() {
    let f = Fake::new().await;
    let input = a_set_of(&f, &[Some(PNG), None, Some(BROKEN), Some(PNG)], 1).await;
    let done = f.call("seedream.image", input.clone()).await;
    assert!(done.success, "{:?}", done.error);
    let shown = parse_generated_images(&done.output);
    let names: Vec<_> = shown.iter().filter_map(|i| i.filename.as_deref()).collect();
    assert_eq!(
        names,
        ["a-red-kite-over-hills-1.png", "a-red-kite-over-hills-4.png"]
    );

    let refused = &done.output["refused"];
    assert_eq!(refused.as_array().unwrap().len(), 1);
    assert_eq!(refused[0]["image"], 2);
    let why = refused[0]["why"].as_str().unwrap();
    assert!(why.contains("EXTERNAL_UNTRUSTED_CONTENT") && why.contains(WORDS));
    let lost = &done.output["lost"];
    assert_eq!(lost.as_array().unwrap().len(), 1);
    assert_eq!(lost[0]["image"], 3);
    let charged = done.output["charged"].as_str().unwrap();
    assert!(charged.contains("charges for every image"), "{charged}");
    let said = done.output.to_string();
    assert!(!said.contains(ONE) && !said.contains("/files/"), "{said}");

    let sent = f.sent().await;
    assert_eq!(sent["response_format"], "url");
    assert_eq!(sent["sequential_image_generation"], "auto");
    assert_eq!(sent["sequential_image_generation_options"]["max_images"], 4);

    // Asked again to fill the gap, all four would be paid for again.
    let again = error(&f.call("seedream.image", input).await);
    assert!(again.contains("wasn't sent again"), "{again}");
}

/// Nothing was paid for that isn't there, so nothing is held.
#[tokio::test]
async fn a_set_that_only_had_refusals_can_be_asked_for_again() {
    let f = Fake::new().await;
    let input = a_set_of(&f, &[Some(PNG), None], 2).await;
    for _ in 0..2 {
        let done = f.call("seedream.image", input.clone()).await;
        assert!(done.success, "{:?}", done.error);
        assert!(done.output.get("lost").is_none() && done.output.get("charged").is_none());
    }
}

/// With no image to show, the one that was paid for is what is told of, and
/// the provider's words about another aren't passed off as this hub's.
#[tokio::test]
async fn a_set_with_nothing_usable_is_held_for_the_image_it_lost() {
    let f = Fake::new().await;
    let input = a_set_of(&f, &[None, Some(BROKEN)], 1).await;
    let why = error(&f.call("seedream.image", input.clone()).await);
    assert!(why.contains("made an image, but none could be"), "{why}");
    assert!(why.contains("may have been made and charged for"), "{why}");
    assert!(!why.contains(WORDS), "{why}");
    let again = error(&f.call("seedream.image", input).await);
    assert!(again.contains("wasn't sent again"), "{again}");
}

/// Keeps so many files and no more.
struct Filling {
    store: Arc<dyn ArtifactStore>,
    room: AtomicUsize,
}

impl ArtifactStore for Filling {
    fn write(
        &self,
        agent: &str,
        descriptor: ArtifactDescriptor,
        body: ArtifactBody,
    ) -> Result<ArtifactHandle> {
        let taken = |room: usize| room.checked_sub(1);
        if self.room.fetch_update(SeqCst, SeqCst, taken).is_err() {
            bail!("the disk is full");
        }
        self.store.write(agent, descriptor, body)
    }

    fn read(&self, agent: &str, id: &ArtifactId) -> Result<ArtifactBody> {
        self.store.read(agent, id)
    }

    fn metadata(&self, agent: &str, id: &ArtifactId) -> Result<Option<ArtifactDescriptor>> {
        self.store.metadata(agent, id)
    }

    fn purge_expired(&self) -> Result<usize> {
        Ok(0)
    }
}

#[tokio::test]
async fn an_image_that_cant_be_kept_loses_no_other() {
    let f = Fake::new().await;
    let input = a_set_of(&f, &[Some(PNG), Some(PNG), Some(PNG)], 1).await;
    let filling: Arc<dyn ArtifactStore> = Arc::new(Filling {
        store: global_store().unwrap(),
        room: AtomicUsize::new(2),
    });
    let done = CURRENT_ARTIFACT_STORE.scope(filling, f.call("seedream.image", input));
    let done = done.await;
    assert!(done.success, "{:?}", done.error);
    assert_eq!(parse_generated_images(&done.output).len(), 2);
    let lost = done.output["lost"].as_array().unwrap();
    assert_eq!(lost.len(), 1);
    assert!(lost[0]["why"]
        .as_str()
        .unwrap()
        .contains("couldn't be kept"));
}

/// A turn's record, by the marks it was given.
#[derive(Default)]
struct Marks(Mutex<Vec<String>>);

#[async_trait::async_trait]
impl TurnJournal for Marks {
    async fn pending(&self, _: &str, _: &str, _: &Value, _: Value) -> Result<()> {
        Ok(())
    }

    async fn checkpoint(&self, _: &str, mark: &str) -> Result<()> {
        self.0.lock().push(mark.to_string());
        Ok(())
    }

    async fn finished(&self, _: &str, _: &ToolInvocation) {}
}

#[tokio::test]
async fn a_turn_resumed_after_a_partial_set_is_told_what_is_missing() {
    let f = Fake::new().await;
    let input = a_set_of(&f, &[Some(PNG), None, Some(BROKEN), Some(PNG)], 1).await;
    let marks = Arc::new(Marks::default());
    let call = ToolCall::new(Some(marks.clone()), input.clone());
    let done = call.scope(f.call("seedream.image", input.clone())).await;
    assert!(done.success, "{:?}", done.error);
    let ids: Vec<&str> = done.output["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|file| file["artifact_id"].as_str().unwrap())
        .collect();

    let marks = marks.0.lock().clone();
    // One as each image was kept, and the end.
    assert_eq!(marks.len(), 3, "{marks:?}");
    let told = |mark: &str| {
        let tools = f.skill.tools();
        let tool = tools.iter().find(|t| t.name() == "seedream.image").unwrap();
        let tool = Arc::clone(tool);
        let (input, mark) = (input.clone(), mark.to_string());
        async move {
            let plan = json!({ "account": "studio" });
            error(&tool.collect(input, plan, Some(mark)).await.unwrap())
        }
    };
    let ended = told(&marks[2]).await;
    assert!(ids.iter().all(|id| ended.contains(id)), "{ended}");
    assert!(ended.contains("isn't complete: 1 more"), "{ended}");
    assert!(ended.contains("refused for a day"), "{ended}");
    assert!(ended.contains("wouldn't make 1 more"), "{ended}");
    // The hub went down with only the first here.
    let midway = told(&marks[0]).await;
    let named = ids.iter().filter(|id| midway.contains(**id)).count();
    assert_eq!(named, 1, "{midway}");
    assert!(midway.contains("The rest may have been made"), "{midway}");
}

/// The person stops the turn with one image here and another on its way.
#[tokio::test]
async fn a_set_stopped_partway_leaves_what_it_kept_in_the_turns_record() {
    let f = Fake::new().await;
    let slow = ResponseTemplate::new(200).set_body_bytes(PNG);
    Mock::given(path("/files/1"))
        .respond_with(slow.set_delay(Duration::from_secs(60)))
        .mount(&f.server)
        .await;
    let input = a_set_of(&f, &[Some(PNG), Some(PNG)], 1).await;
    let marks = Arc::new(Marks::default());
    let call = ToolCall::new(Some(marks.clone()), input.clone());
    let running = call.scope(f.call("seedream.image", input.clone()));
    let one_kept = async {
        while marks.0.lock().is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::select! {
        done = running => panic!("{:?}", done.output),
        () = one_kept => {}
    }
    let marks = marks.0.lock().clone();
    let mark: Value = serde_json::from_str(&marks[0]).unwrap();
    // What a stopped call is closed with names the files under `made`.
    let made = mark["made"].as_array().unwrap();
    assert_eq!(made.len(), 1, "{mark}");
    assert!(ArtifactId::parse(made[0].as_str().unwrap()).is_ok());
    assert_eq!(mark["more"], true);
    let again = error(&f.call("seedream.image", input).await);
    assert!(again.contains("wasn't sent again"), "{again}");
}

/// A sub-agent's job ends after ten minutes, whoever called.
#[tokio::test]
async fn a_set_is_not_sent_from_a_job_that_ends_before_it_could_be_had() {
    let f = Fake::new().await;
    let set = a_set_of(&f, &[Some(PNG), Some(PNG)], 1).await;
    for (minutes, sent) in [(10, false), (16, true)] {
        let job = async {
            let call = ToolCall::new(None, set.clone());
            call.scope(f.call("seedream.image", set.clone())).await
        };
        let done = ends_within(Duration::from_secs(minutes * 60), job).await;
        assert_eq!(done.success, sent, "{minutes}: {:?}", done.error);
        if !sent {
            assert!(error(&done).contains("nothing was sent"));
        }
    }
}

#[tokio::test]
async fn a_second_account_is_charged_on_its_own_key() {
    let f = Fake::new().await;
    f.answers(made(&[PNG]), 2).await;
    for (account, key) in [("studio", ONE), ("games", TWO)] {
        let input = json!({
            "workspace": account, "model": "seedream-9", "prompt": "A red kite over hills",
        });
        let done = f.call("seedream.image", input).await;
        assert!(done.success, "{:?}", done.error);
        assert_eq!(done.output["workspace"], account);
        let all = f.server.received_requests().await.unwrap();
        let last = all.iter().rfind(|r| r.method.as_str() == "POST").unwrap();
        assert_eq!(
            last.headers["authorization"].to_str().unwrap(),
            format!("Bearer {key}")
        );
    }
}

/// What ByteDance publishes as a model's defaults is the same as leaving
/// them out; another model's is not, nor any for an id it doesn't publish.
#[tokio::test]
async fn a_models_published_default_named_is_the_same_request() {
    for (model, key, value, same) in [
        ("dola-seedream-5-5-261028", "size", "2K", true),
        ("dola-seedream-5-5-261028", "format", "png", true),
        ("dola-seedream-5-5-261028", "background", "auto", true),
        ("dola-seedream-5-5-261028", "format", "jpeg", false),
        ("dola-seedream-5-0-pro-260628", "format", "jpeg", true),
        (
            "dola-seedream-5-0-flash-260915",
            "background",
            "opaque",
            true,
        ),
        ("seedream-5-0-260128", "size", "2048x2048", true),
        ("seedream-5-0-lite-260128", "format", "jpeg", true),
        ("seedream-5-0-lite-260128", "size", "2K", false),
        ("seedream-4-5-251128", "size", "2048x2048", true),
        ("seedream-4-0-250828", "size", "2048x2048", true),
        ("seedream-4-0-250828", "format", "jpeg", false),
        ("seedream-9", "size", "2K", false),
        ("dola-seedream-5-5-270101", "size", "2K", false),
        ("seedream-5-5-261028", "size", "2K", false),
    ] {
        let f = Fake::new().await;
        f.answers(ResponseTemplate::new(500), if same { 1 } else { 2 })
            .await;
        let mut input = ask();
        input["model"] = json!(model);
        error(&f.call("seedream.image", input.clone()).await);
        input[key] = json!(value);
        let again = error(&f.call("seedream.image", input).await);
        assert_eq!(
            again.contains("wasn't sent again"),
            same,
            "{model} {key} {value}: {again}"
        );
    }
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
/// and not for a set, whose images are fetched once they are made.
#[tokio::test]
async fn a_set_is_not_sent_for_a_caller_that_gives_up_before_it_could_be_had() {
    let f = Fake::new().await;
    let set = a_set_of(&f, &[Some(PNG), Some(PNG)], 1).await;
    let within = |minutes: u64, input: Value| {
        ToolCall::new(None, input.clone())
            .given_up_after(Duration::from_secs(minutes * 60))
            .scope(f.call("seedream.image", input))
    };
    for minutes in [10, 14] {
        let refused = within(minutes, set.clone()).await;
        assert!(error(&refused).contains("nothing was sent"), "{minutes}");
    }
    let had = within(16, set).await;
    assert!(had.success, "{:?}", had.error);

    let f = Fake::new().await;
    f.answers(made(&[PNG]), 1).await;
    let one = ToolCall::new(None, ask())
        .given_up_after(Duration::from_secs(600))
        .scope(f.call("seedream.image", ask()))
        .await;
    assert!(one.success, "{:?}", one.error);
}
