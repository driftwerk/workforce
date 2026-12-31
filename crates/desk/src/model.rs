use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub(crate) use workforce_core::text_enum;

pub use crate::engine::{Engine, View};

text_enum!(Origin { Desk => "desk", External => "external" });

text_enum!(Approvals { Desk => "desk", Terminal => "terminal" });

text_enum!(SessionState {
    Starting => "starting",
    Working => "working",
    Blocked => "blocked",
    Asking => "asking",
    Done => "done",
    Idle => "idle",
    Interrupted => "interrupted",
    Stopped => "stopped",
    Closed => "closed",
});

impl SessionState {
    /// States a session can only be in while its process is running.
    pub fn is_running(self) -> bool {
        matches!(
            self,
            Self::Starting | Self::Working | Self::Blocked | Self::Asking | Self::Done | Self::Idle
        )
    }

    /// At work: starting, working, or waiting on a request of its own. It
    /// holds one of its boss's slots, and its plan ticket in Review holds
    /// one of the plan's.
    pub fn busy(self) -> bool {
        matches!(self, Self::Starting | Self::Working | Self::Blocked)
    }

    /// The state a running session is recorded in once its process is gone
    /// without having ended on its own (hub restart, reboot, crash).
    pub fn after_loss(self) -> Self {
        match self {
            Self::Starting | Self::Working | Self::Blocked => Self::Interrupted,
            Self::Asking | Self::Done | Self::Idle => Self::Stopped,
            other => other,
        }
    }
}

/// One Claude Code or Codex session as the registry stores it.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionRecord {
    pub id: Uuid,
    pub engine: Engine,
    /// Where it runs: a terminal, or Desk's own view of it.
    pub view: View,
    /// The engine's version when it last started, as it reported it.
    pub engine_version: Option<String>,
    /// Codex's own reviewer answers its approvals ("Approve for me").
    pub approve_for_me: bool,
    /// Codex asks the ChatGPT backend's faster tier ("Fast mode").
    pub fast: bool,
    /// The model it runs, as its engine names it (`opus`, `gpt-6.1-sol`),
    /// on every start and resume of it; none is the engine's own default.
    pub model: Option<String>,
    /// The person's account it runs on ([`crate::engine_accounts`]); none:
    /// the CLI's own sign-in on this computer.
    pub account: Option<Uuid>,
    pub name: String,
    pub goal: String,
    pub cwd: String,
    pub branch: Option<String>,
    pub origin: Origin,
    pub state: SessionState,
    pub approvals: Approvals,
    pub cli_session_id: Option<String>,
    pub transcript: Option<String>,
    pub last_prompt: Option<String>,
    pub last_reply: Option<String>,
    pub external_pid: Option<i32>,
    pub restore_offer: bool,
    /// The Desk terminal it runs in, when it was started in one.
    pub terminal_id: Option<Uuid>,
    /// What the person calls it in Desk, when they renamed it.
    pub display_name: Option<String>,
    /// While it is asking: what, and why Desk read it so.
    pub asked: Option<crate::asking::Asked>,
    /// The person chose its folder themselves when they started it in Desk:
    /// their consent for its CLI to trust that folder, decided once, when it
    /// was made, and kept for every start and resume after
    /// ([`crate::first_run`]). An agent's, a boss's or a board's start never
    /// has it.
    pub folder_chosen: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl SessionRecord {
    /// It runs in `cwd` now: a folder other than the one it had isn't the
    /// one the person chose, so its CLI isn't to trust it on their word.
    pub fn moved_to(&mut self, cwd: String) {
        if cwd != self.cwd {
            self.folder_chosen = false;
            self.cwd = cwd;
        }
    }

    /// What Desk can do with this session: its engine's [`crate::engine::caps`]
    /// for the version it runs and where it runs. One adopted from another
    /// terminal has no environment of Desk's, so no line.
    pub fn caps(&self) -> crate::engine::Caps {
        let mut caps = crate::engine::session_caps(
            self.engine,
            self.view,
            self.engine_version.as_deref(),
            self.terminal_id.is_some(),
        );
        if self.origin == Origin::External {
            caps.line = crate::engine::Deliver::None;
            caps.steer = crate::engine::Steer::None;
        }
        caps
    }
}

/// An approval a session is waiting on, held open by its hook call.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingApproval {
    pub id: Uuid,
    pub tool: String,
    pub detail: String,
    pub since: DateTime<Utc>,
    /// False when the terminal is asking (approvals = terminal), so Desk only
    /// shows that the session is waiting.
    pub answerable: bool,
    /// What it can be answered with, when the engine says (Codex): empty
    /// for allow or deny.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub choices: Vec<Decision>,
    /// What the engine said about it, in plain words (where it runs, why).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
    /// The answers a question it asks offers, as the terminal lists them
    /// (Claude Code's AskUserQuestion, Codex's request for input).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub options: Option<Vec<String>>,
    /// What it asks to do in full, as its engine sent it: what a boss's
    /// answer is judged by ([`crate::charge::facts_of`]). Never on the
    /// wire; none when Desk wasn't sent it whole.
    #[serde(skip)]
    pub request: Option<Request>,
    /// The engine's id for the tool call it asks about (Claude Code's
    /// `tool_use_id`), when it says: what the call's end, refusal, or the
    /// next call of its thread is matched by.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call: Option<String>,
    /// The sub-agent that asked it (Claude Code's `agent_id`), when one did:
    /// that sub-agent's end ends it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    /// The engine's own id for the conversation that asked it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cli_session: Option<String>,
}

impl PendingApproval {
    /// The key of the wait it makes on the floor: its own id, which it
    /// keeps however often it is shown, a hub restart included (Desk keeps
    /// it, with the call it is about).
    pub fn key(&self) -> String {
        self.id.to_string()
    }

    /// Whether it only says its session waits in its terminal on what Desk
    /// can't answer: the one request only the person can answer, there.
    pub fn in_terminal(&self) -> bool {
        !self.answerable && (self.detail.starts_with(IN_TERMINAL) || self.cli_dialog())
    }

    /// Whether it is a dialog its CLI shows before it starts
    /// ([`crate::dialog`]): the person's alone to answer, in its terminal,
    /// where nothing of Desk's presses a key.
    pub fn cli_dialog(&self) -> bool {
        !self.answerable && matches!(self.tool.as_str(), TRUST_TOOL | DIALOG_TOOL)
    }
}

/// What a request only its terminal shows says, when nothing says what it
/// is ([`PendingApproval::in_terminal`]).
pub const IN_TERMINAL: &str = "Answer in the terminal";

/// The tool a dialog its CLI shows before it starts is named by
/// ([`PendingApproval::cli_dialog`]): one asking whether to trust its folder
/// (its detail the folder), and any other (its detail the question).
pub const TRUST_TOOL: &str = "Trust";
pub const DIALOG_TOOL: &str = "Dialog";

/// A session's request in full, as its engine sent it.
#[derive(Debug, Clone, PartialEq)]
pub struct Request {
    /// The engine's own name for the tool: `Bash`, `Edit`,
    /// `mcp__slack__chat_post_message`.
    pub tool: String,
    /// Its input, whole.
    pub input: serde_json::Value,
    /// Where it runs, when the engine says.
    pub cwd: Option<String>,
    /// The engine marks it as only reading.
    pub read_only: bool,
}

impl Request {
    /// Whether Desk was sent more than its input holds: what is there isn't
    /// all it does.
    pub fn clipped(&self) -> bool {
        self.input
            .get("clipped")
            .and_then(serde_json::Value::as_bool)
            == Some(true)
    }
}

/// The wire shape of a session: the record plus what only exists while it runs.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionView {
    pub id: Uuid,
    pub engine: Engine,
    pub view: View,
    /// What Desk can do with it ([`crate::engine::caps`]).
    pub caps: crate::engine::Caps,
    pub name: String,
    pub goal: String,
    pub cwd: String,
    pub branch: Option<String>,
    pub origin: Origin,
    pub state: SessionState,
    pub live: bool,
    pub cli_session_id: Option<String>,
    pub last_prompt: Option<String>,
    pub last_reply: Option<String>,
    pub current_tool: Option<String>,
    pub pending: Option<PendingApproval>,
    /// Whether what it waits on (`pending`) is a question its dialog asks,
    /// not a permission request ([`crate::Desk::asks_in_dialog`]), as it was
    /// when `pending` was read: asked again later, that one may be over.
    #[serde(skip)]
    pub asks_in_dialog: bool,
    pub approvals: Approvals,
    /// Codex's own reviewer answers its approvals ("Approve for me").
    pub approve_for_me: bool,
    /// Codex asks the ChatGPT backend's faster tier ("Fast mode").
    pub fast: bool,
    /// The model it runs, as its engine names it; none is the engine's own
    /// default.
    pub model: Option<String>,
    /// The person's account it runs on; none: the CLI's own sign-in.
    pub account: Option<crate::engine_accounts::AccountRef>,
    /// The account it moves to once its turn ends, when a switch waits.
    pub switching_to: Option<crate::engine_accounts::AccountRef>,
    /// The Desk terminal it runs in, when it was started in one.
    pub terminal_id: Option<Uuid>,
    /// The terminal ground its CLI took its colours from at its start, for a
    /// CLI that reads them only then (Codex): a change of ground shows once
    /// it restarts. None for one that follows the terminal as it runs
    /// (Claude Code, whose own theme, when the person set one, no restart
    /// changes), one started before Desk said its colours, and one taken
    /// back after the hub restarted.
    pub fixed_ground: Option<crate::vt::Ground>,
    /// What the person calls it in Desk (`name` is the hub's own).
    pub display_name: Option<String>,
    /// The sidebar group it is in, if any.
    pub group: Option<GroupRef>,
    /// Work it started that still runs: while it is done, it waits on it.
    pub background: Option<crate::floor::Background>,
    /// Run again after a restart that stopped work it had running, until
    /// the turn that looks at what was stopped ends.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub restarted: Option<Restarted>,
    /// While it is asking: what, and why Desk read it so.
    pub asked: Option<crate::asking::Asked>,
    /// How many prompts the person has given it while it ran here, so the
    /// same words said again are told from none.
    #[serde(skip)]
    pub prompts: u64,
    /// Its turn was ended from Desk, not finished.
    #[serde(skip)]
    pub interrupted: bool,
    /// The hub's model is reading whether its turn's reply asks the person:
    /// the turn isn't over until it says.
    #[serde(skip)]
    pub reading: bool,
    /// How its last turn ended when an API error ended it: the plan's
    /// limit, or another failure ([`crate::limit`]); or how its run failed
    /// apart from its turns (a Codex session that never came up, or that
    /// Desk lost sight of). Cleared once it is asked again.
    #[serde(skip)]
    pub failure: Option<crate::limit::TurnFailure>,
    /// Its [`Self::failure`] in plain words, as its card, its ticket and its
    /// boss say it: none while Desk still reads what a rate limit was, nor
    /// once it is closed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failed: Option<String>,
    /// The mode that doesn't ask (auto, bypass) an unbound boss started it
    /// in, while it runs in it: shown on its card.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<crate::mode::Mode>,
    /// Codex only: whether its sandbox's network is on, as Codex said it
    /// runs its thread.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub network: Option<bool>,
    /// Why what it waits on (`pending`) is the person's to answer though a
    /// boss runs it, in a few words; absent while the boss has it, or no
    /// boss runs it. Its badge says "Waiting on you" while it is set.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub waits_on_you: Option<String>,
    /// The boss that has it now, by name: it runs it, has the wheel, and
    /// nothing it waits on is the person's (`waits_on_you` none). While it
    /// is set, nothing of it calls for the person's attention (badges,
    /// counts, the Floor, notifications, "waiting on you"): the boss deals
    /// with it, and what it gives the person comes as its own card.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub boss_has: Option<String>,
    /// How its process last ended on its own, until it starts again.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exited: Option<Exited>,
    /// Its folder's dependencies, when Desk installs them as it starts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deps: Option<crate::deps::Deps>,
    /// What Desk sees it wait on, once the wait has lasted a while
    /// ([`crate::sight`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub waits: Option<WaitsView>,
    /// While it starts: that its CLI doesn't trust its folder yet, so the
    /// person approves it in its terminal, in words.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub untrusted: Option<String>,
    /// Set while a message to it may start a turn that is charged: its login
    /// is held for a model it isn't known to be off. The rule that keeps
    /// Desk's, a boss's and an agent's words from it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_held: Option<ModelHeld>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// What a session's login is held for of the model it runs on, or may.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelHeld {
    /// The model's family: "fable".
    pub model: String,
    /// When the hold ends; none where no reset was said.
    pub until: Option<DateTime<Utc>>,
    /// Why the person's yes isn't enough, and restarting the session comes
    /// first. None where a yes is, or where Desk can't restart it: in a
    /// terminal of its own.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub restart_for: Option<RestartFor>,
}

/// What keeps the person's yes from being enough for a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RestartFor {
    /// The computer has another sign-in now than the session runs on.
    OtherSignIn,
    /// Claude Code doesn't say who the computer is signed in as.
    SignInUnread,
}

/// A session as Desk's list of them says it ([`crate::Desk::listed`]), for
/// the hub of a boss that runs it from another computer: its view, and what
/// only that list says of it.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ListedSession {
    #[serde(flatten)]
    pub view: SessionView,
    /// Whether its Act fully boss answers what it asks itself, here.
    pub boss_answers: bool,
    /// The grant here that holds it (its group's key), null when none does:
    /// the Mac never asks for it in another. Always said, so a list that
    /// says it is a Desk's that knows its grants.
    pub grant: Option<String>,
}

impl SessionView {
    /// What it waits on of its own work while its turn is done; none while
    /// it works, or while it asks the person something (asking beats
    /// background: it needs them either way).
    pub fn waiting_on(&self) -> u32 {
        match (self.state, self.background) {
            (SessionState::Done, Some(b)) => b.count,
            _ => 0,
        }
    }

    /// What it said as it ended, when it ended as it started.
    pub fn ended_as_started(&self) -> Option<&Exited> {
        Exited::as_started(self.exited.as_ref(), self.state)
    }
}

/// A wait Desk sees a session in: in its words, and since when.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WaitsView {
    pub words: String,
    pub since: DateTime<Utc>,
}

/// How much of what a session said as it ended its [`Exited::words`] carry.
const SAID_IN_WORDS: usize = 200;

/// How a session's process ended on its own (not stopped, closed or ended
/// by Desk): what it showed last, kept until it starts again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Exited {
    /// Its exit code; none where it wasn't known.
    pub code: Option<u32>,
    /// The end of what its terminal showed, as plain text.
    pub last_output: String,
    pub at: DateTime<Utc>,
    /// It ended as it started: within a minute of its start, before any
    /// turn of it ended.
    #[serde(default)]
    pub on_start: bool,
    /// How many starts before this one in a row ended as it started, saying
    /// the same.
    #[serde(default)]
    pub repeats: u32,
}

impl Exited {
    /// What a session in `state` said as it ended, when it ended as it
    /// started.
    pub fn as_started(exited: Option<&Self>, state: SessionState) -> Option<&Self> {
        exited.filter(|e| e.on_start && !state.is_running())
    }

    /// "ended as it started (exit 1)", said after its name.
    pub fn words(&self) -> String {
        match self.code {
            Some(c) => format!("ended as it started (exit {c})"),
            None => "ended as it started".into(),
        }
    }

    /// [`Self::words`], and what it said: "ended as it started (exit 1):
    /// error: …".
    pub fn told(&self) -> String {
        match self.said(SAID_IN_WORDS) {
            said if said.is_empty() => self.words(),
            said => format!("{}: {said}", self.words()),
        }
    }

    /// Why it isn't started again by anyone but the person, once it ended
    /// as it started the same way more than once in a row.
    pub fn again(&self) -> String {
        format!(
            "it ended as it started {} times in a row, each time saying “{}”: started again, it would end the same way, so only the person starts it now",
            self.repeats + 1,
            self.said(SAID_IN_WORDS)
        )
    }

    /// The end of its last output on one line, its lines joined by " / ",
    /// at most `max` characters.
    pub fn said(&self, max: usize) -> String {
        let line = self
            .last_output
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect::<Vec<_>>()
            .join(" / ");
        crate::crew::tail_chars(&line, max).to_string()
    }
}

/// A session restarted with work of its own running, which the restart
/// stopped: when, and how much. It is told, and re-checks it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Restarted {
    pub at: DateTime<Utc>,
    /// How many background tasks and subagents were stopped.
    pub stopped: u32,
}

impl Restarted {
    /// "restarted 18:32, re-checking its work": what it is on, in `tz`.
    pub fn words(&self, tz: &chrono_tz::Tz) -> String {
        format!(
            "restarted {}, re-checking its work",
            self.at.with_timezone(tz).format("%H:%M")
        )
    }
}

/// A sidebar group, as a session or agent in it names it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupRef {
    pub id: String,
    pub name: String,
}

impl SessionView {
    /// What to call it: the person's name for it, else the hub's.
    pub fn label(&self) -> &str {
        self.display_name.as_deref().unwrap_or(&self.name)
    }

    /// The words the person may find it by: both names, its folder, its
    /// group, its goal.
    pub fn search_text(&self) -> String {
        let folder = std::path::Path::new(&self.cwd)
            .file_name()
            .map(|f| f.to_string_lossy().into_owned())
            .unwrap_or_default();
        [
            self.display_name.as_deref().unwrap_or_default(),
            &self.name,
            &folder,
            self.group.as_ref().map_or("", |g| g.name.as_str()),
            &self.goal,
        ]
        .join(" ")
        .to_lowercase()
    }

    pub fn new(
        r: &SessionRecord,
        live: bool,
        current_tool: Option<String>,
        pending: Option<PendingApproval>,
    ) -> Self {
        Self {
            id: r.id,
            engine: r.engine,
            view: r.view,
            caps: r.caps(),
            name: r.name.clone(),
            goal: r.goal.clone(),
            cwd: r.cwd.clone(),
            branch: r.branch.clone(),
            origin: r.origin,
            state: r.state,
            live,
            cli_session_id: r.cli_session_id.clone(),
            last_prompt: r.last_prompt.clone(),
            last_reply: r.last_reply.clone(),
            current_tool,
            pending,
            asks_in_dialog: false,
            approvals: r.approvals,
            approve_for_me: r.approve_for_me,
            fast: r.fast,
            model: r.model.clone(),
            account: None,
            switching_to: None,
            terminal_id: r.terminal_id,
            fixed_ground: None,
            display_name: r.display_name.clone(),
            group: None,
            background: None,
            restarted: None,
            asked: r.asked.clone().filter(|_| r.state == SessionState::Asking),
            prompts: 0,
            interrupted: false,
            reading: false,
            mode: None,
            network: None,
            waits_on_you: None,
            boss_has: None,
            failure: None,
            failed: None,
            exited: None,
            deps: None,
            waits: None,
            untrusted: None,
            model_held: None,
            created_at: r.created_at,
            updated_at: r.updated_at,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum DeskEvent {
    Snapshot {
        sessions: Vec<SessionView>,
        restore: Vec<SessionView>,
        rooms: Vec<crate::rooms::Room>,
        terminals: Vec<crate::service::TerminalView>,
        layout: crate::service::Layout,
    },
    /// One of the person's settings changed (`memory.paused`,
    /// `memory.group.<id>`, `memory.session.<id>` for a session's own
    /// switch): read it again.
    Setting {
        key: String,
    },
    /// The sidebar's groups changed; the whole layout as it now is.
    Layout {
        layout: crate::service::Layout,
    },
    Terminal {
        terminal: Box<crate::service::TerminalView>,
    },
    TerminalRemoved {
        id: Uuid,
    },
    Session {
        session: Box<SessionView>,
    },
    Removed {
        id: Uuid,
    },
    Room {
        room: Box<crate::rooms::Room>,
    },
    RoomRemoved {
        id: Uuid,
    },
    RoomMessage {
        message: Box<crate::rooms::RoomMessage>,
    },
    /// Something that happened on the crew, as Activity records it.
    Activity {
        event: Box<crate::crew::Event>,
    },
    /// A read point moved: every window hears it.
    Read {
        place: crate::reads::ReadPlace,
        point: crate::reads::ReadPoint,
    },
    /// What a session spent changed: its engine's record was read.
    Spend {
        session: Uuid,
    },
    /// The person's engine accounts changed: all of them as they now are.
    Accounts {
        accounts: Vec<crate::engine_accounts::AccountView>,
        needs: Vec<crate::engine_accounts::AccountNeed>,
        #[serde(rename = "autoSwitch")]
        auto_switch: bool,
        problems: Vec<crate::engine_accounts::ProblemView>,
        /// The key this computer's CLI sign-in's plan card has.
        #[serde(rename = "ownPlanKey")]
        own_plan_key: Option<String>,
    },
    /// Signing in to an account through its engine's own command moved on.
    AccountSignIn {
        #[serde(rename = "signIn")]
        sign_in: crate::engine_accounts::SignInView,
    },
    /// The budgets changed: all of them as they now are.
    Budgets {
        budgets: Vec<workforce_core::budget::Budget>,
    },
    /// Where a breaker stands changed.
    Breaker {
        breaker: Box<crate::service::BreakerView>,
    },
    /// A message on a session's line was sent, or moved on (delivered,
    /// answered, edited); `removed` once the person took it back.
    Line {
        message: Box<crate::line::LineMessage>,
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        removed: bool,
    },
    /// A boss took a session on or let it go, or its wheel changed hands.
    Charge {
        charge: Box<crate::service::ChargeView>,
    },
    /// A boss's plan was made or changed: proposed, approved, edited,
    /// paused, dropped or done.
    Plan {
        plan: Box<crate::service::PlanSummary>,
    },
    /// A finished or ended plan was removed: its tickets stay, as no plan's.
    PlanRemoved {
        id: Uuid,
    },
    /// A handover note's draft changed: its old boss wrote it.
    Handover {
        handover: Box<crate::moves::Handover>,
    },
    /// A board's ticket was made or changed.
    Ticket {
        ticket: Box<crate::service::TicketView>,
    },
    TicketRemoved {
        id: Uuid,
    },
    /// A board was made or changed.
    Board {
        board: Box<crate::board::Board>,
    },
    BoardRemoved {
        id: Uuid,
    },
    /// A key of Desk's own state changed; `value` is `null` once removed.
    State {
        key: String,
        value: serde_json::Value,
    },
}

impl DeskEvent {
    /// The event as a phone is told it: none for what a phone may not read
    /// (`crates/hub/src/desk_phones/routes.rs` says which routes it may).
    pub fn for_phone(self) -> Option<Self> {
        match self {
            Self::Snapshot {
                sessions,
                restore,
                rooms: _,
                terminals,
                layout,
            } => Some(Self::Snapshot {
                sessions,
                restore,
                rooms: Vec::new(),
                terminals,
                layout,
            }),
            Self::Layout { .. }
            | Self::Terminal { .. }
            | Self::TerminalRemoved { .. }
            | Self::Session { .. }
            | Self::Removed { .. }
            | Self::Line { .. } => Some(self),
            Self::Setting { .. }
            | Self::Room { .. }
            | Self::RoomRemoved { .. }
            | Self::RoomMessage { .. }
            | Self::Activity { .. }
            | Self::Read { .. }
            | Self::Spend { .. }
            | Self::Accounts { .. }
            | Self::AccountSignIn { .. }
            | Self::Budgets { .. }
            | Self::Breaker { .. }
            | Self::Charge { .. }
            | Self::Plan { .. }
            | Self::PlanRemoved { .. }
            | Self::Handover { .. }
            | Self::Ticket { .. }
            | Self::TicketRemoved { .. }
            | Self::Board { .. }
            | Self::BoardRemoved { .. }
            | Self::State { .. } => None,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NewSession {
    pub engine: Engine,
    /// Where it runs; the engine's default view ([`crate::engine::views`])
    /// when not said.
    #[serde(default)]
    pub view: Option<View>,
    pub name: String,
    pub cwd: String,
    #[serde(default)]
    pub goal: String,
    #[serde(default)]
    pub worktree: Option<String>,
    /// The separate copy is a new branch, never an existing one: `worktree`
    /// is where its name starts, and the first of `name`, `name-2`, … that
    /// no branch or copy has yet is taken (New session's "separate copy").
    #[serde(default)]
    pub fresh_worktree: bool,
    /// `worktree`'s folder held by something else: made beside it
    /// ([`crate::worktree::OnTaken::Beside`]), not refused. Desk's own word
    /// for a boss that acts fully, never a caller's.
    #[serde(skip)]
    pub worktree_beside: bool,
    #[serde(default)]
    pub prompt: Option<String>,
    #[serde(default)]
    pub approvals: Option<Approvals>,
    /// Codex only: its own reviewer answers its approvals.
    #[serde(default)]
    pub approve_for_me: bool,
    /// Codex only: it asks the ChatGPT backend's faster tier ("Fast mode"),
    /// which can use the plan's limits sooner.
    #[serde(default)]
    pub fast: bool,
    /// The model it runs, as its engine names it (`opus`, `gpt-6.1-sol`):
    /// absent or blank, the engine's own default. A name that could read as
    /// anything but a model's on its command line is refused
    /// ([`crate::plan::model_ok`]).
    #[serde(default)]
    pub model: Option<String>,
    /// The person's account it runs on: absent, the engine's default
    /// account; `null`, the CLI's own sign-in on this computer.
    #[serde(default, deserialize_with = "present")]
    pub account: Option<Option<Uuid>>,
    /// Added to the CLI's environment, as a terminal's is: Desk's plugin
    /// folder in `CLAUDE_CODE_PLUGIN_DIRS`.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// The sidebar group it starts in, before it runs; none, where new
    /// sessions go.
    #[serde(default)]
    pub group: Option<String>,
    /// The pull request it is started to review: Desk asks it for its
    /// verdict on that head ([`crate::plan::REVIEW_VERDICT`]) and keeps
    /// the link a review is recorded from.
    #[serde(default)]
    pub review_of: Option<crate::plan::ReviewOf>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionPatch {
    pub name: Option<String>,
    pub goal: Option<String>,
    pub approvals: Option<Approvals>,
    /// The person's name for it; `null` (or blank) clears it.
    #[serde(default, deserialize_with = "present")]
    pub display_name: Option<Option<String>>,
}

/// A field that may be absent (`None`), `null` (`Some(None)`) or a value.
pub fn present<'de, D, T>(d: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(d).map(Some)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    Allow,
    Deny,
    Terminal,
    /// Allow it and what is like it for the rest of the session (Codex).
    AllowForSession,
    /// Deny it and end the turn (Codex).
    Cancel,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_session_moved_to_another_folder_loses_the_persons_choice() {
        let mut r = SessionRecord {
            folder_chosen: true,
            cwd: "/dev/acme-api".into(),
            ..crate::store::tests::record_fixture("claude")
        };
        r.moved_to("/dev/acme-api".into());
        assert!(r.folder_chosen, "the same folder is still theirs");
        r.moved_to("/dev/elsewhere".into());
        assert!(!r.folder_chosen);
        assert_eq!(r.cwd, "/dev/elsewhere");
    }

    #[test]
    fn running_states_become_interrupted_or_stopped_when_lost() {
        assert_eq!(
            SessionState::Working.after_loss(),
            SessionState::Interrupted
        );
        assert_eq!(
            SessionState::Blocked.after_loss(),
            SessionState::Interrupted
        );
        assert_eq!(
            SessionState::Starting.after_loss(),
            SessionState::Interrupted
        );
        assert_eq!(SessionState::Done.after_loss(), SessionState::Stopped);
        assert_eq!(SessionState::Asking.after_loss(), SessionState::Stopped);
        assert_eq!(SessionState::Idle.after_loss(), SessionState::Stopped);
        assert_eq!(SessionState::Closed.after_loss(), SessionState::Closed);
    }

    #[test]
    fn text_enums_round_trip() {
        for s in [
            SessionState::Starting,
            SessionState::Working,
            SessionState::Blocked,
            SessionState::Asking,
            SessionState::Done,
            SessionState::Idle,
            SessionState::Interrupted,
            SessionState::Stopped,
            SessionState::Closed,
        ] {
            assert_eq!(SessionState::parse(s.as_str()).unwrap(), s);
        }
        assert!(Engine::parse("grok").is_err());
    }
}
