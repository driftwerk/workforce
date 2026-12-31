//! The crew at a glance: what happened (the activity log, always recorded),
//! where everyone is (the overview), and what the overseeing agent proposed
//! (suggestions). Sessions are recorded by the desk itself; agents' turns,
//! the overseer and its actions by the hub through [`Crew`].

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::floor::{Need, Outcome};
use crate::model::{Engine, Origin, SessionState, SessionView};

/// Who or what an event is by or about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PartyKind {
    Agent,
    Session,
    Manager,
    You,
    /// Desk itself: its breaker.
    Desk,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Party {
    pub kind: PartyKind,
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub engine: Option<Engine>,
    #[serde(default)]
    pub origin: Option<Origin>,
    /// Which of a boss's turns acted, when one of its model's did: none
    /// for Desk's own rules acting in its name, and for anyone else.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn: Option<Turn>,
}

/// Which of a boss's turns said or did something: so whoever reads it can
/// tell the person's own conversation with it from a turn they never see.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Turn {
    /// Its main conversation with the person: the DM they read.
    Main,
    /// A work channel beside main, by its work's title.
    Channel { title: String },
    /// A thread of the person's DM with it.
    Thread,
    /// One of its classic turns: a check-in, or the person's chat with it.
    Classic,
    /// A call to its model of its own, outside any conversation: its answer
    /// to a session's question, dialog or plan, or its judgment of a turn
    /// or a request; with what it spent, when it ran here.
    Call {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        spent: Option<Spend>,
    },
    /// A turn of it on another hub, or at the person's home, that serves
    /// this Desk's sessions from a grant.
    Elsewhere,
    /// One a newer Desk or hub named, that this one doesn't know.
    #[serde(other)]
    Unknown,
}

impl Turn {
    /// Where it was said, as a sender's label goes on after its name.
    pub fn said(&self) -> String {
        match self {
            Self::Main => "in its conversation with the person".into(),
            Self::Channel { title } => format!(
                "in its work channel “{}”, beside its conversation with the person",
                one_line(title, 80)
            ),
            Self::Thread => "in a thread of its conversation with the person".into(),
            Self::Classic => "in one of its own turns".into(),
            Self::Call { .. } => {
                "in a call of its own outside its conversation with the person, which they see afterwards"
                    .into()
            }
            Self::Elsewhere => "in its own turn on the hub it runs on".into(),
            Self::Unknown => "in a turn of its model this Desk can't name".into(),
        }
    }

    /// What it spent, when it was a call of the boss's own here.
    pub fn spent(&self) -> Option<&Spend> {
        match self {
            Self::Call { spent } => spent.as_ref(),
            _ => None,
        }
    }
}

/// What one call to a boss's model spent: the model, and its tokens.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Spend {
    pub model: String,
    pub tokens_in: u64,
    pub tokens_out: u64,
}

impl Spend {
    /// In the person's words.
    pub fn said(&self) -> String {
        format!(
            "a call of its own on {}: {} tokens in, {} out",
            self.model, self.tokens_in, self.tokens_out
        )
    }
}

impl Party {
    pub fn you() -> Self {
        Self {
            kind: PartyKind::You,
            id: "you".into(),
            name: "You".into(),
            engine: None,
            origin: None,
            turn: None,
        }
    }

    pub fn agent(id: &str, name: &str) -> Self {
        Self {
            kind: PartyKind::Agent,
            id: id.into(),
            name: name.into(),
            engine: None,
            origin: None,
            turn: None,
        }
    }

    pub fn manager(id: &str, name: &str) -> Self {
        Self {
            kind: PartyKind::Manager,
            ..Self::agent(id, name)
        }
    }

    /// Desk's breaker, which steers and pauses what has gone too far.
    pub fn breaker() -> Self {
        Self {
            kind: PartyKind::Desk,
            id: "breaker".into(),
            name: "Desk's breaker".into(),
            engine: None,
            origin: None,
            turn: None,
        }
    }

    /// Desk itself, where it moves what follows from something it saw
    /// (a ticket following its pull request).
    pub fn desk() -> Self {
        Self {
            kind: PartyKind::Desk,
            id: "desk".into(),
            name: "Desk".into(),
            engine: None,
            origin: None,
            turn: None,
        }
    }

    pub fn session(v: &SessionView) -> Self {
        Self {
            kind: PartyKind::Session,
            id: v.id.to_string(),
            name: v.label().to_string(),
            engine: Some(v.engine),
            origin: Some(v.origin),
            turn: None,
        }
    }
}

macro_rules! kinds {
    ($($variant:ident => $text:literal),+ $(,)?) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
        #[serde(rename_all = "snake_case")]
        pub enum Kind { $($variant),+ }

        impl Kind {
            pub fn as_str(self) -> &'static str {
                match self { $(Self::$variant => $text),+ }
            }

            pub fn parse(s: &str) -> Option<Self> {
                match s { $($text => Some(Self::$variant),)+ _ => None }
            }
        }
    };
}

kinds! {
    Started => "started",
    Working => "working",
    NeedsYou => "needs_you",
    Question => "question",
    Answered => "answered",
    Finished => "finished",
    Failed => "failed",
    Limit => "limit",
    Quiet => "quiet",
    Stopped => "stopped",
    Interrupted => "interrupted",
    Resumed => "resumed",
    Restarted => "restarted",
    Nudged => "nudged",
    Approved => "approved",
    Denied => "denied",
    Suggested => "suggested",
    Dismissed => "dismissed",
    Summary => "summary",
    Assigned => "assigned",
    Replied => "replied",
    Delivered => "delivered",
    Steered => "steered",
    Paused => "paused",
    Continued => "continued",
    Budgeted => "budgeted",
    Asked => "asked",
    Told => "told",
    TakenOn => "taken_on",
    Released => "released",
    Driving => "driving",
    HandedBack => "handed_back",
    TicketCreated => "ticket_created",
    TicketMoved => "ticket_moved",
    TicketAssigned => "ticket_assigned",
    TicketEdited => "ticket_edited",
    TicketCommented => "ticket_commented",
    TicketDeleted => "ticket_deleted",
    Planned => "planned",
    PlanApproved => "plan_approved",
    PlanChanged => "plan_changed",
    PlanPaused => "plan_paused",
    PlanDropped => "plan_dropped",
    PlanDone => "plan_done",
    PlanRemoved => "plan_removed",
    Moved => "moved",
    // Desk moved sessions off a login that can't serve (at its limit, or
    // turned away) to another of the same provider's (`detail`: from, to,
    // sessions, why); or one it was to move wasn't ([`NOT_MOVED`]).
    LoginMoved => "login_moved",
    // No login of a provider has room for the sessions on one that can't
    // serve: said once until that changes.
    LoginsFull => "logins_full",
    HandedOver => "handed_over",
    HandedOff => "handed_off",
    // A boss's ask the person settled in its session themselves: Desk
    // folds what still lists it (`detail`: itemId, by).
    Settled => "settled",
    // A boss's assignment to a session (designs/boss-orders-and-serial-turns.md
    // §3) closed, refused, or held until its old holder stands down. Its
    // sending is `Assigned`.
    AssignmentClosed => "assignment_closed",
    AssignmentRefused => "assignment_refused",
    AssignmentHeld => "assignment_held",
    // A boss's work on one of the person's machines, itself: a folder made
    // there, a check run there (designs/plans-across-machines.md).
    OnMachine => "on_machine",
}

/// One thing that happened on the crew.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Event {
    pub id: String,
    pub at: DateTime<Utc>,
    pub kind: Kind,
    pub actor: Party,
    #[serde(default)]
    pub subject: Option<Party>,
    pub text: String,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub suggestion_id: Option<String>,
    #[serde(default)]
    pub approval_id: Option<String>,
    /// Agent-to-agent hand-offs behind this event (the loop guard's count);
    /// the hub's own business, not on the wire.
    #[serde(skip)]
    pub hop: i16,
    /// What the overview reads back about the event: the task, the answer,
    /// the question and its choices. Not on the wire.
    #[serde(skip)]
    pub detail: Option<Value>,
    /// Where in Desk it happened, when in a room.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub place: Option<crate::floor::Place>,
    /// The room message it is about.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<uuid::Uuid>,
    /// The board's ticket it is about: the ticket's history.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ticket: Option<uuid::Uuid>,
    /// The sidebar group it was about when it was recorded (none:
    /// ungrouped): what an overseer's scope sees it by. Stamped as it is
    /// noted, so moving the item later never moves it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
}

/// Now, to the microsecond Postgres keeps.
pub fn now() -> DateTime<Utc> {
    let now = Utc::now();
    DateTime::from_timestamp_micros(now.timestamp_micros()).unwrap_or(now)
}

impl Event {
    /// A new event, now. `text` reads as what the actor did; for the
    /// overseer and you it names the subject.
    pub fn new(kind: Kind, actor: Party, subject: Option<Party>, text: impl Into<String>) -> Self {
        Self {
            id: new_id(),
            at: now(),
            kind,
            actor,
            subject,
            text: text.into(),
            reason: None,
            suggestion_id: None,
            approval_id: None,
            hop: 0,
            detail: None,
            place: None,
            message: None,
            ticket: None,
            group: None,
        }
    }

    /// The event, about the board's ticket `id` on a board of `group`: a
    /// ticket's events are its board's group's, whoever they name.
    pub fn about_ticket(mut self, id: uuid::Uuid, group: Option<&str>) -> Self {
        self.ticket = Some(id);
        self.group = group.map(str::to_string);
        self
    }

    /// The event, where in Desk it happened and the message it is about.
    pub fn at_place(
        mut self,
        place: Option<crate::floor::Place>,
        message: Option<uuid::Uuid>,
    ) -> Self {
        self.place = place;
        self.message = message;
        self
    }

    pub fn detail(mut self, detail: Value) -> Self {
        self.detail = Some(detail);
        self
    }

    pub fn reason(mut self, reason: impl Into<String>) -> Self {
        let reason = reason.into();
        self.reason = (!reason.trim().is_empty()).then_some(reason);
        self
    }

    pub fn approval(mut self, id: impl ToString) -> Self {
        self.approval_id = Some(id.to_string());
        self
    }

    pub fn suggestion(mut self, id: Option<String>) -> Self {
        self.suggestion_id = id;
        self
    }

    pub fn hop(mut self, hop: i16) -> Self {
        self.hop = hop;
        self
    }

    /// Whether the "Needs you" filter shows it.
    pub fn needs_you(&self) -> bool {
        matches!(self.kind, Kind::NeedsYou | Kind::Question)
    }
}

/// Who is acting through the desk, and why: you through Desk's routes, the
/// overseer through its tools.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct By {
    pub party: Party,
    pub reason: Option<String>,
    pub suggestion_id: Option<String>,
    pub hop: i16,
    /// The person's preference a boss applied in doing it (H9), checked
    /// to be there and active: its decision cites it.
    pub preference: Option<uuid::Uuid>,
    /// The outside content the boss's turn that did it had read, if any:
    /// what it says to a session carries that in.
    pub outside: Option<String>,
    /// What it tells a session is in Desk's own words, a board's or a plan's
    /// ticket or a handoff, whoever acts.
    pub desks_words: bool,
    /// Its yes to what this may cost, once warned ([`By::agrees`]).
    pub may_cost: bool,
}

/// The `why` of a [`Kind::LoginMoved`] that says a session's move wasn't
/// made: it waits for the person's roundup.
pub const NOT_MOVED: &str = "not_moved";

impl By {
    /// Desk letting a served boss's session go, its grant no longer live
    /// for it: whichever side sees it first, the same release.
    pub fn grant_not_live() -> Self {
        Self::desk("Its boss's grant is no longer live.")
    }

    /// Desk itself, for `reason`: no boss or person did it.
    pub fn desk(reason: &str) -> Self {
        Self {
            party: Party::desk(),
            reason: Some(reason.to_string()).filter(|r| !r.trim().is_empty()),
            suggestion_id: None,
            hop: 0,
            preference: None,
            outside: None,
            desks_words: false,
            may_cost: false,
        }
    }

    pub fn you() -> Self {
        Self {
            party: Party::you(),
            reason: None,
            suggestion_id: None,
            hop: 0,
            preference: None,
            outside: None,
            desks_words: false,
            may_cost: false,
        }
    }

    pub fn manager(id: &str, name: &str, reason: &str) -> Self {
        Self {
            party: Party::manager(id, name),
            reason: Some(reason.to_string()).filter(|r| !r.trim().is_empty()),
            suggestion_id: None,
            hop: 0,
            preference: None,
            outside: None,
            desks_words: false,
            may_cost: false,
        }
    }

    /// The same, telling a session what Desk wrote.
    pub fn in_desks_words(self) -> Self {
        Self {
            desks_words: true,
            ..self
        }
    }

    /// The same, with whether the person said yes to what it may cost.
    pub fn agreeing(self, may_cost: bool) -> Self {
        Self { may_cost, ..self }
    }

    /// Whether the person said yes to what it may cost: nobody else's yes is
    /// one. A route takes it from the hub's holder alone.
    pub fn agrees(&self) -> bool {
        self.may_cost && self.party.kind == PartyKind::You
    }

    /// The same, said or done in the boss's turn `turn`.
    pub fn in_turn(mut self, turn: Turn) -> Self {
        self.party.turn = Some(turn);
        self
    }

    /// The event this actor's `kind` of action on `subject` makes.
    pub fn event(&self, kind: Kind, subject: Option<Party>, text: impl Into<String>) -> Event {
        let mut e = Event::new(kind, self.party.clone(), subject, text).hop(self.hop);
        e.reason = self.reason.clone();
        e.suggestion_id = self.suggestion_id.clone();
        e
    }
}

/// Which events a page of Activity holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Filter {
    #[default]
    All,
    NeedsYou,
    Manager,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ActivityPage {
    pub events: Vec<Event>,
    pub more: bool,
}

const CROCKFORD: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/// A ULID: 26 characters that sort as the time they were made.
pub fn new_id() -> String {
    let ms = Utc::now().timestamp_millis().max(0) as u128;
    let random = u128::from_be_bytes(*uuid::Uuid::new_v4().as_bytes()) & ((1u128 << 80) - 1);
    let mut n = (ms << 80) | random;
    let mut out = [0u8; 26];
    for slot in out.iter_mut().rev() {
        *slot = CROCKFORD[(n & 31) as usize];
        n >>= 5;
    }
    String::from_utf8(out.to_vec()).expect("ascii")
}

// ── The overview ─────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemState {
    NeedsYou,
    Working,
    Quiet,
    Idle,
    Done,
    Failed,
    Stopped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ItemKind {
    Session,
    Agent,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemApproval {
    pub id: String,
    pub summary: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemQuestion {
    pub text: String,
    pub options: Option<Vec<String>>,
}

impl ItemQuestion {
    /// The question with its bank and financial identifiers masked.
    pub fn masked(self) -> Self {
        Self {
            text: workforce_common::financial::masked_text(&self.text),
            ..self
        }
    }
}

/// An agent or a session as the overview shows it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Item {
    pub kind: ItemKind,
    pub id: String,
    /// What the person calls it: a session's own name when they gave it
    /// one, else the hub's.
    pub name: String,
    /// The hub's name for a session the person renamed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hub_name: Option<String>,
    /// A session's folder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// The sidebar group it is in, by name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    /// The sidebar group it is in, by id: what a scope sees it by.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_id: Option<String>,
    pub engine: Option<Engine>,
    pub origin: Option<Origin>,
    /// The person's login a session runs on, by its name (none: the CLI's
    /// own sign-in, or an agent), and the one it moves to once its turn
    /// ends.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub login: Option<String>,
    pub state: ItemState,
    pub task: Option<String>,
    pub detail: Option<String>,
    pub since: Option<DateTime<Utc>>,
    pub last_activity: Option<DateTime<Utc>>,
    pub approval: Option<ItemApproval>,
    pub question: Option<ItemQuestion>,
    /// Work it started that still runs after its turn: it is working.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background: Option<crate::floor::Background>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Who {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Brief {
    pub text: String,
    pub at: DateTime<Utc>,
    pub by: Who,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Counts {
    pub working: usize,
    pub needs_you: usize,
    pub done_today: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Overview {
    pub brief: Option<Brief>,
    pub counts: Counts,
    pub items: Vec<Item>,
    /// The sidebar's group names, in order.
    #[serde(default)]
    pub groups: Vec<String>,
}

/// The overseer, as `GET /api/desk/manager` says, and each sidebar group's
/// boss.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ManagerView {
    pub agent_id: Option<String>,
    pub level: Option<String>,
    /// Each sidebar group's boss, one per group; the main overseer is
    /// `agent_id` and never among them.
    pub bosses: Vec<GroupBoss>,
    /// Groups closed to everyone but the person: named for a boss that
    /// oversees nothing now, so neither it nor the main overseer sees them.
    pub sealed: Vec<String>,
    /// What the main overseer handled today: the Floor's "handled N of M".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub handled: Option<crate::decision::Handled>,
}

/// A sidebar group's boss, as Desk shows it on the group and its row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GroupBoss {
    pub agent_id: String,
    pub name: String,
    pub group: String,
    /// `watch`, `suggest` or `act`.
    pub level: String,
    /// What it handled today.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub handled: Option<crate::decision::Handled>,
}

/// The overseer as the desk needs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Overseer {
    pub id: String,
    pub name: String,
    /// `watch`, `suggest` or `act`.
    pub level: String,
    /// Working longer than this without a sign of life is quiet; 0 never.
    pub quiet_minutes: u32,
}

/// An agent's turn running now, as the hub sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveTurn {
    pub task: Option<String>,
    pub detail: Option<String>,
    pub since: DateTime<Utc>,
    pub last_activity: DateTime<Utc>,
}

/// One of the hub's agents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CrewAgent {
    pub id: String,
    pub name: String,
    pub live: Option<LiveTurn>,
}

// ── Suggestions ──────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SuggestionState {
    Open,
    Done,
    Dismissed,
}

impl SuggestionState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Done => "done",
            Self::Dismissed => "dismissed",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "done" => Self::Done,
            "dismissed" => Self::Dismissed,
            _ => Self::Open,
        }
    }
}

/// The crew tool whose suggestion changes an overseer's own oversight
/// settings: only the person who holds the hub may accept it.
pub const OWN_OVERSIGHT_TOOL: &str = "crew.ask_oversight_change";

/// The crew tools whose suggestions change an overseer's own limits, or
/// the person's preferences, directives, updates and where their agents'
/// asks open.
pub const HOLDERS_TOOLS: [&str; 6] = [
    OWN_OVERSIGHT_TOOL,
    "crew.prefer",
    "crew.preferences",
    "crew.directives",
    "crew.updates_cadence",
    "crew.agent_asks_in",
];

/// Whether accepting `suggestion` is for the hub's holder alone: one that
/// changes an overseer's own limits or the person's own settings for it.
pub fn holder_only(suggestion: &Suggestion) -> bool {
    suggestion.action["tool"]
        .as_str()
        .is_some_and(|t| HOLDERS_TOOLS.contains(&t))
}

/// The tools whose cards say so where what they start may run on a held
/// login.
pub const STARTS_TOOLS: [&str; 3] = ["crew.handoff", "crew.start_session", "crew.assign_ticket"];

/// Whether the hub's holder may accept `suggestion` through the Desk paired
/// with them, which is no administrator: a card that warns of a charge, and
/// starts work or moves a session to another login. No other card is let in
/// for what its text says.
pub fn paired_desk_accepts(suggestion: &Suggestion) -> bool {
    may_charge(suggestion)
        || (suggestion.action["tool"].as_str() == Some("crew.switch_login")
            && suggestion.text.contains(crate::Desk::MAY_CHARGE))
}

/// Whether accepting `suggestion` says yes to a charge its card warns of:
/// work started on a held login. Only the hub's holder says that yes; anyone
/// who may answer it dismisses it.
pub fn may_charge(suggestion: &Suggestion) -> bool {
    let tool = suggestion.action["tool"].as_str();
    tool.is_some_and(|t| STARTS_TOOLS.contains(&t))
        && suggestion.text.contains(crate::Desk::MAY_CHARGE)
}

/// What the overseer proposed: `action` is the tool call it would have made
/// (`{"tool": "crew.restart", "input": {…}}`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Suggestion {
    pub id: String,
    pub at: DateTime<Utc>,
    pub text: String,
    pub action: Value,
    pub state: SuggestionState,
    pub subject: Option<Party>,
    #[serde(skip)]
    pub agent_id: String,
}

/// What an overseer's DM message mentions to act on in place.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Extras {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub approvals: Vec<MentionedApproval>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub suggestions: Vec<MentionedSuggestion>,
    /// Questions sessions asked on Desk's line that the overseer gave the
    /// person, answered in place.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub questions: Vec<MentionedQuestion>,
    /// The plan a plan card shows, as of the revision it was posted for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<MentionedPlan>,
    /// What the boss decided, each with its Undo where it has one.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub decisions: Vec<crate::decision::DecisionLine>,
    /// What the boss asks of the person (needs you, still waiting), with
    /// its answers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item: Option<crate::open_item::MentionedItem>,
    /// A boss's update, as the chat renders it in place of its text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update: Option<crate::update::MentionedUpdate>,
    /// A catch-up on the person's return: the absence it covers, its
    /// headline, and what it says beyond its `update`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub away: Option<crate::away::MentionedAway>,
    /// Act fully's directives card: the boss whose directives it asks,
    /// read live.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub directives: Option<crate::directive::MentionedDirectives>,
    /// The one line an update adds on the directives still open.
    #[serde(
        default,
        rename = "directivesOpen",
        skip_serializing_if = "Option::is_none"
    )]
    pub directives_open: Option<crate::directive::MentionedNudge>,
    /// The items of the person's Needs you list a morning roundup lists,
    /// in order.
    #[serde(default, rename = "needsList", skip_serializing_if = "Vec::is_empty")]
    pub needs_list: Vec<uuid::Uuid>,
}

impl Extras {
    pub fn is_empty(&self) -> bool {
        self.approvals.is_empty()
            && self.suggestions.is_empty()
            && self.questions.is_empty()
            && self.plan.is_none()
            && self.decisions.is_empty()
            && self.item.is_none()
            && self.update.is_none()
            && self.away.is_none()
            && self.directives.is_none()
            && self.directives_open.is_none()
            && self.needs_list.is_empty()
    }
}

/// The card a message puts before the person, open as the message says:
/// what came of it is read where it is kept, on their own Desk.
impl From<workforce_core::desk::DeskCard> for Extras {
    fn from(card: workforce_core::desk::DeskCard) -> Self {
        Self {
            suggestions: vec![MentionedSuggestion {
                id: card.id,
                text: card.text,
                state: SuggestionState::Open,
            }],
            ..Self::default()
        }
    }
}

/// A plan, as a card in its boss's DM names it: Desk reads the plan, and
/// says when a newer revision has come since.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MentionedPlan {
    pub id: uuid::Uuid,
    pub revision: i32,
}

/// A question on a session's line, as the overseer's DM shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MentionedQuestion {
    pub message_id: String,
    pub session_id: String,
    pub session: String,
    pub ask: String,
    #[serde(default)]
    pub why: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub draft: Option<String>,
    /// What it says beyond its one line (the full question, the full why),
    /// behind "more".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MentionedApproval {
    pub session_id: String,
    pub approval_id: String,
    pub summary: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MentionedSuggestion {
    pub id: String,
    pub text: String,
    pub state: SuggestionState,
}

/// Why a decision wasn't undone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UndoRefused {
    NotFound,
    /// Undone already: once is all.
    Already,
    /// It can't be undone (what ran is fixed forward), or the undo failed.
    Cant(String),
}

/// One of the person's cards: a boss's open item, or a decision it made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Card {
    Item(uuid::Uuid),
    Decision(uuid::Uuid),
}

/// Why an open item wasn't answered or dropped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ItemRefused {
    NotFound,
    /// Closed already.
    Closed,
    /// It isn't as the person read it any more ([`crate::needs_you::NeedsItem::revision`]).
    Reworded,
    Cant(String),
}

/// What the person is told of [`ItemRefused::Reworded`].
pub const REWORDED: &str = "This changed since you read it: read it again, then answer.";

/// What the person does with an item of their Needs you list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NeedsAct {
    /// One of its choices, or their own words.
    Answer(String),
    Snooze(crate::needs_you::Snooze),
    /// Wakes a snoozed item now.
    Wake,
    /// Not needed any more.
    Dismiss,
    /// "You decide, Desk".
    Delegate,
    /// Done: what only they could do.
    Done,
    /// Takes back how it was settled.
    Undo,
}

/// Why a call to one of the person's machines came to nothing here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MachineRefused {
    /// Nothing reached it: Desk isn't open on this computer, or the
    /// machine isn't connected. Nothing was done there.
    Unreached(String),
    /// It refused, in its own words, before doing anything.
    Refused(String),
    /// It refused a plan's ticket started for its boss, in its own words,
    /// as it doesn't hold that plan's grant for that boss yet
    /// ([`crate::grant::NOT_HELD`]): nothing was done, and the start waits.
    NotHeld(String),
    /// It refused a start whose worktree there is held by something else
    /// ([`crate::worktree::TAKEN`]), by the session there it names, if any:
    /// nothing was done, and no retry changes it.
    WorktreeTaken(String, Option<uuid::Uuid>),
    /// It refused a start on a login held for the model it may run on
    /// ([`crate::api::AT_LIMIT`]), where nobody is asked: nothing was done,
    /// and no retry changes it while that login is held.
    AtLimit(String),
    /// It may have had it, but no answer came: what it did isn't known.
    Unknown(String),
}

impl std::fmt::Display for MachineRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unreached(w)
            | Self::Refused(w)
            | Self::NotHeld(w)
            | Self::WorktreeTaken(w, _)
            | Self::AtLimit(w)
            | Self::Unknown(w) => f.write_str(w),
        }
    }
}

/// What one of the person's machines lists of its own sessions in Desk
/// (`GET /api/desk/sessions` there), as much as a plan reads.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MachineSession {
    pub id: uuid::Uuid,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub cwd: String,
    /// Its state as the machine says it (`working`, `idle`, `closed`…).
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub last_reply: Option<String>,
    /// When it was made there; none from a Desk that doesn't say.
    #[serde(default)]
    pub created_at: Option<chrono::DateTime<chrono::Utc>>,
    /// The boss that has it there now, by name; none while the person has
    /// it, or from a Desk that doesn't say.
    #[serde(default)]
    pub boss_has: Option<String>,
    /// Whether its boss's question answerer there has what it asks; none
    /// from a Desk that doesn't say.
    #[serde(default)]
    pub boss_answers: Option<bool>,
    /// The grant there that holds it, by its group's key; none while none
    /// does, or from a Desk that doesn't say.
    #[serde(default)]
    pub grant: Option<String>,
    /// How its process last ended on its own; none from a Desk that
    /// doesn't say, or says it in a way this one can't read.
    #[serde(default, deserialize_with = "exited_or_none")]
    pub exited: Option<crate::model::Exited>,
}

/// A machine session's `exited` as its Desk said it; none where it can't
/// be read, so the rest of it still is.
fn exited_or_none<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<crate::model::Exited>, D::Error> {
    <serde_json::Value as serde::Deserialize>::deserialize(d)
        .map(|v| serde_json::from_value(v).ok())
}

impl MachineSession {
    /// What the person calls it.
    pub fn label(&self) -> &str {
        self.display_name
            .as_deref()
            .filter(|n| !n.trim().is_empty())
            .unwrap_or(&self.name)
    }

    /// What it said as it ended, when it ended as it started.
    pub fn ended_as_started(&self) -> Option<&crate::model::Exited> {
        let state = crate::model::SessionState::parse(&self.state).ok()?;
        crate::model::Exited::as_started(self.exited.as_ref(), state)
    }
}

/// What came of the person asking a boss for its roundup now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RoundupNow {
    /// One comes.
    Asked,
    /// Nothing happened since the last: what the person is told, as
    /// "Nothing new since 12:00."
    Nothing(String),
    /// None could be asked for just now: why, in words.
    Unasked(String),
}

/// The hub's side of the crew: its agents, the overseer, and doing what a
/// suggestion proposed.
#[async_trait::async_trait]
pub trait Crew: Send + Sync {
    /// Asks one of the person's machines, through Desk on this computer,
    /// what only Desk's own plan runner asks of it: `desk.sessions` (its
    /// sessions) or `desk.session_start` (`input` a new session's body),
    /// for the plan of `boss` in `group`. Its answer's body.
    async fn machine_call(
        &self,
        machine: &str,
        _group: Option<&str>,
        _boss: &str,
        _call: &str,
        _input: serde_json::Value,
    ) -> Result<serde_json::Value, MachineRefused> {
        Err(MachineRefused::Unreached(format!(
            "{machine} can't be reached from this hub."
        )))
    }
    /// The boss `boss`'s escalating stand-down (line message `row`) wasn't
    /// read by `session` within the steer wait ([`crate::line::STEER_WAIT`])
    /// in the turn `turn` it was sent in: the boss interrupts that turn
    /// ([`crate::Desk::interrupt_turn`]), as `crew.interrupt` would, through
    /// the same gate. What was done, or why it wasn't, in plain words.
    async fn steer_overdue(
        &self,
        _boss: &str,
        _session: uuid::Uuid,
        _row: uuid::Uuid,
        _turn: crate::line::TurnMark,
    ) -> Result<String, String> {
        Err("no boss here interrupts sessions".into())
    }
    /// What closing `v` would leave, `known` with what only the hub reads:
    /// its folder's uncommitted or unpushed work and its open pull
    /// requests, as its boss's own close reads them.
    async fn closing(&self, _v: &SessionView, known: crate::Closing) -> crate::Closing {
        known
    }
    /// The agent overseeing the crew, if one does.
    fn overseer(&self) -> Option<Overseer>;
    /// The hub's agents, with the turn each is running.
    fn agents(&self) -> Vec<CrewAgent>;
    /// What the agent `id` is called, as the hub's roster says now; `None`
    /// when it has no name of its own (it is known only by its id) or
    /// isn't on the roster.
    fn agent_name(&self, id: &str) -> Option<String> {
        self.agents()
            .into_iter()
            .find(|a| a.id == id)
            .map(|a| a.name)
            .filter(|n| !n.trim().is_empty() && n != id)
    }
    /// The engine the boss `agent` starts sessions on when nothing says
    /// another (`[oversight.work] engine`), while it oversees.
    fn default_engine(&self, _agent: &str) -> Option<String> {
        None
    }
    /// How many sessions `plan`'s boss runs at once
    /// (`[oversight.work] parallel`), while it oversees the plan's scope.
    fn boss_limit(&self, _plan: &crate::plan::Plan) -> Option<usize> {
        None
    }
    /// The start of today, in the person's time.
    fn midnight(&self) -> DateTime<Utc>;
    /// The person's timezone, which days and weeks of spend are counted in.
    fn timezone(&self) -> chrono_tz::Tz {
        chrono_tz::UTC
    }
    /// Does what `suggestion` proposed, as you; what went wrong in plain
    /// words.
    async fn accept(&self, suggestion: &Suggestion) -> Result<(), String>;
    /// The person accepted `suggestion` (and it was done) or dismissed it,
    /// as kept: its boss is told, where it waits to hear.
    async fn answered(&self, _suggestion: &Suggestion) {}
    /// Undoes the boss's decision `id`, as you: what was done, or why it
    /// can't be, in plain words. [`UndoRefused::Already`] when it is
    /// already undone.
    async fn undo_decision(&self, _id: uuid::Uuid) -> Result<String, UndoRefused> {
        Err(UndoRefused::Cant(
            "There is no boss here to undo it.".into(),
        ))
    }
    /// Whether `card` is `person`'s to settle: its boss is theirs here.
    /// Never when it, or its boss, isn't here.
    async fn is_theirs(&self, _card: Card, _person: &str) -> bool {
        false
    }
    /// Answers the boss's open item `id` with `answer`, as you: the item
    /// is closed here, in the same request, and the answer goes on to
    /// whoever asked.
    async fn answer_item(&self, _id: uuid::Uuid, _answer: &str) -> Result<String, ItemRefused> {
        Err(ItemRefused::Cant("There is no boss here to answer.".into()))
    }
    /// Questions the person had answered are asked of them again: every Desk
    /// of theirs shows it.
    async fn asked_again(&self) {}
    /// The person's Needs you list, in the order it is shown.
    async fn needs_listed(&self) -> Result<Vec<crate::needs_you::NeedsItem>, String> {
        Ok(Vec::new())
    }
    /// The person does `act` with item `id` of their Needs you list, as they
    /// read it at revision `seen` when that is said: the item as it is now.
    async fn needs_act(
        &self,
        _id: uuid::Uuid,
        _act: NeedsAct,
        _seen: Option<&str>,
    ) -> Result<crate::needs_you::NeedsItem, ItemRefused> {
        Err(ItemRefused::Cant("There is no boss here.".into()))
    }
    /// Whether their phone may do `act` with item `id` with no signature: an
    /// answer that would allow what can't be undone, or what can't be told,
    /// waits until it can sign.
    async fn phone_may_act(
        &self,
        _phone: &crate::phone::Phone,
        _id: uuid::Uuid,
        act: &NeedsAct,
    ) -> Result<(), crate::phone::PhoneRefused> {
        match act {
            NeedsAct::Answer(_) | NeedsAct::Delegate => {
                Err(crate::phone::PhoneRefused::NeedsFaceId)
            }
            NeedsAct::Snooze(_)
            | NeedsAct::Wake
            | NeedsAct::Dismiss
            | NeedsAct::Done
            | NeedsAct::Undo => Ok(()),
        }
    }
    /// Where the person's Needs you list looks, every source.
    async fn needs_sources(&self) -> Result<Vec<crate::needs_you::SourceSetting>, String> {
        Ok(Vec::new())
    }
    /// Changes where the person's Needs you list looks for `from`, as they
    /// asked in Desk: the source as it is now, or why not, in words.
    async fn needs_source_set(
        &self,
        _from: crate::needs_you::NeedsFrom,
        _change: crate::needs_you::SourceChange,
    ) -> Result<crate::needs_you::SourceSetting, ItemRefused> {
        Err(ItemRefused::Cant("There is no boss here.".into()))
    }
    /// Drops the boss's open item `id` unanswered, as you.
    async fn drop_item(&self, _id: uuid::Uuid) -> Result<String, ItemRefused> {
        Err(ItemRefused::Cant("There is no boss here.".into()))
    }
    /// The person did what the boss's open item `id` left to them only (a
    /// "for you" line): it closes, as theirs.
    async fn done_item(&self, _id: uuid::Uuid) -> Result<String, ItemRefused> {
        Err(ItemRefused::Cant("There is no boss here.".into()))
    }
    /// "Always": the person's answer to the boss's open item `id` becomes
    /// one of their preferences, for the kind of case the item said it
    /// settles; `then` in place of their answer's words when given.
    async fn always_item(
        &self,
        _id: uuid::Uuid,
        _then: Option<&str>,
    ) -> Result<String, ItemRefused> {
        Err(ItemRefused::Cant("There is no boss here.".into()))
    }
    /// The person keeps a preference themselves: `when`, `then`, what it
    /// covers (`scope`), for the boss of the ask `from_item` when given,
    /// else of `boss_scope` (the main boss when none). The same case and
    /// scope, or the one kept from the same ask, gives way to it.
    async fn keep_preference(
        &self,
        _when: &str,
        _then: &str,
        _scope: &str,
        _from_item: Option<uuid::Uuid>,
        _boss_scope: Option<&str>,
    ) -> Result<crate::preference::Preference, ItemRefused> {
        Err(ItemRefused::Cant("There is no boss here.".into()))
    }
    /// How many needs the boss `agent` (the main boss when none is named)
    /// handled itself, by the person's preferences, gave the person, or the
    /// person got to first, since `since` (the start of today when none),
    /// in all and per day: what "handled 23 of 25 myself" says. `None`
    /// where there is no such boss.
    async fn handled(
        &self,
        _agent: Option<&str>,
        _since: Option<DateTime<Utc>>,
    ) -> Option<serde_json::Value> {
        None
    }
    /// The person is typing in `agent`'s DM: what it would post on its own
    /// waits for a pause. False when there is no agent by that name here.
    fn dm_typing(&self, _agent: &str) -> bool {
        false
    }
    /// The boss `agent`'s next roundup, as its cadence says: `Some(None)`
    /// when none comes (roundups never, or none due to come); `None` when
    /// `agent` is no boss here.
    fn next_roundup(&self, _agent: &str) -> Option<Option<DateTime<Utc>>> {
        None
    }
    /// The person asks the boss `agent` for its roundup now ("Roundup
    /// now"): one comes, unless nothing happened since the last, which its
    /// DM then says. None when `agent` is no boss here.
    async fn roundup_now(&self, _agent: &str) -> Option<RoundupNow> {
        None
    }
    /// What Desk says of the person: whether its window is attended, and
    /// which boss's DM (by its agent) is on screen.
    fn presence(&self, _attending: bool, _dm_on_screen: Option<&str>) {}
    /// What still needs `person` (the desk's own person when none is
    /// named), from the floor; `None` where the hub keeps none.
    async fn open_needs(&self, _person: Option<&str>) -> Option<Vec<Need>> {
        None
    }
    /// Whether a session's last reply asks the person to decide, answer,
    /// approve or do something, as a cheap model reads it: the model of the
    /// overseer whose scope the session's `group` is in, so no other scope's
    /// model reads its words. `None` where there is none, or it couldn't say.
    async fn asks(&self, _reply: &str, _group: Option<&str>) -> Option<bool> {
        None
    }
    /// Whether the overseer answers what sessions ask it on Desk's line;
    /// otherwise their questions to it go to the person.
    fn answers_lines(&self) -> bool {
        false
    }
    /// Whether `boss`, a boss served from a grant that runs `session` here,
    /// takes what that session says on Desk's line now: one relayed from
    /// the home, while its home reads it under that grant.
    fn answers_for(&self, _boss: &str, _session: uuid::Uuid) -> bool {
        false
    }
    /// Whether `view`'s boss answers what it asks itself, here.
    fn answers_itself(&self, _view: &crate::model::SessionView) -> bool {
        false
    }
    /// Gives the agent `agent` a task in its Desk conversation, as you,
    /// as `crew.assign` does: what was done, or what went wrong, in plain
    /// words.
    async fn assign(&self, _agent: &str, _task: &str) -> Result<String, String> {
        Err("There are no agents here to give it to.".into())
    }

    /// Takes the boss off the group `group`, before it is deleted: every
    /// agent whose config names it is switched off and names it no more.
    /// What went wrong, in plain words.
    async fn release_group(&self, _group: &str) -> Result<(), String> {
        Ok(())
    }

    /// Asks the boss an item leaves to draft handover note `h` for the
    /// boss it goes to, in one `[Desk handover]` turn of its own, before
    /// `h.asked_until`; `facts` is Desk's note from the facts, which stands
    /// if it doesn't. Nothing where there's no crew.
    async fn ask_handover(&self, _h: &crate::moves::Handover, _facts: &str) {}

    /// Delivers handover note `h`, as the person sent it, to its new boss:
    /// one `[Desk handover]` prompt, text only. What went wrong, in plain
    /// words.
    async fn deliver_handover(&self, _h: &crate::moves::Handover) -> Result<(), String> {
        Err("There is no boss here to hand it to.".into())
    }

    /// Moves the boss `agent` to oversee `to` (none: everything ungrouped):
    /// what it remembered is first kept to the scope it leaves, then its
    /// `[oversight] group` is written; `replace` lets it take over a scope
    /// that has a boss, which is switched off. What went wrong, in plain
    /// words.
    async fn move_boss(
        &self,
        _agent: &str,
        _to: Option<&str>,
        _replace: bool,
    ) -> Result<(), String> {
        Err("Desk can't move a boss here.".into())
    }

    /// `assign`, as `by`: the overseer handing out a ticket is the overseer
    /// that the agent reads, and is held to its loop guards.
    async fn assign_as(&self, agent: &str, task: &str, _by: &By) -> Result<String, String> {
        self.assign(agent, task).await
    }
}

// ── Words ────────────────────────────────────────────────────────────────

/// What a boss with no name of its own is called where its name is shown.
pub const UNNAMED_BOSS: &str = "Boss";
/// What any other agent with no name of its own is called.
pub const UNNAMED_AGENT: &str = "Agent";

/// What the agent `id` is shown as: `name` when it is one of its own, never
/// its id; else [`UNNAMED_BOSS`] for a boss and [`UNNAMED_AGENT`] for the
/// rest.
pub fn shown_name(id: &str, name: Option<&str>, boss: bool) -> String {
    match name.map(str::trim) {
        Some(n) if !n.is_empty() && n != id => n.to_string(),
        _ if boss => UNNAMED_BOSS.into(),
        _ => UNNAMED_AGENT.into(),
    }
}

/// `line` from its first word: its leading space and marks gone.
fn worded(line: &str) -> &str {
    line.trim_start()
        .trim_start_matches(['#', '>', '-', '*'])
        .trim_start()
}

/// The first sentence (or line) of `text`, flattened and clipped to `max`
/// characters. What it reads, [`one_line_read`] keeps: they change together.
pub fn one_line(text: &str, max: usize) -> String {
    let line = text
        .lines()
        .map(|l| worded(l).trim_end())
        .find(|l| !l.is_empty())
        .unwrap_or_default();
    let sentence = line
        .char_indices()
        .find(|&(i, c)| {
            matches!(c, '.' | '!' | '?')
                && line[i + c.len_utf8()..]
                    .chars()
                    .next()
                    .is_none_or(char::is_whitespace)
        })
        .map(|(i, c)| &line[..i + c.len_utf8()])
        .unwrap_or(line);
    clip(sentence, max)
}

/// The least of `text` that [`one_line`] reads the same at `max`: the line
/// it reads, through its first `max` characters and the next that isn't a
/// space.
pub fn one_line_read(text: &str, max: usize) -> &str {
    text.lines()
        .find(|l| !worded(l).trim_end().is_empty())
        .map_or("", |line| {
            let rest = worded(line);
            let end = rest
                .char_indices()
                .skip(max)
                .find(|(_, c)| !c.is_whitespace())
                .map_or(rest.len(), |(i, c)| i + c.len_utf8());
            &line[..line.len() - rest.len() + end]
        })
}

/// `text`'s first line cut to `max` words, with an ellipsis when cut.
pub fn words(text: &str, max: usize) -> String {
    let line = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or_default();
    let all: Vec<&str> = line.split_whitespace().collect();
    if all.len() <= max {
        return all.join(" ");
    }
    let cut = all[..max].join(" ");
    format!(
        "{}…",
        cut.trim_end_matches([',', ';', ':', '.', '—', '-', ' '])
    )
}

/// How many words `text` has.
pub fn word_count(text: &str) -> usize {
    text.split_whitespace().count()
}

/// `text` cut to `max` characters, with an ellipsis when cut.
pub fn clip(text: &str, max: usize) -> String {
    let text = text.trim();
    if text.chars().count() <= max {
        return text.to_string();
    }
    let cut: String = text.chars().take(max.saturating_sub(1)).collect();
    format!("{}…", cut.trim_end())
}

/// A session's last reply as Desk heard it whole, and which of its turn
/// ends it is, told by its words: a boss reading it page by page reads one
/// reply, over a restart too.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reply {
    pub text: String,
    pub turn: String,
}

impl Reply {
    pub fn of(text: &str) -> Self {
        use sha2::Digest;
        let text = text.trim().to_string();
        let turn = sha2::Sha256::digest(text.as_bytes())[..4]
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        Self { text, turn }
    }
}

/// Whether the call a reply is shown to can read what isn't shown of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadOn {
    /// With crew.history and crew.inside: it is told how.
    Tools,
    /// A call without tools: it is told only that there is more.
    Not,
}

/// The most of a reply one read gives its boss.
pub const REPLY_PAGE: usize = 8_000;

/// The most of a reply a session's card keeps, and a line turn shows.
pub const REPLY_KEPT: usize = crate::transcript::REPLY_MAX;

/// The most a read of a reply may start from.
pub const REPLY_FROM_MAX: usize = 100_000_000;

/// What a boss reads of a session's last reply: from character `from`, at
/// most `most` characters, whole or a page that says what else there is
/// (`on`). With none heard whole (Desk restarted since, or the session ran
/// in another terminal), its kept start (`preview`) is all of it when it
/// wasn't cut, and otherwise all there is here: the rest is in its
/// transcript (`transcript`), or nowhere Desk keeps.
pub fn reply_for_boss(
    whole: Option<&Reply>,
    preview: Option<&str>,
    transcript: bool,
    from: usize,
    most: usize,
    on: ReadOn,
) -> Option<String> {
    let whole = whole.cloned().or_else(|| {
        preview
            .filter(|p| !crate::transcript::clipped(p))
            .map(Reply::of)
    });
    if let Some(r) = whole {
        return Some(page_of(&r, from, most, on));
    }
    let p = preview?;
    let rest = match (on, transcript) {
        (ReadOn::Not, _) => {
            return Some(format!(
            "{p}\n[cut: only its first {REPLY_KEPT} characters are kept; the rest isn't shown to \
             this call]"
        ))
        }
        (ReadOn::Tools, true) => {
            "Read it whole in its transcript with crew.inside (session_id, facet: transcript)."
        }
        (ReadOn::Tools, false) => "Desk keeps no transcript of it.",
    };
    Some(match from {
        0 => format!("{p}\n[cut: only its first {REPLY_KEPT} characters are kept here. {rest}]"),
        _ => format!(
            "[Desk keeps only the first {REPLY_KEPT} characters of its reply, not the whole of it \
             (Desk restarted since, or the session ran in another terminal), so it can't be read on \
             from {from} here. {rest}]"
        ),
    })
}

/// The page of `r` from character `from`, at most `most` long, saying what
/// else there is.
fn page_of(r: &Reply, from: usize, most: usize, on: ReadOn) -> String {
    let total = r.text.chars().count();
    let page: String = r.text.chars().skip(from).take(most).collect();
    let end = from.saturating_add(most).min(total);
    match (from, end < total) {
        (0, false) => page,
        _ if from >= total => format!("[its reply has {total} characters: none from {from}.]"),
        (_, true) => match on {
            ReadOn::Tools => format!(
                "{page}\n[cut: characters {}–{end} of {total} shown. Read on with crew.history \
                 (session_id, reply_from: {end}, turn: {}).]",
                from + 1,
                r.turn
            ),
            ReadOn::Not => format!(
                "{page}\n[cut: {} of {total} characters shown; the rest isn't shown to this call]",
                end - from
            ),
        },
        _ => format!(
            "{page}\n[characters {}–{total} of {total}: the end of its reply.]",
            from + 1
        ),
    }
}

/// The last `max` characters of `text`.
pub fn tail_chars(text: &str, max: usize) -> &str {
    let skip = text.chars().count().saturating_sub(max);
    text.char_indices()
        .nth(skip)
        .map_or("", |(at, _)| &text[at..])
}

/// The whole lines in the last `max` characters of `text`: a line the cut
/// splits is left out, so each line kept is as it was written.
pub fn tail_lines(text: &str, max: usize) -> &str {
    let tail = tail_chars(text, max);
    let cut = &text[..text.len() - tail.len()];
    match cut.is_empty() || cut.ends_with('\n') {
        true => tail,
        false => tail.split_once('\n').map_or("", |(_, rest)| rest),
    }
}

/// The question a reply ends on, to the person: its last sentence when that
/// asks something. Code blocks and trailing sign-offs are not questions.
pub fn question_in(reply: &str) -> Option<String> {
    let mut prose = String::new();
    let mut fenced = false;
    for line in reply.lines() {
        if line.trim_start().starts_with("```") {
            fenced = !fenced;
            continue;
        }
        if !fenced {
            prose.push_str(line);
            prose.push('\n');
        }
    }
    let last = prose.lines().map(str::trim).rfind(|l| !l.is_empty())?;
    if !last.trim_end_matches(['*', '_', ')']).ends_with('?') {
        return None;
    }
    // The sentence the line ends on.
    let body = last.trim_end_matches(['*', '_']);
    let start = body[..body.len() - 1]
        .char_indices()
        .filter(|&(i, c)| {
            matches!(c, '.' | '!' | '?')
                && body[i + c.len_utf8()..]
                    .chars()
                    .next()
                    .is_some_and(char::is_whitespace)
        })
        .map(|(i, c)| i + c.len_utf8())
        .next_back()
        .unwrap_or(0);
    let q = body[start..]
        .trim()
        .trim_start_matches(['-', '*', '>'])
        .trim();
    (!q.is_empty()).then(|| clip(q, 240))
}

/// The choices a question offers, when they are clear: code or bold spans
/// it names, the short list just before it, or "A or B" between two single
/// words.
pub fn options_in(reply: &str, question: &str) -> Option<Vec<String>> {
    let spans = spans(question);
    if spans.len() >= 2 && spans.len() <= 6 {
        return Some(spans);
    }
    // A short list right before the question.
    let lines: Vec<&str> = reply.lines().map(str::trim).collect();
    let at = lines
        .iter()
        .rposition(|l| l.contains(question.trim_end_matches('?')))?;
    let mut listed = Vec::new();
    for l in lines[..at].iter().rev() {
        if l.is_empty() && listed.is_empty() {
            continue;
        }
        let item = l
            .strip_prefix("- ")
            .or_else(|| l.strip_prefix("* "))
            .or_else(|| {
                let (n, rest) = l.split_once(". ").or_else(|| l.split_once(") "))?;
                n.chars().all(|c| c.is_ascii_digit()).then_some(rest)
            });
        match item {
            Some(item) if item.chars().count() <= 80 => listed.push(clean(item)),
            _ => break,
        }
    }
    if (2..=6).contains(&listed.len()) {
        listed.reverse();
        return Some(listed);
    }
    either_or(question)
}

fn clean(s: &str) -> String {
    s.trim()
        .trim_matches(|c| matches!(c, '`' | '*' | '_' | '"' | '“' | '”'))
        .trim()
        .to_string()
}

/// `code` and **bold** spans, in order, each once.
fn spans(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for marker in ["`", "**"] {
        let parts: Vec<&str> = text.split(marker).collect();
        if parts.len() >= 5 {
            for span in parts.iter().skip(1).step_by(2) {
                let span = span.trim();
                if !span.is_empty() && span.chars().count() <= 60 && !out.iter().any(|o| o == span)
                {
                    out.push(span.to_string());
                }
            }
            if out.len() >= 2 {
                return out;
            }
            out.clear();
        }
    }
    out
}

const NOT_CHOICES: &[&str] = &[
    "it",
    "this",
    "that",
    "them",
    "not",
    "now",
    "later",
    "so",
    "too",
    "else",
    "either",
    "both",
    "something",
    "anything",
    "you",
    "me",
    "i",
    "we",
];

/// "deploy main or release/4.2 to staging?" → main, release/4.2.
fn either_or(question: &str) -> Option<Vec<String>> {
    let body = question.trim_end_matches('?');
    let mut halves = body.split(" or ");
    let (left, right) = (halves.next()?, halves.next()?);
    if halves.next().is_some() {
        return None;
    }
    let a = clean(left.split_whitespace().last()?.trim_end_matches(','));
    let b = clean(right.split_whitespace().next()?.trim_end_matches(','));
    let fine = |w: &str| {
        !w.is_empty()
            && w.chars().count() <= 40
            && !NOT_CHOICES.contains(&w.to_lowercase().as_str())
            && !w.ends_with("ing")
            && !w.ends_with("ed")
    };
    (fine(&a) && fine(&b) && a != b).then(|| vec![a, b])
}

/// Whether the failure a turn ended on, as `failed` says it, is a usage
/// limit. Asked of a failure alone, never of a reply, which may quote any
/// service's limit.
fn hit_limit(failed: &str) -> bool {
    let r = failed.to_lowercase();
    crate::limit::says_plan_limit(failed)
        || [
            "usage limit",
            "limit reached",
            "limit will reset",
            "out of extra usage",
        ]
        .iter()
        .any(|p| r.contains(p))
}

/// The most of a reply's first sentence a turn's end says.
pub const ANSWER_CHARS: usize = 120;

/// What a turn's answer (or, as `Err`, its failure) means: how it ended,
/// its first line, and the question it leaves the person. An answer never
/// says its turn stopped on a limit, whatever its words: only a failure does.
pub fn outcome_of(answer: Result<&str, &str>) -> (Outcome, Option<String>, Option<ItemQuestion>) {
    let (Ok(text) | Err(text)) = answer;
    let line = Some(one_line(text, ANSWER_CHARS)).filter(|l| !l.is_empty());
    match answer {
        Err(failed) if hit_limit(failed) => (Outcome::Limit, line, None),
        Ok(reply) => match question_in(reply) {
            Some(q) => {
                let options = options_in(reply, &q);
                (
                    Outcome::Asked,
                    line,
                    Some(ItemQuestion { text: q, options }),
                )
            }
            None => (Outcome::Finished, line, None),
        },
        Err(_) => (Outcome::Failed, line, None),
    }
}

/// The activity a turn's end is recorded as.
pub fn ended_kind(outcome: Outcome) -> Kind {
    match outcome {
        Outcome::Finished => Kind::Finished,
        Outcome::Asked => Kind::Question,
        Outcome::Limit => Kind::Limit,
        Outcome::Stopped => Kind::Stopped,
        Outcome::Failed | Outcome::Interrupted => Kind::Failed,
    }
}

/// What a session's pending request asks, as a question: "Run npm install …?"
pub fn approval_summary(tool: &str, detail: &str) -> String {
    let name = tool.split('(').next().unwrap_or(tool).trim();
    let detail = detail.trim();
    match name {
        "Input" | "Question" => detail.to_string(),
        "Plan" if detail.is_empty() => "Approve the plan?".to_string(),
        "Plan" => format!("Approve the plan: {detail}?"),
        "Bash" if !detail.is_empty() => format!("Run {detail}?"),
        "Edit" | "Write" | "MultiEdit" | "NotebookEdit" if !detail.is_empty() => {
            format!("Edit {detail}?")
        }
        "Read" if !detail.is_empty() => format!("Read {detail}?"),
        "WebFetch" if !detail.is_empty() => format!("Fetch {detail}?"),
        _ if detail.is_empty() => format!("Use {name}?"),
        _ => format!("Use {name} on {detail}?"),
    }
}

/// The overview's word for a session's state.
pub fn session_state(state: SessionState) -> ItemState {
    match state {
        SessionState::Blocked | SessionState::Asking => ItemState::NeedsYou,
        SessionState::Starting | SessionState::Working => ItemState::Working,
        SessionState::Done => ItemState::Done,
        SessionState::Idle => ItemState::Idle,
        SessionState::Interrupted | SessionState::Stopped | SessionState::Closed => {
            ItemState::Stopped
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tail_of_whole_lines_never_keeps_the_line_its_cut_splits() {
        let text = "token SECRET-abcdef\nrbuild: busy\ndone";
        assert_eq!(tail_lines(text, 20), "rbuild: busy\ndone");
        assert_eq!(tail_lines(text, 17), "rbuild: busy\ndone");
        assert_eq!(tail_lines(text, 16), "done");
        assert_eq!(tail_lines(text, 100), text);
        assert_eq!(tail_lines("one\ntwo", 3), "two", "a cut at a line's start");
        assert_eq!(tail_lines("one very long line", 5), "");
        assert_eq!(tail_lines("", 5), "");
    }

    #[test]
    fn an_agent_is_shown_by_its_own_name_and_never_by_its_id() {
        assert_eq!(shown_name("sarah", Some("Sarah"), true), "Sarah");
        assert_eq!(shown_name("scout", Some("Scout"), false), "Scout");
        for name in [None, Some(""), Some("  "), Some("sarah")] {
            assert_eq!(shown_name("sarah", name, true), UNNAMED_BOSS, "{name:?}");
            assert_eq!(shown_name("sarah", name, false), UNNAMED_AGENT, "{name:?}");
        }
    }

    #[test]
    fn ids_sort_as_they_were_made() {
        let a = new_id();
        std::thread::sleep(std::time::Duration::from_millis(2));
        let b = new_id();
        assert_eq!(a.len(), 26);
        assert!(a < b, "{a} {b}");
    }

    #[test]
    fn a_reply_ending_on_a_question_asks_it() {
        let reply = "I've built release/4.2.\n\nShould I deploy main or release/4.2 to staging?";
        let q = question_in(reply).unwrap();
        assert_eq!(q, "Should I deploy main or release/4.2 to staging?");
        assert_eq!(
            options_in(reply, &q),
            Some(vec!["main".to_string(), "release/4.2".to_string()])
        );
        assert_eq!(question_in("All green. Pushed."), None);
        assert_eq!(
            question_in("Done.\n```sh\nwhy?\n```\nAll good."),
            None,
            "code is not a question"
        );
        assert_eq!(
            question_in("Tests pass. Want me to open the PR?").as_deref(),
            Some("Want me to open the PR?")
        );
    }

    #[test]
    fn clear_choices_are_offered_and_vague_ones_are_not() {
        let q = "Which one: `blue` or `green`?";
        assert_eq!(
            options_in(q, q),
            Some(vec!["blue".to_string(), "green".to_string()])
        );
        let listed = "I can:\n- Roll back\n- Patch forward\n\nWhich would you like?";
        assert_eq!(
            options_in(listed, &question_in(listed).unwrap()),
            Some(vec!["Roll back".to_string(), "Patch forward".to_string()])
        );
        let vague = "Should I keep going or stop?";
        assert_eq!(options_in(vague, vague), None);
        let open = "What should the release notes say?";
        assert_eq!(options_in(open, open), None);
    }

    /// What a page of a reply holds of it, its note left out.
    fn shown_of(read: &str) -> &str {
        read.split_once("\n[").map_or(read, |(page, _)| page)
    }

    #[test]
    fn a_reply_reaches_its_boss_whole_or_in_pages_that_say_how_to_read_on() {
        let text: String = (0..2_000)
            .map(|i| format!("Step {i:04} checked.\n"))
            .collect();
        let whole = Reply::of(&text);
        let text = whole.text.clone();
        let preview = crate::transcript::clip(&text);
        let read = |from| {
            reply_for_boss(
                Some(&whole),
                Some(&preview),
                true,
                from,
                REPLY_PAGE,
                ReadOn::Tools,
            )
        };
        let first = read(0).unwrap();
        assert!(first.ends_with(&format!(
            "[cut: characters 1–8000 of {} shown. Read on with crew.history (session_id, reply_from: 8000, turn: {}).]",
            text.chars().count(),
            whole.turn
        )));
        // Read on to its end, the pages are the reply.
        let mut from = 0;
        let mut pages = String::new();
        loop {
            let page = read(from).unwrap();
            pages.push_str(shown_of(&page));
            from += REPLY_PAGE;
            if page.contains("the end of its reply") {
                break;
            }
        }
        assert_eq!(pages, text);
        assert!(read(text.chars().count() + 5)
            .unwrap()
            .starts_with("[its reply has"));
        assert!(read(usize::MAX).unwrap().starts_with("[its reply has"));
        // A call without tools is told only that there is more.
        let once = reply_for_boss(Some(&whole), None, true, 0, 3000, ReadOn::Not).unwrap();
        assert!(once.ends_with(&format!(
            "[cut: 3000 of {} characters shown; the rest isn't shown to this call]",
            text.chars().count()
        )));
        // A short one is whole, said as it is.
        let short = Reply::of("All green.");
        assert_eq!(
            reply_for_boss(
                Some(&short),
                Some("All green."),
                true,
                0,
                REPLY_PAGE,
                ReadOn::Tools
            )
            .as_deref(),
            Some("All green.")
        );
        // The same words are the same turn's; others another's.
        assert_eq!(Reply::of(" All green.\n").turn, short.turn);
        assert_ne!(Reply::of("All red.").turn, short.turn);
    }

    #[test]
    fn a_reply_not_heard_whole_is_its_kept_start_and_says_where_the_rest_is() {
        let text: String = (0..200).map(|i| format!("Step {i:03} checked. ")).collect();
        let preview = crate::transcript::clip(&text);
        let read = |transcript, from, on| {
            reply_for_boss(None, Some(&preview), transcript, from, REPLY_PAGE, on).unwrap()
        };
        let kept = read(true, 0, ReadOn::Tools);
        assert!(kept.starts_with(&preview));
        assert!(kept.contains("crew.inside (session_id, facet: transcript)"));
        assert!(read(false, 0, ReadOn::Tools).contains("Desk keeps no transcript of it"));
        let once = read(true, 0, ReadOn::Not);
        assert!(once.ends_with("the rest isn't shown to this call]"));
        assert!(
            !once.contains("crew."),
            "no tool named to a call without them"
        );
        // Read on, it says it can't, and where the rest is.
        let on = read(true, 600, ReadOn::Tools);
        assert!(
            on.starts_with("[Desk keeps only the first 600 characters"),
            "{on}"
        );
        assert!(on.contains("can't be read on from 600"));
        assert!(on.contains("crew.inside"));
        // A kept start that wasn't cut is the whole reply, read on as one.
        let short = "Fixed the race. Tests pass.";
        assert_eq!(
            reply_for_boss(None, Some(short), false, 0, REPLY_PAGE, ReadOn::Tools).as_deref(),
            Some(short)
        );
        let rest = reply_for_boss(None, Some(short), false, 10, REPLY_PAGE, ReadOn::Tools).unwrap();
        assert!(
            rest.starts_with("race. Tests pass.\n[characters 11–27 of 27"),
            "{rest}"
        );
        assert_eq!(
            reply_for_boss(None, None, true, 0, REPLY_PAGE, ReadOn::Tools),
            None
        );
    }

    #[test]
    fn a_page_cuts_between_characters_never_inside_one() {
        let text = "é".repeat(REPLY_PAGE + 3);
        let r = Reply::of(&text);
        let first = reply_for_boss(Some(&r), None, false, 0, REPLY_PAGE, ReadOn::Tools).unwrap();
        assert_eq!(shown_of(&first), "é".repeat(REPLY_PAGE));
        let rest =
            reply_for_boss(Some(&r), None, false, REPLY_PAGE, REPLY_PAGE, ReadOn::Tools).unwrap();
        assert_eq!(shown_of(&rest), "ééé");
        assert!(rest.contains(&format!("characters 8001–8003 of {}", REPLY_PAGE + 3)));
    }

    #[test]
    fn one_line_is_the_first_sentence_clipped() {
        assert_eq!(one_line("## Plan\nCompare spend. Then report.", 80), "Plan");
        assert_eq!(
            one_line("Compare spend. Then report.", 80),
            "Compare spend."
        );
        assert_eq!(one_line("abcdefghij", 5), "abcd…");
    }

    #[test]
    fn what_one_line_reads_is_read_the_same_and_no_more() {
        let long = "x".repeat(5_000);
        for text in [
            "",
            "\n  \n",
            "## Plan\nCompare spend. Then report.",
            "# - Release 4 of acme/api.\nThen tell Sam.",
            "  > Dispatch release 4 now and watch it until it's green, then close it",
            "abcde. fghij",
            "abcd.efghij klm",
            "abcd      efghij",
            "abcd.     efghij",
            "ééééé ééééé ééééé",
            "---\n\n* Ship it? Yes.",
            &format!("Do it now. {long}"),
            &format!("{long}\n{long}"),
        ] {
            for max in [1, 4, 5, 6, 60] {
                let read = one_line_read(text, max);
                assert_eq!(
                    one_line(read, max),
                    one_line(text, max),
                    "{text:?} at {max}"
                );
                assert!(read.chars().count() <= max + 16, "{read:?}");
            }
        }
        assert_eq!(one_line_read("abcd      efghij", 5), "abcd      e");
    }

    #[test]
    fn an_answer_means_finished_asked_limited_or_failed() {
        assert_eq!(
            outcome_of(Ok("Fixed it. 214 tests pass.")),
            (Outcome::Finished, Some("Fixed it.".into()), None)
        );
        let reply = "I can:\n- Roll back\n- Patch forward\n\nWhich would you like?";
        assert_eq!(
            outcome_of(Ok(reply)),
            (
                Outcome::Asked,
                Some("I can:".into()),
                Some(ItemQuestion {
                    text: "Which would you like?".into(),
                    options: Some(vec!["Roll back".into(), "Patch forward".into()])
                })
            )
        );
        assert_eq!(
            outcome_of(Err("You've hit your usage limit.")).0,
            Outcome::Limit
        );
        assert_eq!(
            outcome_of(Err("rate limit reached, try later")).0,
            Outcome::Limit
        );
        // A 429 that isn't the plan's says "rate limit" too: not a limit.
        assert_eq!(
            outcome_of(Err("API Error: Request rejected (429) · This request would exceed your account's rate limit.")).0,
            Outcome::Failed
        );
        // As Claude Code 2.1.31x says its plan's own limits.
        for said in [
            "You've hit your weekly limit · resets Fri 9am",
            "You've hit your session limit · resets 9am (Europe/London)",
            "You've hit your 5-hour limit · resets 2:20pm",
        ] {
            assert_eq!(outcome_of(Err(said)).0, Outcome::Limit, "{said}");
            // The same words in an answer are only words.
            assert_eq!(outcome_of(Ok(said)).0, Outcome::Finished, "{said}");
        }
        assert_eq!(
            outcome_of(Ok(
                "The tracker refused it: usage limit exceeded. Try again?"
            ))
            .0,
            Outcome::Asked
        );
        assert_eq!(
            outcome_of(Err("connection refused")),
            (Outcome::Failed, Some("connection refused".into()), None)
        );
        assert_eq!(outcome_of(Ok("  ")), (Outcome::Finished, None, None));
    }

    #[test]
    fn requests_read_as_questions() {
        assert_eq!(
            approval_summary(
                "Bash(npm install @acme/ds@4.2.0)",
                "npm install @acme/ds@4.2.0"
            ),
            "Run npm install @acme/ds@4.2.0?"
        );
        assert_eq!(approval_summary("Edit(a.rs)", "a.rs"), "Edit a.rs?");
        assert_eq!(
            approval_summary("Input", "Claude needs your permission"),
            "Claude needs your permission"
        );
    }
}
