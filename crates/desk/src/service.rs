//! The desk: every session the hub hosts or has seen, their live terminals,
//! and the registry that lets them come back after a restart.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use std::time::{Duration, SystemTime};

use chrono::{DateTime, Utc};
use eyre::Result;
use parking_lot::Mutex;
use serde_json::Value;
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use tracing::Instrument;
use uuid::Uuid;
use workforce_common::model_limit::{self, ModelHold};

use crate::adopt::{self, External, HubInternal};
use crate::asking::{self, Asked, Call, Denied, Reading};
use crate::background::{Background, CutOff, Reported, TaskKind};
use crate::boss_notice::{Happened, SessionChange};
use crate::claude::{self, Hook};
use crate::codex::{self, AppServer, CodexEvent, Seen};
use crate::crew::{self, By, Event, Kind, Party};
use crate::engine::{self, Installed, SignIns, View};
use crate::first_run;
use crate::floor::{Outcome, Scope, Subject, SubjectKey, Turn, TurnLog, TurnOp};
use crate::given::{self, Given, Giver};
use crate::holder::{Held, Holder};
use crate::model::{
    Approvals, Decision, DeskEvent, Engine, Exited, ListedSession, NewSession, Origin,
    PendingApproval, SessionPatch, SessionRecord, SessionState, SessionView, DIALOG_TOOL,
    TRUST_TOOL,
};
use crate::procs;
use crate::pty::{Exit, Pty};
use crate::rooms::{
    channel_for, place_in_timeline, slug_for, steps_refused, Member, NewMessage, NewRoom, Page,
    Posted, Room, RoomMessage, RoomPatch, SearchFilters, SearchHit, Span, DESK, MAX_HOPS,
    THREAD_GONE, TURN_BUDGET, YOU,
};
use crate::runs_on::RunsOn;
use crate::store::DeskStore;
use crate::transcript;
use crate::usage::{LocalPlan, PlanSink};
use crate::worktree;
use crate::{devin, devin_config};

mod accounts;
mod asks;
mod engine_sign_ins;
mod failover;
mod identities;
mod usage_reads;
pub use accounts::Added;
mod board;
mod board_sync;
mod ticket_comments;
mod ticket_files;
pub use board::{
    AssignTo, BoardPatch, ChargedTo, Found, MachineSessionFor, Move, NewBoard, NewSessionFor,
    NewTicket, StartText, TicketPatch, TicketQuery, TicketView,
};
pub use board_sync::{check_hub_id, check_hub_url, hub_id_for_url, LinkBoard};
pub use ticket_comments::{CommentPost, PostVia};
pub use ticket_files::{FileBytes, READ_FRESH};
mod breaker;
mod charge;
pub use charge::{ChargeView, DialogAnswerer};
mod codex_terminals;
mod codex_wait;
mod copies;
mod deps;
mod devin_sessions;
#[cfg(test)]
mod devin_tests;
mod dialogs;
#[cfg(test)]
mod dialogs_tests;
#[cfg(test)]
mod given_tests;
mod grants;
#[cfg(test)]
mod grants_tests;
mod groups;
mod handoff;
#[cfg(test)]
mod handoff_tests;
mod knows;
mod knows_sync;
pub use handoff::{HandedOff, HandoffPreview, Hop, LineageView};
pub use knows::HAND_NEED;
pub use knows_sync::Gather as KnowsGather;
mod issues;
mod lifecycle;
mod line;
mod machine_handoff;
#[cfg(test)]
mod machine_handoff_tests;
mod machine_memory;
#[cfg(test)]
mod machine_memory_tests;
#[cfg(test)]
mod phone_tests;
mod picture;
pub use lifecycle::{Clearing, Closing, Hidden, KeptSession, Removal, Removed};
#[cfg(test)]
mod accounts_tests;
#[cfg(test)]
mod asks_tests;
#[cfg(test)]
mod breaker_tests;
#[cfg(test)]
mod codex_asks_tests;
#[cfg(test)]
mod codex_real_tests;
#[cfg(test)]
mod codex_resume_tests;
mod ledger;
mod plans;
pub use plans::{
    Changed, NewPlan, OnDrop, PlanDetail, PlanEdit, PlanSummary, PlanTicketView, Regrouped,
    StartRefused, Started,
};
#[cfg(test)]
mod lifecycle_tests;
mod memory;
mod memory_derive;
#[cfg(test)]
mod memory_derive_tests;
mod memory_index;
#[cfg(test)]
mod memory_index_tests;
mod memory_line;
#[cfg(test)]
mod memory_line_tests;
mod memory_recall;
mod model_moves;
#[cfg(test)]
mod model_tests;
mod modes;
mod moves;
mod session_account;
#[cfg(test)]
mod session_account_tests;
pub use session_account::{AccountAnswer, AccountRead, Moment as AccountMoment};
#[cfg(test)]
mod moves_tests;
#[cfg(test)]
mod rooms_tests;
pub use moves::{EffectView, HandoverView, MoveAsk, MoveCommit, MoveDone, MovePreview, SentNote};
mod scopes;
pub use scopes::Boss;
mod finish;
#[cfg(test)]
mod scopes_tests;
mod sight;
#[cfg(test)]
mod sight_tests;
mod terminals;
mod transition;
mod unread;
mod urgent;
#[cfg(test)]
mod urgent_tests;
mod worktree_hold;

use transition::Transition;

pub use grants::{GrantView, GrantWritten, GrantsView, Native, Paused};
pub use groups::{
    local_agent_item, session_item, Group, Import, Imported, Layout, Ungrouped, UNGROUPED,
    UNGROUPED_NAME,
};
pub(crate) use groups::{put_layout_in, Orphaned};
pub use sight::{
    ProcessRow, ProcessTree, Processes, RecordInfo, Sample, SightOptions, Transcript,
    TranscriptAsk, Unshown,
};

pub use breaker::{
    agent_subject, plan_subject, pool_subject, session_subject, AgentSpend, AgentVerdict,
    BreakerOf, BreakerView, BudgetPatch, BudgetView, BudgetsView, NewBudget, Rules,
};
pub use ledger::{LedgerPage, SpendQuery};
pub use line::{LineError, Sender, SessionMcp, Words};
pub use memory::{
    GroupMemoryChange, MemoryHitView, MemorySearch, MemorySettingsChange, SessionMemory,
};
pub use memory_derive::ItemChange;
pub use terminals::{NewTerminal, TerminalPatch, TerminalRecord, TerminalState, TerminalView};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestorePolicy {
    Ask,
    Auto,
    Off,
}

/// Whether the agent with this id runs in Fast mode (`[llm] fast`).
pub type AgentFast = Arc<dyn Fn(&str) -> bool + Send + Sync>;

#[derive(Debug, Clone)]
pub struct Options {
    /// Each engine's program, as a path or a name looked up on `PATH`. An
    /// engine without one is not installed.
    pub programs: BTreeMap<Engine, PathBuf>,
    /// Environment the CLIs run with: the user's login environment.
    /// `CLAUDE*` variables are removed before use.
    pub env: BTreeMap<String, String>,
    /// Where per-session sockets live (keep the path short: macOS caps
    /// socket paths at 104 bytes).
    pub run_dir: PathBuf,
    pub scrollback_bytes: usize,
    pub approval_timeout: Duration,
    pub restore: RestorePolicy,
    /// How often other terminals' Claude Code sessions are looked for;
    /// `None` turns adoption off.
    pub adopt_every: Option<Duration>,
    /// How often Desk looks for logins whose plans it should read itself
    /// ([`usage_reads`]); `None` leaves them to what sessions report.
    pub read_usage_every: Option<Duration>,
    /// The PTY holder that keeps terminals across hub restarts; without
    /// one (or while it can't be reached) they are the hub's own children.
    pub holder: Option<HolderOptions>,
    /// What the hub runs `claude` in and as itself: never adopted.
    pub hub_internal: HubInternal,
    /// Where the person's engine accounts' sign-ins are kept; none: Desk
    /// keeps no accounts, and every session runs on its CLI's own sign-in.
    pub account_keys: Option<Arc<dyn crate::engine_accounts::Keys>>,
    /// Which sessions may message each other on Desk's line.
    pub line_reach: crate::line::Reach,
    /// What session memory keeps, from `[desk.memory]`.
    pub memory: crate::memory::MemoryOptions,
    /// Whether this is a machine's hub, and how long grants last
    /// (`[desk.bosses]`).
    pub bosses: crate::grant::BossOptions,
    /// How Desk samples what runs in its sessions.
    pub sight: SightOptions,
}

#[cfg(test)]
impl Options {
    /// These options with `engine` run as `program`.
    pub(crate) fn with_program(mut self, engine: Engine, program: PathBuf) -> Self {
        self.programs.insert(engine, program);
        self
    }
}

#[derive(Debug, Clone)]
pub struct HolderOptions {
    pub socket: PathBuf,
    pub token: String,
}

/// Why Desk can't answer a request: Claude Code's own dialog in its
/// terminal asks it now.
pub const ASKED_IN_TERMINAL: &str = "the terminal is asking for this one";

/// How the refusal of a boss's answer says that Desk is still starting: a
/// plumbing failure that passes, never a reason to hand the request to the
/// person. See [`still_starting`].
pub const STARTING: &str = "Desk is still starting";

/// Whether `refused`, why Desk refused a boss's answer, is only that Desk
/// is still starting ([`STARTING`]): the answer is tried again later.
pub fn still_starting(refused: &str) -> bool {
    refused.contains(STARTING)
}

/// Why Desk takes no answer to a request: it was answered already.
pub const ALREADY_ANSWERED: &str = "already answered";

/// Why nothing is typed into a session: a dialog shows in its terminal,
/// and the Enter after a prompt would answer it.
pub const WAITING_ON_DIALOG: &str =
    "That session is waiting on a permission prompt; answer or clear it first.";

#[derive(Debug, thiserror::Error)]
pub enum DeskError {
    #[error("no such session")]
    NotFound,
    #[error("{0}")]
    Conflict(String),
    /// A request asks something else by now than what was judged.
    #[error("it asks something else now: read it again")]
    AskedAnew,
    /// A change only a move may make: the sidebar's own routes would put a
    /// session in another boss's part of Desk. Answered as a 409 with its
    /// own `code`, so a client asks the person rather than reading the
    /// layout again and retrying.
    #[error(
        "That would put a session in a group another boss oversees. Move it with the Move \
         dialog, which shows what moves and lets you write the new boss's note."
    )]
    CrossesBoss,
    #[error("{0}")]
    Invalid(String),
    /// A plan's ticket started for its boss while this machine doesn't hold
    /// that plan's grant for that boss ([`crate::Desk::create_held`]):
    /// answered as a 409 with its own `code`, so the start waits for it.
    #[error("{0}")]
    NotHeld(String),
    /// A start's worktree is held by something else ([`worktree::Unmade::Taken`]),
    /// or by the session (`holder`) still running in it: answered as a 409
    /// with its own `code` and `holder`, so a plan pauses on it rather than
    /// trying it again.
    #[error("{why}")]
    WorktreeTaken { why: String, holder: Option<Uuid> },
    /// A move to a login that may be at its plan's limit, where it could use
    /// extra usage: answered as a 409 with its own `code`, so a client warns
    /// the person and asks again with their yes ([`MayCost::PersonSaidYes`]).
    #[error("{0}")]
    AtLimit(String),
    /// `session`, started for a ticket, runs, though what was asked with it
    /// wasn't all done.
    #[error("{why}")]
    Running { session: Uuid, why: String },
    /// A grant asked to last longer than this engine gives, `most` hours.
    /// Answered as a 400 with its own `code` and `mostHours`.
    #[error("{why}")]
    TooLong { most: u32, why: String },
    #[error(transparent)]
    Internal(#[from] eyre::Report),
}

/// Whether what is asked for may use extra usage, which is charged. Only a
/// move by hand makes it so: what Desk, an agent or a boss asks for never
/// does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MayCost {
    No,
    /// A move by hand from an app that can't show the warning: checked with
    /// a call, as it was before the warning, whatever the login's limit.
    OlderApp,
    /// The person's own yes, given once warned.
    PersonSaidYes,
}

type Answer = oneshot::Sender<Value>;

pub(crate) struct Live {
    pub(crate) pty: Arc<Pty>,
    token: String,
    current_tool: Option<String>,
    pending: Option<PendingApproval>,
    answer: Option<Answer>,
    ended: bool,
    stopping: bool,
    _codex: Option<CodexLink>,
    /// The Desk terminal it runs in: its PTY is the terminal's, which
    /// outlives it.
    terminal: Option<Uuid>,
    /// The terminal ground its CLI took its colours from at its start, for
    /// a CLI that reads them only then (Codex): [`SessionView::fixed_ground`].
    fixed_ground: Option<crate::vt::Ground>,
    /// What it started that still runs.
    background: Background,
    /// What already ran under its Codex app-server when its turn began.
    baseline: Option<HashSet<u32>>,
    /// How many prompts the person has given it while it ran here.
    prompts: u64,
    /// What auto mode refused in the turn it is on.
    denials: Vec<Denied>,
    /// Tool calls the person allowed for the rest of the session.
    allowed: HashSet<Call>,
    /// Its CLI was launched with the pre-tool hook that fails closed
    /// ([`claude::hook_settings_for`]): only then may a boss served from a
    /// grant run it.
    fail_closed: bool,
    /// Its turn was ended from Desk (Esc), which Claude Code reports no
    /// hook for.
    interrupted: bool,
    /// How many of its turns have ended while it ran here.
    ends: u64,
    /// When the last of them ended.
    ended_at: Option<DateTime<Utc>>,
    /// The turn end whose reply the hub's model is reading, while it is:
    /// its turn stays open on the floor until the model says.
    reading: Option<u64>,
    /// Ended from Desk: closed, not stopped, once its process has gone.
    closing: bool,
    /// The Codex requests Desk can answer, oldest first: its pending
    /// approval is the first's.
    codex_asks: Vec<CodexAsk>,
    /// One of its commands changed directory: where a later one runs is
    /// what its engine says, or unknown.
    moved: bool,
    /// Answers Desk sent Codex, by request, until Codex is told them (or
    /// was answered in the terminal first): what Activity then says.
    codex_sent: HashMap<String, CodexSent>,
    /// What its breaker has for it in this run: see [`breaker::LiveBreaker`].
    breaker: breaker::LiveBreaker,
    /// Who raised its pending wait, while one is: the main thread's (a
    /// question, a permission) is not a sub-agent's to end.
    held: Option<Raised>,
    /// The question the main thread asks, while it is open: kept apart, so
    /// a sub-agent's permission shown in front of it, once that ends, gives
    /// way to it again.
    open_question: Option<(PendingApproval, Raised)>,
    /// The question Codex asks in its terminal (`item/tool/requestUserInput`,
    /// an MCP server's request), by its request's id: only the terminal
    /// answers it.
    codex_question: Option<(Value, PendingApproval)>,
    /// What Codex waits on that Desk doesn't answer.
    codex_wait: codex_wait::CodexWait,
    /// Its boss approved the plan it presents (that plan, in full, and
    /// when): that plan's permission check is allowed in the person's
    /// place, once, while they aren't in control. Gone when the person
    /// drives it, or its main thread goes on or presents another plan.
    plan_approved: Option<(String, std::time::Instant)>,
    /// The calls each thread (the main thread's, `None`, or a sub-agent's)
    /// started that haven't ended, oldest first: Claude Code runs some side
    /// by side, and a permission request names none of them.
    flights: HashMap<Option<String>, Vec<Flight>>,
    /// Asks raised while another showed, oldest first: each shows once
    /// those in front of it end, and none of them is lost meanwhile.
    behind: Vec<Behind>,
    /// On the CLI's own sign-in, the identity key it was signed in as when
    /// this session started on it (or signed in again inside): a `/login`
    /// elsewhere since may not have changed it for this process.
    own_key: Option<String>,
    /// When its process started here, or the hub took it back: a `/login`
    /// its transcript shows after this is a sign-in inside it.
    started_at: DateTime<Utc>,
    /// While its CLI's own dialog holds it ([`crate::dialog`]): the state
    /// it goes back to once that is gone.
    after_dialog: Option<SessionState>,
    /// Its CLI didn't trust its folder as it started: the person approves
    /// it in its terminal.
    untrusted: bool,
}

/// A call a thread started that hasn't ended.
#[derive(Debug, Clone)]
pub(crate) struct Flight {
    id: String,
    tool: String,
    input: Value,
}

/// An ask waiting behind the one shown: what it asks, who raised it, and
/// Desk's way to answer it, while Desk holds its hook open.
pub(crate) struct Behind {
    pending: PendingApproval,
    raised: Raised,
    answer: Option<Answer>,
}

/// What raised a Claude Code session's pending wait (the one with `pending`'s
/// id): the sub-agent it came from, if any, and the call that asked it, for
/// a question, which only that call's end answers.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Raised {
    pending: Uuid,
    agent: Option<String>,
    /// It is a question (or a plan) a tool asks, not a permission.
    question: bool,
    call: Option<String>,
}

impl Live {
    /// The main thread's question is over: it no longer waits, nor shows.
    fn end_question(&mut self) {
        if self.open_question.take().is_some() && self.holder().is_some_and(|h| h.question) {
            self.pending = None;
            self.held = None;
        }
    }

    /// What raised its pending wait, while it waits.
    fn holder(&self) -> Option<&Raised> {
        let pending = self.pending.as_ref()?;
        self.held.as_ref().filter(|h| h.pending == pending.id)
    }

    /// Whether its pending wait is a question its dialog asks
    /// ([`Desk::asks_in_dialog`]).
    fn asks_in_dialog(&self) -> bool {
        let Some(p) = self.pending.as_ref() else {
            return false;
        };
        self.holder().is_some_and(|h| h.question)
            || self
                .open_question
                .as_ref()
                .is_some_and(|(q, _)| q.id == p.id)
            || self
                .codex_question
                .as_ref()
                .is_some_and(|(_, q)| q.id == p.id)
    }

    /// Whether a hook from `inside` (a sub-agent, or the main thread) about
    /// the call `call`, which ended, leaves its pending wait be: a
    /// sub-agent's tools don't end what another thread waits on; an ask
    /// raised by a call waits for that call's own end, not another's run
    /// beside it; and one whose call isn't known waits while its thread
    /// still has a call running, which may be its own.
    fn holds_against(&self, inside: Option<&str>, call: Option<&str>) -> bool {
        if self.pending.is_none() {
            return false;
        }
        let held = self.holder();
        if let Some(agent) = inside {
            if held.is_none_or(|h| h.agent.as_deref() != Some(agent)) {
                return true;
            }
        }
        held.is_some_and(|h| match (h.call.as_deref(), call) {
            (Some(asked), Some(ended)) => asked != ended,
            // Not its own thread's call: whichever it asks about, it isn't
            // this one.
            (None, Some(_)) if h.agent.as_deref() != inside => true,
            (None, Some(_)) => self.flights.get(&h.agent).is_some_and(|f| !f.is_empty()),
            _ => false,
        })
    }

    /// `thread` started the call `id`, `tool` on `input`.
    fn started(&mut self, thread: Option<String>, id: String, tool: &str, input: Value) {
        let flights = self.flights.entry(thread).or_default();
        if flights.iter().all(|f| f.id != id) {
            flights.push(Flight {
                id,
                tool: tool.to_string(),
                input,
            });
        }
    }

    /// The call `id` ended (or was refused): it runs no more, and an ask
    /// of it waiting behind the one shown goes. Whether one did.
    fn landed(&mut self, id: &str) -> bool {
        self.flights
            .values_mut()
            .for_each(|f| f.retain(|f| f.id != id));
        let before = self.behind.len();
        self.behind.retain(|b| b.raised.call.as_deref() != Some(id));
        before != self.behind.len()
    }

    /// The call a permission `thread` asks for, `tool` on `input`, is
    /// about: the one of its calls running that matches it, or, with no
    /// match, the only one it has running. Two alike, or several and none
    /// alike, and which isn't known.
    fn call_asked(&self, thread: &Option<String>, tool: &str, input: &Value) -> Option<String> {
        let flights = self.flights.get(thread)?;
        let alike: Vec<&Flight> = flights
            .iter()
            .filter(|f| f.tool == tool && f.input == *input)
            .collect();
        match (alike.as_slice(), flights.as_slice()) {
            ([one], _) => Some(one.id.clone()),
            ([], [only]) => Some(only.id.clone()),
            _ => None,
        }
    }

    /// The call a prompt only its terminal's dialog shows is most likely
    /// about (Claude Code's notice names no call): `thread`'s only running
    /// call, else the only call running anywhere. None when it can't be told.
    fn dialog_call(&self, thread: &Option<String>) -> Option<&Flight> {
        match self.flights.get(thread).map(Vec::as_slice) {
            Some([one]) => Some(one),
            // A notice that names no thread (the main one's, or Claude
            // Code's for a sub-agent): the one call running anywhere. One
            // that names its thread is never given another thread's call.
            _ if thread.is_none() => {
                let mut all = self.flights.values().flatten();
                match (all.next(), all.next()) {
                    (Some(one), None) => Some(one),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// `thread` went on to the call `call`: what it asked of a call that
    /// has since ended is over. Not an ask whose call still runs (one run
    /// beside it may start meanwhile), nor one whose call isn't known, nor
    /// one whose hook Desk still holds open. Whether one ended.
    fn went_past(&mut self, thread: Option<&str>, call: Option<&str>) -> bool {
        let stale = self.answer.is_none()
            && self.holder().is_some_and(|h| {
                h.agent.as_deref() == thread
                    && h.call.as_deref().is_some_and(|asked| {
                        Some(asked) != call
                            && !self
                                .flights
                                .get(&h.agent)
                                .is_some_and(|f| f.iter().any(|f| f.id == asked))
                    })
            });
        if stale {
            self.ask_ended();
        }
        stale
    }

    /// Its pending ask is over: the oldest waiting behind it shows next,
    /// else the main thread's question, while it is open behind it.
    fn ask_ended(&mut self) {
        self.pending = None;
        self.held = None;
        self.answer = None;
        if !self.behind.is_empty() {
            let next = self.behind.remove(0);
            self.pending = Some(next.pending);
            self.held = Some(next.raised);
            self.answer = next.answer;
        } else if let Some((mut question, raised)) = self.open_question.clone() {
            // Nothing holds it for an answer any more: its dialog asks.
            question.answerable = false;
            self.pending = Some(question);
            self.held = Some(raised);
        }
    }

    /// What `agent` (a sub-agent) asked and ran is over with it.
    fn agent_ended(&mut self, agent: &str) {
        self.flights.remove(&Some(agent.to_string()));
        self.behind
            .retain(|b| b.raised.agent.as_deref() != Some(agent));
        if self
            .holder()
            .is_some_and(|h| h.agent.as_deref() == Some(agent))
        {
            self.ask_ended();
        }
    }

    /// Whether the sub-agent `agent` still runs: in the background, or
    /// with a call of its own running.
    fn agent_runs(&self, agent: &str) -> bool {
        self.background.runs(agent) || self.flights.contains_key(&Some(agent.to_string()))
    }

    /// The main thread's turn ended, or another began: the ask it showed is
    /// over, unless a sub-agent still running asked it. That one waits on,
    /// shown, with Desk's way to answer it: dropping it would leave its hook
    /// answered with nothing, and its request to Claude Code's own dialog,
    /// in front of everything asked after it.
    fn main_ask_over(&mut self) {
        let runs = self
            .holder()
            .and_then(|h| h.agent.as_deref())
            .is_some_and(|a| self.agent_runs(a));
        if !runs {
            self.pending = None;
            self.held = None;
            self.answer = None;
        }
    }

    /// The main thread's turn is over: nothing it ran runs, and nothing
    /// asked in it waits; but what a sub-agent still running asked waits
    /// on, Desk's way to answer it too, and shows once nothing else does.
    /// Whether an ask shows.
    fn turn_over(&mut self) -> bool {
        self.flights.remove(&None);
        let runs: Vec<bool> = self
            .behind
            .iter()
            .map(|b| {
                b.raised
                    .agent
                    .as_deref()
                    .is_some_and(|a| self.agent_runs(a))
            })
            .collect();
        let mut runs = runs.into_iter();
        self.behind.retain(|_| runs.next().unwrap_or(false));
        if self.pending.is_none() && !self.behind.is_empty() {
            self.ask_ended();
        }
        self.pending.is_some()
    }

    /// Every ask it has open now, each once: what Desk keeps of them, and
    /// what backs the floor's waits.
    fn open_asks(&self) -> Vec<asks::KeptAsk> {
        let main = self.open_question.as_ref().map(|(p, _)| p.id);
        let shown = self.pending.iter().map(|p| {
            let raised = self.held.as_ref().filter(|h| h.pending == p.id);
            asks::KeptAsk::of(p, raised, main == Some(p.id))
        });
        let question = self
            .open_question
            .iter()
            .map(|(p, raised)| asks::KeptAsk::of(p, Some(raised), true));
        let codex = self
            .codex_asks
            .iter()
            .map(|a| &a.pending)
            .chain(self.codex_question.iter().map(|(_, p)| p))
            .map(|p| asks::KeptAsk::of(p, None, false));
        let behind = self
            .behind
            .iter()
            .map(|b| asks::KeptAsk::of(&b.pending, Some(&b.raised), false));
        let mut seen = HashSet::new();
        shown
            .chain(behind)
            .chain(question)
            .chain(codex)
            .filter(|a| seen.insert(a.key.clone()))
            .collect()
    }
}

/// A Codex request Desk can answer: its JSON-RPC id, and the pending
/// approval it is.
#[derive(Debug, Clone)]
struct CodexAsk {
    request: Value,
    pending: PendingApproval,
}

/// An answer Desk sent one of Codex's requests.
#[derive(Debug, Clone)]
struct CodexSent {
    pending: PendingApproval,
    decision: Decision,
    by: By,
}

impl Live {
    /// Ends the session's processes, wherever they run (a terminal's shell
    /// is the terminal's to end).
    fn end(&self) {
        if self.terminal.is_none() {
            self.pty.kill();
        }
        if let Some(codex) = &self._codex {
            codex.stop();
        }
    }
}

/// A Codex session's app-server: the hub's child, or the holder's.
enum Server {
    Local(AppServer),
    Held(Arc<Pty>),
}

impl Server {
    fn socket(&self, fallback: &Path) -> PathBuf {
        match self {
            Self::Local(s) => s.socket.clone(),
            Self::Held(_) => fallback.to_path_buf(),
        }
    }

    fn pid(&self) -> Option<u32> {
        match self {
            Self::Local(s) => s.pid(),
            Self::Held(pty) => pty.pid(),
        }
    }
}

/// How long an adopted Codex session waits for Codex to say what its
/// thread runs in before it is taken to run in what it should.
const SETTLE_WITHIN: Duration = if cfg!(test) {
    Duration::from_millis(1500)
} else {
    Duration::from_secs(30)
};

/// A Codex session's app-server and observer; dropping it stops the
/// observer, and the app-server when it is the hub's own.
struct CodexLink {
    server: Server,
    /// Where the app-server listens.
    socket: PathBuf,
    watch: CancellationToken,
    /// Answers to what it asks, to its observer.
    replies: mpsc::UnboundedSender<codex::Reply>,
    /// What its breaker says into its running turn, to its observer.
    steers: mpsc::UnboundedSender<String>,
    /// The person's line messages (row and text) said into its running turn.
    line_steers: mpsc::UnboundedSender<(Uuid, String)>,
    /// What Desk launched it in; none, the person's own.
    permissions: Option<codex::Permissions>,
    /// The mode it was launched in, from which `permissions` came.
    mode: Option<crate::mode::Mode>,
    /// How Desk knows `permissions` is what it runs in.
    settled: Settled,
    /// Whether its network is on, as Codex said it runs its thread.
    network: Option<bool>,
}

/// How Desk knows what a Codex session runs in: one adopted from an
/// earlier run of Desk runs in what Codex says its thread runs in
/// ([`Desk::codex_runs`]), never started again before that is said.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Settled {
    /// Adopted, and Codex hasn't said yet.
    Unsaid,
    /// Codex said nothing in time: taken to be what it should run in, until
    /// Codex first says.
    Taken,
    /// Desk asked for it, or Codex said it.
    Said,
}

impl CodexLink {
    /// Stops the app-server and what it started, wherever it runs, without
    /// waiting for them (see [`codex::stop_app_server`]).
    fn stop(&self) {
        match &self.server {
            Server::Local(server) => server.stop(),
            Server::Held(pty) => stop_held_server(Arc::clone(pty), self.socket.clone()),
        }
    }
}

/// Stops a holder's app-server and its workers; when its process can't be
/// confirmed to be the server's, the holder is asked to end it instead.
fn stop_held_server(pty: Arc<Pty>, socket: PathBuf) {
    let Some(pid) = pty.pid() else {
        pty.kill();
        return;
    };
    tokio::spawn(async move {
        if codex::stop_app_server(pid, &socket, codex::STOP_GRACE).await
            == codex::Stopped::Unconfirmed
        {
            tracing::warn!(
                pid,
                "codex app-server's process not confirmed; asking the holder to end it"
            );
            pty.kill();
        }
    });
}

impl Drop for CodexLink {
    fn drop(&mut self) {
        self.watch.cancel();
    }
}

/// Who closes the open item of a request answered here, and why.
pub type Answerer = (crate::open_item::ClosedBy, String);

/// How many answered requests Desk remembers who answered.
const ANSWERED_KEPT: usize = 256;

/// Who answered the latest requests answered here, kept as each is answered.
#[derive(Default)]
struct Answered(VecDeque<(Uuid, Answerer)>);

impl Answered {
    fn keep(&mut self, approval: Uuid, by: Option<&By>) {
        if self.0.len() == ANSWERED_KEPT {
            self.0.pop_front();
        }
        self.0.push_back((approval, answerer(by)));
    }

    fn of(&self, approval: Uuid) -> Option<Answerer> {
        self.0
            .iter()
            .rfind(|(a, _)| *a == approval)
            .map(|(_, who)| who.clone())
    }
}

/// Who `by` (the person when none) is, as the open item of a request they
/// answered closes.
fn answerer(by: Option<&By>) -> Answerer {
    let boss = by
        .map(|b| &b.party)
        .filter(|p| p.kind == crew::PartyKind::Manager);
    crate::open_item::answered_by(boss.unwrap_or(&crew::Party::you()))
}

#[derive(Default)]
struct State {
    /// What Desk last saw inside each working session ([`sight`]).
    sight: HashMap<Uuid, sight::Sample>,
    /// The permission mode each Claude Code session last said it runs in
    /// ([`crate::mode`]).
    modes_seen: HashMap<Uuid, crate::mode::Mode>,
    /// The mode that doesn't ask each session was last started in, as a
    /// boss kept it ([`SessionView::mode`]).
    modes_started: HashMap<Uuid, crate::mode::Mode>,
    /// The mode a boss's resume or restart carries a session's next start
    /// in, where Desk keeps none for it: the one it last ran in.
    modes_carried: HashMap<Uuid, crate::mode::Mode>,
    records: HashMap<Uuid, SessionRecord>,
    rooms: HashMap<Uuid, Room>,
    live: HashMap<Uuid, Live>,
    /// The `codex` process each terminal-hosted Codex session was bound to.
    codex_pids: HashMap<Uuid, u32>,
    /// How far each Codex session's rollout was read, and what it said.
    codex_marks: HashMap<Uuid, crate::codex_session::Mark>,
    /// Transcript mtimes already read for adopted sessions.
    seen_transcripts: HashMap<Uuid, SystemTime>,
    /// When each session came into the state it is in.
    state_since: HashMap<Uuid, DateTime<Utc>>,
    /// When each session last did something worth the person's attention:
    /// what it is unread by.
    attention: HashMap<Uuid, DateTime<Utc>>,
    /// When each session's last `working` event was recorded.
    working_noted: HashMap<Uuid, std::time::Instant>,
    /// Sessions whose next stop or resume someone's action already recorded.
    acted: HashSet<Uuid>,
    /// The person's own words to each session, until the change they
    /// start is saved.
    person_said: HashMap<Uuid, String>,
    /// Codex sessions resumed out of a dropped mode, until a turn has run
    /// in what they were put back in ([`modes::StartIn::Reset`]).
    resetting: HashSet<Uuid>,
    /// Requests Desk answered, until the change that clears them is seen.
    decided: HashSet<Uuid>,
    /// Who answered the requests Desk answered lately.
    answered: Answered,
    /// The turn each session has open in the floor's log.
    turns: HashMap<Uuid, OpenTurn>,
    /// What each running session asks the person, as last kept.
    asks: HashMap<Uuid, Vec<asks::KeptAsk>>,
    /// What Desk last asked its sessions' environment to add.
    session_env: BTreeMap<String, String>,
    terminals: HashMap<Uuid, TerminalRecord>,
    terminal_ptys: HashMap<Uuid, Arc<Pty>>,
    /// The sidebar's groups.
    layout: Layout,
    /// CLI sessions the person removed: never adopted again until they
    /// start tracking them again.
    hidden: HashSet<(Engine, String)>,
    /// Sessions forgotten while this hub runs: the registry may still hold
    /// one until the persist queue reaches it, and it is never taken back.
    forgotten: HashSet<Uuid>,
    /// Devin sessions' last runs while this hub runs: when each launched
    /// and ended ([`devin_sessions`]).
    devin_runs: HashMap<Uuid, devin_sessions::Run>,
    /// Held while a session's run ends, by session ([`Desk::run_lock`]).
    run_ending: HashMap<Uuid, Arc<tokio::sync::Mutex<()>>>,
    /// How long a run's end takes, in tests: what shows a quick resume
    /// waiting for it.
    #[cfg(test)]
    run_end_delay: Option<Duration>,
    /// How long a starting Codex TUI is watched, in tests that watch one
    /// fail to come up: [`CODEX_START_WATCH`] when unsaid.
    #[cfg(test)]
    codex_start_watch: Option<Duration>,
    /// The person's engine accounts.
    accounts: Vec<crate::engine_accounts::Account>,
    /// Signing in to new accounts, by sign-in.
    sign_in_runs: HashMap<Uuid, accounts::SignInRun>,
    /// Engines' own sign-ins under way (Codex's device sign-in), by sign-in.
    engine_sign_ins: HashMap<Uuid, engine_sign_ins::EngineSignInRun>,
    /// Sessions moving to another account once their turn ends (`None`:
    /// the CLI's own sign-in).
    switches: HashMap<Uuid, Option<Uuid>>,
    /// Who asked for each switch in `switches`: who it is said to be by
    /// when it is carried out later, never the person unless they asked.
    switch_by: HashMap<Uuid, By>,
    /// What each session's process had running when it ended, and when:
    /// told to it, by name where known, when it runs again.
    cut_off: HashMap<Uuid, CutOff>,
    /// Each session's last reply as Desk heard it whole (its card keeps a
    /// clipped one): what its boss reads.
    replies: HashMap<Uuid, crew::Reply>,
    /// Sessions run again after a restart that stopped work of theirs,
    /// until the turn that looks at it ends: what they are on now, and what
    /// was stopped, which a process ending before it is told again.
    restarted: HashMap<Uuid, (crate::model::Restarted, CutOff)>,
    /// The sessions this start found lost with the hub before it while
    /// they worked, until their bosses are told ([`Desk::tell_bosses_lost`]).
    lost_at_start: Vec<Uuid>,
    /// What Desk last read of each account's plan (`None`: the CLI's own
    /// sign-in).
    standing: HashMap<Option<Uuid>, crate::engine_accounts::Standing>,
    /// Accounts sessions were moved off at their limit, until they reset
    /// and the person is asked back.
    moved_off: Vec<identities::RawMove>,
    /// How each session's last turn ended when an API error ended it, until
    /// it is asked again ([`crate::limit`]).
    turn_failures: HashMap<Uuid, crate::limit::TurnFailure>,
    /// How each session's process last ended on its own, until it starts
    /// again ([`SessionView::exited`]).
    exited: HashMap<Uuid, Exited>,
    /// How each session's start before the one running now ended, when it
    /// ended as it started: what the next end is told apart from.
    ended_before: HashMap<Uuid, Exited>,
    /// Each session's folder's dependencies, as Desk installs them
    /// ([`SessionView::deps`]).
    deps: HashMap<Uuid, deps::Kept>,
    /// The install running into each folder, by its canonical path, and the
    /// sessions told when it ends.
    installing: HashMap<PathBuf, Vec<Uuid>>,
    /// Keeps [`Self::installing`]'s writes in turn.
    deps_writes: Arc<tokio::sync::Mutex<()>>,
    /// Which Anthropic account each of the person's accounts is, when known
    /// ([`crate::identity`]).
    links: HashMap<Uuid, crate::identity::Link>,
    /// Which one this computer's own Claude Code sign-in is, as last read.
    own_identity: Option<crate::identity::Identity>,
    /// Each side's recent plan readings, to tell which account the CLI's
    /// own sign-in is by its usage (`None`: the CLI's own).
    prints: HashMap<identities::Raw, crate::identity::Prints>,
    /// What this computer's CLI sign-in reported, by the identity it was
    /// signed in as: never another's ([`identities::Raw`]).
    own_standing: HashMap<String, crate::engine_accounts::Standing>,
    /// Sessions signed in again inside (`/login`): on the CLI's own
    /// sign-in until they start afresh.
    relogged: HashSet<Uuid>,
    /// Those of them whose reports since that `/login` aren't taken back from
    /// their account yet: never kept as signed in again, so that a hub that
    /// stops meanwhile looks for it anew at its next start.
    relogged_unsettled: HashSet<Uuid>,
    /// Which sign-in each session on the CLI's own runs on, by its identity
    /// key ([`Live::own_key`]), for the hub's next start to take it back
    /// with.
    own_keys: HashMap<Uuid, String>,
    /// The CLI sign-ins the person said are none of their accounts.
    own_none: HashSet<String>,
    /// Whether the CLI's own sign-in was read yet: until it is, its
    /// readings wait, never filed as nobody's.
    own_read: bool,
    /// Whether the last read of it said who it is, or that it is signed out:
    /// until one does, a hold on any Claude login may be on this one.
    own_known: bool,
    /// The last `/login` heard of while it wasn't known: what the sign-in the
    /// next read names was held for before then is over.
    own_login_at: Option<DateTime<Utc>>,
    /// When a sign-in there was last heard of: a read begun before it doesn't
    /// say who it is now.
    own_login_heard: Option<std::time::Instant>,
    /// Whether no read has ended since one was heard of: its readings wait.
    own_login_unread: bool,
    own_waiting: Vec<(Value, Option<Uuid>, DateTime<Utc>)>,
    /// The last `/login` each session's transcript showed.
    logins_seen: HashMap<Uuid, String>,
    /// When a `/login` in each session was last handled, kept for the hub's
    /// next start: its transcript tells of the same one again.
    logins_at: HashMap<Uuid, DateTime<Utc>>,
    /// Who wrote each credential's standing as it is now: its last reading,
    /// its last stop on the limit. Only what a session wrote itself is taken
    /// back when it turns out to have run on another sign-in.
    written_by: HashMap<identities::Raw, identities::WrittenBy>,
    /// Sessions taken back on an account whose transcript is still being
    /// read for a `/login` inside them: what they report waits until it is
    /// known which sign-in they run on.
    scan_pending: HashSet<Uuid>,
    /// What those sessions reported meanwhile, as it came.
    scan_waiting: Vec<identities::Waiting>,
    /// The stop on a limit each session's last turn marked, on which side
    /// and when: a refusal later read as not the plan's undoes only that,
    /// never another session's stop on the same account.
    limit_marks: HashMap<Uuid, LimitMark>,
    /// The model each session last ran on, as its transcript said when it
    /// was last read.
    last_models: HashMap<Uuid, transcript::LastModel>,
    /// Sessions whose rate limit's transcript line is still to be read.
    verdict_pending: HashSet<Uuid>,
    /// Account needs the person put off.
    put_off: HashSet<String>,
    /// Desk moves sessions off an account at its limit by itself.
    auto_switch: bool,
    /// The accounts whose sign-in was in the store when last looked at.
    signed_in_accounts: HashSet<Uuid>,
    /// What went wrong with accounts' sign-ins, by account: shown until it
    /// is put right.
    sign_in_problems: HashMap<Uuid, crate::engine_accounts::SignInProblem>,
    /// Accounts the provider turned away, as the hub's own calls found:
    /// until a call on one serves again or it is signed in again.
    refused: HashMap<Uuid, crate::engine_accounts::Refused>,
    /// When a probe last found each login serving (`None`: the CLI's own
    /// sign-in): a move onto it within minutes needs no new one.
    verified: HashMap<Option<Uuid>, std::time::Instant>,
    /// What each session moving off a login that can't serve is told when
    /// it runs on the new one, why it moved: with the login it moves to, so
    /// a later move elsewhere is never told it.
    switch_notes: HashMap<Uuid, (Option<Uuid>, String)>,
    /// Logins (`None`: the CLI's own sign-in) whose probe before a move
    /// failed, when and their names: left out of moves for a while. One whose
    /// call taught nothing is in `told_nothing` instead.
    unchecked: HashMap<Option<Uuid>, (std::time::Instant, String)>,
    /// Sessions the person moved to a login at its limit, or left on one,
    /// warned that it may use extra usage. Never kept across a restart.
    kept_at_limit: HashMap<Uuid, Yes>,
    /// Waiting switches the person asked for by hand from an app that can't
    /// warn them, to a login at its limit where a check served: to which.
    older_moves: HashMap<Uuid, Option<Uuid>>,
    /// When each login was last asked whether its extra usage is off, for a
    /// move there ([`model_moves`]).
    extra_asked: HashMap<Option<Uuid>, DateTime<Utc>>,
    /// Sessions of a removed account whose person was told that they wait
    /// for a login with room.
    waiting_told: HashSet<Uuid>,
    /// Held over each call Desk makes to check or read a login, one at a time
    /// for each plan, with what the last found ([`Desk::read_claude`]).
    probing: HashMap<Option<Uuid>, Arc<tokio::sync::Mutex<Option<failover::Probed>>>>,
    /// The last call to check or read each login that may have been charged
    /// and taught nothing of its plan: it didn't answer (in time), or said
    /// none of the plan's windows. A move's check since that failed any other
    /// way too.
    told_nothing: HashMap<identities::Raw, failover::Untaught>,
    /// When each session's last turn began, as far as Desk heard since it
    /// started.
    turns_began: HashMap<Uuid, DateTime<Utc>>,
    /// Desk's last read of each login's plan ([`usage_reads`]).
    usage_tries: HashMap<usage_reads::ReadOf, usage_reads::Tried>,
    /// When the app last said its window is in front of the person
    /// (`/api/desk/presence`); none once it said it isn't. Only Desk's main
    /// window says so (a detached grid's window doesn't, nor does a phone),
    /// and the last to say wins.
    attended_at: Option<DateTime<Utc>>,
    /// This computer's Codex plan as Desk last read it.
    codex: crate::engine_accounts::Standing,
    /// What the person was last told of no login having room (kept).
    no_room_told: Option<String>,
    /// What they were told of sessions left on a login held for their model
    /// (kept).
    held_told: model_moves::HeldTold,
    /// The sessions whose line words a hold on their login's model kept when
    /// last looked at.
    held_waits: HashSet<Uuid>,
    /// What each open session's view last told of its login's hold for its
    /// model, as it changed or by [`Desk::tell_model_held`].
    held_shown: HashMap<Uuid, crate::model::ModelHeld>,
    /// Each turned-away account's refusal the person was told of: its
    /// reason and when it was found, kept so a restart (which forgets what
    /// the hub's calls were told) doesn't tell it again as news.
    refused_told: HashMap<Uuid, accounts::Told>,
    /// Who each Claude identity is (email, organisation, plan), by its key,
    /// as this computer's Claude Code last said while signed in to it.
    profiles: HashMap<String, crate::engine::ClaudeProfile>,
    /// The names of accounts removed while sessions still run on them,
    /// until those sessions restart.
    removed_names: HashMap<Uuid, String>,
    /// Sessions whose switch of account is being carried out now.
    switching: HashSet<Uuid>,
    /// Sessions being started again now: a process the holder runs for one
    /// is its own, not one this hub lost hold of.
    starting: HashSet<Uuid>,
    /// What Desk's lines keep in memory.
    lines: line::Lines,
    /// Which boss runs which session, and the person's input to each.
    charges: charge::Charges,
}

/// The most readings of the CLI's own sign-in held until it is first read.
/// How often a request held for a boss looks whether the hub still says
/// what its bosses answer.
const HELD_LOOKS: Duration = Duration::from_secs(5);

/// How many times a request held for its boss whose way to be answered was
/// dropped is held again, each wait twice as long from a second, before it
/// goes to its terminal.
const ANSWER_RETRIES: u32 = 5;
/// How long the hub's silence on what its bosses answer (a sweep every two
/// seconds) lets requests held for them go to their terminals.
const HELD_STALE: Duration = Duration::from_secs(30);

const OWN_WAITING_MAX: usize = 64;

/// How long a held session's transcript is read for a `/login` before what
/// it reported meanwhile is filed as it was.
const LOGIN_SCAN_WAIT: Duration = Duration::from_secs(60);

/// The stop on a limit a session's turn marked: on which side, when, and
/// what the side's standing said of its last stop before, to go back to.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub(super) struct LimitMark {
    side: identities::Raw,
    at: DateTime<Utc>,
    before: (Option<DateTime<Utc>>, Option<DateTime<Utc>>, Option<u32>),
    /// The hold it made when it stopped one model alone, and the one that
    /// model had before: then the side's last stop is as it was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    model: Option<(ModelHold, Option<ModelHold>)>,
}

/// The person's yes to what a session may cost.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Yes {
    /// What it was given for: an account, or the CLI's own sign-in as who it
    /// was then. `None`: the CLI's own, while that wasn't known.
    of: Option<identities::Raw>,
    /// Until when Desk doesn't move the session off.
    until: DateTime<Utc>,
}

/// How long a model stopped with no reset said is held before a call of
/// the hub's own may try it again. No session is put on it any sooner for
/// that ([`ModelHold::bars_until`]).
const MODEL_TRIED_AGAIN: chrono::TimeDelta = chrono::TimeDelta::minutes(15);

/// How often a busy session's tool is recorded as `working`.
const WORKING_EVERY: Duration = Duration::from_secs(60);

/// How often a busy session's progress is written to the floor's log.
const PROGRESS_EVERY: Duration = Duration::from_secs(15);

/// A session lost from under Desk, in Activity's words and its bosses'.
const LOST: &str = "stopped unexpectedly";

/// A session lost with the hub before this one, in its bosses' words: `back`
/// once Desk started it again.
fn lost_with_hub(back: bool) -> &'static str {
    match back {
        true => "was lost when the hub restarted, and Desk started it again",
        false => "was lost when the hub restarted",
    }
}

/// A session that stopped by itself, in Activity's words and its bosses':
/// `closed` in its terminal, or otherwise.
fn stopped_words(closed: bool) -> &'static str {
    match closed {
        true => crate::boss_notice::CLOSED_IN_TERMINAL,
        false => "stopped",
    }
}

/// Where a session's background work runs.
struct Look {
    root: u32,
    engine: Engine,
    baseline: Option<HashSet<u32>>,
}

#[derive(Debug, Clone, Copy)]
struct OpenTurn {
    id: Uuid,
    progressed: Option<std::time::Instant>,
}

/// Where the desk reports what it sees beyond its own registry: the floor's
/// turn log, and this Mac's plan readings.
#[derive(Clone, Default)]
pub struct Floor {
    pub turns: Option<Arc<dyn TurnLog>>,
    pub plans: Option<Arc<dyn PlanSink>>,
    /// Prices the ledger's calls: the hub's price table.
    pub pricer: Option<Arc<dyn crate::ledger::Pricer>>,
    /// Hides secrets in what session memory keeps: the hub's patterns.
    /// Without one, nothing is harvested.
    pub redactor: Option<Arc<dyn crate::memory::Redactor>>,
    /// Session memory's search index: the hub's vellev node. Without one,
    /// what Desk remembers is searched by keyword only.
    pub index: Option<Arc<dyn crate::memory::index::MemoryIndex>>,
    /// Notes decisions, facts and to-dos from sessions: the hub's cheap
    /// model. Without one, nothing is noted.
    pub deriver: Option<Arc<dyn crate::memory::derive::Deriver>>,
    /// Keeps each overseen session's running account: the hub's cheap
    /// model, which is handed each turn end's gist too. Without one, no
    /// account is kept.
    pub accountant: Option<Arc<dyn crate::account::Accountant>>,
}

/// How long the hub's model may take to read whether a turn's reply asks
/// the person something. It reads after the turn has ended (a subscription
/// CLI's call rarely answers in the seconds a hook can wait), so a yes
/// moves a done session to asking.
const READ_LATER: Duration = Duration::from_secs(45);
/// How long after the work a switch waited on ends its move waits for
/// the turn Claude Code starts to say so.
#[cfg(not(test))]
const DRAINED_GRACE: Duration = Duration::from_secs(20);
#[cfg(test)]
const DRAINED_GRACE: Duration = Duration::from_millis(50);

/// How often sessions' background work is looked at.
const LOOK_EVERY: Duration = Duration::from_secs(10);

/// When an engine was last read.
#[derive(Debug, Clone, Copy)]
pub(super) struct EngineRead {
    began: std::time::Instant,
    ended: std::time::Instant,
}

/// How many times a minute asking for every engine to be read again
/// ([`Desk::engines_read_now`]) reads them.
pub(crate) const ENGINES_READS_A_MINUTE: usize = 12;

/// Which read since a moment serves a caller: one that began after it
/// (what changed just before is in it), or one that ended after it (a read
/// under way when it asked is shared).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Since {
    Began,
    Ended,
}

/// How often the engines' versions and sign-ins are read again.
const ENGINES_EVERY: Duration = Duration::from_secs(60 * 60);
/// How often Claude Code's sign-in is read again while a login is held for
/// one model and it isn't known who this computer is signed in as. It only
/// asks the CLI for its status: no call to a model, so nothing is charged.
const UNREAD_EVERY: Duration = Duration::from_secs(60);
/// How lately Claude Code's sign-in was read for a turn to go by it, while a
/// login is held for one model: several that ask at once share one read.
const JUST_READ: Duration = Duration::from_secs(5);
/// How long a CLI may take to say its version or who it is signed in as.
const SIGN_IN_WAIT: Duration = Duration::from_secs(20);
/// How long a stopped session's process has after each signal before the
/// next, firmer one: SIGHUP, then SIGTERM, then SIGKILL. Well inside what
/// Restart waits for it to end (10 s).
#[cfg(not(test))]
const STOP_GRACE: Duration = Duration::from_secs(3);
#[cfg(test)]
const STOP_GRACE: Duration = Duration::from_millis(150);

/// How much of what a session's terminal showed is kept when its process
/// ends on its own ([`Exited::last_output`]).
const EXITED_LINES: usize = 20;
pub(crate) const EXITED_CHARS: usize = 2000;

/// How long Desk waits for a Codex session's app-server to take its resume
/// of the session's thread, before its TUI starts.
const PRIMED_WITHIN: Duration = Duration::from_secs(30);

/// How long, and how often, a starting Codex TUI is looked at for the
/// error it may print and then stay up after ([`codex::start_error`]), and
/// for its screen.
const CODEX_START_WATCH: Duration = Duration::from_secs(60);
const CODEX_START_LOOK: Duration = Duration::from_millis(250);
/// How often a Codex TUI that didn't come up in its watch is looked at.
const CODEX_LATE_LOOK: Duration = Duration::from_secs(1);

/// How a Codex session that never came up says so, before the end of its
/// screen (at most [`NOT_UP_SHOWN`] characters of it).
const NOT_UP: &str = "Codex didn't come up";
const NOT_UP_SHOWN: usize = 300;

/// What a Codex session's card says once Desk can no longer follow it.
const LOST_SIGHT: &str = "Desk lost sight of this Codex session";

/// Whether `f` is a Codex session's failure to come up.
fn never_up(f: &crate::limit::TurnFailure) -> bool {
    matches!(f, crate::limit::TurnFailure::Failed(why) if why.starts_with(NOT_UP))
}

/// Whether `f` is how a Codex session's run failed apart from its turns:
/// it never came up, Desk lost sight of it, or it couldn't start again in
/// its new permissions. Each is over once it runs again.
fn codex_run_failure(f: &crate::limit::TurnFailure) -> bool {
    never_up(f) || modes::unapplied(f) || lost_sight(f)
}

/// Whether a Codex session in `state` that is up is idle now: starting,
/// or done for not having come up (`came_up`, that failure now behind it).
fn is_up_now(state: SessionState, came_up: bool) -> bool {
    state == SessionState::Starting || came_up && state == SessionState::Done
}

/// Whether `f` is Desk having lost sight of a Codex session.
fn lost_sight(f: &crate::limit::TurnFailure) -> bool {
    matches!(f, crate::limit::TurnFailure::Failed(why) if why == LOST_SIGHT)
}

/// How often, within a [`STOP_GRACE`], an ending process is looked for.
const STOP_LOOKS: u32 = 10;

/// Whether a Codex session's app-server took Desk's resume of its thread
/// ([`codex::Follower::resuming`]), in time; why not, in words.
/// Whether Codex's `refusal` to resume `r` is of a thread that never ran a
/// turn: none Desk heard of, and no rollout of it, by Codex's word or as
/// Desk knows its path.
fn codex_unwritten(r: &SessionRecord, refusal: &str) -> bool {
    r.engine == Engine::Codex
        && r.last_prompt.is_none()
        && r.last_reply.is_none()
        && (refusal.contains(codex::NO_ROLLOUT)
            || r.transcript
                .as_deref()
                .is_none_or(|t| !Path::new(t).is_file()))
}

async fn codex_primed(primed: oneshot::Receiver<Result<(), String>>) -> Result<(), String> {
    match tokio::time::timeout(PRIMED_WITHIN, primed).await {
        Ok(Ok(taken)) => taken,
        Ok(Err(_)) => Err("Desk lost its link to the session's Codex app-server".into()),
        Err(_) => Err(format!(
            "its app-server didn't answer within {} s",
            PRIMED_WITHIN.as_secs()
        )),
    }
}

/// `read` every [`STOP_GRACE`]` / `[`STOP_LOOKS`] until `done` says what it
/// read is enough, for at most `looks` looks: the last read.
async fn read_until<T, F, Fut>(looks: u32, read: F, done: impl Fn(&T) -> bool) -> T
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = T>,
{
    let mut last = read().await;
    for _ in 1..looks.max(1) {
        if done(&last) {
            break;
        }
        tokio::time::sleep(STOP_GRACE / STOP_LOOKS).await;
        last = read().await;
    }
    last
}

/// After a hang-up, SIGTERM and then SIGKILL to `leader`'s process group,
/// each once a [`STOP_GRACE`] has gone by with `still` saying it is the
/// same process and it is there.
async fn end_firmly<F, Fut>(id: Uuid, leader: crate::leader::Leader, still: F)
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    for (signal, name) in [(libc::SIGTERM, "SIGTERM"), (libc::SIGKILL, "SIGKILL")] {
        tokio::time::sleep(STOP_GRACE / STOP_LOOKS).await;
        if !read_until(STOP_LOOKS, &still, |still| !still).await || !leader.signal_group(signal) {
            return;
        }
        tracing::warn!(%id, signal = name, "a stopped session was still running");
    }
}

/// Session `id` marked as being started again until this is dropped: one
/// start at a time.
struct Starting(Desk, Uuid);

impl Starting {
    fn of(desk: &Desk, id: Uuid) -> Result<Self, DeskError> {
        let mut st = desk.0.state.lock();
        if st.live.contains_key(&id) || !st.starting.insert(id) {
            return Err(DeskError::Conflict("session is already running".into()));
        }
        Ok(Self(desk.clone(), id))
    }
}

impl Drop for Starting {
    fn drop(&mut self) {
        self.0 .0.state.lock().starting.remove(&self.1);
    }
}

enum Persist {
    Terminal(Box<TerminalRecord>),
    DeleteTerminal(Uuid),
    /// A session's record, with what its change tells the bosses that hear
    /// of it ([`crate::boss_notice`]).
    Put(Box<SessionRecord>, Option<Box<SessionChange>>),
    /// A session was closed, or runs again when not: its tickets say so
    /// ([`DeskStore::close_session_tickets`]), and a closed one's boss's
    /// word that its work is done goes ([`DeskStore::said_done_forget`]).
    Closed(Uuid, bool),
    Attention(Uuid, DateTime<Utc>),
    /// Sessions forgotten with all Activity says of them and how far they
    /// were read, and the CLI sessions of those removed hidden, in one
    /// transaction; `done` hears whether it was written.
    Forget {
        ids: Vec<Uuid>,
        hidden: Vec<lifecycle::Hidden>,
        /// Whether what Desk remembers of them goes too.
        memory: crate::memory_store::Memory,
        done: Option<oneshot::Sender<bool>>,
    },
    Unhide(Engine, String),
    Event(Box<Event>),
    Turn(Box<TurnOp>),
    /// Who gave a session a prompt that was typed into it.
    Given(Uuid, Box<Given>),
    /// A session was seen to have a prompt, by its digest.
    Heard(Uuid, Vec<u8>, DateTime<Utc>),
    /// What a session asks the person now (nothing: it asks nothing).
    Asks(Uuid, Vec<asks::KeptAsk>),
    /// Told once everything sent before it is written: how a test reads
    /// what was queued without guessing how long the write takes.
    #[cfg(test)]
    Barrier(oneshot::Sender<()>),
}

#[cfg(test)]
impl Desk {
    /// Returns once the queue has been through everything sent to be written
    /// so far; fails the test when that takes over 30 seconds.
    pub(super) async fn persisted(&self) {
        let (done, wrote) = oneshot::channel();
        self.0.persist.send(Persist::Barrier(done)).unwrap();
        tokio::time::timeout(Duration::from_secs(30), wrote)
            .await
            .expect("Desk's queued saves weren't through after 30 seconds")
            .expect("Desk's save queue ended before its saves were through");
    }
}

struct Inner {
    opts: Options,
    /// What each phone has a speech provider asked for now.
    voiced: crate::phone::Rooms,
    /// What the person chose in Settings → Memory, over `opts.memory`.
    memory_choices: Mutex<crate::memory::MemoryChoices>,
    /// One change of those choices at a time: written, then cached.
    memory_choose: tokio::sync::Mutex<()>,
    /// The colours Desk draws its terminals in, which their colour queries
    /// are answered from ([`crate::vt::Palette`]).
    palette: crate::vt::Palette,
    /// Saves of the colours, one at a time, so the last said is the one kept.
    palette_save: tokio::sync::Mutex<()>,
    store: Arc<DeskStore>,
    env: BTreeMap<String, String>,
    /// Whether [`Self::env`] is the person's login shell's
    /// ([`LOGIN_ENV_READ`]).
    login_read: bool,
    /// The shell terminals run.
    shell: String,
    state: Mutex<State>,
    /// The bosses' one live picture ([`crate::picture`]).
    picture: Mutex<crate::picture::Picture>,
    events: broadcast::Sender<DeskEvent>,
    persist: mpsc::UnboundedSender<Persist>,
    hook_base: String,
    hook_port: u16,
    cancel: CancellationToken,
    holder: Mutex<Option<Holder>>,
    layout_write: tokio::sync::Mutex<()>,
    plans: Option<Arc<dyn PlanSink>>,
    /// What each engine's program said of its version and sign-in, as
    /// last read.
    engines: Mutex<BTreeMap<Engine, Installed>>,
    /// Each engine's reads, one at a time: when the last began and ended.
    engine_reads: BTreeMap<Engine, Arc<tokio::sync::Mutex<Option<EngineRead>>>>,
    /// When every engine was last asked to be read again, in the last
    /// minute, by who asked ([`Desk::engines_read_now`]).
    engines_read_asked: Mutex<HashMap<Option<String>, VecDeque<std::time::Instant>>>,
    /// While the sessions running at the last stop are restored: since
    /// when a read of an engine serves them all.
    restoring_since: Mutex<Option<std::time::Instant>>,
    ledger: ledger::LedgerRun,
    /// Session memory's search index and its worker.
    index: memory_index::IndexRun,
    /// Session memory's notes and their worker.
    derive: memory_derive::DeriveRun,
    accounts: session_account::AccountRun,
    /// Handoff's lineage, and its preview's wait.
    handoff: handoff::HandoffRun,
    /// Reads a turn's last reply where the rules can't tell whether it
    /// asks: the hub's crew, once its routes are mounted.
    reader: Mutex<Option<Weak<dyn crew::Crew>>>,
    /// How long it may take ([`READ_LATER`]; shorter in tests).
    read_wait: Mutex<Duration>,
    /// The longest a call to check or read a login may take.
    probe_wait: Mutex<Duration>,
    /// Held while the accounts' needs are acted on.
    accounts_moving: tokio::sync::Mutex<()>,
    /// Desk's own moves off logins that can't serve, one run at a time,
    /// off whoever's task asked ([`Desk::fail_over_soon`]).
    failing_over: tokio::sync::Mutex<()>,
    /// Asked for again while one ran: it runs once more.
    fail_over_again: std::sync::atomic::AtomicBool,
    /// Held over each round of Desk's own reads of its logins' plans.
    usage_reads: tokio::sync::Mutex<()>,
    /// Wakes those reads at once: a login was just signed in.
    usage_kick: tokio::sync::Notify,
    /// The accounts' standing as last written ([`accounts::STANDING`]).
    standing_kept: Mutex<Option<accounts::KeptStanding>>,
    /// Held over each write of it, and of [`identities::OWN_KEYS`], so an
    /// older one never lands last.
    standing_writes: tokio::sync::Mutex<()>,
    /// The budgets and every subject's breaker.
    breakers: Mutex<breaker::BreakerRun>,
    /// Reads the local agents' spend for budgets: the hub's telemetry.
    agent_spend: Mutex<Option<Arc<dyn breaker::AgentSpend>>>,
    /// Judges where a boss acts fully, each time it is asked: the hub's
    /// crew ([`crate::charge::FullJudge`]).
    full_judge: Mutex<Option<Arc<dyn crate::charge::FullJudge>>>,
    /// How many calls of sessions served bosses run were judged
    /// ([`Desk::served_refuses`]).
    #[cfg(test)]
    served_judged: std::sync::atomic::AtomicU32,
    /// The person's timezone, which budgets' periods are in.
    budget_tz: Mutex<Option<chrono_tz::Tz>>,
    /// Held while a session's line messages are delivered: one typed in
    /// at a time.
    line_pump: tokio::sync::Mutex<()>,
    /// A boss's urgent words to working sessions ([`urgent`]).
    rush: urgent::Rush,
    /// What answers sessions' MCP requests on their lines.
    line_mcp: std::sync::OnceLock<Arc<dyn line::SessionMcp>>,
    /// What the boss's turn now calling Desk has read from outside, as its
    /// hub says ([`Desk::read_outside_with`]).
    read_outside: std::sync::OnceLock<crate::line::ReadOutside>,
    /// Where sessions' Linear and Jira calls go ([`crate::issues`]).
    issues: std::sync::OnceLock<Arc<dyn crate::issues::Issues>>,
    /// Where a machine's sessions' memory calls go
    /// ([`crate::memory::carried`]); none on the person's own computer.
    carried: std::sync::OnceLock<Arc<dyn crate::memory::carried::Carried>>,
    /// The crew whose overseer answers sessions on their lines.
    line_crew: Mutex<Option<Weak<dyn crew::Crew>>>,
    /// Where a boss's answers for its sessions are judged; none until the
    /// hub says, and until then no boss answers a request.
    boss_bounds: Mutex<Option<crate::charge::Bounds>>,
    /// Whether an agent runs in Fast mode (its `[llm] fast`), by its id:
    /// the Codex sessions it starts do too. None until the hub says.
    agent_fast: Mutex<Option<AgentFast>>,
    /// Whose scope each row is: members' groups and the bosses there are.
    /// Nothing is held under it, so events are stamped wherever noted.
    scopes: Mutex<scopes::Scopes>,
    /// The groups' budgets as last counted for the Floor.
    group_spend: Mutex<breaker::GroupSpend>,
    /// Told when a count of the groups' budgets ends.
    group_counted: Arc<tokio::sync::Notify>,
    /// How many counts of the groups' budgets have begun.
    group_counts: std::sync::atomic::AtomicUsize,
    /// The plans waiting on the person.
    boss_plans: Mutex<plans::Plans>,
    /// Held from reading a plan to writing it back: a plan is written
    /// whole, so two changes at once would undo one another. Other hubs
    /// are held off too ([`Desk::plan_write`]).
    plan_write: tokio::sync::Mutex<()>,
    /// Held from finding no review open at a head to linking the one
    /// started there, so one head has one open review.
    review_starts: tokio::sync::Mutex<()>,
    /// Whether GitHub requires a pull request to change a repository's
    /// (`host/owner/name`) branch, and until when that is kept
    /// ([`Self::requires_pull_requests`]).
    protections: Mutex<HashMap<(String, String), (std::time::Instant, bool)>>,
    /// Held while the modes Desk keeps are read and written
    /// ([`crate::mode`]).
    modes_write: tokio::sync::Mutex<()>,
    /// Held while sessions are put back in their own modes.
    modes_restoring: tokio::sync::Mutex<()>,
    /// Something changed that may end a mode since the restore last looked.
    modes_dirty: std::sync::atomic::AtomicBool,
    /// Held while a move is made: two previews of one item never both go
    /// through, the second finding what it does changed.
    move_write: tokio::sync::Mutex<()>,
    /// Held while a plan's ticket is started, and while a plan is dropped:
    /// a drop never misses a start under way.
    plan_starting: tokio::sync::Mutex<()>,
    /// The clones of plans' repositories under way here.
    cloner: crate::repos::Cloner,
    /// Where repositories are cloned (`[desk] projects_root`); none is
    /// [`crate::repos::PROJECTS_ROOT`].
    projects_root: Mutex<Option<String>>,
    /// This engine's copy of the home's grants, and its pause.
    grants: Mutex<grants::GrantsRun>,
    /// Held while a grant is written: one at a time, from reading the copy
    /// to keeping it.
    grant_write: tokio::sync::Mutex<()>,
    /// What runs in the working sessions, sampled ([`sight`]).
    sight: sight::SightRun,
}

#[derive(Clone)]
pub struct Desk(Arc<Inner>);

/// One of the hub's own secrets, which Desk Helper or the person's setup
/// hands the hub (its admin token, JWT secret, vault key, the PTY holder's
/// token, its Postgres password): a `WORKFORCE_`/`DESK_` name that says
/// it is a token, secret, key or password. The person's own keys (say
/// `ANTHROPIC_API_KEY`) are theirs and carry on; a terminal's
/// `DESK_HOOK_TOKEN` is added after this, per terminal.
fn hub_secret(name: &str) -> bool {
    const SECRET: [&str; 5] = ["TOKEN", "SECRET", "KEY", "PASSWORD", "CREDENTIAL"];
    (name.starts_with("WORKFORCE_") || name.starts_with("DESK_"))
        && name
            .split('_')
            .any(|part| SECRET.iter().any(|s| part.starts_with(s)))
}

/// The variable Desk puts its hook plugin's folder in; ours is added to
/// any the login environment already has (`:`-separated, as Claude Code
/// splits it).
const PLUGIN_DIRS: &str = "CLAUDE_CODE_PLUGIN_DIRS";
/// Where what Desk last asked its sessions' environment to add is kept, so
/// a session the hub starts or resumes after a restart still has it.
const SESSION_ENV: &str = "hub.sessions.env";
/// The colours Desk last said its terminals are drawn in.
const TERMINAL_COLORS: &str = "hub.terminal.colors";
/// Most variables Desk may add to a CLI's environment.
const MAX_ENV: usize = 64;
const MAX_ENV_VALUE: usize = 32 * 1024;

fn check_env(env: &BTreeMap<String, String>) -> Result<(), DeskError> {
    if env.len() > MAX_ENV {
        return Err(DeskError::Invalid(format!(
            "an environment adds at most {MAX_ENV} variables"
        )));
    }
    for (k, v) in env {
        let name_ok = k
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
        if !name_ok {
            return Err(DeskError::Invalid(format!(
                "{k:?} is not an environment variable name"
            )));
        }
        if v.len() > MAX_ENV_VALUE || v.contains('\0') {
            return Err(DeskError::Invalid(format!("{k}'s value is not usable")));
        }
    }
    Ok(())
}

/// The model an `engine` session runs: none (blank too) is its engine's
/// own default; a name that could read as anything but a model's on its
/// command line is refused ([`engine::model_ok`]).
fn session_model(engine: Engine, model: Option<&str>) -> Result<Option<String>, DeskError> {
    match model.map(str::trim).filter(|m| !m.is_empty()) {
        None => Ok(None),
        Some(m) if engine::model_ok(engine, m) => Ok(Some(m.to_string())),
        Some(m) => Err(DeskError::Invalid(format!(
            "{:?} can't be the name of a {} model",
            m.chars()
                .filter(|c| !c.is_control())
                .take(120)
                .collect::<String>(),
            engine.title()
        ))),
    }
}

/// What Desk last asked its sessions' environment to add, as kept; none
/// when nothing usable is.
async fn kept_session_env(store: &DeskStore) -> BTreeMap<String, String> {
    let kept = match store.state(SESSION_ENV).await {
        Ok(kept) => kept,
        Err(e) => {
            tracing::warn!(error = %e, "couldn't read what Desk adds to its sessions' environment");
            None
        }
    };
    kept.and_then(|e| serde_json::from_value::<BTreeMap<String, String>>(e.value).ok())
        .filter(|env| check_env(env).is_ok())
        .unwrap_or_default()
}

/// The person's plugin folders, then Desk's, each once; `None` for none.
fn plugin_dirs(theirs: Option<&String>, ours: Option<&String>) -> Option<String> {
    let mut dirs: Vec<&str> = Vec::new();
    for dir in [theirs, ours]
        .into_iter()
        .flatten()
        .flat_map(|v| v.split(':'))
        .map(str::trim)
        .filter(|d| !d.is_empty())
    {
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    (!dirs.is_empty()).then(|| dirs.join(":"))
}

/// What a turn that ended on `reply` waits on the person for, as far as can
/// be told at once: what auto mode refused in it, else what the rules read
/// in the reply; and whether the rules couldn't tell, so the hub's model is
/// to read it.
fn asked_at_end(denials: &[Denied], reply: Option<&str>) -> (Option<Asked>, bool) {
    if let Some(refused) = Asked::refused(denials) {
        return (Some(refused), false);
    }
    match reply.map(asking::read) {
        Some(Reading::Asks(asked)) => (Some(asked), false),
        Some(Reading::Unsure) => (None, true),
        Some(Reading::Done) | None => (None, false),
    }
}

/// `e`, a session's resume or restart, with what it stopped of the work
/// the session had running (`stopped`), which it was told of.
/// A prompt read back, without the note Desk put before it of a restart.
fn asked_of(prompt: Option<String>) -> Option<String> {
    prompt.and_then(|p| CutOff::asked(&p).map(str::to_string))
}

fn with_stopped(e: Event, stopped: Option<u32>) -> Event {
    let Some(n) = stopped.filter(|n| *n > 0) else {
        return e;
    };
    let text = format!(
        "{}, which stopped {} it had running; Desk told it to check them",
        e.text,
        background_tasks(n)
    );
    Event { text, ..e }.detail(serde_json::json!({ "stopped": n }))
}

/// "1 background task", "2 background tasks".
fn background_tasks(count: u32) -> String {
    match count {
        1 => "1 background task".into(),
        n => format!("{n} background tasks"),
    }
}

fn still_asks(
    pending: Option<&PendingApproval>,
    judged: Option<&crate::model::Request>,
) -> Result<(), DeskError> {
    match judged.is_none() || pending.and_then(|p| p.request.as_ref()) == judged {
        true => Ok(()),
        false => Err(DeskError::AskedAnew),
    }
}

/// Codex asks what Desk can answer: kept with the others it waits on (it
/// can ask several at once), the same request again if it asks it again,
/// as a late subscription hears. The first it asks becomes the "Answer in
/// the terminal" request it already said it waits on.
fn codex_asks(r: &mut SessionRecord, l: &mut Live, ask: codex::Ask) {
    let known = l.codex_asks.iter().position(|a| a.request == ask.request);
    let was = match known {
        Some(i) => Some(l.codex_asks[i].pending.clone()),
        None if l.codex_asks.is_empty() => l.pending.clone().filter(|p| !p.answerable),
        None => None,
    };
    let pending = PendingApproval {
        id: was.as_ref().map_or_else(Uuid::new_v4, |p| p.id),
        since: was.as_ref().map_or_else(Utc::now, |p| p.since),
        tool: ask.tool,
        detail: ask.detail,
        answerable: true,
        choices: ask.choices,
        why: ask.why,
        options: None,
        request: ask.whole,
        call: None,
        agent: None,
        cli_session: None,
    };
    let asked = CodexAsk {
        request: ask.request,
        pending,
    };
    match known {
        Some(i) => l.codex_asks[i] = asked,
        None => l.codex_asks.push(asked),
    }
    codex_front(r, l);
}

/// Its pending approval is the oldest of Codex's open requests; none left,
/// it works on.
fn codex_front(r: &mut SessionRecord, l: &mut Live) {
    match l.codex_asks.first() {
        Some(first) => {
            l.pending = Some(first.pending.clone());
            r.state = SessionState::Blocked;
            r.asked = None;
        }
        None => match &l.codex_question {
            // What it asks in its terminal still waits.
            Some((_, question)) => {
                l.pending = Some(question.clone());
                r.state = SessionState::Blocked;
                r.asked = None;
            }
            None => {
                l.pending = None;
                if r.state == SessionState::Blocked {
                    r.state = SessionState::Working;
                }
            }
        },
    }
}

/// Codex asks the person something its terminal answers: shown with its
/// words and options, after what Desk can answer. With `asks` (its
/// questions whole), its boss answers it in the person's place.
fn codex_question(
    r: &mut SessionRecord,
    l: &mut Live,
    request: Value,
    q: claude::Question,
    asks: Option<Value>,
) {
    // The generic wait its status said becomes this question; the same
    // question asked again (sent again as Desk follows it again) stays it.
    let again = l
        .codex_question
        .as_ref()
        .filter(|(asked, _)| *asked == request)
        .map(|(_, p)| p.clone());
    let was = again.clone().or_else(|| {
        l.pending
            .clone()
            .filter(|p| !p.answerable && l.codex_asks.is_empty())
    });
    let pending = PendingApproval {
        id: again.map_or_else(Uuid::new_v4, |p| p.id),
        since: was.as_ref().map_or_else(Utc::now, |p| p.since),
        tool: q.tool,
        detail: q.detail,
        answerable: asks.is_some(),
        choices: Vec::new(),
        why: q.why,
        options: q.options,
        request: asks.map(|questions| crate::model::Request {
            tool: claude::DIALOG_TOOL.into(),
            input: serde_json::json!({ "questions": questions, "codex": true }),
            cwd: Some(r.cwd.clone()),
            read_only: true,
        }),
        call: None,
        agent: None,
        cli_session: None,
    };
    l.codex_question = Some((request, pending));
    if l.codex_asks.is_empty() {
        codex_front(r, l);
    }
}

/// Codex's answers to its `questions` (`item/tool/requestUserInput`) from
/// what its boss said, a JSON object of each question's id to its answer:
/// an option's label (as Codex names it), or the boss's words where the
/// question takes other answers. Every question is answered, or none is.
fn codex_answers(questions: &Value, said: &str) -> Result<Value, String> {
    let said = said
        .trim()
        .trim_start_matches("```json")
        .trim_start_matches("```")
        .trim_end_matches("```")
        .trim();
    let given: serde_json::Map<String, Value> = serde_json::from_str(said)
        .map_err(|_| "its answer isn't each question's id to its answer".to_string())?;
    let mut out = serde_json::Map::new();
    for q in questions.as_array().into_iter().flatten() {
        let id = q.get("id").and_then(Value::as_str).unwrap_or_default();
        let header = q
            .get("header")
            .and_then(Value::as_str)
            .unwrap_or(id)
            .to_string();
        if q.get("isSecret").and_then(Value::as_bool) == Some(true) {
            return Err(format!("“{header}” is a secret, the person's to type"));
        }
        let answer = match given.get(id) {
            Some(Value::String(a)) => a.trim().to_string(),
            Some(Value::Array(a)) => a
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", "),
            _ => String::new(),
        };
        if answer.is_empty() {
            return Err(format!("it didn't answer “{header}”"));
        }
        let labels: Vec<&str> = q
            .get("options")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|o| o.get("label").and_then(Value::as_str))
            .collect();
        let other = q.get("isOther").and_then(Value::as_bool) == Some(true);
        let answer = match labels.iter().find(|l| l.eq_ignore_ascii_case(&answer)) {
            Some(label) => (*label).to_string(),
            None if labels.is_empty() || other => answer,
            None => return Err(format!("“{answer}” isn't one of “{header}”'s options")),
        };
        out.insert(id.to_string(), serde_json::json!({ "answers": [answer] }));
    }
    if out.is_empty() {
        return Err("it asks nothing Desk can answer".into());
    }
    Ok(Value::Object(out))
}

/// Codex's request `request` was answered, in Desk or its terminal: only
/// that one goes.
fn codex_resolved(r: &mut SessionRecord, l: &mut Live, request: &Value) {
    let before = l.codex_asks.len();
    l.codex_asks.retain(|a| a.request != *request);
    let asked = l.codex_question.as_ref().is_some_and(|(q, _)| q == request);
    if asked {
        l.codex_question = None;
    }
    if l.codex_asks.len() != before || asked {
        codex_front(r, l);
    }
}

/// What Activity says of an answer `by` gave `p`.
fn decided_note(
    view: &SessionView,
    p: &PendingApproval,
    decision: Decision,
    by: By,
) -> Option<Event> {
    let what = match p.tool.split('(').next().unwrap_or(&p.tool) {
        "Bash" if !p.detail.is_empty() => format!("run {}", crew::clip(&p.detail, 120)),
        "Edit" | "Write" | "MultiEdit" if !p.detail.is_empty() => {
            format!("edit {}", crew::clip(&p.detail, 120))
        }
        _ => format!("use {}", crew::clip(&p.tool, 120)),
    };
    let me = Some(Party::session(view));
    let label = view.label();
    if p.tool == "Plan" {
        let plan = crew::clip(&p.detail, 120);
        let (kind, text) = match decision {
            Decision::Allow => (Kind::Approved, format!("approved {label}'s plan “{plan}”")),
            Decision::Deny | Decision::Cancel => (
                Kind::Denied,
                format!("asked {label} to change its plan “{plan}”"),
            ),
            Decision::AllowForSession | Decision::Terminal => return None,
        };
        return Some(by.event(kind, me, text).approval(p.id));
    }
    let (kind, text) = match decision {
        Decision::Allow => (Kind::Approved, format!("allowed {label} to {what}")),
        Decision::Deny => (Kind::Denied, format!("denied {label} to {what}")),
        Decision::AllowForSession => (
            Kind::Approved,
            format!("allowed {label} to {what}, for the session"),
        ),
        Decision::Cancel => (
            Kind::Denied,
            format!("denied {label} to {what}, and stopped its turn"),
        ),
        Decision::Terminal => return None,
    };
    Some(by.event(kind, me, text).approval(p.id))
}

/// How a session's pending request reads in Activity.
fn asking(p: &PendingApproval) -> String {
    let name = p.tool.split('(').next().unwrap_or(&p.tool);
    let detail = if p.detail.trim().is_empty() {
        p.tool.clone()
    } else {
        p.detail.clone()
    };
    match name {
        "Input" | "Question" => format!("is asking: {}", crew::clip(&p.detail, 160)),
        "Plan" => "wants its plan approved".into(),
        "Bash" => format!("wants to run {}", crew::clip(&detail, 160)),
        "Edit" | "Write" | "MultiEdit" => format!("wants to edit {}", crew::clip(&detail, 160)),
        TRUST_TOOL if p.cli_dialog() => {
            format!("is waiting for you to trust {}", crew::clip(&p.detail, 160))
        }
        DIALOG_TOOL if p.cli_dialog() => format!(
            "is waiting for you in its terminal: {}",
            crew::clip(&p.detail, 160)
        ),
        _ if p.in_terminal() => "is waiting for an answer in its terminal".into(),
        _ => format!("wants to use {}", crew::clip(&p.tool, 160)),
    }
}

/// Set (to `1`) by Desk Helper in the environment Desk is given when that
/// is the person's login shell's, as it read it: never passed on.
pub const LOGIN_ENV_READ: &str = "DESK_LOGIN_ENV_READ";

/// The environment sessions, terminals and the CLIs Desk runs start from:
/// the hub's, without what a parent Claude Code left in it (`CLAUDE*`) and
/// without the hub's own secrets, nor [`LOGIN_ENV_READ`].
fn cli_env(base: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let mut env: BTreeMap<String, String> = base
        .iter()
        .filter(|(k, _)| !k.starts_with("CLAUDE") && !hub_secret(k) && *k != LOGIN_ENV_READ)
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    env.insert("TERM".into(), "xterm-256color".into());
    env.insert("COLORTERM".into(), "truecolor".into());
    env
}

/// The layout without sessions the registry no longer has (forgotten
/// before the hub took them out of it, or by an older hub). A failure to
/// save it is only logged: the next start tries again. With it, the boards
/// and plans it ungrouped (their group was gone).
async fn prune_layout(
    store: &DeskStore,
    layout: Layout,
    records: &HashMap<Uuid, SessionRecord>,
) -> (Layout, Orphaned) {
    // A closed session is still the registry's: it keeps its group, which
    // what is harvested of it and its ledger rows are stamped with.
    let closed: HashSet<Uuid> = match store.every_session().await {
        Ok(all) => all.into_iter().map(|r| r.id).collect(),
        Err(e) => {
            tracing::warn!(
                error = format!("{e:#}"),
                "couldn't read the closed sessions; the sidebar's layout is left as it is"
            );
            return (layout, Orphaned::default());
        }
    };
    let pruned = layout.without_sessions(|id| !records.contains_key(&id) && !closed.contains(&id));
    if pruned == layout {
        return (layout, Orphaned::default());
    }
    match store.put_layout(&pruned).await {
        Ok(orphaned) => (pruned, orphaned),
        Err(e) => {
            tracing::warn!(
                error = format!("{e:#}"),
                "couldn't take forgotten sessions out of the sidebar's layout"
            );
            (layout, Orphaned::default())
        }
    }
}

/// Forgets every session of the hub's own that an earlier hub took for the
/// person's, closed ones too: its record, how far it was read and its
/// turns and gists on the floor. Only another terminal's sessions are
/// looked at; one started in Desk is the person's wherever it runs.
async fn forget_hub_internal(store: &DeskStore, hub: &HubInternal, turns: Option<&dyn TurnLog>) {
    let places = match store.external_places().await {
        Ok(places) => places,
        Err(e) => {
            tracing::warn!(
                error = format!("{e:#}"),
                "couldn't look for the hub's own sessions to forget"
            );
            return;
        }
    };
    let ids: Vec<Uuid> = places
        .into_iter()
        .filter(|(_, cwd)| hub.holds(Path::new(cwd)))
        .map(|(id, _)| id)
        .collect();
    if ids.is_empty() {
        return;
    }
    match store.forget_sessions(&ids, YOU).await {
        Ok(forgotten) => {
            tracing::info!(
                forgotten,
                "forgot the hub's own sessions taken for the person's"
            )
        }
        Err(e) => {
            tracing::warn!(
                error = format!("{e:#}"),
                "couldn't forget the hub's own sessions"
            );
            return;
        }
    }
    if let Some(turns) = turns {
        turns.send(TurnOp::Forget {
            subjects: ids.into_iter().map(SubjectKey::session).collect(),
        });
    }
}

/// The turns the floor's log has open for the sessions still at work
/// across a restart (`records`, once the lost are marked), each session's
/// latest: the desk carries on with them, so the floor sees them run as the
/// sidebar does, and writes how they end. A lost session's turn is left
/// for the floor to settle where it was last heard.
///
/// With them, the waits the floor still has open in those turns, for the
/// desk to show again or close once it knows what its sessions ask.
async fn reopened_turns(
    log: &dyn TurnLog,
    records: &HashMap<Uuid, SessionRecord>,
) -> (HashMap<Uuid, OpenTurn>, Vec<asks::OpenWaits>) {
    let sessions = Scope {
        owner: String::new(),
        personal: true,
    };
    match log.relevant(&sessions, Utc::now()).await {
        Ok(logged) => {
            let turns = still_open(records, &logged)
                .into_iter()
                .map(|(session, id)| {
                    (
                        session,
                        OpenTurn {
                            id,
                            progressed: None,
                        },
                    )
                })
                .collect();
            let waits = asks::open_waits(&logged, &turns);
            (turns, waits)
        }
        Err(e) => {
            tracing::warn!(
                error = format!("{e:#}"),
                "couldn't read the turns the floor has open; running sessions start new ones"
            );
            (HashMap::new(), Vec::new())
        }
    }
}

/// For each of `records` at work, the latest of its turns `logged` has open.
fn still_open(records: &HashMap<Uuid, SessionRecord>, logged: &[Turn]) -> HashMap<Uuid, Uuid> {
    let mut latest: HashMap<Uuid, &Turn> = HashMap::new();
    for t in logged.iter().filter(|t| t.ended_at.is_none()) {
        let Subject::Session { id, .. } = t.subject else {
            continue;
        };
        let at_work = records.get(&id).is_some_and(|r| {
            matches!(
                r.state,
                SessionState::Starting | SessionState::Working | SessionState::Blocked
            )
        });
        if at_work && latest.get(&id).is_none_or(|l| t.started_at > l.started_at) {
            latest.insert(id, t);
        }
    }
    latest.into_iter().map(|(s, t)| (s, t.id)).collect()
}

impl Desk {
    /// Loads the registry, marks what was running as interrupted or stopped
    /// (its processes did not survive the hub), and starts the hook endpoint
    /// and the adoption poller. `cancel` stops all of it and every session.
    pub async fn start(
        store: DeskStore,
        opts: Options,
        floor: Floor,
        cancel: CancellationToken,
    ) -> Result<Self> {
        let restoring_since = (opts.restore == RestorePolicy::Auto).then(std::time::Instant::now);
        let store = Arc::new(store);
        forget_hub_internal(&store, &opts.hub_internal, floor.turns.as_deref()).await;
        let layout = store.layout().await?;
        let session_env = kept_session_env(&store).await;
        // What a session restored before Desk connects answers with.
        let palette = crate::vt::Palette::default();
        match store.state(TERMINAL_COLORS).await {
            Ok(Some(kept)) => {
                if let Ok(c) = serde_json::from_value::<crate::vt::Colors>(kept.value) {
                    if c.check().is_ok() {
                        palette.set(c);
                    }
                }
            }
            Ok(None) => {}
            Err(e) => tracing::warn!(error = %e, "couldn't read the terminals' colours"),
        }
        let engine_accounts = store.accounts().await?;
        let account_links = store.account_links().await?;
        let kept = |key: &'static str| {
            let store = Arc::clone(&store);
            async move {
                store
                    .state(key)
                    .await
                    .ok()
                    .flatten()
                    .map(|e| e.value)
                    .unwrap_or(Value::Null)
            }
        };
        let own_none: HashSet<String> =
            serde_json::from_value(kept(identities::OWN_NONE).await).unwrap_or_default();
        let relogged: HashSet<Uuid> =
            serde_json::from_value(kept(identities::RELOGGED).await).unwrap_or_default();
        let own_keys: HashMap<Uuid, String> =
            serde_json::from_value(kept(identities::OWN_KEYS).await).unwrap_or_default();
        let logins_at: HashMap<Uuid, DateTime<Utc>> =
            serde_json::from_value(kept(identities::LOGINS_AT).await).unwrap_or_default();
        let put_off: HashSet<String> =
            serde_json::from_value(kept(accounts::PUT_OFF).await).unwrap_or_default();
        let refused_told: HashMap<Uuid, accounts::Told> =
            serde_json::from_value(kept(accounts::REFUSED_TOLD).await).unwrap_or_default();
        let no_room_told: Option<String> =
            serde_json::from_value(kept(failover::NO_ROOM_TOLD).await).unwrap_or_default();
        let held_told: model_moves::HeldTold =
            serde_json::from_value(kept(model_moves::HELD_TOLD).await).unwrap_or_default();
        let profiles: HashMap<String, crate::engine::ClaudeProfile> =
            serde_json::from_value(kept(identities::PROFILES).await).unwrap_or_default();
        let prints: HashMap<identities::Raw, crate::identity::Prints> =
            serde_json::from_value::<Vec<(identities::Raw, crate::identity::Prints)>>(
                kept(identities::PRINTS).await,
            )
            .unwrap_or_default()
            .into_iter()
            .collect();
        // "Full until 9am" and "switch back?" outlive a restart.
        let kept_standing: accounts::KeptStanding = match store.state(accounts::STANDING).await {
            Ok(kept) => kept
                .and_then(|e| serde_json::from_value(e.value).ok())
                .unwrap_or_default(),
            Err(e) => {
                tracing::warn!(error = %e, "couldn't read accounts' standing");
                Default::default()
            }
        };
        let (standing, own_standing, moved_off, limit_marks, written_by) =
            kept_standing.clone().into_state();
        let auto_switch = match store.state(accounts::AUTO_SWITCH).await {
            // On unless the person turned it off: a move to another of
            // their logins of the same provider is an ordinary one.
            Ok(kept) => kept.is_none_or(|e| e.value != serde_json::json!(false)),
            Err(e) => {
                tracing::warn!(error = %e, "couldn't read whether accounts switch by themselves; they do, as by default");
                true
            }
        };
        let hidden = store
            .hidden()
            .await?
            .into_iter()
            .map(|h| (h.engine, h.cli_session_id))
            .collect();
        let (holder, held) = connect_holder(opts.holder.as_ref()).await;
        let rooms = store
            .rooms()
            .await?
            .into_iter()
            .map(|r| (r.id, r))
            .collect();
        let mut records = HashMap::new();
        let mut recovered = Vec::new();
        for mut r in store.all().await? {
            let lost = r.state.is_running()
                && match r.origin {
                    Origin::Desk => match r.terminal_id {
                        // Runs in a terminal: lost with it.
                        Some(t) => !held.terminals.contains_key(&t),
                        None => !held.sessions.contains_key(&r.id),
                    },
                    Origin::External => !r.external_pid.is_some_and(adopt::alive),
                };
            if lost {
                r.state = r.state.after_loss();
                // One started in a terminal is started there again, not by Desk.
                r.restore_offer = opts.restore != RestorePolicy::Off && r.terminal_id.is_none();
                r.updated_at = Utc::now();
                recovered.push(r.clone());
            }
            records.insert(r.id, r);
        }
        let (layout, orphaned) = prune_layout(&store, layout, &records).await;
        // Taken up before anything the sessions do is seen, so what they do
        // next carries on the turns they were in.
        let (turns, open_waits) = match floor.turns.as_deref() {
            Some(log) => reopened_turns(log, &records).await,
            None => (HashMap::new(), Vec::new()),
        };
        // What the sessions asked when the last hub stopped.
        let kept_asks = match store.open_asks().await {
            Ok(kept) => kept,
            Err(e) => {
                tracing::warn!(
                    error = format!("{e:#}"),
                    "couldn't read what sessions were asking; their waits on the floor close"
                );
                HashMap::new()
            }
        };
        let transcripts = records
            .values()
            .filter_map(|r| Some((r.id, r.transcript.clone()?)))
            .collect();
        let kept_asks = asks::not_ended(kept_asks, transcripts).await;
        let state_since = store.state_times().await?;
        let mut attention = store.attention_times().await?;
        // One lost while it worked failed: worth your attention, as one
        // that stops unexpectedly while the hub runs is. One lost while
        // done or idle isn't.
        let failed: Vec<(Uuid, DateTime<Utc>)> = recovered
            .iter()
            .filter(|r| r.state == SessionState::Interrupted)
            .map(|r| (r.id, r.updated_at))
            .collect();
        attention.extend(failed.iter().copied());

        let listener = hook_listener(held.hook_port).await?;
        let hook_port = listener.local_addr()?.port();
        let hook_base = format!("http://127.0.0.1:{hook_port}");
        let (persist, persist_rx) = mpsc::unbounded_channel();
        let env = cli_env(&opts.env);
        let login_read = opts.env.get(LOGIN_ENV_READ).is_some_and(|v| v == "1");
        let (ledger, ledger_jobs) =
            ledger::LedgerRun::new(floor.pricer.clone(), floor.redactor.clone());
        let desk = Self(Arc::new(Inner {
            voiced: Default::default(),
            memory_choices: Default::default(),
            memory_choose: Default::default(),
            palette,
            palette_save: Default::default(),
            shell: terminals::login_shell(&env, terminals::account_shell, |p| p.is_file()),
            env,
            login_read,
            opts,
            store: Arc::clone(&store),
            state: Mutex::new(State {
                records,
                rooms,
                layout,
                session_env,
                state_since,
                attention,
                hidden,
                turns,
                accounts: engine_accounts,
                links: account_links,
                own_none,
                relogged,
                own_keys,
                logins_at,
                prints,
                standing,
                own_standing,
                moved_off,
                limit_marks,
                written_by,
                auto_switch,
                put_off,
                refused_told,
                no_room_told,
                held_told,
                profiles,
                ..State::default()
            }),
            picture: Mutex::default(),
            events: broadcast::channel(256).0,
            persist,
            hook_base,
            hook_port,
            cancel: cancel.clone(),
            holder: Mutex::new(holder),
            layout_write: tokio::sync::Mutex::new(()),
            plans: floor.plans,
            engines: Mutex::new(BTreeMap::new()),
            engine_reads: Engine::ALL
                .into_iter()
                .map(|e| (e, Arc::default()))
                .collect(),
            engines_read_asked: Mutex::default(),
            restoring_since: Mutex::new(restoring_since),
            ledger,
            index: memory_index::IndexRun::new(floor.index.clone()),
            derive: memory_derive::DeriveRun::new(floor.deriver.clone()),
            accounts: session_account::AccountRun::new(floor.accountant.clone()),
            handoff: Default::default(),
            reader: Mutex::new(None),
            read_wait: Mutex::new(READ_LATER),
            probe_wait: Mutex::new(failover::PROBE_WAIT),
            accounts_moving: tokio::sync::Mutex::new(()),
            failing_over: tokio::sync::Mutex::new(()),
            fail_over_again: std::sync::atomic::AtomicBool::new(false),
            usage_reads: tokio::sync::Mutex::new(()),
            usage_kick: tokio::sync::Notify::new(),
            standing_kept: Mutex::new(Some(kept_standing.clone())),
            standing_writes: tokio::sync::Mutex::new(()),
            breakers: Mutex::new(breaker::BreakerRun::default()),
            agent_spend: Mutex::new(None),
            full_judge: Mutex::new(None),
            #[cfg(test)]
            served_judged: std::sync::atomic::AtomicU32::new(0),
            budget_tz: Mutex::new(None),
            line_pump: tokio::sync::Mutex::new(()),
            rush: Default::default(),
            line_mcp: std::sync::OnceLock::new(),
            read_outside: std::sync::OnceLock::new(),
            issues: std::sync::OnceLock::new(),
            carried: std::sync::OnceLock::new(),
            line_crew: Mutex::new(None),
            boss_bounds: Mutex::new(None),
            agent_fast: Mutex::new(None),
            scopes: Mutex::default(),
            group_spend: Mutex::default(),
            group_counted: Arc::new(tokio::sync::Notify::new()),
            group_counts: std::sync::atomic::AtomicUsize::new(0),
            boss_plans: Mutex::default(),
            plan_write: tokio::sync::Mutex::new(()),
            review_starts: tokio::sync::Mutex::new(()),
            protections: Mutex::default(),
            modes_write: tokio::sync::Mutex::new(()),
            modes_restoring: tokio::sync::Mutex::new(()),
            modes_dirty: std::sync::atomic::AtomicBool::new(false),
            move_write: tokio::sync::Mutex::new(()),
            plan_starting: tokio::sync::Mutex::new(()),
            cloner: crate::repos::Cloner::default(),
            projects_root: Mutex::new(None),
            grants: Mutex::default(),
            grant_write: tokio::sync::Mutex::new(()),
            sight: Default::default(),
        }));
        desk.scopes_follow(&desk.layout());
        desk.scopes_load().await;
        desk.grants_load().await;
        desk.lineage_load().await;
        desk.memory_choices_load().await;
        tokio::spawn(persist_loop(store, floor.turns, persist_rx));
        tokio::spawn(desk.clone().read_engines());
        tokio::spawn(desk.clone().look_for_sign_ins());
        tokio::spawn(desk.clone().ledger_loop(ledger_jobs));
        tokio::spawn(desk.clone().index_loop());
        tokio::spawn(desk.clone().derive_loop());
        tokio::spawn(desk.clone().account_loop());
        tokio::spawn(desk.clone().usage_loop());
        desk.breaker_load().await;
        tokio::spawn(desk.clone().breaker_loop());
        desk.charge_load().await;
        tokio::spawn(desk.clone().charge_loop());
        desk.plans_load().await;
        desk.orphans_heard(&orphaned).await;
        tokio::spawn(desk.clone().watch_background());
        desk.line_load().await;
        tokio::spawn(desk.clone().line_loop());
        // Lost in this start, not offered by an earlier one.
        let lost_now: HashSet<Uuid> = recovered.iter().map(|r| r.id).collect();
        desk.0.state.lock().lost_at_start = failed.iter().map(|(id, _)| *id).collect();
        recovered.into_iter().for_each(|r| desk.save(r));
        for (id, at) in failed {
            let _ = desk.0.persist.send(Persist::Attention(id, at));
        }
        let running = held.running();
        // The holder outlived the last hub (it still runs some of its
        // sessions): this start is a restart of the hub, not of the
        // computer, and what it lost goes on by itself.
        let restarted = running.as_ref().is_some_and(|r| !r.is_empty());
        let taken = desk.adopt_held(held).await;
        // Sessions that ended while the hub was away: what Devin saved is
        // written back, and their files (their hook tokens) go. Not when
        // the holder couldn't say what it still runs: a session it does
        // would lose its files under it.
        match running {
            Some(running) => {
                desk.sweep_devin_files(&running).await;
                desk.sweep_claude_files(&running).await;
            }
            None => tracing::warn!(
                "the PTY holder couldn't say what it still runs; sessions' files are left for the next start"
            ),
        }
        desk.handoffs_recover().await;
        desk.deps_recover().await;
        desk.carry_asks(kept_asks, open_waits);
        desk.watch_taken_dialogs(taken);
        // Steered again into the turns still running, once each is heard.
        desk.rush_load().await;

        let hooks = crate::api::hook_router(desk.clone());
        let shutdown = cancel.clone();
        tokio::spawn(async move {
            if let Err(e) = axum::serve(listener, hooks)
                .with_graceful_shutdown(shutdown.cancelled_owned())
                .await
            {
                tracing::error!(error = %e, "desk hook endpoint stopped");
            }
        });
        if let Some(every) = desk.0.opts.adopt_every {
            tokio::spawn(desk.clone().adopt_loop(every));
        }
        {
            let desk = desk.clone();
            tokio::spawn(async move { desk.read_last_models().await });
        }
        if restores_by_itself(desk.0.opts.restore, restarted) {
            let ids = desk
                .restore_offer()
                .into_iter()
                // At `Ask` only Desk's own, lost in this restart: one from
                // another terminal ended there, not with the hub (and the
                // listing may not have said whether its process still runs);
                // one an earlier start offered is still the person's to take.
                .filter(|s| {
                    desk.0.opts.restore == RestorePolicy::Auto
                        || (s.origin == Origin::Desk && lost_now.contains(&s.id))
                })
                .map(|s| s.id)
                .collect::<Vec<_>>();
            desk.restore_at_launch(&ids).await;
        }
        *desk.0.restoring_since.lock() = None;
        tokio::spawn({
            let desk = desk.clone();
            async move {
                cancel.cancelled().await;
                desk.shutdown();
            }
        });
        Ok(desk)
    }

    /// Lets go of every session: the hub's own processes end with it, the
    /// holder's carry on for the next hub to take back.
    fn shutdown(&self) {
        let (live, terminals): (Vec<_>, Vec<_>) = {
            let mut st = self.0.state.lock();
            (
                st.live.drain().collect(),
                st.terminal_ptys.drain().collect(),
            )
        };
        drop(live);
        drop(terminals);
        if let Some(holder) = self.0.holder.lock().take() {
            holder.close();
        }
    }

    /// The holder, reconnecting if it went away; `None` without one.
    pub(crate) async fn holder(&self) -> Option<Holder> {
        let current = self.0.holder.lock().clone();
        if let Some(h) = current.filter(Holder::is_connected) {
            return Some(h);
        }
        let opts = self.0.opts.holder.as_ref()?;
        match Holder::connect(&opts.socket, &opts.token).await {
            Ok(h) => {
                tracing::info!("reconnected to the PTY holder");
                *self.0.holder.lock() = Some(h.clone());
                Some(h)
            }
            Err(e) => {
                tracing::warn!(error = %e, "PTY holder unavailable; this terminal runs in the hub");
                None
            }
        }
    }

    /// Starts `spec` in the holder when there is one, else as the hub's
    /// own child.
    pub(crate) async fn start_pty(
        &self,
        spec: &crate::pty::Spawn,
        meta: Value,
    ) -> Result<(Pty, oneshot::Receiver<Exit>), DeskError> {
        let history = crate::pty::history_rows(self.0.opts.scrollback_bytes);
        let (cols, rows) = (crate::pty::DEFAULT_COLS, crate::pty::DEFAULT_ROWS);
        let palette = Some(self.0.palette.clone());
        if let Some(holder) = self.holder().await {
            return Ok(holder
                .spawn(spec, cols, rows, history, meta, palette)
                .await?);
        }
        Ok(Pty::spawn_with(spec, cols, rows, history, palette)?)
    }

    /// When each held session's process started: as the hub kept it at its
    /// start, else (one started before that was kept) as the system says,
    /// all asked at once, else now, said.
    async fn held_since(held: &HashMap<Uuid, Held>) -> HashMap<Uuid, DateTime<Utc>> {
        let kept = |h: &Held| {
            h.meta
                .get("startedAt")
                .and_then(|v| serde_json::from_value::<DateTime<Utc>>(v.clone()).ok())
        };
        let asked = held
            .iter()
            .filter(|(_, h)| kept(h).is_none())
            .map(|(id, h)| {
                let pid = h.pid;
                async move {
                    let at = match pid {
                        Some(pid) => procs::started_at(pid).await,
                        None => None,
                    };
                    (*id, at)
                }
            });
        let os: HashMap<Uuid, Option<DateTime<Utc>>> =
            futures::future::join_all(asked).await.into_iter().collect();
        held.iter()
            .map(|(id, h)| {
                let at = kept(h).or_else(|| os.get(id).copied().flatten()).unwrap_or_else(|| {
                    tracing::warn!(session = %id, "couldn't tell when a held session's process started: a /login inside it before now isn't looked for");
                    Utc::now()
                });
                (*id, at)
            })
            .collect()
    }

    /// The terminals the holder still runs session `id`'s processes in.
    async fn held_running(holder: &Holder, id: Uuid) -> eyre::Result<Vec<Held>> {
        let id = id.to_string();
        Ok(holder
            .list()
            .await?
            .into_iter()
            .filter(|h| {
                !h.exited
                    && h.meta["kind"].as_str() == Some("session")
                    && h.meta["session"].as_str() == Some(id.as_str())
            })
            .collect())
    }

    /// Whether the holder still runs `pid` for session `id`; when it can't
    /// say, it may.
    async fn holder_runs(holder: &Holder, id: Uuid, pid: u32) -> bool {
        Self::held_running(holder, id)
            .await
            .map_or(true, |held| held.iter().any(|h| h.pid == Some(pid)))
    }

    /// Whether the holder still runs a process for session `id` that this
    /// hub doesn't hold, nor is starting: one it couldn't take back as it
    /// started, or whose link ended before the process did. Resuming beside
    /// it would start a second engine on the same conversation.
    pub(super) async fn held_untaken(&self, id: Uuid) -> bool {
        {
            let st = self.0.state.lock();
            if st.live.contains_key(&id) || st.starting.contains(&id) {
                return false;
            }
        }
        let Some(holder) = self.holder().await else {
            return false;
        };
        match Self::held_running(&holder, id).await {
            Ok(held) => !held.is_empty(),
            Err(e) => {
                tracing::warn!(session = %id, error = %e, "the PTY holder didn't list its terminals; going on as if it holds none");
                false
            }
        }
    }

    /// Ends the processes the holder still runs for session `id` that this
    /// hub doesn't hold, as Stop ends one it does ([`end_firmly`]), and
    /// forgets them once they have ended. Each is held ([`crate::leader`])
    /// only once the holder, its parent, lists it again unreaped, so its
    /// number can't have been another's.
    pub(super) async fn end_held(&self, id: Uuid) -> Result<(), DeskError> {
        let Some(holder) = self.holder().await else {
            return Ok(());
        };
        let unconfirmed = |e: eyre::Report| {
            tracing::warn!(session = %id, error = %e, "the PTY holder didn't say whether a session's earlier process ended");
            DeskError::Conflict(
                "Desk's terminal keeper didn't say whether this session's earlier process ended, so it wasn't started again beside it: try again in a moment"
                    .into(),
            )
        };
        let held = Self::held_running(&holder, id).await.map_err(unconfirmed)?;
        let leaders: Vec<(u32, crate::leader::Leader)> = held
            .iter()
            .filter_map(|h| h.pid)
            .filter_map(|pid| crate::leader::Leader::of(pid).map(|l| (pid, l)))
            .collect();
        let listed = Self::held_running(&holder, id).await.map_err(unconfirmed)?;
        held.iter().for_each(|h| holder.kill(h.id));
        futures::future::join_all(
            leaders
                .into_iter()
                .filter(|(pid, _)| listed.iter().any(|h| h.pid == Some(*pid)))
                .map(|(pid, leader)| {
                    let holder = &holder;
                    end_firmly(id, leader, move || Self::holder_runs(holder, id, pid))
                }),
        )
        .await;
        let left = read_until(
            2 * STOP_LOOKS,
            || Self::held_running(&holder, id),
            |left| left.as_ref().is_ok_and(Vec::is_empty),
        )
        .await
        .map_err(unconfirmed)?;
        held.iter()
            .filter(|h| !left.iter().any(|l| l.id == h.id))
            .for_each(|h| holder.reap(h.id));
        match left.first() {
            None => {
                tracing::info!(session = %id, ended = held.len(), "ended the process the PTY holder ran for a session this hub had lost hold of");
                Ok(())
            }
            Some(h) => {
                tracing::warn!(session = %id, pid = ?h.pid, "a session's process in the PTY holder wouldn't end");
                Err(DeskError::Conflict(format!(
                    "this session's earlier process{} is still running in Desk's terminal keeper and wouldn't end, so it wasn't started again beside it",
                    h.pid.map(|p| format!(" (pid {p})")).unwrap_or_default()
                )))
            }
        }
    }

    /// Takes back the sessions whose processes the holder kept while the
    /// hub was away, as they were: same processes, same hook tokens. Its
    /// Claude Code sessions' screens, for [`Self::watch_taken_dialogs`].
    async fn adopt_held(&self, mut held: HeldSet) -> Vec<(Uuid, Weak<Pty>)> {
        let holder = self.0.holder.lock().clone();
        let terminals = std::mem::take(&mut held.terminals).into_iter().collect();
        self.adopt_terminals(holder.as_ref(), terminals).await;
        tokio::spawn(self.clone().follow_cwds());
        tokio::spawn(self.clone().follow_codex_terminals());
        let Some(holder) = holder else {
            return Vec::new();
        };
        let history = crate::pty::history_rows(self.0.opts.scrollback_bytes);
        let since = Self::held_since(&held.sessions).await;
        let mut taken = Vec::new();
        for (id, h) in std::mem::take(&mut held.sessions) {
            let known = self.0.state.lock().records.get(&id).cloned();
            let Some(record) = known else {
                held.strays.push(h);
                continue;
            };
            let (pty, exit) = holder.adopt(&h, history, Some(self.0.palette.clone()));
            let started_at = since.get(&id).copied().unwrap_or_else(Utc::now);
            let codex = match held.servers.remove(&id) {
                Some(server) if record.engine == Engine::Codex => {
                    let socket = server.meta["socket"].as_str().map(PathBuf::from);
                    let (server_pty, _) = holder.adopt(&server, history, None);
                    let server = Server::Held(Arc::new(server_pty));
                    let mode = self.kept_mode(id).await;
                    let permissions = self.codex_permissions(id, mode, record.approve_for_me);
                    socket.map(|socket| {
                        let follower = self.codex_follower(record.cli_session_id.clone());
                        let mut link =
                            self.observe_codex(id, server, socket, follower.at_once(), permissions);
                        link.mode = mode;
                        link.settled = Settled::Unsaid;
                        self.settle_unsaid(id);
                        link
                    })
                }
                other => {
                    held.strays.extend(other);
                    None
                }
            };
            // On an account, its transcript changed since its process
            // started: read for a `/login` inside it before what it reports
            // is filed.
            let scan = match (record.engine, &record.transcript, record.account) {
                (Engine::Claude, Some(path), Some(_)) => std::fs::metadata(path)
                    .and_then(|m| m.modified())
                    .is_ok_and(|m| DateTime::<Utc>::from(m) >= started_at)
                    .then(|| PathBuf::from(path)),
                _ => None,
            };
            let mut st = self.0.state.lock();
            let scan = scan.filter(|_| !st.relogged.contains(&id));
            if scan.is_some() {
                st.scan_pending.insert(id);
            }
            // The sign-in it was started on, whoever the CLI is by now.
            let own_key = st.own_keys.get(&id).cloned();
            let pty = Arc::new(pty);
            let exited = Arc::downgrade(&pty);
            if record.engine == Engine::Claude {
                taken.push((id, Arc::downgrade(&pty)));
            }
            st.live.insert(
                id,
                Live {
                    pty,
                    token: h.meta["token"].as_str().unwrap_or_default().to_string(),
                    fail_closed: h.meta["failClosed"].as_bool().unwrap_or(false),
                    current_tool: None,
                    // What it asked is shown again once every session is
                    // back (`carry_asks`): its terminal's to answer now.
                    pending: None,
                    answer: None,
                    ended: false,
                    stopping: false,
                    _codex: codex,
                    terminal: None,
                    fixed_ground: None,
                    background: Default::default(),
                    baseline: Default::default(),
                    prompts: 0,
                    denials: Vec::new(),
                    allowed: HashSet::new(),
                    interrupted: false,
                    ends: 0,
                    // Whatever it asks now, it asked before Desk took it
                    // back: nothing sent before then answers it.
                    ended_at: Some(Utc::now()),
                    reading: None,
                    closing: false,
                    codex_asks: Vec::new(),
                    // Devin's shell stays from call to call: it may have
                    // moved before the hub restarted, unseen.
                    moved: record.engine == Engine::Devin,
                    codex_sent: HashMap::new(),
                    held: None,
                    open_question: None,
                    codex_question: None,
                    codex_wait: Default::default(),
                    plan_approved: None,
                    flights: HashMap::new(),
                    behind: Vec::new(),
                    own_key,
                    started_at,
                    breaker: Default::default(),
                    after_dialog: None,
                    untrusted: false,
                },
            );
            drop(st);
            if record.engine == Engine::Devin {
                self.devin_launched(id, started_at);
            }
            tokio::spawn(self.clone().on_exit(id, record.engine, exited, exit));
            // Its process is the holder's, so it is Desk's: a record that
            // says another terminal's (as a stopping hub could leave it) is
            // put right.
            let foreign = record.origin != Origin::Desk || record.external_pid.is_some();
            if foreign || !record.state.is_running() {
                self.change(id, |r, _| {
                    r.origin = Origin::Desk;
                    r.external_pid = None;
                    if !r.state.is_running() {
                        r.state = SessionState::Idle;
                    }
                });
            } else {
                self.publish(id);
            }
            tracing::info!(%id, "desk session taken back from the PTY holder");
            // A `/login` inside it while the hub was away, or before this hub
            // could tell: it runs on that sign-in.
            if let Some(path) = scan {
                let desk = self.clone();
                tokio::spawn(async move {
                    // Whatever ends it (done, too long, a panic): what waited
                    // is filed.
                    let _release = identities::ScanRelease::new(desk.clone(), id);
                    let scan = async {
                        let read = tokio::task::spawn_blocking(move || {
                            transcript::last_login_since(&path, started_at)
                        });
                        let found = match read.await {
                            Ok(Ok(found)) => found,
                            Ok(Err(e)) => {
                                tracing::warn!(session = %id, error = %e, "couldn't read a session's transcript for a /login inside it");
                                None
                            }
                            Err(e) => {
                                tracing::warn!(session = %id, error = %e, "reading a session's transcript for a /login failed");
                                None
                            }
                        };
                        desk.login_scan_done(id, found).await;
                    };
                    if tokio::time::timeout(LOGIN_SCAN_WAIT, scan).await.is_err() {
                        tracing::warn!(session = %id, "reading a session's transcript for a /login took too long: what it reports is filed as before");
                    }
                });
            }
        }
        held.strays.extend(held.servers.into_values());
        for stray in held.strays {
            if stray.exited {
                holder.reap(stray.id);
            } else {
                tracing::info!(id = %stray.id, "ending a held terminal no session owns");
                let socket = stray.meta["socket"].as_str().map(PathBuf::from);
                let pty = Arc::new(holder.adopt(&stray, 0, None).0);
                match socket {
                    // An app-server and its workers are stopped as a session's are.
                    Some(socket) => stop_held_server(pty, socket),
                    None => pty.kill(),
                }
            }
        }
        taken
    }

    fn view_of(state: &State, r: &SessionRecord) -> SessionView {
        let live = state.live.get(&r.id);
        let mut view = SessionView::new(
            r,
            live.is_some(),
            live.and_then(|l| l.current_tool.clone()),
            live.and_then(|l| l.pending.clone()),
        );
        view.asks_in_dialog = live.is_some_and(Live::asks_in_dialog);
        view.group = Self::group_ref(&state.layout, &groups::session_item(r.id));
        (view.account, view.switching_to) = Self::account_refs(state, r);
        view.background = live.and_then(|l| l.background.view());
        view.restarted = state.restarted.get(&r.id).map(|(r, _)| *r);
        view.fixed_ground = live.and_then(|l| l.fixed_ground);
        view.interrupted = live.is_some_and(|l| l.interrupted);
        view.reading = live.is_some_and(|l| l.reading.is_some());
        view.prompts = live.map_or(0, |l| l.prompts);
        view.failure = state.turn_failures.get(&r.id).cloned();
        view.failed = view
            .failure
            .as_ref()
            .filter(|_| r.state != SessionState::Closed && !state.verdict_pending.contains(&r.id))
            .map(crate::limit::TurnFailure::said);
        view.exited = state.exited.get(&r.id).cloned();
        view.deps = state.deps.get(&r.id).map(|k| k.deps.clone());
        view.mode = live.and(state.modes_started.get(&r.id).copied());
        view.network = live.and_then(|l| l._codex.as_ref()).and_then(|c| c.network);
        view.waits_on_you = Self::waits_on_you(state, &view);
        view.boss_has = Self::boss_has(state, &view);
        view.waits = Self::waits_in(state, r.id);
        view.untrusted = live
            .filter(|l| l.untrusted && r.state == SessionState::Starting)
            .map(|_| dialogs::untrusted_words(&r.cwd));
        view.model_held = Self::model_held(state, r.id, Utc::now());
        view
    }

    fn save(&self, r: SessionRecord) {
        let mut st = self.0.state.lock();
        let before = st.records.get(&r.id).map(|old| Self::view_of(&st, old));
        self.saved(&mut st, before, r);
    }

    /// Saves `r`, recording what changed since `before` as activity, under
    /// the lock it was changed under: what it writes leaves in the order the
    /// session changed.
    fn saved(&self, st: &mut State, before: Option<SessionView>, r: SessionRecord) {
        let said = st.person_said.remove(&r.id);
        if st.forgotten.contains(&r.id) {
            // Forgotten while it was changed elsewhere (a resume that failed
            // to launch): it stays forgotten.
            return;
        }
        st.records.insert(r.id, r.clone());
        // Closed: whatever it was signed in to inside is over.
        if r.state == SessionState::Closed && st.relogged.remove(&r.id) {
            st.relogged_unsettled.remove(&r.id);
            self.keep_state(identities::RELOGGED, Self::relogged_kept(st));
        }
        if r.state == SessionState::Closed && st.own_keys.remove(&r.id).is_some() {
            self.keep_own_keys();
        }
        let view = Self::view_of(st, &r);
        // Told below: [`Self::tell_model_held`] goes by what was last said.
        match view.model_held.clone() {
            Some(held) if r.state != SessionState::Closed => st.held_shown.insert(r.id, held),
            _ => st.held_shown.remove(&r.id),
        };
        if before.as_ref().is_none_or(|b| b.state != view.state) {
            st.state_since.insert(r.id, view.updated_at);
        }
        let transitions = Transition::of(before.as_ref(), &view, &st.decided);
        let noticed = transitions
            .iter()
            .any(|t| transition::wants_attention(t, st.acted.contains(&r.id)));
        if noticed {
            st.attention.insert(r.id, view.updated_at);
        }
        transitions.iter().for_each(|t| {
            if let Transition::Unblocked { pending, .. } = t {
                st.decided.remove(&pending.id);
            }
        });
        let change = self
            .0
            .store
            .notices_bosses()
            .then(|| Self::boss_change(st, said, &transitions, &view))
            .flatten();
        let events = Self::session_events(st, &transitions, &view);
        let open_turn = st.turns.get(&r.id).map(|o| o.id);
        let mut ops = Self::turn_ops(st, &transitions, &view);
        self.keep_asks(st, r.id, open_turn, &mut ops);
        let id = r.id;
        // A switch of account that waited for its turn to end.
        let turn_over = transitions.iter().any(|t| {
            matches!(
                t,
                Transition::Finished { .. }
                    | Transition::Asked { .. }
                    | Transition::Halted
                    | Transition::Dismissed
                    | Transition::Stopped { .. }
                    | Transition::Interrupted
            )
        });
        let read = Self::deps_read(st, id, &transitions, turn_over);
        // A session running here whose turn an API error ended: how it
        // ended is turn_ended's and its transcript's to say.
        let reported = st.live.contains_key(&id) && view.failure.is_some();
        let hit_limit = view.engine == Engine::Claude
            && !reported
            && transitions.iter().any(|t| match t {
                Transition::Finished { reply } => {
                    transition::finished(reply, &view).0 == crate::floor::Outcome::Limit
                }
                _ => false,
            });
        if hit_limit {
            // When Claude Code said it resets; else what a reading says. The
            // account it stopped on, whichever credential of it it ran on.
            let raw = Self::raw_stopped(st, id);
            Self::mark_hit(
                st,
                id,
                &raw,
                view.failure.as_ref().and_then(|f| f.limit()),
                Utc::now(),
            );
            let desk = self.clone();
            tokio::spawn(async move { desk.accounts_moved().await });
        }
        // A rate limit whose transcript hasn't said yet whether it was the
        // plan's: its switch waits for that (the limit carries on with
        // "Continue").
        let verdict_pending = reported
            && matches!(&view.failure, Some(crate::limit::TurnFailure::Failed(e)) if e == "rate_limit")
            && st.verdict_pending.contains(&id);
        // A switch that waited for the work it left running: that ended.
        let drained =
            before.as_ref().is_some_and(|b| b.background.is_some()) && view.background.is_none();
        // Carried out by the one driver of this session's switches.
        if turn_over && !verdict_pending && st.switches.contains_key(&id) {
            let desk = self.clone();
            tokio::spawn(async move {
                if let Err(e) = desk.drive_switch(id, None).await {
                    tracing::warn!(session = %id, error = %e, "couldn't move a session to its account");
                }
            });
        } else if drained && st.switches.contains_key(&id) {
            // What it ran ended: Claude Code tells it so, in a turn of its
            // own, unless it went quietly. That turn's end moves it; past
            // the grace with none, it moves then.
            let desk = self.clone();
            tokio::spawn(async move {
                tokio::time::sleep(DRAINED_GRACE).await;
                let quiet = desk.view(id).is_ok_and(|v| {
                    v.background.is_none()
                        && !matches!(
                            v.state,
                            SessionState::Starting | SessionState::Working | SessionState::Blocked
                        )
                });
                if quiet {
                    desk.drive_waiting_switch(id);
                }
            });
        }
        let _ = self
            .0
            .persist
            .send(Persist::Put(Box::new(r), change.map(Box::new)));
        let closed = view.state == SessionState::Closed;
        if before
            .as_ref()
            .is_none_or(|b| (b.state == SessionState::Closed) != closed)
        {
            let _ = self.0.persist.send(Persist::Closed(id, closed));
        }
        if noticed {
            let _ = self.0.persist.send(Persist::Attention(id, view.updated_at));
        }
        let view = match read {
            true => SessionView { deps: None, ..view },
            false => view,
        };
        let _ = self.0.events.send(DeskEvent::Session {
            session: Box::new(view),
        });
        events.into_iter().for_each(|e| self.note(e));
        self.log_turns(ops);
    }

    fn log_turns(&self, ops: Vec<TurnOp>) {
        ops.into_iter().for_each(|op| {
            let _ = self.0.persist.send(Persist::Turn(Box::new(op)));
        });
    }

    /// The floor's writes for a session's change, keeping its open turn and
    /// writing its progress no more often than [`PROGRESS_EVERY`].
    fn turn_ops(st: &mut State, transitions: &[Transition<'_>], now: &SessionView) -> Vec<TurnOp> {
        let open = st.turns.get(&now.id).copied();
        let (ops, after) = transition::turn_ops(
            transitions,
            now,
            open.map(|o| o.id),
            now.updated_at,
            Uuid::new_v4,
        );
        let progressed = open
            .filter(|o| Some(o.id) == after)
            .and_then(|o| o.progressed);
        let due = progressed.is_none_or(|at| at.elapsed() >= PROGRESS_EVERY);
        let ops: Vec<TurnOp> = ops
            .into_iter()
            .filter(|op| due || !matches!(op, TurnOp::Progress { .. }))
            .collect();
        let wrote_progress = ops.iter().any(|op| matches!(op, TurnOp::Progress { .. }));
        match after {
            Some(id) => {
                st.turns.insert(
                    now.id,
                    OpenTurn {
                        id,
                        progressed: if wrote_progress {
                            Some(std::time::Instant::now())
                        } else {
                            progressed
                        },
                    },
                );
            }
            None => {
                st.turns.remove(&now.id);
            }
        }
        ops
    }

    /// The turns the floor's log has open for sessions running now.
    pub fn open_turns(&self) -> HashSet<Uuid> {
        self.0.state.lock().turns.values().map(|t| t.id).collect()
    }

    /// Who each engine on this computer is signed in as, as last read.
    pub fn sign_ins(&self) -> SignIns {
        SignIns {
            by_engine: self
                .0
                .engines
                .lock()
                .iter()
                .map(|(e, i)| (*e, i.sign_in.clone()))
                .collect(),
        }
    }

    /// Every engine read again now (one read under way is shared), as after
    /// Desk installed one or signed one in: then as [`Desk::engines`].
    ///
    /// Asked more than [`ENGINES_READS_A_MINUTE`] times in a minute by one
    /// `caller` (the signed-in person; none for the hub's own token), it
    /// answers them what was last read without reading: each read runs
    /// every engine's program, which asking without end mustn't do, and one
    /// asker going on doesn't hold back another.
    pub async fn engines_read_now(&self, caller: Option<&str>) -> Vec<engine::EngineView> {
        let asked = std::time::Instant::now();
        {
            let mut all = self.0.engines_read_asked.lock();
            let minute = Duration::from_secs(60);
            all.retain(|_, r| r.back().is_some_and(|t| asked.duration_since(*t) < minute));
            let recent = all.entry(caller.map(str::to_string)).or_default();
            while recent
                .front()
                .is_some_and(|t| asked.duration_since(*t) >= minute)
            {
                recent.pop_front();
            }
            if recent.len() >= ENGINES_READS_A_MINUTE {
                tracing::debug!("engines asked to be read too often: answering the last read");
                return self.engines();
            }
            recent.push_back(asked);
        }
        let reads = Engine::ALL
            .into_iter()
            .map(|e| self.read_engine_since(e, asked, Since::Ended));
        futures::future::join_all(reads).await;
        self.spend_signed_in();
        self.engines()
    }

    /// How many reads of every engine `caller` asked for in the last minute.
    #[cfg(test)]
    pub(crate) fn engines_reads_this_minute(&self, caller: Option<&str>) -> usize {
        self.0
            .engines_read_asked
            .lock()
            .get(&caller.map(str::to_string))
            .map_or(0, |r| r.len())
    }

    /// Every engine as Settings → Engines and the new session dialog show
    /// it: its program, whether it is installed, its version and sign-in,
    /// and where Desk runs it.
    pub fn engines(&self) -> Vec<engine::EngineView> {
        let read = self.0.engines.lock().clone();
        Engine::ALL
            .into_iter()
            .map(|e| engine::view_of(e, self.program(e), read.get(&e)))
            .collect()
    }

    /// The person's timezone, as the hub's crew says it (UTC before its
    /// routes are mounted).
    pub fn timezone(&self) -> chrono_tz::Tz {
        self.reader().map_or(chrono_tz::UTC, |c| c.timezone())
    }

    /// `engine`'s program, when the hub names one.
    fn program(&self, engine: Engine) -> Option<&Path> {
        self.0.opts.programs.get(&engine).map(PathBuf::as_path)
    }

    /// `engine`'s program, which a session of it can't start without.
    fn program_of(&self, engine: Engine) -> Result<&Path, DeskError> {
        self.program(engine).ok_or_else(|| {
            DeskError::Invalid(format!("Desk has no program set for {}", engine.title()))
        })
    }

    /// Reads every engine's version and sign-in now and every
    /// [`ENGINES_EVERY`], until the desk stops; Claude Code's sooner while
    /// sessions wait on it ([`UNREAD_EVERY`]).
    async fn read_engines(self) {
        let mut tick = tokio::time::interval(ENGINES_EVERY);
        let first = tokio::time::Instant::now() + UNREAD_EVERY;
        let mut soon = tokio::time::interval_at(first, UNREAD_EVERY);
        soon.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = self.0.cancel.cancelled() => return,
                _ = tick.tick() => {}
                _ = soon.tick() => {
                    if self.holds_wait_on_sign_in() {
                        self.read_engine_now(Engine::Claude).await;
                    }
                    continue;
                }
            }
            let asked = std::time::Instant::now();
            let reads = Engine::ALL
                .into_iter()
                .map(|e| self.read_engine_since(e, asked, Since::Ended));
            futures::future::join_all(reads).await;
            self.spend_signed_in();
        }
    }

    /// Reads `engine` again now, rather than at the next look: its sign-in
    /// has just changed, so only a read begun from now on says it.
    async fn read_engine_now(&self, engine: Engine) {
        self.read_engine_since(engine, std::time::Instant::now(), Since::Began)
            .await;
        self.spend_signed_in();
    }

    /// Whether this computer's own sign-in is read again before words of
    /// `by`'s start a turn of `engine` on login `side`: another may have been
    /// made in a terminal since. Only where that can matter: they aren't the
    /// person's own, the turn is on that sign-in, and a login is held for a
    /// model, or a yes to that sign-in is kept.
    pub(super) fn own_read_due(&self, by: Option<&By>, engine: Engine, side: Option<Uuid>) -> bool {
        if Giver::of(by) == Giver::Person || engine != Engine::Claude || side.is_some() {
            return false;
        }
        let st = self.0.state.lock();
        let own = |yes: &Yes| !matches!(yes.of, Some(identities::Raw::Account(_)));
        Self::any_held(&st, Utc::now()) || st.kept_at_limit.values().any(own)
    }

    /// Reads it where that is due ([`Self::own_read_due`]), unless a read has
    /// just ended, whatever that said. It asks the CLI for its version and
    /// its status: no call to a model.
    pub(super) async fn own_read_first(&self, by: Option<&By>, engine: Engine, side: Option<Uuid>) {
        if !self.own_read_due(by, engine, side) {
            return;
        }
        let now = std::time::Instant::now();
        let since = now.checked_sub(JUST_READ).unwrap_or(now);
        self.read_engine_since(Engine::Claude, since, Since::Ended)
            .await;
        self.spend_signed_in();
    }

    /// What a turn in session `id`, as it runs, is on.
    pub(super) fn turn_on(&self, id: Uuid) -> Option<(Engine, Option<Uuid>)> {
        let st = self.0.state.lock();
        let r = st.records.get(&id)?;
        Some((r.engine, Self::running_on(&st, id)))
    }

    /// [`Self::own_read_first`], for words typed into session `id`.
    pub(super) async fn own_read_first_in(&self, id: Uuid, by: Option<&By>) {
        if let Some((engine, side)) = self.turn_on(id) {
            self.own_read_first(by, engine, side).await;
        }
    }

    /// Reads `engine` and keeps what it said, unless a read since `asked`
    /// already did ([`Since`]). One read of an engine at a time: a caller
    /// that comes while one is under way waits for it.
    pub(super) async fn read_engine_since(
        &self,
        engine: Engine,
        asked: std::time::Instant,
        since: Since,
    ) {
        let Some(program) = self.program(engine).map(Path::to_path_buf) else {
            // No Claude Code here: its sign-in is read, as none, so what
            // waited on it is filed and nothing waits on it again.
            if engine == Engine::Claude && !self.0.state.lock().own_read {
                self.own_identity_read(None);
            }
            return;
        };
        let Some(gate) = self.0.engine_reads.get(&engine).map(Arc::clone) else {
            return;
        };
        let mut last = gate.lock().await;
        let fresh = last.is_some_and(|r| match since {
            Since::Began => r.began >= asked,
            Since::Ended => r.ended >= asked,
        });
        if fresh {
            return;
        }
        let began = std::time::Instant::now();
        let began_at = Utc::now();
        let read = self.read_engine(engine, &program).await;
        let was_out = self.engine_read(engine) == Some(engine::SignIn::Out);
        let back_in = was_out && matches!(read.sign_in, engine::SignIn::In { .. });
        if engine == Engine::Claude {
            let own = match &read.sign_in {
                engine::SignIn::Unknown => None,
                said => Some(said.claude_identity()),
            };
            if !self.own_identity_read_since(own, began) {
                // From before a sign-in: whoever heard of it reads again.
                return;
            }
        }
        self.0.engines.lock().insert(engine, read);
        if engine == Engine::Claude && back_in {
            // What was refused as it was read may be this one's.
            self.own_signed_in_again(began_at);
        }
        *last = Some(EngineRead {
            began,
            ended: std::time::Instant::now(),
        });
    }

    /// Whether `engine`'s sign-in was ever read here (unreadable is read).
    pub(super) fn engine_read(&self, engine: Engine) -> Option<engine::SignIn> {
        self.0
            .engines
            .lock()
            .get(&engine)
            .map(|i| i.sign_in.clone())
    }

    /// Since when a read of an engine serves a session starting now: while
    /// the last stop's sessions are restored, any since the hub started;
    /// else one that ends after now (one under way is shared).
    pub(super) fn read_asked(&self) -> std::time::Instant {
        self.0
            .restoring_since
            .lock()
            .unwrap_or_else(std::time::Instant::now)
    }

    /// What `engine`'s `program` says of its version and its sign-in.
    async fn read_engine(&self, engine: Engine, program: &Path) -> Installed {
        let args = engine.version_args().unwrap_or_default();
        let version = self.cli_says(program, args).await.and_then(|(out, err)| {
            engine::Version::read(&out).or_else(|| engine::Version::read(&err))
        });
        let sign_in = match (engine, version) {
            (_, None) => engine::SignIn::Unknown,
            (Engine::Claude, Some(_)) => self
                .cli_says(program, &["auth", "status", "--json"])
                .await
                .map_or(engine::SignIn::Unknown, |(out, _)| {
                    if let Some((identity, profile)) = engine::claude_profile(&out) {
                        self.profile_read(&identity, profile);
                    }
                    engine::claude_sign_in(&out)
                }),
            // Codex says it on stderr.
            (Engine::Codex, Some(_)) => self.cli_says(program, &["login", "status"]).await.map_or(
                engine::SignIn::Unknown,
                |(out, err)| match engine::codex_sign_in(&out) {
                    engine::SignIn::Unknown => engine::codex_sign_in(&err),
                    known => known,
                },
            ),
            // Asked as a session of it runs, without a key ahead of its
            // login; what it says nothing readable of, its file says.
            (Engine::Devin, Some(_)) => {
                let added = self.0.state.lock().session_env.clone();
                let env = engine::devin_login_env(&self.with_added(&added));
                let said =
                    self.cli_says_in(program, &["auth", "status"], &env)
                        .await
                        .map_or(engine::SignIn::Unknown, |(out, err)| {
                            match engine::devin_status_sign_in(&out) {
                                engine::SignIn::Unknown => engine::devin_status_sign_in(&err),
                                known => known,
                            }
                        });
                match said {
                    engine::SignIn::Unknown => engine::devin_sign_in(&env, Path::is_file),
                    known => known,
                }
            }
            (Engine::Copilot, Some(_)) => engine::copilot_sign_in(&self.0.env),
            (Engine::Gemini | Engine::OpenCode | Engine::Cursor | Engine::Custom, Some(_)) => {
                engine::SignIn::Unknown
            }
        };
        Installed { version, sign_in }
    }

    /// What `program args` prints, on stdout and on stderr, run as the
    /// person's sessions are; `None` when it can't be run or doesn't answer
    /// in time.
    async fn cli_says(&self, program: &Path, args: &[&str]) -> Option<(String, String)> {
        self.cli_says_in(program, args, &self.0.env).await
    }

    /// [`Self::cli_says`], run in `env`.
    async fn cli_says_in(
        &self,
        program: &Path,
        args: &[&str],
        env: &BTreeMap<String, String>,
    ) -> Option<(String, String)> {
        let run = tokio::process::Command::new(program)
            .args(args)
            .env_clear()
            .envs(env)
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true)
            .output();
        let out = tokio::time::timeout(SIGN_IN_WAIT, run).await.ok()?.ok()?;
        let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
        Some((text(&out.stdout), text(&out.stderr)))
    }

    /// Passes the plan's rate limits a Claude Code session on this computer
    /// reported to the hub: of its account when it runs on one, else of the
    /// CLI's own sign-in.
    fn report_usage(&self, limits: Value, session: Option<Uuid>) {
        self.report_usage_at(limits, session, Utc::now());
    }

    /// [`Self::report_usage`], of a reading taken at `at`.
    pub(super) fn report_usage_at(&self, limits: Value, session: Option<Uuid>, at: DateTime<Utc>) {
        let Some(plans) = &self.0.plans else {
            return;
        };
        // Filed by the credential the session runs on now (a `/login`
        // inside moves it to the CLI's own sign-in), under the account that
        // is: one card per account, whichever credential of it reported.
        let (raw, ids) = {
            let mut st = self.0.state.lock();
            // Its transcript still being read for a `/login` inside it: kept
            // until it is known which sign-in it runs on.
            if let Some(id) = session.filter(|id| st.scan_pending.contains(id)) {
                identities::Waiting::Usage(limits, id, at).wait(&mut st);
                return;
            }
            let raw = match session {
                Some(id) => Self::raw_running(&st, id),
                None => Self::raw_of(&st, None),
            };
            // The CLI's own sign-in, not read yet, or not since a `/login`:
            // held until it is.
            let unread = !st.own_read || st.own_login_unread;
            if matches!(raw, identities::Raw::Own(_)) && unread {
                if st.own_waiting.len() >= OWN_WAITING_MAX {
                    st.own_waiting.remove(0);
                }
                st.own_waiting.push((limits, session, at));
                return;
            }
            let ids = Self::plan_ids(&st, &raw);
            (raw, ids)
        };
        let by = session.map_or(
            identities::Writer::Unattributed,
            identities::Writer::Session,
        );
        self.report_usage_on(plans, &raw, ids, limits, at, by);
    }

    /// `limits` read at `at` of the sign-in `raw`, whose plan's readings are
    /// kept by `ids`: kept as the plan card's reading, the account's
    /// standing and its print. The windows it says.
    pub(super) fn report_usage_on(
        &self,
        plans: &Arc<dyn PlanSink>,
        raw: &identities::Raw,
        ids: Option<Vec<String>>,
        limits: Value,
        at: DateTime<Utc>,
        by: identities::Writer,
    ) -> Vec<crate::usage::LimitWindow> {
        let on_own = matches!(raw, identities::Raw::Own(_));
        let own = self.sign_ins().of(Engine::Claude).plan_account();
        let account = match ids {
            Some(ids) => crate::usage::LocalAccount {
                ids,
                plan: own.and_then(|o| o.plan).filter(|_| on_own),
            },
            None => own.unwrap_or_default(),
        };
        let windows = plans.windows(LocalPlan::Claude, &limits);
        plans.local_at(LocalPlan::Claude, limits, account, at);
        self.observe_print(raw, &windows, at);
        self.plan_read(raw, windows.clone(), at, by);
        windows
    }

    /// The process a session's own background work runs under: its
    /// app-server for Codex; for Claude Code, the CLI, or the terminal's
    /// shell it runs in.
    fn root_of(l: &Live, engine: Engine) -> Option<u32> {
        match engine {
            Engine::Claude | Engine::Devin => l.pty.pid(),
            Engine::Codex => l._codex.as_ref()?.server.pid(),
            // Desk doesn't run these yet ([`engine::views`]).
            Engine::Gemini
            | Engine::Copilot
            | Engine::OpenCode
            | Engine::Cursor
            | Engine::Custom => None,
        }
    }

    /// What already runs under a session's own process, as its turn begins.
    async fn already_running(&self, id: Uuid) -> Option<HashSet<u32>> {
        let root = {
            let st = self.0.state.lock();
            let engine = st.records.get(&id)?.engine;
            Self::root_of(st.live.get(&id)?, engine)?
        };
        let table = procs::table().await?;
        Some(procs::under(&table, root).iter().map(|p| p.pid).collect())
    }

    /// Where a session's background work is looked for: its own process,
    /// its engine, and what ran under it as its turn began.
    fn look_of(st: &State, id: Uuid) -> Option<Look> {
        let r = st.records.get(&id)?;
        let l = st.live.get(&id)?;
        Some(Look {
            root: Self::root_of(l, r.engine)?,
            engine: r.engine,
            baseline: l.baseline.clone(),
        })
    }

    /// How many of a session's background processes `table` lists running:
    /// Claude Code's tool shells; for Codex, what its app-server started in
    /// the turn and left running, each once whatever it runs under it.
    fn running<P: AsRef<procs::Proc>>(table: &[P], look: &Look) -> usize {
        match (look.engine, &look.baseline) {
            (Engine::Claude, _) => procs::under(table, look.root)
                .into_iter()
                .filter(|p| procs::is_tool_shell(p.as_ref()))
                .count(),
            (Engine::Codex, Some(before)) => procs::children(table, look.root)
                .filter(|p| !before.contains(&p.as_ref().pid))
                .count(),
            (Engine::Codex, None) => 0,
            (
                Engine::Gemini
                | Engine::Copilot
                | Engine::OpenCode
                | Engine::Cursor
                | Engine::Devin
                | Engine::Custom,
                _,
            ) => 0,
        }
    }

    /// What of a session's background work runs now, read as its turn
    /// ends so the end and what it left running are one change.
    async fn running_now(&self, id: Uuid) -> Option<usize> {
        let look = Self::look_of(&self.0.state.lock(), id)?;
        Some(Self::running(&procs::table().await?, &look))
    }

    /// Looks at what runs under each of `ids` whose turn is done and that
    /// has background work, or may have it unreported.
    async fn look_at_background(&self, ids: &[Uuid]) {
        let due = self.background_due(ids);
        if due.is_empty() {
            return;
        }
        if let Some(table) = procs::table().await {
            self.background_looked(due, &table);
        }
    }

    /// Those of `ids` whose turn is done and that have background work, or
    /// may have it unreported, and where it runs.
    fn background_due(&self, ids: &[Uuid]) -> Vec<(Uuid, Look)> {
        let st = self.0.state.lock();
        ids.iter()
            .filter(|id| {
                st.records
                    .get(id)
                    .is_some_and(|r| matches!(r.state, SessionState::Done | SessionState::Asking))
                    && st.live.get(id).is_some_and(|l| l.background.worth_a_look())
            })
            .filter_map(|id| Some((*id, Self::look_of(&st, *id)?)))
            .collect()
    }

    /// Records what of `due`'s background work `table` lists running.
    fn background_looked<P: AsRef<procs::Proc>>(&self, due: Vec<(Uuid, Look)>, table: &[P]) {
        let unseen = self.shell_unseen();
        for (id, look) in due {
            let running = Self::running(table, &look);
            let now = Utc::now();
            self.change_unseen(id, |st| {
                let found = st.sight.get(&id).map(|s| &s.found);
                if let Some(l) = st.live.get_mut(&id) {
                    l.background =
                        std::mem::take(&mut l.background).looked(running, found, now, unseen);
                }
            });
        }
    }

    /// Looks at every session's background work every [`LOOK_EVERY`], and
    /// samples the working ones every [`SightOptions::every`] in the same
    /// listing, until the desk stops.
    async fn watch_background(self) {
        let mut tick = tokio::time::interval(LOOK_EVERY);
        let mut sampled: Option<std::time::Instant> = None;
        loop {
            tokio::select! {
                _ = self.0.cancel.cancelled() => return,
                _ = tick.tick() => {}
            }
            self.keep_claude_files().await;
            if sampled.is_none_or(|at| at.elapsed() >= self.0.opts.sight.every) {
                sampled = Some(std::time::Instant::now());
                self.sight_pass().await;
                continue;
            }
            let ids: Vec<Uuid> = self.0.state.lock().live.keys().copied().collect();
            self.look_at_background(&ids).await;
        }
    }

    /// The environment a CLI Desk starts runs in: the base, with what Desk
    /// added, the person's own plugin folders kept ahead of Desk's.
    fn with_added(&self, added: &BTreeMap<String, String>) -> BTreeMap<String, String> {
        let mut env = self.0.env.clone();
        env.extend(added.clone());
        match plugin_dirs(self.0.opts.env.get(PLUGIN_DIRS), added.get(PLUGIN_DIRS)) {
            Some(dirs) => env.insert(PLUGIN_DIRS.into(), dirs),
            None => env.remove(PLUGIN_DIRS),
        };
        env
    }

    /// Tells every Desk watching.
    pub(crate) fn announce(&self, event: DeskEvent) {
        let _ = self.0.events.send(event);
    }

    /// Records `event` in Activity and tells every Desk watching.
    pub fn note(&self, mut event: Event) {
        self.stamp(&mut event);
        let _ = self.0.persist.send(Persist::Event(Box::new(event.clone())));
        let _ = self.0.events.send(DeskEvent::Activity {
            event: Box::new(event),
        });
    }

    /// What a boss may hear of `transitions`, a session's change to `now`
    /// ([`crate::boss_notice`]): never what a boss or the person did to it
    /// through Desk, who recorded that, nor its progress, nor a request it
    /// waits on, which the boss deciding it hears of.
    fn boss_change(
        st: &State,
        said: Option<String>,
        transitions: &[Transition<'_>],
        now: &SessionView,
    ) -> Option<SessionChange> {
        let acted = st.acted.contains(&now.id);
        let died = now.ended_as_started().map(Exited::told);
        let happened: Vec<Happened> = said
            .map(Happened::PersonSaid)
            .into_iter()
            .chain(transitions.iter().filter_map(|t| match *t {
                Transition::Asked { asked, .. } => Some(Happened::Asked(crew::ItemQuestion {
                    text: asked.ask.clone(),
                    options: asked.options.clone(),
                })),
                Transition::Finished { reply } => Some(match transition::finished(reply, now) {
                    (Outcome::Asked, _, Some(question)) => Happened::Asked(question),
                    (Outcome::Finished | Outcome::Asked, ..) => Happened::Finished,
                    (
                        Outcome::Failed | Outcome::Limit | Outcome::Stopped | Outcome::Interrupted,
                        ..,
                    ) => Happened::Failed,
                }),
                Transition::Stopped { .. } | Transition::Interrupted if died.is_some() => {
                    died.clone().map(Happened::Stopped)
                }
                Transition::Stopped { closed } => {
                    (!acted).then(|| Happened::Stopped(stopped_words(closed).into()))
                }
                Transition::Interrupted => Some(Happened::Stopped(LOST.into())),
                _ => None,
            }))
            .collect();
        (!happened.is_empty()).then(|| SessionChange {
            session: now.clone(),
            happened,
            reply: st.replies.get(&now.id).map(|r| r.text.clone()),
        })
    }

    /// The events a session's own change makes: what it started, needs,
    /// finished, asked or hit.
    fn session_events(
        st: &mut State,
        transitions: &[Transition<'_>],
        now: &SessionView,
    ) -> Vec<Event> {
        let me = Party::session(now);
        let own = |kind: Kind, text: String| Event::new(kind, me.clone(), Some(me.clone()), text);
        // Ended as it started: a failure, whichever state it was lost from.
        let died = now.ended_as_started().map(|e| own(Kind::Failed, e.told()));
        transitions
            .iter()
            .filter_map(|t| match *t {
                Transition::Started => Some(own(
                    Kind::Started,
                    match now.origin {
                        Origin::External => "started in another terminal".into(),
                        Origin::Desk => "started".into(),
                    },
                )),
                Transition::Prompted { prompt } => Some(own(
                    Kind::Started,
                    format!("started “{}”", crew::one_line(prompt, 100)),
                )),
                Transition::Blocked { pending } => {
                    Some(own(Kind::NeedsYou, asking(pending)).approval(pending.id))
                }
                Transition::Unblocked {
                    pending,
                    by_desk: false,
                } => Some(
                    own(Kind::Answered, "was answered in its terminal".into()).approval(pending.id),
                ),
                Transition::Unblocked { by_desk: true, .. }
                | Transition::Spoke { .. }
                | Transition::ToTerminal { .. }
                | Transition::Answerable { .. } => None,
                Transition::Asked { asked, .. } => {
                    let text = match &asked.denied {
                        Some(d) => format!("stopped: {} was not allowed", d.name()),
                        None => format!("asked “{}”", asked.ask),
                    };
                    let question = crew::ItemQuestion {
                        text: asked.ask.clone(),
                        options: asked.options.clone(),
                    };
                    Some(
                        own(Kind::Question, text)
                            .detail(serde_json::json!({ "question": question, "why": asked.why })),
                    )
                }
                // Whoever did it recorded it.
                Transition::Halted | Transition::Dismissed => None,
                Transition::Finished { reply } => Some(match transition::finished(reply, now) {
                    // Said against the login it happened on, so the boss
                    // names it.
                    (Outcome::Limit, _, _) => {
                        let hit = now.failure.as_ref().and_then(|f| f.limit());
                        let window = match hit.and_then(|h| h.minutes()) {
                            Some(300) => "5-hour limit",
                            Some(10_080) => "weekly limit",
                            _ => "usage limit",
                        };
                        let text = match &now.account {
                            Some(a) => format!("hit {}'s {window}", a.name),
                            None => format!("hit its {window}"),
                        };
                        own(Kind::Limit, text).detail(serde_json::json!({
                            "login": now.account,
                            "window": hit.and_then(|h| h.window.clone()),
                            "resetsAt": hit.and_then(|h| h.resets_at),
                        }))
                    }
                    (Outcome::Failed, _, _)
                        if now.failure.as_ref().is_some_and(|f| f.refused()) =>
                    {
                        let reason = crate::limit::refusal_reason(Some(reply));
                        let text = match &now.account {
                            Some(a) => format!("was turned away on {}: {reason}", a.name),
                            None => format!("was turned away: {reason}"),
                        };
                        own(Kind::Failed, text)
                            .detail(serde_json::json!({ "login": now.account, "refused": reason }))
                    }
                    (Outcome::Asked, _, Some(q)) => {
                        own(Kind::Question, format!("asked “{}”", q.text))
                            .detail(serde_json::json!({ "question": q }))
                    }
                    (_, Some(answer), _) => own(Kind::Finished, format!("finished · {answer}")),
                    _ => own(Kind::Finished, "finished".into()),
                }),
                Transition::Stopped { .. } | Transition::Interrupted if died.is_some() => {
                    st.acted.remove(&now.id);
                    died.clone()
                }
                Transition::Stopped { closed } => (!st.acted.remove(&now.id))
                    .then(|| own(Kind::Stopped, stopped_words(closed).into())),
                Transition::Background { from, count } => (from == 0 && count > 0).then(|| {
                    own(
                        Kind::Working,
                        format!("is waiting on {}", background_tasks(count)),
                    )
                }),
                Transition::Interrupted => {
                    st.acted.remove(&now.id);
                    Some(own(Kind::Failed, LOST.into()))
                }
                Transition::Resumed => {
                    (!st.acted.remove(&now.id)).then(|| own(Kind::Resumed, "resumed".into()))
                }
                Transition::Tool { tool } => {
                    let due = st
                        .working_noted
                        .get(&now.id)
                        .is_none_or(|at| at.elapsed() >= WORKING_EVERY);
                    due.then(|| {
                        st.working_noted.insert(now.id, std::time::Instant::now());
                        own(
                            Kind::Working,
                            format!("is running {}", crew::clip(tool, 120)),
                        )
                    })
                }
            })
            .collect()
    }

    /// What each phone has a speech provider asked for now.
    pub(crate) fn voiced(&self) -> &crate::phone::Rooms {
        &self.0.voiced
    }

    /// The registry and the crew's tables.
    pub fn store(&self) -> &DeskStore {
        &self.0.store
    }

    /// What agents may touch on this computer, on this desk's registry.
    pub fn computer(&self) -> crate::computer::Computer {
        crate::computer::Computer::new(Arc::clone(&self.0.store))
    }

    /// Reads the replies the rules can't tell about through `crew` (the
    /// hub's cheap model), for as long as it is there.
    pub fn read_replies_with(&self, crew: &Arc<dyn crew::Crew>) {
        *self.0.reader.lock() = Some(Arc::downgrade(crew));
    }

    /// When the session last did something worth the person's attention.
    pub fn attention_at(&self, id: Uuid) -> Option<DateTime<Utc>> {
        self.0.state.lock().attention.get(&id).copied()
    }

    /// When the session came into the state it is in.
    pub fn state_since(&self, id: Uuid) -> Option<DateTime<Utc>> {
        self.0.state.lock().state_since.get(&id).copied()
    }

    fn publish(&self, id: Uuid) {
        let view = {
            let st = self.0.state.lock();
            st.records.get(&id).map(|r| Self::view_of(&st, r))
        };
        if let Some(session) = view {
            let _ = self.0.events.send(DeskEvent::Session {
                session: Box::new(session),
            });
        }
    }

    /// Applies `f` to a session's record (and its live part, if running),
    /// then persists and announces the result.
    fn change(&self, id: Uuid, f: impl FnOnce(&mut SessionRecord, Option<&mut Live>)) {
        self.change_since(None, id, f);
    }

    /// [`Self::change`], reading the change from `seen` when the session's
    /// live part already moved on from it.
    fn change_since(
        &self,
        seen: Option<SessionView>,
        id: Uuid,
        f: impl FnOnce(&mut SessionRecord, Option<&mut Live>),
    ) {
        self.change_in(&mut self.0.state.lock(), seen, id, f);
    }

    /// [`Self::change_since`], with Desk's state already held.
    fn change_in(
        &self,
        st: &mut State,
        seen: Option<SessionView>,
        id: Uuid,
        f: impl FnOnce(&mut SessionRecord, Option<&mut Live>),
    ) {
        let Some(old) = st.records.get(&id) else {
            return;
        };
        let before = seen.unwrap_or_else(|| Self::view_of(st, old));
        let r = st.records.get_mut(&id).expect("just read");
        f(r, st.live.get_mut(&id));
        r.updated_at = Utc::now();
        let r = r.clone();
        self.saved(st, Some(before), r);
    }

    /// Applies `f` to what Desk keeps of a session beside its record: kept
    /// as it is while what a Desk sees of the session stays the same (a
    /// look counting the shells it missed), else saved and announced as any
    /// change is.
    fn change_unseen(&self, id: Uuid, f: impl FnOnce(&mut State)) {
        let mut guard = self.0.state.lock();
        let st = &mut *guard;
        let Some(before) = st.records.get(&id).map(|r| Self::view_of(st, r)) else {
            return;
        };
        f(st);
        if st
            .records
            .get(&id)
            .is_some_and(|r| Self::view_of(st, r) != before)
        {
            self.change_in(st, Some(before), id, |_, _| {});
        }
    }

    fn record(&self, id: Uuid) -> Result<SessionRecord, DeskError> {
        self.0
            .state
            .lock()
            .records
            .get(&id)
            .cloned()
            .ok_or(DeskError::NotFound)
    }

    /// The reply `id`'s turn ended on: heard `whole`, or only its kept
    /// start (`preview`), which lets go of a whole one heard before. What
    /// its card keeps, set with it; neither heard, none.
    fn reply_heard(
        &self,
        id: Uuid,
        whole: Option<&str>,
        preview: Option<String>,
    ) -> Option<String> {
        let mut st = self.0.state.lock();
        match whole.map(crew::Reply::of).filter(|r| !r.text.is_empty()) {
            Some(r) => {
                let kept = transcript::clip(&r.text);
                st.replies.insert(id, r);
                Some(kept)
            }
            None => {
                if preview.is_some() {
                    st.replies.remove(&id);
                }
                preview
            }
        }
    }

    /// `id`'s last reply as Desk heard it whole, if it did.
    pub fn reply(&self, id: Uuid) -> Option<crew::Reply> {
        self.0.state.lock().replies.get(&id).cloned()
    }

    /// What `v`'s boss reads of its last reply, from character `from`, at
    /// most `most` characters, told what else there is as `on` can read it
    /// ([`crew::reply_for_boss`]).
    pub fn reply_for_boss(
        &self,
        v: &SessionView,
        from: usize,
        most: usize,
        on: crew::ReadOn,
    ) -> Option<String> {
        crew::reply_for_boss(
            self.reply(v.id).as_ref(),
            v.last_reply.as_deref(),
            self.record(v.id).is_ok_and(|r| r.transcript.is_some()),
            from,
            most,
            on,
        )
    }

    /// A page of `v`'s last reply, as crew.history reads it: from character
    /// `from` of the reply `turn` names. One replaced since is said to be,
    /// and one Desk no longer holds whole is said not to be held, never
    /// read on in another.
    pub fn reply_read(&self, v: &SessionView, from: usize, turn: Option<&str>) -> Option<String> {
        let held = self.reply(v.id).or_else(|| {
            v.last_reply
                .as_deref()
                .filter(|p| !transcript::clipped(p))
                .map(crew::Reply::of)
        });
        match (turn, held) {
            (Some(_), None) => Some(
                match self.record(v.id).is_ok_and(|r| r.transcript.is_some()) {
                    true => {
                        "[Desk no longer holds the whole of the reply you were reading (Desk \
                         restarted since): read it whole in its transcript with crew.inside \
                         (session_id, facet: transcript).]"
                    }
                    false => {
                        "[Desk no longer holds the whole of the reply you were reading (Desk \
                          restarted since), and keeps no transcript of it.]"
                    }
                }
                .into(),
            ),
            (Some(t), Some(r)) if r.turn != t => Some(
                "[its reply changed since you began reading it. Read the new one from the start \
                 (reply_from: 0).]"
                    .into(),
            ),
            _ => self.reply_for_boss(v, from, crew::REPLY_PAGE, crew::ReadOn::Tools),
        }
    }

    pub fn view(&self, id: Uuid) -> Result<SessionView, DeskError> {
        let st = self.0.state.lock();
        st.records
            .get(&id)
            .map(|r| Self::view_of(&st, r))
            .ok_or(DeskError::NotFound)
    }

    /// [`Self::list`], each saying whether its boss answers what it asks
    /// itself and which grant holds it: what Desk's list of the sessions
    /// shows.
    pub fn listed(&self) -> Vec<ListedSession> {
        let crew = self.crew();
        self.list()
            .into_iter()
            .map(|view| ListedSession {
                boss_answers: crew.as_ref().is_some_and(|c| c.answers_itself(&view)),
                grant: self.grant_group_of(view.id),
                view,
            })
            .collect()
    }

    pub fn list(&self) -> Vec<SessionView> {
        let st = self.0.state.lock();
        let mut all: Vec<_> = st
            .records
            .values()
            .filter(|r| r.state != SessionState::Closed)
            .map(|r| Self::view_of(&st, r))
            .collect();
        all.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
        all
    }

    /// Tells the bosses that hear of Desk's changes, once they do, of the
    /// sessions this start found lost with the hub before it while they
    /// worked: a change made before anything listened, and a turn's end
    /// they would wait on for ever. Each is told once, whether or not Desk
    /// has started it again since; one lost done or idle is not.
    pub async fn tell_bosses_lost(&self) {
        let lost: Vec<SessionChange> = {
            let mut st = self.0.state.lock();
            std::mem::take(&mut st.lost_at_start)
                .into_iter()
                .filter_map(|id| {
                    let view = Self::view_of(&st, st.records.get(&id)?);
                    let back = st.live.contains_key(&id);
                    Some(SessionChange {
                        session: view,
                        happened: vec![Happened::Stopped(lost_with_hub(back).into())],
                        reply: None,
                    })
                })
                .collect()
        };
        for change in lost {
            let Some(notices) = self
                .0
                .store
                .addressed(Some(crate::boss_notice::Noticed::Session(&change)))
                .await
            else {
                continue;
            };
            if let Err(e) = self.0.store.with_notices(&*notices, async |_| Ok(())).await {
                tracing::warn!(session = %change.session.id, error = %format!("{e:#}"), "the bosses weren't told of a session lost with the hub");
            }
        }
    }

    pub fn restore_offer(&self) -> Vec<SessionView> {
        let st = self.0.state.lock();
        st.records
            .values()
            .filter(|r| r.restore_offer && !st.live.contains_key(&r.id))
            .map(|r| Self::view_of(&st, r))
            .collect()
    }

    /// Every change from now, without a snapshot. A loop that listens
    /// subscribes before it is spawned (its `fn` returns the future it
    /// runs): nothing that happens once its owner has started is missed
    /// while the loop starts.
    pub fn events(&self) -> broadcast::Receiver<DeskEvent> {
        self.0.events.subscribe()
    }

    /// The current snapshot and every change after it.
    pub fn subscribe(&self) -> (DeskEvent, broadcast::Receiver<DeskEvent>) {
        let rx = self.0.events.subscribe();
        (
            DeskEvent::Snapshot {
                sessions: self.list(),
                restore: self.restore_offer(),
                rooms: self.rooms(),
                terminals: self.terminals(),
                layout: self.layout(),
            },
            rx,
        )
    }

    /// The folders live sessions run in.
    pub fn live_folders(&self) -> Vec<PathBuf> {
        let st = self.0.state.lock();
        st.live
            .keys()
            .filter_map(|id| st.records.get(id))
            .map(|r| PathBuf::from(&r.cwd))
            .collect()
    }

    /// Where repositories are cloned here, from now on: `[desk]
    /// projects_root` (`~/x`, or a folder inside the home).
    pub fn set_projects_root(&self, root: Option<String>) {
        *self.0.projects_root.lock() = root.filter(|r| !r.trim().is_empty());
    }

    /// `repo`'s checkout here for a session: `folder` when it is one, one
    /// found under the home, or a clone begun into the projects folder
    /// ([`crate::repos::Cloner::checkout`]).
    pub fn repo_checkout(
        &self,
        repo: &crate::repos::Repo,
        folder: Option<&str>,
    ) -> crate::repos::Got {
        let root = self
            .0
            .projects_root
            .lock()
            .clone()
            .unwrap_or_else(|| crate::repos::PROJECTS_ROOT.to_string());
        self.0.cloner.checkout(
            repo,
            folder,
            &root,
            self.home_folder().as_deref(),
            &self.0.env,
        )
    }

    /// Every checkout of `repo` under the home ([`crate::repos::find`]).
    pub fn repo_checkouts(&self, repo: &crate::repos::Repo) -> Vec<crate::repos::Checkout> {
        self.home_folder()
            .map(|h| crate::repos::find(repo, &h))
            .unwrap_or_default()
    }

    /// The person's login environment, as their sessions get it.
    pub(crate) fn login_env(&self) -> &BTreeMap<String, String> {
        &self.0.env
    }

    /// The hub user's home folder.
    pub fn home_folder(&self) -> Option<PathBuf> {
        (self.0.env.get("HOME").map(PathBuf::from))
            .or_else(|| std::env::var_os("HOME").map(PathBuf::from))
    }

    pub fn attach(&self, id: Uuid) -> Result<Arc<Pty>, DeskError> {
        self.0
            .state
            .lock()
            .live
            .get(&id)
            .map(|l| Arc::clone(&l.pty))
            .ok_or_else(|| DeskError::Conflict("session is not running".into()))
    }

    /// Starts a session; `by` is who asked (none: the session's own
    /// `started` is recorded).
    pub async fn create(&self, new: NewSession, by: Option<By>) -> Result<SessionView, DeskError> {
        self.start_session(new, None, None, by, false, false).await
    }

    /// Starts a session the person asked for in Desk, in a folder they
    /// chose: the one start whose CLI may trust its folder (see
    /// [`SessionRecord::folder_chosen`]). `deps`: its folder's dependencies
    /// are installed as it starts (a plan's ticket on this machine).
    pub async fn create_chosen(
        &self,
        new: NewSession,
        deps: bool,
    ) -> Result<SessionView, DeskError> {
        self.create_asked(new, deps, false).await
    }

    /// [`Self::create_chosen`]; `may_cost`: the person was warned that it may
    /// be charged, and said yes. Without it a start on a held login is
    /// refused with that warning.
    pub async fn create_asked(
        &self,
        new: NewSession,
        deps: bool,
        may_cost: bool,
    ) -> Result<SessionView, DeskError> {
        let by = By::you().agreeing(may_cost);
        self.start_session(new, None, None, Some(by), true, deps)
            .await
    }

    /// [`Self::create_chosen`] for a plan's ticket another computer handed
    /// as the person's, its first prompt carrying in `outside`. Nobody is
    /// asked here: refused on a held login, and that computer told why.
    pub async fn create_chosen_carrying(
        &self,
        new: NewSession,
        deps: bool,
        outside: Option<String>,
    ) -> Result<SessionView, DeskError> {
        let by = By {
            outside,
            ..By::you().in_desks_words()
        };
        let on = (new.engine, new.account, new.model.clone());
        self.start_session(new, None, None, Some(by), true, deps)
            .await
            .map_err(|e| self.held_elsewhere(e, on))
    }

    /// Starts a session the person asked for in Desk, as the session `id`:
    /// work handed on from the person's own computer, which kept its brief
    /// for that id. An id Desk has, or had, is refused, and so is one this
    /// computer's login is held for: nobody is asked here
    /// ([`Self::only_the_person_starts_on_held`]).
    pub async fn create_handed(&self, new: NewSession, id: Uuid) -> Result<SessionView, DeskError> {
        if id.is_nil() || self.0.store.get(id).await?.is_some() {
            return Err(DeskError::Conflict(format!(
                "the session {id} has started already"
            )));
        }
        let by = By::you().in_desks_words();
        let on = (new.engine, new.account, new.model.clone());
        self.start_session(new, Some(id), None, Some(by), true, false)
            .await
            .map_err(|e| self.held_elsewhere(e, on))
    }

    /// Starts a session for `boss`, which runs it from the start: it is in
    /// the boss's charge ([`crate::charge::How::Started`]), and in
    /// `new.group`, before it runs, so nothing it does or spends is ever
    /// outside them.
    pub async fn create_for(
        &self,
        new: NewSession,
        boss: &Party,
        by: By,
    ) -> Result<SessionView, DeskError> {
        self.start_session(new, None, Some(boss), Some(by), false, false)
            .await
    }

    /// [`Self::create_for`], as the session `id`: a plan's runner names its
    /// session before it starts, so a start cut off between the two starts
    /// that same session, and never another. An `id` Desk already has is
    /// refused: it started.
    /// Say whether an agent runs in Fast mode, by its id: a Codex session it
    /// starts (by a plan, a handoff or the crew) runs in Fast mode then too.
    pub fn agent_fast_with(&self, fast: AgentFast) {
        *self.0.agent_fast.lock() = Some(fast);
    }

    /// Whether the hub's own boss `boss` acts on its own now, as its saved
    /// settings say ([`charge::FullJudge::acts_on_its_own_now`]); never one
    /// served from a grant, nor before the hub has a judge.
    pub(crate) fn acts_on_its_own(&self, boss: &str) -> bool {
        let judge = self.0.full_judge.lock().clone();
        !crate::grant::is_served(boss) && judge.is_some_and(|j| j.acts_on_its_own_now(boss))
    }

    /// Whether a Codex session `party` starts runs in Fast mode: an agent's
    /// own `[llm] fast`; never for the person or Desk, who choose it per
    /// session.
    pub(crate) fn fast_for(&self, engine: Engine, party: &crew::Party) -> bool {
        let agent = matches!(
            party.kind,
            crew::PartyKind::Agent | crew::PartyKind::Manager
        );
        engine == Engine::Codex
            && agent
            && self
                .0
                .agent_fast
                .lock()
                .as_ref()
                .is_some_and(|fast| fast(&party.id))
    }

    pub(super) async fn create_for_as(
        &self,
        id: Uuid,
        new: NewSession,
        boss: &Party,
        by: By,
    ) -> Result<SessionView, DeskError> {
        self.start_session(new, Some(id), Some(boss), Some(by), false, true)
            .await
    }

    /// Starts `new`; `deps`: its folder's dependencies are installed as it
    /// starts ([`crate::deps`]): a plan's ticket, its folder vouched for by
    /// the plan's approval, or a folder the person chose.
    async fn start_session(
        &self,
        new: NewSession,
        id: Option<Uuid>,
        boss: Option<&Party>,
        by: Option<By>,
        folder_chosen: bool,
        deps: bool,
    ) -> Result<SessionView, DeskError> {
        let name = new.name.trim();
        if name.is_empty() {
            return Err(DeskError::Invalid("a session needs a name".into()));
        }
        let named = id.is_some();
        let id = match id {
            Some(id) if self.0.state.lock().records.contains_key(&id) => {
                return Err(DeskError::Conflict(format!(
                    "the session {id} has started already"
                )))
            }
            Some(id) => id,
            None => Uuid::new_v4(),
        };
        let mut steps = StartSteps::new(id);
        self.breaker_refuses_start(by.as_ref())?;
        // Before its login is chosen, where it names none.
        self.own_read_first(by.as_ref(), new.engine, new.account.flatten())
            .await;
        let group = new
            .group
            .as_deref()
            .map(str::trim)
            .filter(|g| !g.is_empty() && *g != UNGROUPED)
            .map(str::to_string);
        if let Some(g) = &group {
            if !self.layout().groups.iter().any(|x| &x.id == g) {
                return Err(DeskError::Invalid(format!(
                    "there's no group {g} in the sidebar"
                )));
            }
        }
        if boss.is_some() && !self.charges_loaded() {
            return Err(DeskError::Conflict(
                "Desk can't read which sessions bosses run just now; try again shortly.".into(),
            ));
        }
        check_env(&new.env)?;
        let reviewing = match (&new.review_of, boss) {
            (Some(r), Some(b)) => {
                r.check().map_err(DeskError::Invalid)?;
                let held = self.0.review_starts.lock().await;
                self.no_review_open_at(&b.id, r).await?;
                Some(held)
            }
            (Some(r), None) => {
                r.check().map_err(DeskError::Invalid)?;
                None
            }
            (None, _) => None,
        };
        let view = new
            .view
            .or_else(|| engine::views(new.engine).first().copied())
            .filter(|&v| engine::runs(new.engine, v))
            .ok_or_else(|| {
                DeskError::Invalid(match new.view {
                    Some(v) => format!(
                        "Desk can't start {} sessions in its {} view",
                        new.engine.title(),
                        v.as_str()
                    ),
                    None => format!("Desk can't start {} sessions yet", new.engine.title()),
                })
            })?;
        self.program_of(new.engine)?;
        if boss.is_some() && engine::caps(new.engine, view).line == engine::Deliver::None {
            return Err(DeskError::Invalid(format!(
                "{} sessions have no line for a boss to talk on",
                new.engine.title()
            )));
        }
        let changed = !new.env.is_empty() && {
            let mut st = self.0.state.lock();
            let changed = st.session_env != new.env;
            st.session_env.clone_from(&new.env);
            changed
        };
        if changed {
            let store = Arc::clone(&self.0.store);
            let env = serde_json::json!(new.env);
            tokio::spawn(async move {
                if let Err(e) = store.put_state(SESSION_ENV, &env).await {
                    tracing::warn!(error = %e, "couldn't keep what Desk adds to its sessions' environment");
                }
            });
        }
        if new.approve_for_me && new.engine != Engine::Codex {
            return Err(DeskError::Invalid(
                "only Codex sessions can approve for you".into(),
            ));
        }
        if new.fast && new.engine != Engine::Codex {
            return Err(DeskError::Invalid(
                "only Codex sessions run in Fast mode".into(),
            ));
        }
        let model = session_model(new.engine, new.model.as_deref())?;
        let named_login = new.account.is_some();
        let runs = RunsOn::starting(model.as_deref());
        let account = self.account_for(new.engine, new.account, runs)?;
        // Every start passes here, whoever asks for it.
        self.only_the_person_starts_on_held(
            by.as_ref(),
            new.engine,
            new.account,
            model.as_deref(),
        )?;
        if new.engine == Engine::Claude {
            self.started_on(account);
        }
        let cwd = PathBuf::from(&new.cwd);
        if !cwd.is_dir() {
            return Err(DeskError::Invalid(format!("{} is not a folder", new.cwd)));
        }
        // A review reads its head in a worktree of its own, named for it
        // whatever else was said.
        let mut made = None;
        let (cwd, branch) = match (
            new.worktree
                .as_deref()
                .map(str::trim)
                .filter(|b| !b.is_empty()),
            &new.review_of,
        ) {
            (_, Some(r)) => {
                let (path, fresh) = worktree::detached(
                    &cwd,
                    &crate::plan::review_worktree(&r.pr, &r.head_sha),
                    &r.head_sha,
                    &format!("refs/pull/{}/head", r.pr.number),
                )
                .await
                .map_err(|e| DeskError::Invalid(e.to_string()))?;
                made = fresh.then(|| path.clone());
                (path, None)
            }
            (Some(base), None) if new.fresh_worktree => {
                let (path, branch) = worktree::create_fresh(&cwd, base)
                    .await
                    .map_err(|e| DeskError::Invalid(e.to_string()))?;
                (path, Some(branch))
            }
            (Some(branch), None) => (
                worktree::create(&cwd, branch, worktree::OnTaken::from(new.worktree_beside))
                    .await
                    .map_err(|e| match e {
                        worktree::Unmade::Taken(why) => {
                            DeskError::WorktreeTaken { why, holder: None }
                        }
                        worktree::Unmade::Failed(e) => DeskError::Invalid(e.to_string()),
                    })?,
                Some(branch.to_string()),
            ),
            (None, _) => (cwd, None),
        };
        steps.reached("worktree");
        // A review reads a worktree beside the session that works in it.
        let held =
            worktree_hold::held_folder(&cwd, branch.is_some()).filter(|_| new.review_of.is_none());
        let hold = match held {
            Some(folder) => Some(self.worktree_hold(folder).await),
            None => None,
        };
        steps.reached("hold");
        let ready = match deps {
            true => {
                let at = deps::canonical(&cwd).await;
                deps::found(at.clone()).await.map(|f| (at, f))
            }
            false => None,
        };
        steps.reached("deps");
        let own = new.prompt.clone().unwrap_or_default();
        let prompt = match (new.prompt, &ready) {
            (Some(p), Some((_, f))) => {
                Some(format!("{p}\n\n{}", crate::deps::Deps::begun(f).brief()))
            }
            (p, _) => p,
        };
        let prompt = match &new.review_of {
            Some(r) => {
                let verdict = crate::plan::review_instruction(&r.head_sha);
                Some(match prompt {
                    Some(p) => format!("{p}\n\n{verdict}"),
                    None => verdict,
                })
            }
            None => prompt,
        };
        let now = Utc::now();
        let caps = engine::caps(new.engine, view);
        let record = SessionRecord {
            id,
            engine: new.engine,
            view,
            engine_version: self.version_of(new.engine),
            approve_for_me: new.approve_for_me && new.engine == Engine::Codex,
            fast: new.fast && new.engine == Engine::Codex,
            model,
            account,
            name: name.to_string(),
            goal: new.goal.trim().to_string(),
            cwd: cwd.to_string_lossy().into_owned(),
            branch,
            origin: Origin::Desk,
            state: SessionState::Starting,
            approvals: match caps.approvals {
                engine::Answerer::Desk => new.approvals.unwrap_or(Approvals::Desk),
                engine::Answerer::Terminal | engine::Answerer::None => Approvals::Terminal,
            },
            // Claude Code takes the id Desk gives it; Codex says its thread's.
            cli_session_id: (new.engine == Engine::Claude).then(|| id.to_string()),
            transcript: None,
            last_prompt: prompt.clone(),
            last_reply: None,
            external_pid: None,
            restore_offer: false,
            terminal_id: None,
            display_name: None,
            folder_chosen: folder_chosen && boss.is_none(),
            asked: None,
            created_at: now,
            updated_at: now,
        };
        let placing = {
            let mut st = self.0.state.lock();
            if let Some(e) = hold.as_ref().and_then(|h| h.refuses(&st, id)) {
                return Err(e);
            }
            st.records.insert(id, record.clone());
            boss.map(|boss| self.reserve_charge(&mut st, id, boss, group.as_deref()))
        };
        // Where it belongs, before it can do or spend anything.
        let mut placed = self.start_placed(id, group.as_deref(), boss).await;
        drop(placing);
        steps.reached("placed");
        // A session named before it starts (a plan's) is written down
        // before its process is: after a stop between the two, its id is
        // known, and the process the holder kept for it is adopted rather
        // than a second one started, so its first prompt goes in once.
        if placed.is_ok() && named {
            placed = self.0.store.put(&record).await.map_err(DeskError::Internal);
        }
        // Linked before it runs, to the boss that started it: a review it
        // can't be found by is never recorded.
        if let (Ok(()), Some(r), Some(b)) = (&placed, &new.review_of, boss) {
            placed = self
                .0
                .store
                .pr_review_link(id, &b.id, r)
                .await
                .map_err(DeskError::Internal);
        }
        drop(reviewing);
        // What its first prompt carries in from outside, as the agents Desk
        // shares its work with are told it.
        if let (Ok(()), Some(_)) = (&placed, &prompt) {
            let outside = by.as_ref().and_then(|by| self.carried_by(by));
            placed = self
                .0
                .store
                .put_session_start(id, outside.as_deref())
                .await
                .map_err(DeskError::Internal);
        }
        let given = prompt
            .as_deref()
            .map(|p| Given::around("", &own, &p[own.len()..], Giver::of(by.as_ref())));
        steps.reached("recorded");
        if placed.is_ok() {
            placed = self.give(id, given.as_ref()).await;
        }
        steps.reached("given");
        // A Claude Code session a boss that acts on its own starts opens in
        // auto, kept while it runs it and still acts on its own.
        if let (Ok(()), Some(b), Engine::Claude) = (&placed, boss, new.engine) {
            if self.acts_on_its_own(&b.id) {
                placed = self.start_in_auto(id, &b.id).await;
            }
        }
        steps.reached("auto");
        let launched = match placed {
            Ok(()) => self.launch(&record, false, prompt.as_deref()).await,
            Err(e) => Err(e),
        };
        steps.reached("launched");
        if let Err(e) = launched {
            if let Some(r) = &new.review_of {
                if let Err(e) = self.0.store.pr_review_unlink(id).await {
                    tracing::warn!(session = %id, error = %e, "a review that didn't start stays linked");
                }
                if let Some(path) = &made {
                    if let Err(e) = worktree::remove(path, &r.head_sha).await {
                        tracing::warn!(session = %id, error = %e, "the worktree of a review that didn't start stays");
                    }
                }
            }
            self.0.state.lock().records.remove(&id);
            self.not_given(id, given.as_ref()).await;
            self.start_unplaced(id, group.is_some(), boss.is_some())
                .await;
            return Err(e);
        }
        if let Some((at, found)) = &ready {
            self.deps_begin(id, at, found);
        }
        // Persist what hooks may already have changed since launch.
        self.change(id, |_, _| {});
        let view = self.view(id)?;
        let me = Party::session(&view);
        self.note(match by {
            Some(by) => by.event(Kind::Started, Some(me), format!("started {}", view.label())),
            None => Event::new(Kind::Started, me.clone(), Some(me), "started"),
        });
        if named_login || self.0.opts.account_keys.is_none() {
            self.started_on_held(&view);
        }
        if let Some(boss) = boss {
            self.started_note(&view, boss).await;
        }
        steps.started();
        Ok(view)
    }

    /// Refuses a second review of `r`'s pull request at its head while a
    /// review session `boss` started there is still open.
    async fn no_review_open_at(
        &self,
        boss: &str,
        r: &crate::plan::ReviewOf,
    ) -> Result<(), DeskError> {
        let started = self
            .0
            .store
            .pr_reviews_at(boss, &r.pr, &r.head_sha)
            .await
            .map_err(DeskError::Internal)?;
        match started.into_iter().find_map(|s| {
            self.view(s)
                .ok()
                .filter(|v| v.state != SessionState::Closed)
        }) {
            Some(v) => Err(DeskError::Conflict(format!(
                "{} reviews {}/{}#{} at that head already: nudge it, or record its verdict",
                v.label(),
                r.pr.owner,
                r.pr.repo,
                r.pr.number
            ))),
            None => Ok(()),
        }
    }

    /// Puts `id`, about to run, in `group` and in `boss`'s charge.
    async fn start_placed(
        &self,
        id: Uuid,
        group: Option<&str>,
        boss: Option<&Party>,
    ) -> Result<(), DeskError> {
        // A session a boss served from a grant starts is born in that
        // grant first, whichever engine this is: it is the boss's only while
        // its grant names it.
        if let (Some(g), Some(b)) = (group, boss) {
            if crate::grant::is_served(&b.id) {
                self.served_born(id, g, &b.id).await?;
            }
        }
        if let Some(boss) = boss {
            self.charge_started(id, boss, group).await?;
        }
        if let Some(g) = group {
            // On a machine whose groups are its grants, it is born in its
            // group's grant.
            if self.born_in(id, g).await? {
                return Ok(());
            }
            let item = groups::session_item(id);
            // Starting in its group is no move: nothing of a move is done.
            self.0.scopes.lock().placing.insert(id);
            let put = self.change_layout(|l| l.put(&item, g, None)).await;
            self.0.scopes.lock().placing.remove(&id);
            put?;
        }
        Ok(())
    }

    /// Keeps who gives `id` the prompt it is about to be started on.
    async fn give(&self, id: Uuid, given: Option<&Given>) -> Result<(), DeskError> {
        match given {
            Some(given) => self
                .0
                .store
                .put_given(id, given)
                .await
                .map_err(DeskError::Internal),
            None => Ok(()),
        }
    }

    /// `id` didn't start, so its prompt never went in.
    async fn not_given(&self, id: Uuid, given: Option<&Given>) {
        let Some(given) = given else { return };
        if let Err(e) = self.0.store.drop_given(given.id).await {
            tracing::warn!(session = %id, error = format!("{e:#}"), "a prompt that never went in stays kept as given");
        }
    }

    /// Undoes [`Self::start_placed`] for a session that didn't run.
    async fn start_unplaced(&self, id: Uuid, grouped: bool, charged: bool) {
        if charged {
            self.charge_forget(id);
            if let Err(e) = self.0.store.delete(id).await {
                tracing::warn!(%id, error = format!("{e:#}"), "a session that didn't start keeps its charge's row until it is forgotten");
            }
        }
        if grouped {
            self.born_undo(id).await;
            self.drop_from_layout(id).await;
        }
    }

    pub fn update(&self, id: Uuid, patch: SessionPatch) -> Result<SessionView, DeskError> {
        self.record(id)?;
        if patch.name.as_deref().is_some_and(|n| n.trim().is_empty()) {
            return Err(DeskError::Invalid("a session needs a name".into()));
        }
        let display_name = patch
            .display_name
            .map(|n| n.map(|n| n.trim().to_string()).filter(|n| !n.is_empty()));
        if display_name
            .as_ref()
            .is_some_and(|n| n.as_ref().is_some_and(|n| n.chars().count() > 200))
        {
            return Err(DeskError::Invalid(
                "a name is at most 200 characters".into(),
            ));
        }
        self.change(id, |r, l| {
            if let Some(n) = patch.name {
                r.name = n.trim().to_string();
            }
            // Back to the terminal while Desk holds a request: the terminal
            // asks it, as Claude Code's own dialog.
            if patch.approvals == Some(Approvals::Terminal) {
                if let Some(l) = l {
                    if let Some(answer) = l.answer.take() {
                        let _ = answer.send(claude::ask_in_terminal());
                    }
                    if let Some(p) = l.pending.as_mut() {
                        p.answerable = false;
                    }
                }
            }
            if let Some(g) = patch.goal {
                r.goal = g.trim().to_string();
            }
            if let Some(a) = patch
                .approvals
                .filter(|_| engine::caps(r.engine, r.view).approvals == engine::Answerer::Desk)
            {
                r.approvals = a;
            }
            if let Some(n) = display_name {
                r.display_name = n;
            }
        });
        self.view(id)
    }

    pub fn stop(&self, id: Uuid, by: Option<By>) -> Result<SessionView, DeskError> {
        let pty = {
            let mut st = self.0.state.lock();
            let live = st
                .live
                .get_mut(&id)
                .ok_or_else(|| DeskError::Conflict("session is not running".into()))?;
            if live.terminal.is_some() {
                return Err(DeskError::Conflict(
                    "this session runs in a terminal; end it there, or interrupt its turn (desk.interrupt)"
                        .into(),
                ));
            }
            live.stopping = true;
            let pty = Arc::clone(&live.pty);
            if by.is_some() {
                st.acted.insert(id);
            }
            pty
        };
        pty.kill();
        self.stop_firmly(id, &pty);
        let view = self.view(id)?;
        if let Some(by) = by {
            self.note(by.event(
                Kind::Stopped,
                Some(Party::session(&view)),
                format!("stopped {}", view.label()),
            ));
        }
        Ok(view)
    }

    /// After Stop's SIGHUP (the PTY's, which a program may handle and
    /// outlive), SIGTERM and then SIGKILL to its process group
    /// ([`end_firmly`]), while the hub still holds that same PTY for the
    /// session, or the holder still runs its process after the hub's link
    /// to it ended. It is held from now ([`crate::leader`]), and signalled by
    /// the hub itself, so a holder started by an older Desk, which only
    /// hangs up, ends it too.
    pub(super) fn stop_firmly(&self, id: Uuid, pty: &Arc<Pty>) {
        let Some(pid) = pty.pid() else {
            return;
        };
        let Some(leader) = crate::leader::Leader::of(pid) else {
            return;
        };
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let (desk, held) = (self.clone(), Arc::downgrade(pty));
        let still = move || {
            let (desk, held) = (desk.clone(), held.clone());
            async move {
                let holds = desk
                    .0
                    .state
                    .lock()
                    .live
                    .get(&id)
                    .map(|l| held.upgrade().is_some_and(|p| Arc::ptr_eq(&l.pty, &p)));
                match (holds, desk.holder().await) {
                    (Some(same), _) => same,
                    (None, Some(holder)) => Self::holder_runs(&holder, id, pid).await,
                    (None, None) => false,
                }
            }
        };
        rt.spawn(end_firmly(id, leader, still));
    }

    pub async fn resume(
        &self,
        id: Uuid,
        prompt: Option<String>,
        by: Option<By>,
    ) -> Result<SessionView, DeskError> {
        self.resume_as(id, prompt, by, false).await
    }

    /// [`Self::resume`]; `restoring` only for Desk's restore at its launch
    /// ([`Self::restore_at_launch`]), which brings back what ran together
    /// in a worktree before. Every other resume is checked against its hold.
    async fn resume_as(
        &self,
        id: Uuid,
        prompt: Option<String>,
        by: Option<By>,
        restoring: bool,
    ) -> Result<SessionView, DeskError> {
        // A session Desk's breaker holds goes on only by the person: anyone
        // else's resume, or a prompt with it, is refused. A restore at start
        // (no one, no prompt) starts no turn, and the hold stays.
        self.boss_holds(id, by.as_ref())?;
        self.mode_lets(id, by.as_ref())?;
        self.person_resumes(id, by.as_ref()).await;
        if by.is_some() || prompt.is_some() {
            self.breaker_refuses_prompt(id, by.as_ref())?;
        }
        let carrier = by.clone();
        self.resume_checked(id, prompt, by, carrier.as_ref(), restoring, false)
            .await
    }

    /// [`Self::resume`], the breaker already asked; `restoring` when it is
    /// Desk's restore, which brings back what ran together before; `decided`
    /// when its login's hold was asked of the prompt already, before what ran
    /// was stopped: refused now, it would be left so.
    async fn resume_checked(
        &self,
        id: Uuid,
        prompt: Option<String>,
        by: Option<By>,
        carrier: Option<&By>,
        restoring: bool,
        decided: bool,
    ) -> Result<SessionView, DeskError> {
        if self.engine_of(id).is_none() {
            self.load(id).await?;
        }
        // The note of what a restart stopped is Desk's own words, whoever
        // starts it: it is kept, never refused.
        let note = prompt.is_none() && self.0.state.lock().cut_off.contains_key(&id);
        if note || (prompt.is_some() && !decided) {
            let giver = by.as_ref().or(carrier).filter(|_| !note);
            if let Ok(r) = self.record(id) {
                self.own_read_first(giver, r.engine, r.account).await;
            }
        }
        // Its run before ends whole first ([`Self::on_exit`]), and it is
        // read after: what that end said is never saved over.
        let lock = self.run_lock(id);
        let ending = lock.lock().await;
        let r = self.load(id).await?;
        self.read_last_model(id).await;
        self.hear_model(id, None).await;
        if prompt.is_some() && !decided {
            self.held_model_refuses_start(id, by.as_ref().or(carrier))?;
        }
        if self.0.state.lock().live.contains_key(&id) {
            return Err(DeskError::Conflict("session is already running".into()));
        }
        // Over by now. A session's files are written under it too.
        let _writing = matches!(r.engine, Engine::Devin | Engine::Claude).then_some(ending);
        // Started again and again by anyone but the person, a session that
        // ends the same way each time would only go on ending.
        if by
            .as_ref()
            .or(carrier)
            .is_some_and(|b| b.party.kind != crew::PartyKind::You)
        {
            if let Some(e) = self
                .0
                .state
                .lock()
                .exited
                .get(&id)
                .filter(|e| e.repeats > 0)
            {
                return Err(DeskError::Conflict(e.again()));
            }
        }
        if r.origin == Origin::External && r.external_pid.is_some_and(adopt::alive) {
            return Err(DeskError::Conflict(
                "still running in another terminal — close it there first".into(),
            ));
        }
        // Its turn had ended, or it was stopped, as Desk last knew it: the
        // process it left is ended. Otherwise its turn may still run.
        if self.held_untaken(id).await {
            if matches!(
                r.state,
                SessionState::Starting
                    | SessionState::Working
                    | SessionState::Blocked
                    | SessionState::Interrupted
            ) {
                return Err(DeskError::Conflict(
                    "this session's earlier process is still running in Desk's terminal keeper, though Desk lost hold of it, and its turn may not be over: restart the session to end that process and go on from its conversation"
                        .into(),
                ));
            }
            self.end_held(id).await?;
        }
        // Desk's own restore brings back what ran together before; any
        // other resume (anyone's, a restart, a start again) is checked.
        let held = (!restoring)
            .then(|| worktree_hold::held_folder(Path::new(&r.cwd), r.branch.is_some()))
            .flatten();
        let hold = match held {
            Some(folder) => Some(self.worktree_hold(folder).await),
            None => None,
        };
        let _starting = Starting::of(self, id)?;
        // Devin's conversation, as Devin still lists it in its folder; a new
        // one, the person told why, when it doesn't.
        let (r, afresh) = match r.engine {
            Engine::Devin => match self.devin_carries(&r).await {
                devin_sessions::Carries::On(cli) => (
                    SessionRecord {
                        cli_session_id: Some(cli),
                        ..r
                    },
                    None,
                ),
                devin_sessions::Carries::Afresh(why) => (
                    SessionRecord {
                        cli_session_id: None,
                        ..r
                    },
                    Some(why),
                ),
            },
            _ => (r, None),
        };
        if r.cli_session_id.is_none() && afresh.is_none() {
            return Err(DeskError::Conflict(
                "this session never started a conversation, so there is nothing to resume".into(),
            ));
        }
        {
            let mut st = self.0.state.lock();
            if let Some(e) = hold.as_ref().and_then(|h| h.refuses(&st, id)) {
                return Err(e);
            }
            if by.is_some() {
                st.acted.insert(id);
            }
            // Starting again: how it last ended is over, kept only to tell
            // whether this start ends the same way.
            match st.exited.remove(&id).filter(|e| e.on_start) {
                Some(e) => st.ended_before.insert(id, e),
                None => st.ended_before.remove(&id),
            };
        }
        let carried = r.cli_session_id.clone();
        self.change(id, |r, _| {
            if r.engine == Engine::Devin {
                r.cli_session_id = carried;
            }
            r.origin = Origin::Desk;
            r.external_pid = None;
            // Desk runs it now, not the terminal it started in.
            r.terminal_id = None;
            r.state = SessionState::Starting;
            r.restore_offer = false;
            if let Some(p) = prompt.clone() {
                r.last_prompt = Some(p);
            }
        });
        // A boss's start carries the mode it last ran in, judged now, for
        // this launch alone.
        match self.carried_mode(id, carrier) {
            Some(m) => self.0.state.lock().modes_carried.insert(id, m),
            None => self.0.state.lock().modes_carried.remove(&id),
        };
        // What its last process had running was stopped with it: the first
        // thing it is told is that, by name where Desk knows them. Never
        // past a hold of Desk's breaker, which only the person lifts: kept
        // for the run after.
        let cut = self.0.state.lock().cut_off.remove(&id);
        // Past a hold by whoever resumes it: the person, at least.
        // The note alone starts a turn the hold stops at once: told with the
        // person's own words, or after the hold.
        let held = self
            .breaker_refuses_prompt(id, by.as_ref().or(carrier))
            .is_err()
            || (prompt.is_none()
                && (self.held(&breaker::session_subject(id)).is_some()
                    // Nor where its turn may be charged, on a login held for
                    // its model.
                    || self.held_model_refuses_start(id, None).is_err()));
        // A slash command runs only as the first thing typed: told after it.
        let command = prompt
            .as_deref()
            .is_some_and(|p| p.trim_start().starts_with('/'));
        let (cut, kept) = match (cut, held || command) {
            (Some(c), true) => (None, Some(c)),
            (c, _) => (c, None),
        };
        let now = Utc::now();
        let note = cut.as_ref().map(|c| {
            c.note(
                &c.at
                    .unwrap_or(now)
                    .with_timezone(&self.timezone())
                    .format("%H:%M")
                    .to_string(),
            )
        });
        let told = match (&note, &prompt) {
            (Some(n), Some(p)) => Some(format!("{n}\n\n{p}")),
            (Some(n), None) => Some(n.clone()),
            (None, p) => p.clone(),
        };
        let given = told.is_some().then(|| {
            let own = prompt.as_deref().unwrap_or_default();
            let giver = Giver::of(by.as_ref().or(carrier));
            Given::around(note.as_deref().unwrap_or_default(), own, "", giver)
        });
        let mut launched = match self.give(id, given.as_ref()).await {
            Ok(()) => self.launch(&r, afresh.is_none(), told.as_deref()).await,
            Err(e) => Err(e),
        };
        // A Codex thread that never ran a turn has no rollout, and Codex
        // won't resume it: nothing of it is lost, so it starts afresh, in
        // what it runs in now. One that ran a turn keeps Codex's refusal.
        let unwritten =
            matches!(&launched, Err(DeskError::Conflict(why)) if codex_unwritten(&r, why));
        let afresh = match afresh {
            None if unwritten => {
                tracing::info!(target: crate::STARTS, session = %id, "a Codex thread with no turn has no rollout: started afresh");
                self.change(id, |r, _| {
                    r.cli_session_id = None;
                    r.transcript = None;
                });
                let r = SessionRecord {
                    cli_session_id: None,
                    transcript: None,
                    ..r.clone()
                };
                launched = self.launch(&r, false, told.as_deref()).await;
                Some("Started it afresh: its conversation had no turn to go on from.".to_string())
            }
            afresh => afresh,
        };
        self.0.state.lock().modes_carried.remove(&id);
        {
            let mut st = self.0.state.lock();
            match &launched {
                Ok(()) => {
                    // Run again, a resumed CLI's word on what it ran before
                    // is never taken for what it runs now.
                    if let Some(l) = st.live.get_mut(&id).filter(|l| l.background.count() == 0) {
                        l.background = Background::after_restart(cut.as_ref().or(kept.as_ref()));
                    }
                    if let Some(kept) = kept {
                        st.cut_off.insert(id, kept);
                    }
                    // Until the turn that looks at it ends; a process
                    // ending before then has it told again.
                    match cut {
                        Some(c) => {
                            let on = crate::model::Restarted {
                                at: c.at.unwrap_or(now),
                                stopped: u32::try_from(c.count).unwrap_or(u32::MAX),
                            };
                            st.restarted.insert(id, (on, c));
                        }
                        None => {
                            st.restarted.remove(&id);
                        }
                    }
                }
                // Not run: what it had is still to be told.
                Err(_) => {
                    if let Some(c) = cut.or(kept) {
                        st.cut_off.insert(id, c);
                    }
                }
            }
        }
        if let (Ok(()), Some(why)) = (&launched, &afresh) {
            if let Ok(view) = self.view(id) {
                self.note(Event::new(
                    Kind::Restarted,
                    Party::desk(),
                    Some(Party::session(&view)),
                    why.clone(),
                ));
            }
        }
        if launched.is_ok() {
            self.breaker_launched(id);
            if let Some(p) = &told {
                // Its first prompt is the resumer's, never the terminal's.
                self.breaker_typed(id, p, None);
            }
        }
        if let Err(e) = launched {
            self.not_given(id, given.as_ref()).await;
            self.0.state.lock().acted.remove(&id);
            self.save(SessionRecord {
                updated_at: Utc::now(),
                ..r
            });
            return Err(e);
        }
        // Back on a login held for its model: the person is told, or it moves.
        if self.held_model_refuses_start(id, None).is_err() {
            self.fail_over_soon();
        }
        let view = self.view(id)?;
        let stopped = view.restarted.map(|r| r.stopped);
        // [`Self::restart`] says it, as its restart.
        let restarting = by.is_none() && carrier.is_some();
        match (by, stopped) {
            (Some(by), _) => {
                let text = match &prompt {
                    Some(p) => {
                        format!("resumed {}{}", view.label(), given::with_prompt(p))
                    }
                    None => format!("resumed {}", view.label()),
                };
                let e = by.event(Kind::Resumed, Some(Party::session(&view)), text);
                self.note(with_stopped(e, stopped));
            }
            // Run again by no one named (the hub's own restore): what it had
            // running and was told is said all the same.
            (None, Some(n)) if !restarting => {
                let e = Event::new(
                    Kind::Resumed,
                    Party::desk(),
                    Some(Party::session(&view)),
                    format!("resumed {}", view.label()),
                );
                self.note(with_stopped(e, Some(n)));
            }
            (None, _) => {}
        }
        Ok(view)
    }

    /// Takes the colours Desk draws its terminals in: programs asking (OSC
    /// 4, 10, 11, 12) are answered with them while no pane is there to, the
    /// CLIs started next read their light or dark from them, and when the
    /// background or its ground changed every session's CLI that asked to be
    /// told (mode 2031) is told, so it asks again. Only a session's: a
    /// terminal's shell would take the notice as typing. Kept for the hub's
    /// next start, the last said last.
    pub async fn set_terminal_colors(&self, colors: crate::vt::Colors) -> Result<(), DeskError> {
        colors.check().map_err(DeskError::Invalid)?;
        let ground = colors.ground;
        let kept = serde_json::json!(colors);
        let saving = self.0.palette_save.lock().await;
        if self.0.palette.set(colors) {
            // A session in a Desk terminal shares it with the terminal's shell.
            let ptys: Vec<(Arc<Pty>, bool)> = self
                .0
                .state
                .lock()
                .live
                .values()
                .map(|l| (Arc::clone(&l.pty), l.terminal.is_some()))
                .collect();
            let told = tokio::task::spawn_blocking(move || {
                for (pty, shell) in ptys {
                    pty.tell_ground(ground, shell);
                }
            });
            if let Err(e) = told.await {
                tracing::warn!(error = %e, "programs weren't told the terminal's ground");
            }
        }
        if let Err(e) = self.0.store.put_state(TERMINAL_COLORS, &kept).await {
            tracing::warn!(error = %e, "couldn't keep the terminals' colours");
        }
        drop(saving);
        Ok(())
    }

    /// Stops a running session (if it runs) and resumes its conversation,
    /// with `prompt` if given: one `restarted` event by `by`.
    pub async fn restart(
        &self,
        id: Uuid,
        prompt: Option<String>,
        by: By,
    ) -> Result<SessionView, DeskError> {
        let r = self.record(id)?;
        self.boss_holds(id, Some(&by))?;
        self.dialog_holds(id, Some(&by))?;
        self.mode_lets(id, Some(&by))?;
        // A session Desk's breaker holds goes on only by the person.
        self.breaker_refuses_prompt(id, Some(&by))?;
        // Decided here alone, while it still runs.
        if prompt.is_some() {
            self.own_read_first(Some(&by), r.engine, r.account).await;
            self.hear_model(id, None).await;
            self.held_model_refuses_start(id, Some(&by))?;
        }
        self.person_resumes(id, Some(&by)).await;
        let running = self.0.state.lock().live.contains_key(&id);
        if running {
            self.0.state.lock().acted.insert(id);
            self.stop(id, None)?;
            for _ in 0..250 {
                if !self.0.state.lock().live.contains_key(&id) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
        }
        // What outlived the hub's hold on it is ended too: a restart is
        // asked to start it again.
        if self.held_untaken(id).await {
            self.end_held(id).await?;
        }
        self.0.state.lock().acted.insert(id);
        let view = self
            .resume_checked(id, prompt.clone(), None, Some(&by), false, true)
            .await?;
        let text = match &prompt {
            Some(p) => format!("restarted {}{}", view.label(), given::with_prompt(p)),
            None => format!("restarted {}", view.label()),
        };
        let e = by.event(Kind::Restarted, Some(Party::session(&view)), text);
        self.note(with_stopped(e, view.restarted.map(|r| r.stopped)));
        Ok(view)
    }

    /// Resumes each id, returning those that came back; failures are logged
    /// and leave the session on offer.
    pub async fn restore(&self, ids: &[Uuid], by: Option<By>) -> Vec<SessionView> {
        self.restore_as(ids, by, false).await
    }

    /// [`Self::restore`] at Desk's launch: what ran together in a worktree
    /// before comes back together.
    pub(crate) async fn restore_at_launch(&self, ids: &[Uuid]) -> Vec<SessionView> {
        self.restore_as(ids, None, true).await
    }

    async fn restore_as(&self, ids: &[Uuid], by: Option<By>, restoring: bool) -> Vec<SessionView> {
        let mut back = Vec::new();
        for &id in ids {
            match self.resume_as(id, None, by.clone(), restoring).await {
                Ok(v) => back.push(v),
                Err(e) => tracing::warn!(%id, error = %e, "desk session could not be restored"),
            }
        }
        back
    }

    pub fn dismiss_restore(&self) {
        let ids: Vec<_> = self
            .0
            .state
            .lock()
            .records
            .values()
            .filter(|r| r.restore_offer)
            .map(|r| r.id)
            .collect();
        for id in ids {
            self.change(id, |r, _| r.restore_offer = false);
        }
    }

    /// Forgets a session: ends it and its turn, deletes its record, what
    /// Activity says of it, how far it was read and its turns and gists on
    /// the floor, and takes it out of the sidebar's layout. Its engine's
    /// transcript is the engine's, and stays.
    pub async fn forget(&self, id: Uuid) -> Result<(), DeskError> {
        let forgot = self
            .forget_as(id, None, crate::memory_store::Memory::Forget, |_, _| Ok(()))
            .await
            .map(drop);
        if forgot.is_ok() {
            self.memory_forgotten();
        }
        forgot
    }

    /// [`Self::forget`], once `may` agrees under the lock it is forgotten
    /// under, and with `hide` hidden in the same transaction that forgets
    /// it: removed. What it returns says whether the registry wrote it.
    async fn forget_as(
        &self,
        id: Uuid,
        hide: Option<lifecycle::Hidden>,
        memory: crate::memory_store::Memory,
        may: impl FnOnce(&State, &SessionRecord) -> Result<(), DeskError>,
    ) -> Result<oneshot::Receiver<bool>, DeskError> {
        self.load(id).await?;
        let gone;
        let devin;
        let live = {
            let mut guard = self.0.state.lock();
            let st = &mut *guard;
            let r = st.records.get(&id).ok_or(DeskError::NotFound)?;
            may(st, r)?;
            devin = r.engine == Engine::Devin;
            let view = Self::view_of(st, r);
            gone = view.clone();
            if let Some(h) = &hide {
                // Hidden before the lock goes: adoption never sees it unhidden.
                st.hidden.insert((h.engine, h.cli_session_id.clone()));
            }
            let ops = Self::turn_ops(st, &[Transition::Stopped { closed: false }], &view);
            self.log_turns(ops);
            st.records.remove(&id);
            st.forgotten.insert(id);
            st.seen_transcripts.remove(&id);
            st.last_models.remove(&id);
            st.held_waits.remove(&id);
            st.state_since.remove(&id);
            st.attention.remove(&id);
            st.working_noted.remove(&id);
            st.acted.remove(&id);
            st.cut_off.remove(&id);
            st.replies.remove(&id);
            st.restarted.remove(&id);
            st.exited.remove(&id);
            st.ended_before.remove(&id);
            st.resetting.remove(&id);
            st.deps.remove(&id);
            st.switch_by.remove(&id);
            let login = st.logins_at.remove(&id).is_some();
            if st.own_keys.remove(&id).is_some() || login {
                self.keep_own_keys();
            }
            st.switch_notes.remove(&id);
            st.older_moves.remove(&id);
            st.live.remove(&id)
        };
        if let Some(live) = &live {
            if live.terminal.is_some() {
                live.pty.forget_color_scheme_events();
            }
            live.end();
        }
        // A Devin session's files go once it has ended: now, when it wasn't
        // running; else as it exits ([`Self::on_exit`]).
        if live.is_none() {
            let lock = self.run_lock(id);
            let _ending = lock.lock().await;
            if devin {
                self.devin_ended(id).await;
            }
            self.claude_ended(id);
            self.run_forgotten(id);
        }
        drop(live);
        // Before its gist goes with it, what it handed on goes too.
        self.carried_forgotten(id);
        self.line_forgotten(&gone).await;
        self.board_forgotten(id).await;
        self.lineage_forgotten(id).await;
        let (done, written) = oneshot::channel();
        let _ = self.0.persist.send(Persist::Forget {
            ids: vec![id],
            hidden: hide.into_iter().collect(),
            memory,
            done: Some(done),
        });
        self.log_turns(vec![TurnOp::Forget {
            subjects: vec![SubjectKey::session(id)],
        }]);
        let _ = self.0.events.send(DeskEvent::Removed { id });
        self.drop_from_layout(id).await;
        Ok(written)
    }

    /// Whether `r` is a session the hub ran itself: one found in another
    /// terminal, running in one of the hub's own folders.
    fn hubs_own(hub: &HubInternal, r: &SessionRecord) -> bool {
        r.origin == Origin::External && hub.holds(Path::new(&r.cwd))
    }

    /// Whether session `id` is one the hub ran itself, never the person's.
    pub fn hub_internal(&self, id: Uuid) -> bool {
        let st = self.0.state.lock();
        st.records
            .get(&id)
            .is_some_and(|r| Self::hubs_own(&self.0.opts.hub_internal, r))
    }

    /// Forgets a session the hub ran itself: it was never the person's.
    async fn forget_hubs_own(&self, id: Uuid) {
        if let Err(e) = self.forget(id).await {
            tracing::warn!(%id, error = %e, "couldn't forget one of the hub's own sessions");
        }
    }

    /// Answers session `id`'s request `approval` as `by` (the person when
    /// none) says, and closes what its boss owed the person on it, if
    /// anything, as that answer goes.
    pub fn decide(
        &self,
        id: Uuid,
        approval: Uuid,
        decision: Decision,
        by: Option<By>,
    ) -> Result<SessionView, DeskError> {
        self.decide_judged(id, approval, decision, by, None)
    }

    /// [`Self::decide`], refused when `approval` asks something else by now
    /// than what was `judged`: Codex can ask it again with more to it.
    pub fn decide_judged(
        &self,
        id: Uuid,
        approval: Uuid,
        decision: Decision,
        by: Option<By>,
        judged: Option<&crate::model::Request>,
    ) -> Result<SessionView, DeskError> {
        let (closer, why) = answerer(by.as_ref());
        let view = self.decide_now(id, approval, decision, by, judged)?;
        let key = crate::open_item::approval_key(&id.to_string(), &approval.to_string());
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            let d = self.clone();
            rt.spawn(async move {
                if let Err(e) = d.0.store.item_close_of_key(&key, closer, &why).await {
                    tracing::warn!(error = %e, "closing the open item of an answered request failed");
                }
            });
        }
        Ok(view)
    }

    /// Who answered request `approval` here lately, as its open item
    /// closes: none for one answered elsewhere (its terminal), or long ago.
    pub fn answered_by(&self, approval: Uuid) -> Option<Answerer> {
        self.0.state.lock().answered.of(approval)
    }

    fn decide_now(
        &self,
        id: Uuid,
        approval: Uuid,
        decision: Decision,
        by: Option<By>,
        judged: Option<&crate::model::Request>,
    ) -> Result<SessionView, DeskError> {
        if let Some(boss) = by
            .as_ref()
            .filter(|b| b.party.kind == crew::PartyKind::Manager)
        {
            self.boss_decides(id, approval, decision, boss)?;
        }
        // Allowing what it asks drives it: in a mode that doesn't ask, only
        // the person's or an unbound boss's, which allows what any session
        // it oversees asks (and types into only one it runs).
        let unbound_allows = decision == Decision::Allow
            && by.as_ref().is_some_and(|b| {
                b.party.kind == crew::PartyKind::Manager && self.full_of(&b.party.id).unbound
            });
        if decision != Decision::Deny && decision != Decision::Cancel && !unbound_allows {
            self.mode_lets_anyone(id, by.as_ref())?;
        }
        let codex = self
            .0
            .state
            .lock()
            .live
            .get(&id)
            .is_some_and(|l| l.codex_asks.iter().any(|a| a.pending.id == approval));
        if codex {
            return self.decide_codex(id, approval, decision, by, judged);
        }
        let codex_question = self.0.state.lock().live.get(&id).is_some_and(|l| {
            l.codex_question
                .as_ref()
                .is_some_and(|(_, q)| q.id == approval)
        });
        if codex_question {
            return self.answer_codex_question(id, approval, decision, by);
        }
        let asked = self
            .0
            .state
            .lock()
            .live
            .get(&id)
            .and_then(|l| l.pending.clone());
        let (answer, seen, question, plan) = {
            let mut guard = self.0.state.lock();
            let st = &mut *guard;
            let seen = st.records.get(&id).map(|r| Self::view_of(st, r));
            let live = st
                .live
                .get_mut(&id)
                .ok_or_else(|| DeskError::Conflict("session is not running".into()))?;
            if live.pending.as_ref().map(|p| p.id) != Some(approval) {
                return Err(DeskError::Conflict(ALREADY_ANSWERED.into()));
            }
            still_asks(live.pending.as_ref(), judged)?;
            if matches!(decision, Decision::AllowForSession | Decision::Cancel) {
                return Err(DeskError::Invalid(
                    "only Codex's requests take that answer".into(),
                ));
            }
            // Its hook gave up waiting (a dialog's hold timed out): nothing
            // is answered here.
            let answer = live
                .answer
                .take()
                .filter(|a| !a.is_closed())
                .ok_or_else(|| DeskError::Conflict(ASKED_IN_TERMINAL.into()))?;
            // A dialog's question held at its start: its boss's deny is its
            // answer.
            let question = live.holder().is_some_and(|h| h.question);
            let boss_says = by
                .as_ref()
                .is_some_and(|b| b.party.kind == crew::PartyKind::Manager && b.reason.is_some());
            let plan = question && live.pending.as_ref().is_some_and(|p| p.tool == "Plan");
            match decision {
                // A plan its boss approved: its start goes on, and its
                // permission check is allowed in the person's place
                // (`plan_approved`); else its dialog asks them, as before.
                Decision::Allow if plan && boss_says => {
                    live.plan_approved = live
                        .pending
                        .as_ref()
                        .and_then(|p| claude::plan_of(p.request.as_ref().map(|r| &r.input)))
                        .map(|plan| (plan, std::time::Instant::now()));
                    if let Some(p) = live.pending.as_mut() {
                        p.answerable = false;
                    }
                }
                // Answered in its place: it is over, its dialog never opens.
                Decision::Deny if question && boss_says => {
                    live.open_question = None;
                    live.ask_ended();
                    st.decided.insert(approval);
                }
                // Anything else of a dialog's question: its dialog opens.
                _ if question => {
                    if let Some(p) = live.pending.as_mut() {
                        p.answerable = false;
                    }
                }
                Decision::Terminal => {
                    if let Some(p) = live.pending.as_mut() {
                        p.answerable = false;
                    }
                }
                Decision::Allow | Decision::Deny | Decision::AllowForSession | Decision::Cancel => {
                    // Answered: what waits behind it shows next.
                    live.ask_ended();
                    st.decided.insert(approval);
                }
            }
            st.answered.keep(approval, by.as_ref());
            (answer, seen, question, plan)
        };
        // A boss's deny says why, and what to do instead, to the session.
        let because = by
            .as_ref()
            .filter(|b| b.party.kind == crew::PartyKind::Manager)
            .and_then(|b| b.reason.as_deref().map(|r| (b.party.name.as_str(), r)))
            .map(|(name, r)| {
                let r = r.trim_end_matches(" (unbound: no limits)");
                format!("Denied by {name}, who oversees this session: {r}")
            });
        // Its boss's answer to a dialog's question, given in its place.
        let answered = by
            .as_ref()
            .filter(|b| question && b.party.kind == crew::PartyKind::Manager)
            .and_then(|b| b.reason.as_deref().map(|r| (b.party.name.as_str(), r)))
            .map(|(name, r)| match plan {
                true => format!(
                    "{name}, who oversees this session, reviewed the plan for the person and wants these changes first: {r} Revise the plan and present it again."
                ),
                false => {
                    format!("{name}, who oversees this session, answered this for the person: {r}")
                }
            });
        let _ = answer.send(match decision {
            Decision::Deny if answered.is_some() => {
                claude::answered_for(answered.as_deref().unwrap_or_default())
            }
            // Its dialog opens: the person answers it there.
            _ if question => claude::ask_in_terminal(),
            Decision::Allow => claude::allow(),
            Decision::Deny => match &because {
                Some(m) => claude::deny_saying(m),
                None => claude::deny(),
            },
            Decision::Terminal | Decision::AllowForSession | Decision::Cancel => {
                claude::ask_in_terminal()
            }
        });
        self.change_since(seen, id, |r, l| {
            if l.is_some_and(|l| l.pending.is_none()) {
                r.state = SessionState::Working;
            }
        });
        let view = self.view(id)?;
        if let Some(e) = by
            .zip(asked)
            .and_then(|(by, p)| decided_note(&view, &p, decision, by))
        {
            self.note(e);
        }
        Ok(view)
    }

    /// Answers one of Codex's requests: the person, a boss that runs the
    /// session, or an unbound boss, which decides on what runs (the
    /// command, where, what it asks of its sandbox, the diffs), never on
    /// Codex's account of it. No other agent's tool lets Codex out of its
    /// sandbox. Activity says it once Codex is told, or that the terminal
    /// answered first.
    fn decide_codex(
        &self,
        id: Uuid,
        approval: Uuid,
        decision: Decision,
        by: Option<By>,
        judged: Option<&crate::model::Request>,
    ) -> Result<SessionView, DeskError> {
        // The boss of a session it runs, checked in `decide`; an unbound
        // boss answers Codex too, wherever it asks. A boss served from a
        // grant never does: Codex's requests in its sessions are the
        // person's.
        let charged = |b: &By| {
            b.party.kind == crew::PartyKind::Manager
                && !crate::grant::is_served(&b.party.id)
                && (self.full_of(&b.party.id).unbound
                    || self
                        .charge_of(id)
                        .is_some_and(|c| c.live() && c.boss == b.party.id))
        };
        let by = by
            .filter(|b| b.party.kind == crew::PartyKind::You || charged(b))
            .ok_or_else(|| DeskError::Invalid("only the person answers Codex's requests".into()))?;
        let seen = {
            let mut guard = self.0.state.lock();
            let st = &mut *guard;
            let seen = st.records.get(&id).map(|r| Self::view_of(st, r));
            let live = st
                .live
                .get_mut(&id)
                .ok_or_else(|| DeskError::Conflict("session is not running".into()))?;
            let at = live
                .codex_asks
                .iter()
                .position(|a| a.pending.id == approval)
                .ok_or_else(|| DeskError::Conflict(ALREADY_ANSWERED.into()))?;
            if decision == Decision::Terminal {
                return Err(DeskError::Invalid(
                    "Desk answers this one: allow or deny it here, or in its terminal".into(),
                ));
            }
            let asked = &live.codex_asks[at];
            still_asks(Some(&asked.pending), judged)?;
            // A boss allows only what Desk saw whole: a request whose
            // command or changes it didn't see, or saw only in part, is the
            // person's to allow.
            let seen_whole = asked.pending.request.as_ref().is_some_and(|r| {
                // A whole folder for the rest of the session: the person's.
                !r.clipped() && r.input.get("grantRoot").is_none_or(Value::is_null)
            });
            if by.party.kind == crew::PartyKind::Manager
                && matches!(decision, Decision::Allow | Decision::AllowForSession)
                && !seen_whole
            {
                return Err(DeskError::Invalid(
                    "Desk didn't see all of what it runs, so it's the person's to allow".into(),
                ));
            }
            // A boss's no, where Codex offers only to cancel what it asks:
            // its turn stops there, and the boss tells it why on its line.
            let offered = &asked.pending.choices;
            let decision = match decision {
                Decision::Deny
                    if by.party.kind == crew::PartyKind::Manager
                        && !offered.contains(&Decision::Deny)
                        && offered.contains(&Decision::Cancel) =>
                {
                    Decision::Cancel
                }
                d => d,
            };
            if !asked.pending.choices.contains(&decision) {
                return Err(DeskError::Invalid(
                    "Codex doesn't offer that answer to this request".into(),
                ));
            }
            let request = asked.request.clone();
            let sent = live._codex.as_ref().is_some_and(|link| {
                link.replies
                    .send(codex::Reply {
                        request: request.clone(),
                        decision,
                        answers: None,
                    })
                    .is_ok()
            });
            if !sent {
                return Err(DeskError::Conflict(ASKED_IN_TERMINAL.into()));
            }
            let asked = live.codex_asks.remove(at);
            st.decided.insert(approval);
            st.answered.keep(approval, Some(&by));
            live.codex_sent.insert(
                request.to_string(),
                CodexSent {
                    pending: asked.pending,
                    decision,
                    by,
                },
            );
            seen
        };
        self.view_after(seen, id)
    }

    /// Answers Codex's question `approval`, held for its boss: the boss's
    /// deny says its answers (a JSON object, each question's id to its
    /// answer), sent to Codex in the person's place; anything else lets its
    /// terminal ask the person.
    fn answer_codex_question(
        &self,
        id: Uuid,
        approval: Uuid,
        decision: Decision,
        by: Option<By>,
    ) -> Result<SessionView, DeskError> {
        // Only a boss that may answer Codex at all says its answers: an
        // unbound one, or the one that runs the session.
        let charged = |b: &By| {
            b.party.kind == crew::PartyKind::Manager
                && (self.full_of(&b.party.id).unbound
                    || self
                        .charge_of(id)
                        .is_some_and(|c| c.live() && c.boss == b.party.id))
        };
        let said = by
            .as_ref()
            .filter(|b| decision == Decision::Deny && charged(b))
            .and_then(|b| b.reason.clone());
        let seen = {
            let mut guard = self.0.state.lock();
            let st = &mut *guard;
            let seen = st.records.get(&id).map(|r| Self::view_of(st, r));
            let live = st
                .live
                .get_mut(&id)
                .ok_or_else(|| DeskError::Conflict("session is not running".into()))?;
            let (request, q) = live
                .codex_question
                .as_mut()
                .filter(|(_, q)| q.id == approval)
                .ok_or_else(|| DeskError::Conflict(ALREADY_ANSWERED.into()))?;
            if !q.answerable {
                return Err(DeskError::Conflict(ASKED_IN_TERMINAL.into()));
            }
            let Some(said) = said else {
                q.answerable = false;
                if let Some(p) = live.pending.as_mut().filter(|p| p.id == approval) {
                    p.answerable = false;
                }
                st.answered.keep(approval, by.as_ref());
                drop(guard);
                return self.view_after(seen, id);
            };
            let questions = q
                .request
                .as_ref()
                .and_then(|r| r.input.get("questions"))
                .cloned()
                .unwrap_or_default();
            let answers = codex_answers(&questions, &said).map_err(DeskError::Invalid)?;
            let request = request.clone();
            let sent = live._codex.as_ref().is_some_and(|link| {
                link.replies
                    .send(codex::Reply {
                        request,
                        decision,
                        answers: Some(answers),
                    })
                    .is_ok()
            });
            if !sent {
                return Err(DeskError::Conflict(ASKED_IN_TERMINAL.into()));
            }
            live.codex_question = None;
            st.decided.insert(approval);
            st.answered.keep(approval, by.as_ref());
            seen
        };
        self.view_after(seen, id)
    }

    /// The session's view once a decision changed what it waits on.
    fn view_after(&self, seen: Option<SessionView>, id: Uuid) -> Result<SessionView, DeskError> {
        self.change_since(seen, id, |r, l| {
            // Handed back to the terminal, it still waits; else on to the
            // next it asks, or work.
            if let Some(l) = l.filter(|l| l.pending.as_ref().is_none_or(|p| p.answerable)) {
                codex_front(r, l);
            }
        });
        self.view(id)
    }

    /// Types a prompt into a running session's terminal and submits it, as a
    /// person at the keyboard would (bracketed paste, so newlines stay in
    /// the prompt).
    pub fn prompt(&self, id: Uuid, text: &str, by: Option<By>) -> Result<SessionView, DeskError> {
        self.prompt_typed(id, text, text, by)
    }

    /// [`Self::prompt`] for a boss or an agent: its words go in under a
    /// marker, kept with what its turn had read, so the agents Desk shares
    /// the session's work with are told they are its, never the person's,
    /// and what they carried in.
    pub async fn prompt_for(&self, id: Uuid, text: &str, by: By) -> Result<SessionView, DeskError> {
        self.mode_lets_anyone(id, Some(&by))?;
        let mark = Uuid::new_v4();
        self.0
            .store
            .put_typed_prompt(
                mark,
                id,
                &by.party,
                self.carried_by(&by).as_deref(),
                crew::now(),
            )
            .await
            .map_err(DeskError::Internal)?;
        let typed = crate::line::typed(mark, &by.party, by.hop, text);
        self.own_read_first_in(id, Some(&by)).await;
        self.hear_model(id, None).await;
        self.prompt_typed(id, &typed, text, Some(by))
    }

    /// Types `typed` into `id` for `by`, noted as asking `text`.
    fn prompt_typed(
        &self,
        id: Uuid,
        typed: &str,
        text: &str,
        by: Option<By>,
    ) -> Result<SessionView, DeskError> {
        self.mode_lets_anyone(id, by.as_ref())?;
        let view = self.type_prompt(id, typed, by.as_ref())?;
        if let Some(by) = by {
            self.note(by.event(
                Kind::Nudged,
                Some(Party::session(&view)),
                format!("asked {} “{}”", view.label(), crew::one_line(text, 120)),
            ));
        }
        Ok(view)
    }

    /// [`Self::prompt`] without the Activity note, for a line delivery that
    /// has its own. The text goes in without its control characters: one
    /// carrying ESC could end the paste and type keys into the terminal.
    pub(super) fn type_prompt(
        &self,
        id: Uuid,
        text: &str,
        by: Option<&By>,
    ) -> Result<SessionView, DeskError> {
        self.held_model_refuses(id, by)?;
        self.type_asked(id, text, by)
    }

    /// [`Self::type_prompt`] for what the person themself asked for, though
    /// the words are Desk's: whether a login held for its model keeps it out
    /// is its caller's to check.
    pub(super) fn type_asked(
        &self,
        id: Uuid,
        text: &str,
        by: Option<&By>,
    ) -> Result<SessionView, DeskError> {
        let given = Given::new(text, Giver::of(by));
        let view = self.type_through(id, text, by)?;
        // A marked one is kept with its mark.
        if crate::line::opening_mark(text).is_none() {
            self.gave(id, given);
        }
        Ok(view)
    }

    /// Keeps that `given` went into `id`, in the order of its other writes.
    pub(super) fn gave(&self, id: Uuid, given: Given) {
        let _ = self.0.persist.send(Persist::Given(id, Box::new(given)));
    }

    /// [`Self::type_prompt`], who gave it kept by its caller.
    pub(super) fn type_in(
        &self,
        id: Uuid,
        text: &str,
        by: Option<&By>,
    ) -> Result<SessionView, DeskError> {
        self.held_model_refuses(id, by)?;
        self.type_through(id, text, by)
    }

    fn type_through(
        &self,
        id: Uuid,
        text: &str,
        by: Option<&By>,
    ) -> Result<SessionView, DeskError> {
        let text = crate::line::typable(text);
        if text.trim().is_empty() {
            return Err(DeskError::Invalid("the prompt is empty".into()));
        }
        self.breaker_refuses_prompt(id, by)?;
        let pty = self.attach_outside_dialog(id)?;
        self.breaker_typed(id, &text, by);
        let mut input = b"\x1b[200~".to_vec();
        input.extend_from_slice(text.as_bytes());
        input.extend_from_slice(b"\x1b[201~\r");
        pty.write(&input)?;
        self.view(id)
    }

    /// Its terminal, only while no dialog shows there: a prompt it asks in
    /// its terminal, one held in Desk (for its boss or the person) or
    /// Codex's, or its CLI's own before it starts, even one Desk has yet to
    /// see ([`crate::dialog`]). The Enter after a prompt would answer the
    /// dialog's highlighted choice instead, so nothing is typed into one.
    fn attach_outside_dialog(&self, id: Uuid) -> Result<Arc<Pty>, DeskError> {
        self.keys_reach(id)?;
        let st = self.0.state.lock();
        let live = st
            .live
            .get(&id)
            .ok_or_else(|| DeskError::Conflict("session is not running".into()))?;
        let blocked = st.records.get(&id).map(|r| r.state) == Some(SessionState::Blocked);
        if blocked || live.pending.is_some() {
            return Err(DeskError::Conflict(WAITING_ON_DIALOG.into()));
        }
        Ok(Arc::clone(&live.pty))
    }

    /// Ends the turn a running session is working on, as Esc in its terminal
    /// does, for Claude Code and Codex alike. Its process (and a tracked
    /// one's shell) goes on. Not working, it does nothing.
    pub fn interrupt(&self, id: Uuid, by: Option<By>) -> Result<SessionView, DeskError> {
        self.interrupt_when(id, by, None)
    }

    /// [`Self::interrupt`], only while `id` is in the turn `mark` (when
    /// given), checked as the keys are sent: never a turn begun since.
    pub(super) fn interrupt_when(
        &self,
        id: Uuid,
        by: Option<By>,
        mark: Option<crate::line::TurnMark>,
    ) -> Result<SessionView, DeskError> {
        self.boss_holds(id, by.as_ref())?;
        // Esc on a dialog is the person's, or the boss's whose Act fully
        // answers the session while the person isn't in control of it: no
        // other boss, and no agent, Desk or breaker, clears one.
        let by_boss = by
            .as_ref()
            .is_some_and(|b| b.party.kind == crew::PartyKind::Manager);
        let boss_clears = match by.as_ref().map(|b| b.party.kind) {
            None | Some(crew::PartyKind::You) => true,
            Some(crew::PartyKind::Manager) => by
                .as_ref()
                .is_some_and(|b| self.holds_requests_for(id, &b.party.id)),
            Some(_) => false,
        };
        let pty = {
            let st = self.0.state.lock();
            let live = st
                .live
                .get(&id)
                .ok_or_else(|| DeskError::Conflict("session is not running".into()))?;
            if mark.is_some_and(|m| Self::mark_in(&st, id) != Some(m)) {
                return Err(DeskError::Conflict("that turn is over".into()));
            }
            dialogs::keys_refused(live)?;
            let record = st.records.get(&id);
            let keys = record.and_then(|r| engine::interrupt_keys(r.engine));
            let working = record.map(|r| r.state) == Some(SessionState::Working);
            // Blocked on what only its terminal's dialog answers: Esc there
            // turns it down, and the turn ends.
            // A boss clears only Claude Code's (the one it asks again).
            let dialog = record.map(|r| r.state) == Some(SessionState::Blocked)
                && live.pending.as_ref().is_some_and(|p| !p.answerable);
            let in_dialog = dialog
                && boss_clears
                && (!by_boss || record.is_some_and(|r| r.engine == Engine::Claude));
            // Said, not done in silence: whoever pressed it is told.
            if dialog && !in_dialog && !working {
                return Err(DeskError::Conflict(
                    "its terminal's dialog is the person's to clear, or its own boss's".into(),
                ));
            }
            keys.filter(|_| working || in_dialog)
                .map(|keys| (Arc::clone(&live.pty), keys))
        };
        let Some((pty, keys)) = pty else {
            return self.view(id);
        };
        pty.write(keys)?;
        // Its turn ends, interrupted: a restart's note it carried was read.
        // Gone before the change below says so.
        {
            let mut st = self.0.state.lock();
            if st.records.get(&id).map(|r| r.state) == Some(SessionState::Working) {
                st.restarted.remove(&id);
            }
        }
        // Said before the change below: whoever watches never sees its
        // turn over without why.
        if let Some(by) = by {
            let view = self.view(id)?;
            self.note(by.event(
                Kind::Interrupted,
                Some(Party::session(&view)),
                format!("interrupted {}", view.label()),
            ));
        }
        // Claude Code runs no hook for an interrupted turn, nor for a
        // dialog Esc turned down: that wait is over, and what queues
        // behind it shows next (its own notice, for one its terminal asks).
        self.change(id, |r, l| {
            let Some(l) = l else { return };
            if r.state == SessionState::Working {
                r.state = SessionState::Done;
                l.current_tool = None;
                l.interrupted = true;
            } else if r.state == SessionState::Blocked
                && l.pending.as_ref().is_some_and(|p| !p.answerable)
            {
                l.ask_ended();
                r.state = match l.pending {
                    Some(_) => SessionState::Blocked,
                    None => SessionState::Done,
                };
            }
        });
        // The turn is over: what waited for its next tool call goes in at
        // the idle.
        self.steers_released(id);
        self.view(id)
    }

    /// Its Act fully boss clears the prompt `pending` only `id`'s terminal's
    /// dialog shows (Esc), so the session asks again where the boss answers:
    /// only while that is still what it waits on, unanswerable, and the
    /// person isn't in control of it; never a running turn.
    pub fn clear_dialog(&self, id: Uuid, pending: Uuid, by: By) -> Result<SessionView, DeskError> {
        // Its own boss alone: another boss, whatever its level, presses
        // nothing in a session it doesn't answer.
        if by.party.kind != crew::PartyKind::Manager || !self.holds_requests_for(id, &by.party.id) {
            return Err(DeskError::Conflict(
                "the person is in control of it, or its boss doesn't answer it".into(),
            ));
        }
        let pty = {
            let st = self.0.state.lock();
            let live = st
                .live
                .get(&id)
                .ok_or_else(|| DeskError::Conflict("session is not running".into()))?;
            dialogs::keys_refused(live)?;
            let record = st.records.get(&id);
            // Claude Code's own prompts alone: Codex's, a question, an MCP
            // server's dialog are the person's, as before.
            let still = record.is_some_and(|r| r.engine == Engine::Claude)
                && record.map(|r| r.state) == Some(SessionState::Blocked)
                && live
                    .pending
                    .as_ref()
                    .is_some_and(|p| p.id == pending && !p.answerable);
            if !still {
                return Err(DeskError::Conflict(ALREADY_ANSWERED.into()));
            }
            let keys = record
                .and_then(|r| engine::interrupt_keys(r.engine))
                .ok_or_else(|| DeskError::Invalid("its engine takes no Esc from Desk".into()))?;
            (Arc::clone(&live.pty), keys)
        };
        pty.0.write(pty.1)?;
        self.change(id, |r, l| {
            if let Some(l) = l.filter(|l| l.pending.as_ref().is_some_and(|p| p.id == pending)) {
                l.ask_ended();
                r.state = match l.pending {
                    Some(_) => SessionState::Blocked,
                    None => SessionState::Done,
                };
            }
        });
        let view = self.view(id)?;
        self.note(by.event(
            Kind::Interrupted,
            Some(Party::session(&view)),
            format!(
                "cleared {}'s prompt from its terminal, so it asks again in Desk",
                view.label()
            ),
        ));
        Ok(view)
    }

    /// Allows the tool call auto mode refused, that its turn stopped on, for
    /// the rest of the session, and tells it to carry on. Desk's PreToolUse
    /// hook answers the same call `allow` from then on, which runs it
    /// without the classifier. The person's alone to do. Refused, and still
    /// theirs to allow later, while its login is held for its model.
    pub async fn allow_asked(&self, id: Uuid, by: Option<By>) -> Result<SessionView, DeskError> {
        // Desk's words, on their click.
        self.own_read_first_in(id, None).await;
        self.hear_model(id, None).await;
        let r = self.record(id)?;
        let offered = r.state == SessionState::Asking
            && (r.asked.as_ref())
                .and_then(|a| a.denied.as_ref())
                .is_some_and(|d| d.allowable);
        if offered {
            // Before it is taken, so nothing they may allow is lost.
            self.held_model_refuses_allow(id)?;
        }
        let mut denied = None;
        let mut refusal = None;
        self.change(id, |r, l| {
            let Some(l) = l.filter(|_| r.state == SessionState::Asking) else {
                refusal = Some("it isn't asking anything");
                return;
            };
            // Taken: allowed once, it isn't offered again.
            match r
                .asked
                .as_mut()
                .and_then(|a| a.denied.take_if(|d| d.allowable))
            {
                Some(d) => {
                    l.allowed.insert(d.call.clone());
                    denied = Some(d);
                }
                None => refusal = Some("there is no refused tool Desk can allow"),
            }
        });
        let Some(denied) = denied else {
            return Err(DeskError::Conflict(
                refusal.unwrap_or("session is not running").into(),
            ));
        };
        let what = match denied.call.input.as_deref() {
            Some(input) => format!("{} `{input}`", denied.name()),
            None => denied.name().to_string(),
        };
        // The person's click, in Desk's words.
        self.type_asked(id, &given::allowed(&what), None)?;
        let view = self.view(id)?;
        if let Some(by) = by {
            self.note(by.event(
                Kind::Approved,
                Some(Party::session(&view)),
                format!(
                    "allowed {} to use {} for the session",
                    view.label(),
                    crew::clip(&denied.tool, 120)
                ),
            ));
        }
        Ok(view)
    }

    /// Leaves what a session asked unanswered: it is done.
    pub fn dismiss_asked(&self, id: Uuid, by: Option<By>) -> Result<SessionView, DeskError> {
        if self.record(id)?.state != SessionState::Asking {
            return Err(DeskError::Conflict("it isn't asking anything".into()));
        }
        self.change(id, |r, _| {
            r.state = SessionState::Done;
            r.asked = None;
        });
        self.tell_kept_cut_off(id);
        let view = self.view(id)?;
        if let Some(by) = by {
            self.note(by.event(
                Kind::Dismissed,
                Some(Party::session(&view)),
                format!("dismissed what {} asked", view.label()),
            ));
        }
        Ok(view)
    }

    /// Waits until the session reaches one of `states` (or stops running),
    /// up to `timeout`; returns where it is either way.
    pub async fn wait_for(
        &self,
        id: Uuid,
        states: &[SessionState],
        timeout: Duration,
    ) -> Result<SessionView, DeskError> {
        let mut rx = self.0.events.subscribe();
        // A turn that ended asking is a finished one, to whoever waits for it.
        let settled = |v: &SessionView| {
            states.contains(&v.state)
                || (v.state == SessionState::Asking && states.contains(&SessionState::Done))
                || !v.live
        };
        let now = self.view(id)?;
        if settled(&now) {
            return Ok(now);
        }
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            match tokio::time::timeout_at(deadline, rx.recv()).await {
                Err(_) => return self.view(id),
                Ok(Ok(DeskEvent::Session { session })) if session.id == id && settled(&session) => {
                    return Ok(*session)
                }
                Ok(Ok(DeskEvent::Removed { id: gone })) if gone == id => {
                    return Err(DeskError::NotFound)
                }
                Ok(Err(broadcast::error::RecvError::Lagged(_))) => {
                    let v = self.view(id)?;
                    if settled(&v) {
                        return Ok(v);
                    }
                }
                Ok(Err(broadcast::error::RecvError::Closed)) => return self.view(id),
                Ok(Ok(_)) => {}
            }
        }
    }

    /// The end of what the terminal shows, as plain text: its whole lines in
    /// the last `max_chars`.
    pub fn terminal_text(&self, id: Uuid, max_chars: usize) -> Result<String, DeskError> {
        let text = crate::pty::plain_text(self.attach(id)?.text().as_bytes());
        Ok(crew::tail_lines(&text, max_chars).to_string())
    }

    pub fn rooms(&self) -> Vec<Room> {
        let mut rooms: Vec<_> = self.0.state.lock().rooms.values().cloned().collect();
        rooms.sort_by(|a, b| a.name.cmp(&b.name));
        rooms
    }

    /// The room `id`, while this desk has it.
    pub fn room(&self, id: Uuid) -> Option<Room> {
        self.0.state.lock().rooms.get(&id).cloned()
    }

    fn room_of(&self, id: Uuid) -> Result<Room, DeskError> {
        self.0
            .state
            .lock()
            .rooms
            .get(&id)
            .cloned()
            .ok_or(DeskError::NotFound)
    }

    async fn save_room(&self, room: Room) -> Result<Room, DeskError> {
        if room.name.trim().is_empty() || room.slug.is_empty() {
            return Err(DeskError::Invalid("a room needs a name".into()));
        }
        if let Some(d) = room.default_member.as_deref() {
            if !room.members.iter().any(|m| m.key() == d) {
                return Err(DeskError::Invalid(format!(
                    "{d} is not a member of the room"
                )));
            }
        }
        if self.0.store.slug_taken(&room.slug, Some(room.id)).await? {
            return Err(DeskError::Conflict(format!(
                "there is already a room called {}",
                room.name
            )));
        }
        self.0.store.put_room(&room).await?;
        self.0.state.lock().rooms.insert(room.id, room.clone());
        let _ = self.0.events.send(DeskEvent::Room {
            room: Box::new(room.clone()),
        });
        Ok(room)
    }

    pub async fn create_room(&self, new: NewRoom) -> Result<Room, DeskError> {
        let now = Utc::now();
        let members = dedup(new.members);
        let id = Uuid::new_v4();
        let room = Room {
            id,
            channel: channel_for(id),
            slug: slug_for(&new.name),
            name: new.name.trim().to_string(),
            default_member: new
                .default_member
                .or_else(|| (members.len() == 1).then(|| members[0].key())),
            members,
            group: new.group,
            shared_with: Vec::new(),
            created_at: now,
            updated_at: now,
        };
        let room = self.room_bounded(room, &[], &new.share_with)?;
        self.save_room(room).await
    }

    /// Whether this hub's agent `agent` may be given a turn in room `id`:
    /// one its group's boundary lets in now. A boss moved to another group
    /// no longer hears its old group's rooms, whatever a Desk app sends. A
    /// room this desk doesn't keep (another hub's Desk's) is that desk's to
    /// bound; one that can't be read is refused.
    pub async fn agent_reaches_room(&self, id: Uuid, agent: &str) -> bool {
        let room = match self.0.store.room(id).await {
            Ok(Some(room)) => room,
            Ok(None) => return true,
            Err(e) => {
                tracing::warn!(%id, error = %e, "a room couldn't be read, so its turn wasn't run");
                return false;
            }
        };
        let m = Member {
            hub: crate::rooms::LOCAL_HUB.into(),
            agent: agent.to_string(),
        };
        let (layout, bossed, bosses) = (self.layout(), self.bossed(), self.boss_members());
        crate::scope::allowed_member(room.group.as_deref(), &m, &layout, &bossed, &bosses)
    }

    /// The room an older Desk names by its id or its slug, when this desk
    /// keeps it.
    pub async fn room_named(&self, name: &str) -> Option<Uuid> {
        let name = name.trim().trim_start_matches('#');
        if let Ok(id) = Uuid::parse_str(name) {
            return Some(id);
        }
        let rooms = self.0.store.rooms().await.ok()?;
        rooms
            .iter()
            .find(|r| r.slug == name || r.slug == slug_for(name))
            .map(|r| r.id)
    }

    pub async fn update_room(&self, id: Uuid, patch: RoomPatch) -> Result<Room, DeskError> {
        let mut room = self.room_of(id)?;
        let before = room.members.clone();
        if let Some(name) = patch.name {
            room.slug = slug_for(&name);
            room.name = name.trim().to_string();
        }
        if let Some(members) = patch.members {
            room.members = dedup(members);
            if room
                .default_member
                .as_deref()
                .is_some_and(|d| !room.members.iter().any(|m| m.key() == d))
            {
                room.default_member = None;
            }
        }
        if let Some(d) = patch.default_member {
            room.default_member = d;
        }
        if let Some(g) = patch.group {
            // A room is its conversation: it never crosses to another
            // boss's scope (boss-gaps W8).
            let bossed = self.bossed();
            if crate::scope::scope_of(room.group.as_deref(), &bossed)
                != crate::scope::scope_of(g.as_deref(), &bossed)
            {
                return Err(DeskError::Conflict(
                    "A room keeps its conversation, so it can't move to a group another boss \
                     oversees. Start a new room there instead."
                        .into(),
                ));
            }
            room.group = g;
        }
        room.updated_at = Utc::now();
        let room = self.room_bounded(room, &before, &patch.share_with)?;
        self.save_room(room).await
    }

    /// `room` as it may be saved, its members having been `before`: its
    /// group is one of the sidebar's, everyone in it may join a room of
    /// that group (a bossed group's room takes only its own agents, and a
    /// bossed group's agents join only its rooms), and, for a room of a
    /// group with a boss, the person agreed to every hub its conversation
    /// goes to that it didn't go to before, by `share_with` now or once
    /// before (refused with a conflict naming the hubs to ask about). Any
    /// other room mixes hubs as before: asking about them everywhere waits
    /// for Desk to ask (BD9).
    fn room_bounded(
        &self,
        mut room: Room,
        before: &[Member],
        share_with: &[String],
    ) -> Result<Room, DeskError> {
        if let Some(g) = room.group.as_deref() {
            if !self.is_group(g) {
                return Err(DeskError::Invalid(format!(
                    "there's no group {g} in the sidebar"
                )));
            }
        }
        let layout = self.layout();
        let bossed = self.bossed();
        let bosses = self.boss_members();
        if let Some(m) = room.members.iter().find(|m| {
            !crate::scope::allowed_member(room.group.as_deref(), m, &layout, &bossed, &bosses)
        }) {
            return Err(DeskError::Invalid(format!(
                "{} is in another client's group, so it can't be in this room",
                m.key()
            )));
        }
        let mut shared = room.shared_with.clone();
        shared.extend(share_with.iter().cloned());
        let bossed_room = room.group.as_ref().is_some_and(|g| bossed.contains(g));
        let asks = match bossed_room {
            true => crate::scope::unshared_hubs(before, &room.members, &shared),
            false => Vec::new(),
        };
        if !asks.is_empty() {
            return Err(DeskError::Conflict(room_shares(&asks)));
        }
        shared.extend(room.members.iter().map(|m| m.hub.clone()));
        shared.sort();
        shared.dedup();
        room.shared_with = shared;
        Ok(room)
    }

    /// The hubs a room of `group` (`None`: the room's own, or none) with
    /// `members` would go to that the person hasn't agreed to: what the
    /// `409` asks about. Only a room of a group with a boss asks.
    pub fn room_asks(
        &self,
        id: Option<Uuid>,
        group: Option<Option<&str>>,
        members: &[Member],
        share_with: &[String],
    ) -> Vec<String> {
        let room = id.and_then(|id| self.room(id));
        let group = match group {
            Some(g) => g.map(str::to_string),
            None => room.as_ref().and_then(|r| r.group.clone()),
        };
        if !group.is_some_and(|g| self.bossed().contains(&g)) {
            return Vec::new();
        }
        let (before, mut shared) = room.map(|r| (r.members, r.shared_with)).unwrap_or_default();
        shared.extend(share_with.iter().cloned());
        crate::scope::unshared_hubs(&before, members, &shared)
    }

    pub async fn delete_room(&self, id: Uuid) -> Result<(), DeskError> {
        if !self.0.store.delete_room(id).await? {
            return Err(DeskError::NotFound);
        }
        self.0.state.lock().rooms.remove(&id);
        self.forget_room_reads(id).await?;
        let _ = self.0.events.send(DeskEvent::RoomRemoved { id });
        Ok(())
    }

    /// A page of a room's main timeline or of one of its threads. A bound
    /// that isn't a message of the room is not found; a message to page
    /// around that is in another place is refused, so Desk asks there.
    pub async fn room_messages(&self, id: Uuid, page: Page) -> Result<Vec<RoomMessage>, DeskError> {
        self.room_of(id)?;
        if let Span::Around(target) = page.span {
            let (_, _, thread) = self
                .0
                .store
                .cursor(id, target)
                .await?
                .ok_or(DeskError::NotFound)?;
            if thread != page.thread {
                return Err(DeskError::Invalid(match thread {
                    Some(_) => "that message is in a thread".into(),
                    None => "that message is in the room's timeline".into(),
                }));
            }
        }
        self.0
            .store
            .messages(id, &page)
            .await?
            .ok_or(DeskError::NotFound)
    }

    /// One message of a room.
    pub async fn room_message(&self, room: Uuid, id: Uuid) -> Result<RoomMessage, DeskError> {
        self.room_of(room)?;
        self.0
            .store
            .message(id)
            .await?
            .filter(|m| m.room_id == room)
            .ok_or(DeskError::NotFound)
    }

    /// Adds a message to a room. Agent messages are held to the loop guard:
    /// at most [`MAX_HOPS`] hand-offs and [`TURN_BUDGET`] agent messages
    /// before you speak again. A delivery (a reminder, a job's answer) is
    /// no hand-off and starts none, so it is held to neither, and may come
    /// from an agent that has left the room since it was set up. A message
    /// with a source is kept once: posting it again answers with the one
    /// kept, and a thread it names that has gone takes it to the timeline.
    pub async fn post(&self, id: Uuid, new: NewMessage) -> Result<Posted, DeskError> {
        let room = self.room_of(id)?;
        if let Some(kept) = match new.source.as_deref() {
            Some(source) => self.0.store.by_source(source).await?,
            None => None,
        } {
            return Ok(Posted {
                message: kept,
                created: false,
            });
        }
        if new.content.trim().is_empty() && new.attachments.is_empty() {
            return Err(DeskError::Invalid("the message is empty".into()));
        }
        if new.attachments.len() > crate::attachments::MAX_PER_MESSAGE {
            return Err(DeskError::Invalid(format!(
                "a message carries at most {} files",
                crate::attachments::MAX_PER_MESSAGE
            )));
        }
        if let Some(why) = new.attachments.iter().find_map(|a| a.invalid()) {
            return Err(DeskError::Invalid(why));
        }
        let is_agent = new.author != YOU && new.author != DESK;
        let delivered = new.delivery.is_some();
        if new.also_in_room && (new.author != YOU || new.thread_id.is_none()) {
            return Err(DeskError::Invalid(
                "only your reply in a thread is also posted to the room".into(),
            ));
        }
        if let Some(why) = steps_refused(&new.steps, is_agent && !delivered) {
            return Err(DeskError::Invalid(why));
        }
        if let Some(answered) = new.in_reply_to {
            match self.0.store.message(answered).await? {
                Some(m) if m.room_id == id => {}
                Some(_) => {
                    return Err(DeskError::Invalid(
                        "it answers a message in another room".into(),
                    ))
                }
                None => {
                    return Err(DeskError::Invalid(
                        "it answers a message that isn't there".into(),
                    ))
                }
            }
        }
        if delivered && (!is_agent || Member::parse(&new.author).is_none()) {
            return Err(DeskError::Invalid(format!(
                "a delivery comes from an agent, as hub/agent, not {}",
                new.author
            )));
        }
        // Whoever posts, a bossed group's agent stays within its rooms and
        // a bossed group's room takes only its agents, a delivery too.
        if let Some(m) = is_agent.then(|| Member::parse(&new.author)).flatten() {
            let (layout, bossed, bosses) = (self.layout(), self.bossed(), self.boss_members());
            if !crate::scope::allowed_member(room.group.as_deref(), &m, &layout, &bossed, &bosses) {
                return Err(DeskError::Invalid(format!(
                    "{} is in another client's group, so it can't post in this room",
                    new.author
                )));
            }
        }
        if is_agent && !delivered && !room.members.iter().any(|m| m.key() == new.author) {
            return Err(DeskError::Invalid(format!(
                "{} is not a member of the room",
                new.author
            )));
        }
        let parent = match new.thread_id {
            Some(t) => self.0.store.message(t).await?,
            None => None,
        };
        let thread_id = place_in_timeline(id, new.thread_id, parent.as_ref());
        let thread_gone = new.thread_id.is_some() && thread_id.is_none();
        if thread_gone && new.source.is_none() {
            return Err(DeskError::Invalid(
                "threads hang off a message in this room's timeline".into(),
            ));
        }
        if is_agent && !delivered {
            if new.hop > MAX_HOPS {
                return Err(DeskError::Conflict(format!(
                    "loop guard: agents have handed this on {MAX_HOPS} times already"
                )));
            }
            if self.0.store.agent_run(id, thread_id).await? >= TURN_BUDGET {
                return Err(DeskError::Conflict(format!(
                    "loop guard: {TURN_BUDGET} agent messages since you last spoke"
                )));
            }
        }
        let posted = self
            .0
            .store
            .add_message(&RoomMessage {
                id: Uuid::new_v4(),
                room_id: id,
                thread_id,
                author: new.author,
                content: match thread_gone {
                    true => format!("{THREAD_GONE} {}", new.content)
                        .trim_end()
                        .to_string(),
                    false => new.content,
                },
                hop: if is_agent && !delivered {
                    new.hop.max(0)
                } else {
                    0
                },
                created_at: Utc::now(),
                attachments: new.attachments,
                source: new.source,
                request_id: new.request_id.filter(|_| new.delivery.is_some()),
                batch: new.batch.filter(|_| new.delivery.is_some()),
                delivery: new.delivery,
                in_reply_to: new.in_reply_to,
                steps: new.steps,
                copy_of: None,
                replies: None,
                reading: None,
            })
            .await?;
        if posted.created {
            let _ = self.0.events.send(DeskEvent::RoomMessage {
                message: Box::new(posted.message.clone()),
            });
            if let Some(event) = crate::rooms::post_activity(&posted.message) {
                self.note(event);
            }
            // The reply is kept: a copy that fails is said, not returned, so
            // a retry doesn't post the reply twice; Post to room copies it.
            if new.also_in_room && posted.message.thread_id.is_some() {
                if let Err(e) = self.copy_to_room(id, posted.message.id).await {
                    tracing::warn!(
                        room = %id,
                        message = %posted.message.id,
                        error = %e,
                        "couldn't also post a thread reply to its room"
                    );
                }
            }
        }
        Ok(posted)
    }

    pub async fn search(&self, filters: &SearchFilters) -> Result<Vec<SearchHit>, DeskError> {
        if filters.is_empty() {
            return Ok(vec![]);
        }
        Ok(self.0.store.search(filters).await?)
    }

    async fn launch(
        &self,
        r: &SessionRecord,
        resume: bool,
        prompt: Option<&str>,
    ) -> Result<(), DeskError> {
        let token = Uuid::new_v4().simple().to_string();
        let cwd = Path::new(&r.cwd);
        if !cwd.is_dir() {
            return Err(DeskError::Conflict(format!("{} no longer exists", r.cwd)));
        }
        // Checked again on every start and resume, whatever the record was
        // read from: only a model's name reaches its CLI's command line. One
        // kept that isn't (a row edited, a rule since narrowed) never strands
        // the session: it runs on its engine's default, said so, and its
        // record says it.
        let model = match session_model(r.engine, r.model.as_deref()) {
            Ok(m) => m,
            Err(e) => {
                tracing::warn!(session = %r.id, error = %e, "a session's kept model isn't one Desk passes on: it runs on its engine's default");
                self.change(r.id, |r, _| r.model = None);
                None
            }
        };
        let model = model.as_deref();
        let mut env = self.with_added(&self.0.state.lock().session_env.clone());
        // Read only now; it reaches the CLI on a descriptor, never in an
        // environment ([`crate::token_pipe`]).
        let account_token = match r.account {
            Some(_) => self.account_token(r.engine, r.account).await?,
            // No sign-in of the CLI's own here: on an account, kept as the
            // session's so its plan readings and switches are that account's.
            None => match self
                .instead_of_own(r.engine, {
                    let last = self.0.state.lock().last_models.get(&r.id).copied();
                    RunsOn::new(model, last.unwrap_or_default())
                })
                .await?
            {
                Some((account, token)) => {
                    self.change(r.id, |r, _| r.account = Some(account));
                    Some(token)
                }
                None => None,
            },
        };
        if account_token.is_some() {
            for k in crate::engine_accounts::OUTRANKS_CLAUDE_TOKEN {
                env.remove(k);
            }
        }
        self.settle_first_run(r, cwd, &env).await;
        let untrusted = r.engine == Engine::Claude && dialogs::untrusted(cwd, &env).await;
        // The colours Desk draws its terminals in, as it last said them: the
        // CLI reads its light or dark from them ([`crate::vt::Colors`]).
        let colors = self.0.palette.get();
        if let Some(c) = &colors {
            env.insert("COLORFGBG".into(), c.colorfgbg().into());
        }
        let mut fixed_ground = None;
        // The mode Desk keeps for it, as an overseer set it; one that
        // doesn't ask is shown on its card while it runs in it.
        let carried = self.0.state.lock().modes_carried.remove(&r.id);
        let start_in = self.mode_to_start(r.id).await;
        let mode = start_in.mode().or(carried);
        {
            let mut st = self.0.state.lock();
            match mode.filter(|m| !m.asks()) {
                Some(m) => st.modes_started.insert(r.id, m),
                None => st.modes_started.remove(&r.id),
            };
        }
        // A boss served from a grant runs it: Desk's check of each call fails
        // closed. Kept with its process, so a hub that takes it back knows.
        let fail_closed = r.engine == Engine::Claude && self.served_runs(r.id);
        let (spec, codex) = match r.engine {
            Engine::Claude => {
                let follows = {
                    let (env, cwd) = (env.clone(), cwd.to_path_buf());
                    tokio::task::spawn_blocking(move || {
                        first_run::claude_follows_terminal(&env, &cwd)
                    })
                    .await
                    .unwrap_or(false)
                };
                let theme = follows.then_some("auto");
                let session_id = r.cli_session_id.as_deref().unwrap_or_default();
                let hook_url = format!("{}/hook/{}/{token}", self.0.hook_base, r.id);
                let program = self.program_of(Engine::Claude)?;
                let files = claude::SessionFiles::of(&self.0.opts.run_dir, r.id);
                files
                    .write(
                        &self.0.opts.run_dir,
                        &claude::SessionSettings {
                            hook_url: &hook_url,
                            approval_timeout_secs: self.0.opts.approval_timeout.as_secs(),
                            theme,
                            fail_closed,
                        },
                    )
                    .map_err(DeskError::Internal)?;
                let usage_url =
                    (!claude::plugin_reads_file(env.get(PLUGIN_DIRS).map(String::as_str)))
                        .then_some(hook_url.as_str());
                let spec = claude::spawn(&claude::ClaudeSpawn {
                    program,
                    cwd,
                    name: &r.name,
                    launch: if resume {
                        claude::Launch::Resume { session_id }
                    } else {
                        claude::Launch::New { session_id }
                    },
                    prompt,
                    files: &files,
                    usage_url,
                    env: &env,
                    mode,
                    model,
                    fail_closed,
                });
                (spec, None)
            }
            Engine::Codex => {
                let socket = self.0.opts.run_dir.join(format!("{}.sock", r.id.simple()));
                let line = format!("{}/mcp/{}", self.0.hook_base, r.id);
                let line = codex::LineMcp {
                    url: &line,
                    token: &token,
                };
                let shimmed = self.gh_shimmed(r.id, &token);
                let server = self
                    .start_app_server(r.id, &socket, line, &shimmed)
                    .await
                    .inspect_err(|e| tracing::warn!(session = %r.id, error = %e, "a Codex session's app-server didn't start"))?;
                let thread = r.cli_session_id.as_deref().filter(|_| resume);
                tracing::info!(target: crate::STARTS, session = %r.id, pid = ?server.pid(), thread = ?thread, "a Codex session's app-server started");
                // A thread is resumed in what it last ran in, unless Desk
                // keeps a mode for it, or it was left in one that doesn't
                // ask: that one isn't its own, and it goes back to Codex's
                // default.
                let reset = (start_in == modes::StartIn::Reset && thread.is_some())
                    .then_some(crate::mode::Mode::Default);
                let mode = mode.or(reset);
                let permissions = self.codex_permissions(r.id, mode, r.approve_for_me);
                let follower = self.codex_follower(thread.map(str::to_string));
                let (follower, primed) = match thread {
                    Some(thread) => {
                        let params = codex::resume_params(thread, cwd, model, r.fast, permissions);
                        let (tx, rx) = oneshot::channel();
                        (follower.resuming(params, tx), Some(rx))
                    }
                    None => (follower, None),
                };
                let mut link =
                    self.observe_codex(r.id, server, socket.clone(), follower, permissions);
                link.mode = mode;
                // Started in what it now runs in, and followed afresh: how
                // its last run failed apart from its turns is over.
                self.codex_failure_over(r.id, codex_run_failure);
                if let Some(primed) = primed {
                    if let Err(why) = codex_primed(primed).await {
                        link.stop();
                        let said = format!("Codex didn't resume its conversation: {why}");
                        // Started afresh instead: no end of it to tell.
                        if codex_unwritten(r, &why) {
                            return Err(DeskError::Conflict(said));
                        }
                        self.exited_now(
                            r.id,
                            Exited {
                                code: None,
                                last_output: said.clone(),
                                at: Utc::now(),
                                on_start: true,
                                repeats: 0,
                            },
                        );
                        return Err(DeskError::Conflict(said));
                    }
                    tracing::info!(target: crate::STARTS, session = %r.id, "Codex resumed its conversation for its TUI to join");
                }
                let spec = codex::spawn(&codex::CodexSpawn {
                    program: self.program_of(Engine::Codex)?,
                    cwd,
                    socket: &socket,
                    launch: match thread {
                        Some(thread_id) => codex::Launch::Resume { thread_id },
                        None => codex::Launch::New,
                    },
                    prompt,
                    fast: r.fast,
                    model,
                    permissions,
                    env: &env,
                });
                // Codex asks the terminal's colours once, at its start.
                fixed_ground = colors.as_ref().map(|c| c.ground);
                (spec, Some(link))
            }
            Engine::Devin => {
                let hook_url = format!("{}/hook/{}/{token}", self.0.hook_base, r.id);
                let files = self.devin_files(r.id, &env).await?;
                let person = devin_config::person_path(&env);
                let person = tokio::task::spawn_blocking(move || {
                    devin_config::Person::read(person.as_deref())
                })
                .await
                .unwrap_or_else(|e| devin_config::Person::Unreadable(e.to_string()));
                if let devin_config::Person::Unreadable(why) = &person {
                    tracing::warn!(session = %r.id, why = %why, "the person's Devin config couldn't be read: the session runs without it, and nothing is written back to it");
                }
                if let Err(e) = files.write(
                    &self.0.opts.run_dir,
                    &hook_url,
                    self.0.opts.approval_timeout.as_secs(),
                    false,
                    &person,
                ) {
                    // Whatever of them was written goes, its token with it.
                    self.devin_ended_to(r.id, devin_config::person_path(&env))
                        .await;
                    return Err(DeskError::Internal(e));
                }
                if mode == Some(crate::mode::Mode::Plan) {
                    tracing::warn!(session = %r.id, "Devin has no flag to start in plan mode: the plan mode Desk kept for it is dropped, and it starts in its default");
                }
                let session_id = r.cli_session_id.as_deref().filter(|_| resume);
                let spec = self.program_of(Engine::Devin).and_then(|program| {
                    devin::spawn(&devin::DevinSpawn {
                        program,
                        cwd,
                        launch: match session_id {
                            Some(session_id) => devin::Launch::Resume { session_id },
                            None => devin::Launch::New,
                        },
                        prompt,
                        mode,
                        model,
                        config: &files.config,
                        env: &env,
                    })
                    .map_err(DeskError::Internal)
                });
                let spec = match spec {
                    Ok(spec) => spec,
                    Err(e) => {
                        // Never left holding its token.
                        self.devin_ended_to(r.id, devin_config::person_path(&env))
                            .await;
                        return Err(e);
                    }
                };
                (spec, None)
            }
            Engine::Gemini
            | Engine::Copilot
            | Engine::OpenCode
            | Engine::Cursor
            | Engine::Custom => {
                return Err(DeskError::Invalid(format!(
                    "Desk can't start {} sessions yet",
                    r.engine.title()
                )))
            }
        };
        // When its process started, kept with it in the holder: a `/login`
        // inside it after this is one, whenever the hub takes it back.
        let started_at = Utc::now();
        let meta = serde_json::json!({
            "kind": "session",
            "session": r.id,
            "token": token,
            "hookPort": self.0.hook_port,
            "startedAt": started_at,
            "failClosed": fail_closed,
        });
        let spec = match account_token {
            Some(account_token) => {
                let fifo = match crate::token_pipe::TokenFifo::new(&self.0.opts.run_dir) {
                    Ok(fifo) => fifo,
                    Err(e) => {
                        self.claude_ended(r.id);
                        return Err(DeskError::Internal(e));
                    }
                };
                let spec = fifo.wrap(spec);
                let id = r.id;
                tokio::task::spawn_blocking(move || {
                    if let Err(e) = fifo.hand(&account_token) {
                        tracing::warn!(session = %id, error = %e, "a session didn't take its account's token");
                    }
                });
                spec
            }
            None => spec,
        };
        let started = self.start_pty(&spec, meta).await;
        let (pty, exit) = match started {
            Ok(started) => started,
            Err(e) => {
                if let Some(codex) = &codex {
                    codex.stop();
                }
                if r.engine == Engine::Devin {
                    self.devin_ended_to(r.id, devin_config::person_path(&env))
                        .await;
                }
                self.claude_ended(r.id);
                tracing::warn!(session = %r.id, engine = r.engine.as_str(), error = %format!("{e:#}"), "a session's CLI didn't start");
                return Err(e);
            }
        };
        tracing::info!(target: crate::STARTS, session = %r.id, engine = r.engine.as_str(), pid = ?pty.pid(), resume, "a session's CLI started");
        let pty = Arc::new(pty);
        let exited = Arc::downgrade(&pty);
        let codex_tui = codex.is_some().then(|| Arc::downgrade(&pty));
        let looked_at = (r.engine == Engine::Claude).then(|| Arc::downgrade(&pty));
        self.0.state.lock().live.insert(
            r.id,
            Live {
                pty,
                token,
                fail_closed,
                current_tool: None,
                pending: None,
                answer: None,
                ended: false,
                stopping: false,
                _codex: codex,
                terminal: None,
                fixed_ground,
                background: Default::default(),
                baseline: Default::default(),
                prompts: 0,
                denials: Vec::new(),
                allowed: HashSet::new(),
                interrupted: false,
                ends: 0,
                ended_at: None,
                reading: None,
                closing: false,
                codex_asks: Vec::new(),
                moved: false,
                codex_sent: HashMap::new(),
                held: None,
                open_question: None,
                codex_question: None,
                codex_wait: Default::default(),
                plan_approved: None,
                flights: HashMap::new(),
                behind: Vec::new(),
                own_key: None,
                started_at,
                breaker: Default::default(),
                after_dialog: None,
                untrusted,
            },
        );
        if start_in == modes::StartIn::Reset {
            // Codex keeps what a thread runs in with its turns: until one
            // has, its next resume would bring the dropped mode back.
            if r.engine == Engine::Codex {
                self.0.state.lock().resetting.insert(r.id);
            } else {
                self.reset_done(r.id).await;
            }
        }
        // Started afresh: on its own account again, or on the CLI's sign-in
        // as it is now.
        self.started_afresh(r.id);
        if r.engine == Engine::Devin {
            // Its own environment's folders: a start since may have
            // changed the current one.
            self.devin_launched_with(r.id, started_at, &env);
        }
        tokio::spawn(self.clone().on_exit(r.id, r.engine, exited, exit));
        if let Some(screen) = looked_at {
            tokio::spawn(Desk::watch_dialogs(Arc::downgrade(&self.0), r.id, screen));
        }
        if let Some(tui) = codex_tui {
            let joins = resume && r.cli_session_id.is_some();
            tokio::spawn(Desk::watch_codex_start(
                Arc::downgrade(&self.0),
                r.id,
                tui,
                joins,
            ));
        }
        // What its line held while it wasn't running is looked at again now
        // it is: its state said Starting before it was (settling its CLI's
        // first run waits on a file), and a pump then still found it stopped.
        self.line_went_live(r.id);
        let version = self.version_of(r.engine);
        if version.is_some() && version != r.engine_version {
            self.change(r.id, |r, _| r.engine_version = version);
        }
        Ok(())
    }

    /// Settles what `r`'s CLI asks on its first run before it works in
    /// `cwd` (see [`first_run`]): the CLI may never have run where the hub
    /// is (a machine, a fresh Mac). Its onboarding always; its folder's
    /// trust only as [`SessionRecord::folder_chosen`] and the folder allow.
    /// A config that can't be settled is said, and the session starts
    /// anyway: its CLI asks in the terminal.
    async fn settle_first_run(
        &self,
        r: &SessionRecord,
        cwd: &Path,
        env: &BTreeMap<String, String>,
    ) {
        let engine = r.engine;
        let configs: Vec<first_run::Config> = match engine {
            Engine::Claude => first_run::claude_config(env).into_iter().collect(),
            // Its TUI (in the session's environment) asks, and its
            // app-server (in the hub's CLI environment) keeps the answer.
            Engine::Codex => {
                let mut c: Vec<first_run::Config> = [env, &self.0.env]
                    .into_iter()
                    .filter_map(first_run::codex_config)
                    .collect();
                c.dedup();
                c
            }
            _ => return,
        };
        let version = self.version_of(engine);
        let folder = cwd.to_path_buf();
        let home = first_run::home_of(env, std::env::var_os("HOME").map(PathBuf::from));
        let chosen = r.folder_chosen;
        let settled = tokio::task::spawn_blocking(move || {
            let s = first_run::Settle {
                folder: &folder,
                home: home.as_deref(),
                chosen,
                version: version.as_deref(),
            };
            configs
                .iter()
                .map(|config| {
                    let done = match engine {
                        Engine::Claude => first_run::ready_claude(config, &s),
                        _ => first_run::trust_codex(config, &s),
                    };
                    (config.path.clone(), done)
                })
                .collect::<Vec<_>>()
        })
        .await;
        for (config, done) in settled.unwrap_or_default() {
            match done {
                Ok(true) => tracing::info!(
                    engine = engine.title(),
                    config = %config.display(),
                    folder = %cwd.display(),
                    "settled the CLI's first run for a session"
                ),
                Ok(false) => {}
                Err(e) => tracing::warn!(
                    engine = engine.title(),
                    config = %config.display(),
                    error = %e,
                    "couldn't settle the CLI's first run; it may ask in the terminal"
                ),
            }
        }
    }

    /// Ends session `id`'s Codex TUI, `tui`, when it prints why it didn't
    /// start and stays up ([`codex::StartWatch`]), within its start: its end
    /// is then said as it started, with what it printed. A TUI that `joins`
    /// a thread Desk's resume loaded says nothing to Desk as it does (CLI
    /// 0.166): its session is up once it is on its screen (the alternate
    /// one, which it leaves to refuse), not once it is ready for input. One
    /// still starting at the watch's end is said, with what its terminal
    /// shows, as its failure ([`NOT_UP`]); one that joins is looked at on
    /// while it runs, and is up once it takes its screen after all.
    /// It holds Desk weakly, so Desk ends (and its sessions with it) as it
    /// would without it.
    async fn watch_codex_start(desk: Weak<Inner>, id: Uuid, tui: Weak<Pty>, joins: bool) {
        let within = desk
            .upgrade()
            .map_or(CODEX_START_WATCH, |d| Desk(d).codex_start_watch());
        let until = tokio::time::Instant::now() + within;
        let mut watch = codex::StartWatch::default();
        let mut on_screen = false;
        // Said not to have come up, it is looked at on, less often, until
        // it takes its screen.
        let mut late = false;
        loop {
            tokio::time::sleep(if late {
                CODEX_LATE_LOOK
            } else {
                CODEX_START_LOOK
            })
            .await;
            let Some(pty) = tui.upgrade() else { return };
            let shown = pty
                .primary_text()
                .map(|t| crate::pty::shown_end(&t, EXITED_LINES));
            if joins && !on_screen && shown.is_none() {
                on_screen = true;
                tracing::info!(target: crate::STARTS, %id, late, "a resumed Codex session's TUI is on its screen, not refusing: it's up");
                let Some(desk) = desk.upgrade().map(Desk) else {
                    return;
                };
                desk.codex_up(id);
            }
            if let Some(why) = watch.look(shown.as_deref()) {
                tracing::warn!(%id, why, "codex said why it didn't start and stayed up: ending it");
                pty.kill();
                return;
            }
            if late || tokio::time::Instant::now() < until {
                if late && on_screen {
                    return;
                }
                continue;
            }
            let Some(desk) = desk.upgrade().map(Desk) else {
                return;
            };
            if desk
                .record(id)
                .is_ok_and(|r| r.state == SessionState::Starting)
            {
                let shown =
                    crate::pty::shown_end(&crate::pty::plain_text(pty.text().as_bytes()), 4);
                tracing::warn!(%id, secs = within.as_secs(), shown = %shown, "a Codex session is still starting");
                desk.codex_not_up(id, &shown);
                late = joins && !on_screen;
            }
            if !late {
                return;
            }
        }
    }

    /// How long a starting Codex TUI is watched ([`CODEX_START_WATCH`]).
    fn codex_start_watch(&self) -> Duration {
        #[cfg(test)]
        if let Some(watch) = self.0.state.lock().codex_start_watch {
            return watch;
        }
        CODEX_START_WATCH
    }

    /// `id`'s Codex is up: idle, and done no longer for not having come up.
    fn codex_up(&self, id: Uuid) {
        let came_up = self.codex_failure_over(id, never_up);
        self.change(id, |r, _| {
            if is_up_now(r.state, came_up) {
                r.state = SessionState::Idle;
            }
        });
    }

    /// Says `id`'s Codex didn't come up, as its screen ends (`shown`,
    /// redacted, and left out without a redactor): its failure, and in
    /// Activity. It is no longer starting: done, its slot free, until it
    /// comes up after all.
    fn codex_not_up(&self, id: Uuid, shown: &str) {
        let words = shown.split_whitespace().collect::<Vec<_>>().join(" ");
        let words = self
            .0
            .ledger
            .redactor
            .as_deref()
            .map(|r| r.stored(&words).text.into_owned())
            .unwrap_or_default();
        let why = match words.as_str() {
            "" => NOT_UP.to_string(),
            words => format!("{NOT_UP}: {}", crew::clip(words, NOT_UP_SHOWN)),
        };
        self.codex_failed(id, why);
        self.change(id, |r, _| {
            if r.state == SessionState::Starting {
                r.state = SessionState::Done;
            }
        });
    }

    /// Desk couldn't follow `id`'s Codex again once it lost its app-server's
    /// connection: said as its failure, what it asked can't be answered
    /// from Desk, and its turn, which Desk can no longer see the end of, is
    /// taken as over. Followed again, Codex says again what is so.
    fn codex_lost(&self, id: Uuid) {
        self.codex_failed(id, LOST_SIGHT.into());
        self.codex_asks_unanswerable(id);
        self.change(id, |r, _| {
            if matches!(r.state, SessionState::Working | SessionState::Blocked) {
                r.state = SessionState::Done;
            }
        });
    }

    /// `id`'s Codex run failed apart from its turns (`why`): its failure,
    /// said in Activity.
    fn codex_failed(&self, id: Uuid, why: String) {
        tracing::warn!(%id, why, "a Codex session failed");
        self.change_unseen(id, |st| {
            st.turn_failures
                .insert(id, crate::limit::TurnFailure::Failed(why.clone()));
        });
        if let Ok(view) = self.view(id) {
            let me = Party::session(&view);
            self.note(Event::new(Kind::Failed, me.clone(), Some(me), why));
        }
    }

    /// Forgets how `id`'s last turn or run failed, where `over` says that is
    /// behind it: whether it did.
    fn codex_failure_over(
        &self,
        id: Uuid,
        over: impl Fn(&crate::limit::TurnFailure) -> bool,
    ) -> bool {
        let mut forgot = false;
        self.change_unseen(id, |st| {
            forgot = st.turn_failures.get(&id).is_some_and(over);
            if forgot {
                st.turn_failures.remove(&id);
            }
        });
        forgot
    }

    /// `engine`'s version as last read, as a session records it.
    fn version_of(&self, engine: Engine) -> Option<String> {
        let read = self.0.engines.lock();
        read.get(&engine)?.version.map(|v| v.to_string())
    }

    /// Starts a Codex session's app-server on `socket`: in the holder when
    /// there is one, so it outlives the hub with the TUI attached to it.
    async fn start_app_server(
        &self,
        id: Uuid,
        socket: &Path,
        line: codex::LineMcp<'_>,
        env: &BTreeMap<String, String>,
    ) -> Result<Server, DeskError> {
        let program = self.program_of(Engine::Codex)?;
        let shell = self.command_shell(id);
        let Some(holder) = self.holder().await else {
            let server =
                AppServer::start(program, socket.to_path_buf(), env, Some(line), shell).await?;
            return Ok(Server::Local(server));
        };
        codex::prepare_socket(socket).await?;
        let spec = codex::app_server(program, socket, env, Some(line), shell);
        let meta = serde_json::json!({
            "kind": "codex-app-server",
            "session": id,
            "socket": socket,
        });
        let (pty, _) = holder.spawn(&spec, 80, 24, 0, meta, None).await?;
        let pty = Arc::new(pty);
        if let Err(e) = codex::wait_for_socket(socket).await {
            pty.kill();
            return Err(e.into());
        }
        Ok(Server::Held(pty))
    }

    /// What shell a Codex session `id`'s app-server runs its commands in: a
    /// plain one while a boss that decides its requests has it as it starts
    /// (a plan's or the crew's start), so no profile puts another `gh`
    /// ahead of Desk's ([`codex::CommandShell::Plain`]); else the person's
    /// login shell, as their own sessions keep it. One a boss takes on once
    /// it runs keeps its shell until it starts again: until then a merge it
    /// runs past Desk's `gh` is the boss's model's to refuse, and GitHub's
    /// protection of the branch. Only where Desk Helper says Desk's
    /// environment is the login shell's ([`LOGIN_ENV_READ`]): elsewhere (a
    /// hub run by hand, an older Desk Helper, a login shell it couldn't
    /// read) the login shell stays, as without it a command might not find
    /// the person's tools.
    fn command_shell(&self, id: Uuid) -> codex::CommandShell {
        let charged = self
            .charge_of(id)
            .is_some_and(|c| c.live() && self.boss_decides_requests(&c.boss));
        match (charged, self.0.login_read) {
            (true, true) => codex::CommandShell::Plain,
            (true, false) => {
                tracing::warn!(session = %id, "a Codex session a boss runs keeps the login shell: Desk Helper didn't say Desk's environment is the person's login one, so without it its commands might not find their tools, and a gh their profile puts first runs merges without Desk's check");
                codex::CommandShell::Login
            }
            (false, _) => codex::CommandShell::Login,
        }
    }

    /// What a Codex session `id`'s app-server runs its commands with:
    /// Desk's own environment, its `gh` asking Desk before a merge
    /// ([`crate::gh_shim`]), `token` its credential. Without the shim, as
    /// it is, and said.
    fn gh_shimmed(&self, id: Uuid, token: &str) -> BTreeMap<String, String> {
        let mut env = self.0.env.clone();
        let url = format!("{}/gh/{id}/{token}", self.0.hook_base);
        let dir = self.0.opts.run_dir.join(format!("{}-bin", id.simple()));
        let path = env.get("PATH").cloned().unwrap_or_default();
        match crate::gh_shim::install(&dir, &url, &path) {
            Ok(Some(path)) => {
                env.insert("PATH".into(), path);
            }
            Ok(None) => {}
            Err(e) => {
                tracing::warn!(session = %id, error = %e, "a Codex session's gh runs without Desk's check of its merges")
            }
        }
        env
    }

    /// What a Codex session `id` runs in where Desk sets it
    /// ([`codex::Permissions::of`]): charged while a boss that decides its
    /// requests (at Act or Act fully) runs it, or while Desk can't yet read
    /// which sessions bosses run. A boss that only suggests leaves them to
    /// the person, as an uncharged session's are; one that acts on its own
    /// leaves them to Approve for me while it runs it.
    pub(crate) fn codex_permissions(
        &self,
        id: Uuid,
        mode: Option<crate::mode::Mode>,
        approve_for_me: bool,
    ) -> Option<codex::Permissions> {
        let alone = self.runs_alone(id);
        let charged = !self.charges_loaded()
            || self
                .charge_of(id)
                .is_some_and(|c| c.live() && self.boss_decides_requests(&c.boss));
        codex::Permissions::of(mode, approve_for_me || alone, charged && !alone)
    }

    /// Whether the boss that runs `id` drives it on its own now
    /// ([`Self::drives_alone`]).
    fn runs_alone(&self, id: Uuid) -> bool {
        self.charge_of(id)
            .is_some_and(|c| self.drives_alone(id, &c.boss))
    }

    /// What Codex says `id`'s thread runs in: kept, and said in Activity
    /// when it isn't what Desk asked for. One adopted from an earlier run
    /// of Desk is taken to run in whichever of its permissions, charged or
    /// not, Codex says, else in the person's own; it is started again only
    /// when that isn't what it should run in now.
    fn codex_runs(&self, id: Uuid, runs: &codex::Runs) {
        let alone = self.runs_alone(id);
        let asked = {
            let mut guard = self.0.state.lock();
            let st = &mut *guard;
            let approve_for_me = st.records.get(&id).is_some_and(|r| r.approve_for_me);
            let Some(link) = st.live.get_mut(&id).and_then(|l| l._codex.as_mut()) else {
                return;
            };
            link.network = runs.network;
            match link.settled {
                Settled::Said => link.permissions,
                // What it was taken to run in gives way to what Codex says:
                // started again when that isn't what it should run in now.
                Settled::Unsaid | Settled::Taken => {
                    let mode = link.mode;
                    link.permissions = [
                        (approve_for_me, true),
                        (approve_for_me, false),
                        (approve_for_me || alone, false),
                    ]
                    .into_iter()
                    .filter_map(|(approves, charged)| {
                        codex::Permissions::of(mode, approves, charged)
                    })
                    .find(|p| runs.differs(p).is_none());
                    link.settled = Settled::Said;
                    None
                }
            }
        };
        let Some(asked) = asked else {
            self.modes_changed();
            return;
        };
        if let (Some(differs), Ok(view)) = (runs.differs(&asked), self.view(id)) {
            tracing::warn!(%id, %differs, "codex runs its thread in other permissions than Desk asked");
            let me = Party::session(&view);
            self.note(Event::new(
                Kind::Failed,
                me.clone(),
                Some(me),
                format!("Codex runs it in other permissions than Desk asked: {differs}"),
            ));
        }
    }

    /// Settles an adopted session `id` whose thread Codex hasn't said it
    /// runs in within [`SETTLE_WITHIN`] (a resume that names no
    /// reviewer nor sandbox, a thread not yet started): taken to run in
    /// what Desk would start it in now, never started again for it, until
    /// Codex first says otherwise.
    fn settle_unsaid(&self, id: Uuid) {
        let d = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(SETTLE_WITHIN).await;
            let unsettled = {
                let st = d.0.state.lock();
                st.live
                    .get(&id)
                    .and_then(|l| l._codex.as_ref())
                    .filter(|link| link.settled == Settled::Unsaid)
                    .map(|link| link.mode)
                    .zip(st.records.get(&id).map(|r| r.approve_for_me))
            };
            let Some((mode, approve_for_me)) = unsettled else {
                return;
            };
            let now = d.codex_permissions(id, mode, approve_for_me);
            let mut st = d.0.state.lock();
            if let Some(link) = st
                .live
                .get_mut(&id)
                .and_then(|l| l._codex.as_mut())
                .filter(|link| link.settled == Settled::Unsaid)
            {
                tracing::info!(%id, "codex never said what an adopted session's thread runs in: taken to run in what it should");
                link.permissions = now;
                link.settled = Settled::Taken;
            }
        });
    }

    /// Whether `id` runs in other Codex permissions than Desk would start
    /// it in now, in the mode it was started in: a charge taken or
    /// released, a boss's level changed. Never before Desk knows which
    /// sessions bosses run, nor while what an adopted one runs in is unsaid.
    pub(crate) fn permissions_due(&self, id: Uuid) -> bool {
        let launched = {
            let st = self.0.state.lock();
            let link = st.live.get(&id).and_then(|l| l._codex.as_ref());
            link.filter(|link| link.settled != Settled::Unsaid)
                .map(|link| (link.permissions, link.mode))
                .zip(st.records.get(&id).map(|r| r.approve_for_me))
        };
        let Some(((permissions, mode), approve_for_me)) = launched else {
            return false;
        };
        self.charges_loaded()
            && self
                .codex_permissions(id, mode, approve_for_me)
                .is_some_and(|now| Some(now) != permissions)
    }

    /// What follows a Codex session's `thread` (none until its first is
    /// started).
    fn codex_follower(&self, thread: Option<String>) -> codex::Follower {
        codex::Follower::new(thread, self.0.env.get("HOME").map(PathBuf::from))
    }

    /// Joins a Codex session's app-server as a second client to follow it,
    /// as `follower` says: subscribed at once when its TUI already runs its
    /// thread (taken back), resuming the thread itself before its TUI does
    /// (resumed), or once its TUI has started it.
    fn observe_codex(
        &self,
        id: Uuid,
        server: Server,
        socket: PathBuf,
        follower: codex::Follower,
        permissions: Option<codex::Permissions>,
    ) -> CodexLink {
        let watch = self.0.cancel.child_token();
        let (tx, rx) = mpsc::channel(64);
        let (replies, answers) = mpsc::unbounded_channel();
        let (steers, steered) = mpsc::unbounded_channel();
        let (line_steers, line_said) = mpsc::unbounded_channel();
        tokio::spawn({
            let socket = server.socket(&socket);
            let watch = watch.clone();
            let plans = self.0.plans.clone();
            async move {
                if let Err(e) = codex::observe(
                    socket, follower, tx, answers, steered, line_said, plans, watch,
                )
                .instrument(tracing::info_span!("codex_observer", session = %id))
                .await
                {
                    tracing::warn!(session = %id, error = %e, "codex observer stopped");
                }
            }
        });
        tokio::spawn(self.clone().codex_loop(id, rx));
        CodexLink {
            server,
            socket,
            watch,
            replies,
            steers,
            line_steers,
            permissions,
            mode: None,
            settled: Settled::Said,
            network: None,
        }
    }

    /// Held while session `id`'s run ends ([`Self::on_exit`]), which a start
    /// waits for, and while a Devin session's files are ended or written: the
    /// end of one run never says its state over the next's, nor ends its
    /// files.
    pub(super) fn run_lock(&self, id: Uuid) -> Arc<tokio::sync::Mutex<()>> {
        Arc::clone(self.0.state.lock().run_ending.entry(id).or_default())
    }

    /// Session `id` is forgotten, its run ended: what Desk kept of its runs
    /// goes.
    fn run_forgotten(&self, id: Uuid) {
        let mut st = self.0.state.lock();
        st.devin_runs.remove(&id);
        st.run_ending.remove(&id);
    }

    /// Session `id`'s run is over (or never began): the files a Claude Code
    /// session runs with go. Another engine's has none.
    fn claude_ended(&self, id: Uuid) {
        claude::SessionFiles::of(&self.0.opts.run_dir, id).end();
    }

    /// Sees that the hook file of every Claude Code session running here
    /// (not in a terminal) is there and says where its hooks post.
    async fn keep_claude_files(&self) {
        let hook_url = |id: Uuid, l: &Live| format!("{}/hook/{id}/{}", self.0.hook_base, l.token);
        let running: Vec<(Uuid, String)> = {
            let st = self.0.state.lock();
            st.live
                .iter()
                .filter(|(_, l)| l.terminal.is_none())
                .filter(|(id, _)| {
                    st.records
                        .get(id)
                        .is_some_and(|r| r.engine == Engine::Claude)
                })
                .map(|(id, l)| (*id, hook_url(*id, l)))
                .collect()
        };
        let run_dir = &self.0.opts.run_dir;
        for (id, url) in running {
            let files = claude::SessionFiles::of(run_dir, id);
            if files.hook_says(&url) {
                continue;
            }
            // Read again under its lock: it may have ended, or started again
            // with another address, meanwhile. One starting or ending now is
            // left for the next look, never waited for.
            let lock = self.run_lock(id);
            let Ok(_ending) = lock.try_lock() else {
                continue;
            };
            let now = self.0.state.lock().live.get(&id).map(|l| hook_url(id, l));
            if now.as_deref() != Some(url.as_str()) {
                continue;
            }
            if let Err(e) = files.restore_hook(run_dir, &url) {
                tracing::warn!(%id, error = %e, "couldn't write a session's hook file again");
            }
        }
    }

    /// Ends the files of Claude Code sessions that ended while the hub was
    /// away, as [`Self::sweep_devin_files`] does Devin's. Only this hub's own
    /// sessions': another hub of this user's shares the folder.
    async fn sweep_claude_files(&self, running: &HashSet<Uuid>) {
        for id in claude::sessions_with_files(&self.0.opts.run_dir) {
            if running.contains(&id) {
                continue;
            }
            let lock = self.run_lock(id);
            let _ending = lock.lock().await;
            let ours = matches!(self.0.store.get(id).await, Ok(Some(_)));
            if ours && !self.0.state.lock().live.contains_key(&id) {
                self.claude_ended(id);
            }
        }
    }

    async fn on_exit(
        self,
        id: Uuid,
        engine: Engine,
        pty: Weak<Pty>,
        exit: oneshot::Receiver<Exit>,
    ) {
        let code = exit.await.ok().flatten();
        if self.0.cancel.is_cancelled() {
            // The hub is stopping: whatever ends now is not the session's doing.
            return;
        }
        let lock = self.run_lock(id);
        let _ending = lock.lock().await;
        let live = {
            let mut st = self.0.state.lock();
            // Started again since: what runs now is another process's.
            if st
                .live
                .get(&id)
                .is_some_and(|l| !pty.upgrade().is_some_and(|p| Arc::ptr_eq(&l.pty, &p)))
            {
                return;
            }
            let live = st.live.remove(&id);
            // What it had running is stopped with it: told when it runs again.
            // Neither is what was stopped before and not yet looked at.
            let cut = live
                .as_ref()
                .and_then(|l| l.background.cut_off())
                .map(|c| CutOff {
                    at: Some(Utc::now()),
                    ..c
                });
            let earlier = st.restarted.remove(&id).map(|(_, c)| c);
            let kept = st.cut_off.remove(&id);
            let cut = [cut, earlier, kept]
                .into_iter()
                .flatten()
                .reduce(CutOff::merged);
            if let Some(cut) = cut {
                let at = cut.at.or(Some(Utc::now()));
                st.cut_off.insert(id, CutOff { at, ..cut });
            }
            live
        };
        let Some(live) = live else {
            // Forgotten while it ran: its files go now that it has ended.
            if !self.0.state.lock().records.contains_key(&id) {
                if engine == Engine::Devin {
                    self.devin_ended(id).await;
                }
                self.claude_ended(id);
                self.run_forgotten(id);
            }
            return;
        };
        tracing::info!(%id, ?code, "desk session exited");
        #[cfg(test)]
        {
            let delay = self.0.state.lock().run_end_delay;
            if let Some(delay) = delay {
                tokio::time::sleep(delay).await;
            }
        }
        if engine == Engine::Devin {
            if let Some(run) = self.0.state.lock().devin_runs.get_mut(&id) {
                run.ended = Some(Utc::now());
            }
            self.devin_ended(id).await;
        }
        self.claude_ended(id);
        let clean = live.ended || live.stopping;
        let closing = live.closing;
        let exited = (!clean && !closing)
            .then(|| self.exited_of(id, code, &live))
            .flatten();
        live.end();
        drop(live);
        if let Some(e) = exited {
            self.exited_now(id, e);
        }
        self.spend_read_ending(id);
        self.change(id, |r, _| {
            // Ended from Desk, whether before its exit was seen or since.
            r.state = if closing || r.state == SessionState::Closed {
                finish::closed(finish::Finish::Ended)
            } else if clean {
                SessionState::Stopped
            } else {
                r.state.after_loss()
            };
        });
    }

    /// Keeps how `id` ended on its own, `e`: once more, when it ended as it
    /// started the way its start before did.
    fn exited_now(&self, id: Uuid, e: Exited) {
        if e.on_start || e.code != Some(0) {
            tracing::warn!(%id, code = ?e.code, on_start = e.on_start, said = %e.said(400), "a desk session ended on its own");
        }
        let mut st = self.0.state.lock();
        let repeats = st
            .ended_before
            .remove(&id)
            .filter(|before| e.on_start && before.said(EXITED_CHARS) == e.said(EXITED_CHARS))
            .map_or(0, |before| before.repeats + 1);
        st.exited.insert(id, Exited { repeats, ..e });
    }

    /// How session `id`'s process ended on its own with `code`, from its run
    /// `live`: none once it was closed.
    fn exited_of(&self, id: Uuid, code: Exit, live: &Live) -> Option<Exited> {
        let state = self.0.state.lock().records.get(&id).map(|r| r.state)?;
        let at = Utc::now();
        let on_start = live.ends == 0
            && at - live.started_at < chrono::Duration::minutes(1)
            && matches!(
                state,
                SessionState::Starting | SessionState::Idle | SessionState::Working
            );
        (state != SessionState::Closed).then(|| Exited {
            code,
            last_output: crew::tail_chars(
                &crate::pty::shown_end(&live.pty.text(), EXITED_LINES),
                EXITED_CHARS,
            )
            .to_string(),
            at,
            on_start,
            repeats: 0,
        })
    }

    /// Handles one Claude Code hook call. Returns `None` when the URL's token
    /// doesn't match a running session.
    pub async fn hook(&self, id: Uuid, token: &str, body: &[u8]) -> Option<Value> {
        self.hook_of(id, token, body, None).await
    }

    /// [`Self::hook`], with the event a Devin hook said it posts for
    /// ([`devin::EVENT_HEADER`]). A Devin session's hook is put in Claude
    /// Code's terms on the way in, and Desk's answer in Devin's on the way
    /// out ([`devin::answer`]): everything between is the same for both.
    pub async fn hook_of(
        &self,
        id: Uuid,
        token: &str,
        body: &[u8],
        event: Option<&str>,
    ) -> Option<Value> {
        let authorised = self
            .0
            .state
            .lock()
            .live
            .get(&id)
            .is_some_and(|l| l.token == token);
        if !authorised {
            return None;
        }
        if self.engine_of(id) == Some(Engine::Devin) {
            let body = match devin::normalized(body, event) {
                Ok(b) => b,
                Err(e) => {
                    tracing::warn!(%id, error = %e, "unreadable Devin hook");
                    return Some(Value::Object(Default::default()));
                }
            };
            let hook = match claude::parse_hook(&body) {
                Ok(h) => h,
                Err(e) => {
                    tracing::warn!(%id, error = %e, "unreadable Devin hook");
                    return Some(Value::Object(Default::default()));
                }
            };
            self.mode_said(id, &hook, &body);
            let said = self.apply_hook(id, hook, claude::agent_of(&body)).await;
            // Desk's own bosses alone judge Devin's calls (a served boss is
            // never given one, [`crate::engine::boss_safe`]): never closed.
            return Some(devin::answer(said, false));
        }
        let hook = match claude::parse_hook(body) {
            Ok(h) => h,
            Err(e) => {
                if let Some(mode) = crate::mode::of_hook(body) {
                    self.0.state.lock().modes_seen.insert(id, mode);
                }
                tracing::warn!(%id, error = %e, "unreadable Claude Code hook");
                return Some(Value::Object(Default::default()));
            }
        };
        self.mode_said(id, &hook, body);
        self.prompts_seen_from(id);
        Some(self.apply_hook(id, hook, claude::agent_of(body)).await)
    }

    /// What Desk says of `command`, a `gh` command a session's shell
    /// ([`crate::gh_shim`]) is about to run, with `token` its session's:
    /// why it is refused ([`Self::ship_check`]), else nothing (a merge its
    /// boss would be asked about runs: a shell can't ask);
    /// none when the token isn't `id`'s.
    pub async fn gh_asked(&self, id: Uuid, token: &str, command: &str) -> Option<Option<String>> {
        let authorised = self
            .0
            .state
            .lock()
            .live
            .get(&id)
            .is_some_and(|l| l.token == token);
        match authorised {
            true => Some(
                match self
                    .ship_check(id, "Bash", &serde_json::json!({ "command": command }))
                    .await
                {
                    Some(charge::ServedCheck::Deny(why) | charge::ServedCheck::Wait(why)) => {
                        Some(why)
                    }
                    Some(charge::ServedCheck::Ask(_)) | None => None,
                },
            ),
            false => None,
        }
    }

    /// Keeps the mode `hook` (its `body`) says session `id` runs in. A tool
    /// call's hook that says none, or one Desk doesn't know, leaves none
    /// kept: what a call of a session a boss served from a grant meets
    /// is judged by the mode it runs in now, never one said before
    /// ([`Self::served_refuses`]).
    pub(crate) fn mode_said(&self, id: Uuid, hook: &Hook, body: &[u8]) {
        let mode = crate::mode::of_hook(body);
        let mut st = self.0.state.lock();
        match (mode, hook) {
            (Some(mode), _) => {
                st.modes_seen.insert(id, mode);
            }
            (None, Hook::ToolStart { .. }) => {
                st.modes_seen.remove(&id);
            }
            (None, _) => {}
        }
    }

    /// Applies one hook, fired inside the sub-agent `inside` when it says:
    /// a sub-agent's tool calls while the session's own turn is done are
    /// its background work, not the session working.
    async fn apply_hook(&self, id: Uuid, hook: Hook, inside: Option<String>) -> Value {
        let came = tokio::time::Instant::now();
        let empty = || Value::Object(Default::default());
        // The calls each thread has running, whatever comes of its hook
        // below: what a permission it then asks for is matched to, and
        // what keeps an ask of a call running from being taken as over.
        let unqueued = {
            let mut st = self.0.state.lock();
            match (st.live.get_mut(&id), &hook) {
                (
                    Some(l),
                    Hook::ToolStart {
                        id: Some(call),
                        call: c,
                        input,
                        ..
                    },
                ) => {
                    l.started(inside.clone(), call.clone(), &c.tool, input.clone());
                    false
                }
                (Some(l), Hook::Question { id: Some(call), .. }) => {
                    l.started(inside.clone(), call.clone(), "", Value::Null);
                    false
                }
                (
                    Some(l),
                    Hook::ToolEnd { id: Some(call), .. } | Hook::Denied { id: Some(call), .. },
                ) => l.landed(call),
                _ => false,
            }
        };
        // An ask waiting behind the one shown went with its call.
        if unqueued {
            self.change(id, |_, _| {});
        }
        // The session goes on to another call, or asks again: the ask shown
        // is over if its call has a result already. A "No" with words for
        // Claude in the terminal's dialog fires no hook, and the turn goes on.
        match &hook {
            Hook::ToolStart { id: call, .. } => self.end_if_answered(id, call.as_deref()).await,
            Hook::Permission { .. } | Hook::Question { .. } => self.end_if_answered(id, None).await,
            _ => {}
        }
        if let Hook::ToolStart { call, .. } = &hook {
            // What Devin types into a command already running could move
            // its shell anywhere, unseen; and a command it runs with what
            // Desk can't read (its own folder among it) is read as moving.
            let typed = [
                format!("{}write_to_process", devin::UNKNOWN),
                format!("{}exec", devin::UNKNOWN),
            ]
            .contains(&call.tool);
            // A move is read as the boss reads the command, however it is
            // quoted or escaped.
            let cd = typed
                || call.tool == "Bash"
                    && call
                        .input
                        .as_deref()
                        .is_some_and(crate::computer::boss::moves_dir);
            if cd {
                if let Some(l) = self.0.state.lock().live.get_mut(&id) {
                    l.moved = true;
                }
            }
        }
        // A call the person allowed for the session runs without asking.
        let person_allowed = || match &hook {
            Hook::ToolStart { call, .. } => self
                .0
                .state
                .lock()
                .live
                .get(&id)
                .is_some_and(|l| l.allowed.contains(call)),
            _ => false,
        };
        // Its boss's home not heard from: waited for, briefly, before
        // anything below is judged, and what is left of the hook's time then
        // bounds all of it.
        let waited = match (&hook, person_allowed()) {
            (Hook::ToolStart { call, input, .. }, false) => {
                self.wait_for_home(id, &call.tool, input, came).await
            }
            _ => None,
        };
        let allowed = person_allowed();
        let (until, unheard) = match waited {
            Some((until, unheard)) => (Some(until), unheard.filter(|_| !allowed)),
            None => (None, None),
        };
        // Desk's breaker holding it from this turn refuses the call, why
        // said, and so does a merge or push a boss acting fully holds
        // ([`Self::ship_check`]), or asks its boss of it; otherwise the call
        // is watched (when loops are).
        let mut unread = None;
        let shipped = match &hook {
            Hook::ToolStart {
                tool, call, input, ..
            } => match self.breaker_tool(id, tool) {
                Some(why) => Some(charge::ServedCheck::Deny(why)),
                None if unheard.is_some() => unheard,
                None => match self.ship_check_by(id, &call.tool, input, until).await {
                    charge::Shipped::Checked(checked) => checked,
                    charge::Shipped::NotFully(boss) => {
                        unread = Some(boss);
                        None
                    }
                },
            },
            _ => None,
        };
        let (held, asked) = match shipped {
            Some(charge::ServedCheck::Deny(why) | charge::ServedCheck::Wait(why)) => {
                (Some(why), None)
            }
            Some(charge::ServedCheck::Ask(why)) => (None, Some(why)),
            None => (None, None),
        };
        // A session a boss served from a grant runs: every call Desk doesn't
        // judge safe for that boss is refused before it runs (asked, while
        // that boss is at Act fully: it decides it), the person's own allow
        // rules notwithstanding, unless the person allowed it in Desk.
        // Sub-agents' calls too.
        let served = match (&hook, held.is_some() || asked.is_some() || allowed) {
            (Hook::ToolStart { call, input, .. }, false) => {
                self.served_check(id, &call.tool, input, until).await
            }
            _ => None,
        };
        // A served boss's merge or push passed over above, as that boss
        // didn't act fully just then, and about to run all the same: checked
        // now, within the hook's time. One the person allowed is theirs to
        // run unchecked, unless its boss acts fully now.
        let late = match (&hook, unread) {
            (Hook::ToolStart { call, input, .. }, Some(boss))
                if served.is_none()
                    && crate::grant::is_served(&boss)
                    && (!allowed || self.acts_fully(&boss)) =>
            {
                let by = came + charge::HOOK_BY;
                self.ship_check_late(id, &call.tool, input, &boss, by).await
            }
            _ => None,
        };
        let (held, asked) = match late {
            Some(charge::ServedCheck::Deny(why) | charge::ServedCheck::Wait(why)) => {
                (Some(why), None)
            }
            Some(charge::ServedCheck::Ask(why)) => (None, Some(why)),
            None => (held, asked),
        };
        let answer = move || match (held, asked, allowed, served) {
            (Some(why), ..) => claude::deny_call(&why),
            (None, Some(why), ..) => claude::ask_call(&why),
            (None, None, true, _) => claude::allow_call(),
            (
                None,
                None,
                false,
                Some(charge::ServedCheck::Deny(why) | charge::ServedCheck::Wait(why)),
            ) => claude::deny_call(&why),
            (None, None, false, Some(charge::ServedCheck::Ask(why))) => claude::ask_call(&why),
            (None, None, false, None) => empty(),
        };
        // A tool hook heard: what is said beside a call's result reaches it.
        if matches!(hook, Hook::ToolStart { .. } | Hook::ToolEnd { .. }) {
            self.steer_heard(id).await;
        }
        if let Some(agent) = &inside {
            let (idle, held) = {
                let mut st = self.0.state.lock();
                let done = st
                    .records
                    .get(&id)
                    .is_some_and(|r| matches!(r.state, SessionState::Done | SessionState::Asking));
                let held = st.live.get_mut(&id).is_some_and(|l| {
                    l.background = std::mem::take(&mut l.background).heard(agent, Utc::now());
                    l.holds_against(Some(agent), None)
                });
                (done, held)
            };
            // What the main thread waits on (a question, a permission)
            // still waits while a sub-agent works on.
            if (idle || held) && matches!(hook, Hook::ToolStart { .. } | Hook::ToolEnd { .. }) {
                if let Hook::ToolEnd {
                    failed: Some(failed),
                    ..
                } = &hook
                {
                    self.breaker_failed(id, failed);
                }
                return answer();
            }
        }
        match hook {
            Hook::SessionStart {
                session_id,
                transcript,
                ..
            } => {
                // Started again (on another account, maybe): its last
                // turn's failure was the run before's.
                self.0.state.lock().turn_failures.remove(&id);
                self.change(id, |r, l| {
                    r.cli_session_id = session_id.or(r.cli_session_id.take());
                    r.transcript = transcript.or(r.transcript.take());
                    if r.state == SessionState::Starting {
                        r.state = SessionState::Idle;
                    }
                    // Started under its CLI's own dialog: it goes back to
                    // idle once that is gone.
                    if let Some(after) = l.and_then(|l| l.after_dialog.as_mut()) {
                        if *after == SessionState::Starting {
                            *after = SessionState::Idle;
                        }
                    }
                });
            }
            Hook::Prompt(p) => {
                // The person's own words: a session its breaker holds goes
                // on, and its line's loop guard starts again.
                // Typed at its terminal, not by Desk for them: what Desk
                // typed is in the picture from when it was written.
                let at_terminal = !self.desk_typed(id, &p);
                let person = self.person_prompted(id, &p);
                if person {
                    // In the bosses' picture first: none of them sends it
                    // anything decided before it.
                    if !self.line_phoned(id, &p) {
                        if at_terminal {
                            self.picture_person_said(id, &p);
                        }
                        self.person_typed(id, &p);
                    }
                    self.person_spoke(id);
                    self.person_drove(id);
                }
                self.breaker_turn(id, person);
                self.prompted(id, p, true);
            }
            // A line message (Desk's plugin submitted it, or Desk typed it
            // in): a turn starts as for a prompt, but the person didn't
            // speak, and a hold stays.
            Hook::Delivered { prompt, mark } => {
                let _ = self.person_prompted(id, &prompt);
                self.breaker_turn(id, false);
                self.line_heard(id, &mark).await;
                self.prompted(id, prompt, false);
            }
            Hook::ToolStart { tool, id: call, .. } => self.change(id, |r, l| {
                r.state = SessionState::Working;
                r.asked = None;
                if let Some(l) = l {
                    // Its thread went on to another call: what it asked
                    // before is over (answered, or turned down in the
                    // terminal, which says nothing).
                    let past = l.went_past(inside.as_deref(), call.as_deref());
                    l.current_tool = Some(tool);
                    l.interrupted = false;
                    l.reading = None;
                    // It did something after a transient refusal.
                    if inside.is_none() {
                        asking::went_on(&mut l.denials, false);
                    }
                    // The main thread went on: the question it asked is over
                    // (its own hook turned it down, or it was answered), and
                    // a plan approved before is spent.
                    if inside.is_none() {
                        l.end_question();
                        l.plan_approved = None;
                    }
                    // What still asks (a call run beside this one, or
                    // the main thread's question shown again) waits on.
                    if (past || l.holder().is_some()) && l.pending.is_some() {
                        r.state = SessionState::Blocked;
                    }
                }
            }),
            Hook::Denied { denied, id: call } => {
                // What the refused call asked is over.
                let asked = call.as_deref().is_some_and(|call| {
                    self.0.state.lock().live.get(&id).is_some_and(|l| {
                        l.holder().is_some_and(|h| h.call.as_deref() == Some(call))
                    })
                });
                if asked {
                    self.change(id, |r, l| {
                        if let Some(l) = l {
                            l.ask_ended();
                            if l.pending.is_none() && r.state == SessionState::Blocked {
                                r.state = SessionState::Working;
                            }
                        }
                    });
                }
                // A sub-agent's refusal is its own to work around; one of
                // Desk's line tools' is the line's own rule, said to it.
                if inside.is_none() && !denied.of_line_tool() {
                    if let Some(l) = self.0.state.lock().live.get_mut(&id) {
                        l.denials.push(denied);
                    }
                }
            }
            Hook::Question {
                id: call,
                question,
                asks,
                check,
                plan: presented,
            } => {
                // An AskUserQuestion at its start, in the session's own thread,
                // that its Act fully boss answers while the person isn't in
                // control: held for the boss, its dialog opening only if the
                // boss leaves it to them or doesn't answer in time.
                let hold = asks
                    .clone()
                    .filter(|_| inside.is_none() && self.holds_dialog_for_boss(id));
                // A plan its boss approved at its start: that plan's
                // permission check (which names no call) is allowed in the
                // person's place, once, soon after, while they still aren't
                // in control. Another plan, or one presented after, is the
                // person's (or its boss's again).
                let plan = question.tool == "Plan";
                if plan && inside.is_none() {
                    let theirs = !self.holds_dialog_for_boss(id);
                    let approved = self.0.state.lock().live.get_mut(&id).is_some_and(|l| {
                        let approval = l.plan_approved.take();
                        check
                            && !theirs
                            && approval.is_some_and(|(p, at)| {
                                let same = presented.as_deref().map(str::trim) == Some(p.trim());
                                if !same {
                                    tracing::debug!(session = %id, "a plan's check isn't the plan its boss approved: the person's");
                                }
                                at.elapsed() < claude::DIALOG_HOLD * 2 && same
                            })
                    });
                    if approved {
                        return claude::plan_approved();
                    }
                }
                let (tx, rx) = oneshot::channel();
                let mut held = None;
                self.change(id, |r, l| {
                    let Some(l) = l else { return };
                    // The same call again (its permission check after its
                    // start) is the same question, still asked.
                    let same = |h: &Raised| h.question && (call.is_none() || h.call == call);
                    if l.holder().is_some_and(same)
                        || l.open_question.as_ref().is_some_and(|(_, h)| same(h))
                    {
                        return;
                    }
                    r.state = SessionState::Blocked;
                    r.asked = None;
                    l.current_tool = None;
                    l.reading = None;
                    let pending = PendingApproval {
                        id: Uuid::new_v4(),
                        tool: question.tool,
                        detail: question.detail,
                        since: Utc::now(),
                        // Only its terminal's dialog can answer it, unless it is
                        // held for its boss.
                        answerable: hold.is_some(),
                        choices: Vec::new(),
                        why: question.why,
                        options: question.options,
                        request: hold.clone().map(|input| crate::model::Request {
                            tool: match plan {
                                true => claude::PLAN_TOOL.into(),
                                false => claude::DIALOG_TOOL.into(),
                            },
                            input,
                            cwd: Some(r.cwd.clone()),
                            read_only: true,
                        }),
                        call: call.clone(),
                        agent: inside.clone(),
                        cli_session: r.cli_session_id.clone(),
                    };
                    let raised = Raised {
                        pending: pending.id,
                        agent: inside.clone(),
                        question: true,
                        call,
                    };
                    // What shows again once an ask in front of it ends: only
                    // its dialog answers it then, as its hold has no sender.
                    if inside.is_none() {
                        let shown = PendingApproval {
                            answerable: false,
                            ..pending.clone()
                        };
                        l.open_question = Some((shown, raised.clone()));
                    }
                    l.held = Some(raised);
                    if hold.is_some() {
                        held = Some(pending.id);
                    }
                    l.pending = Some(pending);
                    l.answer = held.is_some().then_some(tx);
                });
                let Some(pending) = held else {
                    return answer();
                };
                return match tokio::time::timeout(claude::DIALOG_HOLD, rx).await {
                    Ok(Ok(answered)) => answered,
                    // Not answered in time: its dialog asks the person.
                    _ => {
                        self.release_dialog(id, pending);
                        claude::ask_in_terminal()
                    }
                };
            }
            Hook::ToolEnd {
                id: call,
                interrupt,
                failed,
            } => {
                if let Some(failed) = &failed {
                    self.breaker_failed(id, failed);
                }
                // Esc ended the main thread's turn (in a dialog or not): what
                // waited for its next call goes in at the idle, never into a
                // call the person stopped.
                let esc = interrupt && inside.is_none();
                let skip = self.0.state.lock().live.get(&id).is_some_and(|l| {
                    // Another call ended (one run beside it, or another
                    // thread's): what was asked waits on, but not past Esc,
                    // which ends the turn. An interrupted call with nothing
                    // waiting says nothing of the session: it isn't working
                    // on.
                    let esc = interrupt && inside.is_none();
                    (!esc && l.holds_against(inside.as_deref(), call.as_deref()))
                        || (interrupt && l.pending.is_none())
                });
                if skip {
                    if esc {
                        self.steers_stopped(id);
                    }
                    return answer();
                }
                self.change(id, |r, l| {
                    r.state = match (interrupt, &inside) {
                        // Esc ended the main thread's turn: no Stop follows.
                        (true, None) => SessionState::Done,
                        _ => SessionState::Working,
                    };
                    if let Some(l) = l {
                        l.current_tool = None;
                        // A tool ran: the turn got past what it was refused.
                        if inside.is_none() {
                            asking::went_on(&mut l.denials, true);
                        }
                        let esc = interrupt && inside.is_none();
                        let ends_question = inside.is_none()
                            && l.open_question.as_ref().is_some_and(|(_, h)| {
                                call.is_none() || h.call.is_none() || h.call == call
                            });
                        if ends_question || esc {
                            l.open_question = None;
                        }
                        if esc {
                            // What shows behind is shown below.
                            let _ = l.turn_over();
                        }
                        // What showed ended: what waits behind it (another
                        // ask, the main thread's question) shows next.
                        l.ask_ended();
                        if l.pending.is_some() {
                            r.state = SessionState::Blocked;
                        }
                    }
                });
                if esc {
                    self.steers_released(id);
                }
                self.spend_read_while_working(id);
                let event = match (failed.is_some(), interrupt) {
                    (false, false) => "PostToolUse",
                    _ => "PostToolUseFailure",
                };
                // What waits for this tool call's result goes with it.
                if !esc {
                    if let Some(said) = self.steers_take(id, event, inside.is_none()).await {
                        return said;
                    }
                }
            }
            Hook::NeedsInput(message) => self.change(id, |r, l| {
                if let Some(l) = l.filter(|l| l.pending.is_none()) {
                    r.state = SessionState::Blocked;
                    // What it asks, whole, where Desk can tell which call it
                    // is: Claude Code's notice says only "Claude needs your
                    // permission", and its boss judges the command.
                    let asked = l.dialog_call(&inside).map(|f| {
                        let (label, said) = claude::tool_summary(&f.tool, Some(&f.input));
                        let shown = match said.is_empty() {
                            true => label,
                            false => format!("{label}: {said}"),
                        };
                        (
                            format!("{message} ({shown})"),
                            crate::model::Request {
                                tool: f.tool.clone(),
                                input: f.input.clone(),
                                cwd: Some(r.cwd.clone()),
                                read_only: false,
                            },
                        )
                    });
                    // How it ends stays as for any dialog: no call is named.
                    let (detail, request) = match asked {
                        Some((d, req)) => (d, Some(req)),
                        None => (message, None),
                    };
                    let pending = PendingApproval {
                        id: Uuid::new_v4(),
                        tool: "Input".into(),
                        detail,
                        since: Utc::now(),
                        answerable: false,
                        choices: Vec::new(),
                        why: None,
                        options: None,
                        request,
                        call: None,
                        agent: inside.clone(),
                        cli_session: r.cli_session_id.clone(),
                    };
                    l.held = Some(Raised {
                        pending: pending.id,
                        agent: inside.clone(),
                        question: false,
                        call: None,
                    });
                    l.pending = Some(pending);
                }
            }),
            // Back at its prompt, nothing on screen: a question it asked was
            // turned down (Esc fires no hook of its own).
            Hook::AtPrompt => {
                // Read as working with nothing running or waiting on a
                // dialog (a question it asked ends here), it is at its
                // prompt: Esc ended the turn as it wrote (no hook says so),
                // and what Desk kept through it goes in now.
                let over = {
                    let st = self.0.state.lock();
                    st.records
                        .get(&id)
                        .is_some_and(|r| r.state == SessionState::Working)
                        && st
                            .live
                            .get(&id)
                            .is_some_and(|l| l.pending.is_none() && l.current_tool.is_none())
                };
                self.change(id, |r, l| {
                    if let Some(l) = l.filter(|l| l.open_question.is_some()) {
                        l.end_question();
                        if l.pending.is_none() && r.state == SessionState::Blocked {
                            r.state = SessionState::Done;
                        }
                    }
                });
                if over {
                    self.steers_stopped(id);
                }
            }
            Hook::InputAnswered => self.change(id, |r, l| {
                if let Some(l) = l {
                    if l.pending.as_ref().is_some_and(|p| p.tool == "Input") {
                        // What waits behind it shows next.
                        l.ask_ended();
                        r.state = match l.pending {
                            Some(_) => SessionState::Blocked,
                            None => SessionState::Working,
                        };
                    }
                }
            }),
            Hook::Woken => {
                self.breaker_turn(id, false);
                {
                    let mut st = self.0.state.lock();
                    st.turn_failures.remove(&id);
                    st.turns_began.insert(id, Utc::now());
                }
                self.change(id, |r, l| {
                    r.state = SessionState::Working;
                    if let Some(l) = l {
                        l.main_ask_over();
                        l.open_question = None;
                        // A running sub-agent's ask waits on.
                        if l.turn_over() {
                            r.state = SessionState::Blocked;
                        }
                        l.denials.clear();
                        l.reading = None;
                        r.asked = None;
                    }
                })
            }
            Hook::SubagentStart(agent) => self.change(id, |_, l| {
                if let Some(l) = l {
                    l.background = std::mem::take(&mut l.background).started(
                        &agent,
                        TaskKind::Agent,
                        Utc::now(),
                    );
                }
            }),
            Hook::SubagentStop(agent) => self.change(id, |r, l| {
                if let Some(l) = l {
                    // What it asked and ran is over with it.
                    let asked = l.pending.is_some();
                    l.agent_ended(&agent);
                    if asked {
                        r.state = match l.pending {
                            Some(_) => SessionState::Blocked,
                            None if r.state == SessionState::Blocked => SessionState::Working,
                            None => r.state,
                        };
                    }
                    let before = l.background.count();
                    l.background = std::mem::take(&mut l.background).ended(&agent, Utc::now());
                    // Claude Code goes on by itself once the last of it ends;
                    // its next Stop says whether the turn is done.
                    if matches!(r.state, SessionState::Done | SessionState::Asking)
                        && before > 0
                        && l.background.count() == 0
                    {
                        r.state = SessionState::Working;
                        r.asked = None;
                    }
                }
            }),
            Hook::Stop {
                transcript,
                reply,
                background,
            } => {
                self.turn_ended(id, transcript, reply, background, None)
                    .await
            }
            // A sub-agent's own failure isn't its session's turn ending: the
            // main thread's StopFailure follows if it ends the turn.
            // One turned away for the account itself is its login's
            // refusal all the same.
            Hook::StopFailure { failure, reply, .. } if inside.is_some() => {
                if failure.refused() {
                    let raw = {
                        let st = self.0.state.lock();
                        st.records
                            .contains_key(&id)
                            .then(|| Self::raw_running(&st, id))
                    };
                    if let Some(raw) = raw {
                        self.session_refused(
                            id,
                            &raw,
                            crate::limit::refusal_reason(reply.as_deref()),
                        );
                    }
                }
            }
            Hook::StopFailure {
                transcript,
                reply,
                failure,
                background,
            } => {
                self.turn_ended(id, transcript, reply, background, Some(failure))
                    .await
            }
            // Its record is kept before Claude Code compacts it; the hook is
            // answered at once.
            Hook::PreCompact => self.spend_read_soon(id),
            Hook::SessionEnd => {
                // Nothing it asked stands once it has ended.
                self.change(id, |_, l| {
                    if let Some(l) = l {
                        l.ended = true;
                        l.pending = None;
                        l.held = None;
                        l.answer = None;
                        l.open_question = None;
                        l.behind.clear();
                        l.flights.clear();
                    }
                });
                self.spend_read_ending(id);
            }
            Hook::Permission {
                tool,
                detail,
                request,
            } => {
                return self
                    .await_permission(id, tool, detail, Some(request), inside)
                    .await
            }
            Hook::Usage(limits) => self.report_usage(limits, Some(id)),
            Hook::SignedIn => self.signed_in_inside(id).await,
            Hook::Other => {}
        }
        answer()
    }

    /// Ends session `id`'s shown ask if the transcript has its call's
    /// result (it was answered, or turned down, in the terminal), unless
    /// `next` is that call or Desk holds its hook open.
    async fn end_if_answered(&self, id: Uuid, next: Option<&str>) {
        let shown = {
            let st = self.0.state.lock();
            let call = st
                .live
                .get(&id)
                .filter(|l| l.answer.is_none())
                .and_then(|l| l.holder()?.call.clone())
                .filter(|c| Some(c.as_str()) != next);
            call.zip(st.records.get(&id).and_then(|r| r.transcript.clone()))
        };
        let Some((call, path)) = shown else { return };
        let calls = HashSet::from([call.clone()]);
        let ended = tokio::task::spawn_blocking(move || {
            transcript::results_among(Path::new(&path), &calls).unwrap_or_default()
        })
        .await
        .unwrap_or_default();
        if !ended.contains(&call) {
            return;
        }
        self.change(id, |r, l| {
            let Some(l) = l else { return };
            l.landed(&call);
            if l.holder()
                .is_some_and(|h| h.call.as_deref() == Some(call.as_str()))
            {
                l.ask_ended();
                r.state = match l.pending {
                    Some(_) => SessionState::Blocked,
                    None => SessionState::Working,
                };
            }
        });
    }

    /// The person typed `p` into `id` themselves: the bosses that hear of
    /// it do with the change it starts.
    fn person_typed(&self, id: Uuid, p: &str) {
        self.0.state.lock().person_said.insert(id, p.to_string());
    }

    /// A turn started on `p`: the person's own words when `person`.
    fn prompted(&self, id: Uuid, p: String, person: bool) {
        self.line_turn_started(id);
        {
            // Asked again: how its last turn failed is behind it.
            let mut st = self.0.state.lock();
            st.turn_failures.remove(&id);
            st.turns_began.insert(id, Utc::now());
        }
        self.change(id, |r, l| {
            r.state = SessionState::Working;
            // What Desk said of a restart first is not what was asked.
            if let Some(asked) = CutOff::asked(&p) {
                r.last_prompt = Some(asked.to_string());
            }
            r.restore_offer = false;
            if let Some(l) = l {
                l.main_ask_over();
                l.open_question = None;
                // A running sub-agent's ask waits on.
                if l.turn_over() {
                    r.state = SessionState::Blocked;
                }
                if person {
                    l.prompts += 1;
                }
                l.denials.clear();
                l.reading = None;
                r.asked = None;
                l.interrupted = false;
            }
        })
    }

    /// The hub's crew, to read replies with, while it is there.
    pub(super) fn reader(&self) -> Option<Arc<dyn crew::Crew>> {
        self.0.reader.lock().as_ref().and_then(Weak::upgrade)
    }

    /// Has the hub's model read the reply turn end `end` left, which the
    /// rules couldn't tell about, for up to [`READ_LATER`]. A yes moves the
    /// session to asking, if it is still done on that turn (nobody has
    /// spoken, and it hasn't worked or ended again since); anything else
    /// leaves it done.
    /// A Claude Code session's turn ended: by itself (`Stop`), or on an API
    /// error (`StopFailure`, with how it failed). Either way it is done and
    /// nothing it waited on still waits; a turn that failed asks nothing.
    async fn turn_ended(
        &self,
        id: Uuid,
        transcript: Option<String>,
        reply: Option<String>,
        background: Option<Vec<Reported>>,
        failure: Option<crate::limit::TurnFailure>,
    ) {
        let failed = failure.is_some();
        let path = transcript.or_else(|| self.record(id).ok().and_then(|r| r.transcript));
        // The hook fires before the transcript has the reply, so the
        // transcript is only a fallback for older CLIs. A failure's words
        // are its hook's: the transcript's last reply is an older turn's.
        let said = match (reply, path.clone()) {
            (Some(r), _) => Some(r),
            (None, _) if failed => None,
            (None, Some(p)) => tokio::task::spawn_blocking(move || {
                transcript::read_tail(Path::new(&p))
                    .ok()
                    .and_then(|t| t.said)
            })
            .await
            .ok()
            .flatten(),
            (None, None) => None,
        };
        let (heard, prompts) = {
            let st = self.0.state.lock();
            st.live
                .get(&id)
                .map_or((Vec::new(), 0), |l| (l.denials.clone(), l.prompts))
        };
        // The refusals its hooks didn't report (an older plugin, an older
        // CLI) are in the transcript.
        let denials = match (heard.is_empty() && !failed, path.clone()) {
            (true, Some(p)) => tokio::task::spawn_blocking(move || {
                transcript::denials(Path::new(&p)).unwrap_or_default()
            })
            .await
            .unwrap_or_default(),
            _ => heard,
        };
        let (asked, unsure) = match failed {
            true => (None, false),
            false => asked_at_end(&denials, said.as_deref()),
        };
        let said_whole = said.clone().filter(|_| unsure);
        // It ended well: a call on its sign-in succeeded, so a stop on that
        // sign-in from before is over.
        let ended_well = !failed;
        let reader = unsure.then(|| self.reader()).flatten();
        let running = self.running_now(id).await;
        let found = self.0.state.lock().sight.get(&id).map(|s| s.found.clone());
        let unseen = self.shell_unseen();
        // A refusal whose words aren't the plan's, on an account whose
        // readings show a window full: the plan's limit after all.
        let failure = failure.map(|f| self.cross_checked(id, f));
        let limit = failure.as_ref().and_then(|f| f.limit()).cloned();
        // Turned away for the account itself: why, in plain words.
        let refusal = failure
            .as_ref()
            .filter(|f| f.refused())
            .map(|_| crate::limit::refusal_reason(said.as_deref()));
        // A rate limit's transcript line decides what it was.
        let rate_limit = match &failure {
            Some(crate::limit::TurnFailure::Limit(_)) => true,
            Some(crate::limit::TurnFailure::Failed(e)) => e == "rate_limit",
            None => false,
        };
        let background_known = background.as_ref().is_some_and(|b| !b.is_empty());
        let pending_verdict = matches!(&failure, Some(crate::limit::TurnFailure::Failed(e)) if e == "rate_limit")
            && path.is_some();
        {
            let mut st = self.0.state.lock();
            st.limit_marks.remove(&id);
            // Its first turn after a restart that stopped work of its own
            // ended, finished or not: it has looked at that, and is what it
            // says now.
            st.restarted.remove(&id);
            if pending_verdict {
                st.verdict_pending.insert(id);
            } else {
                st.verdict_pending.remove(&id);
            }
            match failure {
                Some(f) => st.turn_failures.insert(id, f),
                None => st.turn_failures.remove(&id),
            };
        }
        let mut read = None;
        // The credential it stopped on, before any switch moves it.
        let on = {
            let st = self.0.state.lock();
            st.records
                .contains_key(&id)
                .then(|| Self::raw_stopped(&st, id))
        };
        let heard = said
            .as_deref()
            .and_then(|reply| self.reply_heard(id, Some(reply), None));
        self.change(id, |r, mut l| {
            // The person spoke while it was read: that answers it.
            let asked = asked.filter(|_| l.as_ref().is_some_and(|l| l.prompts == prompts));
            r.state = match asked {
                Some(_) => SessionState::Asking,
                None => SessionState::Done,
            };
            if let Some(l) = l.as_deref_mut() {
                l.ends += 1;
                l.ended_at = Some(Utc::now());
                l.reading = reader.as_ref().map(|_| l.ends);
                read = l.reading;
            }
            r.transcript = path.clone().or(r.transcript.take());
            if let Some(kept) = heard {
                r.last_reply = Some(kept);
            }
            r.asked = asked;
            if let Some(l) = l {
                l.current_tool = None;
                l.main_ask_over();
                l.open_question = None;
                // A running sub-agent's ask waits on: the turn is over, the
                // session's wait on the person isn't.
                if l.turn_over() {
                    r.state = SessionState::Blocked;
                }
                l.denials.clear();
                let now = Utc::now();
                l.background = match (failed, background) {
                    // A failure says nothing of what it left running: what
                    // was known is kept, and looked at again.
                    (true, None) => std::mem::take(&mut l.background),
                    (_, background) => std::mem::take(&mut l.background).reported(background, now),
                }
                .looked_if(running, found.as_ref(), now, unseen);
            }
        });
        if let (Some(reader), Some(end), Some(reply)) = (reader, read, said_whole) {
            self.read_later(id, end, reader, reply);
        }
        // A `/login` inside it whose `auth_success` went unheard. Only once
        // that is known is the success marked, on the sign-in it ran on, as
        // of the last reply its transcript has (never later than the call
        // that made it: another session's refusal since stands).
        if let Some(p) = path.clone() {
            let desk = self.clone();
            tokio::spawn(async move {
                let read = |p: String| async move {
                    tokio::task::spawn_blocking(move || {
                        transcript::read_tail(Path::new(&p))
                            .ok()
                            .map(|t| (t.last_login, t.ok_at, t.model))
                    })
                    .await
                    .ok()
                    .flatten()
                    .unwrap_or_default()
                };
                let (login, mut ok_at, mut model) = read(p.clone()).await;
                desk.login_in_transcript(id, login).await;
                // The hook fires before Claude Code writes the reply: its
                // line is waited for a little, else the last one before it
                // stands (the safe side: it clears only older stops).
                if ended_well {
                    for wait in [250, 1000, 3000] {
                        tokio::time::sleep(Duration::from_millis(wait)).await;
                        let (_, later, ran) = read(p.clone()).await;
                        model = ran;
                        if later > ok_at {
                            ok_at = later;
                            break;
                        }
                    }
                }
                desk.model_heard(id, model);
                if let Some(ok) = ok_at.filter(|_| ended_well) {
                    let raw = {
                        let st = desk.0.state.lock();
                        // Still read for a `/login` inside it: which sign-in
                        // it ran on isn't known yet.
                        (!st.scan_pending.contains(&id) && st.records.contains_key(&id))
                            .then(|| Self::raw_running(&st, id))
                    };
                    if let Some(raw) = raw {
                        desk.ok_seen(&raw, ok);
                    }
                }
            });
        }
        if let Some(on) = on {
            if let Some(hit) = &limit {
                // On its limit: the account is full now, whatever it left
                // running (a turn waiting on background work isn't over to
                // the Floor, but it is to its account).
                Self::mark_session_hit(&mut self.0.state.lock(), id, &on, Some(hit));
                let desk = self.clone();
                tokio::spawn(async move { desk.accounts_moved().await });
            }
            // A switch that waited for its turn: over on the limit, whatever
            // still runs; over on another failure once nothing does. A rate
            // limit waits for its transcript's word ([`Self::failure_known`]).
            if let Some(reason) = refusal {
                // Its login can't serve: what runs on it moves.
                self.session_refused(id, &on, reason);
            }
            let waiting = background_known || self.view(id).is_ok_and(|v| v.waiting_on() > 0);
            let other_failure = failed && !rate_limit && !waiting;
            if limit.is_some() || refusal.is_some() || other_failure {
                self.drive_waiting_switch(id);
            }
            if let (true, Some(p)) = (rate_limit, path) {
                self.failure_read_later(id, on, PathBuf::from(p));
            }
        }
        // The turn's calls are in its transcript now.
        self.spend_read_ending(id);
        self.breaker_settled(id);
        self.tell_kept_cut_off(id);
    }

    /// What a restart of `id` stopped and couldn't tell it first (a hold of
    /// its breaker, a slash command typed first): told now, between turns,
    /// once nothing holds it. It starts a turn: while a login is held for a
    /// model, who the CLI is signed in as and which model it runs on are read
    /// again first.
    fn tell_kept_cut_off(&self, id: Uuid) {
        let kept = self.0.state.lock().cut_off.contains_key(&id);
        let due = |(engine, side)| self.own_read_due(None, engine, side);
        let read = self.turn_on(id).is_some_and(due);
        if !kept || (!read && self.model_to_read(id, None).is_none()) {
            return self.tell_cut_off_now(id);
        }
        let desk = self.clone();
        tokio::spawn(async move {
            desk.own_read_first_in(id, None).await;
            desk.hear_model(id, None).await;
            desk.tell_cut_off_now(id);
        });
    }

    /// [`Self::tell_kept_cut_off`], going by the model last heard.
    fn tell_cut_off_now(&self, id: Uuid) {
        let cut = {
            let mut st = self.0.state.lock();
            // Between turns, asking no one (nor being read for whether it
            // asks), and not stopped on a limit: typed in, it would answer
            // that, or fail at once.
            let between = st.records.get(&id).is_some_and(|r| {
                matches!(r.state, SessionState::Done | SessionState::Idle) && r.asked.is_none()
            });
            let read = st.live.get(&id).is_some_and(|l| l.reading.is_none());
            if !between || !read || st.turn_failures.contains_key(&id) {
                return;
            }
            let Some(cut) = st.cut_off.remove(&id) else {
                return;
            };
            cut
        };
        let stopped_at = cut.at.unwrap_or_else(Utc::now);
        let at = stopped_at
            .with_timezone(&self.timezone())
            .format("%H:%M")
            .to_string();
        match self.type_prompt(id, &cut.note(&at), None) {
            Ok(_) => {
                let on = crate::model::Restarted {
                    at: stopped_at,
                    stopped: u32::try_from(cut.count).unwrap_or(u32::MAX),
                };
                self.0.state.lock().restarted.insert(id, (on, cut));
            }
            Err(e) => {
                tracing::debug!(session = %id, error = %e, "what a restart stopped waits to be told");
                self.0.state.lock().cut_off.insert(id, cut);
            }
        }
    }

    /// A switch of account session `id` waits on, carried out now.
    fn drive_waiting_switch(&self, id: Uuid) {
        if !self.0.state.lock().switches.contains_key(&id) {
            return;
        }
        let desk = self.clone();
        tokio::spawn(async move {
            if let Err(e) = desk.drive_switch(id, None).await {
                tracing::warn!(session = %id, error = %e, "couldn't move a session to its account");
            }
        });
    }

    /// `account` stopped on its plan's limit now: full until `hit` says it
    /// resets, else until a reading says it has room.
    ///
    /// Session `id` stopped it: while its transcript is still read for a
    /// `/login` inside it, the stop waits (`None`) to be marked on the
    /// sign-in it ran on.
    fn mark_hit(
        st: &mut State,
        id: Uuid,
        raw: &identities::Raw,
        hit: Option<&crate::limit::LimitHit>,
        now: DateTime<Utc>,
    ) -> Option<DateTime<Utc>> {
        if st.scan_pending.contains(&id) {
            identities::Waiting::Hit(id, hit.cloned(), now).wait(st);
            return None;
        }
        let (raw, held) = &Self::stopped_on(st, id, raw);
        // It can't go on there, whatever the person said yes to.
        Self::yes_spent(st, id, held);
        // The plan's own window fills the account, and extra usage spent says
        // one is full. A model's weekly window holds that model alone.
        let mut crossed = None;
        match hit.map(|h| h.reach()) {
            Some(crate::limit::Reach::Credit) => {
                // Extra usage is spent only once a window of the plan's own
                // is too: the one last read at 100%, until it resets; else
                // one not known, with no reset said. Never until the
                // credit's own reset (the month's).
                let standing = match Self::side_of_raw(st, raw) {
                    Some(side) => Self::standing_of(st, side),
                    None => Self::standing_mut(st, raw).clone(),
                };
                let full = standing.plan_window_full(now);
                // Not when the plan is known to have room: then it says
                // nothing of the plan, and holds nothing.
                if full.is_none() && standing.plan_has_room(st.turns_began.get(&id).copied()) {
                    tracing::info!(session = %id, "a session stopped on extra usage while its plan has room; the account isn't full");
                    return None;
                }
                tracing::info!(session = %id, window = ?full.and_then(|f| f.minutes), "a session stopped on extra usage: the account is at its plan's limit");
                crossed = Some(crate::limit::LimitHit {
                    window: full.map(|f| match f.minutes {
                        Some(300) => "five_hour".into(),
                        _ => "seven_day".into(),
                    }),
                    resets_at: full.and_then(|f| f.until),
                    at: hit.and_then(|h| h.at),
                    model: None,
                });
            }
            Some(crate::limit::Reach::Model(model)) => {
                // The plan has room for the others: that model alone is held.
                let kept = hit.is_some_and(|hit| Self::hold_model(st, held, hit, model, now));
                tracing::info!(session = %id, %model, kept, "a session stopped on one model's limit; the account isn't full");
                return None;
            }
            _ => {}
        }
        let hit = crossed.as_ref().or(hit);
        // When it was refused: as its transcript line says when read from
        // one (a line read again after a restart is as old as it is), else
        // now.
        let at = hit
            .and_then(|h| h.at)
            .filter(|at| *at <= now)
            .unwrap_or(now);
        let side = Self::side_of_raw(st, raw).map(|side| Self::standing_of(st, side));
        let standing = Self::standing_mut(st, raw);
        // From before the account was last signed in, or before a call on
        // it last succeeded: that limit is over, it locks nothing.
        if !standing.counts(at) || side.is_some_and(|s| !s.counts(at)) {
            tracing::info!(session = %id, %at, "a refusal from before the account's last sign-in or success: it is over");
            return None;
        }
        // A later stop already kept stands.
        if standing.hit_at.is_some_and(|kept| kept > at) {
            return None;
        }
        standing.hit_at = Some(at);
        standing.hit_until = hit
            .and_then(|h| h.resets_at)
            .or(standing.hit_until.filter(|u| *u > now));
        standing.hit_window = hit.and_then(|h| h.minutes());
        Self::wrote_hit(st, raw, identities::Writer::Session(id));
        Some(at)
    }

    /// Holds `raw` for `model` alone, as `hit` stopped it: until the reset it
    /// said, else until tried again, and a model that needs usage credits
    /// for as long as any window lasts. The rule the hub's own calls go by.
    /// Whether that is news.
    fn hold_model(
        st: &mut State,
        raw: &identities::Raw,
        hit: &crate::limit::LimitHit,
        model: &str,
        now: DateTime<Utc>,
    ) -> bool {
        let at = hit.at.filter(|at| *at <= now).unwrap_or(now);
        // The window is the plan's or none: the message asked for credits.
        let by_window = matches!(
            model_limit::stop_reach(hit.window.as_deref(), Some(model)),
            crate::limit::Reach::Model(_)
        );
        let reset = hit.resets_at.filter(|reset| by_window && *reset > at);
        let unsaid = match by_window {
            true => at + MODEL_TRIED_AGAIN,
            false => at + model_limit::CREDITS_HOLD,
        };
        let hold = ModelHold {
            model: model.to_string(),
            window: hit.window.clone().filter(|_| by_window),
            until: reset.unwrap_or(unsaid),
            said: reset.is_some(),
            at,
            over_at: None,
        };
        model_limit::keep_hold(&mut Self::standing_mut(st, raw).model_holds, hold, now)
    }

    /// A call on `raw` succeeded at `at` (a session's turn ended well): a
    /// stop on its limit from before is over. `None` when nothing new was
    /// learned; else whether it ended a stop, on the side `raw` counts for
    /// (its account, when the CLI's sign-in is one).
    fn mark_ok(st: &mut State, raw: &identities::Raw, at: DateTime<Utc>) -> Option<bool> {
        let at = at.min(Utc::now());
        if Self::standing_mut(st, raw).ok_at.is_some_and(|ok| ok >= at) {
            return None;
        }
        let side = Self::side_of_raw(st, raw);
        let full = |st: &State| {
            side.is_some_and(|side| Self::standing_of(st, side).full(Utc::now()).is_some())
        };
        let was = full(st);
        Self::standing_mut(st, raw).ok_at = Some(at);
        Some(was && !full(st))
    }

    /// [`Self::mark_ok`], then kept, and the accounts told when it ended a
    /// stop.
    fn ok_seen(&self, raw: &identities::Raw, at: DateTime<Utc>) {
        // A login turned away before a call on it served serves again.
        if let identities::Raw::Account(account) = raw {
            let over = {
                let mut st = self.0.state.lock();
                let over = st.refused.get(account).is_some_and(|r| r.at < at);
                if over {
                    st.refused.remove(account);
                }
                over
            };
            if over {
                tracing::info!(%account, "a login the provider turned away served a session again");
                self.forget_told(*account);
                self.announce_accounts();
            }
        }
        let Some(ended) = Self::mark_ok(&mut self.0.state.lock(), raw, at) else {
            return;
        };
        self.keep_standing();
        if ended {
            tracing::info!(%at, "a call succeeded on an account that was stopped: it has room again");
            let desk = self.clone();
            tokio::spawn(async move { desk.accounts_moved().await });
        }
    }

    /// Session `id`'s turn stopped `account` on its limit now; kept as the
    /// session's own mark.
    fn mark_session_hit(
        st: &mut State,
        id: Uuid,
        raw: &identities::Raw,
        hit: Option<&crate::limit::LimitHit>,
    ) {
        Self::mark_session_hit_at(st, id, raw, hit, Utc::now());
    }

    /// [`Self::mark_session_hit`], of a stop at `now`.
    fn mark_session_hit_at(
        st: &mut State,
        id: Uuid,
        raw: &identities::Raw,
        hit: Option<&crate::limit::LimitHit>,
        now: DateTime<Utc>,
    ) {
        let (plan, held) = Self::stopped_on(st, id, raw);
        let s = Self::standing_mut(st, &plan);
        let before = (s.hit_at, s.hit_until, s.hit_window);
        let holds = Self::standing_mut(st, &held).model_holds.clone();
        let marked = Self::mark_hit(st, id, raw, hit, now);
        let made = Self::standing_mut(st, &held)
            .model_holds
            .iter()
            .find(|h| marked.is_none() && !holds.contains(h))
            .cloned();
        let Some(at) = marked.or(made.as_ref().map(|h| h.at)) else {
            return;
        };
        let model = made.map(|made| {
            let was = holds.into_iter().find(|h| h.model == made.model);
            (made, was)
        });
        let side = if model.is_some() { held } else { plan };
        st.limit_marks.insert(
            id,
            LimitMark {
                side,
                at,
                before,
                model,
            },
        );
    }

    /// A refusal of `error` "rate_limit" whose words weren't the plan's, on
    /// an account whose last reading has a window full: its limit.
    fn cross_checked(
        &self,
        id: Uuid,
        failure: crate::limit::TurnFailure,
    ) -> crate::limit::TurnFailure {
        use crate::limit::{LimitHit, TurnFailure};
        let TurnFailure::Failed(error) = &failure else {
            return failure;
        };
        if error != "rate_limit" {
            return failure;
        }
        let st = self.0.state.lock();
        let now = Utc::now();
        let full = Self::side_of_session(&st, id)
            .map(|side| Self::standing_of(&st, side))
            .and_then(|s| {
                s.windows
                    .iter()
                    .filter(|w| w.used_percent >= 100.0 && w.resets_at.is_some_and(|r| r > now))
                    .filter_map(|w| w.resets_at)
                    .max()
            });
        match full {
            Some(resets_at) => TurnFailure::Limit(LimitHit {
                window: None,
                resets_at: Some(resets_at),
                at: None,
                model: None,
            }),
            None => failure,
        }
    }

    /// What a rate limit really was, and, for the plan's own, which window
    /// and when it resets: Claude Code writes that line to the transcript
    /// only after its `StopFailure`, so it is read again a little later.
    fn failure_read_later(&self, id: Uuid, account: identities::Raw, path: PathBuf) {
        let desk = self.clone();
        tokio::spawn(async move {
            for wait in [250, 1000, 3000, 8000] {
                tokio::time::sleep(Duration::from_millis(wait)).await;
                let p = path.clone();
                let said = tokio::task::spawn_blocking(move || transcript::read_tail(&p).ok())
                    .await
                    .ok()
                    .flatten();
                if let Some(tail) = &said {
                    desk.model_heard(id, tail.model);
                }
                let Some(said) = said.and_then(|t| t.failure) else {
                    continue;
                };
                desk.failure_known(id, account.clone(), said);
                return;
            }
            // Nothing said: as the hook said it.
            if desk.0.state.lock().verdict_pending.remove(&id) {
                desk.drive_waiting_switch(id);
            }
        });
    }

    /// The model session `id` last ran on, as its transcript just said.
    fn model_heard(&self, id: Uuid, model: transcript::LastModel) {
        let news = {
            let mut st = self.0.state.lock();
            model != transcript::LastModel::Unsaid
                && st.records.contains_key(&id)
                && st.last_models.insert(id, model) != Some(model)
        };
        // On another than its login is held for: what waited for that goes in.
        if news {
            self.tell_model_held(Some(id));
            self.held_words_go_to(id);
        }
    }

    /// Reads which model each Claude Code session here last ran on, after a
    /// start: until then what it runs on isn't known.
    async fn read_last_models(&self) {
        let ids: Vec<Uuid> = self.0.state.lock().records.keys().copied().collect();
        for id in ids {
            self.read_last_model(id).await;
        }
    }

    /// Reads which model session `id` last ran on, where it wasn't heard yet.
    async fn read_last_model(&self, id: Uuid) {
        let unheard = |desk: &Self| !desk.0.state.lock().last_models.contains_key(&id);
        let path = self
            .record(id)
            .ok()
            .filter(|r| r.engine == Engine::Claude)
            .and_then(|r| r.transcript);
        let Some(path) = path.filter(|_| unheard(self)) else {
            return;
        };
        let read =
            tokio::task::spawn_blocking(move || transcript::read_tail(Path::new(&path)).ok())
                .await
                .ok()
                .flatten();
        // One heard meanwhile stands: it is newer.
        if let Some(tail) = read.filter(|_| unheard(self)) {
            self.model_heard(id, tail.model);
        }
    }

    /// Reads again which model session `id` last ran on, while the login it
    /// runs on, or `to` it would, is held for one: asked just before a turn
    /// there is let start. A `/model` typed between turns is said by its
    /// transcript alone, and after a start nothing was heard yet.
    pub async fn hear_model(&self, id: Uuid, to: Option<Option<Uuid>>) {
        let Some((path, before)) = self.model_to_read(id, to) else {
            return;
        };
        let read =
            tokio::task::spawn_blocking(move || transcript::read_tail(Path::new(&path)).ok())
                .await
                .ok()
                .flatten();
        // One heard meanwhile stands: it is newer.
        let stands = self.0.state.lock().last_models.get(&id).copied() != before;
        if let Some(tail) = read.filter(|_| !stands) {
            self.model_heard(id, tail.model);
        }
    }

    /// The transcript [`Self::hear_model`] is to read, and what was last heard
    /// of the model; none while no login it asks about is held for one.
    fn model_to_read(
        &self,
        id: Uuid,
        to: Option<Option<Uuid>>,
    ) -> Option<(String, Option<transcript::LastModel>)> {
        let st = self.0.state.lock();
        let r = st.records.get(&id).filter(|r| r.engine == Engine::Claude)?;
        let now = Utc::now();
        let ons = [
            Some(Self::on_session(&st, id)),
            Some(Self::on_login(&st, r.account)),
            to.map(|to| Self::on_login(&st, to)),
            // Signed in again inside, it may be on the one there is now.
            Self::running_on(&st, id)
                .is_none()
                .then(|| Self::on_login(&st, None)),
        ];
        let held = ons
            .into_iter()
            .flatten()
            .any(|on| Self::model_hold_on(&st, on, now, |_| true).is_some());
        let path = r.transcript.clone().filter(|_| held)?;
        Some((path, st.last_models.get(&id).copied()))
    }

    /// Takes back the stop session `id` marked on its account, when it was
    /// the account's last: back to what the stop before it said.
    fn undo_mark(st: &mut State, id: Uuid) {
        if let Some(mark) = st.limit_marks.remove(&id) {
            let s = Self::standing_mut(st, &mark.side);
            if let Some((made, was)) = mark.model {
                // As it was, unless something newer was kept over it.
                if let Some(i) = s.model_holds.iter().position(|h| *h == made) {
                    s.model_holds.remove(i);
                    s.model_holds.extend(was);
                }
                return;
            }
            if s.hit_at == Some(mark.at) {
                (s.hit_at, s.hit_until, s.hit_window) = mark.before;
                if let Some(by) = st.written_by.get_mut(&mark.side) {
                    by.hit = None;
                }
            }
        }
    }

    /// What the transcript said of the API error session `id`'s turn ended
    /// on, on `account`; it decides over the hook's words. The plan's limit
    /// makes the account full until its reset, though the words didn't say
    /// so; a refusal that isn't the plan's undoes a limit read from words.
    pub(super) fn failure_known(
        &self,
        id: Uuid,
        account: identities::Raw,
        said: crate::limit::TurnFailure,
    ) {
        use crate::limit::TurnFailure;
        let settled = {
            let mut st = self.0.state.lock();
            let (plan_on, _) = Self::stopped_on(&st, id, &account);
            let pending = st.verdict_pending.remove(&id);
            // Asked again since: the turn it was is behind it, though the
            // account's standing still learns when it resets.
            let current = st.turn_failures.get(&id).cloned();
            match (current, said) {
                (Some(TurnFailure::Limit(was)), TurnFailure::Limit(hit)) => {
                    let plan = crate::limit::Reach::Plan;
                    if hit.reach() == plan && was.reach() == plan {
                        let standing = Self::standing_mut(&mut st, &plan_on);
                        if hit.at.is_none_or(|at| standing.counts(at)) {
                            standing.hit_until = hit.resets_at.or(standing.hit_until);
                            standing.hit_window = hit.minutes().or(standing.hit_window);
                        }
                    } else {
                        // Words read as the plan's; the transcript names a
                        // model's, which fills no account, or extra usage. Or
                        // the words named a model, and it was the plan's.
                        Self::undo_mark(&mut st, id);
                        Self::mark_session_hit(&mut st, id, &account, Some(&hit));
                    }
                    st.turn_failures.insert(id, TurnFailure::Limit(hit));
                    false
                }
                (Some(TurnFailure::Failed(_)), TurnFailure::Limit(hit)) => {
                    tracing::info!(session = %id, "its transcript says the plan's limit ended its turn");
                    Self::mark_session_hit(&mut st, id, &account, Some(&hit));
                    st.turn_failures.insert(id, TurnFailure::Limit(hit));
                    true
                }
                (Some(TurnFailure::Limit(_)), TurnFailure::Failed(error)) => {
                    tracing::info!(session = %id, "its transcript says a refusal that isn't the plan's ended its turn");
                    // Only the stop this session marked: another session's
                    // stop on the same account since stands.
                    Self::undo_mark(&mut st, id);
                    st.turn_failures.insert(id, TurnFailure::Failed(error));
                    true
                }
                (None, TurnFailure::Limit(hit))
                    if matches!(hit.reach(), crate::limit::Reach::Model(_)) =>
                {
                    Self::undo_mark(&mut st, id);
                    Self::mark_session_hit(&mut st, id, &account, Some(&hit));
                    false
                }
                (None, TurnFailure::Limit(hit)) => {
                    let standing = Self::standing_mut(&mut st, &plan_on);
                    if standing.hit_at.is_some()
                        && hit.reach() == crate::limit::Reach::Plan
                        && hit.at.is_none_or(|at| standing.counts(at))
                    {
                        standing.hit_until = hit.resets_at.or(standing.hit_until);
                        standing.hit_window = hit.minutes().or(standing.hit_window);
                    }
                    false
                }
                // A rate limit that wasn't the plan's: its turn is over.
                (Some(TurnFailure::Failed(_)), TurnFailure::Failed(_)) => pending,
                (None, TurnFailure::Failed(_)) => false,
            }
        };
        // Its turn's end is settled: a switch that waited for it goes on
        // (on the limit, with "Continue"), unless work it left still runs
        // and it isn't the limit.
        let limit = matches!(
            self.0.state.lock().turn_failures.get(&id),
            Some(TurnFailure::Limit(_))
        );
        let waiting = self.view(id).is_ok_and(|v| v.waiting_on() > 0);
        if settled && (limit || !waiting) {
            self.drive_waiting_switch(id);
        }
        let desk = self.clone();
        tokio::spawn(async move { desk.accounts_moved().await });
    }

    fn read_later(&self, id: Uuid, end: u64, reader: Arc<dyn crew::Crew>, reply: String) {
        let desk = self.clone();
        let wait = *self.0.read_wait.lock();
        let group = self.group_of_member(&session_item(id));
        tokio::spawn(async move {
            let yes = match tokio::time::timeout(wait, reader.asks(&reply, group.as_deref())).await
            {
                Ok(said) => said == Some(true),
                Err(_) => {
                    tracing::info!(%id, "reading a turn's reply took too long; it is done");
                    false
                }
            };
            drop(reader);
            let still = desk
                .0
                .state
                .lock()
                .live
                .get(&id)
                .is_some_and(|l| l.reading == Some(end));
            if !still {
                return;
            }
            desk.change(id, |r, l| {
                if let Some(l) = l {
                    l.reading = None;
                }
                if yes && r.state == SessionState::Done {
                    r.state = SessionState::Asking;
                    r.asked = Some(Asked::read_by_model(&reply));
                }
            });
            // Read as asking nothing: what a restart stopped goes in now.
            desk.tell_kept_cut_off(id);
        });
    }

    async fn await_permission(
        &self,
        id: Uuid,
        tool: String,
        detail: String,
        request: Option<crate::model::Request>,
        inside: Option<String>,
    ) -> Value {
        let (in_desk, holdable) = self.record(id).map_or((false, false), |r| {
            (
                r.approvals == Approvals::Desk,
                engine::caps(r.engine, r.view).approvals == engine::Answerer::Desk,
            )
        });
        // Its terminal asks it, unless an Act fully boss answers it while the
        // person isn't in control: then Desk holds it for the boss, as in
        // Desk, and lets it go to the terminal only when the boss leaves it
        // to the person or the person takes control. The hub says which
        // sessions a boss answers each sweep (two seconds), and which it
        // looked at: one its last word looked at is settled at once; one it
        // hasn't looked at yet (just started, or Desk just started) waits
        // for its next two words, while any boss is unbound, and no longer.
        // A dialog's own check (a plan's approval, a question's) is its
        // dialog's: answered where its question is, never held here.
        let dialog = request
            .as_ref()
            .is_some_and(|r| claude::question_of(&r.tool, Some(&r.input)).is_some());
        let for_boss = !in_desk && holdable && !dialog && {
            let before = self.answerers_said();
            for _ in 0..25 {
                if self.holds_requests_for_boss(id)
                    || self.answerers_saw(id)
                    || !self.any_boss_unbound()
                    // Two words since: the first may have been read before
                    // the session was there.
                    || self.answerers_said() > before + 1
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            self.holds_requests_for_boss(id)
        };
        let desk_answers = in_desk || for_boss;
        // Which call it asks about, as Claude Code's permission request
        // doesn't say: the one of its thread's running calls it matches.
        let (call, cli_session) = {
            let st = self.0.state.lock();
            (
                st.live.get(&id).and_then(|l| {
                    let r = request.as_ref()?;
                    l.call_asked(&inside, &r.tool, &r.input)
                }),
                st.records.get(&id).and_then(|r| r.cli_session_id.clone()),
            )
        };
        let pending = PendingApproval {
            id: Uuid::new_v4(),
            tool,
            detail,
            since: Utc::now(),
            answerable: desk_answers,
            choices: Vec::new(),
            why: None,
            options: None,
            request,
            call: call.clone(),
            agent: inside.clone(),
            cli_session,
        };
        let (tx, rx) = oneshot::channel();
        self.change(id, |r, l| {
            r.state = SessionState::Blocked;
            if let Some(l) = l {
                let raised = Raised {
                    pending: pending.id,
                    agent: inside,
                    question: false,
                    call,
                };
                let answer = desk_answers.then_some(tx);
                // Another ask shows (not the main thread's question, which
                // a permission shows in front of): this one waits behind
                // it, as the terminal shows one dialog at a time.
                let shown_question = l
                    .open_question
                    .as_ref()
                    .is_some_and(|(q, _)| l.pending.as_ref().is_some_and(|p| p.id == q.id));
                if l.pending.is_some() && !shown_question {
                    l.behind.push(Behind {
                        pending: pending.clone(),
                        raised,
                        answer,
                    });
                } else {
                    l.pending = Some(pending.clone());
                    l.held = Some(raised);
                    l.answer = answer;
                }
            }
        });
        if !desk_answers {
            tracing::info!(session = %id, agent = ?pending.agent, call = ?pending.call, "a request goes to its terminal: its approvals are asked there");
            return claude::ask_in_terminal();
        }
        // Answer a little before Claude Code's own hook timeout, so a slow
        // human falls back to the terminal dialog rather than an error.
        let in_terminal = self
            .0
            .state
            .lock()
            .live
            .get(&id)
            .is_some_and(|l| l.terminal.is_some());
        let wait = if in_terminal {
            terminals::TERMINAL_APPROVAL_WAIT
        } else {
            self.0.opts.approval_timeout
        }
        .saturating_sub(Duration::from_secs(5));
        // Held for a boss, it goes to its terminal should the hub stop
        // saying what it answers (its loop wedged): it looks every few
        // seconds.
        let mut rx = rx;
        let mut lost = 0u32;
        let got = loop {
            let got = if for_boss && !in_desk {
                let end = tokio::time::Instant::now() + wait;
                loop {
                    let next = (tokio::time::Instant::now() + HELD_LOOKS).min(end);
                    match tokio::time::timeout_at(next, &mut rx).await {
                        Ok(r) => break Ok(r),
                        Err(e) if next >= end => break Err(e),
                        Err(_) => {
                            if self.answerers_stale() && self.release_dialog(id, pending.id) {
                                tracing::warn!(session = %id, request = %pending.id, "the hub stopped saying what its bosses answer: a held request goes to its terminal");
                            }
                        }
                    }
                }
            } else {
                tokio::time::timeout(wait, &mut rx).await
            };
            // Its way to be answered was dropped while it was held for its
            // boss: not the person's yet. It is made again, waiting longer
            // each time, up to [`ANSWER_RETRIES`] times; only then does it
            // go to its terminal.
            if matches!(got, Ok(Err(_))) && for_boss && !in_desk && lost < ANSWER_RETRIES {
                lost += 1;
                tokio::time::sleep(Duration::from_secs(1 << (lost - 1))).await;
                if let Some(again) = self.hold_again(id, pending.id) {
                    tracing::warn!(session = %id, request = %pending.id, lost, "a held request lost its answer: it is held for its boss again");
                    rx = again;
                    continue;
                }
            }
            break got;
        };
        match got {
            Ok(Ok(answer)) => answer,
            gone => {
                match gone {
                    // Its way to be answered was dropped while it was held:
                    // nothing should, so it is said loudly.
                    Ok(Err(_)) => {
                        tracing::warn!(session = %id, request = %pending.id, "a held request lost its answer: its terminal asks it")
                    }
                    _ => {
                        tracing::info!(session = %id, request = %pending.id, "a held request wasn't answered in time: its terminal asks it")
                    }
                }
                self.change(id, |_, l| {
                    if let Some(l) = l {
                        if let Some(p) = l.pending.as_mut().filter(|p| p.id == pending.id) {
                            p.answerable = false;
                            l.answer = None;
                        }
                        if let Some(b) = l.behind.iter_mut().find(|b| b.pending.id == pending.id) {
                            b.pending.answerable = false;
                            b.answer = None;
                        }
                    }
                });
                claude::ask_in_terminal()
            }
        }
    }

    /// A new way for request `pending` of session `id` to be answered, put
    /// where the old one was, while it is still held for its boss: none
    /// once it is answered, gone, or let go to its terminal.
    fn hold_again(&self, id: Uuid, pending: Uuid) -> Option<oneshot::Receiver<serde_json::Value>> {
        let (tx, rx) = oneshot::channel();
        let mut tx = Some(tx);
        self.change(id, |_, l| {
            let Some(l) = l else { return };
            if l.pending
                .as_ref()
                .is_some_and(|p| p.id == pending && p.answerable)
            {
                l.answer = tx.take();
            } else if let Some(b) = l
                .behind
                .iter_mut()
                .find(|b| b.pending.id == pending && b.pending.answerable)
            {
                b.answer = tx.take();
            }
        });
        tx.is_none().then_some(rx)
    }

    async fn codex_loop(self, id: Uuid, mut rx: mpsc::Receiver<Seen>) {
        let home = self.0.env.get("HOME").map(PathBuf::from);
        let mut children = HashSet::new();
        while let Some(Seen { thread, event }) = rx.recv().await {
            // A call of its own thread's or a sub-agent's is the session's spend.
            if let CodexEvent::Usage(spend) = event {
                self.spend_live(id, spend);
                continue;
            }
            if let CodexEvent::SteerRefused(row) = &event {
                self.line_steer_refused(id, *row).await;
                continue;
            }
            if matches!(event, CodexEvent::Lost) {
                self.codex_lost(id);
                continue;
            }
            if matches!(event, CodexEvent::Found) {
                tracing::info!(session = %id, "Desk follows a Codex session it lost sight of again");
                self.codex_failure_over(id, lost_sight);
                continue;
            }
            // A line message Desk typed in is not the person speaking; whose
            // a prompt is, is read once.
            let at_terminal = match &event {
                CodexEvent::Prompt(p) => !self.desk_typed(id, p),
                _ => false,
            };
            let prompted = match &event {
                CodexEvent::Prompt(p) => Some(self.person_prompted(id, p)),
                _ => None,
            };
            if let CodexEvent::Prompt(_) = &event {
                self.prompts_seen_from(id);
            }
            let delivery = match &event {
                CodexEvent::Prompt(p) => match crate::line::is_delivery(p) {
                    Some(mark) => {
                        self.line_heard(id, &mark).await;
                        true
                    }
                    None => {
                        if prompted == Some(true) {
                            if !self.line_phoned(id, p) {
                                if at_terminal {
                                    self.picture_person_said(id, p);
                                }
                                self.person_typed(id, p);
                            }
                            self.person_spoke(id);
                            self.person_drove(id);
                        }
                        false
                    }
                },
                _ => false,
            };
            let ours = self.record(id).ok().and_then(|r| r.cli_session_id);
            let child = match &event {
                CodexEvent::Child(child) if ours.as_deref().is_none_or(|t| t == thread) => {
                    children.insert(child.clone());
                    Some((child.clone(), true))
                }
                CodexEvent::Working { .. } if children.contains(&thread) => {
                    Some((thread.clone(), true))
                }
                CodexEvent::Idle if children.contains(&thread) => Some((thread.clone(), false)),
                _ => None,
            };
            if let Some((child, running)) = child {
                self.change(id, |_, l| {
                    if let Some(l) = l {
                        let now = Utc::now();
                        let b = std::mem::take(&mut l.background);
                        l.background = match running {
                            true => b.started(&child, TaskKind::Agent, now),
                            false => b.ended(&child, now),
                        };
                    }
                });
                continue;
            }
            if ours.as_deref().is_some_and(|t| t != thread) {
                continue;
            }
            if matches!(event, CodexEvent::TurnStarted) {
                self.line_turn_started(id);
                // Asked again: how its last turn failed is behind it.
                self.codex_failure_over(id, |f| !modes::unapplied(f));
                continue;
            }
            if let CodexEvent::TurnFailed(failure) = event {
                self.change_unseen(id, |st| {
                    st.turn_failures.insert(id, failure);
                });
                continue;
            }
            let came_up =
                matches!(event, CodexEvent::Thread { .. }) && self.codex_failure_over(id, never_up);
            if let CodexEvent::Elsewhere {
                request,
                method,
                known,
            } = event
            {
                self.codex_elsewhere(id, request, method, known);
                self.codex_wait_arm(id);
                continue;
            }
            if let CodexEvent::Answered(request) | CodexEvent::Late(request) = &event {
                self.change(id, |r, l| {
                    if let Some(l) = l {
                        codex_wait::clear_wait(r, l);
                    }
                });
                self.codex_wait_arm(id);
                // Said once Codex is told, or that its terminal had answered.
                let sent = self
                    .0
                    .state
                    .lock()
                    .live
                    .get_mut(&id)
                    .and_then(|l| l.codex_sent.remove(&request.to_string()));
                let mut why_not = None;
                if let (Some(sent), Ok(view)) = (sent, self.view(id)) {
                    let note = match event {
                        CodexEvent::Answered(_) => {
                            // A boss's no reaches Codex without words: why,
                            // and what to do instead, go on its line once
                            // Codex has the no, never when the terminal
                            // answered first.
                            let manager = sent.by.party.kind == crew::PartyKind::Manager;
                            if manager && matches!(sent.decision, Decision::Deny | Decision::Cancel)
                            {
                                if let Some(why) = sent.by.reason.as_deref() {
                                    let why = why.trim_end_matches(" (unbound: no limits)");
                                    let what = match sent.pending.detail.trim() {
                                        "" => sent.pending.tool.clone(),
                                        d => format!(
                                            "{} `{}`",
                                            sent.pending.tool,
                                            crew::clip(d, 160)
                                        ),
                                    };
                                    why_not = Some((
                                        sent.by.clone(),
                                        format!("I said no to {what}: {why}"),
                                    ));
                                }
                            }
                            decided_note(&view, &sent.pending, sent.decision, sent.by)
                        }
                        _ => {
                            let me = Party::session(&view);
                            Some(
                                Event::new(
                                    Kind::Answered,
                                    me.clone(),
                                    Some(me),
                                    "was answered in its terminal before Desk's answer reached it",
                                )
                                .approval(sent.pending.id),
                            )
                        }
                    };
                    if let Some(note) = note {
                        self.note(note);
                    }
                }
                if let Some((by, text)) = why_not {
                    let told = self
                        .line_send(
                            crate::LineSender::Overseer(by),
                            crate::line::Send::Tell {
                                to: crate::line::Target::Session(id),
                                text,
                                when: crate::line::When::Queue,
                            },
                        )
                        .await;
                    if let Err(e) = told {
                        tracing::warn!(%id, error = ?e, "telling Codex why its boss said no failed");
                    }
                }
                continue;
            }
            if let CodexEvent::Runs(runs) = &event {
                self.codex_runs(id, runs);
                continue;
            }
            if let CodexEvent::Reviewed { what, verdict } = &event {
                // What "Approve for me" decided shows as the session's activity.
                if let Ok(view) = self.view(id) {
                    let me = Party::session(&view);
                    let kind = match *verdict {
                        "allowed" => Kind::Approved,
                        _ => Kind::Denied,
                    };
                    let text = format!("Codex's reviewer {verdict} {}", crew::clip(what, 160));
                    self.note(Event::new(kind, me.clone(), Some(me), text));
                }
                continue;
            }
            if matches!(event, CodexEvent::Idle) {
                // Its rollout has the turn's calls, with their model.
                self.spend_read_ending(id);
                self.breaker_settled(id);
            }
            match &event {
                CodexEvent::Tool(t) => {
                    self.steer_heard(id).await;
                    // Codex takes no answer before a call: a turn its breaker
                    // holds (one the person didn't start) is told why and
                    // ended at its first call.
                    if let Some(why) = self.breaker_tool(id, t) {
                        self.steer_codex(id, why);
                        let breaker = crew::By {
                            party: Party::breaker(),
                            reason: None,
                            suggestion_id: None,
                            hop: 0,
                            preference: None,
                            outside: None,
                            desks_words: false,
                            may_cost: false,
                        };
                        if let Err(e) = self.interrupt(id, Some(breaker)) {
                            tracing::warn!(%id, error = %e, "couldn't end a held Codex turn");
                        }
                    }
                }
                CodexEvent::ToolFailed(t) => self.breaker_failed(id, t),
                CodexEvent::Prompt(_) => {
                    self.breaker_turn(id, prompted == Some(true) && !delivery);
                }
                _ => {}
            }
            let working = matches!(event, CodexEvent::Working { .. });
            if working && self.0.state.lock().resetting.remove(&id) {
                self.reset_done(id).await;
            }
            let turn_begins = working
                && self.record(id).is_ok_and(|r| {
                    !matches!(r.state, SessionState::Working | SessionState::Blocked)
                });
            let baseline = match turn_begins {
                true => self.already_running(id).await,
                false => None,
            };
            let running = match &event {
                CodexEvent::Idle => self.running_now(id).await,
                _ => None,
            };
            let unseen = self.shell_unseen();
            let tail = match &event {
                CodexEvent::Idle => {
                    let rollout = self
                        .record(id)
                        .ok()
                        .and_then(|r| r.transcript)
                        .map(PathBuf::from)
                        .or_else(|| {
                            home.as_deref()
                                .and_then(|h| codex::find_rollout(h, &thread))
                        });
                    match rollout {
                        Some(p) => tokio::task::spawn_blocking(move || {
                            transcript::read_codex_tail(&p).ok().map(|t| (p, t))
                        })
                        .await
                        .ok()
                        .flatten(),
                        None => None,
                    }
                }
                _ => None,
            };
            // Its turn's end, read as Claude Code's is: whether it asks. A
            // turn that failed asks nothing, and its rollout's last reply is
            // an older turn's.
            let (prompts, failed) = {
                let st = self.0.state.lock();
                (
                    st.live.get(&id).map(|l| l.prompts),
                    st.turn_failures
                        .get(&id)
                        .is_some_and(|f| !codex_run_failure(f)),
                )
            };
            let (asked, unsure) = match &tail {
                Some((_, t)) if !failed => asked_at_end(&[], t.said.as_deref()),
                _ => (None, false),
            };
            let reader = unsure.then(|| self.reader()).flatten();
            let said_whole = tail
                .as_ref()
                .and_then(|(_, t)| t.said.clone())
                .filter(|_| reader.is_some());
            let mut read = None;
            // Its first turn after a restart that stopped work of its own
            // ended: it has looked at that.
            // A turn that ran, not the thread's first word that it is idle.
            let turn_ended = matches!(&event, CodexEvent::Idle)
                && self.record(id).is_ok_and(|r| {
                    matches!(r.state, SessionState::Working | SessionState::Blocked)
                });
            if turn_ended {
                self.0.state.lock().restarted.remove(&id);
            }
            // A question its boss answers in the person's place, unless they
            // are in control of it.
            let for_boss = matches!(&event, CodexEvent::Question { asks: Some(_), .. })
                && self.holds_dialog_for_boss(id);
            // Its reply, and at its turn's end its rollout's: whole, and
            // the card's start with it.
            let heard = match (&event, &tail) {
                (CodexEvent::Reply(text), _) => self.reply_heard(id, Some(text), None),
                (CodexEvent::Idle, Some((_, t))) if !failed => {
                    self.reply_heard(id, t.said.as_deref(), t.last_reply.clone())
                }
                _ => None,
            };
            self.change(id, |r, mut l| {
                r.cli_session_id.get_or_insert_with(|| thread.clone());
                match event {
                    CodexEvent::Thread { rollout } => {
                        r.transcript = rollout.or(r.transcript.take());
                        if is_up_now(r.state, came_up) {
                            r.state = SessionState::Idle;
                        }
                    }
                    CodexEvent::Loaded { rollout } => {
                        r.transcript = rollout.or(r.transcript.take());
                    }
                    CodexEvent::Working { waiting } => {
                        if let Some(l) = l.as_deref_mut().filter(|_| baseline.is_some()) {
                            l.baseline = baseline;
                        }
                        r.state = if waiting {
                            SessionState::Blocked
                        } else {
                            SessionState::Working
                        };
                        r.restore_offer = false;
                        if let Some(l) = l {
                            r.asked = None;
                            // A repeated notice is the same request, still
                            // asked; what it waits on that Desk doesn't
                            // answer shows only once it has waited a while
                            // ([`codex_wait`]).
                            let asked = l.pending.take();
                            if !waiting {
                                l.codex_asks.clear();
                                l.codex_question = None;
                            }
                            l.codex_wait.waiting = waiting;
                            l.pending = asked.filter(|_| waiting);
                            if !waiting {
                                codex_wait::clear_wait(r, l);
                            }
                        }
                    }
                    CodexEvent::Idle => {
                        let asked = asked.filter(|_| l.as_deref().map(|l| l.prompts) == prompts);
                        if r.state != SessionState::Starting {
                            r.state = match asked {
                                Some(_) => SessionState::Asking,
                                None => SessionState::Done,
                            };
                            if let Some(l) = l.as_deref_mut() {
                                l.ends += 1;
                                l.ended_at = Some(Utc::now());
                                l.reading = reader.as_ref().map(|_| l.ends);
                                read = l.reading;
                            }
                        }
                        if let Some((path, t)) = tail {
                            r.transcript = Some(path.to_string_lossy().into_owned());
                            r.last_prompt = asked_of(t.last_prompt).or(r.last_prompt.take());
                        }
                        r.last_reply = heard.or(r.last_reply.take());
                        r.asked = asked;
                        if let Some(l) = l {
                            l.current_tool = None;
                            l.pending = None;
                            l.codex_asks.clear();
                            l.codex_question = None;
                            l.codex_wait = Default::default();
                            l.background = std::mem::take(&mut l.background).looked_if(
                                running,
                                None,
                                Utc::now(),
                                unseen,
                            );
                        }
                    }
                    CodexEvent::Prompt(p) => {
                        r.last_prompt = asked_of(Some(p)).or(r.last_prompt.take());
                        if let Some(l) = l {
                            codex_wait::clear_wait(r, l);
                            if !delivery {
                                l.prompts += 1;
                            }
                        }
                    }
                    CodexEvent::Tool(t) => {
                        // A command it asks to run starts before it asks:
                        // what it waits on still holds it.
                        if l.as_ref().is_none_or(|l| l.pending.is_none()) {
                            r.state = SessionState::Working;
                        }
                        if let Some(l) = l {
                            l.current_tool = Some(t);
                        }
                    }
                    CodexEvent::Asks(ask) => {
                        if let Some(l) = l.filter(|_| !ask.choices.is_empty()) {
                            codex_asks(r, l, ask);
                        }
                    }
                    CodexEvent::Question {
                        request,
                        question,
                        asks,
                    } => {
                        if let Some(l) = l {
                            let asks = asks.filter(|_| for_boss);
                            codex_question(r, l, request, question, asks);
                        }
                    }
                    CodexEvent::Resolved(request) => {
                        if let Some(l) = l {
                            l.codex_wait.resolved(&request);
                            codex_resolved(r, l, &request);
                            codex_wait::clear_wait(r, l);
                        }
                    }
                    CodexEvent::Answered(_)
                    | CodexEvent::Late(_)
                    | CodexEvent::ToolFailed(_)
                    | CodexEvent::TurnFailed(_)
                    | CodexEvent::Lost
                    | CodexEvent::Found => {}
                    CodexEvent::Reply(_) => r.last_reply = heard.or(r.last_reply.take()),
                    CodexEvent::Child(_)
                    | CodexEvent::Usage(_)
                    | CodexEvent::SteerRefused(_)
                    | CodexEvent::Reviewed { .. }
                    | CodexEvent::Runs(_)
                    | CodexEvent::Elsewhere { .. }
                    | CodexEvent::TurnStarted => {}
                }
            });
            self.codex_wait_arm(id);
            if let (Some(reader), Some(end), Some(reply)) = (reader, read, said_whole) {
                self.read_later(id, end, reader, reply);
            }
            if turn_ended {
                self.tell_kept_cut_off(id);
            }
        }
        // Its server went away: what it asked can't be answered from Desk.
        self.codex_asks_unanswerable(id);
    }

    /// What `id`'s Codex asks can't be answered from Desk, which no longer
    /// follows it: none of it is shown as Desk's to answer.
    fn codex_asks_unanswerable(&self, id: Uuid) {
        self.change(id, |r, l| {
            if let Some(l) = l {
                l.codex_wait = Default::default();
                if !l.codex_asks.is_empty()
                    || l.codex_question.is_some()
                    || l.pending.as_ref().is_some_and(PendingApproval::in_terminal)
                {
                    l.codex_asks.clear();
                    l.codex_question = None;
                    codex_front(r, l);
                }
            }
        });
    }

    async fn adopt_loop(self, every: Duration) {
        let mut tick = tokio::time::interval(every);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = self.0.cancel.cancelled() => return,
                _ = tick.tick() => {}
            }
            let Some(claude) = self.program(Engine::Claude) else {
                return;
            };
            match adopt::list(claude, &self.0.env).await {
                Ok(found) => self.reconcile_external(found).await,
                Err(e) => tracing::debug!(error = %e, "could not list other Claude Code sessions"),
            }
        }
    }

    /// Takes back the record the registry keeps for `engine`'s CLI session
    /// `cli` when the hub doesn't hold it: a closed one isn't loaded at
    /// start, and the CLI session can run again (resumed in another
    /// terminal, or in one of Desk's). It is the same session, so it keeps
    /// its record, name, group and history; a second record for the same
    /// CLI session can't be saved (one per CLI session id, closed ones too).
    pub(crate) async fn recall(&self, engine: Engine, cli: &str) -> Option<Uuid> {
        if self.is_hidden(engine, cli) {
            // Removed from Desk: only starting it again tracks it again.
            return None;
        }
        let held = |st: &State| {
            st.records
                .values()
                .find(|r| r.engine == engine && r.cli_session_id.as_deref() == Some(cli))
                .map(|r| r.id)
        };
        if let Some(id) = held(&self.0.state.lock()) {
            return Some(id);
        }
        let kept = match self.0.store.by_cli_session(engine, cli).await {
            Ok(kept) => kept?,
            Err(e) => {
                tracing::warn!(
                    error = format!("{e:#}"),
                    cli,
                    "couldn't look up a session the registry may keep"
                );
                return None;
            }
        };
        let mut st = self.0.state.lock();
        // Taken while the registry was asked.
        if let Some(id) = held(&st) {
            return Some(id);
        }
        if st.forgotten.contains(&kept.id) {
            return None;
        }
        let id = kept.id;
        st.records.insert(id, kept);
        Some(id)
    }

    async fn reconcile_external(&self, found: Vec<External>) {
        let hub = &self.0.opts.hub_internal;
        let held: Vec<Uuid> = self
            .0
            .state
            .lock()
            .records
            .values()
            .filter(|r| Self::hubs_own(hub, r))
            .map(|r| r.id)
            .collect();
        for id in held {
            self.forget_hubs_own(id).await;
        }
        let found: Vec<External> = found
            .into_iter()
            .filter(|e| !hub.holds(Path::new(&e.cwd)))
            .collect();
        // The PTY holder's own children are Desk's sessions, whether this
        // hub holds them now or lost its link to the holder: never another
        // terminal's.
        let holder = self.0.opts.holder.as_ref().and_then(|h| {
            std::fs::read_to_string(crate::holder::pid_file(&h.socket))
                .ok()?
                .trim()
                .parse::<u32>()
                .ok()
        });
        let table =
            if (hub.knows_its_own() || holder.is_some()) && found.iter().any(|e| e.pid.is_some()) {
                procs::table().await.unwrap_or_default()
            } else {
                Vec::new()
            };
        let holders = |pid: i32| {
            holder.is_some_and(|holder| {
                u32::try_from(pid)
                    .is_ok_and(|pid| table.iter().any(|p| p.pid == pid && p.ppid == holder))
            })
        };
        let found = found.into_iter().filter(|e| {
            !e.pid
                .is_some_and(|pid| hub.started(&table, pid) || holders(pid))
        });
        // Ones the person removed stay removed, until they track them again.
        let found: Vec<External> = found
            .filter(|e| !self.is_hidden(Engine::Claude, &e.session_id))
            .collect();
        for ext in &found {
            self.recall(Engine::Claude, &ext.session_id).await;
        }
        let home = self.0.env.get("HOME").map(PathBuf::from);
        let (ours, by_cli): (HashSet<String>, HashMap<String, Uuid>) = {
            let st = self.0.state.lock();
            // Stopping: [`Self::shutdown`] lets go of every session (under
            // this lock, once cancelled), and the holder's would each look
            // like another terminal's. What the listing says is the next
            // hub's to read.
            if self.0.cancel.is_cancelled() {
                return;
            }
            (
                // Running here, or in one of Desk's terminals (whose hooks
                // report it): never another terminal's.
                st.records
                    .values()
                    .filter(|r| {
                        st.live.contains_key(&r.id)
                            || (r.terminal_id.is_some() && r.state.is_running())
                    })
                    .filter_map(|r| r.cli_session_id.clone())
                    .collect(),
                st.records
                    .values()
                    .filter(|r| r.engine == Engine::Claude)
                    .filter_map(|r| Some((r.cli_session_id.clone()?, r.id)))
                    .collect(),
            )
        };
        let mut present = HashSet::new();
        for ext in found.into_iter().filter(|e| !ours.contains(&e.session_id)) {
            let id = by_cli.get(&ext.session_id).copied();
            let transcript = id
                .and_then(|id| self.record(id).ok()?.transcript)
                .or_else(|| {
                    home.as_deref()
                        .and_then(|h| find_transcript(h, &ext.session_id))
                });
            let tail = transcript
                .as_deref()
                .and_then(|t| self.fresh_tail(id, Path::new(t)));
            let state = if ext.busy() {
                SessionState::Working
            } else {
                SessionState::Idle
            };
            match id {
                Some(id) => {
                    present.insert(id);
                    let unchanged = self.record(id).is_ok_and(|r| {
                        r.origin == Origin::External
                            && r.state == state
                            && r.external_pid == ext.pid
                            && tail.is_none()
                    });
                    if let Some(t) = &tail {
                        self.login_in_transcript(id, t.last_login.clone()).await;
                        self.model_heard(id, t.model);
                    }
                    if !unchanged {
                        // Its transcript says when its turn ended on an API
                        // error: the plan's limit (and when it resets), or
                        // another failure, never read from its words.
                        if let Some(t) = &tail {
                            let mut st = self.0.state.lock();
                            match t.failure.clone() {
                                Some(f) => st.turn_failures.insert(id, f),
                                None => st.turn_failures.remove(&id),
                            };
                            // A reply it wrote: the call on its sign-in
                            // succeeded then.
                            if let Some(ok) = t.ok_at {
                                let raw = Self::raw_running(&st, id);
                                drop(st);
                                self.ok_seen(&raw, ok);
                            }
                        }
                        let heard = tail.as_ref().and_then(|t| {
                            self.reply_heard(id, t.said.as_deref(), t.last_reply.clone())
                        });
                        self.change(id, |r, _| {
                            r.origin = Origin::External;
                            r.state = state;
                            r.external_pid = ext.pid;
                            r.restore_offer = false;
                            r.moved_to(ext.cwd.clone());
                            r.transcript = transcript.clone().or(r.transcript.take());
                            if let Some(t) = tail {
                                r.last_prompt = asked_of(t.last_prompt).or(r.last_prompt.take());
                            }
                            r.last_reply = heard.or(r.last_reply.take());
                        });
                    }
                }
                None => {
                    let now = Utc::now();
                    let mut tail = tail.unwrap_or_default();
                    let failure = tail.failure.take();
                    let ok_at = tail.ok_at;
                    let new_id = Uuid::new_v4();
                    let last_reply =
                        self.reply_heard(new_id, tail.said.as_deref(), tail.last_reply.take());
                    let r = SessionRecord {
                        id: new_id,
                        engine: Engine::Claude,
                        view: View::Terminal,
                        engine_version: None,
                        approve_for_me: false,
                        fast: false,
                        model: None,
                        account: None,
                        name: ext
                            .name
                            .clone()
                            .or(tail.title.clone())
                            .unwrap_or_else(|| folder_name(&ext.cwd)),
                        goal: String::new(),
                        cwd: ext.cwd.clone(),
                        branch: None,
                        origin: Origin::External,
                        state,
                        approvals: Approvals::Desk,
                        cli_session_id: Some(ext.session_id.clone()),
                        transcript,
                        last_prompt: tail.last_prompt,
                        last_reply,
                        external_pid: ext.pid,
                        restore_offer: false,
                        terminal_id: None,
                        display_name: None,
                        folder_chosen: false,
                        asked: None,
                        created_at: now,
                        updated_at: now,
                    };
                    present.insert(r.id);
                    if let Some(f) = failure {
                        self.0.state.lock().turn_failures.insert(r.id, f);
                    }
                    self.save(r);
                    self.model_heard(new_id, tail.model);
                    if let Some(ok) = ok_at {
                        let raw = Self::raw_running(&self.0.state.lock(), new_id);
                        self.ok_seen(&raw, ok);
                    }
                }
            }
        }
        let gone: Vec<Uuid> = {
            let st = self.0.state.lock();
            if self.0.cancel.is_cancelled() {
                return;
            }
            st.records
                .values()
                .filter(|r| r.origin == Origin::External && r.state.is_running())
                .filter(|r| !present.contains(&r.id))
                // Running here (taken back from the holder): its process is
                // this hub's to see end, never a listing's.
                .filter(|r| !st.live.contains_key(&r.id))
                .map(|r| (r.id, r.external_pid))
                .collect::<Vec<_>>()
        }
        .into_iter()
        // Its process runs on, listed or not (one the holder keeps that
        // this hub couldn't take back): not ended.
        .filter(|(_, pid)| !pid.is_some_and(adopt::alive))
        .map(|(id, _)| id)
        .collect();
        for id in gone {
            // Ended in its own terminal while the hub watched: not a loss,
            // and not finished either. It stays, to be resumed or closed by
            // the person ([`finish`]).
            self.change(id, |r, _| r.state = SessionState::Stopped);
        }
    }

    /// The transcript's tail if it changed since last read.
    fn fresh_tail(&self, id: Option<Uuid>, path: &Path) -> Option<transcript::Tail> {
        let mtime = std::fs::metadata(path).and_then(|m| m.modified()).ok()?;
        if let Some(id) = id {
            let mut st = self.0.state.lock();
            if st.seen_transcripts.get(&id) == Some(&mtime) {
                return None;
            }
            st.seen_transcripts.insert(id, mtime);
            drop(st);
            // A session in another terminal: what it did is read as it changes.
            self.spend_read(id);
        }
        transcript::read_tail(path).ok()
    }
}

/// Whether the sessions a start found lost are resumed without asking: at
/// `Auto`, and at `Ask` when only the hub restarted (`restarted`: the
/// holder outlived it). A restart never leaves the person's sessions for
/// them to bring back; a reboot asks.
fn restores_by_itself(policy: RestorePolicy, restarted: bool) -> bool {
    match policy {
        RestorePolicy::Auto => true,
        RestorePolicy::Ask => restarted,
        RestorePolicy::Off => false,
    }
}

/// What the holder still had when the hub started, by owner.
#[derive(Default)]
pub(crate) struct HeldSet {
    sessions: HashMap<Uuid, Held>,
    servers: HashMap<Uuid, Held>,
    pub(crate) terminals: HashMap<Uuid, Held>,
    /// Ended, or owned by nothing the hub knows.
    pub(crate) strays: Vec<Held>,
    /// The port the held sessions' hooks post to.
    hook_port: Option<u16>,
    /// The holder was to be asked what it keeps and couldn't be: what it
    /// still runs is unknown, not none.
    unread: bool,
    /// The sessions whose processes it still runs, taken back or not.
    alive: HashSet<Uuid>,
}

impl HeldSet {
    /// A holder that was to be asked what it keeps and couldn't be.
    fn unread() -> Self {
        Self {
            unread: true,
            ..Self::default()
        }
    }

    /// The sessions whose processes are still running, or none when the
    /// holder couldn't say.
    fn running(&self) -> Option<HashSet<Uuid>> {
        (!self.unread).then(|| self.alive.clone())
    }

    fn sort(all: Vec<Held>) -> Self {
        let mut set = Self::default();
        for h in all {
            if !h.exited {
                if let Some(id) = h.meta["session"]
                    .as_str()
                    .and_then(|s| Uuid::parse_str(s).ok())
                {
                    set.alive.insert(id);
                }
            }
            let owner = |key: &str| h.meta[key].as_str().and_then(|s| Uuid::parse_str(s).ok());
            if h.exited {
                set.strays.push(h);
                continue;
            }
            match (h.meta["kind"].as_str(), owner("session"), owner("terminal")) {
                (Some("session"), Some(id), _) => {
                    set.hook_port = set.hook_port.or_else(|| {
                        h.meta["hookPort"]
                            .as_u64()
                            .and_then(|p| u16::try_from(p).ok())
                    });
                    set.sessions.insert(id, h);
                }
                (Some("codex-app-server"), Some(id), _) => {
                    set.servers.insert(id, h);
                }
                (Some("terminal"), _, Some(id)) => {
                    set.hook_port = set.hook_port.or_else(|| {
                        h.meta["hookPort"]
                            .as_u64()
                            .and_then(|p| u16::try_from(p).ok())
                    });
                    set.terminals.insert(id, h);
                }
                _ => set.strays.push(h),
            }
        }
        set
    }
}

/// Connects to the holder, when there is one, and lists what it kept.
async fn connect_holder(opts: Option<&HolderOptions>) -> (Option<Holder>, HeldSet) {
    let Some(opts) = opts else {
        return (None, HeldSet::default());
    };
    let holder = match Holder::connect(&opts.socket, &opts.token).await {
        Ok(h) => h,
        Err(e) => {
            tracing::warn!(error = %e, socket = %opts.socket.display(),
                "PTY holder unavailable; terminals run in the hub and end with it");
            return (None, HeldSet::unread());
        }
    };
    match holder.list().await {
        Ok(all) => {
            tracing::info!(held = all.len(), "connected to the PTY holder");
            (Some(holder), HeldSet::sort(all))
        }
        Err(e) => {
            tracing::warn!(error = %e, "PTY holder did not list its terminals");
            (Some(holder), HeldSet::unread())
        }
    }
}

/// The hooks' listener, on the port held sessions already post to when
/// there are any (so they keep reporting), else on any free port.
async fn hook_listener(port: Option<u16>) -> Result<tokio::net::TcpListener> {
    if let Some(port) = port {
        match tokio::net::TcpListener::bind(("127.0.0.1", port)).await {
            Ok(l) => return Ok(l),
            Err(e) => tracing::error!(port, error = %e,
                "the held sessions' hook port is taken; their hooks go unheard until they are restarted"),
        }
    }
    Ok(tokio::net::TcpListener::bind("127.0.0.1:0").await?)
}

/// What the person is asked before a room's conversation goes to `hubs`
/// it didn't go to before.
fn room_shares(hubs: &[String]) -> String {
    let named = match hubs {
        [] => String::new(),
        [one] => one.clone(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    };
    format!(
        "Agents on {named} will see this room's conversation: its thread context goes to {}. \
         Say it may, with shareWith.",
        if hubs.len() == 1 {
            "that hub"
        } else {
            "those hubs"
        }
    )
}

fn dedup(members: Vec<Member>) -> Vec<Member> {
    let mut seen = HashSet::new();
    members
        .into_iter()
        .filter(|m| seen.insert(m.key()))
        .collect()
}

fn folder_name(cwd: &str) -> String {
    Path::new(cwd)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| cwd.to_string())
}

fn find_transcript(home: &Path, session_id: &str) -> Option<String> {
    let file = format!("{session_id}.jsonl");
    std::fs::read_dir(home.join(".claude/projects"))
        .ok()?
        .flatten()
        .map(|d| d.path().join(&file))
        .find(|p| p.is_file())
        .map(|p| p.to_string_lossy().into_owned())
}

async fn persist_loop(
    store: Arc<DeskStore>,
    turns: Option<Arc<dyn TurnLog>>,
    mut rx: mpsc::UnboundedReceiver<Persist>,
) {
    // What a session asks that couldn't be written: written again with the
    // next save, until it is (or a newer write of it is).
    let mut unwritten: HashMap<Uuid, Vec<asks::KeptAsk>> = HashMap::new();
    while let Some(op) = rx.recv().await {
        let result = match op {
            Persist::Put(r, change) => {
                let put = store.put_noticed(&r, change.as_deref()).await;
                for (session, asks) in std::mem::take(&mut unwritten) {
                    if let Err(e) = store.put_open_asks(session, &asks).await {
                        tracing::warn!(%session, error = format!("{e:#}"), "couldn't keep what a session asks; trying again");
                        unwritten.insert(session, asks);
                    }
                }
                put
            }
            Persist::Closed(id, closed) => {
                let tickets = store
                    .close_session_tickets(&id.to_string(), closed)
                    .await
                    .map(drop);
                match closed {
                    true => tickets.and(store.said_done_forget(id).await),
                    false => tickets,
                }
            }
            Persist::Attention(id, at) => store.set_attention(id, at).await,
            Persist::Forget {
                ids,
                hidden,
                memory,
                done,
            } => {
                let result = store.remove_sessions(&ids, &hidden, YOU, memory).await;
                if let Some(done) = done {
                    let _ = done.send(result.is_ok());
                }
                result.map(drop)
            }
            Persist::Unhide(engine, cli) => store.unhide(engine, &cli).await,
            Persist::Event(e) => store.add_event(&e).await,
            Persist::Terminal(t) => store.put_terminal(&t).await,
            Persist::DeleteTerminal(id) => store.delete_terminal(id).await,
            Persist::Turn(op) => {
                if let Some(turns) = &turns {
                    turns.send(*op);
                }
                Ok(())
            }
            Persist::Given(session, given) => store.put_given(session, &given).await,
            Persist::Heard(session, digest, at) => store.given_heard(session, &digest, at).await,
            Persist::Asks(session, asks) => {
                let put = store.put_open_asks(session, &asks).await;
                match put {
                    Ok(()) => unwritten.remove(&session),
                    Err(_) => unwritten.insert(session, asks),
                };
                put
            }
            #[cfg(test)]
            Persist::Barrier(done) => {
                let _ = done.send(());
                Ok(())
            }
        };
        if let Err(e) = result {
            // The whole chain: the outermost context alone ("saving desk
            // session") never says why.
            tracing::error!(error = format!("{e:#}"), "desk registry write failed");
        }
    }
}

/// The steps a session's start reached, and how long each took, said once
/// it ends however it ends: started, failed, or given up on while it waits.
struct StartSteps {
    id: Uuid,
    begun: std::time::Instant,
    reached: workforce_common::marks::Marks<std::time::Instant>,
    started: bool,
}

impl StartSteps {
    fn new(id: Uuid) -> Self {
        Self {
            id,
            begun: std::time::Instant::now(),
            reached: workforce_common::marks::Marks::default(),
            started: false,
        }
    }

    fn reached(&mut self, step: &'static str) {
        self.reached.reached(step);
    }

    fn started(mut self) {
        self.started = true;
    }

    /// Each step as `step=ms`, from the one before it.
    fn taken(&self) -> String {
        self.reached.taken(self.begun)
    }
}

impl Drop for StartSteps {
    fn drop(&mut self) {
        tracing::info!(
            target: crate::STARTS,
            session = %self.id,
            started = self.started,
            took_ms = u64::try_from(self.begun.elapsed().as_millis()).unwrap_or(u64::MAX),
            steps = %self.taken(),
            "a session's start ended"
        );
    }
}

#[cfg(test)]
mod start_steps_tests {
    use super::StartSteps;
    use std::time::Duration;
    use uuid::Uuid;
    use workforce_common::marks::Marks;

    /// Each step is timed from the one before it, the first from the start.
    #[test]
    fn each_step_is_timed_from_the_one_before() {
        let mut steps = StartSteps::new(Uuid::new_v4());
        let begun = steps.begun;
        steps.reached = Marks::of([
            ("worktree", begun + Duration::from_millis(120)),
            ("hold", begun + Duration::from_millis(170)),
            ("launched", begun + Duration::from_millis(1170)),
        ]);
        assert_eq!(steps.taken(), "worktree=120,hold=50,launched=1000");
        steps.started();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{build_pool, tests::record_fixture};
    use chrono::SubsecRound;
    use serde_json::json;
    use workforce_postgres::test_support::with_test_pool;

    #[test]
    fn who_answered_a_request_is_kept_for_the_latest_answered() {
        use crate::open_item::ClosedBy;
        let mut answered = Answered::default();
        let (by_you, by_boss) = (Uuid::new_v4(), Uuid::new_v4());
        answered.keep(by_you, Some(&By::you()));
        answered.keep(by_boss, Some(&By::manager("sarah", "Sarah", "fine")));
        assert_eq!(
            answered.of(by_you),
            Some((ClosedBy::Person, "You answered it.".into()))
        );
        assert_eq!(
            answered.of(by_boss),
            Some((ClosedBy::Boss, "Sarah answered it.".into()))
        );
        assert_eq!(answered.of(Uuid::new_v4()), None);
        (0..ANSWERED_KEPT - 1).for_each(|_| answered.keep(Uuid::new_v4(), None));
        assert_eq!(answered.of(by_you), None);
        assert!(answered.of(by_boss).is_some());
    }

    /// What `check` finds, once it finds something: up to ten seconds.
    pub(super) async fn eventually<T>(what: &str, mut check: impl AsyncFnMut() -> Option<T>) -> T {
        for _ in 0..400 {
            if let Some(found) = check().await {
                return found;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("{what} never happened");
    }

    /// A stand-in Claude Code 2.1.300, recent enough for its line, that
    /// otherwise stays up until killed.
    pub(super) fn versioned_cli(dir: &Path) -> PathBuf {
        let path = dir.join("versioned-cli");
        workforce_common::executable::write(
            &path,
            "#!/bin/sh\ncase \"$1\" in\n--version) echo '2.1.300 (Claude Code)' ;;\n*) exec sleep 60 ;;\nesac\n",
        )
        .unwrap();
        path
    }

    /// A stand-in CLI that stays up until killed, ignoring its arguments.
    pub(super) fn fake_cli(dir: &Path) -> PathBuf {
        let path = dir.join("fake-cli");
        workforce_common::executable::write(&path, "#!/bin/sh\nexec sleep 60\n").unwrap();
        path
    }

    /// The hub's judge, whose own bosses are unbound, and act on their own,
    /// while it says so.
    #[derive(Default)]
    pub(super) struct Judge {
        pub(super) unbound: std::sync::atomic::AtomicBool,
        pub(super) alone: std::sync::atomic::AtomicBool,
    }

    impl crate::charge::FullJudge for Judge {
        fn full_of(&self, _: &str) -> Option<crate::charge::FullGrant> {
            None
        }
        fn holds(&self, _: &str, _: Uuid) -> bool {
            false
        }
        fn unbound_now(&self, _: &str) -> bool {
            self.unbound.load(std::sync::atomic::Ordering::SeqCst)
        }
        fn acts_on_its_own_now(&self, _: &str) -> bool {
            self.alone.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    pub(super) fn options(dir: &Path) -> Options {
        Options {
            programs: crate::testing::programs(fake_cli(dir), fake_cli(dir)),
            env: BTreeMap::from([
                ("PATH".into(), "/usr/bin:/bin".into()),
                ("CLAUDE_CODE_CHILD_SESSION".into(), "1".into()),
            ]),
            run_dir: dir.join("run"),
            scrollback_bytes: 4096,
            approval_timeout: Duration::from_secs(30),
            restore: RestorePolicy::Ask,
            adopt_every: None,
            read_usage_every: None,
            holder: None,
            hub_internal: HubInternal::default(),
            account_keys: None,
            line_reach: crate::line::Reach::Group,
            memory: Default::default(),
            bosses: Default::default(),
            sight: Default::default(),
        }
    }

    pub(super) async fn desk(pool: workforce_postgres::PostgresPool, dir: &Path) -> Desk {
        desk_on(pool, options(dir)).await
    }

    /// The write that moves a ticket to `state`, for [`as_written`].
    pub(super) fn moved_to(state: crate::board::TicketState) -> String {
        format!(
            "UPDATE tickets SET state = '{}', state_at = now(), version = version + 1 \
             WHERE id = $1",
            state.as_str()
        )
    }

    /// The write that pins a ticket, for [`as_written`].
    pub(super) const PINNED: &str =
        "UPDATE tickets SET pinned = true, version = version + 1 WHERE id = $1";

    /// What `doing` comes to while a write of tickets that `sql` makes, of
    /// `about`, lands between its read of them and its own write.
    pub(super) async fn as_written<T: std::marker::Send + 'static>(
        pool: &workforce_postgres::PostgresPool,
        (about, sql): (Uuid, &str),
        doing: impl std::future::Future<Output = T> + std::marker::Send + 'static,
    ) -> T {
        let mut client = pool.get().await.unwrap();
        let tx = client.transaction().await.unwrap();
        assert!(tx.execute(sql, &[&about]).await.unwrap() > 0);
        workforce_postgres::test_support::once_waited_on(tx, doing).await
    }

    /// A desk keeping `options`.
    pub(super) async fn desk_on(pool: workforce_postgres::PostgresPool, options: Options) -> Desk {
        DeskStore::migrate(&pool).await.unwrap();
        let d = Desk::start(
            DeskStore::from_pool(pool),
            options,
            Default::default(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        d.count_budgets_in(chrono_tz::UTC);
        d
    }

    fn token(d: &Desk, id: Uuid) -> String {
        d.0.state.lock().live[&id].token.clone()
    }

    pub(super) async fn new_session(d: &Desk, dir: &Path) -> SessionView {
        d.create(
            NewSession {
                fresh_worktree: false,
                worktree_beside: false,
                engine: Engine::Claude,
                view: None,
                name: "auth-fix".into(),
                cwd: dir.to_string_lossy().into_owned(),
                goal: "fix the race".into(),
                worktree: None,
                prompt: None,
                approvals: None,
                approve_for_me: false,
                fast: false,
                model: None,
                account: None,
                env: Default::default(),
                group: None,
                review_of: None,
            },
            None,
        )
        .await
        .unwrap()
    }

    pub(super) async fn post(d: &Desk, id: Uuid, body: Value) -> Value {
        let t = token(d, id);
        d.hook(id, &t, body.to_string().as_bytes()).await.unwrap()
    }

    /// `next`, handed to Desk's plugin in `id`, went in: its marker came
    /// back in the prompt it started, and the plugin said it submitted it.
    pub(super) async fn went_in(d: &Desk, id: Uuid, next: &Value) {
        if let Some(mark) = crate::line::is_delivery(next["text"].as_str().unwrap()) {
            d.line_heard(id, &mark).await;
        }
        let m = serde_json::from_value(next["id"].clone()).unwrap();
        d.line_ack(id, m, true).await.unwrap();
    }

    #[test]
    fn a_codex_turns_background_is_what_its_app_server_started_in_it() {
        let table = procs::parse(
            "10 1 codex app-server\n\
             11 10 node mcp-server.js\n\
             12 10 /bin/zsh -c npm run dev\n\
             13 12 node vite\n\
             14 13 esbuild --service\n",
        );
        let look = Look {
            root: 10,
            engine: Engine::Codex,
            baseline: Some(HashSet::from([11])),
        };
        assert_eq!(
            Desk::running(&table, &look),
            1,
            "one terminal, however deep"
        );
        assert_eq!(
            Desk::running(
                &table,
                &Look {
                    baseline: None,
                    ..look
                }
            ),
            0,
            "nothing is known to be the turn's"
        );
    }

    #[test]
    fn environment_names_are_checked() {
        let env = |k: &str| BTreeMap::from([(k.to_string(), "v".to_string())]);
        assert!(check_env(&env("CLAUDE_CODE_PLUGIN_DIRS")).is_ok());
        assert!(check_env(&env("_X1")).is_ok());
        for bad in ["", "1X", "A-B", "A B"] {
            assert!(check_env(&env(bad)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn plugin_dirs_are_the_persons_then_desks_each_once() {
        let v = |s: &str| Some(s.to_string());
        let dirs = |a: Option<String>, b: Option<String>| plugin_dirs(a.as_ref(), b.as_ref());
        assert_eq!(dirs(v("/mine:/also"), None), v("/mine:/also"));
        assert_eq!(dirs(None, v("/plugins/desk")), v("/plugins/desk"));
        assert_eq!(
            dirs(v("/mine"), v("/plugins/desk")),
            v("/mine:/plugins/desk")
        );
        assert_eq!(
            dirs(v("/mine:/plugins/desk"), v("/plugins/desk:/mine")),
            v("/mine:/plugins/desk")
        );
        assert_eq!(dirs(v(" : "), v("")), None);
    }

    #[test]
    fn cli_env_drops_inherited_claude_markers() {
        let env = cli_env(&BTreeMap::from([
            ("CLAUDE_CODE_CHILD_SESSION".into(), "1".into()),
            ("CLAUDECODE".into(), "1".into()),
            ("HOME".into(), "/Users/k".into()),
            ("ANTHROPIC_API_KEY".into(), "theirs".into()),
            ("WORKFORCE_GATEWAY_URL".into(), "http://127.0.0.1:1".into()),
            ("DESK_HOME".into(), "/tmp/desk".into()),
            ("KEYBOARD_LAYOUT".into(), "uk".into()),
        ]));
        assert!(!env.keys().any(|k| k.starts_with("CLAUDE")));
        assert_eq!(env["HOME"], "/Users/k");
        assert_eq!(env["ANTHROPIC_API_KEY"], "theirs", "the person's own");
        assert_eq!(env["WORKFORCE_GATEWAY_URL"], "http://127.0.0.1:1");
        assert_eq!(env["DESK_HOME"], "/tmp/desk");
        assert_eq!(env["KEYBOARD_LAYOUT"], "uk");
        assert_eq!(env["TERM"], "xterm-256color");
    }

    /// What Desk Helper hands the hub, and the PTY holder's token, never
    /// reach a session, a terminal or a CLI the hub runs.
    #[test]
    fn cli_env_drops_the_hubs_secrets() {
        let secrets = [
            crate::holder::TOKEN_ENV,
            "WORKFORCE_GATEWAY_TOKEN",
            "WORKFORCE_JWT_SECRET",
            "WORKFORCE_VAULT_KEY",
            "WORKFORCE_VAULT_NEW_KEY",
            "WORKFORCE_PAIRING_TOKEN",
            "WORKFORCE_GOOGLE_CLIENT_SECRET",
            "WORKFORCE_VELLEV_API_KEY",
            "DESK_POSTGRES_PASSWORD",
        ];
        let env = cli_env(
            &secrets
                .iter()
                .map(|k| (k.to_string(), "s3cret".to_string()))
                .collect(),
        );
        for k in secrets {
            assert!(!env.contains_key(k), "{k}");
        }
        assert!(!env.values().any(|v| v == "s3cret"));
    }

    #[tokio::test]
    async fn sessions_running_at_shutdown_are_offered_back_after_a_restart() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            DeskStore::migrate(&pool).await.unwrap();
            let store = DeskStore::from_pool(pool.clone());
            let working = record_fixture("working");
            let mut idle = record_fixture("idle");
            idle.state = SessionState::Idle;
            let mut stopped = record_fixture("stopped");
            stopped.state = SessionState::Stopped;
            for r in [&working, &idle, &stopped] {
                store.put(r).await.unwrap();
            }

            let d = desk(pool.clone(), dir.path()).await;
            let mut offer: Vec<_> = d
                .restore_offer()
                .into_iter()
                .map(|s| (s.name, s.state))
                .collect();
            offer.sort_by(|a, b| a.0.cmp(&b.0));
            assert_eq!(
                offer,
                vec![
                    ("idle".to_string(), SessionState::Stopped),
                    ("working".to_string(), SessionState::Interrupted)
                ]
            );

            d.dismiss_restore();
            d.persisted().await;
            assert!(d.restore_offer().is_empty());
            let saved = DeskStore::from_pool(pool)
                .get(working.id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(saved.state, SessionState::Interrupted);
            assert!(!saved.restore_offer);
        })
        .await;
    }

    #[tokio::test]
    async fn a_session_the_holder_still_runs_is_never_resumed_a_second_time() {
        with_test_pool(build_pool, |pool| async move {
            let (hdir, socket, _holder_cancel) = crate::holder::tests::holder().await;
            let dir = tempfile::tempdir().unwrap();
            let mut opts = options(dir.path());
            opts.holder = Some(HolderOptions {
                socket: socket.clone(),
                token: crate::holder::tests::TOKEN.into(),
            });
            DeskStore::migrate(&pool).await.unwrap();
            let first_cancel = CancellationToken::new();
            let first = Desk::start(
                DeskStore::from_pool(pool.clone()),
                opts.clone(),
                Default::default(),
                first_cancel.clone(),
            )
            .await
            .unwrap();
            let s = new_session(&first, dir.path()).await;
            first.change(s.id, |r, _| r.cli_session_id = Some("cli-1".into()));
            first.persisted().await;
            first_cancel.cancel();
            tokio::time::sleep(Duration::from_millis(300)).await;

            // The next hub starts while the holder is out of its reach: the
            // session looks lost to it, though its process runs on.
            let away = hdir.path().join("away.sock");
            std::fs::rename(&socket, &away).unwrap();
            let second = Desk::start(
                DeskStore::from_pool(pool.clone()),
                opts.clone(),
                Default::default(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
            assert!(!second.view(s.id).unwrap().live);
            std::fs::rename(&away, &socket).unwrap();

            let refused = second.resume(s.id, None, None).await.unwrap_err();
            assert!(refused.to_string().contains("still running"), "{refused}");
            assert!(!second.view(s.id).unwrap().live, "a second one was started");
            let holder = Holder::connect(&socket, crate::holder::tests::TOKEN)
                .await
                .unwrap();
            let running = holder
                .list()
                .await
                .unwrap()
                .into_iter()
                .filter(|h| !h.exited && h.meta["session"].as_str() == Some(&s.id.to_string()))
                .count();
            assert_eq!(running, 1, "one process for the conversation");
        })
        .await;
    }

    #[tokio::test]
    async fn a_session_taken_back_asking_takes_only_what_its_boss_says_after_as_the_answer() {
        with_test_pool(build_pool, |pool| async move {
            let (_hdir, socket, _holder_cancel) = crate::holder::tests::holder().await;
            let dir = tempfile::tempdir().unwrap();
            let mut opts = options(dir.path());
            opts.restore = RestorePolicy::Auto;
            opts.holder = Some(HolderOptions {
                socket: socket.clone(),
                token: crate::holder::tests::TOKEN.into(),
            });
            DeskStore::migrate(&pool).await.unwrap();
            let bosses = |d: &Desk| {
                d.set_bosses(vec![Boss {
                    agent: "sarah".into(),
                    name: "Sarah".into(),
                    scope: crate::scope::Scope::Ungrouped,
                    level: "act".into(),
                    takes_questions: true,
                }]);
                By::manager("sarah", "Sarah", "Next step.")
            };
            let tell = |to: Uuid, text: &str| crate::line::Send::Tell {
                to: crate::line::Target::Session(to),
                text: text.into(),
                when: crate::line::When::Queue,
            };
            let first_cancel = CancellationToken::new();
            let first = Desk::start(
                DeskStore::from_pool(pool.clone()),
                opts.clone(),
                Floor::default(),
                first_cancel.clone(),
            )
            .await
            .unwrap();
            let by = bosses(&first);
            let s = new_session(&first, dir.path()).await;
            first
                .take_on(
                    s.id,
                    &by.party,
                    crate::charge::How::Handed,
                    &Default::default(),
                    &By::you(),
                )
                .await
                .unwrap();
            first.change(s.id, |r, _| r.state = SessionState::Working);
            let earlier = first
                .line_send(
                    Sender::Overseer(by.clone()),
                    tell(s.id, "When that is done, run the linter."),
                )
                .await
                .unwrap();
            post(
                &first,
                s.id,
                json!({"hook_event_name": "Stop",
                    "last_assistant_message": "The replica is ready. Should I switch reads to it?"}),
            )
            .await;
            assert_eq!(first.view(s.id).unwrap().state, SessionState::Asking);
            // Kept as asking, its process in the holder: then the hub goes,
            // and its hook port with it.
            let store = DeskStore::from_pool(pool.clone());
            eventually("kept as asking", async || {
                let r = store.get(s.id).await.ok()??;
                (r.state == SessionState::Asking).then_some(())
            })
            .await;
            let holder = first.holder().await.expect("a holder");
            eventually("in the holder", async || {
                let held = Desk::held_running(&holder, s.id).await.ok()?;
                (!held.is_empty()).then_some(())
            })
            .await;
            let port = first.0.hook_port;
            first_cancel.cancel();
            eventually("the last hub gone", async || {
                std::net::TcpListener::bind(("127.0.0.1", port)).ok().map(drop)
            })
            .await;

            let second = Desk::start(
                DeskStore::from_pool(pool.clone()),
                opts.clone(),
                Floor::default(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
            let by = bosses(&second);
            eventually("taken back, still asking", async || {
                let v = second.view(s.id).ok()?;
                (v.live && v.state == SessionState::Asking).then_some(())
            })
            .await;
            eventually("its boss runs it", async || {
                second.charge_of(s.id).filter(|c| c.live()).map(drop)
            })
            .await;
            let row = |id| {
                let d = second.clone();
                async move { d.0.store.line_message(id).await.unwrap().unwrap() }
            };
            // What its boss said before is never the answer to it: back in
            // its queue once it runs, it waits on the question.
            eventually("queued again, waiting on the question", async || {
                let m = row(earlier.id).await;
                (m.delivery == crate::line::Delivery::Queued
                    && second.line_waits(&m).await == Some(crate::line::Wait::Asking))
                .then_some(())
            })
            .await;
            assert_eq!(second.line_next(s.id, Duration::from_millis(300)).await, None);
            // What it says now, having read it, is.
            let after = second
                .line_send(Sender::Overseer(by), tell(s.id, "Yes, switch them."))
                .await
                .unwrap();
            assert_ne!(
                second.line_waits(&row(after.id).await).await,
                Some(crate::line::Wait::Asking),
                "its running boss answers it"
            );
            assert_eq!(
                second.line_waits(&row(earlier.id).await).await,
                Some(crate::line::Wait::Asking)
            );
        })
        .await;
    }

    #[tokio::test]
    async fn sessions_the_holder_kept_are_taken_back_as_they_were_after_a_hub_restart() {
        with_test_pool(build_pool, |pool| async move {
            let (_hdir, socket, holder_cancel) = crate::holder::tests::holder().await;
            let dir = tempfile::tempdir().unwrap();
            let mut opts = options(dir.path());
            opts.restore = RestorePolicy::Auto;
            opts.holder = Some(HolderOptions {
                socket: socket.clone(),
                token: crate::holder::tests::TOKEN.into(),
            });
            DeskStore::migrate(&pool).await.unwrap();
            let logged = Arc::new(Logged::default());
            let floor = || Floor {
                turns: Some(logged.clone()),
                ..Default::default()
            };
            let first_cancel = CancellationToken::new();
            let first = Desk::start(
                DeskStore::from_pool(pool.clone()),
                opts.clone(),
                floor(),
                first_cancel.clone(),
            )
            .await
            .unwrap();
            let s = new_session(&first, dir.path()).await;
            let token = token(&first, s.id);
            let pid = first.attach(s.id).unwrap().pid();
            post(
                &first,
                s.id,
                json!({"hook_event_name": "UserPromptSubmit", "prompt": "run the tests"}),
            )
            .await;
            let port = first.0.hook_port;
            let turns = first.open_turns();
            assert_eq!(turns.len(), 1, "its prompt began a turn");
            // Signed in again inside it, its transcript run on long since.
            let began = first.0.state.lock().live[&s.id].started_at;
            let transcript = dir.path().join("held.jsonl");
            let at = (Utc::now() + chrono::Duration::seconds(1)).to_rfc3339();
            let mut lines = vec![
                format!(r#"{{"type":"user","uuid":"in-1","timestamp":"{at}","message":{{"role":"user","content":"<command-name>/login</command-name>"}}}}"#),
                format!(r#"{{"type":"user","uuid":"in-1s","timestamp":"{at}","message":{{"role":"user","content":"<local-command-stdout>Login successful</local-command-stdout>"}}}}"#),
            ];
            lines.extend(std::iter::repeat_n(
                format!(r#"{{"type":"user","message":{{"role":"user","content":"{}"}}}}"#, "x".repeat(8192)),
                100,
            ));
            std::fs::write(&transcript, lines.join("\n")).unwrap();
            let path = transcript.to_string_lossy().into_owned();
            // On an account: only then is it read for one.
            first.change(s.id, |r, _| {
                r.transcript = Some(path);
                r.account = Some(Uuid::new_v4());
            });
            first.persisted().await;
            first_cancel.cancel();
            eventually("the first hub gone", async || {
                let released = first.0.holder.lock().is_none();
                (released && std::net::TcpListener::bind(("127.0.0.1", port)).is_ok()).then_some(())
            })
            .await;

            let second = Desk::start(
                DeskStore::from_pool(pool.clone()),
                opts.clone(),
                floor(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
            let v = second.view(s.id).unwrap();
            assert!(v.live, "taken back");
            assert_eq!(
                second.0.state.lock().live[&s.id].started_at,
                began,
                "its process started when it did, not when it was taken back"
            );
            // It counts on the CLI's own sign-in as soon as the login is
            // found; what it reports is filed once that sign-in is read (the
            // stand-in CLI never says: its read gives up after a while).
            for _ in 0..1600 {
                let filed = {
                    let st = second.0.state.lock();
                    st.relogged.contains(&s.id) && st.scan_pending.is_empty()
                };
                if filed {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            {
                let st = second.0.state.lock();
                assert!(
                    st.relogged.contains(&s.id),
                    "the login inside it is found however far back"
                );
                assert_eq!(st.logins_seen.get(&s.id).map(String::as_str), Some("in-1"));
                assert!(st.scan_pending.is_empty(), "what it reports is filed again");
            }
            assert_eq!(v.state, SessionState::Working, "not interrupted");
            assert!(second.restore_offer().is_empty(), "nothing to restore");
            assert_eq!(
                second.open_turns(),
                turns,
                "the turn it is in runs on the floor, as it does in the sidebar"
            );
            assert_eq!(
                second.attach(s.id).unwrap().pid(),
                pid,
                "the same process, not relaunched"
            );
            assert_eq!(second.0.hook_port, port, "hooks post where they did");
            // The hook URL the running CLI was given still works.
            let url = format!("http://127.0.0.1:{port}/hook/{}/{token}", s.id);
            let answer = reqwest::Client::new()
                .post(url)
                .json(&json!({"hook_event_name": "Stop", "last_assistant_message": "All green."}))
                .send()
                .await
                .unwrap();
            assert!(answer.status().is_success());
            let v = second.view(s.id).unwrap();
            assert_eq!(
                (v.state, v.last_reply.as_deref()),
                (SessionState::Done, Some("All green."))
            );
            let turn = turns.into_iter().next().unwrap();
            assert!(
                logs(&logged, |ops| ops.iter().any(|op| matches!(
                    op,
                    TurnOp::End { turn: t, outcome: Outcome::Finished, .. } if *t == turn
                )))
                .await,
                "and ends when it does"
            );

            // Stopping it ends the held process for good.
            second.stop(s.id, None).unwrap();
            for _ in 0..100 {
                if !second.view(s.id).unwrap().live {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            assert_eq!(second.view(s.id).unwrap().state, SessionState::Stopped);
            let h = crate::holder::Holder::connect(&socket, crate::holder::tests::TOKEN)
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert!(h.list().await.unwrap().is_empty());
            holder_cancel.cancel();
        })
        .await;
    }

    #[tokio::test]
    async fn a_held_session_recorded_as_another_terminals_is_never_closed_after_a_restart() {
        with_test_pool(build_pool, |pool| async move {
            let (_hdir, socket, holder_cancel) = crate::holder::tests::holder().await;
            let dir = tempfile::tempdir().unwrap();
            let mut opts = options(dir.path());
            opts.holder = Some(HolderOptions {
                socket: socket.clone(),
                token: crate::holder::tests::TOKEN.into(),
            });
            DeskStore::migrate(&pool).await.unwrap();
            let first_cancel = CancellationToken::new();
            let first = Desk::start(
                DeskStore::from_pool(pool.clone()),
                opts.clone(),
                Default::default(),
                first_cancel.clone(),
            )
            .await
            .unwrap();
            let s = new_session(&first, dir.path()).await;
            let pid = first.attach(s.id).unwrap().pid().unwrap() as i32;
            // As the hub of 16 Nov kept it: the holder's process, its record
            // another terminal's.
            first.change(s.id, |r, _| {
                r.cli_session_id = Some("cli-held".into());
                r.origin = Origin::External;
                r.external_pid = Some(pid);
                r.state = SessionState::Idle;
            });
            first.persisted().await;
            first_cancel.cancel();
            tokio::time::sleep(Duration::from_millis(300)).await;
            let kept = DeskStore::from_pool(pool.clone())
                .get(s.id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(kept.origin, Origin::External, "as the next hub reads it");

            let second = Desk::start(
                DeskStore::from_pool(pool.clone()),
                opts.clone(),
                Default::default(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
            let back = second.view(s.id).unwrap();
            assert!(back.live, "taken back");
            assert_eq!(back.origin, Origin::Desk, "the holder's process is Desk's");
            // `claude agents` lists it, running in the holder.
            let listed = adopt::parse(
                json!([{ "pid": pid, "cwd": s.cwd, "kind": "interactive",
                    "sessionId": "cli-held", "status": "idle" }])
                .to_string()
                .as_bytes(),
            )
            .unwrap();
            second.reconcile_external(listed).await;
            second.reconcile_external(Vec::new()).await;
            let v = second.view(s.id).unwrap();
            assert_ne!(v.state, SessionState::Closed, "its process still runs");
            assert!(v.live);
            assert_eq!(second.attach(s.id).unwrap().pid(), Some(pid as u32));
            second.persisted().await;
            let saved = DeskStore::from_pool(pool).get(s.id).await.unwrap().unwrap();
            assert_ne!(saved.state, SessionState::Closed);
            assert_eq!((saved.origin, saved.external_pid), (Origin::Desk, None));
            holder_cancel.cancel();
        })
        .await;
    }

    #[tokio::test]
    async fn a_session_the_holder_runs_is_never_another_terminals_when_the_hub_loses_it() {
        with_test_pool(build_pool, |pool| async move {
            let (_hdir, socket, holder_cancel) = crate::holder::tests::holder().await;
            let dir = tempfile::tempdir().unwrap();
            let mut opts = options(dir.path());
            opts.holder = Some(HolderOptions {
                socket: socket.clone(),
                token: crate::holder::tests::TOKEN.into(),
            });
            DeskStore::migrate(&pool).await.unwrap();
            let d = Desk::start(
                DeskStore::from_pool(pool),
                opts,
                Default::default(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
            let s = new_session(&d, dir.path()).await;
            let pid = d.attach(s.id).unwrap().pid().unwrap() as i32;
            d.change(s.id, |r, _| {
                r.cli_session_id = Some("cli-held".into());
                r.state = SessionState::Idle;
            });
            // Its link to the holder gone (as a lost connection leaves it):
            // the process runs on in the holder.
            let lost = d.0.state.lock().live.remove(&s.id);
            assert!(lost.is_some());
            drop(lost);
            let listed = adopt::parse(
                json!([{ "pid": pid, "cwd": s.cwd, "kind": "interactive",
                    "sessionId": "cli-held", "status": "busy" }])
                .to_string()
                .as_bytes(),
            )
            .unwrap();
            d.reconcile_external(listed).await;
            let v = d.view(s.id).unwrap();
            assert_eq!(v.origin, Origin::Desk, "the holder's child is Desk's");
            assert_ne!(v.state, SessionState::Closed);
            holder_cancel.cancel();
        })
        .await;
    }

    /// A session whose process outlived the hub's hold on it (its link to
    /// the holder ended first): a resume never starts a second engine beside
    /// a turn that may still run, and says what is true; a restart, or a
    /// resume once its turn had ended or it was stopped, ends that process
    /// (deaf to a hang-up) and starts again; ending it ends that process,
    /// as it does one the hub holds that is deaf to a hang-up. One being
    /// started is never taken for one lost.
    #[tokio::test]
    async fn a_process_that_outlived_the_hubs_hold_is_ended_before_its_session_goes_on() {
        with_test_pool(build_pool, |pool| async move {
            let (_hdir, socket, holder_cancel) = crate::holder::tests::holder().await;
            let dir = tempfile::tempdir().unwrap();
            let cli = dir.path().join("deaf-cli");
            workforce_common::executable::write(&cli, "#!/bin/sh\ntrap '' HUP\nexec sleep 60\n")
                .unwrap();
            let mut opts = options(dir.path());
            opts.programs = crate::testing::programs(cli.clone(), cli);
            opts.holder = Some(HolderOptions {
                socket,
                token: crate::holder::tests::TOKEN.into(),
            });
            DeskStore::migrate(&pool).await.unwrap();
            let d = Desk::start(
                DeskStore::from_pool(pool),
                opts,
                Default::default(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
            let s = new_session(&d, dir.path()).await;
            let lose = |state: SessionState| {
                let pid = d.attach(s.id).unwrap().pid().unwrap();
                d.change(s.id, |r, _| {
                    r.cli_session_id = Some("cli-held".into());
                    r.state = state;
                });
                drop(d.0.state.lock().live.remove(&s.id));
                pid
            };
            let gone = async |pid: u32| {
                for _ in 0..100 {
                    // SAFETY: kill with no signal only asks.
                    if unsafe { libc::kill(pid as i32, 0) } != 0 {
                        return true;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                false
            };

            let first = lose(SessionState::Interrupted);
            for state in [SessionState::Interrupted, SessionState::Working] {
                d.change(s.id, |r, _| r.state = state);
                let DeskError::Conflict(why) = d.resume(s.id, None, None).await.unwrap_err() else {
                    panic!("resumed beside its running turn");
                };
                assert!(why.contains("its turn may not be over"), "{why}");
                assert!(why.contains("restart the session"), "{why}");
                assert!(!why.contains("helper"), "{why}");
            }
            assert!(d.held_untaken(s.id).await, "nothing was ended");
            d.0.state.lock().starting.insert(s.id);
            assert!(!d.held_untaken(s.id).await, "its own start's");
            d.0.state.lock().starting.remove(&s.id);

            let v = d.restart(s.id, None, By::you()).await.unwrap();
            assert!(v.live);
            assert!(gone(first).await, "the kept process ended");

            for state in [SessionState::Stopped, SessionState::Done] {
                let kept = lose(state);
                assert!(d.resume(s.id, None, None).await.unwrap().live);
                assert!(gone(kept).await);
                assert!(!d.held_untaken(s.id).await);
            }

            // Ended (closed) by the person: the process it left is ended,
            // and so is one deaf to the hang-up it is ended with.
            let kept = lose(SessionState::Stopped);
            let ended = d.end(s.id, Some(By::you())).await.unwrap();
            assert_eq!(ended.state, SessionState::Closed);
            assert!(gone(kept).await, "an ended session's kept process ended");
            assert!(!d.held_untaken(s.id).await);
            assert!(d.restart(s.id, None, By::you()).await.unwrap().live);
            let deaf = d.attach(s.id).unwrap().pid().unwrap();
            assert_eq!(
                d.end(s.id, Some(By::you())).await.unwrap().state,
                SessionState::Closed
            );
            assert!(
                gone(deaf).await,
                "an ended session's process deaf to a hang-up ended"
            );
            assert!(d.restart(s.id, None, By::you()).await.unwrap().live);

            // Stopped as its link ends before its process: still ended.
            let third = d.attach(s.id).unwrap().pid().unwrap();
            d.stop(s.id, None).unwrap();
            drop(d.0.state.lock().live.remove(&s.id));
            assert!(
                gone(third).await,
                "a stop outlived by its process ends it firmly"
            );
            holder_cancel.cancel();
        })
        .await;
    }

    #[tokio::test]
    async fn a_stopping_hub_never_takes_the_holders_sessions_for_another_terminals() {
        with_test_pool(build_pool, |pool| async move {
            let (_hdir, socket, holder_cancel) = crate::holder::tests::holder().await;
            let dir = tempfile::tempdir().unwrap();
            let mut opts = options(dir.path());
            opts.holder = Some(HolderOptions {
                socket: socket.clone(),
                token: crate::holder::tests::TOKEN.into(),
            });
            DeskStore::migrate(&pool).await.unwrap();
            let cancel = CancellationToken::new();
            let d = Desk::start(
                DeskStore::from_pool(pool.clone()),
                opts,
                Default::default(),
                cancel.clone(),
            )
            .await
            .unwrap();
            let s = new_session(&d, dir.path()).await;
            let pid = d.attach(s.id).unwrap().pid().unwrap() as i32;
            d.change(s.id, |r, _| {
                r.cli_session_id = Some("cli-held".into());
                r.state = SessionState::Idle;
            });
            cancel.cancel();
            // Let go of every session, as a stopping hub does.
            for _ in 0..100 {
                if !d.view(s.id).unwrap().live {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert!(!d.view(s.id).unwrap().live);
            // A listing read as it stops: its process runs on in the holder.
            let listed = adopt::parse(
                json!([{ "pid": pid, "cwd": s.cwd, "kind": "interactive",
                    "sessionId": "cli-held", "status": "busy" }])
                .to_string()
                .as_bytes(),
            )
            .unwrap();
            d.reconcile_external(listed).await;
            d.reconcile_external(Vec::new()).await;
            let v = d.view(s.id).unwrap();
            assert_eq!((v.origin, v.state), (Origin::Desk, SessionState::Idle));
            d.persisted().await;
            let saved = DeskStore::from_pool(pool).get(s.id).await.unwrap().unwrap();
            assert_eq!((saved.origin, saved.external_pid), (Origin::Desk, None));
            holder_cancel.cancel();
        })
        .await;
    }

    #[test]
    fn only_a_restart_resumes_what_it_lost_without_asking() {
        assert!(restores_by_itself(RestorePolicy::Auto, false));
        assert!(restores_by_itself(RestorePolicy::Ask, true));
        assert!(
            !restores_by_itself(RestorePolicy::Ask, false),
            "a reboot asks"
        );
        assert!(!restores_by_itself(RestorePolicy::Off, true));
    }

    /// Two sessions in the holder; the hub stops and `ends` of them end
    /// while it is away; the next hub starts, at `Ask`.
    async fn restarted_with_ended(
        pool: workforce_postgres::PostgresPool,
        dir: &Path,
        ends: usize,
        lost_meanwhile: Option<&SessionRecord>,
    ) -> (
        Desk,
        Vec<(SessionView, u32)>,
        CancellationToken,
        tempfile::TempDir,
    ) {
        let (hdir, socket, holder_cancel) = crate::holder::tests::holder().await;
        let mut opts = options(dir);
        opts.holder = Some(HolderOptions {
            socket: socket.clone(),
            token: crate::holder::tests::TOKEN.into(),
        });
        DeskStore::migrate(&pool).await.unwrap();
        let first_cancel = CancellationToken::new();
        let first = Desk::start(
            DeskStore::from_pool(pool.clone()),
            opts.clone(),
            Default::default(),
            first_cancel.clone(),
        )
        .await
        .unwrap();
        let mut sessions = Vec::new();
        for n in 0..2 {
            let s = new_session(&first, dir).await;
            first.change(s.id, |r, _| {
                r.cli_session_id = Some(format!("cli-{n}"));
                r.state = SessionState::Idle;
            });
            let pid = first.attach(s.id).unwrap().pid().unwrap();
            sessions.push((s, pid));
        }
        first.persisted().await;
        first_cancel.cancel();
        tokio::time::sleep(Duration::from_millis(300)).await;
        let holder = Holder::connect(&socket, crate::holder::tests::TOKEN)
            .await
            .unwrap();
        for (s, _) in sessions.iter().rev().take(ends) {
            let id = s.id.to_string();
            let held = holder.list().await.unwrap();
            let h = held
                .iter()
                .find(|h| h.meta["session"].as_str() == Some(id.as_str()))
                .unwrap();
            holder.kill(h.id);
        }
        let mut running = 2;
        for _ in 0..250 {
            running = holder
                .list()
                .await
                .unwrap()
                .iter()
                .filter(|h| !h.exited)
                .count();
            if running == 2 - ends {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(
            running,
            2 - ends,
            "the ended ones ended while the hub was away"
        );
        holder.close();
        // Running when the last hub stopped, its process gone since.
        if let Some(r) = lost_meanwhile {
            DeskStore::from_pool(pool.clone()).put(r).await.unwrap();
        }
        let second = Desk::start(
            DeskStore::from_pool(pool.clone()),
            opts,
            Default::default(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        (second, sessions, holder_cancel, hdir)
    }

    #[tokio::test]
    async fn a_session_that_ended_while_the_hub_restarted_goes_on_by_itself() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let (d, sessions, holder_cancel, _hdir) =
                restarted_with_ended(pool, dir.path(), 1, None).await;
            let (kept, kept_pid) = &sessions[0];
            let (ended, ended_pid) = &sessions[1];
            assert_eq!(
                d.attach(kept.id).unwrap().pid(),
                Some(*kept_pid),
                "taken back"
            );
            let v = d.view(ended.id).unwrap();
            assert!(v.live, "resumed without asking: {:?}", v.state);
            assert_ne!(v.state, SessionState::Closed);
            assert_ne!(
                d.attach(ended.id).unwrap().pid(),
                Some(*ended_pid),
                "a new process"
            );
            assert!(d.restore_offer().is_empty(), "nothing left to bring back");
            holder_cancel.cancel();
        })
        .await;
    }

    #[tokio::test]
    async fn what_a_reboot_offered_is_still_offered_after_a_later_restart() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let store = DeskStore::from_pool(pool.clone());
            DeskStore::migrate(&pool).await.unwrap();
            // Offered after a reboot, and left: the person hasn't taken it.
            let offered = SessionRecord {
                state: SessionState::Stopped,
                restore_offer: true,
                // A folder that exists: a wrongful resume would start it.
                cwd: dir.path().display().to_string(),
                ..crate::store::tests::record_fixture("offered")
            };
            store.put(&offered).await.unwrap();
            let (d, _, holder_cancel, _hdir) =
                restarted_with_ended(pool, dir.path(), 1, None).await;
            assert!(
                !d.view(offered.id).unwrap().live,
                "never started on its own"
            );
            assert!(
                d.restore_offer().iter().any(|o| o.id == offered.id),
                "still offered"
            );
            holder_cancel.cancel();
        })
        .await;
    }

    #[tokio::test]
    async fn another_terminals_session_lost_in_a_restart_is_offered_not_resumed() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let elsewhere = SessionRecord {
                origin: Origin::External,
                state: SessionState::Idle,
                cli_session_id: Some("cli-iterm".into()),
                external_pid: None,
                terminal_id: None,
                cwd: dir.path().display().to_string(),
                ..crate::store::tests::record_fixture("iterm")
            };
            let (d, _, holder_cancel, _hdir) =
                restarted_with_ended(pool, dir.path(), 1, Some(&elsewhere)).await;
            let v = d.view(elsewhere.id).unwrap();
            assert!(!v.live, "never started by Desk on its own");
            assert!(
                d.restore_offer().iter().any(|o| o.id == elsewhere.id),
                "offered"
            );
            holder_cancel.cancel();
        })
        .await;
    }

    #[tokio::test]
    async fn when_none_of_the_holders_sessions_outlived_the_hub_the_lost_ones_are_offered() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let (d, sessions, holder_cancel, _hdir) =
                restarted_with_ended(pool, dir.path(), 2, None).await;
            for (s, _) in &sessions {
                let v = d.view(s.id).unwrap();
                assert!(!v.live);
                assert_eq!(v.state, SessionState::Stopped, "kept, never closed");
            }
            assert_eq!(d.restore_offer().len(), 2, "the person is asked");
            holder_cancel.cancel();
        })
        .await;
    }

    #[tokio::test]
    async fn claude_code_follows_desks_terminal_unless_the_person_set_a_theme() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let home = dir.path().join("home");
            std::fs::create_dir(&home).unwrap();
            // Records its arguments and what it reads light or dark from,
            // there once they are whole.
            let cli = dir.path().join("recording-cli");
            let out = dir.path().join("launched");
            workforce_common::executable::write(
                &cli,
                format!(
                    "#!/bin/sh\nprintf '%s\\n' \"$COLORFGBG\" \"$@\" > '{out}.'$$\n\
                     mv '{out}.'$$ '{out}'\nexec sleep 60\n",
                    out = out.display()
                ),
            )
            .unwrap();
            let mut opts = options(dir.path());
            opts.programs = crate::testing::programs(cli, fake_cli(dir.path()));
            opts.env
                .insert("HOME".into(), home.to_string_lossy().into_owned());
            DeskStore::migrate(&pool).await.unwrap();
            let d = Desk::start(
                DeskStore::from_pool(pool.clone()),
                opts,
                Default::default(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
            let day = crate::vt::Colors {
                foreground: "#24251F".into(),
                background: "#FFFFFF".into(),
                cursor: "#3F5A06".into(),
                ansi: vec!["#1B1C18".into(); 16],
                ground: crate::vt::Ground::Light,
            };
            assert!(matches!(
                d.set_terminal_colors(crate::vt::Colors {
                    ansi: vec![],
                    ..day.clone()
                })
                .await,
                Err(DeskError::Invalid(_))
            ));
            d.set_terminal_colors(day).await.unwrap();
            let launched = || async {
                for _ in 0..100 {
                    if let Ok(text) = std::fs::read_to_string(&out) {
                        if text.contains("--settings") {
                            std::fs::remove_file(&out).unwrap();
                            return text;
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(30)).await;
                }
                panic!("the CLI never started");
            };
            let settings = |text: &str| -> Value {
                let lines: Vec<&str> = text.lines().collect();
                let at = lines.iter().position(|l| *l == "--settings").unwrap();
                serde_json::from_str(&std::fs::read_to_string(lines[at + 1]).unwrap()).unwrap()
            };

            // No theme of the person's: it follows the terminal.
            let s = new_session(&d, dir.path()).await;
            let text = launched().await;
            assert_eq!(text.lines().next(), Some("0;15"), "COLORFGBG says light");
            assert_eq!(settings(&text)["theme"], "auto");
            assert_eq!(s.fixed_ground, None, "it follows the terminal as it runs");
            let config: Value =
                serde_json::from_str(&std::fs::read_to_string(home.join(".claude.json")).unwrap())
                    .unwrap();
            assert_eq!(
                config["theme"], "auto",
                "its onboarding is settled to follow too"
            );

            // One the person set is theirs.
            std::fs::write(
                home.join(".claude.json"),
                r#"{"hasCompletedOnboarding":true,"theme":"dark-daltonized"}"#,
            )
            .unwrap();
            new_session(&d, dir.path()).await;
            let text = launched().await;
            assert!(settings(&text).get("theme").is_none());

            // So is one `/theme` wrote to its settings: the flag would beat it.
            std::fs::write(
                home.join(".claude.json"),
                r#"{"hasCompletedOnboarding":true}"#,
            )
            .unwrap();
            std::fs::create_dir_all(home.join(".claude")).unwrap();
            std::fs::write(home.join(".claude/settings.json"), r#"{"theme":"light"}"#).unwrap();
            new_session(&d, dir.path()).await;
            let text = launched().await;
            assert!(settings(&text).get("theme").is_none());
            let config: Value =
                serde_json::from_str(&std::fs::read_to_string(home.join(".claude.json")).unwrap())
                    .unwrap();
            assert!(config.get("theme").is_none(), "the config is left alone");
        })
        .await;
    }

    #[tokio::test]
    async fn a_session_finds_claude_code_set_up_and_its_folder_trusted_only_when_the_person_chose_it(
    ) {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let home = dir.path().join("home");
            std::fs::create_dir(&home).unwrap();
            let config = home.join(".claude.json");
            std::fs::write(&config, r#"{"userID":"u1","theme":"light"}"#).unwrap();
            let mut opts = options(dir.path());
            opts.env
                .insert("HOME".into(), home.to_string_lossy().into_owned());
            DeskStore::migrate(&pool).await.unwrap();
            let d = Desk::start(
                DeskStore::from_pool(pool.clone()),
                opts,
                Floor {
                    turns: None,
                    plans: None,
                    pricer: None,
                    redactor: None,
                    index: None,
                    deriver: None,
                    accountant: None,
                },
                CancellationToken::new(),
            )
            .await
            .unwrap();
            let repo = dir.path().join("acme-api");
            std::fs::create_dir(&repo).unwrap();
            for args in [
                &["init", "-q", "-b", "main"][..],
                &[
                    "-c",
                    "user.email=d@e",
                    "-c",
                    "user.name=d",
                    "commit",
                    "-q",
                    "--allow-empty",
                    "-m",
                    "init",
                ],
            ] {
                let ok = std::process::Command::new("git")
                    .arg("-C")
                    .arg(&repo)
                    .args(args)
                    .status()
                    .unwrap();
                assert!(ok.success());
            }
            let elsewhere = dir.path().join("acme-web");
            std::fs::create_dir(&elsewhere).unwrap();
            let new = |cwd: &Path, worktree: Option<&str>| NewSession {
                fresh_worktree: false,
                worktree_beside: false,
                engine: Engine::Claude,
                view: None,
                name: "login-race".into(),
                cwd: cwd.to_string_lossy().into_owned(),
                goal: String::new(),
                worktree: worktree.map(str::to_string),
                prompt: None,
                approvals: None,
                approve_for_me: false,
                fast: false,
                model: None,
                account: None,
                env: Default::default(),
                group: None,
                review_of: None,
            };
            let trusted = |cwd: &str| {
                let doc: Value =
                    serde_json::from_str(&std::fs::read_to_string(&config).unwrap()).unwrap();
                let real = std::fs::canonicalize(cwd).unwrap();
                doc["projects"][real.to_str().unwrap()]["hasTrustDialogAccepted"].clone()
            };
            // An agent's start: onboarding, and no trust it wasn't given.
            let agent = d
                .create(
                    new(&elsewhere, None),
                    Some(By::manager("scout", "Scout", "")),
                )
                .await
                .unwrap();
            let doc: Value =
                serde_json::from_str(&std::fs::read_to_string(&config).unwrap()).unwrap();
            assert_eq!(doc["hasCompletedOnboarding"], Value::Bool(true));
            assert_eq!(doc["theme"], "light", "the person's theme is kept");
            assert_eq!(doc["userID"], "u1");
            assert_eq!(
                trusted(&agent.cwd),
                Value::Null,
                "an agent's start trusts nothing"
            );

            let plain = d.create_chosen(new(&repo, None), false).await.unwrap();
            let in_worktree = d
                .create_chosen(new(&repo, Some("desk/login-race")), false)
                .await
                .unwrap();
            assert!(in_worktree.cwd.contains("/.worktrees/"));
            for s in [&plain, &in_worktree] {
                assert_eq!(trusted(&s.cwd), Value::Bool(true), "{} is trusted", s.cwd);
            }
            d.persisted().await;
            let kept = DeskStore::from_pool(pool.clone());
            assert!(kept.get(plain.id).await.unwrap().unwrap().folder_chosen);
            assert!(!kept.get(agent.id).await.unwrap().unwrap().folder_chosen);
        })
        .await;
    }

    #[tokio::test]
    async fn without_its_holder_the_hub_runs_terminals_itself() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let mut opts = options(dir.path());
            opts.holder = Some(HolderOptions {
                socket: dir.path().join("nobody.sock"),
                token: "irrelevant-token-123".into(),
            });
            DeskStore::migrate(&pool).await.unwrap();
            let d = Desk::start(
                DeskStore::from_pool(pool),
                opts,
                Default::default(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
            let s = new_session(&d, dir.path()).await;
            assert!(s.live);
        })
        .await;
    }

    /// Keeps every reading the desk passes on.
    #[derive(Default)]
    struct Readings(Mutex<Vec<(LocalPlan, Value, crate::usage::LocalAccount)>>);

    impl PlanSink for Readings {
        fn local(&self, plan: LocalPlan, payload: Value, account: crate::usage::LocalAccount) {
            self.0.lock().push((plan, payload, account));
        }
    }

    /// A stand-in for both CLIs that answers who it is signed in as, and
    /// otherwise keeps its environment where the test reads it.
    fn signed_in_cli(dir: &Path) -> PathBuf {
        let path = dir.join("signed-in-cli");
        workforce_common::executable::write(
            &path,
            format!(
                "#!/bin/sh\ncase \"$1 $2\" in\n\
                 '--version ') echo '2.1.300 (Claude Code)' ;;\n\
                 'auth status') echo '{{\"loggedIn\":true,\"authMethod\":\"claude.ai\",\"orgId\":\"org-1\",\"email\":\"person@example.com\",\"subscriptionType\":\"max\"}}' ;;\n\
                 'login status') echo 'Logged in using ChatGPT' >&2 ;;\n\
                 *) env > \"{}/env-$$\"; exec sleep 60 ;;\n\
                 esac\n",
                dir.display()
            ),
        )
        .unwrap();
        path
    }

    #[tokio::test]
    async fn this_macs_plan_readings_reach_the_hub_as_its_sign_in() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            DeskStore::migrate(&pool).await.unwrap();
            let readings = Arc::new(Readings::default());
            let cli = signed_in_cli(dir.path());
            let d = Desk::start(
                DeskStore::from_pool(pool),
                Options {
                    programs: crate::testing::programs(cli.clone(), cli),
                    ..options(dir.path())
                },
                Floor {
                    turns: None,
                    plans: Some(readings.clone()),
                    pricer: None,
                    redactor: None,
                    index: None,
                    deriver: None,
                    accountant: None,
                },
                CancellationToken::new(),
            )
            .await
            .unwrap();
            let max = crate::usage::LocalAccount {
                ids: vec!["org-1".into(), "person@example.com".into()],
                plan: Some("max".into()),
            };
            for _ in 0..200 {
                if d.sign_ins().of(Engine::Codex).on_plan() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            let ins = d.sign_ins();
            assert_eq!(ins.of(Engine::Claude).plan_account(), Some(max.clone()));
            assert!(ins.of(Engine::Codex).on_plan(), "Codex says it on stderr");
            let engines = d.engines();
            let claude = engines.iter().find(|e| e.engine == Engine::Claude).unwrap();
            assert_eq!(
                (claude.installed, claude.version.map(|v| v.to_string())),
                (Some(true), Some("2.1.300".to_string()))
            );
            let gemini = engines.iter().find(|e| e.engine == Engine::Gemini).unwrap();
            assert_eq!(
                (gemini.installed, gemini.views.len()),
                (None, 0),
                "no program named, never run"
            );

            let s = d
                .create(
                    NewSession {
                        fresh_worktree: false,
                        worktree_beside: false,
                        engine: Engine::Claude,
                        view: None,
                        name: "auth-fix".into(),
                        cwd: dir.path().to_string_lossy().into_owned(),
                        goal: String::new(),
                        worktree: None,
                        prompt: None,
                        approvals: None,
                        approve_for_me: false,
                        fast: false,
                        model: None,
                        account: None,
                        env: BTreeMap::from([(PLUGIN_DIRS.into(), "/plugins/desk".into())]),
                        group: None,
                        review_of: None,
                    },
                    None,
                )
                .await
                .unwrap();
            let spawned = loop {
                let found = std::fs::read_dir(dir.path())
                    .unwrap()
                    .flatten()
                    .find(|e| e.file_name().to_string_lossy().starts_with("env-"))
                    .and_then(|e| std::fs::read_to_string(e.path()).ok())
                    .filter(|env| env.contains("DESK_HOOK_FILE"));
                if let Some(env) = found {
                    break env;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            };
            let file = format!("/{}.claude-hook", s.id.simple());
            assert!(
                spawned.lines().any(|l| l.starts_with("DESK_HOOK_FILE=") && l.ends_with(&file)),
                "{spawned}"
            );
            let token = d.0.state.lock().live[&s.id].token.clone();
            assert!(!spawned.contains(&token), "only the file says it");
            assert!(spawned.contains("CLAUDE_CODE_PLUGIN_DIRS=/plugins/desk"), "{spawned}");

            let limits = json!([{"kind": "five_hour", "percentUsed": 62, "resetsAt": "2026-10-29T19:10:00Z"}]);
            post(&d, s.id, json!({"hook_event_name": "DeskUsage", "rate_limits": limits})).await;
            // Kept by the account the sign-in is (its identity), whichever
            // credential of it reports.
            let identity = crate::identity::Identity::of("org-1", "person@example.com").unwrap();
            assert_eq!(
                readings.0.lock().clone(),
                [(
                    LocalPlan::Claude,
                    limits,
                    crate::usage::LocalAccount {
                        ids: vec![identity.plan_id()],
                        plan: Some("max".into()),
                    }
                )],
                "the reading is the session's sign-in's"
            );
            assert_eq!(d.view(s.id).unwrap().state, SessionState::Starting, "and changes nothing of it");

            assert!(d
                .create(
                    NewSession {
                        fresh_worktree: false,
                        worktree_beside: false,
                        engine: Engine::Claude,
                        view: None,
                        name: "bad".into(),
                        cwd: dir.path().to_string_lossy().into_owned(),
                        goal: String::new(),
                        worktree: None,
                        prompt: None,
                        approvals: None,
                        approve_for_me: false,
                        fast: false,
                        model: None,
                        account: None,
                        env: BTreeMap::from([("NOT A NAME".into(), "x".into())]),
                        group: None,
                        review_of: None,
                    },
                    None,
                )
                .await
                .is_err());
        })
        .await;
    }

    #[tokio::test]
    async fn what_desk_adds_to_sessions_outlives_the_hub() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            DeskStore::migrate(&pool).await.unwrap();
            let cli = signed_in_cli(dir.path());
            let opts = || Options {
                programs: crate::testing::programs(cli.clone(), cli.clone()),
                ..options(dir.path())
            };
            let no_floor = || Floor {
                turns: None,
                plans: None,
                pricer: None,
                redactor: None,
                index: None,
                deriver: None,
                accountant: None,
            };
            let d = Desk::start(
                DeskStore::from_pool(pool.clone()),
                opts(),
                no_floor(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
            let added = BTreeMap::from([(PLUGIN_DIRS.to_string(), "/plugins/desk".to_string())]);
            d.create(
                NewSession {
                    fresh_worktree: false,
                    worktree_beside: false,
                    engine: Engine::Claude,
                    view: None,
                    name: "auth-fix".into(),
                    cwd: dir.path().to_string_lossy().into_owned(),
                    goal: String::new(),
                    worktree: None,
                    prompt: None,
                    approvals: None,
                    approve_for_me: false,
                    fast: false,
                    model: None,
                    account: None,
                    env: added.clone(),
                    group: None,
                    review_of: None,
                },
                None,
            )
            .await
            .unwrap();
            let store = DeskStore::from_pool(pool.clone());
            for _ in 0..200 {
                if !kept_session_env(&store).await.is_empty() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            assert_eq!(kept_session_env(&store).await, added);

            let again = Desk::start(store, opts(), no_floor(), CancellationToken::new())
                .await
                .unwrap();
            assert_eq!(
                again
                    .with_added(&again.0.state.lock().session_env.clone())
                    .get(PLUGIN_DIRS),
                Some(&"/plugins/desk".to_string()),
                "a session the hub starts or resumes after a restart loads Desk's plugin"
            );
        })
        .await;
    }

    /// Keeps every op the desk logs, and reads back the turns they make.
    #[derive(Default)]
    pub(super) struct Logged(pub(super) Mutex<Vec<TurnOp>>);

    #[async_trait::async_trait]
    impl TurnLog for Logged {
        fn send(&self, op: TurnOp) {
            self.0.lock().push(op);
        }

        async fn relevant(
            &self,
            _: &crate::floor::Scope,
            _: DateTime<Utc>,
        ) -> eyre::Result<Vec<crate::floor::Turn>> {
            Ok(self.0.lock().iter().fold(Vec::new(), crate::floor::apply))
        }
    }

    /// Whether what `logged` holds comes to satisfy `f`.
    pub(super) async fn logs(logged: &Logged, f: impl Fn(&[TurnOp]) -> bool) -> bool {
        for _ in 0..200 {
            if f(&logged.0.lock()) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        false
    }

    /// A stand-in for Claude Code that leaves one of its Bash tool shells
    /// running, its pid where the test reads it once it runs as that shell.
    fn shell_cli(dir: &Path) -> PathBuf {
        let path = dir.join("shell-cli");
        workforce_common::executable::write(
            &path,
            format!(
                "#!/bin/sh\n/bin/sh -c 'echo $$ > \"$1\"; sleep 60; true' \
                 {dir}/shell-snapshots/snapshot-zsh-1.sh \"{dir}/shell-$$\" &\nexec sleep 60\n",
                dir = dir.display()
            ),
        )
        .unwrap();
        path
    }

    #[tokio::test]
    async fn looks_that_miss_a_reported_shell_say_nothing_until_it_is_taken_to_have_ended() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            DeskStore::migrate(&pool).await.unwrap();
            let d = Desk::start(
                DeskStore::from_pool(pool),
                Options {
                    sight: SightOptions {
                        shell_unseen: Duration::ZERO,
                        ..SightOptions::default()
                    },
                    ..options(dir.path())
                },
                Floor::default(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
            let s = new_session(&d, dir.path()).await;
            post(
                &d,
                s.id,
                json!({"hook_event_name": "UserPromptSubmit", "prompt": "start the server"}),
            )
            .await;
            post(
                &d,
                s.id,
                json!({"hook_event_name": "Stop", "last_assistant_message": "Started.",
                "background_tasks": [{"id": "b1", "type": "shell", "status": "running"}]}),
            )
            .await;
            let before = d.view(s.id).unwrap();
            assert_eq!((before.state, before.waiting_on()), (SessionState::Done, 1));
            let (_, mut events) = d.subscribe();
            let said = |events: &mut broadcast::Receiver<DeskEvent>| {
                std::iter::from_fn(|| events.try_recv().ok())
                    .filter(|e| matches!(e, DeskEvent::Session { session } if session.id == s.id))
                    .count()
            };

            d.look_at_background(&[s.id]).await;
            assert_eq!(
                said(&mut events),
                0,
                "a look that misses the shell changes nothing a Desk sees"
            );
            assert_eq!(
                d.view(s.id).unwrap(),
                before,
                "nor when it was last changed"
            );

            let mut looks = 1;
            while d.view(s.id).unwrap().waiting_on() > 0 && looks < 10 {
                d.look_at_background(&[s.id]).await;
                looks += 1;
            }
            assert_eq!(
                d.view(s.id).unwrap().waiting_on(),
                0,
                "missed look after look, it ended"
            );
            assert_eq!(
                said(&mut events),
                1,
                "only the look that took it to have ended said so"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn work_a_turn_left_running_keeps_it_from_done_until_the_last_of_it_ends() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            DeskStore::migrate(&pool).await.unwrap();
            let logged = Arc::new(Logged::default());
            let d = Desk::start(
                DeskStore::from_pool(pool),
                Options {
                    sight: SightOptions {
                        shell_unseen: Duration::ZERO,
                        ..SightOptions::default()
                    },
                    ..options(dir.path()).with_program(Engine::Claude, shell_cli(dir.path()))
                },
                Floor {
                    turns: Some(logged.clone()),
                    plans: None,
                    pricer: None,
                    redactor: None,
                    index: None,
                    deriver: None,
                    accountant: None,
                },
                CancellationToken::new(),
            )
            .await
            .unwrap();
            let shell_of = |id: Uuid| {
                let cli = d.0.state.lock().live[&id].pty.pid().unwrap();
                let file = dir.path().join(format!("shell-{cli}"));
                (0..200)
                    .find_map(|_| {
                        let pid = std::fs::read_to_string(&file)
                            .ok()
                            .and_then(|p| p.trim().parse::<i32>().ok());
                        if pid.is_none() {
                            std::thread::sleep(Duration::from_millis(25));
                        }
                        pid
                    })
                    .expect("the shell started")
            };

            let s = new_session(&d, dir.path()).await;
            let shell = shell_of(s.id);
            post(&d, s.id, json!({"hook_event_name": "UserPromptSubmit", "prompt": "start the server and a check"})).await;
            post(&d, s.id, json!({"hook_event_name": "Stop", "last_assistant_message": "Started both.",
                "background_tasks": [
                    {"id": "a1", "type": "subagent", "status": "running"},
                    {"id": "b1", "type": "shell", "status": "running"}],
                "session_crons": []})).await;
            let v = d.view(s.id).unwrap();
            assert_eq!((v.state, v.waiting_on()), (SessionState::Done, 2), "not done");
            let ended = || {
                logged
                    .0
                    .lock()
                    .iter()
                    .filter(|op| matches!(op, TurnOp::End { .. }))
                    .count()
            };
            assert!(
                logs(&logged, |ops| ops
                    .iter()
                    .any(|op| matches!(op, TurnOp::Background { count: 2, .. })))
                .await
            );
            assert_eq!(ended(), 0);

            post(&d, s.id, json!({"hook_event_name": "PreToolUse", "agent_id": "a1", "tool_name": "Bash", "tool_input": {"command": "cargo test"}})).await;
            assert_eq!(
                d.view(s.id).unwrap().state,
                SessionState::Done,
                "the sub-agent's tool is its own, not the session working"
            );
            unsafe { libc::kill(shell, libc::SIGKILL) };
            for _ in 0..200 {
                d.look_at_background(&[s.id]).await;
                if d.view(s.id).unwrap().waiting_on() == 1 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            assert_eq!(d.view(s.id).unwrap().waiting_on(), 1, "the shell is gone");

            post(&d, s.id, json!({"hook_event_name": "SubagentStop", "agent_id": "a1"})).await;
            assert_eq!(
                d.view(s.id).unwrap().state,
                SessionState::Working,
                "Claude Code goes on once the last of it ends"
            );
            post(&d, s.id, json!({"hook_event_name": "UserPromptSubmit",
                "prompt": "<task-notification>\n<task-id>a1</task-id>\n<status>completed</status>\n</task-notification>"})).await;
            assert_eq!(
                d.view(s.id).unwrap().last_prompt.as_deref(),
                Some("start the server and a check"),
                "its own prompt is not the person's"
            );
            assert_eq!(ended(), 0);
            post(&d, s.id, json!({"hook_event_name": "Stop", "last_assistant_message": "Both done.",
                "background_tasks": []})).await;
            let v = d.view(s.id).unwrap();
            assert_eq!((v.state, v.background), (SessionState::Done, None));
            assert!(
                logs(&logged, |ops| ops.iter().any(|op| matches!(op, TurnOp::End { .. }))).await,
                "the turn ended"
            );
            assert_eq!(ended(), 1, "one turn, ended once");
            assert_eq!(
                logged
                    .0
                    .lock()
                    .iter()
                    .filter(|op| matches!(op, TurnOp::Begin { .. }))
                    .count(),
                1
            );

            let older = new_session(&d, dir.path()).await;
            shell_of(older.id);
            post(&d, older.id, json!({"hook_event_name": "UserPromptSubmit", "prompt": "serve it"})).await;
            post(&d, older.id, json!({"hook_event_name": "Stop", "last_assistant_message": "Serving."})).await;
            assert_eq!(
                d.view(older.id).unwrap().waiting_on(),
                1,
                "a CLI that reports nothing: its shell is found running"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_forgotten_session_leaves_no_turn_running() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            DeskStore::migrate(&pool).await.unwrap();
            let logged = Arc::new(Logged::default());
            let d = Desk::start(
                DeskStore::from_pool(pool),
                options(dir.path()),
                Floor {
                    turns: Some(logged.clone()),
                    plans: None,
                    pricer: None,
                    redactor: None,
                    index: None,
                    deriver: None,
                    accountant: None,
                },
                CancellationToken::new(),
            )
            .await
            .unwrap();
            let s = new_session(&d, dir.path()).await;
            post(
                &d,
                s.id,
                json!({"hook_event_name": "UserPromptSubmit", "prompt": "run the tests"}),
            )
            .await;
            assert_eq!(d.open_turns().len(), 1);
            d.forget(s.id).await.unwrap();
            assert!(d.open_turns().is_empty(), "nothing runs it");
            assert!(
                logs(&logged, |ops| ops.iter().any(|op| matches!(
                    op,
                    TurnOp::End {
                        outcome: Outcome::Stopped,
                        ..
                    }
                )) && ops
                    .iter()
                    .any(|op| matches!(op, TurnOp::Settle { .. })))
                .await,
                "its turn ended, and what it asked with it"
            );
        })
        .await;
    }

    /// A session's process is gone before Desk has said its run over: one
    /// started again at once waits for that, or it would run on read as
    /// stopped, and what Desk types into it would wait for good.
    #[tokio::test]
    async fn a_session_started_again_at_once_is_never_said_stopped_by_its_run_before() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let d = desk(pool, dir.path()).await;
            let s = new_session(&d, dir.path()).await;
            let up = json!({"hook_event_name": "SessionStart", "session_id": s.id.to_string()});
            post(&d, s.id, up.clone()).await;
            d.0.state.lock().run_end_delay = Some(Duration::from_millis(600));

            let mut events = d.events();
            d.restart(s.id, None, By::you()).await.unwrap();
            let said: Vec<SessionState> = std::iter::from_fn(|| events.try_recv().ok())
                .filter_map(|e| match e {
                    DeskEvent::Session { session } if session.id == s.id => Some(session.state),
                    _ => None,
                })
                .collect();
            let stopped = said.iter().rposition(|s| *s == SessionState::Stopped);
            let starting = said.iter().position(|s| *s == SessionState::Starting);
            assert!(
                stopped.zip(starting).is_some_and(|(end, next)| end < next),
                "{said:?}"
            );
            post(&d, s.id, up).await;
            assert_eq!(d.view(s.id).unwrap().state, SessionState::Idle);
        })
        .await;
    }

    #[tokio::test]
    async fn hooks_drive_the_session_through_its_states() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let d = desk(pool, dir.path()).await;
            let s = new_session(&d, dir.path()).await;
            assert!(s.live);
            assert_eq!(s.cli_session_id.as_deref(), Some(s.id.to_string().as_str()));

            let transcript = dir.path().join("t.jsonl");
            std::fs::write(
                &transcript,
                r#"{"type":"assistant","message":{"content":[{"type":"text","text":"All green."}]}}"#,
            )
            .unwrap();
            post(&d, s.id, json!({"hook_event_name": "SessionStart", "session_id": s.id.to_string(), "transcript_path": transcript})).await;
            assert_eq!(d.view(s.id).unwrap().state, SessionState::Idle);

            post(&d, s.id, json!({"hook_event_name": "UserPromptSubmit", "prompt": "run the tests"})).await;
            post(&d, s.id, json!({"hook_event_name": "PreToolUse", "tool_name": "Bash", "tool_input": {"command": "cargo test"}})).await;
            let v = d.view(s.id).unwrap();
            assert_eq!((v.state, v.last_prompt.as_deref(), v.current_tool.as_deref()),
                (SessionState::Working, Some("run the tests"), Some("Bash(cargo test)")));

            post(&d, s.id, json!({"hook_event_name": "Stop"})).await;
            assert_eq!(d.view(s.id).unwrap().last_reply.as_deref(), Some("All green."));
            post(&d, s.id, json!({"hook_event_name": "Stop", "last_assistant_message": "Pushed."})).await;
            let v = d.view(s.id).unwrap();
            assert_eq!((v.state, v.last_reply.as_deref(), v.current_tool), (SessionState::Done, Some("Pushed."), None));

            assert!(d.hook(s.id, "wrong-token", b"{}").await.is_none());
        })
        .await;
    }

    /// What a session is unread by: its turn ending by itself, not your
    /// prompt, its work, your Stop, nor a restart that lost it.
    #[tokio::test]
    async fn a_session_is_unread_by_what_it_did_not_by_what_was_done_to_it() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let d = desk(pool.clone(), dir.path()).await;
            // Desk begins keeping read points: what's older counts as read.
            let crew = super::unread::tests::NoCrew;
            d.unread(&crew, YOU).await.unwrap();
            let s = new_session(&d, dir.path()).await;
            post(&d, s.id, json!({"hook_event_name": "SessionStart", "session_id": s.id.to_string()})).await;
            post(&d, s.id, json!({"hook_event_name": "UserPromptSubmit", "prompt": "run the tests"})).await;
            post(&d, s.id, json!({"hook_event_name": "PreToolUse", "tool_name": "Bash", "tool_input": {"command": "cargo test"}})).await;
            assert_eq!(d.attention_at(s.id), None, "starting and working are not");

            post(&d, s.id, json!({"hook_event_name": "Stop", "last_assistant_message": "All green."})).await;
            let finished = d.attention_at(s.id).expect("its turn ended");
            assert_eq!(d.view(s.id).unwrap().state, SessionState::Done);

            post(&d, s.id, json!({"hook_event_name": "UserPromptSubmit", "prompt": "push it"})).await;
            post(&d, s.id, json!({"hook_event_name": "PreToolUse", "tool_name": "Bash", "tool_input": {"command": "git push"}})).await;
            assert_eq!(d.attention_at(s.id), Some(finished), "your prompt and its work are not");

            d.stop(s.id, Some(By::you())).unwrap();
            for _ in 0..100 {
                if !d.view(s.id).unwrap().live {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            assert_eq!(d.view(s.id).unwrap().state, SessionState::Stopped);
            assert_eq!(d.attention_at(s.id), Some(finished), "your Stop is not");

            // The summary counts it from its turn's end, not from your Stop,
            // and once that's read your Stop leaves it read.
            let listed = d.unread(&crew, YOU).await.unwrap().sessions;
            assert_eq!(
                listed.iter().map(|u| (u.id, u.since)).collect::<Vec<_>>(),
                vec![(s.id, finished)]
            );
            d.put_reads(
                YOU,
                &[crate::reads::ReadPut {
                    place: crate::reads::ReadPlace::Session(s.id),
                    point: crate::reads::ReadPoint {
                        at: finished,
                        message: None,
                    },
                    mark: crate::reads::Mark::Advance,
                }],
            )
            .await
            .unwrap();
            assert!(d.unread(&crew, YOU).await.unwrap().sessions.is_empty());

            // Another, lost while it works when the hub restarts, failed.
            let lost = new_session(&d, dir.path()).await;
            post(&d, lost.id, json!({"hook_event_name": "UserPromptSubmit", "prompt": "migrate"})).await;
            // Kept across a restart, to the microsecond.
            let kept = loop {
                let working = d.store().get(lost.id).await.unwrap().map(|r| r.state);
                if let (Some(at), Some(SessionState::Working)) =
                    (d.store().attention_times().await.unwrap().get(&s.id), working)
                {
                    break *at;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            };
            assert_eq!(kept, finished.trunc_subsecs(6));
            let again = desk(pool, dir.path()).await;
            assert_eq!(again.attention_at(s.id), Some(kept));
            assert_eq!(again.view(lost.id).unwrap().state, SessionState::Interrupted);
            assert!(again.attention_at(lost.id).is_some(), "work lost is");
        })
        .await;
    }

    #[tokio::test]
    async fn an_approval_answered_in_desk_is_returned_to_claude_code() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let d = desk(pool, dir.path()).await;
            let s = new_session(&d, dir.path()).await;
            let waiting = tokio::spawn({
                let d = d.clone();
                let id = s.id;
                async move {
                    post(&d, id, json!({"hook_event_name": "PermissionRequest", "tool_name": "Bash", "tool_input": {"command": "rm -rf target"}})).await
                }
            });
            let pending = loop {
                if let Some(p) = d.view(s.id).unwrap().pending {
                    break p;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            };
            assert!(pending.answerable);
            assert_eq!(d.view(s.id).unwrap().state, SessionState::Blocked);
            assert!(d.decide(s.id, Uuid::new_v4(), Decision::Allow, None).is_err());

            d.decide(s.id, pending.id, Decision::Allow, None).unwrap();
            assert_eq!(waiting.await.unwrap(), claude::allow());
            let v = d.view(s.id).unwrap();
            assert_eq!((v.state, v.pending), (SessionState::Working, None));
        })
        .await;
    }

    /// The kinds and texts of everything recorded, oldest first, once
    /// `n` events are in.
    async fn recorded(d: &Desk, n: usize) -> Vec<(crew::Kind, String, crew::PartyKind)> {
        for _ in 0..200 {
            let page = d.activity(crew::Filter::All, None, 100).await.unwrap();
            if page.events.len() >= n {
                return page
                    .events
                    .into_iter()
                    .rev()
                    .map(|e| (e.kind, e.text, e.actor.kind))
                    .collect();
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("fewer than {n} events were recorded");
    }

    /// A stand-in CLI that says why it can't start and exits 3, until
    /// `ok` is in `dir`; then it stays up until killed.
    fn failing_cli(dir: &Path) -> PathBuf {
        let path = dir.join("failing-cli");
        workforce_common::executable::write(
            &path,
            format!(
                "#!/bin/sh\n[ -e '{}/ok' ] && exec sleep 60\nprintf 'Starting\\n\\033[31merror: unknown model opus-9\\033[0m\\n'\nexit 3\n",
                dir.display()
            ),
        )
        .unwrap();
        path
    }

    async fn until_ended(d: &Desk, id: Uuid) -> SessionView {
        for _ in 0..200 {
            let v = d.view(id).unwrap();
            if !v.live && !v.state.is_running() {
                return v;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("it never ended");
    }

    // One thread, so what the desk's tasks log is caught here.
    #[tokio::test(flavor = "current_thread")]
    async fn a_session_that_ends_as_it_starts_keeps_what_it_said_until_it_starts_again() {
        let (log, _logging) = crate::testing::Captured::on_this_thread();
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            DeskStore::migrate(&pool).await.unwrap();
            let d = Desk::start(
                DeskStore::from_pool(pool),
                options(dir.path()).with_program(Engine::Claude, failing_cli(dir.path())),
                Default::default(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
            let s = new_session(&d, dir.path()).await;
            let ended = until_ended(&d, s.id).await;
            assert_eq!(ended.state, SessionState::Interrupted);
            let e = ended.exited.clone().expect("what it said is kept");
            assert_eq!(e.code, Some(3));
            assert!(e.on_start);
            assert!(
                e.last_output.ends_with("error: unknown model opus-9"),
                "{e:?}"
            );
            assert!(!e.last_output.contains('\x1b'), "plain text: {e:?}");
            assert_eq!(ended.ended_as_started(), Some(&e));
            let wire = serde_json::to_value(&ended).unwrap();
            assert_eq!(wire["exited"]["code"], 3);
            assert_eq!(wire["exited"]["onStart"], true);
            assert!(wire["exited"]["lastOutput"]
                .as_str()
                .unwrap()
                .contains("unknown model"));
            let events = recorded(&d, 2).await;
            assert_eq!(
                events.last().map(|(k, t, _)| (*k, t.as_str())),
                Some((
                    crew::Kind::Failed,
                    "ended as it started (exit 3): Starting / error: unknown model opus-9"
                ))
            );
            let logged = log.text();
            assert!(
                logged.contains("WARN")
                    && logged.contains("a desk session ended on its own")
                    && logged.contains(&s.id.to_string())
                    && logged.contains("unknown model opus-9"),
                "{logged}"
            );

            // Started again, how it last ended is over; stopped by Desk, its
            // end is none of its own.
            std::fs::write(dir.path().join("ok"), "").unwrap();
            d.change(s.id, |r, _| r.cli_session_id = Some("c1".into()));
            let again = d.resume(s.id, None, Some(By::you())).await.unwrap();
            assert_eq!(again.exited, None);
            assert_eq!(serde_json::to_value(&again).unwrap().get("exited"), None);
            d.stop(s.id, Some(By::you())).unwrap();
            let stopped = until_ended(&d, s.id).await;
            assert_eq!(stopped.state, SessionState::Stopped);
            assert_eq!(stopped.exited, None);
        })
        .await;
    }

    #[tokio::test]
    async fn a_sessions_life_is_recorded_as_activity() {
        use crew::{Kind as K, PartyKind as P};
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let d = desk(pool, dir.path()).await;
            let (_, mut live) = d.subscribe();
            let s = d
                .create(
                    NewSession {
                        fresh_worktree: false,
                        worktree_beside: false,
                        engine: Engine::Claude,
                        view: None,
                        name: "acme-web".into(),
                        cwd: dir.path().to_string_lossy().into_owned(),
                        goal: "upgrade the date picker".into(),
                        worktree: None,
                        prompt: None,
                        approvals: None,
                        approve_for_me: false,
                        fast: false,
                        model: None,
                        account: None,
                        env: Default::default(),
                        group: None,
                        review_of: None,
                    },
                    Some(By::you()),
                )
                .await
                .unwrap();
            post(&d, s.id, json!({"hook_event_name": "UserPromptSubmit", "prompt": "Upgrade the picker. Then test."})).await;
            post(&d, s.id, json!({"hook_event_name": "PreToolUse", "tool_name": "Bash", "tool_input": {"command": "ls"}})).await;
            post(&d, s.id, json!({"hook_event_name": "PreToolUse", "tool_name": "Bash", "tool_input": {"command": "pwd"}})).await;
            let waiting = tokio::spawn({
                let d = d.clone();
                let id = s.id;
                async move {
                    post(&d, id, json!({"hook_event_name": "PermissionRequest", "tool_name": "Bash", "tool_input": {"command": "npm install @acme/ds@4.2.0"}})).await
                }
            });
            let pending = loop {
                if let Some(p) = d.view(s.id).unwrap().pending {
                    break p;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            };
            d.decide(s.id, pending.id, Decision::Allow, Some(By::you())).unwrap();
            waiting.await.unwrap();
            post(&d, s.id, json!({"hook_event_name": "Stop", "last_assistant_message": "Upgraded. Should I deploy main or release/4.2?"})).await;
            d.stop(s.id, Some(By::manager("desk", "Desk", "It is done."))).unwrap();
            let events = recorded(&d, 7).await;
            assert_eq!(
                events,
                vec![
                    (K::Started, "started acme-web".into(), P::You),
                    (K::Started, "started “Upgrade the picker.”".into(), P::Session),
                    (K::Working, "is running Bash(ls)".into(), P::Session),
                    (K::NeedsYou, "wants to run npm install @acme/ds@4.2.0".into(), P::Session),
                    (K::Approved, "allowed acme-web to run npm install @acme/ds@4.2.0".into(), P::You),
                    (K::Question, "asked “Should I deploy main or release/4.2?”".into(), P::Session),
                    (K::Stopped, "stopped acme-web".into(), P::Manager),
                ]
            );
            let page = d.activity(crew::Filter::All, None, 100).await.unwrap();
            let needs = page.events.iter().find(|e| e.kind == K::NeedsYou).unwrap();
            assert_eq!(needs.approval_id.as_deref(), Some(pending.id.to_string().as_str()));
            assert_eq!(needs.subject.as_ref().unwrap().id, s.id.to_string());
            let stopped = &page.events[0];
            assert_eq!(stopped.reason.as_deref(), Some("It is done."));
            // The stop the overseer asked for is not recorded twice.
            for _ in 0..100 {
                if !d.view(s.id).unwrap().live {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert_eq!(d.activity(crew::Filter::All, None, 100).await.unwrap().events.len(), 7);
            let mut seen = false;
            while let Ok(e) = live.try_recv() {
                seen |= matches!(e, DeskEvent::Activity { .. });
            }
            assert!(seen, "activity goes out live");
        })
        .await;
    }

    #[tokio::test]
    async fn terminal_approvals_answer_at_once_and_only_show_as_waiting() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let d = desk(pool, dir.path()).await;
            let s = new_session(&d, dir.path()).await;
            d.update(s.id, SessionPatch { approvals: Some(Approvals::Terminal), ..Default::default() }).unwrap();
            let answer = post(&d, s.id, json!({"hook_event_name": "PermissionRequest", "tool_name": "Edit", "tool_input": {"file_path": "a.rs"}})).await;
            assert_eq!(answer, claude::ask_in_terminal());
            let p = d.view(s.id).unwrap().pending.unwrap();
            assert!(!p.answerable);
            assert!(d.decide(s.id, p.id, Decision::Allow, None).is_err());
        })
        .await;
    }

    /// A turn that asks two questions while a sub-agent it started works on,
    /// replayed in the order its Claude Code 2.1.317 transcript (auto mode)
    /// kept: the question's start, the sub-agent's own calls, then the
    /// question's end once both were answered in the terminal; and the
    /// notice and permission check that may come between, which aren't
    /// recorded.
    #[tokio::test]
    async fn a_question_asked_in_the_terminal_needs_you_until_its_last_answer() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            DeskStore::migrate(&pool).await.unwrap();
            let logged = Arc::new(Logged::default());
            let d = Desk::start(
                DeskStore::from_pool(pool),
                options(dir.path()),
                Floor {
                    turns: Some(logged.clone()),
                    plans: None,
                    pricer: None,
                    redactor: None,
                    index: None,
                    deriver: None,
                    accountant: None,
                },
                CancellationToken::new(),
            )
            .await
            .unwrap();
            let s = new_session(&d, dir.path()).await;
            let questions = claude::tests::two_questions();
            let asking = |d: &Desk| {
                let v = d.view(s.id).unwrap();
                let p = v.pending.clone();
                (v.state, p.as_ref().map(|p| p.detail.clone()), p.and_then(|p| p.options).map(|o| o.len()))
            };
            let waiting = (
                SessionState::Blocked,
                Some("Send the three messages at once or one after another?".to_string()),
                Some(3),
            );
            post(&d, s.id, json!({"hook_event_name": "UserPromptSubmit", "prompt": "plan the change"})).await;
            post(&d, s.id, json!({"hook_event_name": "PreToolUse", "tool_name": "Agent", "tool_use_id": "toolu_a",
                "tool_input": {"description": "Open the PR", "prompt": "…", "run_in_background": true}})).await;
            post(&d, s.id, json!({"hook_event_name": "SubagentStart", "agent_id": "a1"})).await;
            post(&d, s.id, json!({"hook_event_name": "PostToolUse", "tool_name": "Agent", "tool_use_id": "toolu_a"})).await;
            let answer = post(&d, s.id, json!({"session_id": "s1", "permission_mode": "auto", "hook_event_name": "PreToolUse",
                "tool_name": "AskUserQuestion", "tool_input": questions, "tool_use_id": "toolu_q"})).await;
            assert_eq!(answer, json!({}), "the terminal's dialog asks it");
            assert_eq!(asking(&d), waiting);
            let first = d.view(s.id).unwrap().pending.unwrap();
            assert!(!first.answerable);
            assert_eq!(first.why.as_deref(), Some("(1 of 2 questions)"));

            // The sub-agent works on, and ends: the question still waits.
            for n in 0..3 {
                post(&d, s.id, json!({"hook_event_name": "PreToolUse", "agent_id": "a1", "agent_type": "general-purpose",
                    "tool_name": "Bash", "tool_input": {"command": format!("cargo test {n}")}, "tool_use_id": format!("toolu_s{n}")})).await;
                assert_eq!(asking(&d), waiting, "a sub-agent's call {n}");
                post(&d, s.id, json!({"hook_event_name": "PostToolUse", "agent_id": "a1", "agent_type": "general-purpose",
                    "tool_name": "Bash", "tool_use_id": format!("toolu_s{n}")})).await;
                assert_eq!(asking(&d), waiting, "a sub-agent's call {n} ended");
            }
            post(&d, s.id, json!({"hook_event_name": "SubagentStop", "agent_id": "a1"})).await;
            // Its dialog's own notice, and a sign-in's, change nothing.
            post(&d, s.id, json!({"hook_event_name": "Notification", "notification_type": "permission_prompt",
                "message": "Claude needs your permission to use AskUserQuestion"})).await;
            post(&d, s.id, json!({"hook_event_name": "Notification", "notification_type": "auth_success", "message": "Signed in"})).await;
            // Its permission check, were it sent, is the same question.
            let answer = post(&d, s.id, json!({"hook_event_name": "PermissionRequest", "tool_name": "AskUserQuestion",
                "tool_input": claude::tests::two_questions(), "tool_use_id": "toolu_q"})).await;
            assert_eq!(answer, claude::ask_in_terminal());
            assert_eq!(d.view(s.id).unwrap().pending.unwrap().id, first.id, "the same question");
            assert_eq!(asking(&d), waiting);

            // On the floor: a question, with its options, answered in the terminal.
            assert!(logs(&logged, |ops| ops.iter().any(|op| matches!(op, TurnOp::Wait { .. }))).await);
            let needs = crate::floor::open_needs(&logged.0.lock().iter().fold(Vec::new(), crate::floor::apply));
            let [need] = &needs[..] else { panic!("{needs:?}") };
            assert_eq!(need.kind, crate::floor::NeedKind::Question);
            assert_eq!(need.answer, crate::floor::Answer::Terminal);
            assert_eq!(
                need.ask,
                "Send the three messages at once or one after another? (1 of 2 questions)"
            );
            assert_eq!(need.options.as_ref().map(Vec::len), Some(3));

            // Both answered: the call ends, and so does the wait.
            post(&d, s.id, json!({"hook_event_name": "PostToolUse", "tool_name": "AskUserQuestion",
                "tool_use_id": "toolu_q", "tool_response": {"answers": {}}})).await;
            assert_eq!(asking(&d), (SessionState::Working, None, None));
            assert!(
                logs(&logged, |ops| ops.iter().any(|op| matches!(op, TurnOp::Unwait { key, .. } if *key == first.id.to_string())))
                    .await
            );
            assert!(crate::floor::open_needs(&logged.0.lock().iter().fold(Vec::new(), crate::floor::apply)).is_empty());

            // A plan to approve waits the same way. Turned down in its
            // dialog, it fires no hook of its own (2.1.317): the session is
            // back at its prompt, which `idle_prompt` says, and the wait goes.
            post(&d, s.id, json!({"hook_event_name": "PreToolUse", "tool_name": "ExitPlanMode", "tool_use_id": "toolu_p",
                "tool_input": {"plan": "# Shadow the reads\n1. Mirror the writes."}})).await;
            let p = d.view(s.id).unwrap().pending.unwrap();
            assert_eq!((p.tool.as_str(), p.detail.as_str()), ("Plan", "Shadow the reads"));
            post(&d, s.id, json!({"hook_event_name": "Notification", "notification_type": "idle_prompt",
                "message": "Claude is waiting for your input"})).await;
            let v = d.view(s.id).unwrap();
            assert_eq!((v.state, v.pending), (SessionState::Done, None));
            // At its prompt with nothing asked, the notice changes nothing.
            post(&d, s.id, json!({"hook_event_name": "Notification", "notification_type": "idle_prompt", "message": "m"})).await;
            assert_eq!(d.view(s.id).unwrap().state, SessionState::Done);
            // An interrupted call with nothing waiting doesn't make it work.
            post(&d, s.id, json!({"hook_event_name": "PostToolUseFailure", "tool_name": "Bash",
                "tool_use_id": "toolu_x", "error": "Interrupted", "is_interrupt": true})).await;
            assert_eq!(d.view(s.id).unwrap().state, SessionState::Done);

            // A question the next prompt answers (Esc, then typing).
            post(&d, s.id, json!({"hook_event_name": "PreToolUse", "tool_name": "AskUserQuestion",
                "tool_input": claude::tests::two_questions(), "tool_use_id": "toolu_q2"})).await;
            assert_eq!(asking(&d).0, SessionState::Blocked);
            post(&d, s.id, json!({"hook_event_name": "UserPromptSubmit", "prompt": "do the first"})).await;
            assert_eq!(asking(&d), (SessionState::Working, None, None));

            // A sub-agent's permission shown in front of the person's open
            // question ends with its call; the question shows again.
            post(&d, s.id, json!({"hook_event_name": "PreToolUse", "tool_name": "AskUserQuestion",
                "tool_input": claude::tests::two_questions(), "tool_use_id": "toolu_q3"})).await;
            let question = d.view(s.id).unwrap().pending.unwrap();
            d.update(s.id, SessionPatch { approvals: Some(Approvals::Terminal), ..Default::default() }).unwrap();
            post(&d, s.id, json!({"hook_event_name": "PermissionRequest", "agent_id": "a2", "tool_name": "Bash",
                "tool_input": {"command": "git push"}})).await;
            assert_eq!(d.view(s.id).unwrap().pending.unwrap().tool, "Bash(git push)");
            post(&d, s.id, json!({"hook_event_name": "PostToolUse", "agent_id": "a2", "tool_name": "Bash"})).await;
            let v = d.view(s.id).unwrap();
            assert_eq!((v.state, v.pending.map(|p| p.id)), (SessionState::Blocked, Some(question.id)));
            post(&d, s.id, json!({"hook_event_name": "PostToolUse", "tool_name": "AskUserQuestion", "tool_use_id": "toolu_q3"})).await;
            assert_eq!(asking(&d), (SessionState::Working, None, None));
        })
        .await;
    }

    /// A sub-agent's calls while the main thread waits on a permission it
    /// asked don't end that wait; the sub-agent's own permission ends with
    /// its call.
    #[tokio::test]
    async fn a_sub_agent_ends_only_its_own_wait() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let d = desk(pool, dir.path()).await;
            let s = new_session(&d, dir.path()).await;
            d.update(s.id, SessionPatch { approvals: Some(Approvals::Terminal), ..Default::default() }).unwrap();
            post(&d, s.id, json!({"hook_event_name": "UserPromptSubmit", "prompt": "clean up"})).await;
            post(&d, s.id, json!({"hook_event_name": "PreToolUse", "tool_name": "Bash", "tool_input": {"command": "rm -rf target"}})).await;
            post(&d, s.id, json!({"hook_event_name": "PermissionRequest", "tool_name": "Bash", "tool_input": {"command": "rm -rf target"}})).await;
            let main = d.view(s.id).unwrap().pending.unwrap();
            post(&d, s.id, json!({"hook_event_name": "PreToolUse", "agent_id": "a1", "tool_name": "Read", "tool_input": {"file_path": "a.rs"}})).await;
            post(&d, s.id, json!({"hook_event_name": "PostToolUse", "agent_id": "a1", "tool_name": "Read"})).await;
            let v = d.view(s.id).unwrap();
            assert_eq!((v.state, v.pending.map(|p| p.id)), (SessionState::Blocked, Some(main.id)));
            post(&d, s.id, json!({"hook_event_name": "PostToolUse", "tool_name": "Bash"})).await;
            let v = d.view(s.id).unwrap();
            assert_eq!((v.state, v.pending), (SessionState::Working, None));

            // The sub-agent's own ask ends with its own call.
            post(&d, s.id, json!({"hook_event_name": "PermissionRequest", "agent_id": "a1", "tool_name": "Bash", "tool_input": {"command": "git push"}})).await;
            assert_eq!(d.view(s.id).unwrap().state, SessionState::Blocked);
            post(&d, s.id, json!({"hook_event_name": "PostToolUse", "agent_id": "a1", "tool_name": "Bash"})).await;
            let v = d.view(s.id).unwrap();
            assert_eq!((v.state, v.pending), (SessionState::Working, None));

            // An MCP server's request for input waits until it is answered.
            post(&d, s.id, json!({"hook_event_name": "Notification", "notification_type": "elicitation_dialog", "message": "An MCP server needs your input"})).await;
            assert_eq!(d.view(s.id).unwrap().state, SessionState::Blocked);
            post(&d, s.id, json!({"hook_event_name": "Notification", "notification_type": "elicitation_response", "message": "Elicitation response for server \"db\": accept"})).await;
            let v = d.view(s.id).unwrap();
            assert_eq!((v.state, v.pending), (SessionState::Working, None));
        })
        .await;
    }

    #[tokio::test]
    async fn stopping_a_session_records_it_as_stopped_and_resume_relaunches_it() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let d = desk(pool, dir.path()).await;
            let s = new_session(&d, dir.path()).await;
            d.stop(s.id, None).unwrap();
            for _ in 0..100 {
                if !d.view(s.id).unwrap().live {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            assert_eq!(d.view(s.id).unwrap().state, SessionState::Stopped);
            let back = d.resume(s.id, Some("continue".into()), None).await.unwrap();
            assert!(back.live);
            assert_eq!(back.last_prompt.as_deref(), Some("continue"));
            assert!(d.resume(s.id, None, None).await.is_err());
        })
        .await;
    }

    /// A Claude Code session's files are there while it runs (its hook file
    /// written again if it goes missing or changes), and go when it ends, a hub that was
    /// away meanwhile clearing them at its start.
    #[tokio::test]
    async fn a_sessions_files_live_as_long_as_it_runs() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let d = desk(pool, dir.path()).await;
            let s = new_session(&d, dir.path()).await;
            let files = claude::SessionFiles::of(&d.0.opts.run_dir, s.id);
            assert!(files.settings.exists() && files.hook.exists());

            let token = d.0.state.lock().live[&s.id].token.clone();
            let url = format!("{}/hook/{}/{token}", d.0.hook_base, s.id);
            assert!(files.hook_says(&url));
            std::fs::write(&files.hook, "").unwrap();
            d.keep_claude_files().await;
            assert!(files.hook_says(&url), "written again");

            // The start-up sweep clears its own ended session's, never what
            // runs, nor another hub's.
            let ended = new_session(&d, dir.path()).await;
            let ended_files = claude::SessionFiles::of(&d.0.opts.run_dir, ended.id);
            drop(d.0.state.lock().live.remove(&ended.id));
            d.persisted().await;
            let others = claude::SessionFiles::of(&d.0.opts.run_dir, Uuid::new_v4());
            std::fs::write(&others.hook, "").unwrap();
            d.sweep_claude_files(&HashSet::from([ended.id])).await;
            assert!(ended_files.hook.exists(), "the holder still runs it");
            d.sweep_claude_files(&HashSet::new()).await;
            assert!(!ended_files.hook.exists() && !ended_files.settings.exists());
            assert!(others.hook.exists() && files.hook.exists());

            d.stop(s.id, None).unwrap();
            for _ in 0..200 {
                if !files.settings.exists() && !files.hook.exists() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            panic!("an ended session's files stayed");
        })
        .await;
    }

    #[tokio::test]
    async fn stopping_a_session_that_outlives_a_hang_up_ends_it_all_the_same() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            // As a Claude Code that handles SIGHUP and SIGTERM and never
            // gets to act on them.
            let stubborn = dir.path().join("stubborn-cli");
            workforce_common::executable::write(
                &stubborn,
                format!(
                    "#!/bin/sh\ntrap '' HUP TERM\nsleep 300 &\necho $! > {}\nwhile :; do sleep 1; done\n",
                    dir.path().join("below").display()
                ),
            )
            .unwrap();
            let mut opts = options(dir.path());
            opts.programs = crate::testing::programs(stubborn.clone(), stubborn);
            DeskStore::migrate(&pool).await.unwrap();
            let d = Desk::start(
                DeskStore::from_pool(pool),
                opts,
                Default::default(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
            let s = new_session(&d, dir.path()).await;
            // Its shell is up and has set its traps.
            tokio::time::sleep(Duration::from_millis(300)).await;
            d.stop(s.id, None).unwrap();
            for _ in 0..250 {
                if !d.view(s.id).unwrap().live {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            let v = d.view(s.id).unwrap();
            assert!(!v.live, "the session still runs after Stop");
            assert_eq!(v.state, SessionState::Stopped);
            // What it started, which ignored the hang-up too, went with it.
            let below: i32 = std::fs::read_to_string(dir.path().join("below"))
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            let gone = (0..100).any(|_| {
                std::thread::sleep(Duration::from_millis(20));
                // SAFETY: kill with no signal only asks.
                (unsafe { libc::kill(below, 0) }) != 0
            });
            assert!(gone, "what the session started still runs");
        })
        .await;
    }

    #[tokio::test]
    async fn an_agent_can_prompt_a_session_and_wait_for_it_to_finish() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let d = desk(pool, dir.path()).await;
            let s = new_session(&d, dir.path()).await;
            assert!(d.prompt(s.id, "  ", None).is_err());
            d.prompt(s.id, "run the tests\nthen push", None).unwrap();

            let quick = d
                .wait_for(s.id, &[SessionState::Done], Duration::from_millis(50))
                .await
                .unwrap();
            assert_eq!(quick.state, SessionState::Starting);

            let waiting = tokio::spawn({
                let d = d.clone();
                async move {
                    d.wait_for(
                        s.id,
                        &[SessionState::Done, SessionState::Blocked],
                        Duration::from_secs(10),
                    )
                    .await
                }
            });
            tokio::time::sleep(Duration::from_millis(50)).await;
            post(
                &d,
                s.id,
                json!({"hook_event_name": "Stop", "last_assistant_message": "Pushed."}),
            )
            .await;
            let done = waiting.await.unwrap().unwrap();
            assert_eq!(
                (done.state, done.last_reply.as_deref()),
                (SessionState::Done, Some("Pushed."))
            );
        })
        .await;
    }

    /// What a boss or an agent types into a session goes in under a
    /// marker, kept with what its turn had read: never the person's words.
    #[tokio::test]
    async fn an_agents_prompt_goes_in_marked_with_what_its_turn_had_read() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let d = desk(pool.clone(), dir.path()).await;
            let s = new_session(&d, dir.path()).await;
            d.read_outside_with(Arc::new(|| Some("web.fetch".into())));
            let scout = By {
                party: Party::agent("scout", "Scout"),
                reason: None,
                suggestion_id: None,
                hop: 0,
                preference: None,
                outside: None,
                desks_words: false,
                may_cost: false,
            };
            d.prompt_for(s.id, "run the deploy", scout.clone())
                .await
                .unwrap();
            let row = pool
                .get()
                .await
                .unwrap()
                .query_one("SELECT id FROM typed_prompts WHERE session = $1", &[&s.id])
                .await
                .unwrap();
            let typed = crate::line::typed(row.get(0), &scout.party, scout.hop, "run the deploy");
            assert_eq!(
                crate::memory::harvest::asker_of(&typed),
                crate::memory::record::Asker::Desk
            );
            let mark = crate::line::is_delivery(&typed).unwrap();
            let d2 = d.store().delivered(s.id, &mark).await.unwrap().unwrap();
            assert_eq!(
                (d2.outside.as_deref(), d2.from.id.as_str()),
                (Some("web.fetch"), "scout")
            );
            assert!(
                d.desk_typed(s.id, &typed),
                "typed as it is kept: the person didn't say it"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn rooms_hold_their_members_to_the_loop_guard() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let d = desk(pool, dir.path()).await;
            let allan = Member {
                hub: "dw".into(),
                agent: "allan".into(),
            };
            let scout = Member {
                hub: "local".into(),
                agent: "scout".into(),
            };
            let room = d
                .create_room(NewRoom {
                    name: "Release".into(),
                    members: vec![allan.clone(), scout.clone(), allan.clone()],
                    default_member: None,
                    share_with: vec!["dw".into(), "local".into()],
                    ..Default::default()
                })
                .await
                .unwrap();
            assert_eq!((room.slug.as_str(), room.members.len()), ("release", 2));
            assert!(d
                .create_room(NewRoom {
                    name: "release".into(),
                    members: vec![],
                    default_member: None,
                    ..Default::default()
                })
                .await
                .is_err());

            let post = |author: &str, hop: i16| NewMessage {
                author: author.into(),
                content: "on it".into(),
                hop,
                ..NewMessage::default()
            };
            d.post(room.id, post(YOU, 0)).await.unwrap();
            // Files may stand in for text, and come back with the message.
            let report: crate::attachments::Attachment =
                serde_json::from_value(serde_json::json!({
                    "artifact_id": "art_1", "media_type": "application/pdf",
                    "filename": "report.pdf", "size": 9, "hub": "dw", "agent": "allan",
                }))
                .unwrap();
            let filed = d
                .post(
                    room.id,
                    NewMessage {
                        content: String::new(),
                        attachments: vec![report.clone()],
                        ..post(YOU, 0)
                    },
                )
                .await
                .unwrap();
            assert_eq!(
                d.room_messages(room.id, crate::rooms::Page::newest(None, 50))
                    .await
                    .unwrap()
                    .last()
                    .unwrap()
                    .attachments,
                vec![report.clone()]
            );
            assert_eq!(filed.message.attachments, vec![report.clone()]);
            assert!(matches!(
                d.post(
                    room.id,
                    NewMessage {
                        content: String::new(),
                        ..post(YOU, 0)
                    }
                )
                .await,
                Err(DeskError::Invalid(_))
            ));
            let unnamed = crate::attachments::Attachment {
                filename: String::new(),
                ..report
            };
            assert!(matches!(
                d.post(
                    room.id,
                    NewMessage {
                        attachments: vec![unnamed],
                        ..post(YOU, 0)
                    }
                )
                .await,
                Err(DeskError::Invalid(_))
            ));
            assert!(matches!(
                d.post(room.id, post("dw/nobody", 0)).await,
                Err(DeskError::Invalid(_))
            ));
            assert!(matches!(
                d.post(room.id, post("dw/allan", MAX_HOPS + 1)).await,
                Err(DeskError::Conflict(_))
            ));
            for i in 0..TURN_BUDGET {
                let who = if i % 2 == 0 {
                    "dw/allan"
                } else {
                    "local/scout"
                };
                d.post(room.id, post(who, 1)).await.unwrap();
            }
            assert!(matches!(
                d.post(room.id, post("dw/allan", 1)).await,
                Err(DeskError::Conflict(_))
            ));
            d.post(room.id, post(YOU, 0)).await.unwrap();
            d.post(room.id, post("dw/allan", 1)).await.unwrap();

            let removed = d
                .update_room(
                    room.id,
                    RoomPatch {
                        members: Some(vec![scout]),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            assert_eq!(removed.default_member, None);
            d.delete_room(room.id).await.unwrap();
            assert!(d.rooms().is_empty());
        })
        .await;
    }

    /// A room's channel outlives its name; a sourced message is kept once,
    /// announced once, and placed in the timeline when its thread is gone;
    /// a delivery skips the loop guard and may be from a former member.
    #[tokio::test]
    async fn rooms_keep_their_channel_and_take_sourced_deliveries_once() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let d = desk(pool, dir.path()).await;
            let scout = Member {
                hub: crate::rooms::LOCAL_HUB.into(),
                agent: "scout".into(),
            };
            let room = d
                .create_room(NewRoom {
                    name: "Release".into(),
                    members: vec![scout.clone()],
                    default_member: None,
                    ..Default::default()
                })
                .await
                .unwrap();
            assert_eq!(room.channel, channel_for(room.id));
            let renamed = d
                .update_room(
                    room.id,
                    RoomPatch {
                        name: Some("Launch".into()),
                        members: Some(vec![]),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            assert_eq!(
                (renamed.slug.as_str(), renamed.channel.as_str()),
                ("launch", room.channel.as_str())
            );
            assert_eq!(d.room(room.id), Some(renamed));

            let (_, mut events) = d.subscribe();
            let ask = d
                .post(
                    room.id,
                    NewMessage {
                        author: YOU.into(),
                        content: "remind me at five".into(),
                        ..NewMessage::default()
                    },
                )
                .await
                .unwrap()
                .message;
            for _ in 0..TURN_BUDGET {
                d.post(
                    room.id,
                    NewMessage {
                        author: "dw/allan".into(),
                        content: "noted".into(),
                        thread_id: Some(ask.id),
                        delivery: Some(workforce_core::desk::DeliveryKind::Notice),
                        ..NewMessage::default()
                    },
                )
                .await
                .unwrap();
            }
            let reminder = NewMessage {
                author: "local/scout".into(),
                content: "🔔 Reminder: five o'clock".into(),
                thread_id: Some(ask.id),
                hop: 2,
                source: Some(crate::rooms::source_key("local", "scout", "m-1")),
                delivery: Some(workforce_core::desk::DeliveryKind::Reminder),
                ..NewMessage::default()
            };
            let first = d.post(room.id, reminder.clone()).await.unwrap();
            assert!(first.created, "past the loop guard, from a former member");
            assert_eq!(
                (first.message.thread_id, first.message.hop),
                (Some(ask.id), 0)
            );
            let again = d.post(room.id, reminder.clone()).await.unwrap();
            assert_eq!(
                (again.created, again.message),
                (false, first.message.clone())
            );
            let announced: Vec<_> = std::iter::from_fn(|| events.try_recv().ok())
                .filter(
                    |e| matches!(e, DeskEvent::RoomMessage { message } if message.source.is_some()),
                )
                .collect();
            assert_eq!(announced.len(), 1, "a repeat is not announced again");

            let lost = d
                .post(
                    room.id,
                    NewMessage {
                        thread_id: Some(Uuid::new_v4()),
                        source: Some(crate::rooms::source_key("local", "scout", "m-2")),
                        content: "job done".into(),
                        ..reminder.clone()
                    },
                )
                .await
                .unwrap()
                .message;
            assert_eq!(lost.thread_id, None);
            assert_eq!(lost.content, format!("{THREAD_GONE} job done"));
            assert!(matches!(
                d.post(
                    room.id,
                    NewMessage {
                        thread_id: Some(Uuid::new_v4()),
                        source: None,
                        ..reminder.clone()
                    }
                )
                .await,
                Err(DeskError::Invalid(_))
            ));
            for author in [YOU, "scout"] {
                assert!(matches!(
                    d.post(
                        room.id,
                        NewMessage {
                            author: author.into(),
                            source: None,
                            ..reminder.clone()
                        }
                    )
                    .await,
                    Err(DeskError::Invalid(_))
                ));
            }
        })
        .await;
    }

    #[tokio::test]
    async fn sessions_in_other_terminals_are_adopted_and_kept_when_they_go() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let d = desk(pool, dir.path()).await;
            let ext = |busy: bool| {
                adopt::parse(
                    json!([{ "pid": std::process::id(), "cwd": "/Users/k/dev/vellev", "kind": "interactive",
                        "sessionId": "ext-1", "name": "vellev-36", "status": if busy { "busy" } else { "idle" } }])
                    .to_string()
                    .as_bytes(),
                )
                .unwrap()
            };
            d.reconcile_external(ext(true)).await;
            let s = d.list().into_iter().find(|s| s.name == "vellev-36").unwrap();
            assert_eq!((s.origin, s.state, s.live), (Origin::External, SessionState::Working, false));
            assert!(d.resume(s.id, None, None).await.is_err(), "still running elsewhere");

            d.reconcile_external(ext(false)).await;
            assert_eq!(d.view(s.id).unwrap().state, SessionState::Idle);

            // Unlisted while its process runs: still running.
            d.reconcile_external(vec![]).await;
            assert_eq!(d.view(s.id).unwrap().state, SessionState::Idle);

            // Ended there: kept, never closed by a listing that no longer
            // shows it.
            let mut ended = std::process::Command::new("true").spawn().unwrap();
            let dead = ended.id() as i32;
            ended.wait().unwrap();
            d.change(s.id, |r, _| r.external_pid = Some(dead));
            d.reconcile_external(vec![]).await;
            assert_eq!(d.view(s.id).unwrap().state, SessionState::Stopped);
            assert!(d.list().iter().any(|v| v.id == s.id));
        })
        .await;
    }

    /// What the registry keeps for `id`, once the persist queue has
    /// written what `ready` waits for.
    pub(super) async fn kept_until(
        store: &DeskStore,
        id: Uuid,
        ready: impl Fn(&SessionRecord) -> bool,
    ) -> SessionRecord {
        for _ in 0..200 {
            if let Some(r) = store.get(id).await.unwrap().filter(|r| ready(r)) {
                return r;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the registry never kept what was asked of session {id}");
    }

    #[tokio::test]
    async fn a_session_started_in_desk_is_kept_as_desks_through_the_registry() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let store = DeskStore::from_pool(pool.clone());
            let d = desk(pool, dir.path()).await;
            let s = new_session(&d, dir.path()).await;
            assert_eq!((s.origin, s.live), (Origin::Desk, true));
            // Every column the upsert writes, through the migrated schema.
            let kept = kept_until(&store, s.id, |_| true).await;
            assert_eq!(kept.origin, Origin::Desk);
            assert_eq!(
                kept.cli_session_id.as_deref(),
                Some(s.id.to_string().as_str())
            );
            // Found running by `claude agents`, it is still Desk's own.
            let found = adopt::parse(
                json!([found(&s.id.to_string(), &s.cwd, "auth-fix")])
                    .to_string()
                    .as_bytes(),
            )
            .unwrap();
            d.reconcile_external(found).await;
            let v = d.view(s.id).unwrap();
            assert_eq!((v.origin, v.live), (Origin::Desk, true));
            assert_eq!(d.list().len(), 1);
        })
        .await;
    }

    #[tokio::test]
    async fn a_forgotten_session_is_not_taken_back() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let store = DeskStore::from_pool(pool.clone());
            let d = desk(pool, dir.path()).await;
            let s = new_session(&d, dir.path()).await;
            let cli = s.id.to_string();
            kept_until(&store, s.id, |_| true).await;
            d.forget(s.id).await.unwrap();
            for _ in 0..200 {
                if store.get(s.id).await.unwrap().is_none() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert!(store.get(s.id).await.unwrap().is_none());
            assert_eq!(d.recall(Engine::Claude, &cli).await, None);
            assert!(d.record(s.id).is_err());
        })
        .await;
    }

    #[tokio::test]
    async fn a_closed_session_running_again_elsewhere_keeps_its_record() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            DeskStore::migrate(&pool).await.unwrap();
            let store = DeskStore::from_pool(pool.clone());
            // Closed in its terminal under an earlier hub: not loaded at start.
            let was = SessionRecord {
                origin: Origin::External,
                state: SessionState::Closed,
                cli_session_id: Some("ext-9".into()),
                display_name: Some("Ledger migration".into()),
                external_pid: None,
                terminal_id: None,
                ..record_fixture("vellev-36")
            };
            store.put(&was).await.unwrap();
            let d = desk(pool, dir.path()).await;
            assert!(d.list().is_empty());

            let found = adopt::parse(
                json!([found("ext-9", "/Users/k/dev/vellev", "vellev-36")])
                    .to_string()
                    .as_bytes(),
            )
            .unwrap();
            d.reconcile_external(found).await;
            let listed = d.list();
            assert_eq!(listed.len(), 1, "one record per CLI session");
            let s = &listed[0];
            assert_eq!(s.id, was.id, "the same session, not a second record");
            assert_eq!(s.display_name.as_deref(), Some("Ledger migration"));
            assert_eq!(s.state, SessionState::Working);
            // And the registry takes the change: before, the second record's
            // insert broke the one-per-CLI-session index on every write.
            let kept = kept_until(&store, was.id, |r| r.state == SessionState::Working).await;
            assert_eq!(kept.origin, Origin::External);
            assert!(store
                .by_cli_session(Engine::Claude, "ext-9")
                .await
                .unwrap()
                .is_some_and(|r| r.id == was.id));
        })
        .await;
    }

    /// An external session at `cwd`, as `claude agents` lists it.
    pub(super) fn found(id: &str, cwd: &str, name: &str) -> serde_json::Value {
        json!({ "pid": std::process::id(), "cwd": cwd, "kind": "interactive",
                "sessionId": id, "name": name, "status": "busy" })
    }

    #[tokio::test]
    async fn the_hubs_own_cli_runs_are_never_adopted() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            DeskStore::migrate(&pool).await.unwrap();
            let d = Desk::start(
                DeskStore::from_pool(pool),
                Options {
                    hub_internal: HubInternal::new([PathBuf::from("/data")], None),
                    account_keys: None,
                    line_reach: crate::line::Reach::Group,
                    memory: Default::default(),
                    bosses: Default::default(),
                    sight: Default::default(),
                    ..options(dir.path())
                },
                Default::default(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
            let found = adopt::parse(
                json!([
                    found("hub-1", "/data/cli-completions/b369e00e-c276-4ae0-8394-6d83707380a0",
                        "b369e00e-c276-4ae0-8394-6d83707380a0-c2"),
                    found("hub-2", "/data/agents/scout/projects/_agent-turn/work/session/at-dm-d4774cbb6c89-2e",
                        "at-dm-d4774cbb6c89-2e"),
                    found("mine-1", "/Users/k/dev/app", "app-36"),
                ])
                .to_string()
                .as_bytes(),
            )
            .unwrap();
            d.reconcile_external(found).await;
            let names: Vec<String> = d.list().into_iter().map(|s| s.name).collect();
            assert_eq!(names, ["app-36"], "the person's, not the hub's");
        })
        .await;
    }

    #[tokio::test]
    async fn a_session_the_hub_started_itself_is_never_adopted_wherever_it_runs() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            DeskStore::migrate(&pool).await.unwrap();
            let mut child = tokio::process::Command::new("sleep")
                .arg("30")
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            let d = Desk::start(
                DeskStore::from_pool(pool),
                Options {
                    hub_internal: HubInternal::default().started_by(std::process::id()),
                    account_keys: None,
                    line_reach: crate::line::Reach::Group,
                    memory: Default::default(),
                    bosses: Default::default(),
                    sight: Default::default(),
                    ..options(dir.path())
                },
                Default::default(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
            let mut hubs = found("hub-1", "/elsewhere", "hub-run");
            hubs["pid"] = json!(child.id().unwrap());
            let found = adopt::parse(
                json!([hubs, found("mine-1", "/Users/k/dev/app", "app-36")])
                    .to_string()
                    .as_bytes(),
            )
            .unwrap();
            d.reconcile_external(found).await;
            let names: Vec<String> = d.list().into_iter().map(|s| s.name).collect();
            assert_eq!(names, ["app-36"]);
            child.kill().await.unwrap();
        })
        .await;
    }

    #[tokio::test]
    async fn the_hubs_own_sessions_taken_before_are_forgotten_and_only_those() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            DeskStore::migrate(&pool).await.unwrap();
            let store = DeskStore::from_pool(pool.clone());
            let external = |name: &str, cwd: &str, state| SessionRecord {
                origin: Origin::External,
                state,
                cwd: cwd.into(),
                ..record_fixture(name)
            };
            let closed = external(
                "b369e00e-c276-4ae0-8394-6d83707380a0-c2",
                "/data/cli-completions/b369e00e-c276-4ae0-8394-6d83707380a0",
                SessionState::Closed,
            );
            let idle = external(
                "at-dm-d4774cbb6c89-2e",
                "/data/agents/scout/projects/_agent-turn/work/session/at-dm-d4774cbb6c89-2e",
                SessionState::Idle,
            );
            let mine = external("app-36", "/Users/k/dev/app", SessionState::Idle);
            let mine_closed = external("app-35", "/Users/k/dev/app", SessionState::Closed);
            let desks = SessionRecord {
                cwd: "/data/agents/scout".into(),
                state: SessionState::Idle,
                ..record_fixture("started in desk")
            };
            for r in [&closed, &idle, &mine, &mine_closed, &desks] {
                store.put(r).await.unwrap();
            }
            store
                .put_reads(
                    YOU,
                    &[closed.id, mine.id].map(|id| crate::reads::ReadPut {
                        place: crate::reads::ReadPlace::Session(id),
                        point: crate::reads::ReadPoint {
                            at: Utc::now(),
                            message: None,
                        },
                        mark: crate::reads::Mark::Advance,
                    }),
                )
                .await
                .unwrap();

            let logged = Arc::new(Logged::default());
            let d = Desk::start(
                DeskStore::from_pool(pool),
                Options {
                    hub_internal: HubInternal::new([PathBuf::from("/data")], None),
                    account_keys: None,
                    line_reach: crate::line::Reach::Group,
                    memory: Default::default(),
                    bosses: Default::default(),
                    sight: Default::default(),
                    ..options(dir.path())
                },
                Floor {
                    turns: Some(logged.clone()),
                    plans: None,
                    pricer: None,
                    redactor: None,
                    index: None,
                    deriver: None,
                    accountant: None,
                },
                CancellationToken::new(),
            )
            .await
            .unwrap();

            for gone in [&closed, &idle] {
                assert!(store.get(gone.id).await.unwrap().is_none(), "{}", gone.name);
            }
            for kept in [&mine, &mine_closed, &desks] {
                assert!(store.get(kept.id).await.unwrap().is_some(), "{}", kept.name);
            }
            let mut listed: Vec<String> = d.list().into_iter().map(|s| s.name).collect();
            listed.sort();
            assert_eq!(listed, ["app-36", "started in desk"]);
            let read: Vec<_> = store
                .reads(YOU)
                .await
                .unwrap()
                .into_iter()
                .map(|r| r.place)
                .collect();
            assert_eq!(read, [crate::reads::ReadPlace::Session(mine.id)]);
            let forgot: Vec<SubjectKey> = logged
                .0
                .lock()
                .iter()
                .flat_map(|op| match op {
                    TurnOp::Forget { subjects } => subjects.clone(),
                    _ => vec![],
                })
                .collect();
            let mut expected = vec![SubjectKey::session(closed.id), SubjectKey::session(idle.id)];
            expected.sort();
            let mut forgot = forgot;
            forgot.sort();
            assert_eq!(forgot, expected, "their turns and gists go too");
        })
        .await;
    }

    #[tokio::test]
    async fn one_of_the_hubs_own_taken_while_the_hub_runs_is_forgotten_on_the_next_look() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            DeskStore::migrate(&pool).await.unwrap();
            let logged = Arc::new(Logged::default());
            let d = Desk::start(
                DeskStore::from_pool(pool),
                Options {
                    hub_internal: HubInternal::new([PathBuf::from("/data")], None),
                    account_keys: None,
                    line_reach: crate::line::Reach::Group,
                    memory: Default::default(),
                    bosses: Default::default(),
                    sight: Default::default(),
                    ..options(dir.path())
                },
                Floor {
                    turns: Some(logged.clone()),
                    plans: None,
                    pricer: None,
                    redactor: None,
                    index: None,
                    deriver: None,
                    accountant: None,
                },
                CancellationToken::new(),
            )
            .await
            .unwrap();
            // As one that slipped in: taken while the hub ran, by a rule
            // that didn't know the folder.
            let taken = SessionRecord {
                origin: Origin::External,
                state: SessionState::Working,
                cwd: "/data/cli-completions/u".into(),
                ..record_fixture("u-c2")
            };
            let id = taken.id;
            d.save(taken);
            let mine = SessionRecord {
                origin: Origin::External,
                state: SessionState::Idle,
                cwd: "/Users/k/dev/app".into(),
                ..record_fixture("app-36")
            };
            d.save(mine.clone());
            assert!(d.hub_internal(id));
            assert!(!d.hub_internal(mine.id));

            let found = adopt::parse(
                json!([found(
                    mine.cli_session_id.as_deref().unwrap(),
                    "/Users/k/dev/app",
                    "app-36"
                )])
                .to_string()
                .as_bytes(),
            )
            .unwrap();
            d.reconcile_external(found).await;
            assert!(d.view(id).is_err());
            let names: Vec<String> = d.list().into_iter().map(|s| s.name).collect();
            assert_eq!(names, ["app-36"]);
            assert!(
                logs(&logged, |ops| ops.iter().any(|op| matches!(
                    op,
                    TurnOp::Forget { subjects } if subjects == &[SubjectKey::session(id)]
                )))
                .await
            );
        })
        .await;
    }

    /// A desk whose floor log is `logged`, its sessions run as `cli`.
    pub(super) async fn logged_desk(
        pool: workforce_postgres::PostgresPool,
        dir: &Path,
        cli: PathBuf,
    ) -> (Desk, Arc<Logged>) {
        DeskStore::migrate(&pool).await.unwrap();
        let logged = Arc::new(Logged::default());
        let d = Desk::start(
            DeskStore::from_pool(pool),
            options(dir).with_program(Engine::Claude, cli),
            Floor {
                turns: Some(logged.clone()),
                plans: None,
                pricer: None,
                redactor: None,
                index: None,
                deriver: None,
                accountant: None,
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
        (d, logged)
    }

    /// How the last turn `ops` end ended, and the question it left.
    fn last_question(ops: &[TurnOp]) -> Option<(Outcome, Option<crew::ItemQuestion>)> {
        ops.iter().rev().find_map(|op| match op {
            TurnOp::End {
                outcome, question, ..
            } => Some((*outcome, question.clone())),
            _ => None,
        })
    }

    /// A crew whose model reads every reply as `asks`, after `wait`.
    struct Reader {
        asks: Option<bool>,
        wait: Duration,
    }

    #[async_trait::async_trait]
    impl crew::Crew for Reader {
        fn overseer(&self) -> Option<crew::Overseer> {
            None
        }
        fn agents(&self) -> Vec<crew::CrewAgent> {
            vec![]
        }
        fn midnight(&self) -> DateTime<Utc> {
            Utc::now()
        }
        async fn accept(&self, _: &crew::Suggestion) -> Result<(), String> {
            Ok(())
        }
        async fn asks(&self, _: &str, _: Option<&str>) -> Option<bool> {
            tokio::time::sleep(self.wait).await;
            self.asks
        }
    }

    #[tokio::test]
    async fn a_turn_stopped_on_a_refused_tool_asks_until_the_person_answers_and_can_be_allowed_on()
    {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let (d, logged) = logged_desk(pool, dir.path(), fake_cli(dir.path())).await;
            let s = new_session(&d, dir.path()).await;
            let lookup = json!({"command": "security find-generic-password -s deploy -w"});
            post(&d, s.id, json!({"hook_event_name": "UserPromptSubmit", "prompt": "do the steps in TODO.md"})).await;
            assert_eq!(post(&d, s.id, json!({"hook_event_name": "PreToolUse", "tool_name": "Bash", "tool_input": lookup})).await, json!({}));
            // A sub-agent's refusal is its own.
            post(&d, s.id, json!({"hook_event_name": "PermissionDenied", "agent_id": "a1", "tool_name": "WebFetch",
                "tool_input": {"url": "https://example.com"}, "reason": "[Data Exfiltration]"})).await;
            post(&d, s.id, json!({"hook_event_name": "PermissionDenied", "tool_name": "Bash", "tool_input": lookup,
                "tool_use_id": "toolu_1", "reason": "[Credential Exploration]"})).await;
            post(&d, s.id, json!({"hook_event_name": "Stop", "last_assistant_message": "I couldn't read the password: the lookup was blocked."})).await;

            let v = d.view(s.id).unwrap();
            assert_eq!(v.state, SessionState::Asking, "not done: stuck on what it wasn't allowed");
            let asked = v.asked.clone().unwrap();
            assert_eq!(asked.ask, "Stopped: Bash was not allowed");
            assert_eq!(asked.why, "auto mode refused Bash ([Credential Exploration])");
            assert!(asked.denied.as_ref().unwrap().allowable);
            assert!(logs(&logged, |ops| last_question(ops).is_some()).await);
            assert_eq!(
                last_question(&logged.0.lock()),
                Some((Outcome::Asked, Some(crew::ItemQuestion { text: "Stopped: Bash was not allowed".into(), options: None })))
            );
            assert!(recorded(&d, 3).await.iter().any(|(k, text, _)| *k == crew::Kind::Question && text == "stopped: Bash was not allowed"));
            let item = crate::overview::session_item_of(&v);
            assert_eq!(item.state, crew::ItemState::NeedsYou);

            // Allowed and continued: the same call runs without asking from then on.
            d.allow_asked(s.id, Some(By::you())).await.unwrap();
            assert!(d.allow_asked(s.id, None).await.is_err(), "allowed once");
            post(&d, s.id, json!({"hook_event_name": "UserPromptSubmit", "prompt": "I allowed it, run it again"})).await;
            let v = d.view(s.id).unwrap();
            assert_eq!((v.state, v.asked), (SessionState::Working, None), "the prompt answered it");
            assert_eq!(
                post(&d, s.id, json!({"hook_event_name": "PreToolUse", "tool_name": "Bash", "tool_input": lookup})).await,
                claude::allow_call()
            );
            assert_eq!(
                post(&d, s.id, json!({"hook_event_name": "PreToolUse", "tool_name": "Bash",
                    "tool_input": {"command": "security find-generic-password -s other -w"}})).await,
                json!({}),
                "only the call allowed"
            );
            assert!(d.allow_asked(s.id, None).await.is_err(), "nothing asked now");
        })
        .await;
    }

    #[tokio::test]
    async fn a_refusal_only_the_transcript_holds_is_read_from_it() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let d = desk(pool, dir.path()).await;
            let s = new_session(&d, dir.path()).await;
            let transcript = dir.path().join("t.jsonl");
            let lines = [
                json!({"type": "user", "message": {"role": "user", "content": "clean up the build"}}),
                json!({"type": "assistant", "message": {"content": [{"type": "tool_use", "id": "toolu_1", "name": "Bash", "input": {"command": "rm -rf \"$OUT\"/*"}}]}}),
                json!({"type": "user", "toolDenialKind": "permission-rule", "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "toolu_1", "is_error": true,
                    "content": "Permission for this command was denied by a built-in Claude Code safety check, not by the user."}]}}),
            ];
            std::fs::write(&transcript, lines.map(|l| l.to_string()).join("\n")).unwrap();
            post(&d, s.id, json!({"hook_event_name": "UserPromptSubmit", "prompt": "clean up the build"})).await;
            post(&d, s.id, json!({"hook_event_name": "Stop", "transcript_path": transcript, "last_assistant_message": "I left the removal to you."})).await;
            let v = d.view(s.id).unwrap();
            assert_eq!(v.state, SessionState::Asking);
            let denied = v.asked.unwrap().denied.unwrap();
            assert!(!denied.allowable, "only the person can get past a safety check");
            assert!(d.allow_asked(s.id, None).await.is_err());
            d.dismiss_asked(s.id, Some(By::you())).unwrap();
            let v = d.view(s.id).unwrap();
            assert_eq!((v.state, v.asked), (SessionState::Done, None));
        })
        .await;
    }

    #[tokio::test]
    async fn a_reply_that_asks_is_asking_and_a_rhetorical_one_is_done() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let (d, logged) = logged_desk(pool, dir.path(), fake_cli(dir.path())).await;
            let s = new_session(&d, dir.path()).await;
            post(&d, s.id, json!({"hook_event_name": "UserPromptSubmit", "prompt": "fix the flaky test"})).await;
            post(&d, s.id, json!({"hook_event_name": "Stop", "last_assistant_message":
                "There are two fixes. Which do you prefer?\n\n1. Raise the timeout\n2. Mock the clock"})).await;
            let v = d.view(s.id).unwrap();
            assert_eq!(v.state, SessionState::Asking);
            assert_eq!(v.asked.unwrap().why, "asked you to choose between 2 options");
            assert!(logs(&logged, |ops| matches!(last_question(ops), Some((Outcome::Asked, Some(_))))).await);

            post(&d, s.id, json!({"hook_event_name": "UserPromptSubmit", "prompt": "mock the clock"})).await;
            assert_eq!(d.view(s.id).unwrap().state, SessionState::Working, "answered");
            post(&d, s.id, json!({"hook_event_name": "Stop", "last_assistant_message":
                "Mocked the clock, and all 214 pass. Not bad for a one-line change, right?"})).await;
            let v = d.view(s.id).unwrap();
            assert_eq!((v.state, v.asked), (SessionState::Done, None));
            assert!(logs(&logged, |ops| last_question(ops) == Some((Outcome::Finished, None))).await);
        })
        .await;
    }

    /// A turn's long reply: its card keeps its start, its boss reads it
    /// whole, page by page; a later turn's reply replaces it, and reading
    /// on in the old one says so. One Desk no longer holds whole (it
    /// restarted) is said not to be, never read on from its start.
    #[tokio::test]
    async fn a_long_reply_is_kept_whole_for_its_boss_and_read_on_in_pages() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let d = desk(pool, dir.path()).await;
            let s = new_session(&d, dir.path()).await;
            let report: String = (0..1_500)
                .map(|i| format!("Checked module {i:04}: no change needed.\n"))
                .collect();
            post(
                &d,
                s.id,
                json!({"hook_event_name": "UserPromptSubmit", "prompt": "audit the modules"}),
            )
            .await;
            post(
                &d,
                s.id,
                json!({"hook_event_name": "Stop", "last_assistant_message": report}),
            )
            .await;
            let v = d.view(s.id).unwrap();
            assert_eq!(
                v.last_reply,
                Some(transcript::clip(&report)),
                "its card keeps its start"
            );
            let turn = d.reply(s.id).unwrap().turn;
            let mut from = 0;
            let mut read = String::new();
            loop {
                let page = d
                    .reply_read(&v, from, Some(turn.as_str()).filter(|_| from > 0))
                    .unwrap();
                let (said, note) = page.split_once("\n[").unwrap();
                read.push_str(said);
                if note.contains("the end of its reply") {
                    break;
                }
                assert!(
                    note.contains(&format!(
                        "reply_from: {}, turn: {turn}",
                        from + crew::REPLY_PAGE
                    )),
                    "{note}"
                );
                from += crew::REPLY_PAGE;
            }
            assert_eq!(read, report.trim());

            post(
                &d,
                s.id,
                json!({"hook_event_name": "UserPromptSubmit", "prompt": "and the tests?"}),
            )
            .await;
            post(
                &d,
                s.id,
                json!({"hook_event_name": "Stop", "last_assistant_message": "All green."}),
            )
            .await;
            let v = d.view(s.id).unwrap();
            assert_eq!(
                d.reply_read(&v, crew::REPLY_PAGE, Some(&turn)).as_deref(),
                Some(
                    "[its reply changed since you began reading it. Read the new one from the \
                     start (reply_from: 0).]"
                )
            );
            assert_eq!(d.reply_read(&v, 0, None).as_deref(), Some("All green."));
            assert_eq!(
                d.reply(s.id).map(|r| r.turn),
                Some(crew::Reply::of("All green.").turn)
            );

            // Its long reply again, then Desk holds none whole: a restart.
            post(
                &d,
                s.id,
                json!({"hook_event_name": "Stop", "last_assistant_message": report}),
            )
            .await;
            d.0.state.lock().replies.clear();
            let v = d.view(s.id).unwrap();
            let gone = d.reply_read(&v, crew::REPLY_PAGE, Some(&turn)).unwrap();
            assert!(
                gone.starts_with("[Desk no longer holds the whole of the reply"),
                "{gone}"
            );
            assert!(gone.contains("keeps no transcript of it"), "{gone}");
            let on = d.reply_read(&v, crew::REPLY_PAGE, None).unwrap();
            assert!(on.contains("so it can't be read on from 8000 here"), "{on}");
            assert!(d
                .reply_read(&v, 0, None)
                .unwrap()
                .starts_with(&transcript::clip(&report)));
        })
        .await;
    }

    #[tokio::test]
    async fn asking_beats_background_and_its_work_shows_again_once_answered() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let (d, _) = logged_desk(pool, dir.path(), shell_cli(dir.path())).await;
            let s = new_session(&d, dir.path()).await;
            // Its tool shell runs before its turn ends.
            let cli = d.0.state.lock().live[&s.id].pty.pid().unwrap();
            let shell = dir.path().join(format!("shell-{cli}"));
            for _ in 0..200 {
                if std::fs::read_to_string(&shell).is_ok_and(|p| !p.trim().is_empty()) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            post(
                &d,
                s.id,
                json!({"hook_event_name": "UserPromptSubmit", "prompt": "start the server"}),
            )
            .await;
            post(
                &d,
                s.id,
                json!({"hook_event_name": "Stop",
                "last_assistant_message": "The server is starting. Should I seed the database too?",
                "background_tasks": [{"id": "b1", "type": "shell", "status": "running"}]}),
            )
            .await;
            let v = d.view(s.id).unwrap();
            assert_eq!(
                (v.state, v.waiting_on()),
                (SessionState::Asking, 0),
                "it needs the person"
            );
            let item = crate::overview::session_item_of(&v);
            assert_eq!(item.state, crew::ItemState::NeedsYou);
            assert_eq!(
                item.question.unwrap().text,
                "Should I seed the database too?"
            );
            assert_ne!(item.detail.as_deref(), Some("Waiting on 1 background task"));

            d.dismiss_asked(s.id, None).unwrap();
            assert_eq!(
                d.view(s.id).unwrap().waiting_on(),
                1,
                "its work, still running, shows again"
            );
        })
        .await;
    }

    /// Ends a turn on `reply`, after a prompt.
    async fn turn_ending(d: &Desk, id: Uuid, prompt: &str, reply: &str) {
        post(
            d,
            id,
            json!({"hook_event_name": "UserPromptSubmit", "prompt": prompt}),
        )
        .await;
        post(
            d,
            id,
            json!({"hook_event_name": "Stop", "last_assistant_message": reply}),
        )
        .await;
    }

    /// Waits for `id` to be in `state`, up to ten seconds.
    async fn comes_to(d: &Desk, id: Uuid, state: SessionState) -> bool {
        for _ in 0..1000 {
            if d.view(id).unwrap().state == state {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        false
    }

    const UNSURE: &str = "Pushed the branch. Let me know if you want me to open the PR.";

    #[tokio::test]
    async fn a_slow_yes_from_the_model_moves_a_done_turn_to_asking() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let (d, logged) = logged_desk(pool, dir.path(), fake_cli(dir.path())).await;
            let s = new_session(&d, dir.path()).await;
            turn_ending(&d, s.id, "push it", UNSURE).await;
            assert_eq!(
                d.view(s.id).unwrap().state,
                SessionState::Done,
                "no model: done"
            );
            assert!(
                logs(&logged, |ops| last_question(ops)
                    == Some((Outcome::Finished, None)))
                .await
            );

            let model = Duration::from_secs(3);
            let yes: Arc<dyn crew::Crew> = Arc::new(Reader {
                asks: Some(true),
                wait: model,
            });
            d.read_replies_with(&yes);
            let at = std::time::Instant::now();
            turn_ending(&d, s.id, "push it again", UNSURE).await;
            assert!(at.elapsed() < model, "the hook doesn't wait for the model");
            let v = d.view(s.id).unwrap();
            assert_eq!(
                (v.state, v.asked),
                (SessionState::Done, None),
                "done until the model says"
            );
            assert!(comes_to(&d, s.id, SessionState::Asking).await);
            assert_eq!(
                d.view(s.id).unwrap().asked.unwrap().why,
                "asked you something"
            );
            assert!(
                logs(&logged, |ops| matches!(
                    last_question(ops),
                    Some((Outcome::Asked, Some(_)))
                ))
                .await,
                "its turn ends asking, as a turn the rules read so"
            );
            let ends = logged
                .0
                .lock()
                .iter()
                .filter(|op| matches!(op, TurnOp::End { .. }))
                .count();
            assert_eq!(ends, 2, "the turn the model read ended once");
            assert!(
                // Started, prompted, finished, prompted, asked.
                recorded(&d, 5)
                    .await
                    .iter()
                    .any(|(k, text, _)| *k == crew::Kind::Question && text.starts_with("asked")),
                "asked, so the overseer hears of it"
            );
            drop(yes);
        })
        .await;
    }

    #[tokio::test]
    async fn a_yes_after_the_person_spoke_changes_nothing_and_a_timeout_leaves_it_done() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let (d, logged) = logged_desk(pool, dir.path(), fake_cli(dir.path())).await;
            let s = new_session(&d, dir.path()).await;
            let yes: Arc<dyn crew::Crew> = Arc::new(Reader {
                asks: Some(true),
                wait: Duration::from_millis(300),
            });
            d.read_replies_with(&yes);
            turn_ending(&d, s.id, "push it", UNSURE).await;
            post(
                &d,
                s.id,
                json!({"hook_event_name": "UserPromptSubmit", "prompt": "open the PR"}),
            )
            .await;
            tokio::time::sleep(Duration::from_millis(600)).await;
            let v = d.view(s.id).unwrap();
            assert_eq!(
                (v.state, v.asked),
                (SessionState::Working, None),
                "the person answered first"
            );
            assert!(
                logs(&logged, |ops| last_question(ops)
                    == Some((Outcome::Finished, None)))
                .await,
                "the turn they spoke after finished"
            );

            *d.0.read_wait.lock() = Duration::from_millis(100);
            post(
                &d,
                s.id,
                json!({"hook_event_name": "Stop", "last_assistant_message": UNSURE}),
            )
            .await;
            tokio::time::sleep(Duration::from_millis(600)).await;
            assert_eq!(
                d.view(s.id).unwrap().state,
                SessionState::Done,
                "timed out: done, never a false need"
            );
            let ends = logged
                .0
                .lock()
                .iter()
                .filter(|op| matches!(op, TurnOp::End { .. }))
                .count();
            assert_eq!(ends, 2, "its turn ended as finished once the model gave up");

            let unsaid: Arc<dyn crew::Crew> = Arc::new(Reader {
                asks: None,
                wait: Duration::ZERO,
            });
            d.read_replies_with(&unsaid);
            turn_ending(&d, s.id, "again", UNSURE).await;
            tokio::time::sleep(Duration::from_millis(200)).await;
            assert_eq!(
                d.view(s.id).unwrap().state,
                SessionState::Done,
                "the model couldn't say: done"
            );
            drop((yes, unsaid));
        })
        .await;
    }

    #[tokio::test]
    async fn interrupting_ends_the_turn_with_esc_and_does_nothing_while_idle() {
        with_test_pool(build_pool, |pool| async move {
            let dir = tempfile::tempdir().unwrap();
            // A CLI that prints, in hex, the first byte it is sent.
            let cli = dir.path().join("esc-cli");
            workforce_common::executable::write(
                &cli,
                "#!/bin/sh\nstty raw -echo\nhead -c 1 | od -An -tx1\nexec sleep 60\n",
            )
            .unwrap();
            let (d, logged) = logged_desk(pool, dir.path(), cli).await;
            let s = new_session(&d, dir.path()).await;
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert_eq!(
                d.interrupt(s.id, None).unwrap().state,
                SessionState::Starting,
                "not working"
            );

            post(
                &d,
                s.id,
                json!({"hook_event_name": "UserPromptSubmit", "prompt": "run the suite"}),
            )
            .await;
            let v = d.interrupt(s.id, Some(By::you())).unwrap();
            crate::pty::tests::wait_for(&d.attach(s.id).unwrap(), "1b").await;
            assert_eq!((v.state, v.live), (SessionState::Done, true));
            assert!(
                logs(&logged, |ops| last_question(ops)
                    == Some((Outcome::Stopped, None)))
                .await,
                "the turn ended, not finished"
            );
            // Started, prompted, interrupted.
            assert!(recorded(&d, 3).await.iter().any(
                |(k, text, _)| *k == crew::Kind::Interrupted && text == "interrupted auth-fix"
            ));
        })
        .await;
    }
}

#[cfg(test)]
mod codex_stop_tests {
    use super::*;

    fn alive(pid: i32) -> bool {
        // SAFETY: signal 0 only checks that the process exists.
        unsafe { libc::kill(pid, 0) == 0 }
    }

    fn pid_in(file: &Path) -> i32 {
        std::fs::read_to_string(file)
            .unwrap()
            .trim()
            .parse()
            .unwrap()
    }

    /// A stand-in `codex app-server` that is busy with a turn: it ignores
    /// the polite signals, as does the worker it keeps in a process group
    /// of its own (Codex's `codex-code-mode-host`). It writes its session
    /// file and both pids where the test reads them.
    fn busy_server(dir: &Path) -> PathBuf {
        let path = dir.join("busy-codex");
        workforce_common::executable::write(
            &path,
            format!(
                "#!/bin/sh\ntrap '' HUP TERM\n\
                 echo turn > '{d}/rollout.jsonl'\n\
                 set -m\nsleep 300 &\necho $! > '{d}/worker.pid'\n\
                 echo $$ > '{d}/server.pid'\n\
                 : > \"${{3#unix://}}\"\n\
                 while :; do sleep 1; done\n",
                d = dir.display()
            ),
        )
        .unwrap();
        path
    }

    async fn held_server(dir: &Path, program: &Path) -> (CodexLink, i32, tempfile::TempDir) {
        let (hdir, socket, _cancel) = crate::holder::tests::holder().await;
        let holder = Holder::connect(&socket, crate::holder::tests::TOKEN)
            .await
            .unwrap();
        let sock = dir.join("run/s.sock");
        codex::prepare_socket(&sock).await.unwrap();
        let env = BTreeMap::from([("PATH".to_string(), "/usr/bin:/bin".to_string())]);
        let spec = codex::app_server(program, &sock, &env, None, codex::CommandShell::Login);
        let (pty, _) = holder
            .spawn(
                &spec,
                80,
                24,
                0,
                serde_json::json!({"kind": "codex-app-server"}),
                None,
            )
            .await
            .unwrap();
        codex::wait_for_socket(&sock).await.unwrap();
        let pid = pty.pid().unwrap() as i32;
        let link = CodexLink {
            server: Server::Held(Arc::new(pty)),
            socket: sock,
            watch: CancellationToken::new(),
            replies: mpsc::unbounded_channel().0,
            steers: mpsc::unbounded_channel().0,
            line_steers: mpsc::unbounded_channel().0,
            permissions: None,
            mode: None,
            settled: Settled::Said,
            network: None,
        };
        (link, pid, hdir)
    }

    #[tokio::test]
    async fn closing_a_session_leaves_no_app_server_or_worker_behind() {
        let dir = tempfile::tempdir().unwrap();
        let program = busy_server(dir.path());
        let (link, server, _hdir) = held_server(dir.path(), &program).await;
        let worker = pid_in(&dir.path().join("worker.pid"));
        assert!(alive(server) && alive(worker));

        link.stop();

        let deadline = std::time::Instant::now() + codex::STOP_GRACE + Duration::from_secs(8);
        while (alive(server) || alive(worker)) && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let left = (alive(server), alive(worker));
        // Whatever is left must not outlive the test.
        for pid in [server, worker] {
            // SAFETY: the pids are the stand-in's own.
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
        assert_eq!(left, (false, false), "(server, worker) still running");
        assert!(
            dir.path().join("rollout.jsonl").exists(),
            "the session file is Codex's, and stays"
        );
    }
}
