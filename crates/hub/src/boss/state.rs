//! What Desk's banner over a boss's conversation says (DW-868 §8.1):
//! whether a turn of it runs, what it waits on, or what paused it and what
//! ends that. Read from where every replica keeps it, and only ever for
//! the person whose conversations they are.
//!
//! - `GET /api/desk/boss/{agent}/state`: the person's conversations with
//!   the boss `agent`, each with its standing. A classic boss has none.
//! - `POST /api/desk/boss/{agent}/resume`: lifts the person's Stop, and a
//!   pause for failing turns, from each of them, and wakes them.

use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

use super::store::{Conversation, PauseWhy, Tally};
use super::{conversation, Bosses};
use crate::desk_crew::CrewHub;
use crate::gateway::{resolve_caller_context, AuthFailure, CallerContext, GatewayState};

/// What a turn of a conversation is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Doing {
    /// A turn has notices in hand.
    Running,
    /// No turn runs: what it waits on is in its counts.
    Waiting,
    Paused,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Paused {
    /// [`PauseWhy::as_str`].
    pub why: &'static str,
    pub at: DateTime<Utc>,
    /// When it lifts by itself: a plan's reset, a budget's midnight, the
    /// next try after failing.
    pub until: Option<DateTime<Utc>>,
}

/// One conversation as its banner shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Standing {
    pub id: Uuid,
    /// `main`, or the bossed group's key.
    pub scope: String,
    pub doing: Doing,
    pub paused: Option<Paused>,
    /// Turns failed in a row, and the latest failure.
    pub failures: i32,
    pub last_failure: Option<String>,
    pub pending: u64,
    pub open_work: u64,
    pub open_watches: u64,
    /// The banner's words.
    pub said: String,
}

/// `c` as its banner shows it at `now`, holding `t`, its times read in `tz`.
pub fn standing(c: &Conversation, t: Tally, now: DateTime<Utc>, tz: Tz) -> Standing {
    let paused = c.pause.as_ref().map(|p| Paused {
        why: p.why.as_str(),
        at: p.at,
        until: p.until,
    });
    let doing = match (&paused, t.given) {
        (Some(_), _) => Doing::Paused,
        (None, 0) => Doing::Waiting,
        (None, _) => Doing::Running,
    };
    Standing {
        id: c.id,
        scope: c.key.scope.clone(),
        doing,
        said: said(doing, paused.as_ref(), c, t, |at| {
            crate::desk_crew::plan_limit::at_time(at, now, tz)
        }),
        paused,
        failures: c.failures,
        last_failure: c.last_failure.clone(),
        pending: t.pending,
        open_work: t.open_work,
        open_watches: t.open_watches,
    }
}

/// The banner's words for `c`, doing `doing`.
fn said(
    doing: Doing,
    paused: Option<&Paused>,
    c: &Conversation,
    t: Tally,
    at: impl Fn(DateTime<Utc>) -> String,
) -> String {
    let back = |lead: &str| match paused.and_then(|p| p.until) {
        Some(until) => format!("{lead} at {}", at(until)),
        None => lead.to_string(),
    };
    match (doing, c.pause.as_ref().map(|p| p.why)) {
        (Doing::Running, _) => "Working.".into(),
        (Doing::Waiting, _) => waiting(t),
        (_, Some(PauseWhy::Stop)) => "Paused: you stopped me. Write to me, or resume, to go on.".into(),
        (_, Some(PauseWhy::GlobalStop)) => {
            "Paused: you stopped all of Desk's work. Let it go on again to bring me back.".into()
        }
        (_, Some(PauseWhy::Config)) => {
            "Paused: this boss doesn't run as one conversation now.".into()
        }
        (_, Some(PauseWhy::Plan)) => format!(
            "Paused: your plan's limit is reached; nobody is steering your sessions. {}.",
            back("Back")
        ),
        (_, Some(PauseWhy::Limit)) => format!(
            "Paused at your plan limit, as you asked. {} or when usage is under it, or say \"go on\".",
            back("Back")
        ),
        (_, Some(PauseWhy::Budget)) => format!(
            "Paused: my budget is spent. {}, or raise it.",
            back("Back")
        ),
        (_, Some(PauseWhy::Runaway)) => {
            "Paused: I ran far more turns than usual. Say \"go on\" to let me continue.".into()
        }
        (_, Some(PauseWhy::Failing)) => format!(
            "I'm failing to run ({} in a row: {}). {}.",
            c.failures,
            c.last_failure.as_deref().unwrap_or("no reason given"),
            back("Trying again")
        ),
        (Doing::Paused, None) => waiting(t),
    }
}

/// What a conversation no turn runs waits on, in words.
fn waiting(t: Tally) -> String {
    let some = |n: u64, one: &str, many: &str| match n {
        0 => None,
        1 => Some(format!("1 {one}")),
        n => Some(format!("{n} {many}")),
    };
    let on: Vec<String> = [
        some(t.open_watches, "watch", "watches"),
        some(t.open_work, "open item", "open items"),
    ]
    .into_iter()
    .flatten()
    .collect();
    match (t.pending, on.is_empty()) {
        (1.., _) => "Starting on what came in.".into(),
        (0, true) => "Nothing to do right now.".into(),
        (0, false) => format!("Waiting on {}.", on.join(" and ")),
    }
}

/// The person's conversations with the boss `agent` its banner reads: none
/// set aside.
async fn theirs(bosses: &Bosses, person: &str, agent: &str) -> eyre::Result<Vec<Conversation>> {
    Ok(bosses
        .store
        .of_person(person)
        .await?
        .into_iter()
        .filter(|c| c.key.agent == agent && !conversation::set_aside(c))
        .collect())
}

struct Routes {
    state: Arc<GatewayState>,
    crew: Arc<CrewHub>,
}

type S = State<Arc<Routes>>;

#[derive(Deserialize)]
struct TokenQuery {
    token: Option<String>,
}

/// The banner's routes.
pub(crate) fn routes(state: Arc<GatewayState>, crew: Arc<CrewHub>) -> Router {
    Router::new()
        .route("/api/desk/boss/{agent}/state", get(state_of))
        .route("/api/desk/boss/{agent}/resume", post(resume))
        .with_state(Arc::new(Routes { state, crew }))
}

fn refusal(status: StatusCode, error: &str) -> Response {
    (status, Json(json!({ "error": error }))).into_response()
}

fn failed(e: eyre::Report) -> Response {
    tracing::warn!(error = %format!("{e:#}"), "a boss's conversations couldn't be read");
    refusal(StatusCode::SERVICE_UNAVAILABLE, "unavailable")
}

/// Whose conversations `caller` reads: their identity, else their paired
/// device, as their Desk DM is theirs. Never anyone else's, and never the
/// hub's own token's, which is no one's.
fn person_of(caller: CallerContext) -> Result<String, StatusCode> {
    match caller.auth_failure {
        Some(AuthFailure::InvalidCredentials) => Err(StatusCode::UNAUTHORIZED),
        Some(AuthFailure::StoreError) => Err(StatusCode::SERVICE_UNAVAILABLE),
        None => caller
            .identity_id
            .or(caller.device_id)
            .ok_or(StatusCode::UNAUTHORIZED),
    }
}

/// Who asks, and where their conversations are kept.
async fn asker(
    r: &Routes,
    headers: &HeaderMap,
    token: Option<&str>,
) -> Result<(String, Bosses), Response> {
    let person =
        person_of(resolve_caller_context(&r.state, headers, token).await).map_err(|status| {
            match status {
                StatusCode::UNAUTHORIZED => refusal(status, "unauthorized"),
                _ => refusal(status, "unavailable"),
            }
        })?;
    let bosses = r
        .crew
        .bosses()
        .ok_or_else(|| refusal(StatusCode::NOT_FOUND, "no_conversations"))?;
    Ok((person, bosses))
}

async fn state_of(
    State(r): S,
    h: HeaderMap,
    Path(agent): Path<String>,
    Query(q): Query<TokenQuery>,
) -> Response {
    let (person, bosses) = match asker(&r, &h, q.token.as_deref()).await {
        Ok(found) => found,
        Err(refused) => return refused,
    };
    let runtime = match r.crew.runs_classic(&agent) {
        true => "classic",
        false => "conversation",
    };
    let tz = r
        .crew
        .overseer_named(&agent)
        .map_or(chrono_tz::UTC, |(s, _)| s.config.user_timezone());
    let read = async {
        let mut conversations = Vec::new();
        for c in theirs(&bosses, &person, &agent).await? {
            let t = bosses.store.tally(c.id).await?;
            conversations.push(standing(&c, t, Utc::now(), tz));
        }
        eyre::Ok(conversations)
    };
    match read.await {
        Ok(conversations) => Json(json!({
            "agent": agent,
            "runtime": runtime,
            "conversations": conversations,
        }))
        .into_response(),
        Err(e) => failed(e),
    }
}

async fn resume(
    State(r): S,
    h: HeaderMap,
    Path(agent): Path<String>,
    Query(q): Query<TokenQuery>,
) -> Response {
    let (person, bosses) = match asker(&r, &h, q.token.as_deref()).await {
        Ok(found) => found,
        Err(refused) => return refused,
    };
    let lifted = async {
        let mut lifted = Vec::new();
        for c in theirs(&bosses, &person, &agent).await? {
            if let Some(p) = bosses
                .store
                .resume(c.id, &[PauseWhy::Stop, PauseWhy::Failing])
                .await?
            {
                bosses.bus.kick(c.id).await;
                lifted.push(json!({ "id": c.id, "why": p.why.as_str() }));
            }
        }
        eyre::Ok(lifted)
    };
    match lifted.await {
        Ok(lifted) => Json(json!({ "resumed": lifted })).into_response(),
        Err(e) => failed(e),
    }
}

#[cfg(test)]
mod tests;
