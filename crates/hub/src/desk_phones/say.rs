//! What the person writes an agent of theirs from a phone that reaches it
//! ([`super::reach`]): kept in their DM as theirs, marked with the phone it
//! came from, which holds the agent to what that phone may have done. The
//! reply is read in the conversation, as any other. A phone stops whichever
//! agents it may message; letting a boss go on again is no phone's.

use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::Utc;
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;
use workforce_common::channels::desk::{DeskTurn, DeskTurnContext};
use workforce_common::channels::DESK_CHANNEL;
use workforce_common::redact::tokenize_secrets;
use workforce_common::secret_marker::SecretSource;
use workforce_common::trust::TrustLevel;
use workforce_desk::phone::{Allowed, Phone, PhoneRefused};

use super::reach::{Reach, Unreached};
use crate::boss::person::{given, Via, Words, UNKEPT};
use crate::boss::state::{pause_words, pause_words_on_phone};
use crate::desk_crew::deliver::theirs_mark;
use crate::desk_crew::phone_said::Said;
use crate::desk_crew::plan_limit::at_time;
use crate::desk_crew::CrewHub;
use crate::gateway::{rest_chat_refusal, GatewayState};
use crate::serve::AgentService;

/// The most characters one message holds.
const TEXT_MAX: usize = 20_000;
/// How long a message waits to be kept before the phone is told it isn't
/// yet: its agent is in the middle of a turn.
const KEPT_WITHIN: Duration = Duration::from_secs(10);

/// A message, by the id its app gave it: sent again under it, it is said
/// once.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Say {
    id: Uuid,
    text: String,
}

fn refused(status: StatusCode, why: &str) -> Response {
    (status, Json(json!({ "error": why }))).into_response()
}

/// The agent `agent` of this hub's Desk, with its crew, if a phone that is
/// `allowed` so much reaches it.
fn reached(
    state: &Arc<GatewayState>,
    agent: &str,
    allowed: &Allowed,
) -> Result<(Arc<CrewHub>, Arc<AgentService>), Unreached> {
    let crew = crate::desk_crew::for_state(state).ok_or(Unreached::Unseen)?;
    let service = Reach::new(state, &crew, allowed).to(agent)?;
    Ok((crew, service))
}

/// Says the message to the agent `agent`: 200 with `kept` true once their DM
/// holds it, and why in `paused` when a boss won't answer yet. A 202 with
/// `kept` false is a message this hub holds in memory only, while the agent
/// is busy: the app shows it as on its way and sends it again, under the
/// same id, until `kept` is true.
pub(super) async fn say(
    State((state, phone)): State<(Arc<GatewayState>, Phone)>,
    Path(agent): Path<String>,
    Json(Say { id, text }): Json<Say>,
) -> Response {
    let allowed = match phone.standing().await {
        Ok(allowed) => allowed,
        Err(why) => return why.into_response(),
    };
    let text = text.trim();
    if text.is_empty() {
        return refused(StatusCode::BAD_REQUEST, "Write something first.");
    }
    if text.chars().count() > TEXT_MAX {
        return refused(StatusCode::BAD_REQUEST, "That message is too long.");
    }
    if crate::commands::command_of(text, false).is_some() {
        return PhoneRefused::NotAllowed.into_response();
    }
    let (crew, service) = match reached(&state, &agent, &allowed) {
        Ok(reached) => reached,
        Err(why) => return why.into_response(),
    };
    let person = allowed.person;
    let caller = super::person_caller(&person);
    if let Some(turned_away) = rest_chat_refusal(&state, &agent, &service, &caller, text).await {
        return turned_away.into_response();
    }
    let source = SecretSource::WebGateway {
        user: person.clone(),
    };
    let read = tokenize_secrets(text, DESK_CHANNEL, source).0;
    if crew.runs_classic(&agent) {
        let Some(mut at) = crew.phone_said(service, person, phone.id(), id, read) else {
            return refused(
                StatusCode::TOO_MANY_REQUESTS,
                "Too many of your messages wait here already: try again once some are answered.",
            );
        };
        let settled = at.wait_for(|at| *at != Said::Waiting);
        let settled = tokio::time::timeout(KEPT_WITHIN, settled).await;
        return match settled.map(|at| at.map(|at| *at)) {
            Err(_) => (StatusCode::ACCEPTED, Json(json!({ "kept": false }))).into_response(),
            Ok(Ok(Said::Kept)) => Json(json!({ "kept": true })).into_response(),
            Ok(Ok(Said::Refused(why))) => why.into_response(),
            Ok(_) => refused(StatusCode::SERVICE_UNAVAILABLE, UNKEPT),
        };
    }
    let Some(turn) = DeskTurn::legacy(DESK_CHANNEL) else {
        return refused(StatusCode::SERVICE_UNAVAILABLE, UNKEPT);
    };
    let turn = DeskTurn {
        message: Some(id),
        ..turn
    };
    let dm = match service
        .sessions
        .get_or_create(DESK_CHANNEL, &person, &agent)
    {
        Ok(dm) => dm,
        Err(e) => {
            tracing::warn!(%agent, error = %format!("{e:#}"), "a boss's DM couldn't be read for a phone's message");
            return refused(StatusCode::SERVICE_UNAVAILABLE, UNKEPT);
        }
    };
    let context = DeskTurnContext::new(turn, DESK_CHANNEL, None, false, None, id.to_string());
    let words = Words {
        id: theirs_mark(Some(phone.id()), &id.to_string()),
        text: &read,
        shown: text,
        mark: context.turn.mark(),
        trust: Some(TrustLevel::Paired),
        via: Via::desk(&context.turn.place),
        files: &[],
        unseen: None,
        spoken: false,
    };
    match given(&state, &service, &dm.id, &person, &context, words).await {
        Some(Ok(())) => {
            let said = match paused(&crew, &phone, &dm.id).await {
                Some(paused) => json!({ "kept": true, "paused": paused }),
                None => json!({ "kept": true }),
            };
            Json(said).into_response()
        }
        Some(Err(why)) => refused(StatusCode::SERVICE_UNAVAILABLE, &why),
        None => refused(StatusCode::SERVICE_UNAVAILABLE, UNKEPT),
    }
}

/// Why the boss whose conversation is `dm` won't answer yet, when something
/// pauses it, and what on this phone or off it lets it go on.
async fn paused(crew: &CrewHub, phone: &Phone, dm: &str) -> Option<String> {
    let read = crew.bosses()?.store.conversation(dm.parse().ok()?).await;
    let c = read
        .inspect_err(|e| {
            tracing::warn!(conversation = %dm, error = %format!("{e:#}"), "whether a boss is paused couldn't be read for a phone");
        })
        .ok()??;
    let pause = c.pause.as_ref()?;
    let at = |at| at_time(at, Utc::now(), crew.desk().timezone());
    Some(match crew.phone_runs(phone.id()).await {
        Ok(true) => pause_words(pause, c.failures, at),
        _ => pause_words_on_phone(pause, c.failures, at),
    })
}

/// Stops the turn running in the person's DM with the agent `agent`, as Stop
/// in Desk does: `stopped` is false when none ran.
pub(super) async fn stop(
    State((state, phone)): State<(Arc<GatewayState>, Phone)>,
    Path(agent): Path<String>,
) -> Response {
    let allowed = match phone.standing().await {
        Ok(allowed) => allowed,
        Err(why) => return why.into_response(),
    };
    let service = match reached(&state, &agent, &allowed) {
        Ok((_, service)) => service,
        Err(why) => return why.into_response(),
    };
    let stopped = match service.sessions.find(DESK_CHANNEL, &allowed.person) {
        Ok(Some(dm)) => crate::session_handlers::stop_turn(&state, &service, &dm.id).await,
        Ok(None) => false,
        Err(e) => {
            tracing::warn!(%agent, error = %format!("{e:#}"), "an agent's DM couldn't be read to stop its turn");
            return refused(
                StatusCode::SERVICE_UNAVAILABLE,
                "Desk couldn't stop it just now. Try again.",
            );
        }
    };
    Json(json!({ "stopped": stopped })).into_response()
}
