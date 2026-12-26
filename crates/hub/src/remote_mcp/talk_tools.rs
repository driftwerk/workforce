//! `talk.*`: how an agent on another hub, speaking for a person, talks to
//! this one's (DW-1252). A talk is a turn of its own kind
//! ([`workforce_agent::talk`]): it runs as the person with a member's powers
//! at most, asks nobody anything and starts nothing that outlives it, all of
//! it held by the session it runs in. So a key a paired device made may use
//! these tools, where `agent.*` stays closed to it.
//!
//! They are offered beside the agent whose endpoint is called, and reach
//! only it; where the hub's admin lets agents be talked to
//! (`[remote_mcp] talks`), and only to a caller whose own `agent.chat` to
//! it would run unasked, so a hub that denies or asks about that is never
//! got round by this.

use std::sync::Arc;

use async_trait::async_trait;
use serde::Deserialize;

use workforce_agent::runner::CURRENT_AGENT_ID;
use workforce_agent::talk;
use workforce_agent::tools::approval::SelfServe;
use workforce_agent::tools::{Tool, ToolResult};
use workforce_common::session::Session;

use super::agent_tools::{
    caller, history_of, own_session, reach_agent, start_turn, unwrap_or_result, AgentToolsContext,
    Kind, Start, HISTORY_MAX,
};
use super::fleet::Ask;
use crate::serve::AgentService;

pub const SEND: &str = "talk.send";
pub const POLL: &str = "talk.poll";
pub const HISTORY: &str = "talk.history";

const NEW: &str = "new";
const UNKNOWN: &str = "unknown turn: this hub holds no such talk, as happens once the hub that ran it restarts; what it answered is in talk.history";

pub fn talk_tools(ctx: Arc<AgentToolsContext>) -> Vec<Arc<dyn Tool>> {
    vec![
        Arc::new(SendTool {
            ctx: Arc::clone(&ctx),
        }),
        Arc::new(PollTool {
            ctx: Arc::clone(&ctx),
        }),
        Arc::new(HistoryTool { ctx }),
    ]
}

/// The agent whose endpoint the call came through.
fn here() -> Result<String, ToolResult> {
    CURRENT_AGENT_ID
        .try_with(Clone::clone)
        .ok()
        .filter(|id| !id.is_empty())
        .ok_or_else(|| ToolResult::failure("no agent in scope", 0))
}

fn parsed<T: serde::de::DeserializeOwned>(input: serde_json::Value) -> Result<T, ToolResult> {
    serde_json::from_value(input)
        .map_err(|e| ToolResult::failure(format!("invalid arguments: {e}"), 0))
}

/// `uid`'s talk whose session is `id`.
fn own_talk(service: &AgentService, id: &str, uid: &str) -> Result<Session, ToolResult> {
    own_session(service, id, uid, |channel| {
        talk::person_of(channel) == Some(uid)
    })
}

#[derive(Debug, Deserialize)]
struct SendArgs {
    message: String,
    session: String,
    #[serde(default)]
    wait_seconds: Option<u64>,
}

struct SendTool {
    ctx: Arc<AgentToolsContext>,
}

impl SendTool {
    async fn run(&self, input: serde_json::Value) -> Result<ToolResult, ToolResult> {
        let args: SendArgs = parsed(input)?;
        let uid = caller()?;
        let service = reach_agent(&self.ctx, &uid, Some(&here()?))?;
        let going_on = match args.session.trim() {
            NEW => None,
            id => Some(own_talk(&service, id, &uid)?),
        };
        let channel = match &going_on {
            Some(session) => session.channel.clone(),
            None => talk::new_channel(&uid),
        };
        if let Some(why) = crate::commands::not_run(&args.message, &channel, &uid) {
            return Err(ToolResult::failure(why, 0));
        }
        // Counted apart from the person's own turns, which talks never crowd out.
        let slot = self
            .ctx
            .turns
            .admit(&format!("{}{uid}", talk::CHANNEL_PREFIX))?;
        let session = match going_on {
            Some(session) => session.id,
            None => service.create_new_session(&channel, &uid).map_err(|e| {
                ToolResult::failure(format!("could not start a new session: {e:#}"), 0)
            })?,
        };
        start_turn(
            &self.ctx,
            &service,
            Start {
                kind: Kind::Talk,
                uid,
                channel,
                message: args.message,
                resume: Some(session),
                self_serve: SelfServe::Unanswerable,
                wait_seconds: args.wait_seconds,
                slot,
            },
        )
        .await
    }
}

#[async_trait]
impl Tool for SendTool {
    fn name(&self) -> &str {
        SEND
    }

    fn description(&self) -> &str {
        "For an agent on another hub, speaking for the person: send this agent a message in a talk and get its reply. The talk runs with a member's powers, can't ask the person for an OK, and starts nothing that carries on after it. session=\"new\" starts a talk; the session_id it returns continues it. A reply longer than wait_seconds in coming returns status \"running\" with a turn_id for talk.poll."
    }

    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "message": { "type": "string", "description": "What to say to the agent" },
                "session": { "type": "string", "description": "\"new\", or the session_id of the talk to continue" },
                "wait_seconds": { "type": "integer", "minimum": 1, "description": "How long to wait for the reply before returning a turn_id" }
            },
            "required": ["message", "session"]
        })
    }

    async fn execute(&self, input: serde_json::Value) -> eyre::Result<ToolResult> {
        unwrap_or_result(self.run(input).await)
    }
}

#[derive(Debug, Deserialize)]
struct PollArgs {
    turn_id: String,
}

struct PollTool {
    ctx: Arc<AgentToolsContext>,
}

impl PollTool {
    async fn run(&self, input: serde_json::Value) -> Result<ToolResult, ToolResult> {
        let PollArgs { turn_id } = parsed(input)?;
        self.ctx
            .answer(&caller()?, Ask::PollTalk { turn_id })
            .await
            .ok_or_else(|| ToolResult::failure(UNKNOWN, 0))
    }
}

#[async_trait]
impl Tool for PollTool {
    fn name(&self) -> &str {
        POLL
    }

    fn description(&self) -> &str {
        "Check on a talk.send turn that returned a turn_id: whether it still runs, and, once finished, the reply."
    }

    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": { "turn_id": { "type": "string" } },
            "required": ["turn_id"]
        })
    }

    async fn execute(&self, input: serde_json::Value) -> eyre::Result<ToolResult> {
        unwrap_or_result(self.run(input).await)
    }
}

#[derive(Debug, Deserialize)]
struct HistoryArgs {
    session_id: String,
    #[serde(default)]
    last_n: Option<usize>,
}

struct HistoryTool {
    ctx: Arc<AgentToolsContext>,
}

impl HistoryTool {
    fn run(&self, input: serde_json::Value) -> Result<ToolResult, ToolResult> {
        let args: HistoryArgs = parsed(input)?;
        let uid = caller()?;
        let service = reach_agent(&self.ctx, &uid, Some(&here()?))?;
        let session = own_talk(&service, &args.session_id, &uid)?;
        Ok(history_of(&session, args.last_n))
    }
}

#[async_trait]
impl Tool for HistoryTool {
    fn name(&self) -> &str {
        HISTORY
    }

    fn description(&self) -> &str {
        "Read the recent messages of one talk with this agent, by the session_id talk.send returned. The person's other conversations aren't here."
    }

    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "session_id": { "type": "string" },
                "last_n": { "type": "integer", "minimum": 1, "maximum": HISTORY_MAX, "description": "Conversational messages to return, newest last (default 20)" }
            },
            "required": ["session_id"]
        })
    }

    async fn execute(&self, input: serde_json::Value) -> eyre::Result<ToolResult> {
        unwrap_or_result(self.run(input))
    }
}
