//! Desk's routes for what an agent keeps sealed to the person: the list of
//! it, in every scope, opened for them alone, forgetting one, and
//! forgetting all (their data key with it). Each person reads and forgets
//! only their own; no route names another person, nor serves an admin.

use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;
use workforce_desk::conversations::ConversationError;

use super::{Owner, SealedMemory};
use crate::desk_conversations::HubConversations;
use crate::gateway::GatewayState;

pub fn router(state: Arc<GatewayState>) -> Router {
    Router::new()
        .route(
            "/api/desk/agents/{agent}/sealed",
            get(list).delete(forget_all),
        )
        .route("/api/desk/agents/{agent}/sealed/{id}", delete(forget))
        .with_state(state)
}

#[derive(Debug, Default, Deserialize)]
struct TokenQuery {
    token: Option<String>,
}

/// Whose sealed items with `agent` a request is about, and the hub's
/// sealed memory.
async fn caller(
    state: &Arc<GatewayState>,
    headers: &HeaderMap,
    token: Option<&str>,
    agent: &str,
) -> Result<(Owner, Arc<SealedMemory>), ConversationError> {
    let conversations = HubConversations::new(Arc::clone(state));
    let identity = conversations.person(headers, token).await?;
    let service = conversations.agent(agent)?;
    let memory = super::installed().ok_or_else(|| {
        ConversationError::Unavailable("nothing is kept sealed on this hub".into())
    })?;
    Ok((
        Owner {
            identity,
            agent: service.agent_id.to_string(),
        },
        memory,
    ))
}

fn failed(e: eyre::Report) -> ConversationError {
    ConversationError::Internal(format!("{e:#}"))
}

async fn list(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Path(agent): Path<String>,
    Query(q): Query<TokenQuery>,
) -> Response {
    async {
        let (owner, memory) = caller(&state, &headers, q.token.as_deref(), &agent).await?;
        let items = memory.items(&owner).await.map_err(failed)?;
        let full = items.len() >= super::SEALED_MAX;
        Ok::<_, ConversationError>(Json(json!({ "items": items, "full": full })))
    }
    .await
    .into_response()
}

async fn forget(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Path((agent, id)): Path<(String, String)>,
    Query(q): Query<TokenQuery>,
) -> Response {
    async {
        let (owner, memory) = caller(&state, &headers, q.token.as_deref(), &agent).await?;
        let id: Uuid = super::parse_id(&id)
            .ok_or_else(|| ConversationError::Invalid(format!("{id:?} is no sealed item")))?;
        if !memory.forget(&owner, id).await.map_err(failed)? {
            return Err(ConversationError::NotFound("no such sealed item".into()));
        }
        Ok::<_, ConversationError>(Json(json!({ "forgotten": 1 })))
    }
    .await
    .into_response()
}

async fn forget_all(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Path(agent): Path<String>,
    Query(q): Query<TokenQuery>,
) -> Response {
    async {
        let (owner, memory) = caller(&state, &headers, q.token.as_deref(), &agent).await?;
        let forgotten = memory.forget_all(&owner).await.map_err(failed)?;
        Ok::<_, ConversationError>(Json(json!({ "forgotten": forgotten })))
    }
    .await
    .into_response()
}
