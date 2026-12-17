//! The person's reminders with an agent, as Desk lists, makes, edits and
//! deletes them: `/api/agents/{id}/reminders`.
//!
//! Each is a reminder job on that agent's scheduler, the person's own,
//! ringing in their Desk DM with the agent as its `alarm` sets over the
//! agent's own settings there. Its terms ([`ReminderPlan`]) are kept with it
//! so Desk opens it again as it was saved; one may follow a scheduled job,
//! going off each time that job's run ends.
//!
//! [`ReminderPlan`]: crate::hub_core::reminders::ReminderPlan

use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, put};
use axum::{Json, Router};
use serde_json::{json, Value};

use crate::gateway::{
    authorise_agent_reader, authorize_schedule_mutation, find_scheduled_job, schedule_visible,
    CallerContext, GatewayState, WsQuery,
};
use crate::hosts::SchedulerHost;
use crate::hub_core::reminders::Reminder;
use crate::hub_core::schedules::{ScheduledJob, OWNER_TOKEN_EDITOR};

type Answer = (StatusCode, Json<Value>);

/// The routes Desk keeps the person's reminders with on.
pub fn router(state: Arc<GatewayState>) -> Router {
    Router::new()
        .route("/api/agents/{id}/reminders", get(list).post(create))
        .route(
            "/api/agents/{id}/reminders/{reminder}",
            put(edit).delete(remove),
        )
        .with_state(state)
}

fn refused(status: StatusCode, error: impl Into<String>) -> Answer {
    (status, Json(json!({ "error": error.into() })))
}

/// A reminder as Desk reads it, with the agent it is with.
fn shown(job: &ScheduledJob, agent: &str) -> Value {
    let mut value = crate::api::serialize_job(job);
    value["agent_id"] = json!(agent);
    value
}

/// The agent's scheduler, and the caller as one whose reminders it may keep.
async fn scheduler_for(
    state: &GatewayState,
    headers: &axum::http::HeaderMap,
    query: &WsQuery,
    agent: &str,
) -> Result<(Arc<dyn SchedulerHost>, CallerContext), Answer> {
    let (service, caller) =
        authorise_agent_reader(state, headers, query.token.as_deref(), agent).await?;
    let scheduler = service.scheduler.clone().ok_or_else(|| {
        refused(
            StatusCode::SERVICE_UNAVAILABLE,
            "This agent keeps no reminders",
        )
    })?;
    Ok((scheduler, caller))
}

/// Who a reminder the caller makes is for: the person, or the paired Desk
/// that names nobody else.
fn person(caller: &CallerContext) -> Result<String, Answer> {
    caller
        .identity_id
        .clone()
        .or_else(|| caller.device_id.clone())
        .ok_or_else(|| {
            refused(
                StatusCode::FORBIDDEN,
                "Reminders are kept for a person: sign in to keep one",
            )
        })
}

/// Why `reminder` can't follow the job it names, if it can't: the job must
/// be a scheduled job (not a reminder) the caller can see.
async fn check_follows(
    state: &GatewayState,
    caller: &CallerContext,
    reminder: &Reminder,
) -> Result<(), Answer> {
    let Some(id) = reminder.plan.after_job() else {
        return Ok(());
    };
    match find_scheduled_job(state, id).await {
        Some((_, job)) if schedule_visible(&job, caller) && !job.is_reminder => Ok(()),
        _ => Err(refused(
            StatusCode::BAD_REQUEST,
            "There is no such scheduled job to follow",
        )),
    }
}

/// The reminder `id` on this agent's scheduler, when the caller may change it.
async fn own_reminder(
    scheduler: &Arc<dyn SchedulerHost>,
    caller: &CallerContext,
    id: &str,
) -> Result<ScheduledJob, Answer> {
    let not_found = || refused(StatusCode::NOT_FOUND, "No such reminder");
    let job = scheduler
        .get_job(id)
        .await
        .filter(|j| j.is_reminder)
        .ok_or_else(not_found)?;
    // Not found, the same as one that isn't there, so another person's
    // reminder ids can't be probed.
    authorize_schedule_mutation(&job, caller).map_err(|_| not_found())?;
    Ok(job)
}

/// `GET /api/agents/{id}/reminders` — the caller's reminders with the agent,
/// soonest first, those with no time to go off (followers, done) last.
async fn list(
    Path(agent): Path<String>,
    Query(query): Query<WsQuery>,
    headers: axum::http::HeaderMap,
    State(state): State<Arc<GatewayState>>,
) -> Result<Json<Value>, Answer> {
    let (scheduler, caller) = scheduler_for(&state, &headers, &query, &agent).await?;
    let mut mine: Vec<ScheduledJob> = scheduler
        .list_jobs()
        .await
        .into_iter()
        .filter(|j| j.is_reminder && j.owner().is_some_and(|o| caller.owns(o)))
        .collect();
    mine.sort_by_key(|j| (j.next_run.is_none(), j.next_run, j.created_at));
    Ok(Json(json!({
        "reminders": mine.iter().map(|j| shown(j, &agent)).collect::<Vec<_>>(),
    })))
}

/// `POST /api/agents/{id}/reminders` — make a reminder with the agent.
async fn create(
    Path(agent): Path<String>,
    Query(query): Query<WsQuery>,
    headers: axum::http::HeaderMap,
    State(state): State<Arc<GatewayState>>,
    Json(reminder): Json<Reminder>,
) -> Result<Answer, Answer> {
    let (scheduler, caller) = scheduler_for(&state, &headers, &query, &agent).await?;
    let owner = person(&caller)?;
    check_follows(&state, &caller, &reminder).await?;
    let job = scheduler
        .add_reminder(&owner, reminder)
        .await
        .map_err(|e| refused(StatusCode::BAD_REQUEST, e))?;
    Ok((
        StatusCode::CREATED,
        Json(json!({ "reminder": shown(&job, &agent) })),
    ))
}

/// `PUT /api/agents/{id}/reminders/{reminder}` — set one of the caller's
/// reminders to what Desk sends, whole.
async fn edit(
    Path((agent, id)): Path<(String, String)>,
    Query(query): Query<WsQuery>,
    headers: axum::http::HeaderMap,
    State(state): State<Arc<GatewayState>>,
    Json(reminder): Json<Reminder>,
) -> Result<Json<Value>, Answer> {
    let (scheduler, caller) = scheduler_for(&state, &headers, &query, &agent).await?;
    own_reminder(&scheduler, &caller, &id).await?;
    check_follows(&state, &caller, &reminder).await?;
    let editor = caller
        .identity_id
        .as_deref()
        .or(caller.device_id.as_deref())
        .unwrap_or(OWNER_TOKEN_EDITOR);
    let job = scheduler
        .edit_reminder(&id, reminder, editor)
        .await
        .map_err(|e| refused(StatusCode::BAD_REQUEST, e))?
        .ok_or_else(|| refused(StatusCode::NOT_FOUND, "No such reminder"))?;
    Ok(Json(json!({ "reminder": shown(&job, &agent) })))
}

/// `DELETE /api/agents/{id}/reminders/{reminder}` — delete one of the
/// caller's reminders.
async fn remove(
    Path((agent, id)): Path<(String, String)>,
    Query(query): Query<WsQuery>,
    headers: axum::http::HeaderMap,
    State(state): State<Arc<GatewayState>>,
) -> Result<Json<Value>, Answer> {
    let (scheduler, caller) = scheduler_for(&state, &headers, &query, &agent).await?;
    own_reminder(&scheduler, &caller, &id).await?;
    scheduler.remove_job(&id).await;
    Ok(Json(json!({ "deleted": true, "id": id })))
}
