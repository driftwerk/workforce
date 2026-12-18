//! Desk's routes for a person's notifications on this hub: how they want
//! each agent's, the history of what agents sent them, the state of those
//! their Desk just heard, and what they did with one. Each person reads and
//! changes only their own; whatever changes is signalled to every one of
//! their Desks, so the others close what was handled elsewhere.

use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;
use workforce_common::channels::desk::DeskSignal;
use workforce_desk::conversations::ConversationError;

use super::{Action, Before, Filter, NoticePrefs, NoticeStore, Show};
use crate::desk_conversations::HubConversations;
use crate::gateway::GatewayState;

/// The most notifications one history page holds.
const PAGE_MAX: usize = 200;
const PAGE_DEFAULT: usize = 50;
/// The most notifications one state read asks after.
const STATES_MAX: usize = 200;
/// The longest computer name kept with what was done on it.
const COMPUTER_MAX: usize = 80;

pub fn router(state: Arc<GatewayState>) -> Router {
    Router::new()
        .route(
            "/api/desk/agents/{agent}/notice-prefs",
            get(prefs).put(set_prefs),
        )
        .route("/api/desk/notices", get(history))
        .route("/api/desk/notices/state", post(states))
        .route("/api/desk/notices/seen", post(seen_all))
        .route("/api/desk/notices/{id}/act", post(act))
        .with_state(state)
}

#[derive(Debug, Default, Deserialize)]
struct TokenQuery {
    token: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct HistoryQuery {
    token: Option<String>,
    agent: Option<String>,
    #[serde(default)]
    show: Show,
    /// The page starts past the notification sent at this time, with
    /// `before_id`.
    before: Option<DateTime<Utc>>,
    before_id: Option<Uuid>,
    limit: Option<usize>,
}

#[derive(Debug, Deserialize)]
struct StatesBody {
    ids: Vec<Uuid>,
}

#[derive(Debug, Default, Deserialize)]
struct SeenBody {
    agent: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ActBody {
    action: Action,
    /// The computer it was done on, as Desk names it.
    computer: Option<String>,
}

/// The person a request is from, and the hub's store.
async fn caller(
    state: &Arc<GatewayState>,
    headers: &HeaderMap,
    token: Option<&str>,
) -> Result<(String, Arc<dyn NoticeStore>), ConversationError> {
    let owner = HubConversations(Arc::clone(state))
        .person(headers, token)
        .await?;
    let store = super::installed().ok_or_else(|| {
        ConversationError::Unavailable("notifications aren't kept on this hub".into())
    })?;
    Ok((owner, store))
}

fn failed(e: eyre::Report) -> ConversationError {
    ConversationError::Internal(format!("{e:#}"))
}

/// Tells every Desk of `owner`'s that their notifications changed.
async fn changed(owner: &str) {
    if let Some(push) = crate::session_push::installed() {
        push.signal(DeskSignal::Notices, Some(owner)).await;
    }
}

async fn prefs(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Path(agent): Path<String>,
    Query(q): Query<TokenQuery>,
) -> Response {
    async {
        let (owner, store) = caller(&state, &headers, q.token.as_deref()).await?;
        HubConversations(Arc::clone(&state)).agent(&agent)?;
        let prefs = store.prefs(&owner, &agent).await.map_err(failed)?;
        Ok::<_, ConversationError>(Json(json!({ "prefs": prefs })))
    }
    .await
    .into_response()
}

async fn set_prefs(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Path(agent): Path<String>,
    Query(q): Query<TokenQuery>,
    Json(body): Json<NoticePrefs>,
) -> Response {
    async {
        let (owner, store) = caller(&state, &headers, q.token.as_deref()).await?;
        HubConversations(Arc::clone(&state)).agent(&agent)?;
        if let Some(tz) = body
            .time_zone
            .as_deref()
            .filter(|tz| tz.parse::<chrono_tz::Tz>().is_err())
        {
            return Err(ConversationError::Invalid(format!(
                "{tz:?} is no time zone"
            )));
        }
        let prefs = body.clamped();
        store
            .set_prefs(&owner, &agent, &prefs)
            .await
            .map_err(failed)?;
        changed(&owner).await;
        Ok::<_, ConversationError>(Json(json!({ "prefs": prefs })))
    }
    .await
    .into_response()
}

async fn history(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Query(q): Query<HistoryQuery>,
) -> Response {
    async {
        let (owner, store) = caller(&state, &headers, q.token.as_deref()).await?;
        let before = match (q.before, q.before_id) {
            (Some(at), Some(id)) => Some(Before { at, id }),
            (None, None) => None,
            _ => {
                return Err(ConversationError::Invalid(
                    "a page starts past a notification: say both before and before_id".into(),
                ))
            }
        };
        let unseen = store
            .unseen(&owner, q.agent.as_deref())
            .await
            .map_err(failed)?;
        let filter = Filter {
            agent: q.agent,
            show: q.show,
            before,
            limit: q.limit.unwrap_or(PAGE_DEFAULT).clamp(1, PAGE_MAX),
        };
        let notices = store.list(&owner, &filter).await.map_err(failed)?;
        Ok::<_, ConversationError>(Json(json!({ "notices": notices, "unseen": unseen })))
    }
    .await
    .into_response()
}

async fn states(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(body): Json<StatesBody>,
) -> Response {
    async {
        let (owner, store) = caller(&state, &headers, q.token.as_deref()).await?;
        if body.ids.len() > STATES_MAX {
            return Err(ConversationError::Invalid(format!(
                "ask after at most {STATES_MAX} notifications at once"
            )));
        }
        let notices = store.states(&owner, &body.ids).await.map_err(failed)?;
        Ok::<_, ConversationError>(Json(json!({ "notices": notices })))
    }
    .await
    .into_response()
}

async fn seen_all(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(body): Json<SeenBody>,
) -> Response {
    async {
        let (owner, store) = caller(&state, &headers, q.token.as_deref()).await?;
        let marked = store
            .seen_all(&owner, body.agent.as_deref(), Utc::now())
            .await
            .map_err(failed)?;
        if marked > 0 {
            changed(&owner).await;
        }
        Ok::<_, ConversationError>(Json(json!({ "marked": marked })))
    }
    .await
    .into_response()
}

async fn act(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Query(q): Query<TokenQuery>,
    Json(body): Json<ActBody>,
) -> Response {
    async {
        let (owner, store) = caller(&state, &headers, q.token.as_deref()).await?;
        let computer = body
            .computer
            .map(|c| c.trim().chars().take(COMPUTER_MAX).collect::<String>())
            .filter(|c| !c.is_empty());
        let (notice, moved) = store
            .act(&owner, id, body.action, computer.as_deref(), Utc::now())
            .await
            .map_err(failed)?
            .ok_or_else(|| ConversationError::NotFound("no such notification".into()))?;
        if moved {
            changed(&owner).await;
        }
        Ok::<_, ConversationError>(Json(json!({ "notice": notice, "moved": moved })))
    }
    .await
    .into_response()
}
