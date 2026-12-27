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
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde::Deserialize;

use workforce_agent::runner::{SessionContext, CURRENT_AGENT_ID};
use workforce_agent::talk;
use workforce_agent::tools::approval::SelfServe;
use workforce_agent::tools::{Tool, ToolResult};
use workforce_common::session::Session;

use super::agent_tools::{
    begin_turn, caller, history_of, own_session, reach_agent, turn_result, unwrap_or_result,
    AgentToolsContext, ChatTurn, Kind, Start, HISTORY_MAX,
};
use super::fleet::{Ask, Key};
use super::talk_said::{standing, AlreadySaid, Said, Standing};
use crate::serve::AgentService;

pub const SEND: &str = "talk.send";
pub const POLL: &str = "talk.poll";
pub const HISTORY: &str = "talk.history";

/// How long a message waits for another of its talk being set up, which may
/// be itself sent twice, before its sender is told to try again.
const SETTING_UP: Duration = Duration::from_secs(10);
const LOOK_AGAIN: Duration = Duration::from_millis(200);
pub(super) const BUSY: &str =
    "this talk is still taking another message; send this one again shortly, under the same id";
const CUT_SHORT: &str = "turn failed: this message was taken before and its turn was cut short, so it isn't run again; what it did before that is in talk.history";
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
    id: Said,
    message: String,
    #[serde(default)]
    wait_seconds: Option<u64>,
}

struct SendTool {
    ctx: Arc<AgentToolsContext>,
}

/// One message on its way into a talk.
struct Sent<'a> {
    ctx: &'a Arc<AgentToolsContext>,
    service: Arc<AgentService>,
    uid: String,
    channel: String,
    /// The id its turn is polled by, the same however often it is sent.
    turn_id: String,
    args: SendArgs,
}

impl SendTool {
    async fn run(&self, input: serde_json::Value) -> Result<ToolResult, ToolResult> {
        let args: SendArgs = parsed(input)?;
        let uid = caller()?;
        let service = reach_agent(&self.ctx, &uid, Some(&here()?))?;
        let channel = talk::channel(&uid, args.id.talk);
        if let Some(why) = crate::commands::not_run(&args.message, &channel, &uid) {
            return Err(ToolResult::failure(why, 0));
        }
        let sent = Sent {
            ctx: &self.ctx,
            turn_id: args.id.turn_id(&uid, service.agent_id.as_str()),
            service,
            uid,
            channel,
            args,
        };
        let give_up = Instant::now() + SETTING_UP;
        loop {
            if let Some(stands) = sent.stands().await? {
                return Ok(stands);
            }
            if let Some(turn) = sent.begin().await? {
                turn.wait(self.ctx.turn_wait(sent.args.wait_seconds)).await;
                return Ok(turn_result(&self.ctx, &turn, Some(sent.turn_id)).await);
            }
            if Instant::now() >= give_up {
                return Err(ToolResult::failure(BUSY, 0));
            }
            tokio::time::sleep(LOOK_AGAIN).await;
        }
    }
}

impl Sent<'_> {
    /// Where it stands when it was taken before: its turn, wherever that
    /// runs, or its reply. A turn cut short is reported failed and never run
    /// again: what it did before that isn't known.
    async fn stands(&self) -> Result<Option<ToolResult>, ToolResult> {
        let ask = Ask::PollTalk {
            turn_id: self.turn_id.clone(),
        };
        if let Some(turn) = self.ctx.answer(&self.uid, ask).await {
            return Ok(Some(turn));
        }
        let (session, standing) = standing(
            self.service.sessions.as_ref(),
            &self.channel,
            &self.uid,
            &self.args.id.to_string(),
            || self.ctx.turns.talks(&self.channel),
        )
        .map_err(|e| ToolResult::failure(format!("could not read the talk: {e:#}"), 0))?;
        let payload = |status: &str| {
            serde_json::json!({
                "status": status,
                "session_id": session,
                "agent_id": self.service.agent_id.as_str(),
            })
        };
        Ok(match standing {
            Standing::Unsaid => None,
            Standing::Running => {
                let mut running = payload("running");
                running["turn_id"] = self.turn_id.clone().into();
                Some(ToolResult::success(running, 0))
            }
            Standing::Answered(reply) => {
                let mut done = payload("done");
                done["reply"] = reply.into();
                Some(ToolResult::success(done, 0))
            }
            Standing::CutShort => Some(ToolResult::failure(CUT_SHORT, 0)),
        })
    }

    /// Its turn, started and followed whether or not the caller stays;
    /// `None` while another of its talk's messages is being taken.
    async fn begin(&self) -> Result<Option<Arc<ChatTurn>>, ToolResult> {
        let Some(talking) = self.ctx.turns.talking(&self.channel) else {
            return Ok(None);
        };
        // Counted apart from the person's own turns, which talks never crowd out.
        let slot = self
            .ctx
            .turns
            .admit(&format!("{}{}", talk::CHANNEL_PREFIX, self.uid))?
            .of(talking);
        let start = Start {
            kind: Kind::Talk,
            uid: self.uid.clone(),
            channel: self.channel.clone(),
            message: self.args.message.clone(),
            external_id: Some(self.args.id.to_string()),
            resume: None,
            self_serve: SelfServe::Unanswerable,
            wait_seconds: None,
            slot,
        };
        let (ctx, service) = (Arc::clone(self.ctx), Arc::clone(&self.service));
        let turn_id = self.turn_id.clone();
        let begun = SessionContext::capture()
            .spawn(async move {
                let turn = begin_turn(&ctx, &service, start).await?;
                ctx.turns.insert_as(turn_id.clone(), Arc::clone(&turn));
                turn.hold(Key::Turn(turn_id)).await;
                Ok::<_, eyre::Report>(turn)
            })
            .await
            .map_err(eyre::Report::from)
            .and_then(|begun| begun);
        match begun {
            Ok(turn) => Ok(Some(turn)),
            Err(e) if e.is::<AlreadySaid>() || crate::session_turn_claim::held(&e) => Ok(None),
            Err(e) => Err(ToolResult::failure(
                format!("could not start the turn: {e:#}"),
                0,
            )),
        }
    }
}

#[async_trait]
impl Tool for SendTool {
    fn name(&self) -> &str {
        SEND
    }

    fn description(&self) -> &str {
        "For an agent on another hub, speaking for the person: send this agent a message in a talk and get its reply. The talk runs with a member's powers, can't ask the person for an OK, and starts nothing that carries on after it. id names the message, `<talk>:<number>`: the talk's own UUID, the same for each of its messages, and the message's number in it; sent again under the same id, it is answered for and never run twice. A reply longer than wait_seconds in coming returns status \"running\" with a turn_id for talk.poll."
    }

    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "id": { "type": "string", "description": "`<talk>:<number>`: the talk's UUID, the same for all its messages, and this message's number in it" },
                "message": { "type": "string", "description": "What to say to the agent" },
                "wait_seconds": { "type": "integer", "minimum": 1, "description": "How long to wait for the reply before returning a turn_id" }
            },
            "required": ["id", "message"]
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
