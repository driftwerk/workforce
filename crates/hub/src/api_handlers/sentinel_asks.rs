//! `GET`/`PUT /api/agents/{id}/sentinel-asks`: whether an agent acts on its
//! own or asks first, and where an ask from its jobs and monitors opens
//! ([`crate::sentinel_switch`]). Everyone the agent is listed to sees them;
//! whoever may flip them ([`may_flip`]) also sees the rules that make it ask,
//! flips them, and reads what it did on its own, and anyone else it is
//! listed to gets 403. Anyone it isn't listed to gets 404, as for no such
//! agent.

use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use serde::Deserialize;

use crate::api_handlers::desk_boss_links::{err, Rejection};
use crate::gateway::{authorise_agent_viewer, CallerContext, GatewayState, WsQuery};
use crate::sentinel_asks::RanPage;
use crate::sentinel_switch::{self, may_flip, By, Change, Shown, Unflipped};

/// `GET /api/agents/{id}/sentinel-asks`: `{asks, asks_in, can_change, never,
/// still_asked_by}`, for everyone the agent is listed to.
pub async fn get_sentinel_asks(
    State(state): State<Arc<GatewayState>>,
    Path(id): Path<String>,
    Query(query): Query<WsQuery>,
    headers: HeaderMap,
) -> Result<Json<Shown>, Rejection> {
    let (service, caller) =
        authorise_agent_viewer(&state, &headers, query.token.as_deref(), &id).await?;
    let by = by(&caller);
    Ok(Json(
        sentinel_switch::shown(&service, state.def_store.as_deref(), &by).await,
    ))
}

/// `PUT /api/agents/{id}/sentinel-asks` with `{asks?, asks_in?}`, the keys
/// it changes: 204 for its owner or an admin (the hub's own token too), 400
/// for a body that changes nothing, 403 for a caller who can see it but may
/// not change it.
pub async fn put_sentinel_asks(
    State(state): State<Arc<GatewayState>>,
    Path(id): Path<String>,
    Query(query): Query<WsQuery>,
    headers: HeaderMap,
    Json(change): Json<Change>,
) -> Result<StatusCode, Rejection> {
    let (service, caller) =
        authorise_agent_viewer(&state, &headers, query.token.as_deref(), &id).await?;
    match sentinel_switch::flip(&service, state.def_store.as_deref(), change, by(&caller)).await {
        Ok(_) => Ok(StatusCode::NO_CONTENT),
        Err(e @ Unflipped::Nothing) => Err(err(StatusCode::BAD_REQUEST, &e.to_string())),
        Err(Unflipped::NotYours) => {
            Err(err(StatusCode::FORBIDDEN, &Unflipped::NotYours.to_string()))
        }
        Err(e @ Unflipped::NotSaved(_)) => Err(err(StatusCode::CONFLICT, &e.to_string())),
    }
}

/// Which page of what an agent did on its own a `GET` reads.
#[derive(Debug, Deserialize)]
pub struct RanQuery {
    pub token: Option<String>,
    /// A page's `next`: the page after it.
    pub before: Option<String>,
}

/// `GET /api/agents/{id}/sentinel-asks/ran[?before=]`: what the agent did on
/// its own, newest first, a page at a time, for whoever may flip its switch:
/// 403 for anyone else it is listed to.
pub async fn get_ran_on_its_own(
    State(state): State<Arc<GatewayState>>,
    Path(id): Path<String>,
    Query(query): Query<RanQuery>,
    headers: HeaderMap,
) -> Result<Json<RanPage>, Rejection> {
    let (service, caller) =
        authorise_agent_viewer(&state, &headers, query.token.as_deref(), &id).await?;
    if !may_flip(&service, &by(&caller)) {
        return Err(err(
            StatusCode::FORBIDDEN,
            "Only this agent's owner or an admin can read what it did on its own.",
        ));
    }
    let before = query
        .before
        .as_deref()
        .map(str::parse::<i64>)
        .transpose()
        .map_err(|_| err(StatusCode::BAD_REQUEST, "before is a page's next"))?;
    let telemetry = Arc::clone(&service.telemetry_store);
    let agent = service.agent_id.as_str().to_string();
    tokio::task::spawn_blocking(move || {
        crate::sentinel_asks::ran_on_its_own(telemetry.as_ref(), &agent, before)
    })
    .await
    .map_err(eyre::Report::from)
    .and_then(|read| read)
    .map(Json)
    .map_err(|e| {
        tracing::warn!(agent_id = %service.agent_id, error = %format!("{e:#}"), "Couldn't read what the agent did on its own");
        err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Couldn't read what it did on its own just now.",
        )
    })
}

/// Who `caller` is to the switch, from the hub's API.
fn by(caller: &CallerContext) -> By<'_> {
    By {
        person: caller.identity_id.as_deref(),
        admin: caller.is_admin,
        via: "web",
    }
}
