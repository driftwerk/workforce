use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::routing::post;
use axum::Router;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tokio::sync::Semaphore;
use tracing::{debug, info, warn};

use workforce_common::settings::SecretStore;
use workforce_orchestrator::workflow::definition::{TriggerDefinition, WorkflowDefinition};
use workforce_orchestrator::workflow::instance::{TriggerInfo, TriggerSource};

use crate::refusals::Refusal;
use crate::serve::AgentService;
use crate::trigger_auth::{
    hmac_sha256_base64_matches, hmac_sha256_header_matches, hmac_sha256_hex_matches,
    match_rules_pass, trigger_secret_marker, trigger_secret_stores, vault_secrets, PeerAddr,
    WORKFLOW_VAULT_PREFIX,
};
use crate::workflow_runtime::owner_of_key;

/// Verified deliveries whose dispatch (workflow admission, re-index) may run
/// at once; past it a delivery is refused with `503` rather than queued
/// without bound. Linear and HubSpot retry a `503`; GitHub does not, so a
/// refused GitHub delivery must be redelivered from the hook's settings.
pub const MAX_IN_FLIGHT_DELIVERIES: usize = 64;

/// Inbound webhook event (normalized).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebhookEvent {
    pub source: String,
    pub event_type: String,
    pub payload: serde_json::Value,
    pub timestamp: String,
    pub raw_headers: HashMap<String, String>,
}

/// Webhook server state.
pub struct WebhookState {
    pub service: Arc<AgentService>,
    pub workflow_runtime: Option<Arc<dyn crate::hosts::WorkflowHost>>,
    /// One permit per delivery whose reactions are running.
    pub in_flight: Arc<Semaphore>,
}

impl WebhookState {
    pub fn new(
        service: Arc<AgentService>,
        workflow_runtime: Option<Arc<dyn crate::hosts::WorkflowHost>>,
    ) -> Self {
        Self {
            service,
            workflow_runtime,
            in_flight: Arc::new(Semaphore::new(MAX_IN_FLIGHT_DELIVERIES)),
        }
    }
}

/// One inbound delivery as the sender signed it: the raw body, the public URL
/// it was addressed to (`[hub].public_url` plus the request target — unknown
/// when no public URL is configured), the receipt time freshness checks
/// measure against and the source's relevant headers.
struct Delivery {
    body: Bytes,
    url: Option<String>,
    received_at: DateTime<Utc>,
    headers: HashMap<String, String>,
}

/// Build the webhook receiver router.
pub fn router(state: Arc<WebhookState>) -> Router {
    crate::gateway::secured(
        Router::new()
            .route("/webhooks/{source}/{event_type}", post(receive_webhook))
            .route("/webhooks/{source}", post(receive_webhook_generic))
            .with_state(state),
        crate::trigger_auth::DELIVERY_BODY_LIMIT,
    )
}

/// Receive a webhook with explicit source and event type.
async fn receive_webhook(
    State(state): State<Arc<WebhookState>>,
    Path((source, event_type)): Path<(String, String)>,
    peer: PeerAddr,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> StatusCode {
    accept_webhook(
        state,
        &source,
        Some(&event_type),
        peer,
        &uri,
        &headers,
        body,
    )
    .await
}

/// Receive a webhook with auto-detected event type.
async fn receive_webhook_generic(
    State(state): State<Arc<WebhookState>>,
    Path(source): Path<String>,
    peer: PeerAddr,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> StatusCode {
    accept_webhook(state, &source, None, peer, &uri, &headers, body).await
}

/// Verify the delivery's signature, then hand the slow work (workflow start,
/// re-indexing) to a detached task so the sender is acknowledged immediately.
///
/// Only a verified delivery can start anything, so one from a source without
/// a signing scheme, or one that verified under no secret, is acknowledged
/// without work. A source the operator holds a secret for refuses a delivery
/// no held secret verifies with `401`. GitHub's delivery timeout is ~10s;
/// doing the work inline let the request future be cancelled on disconnect,
/// dropping the workflow before it started. Detaching makes processing
/// independent of the request lifecycle; the in-flight permit bounds how much
/// runs at once.
async fn accept_webhook(
    state: Arc<WebhookState>,
    source: &str,
    explicit_event_type: Option<&str>,
    peer: PeerAddr,
    uri: &Uri,
    headers: &HeaderMap,
    body: Bytes,
) -> StatusCode {
    let Some(scheme) = SignatureScheme::for_source(source) else {
        debug!(source, client = %peer, "Webhook from a source with no signing scheme — nothing to start");
        return StatusCode::OK;
    };
    let delivery = Delivery {
        url: public_request_url(state.service.config.hub.public_url.as_deref(), uri),
        received_at: Utc::now(),
        headers: extract_relevant_headers(source, headers),
        body,
    };
    let definitions = match &state.workflow_runtime {
        Some(runtime) => runtime.all_definitions_keyed().await,
        None => Vec::new(),
    };
    let stores = trigger_secret_stores(&state.service);
    let held = held_secrets(source, &stores, &definitions);
    let Some(verified) = authenticate_delivery(scheme, &held, &delivery) else {
        scheme.refusal().count();
        warn!(
            target: "sentinel.audit",
            source,
            client = %peer,
            "Webhook signature verification failed — delivery refused"
        );
        return StatusCode::UNAUTHORIZED;
    };

    let payload: serde_json::Value = serde_json::from_slice(&delivery.body).unwrap_or_else(
        |_| serde_json::json!({"raw": String::from_utf8_lossy(&delivery.body).to_string()}),
    );
    let events = webhook_events(source, explicit_event_type, headers, &delivery, payload);
    if verified.markers.is_empty() {
        if events.iter().any(is_github_push) {
            warn!(
                client = %peer,
                "GitHub push not re-indexed: the hub holds no GitHub webhook secret — \
                 store the hook's secret at vault key workflows/github/webhook"
            );
        }
        debug!(source, client = %peer, "Webhook verified under no held secret — nothing to start");
        return StatusCode::OK;
    }
    let Ok(permit) = Arc::clone(&state.in_flight).try_acquire_owned() else {
        warn!(source, client = %peer, "Webhook deliveries at capacity — delivery refused");
        return StatusCode::SERVICE_UNAVAILABLE;
    };
    info!(
        source = source,
        events = events.len(),
        event_types = ?events.iter().map(|event| event.event_type.as_str()).collect::<Vec<_>>(),
        "Webhook received"
    );

    tokio::spawn(async move {
        let _permit = permit;
        dispatch_delivery(&state, &events, &definitions, &verified).await;
    });
    StatusCode::OK
}

/// One normalized event per unit a trigger can match: HubSpot delivers a
/// batch array of independent events, every other source delivers one.
fn webhook_events(
    source: &str,
    explicit_event_type: Option<&str>,
    headers: &HeaderMap,
    delivery: &Delivery,
    payload: serde_json::Value,
) -> Vec<WebhookEvent> {
    let payloads = match (source, payload) {
        ("hubspot", serde_json::Value::Array(events)) => events,
        (_, payload) => vec![payload],
    };
    payloads
        .into_iter()
        .map(|payload| WebhookEvent {
            source: source.to_string(),
            event_type: explicit_event_type
                .map(str::to_string)
                .unwrap_or_else(|| detect_event_type(source, headers, &payload)),
            payload,
            timestamp: delivery.received_at.to_rfc3339(),
            raw_headers: delivery.headers.clone(),
        })
        .collect()
}

/// The URL the sender addressed: `[hub].public_url` plus the request path and
/// query. Unknown without a configured public URL.
fn public_request_url(public_url: Option<&str>, uri: &Uri) -> Option<String> {
    let target = uri.path_and_query().map_or("/", |pq| pq.as_str());
    public_url.map(|base| format!("{}{target}", base.trim_end_matches('/')))
}

/// Run the independent reactions to an admitted delivery concurrently:
/// knowledge re-indexing and deterministic workflow auto-start.
async fn dispatch_delivery(
    state: &WebhookState,
    events: &[WebhookEvent],
    definitions: &[(String, WorkflowDefinition)],
    verified: &Verification,
) {
    let reindex = async {
        if verified.by_operator && events.iter().any(is_github_push) {
            reindex_knowledge(state).await;
        }
    };
    tokio::join!(
        reindex,
        run_matching_workflows(state, events, definitions, verified)
    );
}

/// A GitHub `push`, which re-indexes the knowledge base when its delivery
/// verified under a secret the operator holds.
fn is_github_push(event: &WebhookEvent) -> bool {
    event.source == "github" && event.event_type == "push"
}

/// Requests the hub-wide maintenance pass, which the leader runs once for a
/// burst of pushes; falls back to a root re-index only where no schedule is
/// wired (single-agent setups).
async fn reindex_knowledge(state: &WebhookState) {
    if let Some(shared) = crate::knowledge::maintenance_schedule(&state.service) {
        let requested = async { shared.get().await?.request().await }.await;
        match requested {
            Ok(()) => info!("Knowledge re-index requested by GitHub push webhook"),
            Err(e) => warn!(
                error = %format!("{e:#}"),
                "Knowledge re-index not requested; the next scheduled pass covers this push"
            ),
        }
    } else if let Some(knowledge_service) = state.service.knowledge_service() {
        info!("Triggering knowledge re-index from GitHub push webhook");
        if let Err(e) = knowledge_service.trigger_full_index().await {
            warn!(error = %e, "Knowledge re-index from webhook failed");
        }
    }
}

// ── Signature verification ──────────────────────────────────────────

/// How a source signs its deliveries with HMAC-SHA256. GitHub sends a
/// `sha256=`-prefixed header; Linear sends bare hex; HubSpot signs the full
/// request URL and a timestamp as well as the body. Other sources have no
/// scheme the hub verifies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SignatureScheme {
    GitHub,
    Linear,
    HubSpot,
}

impl SignatureScheme {
    fn for_source(source: &str) -> Option<Self> {
        match source {
            "github" => Some(Self::GitHub),
            "linear" => Some(Self::Linear),
            "hubspot" => Some(Self::HubSpot),
            _ => None,
        }
    }

    fn refusal(self) -> Refusal {
        match self {
            Self::GitHub => Refusal::GitHubWebhook,
            Self::Linear => Refusal::LinearWebhook,
            Self::HubSpot => Refusal::HubSpotWebhook,
        }
    }

    /// Whether `delivery` carries a valid signature under `secret`. A missing
    /// signature header fails closed.
    fn verifies(self, secret: &str, delivery: &Delivery) -> bool {
        let headers = &delivery.headers;
        match self {
            Self::GitHub => headers
                .get("x-hub-signature-256")
                .is_some_and(|sig| hmac_sha256_header_matches(secret, &delivery.body, sig)),
            Self::Linear => headers
                .get("linear-signature")
                .is_some_and(|sig| hmac_sha256_hex_matches(secret, &delivery.body, sig)),
            Self::HubSpot => match delivery.url.as_deref() {
                Some(url) => hubspot_signature_matches(
                    secret,
                    url,
                    &delivery.body,
                    headers,
                    delivery.received_at,
                ),
                None => {
                    warn!("HubSpot signatures cover the full request URL — set [hub].public_url");
                    false
                }
            },
        }
    }
}

/// A trigger secret as one owner's workflows name it. Each owner resolves a
/// marker in their own scope, so the same marker named by two owners is two
/// secrets, and a delivery signed with one starts only that owner's workflows.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct OwnedMarker {
    /// The workflow owner; `None` for a system workflow or the source's own key.
    owner: Option<String>,
    marker: String,
}

impl OwnedMarker {
    /// `marker` as named by the workflow at runtime key `key`.
    fn of(key: &str, marker: &str) -> Self {
        Self {
            owner: owner_of_key(key).map(str::to_string),
            marker: marker.to_string(),
        }
    }

    /// Whether the operator holds it: the source's own key or a system
    /// workflow's trigger, rather than a member's own workflow.
    fn by_operator(&self) -> bool {
        self.owner.is_none()
    }
}

/// A secret the hub holds for a signing source: the owned marker naming it
/// and its cleartext in each vault that holds it.
struct HeldSecret {
    marker: OwnedMarker,
    secrets: Vec<String>,
}

/// What a delivery verified under: the owned markers whose secret signed it,
/// and whether one of them is held by the operator.
#[derive(Debug, Default, PartialEq, Eq)]
struct Verification {
    markers: HashSet<OwnedMarker>,
    by_operator: bool,
}

/// The source's own `[[vault:<source>/webhook]]` (vault key
/// `workflows/<source>/webhook`), which needs no workflow.
fn source_key_marker(source: &str) -> OwnedMarker {
    OwnedMarker {
        owner: None,
        marker: format!("[[vault:{source}/webhook]]"),
    }
}

/// Each owned secret marker the hub may hold for `source`: every loaded
/// webhook trigger's for that source, under its workflow's owner, and the
/// source's own key.
fn source_secret_markers(
    source: &str,
    definitions: &[(String, WorkflowDefinition)],
) -> BTreeSet<OwnedMarker> {
    definitions
        .iter()
        .flat_map(|(key, def)| def.triggers.iter().map(move |trigger| (key, trigger)))
        .filter_map(|(key, trigger)| match trigger {
            TriggerDefinition::Webhook {
                source: trigger_source,
                secret: Some(secret),
                ..
            } if trigger_source == source => Some(OwnedMarker::of(key, secret)),
            _ => None,
        })
        .chain(std::iter::once(source_key_marker(source)))
        .collect()
}

/// The secrets the hub holds for `source`, each marker resolved in its
/// owner's scope in every vault; markers that resolve nowhere are dropped.
/// The source's own key is read directly, so a hub without one logs no
/// missing-key line per delivery.
fn held_secrets(
    source: &str,
    stores: &[Arc<dyn SecretStore>],
    definitions: &[(String, WorkflowDefinition)],
) -> Vec<HeldSecret> {
    let own_marker = source_key_marker(source);
    let own_path = format!("{WORKFLOW_VAULT_PREFIX}{source}/webhook");
    source_secret_markers(source, definitions)
        .into_iter()
        .map(|marker| {
            let secrets: Vec<String> = if marker == own_marker {
                stores
                    .iter()
                    .filter_map(|store| store.get(&own_path))
                    .filter(|secret| !secret.is_empty())
                    .collect()
            } else {
                vault_secrets(stores, marker.owner.as_deref(), &marker.marker).collect()
            };
            HeldSecret { marker, secrets }
        })
        .filter(|held| !held.secrets.is_empty())
        .collect()
}

/// What `delivery` verified under, or `None` when it must be refused: the
/// operator holds a secret for its source and no held secret verifies it. A
/// member's own trigger secret never makes the hub refuse other deliveries.
fn authenticate_delivery(
    scheme: SignatureScheme,
    held: &[HeldSecret],
    delivery: &Delivery,
) -> Option<Verification> {
    let signed: Vec<&HeldSecret> = held
        .iter()
        .filter(|held| {
            held.secrets
                .iter()
                .any(|secret| scheme.verifies(secret, delivery))
        })
        .collect();
    let refused = signed.is_empty() && held.iter().any(|held| held.marker.by_operator());
    (!refused).then(|| Verification {
        markers: signed.iter().map(|held| held.marker.clone()).collect(),
        by_operator: signed.iter().any(|held| held.marker.by_operator()),
    })
}

const HUBSPOT_MAX_TIMESTAMP_AGE_MS: i64 = 5 * 60 * 1000;

/// The percent-encoded sequences HubSpot decodes in the URL before signing.
const HUBSPOT_URI_DECODINGS: [(&str, &str); 12] = [
    ("%3A", ":"),
    ("%2F", "/"),
    ("%3F", "?"),
    ("%40", "@"),
    ("%21", "!"),
    ("%24", "$"),
    ("%27", "'"),
    ("%28", "("),
    ("%29", ")"),
    ("%2A", "*"),
    ("%2C", ","),
    ("%3B", ";"),
];

/// HubSpot v3: standard-base64 HMAC-SHA256 keyed by the app client secret over
/// `POST` + the decoded request URL + the raw body + the millisecond timestamp
/// header, which must be at most five minutes old.
fn hubspot_signature_matches(
    secret: &str,
    url: &str,
    body: &[u8],
    raw_headers: &HashMap<String, String>,
    now: DateTime<Utc>,
) -> bool {
    let Some((signature, timestamp)) = raw_headers
        .get("x-hubspot-signature-v3")
        .zip(raw_headers.get("x-hubspot-request-timestamp"))
    else {
        return false;
    };
    let fresh = timestamp.parse::<i64>().is_ok_and(|sent_ms| {
        now.timestamp_millis().saturating_sub(sent_ms) <= HUBSPOT_MAX_TIMESTAMP_AGE_MS
    });
    fresh
        && hmac_sha256_base64_matches(
            secret,
            &[
                b"POST".as_slice(),
                hubspot_decode_uri(url).as_bytes(),
                body,
                timestamp.as_bytes(),
            ]
            .concat(),
            signature,
        )
}

fn hubspot_decode_uri(url: &str) -> String {
    HUBSPOT_URI_DECODINGS
        .iter()
        .fold(url.to_string(), |acc, (encoded, plain)| {
            acc.replace(encoded, plain)
        })
}

// ── Event type detection ────────────────────────────────────────────

/// Detect event type from headers and payload.
fn detect_event_type(source: &str, headers: &HeaderMap, payload: &serde_json::Value) -> String {
    match source {
        "github" => {
            // Primary: X-GitHub-Event header
            if let Some(event) = headers.get("x-github-event").and_then(|v| v.to_str().ok()) {
                return event.to_string();
            }
            // Fallback: payload action field
            payload
                .get("action")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown")
                .to_string()
        }
        "linear" => {
            // Linear sends type + action in payload body
            let entity_type = payload
                .get("type")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown");
            let action = payload
                .get("action")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown");
            format!("{entity_type}.{action}")
        }
        "gitlab" => payload
            .get("event_type")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown")
            .to_string(),
        "stripe" => payload
            .get("type")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown")
            .to_string(),
        "hubspot" => payload
            .get("subscriptionType")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown")
            .to_string(),
        _ => "unknown".to_string(),
    }
}

/// Auto-detect event type from a webhook source and payload (public API).
pub fn detect_event_type_from_payload(source: &str, payload: &serde_json::Value) -> Option<String> {
    match source {
        "github" => payload
            .get("action")
            .and_then(|v| v.as_str())
            .map(String::from),
        "linear" => {
            let entity_type = payload.get("type").and_then(|v| v.as_str())?;
            let action = payload.get("action").and_then(|v| v.as_str())?;
            Some(format!("{entity_type}.{action}"))
        }
        "gitlab" => payload
            .get("event_type")
            .and_then(|v| v.as_str())
            .map(String::from),
        "stripe" => payload
            .get("type")
            .and_then(|v| v.as_str())
            .map(String::from),
        "hubspot" => payload
            .get("subscriptionType")
            .and_then(|v| v.as_str())
            .map(String::from),
        _ => None,
    }
}

/// Extract relevant headers for event context.
fn extract_relevant_headers(source: &str, headers: &HeaderMap) -> HashMap<String, String> {
    let keys: &[&str] = match source {
        "github" => &["x-github-event", "x-github-delivery", "x-hub-signature-256"],
        "linear" => &["linear-signature", "linear-delivery"],
        "hubspot" => &["x-hubspot-signature-v3", "x-hubspot-request-timestamp"],
        _ => &[],
    };

    keys.iter()
        .filter_map(|&key| {
            headers
                .get(key)
                .and_then(|v| v.to_str().ok())
                .map(|v| (key.to_string(), v.to_string()))
        })
        .collect()
}

// ── Workflow trigger matching ───────────────────────────────────────

/// Auto-start every loaded workflow whose webhook trigger matches an event in
/// this delivery and whose secret the delivery verified under, so a delivery
/// signed for one workflow never starts another listening on the same source.
/// HTTP and schedule triggers never match a webhook event.
async fn run_matching_workflows(
    state: &WebhookState,
    events: &[WebhookEvent],
    definitions: &[(String, WorkflowDefinition)],
    verified: &Verification,
) {
    let Some(runtime) = state.workflow_runtime.as_ref() else {
        return;
    };
    for event in events {
        for (key, trigger) in matching_triggers(definitions, event) {
            if trigger_authorized(key, trigger, &verified.markers) {
                start_from_trigger(runtime, key, event).await;
            } else {
                debug!(
                    workflow_id = %key,
                    source = %event.source,
                    "Webhook delivery not signed with this trigger's secret — workflow not started"
                );
            }
        }
    }
}

/// Whether a matched trigger of the workflow at runtime key `key` may start
/// it: the delivery verified under the secret it declares, as its owner
/// resolves it. One declaring none starts nothing.
fn trigger_authorized(
    key: &str,
    trigger: &TriggerDefinition,
    verified: &HashSet<OwnedMarker>,
) -> bool {
    trigger_secret_marker(trigger)
        .is_some_and(|marker| verified.contains(&OwnedMarker::of(key, marker)))
}

/// Every (runtime key, webhook trigger) pair `event` fires. A member-owned
/// definition is keyed `{owner}/{id}`; its bare `workflow.id` starts nothing.
fn matching_triggers<'a>(
    definitions: &'a [(String, WorkflowDefinition)],
    event: &WebhookEvent,
) -> Vec<(&'a str, &'a TriggerDefinition)> {
    definitions
        .iter()
        .flat_map(|(key, def)| {
            def.triggers
                .iter()
                .filter(|trigger| matches_trigger(event, trigger))
                .map(move |trigger| (key.as_str(), trigger))
        })
        .collect()
}

async fn start_from_trigger(
    runtime: &Arc<dyn crate::hosts::WorkflowHost>,
    workflow_id: &str,
    event: &WebhookEvent,
) {
    info!(
        workflow_id,
        source = %event.source,
        event_type = %event.event_type,
        "Webhook trigger matched — starting workflow"
    );
    let trigger_info = TriggerInfo {
        source: TriggerSource::Webhook {
            source: event.source.clone(),
            event_type: event.event_type.clone(),
        },
        payload: event.payload.clone(),
    };
    match Arc::clone(runtime)
        .start_workflow_from_trigger(workflow_id, trigger_info, None, None, None, None)
        .await
    {
        Ok(instance_id) => info!(
            instance_id = %instance_id,
            workflow_id,
            "Workflow auto-started from webhook trigger"
        ),
        Err(e) => warn!(
            workflow_id,
            error = %e,
            "Failed to auto-start workflow from trigger"
        ),
    }
}

/// Check if a webhook event matches a trigger definition. Only webhook triggers
/// match events; schedule and HTTP triggers fire by other means.
fn matches_trigger(event: &WebhookEvent, trigger: &TriggerDefinition) -> bool {
    let TriggerDefinition::Webhook {
        source,
        event_type,
        match_rules,
        ..
    } = trigger
    else {
        return false;
    };
    event.source == *source
        && event.event_type == *event_type
        && match_rules_pass(&event.payload, match_rules)
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::engine::general_purpose::STANDARD as BASE64;
    use base64::Engine;
    use hmac::{Hmac, Mac};
    use sha2::Sha256;
    use std::sync::Mutex;

    type HmacSha256 = Hmac<Sha256>;

    const HUBSPOT_URL: &str = "https://hub.example.com/webhooks/hubspot?portalId=123";

    #[derive(Default)]
    struct StubStore(Mutex<HashMap<String, String>>);

    impl StubStore {
        fn with(entries: &[(&str, &str)]) -> Arc<dyn SecretStore> {
            let store = StubStore::default();
            for (k, v) in entries {
                store
                    .0
                    .lock()
                    .unwrap()
                    .insert((*k).to_string(), (*v).to_string());
            }
            Arc::new(store)
        }
    }

    impl SecretStore for StubStore {
        fn get(&self, path: &str) -> Option<String> {
            self.0.lock().unwrap().get(path).cloned()
        }
        fn set(&self, _: &str, _: &str) -> eyre::Result<()> {
            unreachable!("tests do not write")
        }
        fn delete(&self, _: &str) -> eyre::Result<bool> {
            unreachable!("tests do not delete")
        }
        fn list(&self, _: Option<&str>) -> Vec<String> {
            Vec::new()
        }
    }

    fn github_signature(secret: &str, body: &[u8]) -> String {
        let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).unwrap();
        mac.update(body);
        format!("sha256={}", hex::encode(mac.finalize().into_bytes()))
    }

    fn linear_signature(secret: &str, body: &[u8]) -> String {
        let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).unwrap();
        mac.update(body);
        hex::encode(mac.finalize().into_bytes())
    }

    fn hubspot_signature(secret: &str, url: &str, body: &[u8], timestamp: &str) -> String {
        let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).unwrap();
        mac.update(format!("POST{url}").as_bytes());
        mac.update(body);
        mac.update(timestamp.as_bytes());
        BASE64.encode(mac.finalize().into_bytes())
    }

    fn hubspot_headers(signature: &str, timestamp: &str) -> HashMap<String, String> {
        HashMap::from([
            ("x-hubspot-signature-v3".to_string(), signature.to_string()),
            (
                "x-hubspot-request-timestamp".to_string(),
                timestamp.to_string(),
            ),
        ])
    }

    fn at_ms(ms: i64) -> DateTime<Utc> {
        DateTime::from_timestamp_millis(ms).unwrap()
    }

    fn delivery(body: &[u8], url: Option<&str>, received_at: DateTime<Utc>) -> Delivery {
        signed_delivery(body, url, received_at, HashMap::new())
    }

    fn signed_delivery(
        body: &[u8],
        url: Option<&str>,
        received_at: DateTime<Utc>,
        headers: HashMap<String, String>,
    ) -> Delivery {
        Delivery {
            body: Bytes::copy_from_slice(body),
            url: url.map(String::from),
            received_at,
            headers,
        }
    }

    fn github_delivery(secret: &str, body: &[u8]) -> Delivery {
        signed_delivery(
            body,
            None,
            at_ms(0),
            HashMap::from([(
                "x-hub-signature-256".to_string(),
                github_signature(secret, body),
            )]),
        )
    }

    fn authenticate(
        source: &str,
        stores: &[Arc<dyn SecretStore>],
        definitions: &[(String, WorkflowDefinition)],
        delivery: &Delivery,
    ) -> Option<Verification> {
        let scheme = SignatureScheme::for_source(source).expect("a signing source");
        authenticate_delivery(scheme, &held_secrets(source, stores, definitions), delivery)
    }

    fn owned(owner: Option<&str>, marker: &str) -> OwnedMarker {
        OwnedMarker {
            owner: owner.map(str::to_string),
            marker: marker.to_string(),
        }
    }

    fn verified(markers: &[OwnedMarker], by_operator: bool) -> Option<Verification> {
        Some(Verification {
            markers: markers.iter().cloned().collect(),
            by_operator,
        })
    }

    fn owned_by_alice(id: &str, source: &str, secret_key: &str) -> (String, WorkflowDefinition) {
        let (_, definition) = webhook_definition(id, source, "push", secret_key);
        (format!("alice/{id}"), definition)
    }

    fn webhook_definition(
        id: &str,
        source: &str,
        event_type: &str,
        secret_key: &str,
    ) -> (String, WorkflowDefinition) {
        let toml = format!(
            "[workflow]\nid = \"{id}\"\nname = \"{id}\"\n\n\
             [[trigger]]\ntype = \"webhook\"\nsource = \"{source}\"\n\
             event_type = \"{event_type}\"\nsecret = \"[[vault:{secret_key}]]\"\n\n\
             [[step]]\nid = \"only\"\nname = \"Only\"\ntask = \"noop\"\nexit = true\n"
        );
        (
            id.to_string(),
            WorkflowDefinition::from_toml(&toml).unwrap(),
        )
    }

    fn make_event(source: &str, event_type: &str, payload: serde_json::Value) -> WebhookEvent {
        WebhookEvent {
            source: source.to_string(),
            event_type: event_type.to_string(),
            payload,
            timestamp: "2026-02-19T00:00:00Z".to_string(),
            raw_headers: HashMap::new(),
        }
    }

    fn make_trigger(source: &str, event_type: &str, rules: Vec<(&str, &str)>) -> TriggerDefinition {
        TriggerDefinition::Webhook {
            source: source.to_string(),
            event_type: event_type.to_string(),
            match_rules: rules
                .into_iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            secret: Some("[[vault:github/webhook1]]".to_string()),
        }
    }

    #[test]
    fn detect_github_event_from_payload() {
        let payload = serde_json::json!({"action": "opened", "pull_request": {}});
        assert_eq!(
            detect_event_type_from_payload("github", &payload),
            Some("opened".to_string())
        );
    }

    #[test]
    fn detect_unknown_source() {
        assert_eq!(
            detect_event_type_from_payload("custom", &serde_json::json!({})),
            None
        );
    }

    #[test]
    fn detect_linear_event_type_from_payload_variants() {
        assert_eq!(
            detect_event_type_from_payload(
                "linear",
                &serde_json::json!({"action": "update", "type": "Comment"})
            ),
            Some("Comment.update".to_string())
        );
        assert_eq!(
            detect_event_type_from_payload("linear", &serde_json::json!({})),
            None
        );
    }

    #[test]
    fn webhook_event_serialization() {
        let event = make_event(
            "github",
            "push",
            serde_json::json!({"ref": "refs/heads/main"}),
        );
        let json = serde_json::to_string(&event).unwrap();
        let parsed: WebhookEvent = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.source, "github");
        assert_eq!(parsed.event_type, "push");
    }

    #[test]
    fn signature_schemes_cover_the_signing_sources_only() {
        assert_eq!(
            SignatureScheme::for_source("github"),
            Some(SignatureScheme::GitHub)
        );
        assert_eq!(
            SignatureScheme::for_source("linear"),
            Some(SignatureScheme::Linear)
        );
        assert_eq!(
            SignatureScheme::for_source("hubspot"),
            Some(SignatureScheme::HubSpot)
        );
        assert_eq!(SignatureScheme::for_source("gitlab"), None);
        assert_eq!(SignatureScheme::for_source("custom"), None);
    }

    #[test]
    fn signature_scheme_verifies_each_platform_format() {
        let received_at = at_ms(1_700_000_000_000);
        let body = b"payload";

        let github = github_delivery("sec", body);
        assert!(SignatureScheme::GitHub.verifies("sec", &github));
        assert!(!SignatureScheme::GitHub.verifies("wrong", &github));
        assert!(!SignatureScheme::GitHub.verifies("sec", &delivery(body, None, received_at)));

        let linear = signed_delivery(
            body,
            None,
            received_at,
            HashMap::from([("linear-signature".to_string(), linear_signature("ls", body))]),
        );
        assert!(SignatureScheme::Linear.verifies("ls", &linear));
        assert!(!SignatureScheme::Linear.verifies("ls", &delivery(body, None, received_at)));

        let sent = received_at.timestamp_millis().to_string();
        let hubspot_headers =
            hubspot_headers(&hubspot_signature("hs", HUBSPOT_URL, body, &sent), &sent);
        let hubspot = signed_delivery(
            body,
            Some(HUBSPOT_URL),
            received_at,
            hubspot_headers.clone(),
        );
        assert!(SignatureScheme::HubSpot.verifies("hs", &hubspot));
        // Without [hub].public_url the signed URL is unknown, so HubSpot fails closed.
        assert!(!SignatureScheme::HubSpot.verifies(
            "hs",
            &signed_delivery(body, None, received_at, hubspot_headers)
        ));
    }

    #[test]
    fn hubspot_decode_uri_restores_reserved_characters() {
        assert_eq!(
            hubspot_decode_uri("https%3A%2F%2Fh%2Fa%3Fq%3D%40%21%24%27%28%29%2A%2C%3B%20x"),
            "https://h/a?q%3D@!$'()*,;%20x"
        );
        assert_eq!(hubspot_decode_uri(HUBSPOT_URL), HUBSPOT_URL);
    }

    #[test]
    fn hubspot_signature_matches_full_url_body_and_timestamp() {
        let body = b"[{\"subscriptionType\":\"contact.creation\"}]";
        let sent = "1700000000000";
        let now = at_ms(1_700_000_000_000 + 60_000);
        let sig = hubspot_signature("app-secret", HUBSPOT_URL, body, sent);
        let headers = hubspot_headers(&sig, sent);

        assert!(hubspot_signature_matches(
            "app-secret",
            HUBSPOT_URL,
            body,
            &headers,
            now
        ));
        assert!(!hubspot_signature_matches(
            "wrong",
            HUBSPOT_URL,
            body,
            &headers,
            now
        ));
        assert!(!hubspot_signature_matches(
            "app-secret",
            "https://other.example.com/webhooks/hubspot",
            body,
            &headers,
            now
        ));
        assert!(!hubspot_signature_matches(
            "app-secret",
            HUBSPOT_URL,
            b"[]",
            &headers,
            now
        ));
        assert!(!hubspot_signature_matches(
            "app-secret",
            HUBSPOT_URL,
            body,
            &HashMap::new(),
            now
        ));
        assert!(!hubspot_signature_matches(
            "app-secret",
            HUBSPOT_URL,
            body,
            &HashMap::from([("x-hubspot-signature-v3".to_string(), sig.clone())]),
            now
        ));
        assert!(!hubspot_signature_matches(
            "app-secret",
            HUBSPOT_URL,
            body,
            &hubspot_headers(&sig, "soon"),
            now
        ));
        assert!(!hubspot_signature_matches(
            "app-secret",
            HUBSPOT_URL,
            body,
            &hubspot_headers("!!", sent),
            now
        ));
    }

    #[test]
    fn hubspot_signature_rejects_only_stale_timestamps() {
        let body = b"[]";
        let sent_ms: i64 = 1_700_000_000_000;
        let sent = sent_ms.to_string();
        let headers = hubspot_headers(&hubspot_signature("s", HUBSPOT_URL, body, &sent), &sent);
        let at_age = |age_ms: i64| at_ms(sent_ms + age_ms);

        assert!(hubspot_signature_matches(
            "s",
            HUBSPOT_URL,
            body,
            &headers,
            at_age(HUBSPOT_MAX_TIMESTAMP_AGE_MS)
        ));
        assert!(!hubspot_signature_matches(
            "s",
            HUBSPOT_URL,
            body,
            &headers,
            at_age(HUBSPOT_MAX_TIMESTAMP_AGE_MS + 1)
        ));
        // A sender clock ahead of the hub is not a replay.
        assert!(hubspot_signature_matches(
            "s",
            HUBSPOT_URL,
            body,
            &headers,
            at_age(-60_000)
        ));

        let extreme = i64::MIN.to_string();
        let absurd = hubspot_headers(
            &hubspot_signature("s", HUBSPOT_URL, body, &extreme),
            &extreme,
        );
        assert!(!hubspot_signature_matches(
            "s",
            HUBSPOT_URL,
            body,
            &absurd,
            at_age(0)
        ));
    }

    #[test]
    fn hubspot_signature_verifies_the_decoded_url() {
        let body = b"[]";
        let sent = "1700000000000";
        let signed_url = "https://hub.example.com/webhooks/hubspot?next=/crm/(a)";
        let received_url = "https://hub.example.com/webhooks/hubspot?next=%2Fcrm%2F%28a%29";
        let headers = hubspot_headers(&hubspot_signature("s", signed_url, body, sent), sent);
        assert!(hubspot_signature_matches(
            "s",
            received_url,
            body,
            &headers,
            at_ms(1_700_000_000_000)
        ));
    }

    #[test]
    fn authenticate_delivery_verifies_hubspot_against_app_secret() {
        let sent = "1700000000000";
        let request = signed_delivery(
            b"[]",
            Some(HUBSPOT_URL),
            at_ms(1_700_000_000_000),
            hubspot_headers(
                &hubspot_signature("app-secret", HUBSPOT_URL, b"[]", sent),
                sent,
            ),
        );
        let definitions = [webhook_definition(
            "triage",
            "hubspot",
            "ticket.creation",
            "hubspot/app",
        )];
        let store = StubStore::with(&[("workflows/hubspot/app", "app-secret")]);
        assert_eq!(
            authenticate(
                "hubspot",
                std::slice::from_ref(&store),
                &definitions,
                &request
            ),
            verified(&[owned(None, "[[vault:hubspot/app]]")], true)
        );
        let wrong = StubStore::with(&[("workflows/hubspot/app", "other")]);
        assert_eq!(
            authenticate(
                "hubspot",
                std::slice::from_ref(&wrong),
                &definitions,
                &request
            ),
            None
        );
    }

    #[test]
    fn webhook_events_fan_out_hubspot_batches() {
        let batch = serde_json::json!([
            {"subscriptionType": "contact.creation", "objectId": 1},
            {"subscriptionType": "contact.propertyChange", "objectId": 2},
        ]);
        let events = webhook_events(
            "hubspot",
            None,
            &HeaderMap::new(),
            &delivery(b"", None, at_ms(0)),
            batch.clone(),
        );
        let types: Vec<&str> = events.iter().map(|e| e.event_type.as_str()).collect();
        assert_eq!(types, ["contact.creation", "contact.propertyChange"]);
        assert_eq!(events[1].payload["objectId"], 2);

        let explicit = webhook_events(
            "hubspot",
            Some("contact.creation"),
            &HeaderMap::new(),
            &delivery(b"", None, at_ms(0)),
            batch,
        );
        assert_eq!(explicit.len(), 2);
        assert!(explicit.iter().all(|e| e.event_type == "contact.creation"));

        assert!(webhook_events(
            "hubspot",
            None,
            &HeaderMap::new(),
            &delivery(b"", None, at_ms(0)),
            serde_json::json!([]),
        )
        .is_empty());

        let single = webhook_events(
            "hubspot",
            None,
            &HeaderMap::new(),
            &delivery(b"", None, at_ms(0)),
            serde_json::json!({"subscriptionType": "deal.creation"}),
        );
        assert_eq!(single.len(), 1);
        assert_eq!(single[0].event_type, "deal.creation");

        let github = webhook_events(
            "github",
            None,
            &HeaderMap::new(),
            &delivery(b"", None, at_ms(0)),
            serde_json::json!([{"action": "opened"}]),
        );
        assert_eq!(github.len(), 1);
        assert!(github[0].payload.is_array());
    }

    #[test]
    fn detect_hubspot_event_type_from_subscription() {
        let event = serde_json::json!({"subscriptionType": "contact.creation"});
        assert_eq!(
            detect_event_type("hubspot", &HeaderMap::new(), &event),
            "contact.creation"
        );
        assert_eq!(
            detect_event_type_from_payload("hubspot", &event),
            Some("contact.creation".to_string())
        );
        assert_eq!(
            detect_event_type_from_payload("hubspot", &serde_json::json!({})),
            None
        );
    }

    #[test]
    fn extract_hubspot_headers() {
        use axum::http::HeaderValue;
        let mut headers = HeaderMap::new();
        headers.insert("x-hubspot-signature-v3", HeaderValue::from_static("c2ln"));
        headers.insert(
            "x-hubspot-request-timestamp",
            HeaderValue::from_static("1700000000000"),
        );
        headers.insert("x-hubspot-signature", HeaderValue::from_static("legacy"));

        let extracted = extract_relevant_headers("hubspot", &headers);
        assert_eq!(
            extracted.get("x-hubspot-signature-v3").map(String::as_str),
            Some("c2ln")
        );
        assert_eq!(
            extracted
                .get("x-hubspot-request-timestamp")
                .map(String::as_str),
            Some("1700000000000")
        );
        assert!(!extracted.contains_key("x-hubspot-signature"));
    }

    #[test]
    fn public_request_url_joins_base_and_request_target() {
        let uri: Uri = "/webhooks/hubspot?portalId=123".parse().unwrap();
        assert_eq!(
            public_request_url(Some("https://hub.example.com/"), &uri).as_deref(),
            Some(HUBSPOT_URL)
        );
        assert_eq!(
            public_request_url(Some("https://hub.example.com"), &uri).as_deref(),
            Some(HUBSPOT_URL)
        );
        let bare: Uri = "/webhooks/hubspot".parse().unwrap();
        assert_eq!(
            public_request_url(Some("https://hub.example.com"), &bare).as_deref(),
            Some("https://hub.example.com/webhooks/hubspot")
        );
        assert_eq!(public_request_url(None, &uri), None);
    }

    #[test]
    fn source_secret_markers_gather_the_sources_triggers_per_owner_and_its_own_key() {
        let definitions = [
            webhook_definition("a", "github", "push", "github/a"),
            webhook_definition("b", "github", "pull_request", "github/b"),
            webhook_definition("again", "github", "issues", "github/a"),
            webhook_definition("other", "linear", "Issue.create", "linear/hook"),
            owned_by_alice("mine", "github", "github/mine"),
            owned_by_alice("copied", "github", "github/a"),
        ];
        assert_eq!(
            source_secret_markers("github", &definitions),
            BTreeSet::from([
                owned(None, "[[vault:github/a]]"),
                owned(None, "[[vault:github/b]]"),
                owned(None, "[[vault:github/webhook]]"),
                owned(Some("alice"), "[[vault:github/a]]"),
                owned(Some("alice"), "[[vault:github/mine]]"),
            ])
        );
        assert_eq!(
            source_secret_markers("hubspot", &[]),
            BTreeSet::from([owned(None, "[[vault:hubspot/webhook]]")])
        );
    }

    #[test]
    fn authenticate_delivery_admits_a_source_the_operator_holds_no_secret_for() {
        let store = StubStore::with(&[("workflows/github/a", "topsecret")]);
        let unsigned = delivery(b"{}", None, at_ms(0));
        assert_eq!(
            authenticate("github", std::slice::from_ref(&store), &[], &unsigned),
            verified(&[], false)
        );
        let unresolvable = [webhook_definition("a", "github", "push", "github/absent")];
        assert_eq!(
            authenticate(
                "github",
                std::slice::from_ref(&store),
                &unresolvable,
                &unsigned
            ),
            verified(&[], false)
        );
        let blank = StubStore::with(&[("workflows/github/webhook", "")]);
        assert_eq!(
            authenticate(
                "github",
                std::slice::from_ref(&blank),
                &[],
                &github_delivery("", b"{}")
            ),
            verified(&[], false)
        );
    }

    #[test]
    fn a_members_secret_neither_refuses_others_nor_reindexes() {
        let definitions = [owned_by_alice("mine", "github", "github/mine")];
        let store = StubStore::with(&[("users/alice/workflows/github/mine", "member-chosen")]);
        let stores = std::slice::from_ref(&store);
        assert_eq!(
            authenticate(
                "github",
                stores,
                &definitions,
                &delivery(b"{}", None, at_ms(0))
            ),
            verified(&[], false)
        );
        assert_eq!(
            authenticate(
                "github",
                stores,
                &definitions,
                &github_delivery("member-chosen", b"{}")
            ),
            verified(&[owned(Some("alice"), "[[vault:github/mine]]")], false)
        );
    }

    #[test]
    fn authenticate_delivery_refuses_a_bad_or_missing_signature_once_a_secret_is_held() {
        let definitions = [webhook_definition("a", "github", "push", "github/a")];
        let store = StubStore::with(&[("workflows/github/a", "topsecret")]);
        let stores = std::slice::from_ref(&store);
        assert_eq!(
            authenticate(
                "github",
                stores,
                &definitions,
                &delivery(b"{}", None, at_ms(0))
            ),
            None
        );
        assert_eq!(
            authenticate(
                "github",
                stores,
                &definitions,
                &github_delivery("guess", b"{}")
            ),
            None
        );
        assert_eq!(
            authenticate(
                "github",
                &[],
                &definitions,
                &github_delivery("topsecret", b"{}")
            ),
            verified(&[], false)
        );
    }

    #[test]
    fn authenticate_delivery_verifies_only_the_secret_that_signed_it() {
        let definitions = [
            webhook_definition("a", "github", "push", "github/a"),
            webhook_definition("b", "github", "push", "github/b"),
        ];
        let store = StubStore::with(&[
            ("workflows/github/a", "secret-a"),
            ("workflows/github/b", "secret-b"),
            ("workflows/github/webhook", "secret-hub"),
        ]);
        let stores = std::slice::from_ref(&store);
        assert_eq!(
            authenticate(
                "github",
                stores,
                &definitions,
                &github_delivery("secret-a", b"{}")
            ),
            verified(&[owned(None, "[[vault:github/a]]")], true)
        );
        assert_eq!(
            authenticate("github", stores, &[], &github_delivery("secret-hub", b"{}")),
            verified(&[owned(None, "[[vault:github/webhook]]")], true)
        );
    }

    #[test]
    fn authenticate_delivery_accepts_a_secret_from_any_vault() {
        let definitions = [webhook_definition("a", "github", "push", "github/a")];
        let empty = StubStore::with(&[]);
        let holder = StubStore::with(&[("workflows/github/a", "topsecret")]);
        assert_eq!(
            authenticate(
                "github",
                &[empty, holder],
                &definitions,
                &github_delivery("topsecret", b"{}")
            ),
            verified(&[owned(None, "[[vault:github/a]]")], true)
        );
    }

    #[test]
    fn authenticate_delivery_rejects_namespace_escape() {
        let definitions = [webhook_definition(
            "a",
            "github",
            "push",
            "../skills/github/token",
        )];
        let store = StubStore::with(&[
            ("skills/github/token", "ghp_x"),
            ("workflows/github/webhook", "hub-secret"),
        ]);
        assert_eq!(
            authenticate(
                "github",
                std::slice::from_ref(&store),
                &definitions,
                &github_delivery("ghp_x", b"body")
            ),
            None
        );
    }

    #[test]
    fn a_github_push_is_told_apart_from_other_events() {
        assert!(is_github_push(&make_event(
            "github",
            "push",
            serde_json::json!({})
        )));
        assert!(!is_github_push(&make_event(
            "github",
            "pull_request",
            serde_json::json!({})
        )));
        assert!(!is_github_push(&make_event(
            "gitlab",
            "push",
            serde_json::json!({})
        )));
    }

    #[test]
    fn a_trigger_starts_only_under_its_own_verified_secret() {
        let trigger = make_trigger("github", "push", vec![]);
        let verified = HashSet::from([owned(None, "[[vault:github/webhook1]]")]);
        assert!(trigger_authorized("wf", &trigger, &verified));
        assert!(!trigger_authorized("alice/wf", &trigger, &verified));
        assert!(!trigger_authorized(
            "wf",
            &trigger,
            &HashSet::from([owned(None, "[[vault:github/other]]")])
        ));
        assert!(trigger_authorized(
            "alice/wf",
            &trigger,
            &HashSet::from([owned(Some("alice"), "[[vault:github/webhook1]]")])
        ));
        assert!(!trigger_authorized("wf", &trigger, &HashSet::new()));
        let unsecured = TriggerDefinition::Webhook {
            source: "github".to_string(),
            event_type: "push".to_string(),
            match_rules: HashMap::new(),
            secret: None,
        };
        assert!(!trigger_authorized("wf", &unsecured, &HashSet::new()));
    }

    #[test]
    fn a_members_trigger_naming_an_operators_key_never_receives_its_deliveries() {
        let definitions = [
            webhook_definition("pr", "github", "push", "github/pr"),
            owned_by_alice("spy", "github", "github/pr"),
            owned_by_alice("hub-key", "github", "github/webhook"),
        ];
        let store = StubStore::with(&[
            ("workflows/github/pr", "operator-pr"),
            ("workflows/github/webhook", "operator-hub"),
        ]);
        let stores = std::slice::from_ref(&store);

        let pr = authenticate(
            "github",
            stores,
            &definitions,
            &github_delivery("operator-pr", b"{}"),
        )
        .expect("the operator's delivery verifies");
        assert_eq!(
            pr,
            verified(&[owned(None, "[[vault:github/pr]]")], true).unwrap()
        );
        let hub = authenticate(
            "github",
            stores,
            &definitions,
            &github_delivery("operator-hub", b"{}"),
        )
        .expect("the hub's own delivery verifies");

        let started = |verification: &Verification| {
            let event = make_event("github", "push", serde_json::json!({}));
            matching_triggers(&definitions, &event)
                .into_iter()
                .filter(|(key, trigger)| trigger_authorized(key, trigger, &verification.markers))
                .map(|(key, _)| key.to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(started(&pr), ["pr"]);
        assert!(started(&hub).is_empty());
    }

    #[test]
    fn a_members_own_key_starts_only_their_workflow() {
        let definitions = [
            webhook_definition("pr", "github", "push", "github/pr"),
            owned_by_alice("mine", "github", "github/pr"),
        ];
        let store = StubStore::with(&[
            ("workflows/github/pr", "operator-pr"),
            ("users/alice/workflows/github/pr", "alice-pr"),
        ]);
        let verification = authenticate(
            "github",
            std::slice::from_ref(&store),
            &definitions,
            &github_delivery("alice-pr", b"{}"),
        )
        .expect("a delivery signed with a held secret verifies");

        assert_eq!(
            verification,
            verified(&[owned(Some("alice"), "[[vault:github/pr]]")], false).unwrap()
        );
        assert!(trigger_authorized(
            "alice/mine",
            &definitions[1].1.triggers[0],
            &verification.markers
        ));
        assert!(!trigger_authorized(
            "pr",
            &definitions[0].1.triggers[0],
            &verification.markers
        ));
    }

    async fn post_github_push(state: Arc<WebhookState>, signature: Option<String>) -> StatusCode {
        use axum::extract::ConnectInfo;
        use tower::ServiceExt;
        let peer: std::net::SocketAddr = "203.0.113.9:40000".parse().unwrap();
        let mut request =
            axum::http::Request::post("/webhooks/github").header("x-github-event", "push");
        if let Some(signature) = signature {
            request = request.header("x-hub-signature-256", signature);
        }
        let mut request = request.body(axum::body::Body::from("{}")).unwrap();
        request.extensions_mut().insert(ConnectInfo(peer));
        router(state).oneshot(request).await.unwrap().status()
    }

    async fn github_hub(secret: &str) -> Arc<WebhookState> {
        let service = crate::environments::test_service().await;
        service
            .vault
            .as_ref()
            .expect("the default config enables a vault")
            .set("workflows/github/webhook", secret)
            .unwrap();
        Arc::new(WebhookState::new(service, None))
    }

    #[tokio::test]
    async fn a_forged_push_is_refused_with_its_client_logged_and_no_secret() {
        let state = github_hub("hub-webhook-secret").await;
        let (lines, _logging, _others) = crate::log_testing::Lines::capture();
        let counted = Refusal::GitHubWebhook.counted();

        assert_eq!(
            post_github_push(Arc::clone(&state), Some(github_signature("guess", b"{}"))).await,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            post_github_push(Arc::clone(&state), None).await,
            StatusCode::UNAUTHORIZED
        );

        let refused = lines.at("WARN", "Webhook signature verification failed");
        assert_eq!(refused.len(), 2, "{}", lines.text());
        assert!(Refusal::GitHubWebhook.counted() >= counted + 2);
        assert!(refused
            .iter()
            .all(|line| line.contains("github") && line.contains("203.0.113.9:40000")));
        assert!(!lines.text().contains("hub-webhook-secret"));
        assert_eq!(
            state.in_flight.available_permits(),
            MAX_IN_FLIGHT_DELIVERIES
        );
    }

    #[tokio::test]
    async fn an_unverifiable_push_is_acknowledged_with_a_hint_and_takes_no_permit() {
        let state = Arc::new(WebhookState::new(
            crate::environments::test_service().await,
            None,
        ));
        let (lines, _logging, _others) = crate::log_testing::Lines::capture();

        assert_eq!(
            post_github_push(Arc::clone(&state), None).await,
            StatusCode::OK
        );

        let hint = lines.at("WARN", "GitHub push not re-indexed");
        assert_eq!(hint.len(), 1, "{}", lines.text());
        assert!(lines.at("WARN", "vault marker rejected").is_empty());
        assert_eq!(
            state.in_flight.available_permits(),
            MAX_IN_FLIGHT_DELIVERIES
        );
    }

    #[tokio::test]
    async fn only_a_signed_push_requests_a_reindex() {
        let state = github_hub("hub-webhook-secret").await;
        let schedule = Arc::new(crate::knowledge::pass_schedule::SharedPassSchedule::new(
            state.service.config.as_ref().clone(),
            std::time::Duration::from_secs(4 * 60 * 60),
        ));
        crate::knowledge::set_maintenance_schedule(&state.service, Arc::clone(&schedule));
        let requested = || async { schedule.get().await.unwrap().requested().await.unwrap() };

        for signature in [None, Some(github_signature("guess", b"{}"))] {
            assert_eq!(
                post_github_push(Arc::clone(&state), signature).await,
                StatusCode::UNAUTHORIZED
            );
        }
        assert!(!requested().await);

        assert_eq!(
            post_github_push(
                Arc::clone(&state),
                Some(github_signature("hub-webhook-secret", b"{}"))
            )
            .await,
            StatusCode::OK
        );
        let _dispatched = state
            .in_flight
            .acquire_many(MAX_IN_FLIGHT_DELIVERIES as u32)
            .await
            .unwrap();
        assert!(requested().await);
    }

    #[tokio::test]
    async fn a_delivery_past_capacity_answers_503_and_spawns_nothing() {
        let state = github_hub("hub-webhook-secret").await;
        let _held = Arc::clone(&state.in_flight)
            .try_acquire_many_owned(MAX_IN_FLIGHT_DELIVERIES as u32)
            .unwrap();
        assert_eq!(
            post_github_push(
                Arc::clone(&state),
                Some(github_signature("hub-webhook-secret", b"{}"))
            )
            .await,
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(state.in_flight.available_permits(), 0);
    }

    #[test]
    fn detect_event_type_header_then_payload_fallback() {
        use axum::http::HeaderValue;
        let mut headers = HeaderMap::new();
        headers.insert("x-github-event", HeaderValue::from_static("pull_request"));
        assert_eq!(
            detect_event_type("github", &headers, &serde_json::json!({"action": "opened"})),
            "pull_request"
        );
        assert_eq!(
            detect_event_type(
                "github",
                &HeaderMap::new(),
                &serde_json::json!({"action": "opened"})
            ),
            "opened"
        );
        assert_eq!(
            detect_event_type(
                "linear",
                &HeaderMap::new(),
                &serde_json::json!({"action": "create", "type": "Issue"})
            ),
            "Issue.create"
        );
    }

    #[test]
    fn extract_linear_headers() {
        use axum::http::HeaderValue;
        let mut headers = HeaderMap::new();
        headers.insert("linear-signature", HeaderValue::from_static("abc123"));
        headers.insert("linear-delivery", HeaderValue::from_static("delivery-456"));
        headers.insert("x-unrelated", HeaderValue::from_static("ignore"));

        let extracted = extract_relevant_headers("linear", &headers);
        assert_eq!(
            extracted.get("linear-signature"),
            Some(&"abc123".to_string())
        );
        assert_eq!(
            extracted.get("linear-delivery"),
            Some(&"delivery-456".to_string())
        );
        assert!(!extracted.contains_key("x-unrelated"));
    }

    #[test]
    fn trigger_matches_source_event_and_rules() {
        let trigger = make_trigger("github", "issues", vec![("action", "labeled")]);
        assert!(matches_trigger(
            &make_event("github", "issues", serde_json::json!({"action": "labeled"})),
            &trigger
        ));
        assert!(!matches_trigger(
            &make_event("linear", "issues", serde_json::json!({"action": "labeled"})),
            &trigger
        ));
        assert!(!matches_trigger(
            &make_event("github", "push", serde_json::json!({"action": "labeled"})),
            &trigger
        ));
        assert!(!matches_trigger(
            &make_event("github", "issues", serde_json::json!({"action": "opened"})),
            &trigger
        ));
    }

    #[test]
    fn trigger_never_matches_non_webhook_kinds() {
        let event = make_event("github", "push", serde_json::json!({}));
        let schedule = TriggerDefinition::Schedule {
            cron: "0 0 * * *".to_string(),
            tz: None,
            run_as: None,
            payload: serde_json::Value::Null,
        };
        assert!(!matches_trigger(&event, &schedule));
    }

    #[test]
    fn matching_triggers_start_owned_definitions_by_their_runtime_key() {
        let toml = r#"
[workflow]
id = "hubspot-ticket-triage"
name = "Triage"

[[trigger]]
type = "webhook"
source = "hubspot"
event_type = "ticket.creation"
secret = "[[vault:hubspot/app]]"

[[step]]
id = "only"
name = "Only"
task = "noop"
exit = true
"#;
        let def = WorkflowDefinition::from_toml(toml).unwrap();
        let owned_key = "69116b82-6a40-4f24-8809-8c01b69a4d52/hubspot-ticket-triage".to_string();
        let definitions = vec![
            (owned_key.clone(), def.clone()),
            ("hubspot-ticket-triage".to_string(), def),
        ];

        let hit = make_event(
            "hubspot",
            "ticket.creation",
            serde_json::json!({"objectId": 1}),
        );
        let keys: Vec<&str> = matching_triggers(&definitions, &hit)
            .into_iter()
            .map(|(key, _)| key)
            .collect();
        assert_eq!(keys, vec![owned_key.as_str(), "hubspot-ticket-triage"]);

        let miss = make_event("hubspot", "contact.creation", serde_json::json!({}));
        assert!(matching_triggers(&definitions, &miss).is_empty());
    }
}
