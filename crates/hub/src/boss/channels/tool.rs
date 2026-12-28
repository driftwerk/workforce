//! `crew.channel` (DW-927 §4.3): main lists its children, takes work back,
//! tells and reads one, and closes one; a child tells main and reads it.
//! Channels are retired (DW-1231 §3.5), so none is opened, handed work,
//! made of a thread or moved to again.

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

use super::{about, listed, named, said, tell_main, Event, RETIRED};
use crate::boss::store::{BossStore, ChannelState, Child, Conversation, NewNotice, NoticeKind};
use crate::boss::{work, BossKey, Bosses};
use crate::conversation_seed::SeedScope;
use crate::desk_crew::CrewHub;

pub const NAME: &str = "crew.channel";

const DESCRIPTION: &str = "Your channels: conversations of your own beside your main one with the person, each a channel for one piece of work or a thread of your DM, every one running at the same time as you. From main: list them (all: the archived too), open one for a piece of work at the top of your work list (item), hand an item to a channel (item, channel) or take it back into main (item), tell a channel something it should act on (channel, text), read what was said there lately (channel, since), close one whose work is closed (channel), make a thread the channel for a piece of work (channel, item), or move the person's words in main that are about one channel's work there with your answer to them (message: their message's id, channel), as their settings say: offered on a card, moved, or kept in main. From a channel: tell main what spans other work (text; wake: true only when main must act on it now, else it reaches main with its next turn), or read main (since); a thread reads main but tells it nothing. A channel is named by the channel id the Channels block gives, an item by its handle or id.";

text_enum!(Act {
    List => "list",
    Open => "open",
    Hand => "hand",
    Take => "take",
    Tell => "tell",
    Read => "read",
    Close => "close",
    Promote => "promote",
    Move => "move",
});

const NOT_RUNNING: &str = "Not done: Desk is not running.";

/// `crew.channel`, for the boss `agent`.
pub struct ChannelTool {
    crew: Weak<CrewHub>,
    store: Arc<dyn BossStore>,
    agent: String,
}

/// What a call reaches: the crew, the family's store and bus, and the
/// boss's sessions.
struct Reached<'a> {
    crew: &'a Arc<CrewHub>,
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
            "Channels are kept beside your boss conversation, and this turn isn't one of it.".into()
        })
    }

    async fn run(&self, input: &Value) -> Result<String, String> {
        let act = Act::parse(text(input, "action").unwrap_or_default()).map_err(|_| {
            "action is list, open, hand, take, tell, read, close, promote or move.".to_string()
        })?;
        let crew = self.crew.upgrade().ok_or(NOT_RUNNING)?;
        let bosses = crew.bosses().ok_or(NOT_RUNNING)?;
        let service = crew.service(&self.agent).ok_or(NOT_RUNNING)?;
        let c = self.conversation().await?;
        let helps = c.child.as_ref().is_some_and(|k| k.helper);
        if c.key.family() != BossKey::MAIN && !helps {
            return Err(
                "Channels are kept beside your main conversation with the person, not a group's."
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
            crew: &crew,
            bosses,
            sessions: service.sessions.as_ref(),
            c,
            main,
        };
        match (act, r.c.child.is_some()) {
            (Act::List, _) => list(&r, input).await,
            (Act::Tell, true) => tell_main_of(&r, input).await,
            (Act::Read, true) => read(&r, r.main.id, SeedScope::Main, input),
            (_, true) if r.c.is_watch() => Err(WATCH_ACTS_ITSELF.into()),
            (_, true) => Err("Only your main conversation does that: tell Watch what you need with crew.channel tell and wake: true.".into()),
            (Act::Open | Act::Hand | Act::Promote | Act::Move, false) => Err(RETIRED.into()),
            (Act::Take, false) => taken(&r, input).await,
            (Act::Tell, false) => told(&r, input).await,
            (Act::Read, false) => {
                let channel = channel(&r, input).await?;
                let name = named(r.bosses.store.as_ref(), &channel)
                    .await
                    .map_err(unread)?;
                read(&r, channel.id, SeedScope::Beside, input)
                    .map(|lines| format!("{name}:\n{lines}"))
            }
            (Act::Close, false) => closed(&r, input).await,
        }
    }
}

async fn list(r: &Reached<'_>, input: &Value) -> Result<String, String> {
    let all = input["all"].as_bool().unwrap_or(false);
    let needs = |about: String| async move { r.crew.still_needs(&about).await };
    Ok(listed(r.bosses.store.as_ref(), r.main.id, all, needs)
        .await
        .map_err(unread)?
        .unwrap_or_else(|| "You have no channels.".into()))
}

async fn taken(r: &Reached<'_>, input: &Value) -> Result<String, String> {
    let item = item(r, input).await?;
    let store = r.bosses.store.as_ref();
    match store.hand(item.id, r.main.id).await.map_err(unkept)? {
        true => Ok(format!(
            "“{}”, and its sessions, are yours again in main.",
            item.title
        )),
        false => Err(format!("“{}” is no longer on your work list.", item.title)),
    }
}

/// Main's words for an open channel, given it as a `handed` notice that
/// wakes it.
async fn told(r: &Reached<'_>, input: &Value) -> Result<String, String> {
    let channel = channel(r, input).await?;
    let text = words(input)?;
    let store = r.bosses.store.as_ref();
    let name = named(store, &channel).await.map_err(unread)?;
    if is_closed(&channel) {
        return Err(format!(
            "Not told: {name} is closed; carry its work on here."
        ));
    }
    let notice = NewNotice {
        conversation: channel.id,
        kind: NoticeKind::Handed,
        source: "boss".into(),
        about: Some(about(r.main.id)),
        dedupe: format!("main:{}:{}", r.c.latest_turn(), said_once(&channel, text)),
        text: format!("Main: {text}"),
        at: store.now().await.map_err(unread)?,
        digest: None,
    };
    if store.record(&notice).await.map_err(unkept)?.is_some() {
        r.bosses.bus.kick(channel.id).await;
    }
    Ok(format!("Told {name}."))
}

/// A channel's or a helper's words for its family, which Watch hears
/// ([`crate::boss::inbox::lane`]); a thread, the person's own place, and Watch itself
/// tell it nothing.
async fn tell_main_of(r: &Reached<'_>, input: &Value) -> Result<String, String> {
    if r.c.child.as_ref().is_some_and(Child::is_thread) {
        return Err("Not told: a thread of your DM is the person's own place and tells main nothing; answer the person here.".into());
    }
    if r.c.child.as_ref().is_some_and(|k| k.watch) {
        return Err(WATCH_TELLS_NOTHING.into());
    }
    let text = words(input)?;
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

/// What Watch is answered when it would do one of main's acts on its
/// channels: take, close, open, hand, promote or move.
const WATCH_ACTS_ITSELF: &str = "Not done: that is main's, and main hears only the person. Act on what you watch yourself: start and steer helpers with crew.helper.";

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
    Ok(said(r.sessions, id, since, scope)
        .map_err(unread)?
        .unwrap_or_else(|| "Nothing was said there since.".into()))
}

/// A channel closed: done, what it still acts on handed back to main. Its
/// own work must be closed first.
async fn closed(r: &Reached<'_>, input: &Value) -> Result<String, String> {
    let channel = channel(r, input).await?;
    let store = r.bosses.store.as_ref();
    let name = named(store, &channel).await.map_err(unread)?;
    if is_closed(&channel) {
        return Ok(format!("{name} is closed already."));
    }
    if channel.child.as_ref().is_some_and(|c| c.watch) {
        return Err(format!(
            "Not closed: {name} stands beside you, hearing of the sessions no channel holds."
        ));
    }
    let items = store.items(r.main.id, false).await.map_err(unread)?;
    let own = channel.child.as_ref().and_then(|c| c.item);
    if let Some(open) = items
        .iter()
        .find(|i| Some(i.id) == own && i.state.is_open())
    {
        return Err(format!(
            "Not closed: its work “{}” is still open. Mark it done with crew.work (with its evidence), drop it, or take it back first.",
            open.title
        ));
    }
    let held = |id: Option<Uuid>| {
        id.and_then(|id| items.iter().find(|i| i.id == id))
            .is_some_and(|i| i.held_by == Some(channel.id))
    };
    for top in items
        .iter()
        .filter(|i| i.held_by == Some(channel.id) && i.state.is_open() && !held(i.parent))
    {
        store.hand(top.id, r.main.id).await.map_err(unkept)?;
    }
    store
        .set_channel_state(channel.id, ChannelState::Done)
        .await
        .map_err(unkept)?;
    Ok(format!(
        "Closed {name}; what it still held is yours again in main."
    ))
}

/// The item of the family's list `input` names.
async fn item(r: &Reached<'_>, input: &Value) -> Result<crate::boss::store::WorkItem, String> {
    let said = text(input, "item").ok_or("Say which item: its handle or id.")?;
    let items = r
        .bosses
        .store
        .items(r.main.id, false)
        .await
        .map_err(unread)?;
    let id = work::resolved(&items, said)?;
    items
        .into_iter()
        .find(|i| i.id == id)
        .ok_or_else(|| format!("No item {said} is on your work list."))
}

/// The child of main `input` names by its channel id.
async fn channel(r: &Reached<'_>, input: &Value) -> Result<Conversation, String> {
    const SAY: &str =
        "Say which channel: its channel id, from the Channels block or crew.channel list.";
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
                .is_some_and(|c| c.parent == r.main.id && !c.helper)
        })
        .ok_or_else(|| SAY.into())
}

/// Whether the child `c` is done or archived.
fn is_closed(c: &Conversation) -> bool {
    c.child
        .as_ref()
        .is_some_and(|c| c.state != ChannelState::Open)
}

fn words(input: &Value) -> Result<&str, String> {
    text(input, "text").ok_or_else(|| "Say what to tell, in text.".into())
}

/// The same words told the same way once a turn.
fn said_once(to: &Conversation, text: &str) -> Uuid {
    Uuid::new_v5(&to.id, text.as_bytes())
}

fn text<'a>(input: &'a Value, key: &str) -> Option<&'a str> {
    input[key].as_str().map(str::trim).filter(|s| !s.is_empty())
}

fn unread(e: eyre::Report) -> String {
    tracing::warn!(error = %format!("{e:#}"), "a boss's channels couldn't be read");
    "Your channels couldn't be read just now.".into()
}

fn unkept(e: eyre::Report) -> String {
    tracing::warn!(error = %format!("{e:#}"), "a boss's channel couldn't be changed");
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
                "action": { "type": "string", "enum": ["list", "open", "hand", "take", "tell", "read", "close", "promote", "move"] },
                "item": { "type": "string", "description": "open, hand, take, promote: the item, by its handle or id" },
                "channel": { "type": "string", "description": "hand, tell, read, close, promote, move: the channel, by its channel id" },
                "message": { "type": "string", "description": "move: the id of the person's message in your DM" },
                "text": { "type": "string", "description": "tell: what to tell" },
                "wake": { "type": "boolean", "description": "tell, from a channel: true when main must act on it now; otherwise it reaches main with its next turn" },
                "since": { "type": "string", "description": "read: only what was said after this time (RFC 3339)" },
                "all": { "type": "boolean", "description": "list: the archived channels too" }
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
            Some("list" | "read") => Reach::Reads,
            _ => Reach::Stays,
        })
    }
}
