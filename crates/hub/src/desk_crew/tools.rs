//! `crew.*`: the overseer's tools, registered for each overseeing agent
//! alone, bound to the scope it oversees. It reads its scope at every
//! level, and nothing outside it: every read is filtered by what its scope
//! sees, and an action on an id outside it is refused before the gate.
//! What it may do inside is gated by its level and `[oversight.act]` (see
//! [`super::actions`]): at `suggest`, and for anything not allowed, an
//! action becomes a suggestion the person accepts or dismisses in Desk.

use std::collections::HashMap;
use std::sync::{Arc, Weak};
use std::time::Instant;

use async_trait::async_trait;
use eyre::Result;
use serde_json::{json, Value};
use workforce_agent::tools::{Tool, ToolResult};
use workforce_common::oversight::{Level, Oversight, Scope};
use workforce_desk::charge::Wheel;
use workforce_desk::crew::{self, Item, ItemState, Turn};
use workforce_desk::scope::Seen;

use crate::boss::deliver::CARD_SHOWN;
use crate::serve::AgentService;

use super::actions::{Action, Gate, Target};
use super::watcher::reported;
use super::{apart, CrewHub};

/// The live picture of a boss's sessions.
pub const OVERVIEW: &str = "crew.overview";

/// Every `crew.*` tool: the ones it has at every level first (its reads,
/// and what it asks of the person, which is never gated).
pub const READ: [&str; 34] = [
    OVERVIEW,
    LOGINS,
    "crew.activity",
    "crew.account",
    super::inside::NAME,
    super::decisions::NAME,
    "crew.history",
    super::digests::NAME,
    super::spend::NAME,
    super::board::NAME,
    super::find::NAME,
    super::search::NAME,
    super::notifications::NAME,
    super::tickets::READ,
    super::items::ASK,
    super::items::CLOSE,
    super::items::OPEN,
    super::items::PROMISE,
    super::items::ORDER,
    super::preferences::PREFER,
    super::preferences::PREFERENCES,
    super::directives::NAME,
    super::cadence_tool::NAME,
    super::asks_in_tool::NAME,
    super::mutes::NAME,
    super::github::PR,
    super::github::BRANCH,
    super::github::CI,
    super::assignments::LIST,
    super::machines::MACHINES,
    super::machines::FOLDERS,
    super::watches::WATCH,
    super::watches::WATCHES,
    super::rich::NAME,
];
/// The tools of [`READ`] that can change something (what the boss owes,
/// what it was told, how it is run): every other one only looks.
const KEEPS: [&str; 12] = [
    super::items::ASK,
    super::items::CLOSE,
    super::items::PROMISE,
    super::items::ORDER,
    super::preferences::PREFER,
    super::preferences::PREFERENCES,
    super::directives::NAME,
    super::cadence_tool::NAME,
    super::asks_in_tool::NAME,
    super::mutes::NAME,
    super::watches::WATCH,
    super::watches::WATCHES,
];
/// What `memory` does that only looks.
const RECALLS: [&str; 5] = ["recall", "count", "overview", "timeline", "fetch_source"];

/// Whether the call of `keeps`, one of [`KEEPS`], with `input` only read.
fn only_reads(keeps: &str, input: &Value) -> bool {
    match keeps {
        super::preferences::PREFERENCES | super::directives::NAME => matches!(
            input["action"].as_str().map(str::trim).unwrap_or_default(),
            "" | "list"
        ),
        super::cadence_tool::NAME => super::cadence_tool::looks_only(input),
        super::asks_in_tool::NAME => super::asks_in_tool::only_reads(input),
        super::mutes::NAME => super::mutes::only_reads(input),
        super::watches::WATCHES => input["end"].is_null(),
        _ => false,
    }
}

/// Whether a call of `tool` with `input` only looked: a turn whose calls
/// all did is one that did nothing. A tool not known to only look (a
/// command run, a file written, a request that changes something) did
/// something. Names match dotted or underscored, as the model calls them.
pub(super) fn only_looks(tool: &str, input: &Value) -> bool {
    let called = tool.replace('.', "_");
    let named = |known: &str| known.replace('.', "_") == called;
    if READ.iter().any(|t| named(t)) {
        return KEEPS
            .iter()
            .find(|k| named(k))
            .is_none_or(|k| only_reads(k, input));
    }
    // A node's tool, called by its underscored name: `node_<id>_<tool>`.
    let node = || {
        tool.strip_prefix("node_")
            .and_then(|rest| rest.split_once('_'))
            .map(|(id, rest)| format!("node.{id}.{rest}"))
    };
    crate::serve::CURATION_TOOL_PATTERNS
        .iter()
        .chain(crate::serve::CURATION_DATABASE_READ_TOOLS)
        .chain(&workforce_skills::adapters::read_only_adapter_tools())
        .any(|t| named(t))
        || (named("memory")
            && RECALLS.contains(&input["action"].as_str().map(str::trim).unwrap_or_default()))
        || (named("http.request") && !workforce_agent::tools::http::is_mutating_request(input))
        || crate::local_agent_registry::is_read_only_tool(tool)
        || node().is_some_and(|n| crate::local_agent_registry::is_read_only_tool(&n))
}
pub const ACT: [&str; 33] = [
    "crew.nudge",
    "crew.ask_session",
    "crew.escalate",
    "crew.approve",
    "crew.deny",
    "crew.stop",
    super::closing::TOOL,
    "crew.interrupt",
    "crew.resume",
    "crew.restart",
    "crew.start_session",
    "crew.assign",
    "crew.assign_ticket",
    "crew.move_ticket",
    super::tickets::EDIT,
    super::tickets::COMMENT,
    super::tickets::LINK,
    super::tickets::CREATE,
    super::tickets::DELETE,
    "crew.take_on",
    "crew.release",
    super::plan::NAME,
    super::plan::UPDATE,
    super::plan::BOARD_CREATE,
    super::handover::NAME,
    "crew.handoff",
    "crew.set_mode",
    SWITCH_LOGIN,
    super::own_settings::NAME,
    super::assignments::CLOSE,
    super::machines::MAKE_FOLDER,
    super::machines::RUN,
    super::review::RECORD,
];

/// The person's logins (engine accounts), each with what runs on it.
pub const LOGINS: &str = "crew.logins";
/// Move a session to another of the person's logins.
pub const SWITCH_LOGIN: &str = "crew.switch_login";

pub struct CrewTool {
    name: &'static str,
    crew: Weak<CrewHub>,
    /// The overseer it is registered for.
    agent: String,
    /// The scope that overseer oversees: all it reads and acts on.
    scope: Scope,
}

impl CrewTool {
    /// Whether its overseer runs as one conversation now.
    fn converses(&self) -> bool {
        self.crew
            .upgrade()
            .and_then(|c| c.overseer_named(&self.agent))
            .is_some_and(|(_, o)| o.runtime == workforce_common::oversight::Runtime::Conversation)
    }

    /// The tools the overseer `agent` of `scope` has at its level: the
    /// reading ones, and the acting ones unless it only watches.
    pub fn for_level(
        crew: &Arc<CrewHub>,
        agent: &str,
        scope: &Scope,
        watch_only: bool,
    ) -> Vec<Self> {
        // Asking the person to change its own settings is a card at every
        // level: one that only watches may still be asked to do more.
        READ.iter()
            .chain(
                ACT.iter()
                    .filter(move |n| !watch_only || **n == super::own_settings::NAME),
            )
            .map(|name| Self {
                name,
                crew: Arc::downgrade(crew),
                agent: agent.to_string(),
                scope: scope.clone(),
            })
            .collect()
    }

    /// The crew tool `name` of the overseer `agent` of `scope`.
    pub(crate) fn named(
        crew: &Arc<CrewHub>,
        name: &'static str,
        agent: &str,
        scope: &Scope,
    ) -> Self {
        Self {
            name,
            crew: Arc::downgrade(crew),
            agent: agent.to_string(),
            scope: scope.clone(),
        }
    }

    /// The scope it is bound to.
    #[cfg(test)]
    pub fn scope(&self) -> &Scope {
        &self.scope
    }
}

/// The overseer a tool runs for, and what its scope sees now.
pub(crate) struct Bound {
    pub service: Arc<AgentService>,
    pub oversight: Oversight,
    pub seen: Seen,
    /// The boss's turn the tool is called in.
    pub turn: Turn,
}

impl Bound {
    /// The same, called in the boss's turn `turn`.
    pub(crate) fn in_turn(self, turn: Turn) -> Self {
        Self { turn, ..self }
    }
}

fn reason_schema() -> Value {
    json!({ "type": "string", "description": "Why, in a sentence the person reads in Activity (e.g. \"Quiet for 40 min while working.\")" })
}

fn session_schema() -> Value {
    json!({ "type": "string", "description": "A session id from crew.overview" })
}

/// The line message `raw` (its full id), whole, when its session is one
/// the boss may see (`seen`).
pub(super) async fn line_message_read(
    crew: &CrewHub,
    raw: &str,
    seen: impl Fn(uuid::Uuid) -> Result<(), String>,
) -> Result<Value, String> {
    let not_found = || "No message on a session's line has that id: give its full id.".to_string();
    let id: uuid::Uuid = raw.trim().parse().map_err(|_| not_found())?;
    let m = crew
        .desk
        .store()
        .line_message(id)
        .await
        .map_err(|e| {
            tracing::warn!(error = %e, "a line message couldn't be read");
            "Desk couldn't read that message just now.".to_string()
        })?
        .ok_or_else(not_found)?;
    let session = m.from_session().or(m.to_session()).ok_or_else(not_found)?;
    seen(session).map_err(|_| not_found())?;
    let said = json!({
        "id": m.id,
        "at": m.at,
        "from": m.from.name,
        "to": m.to.name,
        "kind": m.kind.as_str(),
        "in_reply_to": m.in_reply_to,
        "delivery": m.delivery.as_str(),
        "text": m.full_text(),
    });
    Ok(json!({ "message": reported(&said.to_string(), "a message on the session's line") }))
}

/// A session id from crew.overview, read.
fn session_id(s: &str) -> Result<uuid::Uuid, String> {
    s.parse()
        .map_err(|_| "That isn’t a session id from crew.overview.".to_string())
}

fn ticket_schema() -> Value {
    json!({ "type": "string", "description": "A ticket's key from crew.board, like ACM-12" })
}

fn state_word(s: ItemState) -> &'static str {
    match s {
        ItemState::NeedsYou => "needs you",
        ItemState::Working => "working",
        ItemState::Quiet => "quiet",
        ItemState::Idle => "idle",
        ItemState::Done => "done today",
        ItemState::Failed => "failed",
        ItemState::Stopped => "stopped",
    }
}

pub(super) fn cell(s: &str) -> String {
    s.replace('|', "/").replace('\n', " ")
}

/// Who has the wheel of each session the overseer runs, by session id.
/// Who drives each session the overseer runs; none for one the person
/// took back from its boss.
type Charged = HashMap<String, Option<Wheel>>;

/// Whether the overseer runs it, and who drives it now.
fn charge_cell(i: &Item, charged: &Charged) -> &'static str {
    match charged.get(&i.id) {
        None => "",
        Some(None) => "no · the person took it back: leave it alone",
        Some(Some(Wheel::Boss)) => "yes",
        Some(Some(Wheel::Person)) => "yes · the person is driving",
        Some(Some(Wheel::PersonPinned)) => "yes · the person is driving until they hand it back",
    }
}

/// One row of the overview's table.
fn row(i: &Item, charged: &Charged) -> String {
    let kind = match (i.kind, i.engine, i.origin) {
        (crew::ItemKind::Agent, ..) => "agent".to_string(),
        (_, Some(engine), Some(origin)) => format!(
            "{} session{}",
            engine.as_str(),
            if origin == workforce_desk::model::Origin::External {
                " (other terminal)"
            } else {
                ""
            }
        ),
        _ => "session".to_string(),
    };
    let mut detail = i.detail.clone().unwrap_or_default();
    if let Some(a) = &i.approval {
        detail = format!("asks: {} (approval {})", a.summary, a.id);
    }
    if let Some(q) = &i.question {
        detail = format!("asks you: {}", q.text);
    }
    // The person's name for it first; the hub's and its folder after.
    let also: Vec<String> = i
        .hub_name
        .iter()
        .cloned()
        .chain(i.cwd.as_deref().map(|c| format!("in {c}")))
        .collect();
    let who = if also.is_empty() {
        i.name.clone()
    } else {
        format!("{} ({})", i.name, also.join(", "))
    };
    format!(
        "| {} | {} | {} | {} | {} | {} | {} | {} | {} |\n",
        cell(&who),
        kind,
        i.id,
        cell(i.login.as_deref().unwrap_or("")),
        state_word(i.state),
        cell(i.task.as_deref().unwrap_or("")),
        cell(&detail),
        i.since.map(|t| t.to_rfc3339()).unwrap_or_default(),
        charge_cell(i, charged),
    )
}

/// The overview as tables the overseer reads and can act from: one per
/// sidebar group, in the person's order, then whatever is in none.
fn table(items: &[Item], groups: &[String], charged: &Charged) -> String {
    const HEAD: &str = "| Who | Kind | Id | Login | State | Doing | Detail | Since | You run it |\n|---|---|---|---|---|---|---|---|---|\n";
    let mut out = String::new();
    let mut section = |title: Option<&str>, rows: Vec<&Item>| {
        if rows.is_empty() {
            return;
        }
        match title {
            Some(t) => out.push_str(&format!("Group “{}”:\n", cell(t))),
            None if !out.is_empty() => out.push_str("In no group:\n"),
            None => {}
        }
        out.push_str(HEAD);
        rows.into_iter()
            .for_each(|i| out.push_str(&row(i, charged)));
        out.push('\n');
    };
    for g in groups {
        section(
            Some(g),
            items
                .iter()
                .filter(|i| i.group.as_deref() == Some(g.as_str()))
                .collect(),
        );
    }
    section(
        None,
        items
            .iter()
            .filter(|i| i.group.as_ref().is_none_or(|g| !groups.contains(g)))
            .collect(),
    );
    if out.is_empty() {
        out.push_str(HEAD);
    }
    out
}

impl CrewTool {
    async fn read(&self, crew: &Arc<CrewHub>, b: &Bound, input: &Value) -> Result<Value, String> {
        let internal = |e: eyre::Report| {
            tracing::warn!(error = %e, "a crew tool failed");
            "The crew could not be read just now.".to_string()
        };
        let seen = &b.seen;
        match self.name {
            "crew.overview" => {
                let o = crew
                    .desk
                    .overview_for(crew.as_ref(), None, Some(seen))
                    .await
                    .map_err(internal)?;
                let (boss, parallel) = (
                    b.service.agent_id.as_str().to_string(),
                    b.oversight.work.parallel,
                );
                let mut charged: Charged = crew
                    .desk
                    .charges()
                    .into_iter()
                    .filter(|c| c.boss == boss)
                    .map(|c| (c.session.to_string(), Some(c.wheel)))
                    .collect();
                // Taken back: seen, and left alone.
                for i in o.items.iter().filter(|i| i.kind == crew::ItemKind::Session) {
                    if i.id.parse().is_ok_and(|s| crew.taken_back(s)) {
                        charged.insert(i.id.clone(), None);
                    }
                }
                let local = json!({
                    "counts": o.counts,
                    "table": reported(&table(&o.items, &o.groups, &charged), "the crew's sessions and agents"),
                    "slots": { "busy": crew.desk.charges_busy(&boss), "parallel": parallel },
                    "plans": crew.plans_seen(seen).await.0,
                    "muted_by_the_person": crew.mutes_said(b, chrono::Utc::now()),
                });
                Ok(self.with_machines(crew, b, &boss, local).await)
            }
            "crew.activity" => {
                let limit = input["limit"].as_i64().unwrap_or(30).clamp(1, 100);
                let subject = input["subject_id"].as_str().filter(|s| !s.is_empty());
                if let Some(id) = subject {
                    crew.subject_seen(id, seen)?;
                }
                let since = match subject {
                    Some(_) => chrono::Utc::now() - chrono::Duration::days(7),
                    None => chrono::Utc::now() - chrono::Duration::days(30),
                };
                let ids: Vec<String> = subject.map(str::to_string).into_iter().collect();
                let page = crew
                    .desk
                    .store()
                    .events_since(since, &ids, limit, Some(seen))
                    .await
                    .map(|mut e| {
                        e.reverse();
                        e
                    })
                    .map_err(internal)?;
                let lines: Vec<String> = page
                    .iter()
                    .map(|e| {
                        let who = &e.actor.name;
                        let about = e
                            .subject
                            .as_ref()
                            .filter(|s| s.id != e.actor.id)
                            .map(|s| format!(" (about {} {})", s.name, s.id))
                            .unwrap_or_default();
                        format!(
                            "{} {} {} {}{}{}",
                            e.at.to_rfc3339(),
                            e.kind.as_str(),
                            who,
                            e.text,
                            about,
                            e.reason
                                .as_deref()
                                .map(|r| format!(" — {r}"))
                                .unwrap_or_default()
                        )
                    })
                    .collect();
                Ok(json!({ "events": reported(&lines.join("\n"), "the crew's activity") }))
            }
            "crew.history" => {
                let limit = input["limit"]
                    .as_u64()
                    .map_or(HISTORY_LIMIT, |l| l.clamp(1, 100) as usize);
                if let Some(message) = input["message_id"].as_str() {
                    return line_message_read(crew, message, |s| crew.session_seen(s, seen)).await;
                }
                if let Some(session) = input["session_id"].as_str() {
                    let id = session_id(session)?;
                    crew.session_seen(id, seen)?;
                    return self.session_said(crew, id, input, limit).await;
                }
                let agent = input["agent_id"]
                    .as_str()
                    .ok_or("Say which agent or session.")?;
                // Its own DM is its own to read, whatever group it is in.
                let service = match agent == b.service.agent_id.as_str() {
                    true => Arc::clone(&b.service),
                    false => crew.agent_seen(agent, seen)?,
                };
                let Some(owner) = crew.person(Some(&service)) else {
                    return Ok(json!({ "messages": [] }));
                };
                let speaker = workforce_desk::Speaker::agent(agent, &super::name_of(&service));
                let dm = input["dm_id"].as_str();
                let read = |channel: &str| {
                    crate::desk_conversations::page(
                        service.sessions.as_ref(),
                        &speaker,
                        &owner,
                        channel,
                        dm.map_or(
                            workforce_desk::Cursor::Newest,
                            workforce_desk::Cursor::Around,
                        ),
                        dm.map_or(limit, |_| DM_AROUND),
                    )
                };
                let holds =
                    |p: &workforce_desk::Page| p.messages.iter().any(|m| Some(m.id.as_str()) == dm);
                // An answer a helper gave in a thread is the thread's, and
                // kept in the DM: looked for there when not in the thread.
                let threaded = match input["thread_of"].as_str().filter(|_| dm.is_some()) {
                    Some(parent) => match read(&workforce_core::desk::dm_thread_channel(parent)) {
                        Ok(page) => Some(page).filter(holds),
                        Err(workforce_desk::ConversationError::Invalid(_)) => None,
                        Err(e) => return Err(e.to_string()),
                    },
                    None => None,
                };
                let mut page = match threaded {
                    Some(page) => page,
                    None => read(workforce_common::channels::DESK_CHANNEL).map_err(|e| {
                        match (dm, e) {
                            (Some(_), workforce_desk::ConversationError::Invalid(_)) => {
                                NO_DM.to_string()
                            }
                            (_, e) => e.to_string(),
                        }
                    })?,
                };
                crate::desk_conversations::with_authors(&crew.desk, &mut page).await;
                let said = |m: &workforce_desk::conversations::Said, text: String| json!({ "from": m.from, "author": m.author, "text": text, "at": m.at });
                let messages = match dm {
                    Some(dm) => {
                        let m = page.messages.iter().find(|m| m.id == dm).ok_or(NO_DM)?;
                        json!([said(m, m.text.clone())])
                    }
                    None => json!(page
                        .messages
                        .iter()
                        .map(|m| said(m, dm_text(agent, &m.id, &m.text)))
                        .collect::<Vec<_>>()),
                };
                Ok(json!({
                    "messages": reported(&messages.to_string(), &format!("{agent}'s Desk DM")),
                }))
            }
            "crew.account" => {
                let id = session_id(
                    input["session_id"]
                        .as_str()
                        .ok_or("Say which session: a session_id from crew.overview.")?,
                )?;
                crew.session_seen(id, seen)?;
                self.account(crew, b, id, input["question"].as_str()).await
            }
            super::inside::NAME => crew.inside_tool(b, input).await,
            super::rich::NAME => Ok(super::rich::guide(&b.service)),
            LOGINS => Ok(crew.logins_seen(seen)),
            super::spend::NAME => crew.spend(input, seen).await,
            super::assignments::LIST => {
                crew.assignments_tool(b.service.agent_id.as_str(), input)
                    .await
            }
            // Its own log only: nothing of another boss's is read.
            super::decisions::NAME => {
                Box::pin(crew.decisions_tool(b.service.agent_id.as_str(), input)).await
            }
            super::board::NAME => Box::pin(crew.board_tool(b, input)).await,
            super::find::NAME => crew.find_tickets_tool(b, input).await,
            super::search::NAME => Box::pin(crew.search_tool(b, input)).await,
            super::notifications::NAME => crew.notifications_tool(b, input).await,
            super::digests::NAME => crew.digest_tool(b, input).await,
            super::machines::MACHINES | super::machines::FOLDERS => {
                crew.machine_tool(self.name, b, input).await
            }
            super::tickets::READ => apart(|| crew.ticket_tool(b, input)).await,
            super::items::ASK
            | super::items::CLOSE
            | super::items::OPEN
            | super::items::PROMISE
            | super::items::ORDER => Box::pin(crew.items_tool(self.name, b, input)).await,
            super::preferences::PREFER | super::preferences::PREFERENCES => {
                Box::pin(crew.preferences_tool(self.name, b, input)).await
            }
            super::directives::NAME => Box::pin(crew.directives_tool(b, input)).await,
            super::cadence_tool::NAME => crew.cadence_tool(b, input).await,
            super::asks_in_tool::NAME => crew.asks_in_tool(b, input).await,
            super::mutes::NAME => crew.mute_tool(b, input).await,
            // The person's GitHub, as them: no scope of Desk's to keep to.
            super::github::PR => crew.pr_tool(&b.service, input).await,
            super::github::BRANCH | super::github::CI => super::github::read(
                b.service.vault.clone(),
                b.service.global_vault.clone(),
                &b.service.config,
                &b.service.tools,
                self.name,
                input,
            )
            .await
            .map_err(|e| e.to_string()),
            super::watches::WATCH | super::watches::WATCHES => {
                crew.watch_tool(self.name, b, input).await
            }
            _ => Err("not a reading tool".into()),
        }
    }

    /// Session `id`'s last prompt and reply, its pending request, how its
    /// last turn failed, and its transcript's newest exchanges, newest
    /// first, at most `limit`; its screen only where Desk can't read its
    /// transcript or it has no exchange yet, with why: what crew.history
    /// gives of it, and crew.account when it keeps no account.
    async fn session_said(
        &self,
        crew: &Arc<CrewHub>,
        id: uuid::Uuid,
        input: &Value,
        limit: usize,
    ) -> Result<Value, String> {
        let v = crew.desk.view(id).map_err(|_| crew.not_ours(&self.scope))?;
        let (from, turn) = reply_asked(input);
        let mut said = json!({
            "name": v.label(), "hub_name": v.name, "group": v.group.as_ref().map(|g| g.name.clone()),
            "goal": v.goal, "cwd": v.cwd,
            "last_prompt": v.last_prompt, "last_reply": crew.desk.reply_read(&v, from, turn.as_deref()),
            "pending": v.pending.as_ref().map(super::decide::pending_for_boss),
            "failed": v.failed,
        });
        let page = crew
            .desk
            .transcript_page(id, workforce_desk::TranscriptAsk::default())
            .await
            .and_then(|t| match t.exchanges.is_empty() {
                true => Err(NO_EXCHANGES.to_string()),
                false => Ok(t.exchanges),
            });
        match page {
            Ok(exchanges) => {
                said["transcript_newest_first"] =
                    json!(exchanges.into_iter().take(limit).collect::<Vec<_>>());
            }
            Err(why) => {
                said["transcript_unread"] = json!(why);
                said["terminal"] = json!(crew.desk.terminal_text(id, 3000).ok());
            }
        }
        Ok(json!({
            "state": v.state,
            "session": reported(&said.to_string(), "the session"),
        }))
    }

    /// Session `id`'s running account, brought up to date first when it is
    /// stale; with `question`, the answer its recent conversation gives.
    /// With no account (none yet, or none can be read): what crew.history
    /// says of it. While it runs, what Desk sees inside it as well.
    async fn account(
        &self,
        crew: &Arc<CrewHub>,
        b: &Bound,
        id: uuid::Uuid,
        question: Option<&str>,
    ) -> Result<Value, String> {
        let v = crew.desk.view(id).map_err(|_| crew.not_ours(&self.scope))?;
        let read = crew.desk.account_read(id).await.unwrap_or_else(|e| {
            tracing::warn!(session = %id, error = %e, "a session's account couldn't be read; its history is given");
            workforce_desk::AccountRead {
                account: None,
                refreshed: false,
                stale: false,
            }
        });
        let mut out = match read.account {
            Some(a) => {
                let as_of = a
                    .written_at
                    .with_timezone(&crew.desk.timezone())
                    .format("%H:%M")
                    .to_string();
                let mut out = json!({
                    "state": v.state,
                    "account": reported(&a.render(), "the session's account"),
                    "as_of": as_of,
                    "age_minutes": a.age(chrono::Utc::now()).num_minutes(),
                });
                if read.stale {
                    out["note"] = json!(format!(
                        "It couldn't be brought up to date just now: this is as of {as_of}, so say so."
                    ));
                }
                out
            }
            None => {
                let mut out = self
                    .session_said(crew, id, &Value::Null, HISTORY_LIMIT)
                    .await?;
                out["note"] = json!(
                    "Desk keeps no account of it yet: this is its last prompt and reply, and the newest of its transcript."
                );
                out
            }
        };
        if v.live {
            let g = crew.glance_of(&b.service, &v, &b.oversight).await;
            out["inside"] = json!(crew.glance_said(&g));
        }
        if let Some(q) = question.map(str::trim).filter(|q| !q.is_empty()) {
            use workforce_desk::AccountAnswer;
            out["answer"] = match crew.desk.account_question(id, q).await {
                Ok(AccountAnswer::Answered(answer)) => json!(reported(
                    &answer,
                    "an answer from the session's own conversation"
                )),
                Ok(AccountAnswer::NotInRecord) => json!(NOT_IN_RECORD),
                Ok(AccountAnswer::Unavailable) => json!(
                    "That couldn't be looked up just now (Desk's notes are thin today, or its model is busy): answer from the account, and say so."
                ),
                Err(e) => {
                    tracing::warn!(session = %id, error = %e, "a question about a session couldn't be answered");
                    json!("That couldn't be looked up just now: answer from the account, and say so.")
                }
            };
        }
        Ok(out)
    }

    async fn act(&self, crew: &Arc<CrewHub>, b: &Bound, input: &Value) -> Result<Value, String> {
        let agent = b.service.agent_id.as_str();
        let Prepared {
            mut action,
            input: mut kept,
            reason,
            applied,
        } = crew
            .prepare(self.name, b, input, false, |a| {
                crew.acted_on(agent, CrewHub::session_of(a))
            })
            .await?;
        let oversight = &b.oversight;
        // Working in real sessions, a start goes to the session it
        // already runs for it when one fits, as the start would have run:
        // told the goal, not a new one.
        let reused = crew
            .reuse_instead(&mut action, oversight, b.service.agent_id.as_str())
            .await;
        let reason = match &reused {
            Some((_, name)) => format!(
                "{reason} (gave it to {name}, already there, rather than starting a new session)"
            ),
            None => reason.to_string(),
        };
        let reason = match &applied {
            Some(a) => format!("{}; {}", reason.trim_end().trim_end_matches('.'), a.cite),
            None => reason,
        };
        crew.review_head(b, &mut action, &mut kept).await?;
        let input = &kept;
        let mut by = crew.by_bound(b, &reason);
        by.preference = applied.as_ref().map(|a| a.id);
        let action = crew.as_sent(&action).await?;
        let level = crew.level_now(b.service.agent_id.as_str(), oversight).0;
        let hold = crew
            .hold_asks(&action, input, b.service.agent_id.as_str(), level)
            .await?;
        crew.know_question(&action).await;
        match crew.gate(&action, oversight) {
            Gate::No(why) => Err(why.into_owned()),
            Gate::Refuse => match &action {
                Action::SetMode { mode, .. } if !mode.asks() && b.oversight.level != Level::Watch => {
                    Err(format!(
                        "Only an unbound overseer puts a session in {} mode, so Desk won't do it or suggest it; tell the person what you'd want instead.",
                        mode.title()
                    ))
                }
                _ => Err("You only watch the crew: tell the person what you would do instead.".into()),
            },
            Gate::Run => {
                let by = crew.by_at_level(by, oversight);
                let actor = by.party.clone();
                let order = super::assignments::Order::of(input);
                let Some((start, name)) = reused else {
                    let done = Box::pin(crew.perform_with(&action, by, &order)).await?;
                    if let Some(h) = hold {
                        crew.hold_changed(h).await;
                    }
                    let mut out = json!({ "done": done });
                    // Work sent with no goal saved for it is said at once.
                    if let Action::Nudge { to: Target::Session(s), .. } = &action {
                        if let Some((_, line)) = Box::pin(crew.unsaved_lines(&b.service))
                            .await
                            .into_iter()
                            .find(|(u, _)| u == s)
                        {
                            out["note"] = json!(line);
                        }
                    }
                    return Ok(out);
                };
                let Action::Nudge { to: Target::Session(s), .. } = &action else {
                    return Err("That isn't a session to give work to.".into());
                };
                let s = *s;
                let (done, gave) = Box::pin(crew.give_or_start(&action, &start, s, by, &order)).await?;
                if !gave {
                    return Ok(json!({ "done": done }));
                }
                // Activity, and the Floor's rail, say which session got the
                // work instead of a new one, and why.
                if let Ok(v) = crew.desk.view(s) {
                    let mut e = crew::Event::new(
                        crew::Kind::Nudged,
                        actor,
                        Some(crew::Party::session(&v)),
                        format!("gave {name} the work rather than starting a new session"),
                    );
                    e.reason = Some(reason.clone());
                    crew.desk.note(e);
                }
                Ok(json!({
                    "done": done,
                    "reused": name,
                    "note": format!("{name} was already there for this, idle in the same folder, so it got the work instead of a new session. Pass new: true only when the person asks for a new one."),
                }))
            }
            Gate::Suggest(why) => {
                if action.starts_session() {
                    crew.start_suggestable(&by, oversight).await?;
                }
                let (s, card) = crew.suggest_told(self.name, input, &action, &by).await?;
                // An answer it may not send is a draft the person sends.
                crew.answer_drafted(&action, &by, &why).await;
                // Its decision says which setting left it to the person.
                crew.record_drafted(&action, &by, &s.text, &why, oversight.level)
                    .await;
                let mut out = json!({ "suggested": s.text, "suggestion_id": s.id });
                match card {
                    None => out["note"] = json!(format!("Not done: {why}. The person sees it as a suggestion beside your message and can do it or dismiss it; mention it briefly, as the reason says.")),
                    Some((shown, on_card)) => {
                        out["note"] = json!(format!("Not done: {why}. {shown}"));
                        out[CARD_SHOWN] = json!(on_card);
                    }
                }
                Ok(out)
            }
        }
    }
}

/// A boss's call read into its action ([`CrewHub::prepare`]): the input
/// as it is kept with a suggestion, and why, as the boss said it.
pub(crate) struct Prepared {
    pub action: Action,
    pub input: Value,
    pub reason: String,
    pub applied: Option<super::preferences::Applied>,
}

impl CrewHub {
    /// A boss's call of `tool` with `input`, read into the action it asks
    /// for, before anything weighs whether it may: in its scope, its login
    /// and ticket resolved, the preference it cites checked. `parsed` sees
    /// the action as soon as it is read. A close the person asked for in
    /// the main overseer's turn of their own words (`persons_close`)
    /// reaches a session in any group, as their own End does.
    pub(crate) async fn prepare(
        &self,
        tool: &str,
        b: &Bound,
        input: &Value,
        persons_close: bool,
        parsed: impl FnOnce(&Action),
    ) -> Result<Prepared, String> {
        let crew = self;
        let reason = input["reason"]
            .as_str()
            .map(str::trim)
            .filter(|r| !r.is_empty())
            .ok_or("Give the reason: the person reads it in Activity.")?;
        // Only the id Desk writes below is ever trusted: one the model
        // brings is dropped, so the key it names is the ticket acted on.
        let mut kept = input.clone();
        if let Some(o) = kept.as_object_mut() {
            o.remove("ticket_id");
            o.remove("board_id");
            o.remove("needs_id");
            o.remove("need_ids");
            o.remove("brief_was");
            if let Some(r) = o.get_mut("review_of").and_then(Value::as_object_mut) {
                r.remove("head_sha");
                r.remove("for_session");
            }
            // What it applies is checked below and cited, never read as
            // part of the action or kept with a suggestion.
            for f in super::preferences::ACT_FIELDS {
                o.remove(f);
            }
            // Whose settings are its own, never another's it names.
            if [
                super::own_settings::NAME,
                super::preferences::PREFER,
                super::preferences::PREFERENCES,
                super::directives::NAME,
                super::cadence_tool::NAME,
            ]
            .contains(&tool)
            {
                o.insert("agent_id".into(), json!(b.service.agent_id.as_str()));
            }
        }
        // A login is named as the person calls it, or by its id: read here
        // into its id, case aside, never guessed between two.
        if let Some(o) = kept.as_object_mut() {
            let field = match tool {
                SWITCH_LOGIN => Some("login"),
                "crew.handoff" => Some("account"),
                _ => None,
            };
            if let Some(field) = field {
                let said = o
                    .get(field)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && *s != "own")
                    .map(str::to_string);
                if let Some(said) = said {
                    // Of the session's own provider, or the one it continues
                    // in: another's login is never a match.
                    // A session outside its scope is refused as any is,
                    // before a login is looked up for it.
                    let session = match tool {
                        SWITCH_LOGIN => o
                            .get("session_id")
                            .and_then(Value::as_str)
                            .and_then(|s| s.trim().parse::<uuid::Uuid>().ok()),
                        _ => None,
                    };
                    match session {
                        Some(s) => crew.session_seen(s, &b.seen)?,
                        // No session it names: said as such below, never
                        // a login looked up across providers.
                        None if tool == SWITCH_LOGIN => {
                            return Err("Say which session: its id from crew.overview.".into())
                        }
                        None => {}
                    }
                    let engine = match tool {
                        SWITCH_LOGIN => session
                            .and_then(|s| crew.desk.view(s).ok())
                            .map(|v| v.engine),
                        _ => o
                            .get("engine")
                            .cloned()
                            .and_then(|e| serde_json::from_value(e).ok()),
                    };
                    let id = crew.desk.login_named(engine, &said).map_err(|e| match e {
                        workforce_desk::DeskError::Invalid(why)
                        | workforce_desk::DeskError::Conflict(why) => why,
                        e => e.to_string(),
                    })?;
                    o.insert(field.into(), json!(id.to_string()));
                }
            }
        }
        let mut action = Action::parse(tool, &kept)?;
        parsed(&action);
        // Nothing outside its scope is looked into, before anything is said
        // of it or the gate weighs it.
        match (&action, persons_close) {
            (
                Action::Close {
                    session,
                    asked: true,
                },
                true,
            ) => crew
                .desk
                .view(*session)
                .map(drop)
                .map_err(|_| crew.not_ours(&b.oversight.scope))?,
            _ => crew.in_scope(&action, &b.seen).await?,
        }
        // Handing work to another engine is suggested only where the
        // person switched it on; at Act fully it runs, as every crew action
        // does whatever the switches say.
        if matches!(action, Action::Handoff { .. })
            && !b.oversight.act.hand_off
            && !crew.unbound(&b.oversight)
        {
            return Err("The person hasn't let you suggest continuing sessions in another engine; tell them what you would suggest instead.".into());
        }
        // A preference it says it applies is checked before anything is
        // done, so its decision's citation is true. Only the citation is
        // weighed, never the action.
        let applied = crew.applied_preference(b, input).await?;
        // A ticket is read before the gate looks at what is said of it, and
        // a suggestion keeps its id and its key, so it is that ticket that
        // is shown and acted on. One on another scope's board is refused
        // as one that isn't there.
        crew.resolve_ticket(
            &mut action,
            Some(&b.seen),
            Some(b.service.agent_id.as_str()),
        )
        .await?;
        if let (Some(id), Some(key), Some(o)) = (
            action.ticket_id(),
            action.ticket_key(),
            kept.as_object_mut(),
        ) {
            o.insert("ticket_id".into(), json!(id.to_string()));
            o.insert("ticket".into(), json!(key));
        }
        // What a ticket change names, as resolved: the suggestion acts on
        // those, and on the brief it saw.
        match (&action, kept.as_object_mut()) {
            (Action::CreateTicket { new }, Some(o)) => {
                if let Some(b) = new.board_id {
                    o.insert("board_id".into(), json!(b.to_string()));
                }
                o.insert(
                    "need_ids".into(),
                    json!(new
                        .need_ids
                        .iter()
                        .map(|i| i.to_string())
                        .collect::<Vec<_>>()),
                );
            }
            (Action::ChangeTicket { change, .. }, Some(o)) => match &**change {
                super::tickets::TicketChange::Need {
                    other,
                    other_id: Some(n),
                    ..
                } => {
                    o.insert("needs_id".into(), json!(n.to_string()));
                    o.insert("needs".into(), json!(other));
                }
                super::tickets::TicketChange::Edit { was: Some(w), .. } => {
                    o.insert("brief_was".into(), json!(w));
                }
                _ => {}
            },
            _ => {}
        }
        Ok(Prepared {
            action,
            input: kept,
            reason: reason.to_string(),
            applied,
        })
    }
}

/// What a local overseer may ask of its group's or its plans' sessions on
/// a machine, through the relay: by a session id of the machine's
/// (`devbox/<id>`).
const RELAYED: [&str; 13] = [
    "crew.history",
    super::inside::NAME,
    "crew.take_on",
    "crew.escalate",
    "crew.nudge",
    "crew.approve",
    "crew.deny",
    "crew.stop",
    "crew.interrupt",
    "crew.resume",
    "crew.restart",
    "crew.release",
    super::closing::TOOL,
];

impl CrewTool {
    /// The group its scope is, when it is one.
    fn group(&self) -> Option<&str> {
        self.scope.group()
    }

    /// `local`, the overview of this Mac, with each machine's part of what
    /// it runs there, asked through the relay at once.
    async fn with_machines(
        &self,
        crew: &Arc<CrewHub>,
        b: &Bound,
        boss: &str,
        local: Value,
    ) -> Value {
        let machines = crew.machine_grants_of(b.service.agent_id.as_str(), &b.oversight);
        if machines.is_empty() {
            return local;
        }
        let ceiling = crew.ceiling_now(b.service.agent_id.as_str(), &b.oversight);
        let ceiling = &ceiling;
        let asks = machines.into_iter().map(|(m, g)| {
            let crew = Arc::clone(crew);
            async move {
                let part = crew
                    .relay(&m, &g, "crew.overview", json!({}), boss, ceiling)
                    .await;
                (m, part)
            }
        });
        let parts = futures::future::join_all(asks).await;
        super::relay::merge_overview(local, parts)
    }

    /// The grant session `id` of `machine` is under there for this boss,
    /// or why it may not be reached: its group's, holding it by the
    /// sidebar; or one of its own plans' that holds it, else the machine's
    /// Ungrouped grant.
    pub(super) fn grant_for(
        &self,
        crew: &CrewHub,
        b: &Bound,
        machine: &str,
        id: uuid::Uuid,
    ) -> Result<String, String> {
        match self.group() {
            // In its own group by the sidebar, as the machine's grant will
            // also say: nothing outside it is sent anywhere.
            Some(g)
                if workforce_desk::grant::plan_of(g).is_none()
                    && crew
                        .desk
                        .group_of_member(&format!("session:{machine}/{id}"))
                        .as_deref()
                        == Some(g) =>
            {
                Ok(g.to_string())
            }
            Some(_) => Err(crew.not_ours(&self.scope)),
            None => {
                let agent = b.service.agent_id.as_str();
                crew.plan_grant_of(agent, &b.oversight, machine, id)
                    .map_or_else(|| crew.ungrouped_grant_of(&b.oversight, machine, id), Ok)
            }
        }
    }

    /// The call, when it names one of a machine's sessions: relayed there,
    /// decided there under its grant ([`Self::grant_for`]), the boss this
    /// tool's.
    /// Nothing of it is done or judged here. None when it names none.
    async fn relayed(
        &self,
        crew: &Arc<CrewHub>,
        b: &Bound,
        input: &Value,
    ) -> Option<Result<Value, String>> {
        // A machine's line message a turn here was shown is relayed to its
        // session there.
        let (machine, id) = match input["session_id"].as_str() {
            Some(named) => {
                super::relay::machine_session(named).map(|(m, id)| (m.to_string(), id))?
            }
            None => input["message_id"]
                .as_str()
                .and_then(|m| m.parse().ok())
                .and_then(|m| crew.machine_line(m))?,
        };
        let machine = machine.as_str();
        // A machine keeps no account of its sessions here: what it gives
        // is its history of one, as crew.history reads it, and what Desk
        // sees inside it.
        let name = match self.name {
            "crew.account" => "crew.history",
            n => n,
        };
        if !RELAYED.contains(&name) {
            return Some(Err(format!(
                "{} can't be done to a session on {machine} yet; tell the person instead.",
                self.name
            )));
        }
        let g = match self.grant_for(crew, b, machine, id) {
            Ok(g) => g,
            Err(why) => return Some(Err(why)),
        };
        let mut sent = input.clone();
        sent["session_id"] = json!(id.to_string());
        // What Desk sees inside it is read there and judged here, at any
        // level, as its history is.
        if self.name == super::inside::NAME {
            return Some(
                crew.relayed_inside(&b.service, &b.oversight, machine, &g, sent)
                    .await,
            );
        }
        // What its own level here doesn't let it do, it doesn't ask of a
        // machine either; the machine decides at no more than it.
        if name != "crew.history" && b.oversight.level == workforce_common::oversight::Level::Watch
        {
            return Some(Err(
                "You only watch the crew: tell the person what you would do instead.".into(),
            ));
        }
        let ceiling = crew.ceiling_now(b.service.agent_id.as_str(), &b.oversight);
        let cited = input["preference"]
            .as_str()
            .is_some_and(|p| !p.trim().is_empty());
        // The person's preferences are this hub's: the machine never
        // weighs one it doesn't keep, and its decision doesn't cite it.
        let sent = super::preferences::unpreferred(&sent);
        let agent = b.service.agent_id.as_str();
        // Who holds which job is kept here, the boss's home, for its
        // sessions here and on machines alike: reserved before it goes.
        let assigned = match crew.assign_relayed(agent, machine, id, name, &sent).await {
            Ok(a) => a,
            Err(why) => return Some(Err(why)),
        };
        // Held for its old holder's stand-down: relayed once it answers.
        if let Some(said) = assigned.as_ref().and_then(|a| a.held.clone()) {
            return Some(Ok(json!({ "done": said })));
        }
        // Taken over: its new holder checks it hasn't been started.
        let sent =
            super::assignments::relayed_input(&sent, assigned.as_ref().and_then(|a| a.guard));
        // The machine compares a request with the jobs kept here (R5).
        let (sent, unheld) = match crew
            .with_jobs_held(agent, machine, &g, name, sent, &ceiling)
            .await
        {
            Ok(sent) => sent,
            Err(why) => return Some(Err(why)),
        };
        // Its account is its history there and what Desk sees inside it,
        // asked at once.
        let inside = async {
            match self.name {
                "crew.account" => Some(
                    crew.relayed_inside(
                        &b.service,
                        &b.oversight,
                        machine,
                        &g,
                        json!({ "session_id": id.to_string(), "facet": "glance" }),
                    )
                    .await,
                ),
                _ => None,
            }
        };
        let closing = (name == super::closing::TOOL).then(|| sent.clone());
        let (relayed, inside) =
            futures::join!(crew.relay(machine, &g, name, sent, agent, &ceiling), inside);
        if let Some(a) = &assigned {
            let ok = relayed
                .as_ref()
                .is_ok_and(|r| r.status == super::served::ServedStatus::Ok);
            crew.assign_relayed_done(a.id, ok).await;
        }
        let answered = match relayed {
            Ok(a) => {
                if let (Some(sent), super::served::ServedStatus::Ok) = (&closing, &a.status) {
                    crew.follow_machine_close(machine, agent, sent, &a.body);
                }
                let said = reported(
                    &workforce_desk::sees::capped(
                        &a.body.to_string(),
                        workforce_desk::sees::MAX_CHARS,
                    ),
                    &format!("{machine}'s answer"),
                );
                let uncited = format!(
                    "{machine} recorded this without your preference: if you tell the person, say \
                         which preference you followed yourself."
                );
                match a.status {
                    super::served::ServedStatus::Refused => {
                        let why = super::relay::older(machine, name, &a).unwrap_or(said);
                        Err(match unheld {
                            true => super::assignments::unheld(machine, &why),
                            false => why,
                        })
                    }
                    super::served::ServedStatus::Ok if cited => {
                        Ok(json!({ "done": said, "note": uncited }))
                    }
                    super::served::ServedStatus::Ok => Ok(json!({ "done": said })),
                    super::served::ServedStatus::Suggested => Ok(json!({
                        "suggested": said,
                        "note": format!("Not done: {machine} leaves it to the person there, and nothing was put before them: tell them what you'd do."),
                    })),
                }
            }
            Err(why) => Err(why),
        };
        Some(match inside {
            None => answered,
            Some(inside) => answered.map(|mut v| {
                if let Some(said) = v.as_object_mut().and_then(|o| o.remove("done")) {
                    v["session"] = said;
                }
                v["inside"] = inside.map_or_else(|why| json!(why), |i| i["glance"].clone());
                v
            }),
        })
    }
}

/// `crew.ask_session`: the last resort, after the boss looked itself.
pub(super) const ASK_SESSION_DESCRIPTION: &str = "Last resort: ask a session (session_id) about its work, as Desk's status question on its line, without derailing it. Look first: crew.inside (its processes, transcript and workspace) and crew.account answer most questions now. One that is working gets the question only once its turn ends, so a session stuck in a long tool call (a build queue, a hung command) won't answer: look inside it instead. It asks for words only and never changes what the session does; to have it wait, hold or change course, tell it so with crew.nudge.";

/// Why crew.history gives a session's screen when its transcript has no
/// exchange yet.
const NO_EXCHANGES: &str = "Its transcript has no exchange yet.";

/// How many messages, or a session's transcript exchanges, crew.history
/// gives unless asked for another number.
const HISTORY_LIMIT: usize = 20;

/// How much of each message of an agent's Desk DM crew.history shows.
const DM_CHARS: usize = 1500;
/// How many messages crew.history reads to find the one `dm_id` names,
/// wherever in the DM it is.
const DM_AROUND: usize = 3;
const NO_DM: &str = "No message with that dm_id in the agent's Desk DM.";

/// `text`, a message `id` of `agent`'s Desk DM, as crew.history lists it:
/// cut to [`DM_CHARS`], saying so and how to read it whole.
fn dm_text(agent: &str, id: &str, text: &str) -> String {
    let total = text.trim().chars().count();
    match total > DM_CHARS {
        true => {
            let kept = crew::clip(text, DM_CHARS);
            format!(
                "{kept}\n[cut: its first {} of {total} characters shown. Read it whole with crew.history (agent_id: {agent}, dm_id: {id}).]",
                kept.trim_end_matches('…').chars().count()
            )
        }
        false => text.to_string(),
    }
}

/// Where crew.history reads a session's reply from: its `reply_from`, and
/// the `turn` that reply ended.
pub(super) fn reply_asked(input: &Value) -> (usize, Option<String>) {
    (
        input["reply_from"]
            .as_u64()
            .and_then(|f| usize::try_from(f).ok())
            .unwrap_or_default(),
        input["turn"].as_str().map(str::to_string),
    )
}

/// What crew.account says when a session's account and conversation don't
/// answer the boss's question.
pub(super) const NOT_IN_RECORD: &str = "Its account and recent conversation don't say. Search its transcript (crew.inside, facet transcript, query); ask the session (crew.ask_session) only if that can't answer.";

/// What the `crew.*` tool `name` is for, as the agent reads it: this hub's
/// own words, the same whether its crew is here or on a linked engine.
pub(crate) fn describe(name: &str) -> &'static str {
    match name {
            "crew.overview" => "Everyone on the crew now: the person's agents and their Claude Code and Codex sessions, each with its state (needs you, working, quiet, done today, idle, failed, stopped), what it's doing, what it asks (with approval ids), since when, which of the person's logins it runs on (its Login), and whether you run it for the person (and whether they are driving it now). slots says how many of the sessions you run are starting or working, of the most you may run at once. For what sessions spent (tokens, cost), use crew.spend.",
            super::spend::NAME => super::spend::DESCRIPTION,
            super::inside::NAME => super::inside::DESCRIPTION,
            super::github::PR | super::github::BRANCH | super::github::CI => {
                super::github::describe(name)
            }
            super::decisions::NAME => super::decisions::DESCRIPTION,
            super::rich::NAME => super::rich::DESCRIPTION,
            super::items::ASK => super::items::ASK_DESCRIPTION,
            super::items::CLOSE => super::items::CLOSE_DESCRIPTION,
            super::items::OPEN => super::items::OPEN_DESCRIPTION,
            super::items::PROMISE => super::items::PROMISE_DESCRIPTION,
            super::items::ORDER => super::items::ORDER_DESCRIPTION,
            super::preferences::PREFER => super::preferences::PREFER_DESCRIPTION,
            super::preferences::PREFERENCES => super::preferences::PREFERENCES_DESCRIPTION,
            super::directives::NAME => super::directives::DESCRIPTION,
            super::cadence_tool::NAME => super::cadence_tool::DESCRIPTION,
            super::asks_in_tool::NAME => super::asks_in_tool::DESCRIPTION,
            super::mutes::NAME => super::mutes::DESCRIPTION,
            super::board::NAME => super::board::DESCRIPTION,
            super::find::NAME => super::find::DESCRIPTION,
            super::search::NAME => super::search::DESCRIPTION,
            super::notifications::NAME => super::notifications::DESCRIPTION,
            super::digests::NAME => super::digests::DESCRIPTION,
            super::tickets::READ => super::tickets::READ_DESCRIPTION,
            super::tickets::EDIT => super::tickets::EDIT_DESCRIPTION,
            super::tickets::COMMENT => super::tickets::COMMENT_DESCRIPTION,
            super::tickets::LINK => super::tickets::LINK_DESCRIPTION,
            super::tickets::CREATE => super::tickets::CREATE_DESCRIPTION,
            super::tickets::DELETE => super::tickets::DELETE_DESCRIPTION,
            super::plan::NAME => super::plan::DESCRIPTION,
            super::plan::UPDATE => super::plan::UPDATE_DESCRIPTION,
            super::plan::BOARD_CREATE => super::plan::BOARD_CREATE_DESCRIPTION,
            super::handover::NAME => super::handover::DESCRIPTION,
            super::own_settings::NAME => super::own_settings::DESCRIPTION,
            super::assignments::CLOSE => super::assignments::CLOSE_DESCRIPTION,
            super::assignments::LIST => super::assignments::LIST_DESCRIPTION,
            super::machines::MACHINES => super::machines::MACHINES_DESCRIPTION,
            super::machines::FOLDERS => super::machines::FOLDERS_DESCRIPTION,
            super::machines::MAKE_FOLDER => super::machines::MAKE_FOLDER_DESCRIPTION,
            super::review::RECORD => super::review::RECORD_DESCRIPTION,
            super::machines::RUN => super::machines::RUN_DESCRIPTION,
            super::watches::WATCH => super::watches::WATCH_DESCRIPTION,
            super::watches::WATCHES => super::watches::WATCHES_DESCRIPTION,
            "crew.activity" => "What happened on the crew, newest first: turns started and finished, questions, requests, failures, and what you and the person did. Filter to one agent or session with subject_id.",
            "crew.account" => "What one session (session_id) is for, who asked, its plan, what it has done (with its PRs, tickets, commits and deploys), what it is doing now, what it waits on, what comes next and the choices it made: its running account, brought up to date first when it is stale, with the time it is as of. Read it before you say anything of a session. With question, also the answer its own recent conversation gives to something the account doesn't say (which key, which file, what error).",
            "crew.ask_session" => ASK_SESSION_DESCRIPTION,
            "crew.history" => "The recent messages of one agent's Desk DM with the person (agent_id; one too long says so and is read whole with dm_id), one session's last prompt, reply, pending request, how its last turn failed and its transcript's newest exchanges, newest first, its terminal only where Desk can't read its transcript or it has none yet (session_id; a reply too long for one read says so and is read on with reply_from and turn; older exchanges are crew.inside's transcript), or one message on a session's Desk line, whole (message_id: when what you were shown of it says it was cut short).",
            "crew.nudge" => "Send a short message to an agent's DM (agent_id) or to a session on its Desk line (session_id): a check-in, a hint, a correction. A session gets it once its turn ends, or, with urgent, with its next tool call's result (crew.interrupt stops a turn now). With reply_to (a question's message id), it is your answer to what that session asked you. To hold a session, name the directive that needs the hold (directive_id, from crew.directives) and what ends it (until: person_answers, directive_withdrawn, or a condition in words, like \"CI green at the head\"), and ask the person its question first (crew.ask_person with its session_id); a hold with no directive is refused. End a condition's hold with crew.nudge (session_id, hold_met: the condition, message: what to do now) once it is met. A hold stops new work, never reading: leave its CI, checks and logs to it.",
            "crew.escalate" => concat!("Give a question a session asked you on its Desk line to the person (message_id): say why in reason, offer answers in options, and draft one in draft if you can. Use it for anything that pushes, deletes, deploys, spends, sends to people or changes scope, and whenever you are unsure; at Act fully, only as this says: ", super::watcher::act_fully!()),
            "crew.approve" => "Allow a session's pending request (session_id, approval_id from crew.overview).",
            "crew.deny" => "Deny a session's pending request (session_id, approval_id from crew.overview). Never one that only reads (CI status, PR checks, logs, git status or diff), even while you hold the session: a hold stops new work, never reading.",
            "crew.stop" => "Stop a running Desk session; its conversation is kept and it stays on the grid. A session the person started in a Desk terminal can't be stopped (the shell is theirs): interrupt it instead. To close a session whose work is done, use crew.close_session instead.",
            super::closing::TOOL => "Close a session whose work is done and remove it from Desk (off the grid, the sidebar and the closed list), as the person's Remove does, on this Mac or on one of the person's machines (machine/<id>): its conversation and folder stay where it ran, and on this Mac the Undo on your decision brings it back. Use it, not crew.stop or crew.release, when the person asks you to close finished sessions. On your own judgement, only one you started or were handed (another is a one-click suggestion to the person), and only at rest: never one working, asking, waiting on the person, that the person is in now, or with uncommitted files or unpushed commits in its folder (you're told why it stays open). When the person asked you to close it, set person_asked: it closes whoever runs it and whatever would hold it, with what it waited on them for, at once, or by itself once a tool call under way ends (within minutes at most); work in its folder only keeps it among the closed sessions. Only one open in a terminal they may be typing into stays open, and you're told so. Never ask the person to close it themselves.",
            "crew.interrupt" => "End the turn a working session is on, as Esc in its terminal: it, and the terminal it runs in, keep running, and the shell stays the person's. Works for sessions started in a Desk terminal too.",
            "crew.resume" => "Resume a stopped session, optionally with a prompt. A session in another terminal can only be resumed once it has ended there.",
            "crew.restart" => "Stop a session and resume it with a new prompt, e.g. to get it unstuck.",
            "crew.start_session" => "Start a real, visible session (Claude Code, Codex) in a project folder with a goal: it shows in the person's sidebar, they can watch it, type into it and take it over, and you run it from the start (its turn ends wake you). It runs on the person's default engine and model: omit engine and model unless the person named one for this work, in this conversation or its ticket; never pick one yourself. worktree names a new branch to work on in a worktree of its own. You run at most your limit of sessions starting or working at once (crew.overview's slots). When you work in real sessions (Only in sessions or Prefer sessions), a session already there in that folder (or another worktree of its repository) that's idle or on this goal gets the work instead, and you're told which; pass new: true only when the person asked for a new session. A session for a pull request names it: review_of to review it, pull_request to fix or merge it; Desk closes it once that work is done.",
            "crew.assign" => "Hand a task to one of the crew's agents, in its DM.",
            "crew.assign_ticket" => "Hand a ticket on the board (ticket, its key like ACM-12) to a session (to: { \"session\": id }), an agent (to: { \"agent\": id }) or a new session started for it, which you run (to: { \"newSession\": { \"folder\": path, \"engine\": optional } }). The ticket moves to Doing and its holder is told. Only a ready ticket can be handed out (crew.board); a new session counts against your limit of sessions at once. Handing out work is for what the person has let you hand out.",
            "crew.move_ticket" => "Move a ticket on the board (ticket, its key like ACM-12) to a column (state): backlog, todo, doing, review or done. Dropping a ticket is always the person's call, so it becomes a suggestion for them. Read a ticket in full with crew.ticket; change its words with crew.edit_ticket, comment with crew.comment_ticket.",
            "crew.take_on" => "Run a session for the person (session_id): it wakes you each time its turn ends, so you can tell it the next step. You take it on yourself only when the person lets you take on every session; otherwise this offers it to them. The person can take over any time by typing in it; it is theirs while they are active there (a couple of minutes after their last input, unless they pin it), and your messages wait until then. A session on one of the person's machines is named <machine>/<id>, as crew.overview lists it.",
            "crew.release" => "Let a session you run go (session_id): the person runs it on their own, and its turn ends no longer wake you. Say why in reason. Pass done: true only when the session's work is finished: that release alone keeps your right to close it with crew.close_session; any other release leaves closing it to the person, unless they ask you to.",
            LOGINS => "The person's logins for each engine (their Claude accounts, as Desk keeps them): each one's name, provider, id, whether it is the default, whether its sign-in can be used, how far into its plan's windows it was last read and when they reset, whether it is at its limit or turned away by the provider (and why, and until when), and which sessions run on it. Name a login by its name or id in crew.switch_login and crew.handoff.",
            SWITCH_LOGIN => "Move a Desk session (session_id) to another of the person's logins of the same provider (login: its name or id from crew.logins), its conversation kept: Desk checks first that the login serves, then starts the session again in place on it (one whose turn stopped on its old login's limit is told why and carries on; one working moves once its turn and the work it left running end). Use it when a session's login is at its limit or turned away and Desk hasn't moved it already; Desk never moves a session to another provider's login. Say why in reason.",
            "crew.set_mode" => "Change a Desk session's permission mode (session_id, mode): default (manual: it asks), acceptEdits, plan, auto (it decides what is safe) or bypassPermissions (it asks for nothing). Desk starts it again in place in that mode, its conversation kept, and says the mode it now runs in. Set it between turns, never while it works or waits on an answer: auto before routine work, default before work that will need your judgement. auto is for an overseer that acts on its own or is unbound, bypassPermissions for an unbound one only, on a session it runs (take it on first); a Claude Code session you start while you act on your own opens in auto, a Codex one with Approve for me. Either ends with that: once you don't act on your own (auto), aren't unbound (bypass) or don't run it, it starts in its own mode again, as it does when the person resumes it. Otherwise only default, acceptEdits and plan, where the person switched it on.",
            "crew.handoff" => "Suggest the person continue a session's work in another engine (session_id; engine: claude or codex; account optional: a login's name or id from crew.logins): Desk starts a session of that engine in the same folder and group with a brief of the work, and the two become one piece of work. Below Act fully it is a suggestion the person accepts, because the brief goes to that engine's vendor, and only when they have switched it on for you; at Act fully it runs.",
            _ => "",
        }
}

/// The input of the `crew.*` tool `name`; `engines` are the engines a
/// session may be started on.
pub(crate) fn schema(name: &str, engines: impl Fn() -> Vec<&'static str>) -> Value {
    let act = |mut props: serde_json::Map<String, Value>, required: &[&str]| {
        props.insert("reason".into(), reason_schema());
        if let Some(p) = super::preferences::act_properties().as_object() {
            props.extend(p.clone());
        }
        let mut req: Vec<&str> = required.to_vec();
        req.push("reason");
        json!({ "type": "object", "properties": props, "required": req })
    };
    let props = |v: Value| v.as_object().cloned().unwrap_or_default();
    match name {
        "crew.overview" => json!({ "type": "object", "properties": {} }),
        super::spend::NAME => super::spend::schema(),
        super::github::PR | super::github::BRANCH | super::github::CI => {
            super::github::schema(name)
        }
        super::decisions::NAME => super::decisions::schema(),
        super::rich::NAME => super::rich::schema(),
        super::watches::WATCH | super::watches::WATCHES => super::watches::schema(name),
        super::items::ASK
        | super::items::CLOSE
        | super::items::OPEN
        | super::items::PROMISE
        | super::items::ORDER => super::items::schema(name),
        super::preferences::PREFER | super::preferences::PREFERENCES => {
            super::preferences::schema(name)
        }
        super::directives::NAME => super::directives::schema(),
        super::cadence_tool::NAME => super::cadence_tool::schema(),
        super::asks_in_tool::NAME => super::asks_in_tool::schema(),
        super::mutes::NAME => super::mutes::schema(),
        super::board::NAME => super::board::schema(),
        super::find::NAME => super::find::schema(),
        super::search::NAME => super::search::schema(),
        super::notifications::NAME => super::notifications::schema(),
        super::digests::NAME => super::digests::schema(),
        super::inside::NAME => super::inside::schema(),
        super::tickets::READ => super::tickets::read_schema(),
        super::tickets::EDIT
        | super::tickets::COMMENT
        | super::tickets::LINK
        | super::tickets::CREATE
        | super::tickets::DELETE => {
            let (p, required) = super::tickets::properties(name);
            act(props(p), required)
        }
        super::plan::NAME => super::plan::schema(),
        super::plan::UPDATE => super::plan::update_schema(),
        super::plan::BOARD_CREATE => super::plan::board_create_schema(),
        super::plan_conversing::FINISH => super::plan_conversing::finish_schema(),
        super::handover::NAME => super::handover::schema(),
        super::own_settings::NAME => super::own_settings::schema(),
        super::machines::MACHINES | super::machines::FOLDERS | super::machines::MAKE_FOLDER => {
            super::machines::schema(name)
        }
        super::review::RECORD => super::review::record_schema(),
        super::machines::RUN => act(
            props(super::machines::run_properties()),
            &["machine", "command"],
        ),
        super::assignments::LIST => json!({ "type": "object", "properties": {
            "all": { "type": "boolean", "description": "true for the last day's closed ones too" }
        }}),
        super::assignments::CLOSE => act(
            props(json!({
                "id": { "type": "string", "description": "The assignment, as a:… from crew.assignments" },
                "state": { "type": "string", "enum": ["done", "release"], "description": "done: its work is finished, which Desk checks before it closes it. release: a held one goes to its new holder" },
                "note": { "type": "string", "description": "Why, in a sentence the person reads" }
            })),
            &["id", "state", "note"],
        ),
        "crew.activity" => json!({ "type": "object", "properties": {
            "subject_id": { "type": "string", "description": "An agent or session id" },
            "limit": { "type": "integer", "minimum": 1, "maximum": 100 }
        }}),
        "crew.history" => json!({ "type": "object", "properties": {
            "agent_id": { "type": "string" },
            "session_id": session_schema(),
            "message_id": { "type": "string", "description": "A message on a session's Desk line, by its full id: read it whole" },
            "dm_id": { "type": "string", "description": "With agent_id: one message of its Desk DM, by its id, read whole, as a cut one says" },
            "thread_of": { "type": "string", "description": "With dm_id: the DM message whose thread it is in, as a search says" },
            "reply_from": { "type": "integer", "minimum": 0, "maximum": workforce_desk::crew::REPLY_FROM_MAX, "description": "With session_id: read its reply on from this character, as a cut reply says" },
            "turn": { "type": "string", "description": "With reply_from: the turn the cut reply said, so a reply replaced since isn't read on" },
            "limit": { "type": "integer", "minimum": 1, "maximum": 100 }
        }}),
        "crew.account" => json!({ "type": "object", "properties": {
            "session_id": session_schema(),
            "question": { "type": "string", "description": "Something specific the account may not say, answered from the session's recent conversation" }
        }, "required": ["session_id"] }),
        "crew.ask_session" => act(
            props(json!({
                "session_id": session_schema(),
                "question": { "type": "string", "description": "What to ask it, plainly" }
            })),
            &["session_id", "question"],
        ),
        "crew.nudge" => act(
            props(json!({
                "agent_id": { "type": "string" },
                "session_id": session_schema(),
                "message": { "type": "string" },
                "reply_to": { "type": "string", "description": "The message id of the session's question this answers" },
                "directive_id": { "type": "string", "description": "At Act fully, a hold's: the id of the person's directive that needs it (crew.directives)" },
                "until": { "type": "string", "description": "What ends a hold: person_answers (default), directive_withdrawn, or its condition in words" },
                "hold_met": { "type": "string", "description": "Ends the session's hold on a condition: how it was met" }
            }))
            .into_iter()
            .chain(props(super::assignments::order_properties(true, true)))
            .collect(),
            &["message"],
        ),
        "crew.escalate" => act(
            props(json!({
                "message_id": { "type": "string", "description": "The message id of the session's question" },
                "options": { "type": "array", "items": { "type": "string" }, "maxItems": 6 },
                "draft": { "type": "string", "description": "The answer you would give, for the person to send or change" }
            })),
            &["message_id"],
        ),
        "crew.approve" | "crew.deny" => act(
            props(json!({
                "session_id": session_schema(),
                "approval_id": { "type": "string" }
            })),
            &["session_id", "approval_id"],
        ),
        "crew.release" => act(
            props(json!({
                "session_id": session_schema(),
                "done": { "type": "boolean", "description": "true only when the session's work is finished: you may then still close it" }
            })),
            &["session_id"],
        ),
        "crew.stop" | "crew.interrupt" | "crew.take_on" => act(
            props(json!({ "session_id": session_schema() })),
            &["session_id"],
        ),
        super::closing::TOOL => act(
            props(json!({
                "session_id": session_schema(),
                "person_asked": { "type": "boolean", "description": "true when the person asked you to close it, or to clean up their sessions: it closes, now or once a tool call under way ends" }
            })),
            &["session_id"],
        ),
        "crew.resume" | "crew.restart" => act(
            props(json!({
                "session_id": session_schema(),
                "prompt": { "type": "string" }
            }))
            .into_iter()
            .chain(props(super::assignments::order_properties(true, false)))
            .collect(),
            &["session_id"],
        ),
        LOGINS => json!({ "type": "object", "properties": {} }),
        SWITCH_LOGIN => act(
            props(json!({
                "session_id": session_schema(),
                "login": { "type": "string", "description": "The login to move it to: its name (\"Kingsley Gmail\", case aside) or id, from crew.logins" }
            })),
            &["session_id", "login"],
        ),
        "crew.set_mode" => act(
            props(json!({
                "session_id": session_schema(),
                "mode": { "type": "string", "enum": ["default", "acceptEdits", "auto", "plan", "bypassPermissions"], "description": "The mode to run in" }
            })),
            &["session_id", "mode"],
        ),
        "crew.handoff" => act(
            props(json!({
                "session_id": session_schema(),
                "engine": { "type": "string", "enum": ["claude", "codex"], "description": "The engine to continue in" },
                "account": { "type": "string", "description": "Optional: a login's name or id from crew.logins, or \"own\" for the engine's own sign-in on this computer; the engine's default when left out" }
            })),
            &["session_id", "engine"],
        ),
        "crew.start_session" => {
            let engines = engines();
            act(
                props(json!({
                    "folder": { "type": "string", "description": "Absolute path of the project folder" },
                    "goal": { "type": "string", "description": "What it is to do: its first prompt" },
                    "name": { "type": "string" },
                    "engine": { "type": "string", "enum": engines, "description": "Only when the person named an engine for this work; omit it otherwise, and it runs on their default" },
                    "model": { "type": "string", "description": "Only when the person named a model for this work, as its engine names it; omit it otherwise, and it runs their default (on another engine, that engine's own)" },
                    "view": { "type": "string", "enum": ["terminal"], "description": "Where it runs (default terminal)" },
                    "worktree": { "type": "string", "description": "A new branch to work on, in a worktree of its own" },
                    "new": { "type": "boolean", "description": "true only when the person asked for a new session: none already there gets the work" },
                    "review_of": { "type": "object", "description": "To start a review session of a pull request: Desk asks it for its verdict at the PR's head now",
                        "properties": {
                            "repo": { "type": "string", "description": "owner/name" },
                            "number": { "type": "integer" }
                        }, "required": ["repo", "number"] },
                    "pull_request": { "type": "object", "description": "To start a session that fixes or merges a pull request: it is closed once that pull request merges or is closed",
                        "properties": {
                            "repo": { "type": "string", "description": "owner/name" },
                            "number": { "type": "integer" }
                        }, "required": ["repo", "number"] }
                }))
                .into_iter()
                .chain(props(super::assignments::order_properties(true, false)))
                .collect(),
                &["folder", "goal"],
            )
        }
        "crew.assign" => act(
            props(json!({
                "agent_id": { "type": "string" },
                "task": { "type": "string" }
            })),
            &["agent_id", "task"],
        ),
        "crew.assign_ticket" => {
            let engines = engines();
            act(
                props(json!({
                    "ticket": ticket_schema(),
                    "to": { "type": "object", "description": "Who gets it: exactly one of session, agent or newSession",
                        "properties": {
                            "session": session_schema(),
                            "agent": { "type": "string", "description": "An agent id from crew.overview" },
                            "newSession": { "type": "object", "properties": {
                                "folder": { "type": "string", "description": "Absolute path of the project folder" },
                                "engine": { "type": "string", "enum": engines, "description": "Only when the person named an engine for this ticket; omit it otherwise" },
                                "model": { "type": "string", "description": "Only when the person named a model for this ticket; omit it otherwise" }
                            }, "required": ["folder"] }
                        }
                    }
                }))
                .into_iter()
                .chain(props(super::assignments::order_properties(true, false)))
                .collect(),
                &["ticket", "to"],
            )
        }
        "crew.move_ticket" => act(
            props(json!({
                "ticket": ticket_schema(),
                "state": { "type": "string", "enum": ["backlog", "todo", "doing", "review", "done", "dropped"] }
            })),
            &["ticket", "state"],
        ),
        _ => json!({ "type": "object", "properties": {} }),
    }
}

#[async_trait]
impl Tool for CrewTool {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> &str {
        match self.name == super::watches::WATCH && self.converses() {
            true => crate::boss::watch::WATCH_DESCRIPTION,
            false => describe(self.name),
        }
    }

    /// The person's standing choice lets this call run when the overseer
    /// still oversees its scope and the crew's gate would run its action
    /// as it stands ([`CrewHub::gate`]). Its reads, and what it keeps for
    /// itself, are its own at any level it has them; a call that names no
    /// action the gate weighs is not.
    fn standing_choice(&self, input: &Value) -> bool {
        let Some(crew) = self.crew.upgrade() else {
            return false;
        };
        let Some((_, oversight)) = crew
            .overseer_named(&self.agent)
            .filter(|(_, o)| o.scope == self.scope)
        else {
            return false;
        };
        if READ.contains(&self.name) {
            return true;
        }
        // Recording a review is Act fully's own, gated by the verdict at
        // the head: at Act fully it is the person's choice.
        if self.name == super::review::RECORD {
            return !workforce_desk::grant::is_served(&self.agent)
                && crew.level_now(&self.agent, &oversight).0 == Level::Full;
        }
        super::actions::Action::parse(self.name, input)
            .is_ok_and(|action| matches!(crew.gate(&action, &oversight), super::actions::Gate::Run))
    }

    fn input_schema(&self) -> Value {
        if self.name == super::watches::WATCH && self.converses() {
            return crate::boss::watch::schema(self.name);
        }
        schema(self.name, || {
            self.crew
                .upgrade()
                .map(|c| c.engines_to_start())
                .filter(|e| !e.is_empty())
                .unwrap_or_else(workforce_desk::engine::startable)
        })
    }

    async fn execute(&self, input: Value) -> Result<ToolResult> {
        let started = Instant::now();
        let ran = self.run(input).await;
        let ms = started.elapsed().as_millis() as u64;
        Ok(match ran {
            Ok(v) => ToolResult::success(v, ms),
            Err(e) => ToolResult::failure(e, ms),
        })
    }
}

impl CrewTool {
    /// What its call with `input` comes to, in one of its boss's classic
    /// turns.
    pub(crate) async fn run(&self, input: Value) -> Result<Value, String> {
        self.run_in(input, Turn::Classic).await
    }

    /// [`Self::run`], called in its boss's turn `turn`: GitHub read as the
    /// boss on it, never held for Desk's own reads.
    pub(crate) async fn run_in(&self, input: Value, turn: Turn) -> Result<Value, String> {
        workforce_skills::adapters::github::allowance::reading_or(
            super::github::BOSS,
            self.ran(input, turn),
        )
        .await
    }

    /// What its call with `input` comes to in `turn`.
    async fn ran(&self, input: Value, turn: Turn) -> Result<Value, String> {
        let crew = self.crew.upgrade().ok_or("Desk is not running.")?;
        // Only while it still oversees this scope.
        let (service, oversight) = crew
            .overseer_named(&self.agent)
            .filter(|(_, o)| o.scope == self.scope)
            .ok_or("You don’t oversee the crew any more.")?;
        let bound = Bound {
            service,
            oversight,
            seen: crew.desk.seen_by(&self.scope),
            turn,
        };
        if let Some(relayed) = self.relayed(&crew, &bound, &input).await {
            relayed
        } else if READ.contains(&self.name) {
            self.read(&crew, &bound, &input).await
        } else if [
            super::plan::NAME,
            super::plan::UPDATE,
            super::plan::BOARD_CREATE,
        ]
        .contains(&self.name)
        {
            crew.plan_tool(self.name, &bound, &input).await
        } else if self.name == super::handover::NAME {
            crew.handover_tool(&bound, &input).await
        } else if self.name == super::machines::MAKE_FOLDER {
            crew.machine_tool(self.name, &bound, &input).await
        } else if self.name == super::machines::RUN {
            crew.machine_run_tool(&bound, &input, None).await
        } else if self.name == super::assignments::CLOSE {
            crew.assignment_tool(&bound, &input).await
        } else if self.name == super::review::RECORD {
            crew.record_review_tool(&bound, &input).await
        } else {
            // A ticket of an open plan changes through its plan; any other
            // change is the board's, gated as every action is.
            let through = match self.name == super::tickets::EDIT {
                true => apart(|| crew.edit_by_plan(&bound, &input)).await,
                false => Ok(None),
            };
            match through {
                Ok(Some(done)) => Ok(done),
                Ok(None) => self.act(&crew, &bound, &input).await,
                Err(why) => Err(why),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use workforce_desk::model::{Engine, Origin};

    #[test]
    fn a_boss_closes_a_machine_session_the_person_asks_it_to_close() {
        assert!(RELAYED.contains(&super::super::closing::TOOL));
        assert!(describe(super::super::closing::TOOL).contains("machine/<id>"));
        assert!(!describe("crew.release").contains("always theirs to close"));
    }

    #[test]
    fn the_crew_reads_that_only_look_and_those_that_keep_something_are_every_read() {
        let looks: Vec<&str> = READ
            .iter()
            .copied()
            .filter(|t| {
                only_looks(
                    t,
                    &json!({"action": "set", "end": "w1", "preset": "balanced"}),
                )
            })
            .collect();
        assert_eq!(
            looks,
            [
                "crew.overview",
                LOGINS,
                "crew.activity",
                "crew.account",
                super::super::inside::NAME,
                super::super::decisions::NAME,
                "crew.history",
                super::super::digests::NAME,
                super::super::spend::NAME,
                super::super::board::NAME,
                super::super::find::NAME,
                super::super::search::NAME,
                super::super::notifications::NAME,
                super::super::tickets::READ,
                super::super::items::OPEN,
                super::super::asks_in_tool::NAME,
                super::super::mutes::NAME,
                super::super::github::PR,
                super::super::github::BRANCH,
                super::super::github::CI,
                super::super::assignments::LIST,
                super::super::machines::MACHINES,
                super::super::machines::FOLDERS,
                super::super::rich::NAME,
            ],
            "a crew read that can change something is in KEEPS"
        );
        assert!(KEEPS.iter().all(|t| READ.contains(t)));
        assert!(only_looks("crew.watches", &json!({})));
        assert!(only_looks("crew.updates_cadence", &json!({})));
        // Named as the model calls them, dotted or not.
        assert!(only_looks("crew_overview", &json!({})));
        assert!(!only_looks("crew_promise", &json!({})));
        // A list of what the person said only looks; a change keeps it.
        assert!(only_looks("crew_directives", &json!({})));
        assert!(only_looks("crew.preferences", &json!({"action": "list"})));
        assert!(!only_looks("crew.directives", &json!({"action": "add"})));
        // Any other tool did something, unless it is known only to look.
        assert!(only_looks("filesystem_read", &json!({"path": "a"})));
        assert!(only_looks("jira.search", &json!({})));
        assert!(only_looks("memory", &json!({"action": "recall"})));
        assert!(!only_looks("memory", &json!({"action": "remember"})));
        assert!(!only_looks("filesystem.write", &json!({"path": "a"})));
        assert!(!only_looks("exec.run", &json!({"command": "ls"})));
        assert!(only_looks("http.request", &json!({"method": "GET"})));
        assert!(!only_looks("http.request", &json!({"method": "POST"})));
        assert!(!only_looks("ssh.run", &json!({})));
    }

    fn item(name: &str, hub_name: Option<&str>, group: Option<&str>) -> Item {
        Item {
            kind: crew::ItemKind::Session,
            id: format!("id-{name}"),
            name: name.into(),
            hub_name: hub_name.map(Into::into),
            cwd: Some("/Users/k/dev/monorepo".into()),
            group: group.map(Into::into),
            group_id: group.map(Into::into),
            engine: Some(Engine::Claude),
            origin: Some(Origin::Desk),
            login: Some("Kingsley Gmail".into()),
            state: ItemState::Working,
            task: None,
            detail: None,
            since: None,
            last_activity: None,
            approval: None,
            question: None,
            background: None,
        }
    }

    #[test]
    fn the_overseer_reads_sessions_under_their_groups_by_both_names() {
        let items = [
            item("auth-fix", None, None),
            item("Ledger migration", Some("monorepo-fd"), Some("Atlas")),
        ];
        let charged = Charged::from([(items[1].id.clone(), Some(Wheel::Person))]);
        let t = table(
            &items,
            &["Atlas".to_string(), "Empty".to_string()],
            &charged,
        );
        let atlas = t.find("Group “Atlas”:").expect("a Atlas section");
        let row = t
            .find("| Ledger migration (monorepo-fd, in /Users/k/dev/monorepo) |")
            .expect("both names");
        let rest = t.find("In no group:").expect("the rest after");
        assert!(atlas < row && row < rest, "{t}");
        assert!(
            !t.contains("Empty"),
            "a group with nothing in it is left out"
        );
        assert!(t[rest..].contains("| auth-fix (in /Users/k/dev/monorepo) |"));
        assert!(t.contains("| yes · the person is driving |\n"), "{t}");
        assert!(t[rest..].trim_end().ends_with("|  |"), "{t}");
        // Each session's login, by its name.
        assert!(t.contains("| Login |"), "{t}");
        assert!(
            t.contains("| id-auth-fix | Kingsley Gmail | working |"),
            "{t}"
        );
    }
}
