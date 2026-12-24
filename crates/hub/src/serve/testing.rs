//! Agents built for tests through composition: on a mock LLM, on the
//! ChatGPT backend, with identities; what tests across the hub start from.

use std::sync::Arc;

use workforce_common::locking::LockManager;
use workforce_common::settings::WorkforceConfig;
use workforce_identity::types::{Identity, IdentityRole, IdentityStatus};

use super::compose::{Compose as _, SharedAgentResources};
use super::AgentService;
use crate::vault::Vault;

/// A service whose identity store holds one active and one suspended
/// person, returned with them.
pub(crate) async fn service_with_members(
    dir: &std::path::Path,
) -> (Arc<AgentService>, Identity, Identity) {
    use workforce_identity::store::IdentityStore;
    let service = plain_service(dir).await;
    let active = Identity::new("active", IdentityRole::Member);
    let suspended =
        Identity::new("suspended", IdentityRole::Member).with_status(IdentityStatus::Suspended);
    let store = workforce_identity::sqlite::SqliteIdentityStore::in_memory().unwrap();
    store.create(&active).unwrap();
    store.create(&suspended).unwrap();
    service.set_identity_store(Arc::new(store));
    (service, active, suspended)
}

fn plain_config(data_dir: &std::path::Path) -> WorkforceConfig {
    let mut config = WorkforceConfig::default();
    config.hub.data_dir = data_dir.to_string_lossy().to_string();
    config.memory.db_path = data_dir.join("memory.db").to_string_lossy().into_owned();
    config.llm.api_key = Some("test-key".into());
    config
}

pub(crate) async fn plain_service(data_dir: &std::path::Path) -> Arc<AgentService> {
    AgentService::from_config(plain_config(data_dir), None)
        .await
        .unwrap()
}

/// [`plain_service`] on a hub whose policy file, kept in `data_dir`, asks
/// before every connector write.
pub(crate) async fn service_asking_before_writes(data_dir: &std::path::Path) -> Arc<AgentService> {
    let policy = data_dir.join("policy.yaml");
    std::fs::write(
        &policy,
        "rules:\n  - { name: allow-all, scope: global, tool: \"*\", action: allow }\ndefaults:\n  - { name: ask-writes, scope: global, tool: \"@connector_write\", action: ask }\n",
    )
    .unwrap();
    let mut config = plain_config(data_dir);
    config.hub.policy_path = Some(policy.to_string_lossy().into_owned());
    AgentService::from_config(config, None).await.unwrap()
}

/// An agent whose provider is a local OpenAI-compatible endpoint that
/// answers every call, streamed or not, with a short reply.
pub(crate) async fn service_on_mock_llm(
    data_dir: &std::path::Path,
) -> (Arc<AgentService>, wiremock::MockServer) {
    service_on_mock_llm_with(data_dir, |_| {}).await
}

/// [`service_on_mock_llm`], with `configure` applied to its config last.
pub(crate) async fn service_on_mock_llm_with(
    data_dir: &std::path::Path,
    configure: impl FnOnce(&mut WorkforceConfig),
) -> (Arc<AgentService>, wiremock::MockServer) {
    let (config, server) = mock_llm_config(data_dir, configure).await;
    (
        AgentService::from_config(config, None).await.unwrap(),
        server,
    )
}

/// The config of an agent on `data_dir` whose provider is the returned
/// mock, with `configure` applied last.
pub(crate) async fn mock_llm_config(
    data_dir: &std::path::Path,
    configure: impl FnOnce(&mut WorkforceConfig),
) -> (WorkforceConfig, wiremock::MockServer) {
    use wiremock::matchers::{body_partial_json, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    let chunk = |body: serde_json::Value| format!("data: {body}\n\n");
    let sse = [
        chunk(serde_json::json!({"id": "c1", "object": "chat.completion.chunk", "model": "mock",
            "choices": [{"index": 0, "delta": {"role": "assistant", "content": "done"}, "finish_reason": null}]})),
        chunk(serde_json::json!({"id": "c1", "object": "chat.completion.chunk", "model": "mock",
            "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}})),
        "data: [DONE]\n\n".to_string(),
    ]
    .concat();
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(body_partial_json(serde_json::json!({"stream": true})))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(sse),
        )
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "c1", "object": "chat.completion", "model": "mock",
            "choices": [{"index": 0, "message": {"role": "assistant", "content": "done"}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}
        })))
        .mount(&server)
        .await;

    let mut config = WorkforceConfig::default();
    config.hub.data_dir = data_dir.to_string_lossy().to_string();
    config.memory.db_path = std::path::Path::new(&config.hub.data_dir)
        .join("memory.db")
        .to_string_lossy()
        .into_owned();
    config.llm.provider = "ollama".into();
    config.llm.api_key = Some(server.uri());
    config.llm.default_model = "mock".into();
    configure(&mut config);
    (config, server)
}

/// An agent built against the ChatGPT backend at `server`, on
/// `provider = "chatgpt"` unless `configure` says otherwise.
pub(crate) async fn chatgpt_service(
    data_dir: &std::path::Path,
    server: &wiremock::MockServer,
    configure: impl FnOnce(&mut WorkforceConfig),
) -> Arc<AgentService> {
    chatgpt_service_on(data_dir, server, configure, None).await
}

/// [`chatgpt_service`] on a hub whose Codex runs on `codex_worker`.
pub(crate) async fn chatgpt_service_on(
    data_dir: &std::path::Path,
    server: &wiremock::MockServer,
    configure: impl FnOnce(&mut WorkforceConfig),
    codex_worker: Option<Arc<dyn crate::coding_sandbox::SandboxLauncher>>,
) -> Arc<AgentService> {
    let mut config = WorkforceConfig::default();
    config.hub.data_dir = data_dir.to_string_lossy().to_string();
    config.memory.db_path = std::path::Path::new(&config.hub.data_dir)
        .join("memory.db")
        .to_string_lossy()
        .into_owned();
    config.subscription.chatgpt_direct = true;
    config.llm.provider = "chatgpt".into();
    config.llm.default_model = "gpt-6.1-sol".into();
    configure(&mut config);
    let agent_config = config.default_agent().cloned();
    let global_vault = Arc::new(Vault::open(&data_dir.join("global.enc"), "test-key").unwrap());
    let subscriptions = crate::subscription::Subscriptions::new(&config)
        .with_chatgpt(crate::subscription::ChatGptBackend::at(
            &server.uri(),
            format!("{}/oauth/token", server.uri()),
            true,
        ))
        .with_device_logins(crate::subscription::DeviceLogins::new(
            Some(Arc::clone(&global_vault)),
            crate::subscription::DeviceAuthClient::at(reqwest::Client::new(), &server.uri()),
        ));
    let subscriptions = match codex_worker {
        Some(worker) => subscriptions.with_codex_worker(worker),
        None => subscriptions,
    };
    super::compose::build_inner(
        config,
        None,
        agent_config.as_ref(),
        None,
        Arc::new(LockManager::new()),
        SharedAgentResources {
            knowledge: None,
            local_agents: None,
            surface_registry: None,
            workflow_runtime: None,
            subscriptions,
        },
        Some(global_vault),
        true,
    )
    .await
    .unwrap()
}

/// Store `person`'s own ChatGPT login on the agent; returns its access
/// token.
pub(crate) fn store_chatgpt_login(service: &AgentService, person: &str) -> String {
    let login = crate::subscription::test_support::login(
        &format!("acct-{}", uuid::Uuid::new_v4()),
        person,
        "rt-0",
    );
    let access = crate::subscription::AuthJson::parse(&login)
        .unwrap()
        .access_token()
        .unwrap()
        .to_string();
    service
        .vault
        .as_ref()
        .expect("agent vault")
        .set(&format!("users/{person}/codex/auth_json"), &login)
        .unwrap();
    access
}

pub(crate) async fn answer_bearer(server: &wiremock::MockServer, access: &str) {
    use wiremock::matchers::{header, method, path};
    wiremock::Mock::given(method("POST"))
        .and(path("/responses"))
        .and(header("authorization", format!("Bearer {access}").as_str()))
        .respond_with(crate::subscription::test_support::recorded(
            crate::subscription::test_support::TEXT,
        ))
        .mount(server)
        .await;
}

/// A Slack surface that records every message sent through it, as
/// `(channel, thread, text)`, and their blocks; while refusing, it takes
/// none, and while hanging, it never answers a message. It fetches the
/// files it was given ([`SentToSlack::give_file`]), none while they are held.
#[derive(Default)]
pub(crate) struct SentToSlack {
    files: parking_lot::Mutex<
        std::collections::HashMap<String, workforce_common::session::SessionAttachment>,
    >,
    /// The ids of the files asked for, in order.
    fetches: parking_lot::Mutex<Vec<String>>,
    holding: std::sync::atomic::AtomicBool,
    let_go: tokio::sync::Notify,
    refused: std::sync::atomic::AtomicUsize,
    sent: parking_lot::Mutex<Vec<(String, Option<String>, String)>>,
    blocks: parking_lot::Mutex<Vec<Option<Vec<serde_json::Value>>>>,
    refusing: std::sync::atomic::AtomicBool,
    hanging: std::sync::atomic::AtomicBool,
}

impl SentToSlack {
    /// What was sent, in order.
    pub(crate) fn sent(&self) -> Vec<(String, Option<String>, String)> {
        self.sent.lock().clone()
    }

    /// The blocks of what was sent, in order.
    pub(crate) fn blocks(&self) -> Vec<Option<Vec<serde_json::Value>>> {
        self.blocks.lock().clone()
    }

    /// Has `file` be what fetching the file `id` gives.
    pub(crate) fn give_file(&self, id: &str, file: workforce_common::session::SessionAttachment) {
        self.files.lock().insert(id.into(), file);
    }

    /// Holds up every fetch from now on, or lets them all go.
    pub(crate) fn hold_files(&self, holding: bool) {
        self.holding
            .store(holding, std::sync::atomic::Ordering::SeqCst);
        self.let_go.notify_waiters();
    }

    /// The ids of the files asked for, in order.
    pub(crate) fn fetches(&self) -> Vec<String> {
        self.fetches.lock().clone()
    }

    /// Takes nothing from now on, or takes again.
    pub(crate) fn refuse(&self, refusing: bool) {
        self.refusing
            .store(refusing, std::sync::atomic::Ordering::SeqCst);
    }

    /// How many messages it refused.
    pub(crate) fn refused(&self) -> usize {
        self.refused.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Never answers a message from now on, or answers again.
    pub(crate) fn hang(&self, hanging: bool) {
        self.hanging
            .store(hanging, std::sync::atomic::Ordering::SeqCst);
    }

    /// Register a fresh one as `service`'s Slack surface.
    pub(crate) async fn on(service: &AgentService) -> Arc<Self> {
        Self::registered(
            service,
            workforce_common::channels::SurfaceKey::platform("slack"),
        )
        .await
    }

    /// Register a fresh one as `service`'s Slack surface of `workspace`.
    pub(crate) async fn in_workspace(service: &AgentService, workspace: &str) -> Arc<Self> {
        Self::registered(
            service,
            workforce_common::channels::SurfaceKey::workspace("slack", workspace),
        )
        .await
    }

    async fn registered(
        service: &AgentService,
        key: workforce_common::channels::SurfaceKey,
    ) -> Arc<Self> {
        let surface = Arc::new(Self::default());
        service.surface_registry.write().await.register(
            key,
            Arc::clone(&surface) as Arc<dyn workforce_common::channels::ChannelSurface>,
        );
        surface
    }
}

#[async_trait::async_trait]
impl workforce_common::channels::ChannelSurface for SentToSlack {
    fn platform(&self) -> &str {
        "slack"
    }

    fn capabilities(&self) -> workforce_common::channels::ChannelCapabilities {
        workforce_common::channels::ChannelCapabilities {
            send_message: true,
            threads: true,
            ..Default::default()
        }
    }

    async fn add_reaction(&self, _: &workforce_common::channels::Reaction) -> eyre::Result<()> {
        Ok(())
    }

    async fn remove_reaction(&self, _: &workforce_common::channels::Reaction) -> eyre::Result<()> {
        Ok(())
    }

    async fn fetch_shared(
        &self,
        file: &workforce_common::channels::SharedFile,
        _: &str,
        _: &str,
    ) -> Result<workforce_common::session::SessionAttachment, String> {
        self.fetches.lock().push(file.id.clone());
        loop {
            let mut let_go = std::pin::pin!(self.let_go.notified());
            let_go.as_mut().enable();
            if !self.holding.load(std::sync::atomic::Ordering::SeqCst) {
                break;
            }
            let_go.await;
        }
        self.files.lock().get(&file.id).cloned().ok_or_else(|| {
            format!(
                "The user attached `{}`, but it was not downloaded.",
                file.name
            )
        })
    }

    async fn open_conversation(&self, user_id: &str) -> eyre::Result<String> {
        eyre::ensure!(
            !self.refusing.load(std::sync::atomic::Ordering::SeqCst),
            "Slack refused it"
        );
        Ok(format!("D-{user_id}"))
    }

    async fn send_message(
        &self,
        message: &workforce_common::channels::OutboundMessage,
    ) -> eyre::Result<workforce_common::channels::SentMessage> {
        if self.refusing.load(std::sync::atomic::Ordering::SeqCst) {
            self.refused
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            eyre::bail!("Slack refused it");
        }
        if self.hanging.load(std::sync::atomic::Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        let mut sent = self.sent.lock();
        sent.push((
            message.channel.clone(),
            message.thread_id.clone(),
            message.text.clone(),
        ));
        self.blocks.lock().push(message.blocks.clone());
        Ok(workforce_common::channels::SentMessage {
            channel: message.channel.clone(),
            message_id: format!("{}.{}", sent.len(), 0),
            thread_id: message.thread_id.clone(),
            platform: "slack".into(),
        })
    }
}

/// The tool names each agent-turn request to `server` offered; requests
/// made outside a turn, which offer no tools, are left out.
pub(crate) async fn offered_tools(server: &wiremock::MockServer) -> Vec<Vec<String>> {
    server
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter_map(|request| {
            let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
            body["tools"].as_array().map(|tools| {
                tools
                    .iter()
                    .filter_map(|tool| tool["function"]["name"].as_str().map(str::to_string))
                    .collect()
            })
        })
        .collect()
}
