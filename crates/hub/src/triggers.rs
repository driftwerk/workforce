//! HTTP trigger receiver: `POST /triggers/{path}` authenticates a caller and
//! starts the workflow the path resolves to, either streaming its progress
//! back (SSE) or returning the instance id and running it detached.
//!
//! A trigger answers on a minted path (`t.{hex}`), which is unaffected by who
//! owns the workflow, and on the owner-derived path it has always answered on
//! — bare `{trigger_id}` for a system definition, `{owner}/{trigger_id}` for a
//! member one. The two forms are structurally disjoint, so one index resolves
//! both; the `form` log field records which one a caller used.
//!
//! Authentication is verified before any workflow work begins; every failure
//! mode returns first, and an unknown path answers exactly as a refused
//! credential does so the response reveals no trigger paths. Shared
//! matching/secret primitives live in [`crate::trigger_auth`] so this path and
//! the webhook path do not diverge.

use std::borrow::Cow;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use tokio::sync::broadcast;
use tracing::{info, warn};

use workforce_orchestrator::workflow::definition::{
    HttpResponseMode, TriggerAuth, TriggerDefinition,
};
use workforce_orchestrator::workflow::instance::{TriggerInfo, TriggerSource};

use crate::hub_core::workflows::WorkflowStreamEvent;
use crate::serve::AgentService;
use crate::trigger_auth::{
    any_vault_secret_satisfies, hmac_sha256_header_matches, match_rules_pass, secrets_match,
    trigger_secret_stores, PeerAddr,
};
use crate::trigger_oidc::{resolve_run_as, OidcVerifier};
use crate::workflow_runtime::{owner_of_key, trigger_path_form};

/// State for the HTTP trigger router.
pub struct TriggerHttpState {
    pub service: Arc<AgentService>,
    pub runtime: Arc<dyn crate::hosts::WorkflowHost>,
    pub oidc: Arc<OidcVerifier>,
}

/// Build the HTTP trigger receiver router.
pub fn router(state: Arc<TriggerHttpState>) -> Router {
    crate::gateway::secured(
        Router::new()
            // One wildcard resolves all three forms — minted `/triggers/t.{hex}`,
            // bare `/triggers/{id}` and owner-namespaced `/triggers/{owner}/{id}`.
            // A second, more specific route would put the compatibility guarantee
            // at the mercy of routing precedence.
            .route("/triggers/{*id}", post(receive_trigger))
            .with_state(state),
        crate::trigger_auth::DELIVERY_BODY_LIMIT,
    )
}

async fn receive_trigger(
    State(state): State<Arc<TriggerHttpState>>,
    Path(id): Path<String>,
    peer: PeerAddr,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Some((workflow_id, trigger)) = state.runtime.resolve_http_trigger(&id).await else {
        warn!(trigger_path = %id, client = %peer, "HTTP trigger refused: unknown trigger");
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let TriggerDefinition::Http {
        auth,
        match_rules,
        response,
        ..
    } = trigger
    else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };

    let owner = owner_of_key(&workflow_id);
    let run_as = match authenticate(&state, owner, &auth, &headers, &body).await {
        Ok(run_as) => run_as,
        Err(status) => {
            warn!(trigger_path = %id, workflow_id = %workflow_id, client = %peer,
                  "HTTP trigger refused: authentication failed");
            return status.into_response();
        }
    };

    let payload: serde_json::Value = serde_json::from_slice(&body)
        .unwrap_or_else(|_| serde_json::json!({"raw": String::from_utf8_lossy(&body).to_string()}));
    if !match_rules_pass(&payload, &match_rules) {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            "trigger match rules not satisfied",
        )
            .into_response();
    }

    let trigger_info = TriggerInfo {
        source: TriggerSource::Http { id: id.clone() },
        payload,
    };

    info!(trigger_path = %id, form = %trigger_path_form(&id), workflow_id = %workflow_id,
          "HTTP trigger fired");

    match response {
        HttpResponseMode::FireForget => match Arc::clone(&state.runtime)
            .start_workflow_from_trigger(&workflow_id, trigger_info, None, None, None, run_as)
            .await
        {
            Ok(instance_id) => (
                StatusCode::ACCEPTED,
                Json(serde_json::json!({ "instance_id": instance_id })),
            )
                .into_response(),
            Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
        },
        HttpResponseMode::Streaming => match Arc::clone(&state.runtime)
            .start_workflow_streaming(&workflow_id, trigger_info, run_as)
            .await
        {
            Ok((_instance_id, rx)) => sse_response(rx),
            Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
        },
    }
}

/// Authenticate the caller per the trigger's auth mode, a vault-backed secret
/// resolving only where the workflow's `owner` (`None` = system) may read.
/// Returns the identity to run the workflow as (only OIDC with
/// `run_as_caller` yields one), or the status to return on failure.
async fn authenticate(
    state: &TriggerHttpState,
    owner: Option<&str>,
    auth: &TriggerAuth,
    headers: &HeaderMap,
    body: &[u8],
) -> Result<Option<String>, StatusCode> {
    let stores = trigger_secret_stores(&state.service);
    match auth {
        TriggerAuth::Bearer { token } => {
            let presented = bearer_token(headers).ok_or(StatusCode::UNAUTHORIZED)?;
            verified(any_vault_secret_satisfies(
                &stores,
                owner,
                token,
                |secret| secrets_match(&presented, secret),
            ))
            .map(|()| None)
        }
        TriggerAuth::Hmac {
            secret,
            max_age_secs,
        } => {
            let sig = signature_header(headers).ok_or(StatusCode::UNAUTHORIZED)?;
            let message = signed_message(*max_age_secs, headers, body, Utc::now())
                .ok_or(StatusCode::UNAUTHORIZED)?;
            verified(any_vault_secret_satisfies(&stores, owner, secret, |s| {
                hmac_sha256_header_matches(s, &message, &sig)
            }))
            .map(|()| None)
        }
        TriggerAuth::Oidc(oidc) => {
            let token = bearer_token(headers).ok_or(StatusCode::UNAUTHORIZED)?;
            let caller = state
                .oidc
                .verify(&token, oidc)
                .await
                .ok_or(StatusCode::UNAUTHORIZED)?;
            if !oidc.run_as_caller {
                return Ok(None);
            }
            let run_as = state
                .service
                .identity_store
                .read()
                .clone()
                .and_then(|store| resolve_run_as(store.as_ref(), &caller));
            Ok(run_as)
        }
    }
}

fn verified(ok: bool) -> Result<(), StatusCode> {
    ok.then_some(()).ok_or(StatusCode::UNAUTHORIZED)
}

/// The `Authorization: Bearer <token>` value, if present.
fn bearer_token(headers: &HeaderMap) -> Option<String> {
    headers
        .get(axum::http::header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")
        .map(str::to_string)
}

/// What an HMAC trigger's signature covers: the raw body, or with a replay
/// window `{timestamp}.{body}`, where the `X-Signature-Timestamp` header is
/// unix seconds within `max_age_secs` of `now` in either direction. `None`
/// when the window is set and the timestamp is absent, malformed or outside it.
fn signed_message<'a>(
    max_age_secs: Option<u64>,
    headers: &HeaderMap,
    body: &'a [u8],
    now: DateTime<Utc>,
) -> Option<Cow<'a, [u8]>> {
    let Some(max_age_secs) = max_age_secs else {
        return Some(Cow::Borrowed(body));
    };
    let timestamp = headers.get("x-signature-timestamp")?.to_str().ok()?;
    let sent_secs = timestamp.parse::<i64>().ok()?;
    (now.timestamp().abs_diff(sent_secs) <= max_age_secs)
        .then(|| Cow::Owned([timestamp.as_bytes(), b".", body].concat()))
}

/// The `X-Signature-256: sha256=<hex>` header value, if present.
fn signature_header(headers: &HeaderMap) -> Option<String> {
    headers
        .get("x-signature-256")?
        .to_str()
        .ok()
        .map(str::to_string)
}

/// Stream workflow events to the caller as Server-Sent Events, ending the
/// stream once a terminal event is delivered. A client disconnect ends the
/// stream only — the workflow continues to completion.
fn sse_response(rx: broadcast::Receiver<WorkflowStreamEvent>) -> Response {
    let stream = futures::stream::unfold(Some(rx), |state| async move {
        let mut rx = state?;
        loop {
            match rx.recv().await {
                Ok(event) => {
                    let terminal = matches!(
                        event,
                        WorkflowStreamEvent::Completed { .. } | WorkflowStreamEvent::Failed { .. }
                    );
                    let next = if terminal { None } else { Some(rx) };
                    return Some((
                        Ok::<Event, std::convert::Infallible>(sse_event(&event)),
                        next,
                    ));
                }
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => return None,
            }
        }
    });
    Sse::new(stream)
        .keep_alive(KeepAlive::default())
        .into_response()
}

fn sse_event(event: &WorkflowStreamEvent) -> Event {
    let name = match event {
        WorkflowStreamEvent::StepStarted { .. } => "step_started",
        WorkflowStreamEvent::StepCompleted { .. } => "step_completed",
        WorkflowStreamEvent::Completed { .. } => "completed",
        WorkflowStreamEvent::Failed { .. } => "failed",
    };
    Event::default()
        .event(name)
        .json_data(event)
        .unwrap_or_else(|_| Event::default().event(name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    const NOW_SECS: i64 = 1_700_000_000;

    fn at(secs: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(secs, 0).unwrap()
    }

    fn stamped(timestamp: &'static str) -> HeaderMap {
        HeaderMap::from_iter([(
            axum::http::HeaderName::from_static("x-signature-timestamp"),
            HeaderValue::from_static(timestamp),
        )])
    }

    #[test]
    fn without_a_window_the_signature_covers_the_body_alone() {
        assert_eq!(
            signed_message(None, &stamped("1"), b"body", at(NOW_SECS)).as_deref(),
            Some(b"body".as_slice())
        );
        assert_eq!(
            signed_message(None, &HeaderMap::new(), b"body", at(NOW_SECS)).as_deref(),
            Some(b"body".as_slice())
        );
    }

    #[test]
    fn a_window_signs_the_timestamp_with_the_body() {
        assert_eq!(
            signed_message(Some(300), &stamped("1700000000"), b"body", at(NOW_SECS)).as_deref(),
            Some(b"1700000000.body".as_slice())
        );
    }

    #[test]
    fn a_window_admits_skew_up_to_its_bound_either_way() {
        let headers = stamped("1700000000");
        let within = |now: i64| signed_message(Some(300), &headers, b"", at(now)).is_some();
        assert!(within(NOW_SECS + 300));
        assert!(within(NOW_SECS - 300));
        assert!(!within(NOW_SECS + 301));
        assert!(!within(NOW_SECS - 301));
    }

    #[test]
    fn a_window_refuses_a_missing_or_malformed_timestamp() {
        let now = at(NOW_SECS);
        assert!(signed_message(Some(300), &HeaderMap::new(), b"", now).is_none());
        assert!(signed_message(Some(300), &stamped("soon"), b"", now).is_none());
        assert!(signed_message(Some(300), &stamped("1700000000000"), b"", now).is_none());
        assert!(
            signed_message(Some(u64::MAX), &stamped("-9223372036854775808"), b"", now).is_some()
        );
    }

    #[test]
    fn a_windowed_signature_does_not_verify_the_body_alone() {
        let body = b"{}";
        let headers = stamped("1700000000");
        let message = signed_message(Some(60), &headers, body, at(NOW_SECS)).unwrap();
        let body_only = format!("sha256={}", hmac_hex("k", body));
        let windowed = format!("sha256={}", hmac_hex("k", &message));
        assert!(!hmac_sha256_header_matches("k", &message, &body_only));
        assert!(hmac_sha256_header_matches("k", &message, &windowed));
    }

    fn hmac_hex(secret: &str, message: &[u8]) -> String {
        use hmac::{Hmac, Mac};
        let mut mac = Hmac::<sha2::Sha256>::new_from_slice(secret.as_bytes()).unwrap();
        mac.update(message);
        hex::encode(mac.finalize().into_bytes())
    }
}
