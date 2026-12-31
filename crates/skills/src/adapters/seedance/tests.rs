use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use parking_lot::Mutex;
use uuid::Uuid;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};
use workforce_agent::runner::{
    ToolInvocation, CURRENT_AGENT_ID, CURRENT_CHAT_ORIGIN, CURRENT_SESSION_ID, CURRENT_USER_ID,
};
use workforce_agent::tools::ToolResult;
use workforce_agent::turn_journal::{ToolCall, TurnJournal};
use workforce_common::settings::SecretStore;

use super::*;
use crate::adapters::media::account::Net;
use crate::adapters::media::jobs::{Begun, Down, Jobs, NewJob, Standing, State, JOBS};
use crate::adapters::media::stage::{stage, Media};
use crate::adapters::media::tools::{tool_names, MediaSkill};
use crate::adapters::test_support::{assert_read_write_partition, fresh_agent_id, People};

const PNG: &[u8] = b"\x89PNG\r\nmade by a fake provider";
const MP4: &[u8] = b"\0\0\0\x18ftypisom a fake video";
const ONE: &str = "fake-ark-key-one";
const TWO: &str = "fake-ark-key-two";

/// What was written down, in order.
#[derive(Debug, Clone, PartialEq)]
enum Wrote {
    Begun(Box<NewJob>),
    Accepted(String),
    Unsent {
        failed: bool,
        told: bool,
        why: String,
    },
}

#[derive(Default)]
struct Kept {
    wrote: Mutex<Vec<Wrote>>,
    /// The next saves of what came of a request that fail.
    away: Mutex<u32>,
}

impl Kept {
    fn is_there(&self) -> Result<()> {
        let mut away = self.away.lock();
        if *away > 0 {
            *away -= 1;
            bail!("the database is away");
        }
        Ok(())
    }
}

#[async_trait]
impl Jobs for Kept {
    async fn begin(&self, job: &NewJob) -> Result<Down> {
        let mut wrote = self.wrote.lock();
        let down = wrote
            .iter()
            .any(|w| matches!(w, Wrote::Begun(j) if j.print == job.print));
        if down {
            let (id, sent) = (Uuid::nil(), chrono::Utc::now());
            return Ok(Down::Before { id, sent });
        }
        wrote.push(Wrote::Begun(Box::new(job.clone())));
        Ok(Down::Ours(Begun {
            id: Uuid::new_v4(),
            token: Uuid::new_v4(),
        }))
    }

    async fn accepted(&self, _: Begun, provider_id: &str) -> Result<()> {
        self.is_there()?;
        self.wrote.lock().push(Wrote::Accepted(provider_id.into()));
        Ok(())
    }

    async fn unsent(&self, _: Begun, failed: bool, why: &str, told: bool) -> Result<()> {
        self.is_there()?;
        let why = why.to_string();
        self.wrote.lock().push(Wrote::Unsent { failed, told, why });
        Ok(())
    }

    async fn standing(&self, _: Uuid, person: &str, _: &str) -> Result<Option<Standing>> {
        Ok((person == "robin").then(|| Standing {
            state: State::Failed,
            model: "seedance-9".into(),
            account: "studio".into(),
            made: None,
            why: Some("not allowed".into()),
        }))
    }
}

struct Fake {
    server: MockServer,
    skill: MediaSkill,
    store: Arc<People>,
    agent: String,
    kept: Arc<Kept>,
}

impl Fake {
    async fn new() -> Self {
        let server = MockServer::start().await;
        Mock::given(path("/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "data": [
                { "id": "seedance-9", "domain": "VideoGeneration" },
                { "id": "seedream-9", "domain": "ImageGeneration" },
            ]})))
            .mount(&server)
            .await;
        let store = People::new(&[
            ("skills/seedance/workspaces/studio/api_key", ONE),
            (
                "skills/seedance/workspaces/studio/video_model",
                "seedance-9",
            ),
            ("skills/seedance/workspaces/games/api_key", TWO),
        ]);
        let net = Net::fake(&server.uri()).unwrap();
        Self {
            skill: MediaSkill::with_store(&CONNECTOR, store.clone(), None, net),
            store,
            server,
            agent: fresh_agent_id("seedance"),
            kept: Arc::default(),
        }
    }

    async fn answers(&self, answer: ResponseTemplate, times: u64) {
        Mock::given(method("POST"))
            .and(path(TASKS))
            .respond_with(answer)
            .expect(times)
            .mount(&self.server)
            .await;
    }

    async fn as_robin<T>(&self, doing: impl std::future::Future<Output = T>) -> T {
        let kept: Arc<dyn Jobs> = self.kept.clone();
        let doing = CURRENT_SESSION_ID.scope("s1".to_string(), doing);
        let doing = CURRENT_CHAT_ORIGIN.scope(true, doing);
        let doing = CURRENT_USER_ID.scope("robin".to_string(), doing);
        CURRENT_AGENT_ID
            .scope(self.agent.clone(), JOBS.scope(kept, doing))
            .await
    }

    async fn call(&self, tool: &str, input: Value) -> ToolResult {
        let tools = self.skill.tools();
        let tool = tools.iter().find(|t| t.name() == tool).unwrap();
        self.as_robin(tool.execute(input)).await.unwrap()
    }

    fn wrote(&self) -> Vec<Wrote> {
        self.kept.wrote.lock().clone()
    }

    /// The key and body of each request that started something.
    async fn sent(&self) -> Vec<(String, Value)> {
        let all = self.server.received_requests().await.unwrap();
        all.iter()
            .filter(|r| r.method.as_str() == "POST")
            .map(|r| {
                let key = r.headers["authorization"].to_str().unwrap().to_string();
                (key, serde_json::from_slice(&r.body).unwrap())
            })
            .collect()
    }

    /// What was written down, once there are two of them.
    async fn wrote_both(&self) -> Vec<Wrote> {
        tokio::time::timeout(Duration::from_secs(10), async {
            while self.wrote().len() < 2 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        self.wrote()
    }

    fn watcher(&self, account: &str) -> Watcher {
        let net = Net::fake(&self.server.uri()).unwrap();
        watcher(
            &Account::new(&SERVICE, account, self.store.clone(), net),
            "asia",
        )
        .unwrap()
    }

    async fn task(&self, answer: ResponseTemplate) {
        Mock::given(method("GET"))
            .and(path(format!("{TASKS}/cgt-1")))
            .respond_with(answer)
            .up_to_n_times(1)
            .mount(&self.server)
            .await;
    }
}

fn taken() -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({ "id": "cgt-1" }))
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
async fn a_video_is_written_down_then_sent_once_and_answered_by_its_job() {
    let f = Fake::new().await;
    f.answers(taken(), 1).await;
    let started = f.call("seedance.video", ask()).await;
    assert!(started.success, "{:?}", started.error);
    assert_eq!(started.output["state"], "submitted");
    assert!(started.output["job"].is_string());

    let wrote = f.wrote();
    let [Wrote::Begun(job), Wrote::Accepted(id)] = wrote.as_slice() else {
        panic!("{wrote:?}");
    };
    assert_eq!(id, "cgt-1");
    assert_eq!(
        (job.person.as_str(), job.account.as_str(), job.stem.as_str()),
        ("robin", "studio", "a-red-kite-over-hills")
    );
    assert_eq!(job.place.session.as_deref(), Some("s1"));
    assert!(!format!("{job:?}").contains(ONE), "a job holds no key");

    let (key, body) = f.sent().await.remove(0);
    assert_eq!(key, format!("Bearer {ONE}"));
    assert_eq!(body["model"], "seedance-9");
    assert_eq!(body["duration"], 5, "the length, and so the price, is ours");
    assert!(body.get("ratio").is_none());
}

#[tokio::test]
async fn images_go_in_the_places_they_were_given() {
    let f = Fake::new().await;
    f.answers(taken(), 2).await;
    let photo = || {
        let media = Media {
            bytes: PNG.to_vec(),
            mime: "image/png",
        };
        stage("x.photo", "photo", media).unwrap().id
    };
    let ids = f.as_robin(async { [photo(), photo()] }).await;
    let ids: Vec<&str> = ids.iter().map(|id| id.as_str()).collect();

    let mut framed = ask();
    framed["first_frame"] = json!(ids[0]);
    framed["last_frame"] = json!(ids[1]);
    assert!(f.call("seedance.video", framed.clone()).await.success);
    let mut from = ask();
    from["images"] = json!(ids);
    assert!(f.call("seedance.video", from).await.success);

    let sent = f.sent().await;
    let roles = |body: &Value| -> Vec<String> {
        let all = body["content"].as_array().unwrap();
        all.iter()
            .skip(1)
            .map(|c| c["role"].as_str().unwrap().to_string())
            .collect()
    };
    assert_eq!(roles(&sent[0].1), ["first_frame", "last_frame"]);
    assert_eq!(roles(&sent[1].1), ["reference_image", "reference_image"]);

    framed["images"] = json!(ids);
    assert!(!f.call("seedance.video", framed).await.success);
    let mut ends = ask();
    ends["last_frame"] = json!(ids[1]);
    assert!(!f.call("seedance.video", ends).await.success);
}

#[tokio::test]
async fn what_can_be_refused_here_is_refused_before_anything_is_written_or_sent() {
    let f = Fake::new().await;
    f.answers(taken(), 0).await;
    let with = |key: &str, value: Value| {
        let mut input = ask();
        input[key] = value;
        input
    };
    for input in [
        with("seconds", json!(-1)),
        with("seconds", json!(600)),
        with("prompt", json!(" ")),
        with("first_frame", json!("art_nothere")),
        with("workspace", json!("games")),
        with("workspace", json!("nobodys")),
    ] {
        let done = f.call("seedance.video", input.clone()).await;
        assert!(!done.success, "{input}");
    }
    assert_eq!(f.wrote(), []);
}

#[tokio::test]
async fn nothing_is_sent_with_nowhere_to_keep_the_job_or_bring_the_video() {
    let f = Fake::new().await;
    f.answers(taken(), 0).await;
    let tools = f.skill.tools();
    let tool = tools.iter().find(|t| t.name() == "seedance.video").unwrap();
    let kept: Arc<dyn Jobs> = f.kept.clone();
    // No conversation.
    let run = CURRENT_USER_ID.scope("robin".into(), JOBS.scope(kept, tool.execute(ask())));
    let done = CURRENT_AGENT_ID.scope(f.agent.clone(), run).await.unwrap();
    assert!(error(&done).contains("no conversation"));
    // A session no person reads: a scheduled job's, or a sub-agent's.
    let kept: Arc<dyn Jobs> = f.kept.clone();
    let run = CURRENT_SESSION_ID.scope("job".into(), tool.execute(ask()));
    let run = CURRENT_USER_ID.scope("robin".into(), JOBS.scope(kept, run));
    let done = CURRENT_AGENT_ID.scope(f.agent.clone(), run).await.unwrap();
    assert!(error(&done).contains("no conversation"));
    // No jobs.
    let run = CURRENT_SESSION_ID.scope("s1".into(), tool.execute(ask()));
    let run = CURRENT_CHAT_ORIGIN.scope(true, run);
    let run = CURRENT_USER_ID.scope("robin".into(), run);
    let done = CURRENT_AGENT_ID.scope(f.agent.clone(), run).await.unwrap();
    assert!(error(&done).contains("no database"));
    assert_eq!(f.wrote(), []);
}

#[tokio::test]
async fn an_unclear_answer_is_kept_as_unknown_and_never_sent_again_by_itself() {
    for answer in [
        ResponseTemplate::new(500),
        ResponseTemplate::new(200).set_body_string("<html>"),
        ResponseTemplate::new(200).set_body_json(json!({ "ok": true })),
        ResponseTemplate::new(200).set_body_json(json!({ "id": "../../keys" })),
    ] {
        let f = Fake::new().await;
        f.answers(answer, 1).await;
        let why = error(&f.call("seedance.video", ask()).await);
        assert!(why.contains("may have been made"), "{why}");
        let Some(Wrote::Unsent {
            failed: false,
            told: true,
            why,
        }) = f.wrote().pop()
        else {
            panic!("{:?}", f.wrote());
        };
        assert!(!why.contains("again"), "words for a person: {why}");
        let mut insisting = ask();
        insisting["again"] = json!(true);
        for input in [ask(), insisting] {
            let again = error(&f.call("seedance.video", input).await);
            assert!(again.contains("wasn't sent again"), "{again}");
            assert!(again.contains(&Uuid::nil().to_string()), "{again}");
            assert!(again.contains("asked for again after 20"), "{again}");
            assert!(again.contains("usage page"), "{again}");
        }
    }
}

#[tokio::test]
async fn a_refusal_is_kept_as_failed_in_its_words_without_the_key() {
    for status in [400, 401, 404] {
        let f = Fake::new().await;
        let body = json!({ "error": { "code": "No", "message": format!("no: {ONE}") } });
        f.answers(ResponseTemplate::new(status).set_body_json(body), 1)
            .await;
        let why = error(&f.call("seedance.video", ask()).await);
        assert!(why.contains("no: [hidden]"), "{why}");
        let wrote = f.wrote();
        assert!(
            matches!(&wrote[1], Wrote::Unsent { failed: true, told: true, why } if !why.contains(ONE)),
            "{wrote:?}"
        );
    }
}

#[tokio::test]
async fn a_rate_limit_is_told_as_one_and_nothing_was_started() {
    let f = Fake::new().await;
    f.answers(ResponseTemplate::new(429), 1).await;
    let done = f.call("seedance.video", ask()).await;
    assert!(done.rate_limited.is_some());
    assert!(matches!(
        f.wrote().pop(),
        Some(Wrote::Unsent { failed: true, .. })
    ));
}

#[tokio::test]
async fn a_turn_stopped_while_the_request_is_out_still_saves_the_job() {
    let f = Fake::new().await;
    f.answers(taken().set_delay(Duration::from_millis(400)), 1)
        .await;
    let stopped =
        tokio::time::timeout(Duration::from_millis(100), f.call("seedance.video", ask())).await;
    assert!(stopped.is_err());
    tokio::time::timeout(Duration::from_secs(10), async {
        while f.wrote().len() < 2 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(f.wrote()[1], Wrote::Accepted("cgt-1".into()));
}

#[tokio::test]
async fn a_turn_stopped_before_a_refusal_leaves_it_to_be_told() {
    let f = Fake::new().await;
    f.answers(
        ResponseTemplate::new(400).set_delay(Duration::from_millis(400)),
        1,
    )
    .await;
    let _ = tokio::time::timeout(Duration::from_millis(100), f.call("seedance.video", ask())).await;
    tokio::time::timeout(Duration::from_secs(10), async {
        while f.wrote().len() < 2 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert!(matches!(f.wrote()[1], Wrote::Unsent { told: false, .. }));
}

#[tokio::test]
async fn saving_the_jobs_id_is_tried_again_and_the_request_never_is() {
    let f = Fake::new().await;
    f.answers(taken(), 1).await;
    *f.kept.away.lock() = 2;
    assert!(f.call("seedance.video", ask()).await.success);
    assert_eq!(f.wrote().pop(), Some(Wrote::Accepted("cgt-1".into())));
}

/// With the database away past the tries a turn waits for, what came of the
/// request is still saved as it was, and not left to be taken for unknown.
#[tokio::test]
async fn what_came_of_a_request_is_saved_once_the_database_is_back() {
    for (status, failed) in [(200, false), (400, true), (500, false)] {
        let f = Fake::new().await;
        let answer = match status {
            200 => taken(),
            _ => ResponseTemplate::new(status),
        };
        f.answers(answer, 1).await;
        *f.kept.away.lock() = 3;
        let done = f.call("seedance.video", ask()).await;
        assert_eq!(done.success, status == 200, "{status}");
        match &f.wrote_both().await[1] {
            Wrote::Accepted(id) => assert_eq!((status, id.as_str()), (200, "cgt-1")),
            Wrote::Unsent {
                failed: as_failed, ..
            } => assert_eq!(*as_failed, failed, "{status}"),
            other => panic!("{other:?}"),
        }
    }

    let f = Fake::new().await;
    f.answers(taken(), 0).await;
    *f.kept.away.lock() = 3;
    let record = Record {
        away: true,
        ..Record::default()
    };
    let call = ToolCall::new(Some(Arc::new(record)), ask());
    let done = call.scope(f.call("seedance.video", ask())).await;
    assert!(error(&done).contains("nothing was sent"));
    assert!(matches!(
        f.wrote_both().await[1],
        Wrote::Unsent { failed: true, .. }
    ));
}

/// What a scheduled run is answered nobody reads, so the person is told of
/// what may have been charged for, and only of that.
#[tokio::test]
async fn an_unclear_answer_to_a_turn_nobody_reads_is_left_to_be_told() {
    for (status, told_already) in [(500, false), (400, true)] {
        let f = Fake::new().await;
        f.answers(ResponseTemplate::new(status), 1).await;
        let mut quiet = ask();
        quiet["deliver"] = json!(false);
        let tools = f.skill.tools();
        let tool = tools.iter().find(|t| t.name() == "seedance.video").unwrap();
        let run = CURRENT_CHAT_ORIGIN.scope(false, tool.execute(quiet));
        error(&f.as_robin(run).await.unwrap());
        let wrote = f.wrote();
        let [Wrote::Begun(job), Wrote::Unsent { told, .. }] = wrote.as_slice() else {
            panic!("{wrote:?}");
        };
        assert!(job.place.unread);
        assert_eq!(*told, told_already, "{status}");
    }
}

#[tokio::test]
async fn two_accounts_are_each_sent_and_read_on_their_own_key() {
    let f = Fake::new().await;
    f.answers(taken(), 2).await;
    let mut other = ask();
    other["workspace"] = json!("games");
    other["model"] = json!("seedance-9");
    assert!(f.call("seedance.video", ask()).await.success);
    assert!(f.call("seedance.video", other).await.success);
    let keys: Vec<String> = f.sent().await.into_iter().map(|(k, _)| k).collect();
    assert_eq!(keys, [format!("Bearer {ONE}"), format!("Bearer {TWO}")]);
    assert_ne!(
        f.watcher("studio").key_print(),
        f.watcher("games").key_print()
    );
}

#[tokio::test]
async fn a_job_ends_only_when_the_provider_says_so() {
    let f = Fake::new().await;
    let w = f.watcher("studio");
    let ok = |body: Value| ResponseTemplate::new(200).set_body_json(body);
    for waiting in [
        json!({ "status": "queued" }),
        json!({ "status": "running" }),
        json!({ "status": "a new word" }),
        json!({}),
    ] {
        f.task(ok(waiting.clone())).await;
        assert_eq!(w.look("cgt-1").await.unwrap(), Look::Waiting, "{waiting}");
    }
    // Made, whether or not it still says where, and when.
    f.task(ok(json!({ "status": "succeeded" }))).await;
    let nowhere = Look::Made {
        url: None,
        at: None,
    };
    assert_eq!(w.look("cgt-1").await.unwrap(), nowhere);
    let made = json!({
        "status": "succeeded", "updated_at": 1_700_000_000,
        "content": { "video_url": "https://example.com/v" },
    });
    f.task(ok(made)).await;
    let there = Look::Made {
        url: Some("https://example.com/v".into()),
        at: DateTime::from_timestamp(1_700_000_000, 0),
    };
    assert_eq!(w.look("cgt-1").await.unwrap(), there);
    for status in [401, 404, 429, 500, 503] {
        f.task(ResponseTemplate::new(status)).await;
        assert!(w.look("cgt-1").await.is_err(), "{status}");
    }
    for ended in ["failed", "cancelled", "expired"] {
        let body = json!({ "status": ended, "error": { "message": format!("no: {ONE}") } });
        f.task(ok(body)).await;
        let look = w.look("cgt-1").await.unwrap();
        assert_eq!(look, Look::Ended("no: [hidden]".into()));
    }
}

#[tokio::test]
async fn the_finished_video_is_fetched_without_the_key() {
    let f = Fake::new().await;
    Mock::given(path("/video"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(MP4))
        .mount(&f.server)
        .await;
    let url = format!("{}/video", f.server.uri());
    let body = json!({ "status": "succeeded", "content": { "video_url": url } });
    f.task(ResponseTemplate::new(200).set_body_json(body)).await;
    let w = f.watcher("studio");
    let Look::Made { url: Some(url), .. } = w.look("cgt-1").await.unwrap() else {
        panic!("it was made");
    };
    assert_eq!(w.fetch(&url).await.unwrap().mime, "video/mp4");
    let all = f.server.received_requests().await.unwrap();
    let fetched = all.iter().find(|r| r.url.path() == "/video").unwrap();
    assert!(!fetched.headers.contains_key("authorization"));
}

#[tokio::test]
async fn a_job_is_told_only_to_who_asked_for_it() {
    let f = Fake::new().await;
    let job = json!({ "job": Uuid::new_v4() });
    let standing = f.call("seedance.status", job.clone()).await;
    assert_eq!(standing.output["state"], "failed");
    let why = standing.output["why"].as_str().unwrap();
    assert!(why.contains("not allowed") && why.contains("EXTERNAL_UNTRUSTED_CONTENT"));

    let tools = f.skill.tools();
    let tool = tools
        .iter()
        .find(|t| t.name() == "seedance.status")
        .unwrap();
    let kept: Arc<dyn Jobs> = f.kept.clone();
    let run = CURRENT_USER_ID.scope("sam".into(), JOBS.scope(kept, tool.execute(job)));
    let done = CURRENT_AGENT_ID.scope(f.agent.clone(), run).await.unwrap();
    assert!(error(&done).contains("no job"));
}

/// A turn's record: the plans it was given, or none when it is away.
#[derive(Default)]
struct Record {
    plans: Mutex<Vec<Value>>,
    away: bool,
}

#[async_trait]
impl TurnJournal for Record {
    async fn pending(&self, _: &str, tool: &str, _: &Value, plan: Value) -> Result<()> {
        if self.away {
            bail!("the record is away");
        }
        assert_eq!(tool, "seedance.video");
        self.plans.lock().push(plan);
        Ok(())
    }

    async fn checkpoint(&self, _: &str, _: &str) -> Result<()> {
        Ok(())
    }

    async fn finished(&self, _: &str, _: &ToolInvocation) {}
}

#[tokio::test]
async fn a_turn_taken_up_after_a_restart_is_pointed_to_its_job_and_sends_nothing() {
    let f = Fake::new().await;
    f.answers(taken(), 1).await;
    let record = Arc::new(Record::default());
    let call = ToolCall::new(Some(record.clone()), ask());
    let started = call.scope(f.call("seedance.video", ask())).await;
    let job = started.output["job"].as_str().unwrap().to_string();
    let plan = record.plans.lock()[0].clone();
    assert_eq!(plan["job"], job.as_str());

    let tools = f.skill.tools();
    let tool = tools.iter().find(|t| t.name() == "seedance.video").unwrap();
    let told = f.as_robin(tool.collect(ask(), plan, None)).await.unwrap();
    let told = error(&told);
    assert!(
        told.contains(&job) && told.contains("seedance.status"),
        "{told}"
    );
}

#[tokio::test]
async fn nothing_is_sent_when_the_turns_own_record_is_away() {
    let f = Fake::new().await;
    f.answers(taken(), 0).await;
    let record = Record {
        away: true,
        ..Record::default()
    };
    let call = ToolCall::new(Some(Arc::new(record)), ask());
    let done = call.scope(f.call("seedance.video", ask())).await;
    assert!(error(&done).contains("nothing was sent"));
    assert!(matches!(
        f.wrote().pop(),
        Some(Wrote::Unsent { failed: true, .. })
    ));
}

/// Whatever is sent otherwise is another request, and what it would pass
/// over unseen is refused.
#[tokio::test]
async fn a_request_is_told_from_others_by_what_is_sent() {
    let f = Fake::new().await;
    f.answers(ResponseTemplate::new(500), 6).await;
    let with = |key: &str, value: Value| {
        let mut input = ask();
        input[key] = value;
        input
    };
    let photo = |end: &str| {
        let media = Media {
            bytes: [PNG, end.as_bytes()].concat(),
            mime: "image/png",
        };
        stage("x.photo", "photo", media).unwrap().id
    };
    let [a, same, b] = f
        .as_robin(async { [photo("a"), photo("a"), photo("b")] })
        .await;
    let from = |id: &str| with("first_frame", json!(id));
    for (input, sent) in [
        (ask(), true),
        (with("seconds", json!(USUAL_SECONDS + 1)), true),
        (with("prompt", json!("A red kite\nover hills")), true),
        (with("audio", json!(false)), true),
        (from(a.as_str()), true),
        // Compared by what it is, and not by the id it goes by here.
        (from(same.as_str()), false),
        (from(b.as_str()), true),
    ] {
        let said = error(&f.call("seedance.video", input.clone()).await);
        assert_eq!(said.contains("wasn't sent again"), !sent, "{input}: {said}");
    }
    for (key, value) in [
        ("seconds", json!("5")),
        ("audio", json!("true")),
        ("watermark", json!("true")),
        ("deliver", json!("false")),
    ] {
        let refused = error(&f.call("seedance.video", with(key, value)).await);
        assert!(refused.contains("nothing was sent"), "{key}: {refused}");
    }
}

/// The account's name may be given to one kept in another region.
#[tokio::test]
async fn the_same_video_asked_of_another_region_is_another_request() {
    let f = Fake::new().await;
    f.answers(ResponseTemplate::new(500), 2).await;
    for (word, again) in [("asia", false), ("eu", false), ("asia", true)] {
        f.store
            .set("skills/seedance/workspaces/studio/region", word)
            .unwrap();
        let said = error(&f.call("seedance.video", ask()).await);
        assert_eq!(said.contains("wasn't sent again"), again, "{word}: {said}");
    }
}

/// Asked for in other ways, it is sent and charged for alike.
#[tokio::test]
async fn saying_what_it_would_have_used_anyway_sends_nothing_more() {
    let f = Fake::new().await;
    f.answers(ResponseTemplate::new(500), 1).await;
    assert!(!f.call("seedance.video", ask()).await.success);
    for (key, value) in [
        ("seconds", json!(USUAL_SECONDS)),
        ("watermark", json!(false)),
        ("model", json!("seedance-9")),
        ("prompt", json!(" A red  kite over hills ")),
        ("title", json!("another name")),
        ("images", json!([])),
    ] {
        let mut same = ask();
        same[key] = value;
        let again = error(&f.call("seedance.video", same).await);
        assert!(again.contains("wasn't sent again"), "{key}: {again}");
    }
}

/// What ByteDance publishes as a model's defaults is the same as leaving
/// them out; any other value, or an id it doesn't publish, makes a new
/// request.
#[tokio::test]
async fn a_models_published_default_named_is_the_same_request() {
    for (model, key, value, same) in [
        (
            "dreamina-seedance-2-6-261215",
            "resolution",
            json!("720p"),
            true,
        ),
        (
            "dreamina-seedance-2-6-261215",
            "resolution",
            json!("1080p"),
            false,
        ),
        (
            "dreamina-seedance-2-0-fast-260128",
            "audio",
            json!(true),
            true,
        ),
        (
            "dreamina-seedance-2-0-fast-260128",
            "audio",
            json!(false),
            false,
        ),
        ("dreamina-seedance-2-5-260628", "seed", json!(-1), true),
        ("seedance-1-0-pro-250528", "seed", json!(-1), true),
        (
            "seedance-1-0-pro-250528",
            "resolution",
            json!("720p"),
            false,
        ),
        ("seedance-9", "resolution", json!("720p"), false),
        (
            "dreamina-seedance-2-6-270101",
            "resolution",
            json!("720p"),
            false,
        ),
    ] {
        let f = Fake::new().await;
        f.answers(ResponseTemplate::new(500), if same { 1 } else { 2 })
            .await;
        let mut input = ask();
        input["model"] = json!(model);
        error(&f.call("seedance.video", input.clone()).await);
        input[key] = value.clone();
        let again = error(&f.call("seedance.video", input).await);
        assert_eq!(
            again.contains("wasn't sent again"),
            same,
            "{model} {key} {value}: {again}"
        );
    }
}
