//! The person's own routes for their talks, on a hub with `[desk]`:
//!
//! - `GET /api/desk/agent-talks?open=true`: their talks, newest first.
//! - `GET /api/desk/agent-talks/{id}?after=<seq>`: one, and its messages.
//! - `POST /api/desk/agent-talks/{id}/decide` `{choice, until?}`: their
//!   answer to a request, the only way one is answered. Allowing needs its
//!   hub linked (`409 hub_not_linked`, so Desk links it first).
//! - `POST /api/desk/agent-talks/{id}/say` `{text}`: they step in.
//! - `POST /api/desk/agent-talks/{id}/stop` and `/resume`.
//! - `GET /api/desk/agent-grants`, `DELETE /api/desk/agent-grants/{id}`, and
//!   `POST /api/desk/agent-grants/{id}/restore` to take a revoke back.
//! - `GET|PUT /api/desk/agent-talks/settings`.

use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{json, Value};
use tracing::warn;
use uuid::Uuid;
use workforce_desk::Desk;

use super::{changed, linked, By, Choice, PgTalks, Settings, Stop, TalkError};
use crate::gateway::{resolve_caller_context, AuthFailure, GatewayState};

struct Routes {
    state: Arc<GatewayState>,
    desk: Desk,
    store: Option<Arc<PgTalks>>,
}

type S = State<Arc<Routes>>;

pub fn router(state: Arc<GatewayState>, desk: Desk, store: Option<Arc<PgTalks>>) -> Router {
    Router::new()
        .route("/api/desk/agent-talks", get(list))
        .route(
            "/api/desk/agent-talks/settings",
            get(read_settings).put(keep_settings),
        )
        .route("/api/desk/agent-talks/{id}", get(one))
        .route("/api/desk/agent-talks/{id}/decide", post(decide))
        .route("/api/desk/agent-talks/{id}/say", post(say))
        .route("/api/desk/agent-talks/{id}/stop", post(stop))
        .route("/api/desk/agent-talks/{id}/resume", post(resume))
        .route("/api/desk/agent-grants", get(grants))
        .route("/api/desk/agent-grants/{id}", delete(revoke))
        .route("/api/desk/agent-grants/{id}/restore", post(restore))
        .with_state(Arc::new(Routes { state, desk, store }))
}

/// The hub's own routes, over its installed talks.
pub fn routes(state: Arc<GatewayState>, desk: Desk) -> Router {
    router(state, desk, super::installed())
}

#[derive(Deserialize)]
struct Q {
    token: Option<String>,
    #[serde(default)]
    open: bool,
    #[serde(default)]
    after: i32,
}

#[derive(Deserialize)]
struct Decide {
    choice: Choice,
    #[serde(default)]
    until: Option<DateTime<Utc>>,
}

#[derive(Deserialize)]
struct Say {
    text: String,
}

fn refusal(status: StatusCode, body: Value) -> Response {
    (status, Json(body)).into_response()
}

/// What `e` answers the person.
pub(super) fn answer_of(e: &TalkError) -> (StatusCode, Value) {
    match e {
        TalkError::Refused(why) => (StatusCode::UNPROCESSABLE_ENTITY, json!({ "error": why })),
        TalkError::NotFound => (StatusCode::NOT_FOUND, json!({ "error": "unknown" })),
        TalkError::Settled(state) => (
            StatusCode::CONFLICT,
            json!({ "error": "settled", "state": state }),
        ),
        TalkError::Unlinked => (StatusCode::CONFLICT, json!({ "error": "hub_not_linked" })),
        TalkError::Pg(_) | TalkError::Pool(_) | TalkError::Internal(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "error": "unavailable" }),
        ),
    }
}

fn failed(e: TalkError) -> Response {
    let (status, body) = answer_of(&e);
    if status == StatusCode::INTERNAL_SERVER_ERROR {
        warn!(
            error = %workforce_common::redact::redact_secrets(&format!("{e:#}")),
            "a talk between agents failed"
        );
    }
    refusal(status, body)
}

/// The person asking, signed in as themselves, and the talks, or why
/// there is neither.
async fn reader(
    r: &Routes,
    headers: &HeaderMap,
    token: Option<&str>,
) -> Result<(String, Arc<PgTalks>), Response> {
    let caller = resolve_caller_context(&r.state, headers, token).await;
    let person = match caller.auth_failure {
        Some(AuthFailure::InvalidCredentials) => None,
        Some(AuthFailure::StoreError) => {
            return Err(refusal(
                StatusCode::SERVICE_UNAVAILABLE,
                json!({ "error": "unavailable" }),
            ))
        }
        None => caller.identity_id,
    }
    .ok_or_else(|| refusal(StatusCode::UNAUTHORIZED, json!({ "error": "unauthorized" })))?;
    let store = r
        .store
        .clone()
        .ok_or_else(|| refusal(StatusCode::NOT_FOUND, json!({ "error": "no_talks" })))?;
    Ok((person, store))
}

macro_rules! reader {
    ($r:expr, $h:expr, $q:expr) => {
        match reader(&$r, &$h, $q.token.as_deref()).await {
            Ok(found) => found,
            Err(refused) => return refused,
        }
    };
}

/// `done`'s answer, `key` naming it, once the person's Desks are told
/// their talks changed and this replica's driver is woken for what it may
/// now send.
async fn told<T: serde::Serialize>(
    person: &str,
    key: &str,
    done: Result<T, TalkError>,
) -> Response {
    match done {
        Ok(value) => {
            changed(person).await;
            super::driver::kick();
            Json(json!({ key: value })).into_response()
        }
        Err(e) => failed(e),
    }
}

async fn list(State(r): S, h: HeaderMap, Query(q): Query<Q>) -> Response {
    let (person, store) = reader!(r, h, q);
    match store.talks(&person, q.open, Utc::now()).await {
        Ok(talks) => Json(json!({ "talks": talks })).into_response(),
        Err(e) => failed(e),
    }
}

async fn one(State(r): S, h: HeaderMap, Path(id): Path<Uuid>, Query(q): Query<Q>) -> Response {
    let (person, store) = reader!(r, h, q);
    match store.talk(&person, id, q.after, Utc::now()).await {
        Ok((talk, messages)) => Json(json!({ "talk": talk, "messages": messages })).into_response(),
        Err(e) => failed(e),
    }
}

async fn decide(
    State(r): S,
    h: HeaderMap,
    Path(id): Path<Uuid>,
    Query(q): Query<Q>,
    Json(body): Json<Decide>,
) -> Response {
    let (person, store) = reader!(r, h, q);
    let now = Utc::now();
    let origin = match body.choice {
        Choice::No => None,
        Choice::Once | Choice::Pair => match store.talk(&person, id, i32::MAX, now).await {
            Ok((talk, _)) => linked(&r.state, &r.desk, &person, &talk.hub).await,
            Err(e) => return failed(e),
        },
    };
    let decided = store
        .decide(&person, id, body.choice, body.until, origin.as_deref(), now)
        .await;
    told(&person, "talk", decided).await
}

async fn say(
    State(r): S,
    h: HeaderMap,
    Path(id): Path<Uuid>,
    Query(q): Query<Q>,
    Json(body): Json<Say>,
) -> Response {
    let (person, store) = reader!(r, h, q);
    let said = store
        .say(By::Person(&person), id, &body.text, Utc::now())
        .await;
    if let Ok(message) = &said {
        if let Ok((talk, _)) = store.talk(&person, id, message.seq, Utc::now()).await {
            super::tell::told(&r.state, &talk, message).await;
        }
    }
    told(&person, "message", said).await
}

async fn stop(State(r): S, h: HeaderMap, Path(id): Path<Uuid>, Query(q): Query<Q>) -> Response {
    let (person, store) = reader!(r, h, q);
    let stopped = store.stop(&person, id, Stop::Person, Utc::now()).await;
    told(&person, "talk", stopped).await
}

async fn resume(State(r): S, h: HeaderMap, Path(id): Path<Uuid>, Query(q): Query<Q>) -> Response {
    let (person, store) = reader!(r, h, q);
    let resumed = store.resume(&person, id, Utc::now()).await;
    told(&person, "talk", resumed).await
}

async fn grants(State(r): S, h: HeaderMap, Query(q): Query<Q>) -> Response {
    let (person, store) = reader!(r, h, q);
    match store.grants(&person, Utc::now()).await {
        Ok(grants) => Json(json!({ "grants": grants })).into_response(),
        Err(e) => failed(e),
    }
}

async fn revoke(State(r): S, h: HeaderMap, Path(id): Path<Uuid>, Query(q): Query<Q>) -> Response {
    let (person, store) = reader!(r, h, q);
    let revoked = store.revoke(&person, id, Utc::now()).await;
    told(&person, "stopped", revoked).await
}

async fn restore(State(r): S, h: HeaderMap, Path(id): Path<Uuid>, Query(q): Query<Q>) -> Response {
    let (person, store) = reader!(r, h, q);
    let restored = store.restore(&person, id, Utc::now()).await;
    told(&person, "grant", restored).await
}

async fn read_settings(State(r): S, h: HeaderMap, Query(q): Query<Q>) -> Response {
    let (person, store) = reader!(r, h, q);
    match store.settings(&person).await {
        Ok(settings) => Json(json!({ "settings": settings })).into_response(),
        Err(e) => failed(e),
    }
}

async fn keep_settings(
    State(r): S,
    h: HeaderMap,
    Query(q): Query<Q>,
    Json(body): Json<Settings>,
) -> Response {
    let (person, store) = reader!(r, h, q);
    let kept = store.put_settings(&person, body).await;
    told(&person, "settings", kept).await
}
