//! The webhook receiver, end to end over the real router: a delivery for a
//! source the hub holds a signing secret for is verified before any work, and
//! starts only the workflows whose secret signed it.

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use hmac::{Hmac, Mac};
use tower::ServiceExt;

use workforce_common::settings::WorkforceConfig;
use workforce_hub::serve::{create_webhook_router, AgentService, Compose as _};
use workforce_hub::workflow_runtime::WorkflowRuntime;

const SECRET_A: &str = "first-webhook-secret";
const SECRET_B: &str = "second-webhook-secret";

/// A workflow started by GitHub `issues` deliveries signed with the vault
/// secret `workflows/{secret_key}`, with one report-only step.
fn github_workflow_toml(id: &str, secret_key: &str) -> String {
    format!(
        "[workflow]\nid = \"{id}\"\nname = \"{id}\"\n\n\
         [[trigger]]\ntype = \"webhook\"\nsource = \"github\"\nevent_type = \"issues\"\n\
         secret = \"[[vault:{secret_key}]]\"\n\n\
         [[step]]\nid = \"say\"\nname = \"Say\"\ntask = \"\"\n\
         report = \"started\"\nreport_render = \"template\"\nexit = true\n"
    )
}

fn github_signature(secret: &str, body: &str) -> String {
    let mut mac = Hmac::<sha2::Sha256>::new_from_slice(secret.as_bytes()).expect("key");
    mac.update(body.as_bytes());
    format!("sha256={}", hex::encode(mac.finalize().into_bytes()))
}

struct Harness {
    service: Arc<AgentService>,
    router: Router,
    _dir: tempfile::TempDir,
}

impl Harness {
    /// A hub whose `workflows_dir` holds `disk` and whose vault holds
    /// `secrets`.
    async fn new(disk: &[String], secrets: &[(&str, &str)]) -> Self {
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
        let vault = service.vault.as_ref().expect("a vault");
        for (key, value) in secrets {
            vault.set(key, value).expect("seed a secret");
        }

        let telemetry = Arc::clone(&service.telemetry_store);
        let runtime = Arc::new(WorkflowRuntime::new(
            Arc::clone(&service),
            telemetry,
            workflows_dir,
        ));
        let router = create_webhook_router(
            Arc::clone(&service),
            Some(runtime as Arc<dyn workforce_hub::hosts::WorkflowHost>),
        );
        Self {
            service,
            router,
            _dir: dir,
        }
    }

    async fn two_github_workflows() -> Self {
        Self::new(
            &[
                github_workflow_toml("on-a", "github/a"),
                github_workflow_toml("on-b", "github/b"),
            ],
            &[
                ("workflows/github/a", SECRET_A),
                ("workflows/github/b", SECRET_B),
            ],
        )
        .await
    }

    async fn post(&self, source: &str, headers: &[(&str, &str)], body: &str) -> StatusCode {
        let request = headers
            .iter()
            .fold(
                Request::post(format!("/webhooks/{source}")),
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
            .status()
    }

    async fn post_issue(&self, signature: Option<&str>) -> StatusCode {
        let headers: Vec<(&str, &str)> = std::iter::once(("x-github-event", "issues"))
            .chain(signature.map(|sig| ("x-hub-signature-256", sig)))
            .collect();
        self.post("github", &headers, ISSUE).await
    }

    fn started(&self, workflow_id: &str) -> usize {
        self.service
            .telemetry_store
            .list_workflow_instances(None, Some(workflow_id))
            .expect("list instances")
            .len()
    }

    /// Wait for the detached dispatch to start `workflow_id`.
    async fn wait_started(&self, workflow_id: &str) {
        for _ in 0..100 {
            if self.started(workflow_id) > 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("{workflow_id} never started");
    }
}

const ISSUE: &str = r#"{"action":"opened"}"#;

#[tokio::test(flavor = "multi_thread")]
async fn a_delivery_starts_only_the_workflow_whose_secret_signed_it() {
    let hub = Harness::two_github_workflows().await;

    let signature = github_signature(SECRET_A, ISSUE);
    assert_eq!(hub.post_issue(Some(&signature)).await, StatusCode::OK);

    hub.wait_started("on-a").await;
    assert_eq!(hub.started("on-b"), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unsigned_or_forged_delivery_is_refused_and_starts_nothing() {
    let hub = Harness::two_github_workflows().await;

    let forged = github_signature("a-guess", ISSUE);
    assert_eq!(
        hub.post_issue(Some(&forged)).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(hub.post_issue(None).await, StatusCode::UNAUTHORIZED);

    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(hub.started("on-a") + hub.started("on-b"), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_sources_own_vault_key_is_enough_to_require_signatures() {
    let hub = Harness::new(&[], &[("workflows/github/webhook", SECRET_A)]).await;
    let push = [("x-github-event", "push")];

    assert_eq!(
        hub.post("github", &push, "{}").await,
        StatusCode::UNAUTHORIZED
    );
    let signature = github_signature(SECRET_A, "{}");
    assert_eq!(
        hub.post(
            "github",
            &[
                ("x-github-event", "push"),
                ("x-hub-signature-256", &signature)
            ],
            "{}"
        )
        .await,
        StatusCode::OK
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn sources_without_a_scheme_or_a_held_secret_are_acknowledged() {
    let hub = Harness::new(&[], &[]).await;

    assert_eq!(
        hub.post("github", &[("x-github-event", "push")], "{}")
            .await,
        StatusCode::OK
    );
    assert_eq!(hub.post("gitlab", &[], "{}").await, StatusCode::OK);

    let signed = Harness::two_github_workflows().await;
    assert_eq!(signed.post("custom", &[], "{}").await, StatusCode::OK);
}

#[tokio::test]
async fn a_delivery_as_large_as_github_sends_is_read_and_answered_with_the_security_headers() {
    let hub = Harness::two_github_workflows().await;
    let limit = workforce_hub::trigger_auth::DELIVERY_BODY_LIMIT;
    assert!(limit >= 25_000_000, "GitHub's largest delivery fits");
    let deliver = |len: usize| {
        let request = Request::post("/webhooks/github")
            .header("x-github-event", "issues")
            .header("content-type", "application/json")
            .body(Body::from(vec![b' '; len]))
            .expect("request");
        hub.router.clone().oneshot(request)
    };
    let read = deliver(limit).await.expect("response");
    assert_ne!(read.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(read.headers()["x-content-type-options"], "nosniff");
    assert_eq!(read.headers()["x-frame-options"], "DENY");
    let refused = deliver(limit + 1).await.expect("response");
    assert_eq!(refused.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert!(refused.headers().contains_key("content-security-policy"));
}
