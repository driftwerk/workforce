//! Desk memory for sessions on the person's machines
//! (`workforce_desk::memory::carried`): `recall`, `recall_read` and
//! `brief`, carried as their Linear and Jira calls are
//! ([`crate::desk_issues`]).
//!
//! - **On one of their machines** ([`MachineMemory`]) the hub keeps no
//!   groups, and can't reach the Mac. The call is queued; Desk's native
//!   side on the Mac takes it (`GET /api/desk/memory/relay`, a long poll),
//!   hands it to this computer's hub (`POST /api/desk/memory/served`), and
//!   posts the answer back (`POST /api/desk/memory/relay/{id}`), once.
//! - **On the person's own computer** ([`HomeMemory`]) the call is answered
//!   as one of its own sessions in the same group, project and work is
//!   ([`Desk::machine_memory`]): its group the sidebar's for
//!   `session:<machine>/<id>`, the machine as Desk's native side names it.
//!
//! Every route here is Desk's native side's alone, with the hub's own token
//! from the `Authorization` header alone, as the crew relay's are; a call
//! served is never served twice.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;
use workforce_desk::memory::carried::{self, Asker, Carried};
use workforce_desk::Desk;

use crate::desk_board_sync::refusal;
use crate::desk_crew::relay::{machine_ok, native, NativeSeen, TokenQuery};
use crate::desk_issues::{
    Answer, LIMITS, MARGIN, MOST_BODY, MOST_SERVED, NATIVE_LATELY, SERVED_FOR,
};
use crate::desk_pickup::{Fresh, Pickup, ServedOnce, Ticketed, Unsent};
use crate::gateway::GatewayState;

/// A machine's session's memory call, queued for Desk's native side.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MemoryCall {
    pub id: Uuid,
    /// `recall`, `recall_read` or `brief`.
    pub tool: String,
    /// The session it was made from, by its name.
    pub session: String,
    /// That session's id on this machine.
    pub session_id: Uuid,
    /// Its project: its repository's main folder on this machine.
    pub project: String,
    pub input: Value,
    /// How long, in milliseconds as it is taken, the machine still waits
    /// for its answer: nothing is carried past it.
    pub left_ms: u64,
}

impl Ticketed for MemoryCall {
    fn ticket(&self) -> Uuid {
        self.id
    }

    fn left(&mut self, left: Duration) {
        self.left_ms = u64::try_from(left.as_millis()).unwrap_or(u64::MAX);
    }
}

// ── One of the person's machines ─────────────────────────────────────────

pub(crate) struct MachineMemory {
    pickup: Pickup<MemoryCall, Answer>,
    native: Arc<NativeSeen>,
}

impl MachineMemory {
    /// Its calls, for a Desk whose last visits by any route `native` notes.
    pub(crate) fn new(native: Arc<NativeSeen>) -> Arc<Self> {
        Arc::new(Self {
            pickup: Pickup::new(LIMITS),
            native,
        })
    }
}

const NOT_CONNECTED: &str = "Desk's memory reaches this machine's sessions through Desk on the person's Mac, which isn't connected to this machine right now. It connects by itself when Desk is open there; try again then.";

#[async_trait]
impl Carried for MachineMemory {
    async fn memory(&self, asker: &Asker, tool: &str, input: &Value) -> Result<Value, String> {
        let wait = carried::WAIT.saturating_sub(MARGIN);
        let call = MemoryCall {
            id: Uuid::new_v4(),
            tool: tool.to_string(),
            session: asker.name.clone(),
            session_id: asker.session,
            project: asker.project.clone(),
            input: input.clone(),
            left_ms: 0,
        };
        if serde_json::to_vec(&call).map_or(usize::MAX, |b| b.len()) > MOST_BODY {
            return Err("That call is too large to carry; send less in it.".into());
        }
        match self.pickup.send(call, wait).await {
            Ok(Answer::Ok(v)) => Ok(v),
            Ok(Answer::Error(e)) => Err(e),
            // Memory calls only read: asking again is safe.
            Err(Unsent::Taken) => {
                Err("Sent to Desk on your Mac, but no answer came back in time; try again.".into())
            }
            Err(Unsent::Full) => {
                Err("Too many calls wait for Desk on your Mac; try again in a moment.".into())
            }
            Err(Unsent::NotPolling)
                if !self.pickup.polled_ever() && self.native.within(NATIVE_LATELY) =>
            {
                Err("Desk on the Mac needs an update to give machines its memory.".into())
            }
            Err(Unsent::NotPolling | Unsent::NotTaken) => Err(NOT_CONNECTED.into()),
        }
    }
}

// ── The person's own computer ────────────────────────────────────────────

pub(crate) struct HomeMemory {
    desk: Desk,
    served: ServedOnce,
}

impl HomeMemory {
    pub(crate) fn new(desk: Desk) -> Arc<Self> {
        Arc::new(Self {
            desk,
            served: ServedOnce::new(SERVED_FOR, MOST_SERVED),
        })
    }
}

// ── Routes ───────────────────────────────────────────────────────────────

struct Api<T> {
    state: Arc<GatewayState>,
    memory: Arc<T>,
}

/// On a machine: its sessions' queued calls.
async fn take(
    State(s): State<Arc<Api<MachineMemory>>>,
    h: HeaderMap,
    Query(q): Query<TokenQuery>,
) -> Response {
    native!(s, h, q.token.as_deref());
    Json(s.memory.pickup.take(LIMITS.poll_for).await).into_response()
}

/// On a machine: the Mac's answer to one call, once.
async fn answer(
    State(s): State<Arc<Api<MachineMemory>>>,
    h: HeaderMap,
    Query(q): Query<TokenQuery>,
    Path(id): Path<Uuid>,
    body: Bytes,
) -> Response {
    native!(s, h, q.token.as_deref());
    if body.len() > MOST_BODY {
        return refusal(StatusCode::PAYLOAD_TOO_LARGE, "that answer is too large");
    }
    let Ok(a) = serde_json::from_slice::<Answer>(&body) else {
        return refusal(StatusCode::BAD_REQUEST, "that isn't an answer");
    };
    match s.memory.pickup.answer(id, a) {
        true => StatusCode::NO_CONTENT.into_response(),
        false => refusal(StatusCode::GONE, "no call waits for that answer"),
    }
}

/// What Desk's native side hands this computer's hub of a machine's call.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Served {
    id: Uuid,
    /// The machine, as Desk names it.
    machine: String,
    tool: String,
    session: String,
    session_id: Uuid,
    project: String,
    #[serde(default)]
    input: Value,
}

/// On the person's own computer: a machine's session's call, answered
/// here.
async fn served(
    State(s): State<Arc<Api<HomeMemory>>>,
    h: HeaderMap,
    Query(q): Query<TokenQuery>,
    body: Bytes,
) -> Response {
    native!(s, h, q.token.as_deref());
    if body.len() > MOST_BODY {
        return refusal(StatusCode::PAYLOAD_TOO_LARGE, "that call is too large");
    }
    let Ok(c) = serde_json::from_slice::<Served>(&body) else {
        return refusal(StatusCode::BAD_REQUEST, "that isn't a machine's call");
    };
    if !machine_ok(&c.machine)
        || c.session.trim().is_empty()
        || c.session.len() > 200
        || c.project.trim().is_empty()
        || c.project.len() > carried::MOST_PROJECT
    {
        return refusal(
            StatusCode::BAD_REQUEST,
            "that call doesn't say its machine, session and project",
        );
    }
    if !carried::TOOLS.contains(&c.tool.as_str()) {
        return refusal(StatusCode::BAD_REQUEST, "that isn't a memory call");
    }
    match s.memory.served.first_time(c.id) {
        Fresh::Yes => {}
        Fresh::Served => return refusal(StatusCode::CONFLICT, "that call was served already"),
        Fresh::Full => {
            return refusal(
                StatusCode::TOO_MANY_REQUESTS,
                "too many machines' calls were served lately; try again in a moment",
            )
        }
    }
    let out = s
        .memory
        .desk
        .machine_memory(&c.machine, c.session_id, &c.project, &c.tool, &c.input)
        .await;
    tracing::info!(
        id = %c.id,
        machine = %c.machine,
        session = %c.session_id,
        tool = %c.tool,
        ok = out.is_ok(),
        "a machine's session's memory call was served"
    );
    Json(Answer::from(out)).into_response()
}

/// A machine's routes: its sessions' calls, for Desk on the Mac to carry.
pub(crate) fn machine_routes(state: Arc<GatewayState>, memory: Arc<MachineMemory>) -> Router {
    Router::new()
        .route("/api/desk/memory/relay", get(take))
        .route("/api/desk/memory/relay/{id}", post(answer))
        .with_state(Arc::new(Api { state, memory }))
}

/// The person's own computer's route: its machines' sessions' calls.
pub(crate) fn home_routes(state: Arc<GatewayState>, memory: Arc<HomeMemory>) -> Router {
    Router::new()
        .route("/api/desk/memory/served", post(served))
        .with_state(Arc::new(Api { state, memory }))
}

#[cfg(test)]
#[path = "desk_memory_relay_tests.rs"]
mod tests;
