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
use serde_json::Value;
use uuid::Uuid;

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
