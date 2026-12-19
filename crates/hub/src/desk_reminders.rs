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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::serve::{AgentService, Compose as _};
    use axum::body::Body;
    use axum::http::Request;

    /// A hub serving an agent of Alice's, with a scheduler, and Alice and
    /// Bob as members: what signs each in, and who Alice is.
    async fn hub() -> (Arc<AgentService>, Arc<GatewayState>, String, [String; 2]) {
        use workforce_identity::store::IdentityStore;
        use workforce_identity::types::{Identity, IdentityRole};
        let people = ["Alice", "Bob"].map(|name| Identity::new(name, IdentityRole::Member));
        let alice_id = people[0].id.to_string();
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = workforce_common::settings::WorkforceConfig::default();
        cfg.hub.data_dir = tmp.path().to_string_lossy().to_string();
        cfg.memory.db_path = tmp.path().join("memory.db").to_string_lossy().into_owned();
        cfg.llm.api_key = Some("test-key".into());
        cfg.agents = vec![workforce_common::settings::AgentConfig {
            id: "scout".into(),
            owner_id: Some(alice_id.clone()),
            ..Default::default()
        }];
        std::mem::forget(tmp);
        let service = AgentService::from_config_with_scheduler(cfg, None)
            .await
            .unwrap()
            .0;
        let fixture = crate::remote_mcp::testing::fixture(false);
        let jwt = crate::jwt::JwtConfig::new("a-test-secret-of-at-least-32-bytes!!".into(), 3600)
            .unwrap();
        let tokens = people.map(|person| {
            fixture.identities.create(&person).unwrap();
            crate::jwt::generate_token_with_identity(
                &jwt,
                &person.display_name,
                person.role,
                Some(person.id.to_string()),
            )
            .unwrap()
        });
        let agent = service.agent_id.to_string();
        let state = Arc::new(GatewayState {
            registry: Arc::new(crate::agent_registry::AgentRegistry::from_parts(
                [(agent.clone(), Arc::clone(&service))].into(),
                agent,
            )),
            jwt_config: Some(jwt),
            ..Arc::try_unwrap(fixture.state)
                .ok()
                .expect("the fixture's only handle")
        });
        (service, state, alice_id, tokens)
    }

    async fn ask(
        state: &Arc<GatewayState>,
        method: &str,
        uri: &str,
        token: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut request = Request::builder().method(method).uri(uri);
        if let Some(token) = token {
            request = request.header("authorization", format!("Bearer {token}"));
        }
        let request = match body {
            Some(body) => request
                .header("content-type", "application/json")
                .body(Body::from(body.to_string())),
            None => request.body(Body::empty()),
        }
        .unwrap();
        let (status, _, bytes) = crate::desk_attachments::tests::call(state, request).await;
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    fn reminder(title: &str, repeat: Value) -> Value {
        json!({
            "title": title,
            "note": "A note.",
            "starts": format!("{}-06-01T09:00:00", chrono::Datelike::year(&chrono::Utc::now()) + 1),
            "timezone": "Europe/London",
            "early_minutes": 5,
            "repeat": repeat,
            "alarm": {"position": "center"},
        })
    }

    /// A person makes, lists, edits and deletes their own reminders with an
    /// agent; another person neither sees nor changes them, and one can't
    /// follow a job there is none of.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_person_keeps_their_own_reminders_with_an_agent() {
        let (service, state, alice_id, [alice, bob]) = hub().await;
        let list = format!("/api/agents/{}/reminders", service.agent_id);

        let (status, made) = ask(
            &state,
            "POST",
            &list,
            Some(&alice),
            Some(reminder("Render", json!({"kind": "weekly"}))),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{made}");
        let made = &made["reminder"];
        let id = made["id"].as_str().unwrap().to_string();
        assert_eq!(made["owner"], json!(alice_id));
        assert_eq!(made["is_reminder"], json!(true));
        assert_eq!(made["reminder"]["early_minutes"], json!(5));
        assert_eq!(made["reminder"]["repeat"], json!({"kind": "weekly"}));
        assert_eq!(made["alarm"], json!({"position": "center"}));
        assert_eq!(made["message"], json!("Render\nA note."));
        let one = format!("{list}/{id}");

        let (_, theirs) = ask(&state, "GET", &list, Some(&alice), None).await;
        assert_eq!(theirs["reminders"].as_array().unwrap().len(), 1);
        // Bob can't reach Alice's agent, nor so any reminder with it.
        assert_eq!(
            ask(&state, "GET", &list, Some(&bob), None).await.0,
            StatusCode::NOT_FOUND
        );
        let edit = reminder("Render it", json!({"kind": "daily"}));
        assert_eq!(
            ask(&state, "PUT", &one, Some(&bob), Some(edit.clone()))
                .await
                .0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            ask(&state, "DELETE", &one, Some(&bob), None).await.0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            ask(&state, "GET", &list, None, None).await.0,
            StatusCode::UNAUTHORIZED
        );

        let (status, edited) = ask(&state, "PUT", &one, Some(&alice), Some(edit)).await;
        assert_eq!(status, StatusCode::OK, "{edited}");
        assert_eq!(edited["reminder"]["name"], json!("Render it"));
        assert_eq!(
            edited["reminder"]["reminder"]["repeat"],
            json!({"kind": "daily"})
        );

        let nowhere = reminder("Check", json!({"kind": "after_job", "job": "no-such-job"}));
        assert_eq!(
            ask(&state, "POST", &list, Some(&alice), Some(nowhere))
                .await
                .0,
            StatusCode::BAD_REQUEST
        );
        let mut late = reminder("Late", json!({"kind": "once"}));
        late["starts"] = json!("2020-01-01T09:00:00");
        let (status, refusal) = ask(&state, "POST", &list, Some(&alice), Some(late)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(refusal["error"].as_str().unwrap().contains("passed"));

        assert_eq!(
            ask(&state, "DELETE", &one, Some(&alice), None).await.0,
            StatusCode::OK
        );
        let (_, gone) = ask(&state, "GET", &list, Some(&alice), None).await;
        assert_eq!(gone["reminders"], json!([]));
    }

    /// Each reminder says where it goes off: one made in Desk goes off on
    /// Desk, one set on Slack (outside any Desk turn) goes off there.
    #[tokio::test(flavor = "multi_thread")]
    async fn each_reminder_says_where_it_goes_off() {
        use crate::hub_core::schedules::{JobPayload, Schedule};
        let (service, state, alice_id, [alice, _]) = hub().await;
        let list = format!("/api/agents/{}/reminders", service.agent_id);
        let (status, _) = ask(
            &state,
            "POST",
            &list,
            Some(&alice),
            Some(reminder("Render", json!({"kind": "daily"}))),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        service
            .scheduler
            .as_ref()
            .unwrap()
            .add_job_owned(
                "Drink water",
                None,
                Schedule::Every {
                    every_secs: 3600,
                    anchor: None,
                },
                JobPayload::Reminder {
                    text: "Drink water".into(),
                    user_id: alice_id.clone(),
                },
                Some(alice_id),
                None,
            )
            .await
            .unwrap();

        let (_, listed) = ask(&state, "GET", &list, Some(&alice), None).await;
        let surfaces: std::collections::BTreeMap<_, _> = listed["reminders"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| {
                (
                    r["name"].as_str().unwrap(),
                    r["deliver_to"]["surface"].clone(),
                )
            })
            .collect();
        assert_eq!(
            surfaces,
            std::collections::BTreeMap::from([
                ("Drink water", Value::Null),
                ("Render", json!("desk"))
            ])
        );
    }
}
