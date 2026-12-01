//! The HTTP trigger receiver, end to end over the real router.
//!
//! A trigger now answers on a minted path (`t.{hex}`) as well as the
//! owner-derived path it has always answered on. Live external systems are
//! posting to the owner-derived ones, so the guarantee this file exists to
//! hold is that **every address that resolved before still resolves**.
//!
//! That guarantee is pinned twice. The store-less cases below need no
//! database; the store-backed ones cover the member form and the minted
//! paths against a Postgres (CI's `hub-postgres` job), and are never the only
//! coverage of a behaviour.

use std::sync::Arc;
use workforce_hub::serve::Compose as _;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use tower::ServiceExt; // for oneshot

use workforce_common::postgres::PostgresPool;
use workforce_common::settings::WorkforceConfig;
use workforce_core::access::Visibility;
use workforce_hub::serve::{create_trigger_router, AgentService};
use workforce_hub::workflow_runtime::WorkflowRuntime;
use workforce_orchestrator::workflow_store::{
    mint_trigger_path, EditContext, RunAsWrite, WorkflowStore, KIND_WORKFLOW,
};

const TRIGGER_TOKEN: &str = "a-trigger-bearer-token";
const VAULT_KEY: &str = "workflows/trigger-token";
/// Where a member-owned workflow reads the same marker: its owner's own key.
const MEMBER_VAULT_KEY: &str = "users/alice/workflows/trigger-token";
/// The default response mode is SSE; the cases that assert on a started
/// instance want the `202` one.
const FIRE_FORGET: &str = "response = \"fire_forget\"\n";

/// A workflow with one HTTP trigger and one report-only step, so starting it
/// touches no model. `extra` adds trigger fields (match rules, response mode).
fn workflow_toml(id: &str, trigger_id: &str, extra: &str) -> String {
    format!(
        "[workflow]\nid = \"{id}\"\nname = \"{id}\"\n\n\
         [[trigger]]\ntype = \"http\"\nid = \"{trigger_id}\"\n{extra}\
         [trigger.auth]\nmode = \"bearer\"\ntoken = \"[[vault:trigger-token]]\"\n\n\
         [[step]]\nid = \"say\"\nname = \"Say\"\ntask = \"\"\n\
         report = \"started\"\nreport_render = \"template\"\nexit = true\n"
    )
}

/// A workflow with no trigger at all.
fn untriggered_toml(id: &str) -> String {
    format!(
        "[workflow]\nid = \"{id}\"\nname = \"{id}\"\n\n\
         [[step]]\nid = \"say\"\nname = \"Say\"\ntask = \"\"\n\
         report = \"quiet\"\nreport_render = \"template\"\nexit = true\n"
    )
}

struct Harness {
    service: Arc<AgentService>,
    runtime: Arc<WorkflowRuntime>,
    router: Router,
    _dir: tempfile::TempDir,
}

impl Harness {
    /// A hub whose `workflows_dir` holds `disk` — system-owned definitions,
    /// loaded with no definition store and therefore no minted paths.
    async fn with_disk_workflows(disk: &[String]) -> Self {
        let dir = tempfile::tempdir().expect("temp dir");
        let workflows_dir = dir.path().join("workflows");
        std::fs::create_dir_all(&workflows_dir).expect("workflows dir");
        for (n, toml) in disk.iter().enumerate() {
            std::fs::write(workflows_dir.join(format!("wf{n}.toml")), toml).expect("write def");
        }

        let mut config = WorkforceConfig::default();
        config.hub.data_dir = dir.path().to_string_lossy().to_string();
        config.memory.db_path = std::path::Path::new(&config.hub.data_dir)
            .join("memory.db")
            .to_string_lossy()
            .into_owned();
        config.llm.api_key = Some("test-key".into());
        let service = AgentService::from_config(config, None)
            .await
            .expect("agent service");
        service
            .vault
            .as_ref()
            .expect("the default config enables a vault")
            .set(VAULT_KEY, TRIGGER_TOKEN)
            .expect("seed the trigger secret");

        let telemetry = Arc::clone(&service.telemetry_store);
        let runtime = Arc::new(WorkflowRuntime::new(
            Arc::clone(&service),
            telemetry,
            workflows_dir,
        ));
        let router = create_trigger_router(
            Arc::clone(&service),
            Arc::clone(&runtime) as Arc<dyn workforce_hub::hosts::WorkflowHost>,
        );
        Self {
            service,
            runtime,
            router,
            _dir: dir,
        }
    }

    fn vault(&self) -> &workforce_hub::vault::Vault {
        self.service.vault.as_deref().expect("vault")
    }

    async fn post(&self, path: &str, token: &str, body: &str) -> axum::response::Response {
        self.post_with(path, &[("authorization", &format!("Bearer {token}"))], body)
            .await
    }

    async fn post_with(
        &self,
        path: &str,
        headers: &[(&str, &str)],
        body: &str,
    ) -> axum::response::Response {
        let request = headers
            .iter()
            .fold(
                Request::post(format!("/triggers/{path}")),
                |request, (name, value)| request.header(*name, *value),
            )
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .expect("request");
        self.router
            .clone()
            .oneshot(request)
            .await
            .expect("response")
    }

    /// The workflow the instance in a `202` body belongs to.
    async fn started_workflow(&self, response: axum::response::Response) -> String {
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        let json: serde_json::Value = serde_json::from_slice(&body).expect("json body");
        let instance_id = json["instance_id"].as_str().expect("instance_id");
        self.service
            .telemetry_store
            .get_workflow_instance(instance_id)
            .expect("instance lookup")
            .expect("the started instance is persisted")
            .workflow_id
    }

    /// The minted path segment of `def_key`'s only HTTP trigger.
    async fn stable_path(&self, def_key: &str) -> String {
        let url = self
            .runtime
            .trigger_urls(def_key)
            .await
            .first()
            .expect("a definition with an HTTP trigger")
            .url
            .clone()
            .expect("a minted path");
        url.rsplit_once("/triggers/")
            .expect("an absolute trigger URL")
            .1
            .to_string()
    }
}

/// **The test the whole change exists to make pass**, and the one end to end
/// that needs no database. Deleting it removes the proof that live webhook
/// URLs still resolve.
#[tokio::test]
async fn a_legacy_system_url_still_resolves_after_the_change() {
    let hub =
        Harness::with_disk_workflows(&[workflow_toml("deployer", "deploy", FIRE_FORGET)]).await;

    let response = hub.post("deploy", TRIGGER_TOKEN, "{}").await;

    assert_eq!(response.status(), StatusCode::ACCEPTED);
    assert_eq!(hub.started_workflow(response).await, "deployer");
}

/// Status and body of a response, the whole of what a caller can tell apart.
async fn answer(response: axum::response::Response) -> (StatusCode, axum::body::Bytes) {
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    (status, body)
}

/// An outsider must not be able to find trigger paths: an unknown path and a
/// refused credential answer identically.
#[tokio::test]
async fn an_unknown_path_answers_exactly_as_a_bad_token_does() {
    let hub =
        Harness::with_disk_workflows(&[workflow_toml("deployer", "deploy", FIRE_FORGET)]).await;

    let unknown = answer(hub.post("nothing-here", TRIGGER_TOKEN, "{}").await).await;
    let refused = answer(hub.post("deploy", "wrong-token", "{}").await).await;

    assert_eq!(unknown.0, StatusCode::UNAUTHORIZED);
    assert_eq!(unknown, refused);
}

/// A minted-looking path that was never minted must fail closed, not fall
/// through to a lookup of whatever follows the prefix.
#[tokio::test]
async fn an_unknown_stable_shaped_path_is_refused() {
    let hub =
        Harness::with_disk_workflows(&[workflow_toml("deployer", "deploy", FIRE_FORGET)]).await;

    for path in [mint_trigger_path().as_str(), "t.deploy"] {
        assert_eq!(
            hub.post(path, TRIGGER_TOKEN, "{}").await.status(),
            StatusCode::UNAUTHORIZED,
            "{path} was never minted"
        );
    }
}

/// A blank vault value is no secret: neither an empty bearer token nor an
/// HMAC under the empty key may fire the trigger.
#[tokio::test]
async fn a_blank_secret_admits_no_one() {
    let hub = Harness::with_disk_workflows(&[
        workflow_toml("deployer", "deploy", FIRE_FORGET),
        hmac_workflow_toml("signed", ""),
    ])
    .await;
    let vault = hub.service.vault.as_ref().expect("vault");
    vault.set(VAULT_KEY, "").expect("blank the token");
    vault
        .set("workflows/trigger-hmac", "")
        .expect("blank the key");

    assert_eq!(
        hub.post_with("deploy", &[("authorization", "Bearer ")], "{}")
            .await
            .status(),
        StatusCode::UNAUTHORIZED
    );
    let signature = {
        use hmac::{Hmac, Mac};
        let mut mac = Hmac::<sha2::Sha256>::new_from_slice(b"").expect("key");
        mac.update(b"{}");
        format!("sha256={}", hex::encode(mac.finalize().into_bytes()))
    };
    assert_eq!(
        hub.post_with("signed", &[("x-signature-256", &signature)], "{}")
            .await
            .status(),
        StatusCode::UNAUTHORIZED
    );
}

const HMAC_KEY: &str = "a-trigger-hmac-key";

/// A workflow with one HMAC trigger whose `[trigger.auth]` adds `window`.
fn hmac_workflow_toml(trigger_id: &str, window: &str) -> String {
    format!(
        "[workflow]\nid = \"{trigger_id}-wf\"\nname = \"{trigger_id}\"\n\n\
         [[trigger]]\ntype = \"http\"\nid = \"{trigger_id}\"\n{FIRE_FORGET}\
         [trigger.auth]\nmode = \"hmac\"\nsecret = \"[[vault:trigger-hmac]]\"\n{window}\n\
         [[step]]\nid = \"say\"\nname = \"Say\"\ntask = \"\"\n\
         report = \"started\"\nreport_render = \"template\"\nexit = true\n"
    )
}

fn hmac_signature(message: &[u8]) -> String {
    use hmac::{Hmac, Mac};
    let mut mac = Hmac::<sha2::Sha256>::new_from_slice(HMAC_KEY.as_bytes()).expect("key");
    mac.update(message);
    format!("sha256={}", hex::encode(mac.finalize().into_bytes()))
}

#[tokio::test]
async fn hmac_triggers_keep_body_signatures_and_may_opt_into_a_replay_window() {
    let hub = Harness::with_disk_workflows(&[
        hmac_workflow_toml("legacy", ""),
        hmac_workflow_toml("windowed", "max_age_secs = 300"),
    ])
    .await;
    hub.service
        .vault
        .as_ref()
        .expect("vault")
        .set("workflows/trigger-hmac", HMAC_KEY)
        .expect("seed the hmac key");
    let body = r#"{"action":"deploy"}"#;
    let body_signature = hmac_signature(body.as_bytes());
    let now = chrono::Utc::now().timestamp();
    let stamped = |sent: i64| {
        let timestamp = sent.to_string();
        let signature = hmac_signature(format!("{timestamp}.{body}").as_bytes());
        (timestamp, signature)
    };

    assert_eq!(
        hub.post_with("legacy", &[("x-signature-256", &body_signature)], body)
            .await
            .status(),
        StatusCode::ACCEPTED
    );

    let (fresh_ts, fresh_sig) = stamped(now);
    assert_eq!(
        hub.post_with(
            "windowed",
            &[
                ("x-signature-256", &fresh_sig),
                ("x-signature-timestamp", &fresh_ts)
            ],
            body
        )
        .await
        .status(),
        StatusCode::ACCEPTED
    );

    let (stale_ts, stale_sig) = stamped(now - 3600);
    let refused = [
        vec![("x-signature-256", body_signature.as_str())],
        vec![
            ("x-signature-256", body_signature.as_str()),
            ("x-signature-timestamp", fresh_ts.as_str()),
        ],
        vec![
            ("x-signature-256", stale_sig.as_str()),
            ("x-signature-timestamp", stale_ts.as_str()),
        ],
    ];
    for headers in refused {
        assert_eq!(
            hub.post_with("windowed", &headers, body).await.status(),
            StatusCode::UNAUTHORIZED,
            "{headers:?}"
        );
    }
}

#[tokio::test]
async fn match_rules_and_response_mode_are_unchanged() {
    let hub = Harness::with_disk_workflows(&[
        workflow_toml(
            "matcher",
            "gated",
            &format!("{FIRE_FORGET}match = {{ action = \"opened\" }}\n"),
        ),
        workflow_toml("streamer", "streamed", "response = \"streaming\"\n"),
    ])
    .await;

    assert_eq!(
        hub.post("gated", TRIGGER_TOKEN, r#"{"action":"closed"}"#)
            .await
            .status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        hub.post("gated", TRIGGER_TOKEN, r#"{"action":"opened"}"#)
            .await
            .status(),
        StatusCode::ACCEPTED
    );

    let streamed = hub.post("streamed", TRIGGER_TOKEN, "{}").await;
    assert_eq!(streamed.status(), StatusCode::OK);
    assert_eq!(
        streamed
            .headers()
            .get(axum::http::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("text/event-stream")
    );
}

/// The store-backed half: a member-owned workflow with its endpoints minted.
/// `test` receives the hub, the store, the pool and the definition's
/// addressing key.
async fn with_member_workflow<F, Fut>(test: F)
where
    F: FnOnce(Harness, Arc<WorkflowStore>, PostgresPool, String) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    workforce_postgres::test_support::with_test_pool(
        WorkflowStore::build_pool,
        |pool| async move {
            let hub = Harness::with_disk_workflows(&[]).await;
            hub.vault()
                .set(MEMBER_VAULT_KEY, TRIGGER_TOKEN)
                .expect("seed the member's own trigger secret");
            let store = WorkflowStore::new(pool.clone()).await.expect("store");
            save_member_workflow(&store, &workflow_toml("deployer", "deploy", FIRE_FORGET)).await;
            hub.runtime.set_store(Arc::clone(&store));
            hub.runtime.reload_definitions().await.expect("reload");
            test(hub, store, pool, "alice/deployer".to_string()).await;
        },
    )
    .await;
}

async fn save_member_workflow(store: &WorkflowStore, toml: &str) {
    let id = toml
        .split_once("id = \"")
        .and_then(|(_, rest)| rest.split_once('"'))
        .expect("a workflow id")
        .0;
    store
        .save(
            id,
            KIND_WORKFLOW,
            toml,
            None,
            Some("alice"),
            Visibility::Private,
            RunAsWrite::Unchanged,
            EditContext::new("web", Some("alice")),
        )
        .await
        .expect("save the member definition");
}

/// The member half of the compatibility guarantee; its counterpart with no
/// database is the unit test over `TriggerIndex::build` with no overlay.
#[tokio::test(flavor = "multi_thread")]
async fn a_legacy_member_url_still_resolves_after_the_change() {
    with_member_workflow(|hub, _store, _pool, key| async move {
        let response = hub.post("alice/deploy", TRIGGER_TOKEN, "{}").await;

        assert_eq!(response.status(), StatusCode::ACCEPTED);
        assert_eq!(hub.started_workflow(response).await, key);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stable_url_resolves_to_the_same_workflow() {
    with_member_workflow(|hub, _store, _pool, key| async move {
        let stable = hub.stable_path(&key).await;

        let response = hub.post(&stable, TRIGGER_TOKEN, "{}").await;

        assert_eq!(response.status(), StatusCode::ACCEPTED);
        assert_eq!(hub.started_workflow(response).await, key);
    })
    .await;
}

/// The minted path is an address, not a credential.
#[tokio::test(flavor = "multi_thread")]
async fn both_forms_carry_the_same_authentication() {
    with_member_workflow(|hub, _store, _pool, key| async move {
        let stable = hub.stable_path(&key).await;

        for path in [stable.as_str(), "alice/deploy"] {
            assert_eq!(
                hub.post(path, "wrong-token", "{}").await.status(),
                StatusCode::UNAUTHORIZED,
                "{path} must authenticate the caller"
            );
        }
    })
    .await;
}

/// A member's trigger reads its owner's own key, never the shared one an
/// operator holds under the same marker.
#[tokio::test(flavor = "multi_thread")]
async fn a_member_trigger_never_authenticates_with_a_shared_secret() {
    with_member_workflow(|hub, _store, _pool, key| async move {
        hub.vault()
            .delete(MEMBER_VAULT_KEY)
            .expect("drop the member's own key");
        let stable = hub.stable_path(&key).await;

        for path in [stable.as_str(), "alice/deploy"] {
            assert_eq!(
                hub.post(path, TRIGGER_TOKEN, "{}").await.status(),
                StatusCode::UNAUTHORIZED,
                "{path} must not accept the operator's shared token"
            );
        }
    })
    .await;
}

/// Saving a member's workflow refuses a trigger secret its owner cannot read.
#[tokio::test(flavor = "multi_thread")]
async fn a_member_save_naming_a_shared_secret_is_refused() {
    with_member_workflow(|hub, _store, _pool, _key| async move {
        hub.vault()
            .delete(MEMBER_VAULT_KEY)
            .expect("drop the member's own key");
        let refused = hub
            .runtime
            .save_definition_source(
                "notifier",
                &workflow_toml("notifier", "notify", FIRE_FORGET),
                Some("alice"),
                Visibility::Private,
                RunAsWrite::Unchanged,
                EditContext::new("agent_tool", Some("alice")),
            )
            .await
            .expect_err("the shared token is not alice's to name");

        assert!(
            format!("{refused:#}").contains("[[vault:trigger-token]]"),
            "{refused:#}"
        );
        assert!(hub.runtime.trigger_urls("alice/notifier").await.is_empty());
    })
    .await;
}

/// Resolution needs a loaded definition as well as a row, so a deleted
/// definition's address stops answering — and the row waits, so its owner
/// recreating it brings the same address back.
#[tokio::test(flavor = "multi_thread")]
async fn a_stable_url_is_refused_once_its_definition_is_deleted() {
    with_member_workflow(|hub, store, _pool, key| async move {
        let stable = hub.stable_path(&key).await;

        store
            .delete(
                "deployer",
                KIND_WORKFLOW,
                Some("alice"),
                EditContext::new("web", Some("alice")),
            )
            .await
            .expect("delete");
        hub.runtime.reload_definitions().await.expect("reload");

        assert_eq!(
            hub.post(&stable, TRIGGER_TOKEN, "{}").await.status(),
            StatusCode::UNAUTHORIZED
        );

        save_member_workflow(&store, &workflow_toml("deployer", "deploy", FIRE_FORGET)).await;
        hub.runtime.reload_definitions().await.expect("reload");

        assert_eq!(
            hub.stable_path(&key).await,
            stable,
            "the address comes back"
        );
        assert_eq!(
            hub.post(&stable, TRIGGER_TOKEN, "{}").await.status(),
            StatusCode::ACCEPTED
        );
    })
    .await;
}

/// Minting is best-effort — a reload must publish its definitions whatever the
/// endpoint table is doing. It must also degrade no further than it has to: a
/// failure that only a newly declared trigger provokes must leave every
/// already-minted address answering, because nothing reloads again until a
/// definition is edited.
#[tokio::test(flavor = "multi_thread")]
async fn a_mint_failure_keeps_the_addresses_already_minted() {
    with_member_workflow(|hub, store, pool, key| async move {
        let stable = hub.stable_path(&key).await;

        // The mint names this constraint in its `ON CONFLICT`, so dropping it
        // is how a reload's minting fails while its reads still succeed.
        pool.get()
            .await
            .expect("conn")
            .execute(
                "ALTER TABLE trigger_endpoints DROP CONSTRAINT trigger_endpoints_binding_key",
                &[],
            )
            .await
            .expect("drop the constraint the mint conflicts on");
        save_member_workflow(&store, &workflow_toml("notifier", "notify", FIRE_FORGET)).await;
        hub.runtime.reload_definitions().await.expect("reload");

        assert_eq!(
            hub.post(&stable, TRIGGER_TOKEN, "{}").await.status(),
            StatusCode::ACCEPTED,
            "an already-minted address must survive a failed mint"
        );
        assert_eq!(
            hub.post("alice/deploy", TRIGGER_TOKEN, "{}").await.status(),
            StatusCode::ACCEPTED,
            "and so must the owner-derived one"
        );
        assert!(
            hub.runtime.trigger_urls("alice/notifier").await[0]
                .url
                .is_none(),
            "only the trigger whose mint failed goes without a minted address"
        );
    })
    .await;
}

/// The entry `GET /api/workflows` and the `workflow` tool's `list` both emit:
/// a definition with an HTTP trigger carries both addresses, and one without
/// carries no field at all.
#[tokio::test(flavor = "multi_thread")]
async fn workflow_list_reports_trigger_urls() {
    with_member_workflow(|hub, store, _pool, _key| async move {
        save_member_workflow(&store, &untriggered_toml("quiet")).await;
        hub.runtime.reload_definitions().await.expect("reload");

        let summaries = hub.runtime.list_definitions().await;
        let summaries = hub.runtime.annotate_automation(summaries).await;
        let entries = hub.runtime.summaries_json(&summaries).await;
        let entry = |id: &str| {
            entries
                .iter()
                .find(|e| e["id"] == id && e["owner"] == "alice")
                .cloned()
                .unwrap_or_else(|| panic!("no list entry for {id}"))
        };

        let triggered = entry("deployer");
        let urls = triggered["trigger_urls"].as_array().expect("trigger_urls");
        assert_eq!(urls.len(), 1);
        assert_eq!(urls[0]["trigger_id"], "deploy");
        assert!(urls[0]["url"]
            .as_str()
            .expect("a minted URL")
            .contains("/triggers/t."));
        assert_eq!(
            urls[0]["legacy_url"],
            "https://<hub.public_url>/triggers/alice/deploy"
        );

        assert!(
            entry("quiet").get("trigger_urls").is_none(),
            "a workflow with no HTTP trigger reports no field at all"
        );
    })
    .await;
}

/// The moment a user needs the address is the save that creates it: the
/// reload inside the save has already minted it, so the very first save can
/// report it.
#[tokio::test(flavor = "multi_thread")]
async fn a_first_save_can_already_report_its_stable_url() {
    with_member_workflow(|hub, _store, _pool, _key| async move {
        hub.runtime
            .save_definition_source(
                "notifier",
                &workflow_toml("notifier", "notify", FIRE_FORGET),
                Some("alice"),
                Visibility::Private,
                RunAsWrite::Unchanged,
                EditContext::new("agent_tool", Some("alice")),
            )
            .await
            .expect("save");

        let urls = hub.runtime.trigger_urls("alice/notifier").await;

        assert_eq!(urls.len(), 1);
        assert!(urls[0]
            .url
            .as_deref()
            .expect("a minted URL on the first save")
            .contains("/triggers/t."));
    })
    .await;
}

#[tokio::test]
async fn a_trigger_takes_a_delivery_up_to_the_limit_and_answers_with_the_security_headers() {
    let hub =
        Harness::with_disk_workflows(&[workflow_toml("deployer", "deploy", FIRE_FORGET)]).await;
    let limit = workforce_hub::trigger_auth::DELIVERY_BODY_LIMIT;
    let read = hub.post("deploy", "wrong-token", &" ".repeat(limit)).await;
    assert_eq!(read.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(read.headers()["x-content-type-options"], "nosniff");
    let refused = hub
        .post("deploy", "wrong-token", &" ".repeat(limit + 1))
        .await;
    assert_eq!(refused.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert!(refused.headers().contains_key("content-security-policy"));
}
