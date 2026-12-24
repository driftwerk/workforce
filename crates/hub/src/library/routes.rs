//! Desk's routes for the person's Library on this hub: what it holds, one
//! item, the data of the feeds on their screen (which they so watch),
//! publishing or removing their own items, copying an item Desk was shown on
//! another hub into it, running an app's action with a click or undoing
//! one, and their dashboards, each saved only over the revision it was read
//! at.

use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::Utc;
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;
use workforce_desk::conversations::ConversationError;

use super::act::{self, Actor, Click};
use super::dashboard::{self, Plan};
use super::inline::{self, CopyAsk};
use super::ops::{self, Ask, Refusal};
use super::streams::HubStreams;
use super::{Filter, Kind, LibraryStore, Status};
use crate::approvals::grant;
use crate::desk_conversations::desk_person;
use crate::gateway::{resolve_caller_context, GatewayState};

pub fn router(state: Arc<GatewayState>) -> Router {
    Router::new()
        .route("/api/desk/library", get(list))
        .route("/api/desk/library/feeds/read", post(read))
        .route("/api/desk/library/copy", post(copy))
        .route("/api/desk/library/{id}", get(one).delete(remove))
        .route("/api/desk/library/{id}/publish", post(publish))
        .route("/api/desk/library/apps/{id}/act", post(click))
        .route("/api/desk/library/undo/{action}", post(undo))
        .route("/api/desk/library/{id}/allow", post(allow))
        .route("/api/desk/dashboards", get(dashboards).post(new_dashboard))
        .route(
            "/api/desk/dashboards/{id}",
            get(one_dashboard)
                .put(save_dashboard)
                .delete(remove_dashboard),
        )
        .with_state(state)
}

#[derive(Debug, Default, Deserialize)]
struct TokenQuery {
    token: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct OneQuery {
    token: Option<String>,
    v: Option<i32>,
}

#[derive(Debug, Default, Deserialize)]
struct ListQuery {
    token: Option<String>,
    kind: Option<Kind>,
    status: Option<Status>,
    q: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ReadBody {
    feeds: Vec<Ask>,
}

#[derive(Debug, Default, Deserialize)]
struct RemoveQuery {
    token: Option<String>,
    #[serde(default)]
    force: bool,
}

#[derive(Debug, Deserialize)]
struct NewDashboardBody {
    name: String,
    preset: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SaveDashboardBody {
    revision: i32,
    plan: Plan,
}

#[derive(Debug, Default, Deserialize)]
struct PublishBody {
    version: Option<i32>,
    #[serde(default)]
    draft: bool,
}

/// Who asks, and the Library they ask of.
struct Caller {
    person: String,
    store: Arc<dyn LibraryStore>,
    streams: HubStreams,
}

async fn caller(
    state: &Arc<GatewayState>,
    headers: &HeaderMap,
    token: Option<&str>,
) -> Result<Caller, ConversationError> {
    let context = resolve_caller_context(state, headers, token).await;
    let person = desk_person(state, &context)?;
    let store = super::installed()
        .ok_or_else(|| ConversationError::Unavailable("this hub keeps no Library".into()))?;
    Ok(Caller {
        person,
        store,
        streams: HubStreams::new(Arc::clone(state), context),
    })
}

fn acting() -> Result<Arc<dyn Actor>, ConversationError> {
    act::actor().ok_or_else(|| ConversationError::Unavailable("this hub runs no apps yet".into()))
}

fn refused(refusal: Refusal) -> ConversationError {
    match refusal {
        Refusal::Missing(said) => ConversationError::NotFound(said),
        Refusal::Invalid(said) => ConversationError::Invalid(said),
        Refusal::Broken(said) => ConversationError::Internal(said),
    }
}

async fn list(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Query(q): Query<ListQuery>,
) -> Response {
    async {
        let Caller { person, store, .. } = caller(&state, &headers, q.token.as_deref()).await?;
        let filter = Filter {
            kind: q.kind,
            status: q.status,
            search: q.q.filter(|s| !s.trim().is_empty()),
        };
        let found = ops::list(store.as_ref(), &person, &filter)
            .await
            .map_err(refused)?;
        Ok::<_, ConversationError>(Json(
            json!({ "items": found.iter().map(|item| item.json(true)).collect::<Vec<_>>() }),
        ))
    }
    .await
    .into_response()
}

async fn one(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Query(q): Query<OneQuery>,
) -> Response {
    async {
        let Caller {
            person,
            store,
            streams,
        } = caller(&state, &headers, q.token.as_deref()).await?;
        let view = ops::view(store.as_ref(), &streams, &person, id, q.v)
            .await
            .map_err(refused)?;
        Ok::<_, ConversationError>(Json(view))
    }
    .await
    .into_response()
}

async fn read(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(body): Json<ReadBody>,
) -> Response {
    async {
        let Caller {
            person,
            store,
            streams,
        } = caller(&state, &headers, q.token.as_deref()).await?;
        let read = ops::read_feeds(store.as_ref(), &streams, &person, &body.feeds, Utc::now())
            .await
            .map_err(refused)?;
        Ok::<_, ConversationError>(Json(read))
    }
    .await
    .into_response()
}

async fn copy(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(body): Json<CopyAsk>,
) -> Response {
    async {
        let Caller { person, store, .. } = caller(&state, &headers, q.token.as_deref()).await?;
        let hub = body.hub.clone();
        let entry = inline::copy(store.as_ref(), &person, body)
            .await
            .map_err(refused)?;
        Ok::<_, ConversationError>(Json(
            json!({ "item": ops::summary(&entry), "said": inline::copied_said(&entry, &hub) }),
        ))
    }
    .await
    .into_response()
}

async fn publish(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Query(q): Query<TokenQuery>,
    Json(body): Json<PublishBody>,
) -> Response {
    async {
        let Caller { person, store, .. } = caller(&state, &headers, q.token.as_deref()).await?;
        let entry = ops::publish(store.as_ref(), &person, id, body.version, body.draft)
            .await
            .map_err(refused)?;
        Ok::<_, ConversationError>(Json(
            json!({ "item": ops::summary(&entry), "said": ops::published_said(&entry) }),
        ))
    }
    .await
    .into_response()
}

/// `POST /api/desk/library/{id}/allow`: the grant ask for the skill the
/// caller's feed `id` waits for, raised or the one already waiting, for
/// them to answer as they would its card: the request, its question and
/// what it may do, and whether they may allow it for everyone. None when
/// the skill may already use its tools.
async fn allow(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Query(q): Query<TokenQuery>,
) -> Response {
    async {
        let Caller { person, store, .. } = caller(&state, &headers, q.token.as_deref()).await?;
        let (agent, skill) = ops::waiting_grant(store.as_ref(), &person, id)
            .await
            .map_err(refused)?;
        let service = state.registry.get(&agent).ok_or_else(|| {
            ConversationError::NotFound("The agent that made it isn't here any more.".into())
        })?;
        if crate::wasm_skill_tools::global_skill_store()
            .and_then(|skills| skills.get_installed(&skill))
            .is_some_and(|installed| crate::skill_bank::reads_bank(&installed.manifest))
        {
            return Err(ConversationError::Invalid(
                "A feed never reads your bank.".into(),
            ));
        }
        let raised = grant::raise(&service, &person, &skill, grant::Asking::Floor)
            .await
            .map_err(|refusal| ConversationError::Invalid(refusal.to_string()))?;
        let request_id = match raised {
            grant::Raised::Held => {
                super::granted(&skill, Some(&person)).await;
                return Ok(Json(json!({ "ask": null })));
            }
            grant::Raised::Asked { request_id, .. } => request_id,
        };
        let (row, ask) = service
            .pending_approval_store
            .read()
            .clone()
            .and_then(|kept| kept.get(&request_id).ok().flatten())
            .and_then(|row| grant::Ask::of_row(&row).map(|ask| (row, ask)))
            .ok_or_else(|| ConversationError::Internal("The ask couldn't be read.".into()))?;
        Ok::<_, ConversationError>(Json(json!({
            "ask": {
                "request_id": request_id,
                "question": ask.question(&crate::desk_crew::name_of(&service)),
                "lines": ask.lines(),
                "everyone": grant::offered(&service, &person, &row)["everyone"],
            }
        })))
    }
    .await
    .into_response()
}

async fn remove(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Query(q): Query<RemoveQuery>,
) -> Response {
    async {
        let Caller { person, store, .. } = caller(&state, &headers, q.token.as_deref()).await?;
        ops::delete(store.as_ref(), &person, id, q.force)
            .await
            .map_err(refused)?;
        Ok::<_, ConversationError>(Json(json!({ "removed": true })))
    }
    .await
    .into_response()
}

async fn dashboards(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
) -> Response {
    async {
        let Caller { person, store, .. } = caller(&state, &headers, q.token.as_deref()).await?;
        let found = ops::dashboards_from_overview(store.as_ref(), &person)
            .await
            .map_err(refused)?;
        Ok::<_, ConversationError>(Json(json!({ "dashboards": found })))
    }
    .await
    .into_response()
}

async fn new_dashboard(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(body): Json<NewDashboardBody>,
) -> Response {
    async {
        let Caller { person, store, .. } = caller(&state, &headers, q.token.as_deref()).await?;
        let preset = dashboard::preset(body.preset.as_deref().unwrap_or(dashboard::NEW_PRESET))
            .ok_or_else(|| {
                ConversationError::Invalid(format!(
                    "A layout is one of {}.",
                    dashboard::preset_ids()
                ))
            })?;
        let made = ops::new_dashboard(store.as_ref(), &person, &body.name, preset)
            .await
            .map_err(refused)?;
        Ok::<_, ConversationError>(Json(json!({ "dashboard": made })))
    }
    .await
    .into_response()
}

async fn one_dashboard(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Query(q): Query<TokenQuery>,
) -> Response {
    async {
        let Caller { person, store, .. } = caller(&state, &headers, q.token.as_deref()).await?;
        let found = ops::dashboard(store.as_ref(), &person, id)
            .await
            .map_err(refused)?;
        Ok::<_, ConversationError>(Json(json!({ "dashboard": found })))
    }
    .await
    .into_response()
}

async fn save_dashboard(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Query(q): Query<TokenQuery>,
    Json(body): Json<SaveDashboardBody>,
) -> Response {
    async {
        let Caller { person, store, .. } = caller(&state, &headers, q.token.as_deref()).await?;
        let kept = ops::save_dashboard(
            store.as_ref(),
            &person,
            Some((id, body.revision)),
            body.plan,
        )
        .await
        .map_err(refused)?;
        Ok::<_, ConversationError>(Json(kept.json()))
    }
    .await
    .into_response()
}

async fn remove_dashboard(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Query(q): Query<TokenQuery>,
) -> Response {
    async {
        let Caller { person, store, .. } = caller(&state, &headers, q.token.as_deref()).await?;
        ops::delete_dashboard(store.as_ref(), &person, id)
            .await
            .map_err(refused)?;
        Ok::<_, ConversationError>(Json(json!({ "removed": true })))
    }
    .await
    .into_response()
}

async fn click(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Query(q): Query<TokenQuery>,
    Json(body): Json<Click>,
) -> Response {
    async {
        let Caller { person, store, .. } = caller(&state, &headers, q.token.as_deref()).await?;
        let done = act::act(store.as_ref(), acting()?.as_ref(), &person, id, &body)
            .await
            .map_err(refused)?;
        Ok::<_, ConversationError>(Json(done))
    }
    .await
    .into_response()
}

async fn undo(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Path(action): Path<Uuid>,
    Query(q): Query<TokenQuery>,
) -> Response {
    async {
        let Caller { person, store, .. } = caller(&state, &headers, q.token.as_deref()).await?;
        let undone = act::undo(store.as_ref(), acting()?.as_ref(), &person, action)
            .await
            .map_err(refused)?;
        Ok::<_, ConversationError>(Json(undone))
    }
    .await
    .into_response()
}
