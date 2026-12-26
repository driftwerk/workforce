//! `crew.channel` (DW-927 §4.3): main opens a channel for a piece of work,
//! hands work to one or takes it back, tells and reads one, closes one, and
//! makes a thread a channel; a child tells main and reads it.

use std::sync::{Arc, Weak};
use std::time::Instant;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use eyre::Result;
use serde_json::{json, Value};
use uuid::Uuid;
use workforce_agent::tools::{Reach, Tool, ToolResult};
use workforce_common::oversight::{Cadence, Moves};
use workforce_common::session::SessionStore;
use workforce_core::text_enum;
use workforce_desk::open_item::{NewItem, OpenKind};
use workforce_desk::open_item_store::Opened;

use super::{
    about, listed, named, open, room, said, tell_main, Event, FULL, KEEP, MOVE, OFF, UNSHOWN,
};
use crate::boss::store::{
    BossStore, ChannelState, Child, Conversation, NewNotice, NoticeKind, WorkItem,
};
use crate::boss::{work, BossKey, Bosses};
use crate::conversation_seed::SeedScope;
use crate::desk_crew::CrewHub;

pub const NAME: &str = "crew.channel";

const DESCRIPTION: &str = "Your channels: conversations of your own beside your main one with the person, each a channel for one piece of work or a thread of your DM, every one running at the same time as you. From main: list them (all: the archived too), open one for a piece of work at the top of your work list (item), hand an item to a channel (item, channel) or take it back into main (item), tell a channel something it should act on (channel, text), read what was said there lately (channel, since), close one whose work is closed or taken back (channel; archive: true, for one done already too, when the person wants it gone from their list: it leaves it at once, its messages kept), make a thread the channel for a piece of work (channel, item), or move the person's words in main that are about one channel's work there with your answer to them (message: their message's id, channel), as their settings say: offered on a card, moved, or kept in main. From a channel: tell main what spans other work (text; wake: true only when main must act on it now, else it reaches main with its next turn), or read main (since); a thread reads main but tells it nothing. A channel is named by the channel id the Channels block gives, an item by its handle or id.";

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
/// boss's service and sessions.
struct Reached<'a> {
    crew: &'a Arc<CrewHub>,
    service: &'a Arc<crate::serve::AgentService>,
    bosses: &'a Bosses,
    sessions: &'a dyn SessionStore,
    c: Conversation,
    main: Conversation,
    /// The person's update settings, their family's.
    cadence: Cadence,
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
        if c.key.family() != BossKey::MAIN {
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
        let base = crew
            .overseer_named(&self.agent)
            .map(|(_, o)| o.updates.cadence)
            .unwrap_or_default();
        let cadence = crate::boss::updates::of(self.store.as_ref(), &main, base).await;
        let off = match super::kept(service.sessions.as_ref(), &main, cadence.channels) {
            Ok(true) => None,
            Ok(false) if cadence.channels => Some(UNSHOWN),
            Ok(false) => Some(OFF),
            Err(e) => return Err(unread(e)),
        };
        if let (Some(why), Act::Open | Act::Hand | Act::Promote | Act::Move, None) =
            (off, act, &c.child)
        {
            return Err(format!("Not done: {why}"));
        }
        let r = Reached {
            crew: &crew,
            service: &service,
            bosses,
            sessions: service.sessions.as_ref(),
            c,
            main,
            cadence,
        };
        match (act, r.c.child.is_some()) {
            (Act::List, _) => list(&r, input).await,
            (Act::Tell, true) => tell_main_of(&r, input).await,
            (Act::Read, true) => read(&r, r.main.id, SeedScope::Main, input),
            (_, true) => Err("Only your main conversation does that: tell it what you need with crew.channel tell and wake: true.".into()),
            (Act::Open, false) => opened(&r, input).await,
            (Act::Hand, false) => handed(&r, input).await,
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
            (Act::Promote, false) => promoted(&r, input).await,
            (Act::Move, false) => moved(&r, input).await,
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

/// A channel opened, or the one open already, for the item named.
async fn opened(r: &Reached<'_>, input: &Value) -> Result<String, String> {
    let store = r.bosses.store.as_ref();
    let item = item(r, input).await?;
    if !item.state.is_open() || item.parent.is_some() {
        return Err(format!(
            "Not opened: “{}” isn't open work at the top of your list; a channel is for one.",
            item.title
        ));
    }
    let open_already = store
        .children(r.main.id, false)
        .await
        .map_err(unread)?
        .iter()
        .filter_map(|c| c.child.as_ref())
        .any(|c| c.item == Some(item.id) && c.state == ChannelState::Open);
    if !open_already && !room(store, &r.main).await.map_err(unread)? {
        return Err(format!("Not opened: {FULL}"));
    }
    let channel = open(r.bosses, r.sessions, &r.main, &item)
        .await
        .map_err(unkept)?;
    let name = named(store, &channel).await.map_err(unread)?;
    Ok(format!(
        "{name} (channel {}) runs beside you now: its work and the sessions on it are its own.",
        channel.id
    ))
}

async fn handed(r: &Reached<'_>, input: &Value) -> Result<String, String> {
    let item = item(r, input).await?;
    let channel = channel(r, input).await?;
    let store = r.bosses.store.as_ref();
    let name = named(store, &channel).await.map_err(unread)?;
    match store.hand(item.id, channel.id).await.map_err(unkept)? {
        true => Ok(format!(
            "Handed “{}”, and its sessions, to {name}.",
            item.title
        )),
        false => Err(format!(
            "Not handed: {name} is closed; open a channel for it instead."
        )),
    }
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
            "Not told: {name} is closed; open a channel for its work again, or carry it on here."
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

/// A channel's words for main; a thread, the person's own place, tells it
/// nothing.
async fn tell_main_of(r: &Reached<'_>, input: &Value) -> Result<String, String> {
    if r.c.child.as_ref().is_some_and(Child::is_thread) {
        return Err("Not told: a thread of your DM is the person's own place and tells main nothing; answer the person here.".into());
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
    Ok("Told main.".into())
}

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
/// own work must be closed, or taken back from it, first: work taken back
/// stays open where it is. With `archive`, one done already too, it is
/// archived at once, never while it holds open work or an unanswered
/// question: nothing of it is deleted, and it can be opened again.
async fn closed(r: &Reached<'_>, input: &Value) -> Result<String, String> {
    let channel = channel(r, input).await?;
    let store = r.bosses.store.as_ref();
    let name = named(store, &channel).await.map_err(unread)?;
    let archive = input["archive"].as_bool().unwrap_or(false);
    match channel.child.as_ref().map(|c| c.state) {
        Some(ChannelState::Archived) if archive => {
            // What came to it as it was archived, its archiver not back to
            // look again, or not able to put it back.
            return match keeping(r, &channel, &name).await? {
                None => Ok(format!("{name} is archived already.")),
                Some(why) => Err(put_back(r, &channel, ChannelState::Done, why).await),
            };
        }
        Some(ChannelState::Done | ChannelState::Archived) if !archive => {
            return Ok(format!("{name} is closed already."));
        }
        _ => {}
    }
    if channel.child.as_ref().is_some_and(|c| c.watch) {
        return Err(format!(
            "Not closed: {name} stands while channels are on, hearing of the sessions no channel holds."
        ));
    }
    if archive {
        return archived(r, &channel, &name).await;
    }
    if let Some(open) = store.close(channel.id, false).await.map_err(unkept)? {
        return Err(format!(
            "Not closed: its work “{}” is still open. Mark it done with crew.work (with its evidence), drop it, or take it back first.",
            open.title
        ));
    }
    Ok(format!(
        "Closed {name}; what it still held is yours again in main."
    ))
}

/// `channel`, named `name`, archived, unless something keeps it
/// ([`keeping`]).
async fn archived(r: &Reached<'_>, channel: &Conversation, name: &str) -> Result<String, String> {
    if let Some(why) = keeping(r, channel, name).await? {
        return Err(why);
    }
    let store = r.bosses.store.as_ref();
    let was = channel
        .child
        .as_ref()
        .map_or(ChannelState::Done, |c| c.state);
    if was == ChannelState::Open {
        // Closed first, so it is given no more work and keeps none.
        if let Some(open) = store.close(channel.id, false).await.map_err(unkept)? {
            return Err(holds(name, &open));
        }
    }
    store
        .set_channel_state(channel.id, ChannelState::Archived)
        .await
        .map_err(unkept)?;
    // What came to it since that look was saved before it was archived,
    // which waits for what is being saved, so this look sees it. What comes
    // later finds it archived and puts it back ([`BossStore::unarchive`]).
    match keeping(r, channel, name).await {
        Ok(None) => Ok(format!(
            "Archived {name}: it is gone from the person's list, its messages are kept, and the person can reopen it in Desk."
        )),
        Ok(Some(why)) | Err(why) => Err(put_back(r, channel, was, why).await),
    }
}

/// `why` `channel` can't stay archived, once it is back to `to`, or with
/// what to do when it couldn't be put back.
async fn put_back(
    r: &Reached<'_>,
    channel: &Conversation,
    to: ChannelState,
    why: String,
) -> String {
    match r.bosses.store.unarchive(channel.id, to).await {
        Ok(_) => why,
        Err(e) => format!(
            "{why} It is archived all the same, as it couldn't be put back: {} Close it with archive: true again, and it is put back.",
            unkept(e)
        ),
    }
}

/// Why `channel`, named `name`, can't be archived now: it still acts on
/// open work, or something in it waits on somebody.
async fn keeping(
    r: &Reached<'_>,
    channel: &Conversation,
    name: &str,
) -> Result<Option<String>, String> {
    let store = r.bosses.store.as_ref();
    let agent = r.service.agent_id.as_str();
    let open = store.items(r.main.id, true).await.map_err(unread)?;
    if let Some(open) = open.iter().find(|i| i.held_by == Some(channel.id)) {
        return Ok(Some(holds(name, open)));
    }
    if super::asks_wait(r.crew, store, agent, channel)
        .await
        .map_err(unread)?
    {
        return Ok(Some(format!(
            "Not archived: a question in or about {name} is still unanswered. Have it answered or settled first."
        )));
    }
    if super::requests_wait(r.crew, store, channel)
        .await
        .map_err(unread)?
    {
        return Ok(Some(format!(
            "Not archived: a session of {name} waits on a permission request. Have it allowed or denied first."
        )));
    }
    if super::words_wait(store, channel).await.map_err(unread)? {
        return Ok(Some(format!(
            "Not archived: the person wrote in {name}, and it hasn't been picked up yet. Have it answered first."
        )));
    }
    Ok(None)
}

/// That the channel `name` isn't archived while it acts on `open`.
fn holds(name: &str, open: &WorkItem) -> String {
    format!(
        "Not archived: {name} still holds “{}”, which is open. Mark it done with crew.work (with its evidence), drop it, or take it back first.",
        open.title
    )
}

/// A thread made the channel for a piece of work, the work handed to it:
/// a call again after a promotion that stopped before the hand finishes it.
async fn promoted(r: &Reached<'_>, input: &Value) -> Result<String, String> {
    let thread = channel(r, input).await?;
    let item = item(r, input).await?;
    let store = r.bosses.store.as_ref();
    if thread.child.as_ref().and_then(|c| c.item) != Some(item.id) {
        store
            .promote(thread.id, item.id)
            .await
            .map_err(unkept)?
            .ok_or_else(|| {
                format!(
                    "Not made a channel: it must be an open thread, and “{}” open work at the top of your list with no channel yet.",
                    item.title
                )
            })?;
    }
    store.hand(item.id, thread.id).await.map_err(unkept)?;
    Ok(format!(
        "The thread is now the channel for “{}” (channel {}).",
        item.title, thread.id
    ))
}

/// The person's words in main `input` names, moved to the channel it names
/// as their settings say: offered on a card under them, moved, or kept.
async fn moved(r: &Reached<'_>, input: &Value) -> Result<String, String> {
    let channel = channel(r, input).await?;
    let message = text(input, "message").ok_or("Say which of their messages: its id.")?;
    let store = r.bosses.store.as_ref();
    let name = named(store, &channel).await.map_err(unread)?;
    match r.cadence.moves {
        Moves::Never => Err(format!(
            "Not moved: the person keeps their words in main; answer them here, and tell {name} what it needs with crew.channel tell."
        )),
        Moves::Auto => {
            crate::boss::channels::moved(r.bosses, r.sessions, &channel, message)
                .await
                .map_err(unkept)?;
            Ok(format!("Moved their words and your answer to {name}: say so in one line."))
        }
        Moves::Propose => offered(r, &channel, &name, message).await,
    }
}

/// The card under the person's words `message` offering to move them to
/// `channel`, named `name`: put once, nothing waiting on its answer.
async fn offered(
    r: &Reached<'_>,
    channel: &Conversation,
    name: &str,
    message: &str,
) -> Result<String, String> {
    let dm = r
        .sessions
        .get(&r.main.id.to_string())
        .map_err(unread)?
        .ok_or_else(|| "Your DM with the person is gone.".to_string())?;
    if !dm
        .messages
        .iter()
        .any(|m| m.id == message && m.role == workforce_common::session::MessageRole::User)
    {
        return Err(format!(
            "No message {message} of the person's is in your DM."
        ));
    }
    let agent = r.service.agent_id.as_str();
    let mut new = NewItem::ask(
        agent,
        OpenKind::Ask,
        None,
        &format!("This is about {name}."),
    );
    new.dedupe_key = crate::boss::channels::move_card_key(channel.id, message);
    new.options = vec![MOVE.to_string(), KEEP.to_string()];
    new.cant_decide = Some("Only you say where your words go.".into());
    match r
        .crew
        .desk()
        .store()
        .item_open(&new)
        .await
        .map_err(unkept)?
    {
        Opened::New(i) => {
            r.crew.post_item(agent, &i, i.headline(), Vec::new()).await;
            Ok(format!(
                "Offered to move it to {name}: nothing waits on their answer, so answer them here meanwhile."
            ))
        }
        _ => Ok(format!(
            "Offered already: it moves to {name} when they say so."
        )),
    }
}

/// The item of the family's list `input` names.
async fn item(r: &Reached<'_>, input: &Value) -> Result<WorkItem, String> {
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
        .filter(|c| c.child.as_ref().is_some_and(|c| c.parent == r.main.id))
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
                "archive": { "type": "boolean", "description": "close: archive it at once, one done already too, so it leaves the person's list; refused while it holds open work or an unanswered question" },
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
