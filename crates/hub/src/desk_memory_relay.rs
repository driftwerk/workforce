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

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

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
use crate::desk_pickup::{Fresh, Limits, Pickup, ServedOnce, Ticketed, Unsent};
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

// ── What a machine's sessions said, carried to be remembered ─────────────

/// One session's exchanges that ended, queued for Desk's native side to
/// carry to the person's own computer.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct KeepCall {
    pub id: Uuid,
    /// The session they are of, on this machine: Desk names it.
    pub session_id: Uuid,
    /// Its project: its repository's main folder on this machine.
    pub project: String,
    /// What is carried ([`carried::Kept`]).
    pub input: Value,
    pub left_ms: u64,
}

impl Ticketed for KeepCall {
    fn ticket(&self) -> Uuid {
        self.id
    }

    fn left(&mut self, left: Duration) {
        self.left_ms = u64::try_from(left.as_millis()).unwrap_or(u64::MAX);
    }
}

/// How long a carried call waits for its answer.
const KEEP_WAIT: Duration = Duration::from_secs(30);
/// How long the carrier rests when nothing is to be carried, or no Desk
/// carries.
const KEEP_IDLE: Duration = Duration::from_secs(10);
/// How long it rests after a call wasn't answered.
const KEEP_AGAIN: Duration = Duration::from_secs(30);
/// How long a session whose call the person's computer turned away is left
/// before it is tried again, while others are carried.
const KEEP_SKIP: Duration = Duration::from_secs(10 * 60);
/// A carried call's queue: one call waits at a time.
const KEEP_LIMITS: Limits = Limits {
    most_queued: 4,
    most_waiting: 4,
    most_taken: 4,
    poll_for: LIMITS.poll_for,
};

/// On a machine: carries its sessions' exchanges, once each ended, to the
/// person's own computer, while Desk there carries them.
pub(crate) struct MachineKeep {
    pickup: Pickup<KeepCall, Answer>,
    desk: Desk,
}

impl MachineKeep {
    pub(crate) fn new(desk: Desk) -> Arc<Self> {
        Arc::new(Self {
            pickup: Pickup::new(KEEP_LIMITS),
            desk,
        })
    }

    /// Carries until `cancel`.
    pub(crate) async fn run(self: Arc<Self>, cancel: tokio_util::sync::CancellationToken) {
        let mut skip: HashMap<Uuid, Instant> = HashMap::new();
        loop {
            let rest = self.once(&mut skip).await;
            tokio::select! {
                () = cancel.cancelled() => return,
                () = tokio::time::sleep(rest) => {}
            }
        }
    }

    /// One session's exchanges carried, when any wait and Desk carries
    /// them: how long to rest before the next.
    pub(crate) async fn once(&self, skip: &mut HashMap<Uuid, Instant>) -> Duration {
        if !self.pickup.polling() {
            return KEEP_IDLE;
        }
        skip.retain(|_, at| at.elapsed() < KEEP_SKIP);
        let skipping: Vec<Uuid> = skip.keys().copied().collect();
        let next = match self.desk.memory_to_carry(&skipping).await {
            Ok(Some(next)) => next,
            Ok(None) => return KEEP_IDLE,
            Err(_) => return KEEP_AGAIN,
        };
        let Ok(input) = serde_json::to_value(&next.kept) else {
            skip.insert(next.session, Instant::now());
            return Duration::ZERO;
        };
        let keys: Vec<String> = next.kept.exchanges.iter().map(|x| x.key.clone()).collect();
        let call = KeepCall {
            id: Uuid::new_v4(),
            session_id: next.session,
            project: next.project,
            input,
            left_ms: 0,
        };
        match self.pickup.send(call, KEEP_WAIT).await {
            Ok(Answer::Ok(_)) => {
                match self
                    .desk
                    .memory_were_carried(next.session, next.kept.engine, &keys)
                    .await
                {
                    Ok(()) => Duration::ZERO,
                    Err(_) => KEEP_AGAIN,
                }
            }
            Ok(Answer::Error(e)) => {
                tracing::info!(session = %next.session, error = %e, "the person's computer didn't take a session's conversation; it is carried again later");
                skip.insert(next.session, Instant::now());
                Duration::ZERO
            }
            Err(_) => KEEP_AGAIN,
        }
    }
}

// ── The person's own computer ────────────────────────────────────────────

pub(crate) struct HomeMemory {
    desk: Desk,
    served: ServedOnce,
    /// The machines' sessions' conversations kept: each call once.
    kept: ServedOnce,
}

impl HomeMemory {
    pub(crate) fn new(desk: Desk) -> Arc<Self> {
        Arc::new(Self {
            desk,
            served: ServedOnce::new(SERVED_FOR, MOST_SERVED),
            kept: ServedOnce::new(SERVED_FOR, MOST_SERVED),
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

/// On a machine: its sessions' conversations queued to be carried.
async fn keep_take(
    State(s): State<Arc<Api<MachineKeep>>>,
    h: HeaderMap,
    Query(q): Query<TokenQuery>,
) -> Response {
    native!(s, h, q.token.as_deref());
    Json(s.memory.pickup.take(KEEP_LIMITS.poll_for).await).into_response()
}

/// On a machine: the Mac's answer to one carried conversation, once.
async fn keep_answer(
    State(s): State<Arc<Api<MachineKeep>>>,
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

/// What Desk's native side hands this computer's hub of a machine's
/// session's conversation.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Kept {
    id: Uuid,
    /// The machine, as Desk names it.
    machine: String,
    /// The session, as Desk lists it.
    session: String,
    session_id: Uuid,
    project: String,
    input: carried::Kept,
}

/// On the person's own computer: a machine's session's conversation, kept
/// here as one of its own sessions' is.
async fn kept(
    State(s): State<Arc<Api<HomeMemory>>>,
    h: HeaderMap,
    Query(q): Query<TokenQuery>,
    body: Bytes,
) -> Response {
    native!(s, h, q.token.as_deref());
    if body.len() > MOST_BODY {
        return refusal(
            StatusCode::PAYLOAD_TOO_LARGE,
            "that conversation is too large",
        );
    }
    let Ok(c) = serde_json::from_slice::<Kept>(&body) else {
        return refusal(
            StatusCode::BAD_REQUEST,
            "that isn't a machine's conversation",
        );
    };
    if !machine_ok(&c.machine)
        || c.session.trim().is_empty()
        || c.session.len() > 200
        || c.project.trim().is_empty()
        || c.project.len() > carried::MOST_PROJECT
        || c.input.folder.len() > carried::MOST_PROJECT
        || c.input.exchanges.len() > carried::MOST_KEPT
    {
        return refusal(
            StatusCode::BAD_REQUEST,
            "that conversation doesn't say its machine, session and project",
        );
    }
    match s.memory.kept.first_time(c.id) {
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
        .machine_keep(&c.machine, c.session_id, &c.session, &c.project, c.input)
        .await
        .and_then(|a| serde_json::to_value(a).map_err(|e| e.to_string()));
    Json(Answer::from(out)).into_response()
}

/// A machine's routes for its sessions' conversations, for Desk on the Mac
/// to carry.
pub(crate) fn keep_routes(state: Arc<GatewayState>, keep: Arc<MachineKeep>) -> Router {
    Router::new()
        .route("/api/desk/memory/keep", get(keep_take))
        .route("/api/desk/memory/keep/{id}", post(keep_answer))
        .with_state(Arc::new(Api {
            state,
            memory: keep,
        }))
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
        .route("/api/desk/memory/kept", post(kept))
        .with_state(Arc::new(Api { state, memory }))
}

#[cfg(test)]
#[path = "desk_memory_relay_tests.rs"]
mod tests;
