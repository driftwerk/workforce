//! What the person writes their boss from a phone, whatever the phone may do:
//! kept in their DM as theirs, marked with the phone it came from, which
//! holds the boss to what that phone may have done. The reply is read in the
//! conversation, as any other.

use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::json;
use tokio::sync::Notify;
use uuid::Uuid;
use workforce_common::channels::desk::{DeskTurn, DeskTurnContext};
use workforce_common::channels::DESK_CHANNEL;
use workforce_common::redact::tokenize_secrets;
use workforce_common::secret_marker::SecretSource;
use workforce_common::trust::TrustLevel;
use workforce_desk::phone::{speaker, speaking, Phone, PhoneRefused};

use crate::boss::person::{given, Via, Words, UNKEPT};
use crate::desk_crew::deliver::theirs_mark;
use crate::gateway::GatewayState;

/// The most characters one message holds.
const TEXT_MAX: usize = 20_000;
/// How long a message waits to be kept before the phone is told it isn't
/// yet: its boss is in the middle of a turn.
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

/// Says the message to the boss `agent`: `kept` once their DM holds it, or
/// not yet, when the app shows it as on its way and sends it again.
pub(super) async fn say(
    State((state, phone)): State<(Arc<GatewayState>, Phone)>,
    Path(agent): Path<String>,
    Json(Say { id, text }): Json<Say>,
) -> Response {
    let person = match phone.standing().await {
        Ok(allowed) => allowed.person,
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
    let crew = crate::desk_crew::for_state(&state);
    let Some((crew, (service, _))) =
        crew.and_then(|crew| crew.overseer_named(&agent).map(|boss| (crew, boss)))
    else {
        return refused(StatusCode::NOT_FOUND, "There is no such boss on this Desk.");
    };
    let source = SecretSource::WebGateway {
        user: person.clone(),
    };
    let read = tokenize_secrets(text, DESK_CHANNEL, source).0;
    if crew.runs_classic(&agent) {
        let kept = Arc::new(Notify::new());
        let heard = Arc::clone(&kept);
        let settling = crate::shutdown::Settling::begin();
        let turn = tokio::spawn(speaking(speaker(), async move {
            let _settling = settling;
            crew.person_said(&service, &person, id, &read, &heard)
                .await
                .inspect_err(|e| {
                    tracing::warn!(%agent, error = %format!("{e:#}"), "a phone's message to a boss wasn't answered");
                })
        }));
        return tokio::select! {
            biased;
            () = kept.notified() => said(true),
            ended = turn => match ended {
                Ok(Ok(())) => said(true),
                _ => refused(StatusCode::SERVICE_UNAVAILABLE, UNKEPT),
            },
            () = tokio::time::sleep(KEPT_WITHIN) => said(false),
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
        id: theirs_mark(speaker(), &id.to_string()),
        text: &read,
        shown: text,
        mark: context.turn.mark(),
        trust: Some(TrustLevel::Paired),
        via: Via::desk(&context.turn.place),
        files: &[],
        unseen: None,
    };
    match given(&state, &service, &dm.id, &person, &context, words).await {
        Some(Ok(())) => said(true),
        Some(Err(why)) => refused(StatusCode::SERVICE_UNAVAILABLE, &why),
        None => refused(StatusCode::SERVICE_UNAVAILABLE, UNKEPT),
    }
}

fn said(kept: bool) -> Response {
    let status = match kept {
        true => StatusCode::OK,
        false => StatusCode::ACCEPTED,
    };
    (status, Json(json!({ "kept": kept }))).into_response()
}
