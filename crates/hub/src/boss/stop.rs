//! The person's stop of all their bosses' conversations (DW-868 §8): every
//! one they have pauses, each turn running is cut wherever it runs, and
//! each one made while it lasts starts paused, until they let them go on.
//! Kept where every replica reads it, and only ever the caller's own.
//!
//! - `GET /api/desk/boss/stop`: whether the person has stopped them all,
//!   and since when.
//! - `PUT /api/desk/boss/stop` `{ "stopped": bool }`: stops them all, or
//!   lets them go on, waking each for what waited.

use std::sync::Arc;

use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::json;

use super::conversation::stop_all;
use super::Bosses;
use crate::desk_crew::CrewHub;
use crate::gateway::{resolve_caller_context, AuthFailure, GatewayState};

struct Routes {
    state: Arc<GatewayState>,
    crew: Arc<CrewHub>,
}

type S = State<Arc<Routes>>;

#[derive(Deserialize)]
struct TokenQuery {
    token: Option<String>,
}

#[derive(Deserialize)]
struct Stopping {
    stopped: bool,
}

/// The stop's routes.
pub(crate) fn routes(state: Arc<GatewayState>, crew: Arc<CrewHub>) -> Router {
    Router::new()
        .route("/api/desk/boss/stop", get(stop_of).put(stop))
        .with_state(Arc::new(Routes { state, crew }))
}

fn refusal(status: StatusCode, error: &str) -> Response {
    (status, Json(json!({ "error": error }))).into_response()
}

/// Who asks, and where their conversations are kept: their identity, else
/// their paired device, as their Desk DM is theirs. Never the hub's own
/// token's, which is no one's.
async fn asker(
    r: &Routes,
    headers: &HeaderMap,
    token: Option<&str>,
) -> Result<(String, Bosses), Response> {
    let caller = resolve_caller_context(&r.state, headers, token).await;
    let person = match caller.auth_failure {
        Some(AuthFailure::InvalidCredentials) => None,
        Some(AuthFailure::StoreError) => {
            return Err(refusal(StatusCode::SERVICE_UNAVAILABLE, "unavailable"))
        }
        None => caller.identity_id.or(caller.device_id),
    }
    .ok_or_else(|| refusal(StatusCode::UNAUTHORIZED, "unauthorized"))?;
    let bosses = r
        .crew
        .bosses()
        .cloned()
        .ok_or_else(|| refusal(StatusCode::NOT_FOUND, "no_conversations"))?;
    Ok((person, bosses))
}

/// The person's stop as Desk shows it.
async fn stopped(bosses: &Bosses, person: &str) -> Response {
    match bosses.store.person_stopped(person).await {
        Ok(since) => Json(json!({ "stopped": since.is_some(), "since": since })).into_response(),
        Err(e) => failed(e),
    }
}

fn failed(e: eyre::Report) -> Response {
    tracing::warn!(error = %format!("{e:#}"), "the person's stop of their bosses couldn't be kept");
    refusal(StatusCode::SERVICE_UNAVAILABLE, "unavailable")
}

async fn stop_of(State(r): S, h: HeaderMap, Query(q): Query<TokenQuery>) -> Response {
    match asker(&r, &h, q.token.as_deref()).await {
        Ok((person, bosses)) => stopped(&bosses, &person).await,
        Err(refused) => refused,
    }
}

async fn stop(
    State(r): S,
    h: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(body): Json<Stopping>,
) -> Response {
    let (person, bosses) = match asker(&r, &h, q.token.as_deref()).await {
        Ok(found) => found,
        Err(refused) => return refused,
    };
    let nats = r.state.nats.as_ref();
    match stop_all(&r.crew, &bosses, nats, &person, body.stopped).await {
        Ok(_) => stopped(&bosses, &person).await,
        Err(e) => failed(e),
    }
}
