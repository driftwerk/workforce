//! Desk's Slack settings and cards, for the person whose Desk this is:
//! `GET /api/desk/slack` (their signed-in workspaces, what agents read in
//! each and whether Desk may send there), `PUT
//! /api/desk/slack/workspaces/{team}/reading`,
//! `GET /api/desk/slack/workspaces/{team}/channels` (those they are in, to
//! choose from), `GET /api/desk/slack/quotes/{id}` (a message an agent
//! showed them), their drafts (`GET /api/desk/slack/drafts/{id}`, and
//! `POST …/send`, `…/discard` and `…/restore`, the only ways one moves),
//! their sending rules (`GET|PUT /api/desk/slack/sending`) and the agents'
//! own Slack bots (`GET /api/desk/slack/bots`).

use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::json;
use tracing::warn;
use uuid::Uuid;

use super::bots::HubBots;
use super::rules::Reading;
use super::sending::{checked_text, Draft, DraftState, Rule, SendRule};
use super::{after, installed, Reader};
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
        .route("/api/desk/slack/drafts/{id}", get(draft))
        .route("/api/desk/slack/drafts/{id}/send", post(send))
        .route("/api/desk/slack/drafts/{id}/discard", post(discard))
        .route("/api/desk/slack/drafts/{id}/restore", post(restore))
        .route("/api/desk/slack/sending", get(rules).put(keep_rule))
        .route("/api/desk/slack/bots", get(bots))
        .with_state(state)
}

#[derive(Deserialize)]
struct TokenQuery {
    token: Option<String>,
}

#[derive(Deserialize)]
struct Send {
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    always: bool,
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

/// `person`'s workspace `team`, while they are signed in to it.
fn workspace(person: &str, team: &str) -> Option<Workspace> {
    workspaces(person).into_iter().find(|w| w.team == team)
}

fn signed_out() -> Response {
    refusal(
        StatusCode::NOT_FOUND,
        "You aren't signed in to that Slack workspace any more",
    )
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
            "sends": ws.sends,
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
    let Some(ws) = workspace(&person, &team) else {
        return signed_out();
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
    let Some(ws) = workspace(&person, &team) else {
        return signed_out();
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

fn unavailable(e: eyre::Report, what: &str) -> Response {
    warn!(error = %format!("{e:#}"), "{what}");
    refusal(StatusCode::SERVICE_UNAVAILABLE, "unavailable")
}

fn no_draft() -> Response {
    refusal(StatusCode::NOT_FOUND, "That draft isn't there any more")
}

/// `done`, the person's draft `id` once moved; or, when it couldn't move,
/// where it stands.
async fn moved(
    state: &GatewayState,
    reader: &Reader,
    person: &str,
    id: Uuid,
    done: eyre::Result<Option<Draft>>,
) -> Response {
    match done {
        Ok(Some(draft)) => {
            after(state, &draft).await;
            Json(json!({ "draft": draft })).into_response()
        }
        Ok(None) => match reader.store().draft(person, id).await {
            Ok(Some(draft)) => (
                StatusCode::CONFLICT,
                Json(json!({ "error": "settled", "state": draft.state, "draft": draft })),
            )
                .into_response(),
            Ok(None) => no_draft(),
            Err(e) => unavailable(e, "a Slack draft couldn't be read"),
        },
        Err(e) => unavailable(e, "a Slack draft couldn't be moved"),
    }
}

async fn draft(
    State(state): S,
    h: HeaderMap,
    Query(q): Query<TokenQuery>,
    Path(id): Path<Uuid>,
) -> Response {
    let (person, reader) = match asking(&state, &h, q.token.as_deref()).await {
        Ok(found) => found,
        Err(refused) => return refused,
    };
    match reader.store().draft(&person, id).await {
        Ok(Some(draft)) => Json(json!({ "draft": draft })).into_response(),
        Ok(None) => no_draft(),
        Err(e) => unavailable(e, "a Slack draft couldn't be read"),
    }
}

async fn send(
    State(state): S,
    h: HeaderMap,
    Query(q): Query<TokenQuery>,
    Path(id): Path<Uuid>,
    Json(body): Json<Send>,
) -> Response {
    let (person, reader) = match asking(&state, &h, q.token.as_deref()).await {
        Ok(found) => found,
        Err(refused) => return refused,
    };
    let text = match body.text.as_deref().map(checked_text).transpose() {
        Ok(text) => text,
        Err(why) => return refusal(StatusCode::BAD_REQUEST, &why),
    };
    let claimed = match reader.store().claim(&person, id, text.as_deref()).await {
        Ok(Some(claimed)) => claimed,
        other => return moved(&state, &reader, &person, id, other).await,
    };
    let all = crate::desk_connections::installed()
        .map(|c| c.slack_workspaces(&person, Some(&claimed.agent)))
        .unwrap_or_default();
    let name = crate::desk_surface::person_name(state.identity_store.as_ref(), &person);
    let done = reader
        .send(
            &HubBots(state.slack.get().cloned()),
            &all,
            claimed,
            name.as_deref(),
        )
        .await;
    if body.always && done.state == DraftState::Sent {
        let rule = SendRule {
            team: done.team.clone(),
            target: done.target.clone(),
            target_name: done.target_name.clone(),
            voice: done.voice,
            rule: Rule::Send,
        };
        if let Err(e) = reader.store().keep_rule(&person, &rule).await {
            warn!(error = %format!("{e:#}"), "a rule to post without asking wasn't kept");
        }
    }
    moved(&state, &reader, &person, id, Ok(Some(done))).await
}

async fn discard(
    State(state): S,
    h: HeaderMap,
    Query(q): Query<TokenQuery>,
    Path(id): Path<Uuid>,
) -> Response {
    let (person, reader) = match asking(&state, &h, q.token.as_deref()).await {
        Ok(found) => found,
        Err(refused) => return refused,
    };
    let done = reader.store().discard(&person, id).await;
    moved(&state, &reader, &person, id, done).await
}

async fn restore(
    State(state): S,
    h: HeaderMap,
    Query(q): Query<TokenQuery>,
    Path(id): Path<Uuid>,
) -> Response {
    let (person, reader) = match asking(&state, &h, q.token.as_deref()).await {
        Ok(found) => found,
        Err(refused) => return refused,
    };
    let done = reader.store().restore(&person, id).await;
    moved(&state, &reader, &person, id, done).await
}

async fn rules(State(state): S, h: HeaderMap, Query(q): Query<TokenQuery>) -> Response {
    let (person, reader) = match asking(&state, &h, q.token.as_deref()).await {
        Ok(found) => found,
        Err(refused) => return refused,
    };
    match reader.store().rules(&person).await {
        Ok(rules) => Json(json!({ "rules": rules })).into_response(),
        Err(e) => unavailable(e, "a person's Slack sending rules couldn't be read"),
    }
}

async fn keep_rule(
    State(state): S,
    h: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(sent): Json<SendRule>,
) -> Response {
    let (person, reader) = match asking(&state, &h, q.token.as_deref()).await {
        Ok(found) => found,
        Err(refused) => return refused,
    };
    let rule = match sent.checked() {
        Ok(rule) => rule,
        Err(why) => return refusal(StatusCode::BAD_REQUEST, &why),
    };
    match reader.store().keep_rule(&person, &rule).await {
        Ok(()) => {
            super::post::changed(&person).await;
            Json(json!({ "rule": rule })).into_response()
        }
        Err(e) => unavailable(e, "a Slack sending rule wasn't kept"),
    }
}

/// The agents on this hub, each with its own Slack bot's workspaces and
/// whether a bot token pasted before is kept for it or for every agent.
async fn bots(State(state): S, h: HeaderMap, Query(q): Query<TokenQuery>) -> Response {
    if let Err(refused) = crate::desk_connections::owner(&state, &h, q.token.as_deref()).await {
        return refused;
    }
    const PASTED: &str = "slack.bot_token";
    let everyone = state
        .vault
        .as_ref()
        .is_some_and(|v| v.get(PASTED).is_some());
    let slack = state.slack.get().cloned();
    let mut agents = Vec::new();
    for service in state.registry.all_services() {
        let id = service.agent_id.as_str().to_string();
        let workspaces = match &slack {
            Some(slack) => slack
                .status(&id)
                .await
                .map(|s| s.workspaces)
                .unwrap_or_default(),
            None => Vec::new(),
        };
        agents.push(json!({
            "agent": id,
            "name": crate::desk_crew::name_of(&service),
            "workspaces": workspaces,
            "pasted": everyone
                || service.vault.as_ref().is_some_and(|v| v.get(PASTED).is_some()),
        }));
    }
    Json(json!({ "agents": agents, "running": slack.is_some() })).into_response()
}
