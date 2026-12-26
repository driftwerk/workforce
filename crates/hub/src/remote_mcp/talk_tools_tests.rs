//! A talk taken end to end, over HTTP as another hub sends it: who is
//! offered it, what its turn may do, and who may read it back.

use std::sync::Arc;

use serde_json::{json, Value};
use workforce_common::settings::{RemoteMcpConfig, ToolLoadingMode};
use workforce_desk::board_sync::{Remote, RemoteError};
use workforce_identity::store::IdentityStore;
use workforce_identity::types::IdentityRole;

use crate::desk_board_sync::tests::{serve_remote, RemoteHub};
use crate::desk_board_sync::{HubRemote, Secret};
use crate::mcp_turn::testing::Probe;
use crate::remote_mcp::testing::fixture_with_devices;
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

fn say(message: &str) -> Value {
    json!({ "message": message, "session": "new", "wait_seconds": 20 })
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
            assert!(hub.agents(key).await[0].get("talks").is_none());
        }
    }
    let on = hub(|_| {}, &["agent.*"]).await;
    assert_eq!(on.agents(&on.remote.device_token).await[0]["talks"], true);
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

    let first = session(&device.call("talk.send", say("One")).await.unwrap());
    let second = session(&device.call("talk.send", say("Two")).await.unwrap());
    assert_ne!(first, second);
    let more = json!({ "message": "More", "session": first });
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
        device
            .call("talk.send", json!({ "message": "In", "session": chat }))
            .await,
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
