//! Desk's routes for the person's calendars on this hub: the calendars and
//! views they keep, the Google, Mac and iCloud calendars they could add,
//! their iCloud login, what their calendars show together, free time, and
//! the events of Desk calendars. And Desk.app's own, with the hub's token
//! alone: the asks it carries to the Mac's calendars, and word that they
//! changed.

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, post};
use axum::{Json, Router};
use chrono::NaiveTime;
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;
use workforce_desk::conversations::ConversationError;

use super::free::Wanted;
use super::mac::{self, Answer};
use super::ops::{self, Adding, Edit, Fields, Parts, Refusal, Scope, Teammates};
use super::when::{hub_zone, instant, Window, Zone};
use super::Change;
use crate::desk_conversations::HubConversations;
use crate::gateway::GatewayState;

pub fn router(state: Arc<GatewayState>) -> Router {
    Router::new()
        .route("/api/desk/calendars", get(list).post(add))
        .route("/api/desk/calendars/google", get(google))
        .route("/api/desk/calendars/mac", get(on_mac))
        .route(
            "/api/desk/calendars/icloud",
            get(icloud).post(connect_icloud).delete(forget_icloud),
        )
        .route("/api/desk/calendars/mac/relay", get(take))
        .route(
            "/api/desk/calendars/mac/relay/{id}",
            post(answer).layer(DefaultBodyLimit::max(mac::MOST_ANSWER)),
        )
        .route("/api/desk/calendars/mac/changed", post(mac_changed))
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
        .with_state(state)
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
struct LoginBody {
    apple_id: String,
    password: String,
}

#[derive(Debug, Deserialize)]
struct ViewBody {
    name: String,
    calendars: Vec<Uuid>,
}

#[derive(Debug, Default, Deserialize)]
struct DeleteQuery {
    token: Option<String>,
    #[serde(default)]
    scope: Scope,
    occurrence: Option<chrono::DateTime<chrono::Utc>>,
}

struct Caller {
    person: String,
    agent: String,
    parts: Parts,
}

async fn caller(
    state: &Arc<GatewayState>,
    headers: &HeaderMap,
    token: Option<&str>,
) -> Result<Caller, ConversationError> {
    let person = HubConversations(Arc::clone(state))
        .person(headers, token)
        .await?;
    let parts = Parts::of_hub()
        .ok_or_else(|| ConversationError::Unavailable("this hub keeps no calendars".into()))?;
    let agent = state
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
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
) -> Response {
    async {
        let c = caller(&state, &headers, q.token.as_deref()).await?;
        let listed = ops::listing(c.parts.store.as_ref(), &c.person)
            .await
            .map_err(refused)?;
        Ok::<_, ConversationError>(Json(listed))
    }
    .await
    .into_response()
}

async fn add(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(adding): Json<Adding>,
) -> Response {
    async {
        let c = caller(&state, &headers, q.token.as_deref()).await?;
        let added = ops::add(&c.parts, &c.person, &c.agent, adding)
            .await
            .map_err(refused)?;
        Ok::<_, ConversationError>(Json(json!({ "calendar": ops::shown(&added, None) })))
    }
    .await
    .into_response()
}

async fn change(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Query(q): Query<TokenQuery>,
    Json(body): Json<Change>,
) -> Response {
    async {
        let c = caller(&state, &headers, q.token.as_deref()).await?;
        let changed = ops::change(c.parts.store.as_ref(), &c.person, id, body)
            .await
            .map_err(refused)?;
        Ok::<_, ConversationError>(Json(json!({ "calendar": ops::shown(&changed, None) })))
    }
    .await
    .into_response()
}

async fn remove(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Query(q): Query<TokenQuery>,
) -> Response {
    async {
        let c = caller(&state, &headers, q.token.as_deref()).await?;
        ops::remove(c.parts.store.as_ref(), &c.person, id)
            .await
            .map_err(refused)?;
        Ok::<_, ConversationError>(Json(json!({ "removed": true })))
    }
    .await
    .into_response()
}

async fn google(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
) -> Response {
    async {
        let c = caller(&state, &headers, q.token.as_deref()).await?;
        let accounts = ops::google_accounts(&c.parts, &c.person, &c.agent)
            .await
            .map_err(refused)?;
        Ok::<_, ConversationError>(Json(json!({ "accounts": accounts })))
    }
    .await
    .into_response()
}

async fn events(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Query(q): Query<WindowQuery>,
) -> Response {
    async {
        let c = caller(&state, &headers, q.token.as_deref()).await?;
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
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(body): Json<FreeBody>,
) -> Response {
    async {
        let c = caller(&state, &headers, q.token.as_deref()).await?;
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
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(body): Json<ViewBody>,
) -> Response {
    async {
        let c = caller(&state, &headers, q.token.as_deref()).await?;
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
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Query(q): Query<TokenQuery>,
    Json(body): Json<ViewBody>,
) -> Response {
    async {
        let c = caller(&state, &headers, q.token.as_deref()).await?;
        let view = ops::save_view(
            c.parts.store.as_ref(),
            &c.person,
            Some(id),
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

async fn remove_view(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Query(q): Query<TokenQuery>,
) -> Response {
    async {
        let c = caller(&state, &headers, q.token.as_deref()).await?;
        ops::remove_view(c.parts.store.as_ref(), &c.person, id)
            .await
            .map_err(refused)?;
        Ok::<_, ConversationError>(Json(json!({ "removed": true })))
    }
    .await
    .into_response()
}

async fn create_event(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Query(q): Query<TokenQuery>,
    Json(fields): Json<Fields>,
) -> Response {
    async {
        let c = caller(&state, &headers, q.token.as_deref()).await?;
        let made = ops::create_event(c.parts.store.as_ref(), &c.person, id, &fields)
            .await
            .map_err(refused)?;
        Ok::<_, ConversationError>(Json(json!({ "occurrence": made })))
    }
    .await
    .into_response()
}

async fn edit_event(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Path((id, event)): Path<(Uuid, Uuid)>,
    Query(q): Query<TokenQuery>,
    Json(edit): Json<Edit>,
) -> Response {
    async {
        let c = caller(&state, &headers, q.token.as_deref()).await?;
        let changed = ops::edit_event(c.parts.store.as_ref(), &c.person, id, event, &edit)
            .await
            .map_err(refused)?;
        Ok::<_, ConversationError>(Json(json!({ "occurrence": changed })))
    }
    .await
    .into_response()
}

async fn delete_event(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Path((id, event)): Path<(Uuid, Uuid)>,
    Query(q): Query<DeleteQuery>,
) -> Response {
    async {
        let c = caller(&state, &headers, q.token.as_deref()).await?;
        ops::delete_event(
            c.parts.store.as_ref(),
            &c.person,
            id,
            event,
            q.scope,
            q.occurrence,
        )
        .await
        .map_err(refused)?;
        Ok::<_, ConversationError>(Json(json!({ "removed": true })))
    }
    .await
    .into_response()
}

async fn on_mac(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
) -> Response {
    async {
        let c = caller(&state, &headers, q.token.as_deref()).await?;
        if !mac::offered_here() {
            return Err(ConversationError::Invalid(
                "This hub isn't the one Desk runs on a Mac, so it has no Mac calendars.".into(),
            ));
        }
        let offer = mac::offer(&c.parts, &c.person).await.map_err(refused)?;
        Ok::<_, ConversationError>(Json(offer))
    }
    .await
    .into_response()
}

async fn icloud(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
) -> Response {
    async {
        let c = caller(&state, &headers, q.token.as_deref()).await?;
        let account = super::icloud::account(&c.parts.icloud, c.parts.store.as_ref(), &c.person)
            .await
            .map_err(refused)?;
        Ok::<_, ConversationError>(Json(account))
    }
    .await
    .into_response()
}

async fn connect_icloud(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(body): Json<LoginBody>,
) -> Response {
    async {
        let c = caller(&state, &headers, q.token.as_deref()).await?;
        let login = super::icloud::login_of(&body.apple_id, &body.password).map_err(refused)?;
        let account =
            super::icloud::connect(&c.parts.icloud, c.parts.store.as_ref(), &c.person, login)
                .await
                .map_err(refused)?;
        Ok::<_, ConversationError>(Json(account))
    }
    .await
    .into_response()
}

async fn forget_icloud(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
) -> Response {
    async {
        let c = caller(&state, &headers, q.token.as_deref()).await?;
        super::icloud::forget(&c.parts.icloud, &c.person).map_err(refused)?;
        super::changed(&c.person).await;
        Ok::<_, ConversationError>(Json(json!({ "removed": true })))
    }
    .await
    .into_response()
}

/// This hub's parts, for Desk.app's own routes.
fn native_parts() -> Result<Parts, Response> {
    Parts::of_hub().ok_or_else(|| {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "this hub keeps no calendars" })),
        )
            .into_response()
    })
}

/// Desk.app takes the asks waiting for the Mac's calendars.
async fn take(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
) -> Response {
    if let Some(refused) = crate::desk_crew::relay::not_native(&state, &headers, q.token.as_deref())
    {
        return refused;
    }
    match native_parts() {
        Ok(parts) => Json(json!({ "calls": parts.mac.take().await })).into_response(),
        Err(unavailable) => unavailable,
    }
}

/// Desk.app's answer to one ask, once.
async fn answer(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Path(id): Path<Uuid>,
    body: Bytes,
) -> Response {
    if let Some(refused) = crate::desk_crew::relay::not_native(&state, &headers, q.token.as_deref())
    {
        return refused;
    }
    let parts = match native_parts() {
        Ok(parts) => parts,
        Err(unavailable) => return unavailable,
    };
    let Ok(answer) = serde_json::from_slice::<Answer>(&body) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "that isn't an answer" })),
        )
            .into_response();
    };
    match parts.mac.answer(id, answer) {
        true => StatusCode::NO_CONTENT.into_response(),
        false => (
            StatusCode::GONE,
            Json(json!({ "error": "no ask waits for that answer" })),
        )
            .into_response(),
    }
}

/// Desk.app says the Mac's calendars changed: they are sent again.
async fn mac_changed(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
) -> Response {
    if let Some(refused) = crate::desk_crew::relay::not_native(&state, &headers, q.token.as_deref())
    {
        return refused;
    }
    match native_parts() {
        Ok(parts) => {
            mac::resend(&parts);
            StatusCode::NO_CONTENT.into_response()
        }
        Err(unavailable) => unavailable,
    }
}
