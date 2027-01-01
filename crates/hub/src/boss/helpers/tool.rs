//! `crew.helper` (DW-1231 §2.3): main, or Watch beside it, starts a helper
//! on one of the person's asks, tells a running one what the person added,
//! stops one they called off, and lists them. Each call answers at once: the
//! helper runs beside main, and Watch hears when it ends.

use std::sync::{Arc, Weak};
use std::time::Instant;

use async_trait::async_trait;
use eyre::Result;
use serde_json::{json, Value};
use uuid::Uuid;
use workforce_agent::tools::{Reach, Tool, ToolResult};
use workforce_core::text_enum;

use super::{is_ended, is_helper, name};
use crate::boss::channels::{self, FULL};
use crate::boss::store::{BossStore, Conversation, WorkItem};
use crate::boss::work::{self, asks};
use crate::boss::Bosses;
use crate::desk_crew::CrewHub;

pub const NAME: &str = "crew.helper";

const DESCRIPTION: &str = "Your helpers: yourself, at work on one of the person's requests beside you, each a conversation of its own with your tools and rules, running at the same time as you and your other helpers. Start one for a request that needs more than a quick answer (ask: the handle given with their words; name: a short name for the work in plain words, at most 60 characters, shown wherever it is listed; brief: what to do, in your words): it answers the person under their message and ends, and you hear when it does. Tell a running one what the person added (helper, text; ask hands it another of their messages too), stop one they called off (helper), or list them. From main only.";

text_enum!(Act {
    Start => "start",
    Tell => "tell",
    Stop => "stop",
    List => "list",
});

const NOT_RUNNING: &str = "Not done: Desk is not running.";

/// What a call on a helper that has ended is answered with.
const ENDED: &str = "That helper has ended: start one again on its request if it should go on.";

/// What a start of a helper already at work on its request is answered
/// with.
const AT_WORK: &str = "It is at work on that request already, so it wasn't briefed again: tell it what is new with crew.helper tell.";

/// What a helper started is answered with.
const STARTED: &str = "It runs beside you and answers the person under their message; you'll hear when it ends. End your turn unless something else is quick.";

/// `crew.helper`, for the boss `agent`.
pub struct HelperTool {
    crew: Weak<CrewHub>,
    store: Arc<dyn BossStore>,
    agent: String,
}

/// What a call reaches: the crew and the family's store and bus, and main.
struct Reached<'a> {
    crew: &'a Arc<CrewHub>,
    bosses: &'a Bosses,
    main: Conversation,
    /// The conversation whose turn this is: main, or Watch beside it.
    by: Conversation,
}

impl HelperTool {
    pub fn new(crew: &Arc<CrewHub>, store: Arc<dyn BossStore>, agent: impl Into<String>) -> Self {
        Self {
            crew: Arc::downgrade(crew),
            store,
            agent: agent.into(),
        }
    }

    async fn run(&self, input: &Value) -> Result<Value, String> {
        let act = Act::parse(text(input, "action").unwrap_or_default())
            .map_err(|_| "action is start, tell, stop or list.".to_string())?;
        let crew = self.crew.upgrade().ok_or(NOT_RUNNING)?;
        let bosses = crew.bosses().ok_or(NOT_RUNNING)?;
        let caller = crate::boss::this_turns(self.store.as_ref())
            .await
            .map_err(unread)?
            .filter(|c| c.key.agent == self.agent)
            .ok_or(
                "Helpers are started beside your boss conversation, and this turn isn't one of it.",
            )?;
        let main = match caller.child.as_ref().map(|k| (k.watch, k.parent)) {
            None => caller.clone(),
            Some((true, main)) => self
                .store
                .conversation(main)
                .await
                .map_err(unread)?
                .ok_or(NOT_RUNNING)?,
            Some(_) if is_helper(&caller) => {
                return Err("You are a helper: do this request's work here; only main starts or steers helpers.".into());
            }
            Some(_) => {
                return Err("Only your main conversation and Watch start and steer helpers: tell Watch what you need with crew.channel tell and wake: true.".into());
            }
        };
        let service = crew.service(&self.agent).ok_or(NOT_RUNNING)?;
        if crate::boss::remote::is_remote(&service, &main) {
            return Err("Helpers are kept beside a conversation on the person's own Desk, not a Desk group's elsewhere: do this work here.".into());
        }
        let r = Reached {
            crew: &crew,
            bosses,
            main,
            by: caller,
        };
        match act {
            Act::Start => started(&r, input).await,
            Act::Tell => told(&r, input).await,
            Act::Stop => stopped(&r, input).await,
            Act::List => listed(&r).await.map(Value::String),
        }
    }
}

/// A helper started on the ask named, or the one at work on it already.
async fn started(r: &Reached<'_>, input: &Value) -> Result<Value, String> {
    let store = r.bosses.store.as_ref();
    let ask = ask(r, input).await?;
    if !ask.state.is_open() {
        return Err(format!(
            "Not started: “{}” is {} already.",
            ask.title,
            ask.state.as_str()
        ));
    }
    let named = work::work_name(text(input, "name").unwrap_or_default())
        .map_err(|why| format!("Not started: {why}"))?;
    held_elsewhere(r, &ask, "Not started", |h| {
        h.child.as_ref().and_then(|c| c.helps()) == Some(ask.id)
    })
    .await?;
    if ask.held_by.is_none() && !channels::room(store, &r.main).await.map_err(unread)? {
        return Err(format!("Not started: {FULL}"));
    }
    let service = r.crew.service(&r.main.key.agent).ok_or(NOT_RUNNING)?;
    let ask = store
        .name_item(ask.id, r.main.id, &named)
        .await
        .map_err(unkept)?
        .unwrap_or(ask);
    let brief = text(input, "brief").unwrap_or_default();
    let tz = r.crew.desk().timezone();
    let (helper, briefed) = super::start(
        r.bosses,
        service.sessions.as_ref(),
        &r.main,
        &ask,
        brief,
        None,
        tz,
    )
    .await
    .map_err(|e| {
        tracing::warn!(error = %format!("{e:#}"), "a helper couldn't be started");
        "Not started: Desk couldn't start it just now; try again in a moment.".to_string()
    })?;
    Ok(json!({
        "helper": helper.id,
        "ask": work::handle(ask.id),
        "title": name(&ask),
        "running": true,
        "said": match briefed {
            true => STARTED,
            false => AT_WORK,
        },
    }))
}

/// Main's words given to the helper named, and the ask named handed to it.
async fn told(r: &Reached<'_>, input: &Value) -> Result<Value, String> {
    let helper = helper(r, input).await?;
    let said = text(input, "text").ok_or("Say what to tell it, in text.")?;
    let handed = match text(input, "ask") {
        Some(_) => {
            let ask = ask(r, input).await?;
            if !ask.state.is_open() {
                return Err(format!(
                    "Not told: “{}” is {} already.",
                    ask.title,
                    ask.state.as_str()
                ));
            }
            held_elsewhere(r, &ask, "Not told", |h| h.id == helper.id).await?;
            Some(ask)
        }
        None => None,
    };
    match super::tell(r.bosses, &r.by, &helper, said, handed.as_ref())
        .await
        .map_err(unkept)?
    {
        true => Ok(json!({ "told": true })),
        false => Err(ENDED.into()),
    }
}

/// The helper named stopped, its ask main's again.
async fn stopped(r: &Reached<'_>, input: &Value) -> Result<Value, String> {
    let helper = helper(r, input).await?;
    let service = r.crew.service(&r.main.key.agent).ok_or(NOT_RUNNING)?;
    match super::stop(r.bosses, &service, &helper)
        .await
        .map_err(unkept)?
    {
        true => Ok(
            json!({ "stopped": true, "said": "Its request is yours again, open on your work list." }),
        ),
        false => Err(
            "Not stopped: it was started again just now; stop it again if it should stop.".into(),
        ),
    }
}

/// main's open helpers, a line each: what it answers, how it stands, and
/// since when.
async fn listed(r: &Reached<'_>) -> Result<String, String> {
    let store = r.bosses.store.as_ref();
    let open: Vec<Conversation> = store
        .children(r.main.id, false)
        .await
        .map_err(unread)?
        .into_iter()
        .filter(|c| is_helper(c) && !is_ended(c))
        .collect();
    if open.is_empty() {
        return Ok("You have no helpers running.".into());
    }
    let tz = r.crew.desk().timezone();
    let mut lines = Vec::with_capacity(open.len());
    for h in &open {
        let tally = store.tally(h.id).await.map_err(unread)?;
        let stands = match (&h.pause, tally.given > 0) {
            (Some(p), _) => format!("paused ({})", p.why.as_str()),
            (None, true) => "working".into(),
            (None, false) if tally.pending > 0 => "about to work".into(),
            (None, false) => "idle".into(),
        };
        let ask = h.child.as_ref().and_then(|c| c.helps());
        let named = channels::name_of(store, h.id).await.map_err(unread)?;
        lines.push(format!(
            "- {named} [helper {}] · for ask {} · {stands} · since {}",
            h.id,
            ask.map(work::handle).unwrap_or_default(),
            h.created_at.with_timezone(&tz).format("%H:%M")
        ));
    }
    Ok(lines.join("\n"))
}

/// Nothing when main holds `ask` or `ours` does; else why not, `not` done,
/// naming the conversation that acts on it.
async fn held_elsewhere(
    r: &Reached<'_>,
    ask: &WorkItem,
    not: &str,
    ours: impl Fn(&Conversation) -> bool,
) -> Result<(), String> {
    let store = r.bosses.store.as_ref();
    let holder = match ask.held_by {
        Some(id) => store.conversation(id).await.map_err(unread)?,
        None => None,
    };
    let Some(other) = holder.filter(|h| !ours(h)) else {
        return Ok(());
    };
    let held = channels::name_of(store, other.id).await.map_err(unread)?;
    let instead = match is_helper(&other) {
        true => format!("tell it with {NAME} tell"),
        false => "it is yours again once that conversation lets it go".into(),
    };
    Err(format!("{not}: {held} acts on “{}”; {instead}.", ask.title))
}

/// The ask of the person's `input` names, on main's list.
async fn ask(r: &Reached<'_>, input: &Value) -> Result<WorkItem, String> {
    let said = text(input, "ask").ok_or("Say which of their messages: ask, by its handle.")?;
    let items = r
        .bosses
        .store
        .items(r.main.id, true)
        .await
        .map_err(unread)?;
    let id = work::resolved(&items, said)?;
    items
        .into_iter()
        .find(|i| i.id == id)
        .filter(asks::is_ask)
        .ok_or_else(|| {
            format!("{said} is no message of the person's: ask names the handle given with their words.")
        })
}

/// The open helper of main's `input` names.
async fn helper(r: &Reached<'_>, input: &Value) -> Result<Conversation, String> {
    const SAY: &str = "Say which helper: its id, from crew.helper list.";
    let id: Uuid = text(input, "helper")
        .ok_or(SAY)?
        .parse()
        .map_err(|_| SAY.to_string())?;
    let helper = r
        .bosses
        .store
        .conversation(id)
        .await
        .map_err(unread)?
        .filter(|c| is_helper(c) && c.root() == r.main.id)
        .ok_or(SAY)?;
    match is_ended(&helper) {
        true => Err(ENDED.into()),
        false => Ok(helper),
    }
}

fn text<'a>(input: &'a Value, key: &str) -> Option<&'a str> {
    input[key].as_str().map(str::trim).filter(|s| !s.is_empty())
}

fn unread(e: eyre::Report) -> String {
    tracing::warn!(error = %format!("{e:#}"), "a boss's helpers couldn't be read");
    "Your helpers couldn't be read just now.".into()
}

fn unkept(e: eyre::Report) -> String {
    tracing::warn!(error = %format!("{e:#}"), "a boss's helper couldn't be changed");
    "Not done: Desk couldn't keep it just now; try again in a moment.".into()
}

#[async_trait]
impl Tool for HelperTool {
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
                "action": { "type": "string", "enum": ["start", "tell", "stop", "list"] },
                "ask": { "type": "string", "description": "start: the person's message it answers, by the handle given with their words; tell: another of theirs to hand it too" },
                "name": { "type": "string", "description": "start, needed: a short name for this piece of work in plain words, at most 60 characters; their message keeps their own words" },
                "brief": { "type": "string", "description": "start: what to do, in your words" },
                "helper": { "type": "string", "description": "tell, stop: the helper, by its id" },
                "text": { "type": "string", "description": "tell: what to tell it" }
            },
            "required": ["action"]
        })
    }

    async fn execute(&self, input: Value) -> Result<ToolResult> {
        let started = Instant::now();
        let ran = self.run(&input).await;
        let ms = started.elapsed().as_millis() as u64;
        Ok(match ran {
            Ok(said) => ToolResult::success(said, ms),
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
            Some("list") => Reach::Reads,
            _ => Reach::Stays,
        })
    }
}
