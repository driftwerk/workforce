//! `crew.channel` (DW-927 §4.3), narrowed once channels were retired
//! (DW-1231 §3.1): a helper tells Watch what it must know (DW-1302 §3.2),
//! and a helper or the Watch reads main; main reads a helper's or the
//! Watch's conversation. An earlier call of the actions channels had is
//! answered that they are retired, and changes nothing.

use std::sync::{Arc, Weak};
use std::time::Instant;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use eyre::Result;
use serde_json::{json, Value};
use uuid::Uuid;
use workforce_agent::tools::{Reach, Tool, ToolResult};
use workforce_common::session::SessionStore;
use workforce_core::text_enum;

use super::{named, said, tell_main, Event, RETIRED};
use crate::boss::store::{BossStore, Conversation};
use crate::boss::{BossKey, Bosses};
use crate::conversation_seed::SeedScope;
use crate::desk_crew::CrewHub;

pub const NAME: &str = "crew.channel";

const DESCRIPTION: &str = "Beside your main conversation with the person run your helpers and the Watch, each a conversation of its own. From a helper: tell Watch, Desk's own lane beside main, what it must know (text; wake: true only when Watch must act on it now, else Watch hears it with its next turn), or read main (since). From the Watch: read main (since); it tells main nothing. From main: read what was said lately in a helper's or the Watch's conversation (channel: its id, from crew.helper list or your board; since). Start, tell and stop helpers with crew.helper.";

text_enum!(Act {
    Tell => "tell",
    Read => "read",
    List => "list",
    Open => "open",
    Hand => "hand",
    Take => "take",
    Close => "close",
    Promote => "promote",
    Move => "move",
});

const NOT_RUNNING: &str = "Not done: Desk is not running.";

/// What main's `tell` is answered with: it tells a helper with
/// `crew.helper`.
const TELL_A_HELPER: &str =
    "Not told: from main, tell a helper with crew.helper tell, naming it by its id.";

/// `crew.channel`, for the boss `agent`.
pub struct ChannelTool {
    crew: Weak<CrewHub>,
    store: Arc<dyn BossStore>,
    agent: String,
}

/// What a call reaches: the family's store and bus, the boss's sessions,
/// the conversation whose turn it is and its main one.
struct Reached<'a> {
    bosses: &'a Bosses,
    sessions: &'a dyn SessionStore,
    c: Conversation,
    main: Conversation,
}

impl ChannelTool {
    pub fn new(crew: &Arc<CrewHub>, store: Arc<dyn BossStore>, agent: impl Into<String>) -> Self {
        Self {
            crew: Arc::downgrade(crew),
            store,
            agent: agent.into(),
        }
    }

    /// The conversation whose turn this is, when it is this agent's.
    async fn conversation(&self) -> Result<Conversation, String> {
        let found = crate::boss::this_turns(self.store.as_ref())
            .await
            .map_err(unread)?;
        found.filter(|c| c.key.agent == self.agent).ok_or_else(|| {
            "Helpers are kept beside your boss conversation, and this turn isn't one of it.".into()
        })
    }

    async fn run(&self, input: &Value) -> Result<String, String> {
        let act = Act::parse(text(input, "action").unwrap_or_default())
            .map_err(|_| "action is tell or read.".to_string())?;
        if !matches!(act, Act::Tell | Act::Read) {
            return Err(RETIRED.into());
        }
        let crew = self.crew.upgrade().ok_or(NOT_RUNNING)?;
        let bosses = crew.bosses().ok_or(NOT_RUNNING)?;
        let service = crew.service(&self.agent).ok_or(NOT_RUNNING)?;
        let c = self.conversation().await?;
        let helps = c.child.as_ref().is_some_and(|k| k.helper);
        if c.key.family() != BossKey::MAIN && !helps {
            return Err(
                "Helpers are kept beside your main conversation with the person, not a group's."
                    .into(),
            );
        }
        let main = match &c.child {
            None => c.clone(),
            Some(child) => self
                .store
                .conversation(child.parent)
                .await
                .map_err(unread)?
                .ok_or("Your main conversation is gone.")?,
        };
        let r = Reached {
            bosses,
            sessions: service.sessions.as_ref(),
            c,
            main,
        };
        match (act, r.c.child.is_some()) {
            (Act::Tell, true) => tell_main_of(&r, input).await,
            (Act::Read, true) => read(&r, r.main.id, SeedScope::Main, input),
            (Act::Read, false) => {
                let beside = beside(&r, input).await?;
                let name = named(r.bosses.store.as_ref(), &beside)
                    .await
                    .map_err(unread)?;
                read(&r, beside.id, SeedScope::Beside, input)
                    .map(|lines| format!("{name}:\n{lines}"))
            }
            (Act::Tell, false) => Err(TELL_A_HELPER.into()),
            _ => Err(RETIRED.into()),
        }
    }
}

/// A helper's words for its family, which Watch hears
/// ([`crate::boss::inbox::lane`]); Watch itself tells main nothing.
async fn tell_main_of(r: &Reached<'_>, input: &Value) -> Result<String, String> {
    if r.c.child.as_ref().is_some_and(|k| k.watch) {
        return Err(WATCH_TELLS_NOTHING.into());
    }
    let text = text(input, "text").ok_or("Say what to tell, in text.")?;
    let key = format!("{}:{}", r.c.latest_turn(), said_once(&r.c, text));
    let event = match input.get("wake").and_then(Value::as_bool) {
        Some(true) => Event::Says,
        _ => Event::Notes,
    };
    tell_main(r.bosses, &r.c, event, &key, text)
        .await
        .map_err(unkept)?;
    Ok("Told Watch.".into())
}

/// What Watch is answered when it would tell main something.
const WATCH_TELLS_NOTHING: &str = "Not told: main hears only the person, and its board shows what you do. Act on it yourself, and tell the person only what is theirs.";

/// What was said lately in the conversation `id`, since the `since` given.
fn read(r: &Reached<'_>, id: Uuid, scope: SeedScope, input: &Value) -> Result<String, String> {
    let since = match text(input, "since") {
        Some(at) => Some(
            DateTime::parse_from_rfc3339(at)
                .map_err(|_| "since is a time, like 2026-12-10T16:00:00Z.".to_string())?
                .with_timezone(&Utc),
        ),
        None => None,
    };
    Ok(said(r.sessions, id, since, scope, |_| false)
        .map_err(unread)?
        .unwrap_or_else(|| "Nothing was said there since.".into()))
}

/// The helper or Watch of main's `input` names by its id.
async fn beside(r: &Reached<'_>, input: &Value) -> Result<Conversation, String> {
    const SAY: &str = "Say whose conversation: channel, a helper's or the Watch's id, from crew.helper list or your board.";
    let id: Uuid = text(input, "channel")
        .ok_or(SAY)?
        .parse()
        .map_err(|_| SAY.to_string())?;
    r.bosses
        .store
        .conversation(id)
        .await
        .map_err(unread)?
        .filter(|c| {
            c.child
                .as_ref()
                .is_some_and(|k| k.parent == r.main.id && (k.hears_the_person() || k.watch))
        })
        .ok_or_else(|| SAY.into())
}

/// The same words told the same way once a turn.
fn said_once(to: &Conversation, text: &str) -> Uuid {
    Uuid::new_v5(&to.id, text.as_bytes())
}

fn text<'a>(input: &'a Value, key: &str) -> Option<&'a str> {
    input[key].as_str().map(str::trim).filter(|s| !s.is_empty())
}

fn unread(e: eyre::Report) -> String {
    tracing::warn!(error = %format!("{e:#}"), "a boss's helpers couldn't be read");
    "Your helpers couldn't be read just now.".into()
}

fn unkept(e: eyre::Report) -> String {
    tracing::warn!(error = %format!("{e:#}"), "a boss's word for main couldn't be kept");
    "Not done: Desk couldn't keep it just now; try again in a moment.".into()
}

#[async_trait]
impl Tool for ChannelTool {
    fn name(&self) -> &str {
        NAME
    }

    fn description(&self) -> &str {
        DESCRIPTION
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": { "type": "string", "enum": ["tell", "read"] },
                "channel": { "type": "string", "description": "read, from main: the helper or the Watch, by its id" },
                "text": { "type": "string", "description": "tell: what to tell main" },
                "wake": { "type": "boolean", "description": "tell: true when main must act on it now; otherwise it reaches main with its next turn" },
                "since": { "type": "string", "description": "read: only what was said after this time (RFC 3339)" }
            },
            "required": ["action"]
        })
    }

    async fn execute(&self, input: Value) -> Result<ToolResult> {
        let started = Instant::now();
        let ran = self.run(&input).await;
        let ms = started.elapsed().as_millis() as u64;
        Ok(match ran {
            Ok(said) => ToolResult::success(Value::String(said), ms),
            Err(why) => ToolResult::failure(why, ms),
        })
    }

    /// The boss's own bookkeeping, at every level: it touches nothing of
    /// the person's.
    fn standing_choice(&self, _input: &Value) -> bool {
        true
    }

    fn reach(&self, input: &Value) -> Option<Reach> {
        Some(match input["action"].as_str().map(str::trim) {
            Some("read") => Reach::Reads,
            _ => Reach::Stays,
        })
    }
}
