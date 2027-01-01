//! What the person writes an agent of theirs from a phone that reaches it
//! ([`super::reach`]): kept in their DM as theirs, marked with the phone it
//! came from, which holds the agent to what that phone may have done. The
//! reply is read in the conversation, as any other, or heard as it is
//! written ([`super::listen`]). A phone stops whichever
//! agents it may message; letting a boss go on again is no phone's.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;
use workforce_common::channels::desk::{DeskTurn, DeskTurnContext};
use workforce_common::channels::DESK_CHANNEL;
use workforce_common::redact::tokenize_secrets;
use workforce_common::secret_marker::SecretSource;
use workforce_common::trust::TrustLevel;
use workforce_desk::phone::{speaker, speaking, Phone, PhoneRefused};
use workforce_desk::phone_message_store::MessageState;

use super::messages::{paused, Sent};
use super::reach::{Reach, Unreached};
use crate::boss::person::{given, Via, Words, UNKEPT};
use crate::boss::resent::{resent, Resent, MAY_HAVE};
use crate::desk_crew::deliver::{said_on_phone, theirs_mark};
use crate::desk_crew::phone_said::Said;
use crate::desk_crew::CrewHub;
use crate::gateway::{scope_refusal, GatewayState};
use crate::serve::AgentService;
use crate::shutdown::Settling;

/// The most characters one message holds.
const TEXT_MAX: usize = 20_000;
/// How long a message waits to be kept before the phone is told it isn't
/// yet: its agent is in the middle of a turn.
const KEPT_WITHIN: Duration = Duration::from_secs(10);

/// A message, by the id its app gave it: sent again under it, it is said
/// once. One said aloud is `spoken`, and answered to be heard.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Say {
    id: Uuid,
    text: String,
    #[serde(default)]
    spoken: bool,
}

fn refused(status: StatusCode, why: &str) -> Response {
    (status, Json(json!({ "error": why }))).into_response()
}

/// Says the message to the agent `agent`: 200 with `kept` true once their DM
/// holds it, and why in `paused` when a boss won't answer yet. A 202 with
/// `kept` false is a message this hub holds in memory only, while the agent
/// is busy: the app shows it as on its way and sends it again, under the
/// same id, until `kept` is true. One the person stopped before it was
/// answered is `stopped`, and never said.
pub(super) async fn say(
    State((state, phone)): State<(Arc<GatewayState>, Phone)>,
    Path(agent): Path<String>,
    Json(asked): Json<Say>,
) -> Response {
    finishes(says(state, phone, agent, asked)).await
}

/// `answer`, which goes on to its end though the phone hangs up meanwhile:
/// one half done would leave the message, or what was said after it, neither
/// said nor stopped.
async fn finishes(answer: impl Future<Output = Response> + Send + 'static) -> Response {
    let settling = Settling::begin();
    let answer = speaking(speaker(), async move {
        let _settling = settling;
        answer.await
    });
    tokio::spawn(answer).await.unwrap_or_else(|e| {
        tracing::error!(error = %e, "what a phone asked of an agent broke off");
        refused(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Desk couldn't do that. Try again.",
        )
    })
}

async fn says(
    state: Arc<GatewayState>,
    phone: Phone,
    agent: String,
    Say { id, text, spoken }: Say,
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
    let unread = |e: eyre::Report| {
        tracing::warn!(%agent, error = %format!("{e:#}"), "whether a phone's message was sent again couldn't be read");
        refused(StatusCode::SERVICE_UNAVAILABLE, UNKEPT)
    };
    let sent = Sent {
        state: &state,
        crew: &crew,
        service: &service,
        phone: phone.id(),
        person: &allowed.person,
    };
    let id = match resent(&service, &allowed.person, id).await {
        Ok(Resent::As(now)) if now != id => {
            // The first is kept too: the phone knows the message by it.
            let store = crew.desk().store();
            match store.phone_message_said(phone.id(), &agent, id).await {
                Ok(MessageState::Stopped) => return taken_back(),
                Ok(_) => now,
                Err(e) => return unread(e),
            }
        }
        Ok(Resent::As(id)) => id,
        Ok(Resent::Had) => {
            return match sent.stopped(id).await {
                Ok(true) => taken_back(),
                Ok(false) => Json(json!({ "kept": true })).into_response(),
                Err(e) => unread(e),
            }
        }
        Ok(Resent::Unanswered) => return refused(StatusCode::CONFLICT, MAY_HAVE),
        Err(e) => return unread(e),
    };
    let message = Message {
        crew: &crew,
        phone: &phone,
        service: &service,
        person: &allowed.person,
        id,
        text,
        spoken,
    };
    message
        .said(&state)
        .await
        .unwrap_or_else(|turned_away| turned_away)
}

/// What a message its person took back is answered with.
fn taken_back() -> Response {
    Json(json!({ "kept": false, "stopped": true })).into_response()
}

/// A message to an agent that takes its phone's.
struct Message<'a> {
    crew: &'a CrewHub,
    phone: &'a Phone,
    service: &'a Arc<AgentService>,
    person: &'a str,
    id: Uuid,
    text: &'a str,
    spoken: bool,
}

impl Message<'_> {
    /// Says it, keeping for every copy of the hub that it was sent.
    async fn said(&self, state: &Arc<GatewayState>) -> Result<Response, Response> {
        let (store, agent) = (self.crew.desk().store(), self.service.agent_id.as_str());
        let sent = store.phone_message_said(self.phone.id(), agent, self.id);
        if sent.await.map_err(|e| self.unread(&e))? == MessageState::Stopped {
            return Ok(taken_back());
        }
        let said = match self.crew.runs_classic(agent) {
            true => self.queued().await,
            false => self.given(state).await,
        };
        if said.is_err() {
            let of = (self.phone.id(), self.id);
            if let Err(e) = store.phone_message_failed(agent, of).await {
                tracing::warn!(%agent, error = %format!("{e:#}"), "that a phone's message wasn't said couldn't be kept");
            }
        }
        said
    }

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
                crew.phone_said(service, person, phone, self.id, read, self.spoken)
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
            Ok(Ok(Said::TakenBack)) => taken_back(),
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
            ..said_on_phone(self.spoken)
        };
        let agent = self.service.agent_id.as_str();
        let sessions = &self.service.sessions;
        let dm = sessions
            .get_or_create(DESK_CHANNEL, self.person, agent)
            .map_err(|e| self.unread(&e))?;
        let id = self.id.to_string();
        let context = DeskTurnContext::new(turn, DESK_CHANNEL, None, self.spoken, None, id.clone());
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
            spoken: self.spoken,
            origin: Some(crate::message_origin::of_phone(self.spoken)),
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
        if !self.stays(state).await.map_err(|e| self.unread(&e))? {
            return Ok(taken_back());
        }
        let said = match self.paused(&dm.id).await {
            Some(why) => json!({ "kept": true, "paused": why }),
            None => json!({ "kept": true }),
        };
        Ok(Json(said).into_response())
    }

    /// Whether it, kept for its boss now, wasn't stopped meanwhile: one that
    /// was is stopped there.
    async fn stays(&self, state: &GatewayState) -> eyre::Result<bool> {
        let (store, agent) = (self.crew.desk().store(), self.service.agent_id.as_str());
        let of = (self.phone.id(), self.id);
        store.phone_message_kept(agent, of).await?;
        let stopped =
            store.phone_message_said(of.0, agent, self.id).await? == MessageState::Stopped;
        if stopped {
            self.sent(state).unsay(self.id).await?;
        }
        Ok(!stopped)
    }

    fn sent<'a>(&'a self, state: &'a GatewayState) -> Sent<'a> {
        Sent {
            state,
            crew: self.crew,
            service: self.service,
            phone: self.phone.id(),
            person: self.person,
        }
    }

    /// Why the boss whose conversation is `dm` won't answer yet, when
    /// something pauses it.
    async fn paused(&self, dm: &str) -> Option<String> {
        let read = self.crew.bosses()?.store.conversation(dm.parse().ok()?);
        let c = read
            .await
            .inspect_err(|e| {
                tracing::warn!(conversation = %dm, error = %format!("{e:#}"), "whether a boss is paused couldn't be read for a phone");
            })
            .ok()??;
        Some(paused(self.crew, self.phone.id(), &c).await?.why)
    }
}

/// Stops the turn running in the person's DM with the agent `agent`, as Stop
/// in Desk does: `stopped` is false when none ran.
pub(super) async fn stop(
    State((state, phone)): State<(Arc<GatewayState>, Phone)>,
    Path(agent): Path<String>,
) -> Response {
    finishes(stops(state, phone, agent, None)).await
}

/// Stops the message said under the id `message` to the agent `agent`,
/// before its turn or in it, and nothing when it was answered already:
/// answered once that is certain, with where the `message` stands. The path
/// names it so that a copy of the hub that knows no such stop refuses it,
/// rather than stop whatever runs.
pub(super) async fn stop_message(
    State((state, phone)): State<(Arc<GatewayState>, Phone)>,
    Path((agent, message)): Path<(String, String)>,
) -> Response {
    finishes(stops(state, phone, agent, Some(message))).await
}

async fn stops(
    state: Arc<GatewayState>,
    phone: Phone,
    agent: String,
    message: Option<String>,
) -> Response {
    let allowed = match phone.standing().await {
        Ok(allowed) => allowed,
        Err(why) => return why.into_response(),
    };
    let Some(crew) = crate::desk_crew::for_state(&state) else {
        return Unreached::Unseen.into_response();
    };
    let service = match Reach::new(&state, &crew, &allowed).to(&agent) {
        Ok(service) => service,
        Err(why) => return why.into_response(),
    };
    let Ok(named) = message.as_deref().map(Uuid::parse_str).transpose() else {
        return refused(StatusCode::BAD_REQUEST, "That names no message to stop.");
    };
    let unstopped = |e: Option<eyre::Report>| {
        let error = e.map(|e| format!("{e:#}"));
        tracing::warn!(%agent, ?error, "an agent wasn't stopped for a phone");
        refused(
            StatusCode::SERVICE_UNAVAILABLE,
            "Desk couldn't stop it just now. Try again.",
        )
    };
    if let Some(id) = named {
        let sent = Sent {
            state: &state,
            crew: &crew,
            service: &service,
            phone: phone.id(),
            person: &allowed.person,
        };
        return match sent.stop(id).await {
            Ok(Some((stopped, message))) => {
                Json(json!({ "stopped": stopped, "message": message })).into_response()
            }
            Ok(None) => unstopped(None),
            Err(e) => unstopped(Some(e)),
        };
    }
    let stopped = match service.sessions.find(DESK_CHANNEL, &allowed.person) {
        Ok(Some(dm)) => crate::session_handlers::stop_turn(&state, &service, &dm.id).await,
        Ok(None) => false,
        Err(e) => return unstopped(Some(e)),
    };
    Json(json!({ "stopped": stopped })).into_response()
}
