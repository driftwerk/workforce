//! Which of this hub's agents a phone messages and stops: its person's
//! bosses, whatever the phone may do, and, from a phone that may run
//! things, every agent its person sees. Judged as the phone stands now,
//! each time: as it asks, as a message of its is about to be answered, and
//! for what it is told of beforehand.

use std::collections::HashSet;
use std::sync::Arc;

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::json;
use workforce_desk::phone::{Allowed, PhoneRefused};

use crate::desk_crew::CrewHub;
use crate::gateway::{AgentViewer, GatewayState};
use crate::serve::AgentService;

/// Why a phone doesn't reach an agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Unreached {
    /// There is none, or none its person sees: never which.
    Unseen,
    Refused(PhoneRefused),
}

impl Unreached {
    const fn said(self) -> &'static str {
        match self {
            Self::Unseen => "There is no such agent on this Desk.",
            Self::Refused(why) => why.said(),
        }
    }
}

impl std::fmt::Display for Unreached {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.said())
    }
}

impl std::error::Error for Unreached {}

impl IntoResponse for Unreached {
    fn into_response(self) -> Response {
        match self {
            Self::Unseen => {
                (StatusCode::NOT_FOUND, Json(json!({ "error": self.said() }))).into_response()
            }
            Self::Refused(why) => why.into_response(),
        }
    }
}

/// What one phone reaches, as it stands.
pub(crate) struct Reach<'a> {
    state: &'a GatewayState,
    viewer: AgentViewer<'a>,
    bosses: HashSet<String>,
    may_run: bool,
}

impl<'a> Reach<'a> {
    pub(crate) fn new(state: &'a GatewayState, crew: &CrewHub, allowed: &Allowed) -> Self {
        Self {
            state,
            viewer: AgentViewer::new(state, super::person_caller(&allowed.person)),
            bosses: crew
                .overseers()
                .into_iter()
                .map(|(boss, _)| boss.agent_id.as_str().to_string())
                .collect(),
            may_run: allowed.may_run,
        }
    }

    /// The agent `agent`, if the phone reaches it.
    pub(crate) fn to(&self, agent: &str) -> Result<Arc<AgentService>, Unreached> {
        let service = self.state.registry.get(agent).ok_or(Unreached::Unseen)?;
        if self.bosses.contains(agent) {
            return Ok(service);
        }
        match (self.viewer.can_see(agent), self.may_run) {
            (false, _) => Err(Unreached::Unseen),
            (true, false) => Err(Unreached::Refused(PhoneRefused::BossesOnly)),
            (true, true) => Ok(service),
        }
    }

    /// Whether `agent` takes the phone's messages, or why not: the phone
    /// reaches it, and its access policy lets the phone's person talk with
    /// it.
    pub(crate) fn talks_with(&self, agent: &str) -> Result<(), Unreached> {
        self.to(agent)?;
        match self.viewer.access_allows(agent) {
            true => Ok(()),
            false => Err(Unreached::Unseen),
        }
    }
}
