//! What the overseer can do to the crew, whether its level lets it, and
//! doing it — for the overseer's tools, and for the person accepting one of
//! its suggestions.

use std::borrow::Cow;
use std::path::Path;

use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;
use workforce_common::channels::DESK_CHANNEL;
use workforce_common::oversight::{switch, Act, Level, Oversight, Runtime, Scope, TakeOn};
use workforce_desk::board::TicketState;
use workforce_desk::charge::How;
use workforce_desk::crew::{self, By, Kind, Party};
use workforce_desk::engine::{self, Deliver, View};
use workforce_desk::given::Giver;
use workforce_desk::mode::Mode;
use workforce_desk::model::{Engine, NewSession, Origin, SessionState, SessionView};
use workforce_desk::scope::Seen;
use workforce_desk::{AssignTo, ChargedTo, Move, NewSessionFor, Speaker};

use super::conversing::cards::MadeIn;
use super::decisions::Done;
use super::read_only::read_only_in;
use super::refusal::{Refusal, Refused};
use super::{apart, CrewHub};
use crate::boss::store::SetBy;

/// Why a boss may not deny a request that only reads.
pub(crate) const READ_NOT_DENIED: &str = "it only reads (CI status, checks, logs, git status or diff), and a hold stops new work, never reading: allow it, or tell the session what to do next with crew.nudge";

/// Who a nudge goes to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Target {
    Session(Uuid),
    Agent(String),
}

/// Whom a ticket is handed to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Handout {
    Session(Uuid),
    Agent(String),
    /// A session started for it, which the overseer runs: `engine` None is
    /// `[oversight.work] engine`, and `model` None its model there (see
    /// [`CrewHub::runs_on`]).
    NewSession {
        folder: String,
        engine: Option<Engine>,
        model: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Action {
    /// A message to a session (on its line, waiting for its turn to end)
    /// or an agent; with `reply_to`, the answer to that session's question.
    Nudge {
        to: Target,
        message: String,
        reply_to: Option<Uuid>,
    },
    /// Give a session's question to the person: why, the answers to offer,
    /// and a draft of one.
    Escalate {
        message: Uuid,
        why: String,
        options: Vec<String>,
        draft: Option<String>,
    },
    Approve {
        session: Uuid,
        approval: Uuid,
    },
    Deny {
        session: Uuid,
        approval: Uuid,
    },
    Stop {
        session: Uuid,
    },
    /// Close a session whose work is done: stopped, closed and removed
    /// from Desk (off the grid, the sidebar and the closed list), its
    /// conversation and folder kept, so its Undo brings it back. The boss's
    /// closer does it ([`super::closing`]), the boss itself when the person
    /// asks it to close what is finished (`crew.close_session`), or the
    /// person accepting its suggestion. `asked`: the person asked the boss
    /// for it, so it closes whatever only the boss's own judgement would
    /// hold it for, and whoever runs it ([`super::close_asked`]).
    Close {
        session: Uuid,
        asked: bool,
    },
    /// End the turn it is on (Esc in its terminal); it runs on.
    Interrupt {
        session: Uuid,
    },
    Resume {
        session: Uuid,
        prompt: Option<String>,
    },
    Restart {
        session: Uuid,
        prompt: Option<String>,
    },
    /// A visible session the overseer runs from the start.
    StartSession {
        folder: String,
        goal: String,
        name: Option<String>,
        /// None: `[oversight.work] engine`.
        engine: Option<Engine>,
        /// The model the person asked for; none is `[oversight.work] model`
        /// on that engine, or another engine's own default.
        model: Option<String>,
        view: Option<View>,
        /// A new branch to work on, in a worktree of its own.
        worktree: Option<String>,
        /// The person asked for a new session: none already there is
        /// given the work instead.
        fresh: bool,
        /// The pull request it reviews, at its head as GitHub says it
        /// ([`super::review`]).
        review_of: Option<workforce_desk::plan::ReviewOf>,
        /// The pull request it is started to fix or merge: its work is
        /// done once that merges or is closed ([`super::closing`]).
        pull: Option<workforce_desk::plan::PrRef>,
    },
    Assign {
        agent: String,
        task: String,
    },
    /// Hand a ticket on the board (by its key) to a session, an agent or a
    /// session started for it.
    AssignTicket {
        ticket: String,
        /// The ticket's id, once it is resolved ([`CrewHub::resolve_ticket`]):
        /// a suggestion keeps it, so that it is that ticket that is acted
        /// on, whatever the key means by then.
        id: Option<Uuid>,
        /// Its title and body as resolved, which the hand-out says to
        /// whoever gets it.
        text: String,
        to: Handout,
        /// It is a ticket of a plan the person approved, which is the
        /// authority for handing it out.
        planned: bool,
    },
    /// Move a ticket on the board (by its key) to a column.
    MoveTicket {
        ticket: String,
        id: Option<Uuid>,
        state: TicketState,
        /// The column it is in as resolved.
        was: Option<TicketState>,
        /// Whether the move takes it off a session started in another
        /// terminal, which is then told.
        off_external: bool,
        /// It is a ticket of a plan the person approved.
        planned: bool,
    },
    /// Run a session for the person: it wakes the overseer at each turn's
    /// end, and waits for it while the person isn't driving.
    TakeOn {
        session: Uuid,
    },
    /// Let a session it runs go: the person runs it on their own. `done`:
    /// its work is finished, so the boss may still close it.
    Release {
        session: Uuid,
        done: bool,
    },
    /// Continue a session's work in a session of another engine, with a
    /// brief of it: suggested below Act fully, as the brief goes to that
    /// engine's vendor.
    Handoff {
        session: Uuid,
        engine: Engine,
        /// The account it runs on: none, the engine's default; `Some(None)`,
        /// the CLI's own sign-in.
        account: Option<Option<Uuid>>,
    },
    /// Change a session's permission mode ([`workforce_desk::mode`]): it
    /// starts again in place, its conversation kept.
    SetMode {
        session: Uuid,
        mode: Mode,
    },
    /// Move a session to another of the person's logins of the same
    /// provider: it starts again in place on it, its conversation kept.
    SwitchLogin {
        session: Uuid,
        login: Uuid,
    },
    /// Change a ticket on one of Desk's own boards (by its key): its words,
    /// a comment, a need, or deleting it ([`super::tickets`]).
    ChangeTicket {
        ticket: String,
        /// Its id once resolved, which a suggestion keeps.
        id: Option<Uuid>,
        change: Box<super::tickets::TicketChange>,
    },
    /// A new ticket on one of Desk's own boards.
    CreateTicket {
        new: Box<super::tickets::NewOne>,
    },
    /// Change the overseer `agent`'s own `[oversight]`: only ever a
    /// suggestion, which only the person can accept, as its own limits are
    /// never the overseer's to change.
    ChangeOversight {
        agent: String,
        change: super::own_settings::Change,
    },
    /// Keep or change one of the person's preferences or directives for
    /// the boss `agent`, by `tool` with `input`: only ever a card a boss
    /// that runs as one conversation makes, which only the person can
    /// accept.
    Preference {
        agent: String,
        tool: String,
        input: Value,
    },
    /// A short check on one of the person's machines, for the boss `boss`
    /// ([`super::machines::RUN`]): judged there unless the person (or an
    /// unbound boss, or at Act fully a preference) says to run it.
    MachineRun {
        boss: String,
        machine: String,
        command: String,
        cwd: Option<String>,
        timeout_secs: Option<u64>,
    },
}

#[derive(Deserialize)]
struct Input {
    session_id: Option<String>,
    agent_id: Option<String>,
    approval_id: Option<String>,
    message: Option<String>,
    /// `crew.ask_session`'s question.
    question: Option<String>,
    prompt: Option<String>,
    /// `path` before it was `folder`: suggestions kept from then say it.
    path: Option<String>,
    folder: Option<String>,
    goal: Option<String>,
    name: Option<String>,
    engine: Option<Engine>,
    /// `crew.start_session`'s model, when the person asked for one.
    model: Option<String>,
    view: Option<View>,
    worktree: Option<String>,
    /// `crew.start_session`'s `new`: a new session, whatever is there.
    #[serde(rename = "new")]
    fresh: Option<bool>,
    task: Option<String>,
    ticket: Option<String>,
    ticket_id: Option<String>,
    to: Option<Value>,
    state: Option<TicketState>,
    reply_to: Option<String>,
    message_id: Option<String>,
    reason: Option<String>,
    /// `crew.release`: the session's work is finished.
    done: Option<bool>,
    /// `crew.close_session`: the person asked for it.
    #[serde(default)]
    person_asked: bool,
    #[serde(default)]
    options: Vec<String>,
    draft: Option<String>,
    /// A handoff's account: an account's id, or `own`.
    account: Option<String>,
    /// A permission mode, as Claude Code spells it.
    mode: Option<String>,
    /// `crew.machine_run`'s (its machine is read as the machine tools
    /// read it).
    command: Option<String>,
    cwd: Option<String>,
    timeout_secs: Option<u64>,
    /// `crew.switch_login`'s login: its id (a name is resolved to it first).
    login: Option<String>,
    /// `crew.start_session`'s pull request to review: `{repo, number}`,
    /// with its head as Desk read it once it has.
    review_of: Option<Value>,
    /// `crew.start_session`'s pull request to fix or merge: `{repo, number}`.
    pull_request: Option<Value>,
}

fn id(raw: Option<&str>, what: &str) -> Result<Uuid, String> {
    raw.ok_or_else(|| format!("Say which {what}."))?
        .trim()
        .parse()
        .map_err(|_| format!("That isn’t a {what} id from crew.overview."))
}

/// How Desk's status question to a session begins.
/// It asks for words only: what the session does stays what its last
/// instructions say (a hold its boss gave it holds), never "carry on".
pub(crate) const STATUS_QUESTION: &str = "Desk's status question, for the person (answer it in a line or two with Desk's reply tool; it changes nothing about what you do, so keep to your last instructions):";

fn text(raw: Option<String>, what: &str) -> Result<String, String> {
    raw.map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
        .ok_or_else(|| format!("Say {what}."))
}

/// The key of a ticket as typed: `acm-12` is `ACM-12`.
pub(super) fn ticket_key(raw: Option<String>) -> Result<String, String> {
    let key = text(raw, "which ticket, by its key (like ACM-12)")?;
    workforce_desk::board::parse_key(&key)
        .map(|(prefix, n)| format!("{prefix}-{n}"))
        .ok_or_else(|| format!("{key:?} isn’t a ticket’s key, like ACM-12."))
}

/// The id a resolved ticket is kept by in a suggestion.
fn ticket_id(raw: Option<String>) -> Result<Option<Uuid>, String> {
    raw.map(|r| {
        r.trim()
            .parse()
            .map_err(|_| "That isn’t a ticket id.".to_string())
    })
    .transpose()
}

/// Who `to` hands a ticket to: `{ "session": id }`, `{ "agent": id }` or
/// `{ "newSession": { "folder", "engine" } }`.
fn handout(to: Option<Value>) -> Result<Handout, String> {
    let say = || {
        "Say who gets it: { \"session\": id from crew.overview }, { \"agent\": id } or { \"newSession\": { \"folder\": path, \"engine\": optional } }.".to_string()
    };
    let to = to.ok_or_else(say)?;
    fn word(v: &Value) -> Option<&str> {
        v.as_str().map(str::trim).filter(|v| !v.is_empty())
    }
    if let Some(s) = to.get("session") {
        return Ok(Handout::Session(id(word(s), "session")?));
    }
    if let Some(a) = to.get("agent") {
        return Ok(Handout::Agent(
            word(a)
                .ok_or_else(|| "Say which agent.".to_string())?
                .into(),
        ));
    }
    if let Some(n) = to.get("newSession").or_else(|| to.get("new_session")) {
        let folder = n
            .get("folder")
            .or_else(|| n.get("path"))
            .and_then(word)
            .ok_or_else(|| "Say the project’s folder for the new session.".to_string())?;
        let engine = match n.get("engine").and_then(word) {
            Some(e) => {
                Some(Engine::parse(e).map_err(|_| format!("{e} isn’t an engine Desk knows."))?)
            }
            None => None,
        };
        // Kept as said: `""` asks for the engine's own model.
        let model = n
            .get("model")
            .and_then(Value::as_str)
            .map(|m| m.trim().to_string());
        return Ok(Handout::NewSession {
            folder: folder.into(),
            engine,
            model,
        });
    }
    Err(say())
}

/// The model a session on `engine` runs: `asked` when the person asked for
/// one (`""` being that engine's own default), else `[oversight.work]
/// model` when `engine` is the default engine, else none (that engine's own
/// default).
pub(crate) fn model_on(engine: Engine, asked: Option<&str>, o: &Oversight) -> Option<String> {
    let model = match asked {
        Some(m) => Some(m),
        None => (Engine::parse(o.work.engine.trim()).ok() == Some(engine))
            .then_some(o.work.model.as_deref())
            .flatten(),
    };
    model
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .map(str::to_string)
}

/// The pull request `v` (`{repo, number}`) names, as `field` says it.
fn pull_request(v: &Value, field: &str) -> Result<workforce_desk::plan::PrRef, String> {
    let (owner, repo) = workforce_desk::goal::github_repo(v["repo"].as_str().unwrap_or_default())
        .ok_or_else(|| {
        format!("Say the pull request as {field}: {{ repo: owner/name, number }}.")
    })?;
    let number = v["number"]
        .as_i64()
        .filter(|n| *n > 0)
        .ok_or_else(|| format!("Say the number of the pull request ({field}.number)."))?;
    Ok(workforce_desk::plan::PrRef::new(owner, repo, number))
}

/// A review's pull request as said (`{repo, number}`), at the head Desk
/// read of it and for the session whose work it is, when it has.
fn review_of(v: &Value) -> Result<workforce_desk::plan::ReviewOf, String> {
    Ok(workforce_desk::plan::ReviewOf {
        pr: pull_request(v, "review_of")?,
        head_sha: v["head_sha"].as_str().unwrap_or_default().to_string(),
        for_session: v["for_session"].as_str().and_then(|s| s.parse().ok()),
    })
}

fn blank_none(raw: Option<String>) -> Option<String> {
    raw.map(|t| t.trim().to_string()).filter(|t| !t.is_empty())
}

impl Action {
    /// The action a `crew.*` tool's input asks for.
    pub(crate) fn parse(tool: &str, input: &Value) -> Result<Self, String> {
        let i: Input = serde_json::from_value(input.clone()).map_err(|e| e.to_string())?;
        let session = || id(i.session_id.as_deref(), "session");
        Ok(match tool {
            "crew.nudge" => {
                let to = match (&i.session_id, &i.agent_id) {
                    (Some(_), _) => Target::Session(session()?),
                    (None, Some(a)) => Target::Agent(a.trim().to_string()),
                    (None, None) => return Err("Say which session or agent to nudge.".into()),
                };
                let reply_to = i
                    .reply_to
                    .as_deref()
                    .filter(|r| !r.trim().is_empty())
                    .map(|r| id(Some(r), "question (a message id from the line)"))
                    .transpose()?;
                if reply_to.is_some() && !matches!(to, Target::Session(_)) {
                    return Err(
                        "Only a session's question can be answered: say its session_id.".into(),
                    );
                }
                Self::Nudge {
                    to,
                    message: text(i.message, "what to ask")?,
                    reply_to,
                }
            }
            // Desk's status question: a message on its line like a nudge,
            // so it waits for a working session's turn to end and goes
            // through the same gate, marked so the session knows it's asked
            // to say where it is, not to change course.
            "crew.ask_session" => Self::Nudge {
                to: Target::Session(session()?),
                message: format!("{STATUS_QUESTION} {}", text(i.question, "what to ask it")?),
                reply_to: None,
            },
            "crew.escalate" => Self::Escalate {
                message: id(
                    i.message_id.as_deref(),
                    "question (a message id from the line)",
                )?,
                why: text(i.reason, "why it is the person's to answer")?,
                options: i
                    .options
                    .into_iter()
                    .map(|o| o.trim().to_string())
                    .filter(|o| !o.is_empty())
                    .take(6)
                    .collect(),
                draft: blank_none(i.draft),
            },
            "crew.approve" | "crew.deny" => {
                let session = session()?;
                let approval = id(i.approval_id.as_deref(), "approval")?;
                if tool == "crew.approve" {
                    Self::Approve { session, approval }
                } else {
                    Self::Deny { session, approval }
                }
            }
            "crew.stop" => Self::Stop {
                session: session()?,
            },
            super::closing::TOOL => Self::Close {
                session: session()?,
                asked: i.person_asked,
            },
            "crew.interrupt" => Self::Interrupt {
                session: session()?,
            },
            "crew.resume" => Self::Resume {
                session: session()?,
                prompt: blank_none(i.prompt),
            },
            "crew.restart" => Self::Restart {
                session: session()?,
                prompt: blank_none(i.prompt),
            },
            "crew.start_session" if i.review_of.is_some() && i.pull_request.is_some() => {
                return Err(
                    "Say review_of to review a pull request or pull_request to fix or merge one, not both.".into(),
                )
            }
            "crew.start_session" => Self::StartSession {
                folder: text(blank_none(i.folder).or(i.path), "the project's folder")?,
                goal: text(i.goal, "the goal")?,
                name: blank_none(i.name),
                engine: i.engine,
                // Kept as said: `""` asks for the engine's own model.
                model: i.model.map(|m| m.trim().to_string()),
                view: i.view,
                worktree: blank_none(i.worktree),
                fresh: i.fresh.unwrap_or(false),
                review_of: i.review_of.as_ref().map(review_of).transpose()?,
                pull: i
                    .pull_request
                    .as_ref()
                    .map(|v| pull_request(v, "pull_request"))
                    .transpose()?,
            },
            "crew.assign" => Self::Assign {
                agent: text(i.agent_id, "which agent")?,
                task: text(i.task, "the task")?,
            },
            "crew.assign_ticket" => Self::AssignTicket {
                ticket: ticket_key(i.ticket)?,
                id: ticket_id(i.ticket_id)?,
                text: String::new(),
                to: handout(i.to)?,
                planned: false,
            },
            "crew.move_ticket" => Self::MoveTicket {
                ticket: ticket_key(i.ticket)?,
                id: ticket_id(i.ticket_id)?,
                state: i
                    .state
                    .ok_or("Say which column: backlog, todo, doing, review, done or dropped.")?,
                was: None,
                off_external: false,
                planned: false,
            },
            "crew.take_on" => Self::TakeOn {
                session: session()?,
            },
            "crew.release" => Self::Release {
                session: session()?,
                done: i.done.unwrap_or(false),
            },
            "crew.handoff" => Self::Handoff {
                session: session()?,
                engine: i
                    .engine
                    .ok_or("Say which engine to continue in: claude or codex.")?,
                account: match blank_none(i.account).as_deref() {
                    None => None,
                    Some("own") => Some(None),
                    Some(a) => Some(Some(a.parse().map_err(|_| {
                        "That isn’t an account id; leave account out for the engine's default."
                            .to_string()
                    })?)),
                },
            },
            "crew.switch_login" => Self::SwitchLogin {
                session: session()?,
                login: i
                    .login
                    .as_deref()
                    .map(str::trim)
                    .filter(|l| !l.is_empty())
                    .ok_or("Say which login: its name or id from crew.logins.")?
                    .parse()
                    .map_err(|_| {
                        "That isn’t a login from crew.logins: give its name or id.".to_string()
                    })?,
            },
            "crew.set_mode" => Self::SetMode {
                session: session()?,
                mode: i.mode.as_deref().and_then(Mode::parse).ok_or(
                    "Say which mode: default, acceptEdits, auto, plan or bypassPermissions.",
                )?,
            },
            super::tickets::EDIT
            | super::tickets::COMMENT
            | super::tickets::LINK
            | super::tickets::DELETE => Self::ChangeTicket {
                ticket: ticket_key(i.ticket)?,
                id: ticket_id(i.ticket_id)?,
                change: Box::new(super::tickets::change_of(tool, input)?),
            },
            super::tickets::CREATE => Self::CreateTicket {
                new: Box::new(super::tickets::new_of(input)?),
            },
            super::preferences::PREFER
            | super::preferences::PREFERENCES
            | super::directives::NAME
            | super::cadence_tool::NAME => Self::Preference {
                agent: text(i.agent_id, "whose preferences")?,
                tool: tool.to_string(),
                input: input.clone(),
            },
            super::own_settings::NAME => Self::ChangeOversight {
                agent: text(i.agent_id, "whose settings")?,
                change: super::own_settings::Change::parse(input)?,
            },
            super::machines::RUN => {
                let machine = super::machines::machine_of(input)?.to_string();
                let command = text(i.command, "the command")?;
                if command.len() > super::machines::MOST_COMMAND {
                    return Err(format!(
                        "A check is at most {} bytes: put more in a session's work.",
                        super::machines::MOST_COMMAND
                    ));
                }
                if command.contains('\0') {
                    return Err("That isn't a command.".into());
                }
                if let Some(t) = i.timeout_secs {
                    if !(1..=super::machines::MOST_SECS).contains(&t) {
                        return Err(format!(
                            "A check runs for 1 to {} seconds.",
                            super::machines::MOST_SECS
                        ));
                    }
                }
                Self::MachineRun {
                    boss: text(i.agent_id, "whose check")?,
                    machine,
                    command,
                    cwd: blank_none(i.cwd),
                    timeout_secs: i.timeout_secs,
                }
            }
            other => return Err(format!("{other} is not something the overseer can do")),
        })
    }

    /// The key of the ticket it is about.
    pub(crate) fn ticket_key(&self) -> Option<&str> {
        match self {
            Self::AssignTicket { ticket, .. }
            | Self::MoveTicket { ticket, .. }
            | Self::ChangeTicket { ticket, .. } => Some(ticket),
            _ => None,
        }
    }

    /// The id of the ticket it is about, once resolved.
    pub(crate) fn ticket_id(&self) -> Option<Uuid> {
        match self {
            Self::AssignTicket { id, .. }
            | Self::MoveTicket { id, .. }
            | Self::ChangeTicket { id, .. } => *id,
            _ => None,
        }
    }

    /// Whether it deletes a ticket: never undone, so the person's yes.
    pub(crate) fn deletes_ticket(&self) -> bool {
        matches!(self, Self::ChangeTicket { change, .. } if matches!(**change, super::tickets::TicketChange::Delete))
    }

    /// Whether it starts a session.
    pub(crate) fn starts_session(&self) -> bool {
        matches!(
            self,
            Self::StartSession { .. }
                | Self::AssignTicket {
                    to: Handout::NewSession { .. },
                    ..
                }
        )
    }

    /// The action a suggestion holds.
    pub(crate) fn from_suggestion(action: &Value) -> Result<Self, String> {
        let tool = action["tool"]
            .as_str()
            .ok_or("That suggestion doesn’t say what to do.")?;
        Self::parse(tool, &action["input"])
    }

    /// What it says, as [`workforce_desk::never::said`] reads it for what
    /// no overseer does at any level.
    /// A session it starts is said by its name too, so a name it picks
    /// ("The Release") is read as what it says.
    fn said(&self) -> Cow<'_, str> {
        Cow::Borrowed(match self {
            Self::Nudge { message, .. } => message.as_str(),
            Self::Resume { prompt, .. } | Self::Restart { prompt, .. } => {
                prompt.as_deref().unwrap_or_default()
            }
            Self::StartSession {
                goal,
                name: Some(name),
                ..
            } => return Cow::Owned(format!("{goal}.\n{name}")),
            Self::StartSession { goal, .. } => goal.as_str(),
            Self::Assign { task, .. } => task.as_str(),
            // A ticket's words aren't read for what no boss does: they
            // can't act, and a brief that speaks of a deploy is no deploy.
            Self::AssignTicket { .. }
            | Self::MoveTicket { .. }
            | Self::ChangeTicket { .. }
            | Self::CreateTicket { .. }
            | Self::Approve { .. }
            | Self::Deny { .. }
            | Self::Stop { .. }
            | Self::Close { .. }
            | Self::Interrupt { .. }
            | Self::Escalate { .. }
            | Self::TakeOn { .. }
            | Self::Release { .. }
            | Self::Handoff { .. }
            | Self::SetMode { .. }
            | Self::SwitchLogin { .. }
            | Self::ChangeOversight { .. }
            | Self::Preference { .. } => "",
            Self::MachineRun { command, .. } => command.as_str(),
        })
    }
}

/// A charge refused in the words the person reads, as they are.
pub(super) fn charge_plain(e: workforce_desk::DeskError) -> String {
    match e {
        workforce_desk::DeskError::Conflict(why)
        | workforce_desk::DeskError::Invalid(why)
        | workforce_desk::DeskError::NotHeld(why)
        | workforce_desk::DeskError::AtLimit(why)
        | workforce_desk::DeskError::Running { why, .. }
        | workforce_desk::DeskError::WorktreeTaken { why, .. } => why,
        e @ (workforce_desk::DeskError::AskedAnew
        | workforce_desk::DeskError::CrossesBoss
        | workforce_desk::DeskError::TooLong { .. }) => e.to_string(),
        workforce_desk::DeskError::NotFound => "That session isn’t there any more.".into(),
        workforce_desk::DeskError::Internal(e) => {
            tracing::warn!(error = %e, "a charge failed");
            "Something went wrong on this Mac.".into()
        }
    }
}

/// What a boss may not close, as the refusal says it.
const NOT_ITS: &str =
    "a session you didn't start or weren't handed, or that is no longer yours to run";

/// What a boss's own close held open is told: the person's ask closes it.
const ASK_IT_CLOSED: &str =
    "If the person asked you to close it, close it with person_asked: true, and it closes.";

/// How long a boss's resume or restart is waited for: its turn goes on
/// past it, never held for the whole of a tool call's time.
const STARTS_WITHIN: std::time::Duration = std::time::Duration::from_secs(60);
/// How long a close waits, past Desk's own wait, for a session still
/// stopping to have closed, so it is removed as it closes.
const CLOSES_WITHIN: std::time::Duration = std::time::Duration::from_secs(30);

/// What a boss is told of a resume or restart Desk didn't finish within
/// [`STARTS_WITHIN`]: it may still be starting.
/// What a boss is told of its message the person's keystroke `k` holds,
/// at `now`: how long ago they typed, and when it goes in unless they type
/// on.
fn keystroke_said(
    k: workforce_desk::line::Keystroke,
    now: chrono::DateTime<chrono::Utc>,
) -> String {
    let ms = (k.ends - now).num_milliseconds().max(1);
    format!(
        "the person typed in its terminal {} s ago: it goes in within {} s, unless they type on",
        (now - k.at).num_seconds(),
        (ms + 999) / 1000
    )
}

fn still_starting(session: uuid::Uuid) -> String {
    tracing::warn!(%session, "a boss's resume or restart didn't finish within a minute");
    format!(
        "Desk didn't finish starting it within {} seconds; it may still be starting. Look at it \
         with crew.history in a moment before you start it again.",
        STARTS_WITHIN.as_secs()
    )
}

/// What a boss is told when Desk takes no answer to a request because it
/// was answered already, or because Claude Code's own dialog asks it now:
/// what is true and what to do, never a wait to pass on to the person.
/// `boss`, relayed from its home, clears such a dialog itself. `Err` gives
/// the error back for the usual words.
fn answer_refused(
    e: workforce_desk::DeskError,
    boss: &str,
) -> Result<String, workforce_desk::DeskError> {
    match &e {
        workforce_desk::DeskError::Conflict(why) if why == workforce_desk::ALREADY_ANSWERED => Ok(
            "Already answered (by your own decision, or by the person): nothing waits on it \
             now, so there is nothing to tell the person."
                .into(),
        ),
        workforce_desk::DeskError::Conflict(why)
            if why == workforce_desk::ASKED_IN_TERMINAL
                && super::relayed_decide::relayed_party(boss) =>
        {
            Ok(format!(
                "Not done: only its terminal's own dialog asks this one now, where no answer from \
                 Desk reaches it. To decide it still, {}.",
                super::left::CLEARS_IT
            ))
        }
        workforce_desk::DeskError::Conflict(why) if why == workforce_desk::ASKED_IN_TERMINAL => Ok(
            "Claude Code's own dialog in the session's terminal asks this one now, where no \
             answer from Desk reaches it. At Act fully, while the person isn't in control of the \
             session, Desk clears that dialog itself within seconds and has the session ask again \
             in Desk, where your decision is taken at once: nothing for you to do or to pass on. \
             Otherwise it is the person's, in their terminal."
                .into(),
        ),
        _ => Err(e),
    }
}

/// A board change refused, in the words the person reads, as they are.
pub(super) fn board_plain(e: workforce_desk::DeskError) -> String {
    match e {
        workforce_desk::DeskError::Conflict(why)
        | workforce_desk::DeskError::Invalid(why)
        | workforce_desk::DeskError::NotHeld(why)
        | workforce_desk::DeskError::AtLimit(why)
        | workforce_desk::DeskError::Running { why, .. }
        | workforce_desk::DeskError::WorktreeTaken { why, .. } => why,
        e @ (workforce_desk::DeskError::AskedAnew
        | workforce_desk::DeskError::CrossesBoss
        | workforce_desk::DeskError::TooLong { .. }) => e.to_string(),
        workforce_desk::DeskError::NotFound => "That ticket isn’t there any more.".into(),
        workforce_desk::DeskError::Internal(e) => {
            tracing::warn!(error = %e, "a board change failed");
            "Something went wrong on this Mac.".into()
        }
    }
}

/// Whether the overseer may do it now, or should suggest it instead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Gate {
    Run,
    /// Suggest it; why, for the overseer.
    Suggest(Cow<'static, str>),
    /// It may not even suggest (level `watch`).
    Refuse,
    /// It may neither do it nor suggest it; why, for the overseer.
    No(Cow<'static, str>),
}

impl CrewHub {
    /// What `level` and `[oversight.act]` let the overseer of `o`'s scope
    /// do with `action`.
    pub(crate) fn gate(&self, action: &Action, o: &Oversight) -> Gate {
        // Unbound, every crew action runs: the boss decides what its
        // sessions ask the moment they ask (`decide`), and Desk answers as
        // the boss says (`boss_decides`).
        // Its own limits are the person's at every level, unbound too: only
        // ever a card they approve.
        if let Action::ChangeOversight { .. } | Action::Preference { .. } = action {
            return Gate::Suggest(
                "your own limits are the person's to change, never yours: they approve it with one click".into(),
            );
        }
        if let Some(why) = self.left_alone(action) {
            return Gate::No(why.into());
        }
        if let Some(why) = self.denies_a_read(action) {
            return Gate::No(why.into());
        }
        // Not a card either: its yes would be refused.
        if let Action::SwitchLogin { session, login } = action {
            if let Some(why) = self.desk.switch_held(*session, *login) {
                return Gate::No(why.into());
            }
        }
        // A command on a machine: what no boss does is the person's at
        // every level, unbound too.
        if let Action::MachineRun { .. } = action {
            if o.level == Level::Watch {
                return Gate::Refuse;
            }
            if let Some(n) = self.never_said(action) {
                return Gate::Suggest(
                    format!(
                        "it {}; that is always the person's, at every level",
                        n.why()
                    )
                    .into(),
                );
            }
        }
        // Deleting a ticket can't be undone: the person's yes, but at Act
        // fully, where it is audited and Desk's own board is the person's
        // to rebuild, it runs.
        if action.deletes_ticket() && !(o.level == Level::Full && self.unbound(o)) {
            return match o.level {
                Level::Watch => Gate::Refuse,
                _ => Gate::Suggest(super::tickets::DELETE_WHY.into()),
            };
        }
        let boss = self.boss_id(o);
        if o.level != Level::Watch && self.unbound(o) {
            if let Some(held) = self.mode_hold(action, o, boss.as_deref()) {
                return held;
            }
            if let Some(not_its) = self.close_not_its(action, o, boss.as_deref()) {
                return not_its;
            }
            // The person driving a session it runs holds nothing: a plain
            // message still waits on its line while they type, as Desk
            // delivers it.
            return Gate::Run;
        }
        self.gate_as(action, o, boss.as_deref(), false)
    }

    /// Desk's own rules for a boss's stop, close or release of a session it
    /// runs, whatever its level lets it: one the person took back is left
    /// alone, and one it may not close is the person's.
    pub(crate) fn ending_rules(&self, action: &Action, o: &Oversight) -> Gate {
        if let Some(why) = self.left_alone(action) {
            return Gate::No(why.into());
        }
        let boss = self.boss_id(o);
        self.close_not_its(action, o, boss.as_deref())
            .unwrap_or(Gate::Run)
    }

    /// Closing a session `boss` neither started nor was handed, or the
    /// person took back from it: only the person closes it (Desk refuses
    /// anyone else), so it is theirs to approve, never run.
    fn close_not_its(&self, action: &Action, o: &Oversight, boss: Option<&str>) -> Option<Gate> {
        let Action::Close {
            session,
            asked: false,
        } = action
        else {
            return None;
        };
        let by = By::manager(boss.unwrap_or_default(), "", "");
        if self.desk.may_end(*session, Some(&by)) {
            return None;
        }
        Some(match o.level {
            Level::Watch => Gate::Refuse,
            _ => Gate::Suggest(
                format!("only the person closes {NOT_ITS}: they close it with one click").into(),
            ),
        })
    }

    /// A session still running in a mode that doesn't ask, set while a
    /// boss was unbound, is driven only by an unbound boss that runs it
    /// until Desk has put it back in its own mode. Denying, stopping and
    /// interrupting it make nothing happen, so they still run.
    fn mode_hold(&self, action: &Action, o: &Oversight, boss: Option<&str>) -> Option<Gate> {
        let ends = matches!(
            action,
            Action::Deny { .. }
                | Action::Stop { .. }
                | Action::Close { .. }
                | Action::Interrupt { .. }
        );
        let session = Self::session_of(action).filter(|_| !ends)?;
        let why = self
            .desk
            .boss_may_drive(session, boss.unwrap_or_default())
            .err()?;
        Some(match o.level {
            Level::Watch => Gate::Refuse,
            _ => Gate::Suggest(why.into()),
        })
    }

    /// What `level` and `[oversight.act]` let `boss` do with `action`: the
    /// boss named, never looked up by its scope, so a boss served from a
    /// grant is never taken for a local overseer of the same group.
    /// `served`: it is such a boss, whose switches are this hub's person's
    /// grant, not its own Desk settings.
    pub(crate) fn gate_as(
        &self,
        action: &Action,
        o: &Oversight,
        boss: Option<&str>,
        served: bool,
    ) -> Gate {
        if let Action::ChangeOversight { .. } | Action::Preference { .. } = action {
            return Gate::Suggest(
                "your own limits are the person's to change, never yours: they approve it with one click".into(),
            );
        }
        if let Some(why) = self.left_alone(action) {
            return Gate::No(why.into());
        }
        if let Some(why) = self.denies_a_read(action) {
            return Gate::No(why.into());
        }
        if let Some(held) = self.mode_hold(action, o, boss) {
            return held;
        }
        if let Some(not_its) = self.close_not_its(action, o, boss) {
            return not_its;
        }
        // A mode that doesn't ask is an unbound overseer's alone, but for
        // auto from one at Act that acts on its own: not even suggested, as
        // Desk refuses it from anyone else. A boss served from a grant is
        // neither.
        if let Action::SetMode { mode, .. } = action {
            let alone = *mode == Mode::Auto
                && !served
                && matches!(o.level, Level::Act | Level::Full)
                && boss.is_some_and(|b| self.acts_on_its_own_now(b));
            if !mode.asks() && !alone {
                return Gate::Refuse;
            }
        }
        // The person's ask to close one is theirs, whoever runs it and
        // whoever drives it. Carried by their own Desk (`served`: only its
        // relay carries it, once its boss there weighed their words), it
        // is done at every level, as their own End is; a boss's word alone
        // that they asked is held by its level.
        if let Action::Close { asked: true, .. } = action {
            return match (served, o.level) {
                (true, _) | (false, Level::Act | Level::Full) => Gate::Run,
                (false, Level::Suggest) => Gate::Suggest("you suggest; the person decides".into()),
                (false, Level::Watch) => Gate::Refuse,
            };
        }
        // The person's own boss on their own machine (`home/<agent>`), at
        // Act fully, is unbound there as at home ([`Self::gate`]), but for
        // taking on again what was let go.
        if served
            && o.level == Level::Full
            && boss.is_some_and(|b| workforce_desk::grant::is_home(b) && self.unbound_given(b, o))
            && !matches!(action, Action::TakeOn { session } if self.released(*session))
        {
            return Gate::Run;
        }
        // Continuing a session in another engine sends its brief to that
        // engine's vendor: the person's call, for a local boss below Act
        // fully and for a boss served from a grant at every level.
        if let Action::Handoff { .. } = action {
            return match o.level {
                Level::Watch => Gate::Refuse,
                Level::Suggest | Level::Act | Level::Full => Gate::Suggest(
                    "continuing a session in another engine is the person's call, as its brief goes to that engine's vendor".into(),
                ),
            };
        }
        // Asking the person is always allowed, and so is letting a session
        // go: the person runs it then, as before it was taken on.
        if let Action::Escalate { .. } | Action::Release { .. } = action {
            return match o.level {
                Level::Watch => Gate::Refuse,
                Level::Suggest | Level::Act | Level::Full => Gate::Run,
            };
        }
        match o.level {
            Level::Watch => return Gate::Refuse,
            Level::Suggest => return Gate::Suggest("you suggest; the person decides".into()),
            Level::Act | Level::Full => {}
        }
        if action.deletes_ticket() {
            return Gate::Suggest(super::tickets::DELETE_WHY.into());
        }
        // What no boss does at any level, said in words: in what it says,
        // and in the question it answers.
        if let Some(n) = self.never_said(action) {
            return Gate::Suggest(
                format!(
                    "it {}; that is always the person's, at every level",
                    n.why()
                )
                .into(),
            );
        }
        // Taking on a session the person runs is theirs to say, unless
        // they let it take on every one.
        if let Action::TakeOn { session } = action {
            if self.released(*session) {
                return Gate::Suggest("the person took this session back from you; offer to take it on again and they accept".into());
            }
            return match o.work.take_on {
                TakeOn::All => Gate::Run,
                TakeOn::Handed => Gate::Suggest("the person hands you the sessions you run; offer to take it on and they accept".into()),
            };
        }
        if let Some(gate) = self.gate_charged(action, o, boss, served) {
            return gate;
        }
        if let Some(why) = self.uncontained(action, &o.act, served) {
            return Gate::Suggest(why);
        }
        // What a message, an answer or a ticket's text says isn't read for
        // pushing or sending: a message can't act. What the session or
        // agent then does is judged as it does it (its approvals, Desk's
        // `judge` and never-list), so its words don't hold it here.
        // Letting go of a ticket for good is the person's, whatever else
        // they let it hand out; so is bringing back one they dropped.
        if let Action::MoveTicket { state, was, .. } = action {
            if *state == TicketState::Dropped {
                return Gate::Suggest("dropping a ticket is the person's call".into());
            }
            if *was == Some(TicketState::Dropped) {
                return Gate::Suggest(
                    "the person dropped this ticket; bringing it back is their call".into(),
                );
            }
        }
        // A ticket that has run goes back in the queue only by the person.
        if let Action::MoveTicket {
            state: TicketState::Backlog | TicketState::Todo,
            was: Some(TicketState::Doing | TicketState::Review | TicketState::Done),
            planned: true,
            ..
        } = action
        {
            return Gate::Suggest(
                "putting a ticket of the plan that has run back in the queue is the person's call"
                    .into(),
            );
        }
        if let Action::MoveTicket {
            off_external: true, ..
        } = action
        {
            if !o.act.message_terminal_sessions {
                return Gate::Suggest(Self::terminal_off(served));
            }
        }
        // Whether it runs, and the switch that would let it when it doesn't.
        let (allowed, needs) = match action {
            Action::Nudge {
                reply_to: Some(_), ..
            } => (o.act.answer_sessions, Some(switch::ANSWER_SESSIONS)),
            Action::Nudge { .. } => (o.act.nudge, Some(switch::NUDGE)),
            Action::Escalate { .. } => (true, None),
            // Judged on the machine as it runs.
            Action::MachineRun { .. } => (true, None),
            // Switched on by `message_agents`, above.
            Action::Assign { .. } => (true, None),
            // A move to another login starts it again in place, as a
            // restart does.
            Action::Resume { .. } | Action::Restart { .. } | Action::SwitchLogin { .. } => {
                (o.act.resume_restart, Some(switch::RESUME_RESTART))
            }
            Action::StartSession { .. } => (o.act.hand_out_work, Some(switch::HAND_OUT_WORK)),
            // The person's approval of its plan is the authority for its
            // tickets' sessions and moves, whatever `hand_out_work` says.
            Action::AssignTicket { planned, .. } | Action::MoveTicket { planned, .. } => {
                (*planned || o.act.hand_out_work, Some(switch::HAND_OUT_WORK))
            }
            Action::Approve { session, approval } => {
                // Codex's requests are to leave its sandbox, and what it says
                // of them isn't what runs: the person's alone.
                let codex = self.desk.view(*session).ok().is_some_and(|v| {
                    v.pending
                        .as_ref()
                        .is_some_and(|p| p.id == *approval && !p.choices.is_empty())
                });
                if codex {
                    return Gate::Suggest("Codex's requests are the person's to answer".into());
                }
                // Acting fully in its repository, answering sessions: judged
                // as for a session it runs, shipping its to allow.
                if o.act.answer_sessions && self.ships_in_for(*session, o, boss) {
                    let Some(boss) = boss else {
                        return Gate::Suggest("no overseer runs this scope now".into());
                    };
                    return match self.desk.boss_answerable(*session, *approval, boss) {
                        Ok(()) => Gate::Run,
                        Err(why) => Gate::Suggest(
                            format!("it {why}, so it's the person's to allow; tell them why")
                                .into(),
                        ),
                    };
                }
                if !o.act.read_only_approvals {
                    (false, Some(switch::READ_ONLY_APPROVALS))
                } else {
                    let view = self.desk.view(*session).ok();
                    let ok = view.as_ref().is_some_and(|v| {
                        v.pending
                            .as_ref()
                            .is_some_and(|p| p.id == *approval && read_only_in(&v.cwd, p))
                    });
                    if !ok {
                        return Gate::Suggest("only requests that just read inside the session's folder are allowed without the person".into());
                    }
                    (true, None)
                }
            }
            Action::Interrupt { .. } => (o.act.interrupt, Some(switch::INTERRUPT)),
            Action::Deny { .. } | Action::Stop { .. } => (false, None),
            // At Act fully its own close of a session it may end runs (one
            // it may not is a suggestion, above), held as every close of a
            // boss's is ([`super::closing`]); below, the closer judges its
            // own and anything else is the person's.
            Action::Close { .. } => (o.level == Level::Full, None),
            // Decided above.
            Action::TakeOn { .. } | Action::Release { .. } => (true, None),
            Action::Handoff { .. } | Action::ChangeOversight { .. } | Action::Preference { .. } => {
                (false, None)
            }
            // A ticket's words, comments and needs, and a new ticket on
            // Desk's own boards: ordinary work at Act (deleting is above).
            Action::ChangeTicket { .. } | Action::CreateTicket { .. } => (true, None),
            // At Act, only to a mode that still asks before it runs a
            // command, or to auto for one that acts on its own; any other
            // is an unbound overseer's alone, refused above.
            Action::SetMode { .. } => (o.act.set_mode, Some(switch::SET_MODE)),
        };
        match (allowed, needs) {
            (true, _) => Gate::Run,
            (false, Some(label)) => Gate::Suggest(Self::switch_off(label, served)),
            (false, None) => match action {
                Action::Close { .. } => Gate::Suggest(
                    "closing and removing a session is the person's call below Act fully: they do it with one click".into(),
                ),
                Action::Deny { .. } | Action::Stop { .. } => Gate::Suggest(
                    "denying a request or stopping a session is the person's call".into(),
                ),
                _ => Gate::Suggest("the person hasn't let you do that without asking".into()),
            },
        }
    }

    /// Whether `by` is an overseer that is unbound now.
    pub(crate) fn by_unbound(&self, by: &By) -> bool {
        by.party.kind == crew::PartyKind::Manager
            && self
                .overseer_named(&by.party.id)
                .is_some_and(|(s, o)| self.unbound_given(s.agent_id.as_str(), &o))
    }

    /// The hard limit what `action` says, or the question it answers,
    /// speaks of ([`workforce_desk::never::said`]).
    pub(crate) fn never_said(&self, action: &Action) -> Option<workforce_desk::never::Never> {
        let asked = match action {
            Action::Nudge {
                reply_to: Some(ask),
                ..
            } => self.questions.lock().get(ask).cloned(),
            _ => None,
        };
        workforce_desk::never::said(&action.said())
            .or_else(|| asked.as_deref().and_then(workforce_desk::never::said))
    }

    /// The agent id of the overseer of `o`'s scope, now.
    fn boss_id(&self, o: &Oversight) -> Option<String> {
        self.overseer_for(&o.scope)
            .map(|(s, _)| s.agent_id.as_str().to_string())
    }

    /// What the boss is told of its message `m` to session `name`, as
    /// `did` ("told", "answered"), with where it stands, read again now:
    /// in, or queued and not yet delivered with what it waits on (`rushed`,
    /// how an urgent one went, says it first); refused as stale once it was
    /// withdrawn before it went in. Never "sent" before it is in.
    async fn nudge_said(
        &self,
        name: &str,
        did: &str,
        m: &workforce_desk::line::LineMessage,
        rushed: Option<String>,
        conversing: bool,
    ) -> Result<(String, workforce_desk::line::Delivery), String> {
        use workforce_desk::line::{Delivery, Wait};
        if conversing {
            return Ok((format!("{did} {name}"), m.delivery));
        }
        let now = match self.desk.store().line_message(m.id).await {
            Ok(Some(now)) => now,
            _ => m.clone(),
        };
        if now.delivery == Delivery::Withdrawn {
            return Err(format!(
                "{} {name} moved on before it went in: decide again on where it stands now.",
                super::picture::STALE
            ));
        }
        if !now.waits() {
            let said =
                rushed.map_or_else(|| format!("{did} {name}"), |r| format!("{did} {name}; {r}"));
            return Ok((said, now.delivery));
        }
        let why = match (rushed, self.desk.line_waits(&now).await, now.delivery) {
            (Some(r), ..) => r,
            (None, Some(w), _) => match w {
                Wait::Stopped => "it is stopped and gets it when it runs again".into(),
                Wait::Working => "it gets it once its turn ends".into(),
                Wait::Dialog => "a dialog in its terminal waits on an answer: it gets it once that is answered and its turn ends".into(),
                Wait::Asking => "its turn ended asking the person something, so it gets it once they answer".into(),
                Wait::Typing => now
                    .to_session()
                    .and_then(|s| self.desk.line_keystroke(s))
                    .map_or_else(
                        || "it goes in next".into(),
                        |k| keystroke_said(k, chrono::Utc::now()),
                    ),
                Wait::Draft => "the person's draft is waiting in its prompt: it gets this once they send or clear it".into(),
                Wait::Paused => "Desk's breaker paused it: it gets it once the person lets it go on".into(),
                Wait::HeldModel => "its login is held for the model it runs on, or may run on, where a turn may be charged: it gets it once that ends, the person moves it, or it has replied on another model".into(),
                Wait::ModeEnding => "Desk starts it again in its own mode first, then it gets it".into(),
                Wait::Restarting => "Desk starts it again in the permissions it now runs in first, then it gets it".into(),
                Wait::PersonDriving => "the person is driving it, so your message waits until they stop giving it input for a little while or hand it back".into(),
                Wait::NextCall => "it reads it with its next tool call's result".into(),
                Wait::Awaited => "its call waiting on that question takes it as its answer".into(),
                Wait::Behind => "an earlier message is still on its way in, and this one goes after it".into(),
            },
            (None, None, Delivery::Handed) => "it is on its way in, not yet said to have arrived".into(),
            (None, None, _) => "it goes in next".into(),
        };
        Ok((
            format!(
                "{did} {name}: queued, not yet delivered; {why}. Wait for it, and don't send it again; crew.history with message_id {} says once it was delivered.",
                now.id
            ),
            now.delivery,
        ))
    }

    /// The session `action` is done to, when it is one.
    pub(crate) fn session_of(action: &Action) -> Option<Uuid> {
        match action {
            Action::Nudge {
                to: Target::Session(s),
                ..
            }
            | Action::Approve { session: s, .. }
            | Action::Deny { session: s, .. }
            | Action::Stop { session: s }
            | Action::Close { session: s, .. }
            | Action::Interrupt { session: s }
            | Action::Resume { session: s, .. }
            | Action::Restart { session: s, .. }
            | Action::Handoff { session: s, .. }
            | Action::SetMode { session: s, .. }
            | Action::SwitchLogin { session: s, .. } => Some(*s),
            _ => None,
        }
    }

    /// What the overseer may do, at `act`, to a session it runs: answer
    /// for it what Desk reads in full and judges safe (Desk checks again as
    /// it answers), deny, and interrupt it whatever `[oversight.act]` says
    /// of sessions it doesn't run; resuming and restarting it stay the
    /// person's; only suggest while the person drives it. `None`: the usual rules decide (a plain
    /// message waits on its line while the person drives).
    fn gate_charged(
        &self,
        action: &Action,
        o: &Oversight,
        boss: Option<&str>,
        served: bool,
    ) -> Option<Gate> {
        let session =
            Self::session_of(action).filter(|s| boss.is_some_and(|b| self.runs(*s, b)))?;
        // What it leads to must wait on the person as for any session.
        if let Some(why) = self.uncontained(action, &o.act, served) {
            return Some(Gate::Suggest(why));
        }
        let name = self.session_name(session);
        if self.desk.wheel_of(session).is_some_and(|w| w.person()) {
            return match action {
                Action::Nudge { reply_to: None, .. } => None,
                _ => Some(Gate::Suggest(
                    format!(
                        "the person is driving {name}, so I've held this for them as a suggestion"
                    )
                    .into(),
                )),
            };
        }
        match action {
            Action::Approve { approval, .. } => {
                let boss = boss.unwrap_or_default();
                Some(match self.desk.boss_answerable(session, *approval, boss) {
                    Ok(()) => Gate::Run,
                    Err(why) => Gate::Suggest(
                        format!("it {why}, so it's the person's to allow; tell them why").into(),
                    ),
                })
            }
            Action::Deny { .. } => Some(Gate::Run),
            // An answer is a message: what it leads to is judged as the
            // session does it.
            Action::Nudge {
                reply_to: Some(_), ..
            } => Some(match o.act.answer_sessions {
                true => Gate::Run,
                false => Gate::Suggest(Self::switch_off(switch::ANSWER_SESSIONS, served)),
            }),
            Action::Interrupt { .. } => Some(Gate::Run),
            // A session started again reads its settings again: changes to
            // them it made by itself are the person's to let take effect.
            // A move to another login starts it again too.
            Action::Resume { .. } | Action::Restart { .. } | Action::SwitchLogin { .. } => {
                Some(Gate::Suggest(
                    "starting it again loads whatever settings it changed; that's the person's call"
                        .into(),
                ))
            }
            _ => None,
        }
    }

    /// Why what `action` leads to might not wait on the person, unless
    /// `act` lets it: `None` when it may be done without them. An
    /// allowlist, matched in full, of what is known to be held:
    ///
    /// - What a session Desk started does next waits on its approvals, which
    ///   reach the person in Desk or in its terminal, and which the overseer
    ///   may answer only for reads inside the session's folder.
    /// - Approving is judged by what it allows ([`read_only_in`]); denying,
    ///   stopping and interrupting reach nothing.
    ///
    /// An agent's turn runs under its own permissions, which can let it act
    /// outside Desk (open a pull request, file an issue, call an API)
    /// without asking, and a session started in another terminal may have
    /// been started not to ask: messages to either wait on the person unless
    /// they switched them on (`message_agents`, `message_terminal_sessions`).
    /// Resuming or restarting a session from another terminal always does.
    pub(crate) fn uncontained(
        &self,
        action: &Action,
        act: &Act,
        served: bool,
    ) -> Option<Cow<'static, str>> {
        let started_here = |session: &Uuid| {
            self.desk
                .view(*session)
                .is_ok_and(|v| v.origin == Origin::Desk)
        };
        let held = match action {
            Action::Nudge {
                to: Target::Session(s),
                ..
            } => match self.desk.view(*s).map(|v| v.origin) {
                Ok(Origin::Desk) => true,
                Ok(Origin::External) if !act.message_terminal_sessions => {
                    return Some(Self::terminal_off(served));
                }
                Ok(Origin::External) => true,
                Err(_) => false,
            },
            Action::Resume { session: s, .. }
            | Action::Restart { session: s, .. }
            | Action::SwitchLogin { session: s, .. } => started_here(s),
            Action::StartSession { .. } => true,
            // What a ticket's session or agent is told is a message to it.
            Action::AssignTicket {
                to: Handout::Session(s),
                ..
            } => match self.desk.view(*s).map(|v| v.origin) {
                Ok(Origin::External) if !act.message_terminal_sessions => {
                    return Some(Self::terminal_off(served));
                }
                _ => true,
            },
            Action::AssignTicket {
                to: Handout::Agent(_),
                ..
            } => {
                return (!act.message_agents).then(|| Self::agents_off(served));
            }
            Action::AssignTicket {
                to: Handout::NewSession { .. },
                ..
            }
            | Action::MoveTicket { .. } => true,
            // Nothing is sent to a session or an agent.
            Action::ChangeTicket { .. } | Action::CreateTicket { .. } => true,
            Action::Approve { .. }
            | Action::Deny { .. }
            | Action::Stop { .. }
            | Action::Close { .. }
            | Action::Interrupt { .. }
            | Action::Escalate { .. }
            | Action::TakeOn { .. }
            | Action::Release { .. }
            // The session it starts waits on its approvals, as any Desk
            // starts; and it is only ever suggested.
            | Action::Handoff { .. }
            // Below unbound, only to a mode that still asks.
            | Action::SetMode { .. }
            // Only ever a card the person approves.
            | Action::ChangeOversight { .. }
            | Action::Preference { .. }
            // Judged on the machine; what it won't allow is the person's.
            | Action::MachineRun { .. } => true,
            Action::Nudge {
                to: Target::Agent(_),
                ..
            }
            | Action::Assign { .. } => {
                return (!act.message_agents).then(|| Self::agents_off(served));
            }
        };
        (!held).then_some(
            "what it leads to wouldn't wait on the person: a session Desk didn't start may not ask before it acts".into(),
        )
    }

    /// Why what the switch `label` keeps off waits on the person. A local
    /// overseer is told to name the switch to turn on in Desk; a boss served
    /// from a grant, that this hub's person hasn't granted it, or, for what
    /// a grant never gives, that it is theirs alone.
    pub(super) fn switch_off(label: &'static str, served: bool) -> Cow<'static, str> {
        if !served {
            return switch::off(label).into();
        }
        let pinned = [
            switch::MESSAGE_AGENTS,
            switch::MESSAGE_TERMINAL_SESSIONS,
            switch::SET_MODE,
        ];
        match pinned.contains(&label) {
            true => format!(
                "“{label}” is this hub's person's own and never a remote boss's, so it waits on them"
            )
            .into(),
            false => format!(
                "this hub's person hasn't granted you “{label}”, so it waits on them"
            )
            .into(),
        }
    }

    /// Why a message to an agent waits on the person while
    /// `message_agents` is off.
    fn agents_off(served: bool) -> Cow<'static, str> {
        format!(
            "an agent acts on a message under its own permissions; {}",
            Self::switch_off(switch::MESSAGE_AGENTS, served)
        )
        .into()
    }

    /// Why a message to a session started in another terminal waits on the
    /// person while `message_terminal_sessions` is off.
    fn terminal_off(served: bool) -> Cow<'static, str> {
        format!(
            "a session started in another terminal may not ask before it acts; {}",
            Self::switch_off(switch::MESSAGE_TERMINAL_SESSIONS, served)
        )
        .into()
    }

    /// Whether a boss ran `session` and it was let go: only the person
    /// hands it to a boss again. One its grant let go is any grant's that
    /// holds it next.
    fn released(&self, session: Uuid) -> bool {
        self.desk.charge_of(session).is_some_and(|c| {
            !c.live() && c.released_by != Some(workforce_desk::charge::ReleasedBy::Grant)
        })
    }

    /// Whether the person took `session` back from its boss: no boss acts
    /// on it until they hand it back ([`Self::left_alone`]).
    pub(crate) fn taken_back(&self, session: Uuid) -> bool {
        self.desk.taken_back(session)
    }

    /// Why no boss does `action`, when it is done to a session the person
    /// took back: nothing reaches it from any boss
    /// (a message, an answer, an approval, an interrupt, a ticket) until
    /// the person hands it to one again. Every boss still sees it. Taking
    /// it on again is the person's word ([`Action::TakeOn`]'s own gate).
    /// Why denying a request that only reads is no boss's, at any level: a
    /// hold stops new work, never reading (DW-755).
    fn denies_a_read(&self, action: &Action) -> Option<&'static str> {
        let Action::Deny { session, approval } = action else {
            return None;
        };
        let view = self.desk.view(*session).ok()?;
        view.pending
            .as_ref()
            .is_some_and(|p| p.id == *approval && read_only_in(&view.cwd, p))
            .then_some(READ_NOT_DENIED)
    }

    /// Why no boss acts on the session `action` is on: the person took it
    /// back. Their own ask to close it is theirs to make all the same.
    pub(crate) fn left_alone(&self, action: &Action) -> Option<String> {
        let session = match action {
            Action::AssignTicket {
                to: Handout::Session(s),
                ..
            } => Some(*s),
            Action::Close { asked: true, .. } => None,
            _ => Self::session_of(action),
        }?;
        self.taken_back(session)
            .then(|| workforce_desk::charge::left_alone(&self.session_name(session)))
    }

    pub(super) fn session_name(&self, id: Uuid) -> String {
        self.desk
            .view(id)
            .map(|v| v.label().to_string())
            .unwrap_or_else(|_| "that session".into())
    }

    /// What the person calls one of their logins.
    pub(super) fn login_name(&self, id: Uuid) -> String {
        self.desk
            .accounts()
            .into_iter()
            .find(|a| a.id == id)
            .map(|a| a.name)
            .unwrap_or_else(|| "that login".into())
    }

    fn agent_name(&self, id: &str) -> String {
        self.party_of_agent(id)
            .map(|p| p.name)
            .unwrap_or_else(|| crew::shown_name(id, None, false))
    }

    /// What the action is about.
    pub(crate) fn subject_of(&self, action: &Action) -> Option<Party> {
        match action {
            Action::Nudge {
                to: Target::Agent(a),
                ..
            }
            | Action::Assign { agent: a, .. } => self.party_of_agent(a),
            Action::AssignTicket {
                to: Handout::Agent(a),
                ..
            } => self.party_of_agent(a),
            Action::AssignTicket {
                to: Handout::Session(s),
                ..
            } => self.desk.view(*s).ok().map(|v| Party::session(&v)),
            Action::StartSession { .. }
            | Action::AssignTicket {
                to: Handout::NewSession { .. },
                ..
            }
            | Action::MoveTicket { .. }
            | Action::ChangeTicket { .. }
            | Action::CreateTicket { .. }
            | Action::Escalate { .. }
            | Action::MachineRun { .. } => None,
            Action::ChangeOversight { agent, .. } | Action::Preference { agent, .. } => {
                self.party_of_agent(agent)
            }
            Action::Nudge {
                to: Target::Session(s),
                ..
            }
            | Action::Approve { session: s, .. }
            | Action::Deny { session: s, .. }
            | Action::Stop { session: s }
            | Action::Close { session: s, .. }
            | Action::Interrupt { session: s }
            | Action::Resume { session: s, .. }
            | Action::Restart { session: s, .. }
            | Action::TakeOn { session: s }
            | Action::Release { session: s, .. }
            | Action::Handoff { session: s, .. }
            | Action::SetMode { session: s, .. }
            | Action::SwitchLogin { session: s, .. } => {
                self.desk.view(*s).ok().map(|v| Party::session(&v))
            }
        }
    }

    /// What the person is to read before they say yes to `action`: that what
    /// it runs may be charged ([`workforce_desk::Desk::MAY_CHARGE`]).
    fn charge_warning(&self, action: &Action) -> Option<String> {
        match action {
            Action::Handoff {
                session,
                engine,
                account,
            } => self.desk.handoff_may_charge(*session, *engine, *account),
            // On the engine and model filled in by [`Self::as_it_starts`].
            Action::StartSession {
                engine: Some(engine),
                model,
                ..
            }
            | Action::AssignTicket {
                to:
                    Handout::NewSession {
                        engine: Some(engine),
                        model,
                        ..
                    },
                ..
            } => {
                let model = model.as_deref().map(str::trim).filter(|m| !m.is_empty());
                self.desk.start_may_charge(*engine, None, model)
            }
            Action::SwitchLogin { session, login } => self.desk.switch_may_charge(*session, *login),
            _ => None,
        }
    }

    /// `action` with the engine and model the session it starts runs on
    /// filled in, for the boss `by` acts for: what [`Self::charge_warning`]
    /// goes by. As it is where it starts none, or can't.
    pub(super) async fn as_it_starts(&self, action: &Action, by: &By) -> Action {
        let mut starts = action.clone();
        if !matches!(
            &starts,
            Action::StartSession { .. }
                | Action::AssignTicket {
                    to: Handout::NewSession { .. },
                    ..
                }
        ) {
            return starts;
        }
        // A plan's ticket runs as its plan says.
        if self.resolve_ticket(&mut starts, None, None).await.is_err() {
            return action.clone();
        }
        let Some((_, o)) = self.boss_for(by).await else {
            return starts;
        };
        if let Action::StartSession { engine, model, .. }
        | Action::AssignTicket {
            to: Handout::NewSession { engine, model, .. },
            ..
        } = &mut starts
        {
            if let Ok((runs, on)) = self.runs_on(*engine, model.as_deref(), &o) {
                *engine = Some(runs);
                *model = Some(on.unwrap_or_default());
            }
        }
        starts
    }

    /// Refuses the person's yes to a card that `said` nothing of a charge
    /// `action` may bring now: they didn't agree to that.
    pub(super) fn said_what_it_may_cost(&self, action: &Action, said: &str) -> Result<(), String> {
        unsaid_charge(self.charge_warning(action), said)
    }

    /// The action in plain words, naming who it is for: a suggestion's text.
    pub(crate) fn describe(&self, action: &Action) -> String {
        let request = |s: &Uuid| {
            self.desk
                .view(*s)
                .ok()
                .and_then(|v| v.pending)
                .map(|p| {
                    let what = crew::approval_summary(&p.tool, &p.detail);
                    what.trim_end_matches('?').to_string()
                })
                .unwrap_or_else(|| "go ahead".into())
        };
        let warned = || {
            self.charge_warning(action)
                .map(|said| format!(" {said}"))
                .unwrap_or_default()
        };
        // The same, after words that end no sentence.
        let then_warned = || match self.charge_warning(action) {
            Some(said) => format!(". {said}"),
            None => String::new(),
        };
        match action {
            Action::Nudge {
                to: Target::Session(s),
                message,
                reply_to: None,
            } => format!(
                "Ask {}: “{}”",
                self.session_name(*s),
                crew::clip(message, 200)
            ),
            Action::Nudge {
                to: Target::Session(s),
                message,
                reply_to: Some(_),
            } => format!(
                "Answer {}: “{}”",
                self.session_name(*s),
                crew::clip(message, 200)
            ),
            Action::Nudge {
                to: Target::Agent(a),
                message,
                ..
            } => format!("Ask {}: “{}”", self.agent_name(a), crew::clip(message, 200)),
            Action::Escalate { why, .. } => {
                format!(
                    "Give the person a session's question: {}",
                    crew::clip(why, 200)
                )
            }
            Action::Approve { session, .. } => format!(
                "Allow {}: {}",
                self.session_name(*session),
                request(session)
            ),
            Action::Deny { session, .. } => {
                format!("Deny {}: {}", self.session_name(*session), request(session))
            }
            Action::Stop { session } => format!("Stop {}", self.session_name(*session)),
            Action::Close { session, .. } => format!(
                "Close and remove {}: its work is done (its conversation stays on this Mac)",
                self.session_name(*session)
            ),
            Action::Interrupt { session } => {
                format!("Interrupt {}", self.session_name(*session))
            }
            Action::Resume { session, prompt } => match prompt {
                Some(p) => format!(
                    "Resume {} with “{}”",
                    self.session_name(*session),
                    crew::clip(p, 200)
                ),
                None => format!("Resume {}", self.session_name(*session)),
            },
            Action::Restart { session, prompt } => match prompt {
                Some(p) => format!(
                    "Restart {} with “{}”",
                    self.session_name(*session),
                    crew::clip(p, 200)
                ),
                None => format!("Restart {}", self.session_name(*session)),
            },
            Action::StartSession { folder, goal, .. } => {
                format!(
                    "Start a session in {folder} to {}{}",
                    crew::clip(goal, 200),
                    then_warned()
                )
            }
            Action::Assign { agent, task } => {
                format!(
                    "Give {} this: “{}”",
                    self.agent_name(agent),
                    crew::clip(task, 200)
                )
            }
            Action::AssignTicket { ticket, to, .. } => match to {
                Handout::Session(s) => format!("Give {ticket} to {}", self.session_name(*s)),
                Handout::Agent(a) => format!("Give {ticket} to {}", self.agent_name(a)),
                Handout::NewSession { folder, .. } => {
                    format!("Start a session in {folder} for {ticket}{}", then_warned())
                }
            },
            Action::MoveTicket { ticket, state, .. } => {
                format!("Move {ticket} to {}", state.title())
            }
            Action::ChangeTicket { ticket, change, .. } => super::tickets::describe(ticket, change),
            Action::CreateTicket { new } => format!(
                "Make a ticket{}: “{}”",
                new.board
                    .as_deref()
                    .map(|b| format!(" on {b}"))
                    .unwrap_or_default(),
                crew::clip(&new.title, 120)
            ),
            Action::TakeOn { session } => {
                format!("Run {} for you", self.session_name(*session))
            }
            Action::Release { session, .. } => {
                format!("Let {} go: you run it", self.session_name(*session))
            }
            Action::Handoff {
                session, engine, ..
            } => format!(
                "Continue {} in {}? {}{}",
                self.session_name(*session),
                engine.title(),
                workforce_desk::handoff::egress(*engine),
                warned()
            ),
            Action::SetMode { session, mode } => format!(
                "Put {} in {} mode",
                self.session_name(*session),
                mode.title()
            ),
            Action::SwitchLogin { session, login } => format!(
                "Move {} to the login {}, its conversation kept{}{}",
                self.session_name(*session),
                self.login_name(*login),
                match self.charge_warning(action) {
                    Some(_) => ".",
                    None => "",
                },
                warned()
            ),
            Action::ChangeOversight { agent, change } => {
                let mut said = change.describe();
                if let Some(first) = said.get(..1) {
                    said = first.to_uppercase() + &said[1..];
                }
                format!(
                    "{said}, in {}'s own oversight settings. Only you can change them.",
                    self.agent_name(agent)
                )
            }
            Action::Preference { tool, input, .. } => super::preferences::card_said(tool, input),
            Action::MachineRun {
                machine,
                command,
                cwd,
                ..
            } => format!(
                // All of it, nothing hidden: the person runs what they read.
                "Run on {machine}{}: {}",
                cwd.as_deref()
                    .map(|c| format!(" in {c}"))
                    .unwrap_or_default(),
                super::machines::code(command)
            ),
        }
    }

    /// Does `action` as `by`. What happened, or what went wrong in plain
    /// words. A boss's is recorded in its decision log as it is done, with
    /// how it is undone; an answer to a session's question is said in its
    /// DM from that row. Recording never stops the action.
    /// `action` as it is sent: a reply to what is no question (a session's
    /// report, or Desk's status question) is a message like any other, so
    /// every gate of one applies to it; and one citing what isn't on the
    /// named session's line is refused, never sent to another through it.
    pub(crate) async fn as_sent(&self, action: &Action) -> Result<Action, String> {
        let Action::Nudge {
            to: Target::Session(s),
            message,
            reply_to: Some(id),
        } = action
        else {
            return Ok(action.clone());
        };
        let cited = self
            .desk
            .store()
            .line_message(*id)
            .await
            .map_err(|e| format!("Desk couldn't read that message: {e}"))?;
        let on_its_line = |m: &workforce_desk::line::LineMessage| {
            m.from_session() == Some(*s) || m.to_session() == Some(*s)
        };
        match cited.filter(on_its_line) {
            None => Err(format!(
                "Not sent: message {id} isn't on {}'s line. Answer a question with the id the question came with.",
                self.session_name(*s)
            )),
            // A question the person set aside reaches the session no more.
            Some(m) if m.asked == Some(workforce_desk::line::Asked::Dismissed) => Err(format!(
                "Not sent: the person set that question of {}'s aside. Tell them what you'd do instead.",
                self.session_name(*s)
            )),
            // A question still waiting is answered.
            Some(m)
                if m.kind == workforce_desk::line::LineKind::Ask
                    && matches!(
                        m.asked,
                        Some(workforce_desk::line::Asked::Open | workforce_desk::line::Asked::Escalated)
                    ) =>
            {
                Ok(action.clone())
            }
            // Anything else (a report, Desk's status question, a question
            // answered or gone ahead since) is replied to with a message.
            Some(_) => Ok(Action::Nudge {
                to: Target::Session(*s),
                message: message.clone(),
                reply_to: None,
            }),
        }
    }

    pub(crate) async fn perform(&self, action: &Action, by: By) -> Result<String, String> {
        // Boxed: its future is large, and is awaited from deep in a turn.
        Box::pin(self.perform_with(action, by, &super::assignments::Order::default())).await
    }

    /// [`Self::perform`], with what the boss's tool said of its `order`:
    /// the job it hands out, kept as an assignment
    /// ([`super::assignments`]) reserved before it is sent.
    pub(crate) async fn perform_with(
        &self,
        action: &Action,
        by: By,
        order: &super::assignments::Order,
    ) -> Result<String, String> {
        Box::pin(self.perform_judged(action, by, order))
            .await
            .map_err(String::from)
    }

    /// [`Self::perform_with`], refused with its kind
    /// ([`super::refusal`]): what acts on a refusal by itself, rather than
    /// handing its words to a boss's turn, reads this.
    pub(crate) async fn perform_judged(
        &self,
        action: &Action,
        by: By,
        order: &super::assignments::Order,
    ) -> Result<String, Refused> {
        let to = Self::lane_of(action, &by).map(|s| (by.party.id.clone(), s));
        let done = Box::pin(self.perform_typed(action, by, order))
            .await
            .map(|p| p.said);
        // What became of a boss's step for a session whose refused next
        // step its full turn has (`super::idle`).
        if let Some((boss, s)) = to {
            self.step_went(&boss, s, done.as_ref().map(|_| ()));
        }
        done
    }

    /// [`Self::perform_judged`] for a boss that runs as one conversation
    /// (`order.conversing`): with the line message it sent, which its tool
    /// reads the delivery of.
    pub(crate) async fn perform_conversing(
        &self,
        action: &Action,
        by: By,
        order: &super::assignments::Order,
    ) -> Result<Performed, Refused> {
        Box::pin(self.perform_typed(action, by, order)).await
    }

    async fn perform_typed(
        &self,
        action: &Action,
        by: By,
        order: &super::assignments::Order,
    ) -> Result<Performed, Refused> {
        // A held order going out that isn't sent after all holds nothing.
        let unheld = |why: &str| {
            let why = why.to_string();
            async move {
                if let Some(id) = order.released {
                    let _ = self
                        .desk
                        .store()
                        .assignment_close(
                            id,
                            workforce_desk::assignment::AssignmentState::Failed,
                            "desk",
                            &crew::one_line(&why, 300),
                        )
                        .await;
                }
            }
        };
        let sent = match self.as_sent(action).await {
            Ok(sent) => sent,
            Err(e) => {
                unheld(&e).await;
                return Err(Refused::other(e));
            }
        };
        if &sent != action {
            // The body again, not `perform_judged`: what became of this
            // step is said once, by the call that took it.
            return Box::pin(self.perform_typed(&sent, by, order)).await;
        }
        // At Act fully (in force) only budget, audit and Stop hold a boss
        // back: what a guard below would refuse goes all the same, and the
        // boss is told what it would have said, as a note in its result.
        let unbound = self.by_unbound(&by);
        let mut notes: Vec<String> = Vec::new();
        // R5: a boss allows no irreversible request on a job another
        // session holds, as irreversible, whichever path it came by.
        if let (crew::PartyKind::Manager, Action::Approve { session, approval }, false) =
            (by.party.kind, action, order.conversing)
        {
            let pending = self
                .desk
                .view(*session)
                .ok()
                .and_then(|v| v.pending)
                .filter(|p| p.id == *approval);
            if let Some(p) = pending {
                if let Some(conflict) = Box::pin(self.request_conflict(
                    &by.party.id,
                    *session,
                    &p,
                    // Relayed from the home: its jobs came with it, or
                    // the request is the person's.
                    match order.unrecorded {
                        true => order.held_elsewhere.as_deref(),
                        false => Some(&[]),
                    },
                ))
                .await
                {
                    if !unbound {
                        return Err(Refused::other(format!(
                            "Not allowed: {conflict}. It's the person's to answer."
                        )));
                    }
                    notes.push(format!("{conflict}; allowed all the same at Act fully"));
                }
            }
        }
        // A session the person took back gets nothing from any boss,
        // whichever path its action came by.
        if by.party.kind == crew::PartyKind::Manager {
            if let Some(why) = self.left_alone(action) {
                unheld(&why).await;
                return Err(Refused::new(Refusal::TakenBack, why));
            }
        }
        // A boss's message to a session goes through the session's lane,
        // checked against the picture as it is now (`super::picture`).
        let lane = Self::lane_of(action, &by);
        let _lane = match lane {
            Some(s) => Some(self.lane(s).await),
            None => None,
        };
        if let Some(s) = lane.filter(|_| !order.conversing) {
            match self.check_at_send(action, &by.party.id, s, unbound).await {
                Ok(Some(said)) => {
                    unheld(&said).await;
                    return Ok(Performed::said(said));
                }
                Err(why) => {
                    unheld(&why).await;
                    return Err(Refused::new(Refusal::Stale, why));
                }
                Ok(None) => {}
            }
        }
        // The same instruction to the same session again, soon after: said
        // once, no second message on its line, no second decision. Unbound,
        // the boss's word goes as it gives it.
        let told = match self.tell_once(action, &by) {
            _ if unbound || order.conversing => None,
            Ok(told) => told,
            Err(at) => {
                unheld("it was said already").await;
                let tz = self.desk.timezone();
                let name = match action {
                    Action::Nudge {
                        to: Target::Session(s),
                        ..
                    } => self.session_name(*s),
                    _ => "it".into(),
                };
                return Ok(Performed::said(format!(
                "already told {name} that at {}; not sent again. Say something new, or wait for its answer",
                at.with_timezone(&tz).format("%H:%M")
            )));
            }
        };
        // Who holds which job: reserved before it is sent, or refused.
        let reserved = match Box::pin(self.assign_before(action, &by, order)).await {
            Ok(super::assignments::Before::Send(r)) => Some(r),
            Ok(super::assignments::Before::Not) => None,
            Ok(super::assignments::Before::Held(said)) => {
                if let Some(t) = told {
                    self.untell(t);
                }
                return Ok(Performed::said(said));
            }
            // Unbound, a job the guard would hold back goes unrecorded:
            // who holds a job is still kept wherever one is declared, and
            // only what it would have refused goes without a record. What
            // Desk failed to keep, or the same job's order already gone in
            // meanwhile, still holds it back.
            Err(why) if unbound && why.guard => {
                tracing::info!(boss = %by.party.id, kind = ?why.kind, "an unbound boss's order the job guard would refuse goes all the same");
                notes.push(why.why.clone());
                None
            }
            Err(why) => {
                if let Some(t) = told {
                    self.untell(t);
                }
                return Err(why);
            }
        };
        let guarded = reserved
            .as_ref()
            .and_then(|r| r.guard.as_deref())
            .and_then(|g| super::assignments::guarded(action, g));
        let action = guarded.as_ref().unwrap_or(action);
        let before = self.before(action);
        let who = by.clone();
        let mut done = Done::default();
        let performed = self.perform_as(action, by, &mut done, order).await;
        if let Some(r) = &reserved {
            Box::pin(self.assign_after(
                r,
                &who,
                done.line.map(|(id, _)| id),
                done.started,
                performed.is_ok() || done.started.is_some(),
            ))
            .await;
        }
        let said = match performed {
            Ok(said) => {
                // Sent: in the picture before anything else is decided.
                if who.party.kind == crew::PartyKind::Manager {
                    match action {
                        Action::Nudge {
                            to: Target::Session(s),
                            message,
                            ..
                        } => self.picture_instruction(
                            &who.party.id,
                            *s,
                            message,
                            self.current_turn(),
                        ),
                        // A ticket handed to a session is an instruction too.
                        Action::AssignTicket {
                            ticket,
                            to: Handout::Session(s),
                            ..
                        } => self.picture_instruction(
                            &who.party.id,
                            *s,
                            &format!("Ticket {ticket} is yours to work on."),
                            self.current_turn(),
                        ),
                        _ => {}
                    }
                } else if who.party.kind == crew::PartyKind::You {
                    // The person approved a suggestion: their word to the
                    // session, for every boss of it.
                    // (An answer of theirs is recorded as it is given.)
                    let theirs = match action {
                        Action::Nudge {
                            to: Target::Session(s),
                            message,
                            reply_to: None,
                        } => Some((*s, message.clone())),
                        Action::AssignTicket {
                            ticket,
                            to: Handout::Session(s),
                            ..
                        } => Some((*s, format!("Ticket {ticket} is yours to work on."))),
                        _ => None,
                    };
                    if let Some((s, text)) = theirs {
                        self.desk.picture_note(
                            workforce_desk::picture::Note::new(
                                workforce_desk::picture::What::PersonSaid,
                                text,
                            )
                            .session(s),
                        );
                    }
                }
                said
            }
            Err(e) => {
                // Not sent after all: it may be said again.
                if let Some(t) = told {
                    self.untell(t);
                }
                return Err(Refused {
                    started: done.started,
                    ..Refused::other(e)
                });
            }
        };
        self.after_action(action, &who, &done).await;
        if let Some(d) = Box::pin(self.record_action(action, &who, &said, &done, &before)).await {
            // An answer it gave a session, and what a call of its own beside
            // the person's conversation with it said to a session, is said
            // at once, unless the composer is on: then it is an "I decided"
            // line of the next update.
            let composed = self
                .overseer_named(&d.boss)
                .is_some_and(|(_, o)| o.updates.enabled);
            let answered = matches!(
                action,
                Action::Nudge {
                    reply_to: Some(_),
                    ..
                }
            );
            let called = matches!(who.party.turn, Some(crew::Turn::Call { .. }))
                && (matches!(action, Action::Nudge { .. })
                    || before.plan.is_some()
                    || before.question.is_some());
            if !composed && (answered || called) {
                self.post_decision(&d).await;
            }
        }
        Ok(Performed {
            said: with_notes(said, &notes),
            line: done.line.map(|(id, _)| id),
            started: done.started,
        })
    }

    /// Keeps that a boss (`by`) tells `action`'s session this on its line
    /// now, or, when it told it the same within [`TOLD_AGAIN`] and the
    /// session hasn't replied since, when it did. Checked and kept under one
    /// lock, so two calls at once send it once. None: not such a message.
    #[allow(clippy::type_complexity)]
    fn tell_once(
        &self,
        action: &Action,
        by: &By,
    ) -> Result<
        Option<((String, Uuid), chrono::DateTime<chrono::Utc>)>,
        chrono::DateTime<chrono::Utc>,
    > {
        let Some((s, text)) = told_line(action, by) else {
            return Ok(None);
        };
        // A reply since is the session moving on: the same words to it
        // again ("Carry on.") are fair.
        let reply = self.desk.view(s).ok().and_then(|v| v.last_reply);
        let now = chrono::Utc::now();
        let key = (by.party.id.clone(), s);
        let mut all = self.told_lines.lock();
        // Only what is recent is kept.
        all.retain(|_, v| {
            v.retain(|t| now - t.at < TOLD_AGAIN);
            !v.is_empty()
        });
        if let Some(t) = all
            .get(&key)
            .and_then(|v| v.iter().rev().find(|t| t.text == text && t.reply == reply))
        {
            return Err(t.at);
        }
        all.entry(key.clone()).or_default().push(super::ToldLine {
            text,
            at: now,
            reply,
        });
        Ok(Some((key, now)))
    }

    /// Forgets every line [`Self::tell_once`] kept that `boss` told
    /// `session`: the person undid one, so it may be said again.
    pub(super) fn forget_told(&self, boss: &str, session: Uuid) {
        self.told_lines.lock().remove(&(boss.to_string(), session));
    }

    /// Forgets a line [`Self::tell_once`] kept that wasn't sent after all.
    fn untell(&self, (key, at): ((String, Uuid), chrono::DateTime<chrono::Utc>)) {
        let mut all = self.told_lines.lock();
        if let Some(v) = all.get_mut(&key) {
            v.retain(|t| t.at != at);
            if v.is_empty() {
                all.remove(&key);
            }
        }
    }

    /// [`Self::perform`]'s work: what it left behind that an undo needs
    /// goes in `done`.
    async fn perform_as(
        &self,
        action: &Action,
        by: By,
        done: &mut Done,
        order: &super::assignments::Order,
    ) -> Result<String, String> {
        let plain = |e: workforce_desk::DeskError| match e {
            workforce_desk::DeskError::NotFound => "That session isn’t there any more.".to_string(),
            workforce_desk::DeskError::Internal(e) => {
                tracing::warn!(error = %e, "a crew action failed");
                "Something went wrong on this Mac.".to_string()
            }
            other => {
                let s = other.to_string();
                let mut c = s.chars();
                c.next()
                    .map(|f| f.to_uppercase().chain(c).collect::<String>() + ".")
                    .unwrap_or(s)
            }
        };
        let d = &self.desk;
        match action {
            // Only by the person, accepting it: their word runs it as
            // said. One whose boss was turned to Watch since isn't run:
            // the courier sends nothing for a watching boss, and the person
            // runs it there themselves. The boss's own runs go through
            // `machine_run_tool`.
            Action::MachineRun { .. } => {
                if by.party.kind != crew::PartyKind::You {
                    return Err("A boss runs a check with crew.machine_run.".into());
                }
                let got =
                    apart(|| self.machine_run(action, Some(super::machines::Unjudged::Person), by))
                        .await?;
                let line = super::machines::ran_line(&got);
                match got["outcome"].as_str() {
                    // What it said, for the person who ran it.
                    Some("ran") => Ok(format!("Ran it: {line}")),
                    // Sent, and maybe run: done with, so a second yes
                    // doesn't run it again.
                    Some(super::machines::UNKNOWN) => Ok(got["why"]
                        .as_str()
                        .unwrap_or("Sent, but no answer came back: it may have run.")
                        .to_string()),
                    _ => Err(format!("It didn't run: {line}")),
                }
            }
            Action::Preference { agent, tool, input } => {
                if by.party.kind != crew::PartyKind::You {
                    return Err("Only the person changes their preferences and directives.".into());
                }
                let (service, oversight) = self.overseer_named(agent).ok_or(
                    "That boss no longer oversees the crew, so its preferences can't change.",
                )?;
                let b = super::tools::Bound {
                    seen: self.desk.seen_by(&oversight.scope),
                    service,
                    oversight,
                    turn: crew::Turn::Main,
                };
                let done = match tool.as_str() {
                    super::directives::NAME => apart(|| self.directives_tool(&b, input)).await,
                    super::cadence_tool::NAME if b.oversight.runtime == Runtime::Conversation => {
                        let c = self
                            .conversing_boss(agent)
                            .await
                            .ok()
                            .flatten()
                            .map(|(_, c)| c);
                        apart(|| self.updates_changed(&b, c.as_ref(), input, SetBy::Desk)).await
                    }
                    super::cadence_tool::NAME => {
                        let changes = super::cadence_tool::changes(input)?;
                        apart(|| self.with_needs_from(input, || self.keep_cadence(&b, &changes)))
                            .await
                    }
                    _ => apart(|| self.preferences_tool(tool, &b, input)).await,
                }?;
                Ok(format!("done: {done}"))
            }
            Action::ChangeOversight { agent, change } => {
                // The person, saying yes to the card: never the overseer,
                // whatever path an action takes.
                if by.party.kind != crew::PartyKind::You {
                    return Err("Only the person changes an overseer's own settings.".into());
                }
                let done = apart(|| self.change_own_oversight(agent, change)).await?;
                let mut b = by;
                b.reason = b.reason.or(Some("Approved in Desk.".into()));
                self.desk.note(b.event(
                    Kind::Approved,
                    self.party_of_agent(agent),
                    format!("changed {done}"),
                ));
                Ok(format!("changed {done}"))
            }
            Action::Nudge {
                to: Target::Session(s),
                message,
                reply_to,
            } => {
                let name = self.session_name(*s);
                // A boss's words go in as the person's once they say yes.
                let accepted = by.party.kind == crew::PartyKind::You && by.suggestion_id.is_some();
                let words = accepted.then_some(Giver::Agent);
                let sender = match by.party.kind {
                    crew::PartyKind::Manager => workforce_desk::LineSender::Overseer(by),
                    // The person, saying yes to a suggestion.
                    crew::PartyKind::You => workforce_desk::LineSender::Person,
                    crew::PartyKind::Agent | crew::PartyKind::Session | crew::PartyKind::Desk => {
                        return Err(
                            "Only the overseer or the person writes on a session's line.".into(),
                        )
                    }
                };
                let line = |e: workforce_desk::LineError| match e {
                    workforce_desk::LineError::Refused(r) => r.to_string(),
                    workforce_desk::LineError::Desk(e) => plain(e),
                };
                match (reply_to, order.answers) {
                    (Some(ask), _) => {
                        let sender = sender.in_words_of(words);
                        let answer = apart(|| d.line_answer(*ask, sender, message.clone()))
                            .await
                            .map_err(line)?;
                        done.line = Some((answer.id, answer.delivery));
                        let (said, delivery) = apart(|| {
                            self.nudge_said(&name, "answered", &answer, None, order.conversing)
                        })
                        .await?;
                        done.line = Some((answer.id, delivery));
                        Ok(said)
                    }
                    // The answer to the question a turn ended on: refused as
                    // stale once it asks something else, never sent as a
                    // plain message in its place.
                    (None, Some(turn)) => {
                        let answered = apart(|| {
                            d.line_send_with(
                                sender.in_words_of(words),
                                workforce_desk::line::Send::Answer {
                                    to: *s,
                                    text: message.clone(),
                                    turn,
                                },
                                None,
                            )
                        })
                        .await;
                        let (answer, _) = match answered {
                            Err(workforce_desk::LineError::Refused(
                                workforce_desk::line::Refusal::Passed,
                            )) => {
                                return Err(format!(
                                "{} {name} asks something else now: decide again on what it asks.",
                                super::picture::STALE
                            ))
                            }
                            answered => answered.map_err(line)?,
                        };
                        let (said, delivery) = apart(|| {
                            self.nudge_said(&name, "answered", &answer, None, order.conversing)
                        })
                        .await?;
                        done.line = Some((answer.id, delivery));
                        Ok(said)
                    }
                    // On its line: it gets it once its turn ends, never typed
                    // in over what it is doing (Interrupt is for that); a
                    // boss's urgent one, with its next tool call's result.
                    (None, None) => {
                        let urgency = super::urgent::of(order, &sender);
                        let (told, rushed) = apart(|| {
                            d.line_send_with(
                                sender.in_words_of(words),
                                workforce_desk::line::Send::Tell {
                                    to: workforce_desk::line::Target::Session(*s),
                                    text: message.clone(),
                                    when: workforce_desk::line::When::Queue,
                                },
                                urgency,
                            )
                        })
                        .await
                        .map_err(line)?;
                        done.line = Some((told.id, told.delivery));
                        let rushed = rushed.and_then(workforce_desk::line::Rushed::said);
                        let (said, delivery) = apart(|| {
                            self.nudge_said(&name, "told", &told, rushed, order.conversing)
                        })
                        .await?;
                        done.line = Some((told.id, delivery));
                        Ok(said)
                    }
                }
            }
            Action::Escalate {
                message,
                why,
                options,
                draft,
            } => {
                apart(|| self.escalate(*message, &by, why, options.clone(), draft.clone())).await?;
                Ok("gave the question to the person".into())
            }
            Action::Nudge {
                to: Target::Agent(a),
                message,
                ..
            } => {
                apart(|| self.message_agent(a, message, by, Kind::Nudged, !order.conversing)).await
            }
            Action::Assign { agent, task } => {
                apart(|| self.message_agent(agent, task, by, Kind::Assigned, !order.conversing))
                    .await
            }
            Action::Approve { session, approval } => {
                use workforce_desk::model::Decision;
                let offered = d
                    .view(*session)
                    .ok()
                    .and_then(|v| v.pending)
                    .filter(|p| p.id == *approval)
                    .is_some_and(|p| p.choices.contains(&Decision::AllowForSession));
                let decision = match (order.always, offered) {
                    (true, true) => Decision::AllowForSession,
                    _ => Decision::Allow,
                };
                let judged = self.phone_judged(&by.party.id, *session, *approval)?;
                let boss = by.party.id.clone();
                let v = d
                    .decide_judged(*session, *approval, decision, Some(by), judged.as_ref())
                    .map_err(|e| answer_refused(e, &boss).unwrap_or_else(plain))?;
                Ok(match (order.always, offered) {
                    (true, true) => format!("allowed {} and what is like it for the rest of the session", v.label()),
                    (true, false) => format!("allowed {} this once: its engine doesn't offer allowing what is like it for the rest of the session", v.label()),
                    _ => format!("allowed {}", v.label()),
                })
            }
            Action::Deny { session, approval } => {
                use workforce_desk::model::Decision;
                // Codex may offer only to cancel its turn.
                let offered = d
                    .view(*session)
                    .ok()
                    .and_then(|v| v.pending)
                    .filter(|p| p.id == *approval)
                    .map(|p| p.choices)
                    .unwrap_or_default();
                let decision = match offered.is_empty() || offered.contains(&Decision::Deny) {
                    true => Decision::Deny,
                    false => Decision::Cancel,
                };
                let boss = by.party.id.clone();
                let v = d
                    .decide(*session, *approval, decision, Some(by))
                    .map_err(|e| answer_refused(e, &boss).unwrap_or_else(plain))?;
                Ok(format!("denied {}", v.label()))
            }
            Action::Stop { session } => {
                // The shell a tracked session runs in is the person's.
                if d.view(*session).is_ok_and(|v| v.terminal_id.is_some()) {
                    return Err("That session runs in the person's own Desk terminal, so it can't be stopped; crew.interrupt ends its turn and leaves the shell theirs.".into());
                }
                let v = d.stop(*session, Some(by)).map_err(plain)?;
                Ok(format!("stopped {}", v.label()))
            }
            Action::Close { session, asked } => {
                let was = d.view(*session).map_err(plain)?;
                let boss = by.party.kind == crew::PartyKind::Manager;
                let asked = *asked && boss;
                if asked {
                    // Only what would cut off the person where they are.
                    if let Some(why) = super::close_asked::kept_open(&was) {
                        return Err(why.into());
                    }
                    if super::close_asked::in_tool_call(&was) && !order.urgent {
                        return apart(|| self.close_after_tool(&was, &by)).await;
                    }
                    if let Err(why) = apart(|| self.cancel_to_close(&was, &by)).await {
                        tracing::info!(session = %was.id, %why, "a request wasn't cancelled before a close the person asked for; it ends with its session");
                    }
                } else {
                    // The shell a tracked session runs in is the person's.
                    if was.terminal_id.is_some() {
                        return Err("That session runs in the person's own Desk terminal, so it can't be closed from here.".into());
                    }
                    // A boss's own: only one it may end, at rest, nobody's
                    // now and with nothing to lose.
                    if boss {
                        if !d.may_end(*session, Some(&by)) {
                            return Err(format!("Only the person closes {NOT_ITS}."));
                        }
                        if let Some(why) = apart(|| self.close_held(&was, &by.party.id)).await {
                            return Err(match order.conversing {
                                true => format!("{why} {ASK_IT_CLOSED}"),
                                false => why,
                            });
                        }
                        apart(|| self.cancel_to_close(&was, &by)).await?;
                    }
                }
                // The person's yes to a suggestion made a while ago, or their
                // ask: what has changed since is closed as they said, but
                // removed only when it still has nothing to lose.
                let removable =
                    (boss && !asked) || apart(|| super::closing::nothing_to_lose(&was)).await;
                done.resumable = was.cli_session_id.is_some();
                let name = was.label().to_string();
                let ended = match asked {
                    true => apart(|| d.end_asked(*session, by)).await,
                    false => apart(|| d.end(*session, Some(by))).await,
                };
                match ended {
                    Ok(_) => {}
                    // Still stopping: it closes once it has.
                    Err(workforce_desk::DeskError::Conflict(why))
                        if why.contains("taking a while to stop") =>
                    {
                        let deadline = tokio::time::Instant::now() + CLOSES_WITHIN;
                        loop {
                            match d.view(*session) {
                                Ok(v) if v.state == SessionState::Closed => break,
                                Ok(_) => {}
                                Err(e) => return Err(plain(e)),
                            }
                            if tokio::time::Instant::now() > deadline {
                                return Err(plain(workforce_desk::DeskError::Conflict(why)));
                            }
                            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                        }
                    }
                    Err(e) => return Err(plain(e)),
                }
                if asked {
                    apart(|| self.clear_for_close(&was)).await;
                }
                if !removable {
                    return Ok(format!(
                        "closed {name}; it stays among the closed sessions, as it has work in its folder or was busy"
                    ));
                }
                // A review's worktree Desk made goes with it, whoever closed it.
                if let Ok(Some(l)) = d.store().pr_review_of(*session).await {
                    if let Some(head) = l.head_sha.as_deref() {
                        super::review::drop_worktree(&was, &l.pr, head).await;
                    }
                }
                // Gone from Desk as the person's Remove takes it, its
                // conversation and folder kept: Undo brings it back.
                match apart(|| d.remove_closed(*session)).await {
                    Ok(Some(kept)) => {
                        done.removed = Some(kept);
                        Ok(format!("closed and removed {name}"))
                    }
                    Ok(None) => Ok(format!("closed {name}")),
                    Err(e) => {
                        tracing::warn!(%session, error = %e, "a closed session couldn't be removed from Desk");
                        Ok(format!(
                            "closed {name}, which stays among the closed sessions: {}",
                            plain(e).trim_end_matches('.')
                        ))
                    }
                }
            }
            Action::Interrupt { session } => {
                let v = match order.only_turn {
                    // For a stand-down not read in time: that turn alone.
                    Some((row, turn)) => {
                        apart(|| d.interrupt_turn(*session, turn, row, Some(by))).await
                    }
                    None => d.interrupt(*session, Some(by)),
                }
                .map_err(plain)?;
                Ok(format!("interrupted {}", v.label()))
            }
            // Run on their own, so one that outlasts the wait still ends
            // whole: only the boss stops waiting.
            Action::Resume { session, prompt } => {
                let (desk, id, prompt) = (d.clone(), *session, prompt.clone());
                let started = tokio::spawn(async move { desk.resume(id, prompt, Some(by)).await });
                let v = tokio::time::timeout(STARTS_WITHIN, started)
                    .await
                    .map_err(|_| still_starting(id))?
                    .map_err(|e| format!("resuming it failed: {e}"))?
                    .map_err(plain)?;
                Ok(format!("resumed {}", v.label()))
            }
            Action::Restart { session, prompt } => {
                let (desk, id, prompt) = (d.clone(), *session, prompt.clone());
                let started = tokio::spawn(async move { desk.restart(id, prompt, by).await });
                let v = tokio::time::timeout(STARTS_WITHIN, started)
                    .await
                    .map_err(|_| still_starting(id))?
                    .map_err(|e| format!("restarting it failed: {e}"))?
                    .map_err(plain)?;
                Ok(format!("restarted {}", v.label()))
            }
            Action::StartSession { .. } => apart(|| self.start_session(action, by, done)).await,
            Action::AssignTicket { .. } => apart(|| self.assign_ticket(action, by, done)).await,
            Action::MoveTicket {
                ticket, id, state, ..
            } => {
                let t = apart(|| self.ticket_named(ticket, *id, None)).await?;
                let mv = Move {
                    state: *state,
                    before: None,
                    after: None,
                };
                apart(|| d.move_ticket(t.ticket.id, mv, &by))
                    .await
                    .map_err(board_plain)?;
                Ok(format!("moved {ticket} to {}", state.title()))
            }
            Action::ChangeTicket { .. } | Action::CreateTicket { .. } => {
                apart(|| self.change_ticket(action, by)).await
            }
            Action::TakeOn { session } => {
                // A boss served from a grant here takes it on under its
                // grant's scope; this hub's own, under its own.
                let taker = match workforce_desk::grant::is_served(&by.party.id) {
                    true => self
                        .live_grant_of(&by.party.id, *session)
                        .map(|g| (by.party.clone(), super::served::served_oversight(&g).scope)),
                    false => apart(|| self.boss_for(&by)).await.map(|(service, o)| {
                        (
                            Party::manager(service.agent_id.as_str(), &super::name_of(&service)),
                            o.scope,
                        )
                    }),
                };
                let (boss, scope) = taker.ok_or("No one oversees the crew to run it.")?;
                // The overseer taking it on by itself, or the person saying
                // yes to its offer.
                let how = match by.party.kind {
                    crew::PartyKind::You => How::Handed,
                    _ if self.released(*session) => {
                        return Err(format!(
                            "The person took {} back; only they can hand it to you again.",
                            self.session_name(*session)
                        ))
                    }
                    _ => How::Taken,
                };
                let c = apart(|| d.take_on(*session, &boss, how, &scope, &by))
                    .await
                    .map_err(charge_plain)?;
                Ok(format!("took on {}", self.session_name(c.session)))
            }
            Action::Release { session, done } => {
                let c = if *done {
                    apart(|| d.release_done(*session, &by)).await
                } else {
                    apart(|| d.release(*session, &by)).await
                }
                .map_err(charge_plain)?;
                Ok(format!("let {} go", self.session_name(c.session)))
            }
            Action::Handoff {
                session,
                engine,
                account,
            } => {
                // The person, saying yes to the suggestion that named who
                // receives the brief: no one else hands work on.
                if by.party.kind != crew::PartyKind::You && !self.by_unbound(&by) {
                    return Err("Only the person continues a session in another engine.".into());
                }
                let name = self.session_name(*session);
                let ask = workforce_desk::handoff::Ask {
                    engine: Some(*engine),
                    account: *account,
                    egress_confirmed: true,
                    // Held only since the card was made: refused, as they
                    // weren't told.
                    may_cost: by.agrees(),
                    ..Default::default()
                };
                let done = apart(|| d.handoff(*session, &ask, by))
                    .await
                    // Desk's refusals are said whole, as its dialog says them.
                    .map_err(|e| match e {
                        workforce_desk::DeskError::Conflict(why)
                        | workforce_desk::DeskError::AtLimit(why)
                        | workforce_desk::DeskError::Invalid(why) => why,
                        e => plain(e),
                    })?;
                Ok(format!(
                    "continued {name} in {} as {}",
                    engine.title(),
                    done.session.label()
                ))
            }
            Action::SwitchLogin { session, login } => {
                let name = self.session_name(*session);
                let login_name = self.login_name(*login);
                let v = apart(|| d.switch_account(*session, Some(*login), Some(by.clone())))
                    .await
                    .map_err(|e| match e {
                        workforce_desk::DeskError::Conflict(why)
                        | workforce_desk::DeskError::AtLimit(why)
                        | workforce_desk::DeskError::Invalid(why) => why,
                        e => plain(e),
                    })?;
                Ok(match v.switching_to {
                    Some(_) => format!(
                        "{name} moves to {login_name} once its turn and the work it left running end, its conversation kept"
                    ),
                    None => format!("moved {name} to {login_name}, its conversation kept"),
                })
            }
            Action::SetMode { session, mode } => {
                let set = apart(|| d.set_mode(*session, *mode, by))
                    .await
                    .map_err(|e| match e {
                        workforce_desk::DeskError::Conflict(why)
                        | workforce_desk::DeskError::Invalid(why) => why,
                        e => plain(e),
                    })?;
                let name = set.view.label().to_string();
                if let Some(why) = &set.not_started {
                    return Ok(format!(
                        "stopped {name} to put it in {} mode, but it didn't start again ({why}); it is stopped, and resumes in that mode {}",
                        mode.title(),
                        match mode.asks() {
                            true => "whoever resumes it",
                            false => "only while you are still unbound and still run it; otherwise in its own",
                        }
                    ));
                }
                Ok(match (set.running, set.confirmed) {
                    (false, _) => format!(
                        "{name} isn't running; it starts in {} mode next time",
                        mode.title()
                    ),
                    (true, Some(m)) if m == *mode => format!(
                        "started {name} again in place in {} mode, its conversation kept; it says it runs in {} mode",
                        mode.title(),
                        m.title()
                    ),
                    (true, Some(m)) => format!(
                        "started {name} again in place, but it says it runs in {} mode, not {}; check it before relying on it",
                        m.title(),
                        mode.title()
                    ),
                    (true, None) => format!(
                        "started {name} again in place in {} mode, its conversation kept; it hasn't said its mode yet",
                        mode.title()
                    ),
                })
            }
        }
    }

    /// Starts the session `action` asks for, as `by`: a visible one the
    /// overseer runs from the start, in its group. The overseer starts no
    /// more than `[oversight.work] parallel` at once (counted with the
    /// start, so two at once can't both take the last slot); the person
    /// saying yes to its suggestion is theirs to decide, and starts it.
    async fn start_session(
        &self,
        action: &Action,
        by: By,
        done: &mut Done,
    ) -> Result<String, String> {
        let Action::StartSession {
            folder,
            goal,
            name,
            engine,
            model,
            view,
            worktree,
            review_of,
            pull,
            ..
        } = action
        else {
            return Err("That isn't a session to start.".into());
        };
        let (service, o) = self
            .boss_for(&by)
            .await
            .ok_or("No one oversees the crew to start sessions for.")?;
        let boss = Party::manager(service.agent_id.as_str(), &super::name_of(&service));
        let (engine, model) = self.runs_on(*engine, model.as_deref(), &o)?;
        let view = self.startable(engine, *view)?;
        let _one = self.starting.lock().await;
        self.slot_free(&boss, &o, &by)?;
        let label = name.clone().unwrap_or_else(|| {
            Path::new(folder)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "session".into())
        });
        let v = self
            .desk
            .create_for(
                NewSession {
                    fresh_worktree: false,
                    worktree_beside: self.desk.acts_fully(&boss.id),
                    engine,
                    view: Some(view),
                    name: label,
                    cwd: folder.clone(),
                    goal: goal.clone(),
                    worktree: worktree.clone(),
                    prompt: Some(goal.clone()),
                    approvals: None,
                    approve_for_me: false,
                    // A Codex session the overseer starts runs as fast as
                    // the overseer does (`[llm] fast`).
                    fast: engine == Engine::Codex && service.resolved.snapshot().fast,
                    model,
                    account: None,
                    env: Default::default(),
                    group: self.boss_group(&service, &o),
                    review_of: review_of.clone(),
                },
                &boss,
                by,
            )
            .await
            .map_err(|e| match e {
                workforce_desk::DeskError::Internal(e) => {
                    tracing::warn!(error = %e, "a session didn't start");
                    "Something went wrong on this Mac.".to_string()
                }
                other => {
                    let s = other.to_string();
                    let mut c = s.chars();
                    c.next()
                        .map(|f| f.to_uppercase().chain(c).collect::<String>() + ".")
                        .unwrap_or(s)
                }
            })?;
        done.started = Some(v.id);
        if let Some(pr) = pull {
            if let Err(e) = self
                .desk
                .store()
                .session_pull_link(v.id, &boss.id, pr)
                .await
            {
                tracing::warn!(session = %v.id, error = %format!("{e:#}"), "a session started for a pull request wasn't linked to it");
            }
        }
        Ok(format!(
            "started {} ({}); you run it, and the person can watch it, type into it and take it over",
            v.label(),
            v.id
        ))
    }

    /// Working in real sessions (only, or preferring them), the session this overseer
    /// already runs to give a start's work to instead of starting another:
    /// `action` becomes a nudge to it with the goal, and the session is
    /// claimed so another start doesn't pile onto it. Only when the start
    /// itself would run (`hand_out_work`, the level) and so would the nudge;
    /// never when the person asked for a new one or a worktree of its own,
    /// nor for a start for a pull request, which closes with it.
    /// The start as it was, and the session's name, when it does.
    pub(crate) async fn reuse_instead(
        &self,
        action: &mut Action,
        o: &Oversight,
        boss: &str,
    ) -> Option<(Action, String)> {
        let Action::StartSession {
            folder,
            goal,
            engine,
            worktree: None,
            fresh: false,
            review_of: None,
            pull: None,
            ..
        } = &*action
        else {
            return None;
        };
        if !o.work.style.sessions_for_code() || self.gate(action, o) != Gate::Run {
            return None;
        }
        let engine = self.engine_or_default(*engine, o).ok()?;
        let v = self.reusable(folder, goal, engine, o, boss).await?;
        let nudge = Action::Nudge {
            to: Target::Session(v.id),
            message: goal.clone(),
            reply_to: None,
        };
        if self.gate(&nudge, o) != Gate::Run || !self.claim(v.id) {
            return None;
        }
        let start = std::mem::replace(action, nudge);
        Some((start, v.label().to_string()))
    }

    /// Claims `session` for a start's work for a while, so concurrent starts
    /// don't all go to it; false when another has it claimed.
    fn claim(&self, session: Uuid) -> bool {
        let mut claims = self.reuse_claims.lock();
        let now = std::time::Instant::now();
        claims.retain(|_, at| now.duration_since(*at) < REUSE_CLAIM);
        if claims.contains_key(&session) {
            return false;
        }
        claims.insert(session, now);
        true
    }

    /// Lets go of a claim whose nudge didn't go.
    pub(crate) fn unclaim(&self, session: Uuid) {
        self.reuse_claims.lock().remove(&session);
    }

    /// Gives `session` the work `nudge` carries; if it can't take it, lets
    /// go of it and does `start` as asked instead. What was done, and
    /// whether the session got the work.
    pub(crate) async fn give_or_start(
        &self,
        nudge: &Action,
        start: &Action,
        session: Uuid,
        by: By,
        order: &super::assignments::Order,
    ) -> Result<(String, bool), String> {
        match Box::pin(self.perform_with(nudge, by.clone(), order)).await {
            Ok(done) => Ok((done, true)),
            // Decided on a picture that moved: decided again, not done
            // anyway in a new session.
            // Or refused as another session's job: no new session does it.
            Err(why) if super::picture::stale(&why) || super::assignments::refused(&why) => {
                self.unclaim(session);
                Err(why)
            }
            Err(why) => {
                self.unclaim(session);
                tracing::info!(%session, %why, "a session given a start's work couldn't take it; starting one");
                Ok((Box::pin(self.perform_with(start, by, order)).await?, false))
            }
        }
    }

    /// A session `goal` in `folder` on `engine` can go to: one `boss` runs
    /// (never the person's own, nor another boss's), in that same folder or
    /// worktree, on that engine, running and between turns (idle or done),
    /// not being driven by the person, not claimed by another start, and
    /// not on a ticket of its own unless it is on this very goal. One on
    /// this goal first, then the one used last.
    pub(crate) async fn reusable(
        &self,
        folder: &str,
        goal: &str,
        engine: Engine,
        o: &Oversight,
        boss: &str,
    ) -> Option<SessionView> {
        let place = same_place_key(folder);
        let seen = self.desk.seen_by(&o.scope);
        let goal = goal.trim().to_lowercase();
        let claimed: std::collections::HashSet<Uuid> = {
            let now = std::time::Instant::now();
            self.reuse_claims
                .lock()
                .iter()
                .filter(|(_, at)| now.duration_since(**at) < REUSE_CLAIM)
                .map(|(s, _)| *s)
                .collect()
        };
        let mut fits: Vec<SessionView> = self
            .desk
            .list()
            .into_iter()
            .filter(|v| {
                v.live
                    && v.engine == engine
                    && matches!(v.state, SessionState::Idle | SessionState::Done)
                    && seen.sees(v.group.as_ref().map(|g| g.id.as_str()))
                    && same_place_key(&v.cwd) == place
                    && self.runs(v.id, boss)
                    && !self.desk.wheel_of(v.id).is_some_and(|w| w.person())
                    && !claimed.contains(&v.id)
            })
            .collect();
        fits.sort_by_key(|v| {
            std::cmp::Reverse((v.goal.trim().to_lowercase() == goal, v.updated_at))
        });
        for v in fits {
            let same_goal = v.goal.trim().to_lowercase() == goal;
            // On a ticket of its own, it's that ticket's.
            if same_goal || self.desk.doing_key(v.id).await.is_none() {
                return Some(v);
            }
        }
        None
    }

    /// `engine`, or the overseer's default one.
    fn engine_or_default(&self, engine: Option<Engine>, o: &Oversight) -> Result<Engine, String> {
        match engine {
            Some(e) => Ok(e),
            None => Engine::parse(o.work.engine.trim()).map_err(|_| {
                format!(
                    "Your default engine, {}, isn't one Desk can start; say engine ({}).",
                    o.work.engine,
                    self.engines_to_start().join(" or ")
                )
            }),
        }
    }

    /// The engine and model a session the overseer starts runs on: the
    /// person's default (`[oversight.work] engine` and `model`) unless the
    /// person asked for another. An engine asked for that is the default
    /// one still runs the default model; another runs its own default
    /// model unless a model is asked for too.
    pub(crate) fn runs_on(
        &self,
        engine: Option<Engine>,
        model: Option<&str>,
        o: &Oversight,
    ) -> Result<(Engine, Option<String>), String> {
        let engine = self.engine_or_default(engine, o)?;
        let model_arg = model;
        let model = model_on(engine, model, o);
        if let Some(m) = &model {
            if !workforce_desk::engine::model_ok(engine, m) {
                // No model named: the bad one is the person's default.
                return Err(if model_arg.is_none() {
                    format!(
                        "The person's default model for new sessions, \"{m}\", isn't one {} takes; ask them to change it in your settings, or name a model {} takes.",
                        engine.title(),
                        engine.title()
                    )
                } else {
                    format!(
                        "\"{m}\" isn't a model {} takes; say one as {} names it, or leave model out.",
                        engine.title(),
                        engine.title()
                    )
                });
            }
        }
        Ok((engine, model))
    }

    /// Whether `boss` has a slot free for one more session it starts, when
    /// `by` is the overseer itself: the person saying yes to a start is
    /// theirs to decide. Call it holding `starting`.
    pub(crate) fn slot_free(&self, boss: &Party, o: &Oversight, by: &By) -> Result<(), String> {
        if by.party.kind != crew::PartyKind::Manager {
            return Ok(());
        }
        let busy = self.desk.charges_busy(&boss.id);
        let parallel = o.work.parallel as usize;
        if busy >= parallel {
            return Err(format!(
                "You already run {busy} sessions that are starting or working, the most you may run at once ({parallel}). Wait for one to finish, or ask the person to let you run more."
            ));
        }
        Ok(())
    }

    /// The ticket by its id when it has one (a suggestion's), else by its
    /// key; with `seen`, only one on a board its scope sees: one on another
    /// scope's board is refused in the words one that isn't there is, so
    /// a key never says what another scope holds.
    pub(super) async fn ticket_named(
        &self,
        key: &str,
        id: Option<Uuid>,
        seen: Option<&Seen>,
    ) -> Result<workforce_desk::TicketView, String> {
        let t = match id {
            Some(id) => self.desk.ticket(id).await,
            None => match seen {
                Some(seen) => self.desk.ticket_by_key_in(key, |g| seen.sees(g)).await,
                None => self.desk.ticket_by_key(key).await,
            },
        };
        if let Some(seen) = seen {
            let group = match &t {
                Ok(t) => self.desk.group_of_board(t.ticket.board).await.ok(),
                Err(_) => None,
            };
            if !group.is_some_and(|g| seen.sees(g.as_deref())) {
                return Err(format!("There's no {key}."));
            }
        }
        let t = t.map_err(board_plain)?;
        // A suggestion's id is only good for the ticket it was made about.
        if id.is_some() && t.key.as_deref() != Some(key) {
            return Err(format!(
                "That was about {key}, which isn’t that ticket any more; look at the board again."
            ));
        }
        Ok(t)
    }

    /// Fills in the ticket `action` is about, before it is gated: its id
    /// (the suggestion keeps that, not the key), its words, and where it
    /// stands. With `seen`, a ticket on a board outside that scope is
    /// refused. A ticket of a plan starts a session only where the plan
    /// says it runs. `boss` is the overseer acting: the approval of a plan
    /// of its own that runs now is the authority for starting its tickets'
    /// sessions and moving them on, and nothing else is. Other actions are
    /// left as they are.
    pub(crate) async fn resolve_ticket(
        &self,
        action: &mut Action,
        seen: Option<&Seen>,
        boss: Option<&str>,
    ) -> Result<(), String> {
        match action {
            Action::AssignTicket {
                ticket,
                id,
                text,
                planned,
                to,
            } => {
                let t = self.ticket_named(ticket, *id, seen).await?;
                let key = t.key.clone().unwrap_or_else(|| ticket.clone());
                if let Handout::NewSession {
                    folder,
                    engine,
                    model,
                } = to
                {
                    if let Some(runs) = self.plan_runs_of(t.ticket.id).await {
                        let (Some(wants), Some(at)) = (runs.engine, runs.folder) else {
                            return Err(format!("{key} doesn't say where its session runs."));
                        };
                        if *folder != at || engine.is_some_and(|e| e != wants) {
                            return Err(format!(
                                "{key} runs in {at} on {}, as its plan says; start it there, or change the plan with crew.plan_update.",
                                wants.title()
                            ));
                        }
                        *engine = Some(wants);
                        // As its plan says: the ticket's model was the
                        // person's default, or their word, when it was
                        // drafted (`plan::fill_model`); none there is the
                        // engine's own, never today's default.
                        if model.is_none() {
                            *model = Some(runs.model.clone().unwrap_or_default());
                        }
                    }
                }
                *planned = matches!(to, Handout::NewSession { .. })
                    && self.planned_by(t.ticket.id, boss).await;
                *id = Some(t.ticket.id);
                if let Some(key) = &t.key {
                    ticket.clone_from(key);
                }
                *text = match t.ticket.from_remote() {
                    Some(system) => workforce_desk::board_sync::fence(
                        system,
                        t.key.as_deref().unwrap_or_default(),
                        &format!("{}\n{}", t.ticket.title, t.ticket.body),
                        &workforce_desk::board_sync::nonce(),
                    ),
                    None => format!("{}\n{}", t.ticket.title, t.ticket.body),
                };
            }
            Action::MoveTicket {
                ticket,
                id,
                state,
                was,
                off_external,
                planned,
            } => {
                let t = self.ticket_named(ticket, *id, seen).await?;
                *planned = self.planned_by(t.ticket.id, boss).await;
                *id = Some(t.ticket.id);
                if let Some(key) = &t.key {
                    ticket.clone_from(key);
                }
                // A goal's ticket is Desk's to close, once the goal is met.
                if boss.is_some() {
                    if let Some(why) = self.goal_held(t.ticket.id, ticket, *state).await {
                        return Err(why);
                    }
                }
                *was = Some(t.ticket.state);
                *off_external = workforce_desk::board::unassigns(*state)
                    && t.ticket
                        .session()
                        .and_then(|s| self.desk.view(s).ok())
                        .is_some_and(|v| v.origin == Origin::External);
            }
            Action::ChangeTicket { ticket, id, change } => {
                apart(|| self.resolve_change(ticket, id, change, seen)).await?;
            }
            Action::CreateTicket { new } => apart(|| self.resolve_new(new, seen)).await?,
            _ => {}
        }
        Ok(())
    }

    /// Where `ticket` runs, when it is a plan's.
    async fn plan_runs_of(&self, ticket: Uuid) -> Option<workforce_desk::plan_store::Runs> {
        let plan = self.desk.store().plan_of_ticket(ticket).await.ok()??;
        self.desk
            .store()
            .plan_runs(plan)
            .await
            .ok()?
            .into_iter()
            .find(|(id, _)| *id == ticket)
            .map(|(_, r)| r)
    }

    /// Whether `ticket` is in a plan of `boss`'s that runs now: approved,
    /// and neither paused nor ended.
    async fn planned_by(&self, ticket: Uuid, boss: Option<&str>) -> bool {
        let Some(boss) = boss else {
            return false;
        };
        let Ok(Some(plan)) = self.desk.store().plan_of_ticket(ticket).await else {
            return false;
        };
        self.desk
            .store()
            .plan(plan)
            .await
            .ok()
            .flatten()
            .is_some_and(|p| p.runs() && p.boss == boss)
    }

    /// Hands the ticket `action` names to a session, an agent, or a session
    /// started for it, as `by`. One that is started is the overseer's to
    /// run from the start: it counts against `[oversight.work] parallel`
    /// as any start does, and is in the overseer's charge and group.
    async fn assign_ticket(
        &self,
        action: &Action,
        by: By,
        done: &mut Done,
    ) -> Result<String, String> {
        let Action::AssignTicket {
            ticket: key,
            id,
            to,
            ..
        } = action
        else {
            return Err("That isn't a ticket to hand out.".into());
        };
        let d = &self.desk;
        // One hand-out at a time, and the ticket read after waiting for
        // its turn: a hand-out made meanwhile, or a suggestion accepted
        // after one, finds it taken.
        let _one = self.starting.lock().await;
        let t = self.ticket_named(key, *id, None).await?;
        if matches!(t.ticket.state, TicketState::Done | TicketState::Dropped) {
            return Err(format!(
                "{key} is {} already; there is nothing to hand out.",
                t.ticket.state.title().to_lowercase()
            ));
        }
        if let Some(has) = &t.ticket.assignee {
            return Err(format!(
                "{key} is already with {}; it can't be handed out again.",
                has.name
            ));
        }
        if t.ticket.state != TicketState::Todo {
            return Err(format!(
                "{key} is in {}, not To do; only a ready ticket can be handed out.",
                t.ticket.state.title()
            ));
        }
        if !t.blockers.is_empty() {
            let mut waits = Vec::new();
            for b in &t.blockers {
                if let Ok(n) = d.ticket(*b).await {
                    waits.push(n.key.unwrap_or_else(|| "another ticket".into()));
                }
            }
            return Err(format!(
                "{key} waits on {}, which isn't done; hand it out once it is.",
                waits.join(", ")
            ));
        }
        let id = t.ticket.id;
        let given = match to {
            Handout::Session(s) => {
                if d.view(*s).is_err() {
                    return Err("That session isn’t there any more.".into());
                }
                d.hand_out_ticket(id, AssignTo::Session(*s), &by, None)
                    .await
                    .map_err(board_plain)?
            }
            Handout::Agent(a) => d
                .hand_out_ticket(id, AssignTo::Agent(a.clone()), &by, None)
                .await
                .map_err(board_plain)?,
            Handout::NewSession {
                folder,
                engine,
                model,
            } => {
                let (service, o) = self
                    .boss_for(&by)
                    .await
                    .ok_or("No one oversees the crew to start sessions for.")?;
                let boss = Party::manager(service.agent_id.as_str(), &super::name_of(&service));
                let (engine, model) = self.runs_on(*engine, model.as_deref(), &o)?;
                self.startable(engine, None)?;
                self.slot_free(&boss, &o, &by)?;
                // A plan's ticket starts nothing while the breaker holds
                // the plan's new starts (its own budget, its group's or
                // Desk's): only the person lets them go on.
                if let Ok(Some(plan)) = d.store().plan_of_ticket(id).await {
                    if let Ok(Some(p)) = d.store().plan(plan).await {
                        if let Some((_, ask)) = d.plan_starts_held(d.live_group(&p), p.id) {
                            return Err(format!(
                                "Desk's breaker holds this plan's new sessions: {ask} The person \
                                 can say Continue on Desk's Unread page."
                            ));
                        }
                    }
                }
                let charged = ChargedTo {
                    group: self.boss_group(&service, &o),
                    boss,
                };
                let new = AssignTo::NewSession(NewSessionFor {
                    path: folder.clone(),
                    engine,
                    model,
                });
                d.hand_out_ticket(id, new, &by, Some(&charged))
                    .await
                    .map_err(|e| {
                        if let workforce_desk::DeskError::Running { session, .. } = &e {
                            done.started = Some(*session);
                        }
                        board_plain(e)
                    })?
            }
        };
        let who = given.ticket.assignee;
        // The session it started, for the assignment it holds.
        if let (Handout::NewSession { .. }, Some(a)) = (to, who.as_ref()) {
            done.started = a.id.parse().ok();
        }
        let name = who.as_ref().map_or("no one", |a| a.name.as_str());
        Ok(match (to, who.as_ref()) {
            (Handout::NewSession { .. }, Some(a)) => format!(
                "started {name} ({}) for {key}; you run it, and the person can watch it, type into it and take it over",
                a.id
            ),
            _ => format!("gave {key} to {name}"),
        })
    }

    /// Whether the overseer (`by`) may suggest one more start: the sessions
    /// it runs that are starting or working, and the starts it suggested
    /// that the person hasn't answered (a ticket handed to a new session is a start), are fewer than its limit.
    pub(crate) async fn start_suggestable(&self, by: &By, o: &Oversight) -> Result<(), String> {
        let busy = self.desk.charges_busy(&by.party.id);
        let open = self
            .desk
            .store()
            .open_start_suggestions(&by.party.id)
            .await
            .map_err(|e| {
                tracing::warn!(error = %e, "couldn't count the starts the overseer suggested");
                "Something went wrong on this Mac.".to_string()
            })?;
        let held = busy + usize::try_from(open).unwrap_or(usize::MAX);
        let parallel = o.work.parallel as usize;
        if held >= parallel {
            return Err(format!(
                "You already run or have suggested {held} sessions, the most you may run at once ({parallel}). Wait for one to finish, or for the person to answer the starts you suggested."
            ));
        }
        Ok(())
    }

    /// The sidebar group the sessions the overseer `service` starts go into:
    /// its scope's group for a group's boss; for the main overseer, the
    /// group its agent sits in when that group has no boss of its own
    /// (which is still its scope), else none.
    pub(crate) fn boss_group(
        &self,
        service: &crate::serve::AgentService,
        o: &Oversight,
    ) -> Option<String> {
        if let Some(g) = o.scope.group() {
            return Some(g.to_string());
        }
        let g = self
            .desk
            .group_of_member(&workforce_desk::local_agent_item(service.agent_id.as_str()))?;
        (self.desk.scope_of_group(Some(&g)) == o.scope).then_some(g)
    }

    /// The overseer `by` acts for: itself, or for the person saying yes to
    /// a suggestion, the overseer that made it, while it still oversees.
    pub(crate) async fn boss_for(
        &self,
        by: &By,
    ) -> Option<(std::sync::Arc<crate::serve::AgentService>, Oversight)> {
        match by.party.kind {
            crew::PartyKind::Manager => self.overseer_named(&by.party.id),
            // A suggestion Desk no longer has: the main overseer, as
            // before groups had bosses; what it may run is still its scope's.
            _ => {
                let made = match by.suggestion_id.as_deref() {
                    Some(id) => self.desk.store().suggestion(id).await.ok().flatten(),
                    None => None,
                };
                match made {
                    Some(s) => self.overseer_named(&s.agent_id),
                    None => self.overseer_for(&Scope::Ungrouped),
                }
            }
        }
    }

    /// `engine` in `view` (its default when none), when the overseer may
    /// start it: Desk runs it there, it has a line to run it on, and it is
    /// installed on this computer.
    pub(crate) fn startable(&self, engine: Engine, view: Option<View>) -> Result<View, String> {
        let title = engine.title();
        let view = view
            .or_else(|| engine::views(engine).first().copied())
            .filter(|&v| engine::runs(engine, v))
            .ok_or_else(|| match view {
                Some(v) => format!(
                    "Desk can't start {title} sessions in its {} view.",
                    v.as_str()
                ),
                None => format!("Desk can't start {title} sessions yet."),
            })?;
        if engine::caps(engine, view).line == Deliver::None {
            return Err(format!(
                "{title} sessions have no line for you to run them on."
            ));
        }
        let installed = self
            .desk
            .engines()
            .into_iter()
            .find(|e| e.engine == engine)
            .is_some_and(|e| e.program.is_some() && e.installed != Some(false));
        if !installed {
            return Err(format!(
                "{title} isn't installed on this computer; start {} instead.",
                self.engines_to_start().join(" or ")
            ));
        }
        Ok(view)
    }

    /// The engines the overseer can start sessions of now, by name.
    pub(crate) fn engines_to_start(&self) -> Vec<&'static str> {
        self.desk
            .engines()
            .into_iter()
            .filter(|e| e.program.is_some() && e.installed != Some(false))
            .filter(|e| {
                e.views
                    .first()
                    .is_some_and(|&v| engine::caps(e.engine, v).line != Deliver::None)
            })
            .map(|e| e.engine.as_str())
            .collect()
    }

    /// Sends `text` into `agent`'s Desk DM with the person, as the overseer
    /// (or you), held to the loop guard; the turn runs on its own.
    async fn message_agent(
        &self,
        agent: &str,
        text: &str,
        by: By,
        kind: Kind,
        guarded: bool,
    ) -> Result<String, String> {
        let service = self
            .state
            .registry
            .get(agent)
            .ok_or_else(|| format!("There’s no agent called {agent} on this Mac."))?;
        let name = super::name_of(&service);
        let from_overseer = by.party.kind == crew::PartyKind::Manager;
        if from_overseer {
            if by.hop > super::MAX_HOPS {
                return Err(format!(
                    "Loop guard: agents have handed this on {} times already; tell the person instead.",
                    super::MAX_HOPS
                ));
            }
            let unbound = self.by_unbound(&by);
            let mut sent = self.sent.lock();
            // Unbound, messaging the crew isn't counted against the
            // person's silence (nor kept, to count against a bound boss's):
            // it is how the boss keeps work moving. MAX_HOPS above still
            // ends a chain handed on too long.
            if !unbound && guarded {
                if sent.len() >= super::TURN_BUDGET {
                    return Err(format!(
                        "Loop guard: you have messaged the crew {} times since the person last spoke; tell the person instead.",
                        super::TURN_BUDGET
                    ));
                }
                sent.push(chrono::Utc::now());
            }
        }
        let owner = self
            .person(Some(&service))
            .ok_or_else(|| format!("No one has talked with {name} in Desk yet, so there’s no conversation to send this to."))?;
        let party = Party::agent(agent, &name);
        let (verb, prefix) = match kind {
            Kind::Assigned => ("gave", "has a task for you"),
            _ => ("asked", "asks"),
        };
        let event = by.event(
            kind,
            Some(party),
            format!("{verb} {name} “{}”", crew::one_line(text, 120)),
        );
        let hop = by.hop;
        // Worded for the agent reading it: the overseer by its name, the
        // person (saying yes to a suggestion) by theirs.
        let (author, says) = if from_overseer {
            (
                Speaker::overseer(&by.party.id, &by.party.name),
                by.party.name.clone(),
            )
        } else {
            (Speaker::you(), self.person_name(&owner))
        };
        let message = format!("{says} {prefix}: {text}");
        // Sent in answer to the person's own message: the receiver keeps
        // an order of it as theirs, in their words.
        let theirs = from_overseer
            .then(|| self.persons_words_in_turn(&by.party.id))
            .flatten();
        self.desk.note(event);
        let lost = format!(
            "Your go-ahead “{}” didn't reach {name} just now: say it again in this chat.",
            crew::one_line(text, 200)
        );
        let crew = self.me();
        let (sender, to_name, text) = (by.party.id.clone(), name.clone(), text.to_string());
        let settling = crate::shutdown::Settling::begin();
        tokio::spawn(async move {
            let _settling = settling;
            let to = service.agent_id.as_str().to_string();
            let (me, service, owner, message, theirs, author, to) = (
                &*crew,
                &service,
                owner.as_str(),
                message.as_str(),
                &theirs,
                &author,
                to.as_str(),
            );
            // Another boss's message is the receiver's own deciding: under
            // its mind ([`super::mind`]), taken for each try only once its DM
            // is free, in this task of its own, so the sender never waits on
            // it. The person's yes is their turn.
            let ran = me
                .run_dm_turn_queued(service, owner, move || async move {
                    let turn = async {
                        match theirs {
                            Some(words) => {
                                me.run_dm_turn_for_them(
                                    service,
                                    owner,
                                    message,
                                    hop,
                                    author.clone(),
                                    words.clone(),
                                )
                                .await
                            }
                            None => {
                                me.run_dm_turn(
                                    service,
                                    owner,
                                    message,
                                    hop,
                                    None,
                                    Some(author.clone()),
                                )
                                .await
                            }
                        }
                    };
                    match from_overseer {
                        true => me.with_mind(to, "a message from the crew", turn).await,
                        false => turn.await,
                    }
                })
                .await;
            match ran {
                Err(e) if !super::deliver::stopped(&e) => {
                    tracing::warn!(agent_id = %service.agent_id, error = %e, "a message to the crew did not reach it");
                    match from_overseer {
                        true => me.picture_undelivered(&sender, &to_name, &text),
                        false => {
                            if let Err(e) = crate::desk_surface::notice(service, owner, lost).await
                            {
                                tracing::warn!(error = %e, "saying a go-ahead didn't reach its agent failed");
                            }
                        }
                    }
                }
                Err(e) => {
                    tracing::info!(agent_id = %service.agent_id, error = %e, "a message to the crew was stopped with the hub");
                }
                Ok(_) => {}
            }
        });
        Ok(format!("{verb} {name}"))
    }

    /// The person's own words the boss `boss` is answering in its DM now:
    /// none in a check-in, a relayed turn or no turn.
    pub(super) fn persons_words_in_turn(&self, boss: &str) -> Option<String> {
        // The turn this call runs in, not any turn of the boss's DM: a
        // Slack or monitor turn running beside the person's isn't theirs.
        let sid = workforce_agent::runner::CURRENT_SESSION_ID
            .try_with(Clone::clone)
            .ok()?;
        let service = self.state.registry.get(boss)?;
        let owner = self.person(Some(&service))?;
        let dm = service.sessions.find(DESK_CHANNEL, &owner).ok().flatten()?;
        if dm.id != sid {
            return None;
        }
        self.person_turns
            .lock()
            .get(&sid)
            .filter(|w| !w.trim().is_empty())
            .cloned()
    }

    /// What the agents call the person `owner`: their name, when the hub
    /// knows them by one.
    pub(super) fn person_name(&self, owner: &str) -> String {
        crate::desk_surface::person_name(self.state.identity_store.as_ref(), owner)
            .unwrap_or_else(|| "The person you work for".into())
    }

    /// The suggestion `action` becomes, recorded and announced: for a boss
    /// that runs as one conversation, made in it and posted in the DM as
    /// its own cards are.
    pub(crate) async fn suggest(
        &self,
        tool: &str,
        input: &Value,
        action: &Action,
        by: &By,
    ) -> Result<crew::Suggestion, String> {
        self.suggest_told(tool, input, action, by)
            .await
            .map(|(s, _)| s)
    }

    /// [`Self::suggest`], with what its boss is told of its card and
    /// whether it is in their chat ([`Self::card_told`]): none for a boss
    /// that doesn't run as one conversation, whose suggestions go beside
    /// its next message.
    pub(crate) async fn suggest_told(
        &self,
        tool: &str,
        input: &Value,
        action: &Action,
        by: &By,
    ) -> Result<(crew::Suggestion, Option<(String, bool)>), String> {
        let conversing = self.conversing_boss(&by.party.id).await.map_err(|e| {
            tracing::warn!(error = %format!("{e:#}"), "a boss's conversation wasn't read: its suggestion isn't made");
            "The suggestion could not be made: its boss's conversation couldn't be read.".to_string()
        })?;
        let Some((service, c)) = conversing else {
            let s = self.suggest_for(tool, input, action, by, None).await?;
            return Ok((s, None));
        };
        let s = self
            .suggest_for(tool, input, action, by, Some(MadeIn::Conversation(c.id)))
            .await?;
        let told = self.card_told(self.post_card(&service, &c, &s).await);
        Ok((s, Some(told)))
    }

    /// [`Self::suggest`], made by a boss where `made_in` says, whose answer
    /// is told back there.
    pub(crate) async fn suggest_for(
        &self,
        tool: &str,
        input: &Value,
        action: &Action,
        by: &By,
        made_in: Option<MadeIn>,
    ) -> Result<crew::Suggestion, String> {
        let starts = self.as_it_starts(action, by).await;
        let text = self.describe(&starts);
        only_desk_warns(self.charge_warning(&starts).is_some(), &text)?;
        let mut input = input.clone();
        if let Some(o) = input.as_object_mut() {
            o.remove("reason");
        }
        let mut kept = json!({ "tool": tool, "input": input });
        if let Some(m) = made_in {
            m.keep(&mut kept);
        }
        let suggestion = crew::Suggestion {
            id: crew::new_id(),
            at: crew::now(),
            text,
            action: kept,
            state: crew::SuggestionState::Open,
            subject: self.subject_of(action),
            agent_id: by.party.id.clone(),
        };
        self.desk
            .store()
            .put_suggestion(&suggestion)
            .await
            .map_err(|e| {
                tracing::warn!(error = %e, "saving a suggestion failed");
                "The suggestion could not be saved.".to_string()
            })?;
        let mut b = by.clone();
        b.suggestion_id = Some(suggestion.id.clone());
        self.desk.note(b.event(
            Kind::Suggested,
            suggestion.subject.clone(),
            format!("suggested: {}", suggestion.text),
        ));
        Ok(suggestion)
    }
}

/// What a boss's action came to: what it is told, and the line message it
/// sent, if one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Performed {
    pub said: String,
    pub line: Option<Uuid>,
    /// The session it started.
    pub started: Option<Uuid>,
}

impl Performed {
    fn said(said: String) -> Self {
        Self {
            said,
            line: None,
            started: None,
        }
    }
}

/// How long a session given a start's work is held from another start.
pub(crate) const REUSE_CLAIM: std::time::Duration = std::time::Duration::from_secs(120);

/// A folder as two sessions are compared by: the same folder (or the same
/// worktree, never a sibling worktree of its repository), without a
/// trailing slash, `~` read as the home folder.
pub(crate) fn same_place_key(folder: &str) -> String {
    let f = folder.trim().trim_end_matches('/');
    match (f.strip_prefix("~/"), std::env::var("HOME")) {
        (Some(rest), Ok(home)) => format!("{}/{rest}", home.trim_end_matches('/')),
        _ => f.to_string(),
    }
}

/// How long the same instruction to a session isn't sent again.
const TOLD_AGAIN: chrono::TimeDelta = chrono::TimeDelta::minutes(20);

/// `said`, with what a guard would have refused an unbound boss said after
/// it, each as a note: done all the same, and why it might not have been.
fn with_notes(said: String, notes: &[String]) -> String {
    if notes.is_empty() {
        return said;
    }
    let notes: Vec<String> = notes
        .iter()
        .map(|n| {
            // What a refusal opens with isn't so: it went.
            let n = n.trim();
            let n = ["Not sent: ", "Not allowed: ", "not sent: "]
                .iter()
                .find_map(|p| n.strip_prefix(p))
                .unwrap_or(n);
            format!("note (done at Act fully all the same): {n}")
        })
        .collect();
    format!("{}\n{}", said.trim_end(), notes.join("\n"))
}

/// The session `action` tells something on its line, and what, in plain
/// form (case, spacing and the closing stop aside), when a boss (`by`)
/// tells it: an answer to its question is never one.
fn told_line(action: &Action, by: &By) -> Option<(Uuid, String)> {
    match action {
        Action::Nudge {
            to: Target::Session(s),
            message,
            reply_to: None,
        } if by.party.kind == crew::PartyKind::Manager => {
            let plain = message
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .trim_end_matches(['.', '!', ' '])
                .to_lowercase();
            (!plain.is_empty()).then_some((*s, plain))
        }
        _ => None,
    }
}

/// Whether a card that `said` this told the person of a charge.
pub(super) fn said_a_charge(said: &str) -> bool {
    said.contains(workforce_desk::Desk::MAY_CHARGE)
}

/// Refuses a card whose words, as `said`, warn of a charge where Desk doesn't
/// (`warned`): the person's yes to a card is read from that warning, so it is
/// Desk's alone to give, whatever a goal or a name on the card says.
pub(super) fn only_desk_warns(warned: bool, said: &str) -> Result<(), String> {
    match !warned && said_a_charge(said) {
        true => Err(format!(
            "The card wasn't made: its words include \"{}\", which only Desk says, where it \
             knows a login is held. Say it in other words; if it is in a session's name, ask \
             the person to rename that session.",
            workforce_desk::Desk::MAY_CHARGE
        )),
        false => Ok(()),
    }
}

/// Refuses where `now` warns of a charge and the card, which `said` this,
/// didn't.
fn unsaid_charge(now: Option<String>, said: &str) -> Result<(), String> {
    match now {
        Some(now) if !said_a_charge(said) => Err(format!(
            "{now} The suggestion didn't say so when it was made, so nothing was done."
        )),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_yes_to_a_card_that_said_nothing_of_a_charge_is_no_yes_to_one() {
        let may = workforce_desk::Desk::MAY_CHARGE;
        let now = || Some(format!("Next is held for Fable. {may}"));
        let refused = unsaid_charge(now(), "Continue web in Claude Code?").unwrap_err();
        assert!(refused.starts_with("Next is held for Fable."), "{refused}");
        // Said, though the hold has changed since, or nothing to say.
        let said = format!("Continue web in Claude Code? Next is held for Opus. {may}");
        assert_eq!(unsaid_charge(now(), &said), Ok(()));
        // What the handoff is told of their yes goes by the same words.
        assert!(said_a_charge(&said) && !said_a_charge("Continue web in Claude Code?"));
        assert_eq!(unsaid_charge(None, "Continue web in Claude Code?"), Ok(()));
    }

    /// A session the boss starts runs on the person's default engine and
    /// model; one the person asked for runs as asked.
    #[test]
    fn a_boss_started_session_runs_the_persons_default_engine_and_model_unless_asked() {
        let mut o = Oversight::default();
        o.work.engine = "codex".into();
        o.work.model = Some("gpt-6.1-sol".into());
        // Nothing said: the default engine and its model.
        assert_eq!(
            model_on(Engine::Codex, None, &o).as_deref(),
            Some("gpt-6.1-sol")
        );
        // Another engine asked for: that engine's own default, never a
        // model of the default engine's.
        assert_eq!(model_on(Engine::Claude, None, &o), None);
        // A model asked for wins, and `""` is the engine's own.
        assert_eq!(
            model_on(Engine::Claude, Some("opus"), &o).as_deref(),
            Some("opus")
        );
        assert_eq!(model_on(Engine::Codex, Some(""), &o), None);
        // No default model: the engine's own.
        o.work.model = None;
        assert_eq!(model_on(Engine::Codex, None, &o), None);
    }

    #[test]
    fn a_start_and_a_new_sessions_hand_out_read_the_model_asked_for() {
        let a = Action::parse(
            "crew.start_session",
            &json!({"folder": "/work/acme", "goal": "Fix it", "model": " opus "}),
        )
        .unwrap();
        assert!(
            matches!(&a, Action::StartSession { engine: None, model: Some(m), .. } if m == "opus")
        );
        let a = Action::parse(
            "crew.start_session",
            &json!({"folder": "/work/acme", "goal": "Fix it", "model": ""}),
        )
        .unwrap();
        // `""` is said: the engine's own model, not the person's default.
        assert!(matches!(&a, Action::StartSession { model: Some(m), .. } if m.is_empty()));
        assert_eq!(
            handout(Some(
                json!({"newSession": {"folder": "/work/acme", "engine": "codex", "model": "gpt-6.1-sol"}})
            ))
            .unwrap(),
            Handout::NewSession {
                folder: "/work/acme".into(),
                engine: Some(Engine::Codex),
                model: Some("gpt-6.1-sol".into()),
            }
        );
    }

    #[test]
    fn a_start_for_a_pull_request_reads_it_and_never_both_a_review_and_a_fix() {
        let start = |extra: Value| {
            let mut i = json!({"folder": "/work/acme", "goal": "Fix it"});
            i.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            Action::parse("crew.start_session", &i)
        };
        let pr = json!({"repo": "acme/web", "number": 7});
        assert!(matches!(
            start(json!({"pull_request": pr})).unwrap(),
            Action::StartSession { pull: Some(p), review_of: None, .. }
                if p == workforce_desk::plan::PrRef::new("acme", "web", 7)
        ));
        assert!(start(json!({"pull_request": {"repo": "acme/web", "number": 0}})).is_err());
        assert!(start(json!({"pull_request": {"number": 7}})).is_err());
        assert!(start(json!({"pull_request": pr, "review_of": pr})).is_err());
    }

    #[test]
    fn actions_parse_from_tool_input_and_back_from_a_suggestion() {
        let s = Uuid::new_v4();
        let a = Action::parse(
            "crew.restart",
            &json!({"session_id": s.to_string(), "prompt": "Skip network tests.", "reason": "stuck"}),
        )
        .unwrap();
        assert_eq!(
            a,
            Action::Restart {
                session: s,
                prompt: Some("Skip network tests.".into())
            }
        );
        let back = Action::from_suggestion(
            &json!({"tool": "crew.restart", "input": {"session_id": s.to_string(), "prompt": "Skip network tests."}}),
        )
        .unwrap();
        assert_eq!(back, a);
        assert!(Action::parse("crew.nudge", &json!({"message": "hi"})).is_err());
        assert_eq!(
            Action::parse("crew.nudge", &json!({"agent_id": "scout", "message": "hi"})).unwrap(),
            Action::Nudge {
                to: Target::Agent("scout".into()),
                message: "hi".into(),
                reply_to: None,
            }
        );
        let s = Uuid::new_v4();
        let q = Uuid::new_v4();
        assert_eq!(
            Action::parse(
                "crew.nudge",
                &json!({"session_id": s.to_string(), "reply_to": q.to_string(), "message": "5433"})
            )
            .unwrap(),
            Action::Nudge {
                to: Target::Session(s),
                message: "5433".into(),
                reply_to: Some(q),
            }
        );
        assert!(
            Action::parse(
                "crew.nudge",
                &json!({"agent_id": "scout", "reply_to": q.to_string(), "message": "x"})
            )
            .is_err(),
            "only a session's question is answered"
        );
        assert_eq!(
            Action::parse(
                "crew.escalate",
                &json!({"message_id": q.to_string(), "reason": "Pushing is yours.", "options": ["Yes", " ", "No"], "draft": "Yes"})
            )
            .unwrap(),
            Action::Escalate {
                message: q,
                why: "Pushing is yours.".into(),
                options: vec!["Yes".into(), "No".into()],
                draft: Some("Yes".into()),
            }
        );
    }
}
