//! `GET`/`PUT /api/agents/{id}/sentinel-asks`: whether an agent acts on its
//! own or asks first ([`crate::sentinel_switch`]). Its owner and admins see
//! and flip it; anyone else gets 404, as for every per-agent read.

use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use serde::Deserialize;
use workforce_common::sentinel_asks::Asks;

use crate::api_handlers::desk_boss_links::{err, Rejection};
use crate::gateway::{authorise_agent_reader, GatewayState, WsQuery};
use crate::sentinel_switch::{self, By, Shown, Unflipped};

/// What a `PUT` sets.
#[derive(Debug, Deserialize)]
pub struct Flip {
    pub asks: Asks,
}

/// `GET /api/agents/{id}/sentinel-asks`: `{asks, never, still_asked_by}`.
pub async fn get_sentinel_asks(
    State(state): State<Arc<GatewayState>>,
    Path(id): Path<String>,
    Query(query): Query<WsQuery>,
    headers: HeaderMap,
) -> Result<Json<Shown>, Rejection> {
    let (service, _) =
        authorise_agent_reader(&state, &headers, query.token.as_deref(), &id).await?;
    Ok(Json(
        sentinel_switch::shown(&service, state.def_store.as_deref()).await,
    ))
}

/// `PUT /api/agents/{id}/sentinel-asks` with `{asks}`: 204 for its owner or
/// an admin, 403 for a person who can see it but may not change it.
pub async fn put_sentinel_asks(
    State(state): State<Arc<GatewayState>>,
    Path(id): Path<String>,
    Query(query): Query<WsQuery>,
    headers: HeaderMap,
    Json(flip): Json<Flip>,
) -> Result<StatusCode, Rejection> {
    let (service, caller) =
        authorise_agent_reader(&state, &headers, query.token.as_deref(), &id).await?;
    let person = caller
        .identity_id
        .as_deref()
        .ok_or_else(|| err(StatusCode::FORBIDDEN, &Unflipped::NotYours.to_string()))?;
    let by = By {
        person,
        admin: caller.is_admin,
        via: "web",
    };
    match sentinel_switch::flip(&service, state.def_store.as_deref(), flip.asks, by).await {
        Ok(_) => Ok(StatusCode::NO_CONTENT),
        Err(Unflipped::NotYours) => {
            Err(err(StatusCode::FORBIDDEN, &Unflipped::NotYours.to_string()))
        }
        Err(e @ Unflipped::NotSaved(_)) => Err(err(StatusCode::CONFLICT, &e.to_string())),
    }
}
