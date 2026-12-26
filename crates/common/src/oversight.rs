//! `[oversight]` in an agent's `config.toml`: whether it oversees the crew
//! (the person's other agents and their Claude Code and Codex sessions in
//! Desk), how much it may do on its own, and when it speaks up.
//!
//! ```toml
//! [oversight]
//! enabled = true
//! group = "g-acme" # absent: everything ungrouped
//! level = "watch" # watch | suggest | act | full
//! runtime = "classic" # classic | conversation
//! track = { crew = true, desk_sessions = true, external_sessions = true, workspaces = false }
//! wake = { waiting_minutes = 5, quiet_minutes = 30, remind_minutes = 120, on_finish = true, on_failure = true, on_message = true, hold_minutes = 2, answer_after_minutes = 10, settle_seconds = 20, compact_percent = 60 }
//! summaries = { morning = "09:00", evening = "" }
//! max_checkins_per_hour = 6
//! max_checkins_per_day = 100
//! act = { nudge = true, resume_restart = true, read_only_approvals = false, hand_out_work = true, interrupt = false, message_agents = false, message_terminal_sessions = false, answer_sessions = true, hand_off = false, set_mode = false }
//! work = { style = "sessions_only", parallel = 4, take_on = "handed", engine = "claude", model = "", max_turns_per_hour = 60, close_finished = true, watch = true, orphan_grace_minutes = 5, stall_minutes = 30 }
//! full = { repos = ["acme/acme-web", "~/dev/globex-api"], workflows = ["deploy.yml", "promote.yml"], budget_usd_per_day = 25 }
//! updates = { cheap_calls_per_day = 500, account_questions_per_day = 60, close_from_accounts = false, enabled = true, every_minutes = 3, max_wait_minutes = 10, away_after_minutes = 15 }
//! ```
//!
//! `[oversight.updates]` holds the cheap model's day: every session's
//! running account, the questions answered from a session's exchanges
//! (their own share), and later the boss's updates, all within
//! `cheap_calls_per_day`. Past it accounts are written plainly. The main
//! overseer's applies to every account, as the accounts are shared.
//! `close_from_accounts` lets a session's account close what the boss
//! asked the person about it, once the account shows the matter is past;
//! off until accounts and open items have run in real use.
//! `enabled` is the update composer: what changed on the crew, gathered
//! for `every_minutes` after the first result and sent by
//! `max_wait_minutes` at the latest, as one update in the boss's DM.
//! Off, updates are posted plainly from the rows.
//! `away_after_minutes`: the person is away once the boss's posts have
//! been unread that long; its updates then gather into one catch-up for
//! their return.
//!
//! Its cadence ([`Cadence`]) is in the same table: where each of six
//! kinds of event goes (`needs_you`, `problems`, `finished`, `progress`,
//! `routine`, and `stopped` for the boss itself stopping and coming back:
//! `"right_away"`, `"roundup"` or `"ask"`; needs-you `"ask"` is Off for a
//! boss that runs as one conversation, and right away for any other), how
//! often the roundup comes (`roundup`: `"30m"`,
//! `"1h"`, `"2h"`, `"meals"` for 09:00, 12:30 and 17:30, or `"never"`),
//! the quiet hours (`quiet_hours = "22:00-07:00"`, `""` for none) and
//! whether what needs the person still comes in them (`quiet_needs_you`),
//! which of the boss's decisions are told (`decisions`: `"important"` in
//! the roundup, `"important_right_away"`, `"all"` in the roundup, or
//! `"ask"`), and where else what comes right away goes (`also_to`: any of
//! `"desk"`, `"slack"`, `"iphone"`), and which of its working notes the
//! person sees in its chat (`working_notes`: `"off"`, `"important"` or
//! `"all"`). What main's DM shows of what the boss's work channels told or
//! asked the person (`pointers`: `"line"` for a line each, `"needs"` for
//! only what needs them, or `"off"`), and what the boss does with the
//! person's words in main about one channel's work (`move`: `"propose"` to
//! offer moving them there, `"auto"` to move them, `"never"`). Work channels
//! themselves are on unless `channels = "off"`, and at most `max_parallel`
//! of them (1 to 8, by default 3) take a turn at once; no preset changes
//! either. Unsaid, it is the Balanced preset ([`Cadence::preset`]); the
//! boss may change these itself on the person's word, as they are how it
//! talks to them, not its limits.
//!
//! ```toml
//! updates = { needs_you = "right_away", problems = "right_away", finished = "roundup", progress = "roundup", routine = "ask", stopped = "right_away", roundup = "1h", quiet_hours = "22:00-07:00", quiet_needs_you = true, decisions = "important", also_to = ["desk"], working_notes = "important" }
//! ```
//!
//! `full` is **Act fully**, and Act fully is unbound (below). `[oversight.full]`
//! `repos` (`owner/name`, which is GitHub's, a remote's URL, or a local
//! checkout's path) and `workflows` (file names, matched exactly) are kept
//! for what reads them, but no longer limit it. `budget_usd_per_day` is
//! optional (with none, only Stop bounds it), and when set Act fully holds
//! only while today's spend is under it; spent, it acts as `act` and says
//! why. The budget counts real money only: calls paid by an API key or a
//! cloud vendor (Bedrock, Vertex), never those on the person's Claude or
//! ChatGPT plans, whose API-equivalent value the ledger keeps but nobody
//! is billed for. `budget_cleared_at` (an RFC 3339 time, written when the
//! person clears a spent budget) starts today's count again from then.
//! `anywhere = true` is kept as said; it changes nothing more.
//! At `level = "full"` the overseer is **unbound** ([`Oversight::unbound`]),
//! whatever its lists and switches say, this hub's own boss or one served
//! from a grant: Desk allows every request its sessions ask the moment it
//! shows, and the boss answers every question itself, does every crew
//! action, and checks in as often as the work needs; the never-list
//! doesn't hold it. Only its budget (when set), the person's Stop and kill
//! switches, and the activity log (each decision kept, with its Undo)
//! remain.
//!
//! `group` is the sidebar group it oversees, as that group's boss: it sees
//! only that group, and the main overseer (no `group`) sees nothing inside
//! it. One agent oversees each scope; Desk checks the group is one of the
//! sidebar's.
//!
//! `[oversight.work]` is how it runs sessions for the person: the sessions
//! in its charge (handed to it, or every one with `take_on = "all"`) wake
//! it at each turn's end and with their reports, up to `max_turns_per_hour`
//! such turns (their questions always reach it), and at most `parallel` of
//! them start or work at once. With `close_finished`
//! (on unless said), the sessions it started, and at Act fully those
//! handed to it, are closed once their work is done (their PR merged,
//! their ticket finished, the session said so, or a day idle with nothing
//! open), never with uncommitted or unpushed work, nor while the person
//! is in one: below where it acts, it suggests it. With `watch` (on
//! unless said) it watches every plan it runs each minute
//! (`desk_crew::plan_watch`): a ticket in Doing whose session went away
//! for `orphan_grace_minutes` is started again, a session that ended its
//! turn waiting on CI or a merge is told when it lands, and the person is
//! told once when no ticket has moved for `stall_minutes`. The boss is
//! also woken once when a session it writes to hasn't taken its message,
//! nor moved, for as long.
//!
//! A session asks the overseer on Desk's line: with `on_message` it gets a
//! turn of its own for that, else every question goes straight to the
//! person. At `act`, `answer_sessions` lets it answer. An answer is a
//! message, so its words don't hold it: what the session then does is
//! judged as it does it, by its approvals and Desk's never-list.
//!
//! What the overseer sends an agent, or a session started in another
//! terminal, may lead to something done without asking: an agent acts under
//! its own permissions, and such a session may have been started not to ask.
//! So at level `act` it only suggests them, unless `message_agents` (nudges
//! and tasks to agents) or `message_terminal_sessions` (nudges to those
//! sessions) is on. What a message says isn't read for pushing or
//! sending; only what no overseer does at any level
//! (`workforce_desk::never`) holds it.
//!
//! A session in its charge is the person's while they are active in it:
//! `hold_minutes` after their last keystroke, prompt or message there. What
//! the session asks after that is the overseer's to answer; what it asks
//! while they are still typing waits for them. A question it ends a turn
//! on waits longer: the boss stays silent on it, no answer and no word to
//! the person, until `answer_after_minutes` after their last input there.
//!
//! A boss running as one conversation lets the sessions' turn ends and
//! stops settle for `settle_seconds` before it starts a round on them
//! alone, so a burst is one round; the person's words, and anything that
//! needs them, start one at once. It compacts its context between rounds
//! once that passes `compact_percent` of its model's window.
//!
//! Check-ins are spent from a rolling hour, `max_checkins_per_day` the
//! ceiling over a day; what happens while they are spent waits for the next
//! one. Something waiting on the person, or a question a session asked,
//! wakes it once, and again only after `remind_minutes`.
//!
//! `runtime` is how the boss runs: `classic`, its check-ins and focused
//! turns, or `conversation`, one continuous agent conversation per person
//! and scope that its notices go into (DW-868). Classic unless said.
//!
//! The table is read leniently by serde (it is kept as a raw value) and
//! checked here, so what is wrong with it is said in plain words, without
//! key names: Desk shows the refusal to the person as it is.

use serde::{Deserialize, Serialize};
use toml::Value;
pub use workforce_core::scope::Scope;

/// How much an overseer does on its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    /// Looks only.
    #[default]
    Watch,
    /// Every action becomes a suggestion the person accepts or dismisses.
    Suggest,
    /// The actions `[oversight.act]` allows run; the rest are suggestions.
    Act,
    /// Act fully: as `Act`, and shipping (merging, pushing to the default
    /// branch, tagging, promoting, deploying) in the repositories
    /// `[oversight.full]` names, within its daily budget.
    Full,
}

impl Level {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Watch => "watch",
            Self::Suggest => "suggest",
            Self::Act => "act",
            Self::Full => "full",
        }
    }

    /// The level `s` names, as [`Self::as_str`] spells it.
    pub fn parse(s: &str) -> Option<Self> {
        [Self::Watch, Self::Suggest, Self::Act, Self::Full]
            .into_iter()
            .find(|l| l.as_str() == s)
    }

    /// Its name as Desk shows it: "Watch", "Suggest", "Act", "Act fully".
    pub fn title(self) -> &'static str {
        match self {
            Self::Watch => "Watch",
            Self::Suggest => "Suggest",
            Self::Act => "Act",
            Self::Full => "Act fully",
        }
    }

    /// Whether it acts on its own: `act`, or `full` (which acts as `act`
    /// wherever Act fully doesn't reach).
    pub fn acts(self) -> bool {
        matches!(self, Self::Act | Self::Full)
    }
}

workforce_core::text_enum!(Runtime {
    Classic => "classic",
    Conversation => "conversation",
});

/// What the overseer keeps an eye on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Track {
    pub crew: bool,
    pub desk_sessions: bool,
    pub external_sessions: bool,
    pub workspaces: bool,
}

/// When the overseer speaks up on its own. A minute threshold of 0 is off.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Wake {
    pub waiting_minutes: u32,
    pub quiet_minutes: u32,
    /// How long before a question it already raised, still open and
    /// unchanged, is raised again; 0 never.
    pub remind_minutes: u32,
    pub on_finish: bool,
    pub on_failure: bool,
    /// A session's message to it on Desk's line wakes it; off, sessions'
    /// questions go to the person.
    pub on_message: bool,
    /// How long the person's last input into a session it runs keeps that
    /// session theirs.
    pub hold_minutes: u32,
    /// How long the person's last input into a session it oversees keeps
    /// that session's questions theirs: the boss says nothing of them
    /// until then.
    pub answer_after_minutes: u32,
    /// How long a session stopped on its boss (its choice laid out, a
    /// question, a hold) waits for the boss's answer before the person is
    /// given it; 0 never.
    pub waiting_after_minutes: u32,
    /// How long after the person was given what a session waits on it is
    /// said again, then after each reminder; the last repeats until it is
    /// answered. All 0 is never.
    pub waiting_remind_minutes: [u32; 3],
    /// How long a conversation boss lets sessions' turn ends and stops
    /// gather before a round on them alone; 0 starts one at once.
    pub settle_seconds: u32,
    /// The share of its model's window, in percent, past which a
    /// conversation boss's context is compacted between its rounds.
    pub compact_percent: u32,
}

/// The local times of the morning and evening summaries, `None` when off.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Summaries {
    pub morning: Option<(u32, u32)>,
    pub evening: Option<(u32, u32)>,
}

/// What the overseer may do without asking, at level `act`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Act {
    pub nudge: bool,
    pub resume_restart: bool,
    pub read_only_approvals: bool,
    pub hand_out_work: bool,
    /// Ending a session's turn (Esc in its terminal).
    pub interrupt: bool,
    /// Nudging an agent (with `nudge`), or handing it a task. Its turn
    /// answers to its Desk DM, relayed, at the trust of a paired device, so
    /// what it would post or send anywhere but Desk, delete, remember or
    /// hand on waits on the person (#64); its other tools run under its own
    /// permissions, as in any turn.
    pub message_agents: bool,
    /// Nudging a session started in another terminal (with `nudge`), which
    /// may have been started not to ask before it acts.
    pub message_terminal_sessions: bool,
    /// Answering what sessions ask it on Desk's line.
    pub answer_sessions: bool,
    /// Suggesting a session continue in another engine (`crew.handoff`):
    /// only ever a suggestion, since its brief goes to that engine's
    /// vendor; off, it isn't even suggested.
    pub hand_off: bool,
    /// Changing a session's permission mode (`crew.set_mode`): at `act`,
    /// to manual, accept edits or plan, never one that asks for less;
    /// unbound, to any.
    pub set_mode: bool,
}

/// The `[oversight.act]` switches as Desk's settings name them ("What it
/// may do without asking"), so what the overseer tells the person matches
/// what they see there.
pub mod switch {
    pub const NUDGE: &str = "Nudge";
    pub const RESUME_RESTART: &str = "Resume and restart";
    pub const READ_ONLY_APPROVALS: &str = "Allow read-only requests";
    pub const HAND_OUT_WORK: &str = "Hand out work";
    pub const INTERRUPT: &str = "Interrupt";
    pub const MESSAGE_AGENTS: &str = "Message agents";
    pub const ANSWER_SESSIONS: &str = "Answer sessions’ questions";
    pub const MESSAGE_TERMINAL_SESSIONS: &str = "Message sessions from other terminals";
    pub const SET_MODE: &str = "Change sessions’ permission mode";

    /// Why something waits on the person because the switch `label` is
    /// off, said so the overseer tells them which one to turn on.
    pub fn off(label: &str) -> String {
        format!("“{label}” is off in Desk; tell the person turning “{label}” on lets you do this")
    }
}

impl Act {
    /// The switches that are off, by the names Desk shows them under.
    pub fn off(&self) -> Vec<&'static str> {
        [
            (self.nudge, switch::NUDGE),
            (self.resume_restart, switch::RESUME_RESTART),
            (self.read_only_approvals, switch::READ_ONLY_APPROVALS),
            (self.hand_out_work, switch::HAND_OUT_WORK),
            (self.interrupt, switch::INTERRUPT),
            (self.message_agents, switch::MESSAGE_AGENTS),
            (self.answer_sessions, switch::ANSWER_SESSIONS),
            (
                self.message_terminal_sessions,
                switch::MESSAGE_TERMINAL_SESSIONS,
            ),
            (self.set_mode, switch::SET_MODE),
        ]
        .into_iter()
        .filter(|(on, _)| !on)
        .map(|(_, label)| label)
        .collect()
    }
}

/// `[oversight.full]`: where, and on what budget, Act fully ships.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct Full {
    /// The repositories it may ship in: `owner/name`, a remote's URL, or a
    /// local checkout's path, as the person wrote them.
    pub repos: Vec<String>,
    /// What it may spend in a day, in cents; `None` until said.
    pub budget_cents_per_day: Option<u64>,
    /// The GitHub workflows it may run (`gh workflow run`), by their file
    /// names exactly (`deploy.yml`); none, it runs none.
    pub workflows: Vec<String>,
    /// Not limited to `repos` and `workflows`: it ships in any repository
    /// and runs any workflow, and its budget is optional.
    pub anywhere: bool,
    /// When the person last cleared a spent budget: today's spend is
    /// counted from then (from midnight, when that is later).
    pub budget_cleared_at: Option<chrono::DateTime<chrono::Utc>>,
}

impl Full {
    /// The daily budget in dollars, when there is one.
    pub fn budget_usd_per_day(&self) -> Option<f64> {
        self.budget_cents_per_day.map(|c| c as f64 / 100.0)
    }
}

/// Why a boss served from a grant doesn't act fully: its grant gives no
/// daily budget (one of this hub's own may leave it blank).
pub const FULL_NO_BUDGET: &str = "Act fully needs a daily budget, so it acts within Desk for now.";
/// The most workflows Act fully may name.
pub const MAX_FULL_WORKFLOWS: usize = 20;
/// The most repositories Act fully may name.
pub const MAX_FULL_REPOS: usize = 50;
/// The largest daily budget Act fully may have, in dollars.
pub const MAX_FULL_BUDGET_USD: f64 = 10_000.0;

/// Which sessions the overseer takes on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum TakeOn {
    /// Only the sessions it starts and the ones the person hands it.
    #[default]
    Handed,
    /// Every session it can, as each appears.
    All,
}

impl TakeOn {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Handed => "handed",
            Self::All => "all",
        }
    }
}

/// Whether `m` reads as a model's name as Desk starts a session on one
/// (`workforce_desk`'s rule): short, a letter or digit first, then letters,
/// digits and `- _ . : / [ ] @`.
fn model_name_ok(m: &str) -> bool {
    m.len() <= 100
        && m.chars().next().is_some_and(|c| c.is_ascii_alphanumeric())
        && m.chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_.:/[]@".contains(c))
}

/// How the overseer does the work it is given: in real, visible sessions
/// the person can watch, type into and take over, or itself.
///
/// `[oversight.work] style` says it. A config from before `style` says
/// `prefer_sessions` (a switch) instead: on is [`Self::SessionsOnly`], off
/// [`Self::Direct`]. `style` wins when both are there, and Desk writes
/// both, so a hub that doesn't know `style` reads Prefer sessions as the
/// stricter Only in sessions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkStyle {
    /// Only in sessions: no coding work in-process (`code.*` and
    /// `coding.*` calls that change or run something, file writes inside
    /// code), no commands of its own, and helpers only for read-only
    /// lookups.
    #[default]
    SessionsOnly,
    /// Prefer sessions: changing code and long tasks go to sessions, while
    /// checks, lookups and ops (ssh, gh, reading files and logs, a quick
    /// command) it may run itself.
    PreferSessions,
    /// Do it myself: no session preference.
    Direct,
}

/// What a `style` that is none of the three is told.
const WRONG_STYLE: &str = "How it works must be \"sessions_only\" (Only in sessions), \"prefer_sessions\" (Prefer sessions) or \"direct\" (Do it myself).";

impl WorkStyle {
    pub const ALL: [Self; 3] = [Self::SessionsOnly, Self::PreferSessions, Self::Direct];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::SessionsOnly => "sessions_only",
            Self::PreferSessions => "prefer_sessions",
            Self::Direct => "direct",
        }
    }

    /// Its name in Desk's settings, as the person reads it.
    pub fn title(self) -> &'static str {
        match self {
            Self::SessionsOnly => "Only in sessions",
            Self::PreferSessions => "Prefer sessions",
            Self::Direct => "Do it myself",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|w| w.as_str() == s.trim())
    }

    /// Whether code changes and long tasks go to real sessions: every
    /// style but Do it myself.
    pub fn sessions_for_code(self) -> bool {
        self != Self::Direct
    }

    /// Whether every command, build and code change goes to a session.
    pub fn sessions_only(self) -> bool {
        self == Self::SessionsOnly
    }
}

/// How the overseer runs sessions for the person.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Work {
    /// Whether it does the work in real sessions or itself ([`WorkStyle`]).
    pub style: WorkStyle,
    /// How many of its sessions may be starting or working at once.
    pub parallel: u32,
    pub take_on: TakeOn,
    /// The engine new sessions run on when nothing says another.
    pub engine: String,
    /// The model they run on `engine`, as that engine names it; none (or
    /// `""`) is the engine's own default. A session on another engine runs
    /// that engine's default unless a model is asked for.
    pub model: Option<String>,
    /// Its turns for its sessions' turn ends and reports, in any hour;
    /// their questions reach it past them.
    pub max_turns_per_hour: u32,
    /// It closes the sessions it runs once their work is done
    /// (`desk_crew::closing`).
    pub close_finished: bool,
    /// It watches the plans it runs (`desk_crew::plan_watch`).
    pub watch: bool,
    /// How long a ticket in Doing may be without its session before it is
    /// started again.
    pub orphan_grace_minutes: u32,
    /// How long a plan may go without a ticket moving, while one is ready
    /// or in Doing, before the person is told; and a session without
    /// taking the boss's message or moving, before the boss is woken. Never
    /// off, and the same unbound: a message that never goes in is always
    /// the boss's to move.
    pub stall_minutes: u32,
}

/// The cheap model's day for the boss's reading (`[oversight.updates]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Updates {
    /// Account refreshes, questions about sessions and updates together.
    pub cheap_calls_per_day: u32,
    /// Questions' own share of them.
    pub account_questions_per_day: u32,
    /// Whether a session's account may close an open item about it once
    /// it shows the matter is past (the rule-based closers are always on).
    pub close_from_accounts: bool,
    /// The update composer: the boss's updates written from what changed,
    /// in place of its check-ins' prose at Act. Off: plain updates.
    pub enabled: bool,
    /// How long an update gathers after a result, and the least time
    /// between two.
    pub every_minutes: u32,
    /// How long a small change waits at most.
    pub max_wait_minutes: u32,
    /// How long the boss's posts go unread before the person is away.
    pub away_after_minutes: u32,
    /// When and how it tells the person what happened.
    pub cadence: Cadence,
}

/// Where one kind of event goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Route {
    /// A message of its own, at once.
    RightAway,
    /// In the next roundup.
    Roundup,
    /// Only when the person asks.
    Ask,
}

impl Route {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RightAway => "right_away",
            Self::Roundup => "roundup",
            Self::Ask => "ask",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim() {
            "right_away" => Some(Self::RightAway),
            "roundup" => Some(Self::Roundup),
            "ask" => Some(Self::Ask),
            _ => None,
        }
    }
}

/// How often the roundup comes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RoundupEvery {
    /// Every 30, 60 or 120 minutes, on the clock (:00, :30).
    Minutes(u32),
    /// Morning, lunch and end of day: 09:00, 12:30, 17:30.
    Meals,
    /// Never: only what comes right away.
    Never,
}

impl RoundupEvery {
    /// The times "morning, lunch and end of day" are.
    pub const MEALS: [(u32, u32); 3] = [(9, 0), (12, 30), (17, 30)];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Minutes(30) => "30m",
            Self::Minutes(120) => "2h",
            Self::Minutes(_) => "1h",
            Self::Meals => "meals",
            Self::Never => "never",
        }
    }

    fn parse(s: &str) -> Option<Self> {
        match s.trim() {
            "30m" => Some(Self::Minutes(30)),
            "1h" => Some(Self::Minutes(60)),
            "2h" => Some(Self::Minutes(120)),
            "meals" => Some(Self::Meals),
            "never" => Some(Self::Never),
            _ => None,
        }
    }
}

/// Which of the boss's decisions the person is told of.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Decided {
    /// The important ones (it merged, released, deleted, spent, overrode a
    /// session, or set something to happen later), in each roundup.
    Important,
    /// The important ones, right away.
    ImportantRightAway,
    /// Every one, in each roundup.
    All,
    /// Only when asked.
    Ask,
}

impl Decided {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Important => "important",
            Self::ImportantRightAway => "important_right_away",
            Self::All => "all",
            Self::Ask => "ask",
        }
    }

    fn parse(s: &str) -> Option<Self> {
        match s.trim() {
            "important" => Some(Self::Important),
            "important_right_away" => Some(Self::ImportantRightAway),
            "all" => Some(Self::All),
            "ask" => Some(Self::Ask),
            _ => None,
        }
    }
}

/// Where else what comes right away goes, beside the boss's DM.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct AlsoTo {
    /// A Desk notification.
    pub desk: bool,
    /// A Slack DM.
    pub slack: bool,
    /// The person's iPhone.
    pub iphone: bool,
}

/// Which of the boss's working notes the person sees in its chat.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkingNotes {
    Off,
    /// A failure, a question, a request, a limit, or a turn where it acted.
    Important,
    All,
}

impl WorkingNotes {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Important => "important",
            Self::All => "all",
        }
    }

    fn parse(s: &str) -> Option<Self> {
        match s.trim() {
            "off" => Some(Self::Off),
            "important" => Some(Self::Important),
            "all" => Some(Self::All),
            _ => None,
        }
    }
}

/// What a boss's main DM shows of what its work channels told or asked the
/// person: a line pointing to the channel for each, only for what needs
/// them, or nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Pointers {
    Line,
    Needs,
    Off,
}

impl Pointers {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Line => "line",
            Self::Needs => "needs",
            Self::Off => "off",
        }
    }

    fn parse(s: &str) -> Option<Self> {
        match s.trim() {
            "line" => Some(Self::Line),
            "needs" => Some(Self::Needs),
            "off" => Some(Self::Off),
            _ => None,
        }
    }
}

/// What a boss does with the person's words in main that are about one of
/// its work channels' work: offers to move them there, moves them, or
/// keeps them in main.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Moves {
    Propose,
    Auto,
    Never,
}

impl Moves {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Propose => "propose",
            Self::Auto => "auto",
            Self::Never => "never",
        }
    }

    fn parse(s: &str) -> Option<Self> {
        match s.trim() {
            "propose" => Some(Self::Propose),
            "auto" => Some(Self::Auto),
            "never" => Some(Self::Never),
            _ => None,
        }
    }
}

/// When and how the boss tells the person what happened
/// (`[oversight.updates]`'s cadence keys).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Cadence {
    /// A question only the person can answer, a pause only they can lift.
    /// Only on asking is Off for a boss that runs as one conversation, and
    /// right away for any other.
    pub needs_you: Route,
    /// Stuck, failed, out of plan, running low.
    pub problems: Route,
    /// Merged, released, closed.
    pub finished: Route,
    /// A step done, a restart, moving on.
    pub progress: Route,
    /// Nudges, checks, left alone.
    pub routine: Route,
    /// The boss itself stopped (failing, out of plan or budget), and back.
    pub stopped: Route,
    pub roundup: RoundupEvery,
    /// From and until, local time; none: no quiet hours.
    pub quiet_hours: Option<((u32, u32), (u32, u32))>,
    /// What needs the person still comes at once in the quiet hours.
    pub quiet_needs_you: bool,
    /// When, local time, the morning roundup of what needs the person
    /// comes; none: no roundup.
    pub needs_you_roundup: Option<(u32, u32)>,
    pub decisions: Decided,
    pub also_to: AlsoTo,
    pub working_notes: WorkingNotes,
    pub pointers: Pointers,
    /// `move` as `[oversight.updates]` says it.
    pub moves: Moves,
    /// Whether the boss opens a channel of its own for each piece of work
    /// it starts a session for (`channels = "on" | "off"`).
    pub channels: bool,
    /// How many of its channels and threads take a turn at once.
    pub max_parallel: u32,
    /// How many of its helpers, each at work on one of the person's
    /// requests, take a turn at once, beside its channels (DW-1231).
    pub max_helpers: u32,
}

/// When the morning roundup of what needs the person comes, unless said.
pub const NEEDS_YOU_ROUNDUP: (u32, u32) = (8, 30);

/// `(h, m)` as `[oversight.updates]` says a time: `08:30`.
pub fn clock_text((h, m): (u32, u32)) -> String {
    format!("{h:02}:{m:02}")
}

/// `"08:30"` as hours and minutes: two digits of minutes, a real time.
fn clock(x: &str) -> Option<(u32, u32)> {
    let (h, m) = x.trim().split_once(':')?;
    let (hours, minutes): (u32, u32) = (h.parse().ok()?, m.parse().ok()?);
    (hours <= 23 && minutes <= 59 && m.len() == 2).then_some((hours, minutes))
}

/// How many of a boss's channels take a turn at once, unless said.
pub const CHANNELS_PARALLEL: u32 = 3;
/// The most that may.
pub const MAX_CHANNELS_PARALLEL: i64 = 8;

/// How many of a boss's helpers take a turn at once, unless said.
pub const HELPERS_PARALLEL: u32 = 4;
/// The most that may.
pub const MAX_HELPERS_PARALLEL: i64 = 8;

/// The presets, by name, as the card offers them.
pub const PRESETS: [&str; 4] = ["as_it_happens", "balanced", "roundups_only", "very_quiet"];

/// What a preset sets: the six rows ([`Cadence::rows`]), the roundup, the
/// working notes and the channels' pointers.
type Shape = ([Route; 6], RoundupEvery, WorkingNotes, Pointers);

const BALANCED: Shape = (
    [
        Route::RightAway,
        Route::RightAway,
        Route::Roundup,
        Route::Roundup,
        Route::Ask,
        Route::RightAway,
    ],
    RoundupEvery::Minutes(60),
    WorkingNotes::Important,
    Pointers::Line,
);

/// The shape of the preset `name`, if one.
fn shape(name: &str) -> Option<Shape> {
    use Route::{Ask, RightAway as Now, Roundup as Later};
    match name {
        "as_it_happens" => Some((
            [Now, Now, Now, Now, Ask, Now],
            RoundupEvery::Never,
            WorkingNotes::Important,
            Pointers::Line,
        )),
        "balanced" => Some(BALANCED),
        "roundups_only" => Some((
            [Now, Later, Later, Later, Ask, Now],
            RoundupEvery::Minutes(60),
            WorkingNotes::Important,
            Pointers::Line,
        )),
        "very_quiet" => Some((
            [Later, Later, Later, Ask, Ask, Later],
            RoundupEvery::Minutes(120),
            WorkingNotes::Off,
            Pointers::Needs,
        )),
        _ => None,
    }
}

impl Default for Cadence {
    fn default() -> Self {
        Self::shaped(BALANCED)
    }
}

impl Cadence {
    /// The six rows' keys and what each is said as, in the order the
    /// settings show them.
    pub const ROWS: [(&'static str, &'static str); 6] = [
        ("needs_you", "what needs you"),
        ("problems", "problems"),
        ("finished", "finished work"),
        ("progress", "progress"),
        ("routine", "routine things"),
        ("stopped", "the boss stopping"),
    ];

    /// Every cadence key of `[oversight.updates]`.
    pub const KEYS: [&'static str; 18] = [
        "needs_you",
        "problems",
        "finished",
        "progress",
        "routine",
        "stopped",
        "roundup",
        "quiet_hours",
        "quiet_needs_you",
        "needs_you_roundup",
        "decisions",
        "also_to",
        "working_notes",
        "pointers",
        "move",
        "channels",
        "max_parallel",
        "max_helpers",
    ];

    /// The preset `name` ([`PRESETS`]): As it happens (all but routine at
    /// once, no roundups), Balanced (needs-you, problems and the boss
    /// stopping at once, finished and progress in the hourly roundup),
    /// Roundups only (all in the roundup; needs-you and the boss stopping
    /// still at once) or Very quiet (nothing at once: what is worth hearing
    /// in a roundup every two hours, progress and routine only on asking,
    /// no working notes, and channels' lines in main only for what needs
    /// the person). Each sets the six rows, the roundup, the working notes
    /// and the pointers; the rest is the default's.
    pub fn preset(name: &str) -> Option<Self> {
        shape(name).map(Self::shaped)
    }

    fn shaped((rows, roundup, working_notes, pointers): Shape) -> Self {
        let [needs_you, problems, finished, progress, routine, stopped] = rows;
        Self {
            needs_you,
            problems,
            finished,
            progress,
            routine,
            stopped,
            roundup,
            quiet_hours: Some(((22, 0), (7, 0))),
            quiet_needs_you: true,
            needs_you_roundup: Some(NEEDS_YOU_ROUNDUP),
            decisions: Decided::Important,
            also_to: AlsoTo {
                desk: true,
                slack: false,
                iphone: false,
            },
            working_notes,
            pointers,
            moves: Moves::Propose,
            channels: true,
            max_parallel: CHANNELS_PARALLEL,
            max_helpers: HELPERS_PARALLEL,
        }
    }

    /// How many of a boss's children take a turn at once: of its helpers
    /// when `helpers`, else of its channels and threads.
    pub fn slots(&self, helpers: bool) -> u32 {
        match helpers {
            true => self.max_helpers,
            false => self.max_parallel,
        }
    }

    /// The six rows, in the order the settings show them ([`Self::ROWS`]).
    pub fn rows(&self) -> [Route; 6] {
        [
            self.needs_you,
            self.problems,
            self.finished,
            self.progress,
            self.routine,
            self.stopped,
        ]
    }

    /// The preset its rows, roundup and working notes are, if one: any
    /// other is Custom. The pointers a preset sets don't name it, so a
    /// preset chosen before there were channels stays itself.
    pub fn preset_name(&self) -> Option<&'static str> {
        let mine = (self.rows(), self.roundup, self.working_notes);
        PRESETS.into_iter().find(|p| {
            shape(p).is_some_and(|(rows, roundup, notes, _)| (rows, roundup, notes) == mine)
        })
    }

    /// Every key, as `[oversight.updates]` says it.
    pub fn written(&self) -> toml::Table {
        let quiet = self.quiet_hours.map_or(String::new(), |(from, until)| {
            format!("{}-{}", clock_text(from), clock_text(until))
        });
        let also_to = [
            ("desk", self.also_to.desk),
            ("slack", self.also_to.slack),
            ("iphone", self.also_to.iphone),
        ]
        .into_iter()
        .filter(|(_, on)| *on)
        .map(|(to, _)| Value::from(to))
        .collect::<Vec<_>>();
        self.preset_keys()
            .map(|(k, v)| (k.to_string(), Value::from(v)))
            .chain([
                ("quiet_hours".into(), Value::from(quiet)),
                ("quiet_needs_you".into(), Value::from(self.quiet_needs_you)),
                (
                    "needs_you_roundup".into(),
                    Value::from(self.needs_you_roundup.map_or(String::new(), clock_text)),
                ),
                ("decisions".into(), Value::from(self.decisions.as_str())),
                ("also_to".into(), Value::Array(also_to)),
                ("move".into(), Value::from(self.moves.as_str())),
                ("channels".into(), Value::from(on_off(self.channels))),
                (
                    "max_parallel".into(),
                    Value::from(i64::from(self.max_parallel)),
                ),
                (
                    "max_helpers".into(),
                    Value::from(i64::from(self.max_helpers)),
                ),
            ])
            .collect()
    }

    /// It with `keys`, some of `[oversight.updates]`'s, laid over it, or
    /// what is wrong with them, in plain words.
    pub fn laid(&self, keys: &toml::Table) -> Result<Self, String> {
        let mut t = self.written();
        t.extend(keys.iter().map(|(k, v)| (k.clone(), v.clone())));
        cadence_of(Some(&t))
    }

    /// What a preset sets, each key as `[oversight.updates]` says it.
    pub fn preset_keys(&self) -> impl Iterator<Item = (&'static str, &'static str)> {
        Self::ROWS
            .into_iter()
            .zip(self.rows())
            .map(|((k, _), r)| (k, r.as_str()))
            .chain([
                ("roundup", self.roundup.as_str()),
                ("working_notes", self.working_notes.as_str()),
                ("pointers", self.pointers.as_str()),
            ])
    }
}

/// The longest an update may gather or wait.
pub const MAX_UPDATE_MINUTES: i64 = 240;

/// The most cheap calls a day may allow.
pub const MAX_CHEAP_CALLS: i64 = 10_000;

/// The most sessions an overseer may run at once.
pub const MAX_PARALLEL: i64 = 12;
/// The most turns an hour it may spend on its sessions' turn ends.
pub const MAX_WORK_TURNS_PER_HOUR: i64 = 600;

/// An agent's `[oversight]`, every default filled in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Oversight {
    pub enabled: bool,
    /// What it oversees: everything ungrouped, or one sidebar group.
    pub scope: Scope,
    pub level: Level,
    pub runtime: Runtime,
    pub track: Track,
    pub wake: Wake,
    pub summaries: Summaries,
    /// Check-ins in any hour.
    pub max_checkins_per_hour: u32,
    /// Check-ins in a day, the ceiling over the hourly budget.
    pub max_checkins_per_day: u32,
    pub act: Act,
    pub work: Work,
    /// `[oversight.full]`, read whatever the level (kept for when it is
    /// `full`).
    pub full: Full,
    pub updates: Updates,
}

/// What the group it oversees is said wrongly as.
pub const NOT_A_GROUP: &str = "The group it oversees must be one of your sidebar's groups.";

/// The longest a minute threshold may be: a day.
pub const MAX_MINUTES: i64 = 1440;
/// The most check-ins a day may allow.
pub const MAX_CHECKINS: i64 = 500;
/// The most check-ins an hour may allow: one a minute.
pub const MAX_CHECKINS_PER_HOUR: i64 = 60;
/// How long, by default, the person's last input into a session the
/// overseer runs keeps it theirs.
pub const HOLD_MINUTES: u32 = 2;
/// The longest that hold may be: an hour.
pub const MAX_HOLD_MINUTES: i64 = 60;
/// How long, by default, the person's last input into a session keeps its
/// questions theirs.
pub const ANSWER_AFTER_MINUTES: u32 = 10;
/// How long, by default, a session stopped on its boss waits for the
/// boss's answer before the person is given it.
pub const WAITING_AFTER_MINUTES: u32 = 2;
/// The reminders, by default, of what a session waits on the person for:
/// 10 minutes, 30 minutes, then hourly.
pub const WAITING_REMIND_MINUTES: [u32; 3] = [10, 30, 60];
/// How long, by default, sessions' turn ends settle before a boss's round
/// on them alone, and the longest that may be: five minutes.
pub const SETTLE_SECONDS: u32 = 20;
pub const MAX_SETTLE_SECONDS: i64 = 300;
/// The share of the window, by default, past which a boss's context is
/// compacted between its rounds, and within what it may be set.
pub const COMPACT_PERCENT: u32 = 60;
pub const COMPACT_PERCENTS: std::ops::RangeInclusive<i64> = 20..=90;

impl Default for Oversight {
    fn default() -> Self {
        Self {
            enabled: false,
            scope: Scope::Ungrouped,
            level: Level::Watch,
            runtime: Runtime::Classic,
            track: Track {
                crew: true,
                desk_sessions: true,
                external_sessions: true,
                workspaces: false,
            },
            wake: Wake {
                waiting_minutes: 5,
                quiet_minutes: 30,
                remind_minutes: 120,
                on_finish: true,
                on_failure: true,
                on_message: true,
                hold_minutes: HOLD_MINUTES,
                answer_after_minutes: ANSWER_AFTER_MINUTES,
                waiting_after_minutes: WAITING_AFTER_MINUTES,
                waiting_remind_minutes: WAITING_REMIND_MINUTES,
                settle_seconds: SETTLE_SECONDS,
                compact_percent: COMPACT_PERCENT,
            },
            summaries: Summaries {
                morning: Some((9, 0)),
                evening: None,
            },
            max_checkins_per_hour: 6,
            max_checkins_per_day: 100,
            act: Act {
                nudge: true,
                resume_restart: true,
                read_only_approvals: false,
                // At Act it starts the sessions its work needs: working
                // only in sessions too, that is how it does any.
                hand_out_work: true,
                interrupt: false,
                message_agents: false,
                message_terminal_sessions: false,
                answer_sessions: true,
                hand_off: false,
                set_mode: false,
            },
            work: Work {
                style: WorkStyle::SessionsOnly,
                parallel: 4,
                take_on: TakeOn::Handed,
                engine: "claude".into(),
                model: None,
                max_turns_per_hour: 60,
                close_finished: true,
                watch: true,
                orphan_grace_minutes: 5,
                stall_minutes: 30,
            },
            full: Full::default(),
            updates: Updates {
                cheap_calls_per_day: 500,
                account_questions_per_day: 60,
                close_from_accounts: false,
                enabled: true,
                every_minutes: 3,
                max_wait_minutes: 10,
                away_after_minutes: 15,
                cadence: Cadence::default(),
            },
        }
    }
}

type Table = toml::map::Map<String, Value>;

fn table<'a>(value: Option<&'a Value>, what: &str) -> Result<Option<&'a Table>, String> {
    match value {
        None => Ok(None),
        Some(Value::Table(t)) => Ok(Some(t)),
        Some(_) => Err(format!(
            "The settings for {what} need to be a group of settings."
        )),
    }
}

/// `on` as `[oversight.updates]` says a switch that is `"on"` or `"off"`.
fn on_off(on: bool) -> &'static str {
    match on {
        true => "on",
        false => "off",
    }
}

/// The choice `key` of `t` says, read by `parse`; `default` unsaid, and
/// `wrong` when it is no choice.
fn chosen<T>(
    t: Option<&Table>,
    key: &str,
    default: T,
    parse: fn(&str) -> Option<T>,
    wrong: &str,
) -> Result<T, String> {
    match t.and_then(|t| t.get(key)) {
        None => Ok(default),
        Some(Value::String(s)) => parse(s).ok_or_else(|| wrong.to_string()),
        Some(_) => Err(wrong.to_string()),
    }
}

fn switch(t: Option<&Table>, key: &str, default: bool, what: &str) -> Result<bool, String> {
    match t.and_then(|t| t.get(key)) {
        None => Ok(default),
        Some(Value::Boolean(b)) => Ok(*b),
        Some(_) => Err(format!(
            "Whether {what} is on or off must be true or false."
        )),
    }
}

fn whole(
    t: Option<&Table>,
    key: &str,
    default: u32,
    range: std::ops::RangeInclusive<i64>,
    problem: &str,
) -> Result<u32, String> {
    match t.and_then(|t| t.get(key)) {
        None => Ok(default),
        Some(Value::Integer(n)) if range.contains(n) => Ok(*n as u32),
        Some(_) => Err(problem.to_string()),
    }
}

/// A list of one to three reminder gaps in minutes, 0 to a day each; the
/// last repeats, so `[60]` is hourly.
fn reminders(t: Option<&Table>, key: &str, default: [u32; 3]) -> Result<[u32; 3], String> {
    let wrong = || {
        format!(
            "When it reminds you of what a session waits on must be a list of one to three whole numbers of minutes, each from 0 to {MAX_MINUTES} (a day)."
        )
    };
    match t.and_then(|t| t.get(key)) {
        None => Ok(default),
        Some(Value::Array(items)) if (1..=3).contains(&items.len()) => {
            let mut gaps = Vec::new();
            for i in items {
                match i.as_integer() {
                    Some(n) if (0..=MAX_MINUTES).contains(&n) => gaps.push(n as u32),
                    _ => return Err(wrong()),
                }
            }
            let last = *gaps.last().unwrap_or(&0);
            gaps.resize(3, last);
            Ok([gaps[0], gaps[1], gaps[2]])
        }
        Some(_) => Err(wrong()),
    }
}

/// `"09:00"` as hours and minutes; `""` is off.
fn time(
    t: Option<&Table>,
    key: &str,
    default: Option<(u32, u32)>,
    what: &str,
) -> Result<Option<(u32, u32)>, String> {
    let problem = || {
        format!("The time of the {what} summary must look like 09:00 or 18:30, or be empty to turn it off.")
    };
    match t.and_then(|t| t.get(key)) {
        None => Ok(default),
        Some(Value::String(s)) if s.trim().is_empty() => Ok(None),
        Some(Value::String(s)) => {
            let (h, m) = s.trim().split_once(':').ok_or_else(problem)?;
            let h: u32 = h.parse().map_err(|_| problem())?;
            let m: u32 = m.parse().map_err(|_| problem())?;
            if h > 23 || m > 59 || s.trim().split_once(':').is_some_and(|(_, m)| m.len() != 2) {
                return Err(problem());
            }
            Ok(Some((h, m)))
        }
        Some(_) => Err(problem()),
    }
}

/// The cadence keys of `[oversight.updates]` as written, or what is wrong
/// with them, in plain words.
fn cadence_of(t: Option<&Table>) -> Result<Cadence, String> {
    let d = Cadence::default();
    let row = |i: usize| -> Result<Route, String> {
        let (key, what) = Cadence::ROWS[i];
        let wrong = || {
            format!(
                "When you hear of {what} must be right away, in the roundup, or only if you ask."
            )
        };
        match t.and_then(|t| t.get(key)) {
            None => Ok(d.rows()[i]),
            Some(Value::String(s)) => Route::parse(s).ok_or_else(wrong),
            Some(_) => Err(wrong()),
        }
    };
    let [needs_you, problems, finished, progress, routine, stopped] = std::array::from_fn(row);
    let roundup = match t.and_then(|t| t.get("roundup")) {
        None => d.roundup,
        Some(Value::String(s)) => RoundupEvery::parse(s).ok_or(
            "How often the roundup comes must be every 30 minutes, every hour, every 2 hours, morning, lunch and end of day, or never.",
        )?,
        Some(_) => {
            return Err("How often the roundup comes must be every 30 minutes, every hour, every 2 hours, morning, lunch and end of day, or never.".into())
        }
    };
    let quiet_wrong = "The quiet hours must look like 22:00-07:00, or be empty for none.";
    let quiet_hours = match t.and_then(|t| t.get("quiet_hours")) {
        None => d.quiet_hours,
        Some(Value::String(s)) if s.trim().is_empty() => None,
        Some(Value::String(s)) => {
            let (from, until) = s.trim().split_once('-').ok_or(quiet_wrong)?;
            match (clock(from), clock(until)) {
                (Some(f), Some(u)) if f != u => Some((f, u)),
                _ => return Err(quiet_wrong.into()),
            }
        }
        Some(_) => return Err(quiet_wrong.into()),
    };
    let roundup_wrong =
        "The morning roundup of what needs you must be a time like 08:30, or empty for none.";
    let needs_you_roundup = match t.and_then(|t| t.get("needs_you_roundup")) {
        None => d.needs_you_roundup,
        Some(Value::String(s)) if s.trim().is_empty() => None,
        Some(Value::String(s)) => Some(clock(s).ok_or(roundup_wrong)?),
        Some(_) => return Err(roundup_wrong.into()),
    };
    let decisions_wrong = "Which of its decisions you hear of must be the important ones in the roundup, the important ones right away, every one in the roundup, or only when you ask.";
    let decisions = match t.and_then(|t| t.get("decisions")) {
        None => d.decisions,
        Some(Value::String(s)) => Decided::parse(s).ok_or(decisions_wrong)?,
        Some(_) => return Err(decisions_wrong.into()),
    };
    let also_wrong =
        "Where else what comes right away goes must be a list of desk, slack and iphone.";
    let also_to = match t.and_then(|t| t.get("also_to")) {
        None => d.also_to,
        Some(Value::Array(items)) => {
            let mut a = AlsoTo {
                desk: false,
                slack: false,
                iphone: false,
            };
            for i in items {
                match i.as_str().map(str::trim) {
                    Some("desk") => a.desk = true,
                    Some("slack") => a.slack = true,
                    Some("iphone") => a.iphone = true,
                    _ => return Err(also_wrong.into()),
                }
            }
            a
        }
        Some(_) => return Err(also_wrong.into()),
    };
    let notes_wrong =
        "Which of its working notes you see must be none, the important ones, or all.";
    let working_notes = chosen(
        t,
        "working_notes",
        d.working_notes,
        WorkingNotes::parse,
        notes_wrong,
    )?;
    let pointers = chosen(
        t,
        "pointers",
        d.pointers,
        Pointers::parse,
        "What main shows of its channels must be a line for each update, only what needs you, or nothing.",
    )?;
    let moves = chosen(
        t,
        "move",
        d.moves,
        Moves::parse,
        "What happens to your words in main about a channel's work must be an offer to move them, moving them, or never.",
    )?;
    let channels = chosen(
        t,
        "channels",
        d.channels,
        |s| match s.trim() {
            "on" => Some(true),
            "off" => Some(false),
            _ => None,
        },
        "Work channels must be on or off.",
    )?;
    let max_parallel = whole(
        t,
        "max_parallel",
        d.max_parallel,
        1..=MAX_CHANNELS_PARALLEL,
        "How many channels work at once must be a whole number from 1 to 8.",
    )?;
    let max_helpers = whole(
        t,
        "max_helpers",
        d.max_helpers,
        1..=MAX_HELPERS_PARALLEL,
        "How many helpers work at once must be a whole number from 1 to 8.",
    )?;
    let c = Cadence {
        needs_you: needs_you?,
        problems: problems?,
        finished: finished?,
        progress: progress?,
        routine: routine?,
        stopped: stopped?,
        roundup,
        quiet_hours,
        quiet_needs_you: switch(
            t,
            "quiet_needs_you",
            d.quiet_needs_you,
            "telling you at once in the quiet hours when something needs you",
        )?,
        needs_you_roundup,
        decisions,
        also_to,
        working_notes,
        pointers,
        moves,
        channels,
        max_parallel,
        max_helpers,
    };
    // A row kept for the roundup, with no roundups, would never be told.
    if c.roundup == RoundupEvery::Never {
        let waiting: Vec<&str> = Cadence::ROWS
            .into_iter()
            .zip(c.rows())
            .filter(|(_, r)| *r == Route::Roundup)
            .map(|((_, what), _)| what)
            .collect();
        if !waiting.is_empty() {
            return Err(format!(
                "With no roundups, {} would never be told: send {} right away or only if you ask, or choose how often the roundup comes.",
                waiting.join(" and "),
                match waiting.len() {
                    1 => "it",
                    _ => "them",
                }
            ));
        }
    }
    Ok(c)
}

/// `[oversight.full]` as written, or what is wrong with it.
fn full_of(t: Option<&Table>) -> Result<Full, String> {
    let repos_wrong = || {
        format!(
            "The repositories it may ship in must be a list of up to {MAX_FULL_REPOS} names like acme/acme-web, remote addresses, or folder paths."
        )
    };
    let repos = match t.and_then(|t| t.get("repos")) {
        None => Vec::new(),
        Some(Value::Array(items)) if items.len() <= MAX_FULL_REPOS => {
            let mut out: Vec<String> = Vec::new();
            for item in items {
                match item {
                    Value::String(r) if !r.trim().is_empty() && r.trim().len() <= 500 => {
                        let r = r.trim().to_string();
                        if !out.contains(&r) {
                            out.push(r);
                        }
                    }
                    _ => return Err(repos_wrong()),
                }
            }
            out
        }
        Some(_) => return Err(repos_wrong()),
    };
    let workflows_wrong = || {
        format!(
            "The workflows it may run must be a list of up to {MAX_FULL_WORKFLOWS} file names like deploy.yml."
        )
    };
    let workflows = match t.and_then(|t| t.get("workflows")) {
        None => Vec::new(),
        Some(Value::Array(items)) if items.len() <= MAX_FULL_WORKFLOWS => {
            let mut out: Vec<String> = Vec::new();
            for item in items {
                match item {
                    // A plain file name: gh would read a path, or a number
                    // as a workflow's id.
                    Value::String(w)
                        if w.len() <= 200
                            && w.chars().all(|c| {
                                c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')
                            })
                            && w.strip_suffix(".yml")
                                .or_else(|| w.strip_suffix(".yaml"))
                                .is_some_and(|stem| {
                                    !stem.is_empty()
                                        && !stem.starts_with('.')
                                        && !stem.chars().all(|c| c.is_ascii_digit())
                                }) =>
                    {
                        if !out.contains(w) {
                            out.push(w.clone());
                        }
                    }
                    _ => return Err(workflows_wrong()),
                }
            }
            out
        }
        Some(_) => return Err(workflows_wrong()),
    };
    let budget_wrong = || {
        format!(
            "Its daily budget must be an amount in dollars above 0 and up to {MAX_FULL_BUDGET_USD}."
        )
    };
    let usd = match t.and_then(|t| t.get("budget_usd_per_day")) {
        None => None,
        Some(Value::Integer(n)) => Some(*n as f64),
        Some(Value::Float(f)) => Some(*f),
        Some(_) => return Err(budget_wrong()),
    };
    let budget_cents_per_day = match usd {
        None => None,
        Some(u) if u.is_finite() && u > 0.0 && u <= MAX_FULL_BUDGET_USD => {
            Some(((u * 100.0).round() as u64).max(1))
        }
        Some(_) => return Err(budget_wrong()),
    };
    let anywhere = switch(t, "anywhere", false, "Act fully anywhere")?;
    let cleared_wrong = || "When its budget was last cleared must be a time.".to_string();
    let budget_cleared_at = match t.and_then(|t| t.get("budget_cleared_at")) {
        None => None,
        Some(Value::String(at)) => Some(
            chrono::DateTime::parse_from_rfc3339(at.trim())
                .map_err(|_| cleared_wrong())?
                .with_timezone(&chrono::Utc),
        ),
        Some(Value::Datetime(at)) => Some(
            chrono::DateTime::parse_from_rfc3339(&at.to_string())
                .map_err(|_| cleared_wrong())?
                .with_timezone(&chrono::Utc),
        ),
        Some(_) => return Err(cleared_wrong()),
    };
    Ok(Full {
        repos,
        budget_cents_per_day,
        workflows,
        anywhere,
        budget_cleared_at,
    })
}

impl Oversight {
    /// The `[oversight]` table as the hub runs it, or what is wrong with it,
    /// in plain words. Keys this hub does not know are ignored.
    pub fn from_value(value: &Value) -> Result<Self, String> {
        let d = Self::default();
        let root = table(Some(value), "overseeing the crew")?;
        let level = match root.and_then(|t| t.get("level")) {
            None => d.level,
            Some(v) => v.as_str().map(str::trim).and_then(Level::parse).ok_or(
                "How much the overseer does on its own must be watch, suggest, act or full.",
            )?,
        };
        let runtime = match root.and_then(|t| t.get("runtime")) {
            None => d.runtime,
            Some(v) => v
                .as_str()
                .and_then(|r| Runtime::parse(r.trim()).ok())
                .ok_or("How the overseer runs must be classic or conversation.")?,
        };
        let scope = match root.and_then(|t| t.get("group")) {
            None => Scope::Ungrouped,
            Some(Value::String(g)) if g.trim() == "ungrouped" => Scope::Ungrouped,
            Some(Value::String(g)) if !g.trim().is_empty() && g.trim().len() <= 100 => {
                Scope::Group(g.trim().to_string())
            }
            Some(_) => return Err(NOT_A_GROUP.into()),
        };
        let track = table(root.and_then(|t| t.get("track")), "what it keeps an eye on")?;
        let wake = table(root.and_then(|t| t.get("wake")), "when it speaks up")?;
        let summaries = table(root.and_then(|t| t.get("summaries")), "the summaries")?;
        let act = table(
            root.and_then(|t| t.get("act")),
            "what it may do without asking",
        )?;
        let work = table(
            root.and_then(|t| t.get("work")),
            "how it runs sessions for you",
        )?;
        let full = full_of(table(
            root.and_then(|t| t.get("full")),
            "what it may ship on its own",
        )?)?;
        let updates = table(
            root.and_then(|t| t.get("updates")),
            "how it keeps you posted",
        )?;
        // `style`, else the switch it replaced: on is only in sessions. The
        // switch is read either way, so a wrong one is said even beside a
        // style (Desk writes both, for hubs from before `style`).
        let sessions = switch(
            work,
            "prefer_sessions",
            d.work.style.sessions_for_code(),
            "always using real sessions",
        )?;
        let style = match work.and_then(|t| t.get("style")) {
            Some(v) => v.as_str().and_then(WorkStyle::parse).ok_or(WRONG_STYLE)?,
            None if sessions => WorkStyle::SessionsOnly,
            None => WorkStyle::Direct,
        };
        let take_on = match work.and_then(|t| t.get("take_on")) {
            None => d.work.take_on,
            Some(Value::String(s)) if s.trim() == "handed" => TakeOn::Handed,
            Some(Value::String(s)) if s.trim() == "all" => TakeOn::All,
            Some(_) => {
                return Err("Whether it takes on sessions must be \"handed\" or \"all\".".into())
            }
        };
        let engine = match work.and_then(|t| t.get("engine")) {
            None => d.work.engine.clone(),
            Some(Value::String(s))
                if !s.trim().is_empty()
                    && s.trim()
                        .chars()
                        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit()) =>
            {
                s.trim().to_string()
            }
            Some(_) => {
                return Err(
                    "Its default engine must be named in one word, such as claude or codex.".into(),
                )
            }
        };
        let model = match work.and_then(|t| t.get("model")) {
            None => d.work.model.clone(),
            Some(Value::String(s)) if s.trim().is_empty() => None,
            Some(Value::String(s)) if model_name_ok(s.trim()) => Some(s.trim().to_string()),
            Some(_) => {
                return Err(
                    "Its default model must be a model's name: letters, digits and - _ . : / [ ] @, starting with a letter or digit."
                        .into(),
                )
            }
        };
        let every_minutes = whole(
            updates,
            "every_minutes",
            d.updates.every_minutes,
            1..=MAX_UPDATE_MINUTES,
            &format!(
                "The minutes an update gathers must be a whole number from 1 to {MAX_UPDATE_MINUTES}."
            ),
        )?;
        let max_wait_minutes = whole(
            updates,
            "max_wait_minutes",
            d.updates.max_wait_minutes.max(every_minutes),
            i64::from(every_minutes)..=MAX_UPDATE_MINUTES,
            &format!(
                "The most minutes a small change waits for an update must be a whole number from {every_minutes} (how long an update gathers) to {MAX_UPDATE_MINUTES}."
            ),
        )?;
        let away_after_minutes = whole(
            updates,
            "away_after_minutes",
            d.updates.away_after_minutes,
            1..=MAX_UPDATE_MINUTES,
            &format!(
                "The minutes before the person counts as away must be a whole number from 1 to {MAX_UPDATE_MINUTES}."
            ),
        )?;
        let minutes = |key: &str, default: u32, what: &str| {
            whole(
                wake,
                key,
                default,
                0..=MAX_MINUTES,
                &format!(
                    "The minutes before it speaks up about {what} must be a whole number from 0 (never) to {MAX_MINUTES} (a day)."
                ),
            )
        };
        Ok(Self {
            enabled: switch(root, "enabled", d.enabled, "overseeing the crew")?,
            scope,
            level,
            runtime,
            track: Track {
                crew: switch(track, "crew", d.track.crew, "watching your agents")?,
                desk_sessions: switch(
                    track,
                    "desk_sessions",
                    d.track.desk_sessions,
                    "watching the sessions started in Desk",
                )?,
                external_sessions: switch(
                    track,
                    "external_sessions",
                    d.track.external_sessions,
                    "watching sessions in other terminals",
                )?,
                workspaces: switch(
                    track,
                    "workspaces",
                    d.track.workspaces,
                    "watching other workspaces",
                )?,
            },
            wake: Wake {
                waiting_minutes: minutes(
                    "waiting_minutes",
                    d.wake.waiting_minutes,
                    "something waiting on you",
                )?,
                quiet_minutes: minutes("quiet_minutes", d.wake.quiet_minutes, "work gone quiet")?,
                remind_minutes: minutes(
                    "remind_minutes",
                    d.wake.remind_minutes,
                    "a question it already raised",
                )?,
                on_finish: switch(
                    wake,
                    "on_finish",
                    d.wake.on_finish,
                    "speaking up when work finishes",
                )?,
                on_failure: switch(
                    wake,
                    "on_failure",
                    d.wake.on_failure,
                    "speaking up when work fails",
                )?,
                on_message: switch(
                    wake,
                    "on_message",
                    d.wake.on_message,
                    "answering when a session asks it something",
                )?,
                hold_minutes: whole(
                    wake,
                    "hold_minutes",
                    d.wake.hold_minutes,
                    1..=MAX_HOLD_MINUTES,
                    &format!(
                        "How long your typing in a session keeps it yours must be a whole number of minutes from 1 to {MAX_HOLD_MINUTES}."
                    ),
                )?,
                answer_after_minutes: whole(
                    wake,
                    "answer_after_minutes",
                    d.wake.answer_after_minutes,
                    1..=MAX_HOLD_MINUTES,
                    &format!(
                        "How long your typing in a session keeps its questions yours must be a whole number of minutes from 1 to {MAX_HOLD_MINUTES}."
                    ),
                )?,
                waiting_after_minutes: whole(
                    wake,
                    "waiting_after_minutes",
                    d.wake.waiting_after_minutes,
                    0..=MAX_HOLD_MINUTES,
                    &format!(
                        "How long a session waits on its boss before you're asked must be a whole number of minutes from 0 (never) to {MAX_HOLD_MINUTES}."
                    ),
                )?,
                waiting_remind_minutes: reminders(
                    wake,
                    "waiting_remind_minutes",
                    d.wake.waiting_remind_minutes,
                )?,
                settle_seconds: whole(
                    wake,
                    "settle_seconds",
                    d.wake.settle_seconds,
                    0..=MAX_SETTLE_SECONDS,
                    &format!(
                        "How long finished turns gather before the boss looks at them must be a whole number of seconds from 0 (at once) to {MAX_SETTLE_SECONDS}."
                    ),
                )?,
                compact_percent: whole(
                    wake,
                    "compact_percent",
                    d.wake.compact_percent,
                    COMPACT_PERCENTS,
                    &format!(
                        "How full the boss's context gets before it is compacted must be a whole percentage from {} to {}.",
                        COMPACT_PERCENTS.start(),
                        COMPACT_PERCENTS.end()
                    ),
                )?,
            },
            summaries: Summaries {
                morning: time(summaries, "morning", d.summaries.morning, "morning")?,
                evening: time(summaries, "evening", d.summaries.evening, "evening")?,
            },
            max_checkins_per_hour: whole(
                root,
                "max_checkins_per_hour",
                d.max_checkins_per_hour,
                1..=MAX_CHECKINS_PER_HOUR,
                &format!(
                    "The most check-ins an hour must be a whole number from 1 to {MAX_CHECKINS_PER_HOUR}."
                ),
            )?,
            max_checkins_per_day: whole(
                root,
                "max_checkins_per_day",
                d.max_checkins_per_day,
                1..=MAX_CHECKINS,
                &format!(
                    "The most check-ins a day must be a whole number from 1 to {MAX_CHECKINS}."
                ),
            )?,
            act: Act {
                nudge: switch(act, "nudge", d.act.nudge, "nudging without asking")?,
                resume_restart: switch(
                    act,
                    "resume_restart",
                    d.act.resume_restart,
                    "resuming and restarting without asking",
                )?,
                read_only_approvals: switch(
                    act,
                    "read_only_approvals",
                    d.act.read_only_approvals,
                    "allowing read-only requests without asking",
                )?,
                hand_out_work: switch(
                    act,
                    "hand_out_work",
                    d.act.hand_out_work,
                    "handing out work without asking",
                )?,
                interrupt: switch(
                    act,
                    "interrupt",
                    d.act.interrupt,
                    "interrupting a session without asking",
                )?,
                message_agents: switch(
                    act,
                    "message_agents",
                    d.act.message_agents,
                    "messaging agents without asking",
                )?,
                message_terminal_sessions: switch(
                    act,
                    "message_terminal_sessions",
                    d.act.message_terminal_sessions,
                    "messaging sessions started in another terminal without asking",
                )?,
                answer_sessions: switch(
                    act,
                    "answer_sessions",
                    d.act.answer_sessions,
                    "answering sessions' questions without asking",
                )?,
                hand_off: switch(
                    act,
                    "hand_off",
                    d.act.hand_off,
                    "suggesting a session continue in another engine",
                )?,
                set_mode: switch(
                    act,
                    "set_mode",
                    d.act.set_mode,
                    "changing a session's permission mode",
                )?,
            },
            work: Work {
                style,
                parallel: whole(
                    work,
                    "parallel",
                    d.work.parallel,
                    1..=MAX_PARALLEL,
                    &format!(
                        "How many sessions it may run at once must be a whole number from 1 to {MAX_PARALLEL}."
                    ),
                )?,
                take_on,
                engine,
                model,
                max_turns_per_hour: whole(
                    work,
                    "max_turns_per_hour",
                    d.work.max_turns_per_hour,
                    1..=MAX_WORK_TURNS_PER_HOUR,
                    &format!(
                        "The most turns an hour it may spend on its sessions must be a whole number from 1 to {MAX_WORK_TURNS_PER_HOUR}."
                    ),
                )?,
                close_finished: switch(
                    work,
                    "close_finished",
                    d.work.close_finished,
                    "closing the sessions it started once they are finished",
                )?,
                watch: switch(
                    work,
                    "watch",
                    d.work.watch,
                    "watching the plans it runs",
                )?,
                orphan_grace_minutes: whole(
                    work,
                    "orphan_grace_minutes",
                    d.work.orphan_grace_minutes,
                    1..=MAX_MINUTES,
                    &format!(
                        "How long a ticket in Doing may be without its session must be a whole number of minutes from 1 to {MAX_MINUTES} (a day)."
                    ),
                )?,
                stall_minutes: whole(
                    work,
                    "stall_minutes",
                    d.work.stall_minutes,
                    5..=MAX_MINUTES,
                    &format!(
                        "How long a plan or a session may go without moving before it is chased must be a whole number of minutes from 5 to {MAX_MINUTES} (a day)."
                    ),
                )?,
            },
            full,
            updates: Updates {
                cheap_calls_per_day: whole(
                    updates,
                    "cheap_calls_per_day",
                    d.updates.cheap_calls_per_day,
                    0..=MAX_CHEAP_CALLS,
                    &format!(
                        "The most calls a day its cheap model may make must be a whole number from 0 to {MAX_CHEAP_CALLS}."
                    ),
                )?,
                account_questions_per_day: whole(
                    updates,
                    "account_questions_per_day",
                    d.updates.account_questions_per_day,
                    0..=MAX_CHEAP_CALLS,
                    &format!(
                        "The most questions a day it may answer from a session's conversation must be a whole number from 0 to {MAX_CHEAP_CALLS}."
                    ),
                )?,
                close_from_accounts: switch(
                    updates,
                    "close_from_accounts",
                    d.updates.close_from_accounts,
                    "closing what it asked from sessions' accounts",
                )?,
                enabled: switch(
                    updates,
                    "enabled",
                    d.updates.enabled,
                    "writing its updates with the cheap model",
                )?,
                every_minutes,
                max_wait_minutes,
                away_after_minutes,
                cadence: cadence_of(updates)?,
            },
        })
    }

    /// Whether Act fully is in force by its settings, or why not: it is
    /// chosen. No list of repositories is needed: Act fully is unbound
    /// ([`Self::unbound`]), and the lists only say where it ships when it
    /// isn't. Its daily budget is
    /// optional: with none, only the check-in ceilings and Stop bound it,
    /// as on plans alone, where no real money is spent. (Whether today's
    /// spend is under a budget is the hub's to read; a boss served from a
    /// grant needs one, which the hub holds it to.) `Err(None)` when it
    /// isn't chosen at all.
    pub fn fully(&self) -> Result<&Full, Option<&'static str>> {
        if self.level != Level::Full {
            return Err(None);
        }
        Ok(&self.full)
    }

    /// Whether it is **unbound**: Act fully, nothing else. Unbound, no word,
    /// list or switch holds the overseer back: Desk allows every request
    /// its sessions ask at once, and it answers every question itself. Only
    /// the person's budget, their Stop and kill switches, and the activity
    /// log remain. The same for this hub's own boss and one served from a
    /// grant (whose level is its grant's).
    pub fn unbound(&self) -> bool {
        self.level == Level::Full
    }

    /// `[oversight]` as a config holds it: absent is the defaults (off).
    pub fn of(value: Option<&Value>) -> Result<Self, String> {
        value.map_or_else(|| Ok(Self::default()), Self::from_value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(source: &str) -> Result<Oversight, String> {
        let doc: Table = toml::from_str(source).unwrap();
        Oversight::of(doc.get("oversight"))
    }

    #[test]
    fn answering_sessions_is_on_unless_switched_off_and_said_plainly_when_wrong() {
        let o = parse("[oversight]\nenabled = true\n").unwrap();
        assert!(o.act.answer_sessions && o.wake.on_message);
        let off = parse(
            "[oversight]\nact = { answer_sessions = false }\nwake = { on_message = false }\n",
        )
        .unwrap();
        assert!(!off.act.answer_sessions && !off.wake.on_message);
        assert_eq!(
            parse("[oversight]\nact = { answer_sessions = \"yes\" }\n").unwrap_err(),
            "Whether answering sessions' questions without asking is on or off must be true or false."
        );
        assert_eq!(
            parse("[oversight]\nwake = { on_message = 1 }\n").unwrap_err(),
            "Whether answering when a session asks it something is on or off must be true or false."
        );
    }

    #[test]
    fn the_boss_runs_classic_unless_said_and_a_wrong_runtime_is_said_plainly() {
        assert_eq!(
            parse("[oversight]\nenabled = true\n").unwrap().runtime,
            Runtime::Classic
        );
        assert_eq!(
            parse("[oversight]\nruntime = \" conversation \"\n")
                .unwrap()
                .runtime,
            Runtime::Conversation
        );
        assert_eq!(
            parse("[oversight]\nruntime = \"pty\"\n").unwrap_err(),
            "How the overseer runs must be classic or conversation."
        );
    }

    #[test]
    fn the_persons_hold_is_two_minutes_unless_said_and_said_plainly_when_wrong() {
        assert_eq!(
            parse("[oversight]\nenabled = true\n")
                .unwrap()
                .wake
                .hold_minutes,
            2
        );
        assert_eq!(
            parse("[oversight.wake]\nhold_minutes = 5\n")
                .unwrap()
                .wake
                .hold_minutes,
            5
        );
        assert_eq!(
            parse("[oversight]\nenabled = true\n")
                .unwrap()
                .wake
                .answer_after_minutes,
            10,
            "a session's questions stay the person's ten minutes"
        );
        assert_eq!(
            parse("[oversight.wake]\nanswer_after_minutes = 3\n")
                .unwrap()
                .wake
                .answer_after_minutes,
            3
        );
        assert!(parse("[oversight.wake]\nanswer_after_minutes = 0\n").is_err());
        let wake = parse("[oversight]\nenabled = true\n").unwrap().wake;
        assert_eq!(
            (wake.settle_seconds, wake.compact_percent),
            (20, 60),
            "turn ends settle twenty seconds, and the context compacts past 60%"
        );
        let set = parse("[oversight.wake]\nsettle_seconds = 0\ncompact_percent = 75\n")
            .unwrap()
            .wake;
        assert_eq!((set.settle_seconds, set.compact_percent), (0, 75));
        for bad in [
            "settle_seconds = 301",
            "settle_seconds = -1",
            "compact_percent = 19",
            "compact_percent = 91",
            "compact_percent = \"60\"",
        ] {
            let e = parse(&format!("[oversight.wake]\n{bad}\n")).unwrap_err();
            assert!(
                !e.contains("settle_seconds") && !e.contains("compact_percent"),
                "{e}"
            );
        }
        let wrong = "How long your typing in a session keeps it yours must be a whole number of minutes from 1 to 60.";
        for bad in ["0", "61", "\"2\"", "1.5"] {
            assert_eq!(
                parse(&format!("[oversight]\nwake = {{ hold_minutes = {bad} }}\n")).unwrap_err(),
                wrong,
                "{bad}"
            );
        }
    }

    #[test]
    fn act_fully_needs_named_repositories_and_a_budget_else_it_acts_within_desk() {
        let full = parse(
            "[oversight]\nenabled = true\nlevel = \"full\"\n\
             [oversight.full]\nrepos = [\"acme/acme-web\", \" ~/dev/globex-api \", \"acme/acme-web\"]\nbudget_usd_per_day = 25\n",
        )
        .unwrap();
        assert_eq!(full.level, Level::Full);
        assert!(full.level.acts());
        let f = full.fully().unwrap();
        assert_eq!(f.repos, vec!["acme/acme-web", "~/dev/globex-api"]);
        assert_eq!(f.budget_cents_per_day, Some(2500));
        assert_eq!(f.budget_usd_per_day(), Some(25.0));
        let cents = parse("[oversight.full]\nbudget_usd_per_day = 7.5\n").unwrap();
        assert_eq!(cents.full.budget_cents_per_day, Some(750));
        assert_eq!(cents.full.budget_cleared_at, None);
        let cleared =
            parse("[oversight.full]\nbudget_cleared_at = \"2026-11-11T14:02:00Z\"\n").unwrap();
        assert_eq!(
            cleared.full.budget_cleared_at.map(|t| t.to_rfc3339()),
            Some("2026-11-11T14:02:00+00:00".into())
        );
        assert_eq!(
            parse("[oversight.full]\nbudget_cleared_at = \"today\"\n").unwrap_err(),
            "When its budget was last cleared must be a time."
        );

        // No list is needed: Act fully is unbound. Not chosen, it's
        // nothing to say.
        let no_repos =
            parse("[oversight]\nlevel = \"full\"\nfull = { budget_usd_per_day = 5 }\n").unwrap();
        assert!(no_repos.fully().is_ok());
        assert!(no_repos.unbound());
        let no_budget =
            parse("[oversight]\nlevel = \"full\"\nfull = { repos = [\"acme/acme-web\"] }\n")
                .unwrap();
        assert!(no_budget.fully().is_ok(), "a budget is optional");
        let act = parse("[oversight]\nlevel = \"act\"\nfull = { repos = [\"acme/acme-web\"], budget_usd_per_day = 5 }\n").unwrap();
        assert_eq!(act.fully(), Err(None));

        for bad in ["repos = \"acme/acme-web\"", "repos = [\"\"]", "repos = [3]"] {
            assert!(
                parse(&format!("[oversight.full]\n{bad}\n"))
                    .unwrap_err()
                    .starts_with("The repositories it may ship in"),
                "{bad}"
            );
        }
        for bad in ["0", "-5", "\"25\"", "10001"] {
            assert!(
                parse(&format!("[oversight.full]\nbudget_usd_per_day = {bad}\n"))
                    .unwrap_err()
                    .starts_with("Its daily budget"),
                "{bad}"
            );
        }
        assert_eq!(
            parse("[oversight]\nlevel = \"fully\"\n").unwrap_err(),
            "How much the overseer does on its own must be watch, suggest, act or full."
        );
        assert_eq!(serde_json::to_value(Level::Full).unwrap(), "full");
        let listed = parse(
            "[oversight.full]\nworkflows = [\"deploy.yml\", \"promote.yaml\", \"deploy.yml\"]\n",
        )
        .unwrap();
        assert_eq!(listed.full.workflows, vec!["deploy.yml", "promote.yaml"]);
        assert!(parse("").unwrap().full.workflows.is_empty());
        for bad in [
            "\"deploy\"",
            "\".github/workflows/deploy.yml\"",
            "3",
            "\"a b.yml\"",
            "\"123.yml\"",
            "\".yml\"",
            "\"..yml\"",
            "\"deploy.yml.txt\"",
        ] {
            assert!(
                parse(&format!("[oversight.full]\nworkflows = [{bad}]\n"))
                    .unwrap_err()
                    .starts_with("The workflows it may run"),
                "{bad}"
            );
        }
    }

    #[test]
    fn the_group_it_oversees_is_one_groups_id_or_everything_ungrouped() {
        assert_eq!(
            parse("[oversight]\nenabled = true\n").unwrap().scope,
            Scope::Ungrouped
        );
        assert_eq!(
            parse("[oversight]\ngroup = \" g-acme \"\n").unwrap().scope,
            Scope::Group("g-acme".into())
        );
        assert_eq!(
            parse("[oversight]\ngroup = \"ungrouped\"\n").unwrap().scope,
            Scope::Ungrouped
        );
        for bad in ["group = \"\"", "group = 3", "group = [\"g-acme\"]"] {
            assert_eq!(
                parse(&format!("[oversight]\n{bad}\n")).unwrap_err(),
                NOT_A_GROUP,
                "{bad}"
            );
        }
    }

    #[test]
    fn absent_is_off_and_the_defaults() {
        assert_eq!(parse("").unwrap(), Oversight::default());
        assert!(!parse("").unwrap().enabled);
    }

    #[test]
    fn inline_and_sub_tables_read_the_same() {
        let inline = parse(
            "[oversight]\nenabled = true\nlevel = \"act\"\n\
             wake = { waiting_minutes = 0, quiet_minutes = 12, remind_minutes = 0, on_finish = false }\n\
             max_checkins_per_hour = 3\n\
             summaries = { morning = \"\", evening = \"18:30\" }\n\
             act = { read_only_approvals = true }\n",
        )
        .unwrap();
        let tables = parse(
            "[oversight]\nenabled = true\nlevel = \"act\"\n\n\
             max_checkins_per_hour = 3\n\n\
             [oversight.wake]\nwaiting_minutes = 0\nquiet_minutes = 12\nremind_minutes = 0\non_finish = false\n\n\
             [oversight.summaries]\nmorning = \"\"\nevening = \"18:30\"\n\n\
             [oversight.act]\nread_only_approvals = true\n",
        )
        .unwrap();
        assert_eq!(inline, tables);
        assert_eq!(inline.level, Level::Act);
        assert_eq!(
            (
                inline.wake.waiting_minutes,
                inline.wake.quiet_minutes,
                inline.wake.remind_minutes
            ),
            (0, 12, 0)
        );
        assert_eq!(
            (inline.max_checkins_per_hour, inline.max_checkins_per_day),
            (3, 100)
        );
        assert!(!inline.wake.on_finish && inline.wake.on_failure);
        assert_eq!(inline.summaries.morning, None);
        assert_eq!(inline.summaries.evening, Some((18, 30)));
        assert!(inline.act.read_only_approvals && inline.act.nudge);
        assert!(
            !inline.act.interrupt,
            "interrupting is the person's until they say"
        );
        let interrupts =
            parse("[oversight]\nenabled = true\n[oversight.act]\ninterrupt = true\n").unwrap();
        assert!(interrupts.act.interrupt);
        assert!(parse("[oversight]\nact = { interrupt = \"yes\" }\n")
            .unwrap_err()
            .contains("interrupting a session without asking"));
    }

    #[test]
    fn the_cheap_models_day_is_read_with_its_defaults() {
        let d = parse("[oversight]\nenabled = true\n").unwrap();
        assert_eq!(
            (
                d.updates.cheap_calls_per_day,
                d.updates.account_questions_per_day
            ),
            (500, 60)
        );
        let set = parse(
            "[oversight]\nenabled = true\n[oversight.updates]\ncheap_calls_per_day = 50\n\
             account_questions_per_day = 5\nevery_minutes = 3\n",
        )
        .unwrap();
        assert_eq!(
            (
                set.updates.cheap_calls_per_day,
                set.updates.account_questions_per_day
            ),
            (50, 5),
            "and a key this hub doesn't know yet is passed over"
        );
        assert!(
            parse("[oversight]\nupdates = { cheap_calls_per_day = -1 }\n")
                .unwrap_err()
                .contains("cheap model")
        );
        // The composer: on, gathering 3 minutes, a small change by 10.
        assert!(d.updates.enabled);
        assert_eq!(
            (d.updates.every_minutes, d.updates.max_wait_minutes),
            (3, 10)
        );
        let set = parse(
            "[oversight]\nupdates = { enabled = false, every_minutes = 15, max_wait_minutes = 20 }\n",
        )
        .unwrap();
        assert!(!set.updates.enabled);
        assert_eq!(
            (set.updates.every_minutes, set.updates.max_wait_minutes),
            (15, 20)
        );
        // A wait shorter than the gathering is refused; a long gathering
        // with the wait unsaid waits as long.
        assert!(
            parse("[oversight]\nupdates = { every_minutes = 5, max_wait_minutes = 4 }\n")
                .unwrap_err()
                .contains("small change")
        );
        let long = parse("[oversight]\nupdates = { every_minutes = 30 }\n").unwrap();
        assert_eq!(long.updates.max_wait_minutes, 30);
        assert!(parse("[oversight]\nupdates = { every_minutes = 0 }\n")
            .unwrap_err()
            .contains("gathers"));
        // Away after 15 minutes unread, or as set.
        assert_eq!(d.updates.away_after_minutes, 15);
        let away = parse("[oversight]\nupdates = { away_after_minutes = 45 }\n").unwrap();
        assert_eq!(away.updates.away_after_minutes, 45);
        assert!(parse("[oversight]\nupdates = { away_after_minutes = 0 }\n")
            .unwrap_err()
            .contains("away"));
    }

    /// The cadence is Balanced unsaid; each key reads as written, and what
    /// is wrong is said in plain words.
    #[test]
    fn the_cadence_is_balanced_unless_said_and_reads_as_written() {
        let d = parse("[oversight]\nenabled = true\n")
            .unwrap()
            .updates
            .cadence;
        assert_eq!(d, Cadence::preset("balanced").unwrap());
        assert_eq!(d.preset_name(), Some("balanced"));
        assert_eq!(d.quiet_hours, Some(((22, 0), (7, 0))));
        assert!(d.quiet_needs_you && d.also_to.desk && !d.also_to.slack);
        let set = parse(
            "[oversight]\nupdates = { finished = \"right_away\", progress = \"right_away\", roundup = \"never\", quiet_hours = \"\", decisions = \"all\", also_to = [\"desk\", \"slack\"] }\n",
        )
        .unwrap()
        .updates
        .cadence;
        assert_eq!(set.preset_name(), Some("as_it_happens"));
        assert_eq!(set.roundup, RoundupEvery::Never);
        assert_eq!(set.quiet_hours, None);
        assert_eq!(set.decisions, Decided::All);
        assert!(set.also_to.slack && !set.also_to.iphone);
        let custom = parse("[oversight]\nupdates = { routine = \"roundup\" }\n")
            .unwrap()
            .updates
            .cadence;
        assert_eq!(custom.preset_name(), None, "Custom");
        for (toml, said) in [
            (
                "needs_you = \"never\"",
                "what needs you must be right away, in the roundup, or only if you ask",
            ),
            ("problems = \"later\"", "problems must be right away"),
            (
                "stopped = 1",
                "When you hear of the boss stopping must be right away",
            ),
            ("working_notes = \"some\"", "Which of its working notes"),
            ("working_notes = true", "Which of its working notes"),
            ("roundup = \"5m\"", "How often the roundup comes"),
            (
                "quiet_hours = \"22-7\"",
                "quiet hours must look like 22:00-07:00",
            ),
            ("quiet_hours = \"07:00-07:00\"", "quiet hours"),
            ("decisions = \"some\"", "Which of its decisions"),
            ("also_to = [\"email\"]", "desk, slack and iphone"),
            (
                "roundup = \"never\"",
                "With no roundups, finished work and progress would never be told",
            ),
            (
                "roundup = \"never\", finished = \"ask\", progress = \"ask\", stopped = \"roundup\"",
                "With no roundups, the boss stopping would never be told: send it",
            ),
        ] {
            let e = parse(&format!("[oversight]\nupdates = {{ {toml} }}\n")).unwrap_err();
            assert!(e.contains(said), "{toml}: {e}");
        }
    }

    /// Work channels are on, three at a time, unless said; no preset
    /// changes either, and what is wrong is said in plain words.
    #[test]
    fn work_channels_are_on_three_at_a_time_unless_said_and_no_preset_moves_them() {
        let d = Cadence::default();
        assert!(d.channels);
        assert_eq!(d.max_parallel, CHANNELS_PARALLEL);
        let read = |toml: &str| {
            parse(&format!("[oversight]\nupdates = {{ {toml} }}\n")).map(|o| o.updates.cadence)
        };
        let set = read("channels = \"off\", max_parallel = 8").unwrap();
        assert!(!set.channels);
        assert_eq!(set.max_parallel, 8);
        assert_eq!(set.max_helpers, HELPERS_PARALLEL);
        assert_eq!(set.preset_name(), Some("balanced"), "not a preset's");
        let quiet = set
            .laid(
                &Cadence::preset("very_quiet")
                    .unwrap()
                    .preset_keys()
                    .map(|(k, v)| (k.to_string(), toml::Value::from(v)))
                    .collect(),
            )
            .unwrap();
        assert_eq!((quiet.channels, quiet.max_parallel), (false, 8));
        assert_eq!(quiet.preset_name(), Some("very_quiet"));
        for (toml, said) in [
            ("channels = \"maybe\"", "Work channels must be on or off"),
            ("channels = true", "Work channels must be on or off"),
            ("max_parallel = 0", "from 1 to 8"),
            ("max_parallel = 9", "from 1 to 8"),
            ("max_parallel = \"3\"", "from 1 to 8"),
            ("max_helpers = 0", "How many helpers work at once"),
            ("max_helpers = 9", "How many helpers work at once"),
        ] {
            let e = read(toml).unwrap_err();
            assert!(e.contains(said), "{toml}: {e}");
        }
    }

    /// Needs-you may be Off, the boss stopping is a row of its own, and the
    /// working notes are said; unsaid, they are right away and the
    /// important ones, so a cadence written before them keeps its preset.
    #[test]
    fn needs_you_may_be_off_and_the_boss_stopping_and_its_notes_are_said() {
        let d = Cadence::default();
        assert_eq!(d.stopped, Route::RightAway);
        assert_eq!(d.working_notes, WorkingNotes::Important);
        let read = |toml: &str| {
            parse(&format!("[oversight]\nupdates = {{ {toml} }}\n"))
                .unwrap()
                .updates
                .cadence
        };
        let off = read("needs_you = \"ask\", stopped = \"roundup\", working_notes = \"off\"");
        assert_eq!(off.needs_you, Route::Ask);
        assert_eq!(off.stopped, Route::Roundup);
        assert_eq!(off.working_notes, WorkingNotes::Off);
        assert_eq!(
            read("working_notes = \" all \"").working_notes,
            WorkingNotes::All
        );
        assert_eq!(
            read(
                "needs_you = \"ask\", roundup = \"never\", finished = \"ask\", progress = \"ask\""
            )
            .needs_you,
            Route::Ask,
            "Off needs no roundup"
        );
        let before = read(
            "needs_you = \"right_away\", problems = \"roundup\", finished = \"roundup\", progress = \"roundup\", routine = \"ask\", roundup = \"1h\"",
        );
        assert_eq!(before.preset_name(), Some("roundups_only"));
        let at_once = read(
            "needs_you = \"right_away\", problems = \"right_away\", finished = \"right_away\", progress = \"right_away\", routine = \"ask\", roundup = \"never\"",
        );
        assert_eq!(at_once.preset_name(), Some("as_it_happens"));
    }

    #[test]
    fn the_morning_roundup_of_what_needs_you_is_a_time_or_off() {
        let keys = |t: &str| -> toml::Table { toml::from_str(t).unwrap() };
        let d = Cadence::default();
        assert_eq!(d.needs_you_roundup, Some((8, 30)));
        assert_eq!(d.written()["needs_you_roundup"].as_str(), Some("08:30"));
        assert_eq!(
            d.laid(&keys("needs_you_roundup = \"9:05\""))
                .unwrap()
                .needs_you_roundup,
            Some((9, 5))
        );
        assert_eq!(
            d.laid(&keys("needs_you_roundup = \"\""))
                .unwrap()
                .needs_you_roundup,
            None
        );
        for wrong in ["\"25:00\"", "\"9:5\"", "\"soon\"", "9"] {
            assert!(
                d.laid(&keys(&format!("needs_you_roundup = {wrong}")))
                    .unwrap_err()
                    .starts_with("The morning roundup of what needs you"),
                "{wrong}"
            );
        }
        assert!(Cadence::preset("very_quiet")
            .is_some_and(|c| c.needs_you_roundup == d.needs_you_roundup));
    }

    #[test]
    fn a_cadence_written_reads_back_as_itself_and_keys_laid_over_it_are_checked() {
        let custom = Cadence {
            quiet_hours: None,
            also_to: AlsoTo {
                desk: false,
                slack: true,
                iphone: true,
            },
            decisions: Decided::All,
            needs_you: Route::Ask,
            needs_you_roundup: None,
            ..Cadence::preset("very_quiet").unwrap()
        };
        for c in PRESETS
            .into_iter()
            .filter_map(Cadence::preset)
            .chain([custom])
        {
            assert_eq!(c.laid(&toml::Table::new()), Ok(c));
            assert_eq!(cadence_of(Some(&c.written())), Ok(c));
        }
        let keys = |t: &str| -> toml::Table { toml::from_str(t).unwrap() };
        let laid = Cadence::default()
            .laid(&keys("roundup = \"2h\"\nworking_notes = \"off\""))
            .unwrap();
        assert_eq!(laid.roundup, RoundupEvery::Minutes(120));
        assert_eq!(laid.working_notes, WorkingNotes::Off);
        assert_eq!(laid.quiet_hours, Cadence::default().quiet_hours);
        assert!(Cadence::default()
            .laid(&keys("roundup = \"weekly\""))
            .unwrap_err()
            .starts_with("How often the roundup comes"));
        assert!(Cadence::default()
            .laid(&keys("roundup = \"never\""))
            .unwrap_err()
            .starts_with("With no roundups, finished work and progress would never be told"));
    }

    /// Each preset reads back as itself, through the config as written;
    /// a changed row, roundup or working notes is Custom.
    #[test]
    fn each_preset_round_trips_and_any_change_is_custom() {
        for name in PRESETS {
            let c = Cadence::preset(name).unwrap();
            assert_eq!(c.preset_name(), Some(name));
            let written = c
                .preset_keys()
                .map(|(k, v)| format!("{k} = \"{v}\""))
                .collect::<Vec<_>>()
                .join(", ");
            let read = parse(&format!("[oversight]\nupdates = {{ {written} }}\n"))
                .unwrap()
                .updates
                .cadence;
            assert_eq!(read, c, "{name}");
            for custom in [
                Cadence {
                    stopped: match c.stopped {
                        Route::RightAway => Route::Ask,
                        _ => Route::RightAway,
                    },
                    ..c
                },
                Cadence {
                    roundup: RoundupEvery::Meals,
                    ..c
                },
                Cadence {
                    working_notes: WorkingNotes::All,
                    ..c
                },
            ] {
                assert_eq!(custom.preset_name(), None, "{name}: {custom:?}");
            }
        }
        let quiet = Cadence::preset("very_quiet").unwrap();
        assert_eq!(
            Cadence {
                pointers: Pointers::Line,
                ..quiet
            }
            .preset_name(),
            Some("very_quiet"),
            "chosen before channels, with no pointers kept, it is still Very quiet"
        );
        assert_eq!(
            quiet.rows(),
            [
                Route::Roundup,
                Route::Roundup,
                Route::Roundup,
                Route::Ask,
                Route::Ask,
                Route::Roundup
            ]
        );
        assert_eq!(quiet.roundup, RoundupEvery::Minutes(120));
        assert_eq!(quiet.working_notes, WorkingNotes::Off);
        assert_eq!(
            (
                quiet.quiet_hours,
                quiet.quiet_needs_you,
                quiet.decisions,
                quiet.also_to
            ),
            {
                let d = Cadence::default();
                (d.quiet_hours, d.quiet_needs_you, d.decisions, d.also_to)
            }
        );
        assert_eq!(Cadence::preset("loud"), None);
    }

    /// Messaging agents and sessions started in another terminal are each
    /// the person's to switch on, and off until they do.
    #[test]
    fn messaging_agents_and_terminal_sessions_are_off_until_switched_on() {
        let d = parse("[oversight]\nenabled = true\nlevel = \"act\"\n").unwrap();
        assert!(!d.act.message_agents && !d.act.message_terminal_sessions);
        let agents =
            parse("[oversight]\nlevel = \"act\"\nact = { message_agents = true }\n").unwrap();
        assert!(agents.act.message_agents && !agents.act.message_terminal_sessions);
        let terminals =
            parse("[oversight]\n[oversight.act]\nmessage_terminal_sessions = true\n").unwrap();
        assert!(!terminals.act.message_agents && terminals.act.message_terminal_sessions);
        for (source, says) in [
            (
                "[oversight]\nact = { message_agents = 1 }\n",
                "messaging agents without asking",
            ),
            (
                "[oversight]\nact = { message_terminal_sessions = \"on\" }\n",
                "messaging sessions started in another terminal without asking",
            ),
        ] {
            let e = parse(source).unwrap_err();
            assert!(
                e.contains(says) && e.contains("true or false"),
                "{source} → {e}"
            );
            assert!(!e.contains("message_"), "{source} → {e} names the key");
        }
    }

    /// Suggesting a session continue in another engine is off until the
    /// person switches it on.
    #[test]
    fn handing_off_is_off_until_switched_on() {
        let d = parse("[oversight]\nenabled = true\nlevel = \"act\"\n").unwrap();
        assert!(!d.act.hand_off);
        let on = parse("[oversight]\n[oversight.act]\nhand_off = true\n").unwrap();
        assert!(on.act.hand_off);
        let e = parse("[oversight]\nact = { hand_off = \"yes\" }\n").unwrap_err();
        assert!(
            e.contains("suggesting a session continue in another engine")
                && e.contains("true or false"),
            "{e}"
        );
    }

    #[test]
    fn how_it_runs_sessions_defaults_to_real_ones_four_at_a_time_only_those_handed_it() {
        let d = parse("[oversight]\nenabled = true\n").unwrap().work;
        assert_eq!(d.style, WorkStyle::SessionsOnly);
        assert_eq!((d.parallel, d.take_on), (4, TakeOn::Handed));
        assert_eq!((d.engine.as_str(), d.max_turns_per_hour), ("claude", 60));
        assert_eq!(d.model, None, "the engine's own default model");
        assert_eq!(
            parse("[oversight]\nwork = { model = \"\" }\n")
                .unwrap()
                .work
                .model,
            None,
            "an empty model is the engine's default"
        );
        assert!(
            d.close_finished,
            "it closes its finished sessions unless told not to"
        );
        assert!(d.watch, "it watches its plans unless told not to");
        assert_eq!((d.orphan_grace_minutes, d.stall_minutes), (5, 30));
        let inline = parse(
            "[oversight]\nwork = { prefer_sessions = false, parallel = 12, take_on = \"all\", engine = \"codex\", model = \"gpt-6.1-sol\", max_turns_per_hour = 1, close_finished = false, watch = false, orphan_grace_minutes = 2, stall_minutes = 60 }\n",
        )
        .unwrap();
        let table = parse(
            "[oversight]\n[oversight.work]\nprefer_sessions = false\nparallel = 12\ntake_on = \"all\"\nengine = \"codex\"\nmodel = \"gpt-6.1-sol\"\nmax_turns_per_hour = 1\nclose_finished = false\nwatch = false\norphan_grace_minutes = 2\nstall_minutes = 60\n",
        )
        .unwrap();
        assert_eq!(inline, table);
        assert_eq!(
            inline.work,
            Work {
                style: WorkStyle::Direct,
                parallel: 12,
                take_on: TakeOn::All,
                engine: "codex".into(),
                model: Some("gpt-6.1-sol".into()),
                max_turns_per_hour: 1,
                close_finished: false,
                watch: false,
                orphan_grace_minutes: 2,
                stall_minutes: 60,
            }
        );
    }

    /// The three ways of working, and the switch they replaced read as
    /// the two it was: an old config works as it did.
    #[test]
    fn how_it_works_is_its_style_or_the_switch_it_replaced() {
        let style = |src: &str| parse(src).map(|o| o.work.style);
        for (src, want) in [
            ("[oversight]\nenabled = true\n", WorkStyle::SessionsOnly),
            // The switch, as configs before `style` say it.
            (
                "[oversight]\nwork = { prefer_sessions = true }\n",
                WorkStyle::SessionsOnly,
            ),
            (
                "[oversight]\nwork = { prefer_sessions = false }\n",
                WorkStyle::Direct,
            ),
            (
                "[oversight]\n[oversight.work]\nstyle = \"sessions_only\"\n",
                WorkStyle::SessionsOnly,
            ),
            (
                "[oversight]\nwork = { style = \"prefer_sessions\" }\n",
                WorkStyle::PreferSessions,
            ),
            (
                "[oversight]\nwork = { style = \" direct \" }\n",
                WorkStyle::Direct,
            ),
            // `style` wins: Desk writes both, the switch for older hubs.
            (
                "[oversight]\nwork = { style = \"prefer_sessions\", prefer_sessions = true }\n",
                WorkStyle::PreferSessions,
            ),
            (
                "[oversight]\nwork = { style = \"direct\", prefer_sessions = true }\n",
                WorkStyle::Direct,
            ),
        ] {
            assert_eq!(style(src), Ok(want), "{src}");
        }
        for wrong in [
            "[oversight]\nwork = { style = \"sometimes\" }\n",
            "[oversight]\nwork = { style = true }\n",
        ] {
            let e = style(wrong).unwrap_err();
            assert!(
                e.starts_with("How it works must be") && e.contains("Do it myself"),
                "{wrong} → {e}"
            );
        }
        for w in WorkStyle::ALL {
            assert_eq!(WorkStyle::parse(w.as_str()), Some(w));
        }
        assert!(WorkStyle::PreferSessions.sessions_for_code());
        assert!(!WorkStyle::PreferSessions.sessions_only());
        assert!(!WorkStyle::Direct.sessions_for_code());
    }

    #[test]
    fn each_wrong_way_of_running_sessions_is_said_in_its_own_plain_words() {
        for (source, says) in [
            (
                "[oversight]\nwork = { parallel = 0 }\n",
                "How many sessions it may run at once must be a whole number from 1 to 12.",
            ),
            (
                "[oversight]\nwork = { parallel = 13 }\n",
                "How many sessions it may run at once must be a whole number from 1 to 12.",
            ),
            (
                "[oversight]\nwork = { parallel = \"4\" }\n",
                "How many sessions it may run at once must be a whole number from 1 to 12.",
            ),
            (
                "[oversight]\nwork = { take_on = \"some\" }\n",
                "Whether it takes on sessions must be \"handed\" or \"all\".",
            ),
            (
                "[oversight]\nwork = { take_on = true }\n",
                "Whether it takes on sessions must be \"handed\" or \"all\".",
            ),
            (
                "[oversight]\nwork = { prefer_sessions = \"yes\" }\n",
                "Whether always using real sessions is on or off must be true or false.",
            ),
            (
                "[oversight]\nwork = { engine = \"Claude Code\" }\n",
                "Its default engine must be named in one word, such as claude or codex.",
            ),
            (
                "[oversight]\nwork = { engine = 3 }\n",
                "Its default engine must be named in one word, such as claude or codex.",
            ),
            (
                "[oversight]\nwork = { model = \"-rf\" }\n",
                "Its default model must be a model's name: letters, digits and - _ . : / [ ] @, starting with a letter or digit.",
            ),
            (
                "[oversight]\nwork = { model = 5 }\n",
                "Its default model must be a model's name: letters, digits and - _ . : / [ ] @, starting with a letter or digit.",
            ),
            (
                "[oversight]\nwork = { max_turns_per_hour = 0 }\n",
                "The most turns an hour it may spend on its sessions must be a whole number from 1 to 600.",
            ),
            (
                "[oversight]\nwork = 4\n",
                "The settings for how it runs sessions for you need to be a group of settings.",
            ),
            (
                "[oversight]\nwork = { close_finished = \"yes\" }\n",
                "Whether closing the sessions it started once they are finished is on or off must be true or false.",
            ),
            (
                "[oversight]\nwork = { watch = 1 }\n",
                "Whether watching the plans it runs is on or off must be true or false.",
            ),
            (
                "[oversight]\nwork = { orphan_grace_minutes = 0 }\n",
                "How long a ticket in Doing may be without its session must be a whole number of minutes from 1 to 1440 (a day).",
            ),
            (
                "[oversight]\nwork = { stall_minutes = 2 }\n",
                "How long a plan or a session may go without moving before it is chased must be a whole number of minutes from 5 to 1440 (a day).",
            ),
        ] {
            let e = parse(source).unwrap_err();
            assert_eq!(e, says, "{source}");
            for key in [
                "parallel",
                "take_on",
                "prefer_sessions",
                "max_turns",
                "close_finished",
                "work",
            ] {
                assert!(!e.contains(key), "{source} → {e} names {key}");
            }
        }
    }

    #[test]
    fn a_wrong_way_of_working_names_the_three_it_may_be() {
        for source in [
            "[oversight]\nwork = { style = \"sometimes\" }\n",
            "[oversight]\nwork = { style = true }\n",
        ] {
            assert_eq!(parse(source).unwrap_err(), WRONG_STYLE, "{source}");
        }
        // Each is named as Desk shows it.
        for style in WorkStyle::ALL {
            assert!(WRONG_STYLE.contains(style.title()), "{style:?}");
            assert!(WRONG_STYLE.contains(style.as_str()), "{style:?}");
        }
        assert_eq!(
            parse("[oversight]\nwork = { style = \"direct\", prefer_sessions = \"yes\" }\n")
                .unwrap_err(),
            "Whether always using real sessions is on or off must be true or false."
        );
    }

    #[test]
    fn unknown_keys_are_kept_out_of_the_way() {
        let o =
            parse("[oversight]\nenabled = true\nmood = \"cheerful\"\n[oversight.wake]\nsoon = 1\n")
                .unwrap();
        assert!(o.enabled);
    }

    #[test]
    fn mistakes_are_said_in_plain_words_without_key_names() {
        for (source, says) in [
            (
                "[oversight]\nlevel = \"boss\"\n",
                "watch, suggest, act or full",
            ),
            ("[oversight]\nenabled = \"yes\"\n", "true or false"),
            (
                "[oversight]\nwake = { quiet_minutes = -1 }\n",
                "from 0 (never)",
            ),
            ("[oversight]\nwake = { waiting_minutes = 2000 }\n", "a day"),
            ("[oversight]\nsummaries = { morning = \"9am\" }\n", "09:00"),
            (
                "[oversight]\nsummaries = { evening = \"25:00\" }\n",
                "09:00",
            ),
            ("[oversight]\nmax_checkins_per_day = 0\n", "from 1 to 500"),
            ("[oversight]\nmax_checkins_per_hour = 61\n", "from 1 to 60"),
            (
                "[oversight]\nwake = { remind_minutes = 1441 }\n",
                "a question it already raised",
            ),
            (
                "[oversight]\nwake = { waiting_remind_minutes = [10, 30, 60, 90] }\n",
                "one to three whole numbers",
            ),
            (
                "[oversight]\nwake = { waiting_after_minutes = 61 }\n",
                "waits on its boss",
            ),
            ("[oversight]\ntrack = true\n", "group of settings"),
            ("oversight = 3\n", "group of settings"),
        ] {
            let e = parse(source).unwrap_err();
            assert!(e.contains(says), "{source} → {e}");
            for key in [
                "level",
                "enabled",
                "quiet_minutes",
                "waiting_minutes",
                "remind_minutes",
                "max_checkins",
                "track",
                "oversight",
                "[",
            ] {
                assert!(!e.contains(key), "{source} → {e} names {key}");
            }
        }
    }

    /// What a session waits on its boss for is the person's after two
    /// minutes, reminded at 10, 30, then hourly; both are the person's to
    /// set, and a shorter list repeats its last.
    #[test]
    fn a_wait_on_the_boss_is_the_persons_soon_and_reminded_as_set() {
        let d = Oversight::default();
        assert_eq!(d.wake.waiting_after_minutes, 2);
        assert_eq!(d.wake.waiting_remind_minutes, [10, 30, 60]);
        let o = parse(
            "[oversight]\nwake = { waiting_after_minutes = 5, waiting_remind_minutes = [15, 120] }\n",
        )
        .unwrap();
        assert_eq!(o.wake.waiting_after_minutes, 5);
        assert_eq!(o.wake.waiting_remind_minutes, [15, 120, 120]);
        let hourly = parse("[oversight]\nwake = { waiting_remind_minutes = [60] }\n").unwrap();
        assert_eq!(hourly.wake.waiting_remind_minutes, [60, 60, 60]);
    }

    /// At Act it starts the sessions its work needs unless the person
    /// turns that off, and each switch that is off is named as Desk shows it.
    #[test]
    fn act_hands_out_work_by_default_and_names_what_is_off() {
        let o = Oversight::default();
        assert!(o.act.hand_out_work);
        assert!(!o.act.off().contains(&switch::HAND_OUT_WORK));
        let off = Oversight {
            act: Act {
                hand_out_work: false,
                ..o.act
            },
            ..o
        };
        assert!(off.act.off().contains(&switch::HAND_OUT_WORK));
        assert!(switch::off(switch::HAND_OUT_WORK).contains("turning “Hand out work” on"));
    }

    /// Every `[oversight.act]` switch on, Act fully anywhere.
    pub(crate) const UNBOUND: &str = "[oversight]\nlevel = \"full\"\n\
        act = { nudge = true, resume_restart = true, read_only_approvals = true, hand_out_work = true, \
        interrupt = true, message_agents = true, message_terminal_sessions = true, answer_sessions = true, \
        hand_off = true, set_mode = true }\nfull = { anywhere = true }\n";

    #[test]
    fn unbound_is_act_fully_whatever_its_lists_and_switches_say() {
        let o = parse(UNBOUND).unwrap();
        assert!(o.full.anywhere);
        assert!(o.unbound());
        // Anywhere needs no repositories, and no budget.
        assert!(o.fully().is_ok());
        for off in [
            "nudge",
            "resume_restart",
            "read_only_approvals",
            "hand_out_work",
            "interrupt",
            "message_agents",
            "message_terminal_sessions",
            "answer_sessions",
            "hand_off",
            "set_mode",
        ] {
            let one = UNBOUND.replace(&format!("{off} = true"), &format!("{off} = false"));
            assert!(parse(&one).unwrap().unbound(), "{off} off");
        }
        let listed = UNBOUND.replace("anywhere = true", "anywhere = false");
        assert!(parse(&listed).unwrap().unbound(), "not anywhere");
        assert!(parse(&listed).unwrap().fully().is_ok());
        // The person's own Act fully: a list of repositories, switches
        // short of every one, a few check-ins an hour.
        let theirs = parse(
            "[oversight]\nenabled = true\nlevel = \"full\"\nmax_checkins_per_hour = 6\n\
             [oversight.act]\nnudge = true\nanswer_sessions = true\n\
             [oversight.full]\nrepos = [\"acme/acme-web\"]\nbudget_usd_per_day = 200\n",
        )
        .unwrap();
        assert!(theirs.unbound());
        let act = UNBOUND.replace("level = \"full\"", "level = \"act\"");
        assert!(!parse(&act).unwrap().unbound(), "at act");
        assert_eq!(
            parse("[oversight.full]\nanywhere = 1\n").unwrap_err(),
            "Whether Act fully anywhere is on or off must be true or false."
        );
    }
}
