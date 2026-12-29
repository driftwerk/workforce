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
use workforce_desk::phone::{Phone, PhoneRefused};

use super::reach::{Reach, Unreached};
use crate::boss::person::{given, Via, Words, UNKEPT};
use crate::boss::resent::{resent, Resent, MAY_HAVE};
use crate::boss::state::{pause_words, pause_words_on_phone};
use crate::desk_crew::deliver::theirs_mark;
use crate::desk_crew::phone_said::Said;
use crate::desk_crew::plan_limit::at_time;
use crate::desk_crew::CrewHub;
use crate::gateway::{scope_refusal, GatewayState};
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
    let Some(crew) = crate::desk_crew::for_state(&state) else {
        return Unreached::Unseen.into_response();
    };
    let service = match Reach::new(&state, &crew, &allowed).talks_with(&agent) {
        Ok(service) => service,
        Err(why) => return why.into_response(),
    };
    // Sent again, it may be a message of its own.
    let id = match resent(&service, &allowed.person, id).await {
        Ok(Resent::As(id)) => id,
        Ok(Resent::Had) => return Json(json!({ "kept": true })).into_response(),
        Ok(Resent::Unanswered) => return refused(StatusCode::CONFLICT, MAY_HAVE),
        Err(e) => {
            tracing::warn!(%agent, error = %format!("{e:#}"), "whether a phone's message was sent again couldn't be read");
            return refused(StatusCode::SERVICE_UNAVAILABLE, UNKEPT);
        }
    };
    let message = Message {
        crew: &crew,
        phone: &phone,
        service: &service,
        person: &allowed.person,
        id,
        text,
    };
    let said = match crew.runs_classic(&agent) {
        true => message.queued().await,
        false => message.given(&state).await,
    };
    said.unwrap_or_else(|turned_away| turned_away)
}

/// A message to an agent that takes its phone's.
struct Message<'a> {
    crew: &'a CrewHub,
    phone: &'a Phone,
    service: &'a Arc<AgentService>,
    person: &'a str,
    id: Uuid,
    text: &'a str,
}

impl Message<'_> {
    /// Its text as it is kept, unless the agent's scope filter, which may ask
    /// a model, turns it away: asked only of a message that is new to this
    /// copy of the hub.
    async fn admitted(&self) -> Result<String, Response> {
        let caller = super::person_caller(self.person);
        let agent = self.service.agent_id.as_str();
        match scope_refusal(agent, self.service, &caller, self.text).await {
            Some(turned_away) => Err(turned_away.into_response()),
            None => Ok(self.read()),
        }
    }

    fn read(&self) -> String {
        let source = SecretSource::WebGateway {
            user: self.person.to_string(),
        };
        tokenize_secrets(self.text, DESK_CHANNEL, source).0
    }

    fn unread(&self, e: &eyre::Report) -> Response {
        tracing::warn!(agent = %self.service.agent_id, error = %format!("{e:#}"), "whether an agent has a phone's message couldn't be read");
        refused(StatusCode::SERVICE_UNAVAILABLE, UNKEPT)
    }

    /// Said to an agent whose DM runs in turns of its own, and where it is
    /// after at most [`KEPT_WITHIN`].
    async fn queued(&self) -> Result<Response, Response> {
        let (crew, phone) = (self.crew, self.phone.id());
        let sent = crew.phone_sent(self.service, self.person, phone, self.id);
        let at = match sent.map_err(|e| self.unread(&e))? {
            Some(at) => Some(at),
            None => {
                let (service, person) = (Arc::clone(self.service), self.person.to_string());
                let read = self.admitted().await?;
                crew.phone_said(service, person, phone, self.id, read)
            }
        };
        let mut at = at.ok_or_else(|| {
            refused(
                StatusCode::TOO_MANY_REQUESTS,
                "Too many of your messages wait here already: try again once some are answered.",
            )
        })?;
        let settled = at.wait_for(|at| *at != Said::Waiting);
        let settled = tokio::time::timeout(KEPT_WITHIN, settled).await;
        Ok(match settled.map(|at| at.map(|at| at.clone())) {
            Err(_) => (StatusCode::ACCEPTED, Json(json!({ "kept": false }))).into_response(),
            Ok(Ok(Said::Kept)) => Json(json!({ "kept": true })).into_response(),
            Ok(Ok(Said::Refused(why))) => why.into_response(),
            Ok(_) => refused(StatusCode::SERVICE_UNAVAILABLE, UNKEPT),
        })
    }

    /// Whether the boss's conversation in the DM `dm` was given it already,
    /// known by `dedupe`.
    async fn heard(&self, dm: &str, dedupe: &str) -> Result<bool, Response> {
        let Some((bosses, c)) = self.crew.bosses().zip(dm.parse::<Uuid>().ok()) else {
            return Ok(false);
        };
        let noticed = bosses.store.noticed(c, dedupe).await;
        Ok(noticed.map_err(|e| self.unread(&e))?.is_some())
    }

    /// Said to a boss that runs as one conversation. A new one is given it
    /// only while its phone reaches the boss, looked at once it is admitted.
    async fn given(&self, state: &GatewayState) -> Result<Response, Response> {
        let unkept = || refused(StatusCode::SERVICE_UNAVAILABLE, UNKEPT);
        let turn = DeskTurn {
            message: Some(self.id),
            ..DeskTurn::legacy(DESK_CHANNEL).ok_or_else(unkept)?
        };
        let agent = self.service.agent_id.as_str();
        let sessions = &self.service.sessions;
        let dm = sessions
            .get_or_create(DESK_CHANNEL, self.person, agent)
            .map_err(|e| self.unread(&e))?;
        let id = self.id.to_string();
        let context = DeskTurnContext::new(turn, DESK_CHANNEL, None, false, None, id.clone());
        let (mark, via) = (
            theirs_mark(Some(self.phone.id()), &id),
            Via::desk(&context.turn.place),
        );
        let dedupe = via.dedupe(&mark);
        let read = match self.heard(&dm.id, &dedupe).await? {
            true => self.read(),
            false => {
                let read = self.admitted().await?;
                let reaches = self.crew.phone_reaches(self.service, self.phone.id());
                if let Err(why) = reaches.await {
                    // Sent twice, the other may have been given meanwhile.
                    if !self.heard(&dm.id, &dedupe).await? {
                        return Err(why.into_response());
                    }
                }
                read
            }
        };
        let words = Words {
            id: mark,
            text: &read,
            shown: self.text,
            mark: context.turn.mark(),
            trust: Some(TrustLevel::Paired),
            via,
            files: &[],
            unseen: None,
            spoken: false,
        };
        let told = given(state, self.service, &dm.id, self.person, &context, words)
            .await
            .ok_or_else(unkept)?;
        if let Err(why) = told {
            if !self.heard(&dm.id, &dedupe).await? {
                let reaches = self.crew.phone_reaches(self.service, self.phone.id());
                return Err(match reaches.await {
                    Err(unreached) => unreached.into_response(),
                    Ok(_) => refused(StatusCode::SERVICE_UNAVAILABLE, &why),
                });
            }
        }
        let said = match paused(self.crew, self.phone, &dm.id).await {
            Some(paused) => json!({ "kept": true, "paused": paused }),
            None => json!({ "kept": true }),
        };
        Ok(Json(said).into_response())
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
    let service = crate::desk_crew::for_state(&state)
        .ok_or(Unreached::Unseen)
        .and_then(|crew| Reach::new(&state, &crew, &allowed).to(&agent));
    let service = match service {
        Ok(service) => service,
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
