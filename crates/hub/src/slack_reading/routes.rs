//! Desk's Slack settings and cards, for the person whose Desk this is:
//! `GET /api/desk/slack` (their signed-in workspaces and what agents read
//! in each), `PUT /api/desk/slack/workspaces/{team}/reading`,
//! `GET /api/desk/slack/workspaces/{team}/channels` (those they are in, to
//! choose from) and `GET /api/desk/slack/quotes/{id}` (a message an agent
//! showed them).

use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, put};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::json;
use tracing::warn;
use uuid::Uuid;

use super::rules::Reading;
use super::{installed, Reader};
use crate::desk_connections::slack::Workspace;
use crate::gateway::GatewayState;

type S = State<Arc<GatewayState>>;

/// The hub's Slack routes.
pub fn routes(state: Arc<GatewayState>) -> Router {
    Router::new()
        .route("/api/desk/slack", get(list))
        .route("/api/desk/slack/workspaces/{team}/reading", put(keep))
        .route("/api/desk/slack/workspaces/{team}/channels", get(channels))
        .route("/api/desk/slack/quotes/{id}", get(quote))
        .with_state(state)
}

#[derive(Deserialize)]
struct TokenQuery {
    token: Option<String>,
}

#[derive(Deserialize)]
struct ChannelsQuery {
    token: Option<String>,
    cursor: Option<String>,
}

fn refusal(status: StatusCode, error: &str) -> Response {
    (status, Json(json!({ "error": error }))).into_response()
}

/// The person asking and the reader, or why not.
async fn asking(
    state: &GatewayState,
    headers: &HeaderMap,
    token: Option<&str>,
) -> Result<(String, Arc<Reader>), Response> {
    let person = crate::desk_connections::owner(state, headers, token).await?;
    let reader = installed().ok_or_else(|| {
        refusal(
            StatusCode::SERVICE_UNAVAILABLE,
            "Slack reading isn't running on this hub",
        )
    })?;
    Ok((person, reader))
}

/// `person`'s signed-in workspaces, at every level, each team once.
fn workspaces(person: &str) -> Vec<Workspace> {
    crate::desk_connections::installed()
        .map(|c| c.slack_workspaces(person, None))
        .unwrap_or_default()
}

/// `person`'s workspace `team`, or why not.
fn workspace(person: &str, team: &str) -> Result<Workspace, Response> {
    workspaces(person)
        .into_iter()
        .find(|w| w.team == team)
        .ok_or_else(|| {
            refusal(
                StatusCode::NOT_FOUND,
                "You aren't signed in to that Slack workspace any more",
            )
        })
}

async fn list(State(state): S, h: HeaderMap, Query(q): Query<TokenQuery>) -> Response {
    let (person, reader) = match asking(&state, &h, q.token.as_deref()).await {
        Ok(found) => found,
        Err(refused) => return refused,
    };
    let mut listed = Vec::new();
    for ws in workspaces(&person) {
        let reading = match reader.reading(&person, &ws).await {
            Ok(reading) => reading,
            Err(why) => return refusal(StatusCode::SERVICE_UNAVAILABLE, &why),
        };
        listed.push(json!({
            "team": ws.team,
            "name": ws.name,
            "user": ws.user,
            "url": ws.url,
            "connection": ws.connection,
            "reading": reading,
        }));
    }
    Json(json!({ "workspaces": listed })).into_response()
}

async fn keep(
    State(state): S,
    h: HeaderMap,
    Query(q): Query<TokenQuery>,
    Path(team): Path<String>,
    Json(sent): Json<Reading>,
) -> Response {
    let (person, reader) = match asking(&state, &h, q.token.as_deref()).await {
        Ok(found) => found,
        Err(refused) => return refused,
    };
    let ws = match workspace(&person, &team) {
        Ok(ws) => ws,
        Err(refused) => return refused,
    };
    let reading = match sent.checked() {
        Ok(reading) => reading,
        Err(why) => return refusal(StatusCode::BAD_REQUEST, &why),
    };
    match reader
        .store()
        .keep_reading(&person, &ws.team, &reading)
        .await
    {
        Ok(()) => Json(json!({ "reading": reading })).into_response(),
        Err(e) => {
            warn!(error = %format!("{e:#}"), "what a person lets agents read in Slack wasn't kept");
            refusal(
                StatusCode::SERVICE_UNAVAILABLE,
                "Desk couldn't keep that. Try again.",
            )
        }
    }
}

async fn channels(
    State(state): S,
    h: HeaderMap,
    Query(q): Query<ChannelsQuery>,
    Path(team): Path<String>,
) -> Response {
    let (person, reader) = match asking(&state, &h, q.token.as_deref()).await {
        Ok(found) => found,
        Err(refused) => return refused,
    };
    let ws = match workspace(&person, &team) {
        Ok(ws) => ws,
        Err(refused) => return refused,
    };
    match reader.channels(&ws, q.cursor).await {
        Ok((channels, next_cursor)) => {
            Json(json!({ "channels": channels, "nextCursor": next_cursor })).into_response()
        }
        Err(why) => refusal(StatusCode::BAD_GATEWAY, &why),
    }
}

async fn quote(
    State(state): S,
    h: HeaderMap,
    Query(q): Query<TokenQuery>,
    Path(id): Path<Uuid>,
) -> Response {
    let (person, reader) = match asking(&state, &h, q.token.as_deref()).await {
        Ok(found) => found,
        Err(refused) => return refused,
    };
    match reader.store().quote(&person, id).await {
        Ok(Some(q)) => Json(json!({
            "id": q.id,
            "team": q.team,
            "channel": q.channel,
            "channelName": q.channel_name,
            "ts": q.ts,
            "author": q.author,
            "text": q.body,
            "permalink": q.permalink,
            "direct": q.direct,
            "mentionsMe": q.mentions_me,
            "replies": q.replies,
        }))
        .into_response(),
        Ok(None) => refusal(
            StatusCode::NOT_FOUND,
            "That Slack message isn't kept any more",
        ),
        Err(e) => {
            warn!(error = %format!("{e:#}"), "a kept Slack message couldn't be read");
            refusal(StatusCode::SERVICE_UNAVAILABLE, "unavailable")
        }
    }
}
