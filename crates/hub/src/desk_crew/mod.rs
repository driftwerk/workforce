//! The crew manager's hub side: who oversees the crew (`[oversight]`, one
//! overseer per scope: the main one over everything ungrouped, and a boss
//! for each sidebar group that has one, each seeing only its own scope),
//! what the hub's agents are doing (recorded from their turns as
//! activity), the overseer's `crew.*` tools and its suggestions, and its
//! wake-ups and summaries, run as turns in its Desk DM with the person.
//!
//! The activity log and the overview live in `workforce-desk`; this is the
//! [`Crew`] the desk asks about agents, the overseer and suggestions.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Weak};
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use parking_lot::Mutex;
use tokio_util::sync::CancellationToken;
use workforce_common::channels::desk::DeskSignal;
use workforce_common::channels::DESK_CHANNEL;
use workforce_common::oversight::{Level, Oversight, Runtime, Scope};
use workforce_common::settings::AgentWorkspaceConfig;
use workforce_desk::crew::{
    By, Crew, CrewAgent, LiveTurn, Overseer, Party, RoundupNow, Suggestion,
};
use workforce_desk::floor::Need;
use workforce_desk::Desk;

use crate::gateway::GatewayState;
use crate::serve::AgentService;

mod actions;
mod answer;
mod answers;
pub(crate) mod asks_in_tool;
mod assignments;
mod away;
mod backoff;
mod board;
pub(crate) mod cadence_tool;
mod checkpoint;
mod close_asked;
mod closing;
pub(crate) mod context;
pub(crate) mod conversing;
pub(crate) mod decide;
mod decisions;
pub(crate) mod deliver;
mod digests;
mod directives;
mod down;
mod extras;
mod find;
pub(crate) mod github;
mod github_seen;
mod goal;
mod goal_check;
mod handed;
pub(crate) mod mutes;
pub(crate) use answers::goes_to_boss;
pub(crate) use down::{data_volume_filling, data_volume_ok, skill_call_refused};
pub(crate) use handed::delivering;
pub(crate) use items::{needs_you, ASK};
pub(crate) use plan_limit::at_time;
mod handover;
mod held;
mod hold;
mod idle;
mod inside;
mod items;
mod job_finished;
pub(crate) mod left;
pub(crate) mod left_words;
mod line;
mod logins;
pub(crate) mod machine_grants;
mod machines;
mod measure;
mod mind;
pub(crate) mod monitors;
mod needs_approvals;
mod needs_collect;
mod needs_drafts;
mod needs_nudge;
mod needs_phone;
mod needs_roundup;
mod needs_sources;
mod needs_talks;
mod needs_you;
mod news;
mod notifications;
mod observe;
mod only_edits;
mod orchestrator;
mod own_settings;
pub(crate) mod phone_intake;
pub(crate) mod phone_said;
pub(crate) mod phone_words;
mod picture;
mod plan;
mod plan_conversing;
pub(crate) mod plan_limit;
mod plan_watch;
pub(crate) mod preferences;
mod read_only;
mod reading;
mod refusal;
pub(crate) mod relay;
pub(crate) mod relayed_decide;
pub(crate) mod relayed_work;
pub(crate) mod remote_asks;
pub(crate) mod remote_decide;
pub(crate) mod review;
pub(crate) mod rich;
mod runaway;
mod scope;
pub(crate) mod served;
pub(crate) mod shared_budget;
mod spend;
mod stalls;
mod standing;
mod tickets;
mod tools;
mod updates;
mod urgent;
mod waiting;
mod watches;
mod workspace;
pub(crate) use updates::HubWriter;
pub(crate) use waiting::Unanswered;
mod watcher;
mod work;

#[cfg(test)]
pub(crate) mod tests;

#[cfg(test)]
tokio::task_local! {
    /// How many times the roster ([`CrewHub::overseers`]) was worked out
    /// by the task a test counts it in.
    pub(crate) static ROSTER_READS: std::cell::Cell<usize>;
}

pub(crate) use tools::schema as crew_schema;
pub(crate) use watcher::{own, reported, tracked};

pub(crate) use extras::mentions_for;
pub use handover::{handover_channel, HANDOVER};
pub use observe::Observed;
pub use plan::{plan_channel, PLAN};

/// What a check-in's prompt starts with: the person never typed it, so the
/// DM's history leaves it out.
pub const CHECK_IN: &str = crate::desk_surface::CHECK_IN;

/// Hand-offs between agents allowed from one thing that happened, as in
/// rooms.
pub const MAX_HOPS: i16 = workforce_desk::rooms::MAX_HOPS;
/// Messages the overseer may send other agents before the person speaks
/// again, as in rooms.
pub const TURN_BUDGET: usize = workforce_desk::rooms::TURN_BUDGET as usize;

/// How often the watcher looks, how long it gathers what happened into one
/// wake-up, how long a "minute" of `[oversight.wake]` is, and how long a
/// boss conversation's turn waits for the person's own turn in the DM to
/// end, and the longest a boss's notices turn runs before it is cut off
/// (shorter in tests).
#[derive(Debug, Clone, Copy)]
pub struct Timing {
    pub tick: Duration,
    pub coalesce: Duration,
    pub minute: Duration,
    pub free_within: Duration,
    pub turn: Duration,
    /// How long main's turn runs before it is told, once, to hand what is
    /// left to a helper.
    pub front_soft: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            tick: Duration::from_secs(30),
            coalesce: Duration::from_secs(60),
            minute: Duration::from_secs(60),
            free_within: Duration::from_secs(10 * 60),
            turn: Duration::from_secs(30 * 60),
            front_soft: crate::boss::front::FRONT_SOFT,
        }
    }
}

/// What each boss last told each session, in normalised words: when, and
/// the session's last reply then (a new one since is the session moving on).
type ToldLines = HashMap<(String, uuid::Uuid), Vec<ToldLine>>;

/// One instruction a boss told a session on its line.
#[derive(Debug, Clone)]
struct ToldLine {
    text: String,
    at: DateTime<Utc>,
    reply: Option<String>,
}

/// A turn an agent is running now.
#[derive(Debug, Clone)]
struct Running {
    agent_id: String,
    task: Option<String>,
    detail: Option<String>,
    since: DateTime<Utc>,
    last_activity: DateTime<Utc>,
}

pub struct CrewHub {
    me: Weak<CrewHub>,
    state: Arc<GatewayState>,
    desk: Desk,
    timing: Timing,
    /// Agents' turns running now, by session.
    running: Mutex<HashMap<String, Running>>,
    /// The hop count a turn about to start in a session carries.
    hops: Mutex<HashMap<String, i16>>,
    /// The hop of the wake-up each overseer is answering, while it is, by
    /// its agent.
    wake_hop: Mutex<HashMap<String, i16>>,
    /// The sessions whose boss, still an agent here, has read as no
    /// overseer on every look since: how many looks, and since when. One is
    /// let go only once that has lasted ([`work::LET_GO_AFTER_LOOKS`]), never
    /// on a config that failed to read once.
    unbossed: Mutex<HashMap<uuid::Uuid, (u32, std::time::Instant)>>,
    /// How many uplinks carry each remote boss's links now, by its
    /// `<hub>/<agent>`.
    remote_up: Mutex<HashMap<String, usize>>,
    /// Where each remote boss's decisions at Act fully go up to its own
    /// hub, by its `<hub>/<agent>` and group ([`remote_decide`]).
    deciders: remote_decide::Deciders,
    /// Decisions of bosses being done from the decide loop, by boss.
    served_deciding: Mutex<HashMap<String, usize>>,
    /// How many times in a row each request's decision call failed, while
    /// it is decided again ([`decide`]).
    undecided: Mutex<HashMap<uuid::Uuid, u32>>,
    /// The bosses whose decision calls kept failing, until one goes
    /// through: what they are asked meanwhile isn't decided again
    /// ([`decide`]).
    cant_decide: Mutex<HashSet<String>>,
    /// Each boss's own turns failed in a row, why the last did, and when
    /// ([`down`]).
    turns_failing: Mutex<HashMap<String, (u32, String, std::time::Instant)>>,
    /// Each plan's turns failed in a row at Act fully, tried again.
    plan_turns_failed: Mutex<HashMap<uuid::Uuid, u32>>,
    /// The waits an Act fully boss was woken for, by their key: how often,
    /// and when last ([`waiting`]).
    waits_woken: Mutex<HashMap<String, (u32, chrono::DateTime<chrono::Utc>)>>,
    /// Held shared by each decision kept, from its time to its row being
    /// written; taken whole by an update before it reads decisions up to a
    /// time ([`decisions::Kept`]).
    keeping: decisions::Kept,
    /// On a machine, the decisions of bosses relayed from the home, and
    /// when the home last held each at Act fully ([`relayed_decide`]).
    relayed: Mutex<relayed_decide::Outbox>,
    /// On a machine: its relayed bosses' homes' takes of their work.
    work_homes: Mutex<relayed_work::Homes>,
    /// What the bosses that run as one conversation hear, once the hub
    /// opened their store ([`crate::boss::notices`]).
    conversation_notices: std::sync::OnceLock<Arc<crate::boss::notices::DeskNotices>>,
    /// The plan limit and budget of the bosses that run as one
    /// conversation, once the hub opened their store ([`crate::boss::limit`]).
    conversation_limits: std::sync::OnceLock<Arc<crate::boss::limit::Limits>>,
    /// On the Mac: its bosses' work on machines.
    work_away: Mutex<relayed_work::Away>,
    /// When the overseer's turns in its DM started, by session.
    manager_turns: Mutex<HashMap<String, DateTime<Utc>>>,
    /// The DM sessions of other agents whose reply is being written, with
    /// how many turns run there: what they would post on their own (what
    /// monitors saw) waits for them.
    dm_turns: Mutex<HashMap<String, usize>>,
    /// Pending approvals a wake-up listed, by the overseer's DM session.
    listed: Mutex<HashMap<String, Vec<workforce_desk::crew::MentionedApproval>>>,
    /// When the overseer messaged other agents since the person last spoke.
    sent: Mutex<Vec<DateTime<Utc>>>,
    /// Each agent's `[oversight]` as last read.
    reads: OversightReads,
    /// The real money each overseer acting fully has spent today, in
    /// dollars, by agent, as last read ([`Self::read_spent_today`]): what
    /// keys paid for, never the person's plans. Act fully holds only under
    /// its budget, and not before this is read.
    spent_today: Mutex<HashMap<String, f64>>,
    /// Since when each boss conversation's marked words wait for their lines
    /// ([`left_words`]).
    words_wait: Mutex<HashMap<uuid::Uuid, std::time::Instant>>,
    /// Which read of today's spend each of [`Self::spent_today`] is from.
    spent_order: Mutex<SpentOrder>,
    /// What a test says an overseer spent today, kept over each read.
    #[cfg(test)]
    spent_pinned: Mutex<HashMap<String, f64>>,
    /// The reads of reviews a test holds ([`Self::hold_read`]).
    #[cfg(test)]
    read_gates: Mutex<HashMap<(uuid::Uuid, review::ReadAt), review::ReadGate>>,
    /// What each machine last said each boss's sessions there spent today
    /// ([`shared_budget`]): one Act fully budget across them all.
    machine_spent: Mutex<shared_budget::Machines>,
    /// The overseers the tools were last set up for, by agent: each one's
    /// scope, level and runtime.
    tooled: Mutex<HashMap<String, (Scope, Level, Runtime)>>,
    /// Ask the sync loop to look again now (a config was saved).
    poke: tokio::sync::Notify,
    /// How many syncs have run ([`Self::tooled`]).
    synced: tokio::sync::watch::Sender<u64>,
    /// How many times notices for bosses on other hubs were kept
    /// ([`crate::boss::notices`]): their uplinks send them.
    outboxed: tokio::sync::watch::Sender<u64>,
    /// The plain turn ends its Act fully boss's fast call handed to its
    /// full turn (`idle`), by session and prompt count: the work turn and
    /// check-in paths take them as any other turn's end ([`Self::rework`]).
    to_work: Mutex<std::collections::HashSet<(uuid::Uuid, u64)>>,
    /// Those turn ends, said again to the loops that wake a full turn.
    rework: tokio::sync::broadcast::Sender<workforce_desk::crew::Event>,
    /// The turn ends handed to the full turn because the fast call's next
    /// step was refused for what the boss can fix, by session (`idle`).
    refused_steps: Mutex<HashMap<uuid::Uuid, idle::Handed>>,
    /// The words of sessions' questions on Desk's line the overseer may
    /// answer, by message: an answer is gated by what was asked as well as
    /// by what it says. One not known here is the person's.
    questions: Mutex<HashMap<uuid::Uuid, String>>,
    /// How many decisions (and suggestions) each boss made, by the session
    /// they were about: a line or work turn that moved none let it wait.
    acted: Mutex<HashMap<(String, Option<uuid::Uuid>), u64>>,
    /// The ends of line and work turns, by boss, channel and the turn's
    /// number among those begun, until their caller knows whether the turn
    /// did anything ([`Self::turn_end_said`]).
    quiet_ends: Mutex<HashMap<(String, String, u64), observe::HeldEnd>>,
    /// How many line and work turns have begun.
    turns_begun: std::sync::atomic::AtomicU64,
    /// When each boss last asked the person with `crew.ask_person`: its
    /// turn's reply then isn't also kept as a question of its own.
    asked_person: Mutex<HashMap<String, DateTime<Utc>>>,
    /// The asks at Act fully already checked against the person's own
    /// instructions, by boss and matter, and when, while the bosses' store
    /// can't keep them for every replica.
    asks_checked: Mutex<HashMap<String, DateTime<Utc>>>,
    /// The boss turns, by key, that gave a session an instruction having
    /// read outside content, and what they had read: their instructions in
    /// the live picture carry it (`picture_parts`).
    armed_instructions: Mutex<HashMap<String, String>>,
    /// The sessions boss turns acted on lately (started, told, handed
    /// work), by the turn's session id, and when: what a DM turn did for
    /// the person's order. Another turn's acts are never its own.
    turn_acts: Mutex<Vec<(String, DateTime<Utc>, uuid::Uuid)>>,
    /// The person's messages each boss DM turn is answering, by session.
    person_turns: Mutex<HashMap<String, String>>,
    /// The DM sessions running a message another overseer sent on: not
    /// the person's, so never their order.
    relayed_turns: Mutex<std::collections::HashSet<String>>,
    /// The turns running on words from the person's phone.
    phone_turns: Arc<deliver::PhoneTurns>,
    /// What the person said from a phone that waits on each boss's DM.
    phone_lines: phone_said::PhoneLines,
    /// The turns running of bosses that run as one conversation.
    boss_turns: Arc<phone_words::BossTurns>,
    /// What each boss last told each session on its line, in plain form,
    /// and when: the same instruction again soon after isn't sent twice.
    told_lines: Mutex<ToldLines>,
    /// Each running boss turn's basis in the picture (`picture`).
    turn_bases: Mutex<picture::Bases>,
    /// One lane per session, for what bosses send it (`picture`).
    lanes: Mutex<picture::Lanes>,
    /// Turns told their picture moved: the newest row each was told.
    redecided: Mutex<picture::Redecided>,
    /// Who writes the updates' paragraphs; none: plainly.
    update_writer: Mutex<Option<Arc<dyn updates::UpdateWriter>>>,
    /// How long the writer may take over one update
    /// ([`updates::WRITE_WITHIN`], shorter in tests).
    update_write_within: Mutex<Duration>,
    /// How often an update was waited for, held ([`Self::update_waits`]).
    #[cfg(test)]
    update_waits: std::sync::atomic::AtomicUsize,
    /// The bosses the person asked for a roundup now ("Roundup now").
    roundup_asked: Mutex<std::collections::HashSet<String>>,
    /// When each boss's full turn was last handed a stall of a session's
    /// that nobody moved ([`stalls`]): not handed again within the hour.
    stalls_handed: Mutex<HashMap<(String, uuid::Uuid), DateTime<Utc>>>,
    /// Each boss's news of Desk's own ([`news`]).
    news: Mutex<HashMap<String, news::News>>,
    /// The bosses whose update is being looked at now.
    updating: Mutex<std::collections::HashSet<String>>,
    /// The bosses whose update waits for a check-in of its own.
    handing: Mutex<std::collections::HashSet<String>>,
    /// Woken as a boss's update, or its check-in, is let go
    /// (`updates::Hold`).
    updated: tokio::sync::Notify,
    /// The suggestions each boss's quiet check-ins made, and when, for its
    /// next update to show.
    quiet_made:
        Mutex<HashMap<String, Vec<(DateTime<Utc>, workforce_desk::crew::MentionedSuggestion)>>>,
    /// What the closer of finished sessions keeps between looks
    /// ([`closing`]).
    closing: Mutex<closing::Closing>,
    /// What is known of the sessions' pull requests on GitHub
    /// ([`github_seen`]).
    github_seen: Mutex<github_seen::GithubSeen>,
    /// The sessions' folders as git last read them for a glance
    /// ([`inside`]), by folder.
    workspaces: Mutex<HashMap<String, (workspace::Workspace, std::time::Instant)>>,
    /// What is known inside the sessions on the person's machines
    /// ([`inside`]).
    machine_sight: Mutex<inside::MachineSight>,
    /// The assignments this hub is sending now ([`assignments::Sending`]).
    sending: assignments::Sending,
    /// How long a finished session rests before it is closed
    /// ([`closing::SETTLE`]; a test's own).
    close_settle: Mutex<chrono::Duration>,
    /// Held while the finished sessions are looked at.
    closing_now: tokio::sync::Mutex<()>,
    /// The person typing in each boss's DM, by its agent: what it would
    /// post waits for a pause.
    dm_typing: Mutex<HashMap<String, workforce_desk::away::Typing>>,
    /// What Desk last said of the person: its window attended, and which
    /// DM is on screen.
    presence: Mutex<Option<workforce_desk::away::Presence>>,
    /// When the person last had each boss's DM on screen, as Desk said.
    on_screen: Mutex<HashMap<String, DateTime<Utc>>>,
    /// Wakes the updates' look at once: the person paused typing, came
    /// back, or wrote.
    update_poke: tokio::sync::Notify,
    /// Wakes what waits on the person's typing: they sent.
    typing_done: tokio::sync::Notify,
    /// How far the person read each boss's DM, for a test whose sessions
    /// keep no read points.
    #[cfg(test)]
    test_reads: Mutex<HashMap<String, DateTime<Utc>>>,
    /// The work turns each overseer spent on its sessions' turn ends, by
    /// its agent.
    work: Mutex<HashMap<String, work::WorkRun>>,
    /// Held while the overseer starts a session: counting its busy
    /// sessions and starting one more are one step.
    starting: tokio::sync::Mutex<()>,
    /// The start on a machine last looked for there
    /// ([`Self::retry_machine_starts`]): the next pass takes the one after.
    looked_for: Mutex<Option<(chrono::DateTime<chrono::Utc>, uuid::Uuid)>>,
    /// The plan tickets whose session failed to start: each is tried again
    /// after a wait that doubles.
    plan_failed: Mutex<HashMap<uuid::Uuid, plan::Failed>>,
    /// One write of [`Self::plan_failed`] at a time, so an older one never
    /// lands last.
    plan_failed_kept: tokio::sync::Mutex<()>,
    /// What the plan watchdog did, once each ([`plan_watch`]).
    plan_watch: Mutex<plan_watch::Watch>,
    /// What the goal checks keep between looks ([`goal_check`]).
    goal_checks: Mutex<goal_check::GoalChecks>,
    /// Finished runs' jobs as GitHub said them, for goals' CI parts.
    jobs_read: measure::JobsRead,
    /// What failed to start, for its plan's next turn.
    plan_failures: Mutex<Vec<(uuid::Uuid, String)>>,
    /// What the plan guard last said of each boss's own wake, by boss
    /// ([`plan_limit`]).
    limits: Mutex<plan_limit::Noted>,
    /// What its boss is told of how a ticket started, when it isn't as
    /// asked ([`workforce_desk::Started::note`]), for its plan's next turn.
    plan_notes: Mutex<Vec<(uuid::Uuid, String)>>,
    /// The plan tickets waiting on something under way (a clone, their
    /// plan's grant on a machine) to start ([`plan::Waiting`]).
    plan_waiting: Mutex<HashMap<uuid::Uuid, plan::Waiting>>,
    /// The running plans of a conversing boss the runner leaves to it, as
    /// this hub told their bosses.
    plans_left: Mutex<std::collections::HashSet<uuid::Uuid>>,
    /// The plans' grants this hub last said machines should hold.
    plan_grants_said: Mutex<machine_grants::PlanGrants>,
    /// Plans' sessions on the person's machines, as last read there, by
    /// `<machine>/<id>`; and when each machine was last read.
    machine_seen: Mutex<HashMap<String, plan::MachineSeen>>,
    /// The machines each running plan of a boss of no group has tickets
    /// still to start on, by machine and plan, as last read.
    machine_plans: Mutex<std::collections::BTreeMap<(String, uuid::Uuid), plan::MachinePlan>>,
    /// Whether the plans' machine sessions were read since the hub started:
    /// until then no plan grant is said ([`machine_grants`]).
    plans_watched: std::sync::atomic::AtomicBool,
    /// How many passes read the plans' machine sessions.
    #[cfg(test)]
    plans_passes: std::sync::atomic::AtomicU64,
    /// Held by a test to keep the decide loop from looking at anything.
    #[cfg(test)]
    decide_gate: tokio::sync::Mutex<()>,
    /// How many of the boss's turns at a dialog have ended.
    #[cfg(test)]
    dialogs_ended: std::sync::atomic::AtomicUsize,
    /// Whether the items loop ended, stopped: no look of its own at the
    /// items, nor any popup it settles, comes after.
    #[cfg(test)]
    items_looped: std::sync::atomic::AtomicBool,
    /// Since when Desk has asked for machines' Ungrouped grants, and when
    /// it last did: it carries them.
    ungrouped_asked: Mutex<Option<machine_grants::Asked>>,
    /// Since when, and over how many of Desk's asks, there has been no
    /// main overseer here.
    main_missing: Mutex<Option<machine_grants::MainMissing>>,
    /// Each of the person's machines' open sessions, as Desk there last
    /// listed them, and when: what the sidebar shows of it
    /// ([`machine_grants`]).
    machine_known: Mutex<HashMap<String, machine_grants::Listed>>,
    /// The machines reached but unread, while they are: since when, and
    /// whether that was said.
    unread_since: Mutex<HashMap<String, (std::time::Instant, bool)>>,
    machine_read: Mutex<HashMap<String, std::time::Instant>>,
    /// What the store holds of each relayed boss's home having said Act
    /// fully is off ([`relayed_decide`]), once read or written; held while
    /// either is done.
    relayed_off_kept: tokio::sync::Mutex<HashMap<(String, String), relayed_decide::KeptOff>>,
    /// When each machine last answered a call, of any kind, that wasn't
    /// refused: Desk's native side refuses those it couldn't send.
    machine_reached: Mutex<HashMap<String, std::time::Instant>>,
    /// Each machine's plan reads that failed in a row.
    machine_down: Mutex<HashMap<String, u32>>,
    /// Sessions a start's work was given to, held from other starts until
    /// [`actions::REUSE_CLAIM`] has passed.
    reuse_claims: Mutex<HashMap<uuid::Uuid, std::time::Instant>>,
    /// Calls for the person's machines, waiting for Desk's native side
    /// ([`relay`]), and who waits for each answer: while Desk hasn't asked
    /// lately, nothing is queued and a machine is said not reached at once.
    relay: relay::Relays,
    /// When Desk's native side last reached this hub.
    pub(crate) native: Arc<relay::NativeSeen>,
    /// How long a relayed call waits for its machine's answer.
    relay_wait: Mutex<Duration>,
    /// Each boss's mind: its own deciding, one stretch at a time
    /// ([`mind`]).
    minds: mind::Minds,
    /// Each boss's standing verdicts on its sessions ([`standing`]).
    standings: standing::Standings,
    /// Each oversight conversation's notices at Act fully, by boss and
    /// person ([`orchestrator`]).
    notices: orchestrator::Notices,
    /// The ended watches told to a conversation and not yet marked told
    /// ([`watches`]): told once, until a turn has them.
    watches_in_flight: Mutex<std::collections::HashSet<uuid::Uuid>>,
    /// What each watch's last read said as it ended, for its notice.
    watch_reads: Mutex<HashMap<uuid::Uuid, Option<serde_json::Value>>>,
    /// Notices handed back to the wake loop when their boss no longer runs
    /// on them, or news the person's own turn kept back
    /// ([`CrewHub::wake_on_its_own`]), and its end of that, taken once it
    /// starts.
    #[allow(clippy::type_complexity)]
    wake_back: (
        tokio::sync::mpsc::UnboundedSender<(String, Vec<watcher::Trigger>)>,
        Mutex<Option<tokio::sync::mpsc::UnboundedReceiver<(String, Vec<watcher::Trigger>)>>>,
    ),
    /// A test's own: its boss judges turn ends with the focused call, as a
    /// boss the loop doesn't run for does.
    #[cfg(test)]
    focused_turn_ends: std::sync::atomic::AtomicBool,
    /// The day the person was offered a card to raise the day's spent
    /// metered cheap calls ([`own_settings`]).
    notes_offered: Mutex<Option<chrono::NaiveDate>>,
    /// When the day's metered cheap calls were last looked at for that.
    notes_looked: Mutex<Option<std::time::Instant>>,
}

static CREWS: Mutex<Vec<Weak<CrewHub>>> = Mutex::new(Vec::new());

/// Whether a crew runs for the hub `state` serves: only a `[desk]` hub starts one.
#[cfg(feature = "test-support")]
pub fn runs_for(state: &Arc<GatewayState>) -> bool {
    for_state(state).is_some()
}

/// `make`'s future, made and boxed in a frame of its own: a debug build
/// gives every future built inline a stack slot of its own size in its
/// caller's frame, and a crew action's is awaited deep in a turn, and
/// again when an action hands on to another.
fn apart<'a, F, T>(make: impl FnOnce() -> F) -> futures::future::BoxFuture<'a, T>
where
    F: std::future::Future<Output = T> + Send + 'a,
{
    Box::pin(make())
}

/// The crew `service` belongs to, if the desk is on for its hub.
pub(crate) fn for_service(service: &AgentService) -> Option<Arc<CrewHub>> {
    CREWS.lock().iter().filter_map(Weak::upgrade).find(|c| {
        c.state
            .registry
            .get(service.agent_id.as_str())
            .is_some_and(|s| std::ptr::eq(Arc::as_ptr(&s), service))
    })
}

/// The crew of the hub whose agents are `registry`'s, if the desk is on
/// for it.
pub(crate) fn for_registry(
    registry: &crate::agent_registry::AgentRegistry,
) -> Option<Arc<CrewHub>> {
    CREWS
        .lock()
        .iter()
        .filter_map(Weak::upgrade)
        .find(|c| std::ptr::eq(Arc::as_ptr(&c.state.registry), registry))
}

/// The crew of the hub `service`'s agent is on, and the agent as that hub
/// serves it now: found by its id and workspace, so a service swapped since
/// (a reload) or held from before is still found.
pub(crate) fn for_agent(service: &AgentService) -> Option<(Arc<CrewHub>, Arc<AgentService>)> {
    CREWS.lock().iter().filter_map(Weak::upgrade).find_map(|c| {
        let now = c.state.registry.get(service.agent_id.as_str())?;
        (now.workspace == service.workspace).then_some((c, now))
    })
}

/// What a turn of `service`'s in its Desk DM is told of how much it may do
/// on its own ([`CrewHub::dm_oversight`]); `None` for an agent that doesn't
/// oversee.
#[cfg(test)]
pub(crate) fn dm_oversight_hint(service: &AgentService) -> Option<String> {
    let crew = for_service(service)?;
    let (service, o) = crew.overseer_named(service.agent_id.as_str())?;
    Some(crew.dm_oversight(service.agent_id.as_str(), &o))
}

/// Puts what `service`'s own check-in found into its Desk DM, when Desk
/// is on for its hub. Whether it was delivered.
pub(crate) async fn heartbeat_found(service: &Arc<AgentService>, found: &str) -> bool {
    match for_service(service) {
        Some(crew) => crew.heartbeat_found(service, found).await,
        None => false,
    }
}

/// The crew of the hub `state` serves.
pub(crate) fn for_state(state: &Arc<GatewayState>) -> Option<Arc<CrewHub>> {
    CREWS
        .lock()
        .iter()
        .filter_map(Weak::upgrade)
        .find(|c| Arc::ptr_eq(&c.state, state))
}

/// Every crew running in this process.
fn crews() -> Vec<Arc<CrewHub>> {
    CREWS.lock().iter().filter_map(Weak::upgrade).collect()
}

/// The crew whose bosses keep their conversations in `store`, if the desk
/// is on for its hub.
pub(crate) fn for_bosses(store: &Arc<dyn crate::boss::BossStore>) -> Option<Arc<CrewHub>> {
    CREWS
        .lock()
        .iter()
        .filter_map(Weak::upgrade)
        .find(|c| c.bosses().is_some_and(|b| Arc::ptr_eq(&b.store, store)))
}

/// The crew of the hub `state` is, by reference.
pub(crate) fn for_state_ref(state: &GatewayState) -> Option<Arc<CrewHub>> {
    CREWS
        .lock()
        .iter()
        .filter_map(Weak::upgrade)
        .find(|c| std::ptr::eq(Arc::as_ptr(&c.state), state))
}

/// Whether `agent`'s person's Needs you list carries what waits on them
/// from agents: a line that asks is then quiet, its item's popup being the
/// one alert.
pub(crate) async fn carried(agent: &AgentService) -> bool {
    match for_agent(agent) {
        Some((crew, _)) => crew.carries_approvals().await,
        None => false,
    }
}

/// Whether a sync of the crews' approval items is on its way.
static APPROVALS_MOVED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Approvals moved on this hub (a request asked, joined or decided): every
/// crew's approval items are synced with them at once, one sync for any
/// number of moves meanwhile.
pub(crate) fn approvals_moved() {
    use std::sync::atomic::Ordering;
    if APPROVALS_MOVED.swap(true, Ordering::SeqCst) {
        return;
    }
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        APPROVALS_MOVED.store(false, Ordering::SeqCst);
        return;
    };
    runtime.spawn(async {
        APPROVALS_MOVED.store(false, Ordering::SeqCst);
        let crews: Vec<Arc<CrewHub>> = CREWS.lock().iter().filter_map(Weak::upgrade).collect();
        for crew in crews {
            crew.sync_approvals().await;
        }
    });
}

/// The person's follow-up, steered into a boss's running DM turn: in the
/// picture as their words to it, so any other turn of its decided before
/// them is decided again.
pub(crate) fn person_followed_up(service: &AgentService, words: &str) {
    if words.starts_with(CHECK_IN) {
        return;
    }
    if let Some(crew) = for_service(service) {
        if crew.overseer_named(service.agent_id.as_str()).is_some() {
            crew.picture_person_told(service.agent_id.as_str(), words);
        }
    }
}

/// Why a Desk room turn for `service` mustn't run: the room is one whose
/// group's boundary keeps it out now (a boss moved away from it, or an
/// agent that left), whatever the Desk app sent. `None` off a room, or
/// without a crew.
pub(crate) async fn room_turn_refused(
    service: &AgentService,
    place: &workforce_common::channels::desk::DeskPlace,
) -> Option<String> {
    use workforce_common::channels::desk::DeskPlace;
    let crew = for_service(service)?;
    let room = match place {
        DeskPlace::Room { room, .. } => *room,
        // An older Desk names a room by its slug (or id): the same room.
        DeskPlace::LegacyRoom { slug } => crew.desk.room_named(slug).await?,
        _ => return None,
    };
    match crew
        .desk
        .agent_reaches_room(room, service.agent_id.as_str())
        .await
    {
        true => None,
        false => {
            Some("This agent isn't in that room's group now, so it can't answer there.".into())
        }
    }
}

/// Tells `service`'s crew a config was saved, so a new overseer gets its
/// tools and summaries at once, and Desk knows its scope as it is now.
pub(crate) fn config_saved(service: &AgentService) {
    if let Some(crew) = for_service(service) {
        crew.reads.forget(service.agent_id.as_str());
        crew.overseers();
        crew.poke.notify_one();
    }
}

/// `service`'s `[sentinel] asks` was saved: Desk's sessions it runs
/// follow it at once.
pub(crate) fn asks_changed(service: &AgentService) {
    if let Some(crew) = for_service(service) {
        crew.desk.asks_changed();
    }
}

/// Why `body`'s `[oversight]` can't be saved for `service` over `before`,
/// when the desk is on for its hub: the group it oversees must be one of
/// the sidebar's, and only a person changes who oversees what: never the
/// agent itself (`agent_tool`).
pub(crate) fn oversight_refused(
    service: &AgentService,
    before: Option<&str>,
    body: &str,
    via: &str,
) -> Option<String> {
    let oversight = |b: Option<&str>| {
        b.and_then(|b| toml::from_str::<toml::Table>(b).ok())
            .and_then(|t| t.get("oversight").cloned())
    };
    if via == "agent_tool" && oversight(before) != oversight(Some(body)) {
        return Some("Who oversees what is the person's to set, in Desk.".to_string());
    }
    let crew = for_service(service)?;
    match crate::agent_config_write::overseen(body)? {
        Scope::Group(g) if !crew.desk.is_group(&g) => {
            Some(workforce_common::oversight::NOT_A_GROUP.to_string())
        }
        _ => None,
    }
}

/// After the person saved `body` for `service` over `before`: a group it
/// no longer names, that no agent names now, has its boss taken off, and
/// the main overseer sees it from now on.
pub(crate) async fn oversight_saved(service: &AgentService, before: Option<&str>, body: &str) {
    let Some(crew) = for_service(service) else {
        return;
    };
    let Some(was) = before.and_then(group_named_in) else {
        return;
    };
    if group_named_in(body).as_deref() == Some(was.as_str()) {
        return;
    }
    let still = crew.named_on_disk(Some(&service.workspace)).contains(&was);
    if !still {
        crew.desk.unbound_group(&was).await;
    }
}

/// Closes the group `body` makes `service` the boss of, before it is
/// written, when it wasn't closed: that group, to be opened again by
/// [`not_closed`] if the write doesn't happen.
pub(crate) fn closing(service: &AgentService, body: &str) -> Option<String> {
    let crew = for_service(service)?;
    match crate::agent_config_write::overseen(body)? {
        Scope::Group(g) if crew.desk.bound_groups_now([g.clone()]) => Some(g),
        _ => None,
    }
}

/// The write [`closing`] closed `group` for didn't happen: opened again,
/// past and all, unless a config names it.
pub(crate) async fn not_closed(service: &AgentService, group: &str) {
    if let Some(crew) = for_service(service) {
        if !crew.named_on_disk(None).iter().any(|g| g == group) {
            crew.desk.forget_bound(group).await;
        }
    }
}

/// Keeps a group [`closing`] closed, now its boss's config is written.
pub(crate) async fn keep_closed(service: &AgentService) {
    if let Some(crew) = for_service(service) {
        crew.desk.keep_boundaries().await;
    }
}

/// Whether the overseer `caller`, when it is one, may change or delete the
/// agent `target`: only an agent of its own scope that oversees nothing.
pub(crate) fn boss_may_change(caller: &str, target: &str) -> Result<(), String> {
    let crew = CREWS
        .lock()
        .iter()
        .filter_map(Weak::upgrade)
        .find(|c| c.state.registry.get(caller).is_some());
    match crew {
        Some(crew) => crew.boss_may_change(caller, target),
        None => Ok(()),
    }
}

impl CrewHub {
    /// [`boss_may_change`], on this crew's hub.
    pub(crate) fn boss_may_change(&self, caller: &str, target: &str) -> Result<(), String> {
        let Some((_, o)) = self.overseer_named(caller) else {
            return Ok(());
        };
        if caller == target {
            return Ok(());
        }
        let seen = self.desk.seen_by(&o.scope);
        let other_boss = self.overseer_named(target).is_some()
            || named_group(
                &self
                    .state
                    .registry
                    .get(target)
                    .map(|s| s.workspace.clone())
                    .unwrap_or_default(),
            )
            .is_some();
        if other_boss || !self.agent_in(target, &seen) {
            return Err(self.not_ours(&o.scope));
        }
        Ok(())
    }
}

/// `service`'s settings as they are run: while any group has a boss of its
/// own, an overseer recalls only its own memories, so no other agent's
/// shared ones reach a client's boss or the main overseer.
pub(crate) fn recall_kept_apart(
    service: &AgentService,
    mut next: crate::hub_core::resolved_config::ResolvedConfig,
) -> crate::hub_core::resolved_config::ResolvedConfig {
    let Some(crew) = for_service(service) else {
        return next;
    };
    if crew.oversight_of(service).enabled && !crew.desk.bossed().is_empty() {
        next.memory.agent_recall_scope = workforce_common::settings::AgentRecallScope::Isolated;
    }
    next
}

/// What `service` is shown as in Desk: its own name, never its id; one
/// with none is "Boss" when it oversees the crew, else "Agent".
pub(crate) fn name_of(service: &AgentService) -> String {
    let id = service.agent_id.as_str();
    let name = service.display_name();
    let unnamed = name
        .as_deref()
        .is_none_or(|n| n.trim().is_empty() || n == id);
    let boss = unnamed
        && AgentWorkspaceConfig::load(&service.workspace)
            .ok()
            .flatten()
            .and_then(|c| c.oversight().ok())
            .is_some_and(|o| o.enabled);
    workforce_desk::crew::shown_name(id, name.as_deref(), boss)
}

/// The group `workspace`'s config.toml names in `[oversight] group`, read as
/// leniently as can be: off, broken or not, it says a group has a boss.
pub(crate) fn named_group(workspace: &Path) -> Option<String> {
    let path = workspace.join(workforce_common::config_files::WORKSPACE_CONFIG);
    let body = workforce_common::config_files::read(&path).ok().flatten()?;
    group_named_in(&body)
}

/// The group `body` names in `[oversight] group`, however the rest reads.
pub(crate) fn group_named_in(body: &str) -> Option<String> {
    let doc: toml::Table = toml::from_str(body).ok()?;
    let g = doc.get("oversight")?.get("group")?.as_str()?.trim();
    (!g.is_empty() && g != workforce_desk::UNGROUPED).then(|| g.to_string())
}

/// Whether Act fully is in force for `o`, having spent `spent` dollars of
/// real money today in its scope (`None`: not read), or why not in plain
/// words.
pub(crate) fn fully_given(
    o: &Oversight,
    spent: Option<f64>,
) -> Result<&workforce_common::oversight::Full, String> {
    let full = o.fully().map_err(|why| {
        why.unwrap_or("It acts within Desk: Act fully isn't chosen.")
            .to_string()
    })?;
    // Anywhere with no budget set, nothing it spends holds it.
    let Some(budget) = full.budget_usd_per_day() else {
        return Ok(full);
    };
    match spent {
        None => Err(FULL_SPEND_UNREAD.into()),
        Some(spent) if spent >= budget => Err(full_spent_why(spent, budget)),
        Some(_) => Ok(full),
    }
}

/// How long a boss's turn waits for a sync to set its tools before it goes
/// on without them.
const SYNC_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

/// Why Act fully isn't in force for a moment, at a start: today's spend
/// isn't read yet.
pub(crate) const FULL_SPEND_UNREAD: &str =
    "Act fully waits until today's spend is read, so it acts within Desk for now.";

/// [`fully_given`] for the overseer `agent`: a boss served from a grant
/// acts fully only under a daily budget its grant gives; this hub's own
/// may leave it blank.
pub(crate) fn fully_for<'o>(
    agent: &str,
    o: &'o Oversight,
    spent: Option<f64>,
) -> Result<&'o workforce_common::oversight::Full, String> {
    if workforce_desk::grant::is_served(agent)
        && o.level == Level::Full
        && o.full.budget_cents_per_day.is_none()
    {
        return Err(workforce_common::oversight::FULL_NO_BUDGET.to_string());
    }
    fully_given(o, spent)
}

/// Why Act fully stopped, its budget spent: what it counts, what stopped,
/// and what the person can do.
pub(crate) fn full_spent_why(spent: f64, budget: f64) -> String {
    format!(
        "Act fully's daily budget is spent: ${spent:.2} of ${budget:.2} in real money today (calls paid by an API key, Bedrock or Vertex, in this scope; Claude and ChatGPT plans aren't counted). So it stopped merging, tagging, releasing and running workflows on its own, and acts within Desk until tomorrow, or until the person raises or clears the budget in its Desk settings."
    )
}

/// Where today's count of Act fully's budget starts: midnight in the
/// person's time, or when they last cleared it, if that is later; never
/// after `now` (a time ahead of the clock would count nothing until then).
pub(crate) fn counted_from(
    midnight: DateTime<Utc>,
    now: DateTime<Utc>,
    full: &workforce_common::oversight::Full,
) -> DateTime<Utc> {
    cleared_today(midnight, now, full).unwrap_or(midnight)
}

/// Desk's judge of where a boss acts fully: one served from a grant
/// ([`CrewHub::served_full`]), and the hub's own as it starts a session
/// ([`CrewHub::unbound_now`]).
struct FullJudge(Weak<CrewHub>);

impl workforce_desk::charge::FullJudge for FullJudge {
    fn full_of(&self, boss: &str) -> Option<workforce_desk::charge::FullGrant> {
        self.0.upgrade()?.served_full(boss)
    }
    fn holds(&self, boss: &str, session: uuid::Uuid) -> bool {
        self.0
            .upgrade()
            .is_some_and(|c| c.served_grant_of(boss, session).is_some())
    }
    fn held_back(
        &self,
        boss: &str,
        session: uuid::Uuid,
    ) -> Option<workforce_desk::charge::HeldBack> {
        self.0.upgrade()?.held_back(boss, session)
    }
    // No crew (gone at shutdown, or between two): no opinion, so what the
    // hub last said stands.
    fn unbound_now(&self, boss: &str) -> bool {
        self.0.upgrade().is_none_or(|c| c.unbound_now(boss))
    }
    fn acts_on_its_own_now(&self, boss: &str) -> bool {
        self.0
            .upgrade()
            .is_some_and(|c| c.acts_on_its_own_now(boss))
    }
}

/// When the person cleared today's count, as it counts: today's, and
/// never after `now`.
fn cleared_today(
    midnight: DateTime<Utc>,
    now: DateTime<Utc>,
    full: &workforce_common::oversight::Full,
) -> Option<DateTime<Utc>> {
    full.budget_cleared_at
        .map(|c| c.min(now))
        .filter(|c| *c > midnight)
}

/// The order today's spend is read in: reads can overlap (the sync's and
/// the one after a decision), and one that began before a call was counted
/// may end after one that counted it. What a read found is kept only while
/// no read begun after it has been.
#[derive(Default)]
struct SpentOrder {
    /// How many reads have begun.
    begun: u64,
    /// The latest begun read kept of this hub's own overseers.
    own: u64,
    /// The latest begun read kept of each boss served from a grant.
    served: HashMap<String, u64>,
}

impl SpentOrder {
    /// A read begins: its place in the order. Taken before anything the
    /// read counts by.
    fn begin(&mut self) -> u64 {
        self.begun += 1;
        self.begun
    }

    /// Whether read `n`, of `last`'s, is the latest begun to end: `last`
    /// is it from now.
    fn latest(last: &mut u64, n: u64) -> bool {
        let latest = n > *last;
        if latest {
            *last = n;
        }
        latest
    }
}

/// One read of what this hub's own overseers spent today
/// ([`CrewHub::spent_read`]).
pub(crate) struct SpentRead {
    /// Its place in the [`SpentOrder`].
    n: u64,
    /// By agent; none for one that couldn't be read.
    spent: HashMap<String, f64>,
    /// What Desk shows of it, by agent.
    shown: HashMap<String, workforce_desk::floor::FullBudget>,
}

/// The `[oversight]` the config.toml in `workspace` says: off when there is
/// none, and why not when it is empty or can't be read as a config.
fn oversight_in(workspace: &Path) -> Result<Oversight, String> {
    match AgentWorkspaceConfig::load_with_text(workspace).map_err(|e| e.to_string())? {
        None => Ok(Oversight::default()),
        Some((_, text)) if text.trim().is_empty() => Err("it is empty".into()),
        Some((config, _)) => config.oversight(),
    }
}

fn mtime(workspace: &Path) -> Option<SystemTime> {
    std::fs::metadata(workspace.join(workforce_common::config_files::WORKSPACE_CONFIG))
        .and_then(|m| m.modified())
        .ok()
}

/// Each agent's `[oversight]`, by the config.toml mtime it was read at: one
/// that can't be read (empty, half-written, invalid) is never kept, and
/// what was last read stands until it can be.
#[derive(Default)]
pub(crate) struct OversightReads {
    read: Mutex<HashMap<String, (Option<SystemTime>, Oversight)>>,
    /// The config.toml mtime each agent's couldn't be read at, said once.
    unread: Mutex<HashMap<String, Option<SystemTime>>>,
}

impl OversightReads {
    /// `service`'s `[oversight]` as its config.toml says now; off when there
    /// is none.
    pub(crate) fn of(&self, service: &AgentService) -> Oversight {
        let at = mtime(&service.workspace);
        let id = service.agent_id.as_str().to_string();
        let kept = self.read.lock().get(&id).cloned();
        if let Some((_, o)) = kept.as_ref().filter(|(seen, _)| *seen == at) {
            return o.clone();
        }
        match oversight_in(&service.workspace) {
            Ok(o) => {
                self.unread.lock().remove(&id);
                self.read.lock().insert(id, (at, o.clone()));
                o
            }
            Err(why) => {
                if self.unread.lock().insert(id.clone(), at) != Some(at) {
                    tracing::warn!(agent = %id, %why, "an agent's config.toml can't be read; its oversight stays as last read");
                }
                kept.map(|(_, o)| o).unwrap_or_default()
            }
        }
    }

    /// Whether `agent`'s was ever read, so what [`Self::of`] says of it is
    /// what its config says, not that it couldn't be read.
    pub(crate) fn read(&self, agent: &str) -> bool {
        self.read.lock().contains_key(agent)
    }

    /// Reads `agent`'s again next time.
    pub(crate) fn forget(&self, agent: &str) {
        self.read.lock().remove(agent);
    }

    /// Reads every agent's again next time.
    pub(crate) fn forget_all(&self) {
        self.read.lock().clear();
    }
}

impl CrewHub {
    /// Starts the crew for the hub `state` serves: the overseer's tools and
    /// summaries kept in step with its config, and the watcher that wakes it.
    pub fn start(
        state: Arc<GatewayState>,
        desk: Desk,
        timing: Timing,
        cancel: CancellationToken,
    ) -> Arc<Self> {
        let crew = Arc::new_cyclic(|me| Self {
            me: me.clone(),
            state,
            desk,
            timing,
            running: Mutex::default(),
            hops: Mutex::default(),
            wake_hop: Mutex::default(),
            unbossed: Mutex::default(),
            remote_up: Mutex::default(),
            deciders: Mutex::default(),
            served_deciding: Mutex::default(),
            undecided: Mutex::default(),
            cant_decide: Mutex::default(),
            turns_failing: Mutex::default(),
            plan_turns_failed: Mutex::default(),
            waits_woken: Mutex::default(),
            keeping: decisions::Kept::default(),
            conversation_notices: std::sync::OnceLock::new(),
            conversation_limits: std::sync::OnceLock::new(),
            relayed: Mutex::default(),
            work_homes: Mutex::default(),
            work_away: Mutex::default(),
            manager_turns: Mutex::default(),
            dm_turns: Mutex::default(),
            listed: Mutex::default(),
            sent: Mutex::default(),
            reads: OversightReads::default(),
            spent_today: Mutex::default(),
            words_wait: Mutex::default(),
            spent_order: Mutex::default(),
            #[cfg(test)]
            spent_pinned: Mutex::default(),
            #[cfg(test)]
            read_gates: Mutex::default(),
            machine_spent: Mutex::default(),
            tooled: Mutex::default(),
            poke: tokio::sync::Notify::new(),
            synced: tokio::sync::watch::channel(0).0,
            outboxed: tokio::sync::watch::channel(0).0,
            to_work: Mutex::default(),
            rework: tokio::sync::broadcast::channel(64).0,
            refused_steps: Mutex::default(),
            questions: Mutex::default(),
            acted: Mutex::default(),
            quiet_ends: Mutex::default(),
            turns_begun: std::sync::atomic::AtomicU64::default(),
            asked_person: Mutex::default(),
            asks_checked: Mutex::default(),
            armed_instructions: Mutex::default(),
            turn_acts: Mutex::default(),
            person_turns: Mutex::default(),
            relayed_turns: Mutex::default(),
            phone_turns: Arc::default(),
            phone_lines: Mutex::default(),
            boss_turns: Arc::default(),
            told_lines: Mutex::default(),
            turn_bases: Mutex::default(),
            lanes: Mutex::default(),
            redecided: Mutex::default(),
            update_writer: Mutex::default(),
            update_write_within: Mutex::new(updates::WRITE_WITHIN),
            #[cfg(test)]
            update_waits: Default::default(),
            roundup_asked: Mutex::default(),
            stalls_handed: Mutex::default(),
            news: Mutex::default(),
            updating: Mutex::default(),
            handing: Mutex::default(),
            updated: tokio::sync::Notify::new(),
            quiet_made: Mutex::default(),
            closing: Mutex::default(),
            github_seen: Mutex::default(),
            workspaces: Mutex::default(),
            machine_sight: Mutex::default(),
            sending: assignments::Sending::default(),
            close_settle: Mutex::new(closing::SETTLE),
            closing_now: tokio::sync::Mutex::new(()),
            dm_typing: Mutex::default(),
            presence: Mutex::default(),
            on_screen: Mutex::default(),
            update_poke: tokio::sync::Notify::new(),
            typing_done: tokio::sync::Notify::new(),
            #[cfg(test)]
            test_reads: Mutex::default(),
            work: Mutex::default(),
            starting: tokio::sync::Mutex::new(()),
            looked_for: Mutex::default(),
            plan_failed: Mutex::default(),
            plan_failed_kept: tokio::sync::Mutex::default(),
            plan_watch: Mutex::default(),
            goal_checks: Mutex::default(),
            jobs_read: measure::JobsRead::default(),
            plan_failures: Mutex::default(),
            limits: Mutex::default(),
            plan_notes: Mutex::default(),
            plan_waiting: Mutex::default(),
            plans_left: Mutex::default(),
            plan_grants_said: Mutex::default(),
            machine_seen: Mutex::default(),
            machine_plans: Mutex::default(),
            plans_watched: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            plans_passes: std::sync::atomic::AtomicU64::new(0),
            #[cfg(test)]
            decide_gate: Default::default(),
            #[cfg(test)]
            dialogs_ended: Default::default(),
            #[cfg(test)]
            items_looped: std::sync::atomic::AtomicBool::new(false),
            ungrouped_asked: Mutex::default(),
            main_missing: Mutex::default(),
            machine_known: Mutex::default(),
            unread_since: Mutex::default(),
            machine_read: Mutex::default(),
            relayed_off_kept: tokio::sync::Mutex::default(),
            machine_reached: Mutex::default(),
            machine_down: Mutex::default(),
            reuse_claims: Mutex::default(),
            relay: relay::relays(),
            native: Arc::default(),
            relay_wait: Mutex::new(Duration::from_secs(30)),
            minds: mind::Minds::default(),
            standings: standing::Standings::default(),
            notices: orchestrator::Notices::default(),
            watches_in_flight: Mutex::default(),
            watch_reads: Mutex::default(),
            wake_back: {
                let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
                (tx, Mutex::new(Some(rx)))
            },
            #[cfg(test)]
            focused_turn_ends: std::sync::atomic::AtomicBool::new(false),
            notes_offered: Mutex::new(None),
            notes_looked: Mutex::new(None),
        });
        {
            let mut crews = CREWS.lock();
            crews.retain(|c| c.strong_count() > 0);
            crews.push(Arc::downgrade(&crew));
        }
        // Desk knows the bosses and the boundaries before any line is
        // answered: never one scope for a moment at start.
        crew.overseers();
        crew.desk
            .answer_lines_with(&(Arc::clone(&crew) as Arc<dyn Crew>));
        // Desk asks the crew, each time, where a boss acts fully: one
        // served from a grant by its grant as it is then, this hub's own as
        // a session starts by its settings as they are then.
        crew.desk
            .judge_full_with(Arc::new(FullJudge(Arc::downgrade(&crew))));
        // The bosses' picture, as Postgres kept it: numbering goes on.
        let desk = crew.desk.clone();
        let until = cancel.clone();
        tokio::spawn(async move {
            // Until it is read, nothing of it is written: tried again.
            let mut wait = std::time::Duration::from_secs(1);
            while !desk.picture_load().await {
                tokio::select! {
                    () = until.cancelled() => return,
                    () = tokio::time::sleep(wait) => {}
                }
                wait = (wait * 2).min(std::time::Duration::from_secs(60));
            }
        });
        tokio::spawn(watcher::sync_loop(Arc::clone(&crew), cancel.clone()));
        tokio::spawn(watcher::wake_loop(Arc::clone(&crew), cancel.clone()));
        tokio::spawn(decide::decide_loop(Arc::clone(&crew), cancel.clone()));
        tokio::spawn(relayed_decide::pump_loop(Arc::clone(&crew), cancel.clone()));
        tokio::spawn(relayed_decide::word_loop(Arc::clone(&crew), cancel.clone()));
        tokio::spawn(relayed_work::work_loop(Arc::clone(&crew), cancel.clone()));
        tokio::spawn(answer::answer_loop(Arc::clone(&crew), cancel.clone()));
        tokio::spawn(idle::idle_loop(Arc::clone(&crew), cancel.clone()));
        tokio::spawn(logins::logins_loop(Arc::clone(&crew), cancel.clone()));
        tokio::spawn(watches::watch_loop(Arc::clone(&crew), cancel.clone()));
        tokio::spawn(closing::closing_loop(Arc::clone(&crew), cancel.clone()));
        tokio::spawn(close_asked::close_asked_loop(
            Arc::clone(&crew),
            cancel.clone(),
        ));
        tokio::spawn(plan::plan_loop(Arc::clone(&crew), cancel.clone()));
        tokio::spawn(items::items_loop(Arc::clone(&crew), cancel.clone()));
        tokio::spawn(updates::updates_loop(Arc::clone(&crew), cancel.clone()));
        tokio::spawn(assignments::assignments_loop(
            Arc::clone(&crew),
            cancel.clone(),
        ));
        if let Some(bosses) = crew.state.boss.clone() {
            let hands = crate::boss::hands::HubHands::new(&crew, bosses.clone());
            crate::boss::digest::Digester::new(
                bosses.clone(),
                Arc::new(crate::boss::digest::HubCarding::new(&crew)),
                cancel.clone(),
            )
            .spawn();
            crate::boss::runner::Runner::new(Arc::new(hands), bosses, cancel.clone()).spawn();
        }
        tokio::spawn(line::line_loop(Arc::clone(&crew), cancel));
        crew
    }

    pub fn desk(&self) -> &Desk {
        &self.desk
    }

    /// How the crew paces what it does.
    pub(crate) fn timing(&self) -> Timing {
        self.timing
    }

    /// Where the hub tells its clients what happens.
    pub(crate) fn broadcast_tx(
        &self,
    ) -> tokio::sync::broadcast::Sender<crate::broadcast::BroadcastMessage> {
        self.state.broadcast_tx.clone()
    }

    fn me(&self) -> Arc<CrewHub> {
        self.me
            .upgrade()
            .expect("the crew is alive while it is used")
    }

    fn services(&self) -> Vec<Arc<AgentService>> {
        self.state.registry.all_services()
    }

    /// The hub's agent `agent`, while it serves.
    pub(crate) fn service(&self, agent: &str) -> Option<Arc<AgentService>> {
        self.state.registry.get(agent)
    }

    /// `service`'s `[oversight]` as its config.toml says now
    /// ([`OversightReads::of`]).
    pub(crate) fn oversight_of(&self, service: &AgentService) -> Oversight {
        self.reads.of(service)
    }

    /// The overseers and their settings, one per scope, as their configs
    /// say now: the agents whose config says so (the most recently written
    /// in a scope, should two), a boss's group being one of the sidebar's;
    /// the main overseer first, then the groups' bosses by group. Nothing
    /// is told ([`Self::overseers`] tells Desk).
    fn overseeing(&self) -> Vec<(Arc<AgentService>, Oversight)> {
        let mut by_scope: HashMap<Scope, (Arc<AgentService>, Oversight)> = HashMap::new();
        for s in self.services() {
            // A `/` is how a boss served from a grant is known
            // (`<hub>/<agent>`): no agent of this hub is ever taken for one,
            // nor oversees under such an id.
            if workforce_desk::grant::is_served(s.agent_id.as_str()) {
                continue;
            }
            let o = self.oversight_of(&s);
            if !o.enabled {
                continue;
            }
            if let Scope::Group(g) = &o.scope {
                if !self.desk.is_group(g) {
                    continue;
                }
            }
            match by_scope.get(&o.scope) {
                Some((kept, _)) if mtime(&kept.workspace) > mtime(&s.workspace) => {}
                _ => {
                    by_scope.insert(o.scope.clone(), (s, o));
                }
            }
        }
        let mut list: Vec<(Arc<AgentService>, Oversight)> = by_scope.into_values().collect();
        list.sort_by(|(_, a), (_, b)| a.scope.group().cmp(&b.scope.group()));
        list
    }

    /// The vault this hub keeps, with the boss links it holds.
    pub(crate) fn vault(&self) -> Option<&Arc<crate::vault::Vault>> {
        self.state.vault.as_ref()
    }

    /// Counts what was kept for bosses on other hubs, for the uplinks that
    /// send it.
    pub(crate) fn outboxed(&self) -> &tokio::sync::watch::Sender<u64> {
        &self.outboxed
    }

    /// Keeps `n` for the uplink of its link to send, waking the uplinks
    /// when it is new: whether it is kept.
    pub(crate) async fn outbox(&self, n: &workforce_desk::boss_outbox::Outgoing) -> bool {
        match self.desk.store().outbox_put(n).await {
            Ok(new) => {
                if new {
                    self.outboxed.send_modify(|n| *n += 1);
                }
                true
            }
            Err(e) => {
                tracing::warn!(link = %n.link, kind = %n.kind, error = format!("{e:#}"), "what a boss on another hub is owed wasn't kept");
                false
            }
        }
    }

    /// Whether `agent`, live here, says in its config.toml how it oversees,
    /// or that it doesn't: `false` while that can't be read.
    pub(crate) fn oversight_read(&self, agent: &str) -> bool {
        self.service(agent).is_some_and(|service| {
            self.reads.of(&service);
            self.reads.read(agent)
        })
    }

    /// Whether `agent` is live here, waiting up to `within` while it starts.
    pub(crate) async fn once_serving(&self, agent: &str, within: std::time::Duration) -> bool {
        let registry = &self.state.registry;
        registry.wait_until_serving(agent, within).await.is_some()
    }

    /// Cancelled once this hub is stopping: it takes on nothing it might
    /// not finish.
    pub(crate) fn stopping(&self) -> &CancellationToken {
        &self.state.drain_token
    }

    /// Where this hub keeps the conversations of its bosses that run as
    /// one, and the bus that wakes them.
    pub(crate) fn bosses(&self) -> Option<&crate::boss::Bosses> {
        self.state.boss.as_ref()
    }

    /// What the bosses that run as one conversation hear, once installed.
    pub(crate) fn conversation_notices(&self) -> Option<&Arc<crate::boss::notices::DeskNotices>> {
        self.conversation_notices.get()
    }

    /// The limits of the bosses that run as one conversation, once installed.
    pub(crate) fn conversation_limits(&self) -> Option<&Arc<crate::boss::limit::Limits>> {
        self.conversation_limits.get()
    }

    /// Holds the bosses that run as one conversation to `limits`.
    pub(crate) fn limit_with(&self, limits: Arc<crate::boss::limit::Limits>) {
        if self.conversation_limits.set(limits).is_err() {
            tracing::warn!("the bosses' limits were installed twice; the first stays");
        }
    }

    /// Has the bosses that run as one conversation hear what `notices`
    /// addresses to them.
    pub(crate) fn notice_with(&self, notices: Arc<crate::boss::notices::DeskNotices>) {
        if self.conversation_notices.set(notices).is_err() {
            tracing::warn!("the bosses' notices were installed twice; the first stays");
        }
    }

    /// Whether the classic crew runs `agent`'s turns: not for a boss that
    /// runs as one conversation, whose runner (`crate::boss::runner`) does.
    /// Read from the configs alone ([`Self::conversing`]), never telling
    /// Desk of its bosses as [`Self::overseers`] does.
    pub(crate) fn runs_classic(&self, agent: &str) -> bool {
        !self
            .conversing()
            .iter()
            .any(|(s, _)| s.agent_id.as_str() == agent)
    }

    /// Whether `agent` oversees, as its config says now or may say, when it
    /// can't be read. Desk isn't told, as with [`Self::runs_classic`].
    pub(crate) fn may_oversee(&self, agent: &str) -> bool {
        !self.oversight_read(agent)
            || self
                .overseeing()
                .iter()
                .any(|(s, _)| s.agent_id.as_str() == agent)
    }

    /// The overseers that run as one conversation, and their settings, as
    /// their configs say now ([`Self::overseeing`]).
    pub(crate) fn conversing(&self) -> Vec<(Arc<AgentService>, Oversight)> {
        self.overseeing()
            .into_iter()
            .filter(|(_, o)| o.runtime == Runtime::Conversation)
            .collect()
    }

    /// The overseers and their settings ([`Self::overseeing`]), Desk told
    /// of them, so its own rules keep to the same scopes.
    pub(crate) fn overseers(&self) -> Vec<(Arc<AgentService>, Oversight)> {
        #[cfg(test)]
        let _ = ROSTER_READS.try_with(|n| n.set(n.get() + 1));
        // Every group any agent's config names for a boss is a boundary,
        // whether that config loads, is on, or its agent serves: it stays
        // one until the person takes the boss off it.
        // In force at once; kept for the next start behind it. One the
        // person opened as the configs were read stays open.
        let read = Utc::now();
        if self.desk.bound_groups_read(self.named_on_disk(None), read) {
            let desk = self.desk.clone();
            tokio::spawn(async move { desk.keep_boundaries().await });
        }
        let list = self.overseeing();
        // The level each runs at: Act fully only while it is in force.
        let level = |s: &AgentService, o: &Oversight| match o.level {
            Level::Full if self.fully(s.agent_id.as_str(), o).is_err() => Level::Act,
            l => l,
        };
        let changed = self.desk.set_bosses(
            list.iter()
                .map(|(s, o)| workforce_desk::Boss {
                    agent: s.agent_id.as_str().to_string(),
                    name: name_of(s),
                    scope: o.scope.clone(),
                    level: level(s, o).as_str().to_string(),
                    takes_questions: line::straight_to_person(
                        o,
                        0,
                        self.unbound_given(s.agent_id.as_str(), o),
                    )
                    .is_none(),
                })
                .collect(),
        );
        if changed {
            crate::floor::signal::changed(DeskSignal::Floor, None);
        }
        // The cheap model's day for every session's account: the main
        // boss's, the accounts being shared (else the first boss's). Spent
        // and metered, the person may raise it from its card.
        let main = list
            .iter()
            .find(|(_, o)| o.scope == Scope::Ungrouped)
            .or(list.first());
        self.desk.set_account_limits(
            main.map(|(_, o)| workforce_desk::account::Limits {
                cheap_calls_per_day: o.updates.cheap_calls_per_day,
                account_questions_per_day: o.updates.account_questions_per_day,
            })
            .unwrap_or_default(),
        );
        if let Some((s, o)) = main {
            self.notes_look(s, o);
        }
        // No boss allows a change to any agent's own settings, its own
        // limits among them.
        self.desk.withhold_agent_settings(
            self.services()
                .iter()
                .flat_map(|s| crate::desk_computer::own_config(&s.workspace))
                .collect(),
        );
        self.desk.set_full(
            list.iter()
                .filter_map(|(s, o)| {
                    let full = self.fully(s.agent_id.as_str(), o).ok()?;
                    Some((
                        s.agent_id.as_str().to_string(),
                        workforce_desk::charge::FullGrant {
                            repos: full.repos.clone(),
                            workflows: full.workflows.clone(),
                            anywhere: full.anywhere,
                            unbound: self.unbound_given(s.agent_id.as_str(), o),
                            group: o.scope.group().map(str::to_string),
                        },
                    ))
                })
                .collect(),
        );
        // Who won't answer what the sessions it runs ask, and why: the
        // badge of such a session says it waits on the person.
        self.desk.set_unanswering(
            list.iter()
                .filter_map(|(s, o)| {
                    let name = name_of(s);
                    let why = match o.level {
                        Level::Watch => format!("{name} only watches."),
                        Level::Suggest => format!("{name} only suggests: you decide."),
                        Level::Act | Level::Full => {
                            let held = self.desk.agent_held_why(s.agent_id.as_str())?;
                            format!("{name} is {held}.")
                        }
                    };
                    Some((s.agent_id.as_str().to_string(), why))
                })
                .chain(
                    self.remote_unanswering(
                        &list
                            .iter()
                            .map(|(_, o)| o.scope.clone())
                            .collect::<Vec<_>>(),
                    ),
                )
                .collect(),
        );
        // Who isn't woken by what its sessions' turns end asking: those
        // questions are the person's.
        self.desk.set_unwoken(
            list.iter()
                .filter(|(s, o)| !o.wake.on_finish && !self.unbound_given(s.agent_id.as_str(), o))
                .map(|(s, _)| {
                    (
                        s.agent_id.as_str().to_string(),
                        format!("{} isn't woken when its sessions stop.", name_of(s)),
                    )
                })
                .collect(),
        );
        self.desk.set_holds(
            list.iter()
                .map(|(s, o)| {
                    (
                        s.agent_id.as_str().to_string(),
                        chrono::Duration::minutes(o.wake.hold_minutes.into()),
                    )
                })
                .collect(),
        );
        list
    }

    /// Returns once a sync ([`Self::sync`]) has set `service`'s tools as
    /// its settings say, when it is an overseer now ([`Self::overseeing`]):
    /// at once when they are set at its scope and level, otherwise once the
    /// syncs it asks for have (one begun after it asked, as one under way
    /// may have read its settings before a save), or after [`SYNC_WAIT`].
    /// A boss's turn never runs before its tools are there, a boss a config
    /// save just added or changed too; one that oversees nothing never
    /// waits once the first sync has run.
    pub(crate) async fn tooled(&self, service: &AgentService) {
        let id = service.agent_id.as_str();
        let set = || {
            self.overseeing()
                .into_iter()
                .find(|(s, _)| s.agent_id == service.agent_id)
                .is_none_or(|(_, o)| {
                    self.tooled.lock().get(id) == Some(&(o.scope, o.level, o.runtime))
                })
        };
        let mut synced = self.synced.subscribe();
        let from = *synced.borrow_and_update();
        if from > 0 && set() {
            return;
        }
        let waited = tokio::time::timeout(SYNC_WAIT, async {
            loop {
                self.poke.notify_one();
                if synced.changed().await.is_err() {
                    return;
                }
                let n = *synced.borrow_and_update();
                if n >= from + 2 || set() {
                    return;
                }
            }
        })
        .await;
        if waited.is_err() {
            tracing::warn!(agent_id = %id, "a boss's tools weren't set in time; its turn goes on without waiting");
        }
    }

    /// Whether the overseer `agent`, with settings `o`, acts fully now, or
    /// why not in plain words: it chose Act fully, named repositories and a
    /// daily budget, and today's spend in its scope has been read and is
    /// under that budget. Short of any of it, it acts within Desk.
    pub(crate) fn fully<'o>(
        &self,
        agent: &str,
        o: &'o Oversight,
    ) -> Result<&'o workforce_common::oversight::Full, String> {
        fully_for(agent, o, self.spent_counted(agent, o))
    }

    /// What Act fully's budget counts as spent today for `agent`, or none
    /// while that isn't known:
    /// - a boss relayed from the home (`home/<agent>`, on a machine): its
    ///   sessions' spend here and everywhere else, as its home's fresh take
    ///   said ([`relayed_decide`]); none without one;
    /// - a boss on another hub served here: its sessions' spend here;
    /// - this hub's own: its scope's spend here and every machine's count
    ///   ([`shared_budget`]).
    pub(crate) fn spent_counted(&self, agent: &str, o: &Oversight) -> Option<f64> {
        if relayed_decide::relayed_party(agent) {
            return self.relayed_spent(agent);
        }
        let here = self.spent_today.lock().get(agent).copied();
        if workforce_desk::grant::is_served(agent) {
            return here;
        }
        match self.count_from(o) {
            Some(from) => Some(here? + self.machines_spent(agent, from)?),
            None => here,
        }
    }

    /// The ceiling the overseer `agent` is relayed to a machine with: its
    /// level in force now (Act while its Act fully budget is spent or
    /// unread), and its switches.
    pub(crate) fn ceiling_now(&self, agent: &str, o: &Oversight) -> served::Ceiling {
        served::Ceiling {
            level: self.level_now(agent, o).0,
            act: o.act,
            take_on: o.work.take_on,
        }
    }

    /// The level the overseer `agent` runs at now, and, when it chose Act
    /// fully but that isn't in force, why it acts within Desk instead.
    pub(crate) fn level_now(&self, agent: &str, o: &Oversight) -> (Level, Option<String>) {
        match (o.level, self.fully(agent, o)) {
            (Level::Full, Ok(_)) => (Level::Full, None),
            (Level::Full, Err(why)) => (Level::Act, Some(why)),
            (l, _) => (l, None),
        }
    }

    /// `by`, the overseer `agent` acting on its own, as Activity records
    /// it: what it does while Act fully is in force says so.
    pub(crate) fn by_at_level(&self, mut by: By, o: &Oversight) -> By {
        let unbound = self
            .overseer_named(&by.party.id)
            .is_some_and(|(s, _)| self.unbound_given(s.agent_id.as_str(), o));
        if unbound {
            by.reason = Some(match by.reason.take() {
                Some(r) => format!("{} (unbound: no limits)", r.trim_end()),
                None => "Unbound: no limits.".into(),
            });
            return by;
        }
        if self.level_now(&by.party.id, o).0 == Level::Full {
            by.reason = Some(match by.reason.take() {
                Some(r) => format!("{} (at Act fully)", r.trim_end()),
                None => "At Act fully.".into(),
            });
        }
        by
    }

    /// Whether the boss `agent`, overseeing with `o`, is unbound now: it
    /// is at Act fully ([`Oversight::unbound`]) and Act fully is in force
    /// (its budget, when set, isn't spent; a boss served from a grant needs
    /// one, [`fully_for`]). One check for every boss, this hub's own and
    /// one served from a grant.
    pub(crate) fn unbound_given(&self, agent: &str, o: &Oversight) -> bool {
        o.unbound() && self.fully(agent, o).is_ok()
    }

    /// Whether this hub's own boss `agent` acts on its own as its latest
    /// saved settings say ([`crate::sentinel_asks::asks`]), the turn's own
    /// source: asks first where the store can't be reached from here.
    pub(crate) fn acts_on_its_own_now(&self, agent: &str) -> bool {
        self.service(agent).is_some_and(|s| {
            crate::desk_computer::block_on(async { Ok(crate::sentinel_asks::asks(&s).await) })
                .is_ok_and(|asks| asks.on_its_own())
        })
    }

    /// Whether this hub's own boss `agent` is unbound by its settings as
    /// they are now: its config.toml read again once it changed, whether or
    /// not Desk was told since ([`Self::overseers`]).
    pub(crate) fn unbound_now(&self, agent: &str) -> bool {
        self.services()
            .into_iter()
            .find(|s| s.agent_id.as_str() == agent)
            .is_some_and(|s| {
                let o = self.oversight_of(&s);
                o.enabled && self.unbound_given(agent, &o)
            })
    }

    /// Whether `agent` oversees its scope and is unbound by `o` now: one
    /// whose config still says Act fully while another oversees in its
    /// place never is.
    pub(crate) fn oversees_unbound(&self, agent: &str, o: &Oversight) -> bool {
        self.overseeing()
            .iter()
            .any(|(s, _)| s.agent_id.as_str() == agent)
            && self.unbound_given(agent, o)
    }

    /// Whether the overseer of `o`'s scope is unbound now.
    pub(crate) fn unbound(&self, o: &Oversight) -> bool {
        self.overseer_for(&o.scope)
            .is_some_and(|(s, _)| self.unbound_given(s.agent_id.as_str(), o))
    }

    /// Whether the overseer of `o`'s scope acts fully in the repository
    /// session `session` works in, now.
    pub(crate) fn ships_in(&self, session: uuid::Uuid, o: &Oversight) -> bool {
        let boss = self
            .overseer_for(&o.scope)
            .map(|(s, _)| s.agent_id.as_str().to_string());
        self.ships_in_for(session, o, boss.as_deref())
    }

    /// Whether `boss`, at `o`, acts fully in the repository session
    /// `session` works in, now.
    pub(crate) fn ships_in_for(
        &self,
        session: uuid::Uuid,
        o: &Oversight,
        boss: Option<&str>,
    ) -> bool {
        o.level == Level::Full
            && boss
                .is_some_and(|id| self.fully(id, o).is_ok() && self.desk.acts_fully_in(session, id))
    }

    /// Pins what `agent` spent today at `usd`, for tests: the tick's read
    /// of the spend doesn't undo it.
    #[cfg(test)]
    pub(super) fn pin_spent_today(&self, agent: &str, usd: f64) {
        self.spent_pinned.lock().insert(agent.to_string(), usd);
        self.spent_today.lock().insert(agent.to_string(), usd);
    }

    /// Reads the real money each overseer that chose Act fully has spent
    /// today, for [`Self::fully`], and tells Desk, which shows it: its
    /// scope's Desk sessions' calls a key paid for, and the model calls of
    /// the agents in its scope (itself among them, once) the hub billed as
    /// metered. A call on the person's Claude or ChatGPT plan bills nobody,
    /// so it never counts, however much it would cost at API prices. One
    /// that can't be read isn't in force until it can be.
    pub(crate) async fn read_spent_today(&self, overseers: &[(Arc<AgentService>, Oversight)]) {
        let read = self.spent_read(overseers).await;
        // Each boss served from a grant here is read too: a budget spent
        // holds between its decisions, as a local boss's does.
        let served: HashSet<String> = self
            .desk
            .grants_bossed()
            .into_iter()
            .filter(|(_, not_live)| not_live.is_none())
            .filter_map(|(g, _)| g.boss.map(|b| b.party_id()))
            .collect();
        self.keep_spent(read, &served);
        for boss in served {
            self.read_served_spent(&boss).await;
        }
    }

    /// Reads what each of `overseers` spent today, for
    /// [`Self::keep_spent`].
    pub(crate) async fn spent_read(
        &self,
        overseers: &[(Arc<AgentService>, Oversight)],
    ) -> SpentRead {
        let n = self.spent_order.lock().begin();
        let now = Utc::now();
        let midnight = self
            .desk
            .period_start(workforce_desk::ledger::Period::Day, now);
        self.load_machines_spent().await;
        let mut spent = HashMap::new();
        let mut shown = HashMap::new();
        for (s, _) in overseers {
            // As its settings are since the read began: a read begun after
            // the person cleared the budget never counts from before that.
            let o = self.oversight_of(s);
            let Ok(full) = o.fully() else {
                continue;
            };
            let from = counted_from(midnight, now, full);
            let seen = self.desk.seen_by(&o.scope);
            let filter = workforce_desk::ledger_store::Filter {
                seen: Some(seen.clone()),
                ..Default::default()
            };
            let read = match self.desk.billed_usd(from, now, &filter).await {
                Ok(sessions) => s
                    .telemetry_store
                    .metered_spend(from, now)
                    .map(|rows| sessions + self.agents_billed(s, &seen, &rows)),
                Err(e) => Err(eyre::eyre!("{e}")),
            };
            let usd = match read {
                Ok(usd) => {
                    spent.insert(s.agent_id.as_str().to_string(), usd);
                    Some(usd)
                }
                Err(e) => {
                    tracing::warn!(
                        agent = s.agent_id.as_str(),
                        error = %e,
                        "couldn't read today's spend; Act fully waits until it can"
                    );
                    None
                }
            };
            if let Some(budget) = full.budget_usd_per_day() {
                // The Floor shows what the budget counts: here and on every
                // machine ([`shared_budget`]).
                let usd = usd
                    .zip(self.machines_spent(s.agent_id.as_str(), from))
                    .map(|(h, m)| h + m);
                shown.insert(
                    s.agent_id.as_str().to_string(),
                    workforce_desk::floor::FullBudget {
                        spent_usd: usd,
                        budget_usd: budget,
                        spent: usd.is_some_and(|u| u >= budget),
                        cleared_at: cleared_today(midnight, now, full),
                    },
                );
            }
        }
        SpentRead { n, spent, shown }
    }

    /// Keeps what `read` found, of this hub's own overseers, unless one
    /// begun after it was kept already ([`SpentOrder`]); `served` are the
    /// bosses served from a live grant here, read on their own.
    pub(crate) fn keep_spent(&self, read: SpentRead, served: &HashSet<String>) {
        let mut order = self.spent_order.lock();
        if !SpentOrder::latest(&mut order.own, read.n) {
            return;
        }
        {
            let mut today = self.spent_today.lock();
            today.retain(|agent, _| served.contains(agent));
            today.extend(read.spent);
            #[cfg(test)]
            today.extend(self.spent_pinned.lock().clone());
        }
        // Still in order: Desk is told of no older read after a newer one.
        self.desk.set_full_budgets(read.shown);
    }

    /// What the hub billed as metered to the agents `overseer`'s scope
    /// sees, `overseer` itself among them, each once, of `rows`.
    fn agents_billed(
        &self,
        overseer: &AgentService,
        seen: &workforce_desk::scope::Seen,
        rows: &[workforce_common::persistence::MeteredSpend],
    ) -> f64 {
        let me = overseer.agent_id.as_str();
        rows.iter()
            .filter(|r| {
                r.agent_id == me || seen.sees(self.desk.group_of_agent(&r.agent_id).as_deref())
            })
            .map(|r| r.cost_usd)
            .sum()
    }

    /// Every group an agent's config.toml on disk names in `[oversight]
    /// group`: every agent's whose workspace is beside one of this hub's,
    /// served or not; `except` one workspace.
    pub(crate) fn named_on_disk(&self, except: Option<&Path>) -> Vec<String> {
        let mut dirs: Vec<std::path::PathBuf> = self
            .services()
            .iter()
            .filter_map(|s| s.workspace.parent().map(Path::to_path_buf))
            .collect();
        dirs.sort();
        dirs.dedup();
        let mut named = Vec::new();
        for dir in dirs {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for e in entries.flatten() {
                let path = e.path();
                if except.is_some_and(|x| x == path) {
                    continue;
                }
                named.extend(named_group(&path));
            }
        }
        named
    }

    /// The overseer of `scope` and its settings, while it has one.
    pub(crate) fn overseer_for(&self, scope: &Scope) -> Option<(Arc<AgentService>, Oversight)> {
        self.overseers()
            .into_iter()
            .find(|(_, o)| o.scope == *scope)
    }

    /// What the person calls boss `boss`: its name now, whether or not it
    /// still oversees; a boss gone from the hub is
    /// [`workforce_desk::crew::UNNAMED_BOSS`].
    pub(crate) fn boss_name_of(&self, boss: &str) -> String {
        self.state.registry.get(boss).map_or_else(
            || workforce_desk::crew::shown_name(boss, None, true),
            |s| name_of(&s),
        )
    }

    /// The overseer `agent` and its settings, while it oversees.
    pub(crate) fn overseer_named(&self, agent: &str) -> Option<(Arc<AgentService>, Oversight)> {
        self.overseers()
            .into_iter()
            .find(|(s, _)| s.agent_id.as_str() == agent)
    }

    /// The overseer of the scope a row of `group` is in now.
    pub(crate) fn overseer_of_group(
        &self,
        group: Option<&str>,
    ) -> Option<(Arc<AgentService>, Oversight)> {
        // The one whose scope sees it: none for a group gone from the
        // sidebar.
        self.overseers()
            .into_iter()
            .find(|(_, o)| self.desk.seen_by(&o.scope).sees(group))
    }

    /// The overseer of the scope `session` is in now.
    pub(crate) fn overseer_of_session(
        &self,
        session: uuid::Uuid,
    ) -> Option<(Arc<AgentService>, Oversight)> {
        let group = self
            .desk
            .group_of_member(&workforce_desk::session_item(session));
        self.overseer_of_group(group.as_deref())
    }

    /// What `scope` is called where an overseer reads it: its group's name;
    /// none for the main overseer's.
    pub(crate) fn scope_name(&self, scope: &Scope) -> Option<String> {
        scope
            .group()
            .map(|g| self.desk.group_name(g).unwrap_or_else(|| g.to_string()))
    }

    /// The refusal of an id outside `scope`, in the words its overseer reads.
    pub(crate) fn not_ours(&self, scope: &Scope) -> String {
        workforce_desk::scope::not_ours(self.scope_name(scope).as_deref())
    }

    /// The main overseer: over everything ungrouped. For tests that set up
    /// one overseer; the hub always says which scope it means.
    #[cfg(test)]
    pub(crate) fn overseer_service(&self) -> Option<(Arc<AgentService>, Oversight)> {
        self.overseer_for(&Scope::Ungrouped)
    }

    /// The person whose Desk this is: who last spoke with `preferred` on
    /// Desk, else with any agent.
    pub(crate) fn person(&self, preferred: Option<&AgentService>) -> Option<String> {
        let latest = |s: &AgentService| {
            s.sessions
                .list(Some(DESK_CHANNEL), 1)
                .ok()?
                .into_iter()
                .next()
                .map(|s| (s.updated_at, s.owner))
        };
        preferred.and_then(latest).map(|(_, o)| o).or_else(|| {
            self.services()
                .iter()
                .filter_map(|s| latest(s))
                .max_by_key(|(at, _)| *at)
                .map(|(_, o)| o)
        })
    }

    /// The overseer `service` acting, `reason` its stated reason, at the
    /// hop of the wake-up it answers.
    pub(crate) fn by_boss(&self, service: &AgentService, reason: &str) -> By {
        let id = service.agent_id.as_str();
        let mut by = By::manager(id, &name_of(service), reason);
        by.hop = self.wake_hop.lock().get(id).map_or(1, |h| h + 1);
        by
    }

    /// The boss `b` acting in the turn its tool is called in.
    pub(crate) fn by_bound(&self, b: &tools::Bound, reason: &str) -> By {
        self.by_boss(&b.service, reason).in_turn(b.turn.clone())
    }

    /// The main overseer acting: for tests that set up one overseer.
    #[cfg(test)]
    pub(crate) fn by_overseer(&self, reason: &str) -> Option<By> {
        let (service, _) = self.overseer_service()?;
        Some(self.by_boss(&service, reason))
    }

    fn party_of_agent(&self, id: &str) -> Option<Party> {
        let service = self.state.registry.get(id)?;
        Some(Party::agent(id, &name_of(&service)))
    }

    /// The person spoke: the overseer may message the crew again.
    pub(crate) fn person_spoke(&self) {
        self.sent.lock().clear();
    }
}

/// What `machine`'s refusal `body` of a call says: that it doesn't hold
/// the plan's grant yet, that the worktree there is taken (by the session
/// it names by its id, if any), that it has, or had, the session started
/// (no code of its own: an older Desk there says only the words), or why
/// else.
pub(crate) fn machine_refusal(
    machine: &str,
    body: &serde_json::Value,
) -> workforce_desk::crew::MachineRefused {
    use workforce_desk::crew::MachineRefused;
    let why = body
        .get("error")
        .and_then(serde_json::Value::as_str)
        .map_or_else(|| format!("{machine} refused it."), str::to_string);
    match &body["code"] {
        c if c == workforce_desk::grant::NOT_HELD => MachineRefused::NotHeld(why),
        c if c == workforce_desk::worktree::TAKEN => {
            let holder = body["holder"].as_str().and_then(|h| h.parse().ok());
            MachineRefused::WorktreeTaken(why, holder)
        }
        _ if why.contains(workforce_desk::STARTED_ALREADY) => MachineRefused::StartedAlready(why),
        _ => MachineRefused::Refused(why),
    }
}

#[async_trait]
impl Crew for CrewHub {
    /// Through the relay Desk's native side takes, as a boss's relayed
    /// call goes: only [`relay::DESK_CALLS`], which no boss's tool sends.
    async fn machine_call(
        &self,
        machine: &str,
        group: Option<&str>,
        boss: &str,
        call: &str,
        input: serde_json::Value,
    ) -> Result<serde_json::Value, workforce_desk::crew::MachineRefused> {
        use workforce_desk::crew::MachineRefused;
        if !relay::DESK_CALLS.contains(&call) || !relay::machine_ok(machine) {
            return Err(MachineRefused::Refused(format!(
                "{call} isn't asked of a machine."
            )));
        }
        // The plan's start is the person's, who approved it: the boss's own
        // ceiling is only what the call carries.
        let Some((_, o)) = self.overseer_named(boss) else {
            return Err(MachineRefused::Refused(format!(
                "{boss} isn't a boss here."
            )));
        };
        let ceiling = self.ceiling_now(boss, &o);
        let a = self
            .relay_as(machine, group.unwrap_or(""), call, input, boss, &ceiling)
            .await?;
        match a.status {
            served::ServedStatus::Ok => Ok(a.body),
            _ => Err(machine_refusal(machine, &a.body)),
        }
    }

    /// Every agent whose config names `group` for a boss is switched off
    /// and names it no more, through the same write as any change (history,
    /// admission, hot reload), so the group opens to the main overseer from
    /// now on: before it is deleted.
    async fn release_group(&self, group: &str) -> Result<(), String> {
        // First agents the hub doesn't serve now whose config still names
        // it, so taking a served boss off below finds nothing else naming it.
        // The hub's memory, through any agent's handle: tagging names its
        // owner itself.
        let memory = self.services().iter().find_map(|s| s.memory_store.clone());
        for u in crate::agent_config_write::unserved_beside(&self.services()) {
            crate::agent_config_write::unname_unserved(
                &u,
                self.state.def_store.as_deref(),
                memory.as_deref(),
                group,
            )
            .await
            .map_err(|e| {
                if e.starts_with(&format!("{}'s", u.who())) {
                    e
                } else {
                    format!("{} still names this group for its boss: {e}", u.who())
                }
            })?;
        }
        for s in self.services() {
            if named_group(&s.workspace).as_deref() != Some(group) {
                continue;
            }
            let path = s
                .workspace
                .join(workforce_common::config_files::WORKSPACE_CONFIG);
            let Ok(Some(current)) = workforce_common::config_files::read(&path) else {
                continue;
            };
            let Some(off) = crate::agent_config_write::oversight_off(&current) else {
                return Err(format!(
                    "{}'s settings file has a mistake in it, so it still oversees this group.",
                    name_of(&s)
                ));
            };
            let id = s.agent_id.as_str().to_string();
            crate::agent_config_write::save(
                &s,
                &id,
                self.state.def_store.as_deref(),
                &off,
                workforce_orchestrator::workflow_store::EditContext::new("oversight", None),
                |now| now == Some(current.as_str()),
            )
            .await
            .map_err(|e| format!("{} still oversees this group: {e}", name_of(&s)))?;
        }
        // Named by no one now: open from now on, whoever was its boss.
        if !self.named_on_disk(None).iter().any(|g| g == group) {
            self.desk.unbound_group(group).await;
        }
        Ok(())
    }

    async fn ask_handover(&self, h: &workforce_desk::moves::Handover, facts: &str) {
        self.ask_handover_turn(h, facts).await;
    }

    async fn deliver_handover(&self, h: &workforce_desk::moves::Handover) -> Result<(), String> {
        self.deliver_handover_turn(h).await
    }

    async fn move_boss(&self, agent: &str, to: Option<&str>, replace: bool) -> Result<(), String> {
        self.move_boss_to(agent, to, replace).await
    }

    async fn closing(
        &self,
        v: &workforce_desk::model::SessionView,
        known: workforce_desk::Closing,
    ) -> workforce_desk::Closing {
        self.what_closing_leaves(v, known).await
    }

    /// The main overseer: over everything ungrouped.
    fn overseer(&self) -> Option<Overseer> {
        let (service, o) = self.overseer_for(&Scope::Ungrouped)?;
        Some(Overseer {
            id: service.agent_id.as_str().to_string(),
            name: name_of(&service),
            level: o.level.as_str().to_string(),
            quiet_minutes: o.wake.quiet_minutes,
        })
    }

    fn agents(&self) -> Vec<CrewAgent> {
        let running = self.running.lock().clone();
        self.services()
            .iter()
            .map(|s| {
                let id = s.agent_id.as_str().to_string();
                let live = running
                    .values()
                    .filter(|r| r.agent_id == id)
                    .max_by_key(|r| r.since)
                    .map(|r| LiveTurn {
                        task: r.task.clone(),
                        detail: r.detail.clone(),
                        since: r.since,
                        last_activity: r.last_activity,
                    });
                CrewAgent {
                    name: name_of(s),
                    id,
                    live,
                }
            })
            .collect()
    }

    fn default_engine(&self, agent: &str) -> Option<String> {
        self.overseer_named(agent).map(|(_, o)| o.work.engine)
    }

    fn boss_limit(&self, plan: &workforce_desk::plan::Plan) -> Option<usize> {
        self.boss_of_plan(plan)
            .map(|(_, o)| o.work.parallel as usize)
    }

    fn agent_name(&self, id: &str) -> Option<String> {
        self.state
            .registry
            .get(id)
            .and_then(|s| s.display_name())
            .filter(|n| !n.trim().is_empty() && n != id)
    }

    fn timezone(&self) -> chrono_tz::Tz {
        // The hub's: on a hub that serves no agents, its plumbing's config.
        self.state
            .registry
            .host()
            .map_or(chrono_tz::UTC, |s| s.config.user_timezone())
    }

    fn midnight(&self) -> DateTime<Utc> {
        let tz = self.timezone();
        let today = Utc::now().with_timezone(&tz).date_naive();
        today
            .and_hms_opt(0, 0, 0)
            .and_then(|m| m.and_local_timezone(tz).earliest())
            .map(|m| m.with_timezone(&Utc))
            .unwrap_or_else(|| Utc::now() - chrono::Duration::hours(24))
    }

    async fn steer_overdue(
        &self,
        boss: &str,
        session: uuid::Uuid,
        row: uuid::Uuid,
        turn: workforce_desk::line::TurnMark,
    ) -> Result<String, String> {
        self.steer_overdue_now(boss, session, row, turn).await
    }

    async fn accept(&self, suggestion: &Suggestion) -> Result<(), String> {
        if let Some(done) = self.accept_machine(suggestion).await {
            return done;
        }
        let action = actions::Action::from_suggestion(&suggestion.action)?;
        let mut by = By::you();
        by.suggestion_id = Some(suggestion.id.clone());
        // An interrupt suggested for a stand-down not read in time: of that
        // turn alone, while it is unread. One whose mark can't be read is
        // set aside, never taken as an interrupt of whatever turn runs now.
        let only_turn = match urgent::only_turn_of(&suggestion.action["input"]) {
            Ok(only) => only,
            Err(urgent::Unreadable) => {
                return Err(match self.set_aside_unreadable(suggestion).await {
                    true => urgent::UNREADABLE,
                    false => urgent::UNREADABLE_KEPT,
                }
                .into());
            }
        };
        let order = assignments::Order {
            only_turn,
            ..Default::default()
        };
        Box::pin(self.me().perform_with(&action, by, &order))
            .await
            .map(drop)
    }

    async fn answered(&self, suggestion: &Suggestion) {
        self.card_answered(suggestion).await;
    }

    /// The needs of `person`, else of the person whose Desk this is, as the
    /// floor counts them.
    async fn open_needs(&self, person: Option<&str>) -> Option<Vec<Need>> {
        let floor = crate::floor::installed()?.clone();
        let desk = self.desk.clone();
        let sources = crate::desk_floor::Sources::new(floor, Arc::new(move || Some(desk.clone())));
        let caller = crate::desk_floor::FloorCaller {
            id: person
                .map(str::to_string)
                .or_else(|| self.person(None))
                .unwrap_or_default(),
            personal: true,
        };
        crate::desk_floor::open_needs(&self.state, &sources, &caller)
            .await
            .inspect_err(|e| {
                tracing::warn!(target: "floor", error = %format!("{e:#}"), "the floor's needs are unavailable")
            })
            .ok()
    }

    async fn undo_decision(
        &self,
        id: uuid::Uuid,
    ) -> Result<String, workforce_desk::crew::UndoRefused> {
        self.me().undo(id).await
    }

    async fn is_theirs(&self, card: workforce_desk::crew::Card, person: &str) -> bool {
        self.me().card_is_theirs(card, person).await
    }

    async fn answer_item(
        &self,
        id: uuid::Uuid,
        answer: &str,
    ) -> Result<String, workforce_desk::crew::ItemRefused> {
        let me = self.me();
        let answered = me.answer_item(id, answer).await;
        me.show_asks().await;
        me.needs_moved().await;
        answered
    }

    async fn asked_again(&self) {
        let me = self.me();
        me.show_asks().await;
        me.needs_moved().await;
    }

    async fn needs_listed(&self) -> Result<Vec<workforce_desk::needs_you::NeedsItem>, String> {
        self.me().needs_listed().await
    }

    async fn needs_act(
        &self,
        id: uuid::Uuid,
        act: workforce_desk::crew::NeedsAct,
        seen: Option<&str>,
    ) -> Result<workforce_desk::needs_you::NeedsItem, workforce_desk::crew::ItemRefused> {
        self.me().needs_act(id, act, seen).await
    }

    async fn phone_may_act(
        &self,
        phone: &workforce_desk::phone::Phone,
        id: uuid::Uuid,
        act: &workforce_desk::crew::NeedsAct,
    ) -> Result<(), workforce_desk::phone::PhoneRefused> {
        self.me().phone_may(phone, id, act).await
    }

    async fn needs_sources(&self) -> Result<Vec<workforce_desk::needs_you::SourceSetting>, String> {
        self.me().needs_sources().await
    }

    async fn needs_source_set(
        &self,
        from: workforce_desk::needs_you::NeedsFrom,
        change: workforce_desk::needs_you::SourceChange,
    ) -> Result<workforce_desk::needs_you::SourceSetting, workforce_desk::crew::ItemRefused> {
        self.me().needs_source_set(from, change).await
    }

    async fn drop_item(&self, id: uuid::Uuid) -> Result<String, workforce_desk::crew::ItemRefused> {
        let me = self.me();
        let dropped = me.drop_item(id).await;
        me.show_asks().await;
        me.needs_moved().await;
        dropped
    }

    async fn done_item(&self, id: uuid::Uuid) -> Result<String, workforce_desk::crew::ItemRefused> {
        let me = self.me();
        let done = me.done_item(id).await;
        me.needs_moved().await;
        done
    }

    async fn always_item(
        &self,
        id: uuid::Uuid,
        then: Option<&str>,
    ) -> Result<String, workforce_desk::crew::ItemRefused> {
        self.me().always_item(id, then).await
    }

    async fn keep_preference(
        &self,
        when: &str,
        then: &str,
        scope: &str,
        from_item: Option<uuid::Uuid>,
        boss_scope: Option<&str>,
    ) -> Result<workforce_desk::preference::Preference, workforce_desk::crew::ItemRefused> {
        self.person_prefers(when, then, scope, from_item, boss_scope)
            .await
    }

    async fn handled(
        &self,
        agent: Option<&str>,
        since: Option<DateTime<Utc>>,
    ) -> Option<serde_json::Value> {
        self.handled_counts(agent, since).await
    }

    fn dm_typing(&self, agent: &str) -> bool {
        self.typing_in(agent)
    }

    fn next_roundup(&self, agent: &str) -> Option<Option<DateTime<Utc>>> {
        let (_, o) = self.overseer_named(agent)?;
        let last = Utc::now();
        Some(workforce_desk::update_cadence::next_roundup(
            &o.updates.cadence,
            last,
            &self.desk.timezone(),
        ))
    }

    async fn roundup_now(&self, agent: &str) -> Option<RoundupNow> {
        self.overseer_named(agent)?;
        if !self.runs_classic(agent) {
            return Some(self.roundup_of_conversation(agent).await);
        }
        self.roundup_asked.lock().insert(agent.to_string());
        self.update_poke.notify_one();
        Some(RoundupNow::Asked)
    }

    fn presence(&self, attending: bool, dm_on_screen: Option<&str>) {
        self.present(attending, dm_on_screen);
    }

    async fn asks(&self, reply: &str, group: Option<&str>) -> Option<bool> {
        self.read(reading::Reading::Reply, reply, group).await
    }

    fn answers_lines(&self) -> bool {
        !self.overseers().is_empty()
    }

    fn answers_for(&self, boss: &str, session: uuid::Uuid) -> bool {
        self.home_reads(boss, Some(session))
    }

    fn answers_itself(&self, view: &workforce_desk::model::SessionView) -> bool {
        self.answers_question_itself(view)
    }

    async fn assign(&self, agent: &str, task: &str) -> Result<String, String> {
        let action = actions::Action::Assign {
            agent: agent.to_string(),
            task: task.to_string(),
        };
        self.me().perform(&action, By::you()).await
    }

    async fn assign_as(&self, agent: &str, task: &str, by: &By) -> Result<String, String> {
        let action = actions::Action::Assign {
            agent: agent.to_string(),
            task: task.to_string(),
        };
        self.me().perform(&action, by.clone()).await
    }
}

/// Runs `service`'s morning or evening summary, for the scheduler.
pub(crate) async fn run_summary(
    service: &Arc<AgentService>,
    evening: bool,
) -> Result<String, String> {
    let crew = for_service(service).ok_or("Desk is not on in this hub")?;
    crew.summary(service, evening).await
}
