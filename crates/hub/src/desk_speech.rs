//! `POST /api/desk/agents/{agent}/speech`
//! `{ "text", "voice": { "provider", "model"? }, "brief"? }`: an agent's
//! words to the person, written for their screen, as they are to be heard,
//! in a few sentences when `brief`. The person's Desk reads a boss's update aloud with them, when
//! they asked to hear its updates: written again by the agent's cheap model
//! under the rules a spoken turn's answer follows ([`voice_mode_directive`]),
//! for the voice that says them, on the person's own plan.

use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use eyre::{eyre, Result};
use serde::Deserialize;
use serde_json::json;
use workforce_agent::llm::provider::with_reasoning_suppressed;
use workforce_agent::llm::types::LlmMessage;
use workforce_agent::runner::with_served_log;
use workforce_common::channels::desk::{DeskSpeech, DESK_CHANNEL};
use workforce_common::cost::{CostEntry, TokenCounts};
use workforce_common::subscription::Origin;

use crate::gateway::{authorise_agent_reader, GatewayState, WsQuery};
use crate::serve::{AgentService, Route};
use crate::turn_loop::voice_mode_directive;

/// The most of the words that are said: a longer text is cut there.
pub(crate) const SAID_CHARS: usize = 8_000;

/// The longest a spoken text may be, in tokens.
const SPOKEN_TOKENS: u32 = 1_024;

/// What the cheap model is asked, after the voice rules.
const SAYING: &str = "[SAYING IT ALOUD — what follows is a message you wrote for the \
     person's screen, and they are not looking at it. Say it to them now, as yourself, by the \
     rules above: everything in it that matters, nothing it doesn't say. Answer with only the \
     words to say.]";

/// What the cheap model is asked besides, for a message said in brief.
const BRIEF: &str = "[IN BRIEF — say it as a short summary: a few sentences, what matters \
     most first, never a list.]";

/// What the cheap model is told, for `voice`, and to be `brief`.
pub(crate) fn system(voice: &DeskSpeech, brief: bool) -> String {
    let directive = voice_mode_directive(&voice.provider, voice.model.as_deref(), DESK_CHANNEL);
    if brief {
        format!("{directive}\n\n{SAYING}\n\n{BRIEF}")
    } else {
        format!("{directive}\n\n{SAYING}")
    }
}

/// `text`, `service`'s words to the person `person`, as `voice` is to say
/// them, in brief when `brief`, written on `person`'s plan.
pub(crate) async fn aloud(
    service: &AgentService,
    person: Option<&str>,
    text: &str,
    voice: &DeskSpeech,
    brief: bool,
) -> Result<String> {
    let model = crate::turn_loop::cheap_model(service);
    let system = system(voice, brief);
    let messages = [LlmMessage::user(
        text.chars().take(SAID_CHARS).collect::<String>(),
    )];
    let call = with_served_log(with_reasoning_suppressed(service.llm.create_message(
        Some(&system),
        &messages,
        &[],
        Some(&model),
        Some(SPOKEN_TOKENS),
        true,
    )));
    let principal = service.background_principal(person);
    let (response, served) = service
        .in_background(&principal, Route::Model(Some(&model)), call)
        .await
        .ok_or_else(|| eyre!("no plan or provider runs {model} for them"))?;
    let response = response?;
    service.cost_tracker.record(CostEntry {
        task_type: Some("desk_speech"),
        identity_id: person,
        description: Some("desk:speech"),
        served,
        ..CostEntry::new(
            service.agent_id.as_str(),
            &response.model,
            TokenCounts::from(&response.usage),
            Origin::Voice,
        )
    });
    response
        .all_text()
        .map(|said| said.trim().to_string())
        .filter(|said| !said.is_empty())
        .ok_or_else(|| eyre!("the model said nothing"))
}

#[derive(Deserialize)]
struct ToSay {
    text: String,
    voice: DeskSpeech,
    /// Said as a short summary: a roundup, when the person asks for it short.
    #[serde(default)]
    brief: bool,
}

fn refusal(status: StatusCode, error: &str) -> Response {
    (status, Json(json!({ "error": error }))).into_response()
}

async fn speech(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Query(q): Query<WsQuery>,
    Path(agent): Path<String>,
    Json(asked): Json<ToSay>,
) -> Response {
    let (service, caller) =
        match authorise_agent_reader(&state, &headers, q.token.as_deref(), &agent).await {
            Ok(found) => found,
            Err(refused) => return refused.into_response(),
        };
    let text = asked.text.trim();
    if text.is_empty() {
        return refusal(StatusCode::BAD_REQUEST, "nothing_to_say");
    }
    match aloud(
        &service,
        caller.identity_id.as_deref(),
        text,
        &asked.voice,
        asked.brief,
    )
    .await
    {
        Ok(speech) => Json(json!({ "speech": speech })).into_response(),
        Err(e) => {
            tracing::warn!(agent, error = %format!("{e:#}"), "an agent's words couldn't be written to be said aloud");
            refusal(StatusCode::SERVICE_UNAVAILABLE, "unavailable")
        }
    }
}

/// The route the person's Desk asks for an agent's words said aloud on.
pub fn router(state: Arc<GatewayState>) -> Router {
    Router::new()
        .route("/api/desk/agents/{agent}/speech", post(speech))
        .with_state(state)
}

#[cfg(test)]
#[path = "desk_speech_tests.rs"]
mod tests;
