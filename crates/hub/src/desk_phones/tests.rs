//! A phone's routes as its link serves them: in memory, never on a port.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::body::{to_bytes, Body};
use axum::http::{Request, StatusCode};
use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::io::DuplexStream;
use tokio_tungstenite::tungstenite::Message as Ws;
use tokio_tungstenite::WebSocketStream;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;
use uuid::Uuid;
use workforce_agent::runner::{InjectedMessage, CURRENT_SESSION_ID};
use workforce_agent::tools::approval::SelfServe;
use workforce_common::channels::desk::DeskSignal;
use workforce_common::channels::DESK_CHANNEL;
use workforce_common::config_files::{self, WORKSPACE_CONFIG};
use workforce_common::persistence::SqliteStore;
use workforce_common::session::{MessageRole, SessionMessage};
use workforce_common::settings::{
    AccessMode, AgentAccessConfig, AgentWorkspaceConfig, OwnerType, ScopeFilterConfig,
    WorkforceConfig,
};
use workforce_desk::crew::{By, Party};
use workforce_desk::floor::DecideRef;
use workforce_desk::model::SessionState;
use workforce_desk::needs_you::NeedsKind;
use workforce_desk::open_item::{NewItem, OpenKind};
use workforce_desk::phone_store::{testing, NewPhone};
use workforce_desk::store::build_pool;
use workforce_identity::types::{Identity, IdentityRole, IdentityStatus};
use workforce_phone_link::{LinkKeys, Secret};
use workforce_postgres::test_support::with_test_pool;
use workforce_postgres::PostgresPool;

mod listening;

use super::*;
use crate::agent_registry::AgentRegistry;
use crate::approvals::grant;
use crate::approvals::store::{PendingApprovalStore, SqlitePendingApprovalStore};
use crate::approvals::trust::testing::{Books, EXPLAIN};
use crate::boss::store::{BossStore, MemoryBossStore, NoticeKind, PauseWhy};
use crate::boss::{BossKey, Bosses};
use crate::broadcast::BroadcastMessage;
use crate::desk_crew::deliver::theirs_mark;
use crate::desk_crew::phone_said::Said;
use crate::desk_crew::tests::{
    agent, agent_configured, calls_tool_once, desk, desk_at_home, desk_remembering, eventually,
    hold_session, hook, hook_url, hub_with, new_session, write_config, Anyone, Compacting,
    ModelHeld, TurnsHeld,
};
use crate::desk_floor::Choice;
use crate::desk_phones::reach::Unreached;
use crate::hub_core::live_turns::{Applied, Control};
use crate::scope_gate::ScopeGate;
use crate::serve::AgentService;

/// The hub's holder, asking from their own Desk.
pub(super) struct Person(pub(super) String);

#[async_trait::async_trait]
impl Authorize for Person {
    async fn authorize(
        &self,
        _: &HeaderMap,
        _: Option<&str>,
    ) -> Result<Option<String>, StatusCode> {
        Ok(Some(self.0.clone()))
    }

    async fn authorize_desk(&self, _: &HeaderMap) -> Result<String, StatusCode> {
        Ok(self.0.clone())
    }
}

pub(super) struct Hub {
    pub(super) phones: Arc<DeskPhones>,
    pub(super) person: String,
    /// Another copy of the hub's, on the same database.
    pub(super) other: Desk,
    /// How many of its next looks at who a person is fail.
    unknown: Arc<AtomicUsize>,
    /// While set, its people can't be counted.
    uncounted: Arc<AtomicBool>,
    /// Scout's model.
    _llm: wiremock::MockServer,
}

/// Scout overseeing in one conversation.
const CONVERSING: &str = "[oversight]\nenabled = true\nruntime = \"conversation\"\n";

/// What the hub's computer is called.
pub(super) const COMPUTER: &str = "Studio Mac";

/// A hub running Desk with one agent, Scout, held by one person.
pub(super) async fn hub(pool: PostgresPool, dir: &std::path::Path) -> Hub {
    hub_overseen(pool, dir, "").await
}

/// [`hub`], Scout overseeing as `oversight` says.
async fn hub_overseen(pool: PostgresPool, dir: &std::path::Path, oversight: &str) -> Hub {
    hub_until(pool, dir, oversight, CancellationToken::new()).await
}

/// [`hub_overseen`], Scout's DM compacting once it is filled
/// ([`Hub::filled_dm`]).
async fn hub_compacting(pool: PostgresPool, dir: &std::path::Path, oversight: &str) -> Hub {
    let scout = agent_configured(dir, "scout", "Shipped.", &[], Compacting::soon).await;
    let desk = desk(pool.clone(), dir).await;
    let person = Identity::new("Sam", IdentityRole::SystemAdmin);
    let stop = CancellationToken::new();
    hub_of(scout, person, None, desk, pool, dir, oversight, stop).await
}

/// [`hub`], Scout overseeing in one conversation, its crew's loops stopped:
/// no turn of Scout's runs on what the person says.
async fn hub_conversing(pool: PostgresPool, dir: &std::path::Path) -> Hub {
    let stopped = CancellationToken::new();
    stopped.cancel();
    hub_until(pool, dir, CONVERSING, stopped).await
}

/// [`hub_overseen`], its crew's loops running until `stop`.
async fn hub_until(
    pool: PostgresPool,
    dir: &std::path::Path,
    oversight: &str,
    stop: CancellationToken,
) -> Hub {
    let desk = desk(pool.clone(), dir).await;
    hub_on(desk, pool, dir, oversight, stop).await
}

/// [`hub_until`], running `desk`.
async fn hub_on(
    desk: Desk,
    pool: PostgresPool,
    dir: &std::path::Path,
    oversight: &str,
    stop: CancellationToken,
) -> Hub {
    let person = Identity::new("Sam", IdentityRole::SystemAdmin);
    let scout = agent(dir, "scout", "Shipped.").await;
    hub_of(scout, person, None, desk, pool, dir, oversight, stop).await
}

/// [`hub_on`], its agent `scout` with its model, held by `person`, on the
/// bus `nats`.
#[allow(clippy::too_many_arguments)]
async fn hub_of(
    (scout, _llm): (Arc<AgentService>, wiremock::MockServer),
    person: Identity,
    nats: Option<async_nats::Client>,
    desk: Desk,
    pool: PostgresPool,
    dir: &std::path::Path,
    oversight: &str,
    stop: CancellationToken,
) -> Hub {
    let bosses = Arc::new(MemoryBossStore::default());
    hub_with_store(
        (scout, _llm),
        person,
        nats,
        desk,
        pool,
        dir,
        oversight,
        stop,
        bosses,
    )
    .await
}

/// [`hub_of`], its bosses' conversations kept in `bosses`.
#[allow(clippy::too_many_arguments)]
async fn hub_with_store(
    (scout, _llm): (Arc<AgentService>, wiremock::MockServer),
    person: Identity,
    nats: Option<async_nats::Client>,
    desk: Desk,
    pool: PostgresPool,
    dir: &std::path::Path,
    oversight: &str,
    stop: CancellationToken,
    bosses: Arc<dyn BossStore>,
) -> Hub {
    let bosses = (!oversight.is_empty()).then(|| {
        write_config(&scout, oversight);
        Bosses::local(bosses)
    });
    let state = Arc::try_unwrap(hub_with(&[scout], bosses))
        .ok()
        .expect("the hub's only handle");
    let unknown = Arc::new(AtomicUsize::new(0));
    let uncounted = Arc::new(AtomicBool::new(false));
    let people = crate::boss_links::tests::Flaky {
        inner: state.identity_store.clone().unwrap(),
        fail: Arc::clone(&uncounted),
        fails_by_id: Arc::clone(&unknown),
    };
    let vault = crate::vault::Vault::open(&dir.join("vault"), "test-key").unwrap();
    let state = Arc::new(GatewayState {
        identity_store: Some(Arc::new(people)),
        vault: Some(Arc::new(vault)),
        nats: nats.or(state.nats.clone()),
        telemetry_store: Some(Arc::new(SqliteStore::open(&dir.join("audit.db")).unwrap())),
        ..state
    });
    state
        .identity_store
        .as_ref()
        .unwrap()
        .create(&person)
        .unwrap();
    let elsewhere = dir.join("elsewhere");
    std::fs::create_dir_all(&elsewhere).unwrap();
    let other = crate::desk_crew::tests::desk(pool, &elsewhere).await;
    let mut config = WorkforceConfig::default();
    config.desk.phones.computer = Some(COMPUTER.into());
    let crew = crate::desk_crew::CrewHub::start(
        Arc::clone(&state),
        desk.clone(),
        crate::desk_crew::Timing::default(),
        stop,
    );
    Hub {
        phones: Arc::new(crate::desk_driver::served_with(
            &state, &config, desk, crew, None,
        )),
        person: person.id.to_string(),
        other,
        unknown,
        uncounted,
        _llm,
    }
}

impl Hub {
    pub(super) async fn paired(&self, may_run: bool) -> Uuid {
        testing::paired(self.other.store(), &self.person, may_run)
            .await
            .id
    }

    /// Pairs the phone of `keys`, which comes to the relay with `pass`.
    pub(super) async fn pair(&self, keys: &LinkKeys, pass: Secret, may_run: bool) -> Uuid {
        let phone = NewPhone {
            name: "Pocket".into(),
            link_key: keys.public(),
            approval_key: None,
            pass,
            may_run,
        };
        testing::pair(self.other.store(), &self.person, &phone)
            .await
            .id
    }
}

/// `app`'s answer to a request that carries the hub's own token every way
/// one can be.
pub(super) async fn ask(
    app: &Router,
    method: &str,
    path: &str,
    body: Value,
) -> (StatusCode, Value) {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header("authorization", "Bearer gateway-token")
        .header("cookie", "token=gateway-token")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let answer = app.clone().oneshot(request).await.unwrap();
    let status = answer.status();
    let bytes = to_bytes(answer.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or_default())
}

#[tokio::test(start_paused = true)]
async fn a_phones_body_is_small_and_comes_in_time() {
    let sized = |size| received(Body::from(vec![7; size]), BODY_MAX);
    assert_eq!(sized(BODY_MAX).await.unwrap().len(), BODY_MAX);
    let large = sized(BODY_MAX + 1).await.unwrap_err();
    assert_eq!(large.status(), StatusCode::PAYLOAD_TOO_LARGE);

    let begun = tokio::time::Instant::now();
    let first = futures::stream::once(async { Ok::<_, std::io::Error>(Bytes::from("{")) });
    let never = futures::StreamExt::chain(first, futures::stream::pending());
    let late = received(Body::from_stream(never), BODY_MAX)
        .await
        .unwrap_err();
    assert_eq!(late.status(), StatusCode::REQUEST_TIMEOUT);
    assert!(begun.elapsed() >= BODY_WITHIN);
}

#[test]
fn a_computer_is_called_what_its_settings_say_and_else_what_its_system_does() {
    let called = |computer: Option<&str>| {
        computer_name(&DeskPhonesConfig {
            computer: computer.map(str::to_string),
            ..Default::default()
        })
    };
    assert_eq!(
        called(Some(" \u{202e}Studio\nMac ")).as_deref(),
        Some("StudioMac")
    );
    let long = "é".repeat(100);
    assert_eq!(called(Some(&long)), Some("é".repeat(64)));
    let system = called(None);
    assert!(system.is_some());
    assert_eq!(called(Some("\u{200b} ")), system);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_phone_that_holds_back_its_body_does_no_more_than_it_may_when_it_ends() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = hub(pool, dir.path()).await;
        let id = hub.paired(true).await;
        let app = hub.phones.router(&hub.phones.connect(id).await.unwrap());
        let start = |body: Body| {
            let request = Request::post("/api/desk/sessions")
                .header("content-type", "application/json")
                .body(body)
                .unwrap();
            app.clone().oneshot(request)
        };
        let large = start(Body::from(vec![b' '; BODY_MAX + 1])).await.unwrap();
        assert_eq!(large.status(), StatusCode::PAYLOAD_TOO_LARGE);

        let new = json!({ "engine": "claude", "name": "s", "cwd": dir.path() }).to_string();
        let (sends, sent) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(1);
        let sent = futures::stream::unfold(sent, |mut sent| async move {
            sent.recv().await.map(|piece| (piece, sent))
        });
        let answer = tokio::spawn(start(Body::from_stream(sent)));
        for piece in [" ", " ", " "] {
            sends.send(Ok(Bytes::from(piece))).await.unwrap();
        }
        let store = hub.other.store();
        let off = store.phone_change(&hub.person, id, None, Some(false)).await;
        off.unwrap().unwrap();
        sends.send(Ok(Bytes::from(new))).await.unwrap();
        drop(sends);
        let answer = answer.await.unwrap().unwrap();
        assert_eq!(answer.status(), StatusCode::FORBIDDEN);
        let said = to_bytes(answer.into_body(), usize::MAX).await.unwrap();
        let said: Value = serde_json::from_slice(&said).unwrap();
        assert_eq!(said["code"], "phone_may_not_run");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_phone_reaches_what_is_marked_for_it_as_its_person_and_nothing_else() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = hub(pool, dir.path()).await;
        let id = hub.paired(false).await;
        let app = hub.phones.router(&hub.phones.connect(id).await.unwrap());

        for path in [
            "/api/desk/sessions",
            "/api/desk/layout",
            "/api/desk/needs-you",
            "/api/desk/conversations",
            "/api/desk/conversations?token=gateway-token",
            "/api/desk/conversations/scout",
        ] {
            let (status, said) = ask(&app, "GET", path, Value::Null).await;
            assert_eq!(status, StatusCode::OK, "{path}: {said}");
        }
        let (status, agents) = ask(&app, "GET", "/api/agents", Value::Null).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(agents["agents"][0]["id"], "scout");
        let (status, floor) = ask(&app, "GET", "/api/desk/floor", Value::Null).await;
        assert_eq!(
            (status, &floor["error"]),
            (StatusCode::NOT_FOUND, &json!("no_floor")),
            "let in: this hub keeps no floor"
        );

        let one = format!("/api/desk/phones/{id}");
        for (method, path, body) in [
            ("GET", "/api/desk/providers", Value::Null),
            ("GET", "/api/desk/phones", Value::Null),
            ("PATCH", one.as_str(), json!({ "mayRun": true })),
            ("DELETE", one.as_str(), Value::Null),
            ("PUT", "/api/desk/phones/may-run", json!({ "mayRun": true })),
            ("POST", "/api/desk/run", json!({})),
            ("GET", "/api/desk/none-such", Value::Null),
            ("GET", "/api/desk//sessions", Value::Null),
        ] {
            let (status, said) = ask(&app, method, path, body).await;
            assert_eq!(
                (status, &said["code"]),
                (StatusCode::FORBIDDEN, &json!("phone_not_allowed")),
                "{method} {path}: {said}"
            );
        }
        let start = json!({ "engine": "claude", "name": "s", "cwd": dir.path() });
        let (status, said) = ask(&app, "POST", "/api/desk/sessions", start.clone()).await;
        assert_eq!(
            (status, &said["code"]),
            (StatusCode::FORBIDDEN, &json!("phone_may_not_run"))
        );

        // Turned on through another copy of the hub: the next request goes by it.
        hub.other
            .store()
            .phone_change(&hub.person, id, None, Some(true))
            .await
            .unwrap();
        let (status, said) = ask(&app, "POST", "/api/desk/sessions", start).await;
        assert_eq!(status, StatusCode::OK, "{said}");
        let session = said["id"].as_str().unwrap();
        let path = format!("/api/desk/sessions/{session}/conversation");
        assert_eq!(
            ask(&app, "GET", &path, Value::Null).await,
            (StatusCode::OK, json!({ "messages": [], "before": null })),
            "nothing said yet"
        );

        let removed = hub.other.store().phone_remove(&hub.person, id);
        assert!(removed.await.unwrap());
        let (status, said) = ask(&app, "GET", "/api/desk/sessions", Value::Null).await;
        assert_eq!(
            (status, &said["code"]),
            (StatusCode::FORBIDDEN, &json!("phone_removed"))
        );
        assert_eq!(
            hub.phones.connect(id).await.err(),
            Some(PhoneRefused::Removed)
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_phone_reads_what_was_said_in_a_session_its_secrets_hidden() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let desk = desk_at_home(pool.clone(), dir.path()).await;
        crate::desk_driver::install_desk_for_test(desk.clone());
        let offered = crate::gateway::desk_features(true);
        for feature in ["desk.conversation", "desk.phone_hearing"] {
            assert!(offered.iter().any(|f| f == feature), "{feature}");
        }
        let hub = hub_on(desk, pool, dir.path(), "", CancellationToken::new()).await;
        let id = hub.paired(true).await;
        let app = hub.phones.router(&hub.phones.connect(id).await.unwrap());
        let start = json!({ "engine": "claude", "name": "s", "cwd": dir.path(),
            "prompt": "Fix the login" });
        let (status, said) = ask(&app, "POST", "/api/desk/sessions", start).await;
        assert_eq!(status, StatusCode::OK, "{said}");
        let session = said["id"].as_str().unwrap();

        let named = json!({ "engine": "claude", "name": "Try --password hunter2",
            "cwd": dir.path() });
        let (status, started) = ask(&app, "POST", "/api/desk/sessions", named).await;
        assert_eq!(status, StatusCode::OK, "{started}");
        let (_, listed) = ask(&app, "GET", "/api/desk/sessions", Value::Null).await;
        let of: Uuid = started["id"].as_str().unwrap().parse().unwrap();
        let url = hook_url(dir.path(), of).await;
        let asked = tokio::spawn(async move {
            let body = json!({ "hook_event_name": "PermissionRequest", "tool_name": "Bash",
                "tool_input": { "command": "ls" } });
            hook(&url, body).await
        });
        let pending = eventually("the request", async || {
            hub.phones.desk.view(of).unwrap().pending
        })
        .await;
        let at = format!("/api/desk/sessions/{of}/approvals/{}", pending.id);
        let (status, denied) = ask(&app, "POST", &at, json!({ "decision": "deny" })).await;
        assert_eq!(status, StatusCode::OK, "{denied}");
        asked.await.unwrap();
        for read in [started, listed, denied].map(|read| read.to_string()) {
            assert!(
                read.contains("Try --password [hidden]") && !read.contains("hunter2"),
                "{read}"
            );
        }

        let secret = format!("ghp_{}", "Mn4".repeat(12));
        let now = chrono::Utc::now().to_rfc3339();
        let lines = [
            json!({ "type": "user", "uuid": "u1", "timestamp": now,
                "message": { "role": "user", "content": "Fix the login" } }),
            json!({ "type": "assistant", "uuid": "a1", "timestamp": now,
                "message": { "role": "assistant", "stop_reason": "end_turn", "content": [
                    { "type": "text", "text": format!("The token {secret} had expired.") }] } }),
        ];
        let project = dir.path().join(".claude/projects/-s");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(
            project.join(format!("{session}.jsonl")),
            lines.map(|l| format!("{l}\n")).concat(),
        )
        .unwrap();

        let path = format!("/api/desk/sessions/{session}/conversation");
        let (status, page) = ask(&app, "GET", &path, Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        let messages = page["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 2);
        assert_eq!(
            (&messages[0]["role"], &messages[0]["text"]),
            (&json!("person"), &json!("Fix the login"))
        );
        assert_eq!(
            (&messages[1]["role"], &messages[1]["hidden"]),
            (&json!("engine"), &json!(1))
        );
        let told = messages[1]["text"].as_str().unwrap();
        assert!(told.ends_with("had expired.") && !told.contains(&secret));
        assert_eq!(page["before"], Value::Null);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_phone_reads_its_needs_you_items_with_secrets_hidden_and_acts_on_them_as_they_are() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = hub(pool, dir.path()).await;
        let id = hub.paired(false).await;
        let app = hub.phones.router(&hub.phones.connect(id).await.unwrap());
        hub.owns_scout();
        let (said, hidden) = ("Run it --password hunter2", "Run it --password [hidden]");
        let new = NewItem {
            needs: Some(NeedsKind::Decision),
            holding_up: Some(said.into()),
            cant_decide: Some(said.into()),
            source: Some(said.into()),
            options: vec![said.into()],
            ..NewItem::ask("scout", OpenKind::Ask, None, said)
        };
        hub.phones.desk.store().item_open(&new).await.unwrap();
        let raw = hub.phones.crew.needs_listed().await.unwrap().remove(0);
        assert_eq!(raw.what, said, "Desk's own list is told it as it is");

        let path = "/api/desk/needs-you";
        let (status, listed) = ask(&app, "GET", path, Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{listed}");
        let at = format!("{path}/{}/snooze", raw.id);
        let snooze = json!({ "until": "hour", "revision": listed["items"][0]["revision"] });
        let (status, snoozed) = ask(&app, "POST", &at, snooze).await;
        assert_eq!(status, StatusCode::OK, "{snoozed}");
        for item in [&listed["items"][0], &snoozed["item"]] {
            for text in ["title", "what", "why", "holdingUp", "source"] {
                assert_eq!(item[text], hidden, "{text}");
            }
            assert_eq!(item["id"], json!(raw.id));
            assert_eq!(item["revision"], raw.revision, "of its words as they are");
            assert_eq!(item["channel"], raw.channel);
            assert_eq!(
                item["choices"][0]["label"], said,
                "an answer is matched by it"
            );
        }
    })
    .await;
}

impl Hub {
    /// The person's messages in their DM with Scout, and Scout's replies.
    fn dm(&self) -> Vec<(MessageRole, String, Option<String>)> {
        let scout = self.phones.state.registry.get("scout").unwrap();
        let dm = scout.sessions.find(DESK_CHANNEL, &self.person).unwrap();
        dm.map(|dm| dm.messages)
            .unwrap_or_default()
            .into_iter()
            .map(|m| (m.role, m.content, m.external_id))
            .collect()
    }

    /// The person's DM with Scout, begun as the conversation Scout runs as,
    /// and where that is kept.
    async fn conversation(&self) -> (Uuid, Arc<dyn BossStore>) {
        let state = &self.phones.state;
        let scout = state.registry.get("scout").unwrap();
        let dm = scout
            .sessions
            .get_or_create(DESK_CHANNEL, &self.person, "scout")
            .unwrap();
        scout.sessions.save(&dm).unwrap();
        let id = dm.id.parse().unwrap();
        let store = Arc::clone(&state.boss.as_ref().unwrap().store);
        let key = BossKey::main("scout", &self.person);
        crate::boss::conversation::mark(scout.sessions.as_ref(), &dm.id, &key).unwrap();
        store.ensure(id, &key).await.unwrap();
        (id, store)
    }

    /// Has Scout's calls go through the gate the hub's start installs.
    async fn gated(&self) {
        let state = &self.phones.state;
        let scout = state.registry.get("scout").unwrap();
        let computer = self.phones.desk.computer();
        let _routes = crate::desk_browser::install(
            state,
            &scout.config,
            computer.clone(),
            CancellationToken::new(),
        );
        crate::desk_computer::install(computer, Arc::clone(&scout.config));
        let crew = crate::desk_crew::for_state(state).unwrap();
        crew.tooled(&scout).await;
    }

    /// What Scout's model, given `words` said through `app`, is told of the
    /// call to `tool` with `input` it answers them with.
    async fn called(&self, app: &Router, words: &str, tool: &str, input: Value) -> String {
        calls_tool_once(&self._llm, words, tool, input).await;
        let body = json!({ "id": Uuid::new_v4(), "text": words });
        let (status, said) = ask(app, "POST", SAY, body).await;
        assert_eq!(status, StatusCode::OK, "{said}");
        let told = |request: &wiremock::Request| -> Option<String> {
            let body: Value = serde_json::from_slice(&request.body).ok()?;
            let messages = body["messages"].as_array()?;
            let said = messages
                .iter()
                .position(|m| m["role"] == "user" && m["content"].to_string().contains(words))?;
            let answer = messages[said..].iter().find(|m| m["role"] == "tool")?;
            Some(answer["content"].to_string())
        };
        eventually("the model told of its call", async || {
            let sent = self._llm.received_requests().await?;
            sent.iter().find_map(told)
        })
        .await
    }
}

const SAY: &str = "/api/desk/dm/scout/say";

/// Whatever a phone may do, its person talks with their boss from it: kept
/// once as theirs from that phone, and answered in the conversation.
#[tokio::test(flavor = "multi_thread")]
async fn a_person_talks_with_their_boss_from_a_phone_that_may_run_nothing() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = hub_overseen(pool, dir.path(), "[oversight]\nenabled = true\n").await;
        let phone = hub.paired(false).await;
        let app = hub.phones.router(&hub.phones.connect(phone).await.unwrap());
        let id = Uuid::new_v4();
        let body = json!({ "id": id, "text": "How is the release going?" });
        for _ in 0..2 {
            let (status, said) = ask(&app, "POST", SAY, body.clone()).await;
            assert_eq!((status, said), (StatusCode::OK, json!({ "kept": true })));
        }
        for _ in 0..500 {
            if hub.dm().iter().any(|(_, said, _)| said == "Shipped.") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let dm = hub.dm();
        let mark = theirs_mark(Some(phone), &id.to_string());
        let theirs: Vec<_> = dm
            .iter()
            .filter(|(role, ..)| *role == MessageRole::User)
            .collect();
        assert_eq!(theirs.len(), 1, "{dm:?}");
        assert_eq!(theirs[0].1, "How is the release going?");
        assert_eq!(theirs[0].2.as_deref(), Some(mark.as_str()));
        assert!(dm.iter().any(|(_, said, _)| said == "Shipped."), "{dm:?}");

        for (path, text, refused) in [
            (SAY, " ", StatusCode::BAD_REQUEST),
            (SAY, "/new", StatusCode::FORBIDDEN),
            ("/api/desk/dm/ghost/say", "hi", StatusCode::NOT_FOUND),
        ] {
            let body = json!({ "id": Uuid::new_v4(), "text": text });
            let (status, said) = ask(&app, "POST", path, body).await;
            assert_eq!(status, refused, "{path} {text:?}: {said}");
        }
        let long = json!({ "id": Uuid::new_v4(), "text": "a".repeat(20_001) });
        assert_eq!(
            ask(&app, "POST", SAY, long).await.0,
            StatusCode::BAD_REQUEST
        );
    })
    .await;
}

/// A boss that runs as one conversation is given a phone's words as that
/// phone's, once however often they are sent.
#[tokio::test(flavor = "multi_thread")]
async fn a_conversing_boss_is_given_a_phones_words_as_that_phones() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = hub_conversing(pool, dir.path()).await;
        let (conversation, store) = hub.conversation().await;
        let phone = hub.paired(false).await;
        let app = hub.phones.router(&hub.phones.connect(phone).await.unwrap());
        let id = Uuid::new_v4();
        let body = json!({ "id": id, "text": "How is the release going?" });
        for _ in 0..2 {
            let (status, said) = ask(&app, "POST", SAY, body.clone()).await;
            assert_eq!((status, said), (StatusCode::OK, json!({ "kept": true })));
        }
        let mark = theirs_mark(Some(phone), &id.to_string());
        let kept = store
            .noticed(conversation, &format!("dm:{mark}"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(kept.notice.kind, NoticeKind::Person);
        assert_eq!(kept.phone, Some(phone));
        let theirs: Vec<_> = hub
            .dm()
            .into_iter()
            .filter(|(role, ..)| *role == MessageRole::User)
            .collect();
        let said = "How is the release going?".to_string();
        assert_eq!(theirs, [(MessageRole::User, said, Some(mark))]);
    })
    .await;
}

/// Words from a phone that may not run things never undo the person's Stop,
/// nor any other pause: they are kept, and the phone is told what holds the
/// boss. From one that may, they lift it, as from the computer. Neither
/// phone resumes a boss any other way.
#[tokio::test(flavor = "multi_thread")]
async fn a_phone_that_may_not_run_things_never_lifts_a_boss_s_pause() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = hub_conversing(pool, dir.path()).await;
        let (conversation, store) = hub.conversation().await;
        let phone = hub.paired(false).await;
        let app = hub.phones.router(&hub.phones.connect(phone).await.unwrap());
        let says = async |text: &str| {
            let body = json!({ "id": Uuid::new_v4(), "text": text });
            let (status, said) = ask(&app, "POST", SAY, body).await;
            assert_eq!((status, &said["kept"]), (StatusCode::OK, &json!(true)));
            said["paused"].as_str().map(str::to_string)
        };
        let paused = async || {
            let c = store.conversation(conversation).await.unwrap().unwrap();
            c.pause.map(|p| p.why)
        };

        for (why, told) in [
            (
                PauseWhy::Stop,
                "You stopped it. Resume it in Desk on your computer.",
            ),
            (PauseWhy::Failing, "failing to run"),
            (PauseWhy::Limit, "paused at your plan limit"),
            (PauseWhy::Runaway, "far more turns than usual"),
        ] {
            store.pause(conversation, why, None).await.unwrap();
            let said = says("go on").await.expect("told why it waits");
            assert!(said.contains(told), "{said}");
            assert_eq!(paused().await, Some(why));
            store.resume(conversation, &[why]).await.unwrap();
        }
        assert_eq!(says("go on").await, None, "nothing holds it");

        store
            .pause(conversation, PauseWhy::Stop, None)
            .await
            .unwrap();
        let phones = hub.other.store();
        phones
            .phone_change(&hub.person, phone, None, Some(true))
            .await
            .unwrap();
        let path = "/api/desk/boss/scout/resume";
        let (status, refused) = ask(&app, "POST", path, json!({})).await;
        assert_eq!(
            (status, &refused["code"]),
            (StatusCode::FORBIDDEN, &json!("phone_not_allowed"))
        );
        assert_eq!(paused().await, Some(PauseWhy::Stop));
        assert_eq!(says("go on").await, None);
        assert_eq!(paused().await, None);
    })
    .await;
}

/// What a boss is told of a call its turn may not make for a phone.
const WITHHELD: &str = "isn't allowed to start or run work";

/// Asked from a phone that may not run things, a boss, `conversing` or not,
/// starts nothing, and does once it may.
async fn starts_only_for_a_phone_that_may_run_things(conversing: bool) {
    let (tool, runtime) = match conversing {
        true => ("crew_start", "runtime = \"conversation\"\n"),
        false => ("crew_start_session", ""),
    };
    let oversight = format!("[oversight]\nenabled = true\nlevel = \"full\"\n{runtime}");
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = hub_overseen(pool, dir.path(), &oversight).await;
        hub.gated().await;
        if conversing {
            hub.conversation().await;
        }
        let folder = dir.path().join("acme-web");
        std::fs::create_dir_all(&folder).unwrap();
        let phone = hub.paired(false).await;
        let app = hub.phones.router(&hub.phones.connect(phone).await.unwrap());
        let start = |goal: &str| {
            json!({ "folder": folder, "goal": goal, "name": goal, "reason": "They asked." })
        };
        let goals = || -> Vec<String> {
            let sessions = hub.phones.desk.list();
            sessions.into_iter().map(|s| s.goal).collect()
        };

        let words = "Start on the login page";
        let told = hub.called(&app, words, tool, start("Login page")).await;
        assert!(told.contains(WITHHELD), "{told}");
        assert!(goals().is_empty(), "{told}");

        let phones = hub.other.store();
        phones
            .phone_change(&hub.person, phone, None, Some(true))
            .await
            .unwrap();
        let words = "Start on the date picker";
        let told = hub.called(&app, words, tool, start("Date picker")).await;
        assert!(!told.contains(WITHHELD), "{told}");
        assert_eq!(goals(), ["Date picker"], "{told}");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_classic_boss_starts_nothing_a_limited_phone_asks_for() {
    starts_only_for_a_phone_that_may_run_things(false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_conversing_boss_starts_nothing_a_limited_phone_asks_for() {
    starts_only_for_a_phone_that_may_run_things(true).await;
}

/// A close the person asked for from a phone that may not run things closes
/// nothing, and does once it may.
#[tokio::test(flavor = "multi_thread")]
async fn a_boss_closes_nothing_a_limited_phone_asks_for() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let on = "[oversight]\nenabled = true\nlevel = \"watch\"\nruntime = \"conversation\"\n";
        let hub = hub_overseen(pool, dir.path(), on).await;
        hub.gated().await;
        hub.conversation().await;
        let s = new_session(&hub.phones.desk, dir.path(), "acme").await;
        let phone = hub.paired(false).await;
        let app = hub.phones.router(&hub.phones.connect(phone).await.unwrap());
        let close = json!({
            "action": "close",
            "session_id": s.id,
            "person_asked": true,
            "reason": "They asked.",
        });
        let desk = &hub.phones.desk;
        let closed = || {
            desk.view(s.id)
                .map_or(true, |v| v.state == SessionState::Closed)
        };

        let words = "Close acme please";
        let told = hub.called(&app, words, "crew_control", close.clone()).await;
        assert!(told.contains(WITHHELD), "{told}");
        assert!(!closed(), "{told}");

        let phones = hub.other.store();
        phones
            .phone_change(&hub.person, phone, None, Some(true))
            .await
            .unwrap();
        let words = "Now close acme";
        let told = hub.called(&app, words, "crew_control", close).await;
        assert!(!told.contains(WITHHELD), "{told}");
        eventually("the close", async || closed().then_some(())).await;
    })
    .await;
}

/// Any phone stops the turn its person's boss runs, and none that isn't
/// theirs.
#[tokio::test(flavor = "multi_thread")]
async fn any_phone_stops_its_persons_boss() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = hub_overseen(pool, dir.path(), "[oversight]\nenabled = true\n").await;
        let phone = hub.paired(false).await;
        let app = hub.phones.router(&hub.phones.connect(phone).await.unwrap());
        let stop = async |boss: &str| {
            let path = format!("/api/desk/dm/{boss}/stop");
            ask(&app, "POST", &path, json!({})).await
        };
        let none = (StatusCode::OK, json!({ "stopped": false }));
        assert_eq!(stop("scout").await, none);
        assert_eq!(stop("ghost").await.0, StatusCode::NOT_FOUND);

        let scout = hub.phones.state.registry.get("scout").unwrap();
        let running = async |person: &str| {
            let dm = scout
                .sessions
                .get_or_create(DESK_CHANNEL, person, "scout")
                .unwrap();
            let (turn, inbox) = hold_session(&scout, &dm.id).await;
            let cancelled = turn.cancel_token();
            let ended = tokio::spawn({
                let cancelled = cancelled.clone();
                async move {
                    let _held = (turn, inbox);
                    cancelled.cancelled().await;
                }
            });
            (cancelled, ended)
        };
        let (anothers, _held) = running("another-person").await;
        assert_eq!(stop("scout").await, none);
        assert!(!anothers.is_cancelled());

        let (_, ended) = running(&hub.person).await;
        assert_eq!(
            stop("scout").await,
            (StatusCode::OK, json!({ "stopped": true }))
        );
        ended.await.unwrap();
        assert_eq!(stop("scout").await, none);
    })
    .await;
}

/// What a phone says to a busy boss: from one that may run things it is
/// read in the turn running, once however often it is sent, and holds that
/// turn once the phone no longer may; unread by the time that turn ends, it
/// has a turn of its own.
#[tokio::test(flavor = "multi_thread")]
async fn a_phone_that_may_run_things_is_heard_in_the_running_turn() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = hub_overseen(pool, dir.path(), "[oversight]\nenabled = true\n").await;
        let phone = hub.paired(true).await;
        let app = hub.phones.router(&hub.phones.connect(phone).await.unwrap());
        let scout = hub.phones.state.registry.get("scout").unwrap();
        let crew = crate::desk_crew::for_state(&hub.phones.state).unwrap();
        let dm = scout
            .sessions
            .get_or_create(DESK_CHANNEL, &hub.person, "scout")
            .unwrap()
            .id;
        let withheld = || {
            CURRENT_SESSION_ID.sync_scope(dm.clone(), || {
                crew.phone_withholds("scout", "crew.start_session", &json!({}))
                    .is_some()
            })
        };
        let (turn, mut inbox) = hold_session(&scout, &dm).await;

        let id = Uuid::new_v4();
        let body = json!({ "id": id, "text": "Don't merge that." });
        let sends = || {
            let (app, body) = (app.clone(), body.clone());
            tokio::spawn(async move { ask(&app, "POST", SAY, body).await })
        };
        let first = sends();
        let given = tokio::time::timeout(Duration::from_secs(10), inbox.rx.recv()).await;
        let mark = theirs_mark(Some(phone), &id.to_string());
        assert!(
            matches!(
                given.unwrap(),
                Some(InjectedMessage::UserMessage { text, external_id, .. })
                    if text == "Don't merge that." && external_id.as_ref() == Some(&mark)
            ),
            "in the turn that runs, as that phone's"
        );
        let again = sends();
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(inbox.rx.try_recv().is_err(), "once");
        assert!(!withheld());
        let phones = hub.other.store();
        let runs = async |may: bool| {
            let change = phones.phone_change(&hub.person, phone, None, Some(may));
            change.await.unwrap();
        };
        runs(false).await;
        assert!(withheld());

        drop((turn, inbox));
        for sent in [first, again] {
            let kept = (StatusCode::OK, json!({ "kept": true }));
            assert_eq!(sent.await.unwrap(), kept);
        }
        let theirs = hub
            .dm()
            .into_iter()
            .filter(|(.., said_as)| said_as.as_ref() == Some(&mark));
        assert_eq!(theirs.count(), 1);
    })
    .await;
}

/// What a phone that may not run things says to a busy boss waits its turn,
/// in the order it was said, and only so much of it.
#[tokio::test(flavor = "multi_thread")]
async fn a_limited_phones_messages_wait_in_order_and_only_so_many() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = hub_overseen(pool, dir.path(), "[oversight]\nenabled = true\n").await;
        let phone = hub.paired(false).await;
        let scout = hub.phones.state.registry.get("scout").unwrap();
        let crew = crate::desk_crew::for_state(&hub.phones.state).unwrap();
        let dm = scout
            .sessions
            .get_or_create(DESK_CHANNEL, &hub.person, "scout")
            .unwrap();
        let (turn, mut inbox) = hold_session(&scout, &dm.id).await;
        let says = |id: Uuid, text: String| {
            crew.phone_said(
                Arc::clone(&scout),
                hub.person.clone(),
                phone,
                id,
                text,
                false,
            )
        };
        let ids: Vec<Uuid> = std::iter::repeat_with(Uuid::new_v4).take(20).collect();
        let mut waiting = Vec::new();
        for (n, id) in ids.iter().enumerate() {
            waiting.push(says(*id, format!("message {n}")).expect("room for it"));
            // Each asks for its turn before the next is said.
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(says(ids[0], "message 0".into()).is_some(), "on its way");
        assert!(says(Uuid::new_v4(), "one more".into()).is_none());
        assert!(inbox.rx.try_recv().is_err());

        drop((turn, inbox));
        for at in &mut waiting {
            let settled = at.wait_for(|at| *at != Said::Waiting);
            let settled = tokio::time::timeout(Duration::from_secs(60), settled).await;
            assert_eq!(*settled.expect("in time").unwrap(), Said::Kept);
        }
        let said: Vec<String> = hub
            .dm()
            .into_iter()
            .filter(|(role, ..)| *role == MessageRole::User)
            .map(|(_, said, _)| said)
            .collect();
        let expected: Vec<String> = (0..20).map(|n| format!("message {n}")).collect();
        assert_eq!(said, expected);
    })
    .await;
}

/// An agent its access policy keeps the person from is no more theirs to
/// talk with from a phone than from their computer: a boss they don't see
/// answers as one that doesn't exist, whatever is asked of it, and one of
/// their own that they do see says so.
#[tokio::test(flavor = "multi_thread")]
async fn a_phone_is_held_to_who_may_talk_with_an_agent() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = hub_overseen(pool, dir.path(), "[oversight]\nenabled = true\n").await;
        let phone = hub.paired(true).await;
        let app = hub.phones.router(&hub.phones.connect(phone).await.unwrap());
        hub.keep_from_scout();
        let body = json!({ "id": Uuid::new_v4(), "text": "hello" });
        for act in ["say", "stop", &format!("stop/{}", Uuid::new_v4())] {
            let to = async |agent: &str| {
                let path = format!("/api/desk/dm/{agent}/{act}");
                ask(&app, "POST", &path, body.clone()).await
            };
            let unseen = to("scout").await;
            assert_eq!(unseen.0, StatusCode::NOT_FOUND, "{act}");
            assert_eq!(unseen, to("ghost").await, "{act}");
        }

        hub.owns_scout();
        assert_eq!(takes(&app).await, [("scout".to_string(), json!(false))]);
        assert_eq!(
            ask(&app, "POST", SAY, body).await,
            (StatusCode::FORBIDDEN, json!({ "error": KEPT_FROM }))
        );
        assert!(hub.dm().is_empty());
    })
    .await;
}

/// What a person hears of an agent whose access policy keeps them from it.
const KEPT_FROM: &str = "Access denied by this agent's policy.";

impl Hub {
    /// Makes Scout the hub's person's own.
    fn owns_scout(&self) {
        let scout = self.phones.state.registry.get("scout").unwrap();
        *scout.owner_override.write() = Some((Some(self.person.clone()), OwnerType::User));
    }

    /// Has what is new to Scout checked against `topic`, which asks its
    /// model. Its config says so too: a reload publishes what that says, and
    /// one of what the setup wrote comes whenever the watcher gets to it.
    fn scoped(&self, topic: &str) {
        let scope = ScopeFilterConfig {
            custom_prompt: Some(topic.into()),
            ..Default::default()
        };
        let gate = ScopeGate::new(HashMap::new());
        let scout = self.phones.state.registry.get("scout").unwrap();
        files_scope(&scout, Some(topic));
        scout.set_scope_gate(Arc::clone(&gate));
        gate.upsert("scout".into(), scope);
    }

    /// Has nothing new to Scout checked any more, reloads or not.
    fn unscoped(&self) {
        let scout = self.phones.state.registry.get("scout").unwrap();
        files_scope(&scout, None);
        scout.set_scope_gate(ScopeGate::new(HashMap::new()));
    }

    /// The person's DM with Scout, filled past where it compacts: its session.
    fn filled_dm(&self) -> String {
        let scout = self.phones.state.registry.get("scout").unwrap();
        let sessions = scout.sessions.as_ref();
        let dm = sessions
            .get_or_create(DESK_CHANNEL, &self.person, "scout")
            .unwrap();
        let id = dm.id.clone();
        Compacting::fill(sessions, dm);
        id
    }

    /// How many times Scout's model was asked to answer in a turn that holds
    /// `text`.
    async fn asked_to_answer(&self, text: &str) -> usize {
        let sent = self._llm.received_requests().await.unwrap();
        sent.iter()
            .filter_map(|r| serde_json::from_slice::<Value>(&r.body).ok())
            .filter(|b| b["stream"] == true && b["messages"].to_string().contains(text))
            .count()
    }

    /// Sends Scout a message from `phone`: where it is.
    fn sends_scout(&self, phone: Uuid) -> tokio::sync::watch::Receiver<Said> {
        self.says_to_scout(phone, false)
    }

    /// The same, one that was `spoken` or not.
    fn says_to_scout(&self, phone: Uuid, spoken: bool) -> tokio::sync::watch::Receiver<Said> {
        let state = &self.phones.state;
        let scout = state.registry.get("scout").unwrap();
        let crew = crate::desk_crew::for_state(state).unwrap();
        let (person, text) = (self.person.clone(), "Go on.".to_string());
        crew.phone_said(scout, person, phone, Uuid::new_v4(), text, spoken)
            .unwrap()
    }

    /// Has phone `id` run things, or not, from here on.
    async fn switches(&self, id: Uuid, may_run: bool) {
        let phones = self.other.store();
        let change = phones.phone_change(&self.person, id, None, Some(may_run));
        change.await.unwrap().unwrap();
    }

    /// Keeps the hub's person from Scout by its access policy.
    pub(super) fn keep_from_scout(&self) {
        let others = AgentAccessConfig {
            mode: AccessMode::Allowlist,
            allow: vec!["someone-else".into()],
            ..Default::default()
        };
        let gate = &self.phones.state.access_gate;
        gate.upsert("scout".into(), others);
    }
}

/// Gives `scout`'s config the scope that keeps to `topic`, or none, the rest
/// of it as it was.
fn files_scope(scout: &AgentService, topic: Option<&str>) {
    let path = scout.workspace.join(WORKSPACE_CONFIG);
    let text = config_files::read(&path).unwrap().unwrap_or_default();
    let mut config: toml_edit::DocumentMut = text.parse().unwrap();
    match topic {
        Some(topic) => config["scope"]["custom_prompt"] = toml_edit::value(topic),
        None => {
            config.remove("scope");
        }
    }
    AgentWorkspaceConfig::write(&scout.workspace, &config.to_string()).unwrap();
}

/// Whether the phone on `app` is told it may message each agent it lists.
async fn takes(app: &Router) -> Vec<(String, Value)> {
    let (status, listed) = ask(app, "GET", "/api/agents", Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    let agents = listed["agents"].as_array().unwrap().iter();
    agents
        .map(|a| {
            let id = a["id"].as_str().unwrap().to_string();
            (id, a["takesPhoneMessages"].clone())
        })
        .collect()
}

const STOP: &str = "/api/desk/dm/scout/stop";

/// Where a phone stops the one message it said to Scout under `id`.
fn stop_of(id: impl std::fmt::Display) -> String {
    format!("{STOP}/{id}")
}

/// A stop that names no message, or that the hub doesn't know, is refused
/// and never taken for the stop of whatever runs.
#[tokio::test(flavor = "multi_thread")]
async fn a_stop_the_hub_cant_read_stops_nothing() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = hub(pool, dir.path()).await;
        let phone = hub.paired(true).await;
        let app = hub.phones.router(&hub.phones.connect(phone).await.unwrap());
        let scout = hub.phones.state.registry.get("scout").unwrap();
        let dm = scout
            .sessions
            .get_or_create(DESK_CHANNEL, &hub.person, "scout")
            .unwrap();
        let (turn, _inbox) = hold_session(&scout, &dm.id).await;
        let unlisted = format!("{}/now", stop_of(Uuid::new_v4()));
        for (path, refused) in [
            (stop_of("m1"), StatusCode::BAD_REQUEST),
            (stop_of("%20"), StatusCode::BAD_REQUEST),
            (stop_of(""), StatusCode::FORBIDDEN),
            (unlisted, StatusCode::FORBIDDEN),
        ] {
            let (status, said) = ask(&app, "POST", &path, Value::Null).await;
            assert_eq!(status, refused, "{path}: {said}");
            assert!(!turn.is_cancelled(), "{path}");
        }
    })
    .await;
}

/// An agent that is no boss takes the messages, and the Stop, of a phone
/// that may run things alone: another is told so, and beforehand.
#[tokio::test(flavor = "multi_thread")]
async fn an_agent_that_is_no_boss_takes_messages_from_a_phone_that_may_run_things() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = hub(pool, dir.path()).await;
        let phone = hub.paired(false).await;
        let app = hub.phones.router(&hub.phones.connect(phone).await.unwrap());
        let id = Uuid::new_v4();
        let body = json!({ "id": id, "text": "How is the release going?" });
        for path in [SAY, STOP, &stop_of(id)] {
            let (status, said) = ask(&app, "POST", path, body.clone()).await;
            assert_eq!(
                (status, &said["code"]),
                (StatusCode::FORBIDDEN, &json!("phone_bosses_only")),
                "{path}: {said}"
            );
        }
        assert!(hub.dm().is_empty());
        assert_eq!(takes(&app).await, [("scout".to_string(), json!(false))]);

        hub.switches(phone, true).await;
        assert_eq!(takes(&app).await, [("scout".to_string(), json!(true))]);
        for _ in 0..2 {
            let (status, said) = ask(&app, "POST", SAY, body.clone()).await;
            assert_eq!((status, said), (StatusCode::OK, json!({ "kept": true })));
        }
        let dm = eventually("the answer", async || {
            let dm = hub.dm();
            let answered = dm.iter().any(|(_, said, _)| said == "Shipped.");
            answered.then_some(dm)
        })
        .await;
        let mark = theirs_mark(Some(phone), &id.to_string());
        let theirs: Vec<_> = dm
            .into_iter()
            .filter(|(role, ..)| *role == MessageRole::User)
            .collect();
        let said = "How is the release going?".to_string();
        assert_eq!(theirs, [(MessageRole::User, said, Some(mark))]);

        let scout = hub.phones.state.registry.get("scout").unwrap();
        let dm = scout.sessions.find(DESK_CHANNEL, &hub.person).unwrap();
        let (turn, inbox) = hold_session(&scout, &dm.unwrap().id).await;
        let cancelled = turn.cancel_token();
        let ended = tokio::spawn(async move {
            let _held = (turn, inbox);
            cancelled.cancelled().await;
        });
        let stopped = (StatusCode::OK, json!({ "stopped": true }));
        assert_eq!(ask(&app, "POST", STOP, json!({})).await, stopped);
        ended.await.unwrap();
    })
    .await;
}

/// A boss takes any phone's messages, and says so beforehand.
#[tokio::test(flavor = "multi_thread")]
async fn a_phone_is_told_its_persons_bosses_take_its_messages_whatever_it_may_do() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = hub_overseen(pool, dir.path(), "[oversight]\nenabled = true\n").await;
        let phone = hub.paired(false).await;
        let app = hub.phones.router(&hub.phones.connect(phone).await.unwrap());
        for may_run in [false, true] {
            hub.switches(phone, may_run).await;
            assert_eq!(takes(&app).await, [("scout".to_string(), json!(true))]);
        }
        hub.keep_from_scout();
        assert!(takes(&app).await.is_empty());
    })
    .await;
}

/// An agent its person doesn't see answers a phone exactly as one that
/// doesn't exist, whatever the phone may do.
#[tokio::test(flavor = "multi_thread")]
async fn an_agent_its_person_doesnt_see_looks_to_a_phone_like_none() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = hub(pool, dir.path()).await;
        hub.keep_from_scout();
        let phone = hub.paired(false).await;
        let app = hub.phones.router(&hub.phones.connect(phone).await.unwrap());
        for may_run in [false, true] {
            hub.switches(phone, may_run).await;
            assert!(takes(&app).await.is_empty());
            for act in ["say", "stop", &format!("stop/{}", Uuid::new_v4())] {
                let to = async |agent: &str| {
                    let path = format!("/api/desk/dm/{agent}/{act}");
                    let body = json!({ "id": Uuid::new_v4(), "text": "hello" });
                    ask(&app, "POST", &path, body).await
                };
                let unseen = to("scout").await;
                assert_eq!(unseen.0, StatusCode::NOT_FOUND);
                assert_eq!(unseen, to("ghost").await, "{act}, may run: {may_run}");
            }
        }
        assert!(hub.dm().is_empty());
    })
    .await;
}

/// What a phone said into an agent's running turn holds that turn once the
/// phone may run nothing, and unread by its end is refused rather than
/// given a turn of its own.
#[tokio::test(flavor = "multi_thread")]
async fn a_phone_switched_off_holds_the_agents_turn_its_words_are_in_and_begins_none() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = hub(pool, dir.path()).await;
        let phone = hub.paired(true).await;
        let app = hub.phones.router(&hub.phones.connect(phone).await.unwrap());
        let scout = hub.phones.state.registry.get("scout").unwrap();
        let crew = crate::desk_crew::for_state(&hub.phones.state).unwrap();
        let dm = scout
            .sessions
            .get_or_create(DESK_CHANNEL, &hub.person, "scout")
            .unwrap()
            .id;
        let withheld = || {
            CURRENT_SESSION_ID.sync_scope(dm.clone(), || {
                crew.phone_withholds("scout", "exec.run", &json!({ "command": "ls" }))
                    .is_some()
            })
        };
        let (turn, mut inbox) = hold_session(&scout, &dm).await;
        let sent = tokio::spawn({
            let body = json!({ "id": Uuid::new_v4(), "text": "Run the tests." });
            async move { ask(&app, "POST", SAY, body).await }
        });
        let given = tokio::time::timeout(Duration::from_secs(10), inbox.rx.recv()).await;
        assert!(given.unwrap().is_some());
        assert!(!withheld());
        hub.switches(phone, false).await;
        assert!(withheld());

        drop((turn, inbox));
        let (status, said) = sent.await.unwrap();
        assert_eq!(
            (status, &said["code"]),
            (StatusCode::FORBIDDEN, &json!("phone_bosses_only")),
            "{said}"
        );
        assert!(hub.dm().is_empty());
    })
    .await;
}

/// A message whose turn another copy of the hub has begun, and not saved
/// yet, is that turn's: sent again through this copy, it is neither said
/// into the turn nor, once the turn is over, given another.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_another_copy_is_answering_is_said_once() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = hub(pool, dir.path()).await;
        let phone = hub.paired(true).await;
        let app = hub.phones.router(&hub.phones.connect(phone).await.unwrap());
        let scout = hub.phones.state.registry.get("scout").unwrap();
        let mut dm = scout
            .sessions
            .get_or_create(DESK_CHANNEL, &hub.person, "scout")
            .unwrap();
        let id = Uuid::new_v4();
        let mark = theirs_mark(Some(phone), &id.to_string());
        let (turn, mut inbox) = scout
            .begin_live_turn_on(
                &dm.id,
                SelfServe::answerable_if(false),
                None,
                Some(mark.as_str()),
            )
            .await
            .unwrap();
        let body = json!({ "id": id, "text": "Ship it." });
        assert_eq!(
            ask(&app, "POST", SAY, body.clone()).await,
            (StatusCode::ACCEPTED, json!({ "kept": false }))
        );
        assert!(inbox.rx.try_recv().is_err(), "the turn is on it already");

        let said = SessionMessage::user("Ship it.", Some(&mark), None, None);
        dm.messages.push(said);
        scout.sessions.save(&dm).unwrap();
        drop((turn, inbox));
        assert_eq!(
            ask(&app, "POST", SAY, body).await,
            (StatusCode::OK, json!({ "kept": true }))
        );
        let kept = (MessageRole::User, "Ship it.".to_string(), Some(mark));
        assert_eq!(hub.dm(), [kept]);
    })
    .await;
}

/// Whether a message is what the agent is for may cost a model's call: it is
/// asked of a new one, never of one on its way or in the DM.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_sent_again_is_not_checked_against_the_agents_scope_again() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = hub(pool, dir.path()).await;
        let phone = hub.paired(true).await;
        let app = hub.phones.router(&hub.phones.connect(phone).await.unwrap());
        let scout = hub.phones.state.registry.get("scout").unwrap();
        hub.scoped(TOPIC);
        let checks = async || {
            let sent = hub._llm.received_requests().await.unwrap();
            sent.iter()
                .filter(|r| String::from_utf8_lossy(&r.body).contains(TOPIC))
                .count()
        };

        let crew = crate::desk_crew::for_state(&hub.phones.state).unwrap();
        let dm = scout
            .sessions
            .get_or_create(DESK_CHANNEL, &hub.person, "scout")
            .unwrap();
        let held = hold_session(&scout, &dm.id).await;
        let id = Uuid::new_v4();
        let on_its_way = crew.phone_said(
            Arc::clone(&scout),
            hub.person.clone(),
            phone,
            id,
            "Is it out?".into(),
            false,
        );
        assert!(on_its_way.is_some());
        let body = json!({ "id": id, "text": "Is it out?" });
        let again = ask(&app, "POST", SAY, body.clone()).await;
        assert_eq!(again.0, StatusCode::ACCEPTED);
        drop(held);
        let kept = (StatusCode::OK, json!({ "kept": true }));
        for _ in 0..2 {
            assert_eq!(ask(&app, "POST", SAY, body.clone()).await, kept);
        }
        assert_eq!(checks().await, 0);

        let new = json!({ "id": Uuid::new_v4(), "text": "And the next one?" });
        for _ in 0..2 {
            assert_eq!(ask(&app, "POST", SAY, new.clone()).await, kept);
        }
        assert_eq!(checks().await, 1);
    })
    .await;
}

/// A phone's message is chat, as one from the computer: its turn runs on
/// the conversation's model, whatever work its words read as.
#[tokio::test(flavor = "multi_thread")]
async fn a_phones_turn_runs_on_the_conversations_model() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = hub(pool, dir.path()).await;
        let phone = hub.paired(true).await;
        let app = hub.phones.router(&hub.phones.connect(phone).await.unwrap());
        let scout = hub.phones.state.registry.get("scout").unwrap();
        let mut resolved = (*scout.resolved.snapshot()).clone();
        let chat = ("conversation".to_string(), "mock-chat".to_string());
        resolved.model_preferences = Some(HashMap::from([chat]));
        scout.resolved.store(resolved);

        let text = "explain what changed overnight";
        assert_eq!(crate::serve::infer_task_type(text, &[]), "research");
        let body = json!({ "id": Uuid::new_v4(), "text": text });
        let (status, said) = ask(&app, "POST", SAY, body).await;
        assert_eq!(status, StatusCode::OK, "{said}");
        let model = eventually("the turn's call", async || {
            let sent = hub._llm.received_requests().await?;
            sent.iter()
                .filter_map(|r| serde_json::from_slice::<Value>(&r.body).ok())
                .find(|b| b["stream"] == true && b["messages"].to_string().contains(text))
                .map(|b| b["model"].clone())
        })
        .await;
        assert_eq!(model, "mock-chat");
    })
    .await;
}

/// What changes while a phone's message waits on a busy agent.
#[derive(Debug, Clone, Copy)]
enum Meanwhile {
    SwitchedOff,
    Removed,
    KeptFromScout,
    /// Kept from Scout, which is the person's own.
    KeptFromTheirs,
    /// Scout is a boss no longer.
    Demoted,
}

impl Meanwhile {
    /// Each, with Scout's oversight and whether the phone may run things
    /// before it, and why the phone's message is refused after it.
    fn each() -> [(&'static str, bool, Self, Unreached); 6] {
        let boss = "[oversight]\nenabled = true\n";
        let refused = Unreached::Refused;
        let denied = Unreached::Denied(KEPT_FROM.into());
        let bosses_only = PhoneRefused::BossesOnly;
        [
            ("", true, Self::SwitchedOff, refused(bosses_only)),
            ("", true, Self::Removed, refused(PhoneRefused::Removed)),
            ("", true, Self::KeptFromScout, Unreached::Unseen),
            ("", true, Self::KeptFromTheirs, denied),
            (boss, false, Self::KeptFromScout, Unreached::Unseen),
            (boss, false, Self::Demoted, refused(bosses_only)),
        ]
    }

    /// Has it happen to `phone` on `hub`.
    async fn happens(self, hub: &Hub, phone: Uuid) {
        match self {
            Self::SwitchedOff => hub.switches(phone, false).await,
            Self::Removed => {
                let removed = hub.other.store().phone_remove(&hub.person, phone);
                assert!(removed.await.unwrap());
            }
            Self::KeptFromScout => hub.keep_from_scout(),
            Self::KeptFromTheirs => {
                hub.owns_scout();
                hub.keep_from_scout();
            }
            Self::Demoted => {
                let scout = hub.phones.state.registry.get("scout").unwrap();
                write_config(&scout, "[oversight]\nenabled = false\n");
            }
        }
    }
}

/// Where a message ends up once it no longer waits.
async fn settled(mut at: tokio::sync::watch::Receiver<Said>) -> Said {
    let settled = at.wait_for(|at| *at != Said::Waiting);
    let settled = tokio::time::timeout(Duration::from_secs(60), settled).await;
    settled.expect("in time").unwrap().clone()
}

/// A message waiting on a busy agent is said only if its phone still
/// reaches that agent once its turn comes.
#[tokio::test(flavor = "multi_thread")]
async fn a_waiting_message_is_refused_once_its_phone_doesnt_reach_the_agent() {
    for (oversight, may_run, meanwhile, why) in Meanwhile::each() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let hub = hub_overseen(pool, dir.path(), oversight).await;
            let phone = hub.paired(may_run).await;
            let scout = hub.phones.state.registry.get("scout").unwrap();
            let dm = scout
                .sessions
                .get_or_create(DESK_CHANNEL, &hub.person, "scout")
                .unwrap();
            let held = hold_session(&scout, &dm.id).await;
            let at = hub.sends_scout(phone);
            // By now it waits on the turn that has the DM.
            tokio::time::sleep(Duration::from_millis(500)).await;
            meanwhile.happens(&hub, phone).await;
            drop(held);
            assert_eq!(settled(at).await, Said::Refused(why), "{meanwhile:?}");
            assert!(hub.dm().is_empty(), "{meanwhile:?}");
        })
        .await;
    }
}

/// A message of a phone's is offered to the turn running in Scout's DM, what
/// its phone reaches changes, and the turn goes on, or is stopped when it
/// `stops`: the message is neither shown to the model, kept, nor in the
/// boss's picture, and its phone is told why. With nothing changed it is
/// kept once, in a boss's picture once, and shown to the model of a turn
/// that goes on.
async fn offered_to_a_running_turn(stops: bool) {
    let boss = "[oversight]\nenabled = true\n";
    let may_join = Meanwhile::each().into_iter().filter(|(_, runs, ..)| *runs);
    let refused = may_join
        .chain([(boss, true, Meanwhile::KeptFromScout, Unreached::Unseen)])
        .map(|(oversight, _, meanwhile, why)| (oversight, Some(meanwhile), Said::Refused(why)));
    let unchanged = ["", boss].map(|oversight| (oversight, None, Said::Kept));
    let wrong = parking_lot::Mutex::new(Vec::new());
    let wrong = &wrong;
    for (oversight, meanwhile, ends) in refused.chain(unchanged) {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let hub = hub_overseen(pool, dir.path(), oversight).await;
            let phone = hub.paired(true).await;
            let scout = hub.phones.state.registry.get("scout").unwrap();
            let crew = crate::desk_crew::for_state(&hub.phones.state).unwrap();
            let sessions = &scout.sessions;
            let dm = sessions.get_or_create(DESK_CHANNEL, &hub.person, "scout");
            let dm = dm.unwrap().id;
            let mut held = ModelHeld::answering(&hub._llm, "Look at the build.").await;
            let turn = {
                let (crew, scout, person) = (crew.clone(), scout.clone(), hub.person.clone());
                let you = Some(workforce_desk::Speaker::you());
                tokio::spawn(async move {
                    crew.run_dm_turn(&scout, &person, "Look at the build.", 0, None, you)
                        .await
                        .is_ok()
                })
            };
            held.begun().await;
            let at = hub.sends_scout(phone);
            let offered = async || (!scout.live_turns.follow_ups(&dm).is_empty()).then_some(());
            eventually("the message offered", offered).await;
            if let Some(meanwhile) = meanwhile {
                meanwhile.happens(&hub, phone).await;
            }
            if stops {
                scout.live_turns.apply(&dm, Control::Cancel).await;
            }
            held.go_on();
            let answered = turn.await.unwrap();
            let said = settled(at).await;
            let shown = hub.asked_to_answer("Go on.").await > 0;
            let kept = hub.dm().iter().filter(|m| m.1 == "Go on.").count();
            let pictured = crew.desk().picture_recent_for("scout", 20);
            let pictured = pictured.iter().filter(|row| row.text.contains("Go on."));
            let came_to = (said, shown, kept, pictured.count(), answered);
            let lets = meanwhile.is_none();
            let once = usize::from(lets);
            let in_picture = usize::from(lets && oversight == boss);
            if came_to != (ends, lets && !stops, once, in_picture, !stops) {
                wrong.lock().push((oversight, meanwhile, came_to));
            }
        })
        .await;
    }
    let wrong = wrong.lock();
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// One offered to a running turn is looked at as the turn's run takes it in.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_offered_to_a_running_turn_is_looked_at_as_it_is_taken_in() {
    offered_to_a_running_turn(false).await;
}

/// So it is before what a stopped turn leaves is kept.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_offered_to_a_turn_that_is_stopped_is_looked_at_before_it_is_kept() {
    offered_to_a_running_turn(true).await;
}

/// So it is once its turn has the DM.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_is_refused_once_its_phone_doesnt_reach_the_agent_at_its_turn() {
    // Every case is tried, and those that came out otherwise are listed.
    let wrong = parking_lot::Mutex::new(Vec::new());
    let wrong = &wrong;
    for (oversight, may_run, meanwhile, why) in Meanwhile::each() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let stopped = CancellationToken::new();
            stopped.cancel();
            let hub = hub_until(pool, dir.path(), oversight, stopped).await;
            let phone = hub.paired(may_run).await;
            let crew = crate::desk_crew::for_state(&hub.phones.state).unwrap();
            let begins = TurnsHeld::of(&crew).await;
            let at = hub.sends_scout(phone);
            begins.one_waits().await;
            assert_eq!(*at.borrow(), Said::Waiting);
            meanwhile.happens(&hub, phone).await;
            begins.go_on();
            let (said, kept) = (settled(at).await, hub.dm().len());
            if (&said, kept) != (&Said::Refused(why), 0) {
                wrong.lock().push((oversight, meanwhile, said, kept));
            }
        })
        .await;
    }
    let wrong = wrong.lock();
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// So it is just before the message is kept: nothing of the message
/// is kept, shown or answered, nor that it was spoken.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_is_refused_once_its_phone_doesnt_reach_the_agent_just_before_it_is_kept() {
    let wrong = parking_lot::Mutex::new(Vec::new());
    let wrong = &wrong;
    for (oversight, may_run, meanwhile, why) in Meanwhile::each() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let hub = hub_compacting(pool, dir.path(), oversight).await;
            let phone = hub.paired(may_run).await;
            let dm = hub.filled_dm();
            let scout = hub.phones.state.registry.get("scout").unwrap();
            let before = hub.dm();
            let mut shown = hub.phones.state.broadcast_tx.subscribe();
            let mut compacting = Compacting::held(&hub._llm).await;
            let at = hub.says_to_scout(phone, true);
            compacting.begun().await;
            assert_eq!(*at.borrow(), Said::Waiting);
            meanwhile.happens(&hub, phone).await;
            compacting.go_on();
            let said = settled(at).await;
            let frames: Vec<String> = std::iter::from_fn(|| shown.try_recv().ok())
                .filter(|frame| frame.session_id == dm)
                .map(|frame| frame.msg_type)
                .collect();
            let answered = hub.asked_to_answer("Go on.").await;
            let kept = hub.dm() != before;
            let heard = scout.sessions.get(&dm).unwrap().unwrap().is_voice_turn();
            if (&said, kept, answered, heard) != (&Said::Refused(why), false, 0, false)
                || !frames.is_empty()
            {
                let came_to = (said, kept, answered, heard, frames);
                wrong.lock().push((oversight, meanwhile, came_to));
            }
        })
        .await;
    }
    let wrong = wrong.lock();
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// A follow-up the person types while a message from their phone is looked
/// at is kept once and answered, whether that message is or not, while the
/// person may talk with the agent. When they may not, it is neither, and
/// they are told so.
#[tokio::test(flavor = "multi_thread")]
async fn a_follow_up_typed_before_a_phones_message_is_kept_is_answered_or_refused_itself() {
    use workforce_core::origin::{App, MessageOrigin, Mode};
    let changes = Meanwhile::each().map(|(oversight, may_run, meanwhile, why)| {
        (oversight, may_run, Some(meanwhile), Said::Refused(why))
    });
    let unchanged = ("", true, None, Said::Kept);
    for (oversight, may_run, meanwhile, said) in changes.into_iter().chain([unchanged]) {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let hub = hub_compacting(pool, dir.path(), oversight).await;
            let phone = hub.paired(may_run).await;
            let scout = hub.phones.state.registry.get("scout").unwrap();
            let dm = hub.filled_dm();
            let mut shown = hub.phones.state.broadcast_tx.subscribe();
            let mut compacting = Compacting::held(&hub._llm).await;
            let at = hub.sends_scout(phone);
            compacting.begun().await;
            let id = Uuid::new_v4().to_string();
            let typed = || workforce_nats::chat::TurnControl::FollowUp {
                text: "And the docs.".into(),
                user: hub.person.clone(),
                place: None,
                queue: false,
                id: Some(id.clone()),
                origin: Some(MessageOrigin::new(App::Desk, Mode::Text)),
            };
            // Sent twice, as a client that heard nothing back does.
            for _ in 0..2 {
                let taken = scout.live_turns.apply(&dm, typed().into()).await;
                assert_eq!(taken, Applied::Injected);
            }
            if let Some(meanwhile) = meanwhile {
                meanwhile.happens(&hub, phone).await;
            }
            compacting.go_on();
            let kept = said == Said::Kept;
            assert_eq!(settled(at).await, said, "{meanwhile:?}");

            let count = |text: &str| hub.dm().iter().filter(|m| m.1 == text).count();
            let mut errors = || -> Vec<(String, Option<String>)> {
                std::iter::from_fn(|| shown.try_recv().ok())
                    .filter(|frame| frame.session_id == dm && frame.msg_type == "error")
                    .map(|frame| (frame.content, frame.id))
                    .collect()
            };
            if let Some(Meanwhile::KeptFromScout | Meanwhile::KeptFromTheirs) = meanwhile {
                let refused = (KEPT_FROM.to_string(), Some(id.clone()));
                assert_eq!(errors(), [refused], "{meanwhile:?}");
                assert_eq!(count("And the docs."), 0, "{meanwhile:?}");
                assert!(!scout.live_turns.running(&dm), "{meanwhile:?}");
                assert_eq!(hub.asked_to_answer("And the docs.").await, 0);
                return;
            }
            let answered = async || {
                let said = hub.dm();
                let typed = said.iter().position(|m| m.2.as_ref() == Some(&id))?;
                let free = !scout.live_turns.running(&dm);
                let answer = said[typed..].iter().any(|m| m.0 == MessageRole::Assistant);
                (free && answer).then_some(())
            };
            eventually("the follow-up answered", answered).await;
            assert_eq!(count("And the docs."), 1, "{meanwhile:?}");
            assert_eq!(count("Go on."), usize::from(kept), "{meanwhile:?}");
            assert!(errors().is_empty(), "{meanwhile:?}");
            // Each has its own origin, and what answers the phone's has its:
            // never that of what was typed while it ran.
            let said = scout.sessions.get(&dm).unwrap().unwrap().messages;
            let at = |text: &str| said.iter().position(|m| m.content == text);
            let typed = at("And the docs.").unwrap();
            assert_eq!(
                said[typed].origin.map(|from| from.app),
                Some(App::Desk),
                "{meanwhile:?}"
            );
            if let Some(phoned) = at("Go on.") {
                let answer = said[phoned..]
                    .iter()
                    .find(|m| m.role == MessageRole::Assistant)
                    .unwrap();
                for message in [&said[phoned], answer] {
                    let app = message.origin.map(|from| from.app);
                    assert_eq!(app, Some(App::Iphone), "{}", message.content);
                }
            }
        })
        .await;
    }
}

/// One whose phone reaches the agent throughout is kept and answered, though
/// its DM is compacted first.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_is_answered_once_its_dm_is_compacted() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = hub_compacting(pool, dir.path(), "").await;
        let phone = hub.paired(true).await;
        let dm = hub.filled_dm();
        let mut shown = hub.phones.state.broadcast_tx.subscribe();
        let mut compacting = Compacting::held(&hub._llm).await;
        let at = hub.sends_scout(phone);
        compacting.begun().await;
        compacting.go_on();
        assert_eq!(settled(at).await, Said::Kept);
        let typing = async || {
            let mut frames = std::iter::from_fn(|| shown.try_recv().ok());
            frames
                .any(|frame| frame.session_id == dm && frame.msg_type == "typing")
                .then_some(())
        };
        eventually("the agent shown typing", typing).await;
        let answer = async || {
            let last = hub.dm().pop()?;
            (last.0 == MessageRole::Assistant && last.1 == "Shipped.").then_some(())
        };
        eventually("the answer", answer).await;
        assert_eq!(hub.asked_to_answer("Go on.").await, 1);
    })
    .await;
}

/// What Scout is for, as its scope says.
const TOPIC: &str = "Questions about the release train";

/// A boss that runs as one conversation is given a phone's new message only
/// while that phone reaches it, once the message is found to be what the
/// boss is for: else it is refused as on arrival, nothing of it kept or
/// shown, and the boss isn't told of it.
#[tokio::test(flavor = "multi_thread")]
async fn a_conversing_boss_is_given_no_message_whose_phone_doesnt_reach_it() {
    // A read that fails is answered alike whatever it was: the log says which.
    // From info up, as other tests' process-wide logs are: the first set stays.
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .with_test_writer()
        .try_init();
    let refused = Unreached::Refused;
    let wrong = parking_lot::Mutex::new(Vec::new());
    let wrong = &wrong;
    for (may_run, meanwhile, why) in [
        (false, Meanwhile::Removed, refused(PhoneRefused::Removed)),
        (false, Meanwhile::KeptFromScout, Unreached::Unseen),
        (
            true,
            Meanwhile::KeptFromTheirs,
            Unreached::Denied(KEPT_FROM.into()),
        ),
        (false, Meanwhile::Demoted, refused(PhoneRefused::BossesOnly)),
    ] {
        with_test_pool(build_pool, |pool| async move {
            eprintln!("case {meanwhile:?}");
            let dir = tempfile::tempdir().unwrap();
            let hub = hub_conversing(pool, dir.path()).await;
            let (conversation, store) = hub.conversation().await;
            let phone = hub.paired(may_run).await;
            let app = hub.phones.router(&hub.phones.connect(phone).await.unwrap());
            hub.scoped(TOPIC);
            // A reload that comes only now leaves the check standing.
            let scout = hub.phones.state.registry.get("scout").unwrap();
            scout.reload_config().await.unwrap();
            let mut shown = hub.phones.state.broadcast_tx.subscribe();
            let mut held = ModelHeld::on(&hub._llm, TOPIC).await;
            let id = Uuid::new_v4();
            let says = ask(&app, "POST", SAY, json!({ "id": id, "text": "Go on." }));
            tokio::pin!(says);
            // The send goes on by itself while the change is made.
            tokio::select! {
                biased;
                said = &mut says => {
                    panic!("{meanwhile:?}: answered before its model was asked: {said:?}")
                }
                asked = held.asked() => assert!(
                    asked,
                    "{meanwhile:?}: its model wasn't asked in time, and the send has no answer"
                ),
            }
            meanwhile.happens(&hub, phone).await;
            held.go_on();
            let said = says.await;

            let refusal = why.into_response();
            let status = refusal.status();
            let body = to_bytes(refusal.into_body(), usize::MAX).await.unwrap();
            let refusal: (StatusCode, Value) = (status, serde_json::from_slice(&body).unwrap());
            let kept = hub.dm();
            let mark = theirs_mark(Some(phone), &id.to_string());
            let told = store.noticed(conversation, &format!("dm:{mark}")).await;
            let told = told.unwrap().is_some();
            let dm = conversation.to_string();
            let frames: Vec<String> = std::iter::from_fn(|| shown.try_recv().ok())
                .filter(|frame| frame.session_id == dm)
                .map(|frame| frame.msg_type)
                .collect();
            if said != refusal || !kept.is_empty() || told || !frames.is_empty() {
                wrong.lock().push((meanwhile, said, kept, told, frames));
            }
        })
        .await;
    }
    let wrong = wrong.lock();
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// One whose phone reaches the boss throughout is kept once, sent again or
/// not. A boss takes the messages of a phone that may not run things too.
#[tokio::test(flavor = "multi_thread")]
async fn a_conversing_boss_keeps_a_message_once_while_its_phone_reaches_it() {
    for meanwhile in [None, Some(Meanwhile::SwitchedOff)] {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let hub = hub_conversing(pool, dir.path()).await;
            let (conversation, store) = hub.conversation().await;
            let phone = hub.paired(true).await;
            let app = hub.phones.router(&hub.phones.connect(phone).await.unwrap());
            hub.scoped(TOPIC);
            let mut held = ModelHeld::on(&hub._llm, TOPIC).await;
            let id = Uuid::new_v4();
            let body = json!({ "id": id, "text": "Go on." });
            let says = ask(&app, "POST", SAY, body.clone());
            let changes = async {
                held.begun().await;
                if let Some(meanwhile) = meanwhile {
                    meanwhile.happens(&hub, phone).await;
                }
                held.go_on();
            };
            let (said, ()) = tokio::join!(says, changes);
            let kept = (StatusCode::OK, json!({ "kept": true }));
            assert_eq!(said, kept, "{meanwhile:?}");
            assert_eq!(ask(&app, "POST", SAY, body).await, kept, "{meanwhile:?}");

            let mark = theirs_mark(Some(phone), &id.to_string());
            let told = store.noticed(conversation, &format!("dm:{mark}")).await;
            assert!(told.unwrap().is_some(), "{meanwhile:?}");
            let theirs = (MessageRole::User, "Go on.".to_string(), Some(mark));
            assert_eq!(hub.dm(), [theirs], "{meanwhile:?}");
        })
        .await;
    }
}

/// A message sent twice, kept from one of them, is answered as kept on the
/// other too, whatever its phone reaches by then.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_a_conversing_boss_was_given_is_answered_as_kept() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = hub_conversing(pool, dir.path()).await;
        hub.conversation().await;
        let phone = hub.paired(false).await;
        let app = hub.phones.router(&hub.phones.connect(phone).await.unwrap());
        hub.scoped(TOPIC);
        let mut held = ModelHeld::on(&hub._llm, TOPIC).await;
        let id = Uuid::new_v4();
        let body = json!({ "id": id, "text": "Go on." });
        let kept = (StatusCode::OK, json!({ "kept": true }));
        let says = ask(&app, "POST", SAY, body.clone());
        let again = async {
            held.begun().await;
            // Unchecked, as the model is held.
            hub.unscoped();
            let again = ask(&app, "POST", SAY, body.clone()).await;
            Meanwhile::KeptFromScout.happens(&hub, phone).await;
            held.go_on();
            again
        };
        let (first, again) = tokio::join!(says, again);
        assert_eq!((first, again), (kept.clone(), kept));
        let mark = theirs_mark(Some(phone), &id.to_string());
        let theirs = (MessageRole::User, "Go on.".to_string(), Some(mark));
        assert_eq!(hub.dm(), [theirs]);
    })
    .await;
}

/// The voice whose token a phone would keep once removed is refused; the
/// one spoken to through the hub isn't.
#[tokio::test(flavor = "multi_thread")]
async fn a_phone_is_given_no_voice_token_of_its_own() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = hub(pool, dir.path()).await;
        let phone = hub.paired(true).await;
        let app = hub.phones.router(&hub.phones.connect(phone).await.unwrap());
        let asks = async |engine: &str| {
            let body = json!({ "engine": engine });
            let (_, said) = ask(&app, "POST", "/api/desk/voice/session", body).await;
            said["code"].as_str().map(str::to_string)
        };
        assert_eq!(
            asks("gemini-live").await.as_deref(),
            Some("phone_not_allowed")
        );
        assert_eq!(asks("gpt-live").await, None, "let in");
    })
    .await;
}

/// The one end of a link the hub serves a phone's routes on.
struct Link(Option<DuplexStream>);

impl axum::serve::Listener for Link {
    type Io = DuplexStream;
    type Addr = ();

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        match self.0.take() {
            Some(io) => (io, ()),
            None => std::future::pending().await,
        }
    }

    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        Ok(())
    }
}

impl Hub {
    async fn linked(&self, id: Uuid) -> WebSocketStream<DuplexStream> {
        self.opened(id, "/ws/desk").await
    }

    /// The socket phone `id` opens at `path`.
    async fn opened(&self, id: Uuid, path: &str) -> WebSocketStream<DuplexStream> {
        let app = self.phones.router(&self.phones.connect(id).await.unwrap());
        let (ours, theirs) = tokio::io::duplex(64 * 1024);
        tokio::spawn(async move { axum::serve(Link(Some(ours)), app).await });
        tokio_tungstenite::client_async(format!("ws://phone{path}"), theirs)
            .await
            .unwrap()
            .0
    }
}

/// What the hub says next, None once it ends.
async fn heard(ws: &mut WebSocketStream<DuplexStream>) -> Option<Value> {
    let next = tokio::time::timeout(Duration::from_secs(10), ws.next()).await;
    match next.expect("a frame in time") {
        Some(Ok(Ws::Text(t))) => Some(serde_json::from_str(&t).unwrap()),
        Some(Ok(Ws::Close(_)) | Err(_)) | None => None,
        Some(Ok(other)) => panic!("{other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_suspended_persons_phone_is_refused_and_its_open_link_ends() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = hub(pool, dir.path()).await;
        let id = hub.paired(true).await;
        let app = hub.phones.router(&hub.phones.connect(id).await.unwrap());
        let mut link = hub.linked(id).await;
        assert_eq!(heard(&mut link).await.unwrap()["type"], "hello");

        let people = hub.phones.state.identity_store.as_ref().unwrap();
        let mut person = people
            .get_by_id(hub.person.parse().unwrap())
            .unwrap()
            .unwrap();
        person.status = IdentityStatus::Suspended;
        people.update(&person).unwrap();

        let (status, said) = ask(&app, "GET", "/api/desk/sessions", Value::Null).await;
        assert_eq!(
            (status, &said["code"]),
            (StatusCode::FORBIDDEN, &json!("phone_not_allowed"))
        );
        assert_eq!(
            hub.phones.connect(id).await.err(),
            Some(PhoneRefused::NotAllowed)
        );
        assert_eq!(heard(&mut link).await, None);
    })
    .await;
}

/// A look at who its person is that fails is no answer: the phone is asked
/// to try again, and what it has open goes on.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_look_at_its_person_ends_nothing_of_a_phones() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = hub(pool, dir.path()).await;
        let id = hub.paired(true).await;
        let app = hub.phones.router(&hub.phones.connect(id).await.unwrap());
        let mut link = hub.linked(id).await;
        assert_eq!(heard(&mut link).await.unwrap()["type"], "hello");
        let ping = || Ws::text(r#"{"type":"ping"}"#);

        // The phone's own look, every 2 seconds, may meet the failure first.
        let mut refused = None;
        for _ in 0..5 {
            hub.unknown.store(1, Ordering::SeqCst);
            let (status, said) = ask(&app, "GET", "/api/desk/sessions", Value::Null).await;
            if status != StatusCode::OK {
                refused = Some((status, said["code"].clone()));
                break;
            }
        }
        assert_eq!(
            refused,
            Some((StatusCode::SERVICE_UNAVAILABLE, json!("phone_unavailable")))
        );
        let (status, _) = ask(&app, "GET", "/api/desk/sessions", Value::Null).await;
        assert_eq!(status, StatusCode::OK);

        hub.unknown.store(1, Ordering::SeqCst);
        for _ in 0..100 {
            if hub.unknown.load(Ordering::SeqCst) == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(hub.unknown.load(Ordering::SeqCst), 0, "its looks met it");
        link.send(ping()).await.unwrap();
        assert_eq!(heard(&mut link).await.unwrap()["type"], "pong");
        let mut link = hub.linked(id).await;
        assert_eq!(heard(&mut link).await.unwrap()["type"], "hello");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_phones_hub_link_is_served_in_memory_says_what_changed_and_ends_with_it() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = hub(pool, dir.path()).await;
        let id = hub.paired(false).await;
        let mut ws = hub.linked(id).await;
        let mut said = async || heard(&mut ws).await;
        assert_eq!(said().await.unwrap()["type"], "hello");
        let anothers = BroadcastMessage::desk_signal(DeskSignal::Notices, Some("someone-else"));
        hub.phones.state.broadcast_tx.send(anothers).unwrap();
        for signal in [DeskSignal::Usage, DeskSignal::Read, DeskSignal::Notices] {
            let moved = match signal {
                DeskSignal::Read => {
                    BroadcastMessage::desk_changed_in(signal, &hub.person, "scout", "desk")
                }
                _ => BroadcastMessage::desk_signal(signal, Some(&hub.person)),
            };
            hub.phones.state.broadcast_tx.send(moved).unwrap();
        }
        assert_eq!(
            said().await.unwrap()["type"],
            "read_changed",
            "nothing of its plans' usage, which a phone may not read, nor of another's notices"
        );
        assert_eq!(
            said().await,
            Some(json!({ "type": "threads_changed", "agent_id": "scout", "channel": "desk" })),
            "and with its DM read, the answers its threads count"
        );
        assert_eq!(
            said().await,
            Some(json!({ "type": "notices_changed" })),
            "its person's Needs you may have moved"
        );
        assert_eq!(
            said().await,
            Some(json!({ "type": "threads_changed" })),
            "and with it a thread's mark"
        );
        let themed = BroadcastMessage::desk_signal(DeskSignal::Appearance, Some(&hub.person));
        hub.phones.state.broadcast_tx.send(themed).unwrap();
        assert_eq!(said().await, Some(json!({ "type": "appearance_changed" })));
        let removed = hub.other.store().phone_remove(&hub.person, id);
        assert!(removed.await.unwrap());
        assert_eq!(said().await, None, "removed elsewhere, its link ends");
        assert!(
            ws.send(Ws::text(r#"{"type":"ping"}"#)).await.is_err() || ws.next().await.is_none()
        );
    })
    .await;
}

/// A phone hears on its link, through whichever copy of the hub it was
/// switched or its person's access to an agent changes, that the agents that
/// take its messages are others now.
#[tokio::test(flavor = "multi_thread")]
async fn a_phones_hub_link_says_when_what_it_may_do_changes() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = hub(pool, dir.path()).await;
        let id = hub.paired(false).await;
        let app = hub.phones.router(&hub.phones.connect(id).await.unwrap());
        let mut link = hub.linked(id).await;
        assert_eq!(heard(&mut link).await.unwrap()["type"], "hello");
        for may_run in [true, false] {
            hub.switches(id, may_run).await;
            let changed = json!({ "type": "floor_changed" });
            assert_eq!(heard(&mut link).await, Some(changed));
            assert_eq!(takes(&app).await, [("scout".to_string(), json!(may_run))]);
        }

        hub.switches(id, true).await;
        let next = async |link: &mut _| heard(link).await.unwrap()["type"].take();
        assert_eq!(next(&mut link).await, "floor_changed");
        let gate = &hub.phones.state.access_gate;
        for given_back in [false, true] {
            match given_back {
                true => gate.upsert("scout".into(), AgentAccessConfig::default()),
                false => hub.keep_from_scout(),
            }
            for changed in [true, false] {
                let ping = json!({ "type": "ping" }).to_string();
                link.send(Ws::Text(ping.into())).await.unwrap();
                if changed {
                    assert_eq!(next(&mut link).await, "floor_changed");
                }
                assert_eq!(next(&mut link).await, "pong");
            }
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_phone_reads_the_theme_its_persons_desk_handed_over_and_sets_none() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = hub(pool, dir.path()).await;
        let id = hub.paired(true).await;
        let phone = hub.phones.connect(id).await.unwrap();
        let app = hub.phones.router(&phone);
        let path = "/api/desk/appearance";
        let read = async || ask(&app, "GET", path, Value::Null).await;
        assert_eq!(
            read().await,
            (StatusCode::OK, json!({ "appearance": null })),
            "its app's own until Desk hands one over"
        );

        let night = json!({ "background": "#111210", "signal": "#C6F24E", "overrides": {} });
        let day = json!({
            "background": "#F7F7F2",
            "signal": "#3F7A12",
            "text": "#161714",
            "overrides": { "shadow": "#00000059" },
        });
        let system = json!({ "chosen": null, "night": night, "day": day });
        let chosen = json!({ "chosen": day, "night": night, "day": day });
        let mut named = chosen.clone();
        named["chosen"]["name"] = json!("Moss, for Acme");
        named["chosen"]["fonts"] = json!({ "ui": "Inter" });

        let mut pushed = crate::session_push::subscribe_for_tests();
        let theirs = hub.phones.desk_routes(Arc::new(Person(hub.person.clone())));
        for (handed, kept) in [(&system, &system), (&named, &chosen)] {
            let (status, said) = ask(&theirs, "PUT", path, handed.clone()).await;
            assert_eq!(status, StatusCode::NO_CONTENT, "{said}");
            assert_eq!(
                read().await,
                (StatusCode::OK, json!({ "appearance": kept })),
                "its colours and nothing else"
            );
        }
        let (status, _) = ask(&theirs, "PUT", path, chosen.clone()).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let mut signals = 0;
        while let Ok(frame) = pushed.try_recv() {
            signals += usize::from(frame.msg_type == "appearance_changed");
        }
        assert_eq!(signals, 2, "one a change, none for the same again");

        let mut bad = system.clone();
        bad["night"]["background"] = json!("url(//x.example)");
        let (status, _) = ask(&theirs, "PUT", path, bad).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let unsaid = json!({ "night": night, "day": day });
        let (status, _) = ask(&theirs, "PUT", path, unsaid).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        let its_own = crate::desk_appearance::router(hub.phones.desk.clone(), Arc::new(phone));
        let signed_in = hub.phones.desk_routes(Arc::new(Anyone));
        for app in [&app, &its_own, &signed_in] {
            let (status, _) = ask(app, "PUT", path, system.clone()).await;
            assert_eq!(status, StatusCode::FORBIDDEN);
        }
        assert_eq!(
            read().await,
            (StatusCode::OK, json!({ "appearance": chosen }))
        );
    })
    .await;
}

/// Whoever changes how an agent sounds, and however a voice key changes, the
/// person's phones are told to read it again.
#[tokio::test(flavor = "multi_thread")]
async fn a_phone_is_told_when_voices_or_their_keys_change() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = hub(pool, dir.path()).await;
        let id = hub.paired(false).await;
        let app = hub.phones.router(&hub.phones.connect(id).await.unwrap());
        let mut pushed = crate::session_push::subscribe_for_tests();
        let vault = hub.phones.state.vault.clone().unwrap();
        let stop = CancellationToken::new();
        let telling = tokio::spawn(crate::desk_voices::tell(
            hub.phones.desk.events(),
            crate::desk_driver::VaultKeys::new(Some(Arc::clone(&vault))),
            stop.clone(),
        ));
        // Each change is told once, and nothing told before it counts for it.
        let mut told = async || {
            let next = async { while pushed.recv().await.unwrap().msg_type != "voices_changed" {} };
            tokio::time::timeout(Duration::from_secs(10), next)
                .await
                .expect("told in time");
            while pushed.try_recv().is_ok() {}
        };

        let desks = hub.phones.desk_routes(Arc::new(Person(hub.person.clone())));
        let voice = json!({ "provider": "fish_audio", "model": "s2.1-pro", "voice": "abc" });
        for (key, value) in [("default", voice), ("moved", json!(true))] {
            let path = format!("/api/desk/state/voice.{key}");
            let (status, said) = ask(&desks, "PUT", &path, json!({ "value": value })).await;
            assert_eq!(status, StatusCode::OK, "{said}");
            told().await;
        }

        let chosen = json!({ "place": "computer", "agent": "scout", "voice": null, "speed": 0.8 });
        let (status, said) = ask(&app, "PUT", "/api/desk/voices/agent", chosen).await;
        assert_eq!(status, StatusCode::OK, "{said}");
        told().await;

        let fish = async || {
            let (_, shown) = ask(&app, "GET", "/api/desk/voices", Value::Null).await;
            shown["providers"][0].clone()
        };
        let has_key = async || fish().await["hasKey"].clone();
        let models = fish().await["models"].as_array().unwrap().clone();
        let own_speed_only: Vec<&Value> = models
            .iter()
            .filter(|m| m["ownSpeedOnly"] == true)
            .map(|m| &m["id"])
            .collect();
        assert_eq!(
            own_speed_only,
            [workforce_agent::llm::speech::fish::FREE_MODEL]
        );
        assert_eq!(has_key().await, false);
        vault.set("speech/fish_audio/api_key", "one").unwrap();
        told().await;
        assert_eq!(has_key().await, true);
        vault.set("speech/fish_audio/api_key", "two").unwrap();
        told().await;
        vault.delete("speech/fish_audio/api_key").unwrap();
        told().await;
        assert_eq!(has_key().await, false);

        let say = json!({ "place": "computer", "agent": "scout", "text": "Hi." });
        let (status, said) = ask(&app, "POST", "/api/desk/voices/say", say).await;
        assert_eq!(
            (status, &said["code"]),
            (StatusCode::CONFLICT, &json!("no_key"))
        );

        let hears = async || {
            let (_, shown) = ask(&app, "GET", "/api/desk/voices", Value::Null).await;
            shown["hears"].clone()
        };
        let account = json!({ "provider": "openai", "api_key": "the-same" }).to_string();
        vault.set("llm/accounts/openai", &account).unwrap();
        told().await;
        assert_eq!(hears().await, false, "agents think with it");
        vault.set("speech/openai/api_key", "the-same").unwrap();
        told().await;
        assert_eq!(hears().await, true);
        stop.cancel();
        telling.await.unwrap();
    })
    .await;
}

/// A phone that can't be read for a moment is still answered in its agent's
/// voice, in the time it waits for it; nothing else is done for it.
#[tokio::test(flavor = "multi_thread")]
async fn only_a_sentence_is_spoken_while_what_a_phone_may_do_is_read_too_slowly() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = hub(pool.clone(), dir.path()).await;
        let desk = &hub.phones.desk;
        let voice = json!({ "provider": "fish_audio", "model": "s2.1-pro", "voice": "abc" });
        desk.put_state("voice.default", voice).await.unwrap();
        desk.put_state("voice.moved", json!(true)).await.unwrap();
        let id = hub.paired(true).await;
        let app = hub.phones.router(&hub.phones.connect(id).await.unwrap());

        let mut client = pool.get().await.unwrap();
        let held = client.transaction().await.unwrap();
        held.batch_execute("LOCK TABLE desk_phone_switches IN ACCESS EXCLUSIVE MODE")
            .await
            .unwrap();
        let say = json!({ "place": "computer", "agent": "scout", "text": "Hi." });
        // As long as the phone waits in silence.
        let said = ask(&app, "POST", "/api/desk/voices/say", say);
        let said = tokio::time::timeout(Duration::from_secs(5), said).await;
        let (status, said) = said.expect("answered in time");
        // As far as its provider's key, which this hub has none of.
        assert_eq!(
            (status, &said["code"]),
            (StatusCode::CONFLICT, &json!("no_key")),
        );

        let chosen = json!({ "place": "computer", "agent": "scout", "voice": null, "speed": 0.8 });
        let new = json!({ "engine": "claude", "name": "s", "cwd": dir.path() });
        for (method, path, body) in [
            ("PUT", "/api/desk/voices/agent", chosen),
            ("POST", "/api/desk/sessions", new),
        ] {
            let (status, said) = ask(&app, method, path, body).await;
            assert_eq!(
                (status, &said["code"]),
                (StatusCode::SERVICE_UNAVAILABLE, &json!("phone_unavailable")),
                "{path}"
            );
        }
        held.rollback().await.unwrap();
    })
    .await;
}

const VOICE_KEY: &str = "/api/desk/voices/key";

/// The key a phone is given to speak with is the one kept for voices, once
/// for each that is new to it, and each time in the hub's audit.
#[tokio::test(flavor = "multi_thread")]
async fn a_phone_is_given_the_voice_key_when_it_is_new_to_it() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = hub(pool, dir.path()).await;
        let id = hub.paired(false).await;
        let app = hub.phones.router(&hub.phones.connect(id).await.unwrap());
        let vault = hub.phones.state.vault.clone().unwrap();
        let asks = async |has: Value| ask(&app, "POST", VOICE_KEY, json!({ "has": has })).await;
        let hash = |key: &str| {
            use sha2::{Digest, Sha256};
            json!(hex::encode(Sha256::digest(key)))
        };
        let given = |key: &str| json!({ "state": "key", "provider": "fish_audio", "key": key });
        let told = |state: &str| (StatusCode::OK, json!({ "state": state }));

        // What agents think with isn't it, nor is another provider's.
        let account = json!({ "provider": "fish_audio", "api_key": "thinks" }).to_string();
        vault.set("llm/accounts/fish_audio", &account).unwrap();
        vault.set("speech/openai/api_key", "another").unwrap();
        assert_eq!(asks(Value::Null).await, told("none"));

        let path = "speech/fish_audio/api_key";
        vault.set(path, " first ").unwrap();
        assert_eq!(asks(Value::Null).await, (StatusCode::OK, given("first")));
        assert_eq!(asks(hash("first")).await, told("same"));
        vault.set(path, "second").unwrap();
        assert_eq!(asks(hash("first")).await, (StatusCode::OK, given("second")));
        vault.delete(path).unwrap();
        assert_eq!(asks(hash("second")).await, told("none"));

        let telemetry = hub.phones.state.telemetry_store.clone().unwrap();
        let rows = telemetry.search_audit("desk.phone_voice_key", 10).unwrap();
        assert_eq!(rows.len(), 2, "one for each handed over");
        for row in rows {
            let row = serde_json::to_string(&row).unwrap();
            assert!(row.contains(&id.to_string()));
            assert!(!row.contains("first") && !row.contains("second"));
        }
    })
    .await;
}

/// The voice key goes to a phone that is let in at that moment, of the one
/// person who runs the hub, and to nobody else.
#[tokio::test(flavor = "multi_thread")]
async fn the_voice_key_is_given_to_nobody_but_the_phone_of_the_one_who_runs_the_hub() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = hub(pool.clone(), dir.path()).await;
        let id = hub.paired(true).await;
        let app = hub.phones.router(&hub.phones.connect(id).await.unwrap());
        let vault = hub.phones.state.vault.clone().unwrap();
        vault.set("speech/fish_audio/api_key", "the-key").unwrap();
        let refused = async |app: &Router, status: StatusCode, code: &str| {
            let (answered, said) = ask(app, "POST", VOICE_KEY, json!({})).await;
            assert_eq!((answered, said["code"].as_str()), (status, Some(code)));
            assert!(!said.to_string().contains("the-key"));
        };

        // Desk's own page has no such route.
        let desks = hub.phones.desk_routes(Arc::new(Person(hub.person.clone())));
        let (status, _) = ask(&desks, "POST", VOICE_KEY, json!({})).await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // No earlier reading of the phone counts for this.
        let mut client = pool.get().await.unwrap();
        let held = client.transaction().await.unwrap();
        held.batch_execute("LOCK TABLE desk_phone_switches IN ACCESS EXCLUSIVE MODE")
            .await
            .unwrap();
        let unread = StatusCode::SERVICE_UNAVAILABLE;
        refused(&app, unread, "phone_unavailable").await;
        held.rollback().await.unwrap();

        let another = Identity::new("Alex", IdentityRole::SystemAdmin);
        let people = hub.phones.state.identity_store.clone().unwrap();
        people.create(&another).unwrap();
        refused(&app, StatusCode::FORBIDDEN, "key_not_yours").await;
        people.delete(another.id).unwrap();
        let (status, said) = ask(&app, "POST", VOICE_KEY, json!({})).await;
        assert_eq!((status, &said["key"]), (StatusCode::OK, &json!("the-key")));

        // Who runs the hub can't be read: that isn't said to be another.
        hub.uncounted.store(true, Ordering::SeqCst);
        refused(&app, unread, "key_unread").await;
        hub.uncounted.store(false, Ordering::SeqCst);

        // One that can't be read isn't said to be gone: the phone would
        // forget its own.
        let file = dir.path().join("vault");
        let whole = std::fs::read(&file).unwrap();
        std::fs::write(&file, b"no vault").unwrap();
        refused(&app, unread, "key_unread").await;
        std::fs::write(&file, whole).unwrap();
        let (status, _) = ask(&app, "POST", VOICE_KEY, json!({})).await;
        assert_eq!(status, StatusCode::OK);

        // Nor is it handed over where that can't be put in the audit.
        let audit = rusqlite::Connection::open(dir.path().join("audit.db")).unwrap();
        audit
            .execute_batch("ALTER TABLE audit_log RENAME TO away")
            .unwrap();
        refused(&app, unread, "key_unread").await;
        audit
            .execute_batch("ALTER TABLE away RENAME TO audit_log")
            .unwrap();
        let (status, _) = ask(&app, "POST", VOICE_KEY, json!({})).await;
        assert_eq!(status, StatusCode::OK);

        // It may take no other of the person's keys.
        for (method, path) in [
            ("GET", "/api/me/desk-key-copies"),
            ("POST", "/api/me/desk-key-copies/take"),
        ] {
            let (status, said) = ask(&app, method, path, json!({})).await;
            let refusal = (status, said["code"].as_str());
            let closed = (StatusCode::FORBIDDEN, Some("phone_not_allowed"));
            assert_eq!(refusal, closed, "{path}");
        }

        let store = hub.other.store();
        assert!(store.phone_remove(&hub.person, id).await.unwrap());
        refused(&app, StatusCode::FORBIDDEN, "phone_removed").await;
    })
    .await;
}

/// A minute of sound is far more than any other body of a phone's, which
/// stay small.
#[tokio::test(flavor = "multi_thread")]
async fn a_phone_sends_a_minute_of_sound_to_be_heard_and_nothing_else_as_large() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = hub(pool, dir.path()).await;
        let id = hub.paired(false).await;
        let app = hub.phones.router(&hub.phones.connect(id).await.unwrap());
        let kept = json!({ "more": true, "learning": "pt-BR" });
        let key = "voice.hearing.computer/scout";
        hub.phones.desk.put_state(key, kept).await.unwrap();

        // Agents have an OpenAI key to think with, which hears nobody.
        let account = json!({ "provider": "openai", "api_key": "thinks" }).to_string();
        let vault = hub.phones.state.vault.clone().unwrap();
        vault.set("llm/accounts/openai", &account).unwrap();
        let (_, shown) = ask(&app, "GET", "/api/desk/voices", Value::Null).await;
        assert_eq!(shown["hears"], false);

        let sends = async |path: &str, samples: usize| {
            let size = samples as u32 * 2;
            let mut wav = [b"RIFF".as_slice(), &(36 + size).to_le_bytes(), b"WAVEfmt "].concat();
            wav.extend([16, 0, 0, 0, 1, 0, 1, 0]);
            wav.extend(16_000u32.to_le_bytes());
            wav.extend(32_000u32.to_le_bytes());
            wav.extend([2, 0, 16, 0]);
            wav.extend(b"data");
            wav.extend(size.to_le_bytes());
            wav.resize(wav.len() + samples * 2, 0);
            let request = Request::post(path)
                .header("content-type", "audio/wav")
                .body(Body::from(wav))
                .unwrap();
            let answer = app.clone().oneshot(request).await.unwrap();
            let status = answer.status().as_u16();
            let bytes = to_bytes(answer.into_body(), usize::MAX).await.unwrap();
            let said: Value = serde_json::from_slice(&bytes).unwrap_or_default();
            (status, said["code"].as_str().unwrap_or("").to_string())
        };
        let told = |status: u16, code: &str| (status, code.to_string());
        let minute = 60 * 16_000;
        let hear = "/api/desk/voices/hear?place=computer&agent=scout";
        // The key is looked for once the sound is read.
        assert_eq!(sends(hear, minute).await, told(409, "no_key"));
        assert_eq!(sends(hear, minute + 1).await, told(413, "too_long"));
        assert_eq!(sends(hear, minute * 2).await, told(413, ""));
        assert_eq!(
            sends("/api/desk/voices/say", minute).await,
            told(413, ""),
            "only there"
        );
    })
    .await;
}

/// Over all of its links, for as long as each is sent, and before any of a
/// third is read.
#[tokio::test(flavor = "multi_thread")]
async fn two_sounds_of_a_phones_are_held_at_once_and_no_more() {
    async fn soon<T>(what: impl std::future::Future<Output = T>) -> T {
        let limit = Duration::from_secs(10);
        tokio::time::timeout(limit, what).await.expect("in time")
    }
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let hub = hub(pool, dir.path()).await;
        let id = hub.paired(false).await;
        let app = hub.phones.router(&hub.phones.connect(id).await.unwrap());
        let other = hub.phones.router(&hub.phones.connect(id).await.unwrap());
        let sends = |app: &Router, body: Body| {
            let request = Request::post("/api/desk/voices/hear?place=computer&agent=scout")
                .body(body)
                .unwrap();
            app.clone().oneshot(request)
        };
        let hears = async |body: Body| {
            let answer = soon(sends(&app, body)).await.unwrap();
            let status = answer.status().as_u16();
            let bytes = soon(to_bytes(answer.into_body(), usize::MAX))
                .await
                .unwrap();
            let said: Value = serde_json::from_slice(&bytes).unwrap_or_default();
            (status, said["code"].as_str().unwrap_or("").to_string())
        };
        // Says once that it is read, and never ends.
        let (reads, mut read) = tokio::sync::mpsc::unbounded_channel();
        let endless = || {
            let reads = reads.clone();
            let begun = futures::stream::once(async move {
                let _ = reads.send(());
                Ok::<_, std::io::Error>(Bytes::from_static(b"a sound"))
            });
            Body::from_stream(begun.chain(futures::stream::pending()))
        };

        let first = tokio::spawn(sends(&app, endless()));
        let second = tokio::spawn(sends(&other, endless()));
        for _ in 0..2 {
            soon(read.recv()).await.unwrap();
        }
        let unread = Body::from_stream(futures::stream::poll_fn(
            |_| -> std::task::Poll<Option<std::io::Result<Bytes>>> { panic!("the sound was read") },
        ));
        assert_eq!(hears(unread).await, (429, "busy".to_string()));

        first.abort();
        assert!(soon(first).await.unwrap_err().is_cancelled());
        for _ in 0..2 {
            let refused = hears(Body::from("a sound")).await;
            assert_eq!(refused, (409, "not_learning".to_string()), "room again");
        }
        assert!(!second.is_finished(), "still being sent");
        second.abort();
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_phones_floor_says_beforehand_which_needs_wait_for_face_id() {
    use crate::floor::postgres::PgFloorStore;
    use workforce_agent::tools::view::Undo;
    with_test_pool(build_pool, |pool| async move {
        with_test_pool(PgFloorStore::build_pool, |floor| async move {
            let dir = tempfile::tempdir().unwrap();
            let mut hub = hub(pool, dir.path()).await;
            let id = hub.paired(false).await;
            let installed =
                crate::floor::Installed::open(PgFloorStore::with_pool(floor).await.unwrap());
            Arc::get_mut(&mut hub.phones).unwrap().floor = Some(crate::desk_floor::Sources::new(
                installed,
                Arc::new(|| None),
            ));
            let scout = hub.phones.state.registry.get("scout").unwrap();
            let store: Arc<dyn PendingApprovalStore> =
                Arc::new(SqlitePendingApprovalStore::in_memory().unwrap());
            scout.set_pending_approval_store(Arc::clone(&store));
            let asked = |name: &'static str, undo| {
                scout.tools.register(Arc::new(Books { name, undo }));
                let core = workforce_agent::runner::PendingApprovalCore {
                    request_id: Uuid::new_v4().to_string(),
                    agent_id: "scout".into(),
                    tool_name: name.into(),
                    tool_input: json!({ "workspace": "Acme" }),
                    approver_user_ids: vec![hub.person.clone()],
                    ..crate::approvals::store::asked_on_its_own()
                };
                let until = chrono::Utc::now() + chrono::Duration::hours(1);
                store.insert_core(&core, None, None, until).unwrap();
                store.add_target(&core.request_id, &hub.person, "").unwrap();
                core.request_id
            };
            let undoable = asked(EXPLAIN, Undo::Undoable);
            let payment = asked("books.payment_note", Undo::Payment);
            let granting = |tool: &str| {
                let helper = grant::Ask {
                    skill: "expenses".into(),
                    contract: "c1".into(),
                    build: None,
                    description: "Sums what was spent.".into(),
                    tools: vec![grant::AskedTool {
                        tool: tool.into(),
                        does: "Reads.".into(),
                        reads: true,
                    }],
                    hosts: vec![],
                    reach: "yours alone".into(),
                };
                let reason = helper.reason("Scout");
                let kept = grant::kept(&scout, store.as_ref(), &hub.person, &helper, reason);
                let request = kept.unwrap().request_id;
                store.add_target(&request, &hub.person, "").unwrap();
                request
            };
            let bank = granting("bank.transactions");
            let tools = granting("github.pulls_list");

            let app = hub.phones.router(&hub.phones.connect(id).await.unwrap());
            let day = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
            let path = format!("/api/desk/floor?day={day}");
            let (status, floor) = ask(&app, "GET", &path, Value::Null).await;
            assert_eq!(status, StatusCode::OK, "{floor}");
            let need = |request: &str| {
                let id = json!(format!("routed:{request}"));
                let needs = floor["needs"].as_array().unwrap();
                needs.iter().find(|n| n["id"] == id).unwrap()
            };
            assert_eq!(need(&undoable).get("needsFaceId"), None);
            let decide = async |request: &str, choice: &str| {
                let body = json!({ "at": need(request)["answer"]["at"], "choice": choice });
                ask(&app, "POST", "/api/desk/needs/decide", body).await
            };
            for request in [&payment, &bank, &tools] {
                assert_eq!(need(request)["needsFaceId"], json!(true));
                for choice in ["allow", "allow_for_session"] {
                    let (status, said) = decide(request, choice).await;
                    assert_eq!(
                        (status, &said["code"]),
                        (StatusCode::FORBIDDEN, &json!("phone_needs_face_id"))
                    );
                }
            }
            let ticks = format!("/api/approvals/{bank}/bank");
            let accounts = json!({ "accounts": [{ "connection": "natwest", "account": "1" }] });
            for (method, body) in [("GET", Value::Null), ("POST", accounts)] {
                let (status, said) = ask(&app, method, &ticks, body).await;
                assert_eq!(
                    (status, &said["code"]),
                    (StatusCode::FORBIDDEN, &json!("phone_not_allowed")),
                    "its accounts are ticked in Desk"
                );
            }
            assert!(store.get(&bank).unwrap().unwrap().is_pending());
            let (status, said) = decide(&bank, "deny").await;
            assert_eq!(status, StatusCode::NO_CONTENT, "{said}");
            assert_eq!(store.get(&bank).unwrap().unwrap().status, "denied");
        })
        .await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_phones_floor_shows_all_a_session_asks_and_its_allow_says_so() {
    use crate::floor::postgres::PgFloorStore;
    with_test_pool(build_pool, |pool| async move {
        with_test_pool(PgFloorStore::build_pool, |floor| async move {
            let (dir, own) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
            let mut hub = hub(pool.clone(), dir.path()).await;
            let id = hub.paired(false).await;
            let d = desk_remembering(pool, own.path()).await;
            let (installed, sessions) = (
                crate::floor::Installed::open(PgFloorStore::with_pool(floor).await.unwrap()),
                d.clone(),
            );
            Arc::get_mut(&mut hub.phones).unwrap().floor = Some(crate::desk_floor::Sources::new(
                installed,
                Arc::new(move || Some(sessions.clone())),
            ));
            let s = new_session(&d, own.path(), "acme-web").await;
            let url = hook_url(own.path(), s.id).await;
            let asked = tokio::spawn(async move {
                let input = json!({ "command": "npm test\nrm -rf build" });
                let body = json!({ "hook_event_name": "PermissionRequest", "tool_name": "Bash",
                    "tool_input": input });
                hook(&url, body).await
            });
            let pending = eventually("the request", async || d.view(s.id).unwrap().pending).await;
            let at = json!({ "kind": "session", "sessionId": s.id, "approvalId": pending.id });
            let need: workforce_desk::floor::Need = serde_json::from_value(json!({
                "id": "wait:1", "kind": "approval", "ask": "Run npm test…?",
                "who": { "kind": "session", "id": s.id.to_string(), "name": "acme-web" },
                "since": chrono::Utc::now(), "place": { "kind": "dm" },
                "answer": { "kind": "decide", "at": at },
            }))
            .unwrap();
            assert_eq!(
                serde_json::to_value(&need).unwrap().get("request"),
                None,
                "a browser's floor says nothing of it"
            );
            let shown =
                approvals::foretold(&hub.phones.state.registry, Some(&d), vec![need.clone()]).await;
            let shown = serde_json::to_value(&shown[0]).unwrap();
            let request = &shown["request"];
            assert_eq!(
                (&request["tool"], &request["whole"], &request["fields"]),
                (
                    &json!("Bash"),
                    &json!(true),
                    &json!([{ "name": "command", "value": "npm test\nrm -rf build" }])
                )
            );
            assert_eq!(shown["answer"]["at"], at, "its app adds the revision");
            assert_eq!(shown["needsFaceId"], json!(true));

            let needs = vec![need.clone(); 40];
            let all = approvals::foretold(&hub.phones.state.registry, Some(&d), needs).await;
            let whole = |needs: &[workforce_desk::floor::Need]| -> Vec<bool> {
                let requests = needs.iter().map(|n| n.request.as_ref().unwrap());
                requests.map(|r| r.whole && !r.fields.is_empty()).collect()
            };
            assert_eq!(whole(&all), [true; 40]);
            let room = all[0].request.as_ref().unwrap().size() * 2;
            let mut allowable = all.clone();
            allowable[39].needs_face_id = false;
            let first = whole(&approvals::within(allowable, room));
            assert_eq!((first[0], first[1], first[39]), (true, false, true));
            let capped = approvals::within(all, room);
            assert_eq!(whole(&capped[..4]), [true, true, false, false]);
            let last = &capped[39];
            assert!(!last.needs_face_id);
            assert!(last
                .request
                .as_ref()
                .is_some_and(|r| !r.whole && r.fields.is_empty()));

            // Codex can ask it again with more between its check and its answer.
            let me = crate::desk_floor::FloorCaller {
                id: hub.person.clone(),
                personal: true,
            };
            let mut judged = pending.request.clone().unwrap();
            judged.input["command"] = json!("npm test");
            let session = serde_json::from_value(at.clone()).unwrap();
            let answered = crate::desk_floor::answer(
                &hub.phones.state,
                hub.phones.floor.as_ref().unwrap(),
                &me,
                &session,
                Choice::Allow,
                None,
                Some(&judged),
            )
            .await
            .unwrap();
            assert_eq!(answered, Err(crate::desk_floor::Unanswered::AskedAnew));
            assert!(d.view(s.id).unwrap().pending.is_some(), "still waits");

            let app = hub.phones.router(&hub.phones.connect(id).await.unwrap());
            let decide = async |revision: Value, choice: &str| {
                let mut at = at.clone();
                at["revision"] = revision;
                let body = json!({ "at": at, "choice": choice });
                ask(&app, "POST", "/api/desk/needs/decide", body).await
            };
            for (revision, status, code) in [
                (
                    Value::Null,
                    StatusCode::FORBIDDEN,
                    "phone_request_not_shown",
                ),
                (
                    json!("older"),
                    StatusCode::CONFLICT,
                    "phone_request_changed",
                ),
                (
                    request["revision"].clone(),
                    StatusCode::FORBIDDEN,
                    "phone_needs_face_id",
                ),
            ] {
                let said = decide(revision, "allow").await;
                assert_eq!((said.0, &said.1["code"]), (status, &json!(code)));
            }
            let (status, said) = decide(Value::Null, "deny").await;
            assert_eq!(status, StatusCode::NO_CONTENT, "{said}");
            let answered = asked.await.unwrap();
            assert_eq!(
                answered["hookSpecificOutput"]["decision"]["behavior"],
                "deny"
            );

            let new = workforce_desk::NewPlan {
                draft: workforce_desk::plan::Draft {
                    goal: "Ship the checkout".into(),
                    tickets: vec![workforce_desk::plan::DraftTicket {
                        title: "Build it".into(),
                        folder: own.path().to_string_lossy().into_owned(),
                        ..Default::default()
                    }],
                },
                board: None,
                parallel: None,
                engine: workforce_desk::model::Engine::Claude,
                group: None,
                budget: None,
                result: None,
                goal_ticket: None,
            };
            let (boss, by) = (
                Party::manager("scout", "Scout"),
                By::manager("scout", "Scout", "For the test."),
            );
            let plan = d.propose_plan(new, &boss, &by).await.unwrap().summary.plan;
            let at = json!({ "kind": "plan", "plan": plan.id, "revision": plan.revision });
            let deny = json!({ "at": at, "choice": "deny" });
            assert_eq!(
                ask(&app, "POST", "/api/desk/needs/decide", deny).await,
                (StatusCode::NO_CONTENT, Value::Null),
                "a phone isn't sent the whole plan"
            );
        })
        .await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_phone_allows_only_agents_asks_known_to_be_undoable_and_denies_any() {
    use workforce_agent::tools::view::Undo;
    let dir = tempfile::tempdir().unwrap();
    let service = crate::serve::testing::plain_service(dir.path()).await;
    for (name, undo) in [
        (EXPLAIN, Undo::Undoable),
        ("books.explanation_unexplain", Undo::Delete),
        ("books.payment_note", Undo::Payment),
    ] {
        service.tools.register(Arc::new(Books { name, undo }));
    }
    let store: Arc<dyn PendingApprovalStore> =
        Arc::new(SqlitePendingApprovalStore::in_memory().unwrap());
    let ask = |agent: &str, tool: &str| {
        let core = workforce_agent::runner::PendingApprovalCore {
            request_id: Uuid::new_v4().to_string(),
            agent_id: agent.into(),
            tool_name: tool.into(),
            tool_input: json!({ "workspace": "Acme" }),
            ..crate::approvals::store::asked_on_its_own()
        };
        let until = chrono::Utc::now() + chrono::Duration::hours(1);
        store.insert_core(&core, None, None, until).unwrap();
        core.request_id
    };
    let me = service.agent_id.to_string();
    let (undoable, delete, payment, unheard, elsewhere) = (
        ask(&me, EXPLAIN),
        ask(&me, "books.explanation_unexplain"),
        ask(&me, "books.payment_note"),
        ask(&me, "notes.page_create"),
        ask("gone", EXPLAIN),
    );
    service.set_pending_approval_store(Arc::clone(&store));
    let registry = AgentRegistry::single(service);
    let routed = |id: &str| DecideRef::Routed {
        request_id: id.into(),
        chat: None,
        from: None,
    };
    let batch = |ids: &[&String]| DecideRef::Batch {
        batch: "b".into(),
        request_ids: ids.iter().map(|id| id.to_string()).collect(),
        chat: None,
        from: None,
    };
    let allowed = async |at: &DecideRef, choice| {
        approvals::may_decide(&registry, None, at, choice)
            .await
            .unwrap()
            .map(drop)
    };
    for at in [routed(&undoable), batch(&[&undoable, &undoable])] {
        assert_eq!(allowed(&at, Choice::Allow).await, Ok(()), "{at:?}");
    }
    for at in [
        routed(&delete),
        routed(&payment),
        routed(&unheard),
        routed(&elsewhere),
        routed("no-such-request"),
        batch(&[]),
        batch(&[&undoable, &delete]),
        DecideRef::Prompt {
            agent_id: me.clone(),
            session_id: "s1".into(),
            request_id: "r1".into(),
        },
        DecideRef::Config {
            agent_id: me.clone(),
            hash: "h".into(),
        },
        DecideRef::Breaker {
            subject: "pool:desk".into(),
        },
        DecideRef::Plan {
            plan: Uuid::new_v4(),
            revision: 1,
        },
        DecideRef::Hand {
            agent: "hub/scout".into(),
        },
        DecideRef::Session {
            session_id: Uuid::new_v4(),
            approval_id: Uuid::new_v4(),
            revision: None,
        },
        DecideRef::Other,
    ] {
        for choice in [Choice::Allow, Choice::AllowForSession] {
            assert_eq!(
                allowed(&at, choice).await,
                Err(PhoneRefused::NeedsFaceId),
                "{at:?}"
            );
        }
        for choice in [Choice::Deny, Choice::Cancel] {
            assert_eq!(allowed(&at, choice).await, Ok(()), "{at:?}");
        }
    }
}
