//! Desk memory for sessions on the person's machines: `recall`,
//! `recall_read` and `brief`, carried to the person's own computer.
//!
//! A machine's hub keeps no groups: those are the sidebar's, kept by the
//! Desk on the person's own computer. So a machine's session's memory call
//! goes there, as its Linear and Jira calls do ([`crate::issues`]): its hub
//! queues it, Desk's native side on the Mac takes it and hands it to that
//! computer's hub, which answers it as it answers a session of its own in
//! the same group, project and work ([`crate::Desk::machine_memory`]).

use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use super::record::Exchange;
use crate::engine::Engine;

/// The line's tools a machine's session's call carries.
pub const TOOLS: [&str; 3] = ["recall", "recall_read", "brief"];

/// How long a session waits for its call, wherever it runs: within the
/// plugin's step.
pub const WAIT: Duration = Duration::from_secs(25);
/// How long the person's own computer gives the call itself.
pub const RUN_FOR: Duration = Duration::from_secs(20);
/// The longest project path a call names.
pub const MOST_PROJECT: usize = 4096;

/// The session a call is made for, as its machine's hub has it: never from
/// what the session asked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Asker {
    pub session: Uuid,
    pub name: String,
    /// Its project: its repository's main folder on the machine.
    pub project: String,
}

/// Where a machine's sessions' memory calls go: the hub's.
#[async_trait]
pub trait Carried: Send + Sync {
    /// The line tool `tool` with `input`, for `asker`: what it answers, or
    /// its words for why not.
    async fn memory(&self, asker: &Asker, tool: &str, input: &Value) -> Result<Value, String>;
}

/// What a session hears when its call wasn't answered in time.
pub fn no_answer() -> String {
    "Desk on your Mac didn't answer in time; try again.".into()
}

// ── What a machine's sessions said, kept on the person's own computer ────
//
// A machine's hub harvests its own sessions' conversations as any hub
// does, redacted as it keeps them. Each exchange that ended is carried to
// the person's own computer once ([`Kept`]), where it is kept as one of
// its own sessions' is: redacted again with that computer's patterns, in
// the group the sidebar places `session:<machine>/<id>` in, under the same
// switches (paused, a group's harvest off, excluded folders, forgotten),
// and never from a machine running sessions of more than one group. Later
// sessions of that group then recall it, on the Mac or on a machine.

/// The most exchanges one carried call holds.
pub const MOST_KEPT: usize = 64;
/// The most bytes of exchanges one carried call holds, within what Desk's
/// native side carries of a call (256 KiB) with room for the rest.
pub const KEPT_BYTES: usize = 192 * 1024;

/// One session's exchanges carried from its machine.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Kept {
    pub engine: Engine,
    /// Its conversation's id, and its record, on the machine: what a
    /// forget on the person's own computer tombstones.
    #[serde(default)]
    pub cli_session_id: Option<String>,
    #[serde(default)]
    pub source: Option<String>,
    /// Its folder on the machine.
    pub folder: String,
    /// Each ended, oldest first.
    pub exchanges: Vec<Exchange>,
}

/// What the person's own computer did with a carried call: how many of its
/// exchanges it kept, and why it kept none, when it didn't. Either way
/// none of them is carried again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KeptAnswer {
    pub kept: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_kept: Option<String>,
}

/// One session's exchanges, as its machine's store holds them to carry.
#[derive(Debug, Clone, PartialEq)]
pub struct ToCarry {
    pub session: Uuid,
    /// Its project on the machine.
    pub project: String,
    pub kept: Kept,
}
