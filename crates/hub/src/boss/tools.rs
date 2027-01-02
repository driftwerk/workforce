//! The tools of a boss that runs as one conversation (DW-868 §5.1): twenty,
//! registered for the boss alone and bound to its scope. Each is written
//! once over the crew; what it may do is weighed at each call by the level
//! table ([`allowed`]), and every answer is said in its result, so nothing
//! it sends is dropped unseen (§5.2).

pub mod allowed;

use std::sync::{Arc, Weak};
use std::time::Instant;

use async_trait::async_trait;
use eyre::Result;
use serde_json::Value;
use uuid::Uuid;
use workforce_agent::runner::CURRENT_SESSION_ID;
use workforce_agent::tools::{Reach, Tool, ToolResult};
use workforce_core::scope::Scope;
use workforce_desk::crew::Turn;

use super::store::{BossStore, Conversation};
use super::work::WorkTool;
use super::BossKey;
use crate::desk_crew::conversing::{all_in_its_words, in_its_words, route, schema, Call, REWORDED};
use crate::desk_crew::CrewHub;

/// The key a suggestion card keeps its boss's conversation under, so its
/// answer is told back there.
pub(crate) const CONVERSATION: &str = "conversation";

/// The tool that starts a session.
pub(crate) const START: &str = "crew.start";

/// The conversing boss's read of its sessions.
pub const SESSIONS: &str = "crew.sessions";

/// The conversing boss's asks of the person, and what of them is open.
pub const ASK_PERSON: &str = "crew.ask_person";

/// The twenty tools' names.
pub const NAMES: [&str; 20] = [
    SESSIONS,
    "crew.read",
    START,
    "crew.send",
    "crew.control",
    "crew.decide",
    "crew.tickets",
    "crew.ticket_edit",
    "crew.plan",
    "crew.watch",
    "crew.assignments",
    super::work::NAME,
    super::channels::NAME,
    super::helpers::NAME,
    ASK_PERSON,
    "crew.tell_person",
    "crew.react",
    "crew.github",
    "crew.machines",
    crate::desk_crew::preferences::PREFERENCES,
];

/// The tools of the boss `agent` overseeing `scope` as one conversation
/// kept in `store`.
pub fn for_boss(
    crew: &Arc<CrewHub>,
    store: &Arc<dyn BossStore>,
    agent: &str,
    scope: &Scope,
) -> Vec<Arc<dyn Tool>> {
    NAMES
        .iter()
        .map(|&name| -> Arc<dyn Tool> {
            match name {
                super::work::NAME => Arc::new(WorkTool::new(store.clone(), agent)),
                super::channels::NAME => Arc::new(super::channels::ChannelTool::new(
                    crew,
                    store.clone(),
                    agent,
                )),
                super::helpers::NAME => {
                    Arc::new(super::helpers::HelperTool::new(crew, store.clone(), agent))
                }
                _ => Arc::new(BossTool {
                    name,
                    crew: Arc::downgrade(crew),
                    store: store.clone(),
                    agent: agent.to_string(),
                    scope: scope.clone(),
                }),
            }
        })
        .collect()
}

/// One of a conversing boss's tools.
pub struct BossTool {
    name: &'static str,
    crew: Weak<CrewHub>,
    store: Arc<dyn BossStore>,
    agent: String,
    scope: Scope,
}

impl BossTool {
    async fn run(&self, input: &Value) -> Result<Value, String> {
        let crew = self.crew.upgrade().ok_or("Desk is not running.")?;
        let call = route(self.name, input)?;
        let b = crew.conversing_bound(&self.agent, &self.scope)?;
        let named = input["name"].as_str();
        match call {
            Call::Own(tool, input) if tool == crate::desk_crew::cadence_tool::NAME => {
                let c = self.conversation().await?;
                let bosses = crew
                    .bosses()
                    .ok_or("Nothing was read: Desk is not running.")?;
                let hands = super::hands::HubHands::new(&crew, bosses.clone());
                super::updates::said(bosses, &hands, &c, &input).await
            }
            Call::Read(tool, input) => crew.crew_read(&self.agent, &self.scope, tool, input).await,
            Call::Own(tool, input) if tool == crate::desk_crew::asks_in_tool::NAME => {
                let c = self.conversation().await?;
                let theirs = super::updates::heard(self.store.as_ref(), &c).await;
                crew.asks_in_as(&self.agent, &input, Some(&c.key.person), theirs)
                    .await
            }
            Call::Own(tool, input) if tool == crate::desk_crew::mutes::NAME => {
                let c = self.conversation().await?;
                let theirs = super::updates::heard(self.store.as_ref(), &c).await;
                crew.mute_as(&b, &input, theirs).await
            }
            Call::Own(tool, input) => {
                let (_, turn) = self.turn().await?;
                crew.crew_call(&self.agent, &self.scope, tool, input, turn)
                    .await
            }
            Call::Sessions { logins } => crew.crew_sessions(&self.agent, &self.scope, logins).await,
            Call::Tell {
                text,
                thread,
                kind,
                done,
                asks,
                about,
            } => {
                let c = self.conversation().await?;
                let told = crate::desk_crew::conversing::Telling {
                    text: &text,
                    place: thread.as_deref(),
                    kind,
                    done,
                    asks: &asks,
                    answer: None,
                    about: about.as_deref(),
                };
                crew.tell_person(&b, &c, told).await
            }
            Call::Roundup(written) => {
                let c = self.conversation().await?;
                let bosses = crew.bosses().ok_or("Not posted: Desk is not running.")?;
                let c = match c.child.as_ref().filter(|k| k.watch) {
                    Some(watch) => self
                        .store
                        .conversation(watch.parent)
                        .await
                        .map_err(unread)?
                        .ok_or("Not posted: your main conversation is gone.")?,
                    None => c,
                };
                let hands = super::hands::HubHands::new(&crew, bosses.clone());
                super::roundup::by_boss(self.store.as_ref(), &hands, &c, &written)
                    .await
                    .map(Value::from)
            }
            Call::React { emoji, thread } => {
                let c = self.conversation().await?;
                crew.react(&b, &c, &emoji, thread.as_deref()).await
            }
            Call::Act(tool, input) => {
                // Read first: the person's words given after this are newer
                // than what the boss decided on.
                let since = self.store.now().await.map_err(unread)?;
                let (c, turn) = self.turn().await?;
                if self.name == START {
                    super::work::asks::named_for_start(self.store.as_ref(), &c, named).await?;
                }
                let b = b.in_turn(turn);
                crew.act_conversing(self.store.as_ref(), &c, since, &b, tool, &input)
                    .await
            }
        }
    }

    /// The conversation whose turn this is, and which of the boss's turns
    /// it is.
    async fn turn(&self) -> Result<(Conversation, Turn), String> {
        let c = self.conversation().await?;
        let turn = super::channels::turn_of(self.store.as_ref(), &c)
            .await
            .map_err(unread)?;
        Ok((c, turn))
    }

    /// The conversation whose turn this is, when it is this boss's over
    /// its scope.
    async fn conversation(&self) -> Result<Conversation, String> {
        let session = CURRENT_SESSION_ID
            .try_with(|s| s.parse::<Uuid>().ok())
            .ok()
            .flatten();
        let found = match session {
            Some(id) => self.store.conversation(id).await.map_err(unread)?,
            None => None,
        };
        let scope = self.scope.group().unwrap_or(BossKey::MAIN);
        found
            .filter(|c| c.key.agent == self.agent && c.key.family() == scope)
            .ok_or_else(|| "Nothing was done: this turn isn't one of your conversation's.".into())
    }
}

fn unread(e: eyre::Report) -> String {
    tracing::warn!(error = %format!("{e:#}"), "a boss's conversation couldn't be read");
    "Nothing was done: your conversation couldn't be read just now; try again in a moment.".into()
}

#[async_trait]
impl Tool for BossTool {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> &str {
        describe(self.name)
    }

    fn input_schema(&self) -> Value {
        let mut s = schema(self.name, || {
            self.crew
                .upgrade()
                .map(|c| c.engines_to_start())
                .filter(|e| !e.is_empty())
                .unwrap_or_else(workforce_desk::engine::startable)
        });
        // Its orders record no job, so there is none for one to take over:
        // it isn't offered what would be ignored.
        if let Some(fields) = s["properties"].as_object_mut() {
            fields.remove("replaces");
        }
        s
    }

    async fn execute(&self, input: Value) -> Result<ToolResult> {
        let started = Instant::now();
        let ran = self.run(&input).await;
        let ran = ran
            .map(|mut said| {
                if REWORDED.contains(&self.name) {
                    all_in_its_words(&mut said);
                }
                said
            })
            .map_err(|e| in_its_words(&e).into_owned());
        let ms = started.elapsed().as_millis() as u64;
        Ok(match ran {
            Ok(v) => ToolResult::success(v, ms),
            Err(e) => ToolResult::failure(e, ms),
        })
    }

    /// What it may do is weighed at each call, by the boss's level and the
    /// person's switches: the person's standing choice for every call.
    fn standing_choice(&self, _input: &Value) -> bool {
        true
    }

    fn reach(&self, input: &Value) -> Option<Reach> {
        match route(self.name, input).ok()? {
            Call::Read(..) | Call::Sessions { .. } => Some(Reach::Reads),
            Call::Own(..) => Some(Reach::Stays),
            Call::Act(..) | Call::Tell { .. } | Call::Roundup(_) | Call::React { .. } => None,
        }
    }
}

/// What each tool does, as the boss reads it.
fn describe(name: &str) -> &'static str {
    match name {
        "crew.sessions" => "The sessions you oversee: each one's name, state, what it's doing and asks (with approval ids), its folder or machine, engine and login, whether you run it, and slots (how many you run are starting or working, of your limit). logins: true adds the person's logins.",
        "crew.read" => "search: words finds them in everything Desk keeps, as the person's ⌘K does (tickets, sessions by name, your conversations with the person, what sessions said and decided), exact matches first: start there when you don't know where something is. One session in depth (session_id): its last prompt and whole reply, pending request and transcript tail; facet for transcript, logs, git, records or glance. message_id reads one line message whole; agent_id an agent's DM with the person. notifications: true reads what the agents popped up for the person and the reminders that fired, newest first, and what became of each: for \"what was that notification?\" or who sent it. digest_id reads a turn's whole reply a page at a time (offset: next_offset), with its card; session_id with turns gives that session's last cards, newest first: for \"what has it been doing?\" or \"what exactly did it say?\". rich_output: true gives the syntax of the rich blocks this chat draws (tables, charts, forms and the others): read it before you write one.",
        START => "Start a real session the person can watch, which you run: folder and goal, engine and model only when the person named one, worktree for a branch of its own, review_of or pull_request for a pull request's work. ticket starts it for a ready ticket; from hands a session's work to another engine; take_on runs a session the person runs, for them. name is a short name for the work in plain words: it names the session, and the person's request it is for (a helper's, or the one open in your turn), which needs one when it has none yet. The result says what Desk did, or why not.",
        "crew.send" => "Tell or ask a session (session_id) or an agent (agent_id) something: kind tell (default) or ask; reply_to answers a session's question on its line; urgent gets it in now with its next step. The result says where it stands: sent, queued (and on what), held, or not sent and why. A queued message goes in by itself: never send it again.",
        "crew.control" => "Act on a session (session_id): stop, interrupt, resume, restart (prompt optional), close, set_mode (mode), switch_login (login) or release (let the person run it). close takes several at once in session_ids. When the person asked you to close sessions or clean them up, close with person_asked: true (and no session_id or session_ids, every one you run but those asking them something): each closes now, or by itself once a tool call under way ends (within minutes at most), and what it waited on them for closes with it. Never ask the person to close one themselves. The result says what Desk did, or why not.",
        "crew.decide" => "Answer a session's permission request (session_id, approval_id): allow or deny, with reason. always allows what is like it for the rest of the session, where its engine offers that. What stays the person's is refused, and it waits for them.",
        "crew.tickets" => "Tickets on the person's boards: ticket reads one in full (its key, like ACM-12); without it, find them by board, state, label, type, epic or when made.",
        "crew.ticket_edit" => "Change the person's boards: create, edit, move, assign (to a session, an agent or a new session), comment, link or delete a ticket, or create_board. Each with reason. A ticket of an open Desk plan changes through its plan.",
        "crew.plan" => "Desk plans: a goal the person gave you, as tickets on a board, each a piece of work a real session does in a project folder, with what it needs done first (needs: places, from 0, of earlier tickets). propose makes one (goal, result: how done is measured, tickets; adopt: a key from crew.tickets runs a ticket already on a board, a synced Linear or Jira issue too, as it is). It is a draft: the person reviews it on the board and approves it, and nothing runs before. Then Desk starts its ready tickets for you, up to your limit at once, holding each session for you, and tells you here as the plan moves on. Asked for a plan, make it and say it is ready for review; start it now (start_now, their words quoted) only when their own words ask you to run it. update keeps one current (plan_id, revision, why); a change of scope waits for their approval. read lists your plans, or one's tickets with briefs. finish ends one whose tickets are all settled while its goal isn't read met, or one from before your conversation began with nothing left to do, with your closing summary.",
        "crew.watch" => "Your background waits: start one on a pull request, a run, a branch or a time (with note: why, and what you'll do), list them, or end one (watch_id). Its end comes back to you as a notice.",
        "crew.assignments" => "The jobs Desk has on record as held by your sessions, until each is closed. An order you send in this conversation records no job, so these are from before it; you can close one or let a held one go, not move it to another session. action list gives the live ones, each with its id (a:…), who holds it, its job and key, its state, when it was sent and whether it can't be undone; all: true the last day's closed ones too. One that can't be undone can leave another session's merge, release or deploy in the same repository to the person for as long as it is open, so close it once its work is finished: action close with id, state done and note (why, in a sentence the person reads). Desk checks first and never closes one on your word alone: a merge needs its pull request, named by number, merged on GitHub, and an order that asked for that merge alone; a ticket's job, or other work whose order handed out a ticket, needs that ticket moved to Done in Desk since it was sent, not in Jira, Linear or GitHub. When it isn't finished or that can't be checked, it stays open and the result says why; the person can close it, as they can one nobody should do any more. Closing one tells its session nothing. state release lets a held one go to its new holder once you know its old holder didn't start it.",
        "crew.ask_person" => "Ask the person something as a card in Desk, with options: their answer comes back to you as a notice. For what only they can decide. A form, or several questions at once, is one call with questions (up to 12, each with its key and options): one card, and every answer comes back together. Once they answered it any other way (here, in Slack, in a session) or it no longer applies, settle it (action settle, item_id, with answer or why): action open lists what you asked that is still open.",
        "crew.tell_person" => "Tell the person something in your Desk conversation with them, in your own words (text): your answer to what they wrote, what finished, what you decided, what waits on them. It reaches them the moment you call it. Your other words reach no one, except those you end a turn that carries their words alone with, which reach them as your reply: so tell them now what can't wait for that, what a turn without their words has for them, and your answer in a turn that carries other notices beside their words. Words they wrote in a thread of it are answered there. done: true when it finishes what they asked in this turn where it is told, which closes their asks given in it there as answered; leave it out for progress, and the asks stay open.",
        "crew.react" => "React with one emoji (like 👍) on what the person wrote in this turn: the whole answer to words that need none (thanks, ok, got it), with nothing else said.",
        "crew.github" => "Read GitHub as the person: kind pr (a pull request: state, checks, reviews), run (a workflow run) or branch. It only reads.",
        "crew.machines" => "The person's machines: list them, folders (what is on one, or a repository's checkouts), make_folder, or run a short read-only check (command). Making and running are weighed as acting.",
        "crew.preferences" => "The person's preferences (of: preferences), directives (directives) and how you update them (updates): action list reads them at every level. Any change is a card the person accepts: you never change their settings yourself. Where an agent's approval requests from its jobs and monitors open (approvals: agent, asks_in boss or agent) is read at every level, and changed only when the person says so in their own message this turn. So are the sessions they muted (of: mutes): session_id, project: true for its whole project, and for: hour, tomorrow, always (until they turn it back on) or off, or minutes. Muted, nothing of it reaches them; what you ask them of it is held and comes to them once the mute is over.",
        _ => "",
    }
}

#[cfg(test)]
pub(crate) mod tests;
