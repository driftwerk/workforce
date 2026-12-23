//! Desk's routes for the person's calendars on this hub: the calendars and
//! views they keep, the Google calendars they could add, what their
//! calendars show together, free time, the events of Desk calendars, and
//! the changes they make on the screen to any calendar, with Undo.

use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, post};
use axum::{Json, Router};
use chrono::NaiveTime;
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;
use workforce_desk::conversations::ConversationError;

use super::acts::{self, Act};
use super::free::Wanted;
use super::ops::{self, Adding, Edit, Fields, Parts, Refusal, Removal, Scope, Teammates};
use super::when::{hub_zone, instant, Window, Zone};
use super::Change;
use crate::desk_conversations::HubConversations;
use crate::gateway::GatewayState;

/// The hub's gateway, and the calendars its routes use: the hub's, or a
/// test's.
#[derive(Clone)]
struct Routes {
    gateway: Arc<GatewayState>,
    parts: Option<Parts>,
}

pub fn router(state: Arc<GatewayState>) -> Router {
    with(state, None)
}

pub(super) fn with(gateway: Arc<GatewayState>, parts: Option<Parts>) -> Router {
    Router::new()
        .route("/api/desk/calendars", get(list).post(add))
        .route("/api/desk/calendars/google", get(google))
        .route("/api/desk/calendars/events", get(events))
        .route("/api/desk/calendars/free", post(free))
        .route("/api/desk/calendars/views", post(add_view))
        .route(
            "/api/desk/calendars/views/{id}",
            patch(change_view).delete(remove_view),
        )
        .route("/api/desk/calendars/{id}", patch(change).delete(remove))
        .route("/api/desk/calendars/{id}/events", post(create_event))
        .route(
            "/api/desk/calendars/{id}/events/{event}",
            patch(edit_event).delete(delete_event),
        )
        .route(
            "/api/desk/calendars/{id}/events/{event}/restore",
            post(restore_occurrence),
        )
        .route("/api/desk/calendars/act", post(act))
        .route("/api/desk/calendars/acts/{id}", get(act_state))
        .route("/api/desk/calendars/acts/{id}/undo", post(undo))
        .with_state(Routes { gateway, parts })
}

#[derive(Debug, Default, Deserialize)]
struct TokenQuery {
    token: Option<String>,
}

#[derive(Debug, Deserialize)]
struct WindowQuery {
    token: Option<String>,
    from: String,
    to: String,
    zone: Option<Zone>,
    view: Option<Uuid>,
}

#[derive(Debug, Deserialize)]
struct FreeBody {
    from: String,
    to: String,
    zone: Option<Zone>,
    minutes: Option<i64>,
    day_start: Option<NaiveTime>,
    day_end: Option<NaiveTime>,
    #[serde(default)]
    weekends: bool,
    view: Option<Uuid>,
}

#[derive(Debug, Deserialize)]
struct ViewBody {
    name: String,
    calendars: Vec<Uuid>,
}

#[derive(Debug, Deserialize)]
struct ViewChange {
    name: Option<String>,
    calendars: Option<Vec<Uuid>>,
}

#[derive(Debug, Deserialize)]
struct Restore {
    occurrence: chrono::DateTime<chrono::Utc>,
}

#[derive(Debug, Default, Deserialize)]
struct DeleteQuery {
    token: Option<String>,
    #[serde(default)]
    scope: Scope,
    occurrence: Option<chrono::DateTime<chrono::Utc>>,
    revision: Option<i32>,
}

struct Caller {
    person: String,
    agent: String,
    parts: Parts,
}

async fn caller(
    routes: &Routes,
    headers: &HeaderMap,
    token: Option<&str>,
) -> Result<Caller, ConversationError> {
    let person = HubConversations(Arc::clone(&routes.gateway))
        .person(headers, token)
        .await?;
    let parts = routes
        .parts
        .clone()
        .or_else(Parts::of_hub)
        .ok_or_else(|| ConversationError::Unavailable("this hub keeps no calendars".into()))?;
    let agent = routes
        .gateway
        .registry
        .default_agent()
        .map(|a| a.agent_id.as_str().to_string())
        .unwrap_or_default();
    Ok(Caller {
        person,
        agent,
        parts,
    })
}

fn refused(refusal: Refusal) -> ConversationError {
    match refusal {
        Refusal::Missing(said) => ConversationError::NotFound(said),
        Refusal::Invalid(said) => ConversationError::Invalid(said),
        Refusal::Changed(said) => ConversationError::Conflict(said),
        Refusal::Broken(said) => ConversationError::Internal(said),
    }
}

fn window(from: &str, to: &str, zone: Option<Zone>) -> Result<Window, ConversationError> {
    let zone = zone.unwrap_or_else(hub_zone);
    instant(from, zone)
        .and_then(|from| Window::new(from, instant(to, zone)?, zone))
        .map_err(ConversationError::Invalid)
}

async fn list(
    State(routes): State<Routes>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
) -> Response {
    async {
        let c = caller(&routes, &headers, q.token.as_deref()).await?;
        let listed = ops::listing(c.parts.store.as_ref(), &c.person)
            .await
            .map_err(refused)?;
        Ok::<_, ConversationError>(Json(listed))
    }
    .await
    .into_response()
}

async fn add(
    State(routes): State<Routes>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(adding): Json<Adding>,
) -> Response {
    async {
        let c = caller(&routes, &headers, q.token.as_deref()).await?;
        let added = ops::add(&c.parts, &c.person, &c.agent, adding)
            .await
            .map_err(refused)?;
        Ok::<_, ConversationError>(Json(json!({ "calendar": ops::shown(&added, None) })))
    }
    .await
    .into_response()
}

async fn change(
    State(routes): State<Routes>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Query(q): Query<TokenQuery>,
    Json(body): Json<Change>,
) -> Response {
    async {
        let c = caller(&routes, &headers, q.token.as_deref()).await?;
        let changed = ops::change(c.parts.store.as_ref(), &c.person, id, body)
            .await
            .map_err(refused)?;
        Ok::<_, ConversationError>(Json(json!({ "calendar": ops::shown(&changed, None) })))
    }
    .await
    .into_response()
}

async fn remove(
    State(routes): State<Routes>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Query(q): Query<TokenQuery>,
) -> Response {
    async {
        let c = caller(&routes, &headers, q.token.as_deref()).await?;
        ops::remove(c.parts.store.as_ref(), &c.person, id)
            .await
            .map_err(refused)?;
        Ok::<_, ConversationError>(Json(json!({ "removed": true })))
    }
    .await
    .into_response()
}

async fn google(
    State(routes): State<Routes>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
) -> Response {
    async {
        let c = caller(&routes, &headers, q.token.as_deref()).await?;
        let accounts = ops::google_accounts(&c.parts, &c.person, &c.agent)
            .await
            .map_err(refused)?;
        Ok::<_, ConversationError>(Json(json!({ "accounts": accounts })))
    }
    .await
    .into_response()
}

async fn events(
    State(routes): State<Routes>,
    headers: HeaderMap,
    Query(q): Query<WindowQuery>,
) -> Response {
    async {
        let c = caller(&routes, &headers, q.token.as_deref()).await?;
        let window = window(&q.from, &q.to, q.zone)?;
        let chosen = ops::chosen(c.parts.store.as_ref(), &c.person, q.view, None)
            .await
            .map_err(refused)?;
        Ok::<_, ConversationError>(Json(ops::events(&c.parts, &window, &chosen).await))
    }
    .await
    .into_response()
}

async fn free(
    State(routes): State<Routes>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(body): Json<FreeBody>,
) -> Response {
    async {
        let c = caller(&routes, &headers, q.token.as_deref()).await?;
        let window = window(&body.from, &body.to, body.zone)?;
        let chosen = ops::chosen(c.parts.store.as_ref(), &c.person, body.view, None)
            .await
            .map_err(refused)?;
        let base = Wanted::default();
        let wanted = Wanted {
            minutes: body.minutes.unwrap_or(base.minutes),
            day_start: body.day_start.unwrap_or(base.day_start),
            day_end: body.day_end.unwrap_or(base.day_end),
            weekends: body.weekends,
        };
        let (slots, _) = ops::free(
            &c.parts,
            &c.person,
            &c.agent,
            &window,
            wanted,
            &chosen,
            &Teammates::default(),
        )
        .await
        .map_err(refused)?;
        Ok::<_, ConversationError>(Json(json!({ "slots": slots })))
    }
    .await
    .into_response()
}

async fn add_view(
    State(routes): State<Routes>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(body): Json<ViewBody>,
) -> Response {
    async {
        let c = caller(&routes, &headers, q.token.as_deref()).await?;
        let view = ops::save_view(
            c.parts.store.as_ref(),
            &c.person,
            None,
            &body.name,
            &body.calendars,
        )
        .await
        .map_err(refused)?;
        Ok::<_, ConversationError>(Json(json!({ "view": view })))
    }
    .await
    .into_response()
}

async fn change_view(
    State(routes): State<Routes>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Query(q): Query<TokenQuery>,
    Json(body): Json<ViewChange>,
) -> Response {
    async {
        let c = caller(&routes, &headers, q.token.as_deref()).await?;
        let view = ops::change_view(
            c.parts.store.as_ref(),
            &c.person,
            id,
            body.name.as_deref(),
            body.calendars.as_deref(),
        )
        .await
        .map_err(refused)?;
        Ok::<_, ConversationError>(Json(json!({ "view": view })))
    }
    .await
    .into_response()
}

async fn remove_view(
    State(routes): State<Routes>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Query(q): Query<TokenQuery>,
) -> Response {
    async {
        let c = caller(&routes, &headers, q.token.as_deref()).await?;
        ops::remove_view(c.parts.store.as_ref(), &c.person, id)
            .await
            .map_err(refused)?;
        Ok::<_, ConversationError>(Json(json!({ "removed": true })))
    }
    .await
    .into_response()
}

async fn create_event(
    State(routes): State<Routes>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Query(q): Query<TokenQuery>,
    Json(fields): Json<Fields>,
) -> Response {
    async {
        let c = caller(&routes, &headers, q.token.as_deref()).await?;
        let made = ops::create_event(c.parts.store.as_ref(), &c.person, id, &fields)
            .await
            .map_err(refused)?;
        Ok::<_, ConversationError>(Json(json!({ "occurrence": made })))
    }
    .await
    .into_response()
}

async fn edit_event(
    State(routes): State<Routes>,
    headers: HeaderMap,
    Path((id, event)): Path<(Uuid, Uuid)>,
    Query(q): Query<TokenQuery>,
    Json(edit): Json<Edit>,
) -> Response {
    async {
        let c = caller(&routes, &headers, q.token.as_deref()).await?;
        let changed = ops::edit_event(c.parts.store.as_ref(), &c.person, id, event, &edit)
            .await
            .map_err(refused)?;
        Ok::<_, ConversationError>(Json(json!({ "occurrence": changed })))
    }
    .await
    .into_response()
}

async fn delete_event(
    State(routes): State<Routes>,
    headers: HeaderMap,
    Path((id, event)): Path<(Uuid, Uuid)>,
    Query(q): Query<DeleteQuery>,
) -> Response {
    async {
        let c = caller(&routes, &headers, q.token.as_deref()).await?;
        let removal = Removal {
            scope: q.scope,
            occurrence: q.occurrence,
            revision: q.revision,
        };
        ops::delete_event(c.parts.store.as_ref(), &c.person, id, event, removal)
            .await
            .map_err(refused)?;
        Ok::<_, ConversationError>(Json(json!({ "removed": true })))
    }
    .await
    .into_response()
}

async fn restore_occurrence(
    State(routes): State<Routes>,
    headers: HeaderMap,
    Path((id, event)): Path<(Uuid, Uuid)>,
    Query(q): Query<TokenQuery>,
    Json(body): Json<Restore>,
) -> Response {
    async {
        let c = caller(&routes, &headers, q.token.as_deref()).await?;
        let back = ops::restore_occurrence(
            c.parts.store.as_ref(),
            &c.person,
            id,
            event,
            body.occurrence,
        )
        .await
        .map_err(refused)?;
        Ok::<_, ConversationError>(Json(json!({ "occurrence": back })))
    }
    .await
    .into_response()
}

async fn act(
    State(routes): State<Routes>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(body): Json<Act>,
) -> Response {
    async {
        let c = caller(&routes, &headers, q.token.as_deref()).await?;
        let answer = acts::act(&c.parts, &c.person, &c.agent, body)
            .await
            .map_err(refused)?;
        Ok::<_, ConversationError>(Json(answer))
    }
    .await
    .into_response()
}

async fn act_state(
    State(routes): State<Routes>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Query(q): Query<TokenQuery>,
) -> Response {
    async {
        let c = caller(&routes, &headers, q.token.as_deref()).await?;
        let shown = acts::state(c.parts.store.as_ref(), &c.person, id)
            .await
            .map_err(refused)?;
        Ok::<_, ConversationError>(Json(json!({ "act": shown })))
    }
    .await
    .into_response()
}

async fn undo(
    State(routes): State<Routes>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Query(q): Query<TokenQuery>,
) -> Response {
    async {
        let c = caller(&routes, &headers, q.token.as_deref()).await?;
        let answer = acts::undo(&c.parts, &c.person, &c.agent, id)
            .await
            .map_err(refused)?;
        Ok::<_, ConversationError>(Json(answer))
    }
    .await
    .into_response()
}
