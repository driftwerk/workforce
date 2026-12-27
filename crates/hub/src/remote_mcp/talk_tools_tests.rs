//! A talk taken end to end, over HTTP as another hub sends it: who is
//! offered it, what its turn may do, and who may read it back.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use uuid::Uuid;
use workforce_agent::runner::{CURRENT_AGENT_ID, CURRENT_USER_ID};
use workforce_agent::tools::ToolResult;
use workforce_common::session::{Session, SessionStore};
use workforce_common::settings::{RemoteMcpConfig, ToolLoadingMode};
use workforce_desk::board_sync::{Remote, RemoteError};
use workforce_identity::store::IdentityStore;
use workforce_identity::types::IdentityRole;

use crate::desk_board_sync::tests::{serve_remote, RemoteHub};
use crate::desk_board_sync::{HubRemote, Secret};
use crate::mcp_gate::PendingCalls;
use crate::mcp_turn::testing::Probe;
use crate::remote_mcp::agent_tools::AgentToolsContext;
use crate::remote_mcp::fleet::{serve, testing::Replicas, Fleet};
use crate::remote_mcp::talk_said::{standing, Said, Standing};
use crate::remote_mcp::talk_tools::{talk_tools, BUSY, POLL, SEND};
use crate::remote_mcp::testing::{fixture, fixture_with_devices};
use crate::serve::testing::service_on_mock_llm_with;
use crate::serve::AgentService;

/// A hub whose agent `default` answers "done".
struct Hub {
    remote: RemoteHub,
    service: Arc<AgentService>,
    llm: wiremock::MockServer,
    _data: tempfile::TempDir,
}

async fn hub(configure: impl FnOnce(&mut RemoteMcpConfig), allow: &[&str]) -> Hub {
    let data = tempfile::tempdir().unwrap();
    let (service, llm) = service_on_mock_llm_with(data.path(), |config| {
        config.tools.loading.mode = ToolLoadingMode::Off;
    })
    .await;
    let (mut fx, devices) = fixture_with_devices(true);
    let mut state = Arc::try_unwrap(fx.state).ok().expect("the only handle");
    configure(&mut state.remote_mcp);
    fx.state = Arc::new(state);
    service.set_identity_store(Arc::clone(&fx.identities) as _);
    fx.state.registry.insert("default", Arc::clone(&service));
    Hub {
        remote: serve_remote(fx, allow, Arc::default(), Some(devices)).await,
        service,
        llm,
        _data: data,
    }
}

impl Hub {
    /// The agent, reached with `key` as a linked hub reaches it.
    fn with(&self, key: &str) -> HubRemote {
        HubRemote::for_talk(
            &self.remote.url,
            &Secret::new(key).unwrap(),
            Arc::new(reqwest::Client::new()),
            "default",
        )
        .unwrap()
    }

    /// The agents `key` is told of.
    async fn agents(&self, key: &str) -> Vec<Value> {
        let listed: Value = reqwest::Client::new()
            .get(format!("{}/mcp/agents", self.remote.url))
            .bearer_auth(key)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        listed["agents"].as_array().unwrap().clone()
    }

    /// The agent's model answers its next turn by calling `tools`, one in
    /// each reply, then as ever.
    async fn calls_once(&self, tools: &[&str]) {
        use wiremock::matchers::{body_partial_json, body_string_contains, method, path};
        let chunk = |body: Value| format!("data: {body}\n\n");
        for (n, tool) in tools.iter().enumerate() {
            let said = [
                chunk(
                    json!({"id": "c0", "object": "chat.completion.chunk", "model": "mock",
                    "choices": [{"index": 0, "delta": {"role": "assistant", "tool_calls": [
                        {"index": 0, "id": format!("call_{n}"), "type": "function",
                            "function": {"name": tool, "arguments": "{}"}}]},
                        "finish_reason": null}]}),
                ),
                chunk(
                    json!({"id": "c0", "object": "chat.completion.chunk", "model": "mock",
                    "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}],
                    "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}}),
                ),
                "data: [DONE]\n\n".to_string(),
            ]
            .concat();
            wiremock::Mock::given(method("POST"))
                .and(path("/v1/chat/completions"))
                .and(body_string_contains(format!("\"{}\"", tools[0])))
                .and(body_partial_json(json!({"stream": true})))
                .respond_with(
                    wiremock::ResponseTemplate::new(200)
                        .insert_header("content-type", "text/event-stream")
                        .set_body_string(said),
                )
                .up_to_n_times(1)
                .with_priority(1)
                .mount(&self.llm)
                .await;
        }
    }

    /// What the agent's model has been sent.
    async fn sent(&self) -> Vec<Value> {
        self.llm
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter_map(|r| serde_json::from_slice(&r.body).ok())
            .collect()
    }

    /// What the agent's model was told its calls came to.
    async fn told(&self) -> Vec<Value> {
        self.sent()
            .await
            .iter()
            .flat_map(|body| body["messages"].as_array().cloned().unwrap_or_default())
            .filter(|message| message["role"] == "tool")
            .collect()
    }
}

/// `message`, the first of a new talk.
fn say(message: &str) -> Value {
    say_in(Uuid::new_v4(), 1, message)
}

/// `message`, the `number`th of `talk`.
fn say_in(talk: Uuid, number: i32, message: &str) -> Value {
    json!({ "id": format!("{talk}:{number}"), "message": message, "wait_seconds": 20 })
}

/// Whether `listed` is `tool` as a client is told of it.
fn same(listed: &str, tool: &str) -> bool {
    listed.replace('.', "_") == tool.replace('.', "_")
}

/// A device's key is offered the board sync's tools and `talk.*`, and none
/// of the tools whose turns run with all the person's powers; a key the
/// person made is offered both.
#[tokio::test(flavor = "multi_thread")]
async fn a_talk_is_offered_to_every_key_and_agent_chat_never_to_a_devices() {
    let hub = hub(|_| {}, &["*"]).await;
    let device = hub.with(&hub.remote.device_token).tools().await.unwrap();
    for talk in ["talk.send", "talk.poll", "talk.history"] {
        assert!(device.iter().any(|t| same(t, talk)), "{talk}: {device:?}");
    }
    for never in ["agent.chat", "agent.poll", "approval.decide", "vault.get"] {
        assert!(!device.iter().any(|t| same(t, never)), "{never}");
    }
    let own = hub.with(&hub.remote.token).tools().await.unwrap();
    for tool in ["talk.send", "agent.chat"] {
        assert!(own.iter().any(|t| same(t, tool)), "{tool}: {own:?}");
    }
}

/// The hub's admin switches talks off for everyone, whatever else it
/// offers; one that offers no `agent.chat` offers no talks either.
#[tokio::test(flavor = "multi_thread")]
async fn a_hub_with_talks_off_or_no_agent_chat_takes_none() {
    let off = hub(|c| c.talks = false, &["*"]).await;
    let narrow = hub(|_| {}, &["help", "jira.*"]).await;
    for hub in [&off, &narrow] {
        for key in [&hub.remote.token, &hub.remote.device_token] {
            let sent = hub.with(key).call("talk.send", say("Hello")).await;
            assert!(matches!(sent, Err(RemoteError::Missing(_))), "{sent:?}");
            let listed = &hub.agents(key).await[0];
            assert_eq!(
                (&listed["talks"], &listed["no_talks"]),
                (&json!(false), &json!("off_here"))
            );
        }
    }
    let on = hub(|_| {}, &["agent.*"]).await;
    let listed = &on.agents(&on.remote.device_token).await[0];
    assert_eq!(listed["talks"], true);
    assert!(listed.get("no_talks").is_none());
}

/// A hub that denies the person `agent.chat`, or asks before it, isn't got
/// round by a talk.
#[tokio::test(flavor = "multi_thread")]
async fn a_talk_is_no_way_past_a_rule_about_agent_chat() {
    struct Refuses;
    impl workforce_agent::runner::CapabilityGate for Refuses {
        fn deny_reason(&self, _: &str, _: &str, tool: &str, _: &Value) -> Option<String> {
            (tool == "agent.chat").then(|| "not for you".to_string())
        }
    }
    let hub = hub(|_| {}, &["*"]).await;
    hub.service.set_capability_gate(Arc::new(Refuses));
    let sent = hub
        .with(&hub.remote.token)
        .call("talk.send", say("Hello"))
        .await;
    assert!(matches!(sent, Err(RemoteError::Missing(_))), "{sent:?}");
    let listed = &hub.agents(&hub.remote.token).await[0];
    assert_eq!(
        (&listed["talks"], &listed["no_talks"]),
        (&json!(false), &json!("not_for_person"))
    );
}

/// An administrator's talk runs as them on its own `talk:` session, a
/// member there: what starts other work, or reads what is secret, is
/// neither offered nor run.
#[tokio::test(flavor = "multi_thread")]
async fn an_administrators_talk_is_held_to_a_member_and_starts_nothing() {
    let hub = hub(|_| {}, &["*"]).await;
    let mut person = hub
        .remote
        .identities
        .get_by_id(hub.remote.person)
        .unwrap()
        .unwrap();
    person.role = IdentityRole::SystemAdmin;
    hub.remote.identities.update(&person).unwrap();
    let probe = Probe::named("talk_probe");
    let scheduler = Probe::named("scheduler");
    hub.service.tools.register(probe.clone());
    hub.service.tools.register(scheduler.clone());
    hub.calls_once(&["talk_probe", "scheduler"]).await;

    let answer = hub
        .with(&hub.remote.device_token)
        .call("talk.send", say("Look into it"))
        .await
        .unwrap();
    assert_eq!(answer["status"], "done", "{answer}");
    assert_eq!(probe.runs(), 1, "{:?}", hub.told().await);
    assert_eq!(
        scheduler.runs(),
        0,
        "refused, though the model asked for it"
    );

    let sent = hub.sent().await;
    let offered = |body: &Value, tool: &str| {
        body["tools"]
            .as_array()
            .is_some_and(|all| all.iter().any(|t| t["function"]["name"] == tool))
    };
    assert!(sent.iter().any(|b| offered(b, "talk_probe")));
    assert!(
        !sent.iter().any(|b| offered(b, "scheduler")),
        "never offered"
    );
    let key = format!("talk:{}:", hub.remote.person);
    assert!(
        sent.iter()
            .any(|b| b["messages"].to_string().contains(&key)),
        "it ran in its talk's session"
    );
}

/// A talk's turn cut off by a restart is picked up in its own session, and
/// is held there as it was.
#[tokio::test(flavor = "multi_thread")]
async fn a_talk_picked_up_after_a_restart_is_still_held() {
    let hub = hub(|_| {}, &["*"]).await;
    let probe = Probe::named("talk_probe");
    let scheduler = Probe::named("scheduler");
    hub.service.tools.register(probe.clone());
    hub.service.tools.register(scheduler.clone());
    let talking = hub
        .with(&hub.remote.device_token)
        .call("talk.send", say("Look into it"))
        .await
        .unwrap();
    let id = talking["session_id"].as_str().unwrap();
    let session = hub.service.sessions.get(id).unwrap().unwrap();
    let delivery = crate::slack_manager::delivery_for(&session).expect("it is picked up");

    hub.calls_once(&["talk_probe", "scheduler"]).await;
    let person = hub.remote.person.to_string();
    crate::slack_manager::resume_turn(
        &hub.service,
        &session,
        &workforce_common::session::TurnPrincipal {
            run_as: Some(person),
            bill_to: None,
        },
        &delivery,
        None,
        crate::slack_manager::RESUME_PROMPT,
    )
    .await
    .unwrap();
    assert_eq!(probe.runs(), 1, "{:?}", hub.told().await);
    assert_eq!(scheduler.runs(), 0, "refused, as before the restart");
}

/// A talk goes on in the session it began, apart from the person's other
/// talks and from their own `agent.chat`, and is read back by them alone.
#[tokio::test(flavor = "multi_thread")]
async fn a_talk_is_its_own_session_read_back_by_its_person_alone() {
    let hub = hub(|_| {}, &["*"]).await;
    let device = hub.with(&hub.remote.device_token);
    let own = hub.with(&hub.remote.token);
    let session = |answer: &Value| answer["session_id"].as_str().unwrap().to_string();

    let talk = Uuid::new_v4();
    let one = say_in(talk, 1, "One");
    let first = session(&device.call("talk.send", one).await.unwrap());
    let second = session(&device.call("talk.send", say("Two")).await.unwrap());
    assert_ne!(first, second);
    let more = say_in(talk, 2, "More");
    assert_eq!(
        session(&device.call("talk.send", more).await.unwrap()),
        first
    );
    let read = |id: &str| json!({ "session_id": id });
    let history = device.call("talk.history", read(&first)).await.unwrap();
    let said = history["messages"].to_string();
    assert!(said.contains("One") && said.contains("More"), "{said}");
    assert!(!said.contains("Two"), "{said}");
    let other = device.call("talk.history", read(&second)).await.unwrap();
    let said = other["messages"].to_string();
    assert!(said.contains("Two") && !said.contains("More"), "{said}");

    let chat = session(
        &own.call("agent.chat", json!({ "message": "Mine" }))
            .await
            .unwrap(),
    );
    let refused = [
        device.call("talk.history", read(&chat)).await,
        own.call("agent.history", read(&first)).await,
        own.call("agent.chat", json!({ "message": "In", "session": first }))
            .await,
    ];
    for answer in refused {
        assert!(
            matches!(&answer, Err(RemoteError::Failed(why)) if why.contains("unknown session")),
            "{answer:?}"
        );
    }
}

/// An agent on another hub hears a talk's answers, so its model is told
/// nothing of the person's other conversations, as their own are.
#[tokio::test(flavor = "multi_thread")]
async fn a_talks_model_is_told_nothing_of_the_persons_other_conversations() {
    let hub = hub(|_| {}, &["*"]).await;
    let person = hub.remote.person.to_string();
    let talked = |channel: &str| {
        let id = hub.service.create_new_session(channel, &person).unwrap();
        let mut session = hub.service.sessions.get(&id).unwrap().unwrap();
        session.context_type = Some(workforce_common::session::SessionContextType::Dm);
        session.label = Some("Closing the Leeds office".into());
        session.add_user_message("Who loses their job in Leeds?", None);
        session.add_assistant_message("Nobody is told yet.", 5);
        hub.service.sessions.save(&session).unwrap();
        id
    };
    talked("web");
    let theirs = hub.service.workspace.join("memory/users").join(&person);
    std::fs::create_dir_all(&theirs).unwrap();
    let today = chrono::Utc::now().format("%Y-%m-%d");
    for file in [format!("{today}.md"), "active-task.md".into()] {
        std::fs::write(theirs.join(file), "Closing the Leeds office").unwrap();
    }
    let answer = hub
        .with(&hub.remote.device_token)
        .call("talk.send", say("What are they working on?"))
        .await
        .unwrap();
    assert!(!hub.sent().await.is_empty());
    for body in hub.sent().await {
        assert!(!body.to_string().contains("Leeds"), "{body}");
    }
    let told = |id: &str| crate::turn_loop::build_cross_session_summary(&hub.service, id);
    assert_eq!(told(answer["session_id"].as_str().unwrap()), "");
    assert!(told(&talked("desk")).contains("Leeds"));
    hub.with(&hub.remote.token)
        .call("agent.chat", json!({ "message": "What am I on?" }))
        .await
        .unwrap();
    let own = hub.sent().await.last().unwrap().to_string();
    for block in ["## Recent Daily Notes", "## Active Task"] {
        assert!(own.contains(block), "{block}: {own}");
    }
}

/// A talk is continued as one or not at all: a message sent to its session as
/// another channel's would run with all the person's powers over the other
/// agent's words.
#[tokio::test(flavor = "multi_thread")]
async fn a_talks_session_takes_no_turn_of_another_channels() {
    let hub = hub(|_| {}, &["*"]).await;
    let answer = hub
        .with(&hub.remote.device_token)
        .call("talk.send", say("Hello"))
        .await
        .unwrap();
    let talk = answer["session_id"].as_str().unwrap();
    let service = &hub.service;
    let said = || service.sessions.get(talk).unwrap().unwrap().message_count();
    let before = said();
    let person = hub.remote.person.to_string();
    let turn = service
        .process_message_with_progress(
            "web",
            &person,
            None,
            "Carry on",
            None,
            Some(talk),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .await;
    let why = turn.err().expect("it is refused").to_string();
    assert!(why.contains("a talk with an agent on another hub"), "{why}");
    assert_eq!(said(), before);
}

/// A command isn't run for an agent: only a person types those.
#[tokio::test(flavor = "multi_thread")]
async fn a_command_said_in_a_talk_is_not_run() {
    let hub = hub(|_| {}, &["*"]).await;
    let sent = hub
        .with(&hub.remote.device_token)
        .call("talk.send", say("cmd: new"))
        .await;
    assert!(
        matches!(&sent, Err(RemoteError::Failed(why)) if why.contains("Not run")),
        "{sent:?}"
    );
}

/// One of a hub's replicas, as a restart leaves it too: its own turns, and
/// the sessions its agent keeps.
struct Replica {
    ctx: Arc<AgentToolsContext>,
    service: Arc<AgentService>,
}

impl Replica {
    fn of(service: &Arc<AgentService>) -> Self {
        Self::on(service, Fleet::default())
    }

    /// One that reaches its hub's others over `fleet`.
    fn on(service: &Arc<AgentService>, fleet: Fleet) -> Self {
        let fx = fixture(true);
        fx.state.registry.insert("default", Arc::clone(service));
        Self {
            ctx: Arc::new(AgentToolsContext {
                gateway: fx.state,
                turns: Arc::default(),
                pending_calls: Arc::new(PendingCalls::on(fleet.clone())),
                routed: tokio::sync::mpsc::channel(4).0,
                config: RemoteMcpConfig::default(),
                identity_store: None,
                sentinel: Default::default(),
                fleet,
            }),
            service: Arc::clone(service),
        }
    }

    async fn send(&self, who: &str, message: Value) -> ToolResult {
        self.call(SEND, who, message).await
    }

    async fn call(&self, name: &str, who: &str, input: Value) -> ToolResult {
        let tool = talk_tools(Arc::clone(&self.ctx))
            .into_iter()
            .find(|tool| tool.name() == name)
            .unwrap();
        let called = CURRENT_USER_ID.scope(who.to_string(), tool.execute(input));
        CURRENT_AGENT_ID
            .scope("default".to_string(), called)
            .await
            .unwrap()
    }

    /// [`Replica::send`], and sent again while its turn runs or is still
    /// being set up, for two minutes at most.
    async fn answered(&self, who: &str, message: &Value) -> Value {
        let mut last = None;
        let answer = async {
            loop {
                let sent = self.send(who, message.clone()).await;
                if sent.output["status"] == "done" {
                    return sent.output;
                }
                let taken = sent.success || sent.error.as_deref() == Some(BUSY);
                assert!(taken, "{:?}", sent.error);
                last = sent.error.or(last.take());
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        };
        let answer = tokio::time::timeout(Duration::from_secs(120), answer).await;
        answer.unwrap_or_else(|_| panic!("never answered: {last:?}"))
    }
}

/// Has the model answer "Reply 1", then "Reply 2", each after a while: the
/// count is of the turns that ran.
async fn numbered(llm: &wiremock::MockServer) -> Arc<AtomicUsize> {
    struct Numbered(Arc<AtomicUsize>);
    impl wiremock::Respond for Numbered {
        fn respond(&self, _: &wiremock::Request) -> wiremock::ResponseTemplate {
            let n = self.0.fetch_add(1, Ordering::SeqCst) + 1;
            let chunk = |delta: Value, finish: Value| {
                let body = json!({"id": "c", "object": "chat.completion.chunk", "model": "mock",
                    "choices": [{"index": 0, "delta": delta, "finish_reason": finish}],
                    "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}});
                format!("data: {body}\n\n")
            };
            let said = [
                chunk(
                    json!({"role": "assistant", "content": format!("Reply {n}")}),
                    Value::Null,
                ),
                chunk(json!({}), "stop".into()),
                "data: [DONE]\n\n".to_string(),
            ];
            wiremock::ResponseTemplate::new(200)
                .set_delay(Duration::from_millis(500))
                .insert_header("content-type", "text/event-stream")
                .set_body_string(said.concat())
        }
    }
    let ran = Arc::new(AtomicUsize::new(0));
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .and(wiremock::matchers::body_partial_json(
            json!({"stream": true}),
        ))
        .respond_with(Numbered(Arc::clone(&ran)))
        .with_priority(1)
        .mount(llm)
        .await;
    ran
}

async fn kept_by(data: &std::path::Path) -> (Arc<AgentService>, wiremock::MockServer) {
    service_on_mock_llm_with(data, |config| {
        config.tools.loading.mode = ToolLoadingMode::Off;
    })
    .await
}

/// A sender that never heard the answer sends again, under the same id: the
/// first message of a talk and a later one are each answered for with their
/// own reply, in the talk's one session, here and after a restart, and
/// neither runs twice. The same id from anyone else is their own talk's.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_whose_answer_was_lost_is_answered_for_and_not_run_again() {
    let data = tempfile::tempdir().unwrap();
    let (service, llm) = kept_by(data.path()).await;
    let ran = numbered(&llm).await;
    let (sam, talk) = (Uuid::new_v4().to_string(), Uuid::new_v4());
    let (one, two) = (say_in(talk, 1, "One"), say_in(talk, 2, "Two"));
    let here = Replica::of(&service);

    let first = here.answered(&sam, &one).await;
    assert_eq!(first["reply"], "Reply 1");
    let again = here.answered(&sam, &one).await;
    assert_eq!(
        (&again["reply"], &again["session_id"]),
        (&first["reply"], &first["session_id"])
    );
    let second = here.answered(&sam, &two).await;
    assert_eq!(
        (&second["reply"], &second["session_id"]),
        (&json!("Reply 2"), &first["session_id"])
    );

    let restarted = Replica::of(&service);
    for (message, reply) in [(&one, "Reply 1"), (&two, "Reply 2")] {
        let answer = restarted.answered(&sam, message).await;
        assert_eq!(
            (&answer["reply"], &answer["session_id"]),
            (&json!(reply), &first["session_id"])
        );
    }
    assert_eq!(ran.load(Ordering::SeqCst), 2);

    let other = restarted.answered(&Uuid::new_v4().to_string(), &one).await;
    assert_eq!(other["reply"], "Reply 3");
    assert_ne!(other["session_id"], first["session_id"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_message_sent_twice_at_once_starts_one_turn() {
    let data = tempfile::tempdir().unwrap();
    let (service, llm) = kept_by(data.path()).await;
    let ran = numbered(&llm).await;
    let (sam, message) = (Uuid::new_v4().to_string(), say("One"));
    let here = Replica::of(&service);
    let (a, b, c) = tokio::join!(
        here.answered(&sam, &message),
        here.answered(&sam, &message),
        here.answered(&sam, &message)
    );
    assert_eq!(ran.load(Ordering::SeqCst), 1);
    for answer in [&b, &c] {
        assert_eq!(
            (&answer["reply"], &answer["session_id"]),
            (&a["reply"], &a["session_id"])
        );
    }
}

/// Two replicas on one database, each given the same message at the same
/// moment, start one turn between them, for a new talk and one begun.
#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread")]
async fn a_message_sent_to_two_replicas_at_once_starts_one_turn() {
    use workforce_common::session_postgres::{run_session_migrations, PostgresSessionStore};
    workforce_postgres::test_support::with_test_pool(
        PostgresSessionStore::build_pool,
        |pool| async move {
            run_session_migrations(&pool).await.unwrap();
            let mut hubs = Vec::new();
            for instance in ["one", "two"] {
                let data = tempfile::tempdir().unwrap();
                let store: Arc<dyn SessionStore> =
                    PostgresSessionStore::with_shared_pool_as(pool.clone(), "default", instance);
                let (service, llm) = crate::session_store_factory::KEPT_IN
                    .scope(store, kept_by(data.path()))
                    .await;
                let ran = numbered(&llm).await;
                hubs.push((Replica::of(&service), ran, llm, data));
            }
            let (sam, talk) = (Uuid::new_v4().to_string(), Uuid::new_v4());
            let mut session = None;
            for number in 1..=3 {
                let message = say_in(talk, number, "Hello");
                let (a, b) = tokio::join!(
                    hubs[0].0.answered(&sam, &message),
                    hubs[1].0.answered(&sam, &message)
                );
                assert_eq!(
                    (&a["reply"], &a["session_id"]),
                    (&b["reply"], &b["session_id"])
                );
                let session = session.get_or_insert(a["session_id"].clone());
                assert_eq!(*session, a["session_id"]);
                let ran: usize = hubs.iter().map(|hub| hub.1.load(Ordering::SeqCst)).sum();
                assert_eq!(ran as i32, number);
            }

            // Taken by the other hub once this one saw no turn of it.
            let (talk, there) = (Uuid::new_v4(), &hubs[1].0.service.sessions);
            let channel = workforce_agent::talk::channel(&sam, talk);
            let mut kept = there.get_or_create(&channel, &sam, "default").unwrap();
            kept.add_user_message("Hello", Some(&format!("{talk}:1")));
            there.save(&kept).unwrap();
            let asked = AtomicUsize::new(0);
            let here = || {
                if asked.fetch_add(1, Ordering::SeqCst) == 1 {
                    assert!(there.try_claim_turn(&kept.id, "claim", 60).unwrap());
                }
                false
            };
            let sessions = hubs[0].0.service.sessions.as_ref();
            let stands = standing(sessions, &channel, &sam, &format!("{talk}:1"), here);
            assert_eq!(stands.unwrap(), (kept.id.clone(), Standing::Running));
        },
    )
    .await;
}

/// A hub that died once the message was kept may have done some of what it
/// asks, so it isn't run again; one that died before kept nothing, and it is.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_kept_by_a_hub_that_died_is_not_run_again() {
    let data = tempfile::tempdir().unwrap();
    let (service, llm) = kept_by(data.path()).await;
    let ran = numbered(&llm).await;
    let (sam, talk) = (Uuid::new_v4().to_string(), Uuid::new_v4());
    let replica = Replica::of(&service);
    let channel = workforce_agent::talk::channel(&sam, talk);
    let mut session = replica
        .service
        .sessions
        .get_or_create(&channel, &sam, "default")
        .unwrap();

    let kept = say_in(talk, 1, "Pay the invoice");
    session.add_user_message("Pay the invoice", Some(&format!("{talk}:1")));
    replica.service.sessions.save(&session).unwrap();
    let cut_short = replica.send(&sam, kept).await;
    let why = cut_short.error.expect("it says so");
    assert!(
        why.starts_with("turn failed") && why.contains("isn't run again"),
        "{why}"
    );
    assert_eq!(ran.load(Ordering::SeqCst), 0);

    let never_kept = replica.answered(&sam, &say_in(talk, 2, "And this")).await;
    assert_eq!(never_kept["reply"], "Reply 1");
    let still = replica.send(&sam, say_in(talk, 1, "Pay the invoice")).await;
    assert!(
        still.error.is_some(),
        "a later reply isn't the first message's"
    );
    assert_eq!(ran.load(Ordering::SeqCst), 1);
}

/// Sent again while its turn only starts here, the message kept but nothing
/// saying yet that it runs, it is running and not cut short.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_whose_turn_only_starts_here_is_not_cut_short() {
    let data = tempfile::tempdir().unwrap();
    let (service, _llm) = kept_by(data.path()).await;
    let (sam, talk) = (Uuid::new_v4().to_string(), Uuid::new_v4());
    let replica = Replica::of(&service);
    let channel = workforce_agent::talk::channel(&sam, talk);
    let starts = replica.ctx.turns.talking(&channel).unwrap();
    let mut session = service
        .sessions
        .get_or_create(&channel, &sam, "default")
        .unwrap();
    session.add_user_message("One", Some(&format!("{talk}:1")));
    service.sessions.save(&session).unwrap();

    let sent = replica.send(&sam, say_in(talk, 1, "One")).await;
    assert_eq!(sent.output["status"], "running", "{:?}", sent.error);
    drop(starts);
    let sent = replica.send(&sam, say_in(talk, 1, "One")).await;
    assert!(sent.error.unwrap().contains("cut short"));
}

/// A turn that begins after it was asked whether one runs, and before the
/// session is read, is looked for once more: it runs, or is over by then with
/// its reply.
#[tokio::test(flavor = "multi_thread")]
async fn a_turn_that_begins_as_a_message_is_looked_for_is_not_cut_short() {
    let data = tempfile::tempdir().unwrap();
    let (service, _llm) = kept_by(data.path()).await;
    let sessions = service.sessions.as_ref();
    let sam = Uuid::new_v4().to_string();
    let standing_when = |begun: &dyn Fn(&mut Session) -> bool| {
        let talk = Uuid::new_v4();
        let (channel, id) = (
            workforce_agent::talk::channel(&sam, talk),
            format!("{talk}:1"),
        );
        let mut session = sessions.get_or_create(&channel, &sam, "default").unwrap();
        session.add_user_message("One", Some(&id));
        sessions.save(&session).unwrap();
        let asked = AtomicUsize::new(0);
        let here = || match asked.fetch_add(1, Ordering::SeqCst) {
            0 => false,
            _ => begun(&mut sessions.get(&session.id).unwrap().unwrap()),
        };
        standing(sessions, &channel, &sam, &id, here).unwrap().1
    };
    assert_eq!(standing_when(&|_| true), Standing::Running);
    let over = |session: &mut Session| {
        session.add_assistant_message("Reply 1", 0);
        sessions.save(session).unwrap();
        false
    };
    assert_eq!(standing_when(&over), Standing::Answered("Reply 1".into()));
    assert_eq!(standing_when(&|_| false), Standing::CutShort);
}

/// A turn that runs on one replica is found on another by the id the message
/// itself gives, before its sender was told any.
#[tokio::test(flavor = "multi_thread")]
async fn a_running_turn_is_found_from_another_replica() {
    let data = tempfile::tempdir().unwrap();
    let (service, llm) = kept_by(data.path()).await;
    let ran = numbered(&llm).await;
    let replicas = Arc::new(Replicas::default());
    let joined = || {
        let (fleet, inbox) = replicas.join();
        let replica = Replica::on(&service, fleet);
        serve(Arc::downgrade(&replica.ctx), inbox);
        replica
    };
    let (here, there) = (joined(), joined());
    let (sam, talk) = (Uuid::new_v4().to_string(), Uuid::new_v4());
    let id = Said::new(talk, 1).turn_id(&sam, "default");
    let found = async {
        for _ in 0..200 {
            let polled = there.call(POLL, &sam, json!({ "turn_id": id })).await;
            if polled.success {
                return polled.output;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("never found");
    };
    let message = say_in(talk, 1, "One");
    let (answer, found) = tokio::join!(here.answered(&sam, &message), found);
    assert_eq!(
        (&found["status"], &found["turn_id"], &found["session_id"]),
        (&json!("running"), &json!(id), &answer["session_id"])
    );
    assert_eq!(answer["reply"], "Reply 1");
    assert_eq!(ran.load(Ordering::SeqCst), 1);
}

/// A compaction folds a talk's live transcript, never its archive, where a
/// message sent again is still found with its own reply.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_folded_away_by_a_compaction_is_answered_for_from_the_archive() {
    let data = tempfile::tempdir().unwrap();
    let (service, llm) = kept_by(data.path()).await;
    let ran = numbered(&llm).await;
    let (sam, talk) = (Uuid::new_v4().to_string(), Uuid::new_v4());
    let here = Replica::of(&service);
    for (number, reply) in [(1, "Reply 1"), (2, "Reply 2")] {
        let answer = here.answered(&sam, &say_in(talk, number, "Go on")).await;
        assert_eq!(answer["reply"], reply);
    }
    let channel = workforce_agent::talk::channel(&sam, talk);
    let id = service.sessions.find(&channel, &sam).unwrap().unwrap().id;
    let mut session = service.sessions.get(&id).unwrap().unwrap();
    session.messages.clear();
    session.add_user_message("What was said so far", None);
    service.sessions.save(&session).unwrap();
    let kept = service.sessions.get(&id).unwrap().unwrap();
    assert!(kept.messages.iter().all(|m| m.external_id.is_none()));

    for (number, reply) in [(1, "Reply 1"), (2, "Reply 2")] {
        let answer = here.answered(&sam, &say_in(talk, number, "Go on")).await;
        assert_eq!(answer["reply"], reply);
    }
    assert_eq!(ran.load(Ordering::SeqCst), 2);
}

/// The archive is what tells a message sent again once the transcript is
/// compacted, so a message it can't keep runs nothing. A link into a folder
/// that isn't there reads as no archive yet, and can't be written.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_message_the_archive_cant_keep_runs_nothing() {
    let data = tempfile::tempdir().unwrap();
    let (service, llm) = kept_by(data.path()).await;
    let ran = numbered(&llm).await;
    let (sam, talk) = (Uuid::new_v4().to_string(), Uuid::new_v4());
    let channel = workforce_agent::talk::channel(&sam, talk);
    let session = service
        .sessions
        .get_or_create(&channel, &sam, "default")
        .unwrap();
    let archive = service
        .workspace
        .join(format!("sessions/{}.archive.jsonl", session.id));
    let _ = std::fs::remove_file(&archive);
    std::fs::create_dir_all(archive.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(data.path().join("gone/archive"), &archive).unwrap();
    let sent = Replica::of(&service)
        .send(&sam, say_in(talk, 1, "Pay the invoice"))
        .await;
    let why = sent.error.expect("it says so");
    assert!(why.contains("keeping the talk's message"), "{why}");
    assert_eq!(ran.load(Ordering::SeqCst), 0);
}

/// A turn that couldn't be picked up after a restart left no answer: the
/// message reads as cut short, never as answered with the hub's apology.
#[tokio::test(flavor = "multi_thread")]
async fn a_talk_that_couldnt_be_picked_up_reads_as_cut_short() {
    let data = tempfile::tempdir().unwrap();
    let (service, llm) = kept_by(data.path()).await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .respond_with(wiremock::ResponseTemplate::new(400).set_body_string("no such model"))
        .with_priority(1)
        .mount(&llm)
        .await;
    let (sam, talk) = (Uuid::new_v4().to_string(), Uuid::new_v4());
    let channel = workforce_agent::talk::channel(&sam, talk);
    let mut session = service
        .sessions
        .get_or_create(&channel, &sam, "default")
        .unwrap();
    session.add_user_message("Pay the invoice", Some(&format!("{talk}:1")));
    service.sessions.save(&session).unwrap();
    let asked = session.messages.last().unwrap().id.clone();
    let principal = workforce_common::session::TurnPrincipal {
        run_as: Some(sam.clone()),
        bill_to: None,
    };
    service
        .sessions
        .begin_turn(&session.id, Some(&asked), &principal)
        .unwrap();
    let record = service.workspace.join(format!(
        "sessions/{}{}",
        session.id,
        workforce_common::session::TURN_RECORD_SUFFIX
    ));
    let mut turn: Value = serde_json::from_slice(&std::fs::read(&record).unwrap()).unwrap();
    turn["instance"] = "a hub that died".into();
    std::fs::write(&record, turn.to_string()).unwrap();
    let here = Replica::of(&service);

    let (told, mut heard) = tokio::sync::broadcast::channel(16);
    crate::slack_manager::resume_interrupted_tasks(
        Arc::clone(&here.ctx.gateway.registry),
        Vec::new(),
        crate::session_push::SessionPush::new(None, told),
        None,
    )
    .await;
    tokio::time::timeout(Duration::from_secs(60), heard.recv())
        .await
        .expect("the pick-up fails and says so")
        .unwrap();
    assert!(service.sessions.interrupted_turns().unwrap().is_empty());

    let again = here.send(&sam, say_in(talk, 1, "Pay the invoice")).await;
    let why = again.error.expect("it says so");
    assert!(why.contains("cut short"), "{why}");
}

/// A message without an id of the talk's own shape runs nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_without_its_id_is_refused() {
    let data = tempfile::tempdir().unwrap();
    let (service, llm) = kept_by(data.path()).await;
    let ran = numbered(&llm).await;
    let here = Replica::of(&service);
    for id in [
        json!(null),
        json!("new"),
        json!("x:1"),
        json!(format!("{}:x", Uuid::new_v4())),
    ] {
        let sent = here.send("sam", json!({ "id": id, "message": "Hi" })).await;
        assert!(!sent.success, "{id}");
    }
    assert_eq!(ran.load(Ordering::SeqCst), 0);
}
