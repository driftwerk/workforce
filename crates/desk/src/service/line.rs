//! Desk's lines ([`crate::line`]) as the desk runs them: sends checked by
//! the line's rules and stored, then delivered once each recipient can
//! take it. Claude Code sessions are handed their messages by Desk's
//! plugin (`/line/…/next`), others are typed into at their prompt; the
//! person and the overseer read theirs where Desk shows them.
//!
//! One entry point serves every engine's tools: [`Desk::line_call`],
//! behind the plugin's `/line/…/call` and the MCP endpoint `/mcp/…`.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use tokio::sync::broadcast;
use uuid::Uuid;
use workforce_common::financial::masked_text;
use workforce_common::oversight::Level;

use super::{Desk, DeskError};
use crate::crew::{self, By, Event, Kind, Party, PartyKind};
use crate::engine::{Deliver, Steer};
use crate::given::{Given, Giver};
use crate::line::{
    self, Asked, Call, Delivery, LineAction, LineKind, LineMessage, LineRun, Reach, Refusal, Send,
    Stance, Steering, Target, Wait, When,
};
use crate::line_store::NotAnswered;
use crate::model::{DeskEvent, Origin, SessionState, SessionView};
use crate::open_item::ClosedBy;

/// What the desk keeps of its lines in memory: lost with the hub, which is
/// the person-spoke state for the loop guard.
#[derive(Default)]
pub(crate) struct Lines {
    /// Each session's current run of turns.
    runs: HashMap<Uuid, LineRun>,
    /// When the person last spoke to each session (a prompt, the composer,
    /// an answer to its question).
    spoke: HashMap<Uuid, DateTime<Utc>>,
    /// Questions sessions wait on the answer of, until when.
    waiting: HashMap<Uuid, Waited>,
    /// Sessions with messages waiting for them.
    pending: HashSet<Uuid>,
    /// Sessions whose Desk plugin was heard from: it takes their messages.
    plugin: HashSet<Uuid>,
    /// The questions waiting on the person: asked of them, or given to
    /// them by the overseer. The Floor's `line:` needs.
    for_you: HashMap<Uuid, LineMessage>,
    /// The questions to the person their sessions went ahead without,
    /// until they are answered or set aside: the Floor's "went ahead".
    went_ahead: HashMap<Uuid, LineMessage>,
    /// When each session's line last had a message for the person, and
    /// last an exchange of its own: what its thread is unread by.
    pub(crate) seen: HashMap<Uuid, Seen>,
    /// Each waiting turn-answer's turn end it answers the question of
    /// ([`Send::Answer`]), by row, with its session.
    pub(super) answers: HashMap<Uuid, (Uuid, line::TurnMark)>,
    /// The sessions the loop guard stopped, until the person speaks to
    /// them (or, for a stop its boss lifts, their boss does): each a need
    /// of the person's on the Floor, said once.
    stalled: HashMap<Uuid, Stalled>,
    /// The keystroke each session's line was last said to wait on: each new
    /// one is logged once.
    typing: HashMap<Uuid, DateTime<Utc>>,
    /// When each session's line is next looked at again, for a hold that is
    /// up then ([`Desk::line_wake_at`]).
    wakes: HashMap<Uuid, DateTime<Utc>>,
    /// Why each session's waiting rows were last kept from its Desk plugin,
    /// by row: each new reason is logged once.
    skipped: HashMap<Uuid, HashMap<Uuid, Wait>>,
    /// Each hand-off since Desk started, by row, until it is shown to have
    /// gone in or is put back: what [`Desk::line_requeue_stale`] judges it
    /// lost by.
    handoffs: HashMap<Uuid, Handoff>,
    /// The rows that went again once they were never shown to have gone
    /// in: a second miss gives up on them ([`Delivery::Unreceived`]).
    retried: HashSet<Uuid>,
    /// Sessions whose prompts are seen as they go in: Claude Code's hooks
    /// were heard from (its prompt hook is among them), or its Codex app
    /// server or rollout showed one. There a marker that never comes back
    /// shows a message that never went in.
    prompted: HashSet<Uuid>,
    /// What each session was last told of who answers it on "desk": a
    /// change is said with its next call's result.
    told: HashMap<Uuid, Stance>,
    /// What phones said that lately went into each session, until its
    /// prompt shows it ([`Desk::line_phoned`]).
    phoned: HashMap<Uuid, Vec<Phoned>>,
}

/// A phone's words as they went into a session.
#[derive(Debug)]
struct Phoned {
    row: Uuid,
    text: String,
    at: Instant,
}

/// How long a session's prompt may take to show a phone's words that went
/// in. Past it, once Desk restarted meanwhile, or in one prompt with what
/// was typed at the computer, they read as the person's own there: nothing
/// typed there is ever taken for a phone's.
const PHONED_FOR: Duration = Duration::from_secs(10 * 60);

/// Words of the person's on a line, before they go.
#[derive(Debug, Clone, Copy)]
pub enum Words<'a> {
    /// To a session.
    To(Uuid, &'a str),
    /// The answer to a question asked on a line.
    Answered {
        ask: Uuid,
        text: &'a str,
        /// The person's item offers it as an answer.
        offered: bool,
    },
    /// What a message of theirs that waits now says.
    Changed(Uuid, &'a str),
    /// A message as it waits.
    Kept(Uuid),
}

/// What the person's words to a session answer, as they were shown it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub enum Meant {
    /// The question this turn of its ended on.
    Turn(Uuid),
    /// That the loop guard stopped it, at this moment.
    Stall(DateTime<Utc>),
}

impl Meant {
    /// What the floor's need `need` of session `id`, waiting since `since`,
    /// is; None when words sent to the session don't answer it.
    pub fn of(id: Uuid, need: &str, since: Option<DateTime<Utc>>) -> Option<Self> {
        match crate::floor::asked_turn(need) {
            Some(turn) => Some(Self::Turn(turn)),
            None if need == stall_need(id) => since.map(Self::Stall),
            None => None,
        }
    }

    fn turn(self) -> Option<Uuid> {
        match self {
            Self::Turn(turn) => Some(turn),
            Self::Stall(_) => None,
        }
    }
}

/// What the floor calls the need of session `id` the loop guard stopped.
fn stall_need(id: Uuid) -> String {
    format!("stalled:{id}")
}

/// The id the person's app gave what it sends, and a digest of what it asked
/// under it: the same id with anything else asked is refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Named {
    id: Uuid,
    request: String,
}

impl Named {
    /// `text` to session `to`, answering `meant` when that is said.
    pub fn message(id: Uuid, to: Uuid, meant: Option<Meant>, text: &str) -> Self {
        Self::of(id, json!(["message", to, meant, masked_text(&typed(text))]))
    }

    /// `text` in answer to the question `ask`.
    pub fn answer(id: Uuid, ask: Uuid, text: &str) -> Self {
        Self::of(id, json!(["answer", ask, masked_text(&typed(text))]))
    }

    fn of(id: Uuid, asked: Value) -> Self {
        Self {
            id,
            request: crate::needs_you::digest(&asked),
        }
    }
}

/// `text` as a line takes it.
fn typed(text: &str) -> String {
    line::typable(text).trim().to_string()
}

/// Whether `text` is an answer `ask` offers, itself or by the `item` that
/// asks it of the person, and its session hasn't gone on without one.
fn offers(ask: &LineMessage, text: &str, item: bool) -> bool {
    let options = || ask.escalation.iter().flat_map(|e| &e.options);
    ask.asked != Some(Asked::Lapsed) && (item || options().any(|o| typed(o) == typed(text)))
}

/// What became of a message sent on a line.
struct Went {
    message: LineMessage,
    rushed: Option<line::Rushed>,
    /// It was sent now, not under its id before.
    anew: bool,
}

/// A question its session waits on.
#[derive(Debug, Clone, Copy)]
struct Waited {
    /// Until when: whoever takes it up (the overseer giving it to the
    /// person) finds it still waited on, not gone ahead.
    until: Instant,
    /// Whether a tool call takes its answer as its result: else the call
    /// came back at once (its boss won't answer), and an answer goes to
    /// the session as a message.
    call: bool,
}

impl Waited {
    fn by_call(until: Instant) -> Self {
        Self { until, call: true }
    }

    fn live(&self) -> bool {
        self.until > Instant::now()
    }
}

/// A hand-off as Desk saw it go.
#[derive(Debug, Clone, Copy)]
struct Handoff {
    /// How many of its session's turns had ended when it was handed.
    ends: u64,
    /// When it was said to have gone in (by Desk's plugin, or typed in).
    acked: Option<DateTime<Utc>>,
    /// When a turn of its session's had first been seen ended since.
    ended: Option<DateTime<Utc>>,
}

impl Handoff {
    /// One to `id` now, as `st` has it.
    fn now(st: &super::State, id: Uuid) -> Self {
        Self {
            ends: st.live.get(&id).map_or(0, |l| l.ends),
            acked: None,
            ended: None,
        }
    }
}

/// A session's line as one look at it reads it: what [`Desk::line_hold`]
/// judges each of its waiting rows by.
pub(super) struct LineAt {
    view: SessionView,
    /// The person's keystroke in its terminal that holds it.
    typed: Option<line::Keystroke>,
    /// The person's draft waits in its prompt.
    draft: Option<DraftHold>,
    /// Desk's plugin was heard from in it.
    plugin: bool,
    /// The row handed to Desk's plugin that it hasn't said went in.
    ahead: Option<Uuid>,
}

/// How the person's draft in a session's prompt holds its line.
#[derive(Debug, Clone, Copy)]
enum DraftHold {
    /// As their input, until the hold of the boss that runs it is up.
    Until(DateTime<Utc>),
    /// Past that, while its screen still shows it.
    Shown,
}

/// A session the loop guard stopped.
#[derive(Debug, Clone)]
struct Stalled {
    since: DateTime<Utc>,
    /// What the person is told, in full.
    text: String,
    /// Its boss speaking to it starts it again: it was stopped by the
    /// budget its boss's answers renew.
    boss_lifts: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Seen {
    pub for_you: Option<DateTime<Utc>>,
    pub new: Option<DateTime<Utc>>,
}

impl Seen {
    fn heard(&mut self, m: &LineMessage) {
        let at = Some(m.at);
        if m.to.kind == PartyKind::You {
            self.for_you = self.for_you.max(at);
        } else if m.from.kind != PartyKind::You {
            self.new = self.new.max(at);
        }
    }
}

/// Who sends on a line.
#[derive(Debug, Clone)]
pub enum Sender {
    /// A session, through its line tools.
    Session(Uuid),
    /// The person, through Desk.
    Person,
    /// The overseer, through its crew tools.
    Overseer(By),
}

impl Sender {
    /// Sends the words of `giver`, when it is given, as this one.
    pub fn in_words_of(self, words: Option<Giver>) -> Worded {
        Worded {
            from: self,
            words,
            offered: false,
            asked_turn: None,
        }
    }

    /// Sends one of the answers its question offers, when it is one.
    pub fn offered(self, offered: bool) -> Worded {
        Worded {
            offered,
            ..self.into()
        }
    }

    /// Who replies, as [`line::reply_target`] judges a reply.
    fn replier(&self) -> line::Replier<'_> {
        match self {
            Self::Session(id) => line::Replier::Session(*id),
            Self::Person => line::Replier::Person,
            Self::Overseer(b) => line::Replier::Overseer(&b.party.id),
        }
    }
}

/// A sender, and whose words it sends when they aren't its own.
#[derive(Debug, Clone)]
pub struct Worded {
    from: Sender,
    words: Option<Giver>,
    /// See [`LineMessage::offered`].
    offered: bool,
    /// See [`LineMessage::asked_turn`].
    asked_turn: Option<Uuid>,
}

impl Worded {
    /// In answer to what `asked` its session's person: it goes in only while
    /// that is what the session asks.
    pub(super) fn answering(self, asked: Uuid) -> Self {
        Self {
            asked_turn: Some(asked),
            ..self
        }
    }
}

impl From<Sender> for Worded {
    fn from(from: Sender) -> Self {
        from.in_words_of(None)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum LineError {
    /// The line's rules refused it; the words are the sender's to read.
    #[error(transparent)]
    Refused(#[from] Refusal),
    #[error(transparent)]
    Desk(#[from] DeskError),
}

impl From<eyre::Report> for LineError {
    fn from(e: eyre::Report) -> Self {
        Self::Desk(DeskError::Internal(e))
    }
}

/// Answers the MCP requests a session's engine sends on its line: the
/// hub's MCP endpoint over [`line::TOOLS`], installed once with
/// [`Desk::serve_lines`].
#[async_trait::async_trait]
pub trait SessionMcp: std::marker::Send + Sync {
    /// The JSON-RPC answer to `body` from `caller`'s engine, or none for a
    /// notification.
    async fn answer(&self, caller: Uuid, body: &str) -> Option<String>;
}

/// Whether `m` is a question waiting on the person: asked of them, or
/// given to them by the overseer.
fn needs_you(m: &LineMessage) -> bool {
    m.kind == LineKind::Ask
        && match m.asked {
            Some(Asked::Escalated) => true,
            Some(Asked::Open) => m.to.kind == PartyKind::You,
            Some(Asked::Answered | Asked::Withdrawn | Asked::Lapsed | Asked::Dismissed) | None => {
                false
            }
        }
}

/// What a draft types: `text` as one bracketed paste, cleaned of control
/// characters (so it can't end the paste early or press Enter), and no
/// Enter after it.
fn draft_bytes(text: &str) -> Vec<u8> {
    let mut input = b"\x1b[200~".to_vec();
    input.extend_from_slice(line::typable(text).as_bytes());
    input.extend_from_slice(b"\x1b[201~");
    input
}

/// How long a message handed to Desk's plugin may wait for it to say the
/// session has it before it is queued again (the plugin died between
/// taking and submitting it).
const HANDED_FOR: chrono::Duration = chrono::Duration::minutes(2);
/// How long a hand-off said to have gone in waits for its marker to come
/// back in its session's prompt, outside a turn that holds it, before it
/// is taken as lost: an idle session's prompt hook says it within a second.
const MARK_WITHIN: chrono::Duration = chrono::Duration::minutes(1);
/// How often stale hand-offs and waiting messages are looked at.
const PUMP_EVERY: Duration = Duration::from_secs(30);
/// How long after a hold is up its line is looked at again: past it on
/// any clock.
const WAKE_AFTER: chrono::Duration = chrono::Duration::milliseconds(100);
/// How often a line a draft past its hold holds is looked at again: once
/// its screen no longer shows the draft (cleared by hand), it goes in.
const DRAFT_LOOK_EVERY: chrono::Duration = chrono::Duration::seconds(5);
/// How many thread rows a page holds at most.
const THREAD_MAX: i64 = 200;

/// What question `m`, on a line to the person, needs of them.
fn need_of(m: &LineMessage) -> crate::floor::Need {
    let said = m.escalation.as_ref();
    crate::floor::Need {
        chose: m.chose.clone(),
        why: said.map(|e| e.why.clone()).filter(|w| !w.is_empty()),
        options: said.map(|e| e.options.clone()).filter(|o| !o.is_empty()),
        ..crate::floor::Need::new(
            format!("line:{}", m.id),
            crate::floor::NeedKind::Question,
            crate::floor::Who {
                kind: m.from.kind,
                id: m.from.id.clone(),
                name: m.from.name.clone(),
                engine: m.from.engine,
            },
            m.headline().to_string(),
            m.at,
            crate::floor::Place::Session,
            crate::floor::Answer::Reply,
        )
    }
}

impl Desk {
    /// Which sessions may message each other.
    pub fn line_reach(&self) -> Reach {
        self.0.opts.line_reach
    }

    /// Installs what answers sessions' MCP requests on their lines.
    pub fn serve_lines(&self, mcp: Arc<dyn SessionMcp>) {
        if self.0.line_mcp.set(mcp).is_err() {
            tracing::warn!("desk lines were served twice; the first stays");
        }
    }

    /// Asks `read` what outside content the boss's turn calling Desk has
    /// read: what it says to a session, or starts one with, carries that
    /// in.
    pub fn read_outside_with(&self, read: line::ReadOutside) {
        if self.0.read_outside.set(read).is_err() {
            tracing::warn!(
                "desk was told twice how to read a turn's outside content; the first stays"
            );
        }
    }

    /// What `by`'s words carry in from outside: what it says it carries,
    /// else what the hub's turn calling Desk has read.
    pub fn carried_by(&self, by: &By) -> Option<String> {
        by.outside.clone().or_else(|| self.turn_read_outside())
    }

    /// What the hub's turn calling Desk now has read of outside content,
    /// as its hub says ([`Self::read_outside_with`]); none when it says
    /// nothing.
    pub fn turn_read_outside(&self) -> Option<String> {
        self.0.read_outside.get().and_then(|read| read())
    }

    /// The answer to an MCP request on `caller`'s line, when lines are served.
    pub(crate) async fn line_mcp(&self, caller: Uuid, body: &str) -> Option<Option<String>> {
        let mcp = self.0.line_mcp.get()?;
        Some(mcp.answer(caller, body).await)
    }

    /// Desk's plugin in `id` was heard from: its messages are handed to
    /// it from now on.
    pub(crate) fn plugin_heard_from(&self, id: Uuid) {
        let new = self.0.state.lock().lines.plugin.insert(id);
        if new {
            self.line_pump_later(id);
        }
    }

    /// Whether Desk's plugin takes `id`'s messages: they go in at its
    /// prompt alone, never typed.
    pub(super) fn plugin_heard(&self, id: Uuid) -> bool {
        self.0.state.lock().lines.plugin.contains(&id)
    }

    /// `id`'s prompts are seen as they go in.
    pub(super) fn prompts_seen_from(&self, id: Uuid) {
        self.0.state.lock().lines.prompted.insert(id);
    }

    /// Whether what goes into `id` is seen going in: Desk's plugin (with
    /// its prompt hook) is in it, or its prompts are seen. Elsewhere a
    /// message is in once it is typed in or submitted, as nothing could
    /// show it.
    fn prompts_seen(&self, id: Uuid) -> bool {
        let st = self.0.state.lock();
        st.lines.plugin.contains(&id) || st.lines.prompted.contains(&id)
    }

    /// Whether `m`, about to go into `id`, is in only once it is shown to
    /// be: it carries a marker, and `id`'s prompts are seen.
    fn shown_in(&self, id: Uuid, m: &LineMessage) -> bool {
        line::marked(m) && self.prompts_seen(id)
    }

    /// `row` was handed to `id`'s Desk plugin, or typed into it.
    fn line_handed(&self, id: Uuid, row: Uuid) {
        let mut st = self.0.state.lock();
        let handoff = Handoff::now(&st, id);
        st.lines.handoffs.insert(row, handoff);
    }

    /// The hand-off `row` to `id` was said to have gone in, now.
    fn line_said_in(&self, id: Uuid, row: Uuid) {
        let mut st = self.0.state.lock();
        let handoff = Handoff::now(&st, id);
        st.lines.handoffs.entry(row).or_insert(handoff).acked = Some(Utc::now());
    }

    /// The session a session's hook token speaks for.
    pub(crate) fn line_caller(&self, id: Uuid, token: &str) -> Option<Uuid> {
        let st = self.0.state.lock();
        st.live
            .get(&id)
            .filter(|l| crate::holder::same_token(&l.token, token))
            .map(|_| id)
    }

    /// Every session, ended ones too, as the line judges them.
    fn line_sessions(&self) -> Vec<SessionView> {
        let st = self.0.state.lock();
        st.records.values().map(|r| Self::view_of(&st, r)).collect()
    }

    /// The overseer, while it answers sessions on their lines.
    /// The hub's crew answers sessions on their lines from now on, when it
    /// has an overseer that does.
    pub fn answer_lines_with(&self, crew: &Arc<dyn crate::crew::Crew>) {
        *self.0.line_crew.lock() = Some(Arc::downgrade(crew));
    }

    /// The boss a session in `group` reaches as "desk": its scope's, so a
    /// session in a group with a boss of its own never reaches another.
    fn line_overseer(&self, group: Option<&str>) -> Option<Party> {
        let crew = self
            .0
            .line_crew
            .lock()
            .as_ref()
            .and_then(std::sync::Weak::upgrade)?;
        if !crew.answers_lines() {
            return None;
        }
        self.boss_of(&self.scope_of_group(group))
            .map(|b| Party::manager(&b.agent, &b.name))
    }

    /// The boss session `me` reaches as "desk": the one served from a grant
    /// that runs it, while that boss takes its line ([`crew::Crew::answers_for`]);
    /// else its scope's ([`Self::line_overseer`]).
    fn session_overseer(&self, me: &SessionView) -> Option<Party> {
        let crew = self
            .0
            .line_crew
            .lock()
            .as_ref()
            .and_then(std::sync::Weak::upgrade);
        self.running_boss(me.id)
            .filter(|b| {
                crate::grant::is_served(b) && crew.as_ref().is_some_and(|c| c.answers_for(b, me.id))
            })
            .map(|b| Party::manager(&b, &self.boss_name(&b)))
            .or_else(|| self.line_overseer(me.group.as_ref().map(|g| g.id.as_str())))
    }

    /// Who answers what `me` asks "desk", and how far its boss goes: none
    /// while its boss's level isn't known here.
    fn stance_of(&self, me: &SessionView) -> Option<Stance> {
        Some(match self.session_overseer(me) {
            None => Stance::Person,
            Some(_) if self.taken_back(me.id) => Stance::TakenBack,
            Some(boss) => {
                let (level, takes_questions) = self.boss_runs_at(&boss.id, me.id)?;
                Stance::Boss {
                    name: boss.name,
                    level,
                    takes_questions,
                }
            }
        })
    }

    /// The level the boss `agent` runs session `id` at now, and whether it
    /// takes a turn for what sessions ask it: this hub's own as the hub
    /// said last; one served from a grant at its grant's (Act fully only
    /// while it is judged unbound), its home deciding what it takes.
    fn boss_runs_at(&self, agent: &str, id: Uuid) -> Option<(Level, bool)> {
        if !crate::grant::is_served(agent) {
            return self
                .bosses()
                .into_iter()
                .find(|b| b.agent == agent)
                .and_then(|b| Some((Level::parse(&b.level)?, b.takes_questions)));
        }
        let grant = self.grant_live(&self.grant_group_of(id)?).ok()?;
        let level = match Level::parse(grant.level.as_str())? {
            Level::Full if !self.full_of(agent).unbound => Level::Act,
            level => level,
        };
        Some((level, true))
    }

    /// Who answers what session `caller` asks "desk" now
    /// ([`Self::stance_of`]).
    pub fn line_stance(&self, caller: Uuid) -> Option<Stance> {
        self.stance_of(&self.view(caller).ok()?)
    }

    /// [`Self::line_stance`], as `caller` is told it as its tools are
    /// listed: a change from it is said with a later call's result.
    pub fn line_stance_told(&self, caller: Uuid) -> Option<Stance> {
        let stance = self.line_stance(caller)?;
        self.0
            .state
            .lock()
            .lines
            .told
            .insert(caller, stance.clone());
        Some(stance)
    }

    /// Who answers `caller` now, when that isn't what it was last told.
    fn line_stance_changed(&self, caller: Uuid) -> Option<Stance> {
        let now = self.line_stance(caller)?;
        let mut st = self.0.state.lock();
        (st.lines.told.get(&caller) != Some(&now)).then(|| {
            st.lines.told.insert(caller, now.clone());
            now
        })
    }

    /// The group a line message is its session's: its sender's when that
    /// is a session, else its recipient's.
    pub(super) fn line_group(&self, m: &LineMessage) -> Option<String> {
        m.from_session()
            .or_else(|| m.to_session())
            .and_then(|id| self.group_of_member(&super::session_item(id)))
    }

    fn line_run(&self, id: Uuid) -> LineRun {
        self.0
            .state
            .lock()
            .lines
            .runs
            .get(&id)
            .copied()
            .unwrap_or_default()
    }

    /// The person spoke to `id`: its loop guard starts again.
    pub(super) fn person_spoke(&self, id: Uuid) {
        let lifted = {
            let mut st = self.0.state.lock();
            st.lines.runs.remove(&id);
            st.lines.spoke.insert(id, Utc::now());
            st.lines.stalled.remove(&id).is_some()
        };
        if lifted {
            self.stall_lifted(id, ClosedBy::Person, "You spoke to it.");
        }
    }

    /// `boss` spoke to `id`: when it is the session's own boss, its budget
    /// starts again (its ceiling and its budget for other sessions don't),
    /// and a stop that budget made is lifted. Whether it was.
    fn boss_spoke(&self, id: Uuid, boss: &str) -> bool {
        if !self.own_boss(id, boss) {
            return false;
        }
        let lifted = {
            let mut st = self.0.state.lock();
            st.lines.runs.entry(id).or_default().boss_spoke();
            match st.lines.stalled.get(&id) {
                Some(s) if s.boss_lifts => st.lines.stalled.remove(&id).is_some(),
                _ => false,
            }
        };
        if lifted {
            self.stall_lifted(id, ClosedBy::Boss, "Its boss answered it.");
        }
        true
    }

    /// The boss that has `id` now: its charge's while one runs it, else
    /// its scope's.
    pub(super) fn boss_of_session(&self, id: Uuid) -> Option<String> {
        if let Some(boss) = self.running_boss(id) {
            return Some(boss);
        }
        let group = self.group_of_member(&super::session_item(id));
        self.boss_of(&self.scope_of_group(group.as_deref()))
            .map(|b| b.agent)
    }

    /// The boss whose charge `id` is in now, if one's is.
    fn running_boss(&self, id: Uuid) -> Option<String> {
        self.charge_of(id)
            .filter(crate::charge::Charge::live)
            .map(|c| c.boss)
    }

    /// Whether `boss` is the boss that runs `id`, at a level that gives it
    /// turns of its own for `id`'s line. What `id` tells it then is paced
    /// by those turns (the hub's `reports_paced` asks the same), never
    /// refused by the loop guard's counts; and their exchange is the work,
    /// not a chain handed on: what it says to `id` doesn't climb the hop.
    pub fn its_acting_boss(&self, id: Uuid, boss: &Party) -> bool {
        boss.kind == PartyKind::Manager
            && self.running_boss(id).is_some_and(|b| b == boss.id)
            && self.boss_acts(&boss.id)
    }

    /// Holds the reports `ids` the boss that runs their session heard for
    /// its next turn ([`crate::store::DeskStore::line_wait_for_boss`]), said to whoever
    /// shows them. The ids of those that moved.
    pub async fn line_hold_for_boss(&self, ids: &[Uuid]) -> Result<Vec<Uuid>, DeskError> {
        let moved = self.0.store.line_wait_for_boss(ids).await?;
        Ok(self.announce_moved(&moved))
    }

    /// The reports `ids` that waited for their boss's turn, taken by it
    /// ([`crate::store::DeskStore::line_reports_taken`]), said to whoever shows them.
    pub async fn line_reports_taken(&self, ids: &[Uuid]) -> Result<Vec<Uuid>, DeskError> {
        let moved = self.0.store.line_reports_taken(ids).await?;
        Ok(self.announce_moved(&moved))
    }

    fn announce_moved(&self, moved: &[LineMessage]) -> Vec<Uuid> {
        moved
            .iter()
            .inspect(|m| self.line_announce(m))
            .map(|m| m.id)
            .collect()
    }

    /// `m` went into `id`: its run's chain is as long as `m`'s hop, unless
    /// `m` is the boss that runs it answering its own exchange with it (no
    /// further along than what `id` sent it). A boss passing on another
    /// session's words carries their hop, and that counts.
    fn run_heard(&self, id: Uuid, m: &LineMessage) {
        let answering = self.its_acting_boss(id, &m.from);
        let mut st = self.0.state.lock();
        let run = st.lines.runs.entry(id).or_default();
        if !(answering && m.hop <= run.cause + 2) {
            run.delivered(m.hop);
        }
    }

    /// Whether `boss` is `id`'s own boss.
    fn own_boss(&self, id: Uuid, boss: &str) -> bool {
        self.boss_of_session(id).is_some_and(|b| b == boss)
    }

    /// The loop guard refused `me` with `r`: the person is told, once a
    /// stall, on the Floor, in Activity, and in its boss's updates.
    async fn line_stalled(&self, me: &SessionView, r: &Refusal, boss_lifts: bool) {
        let Some(why) = line::stalled_why(r) else {
            return;
        };
        let text = format!("{} {why}", me.label());
        {
            let mut st = self.0.state.lock();
            if st.lines.stalled.contains_key(&me.id) {
                return;
            }
            st.lines.stalled.insert(
                me.id,
                Stalled {
                    since: Utc::now(),
                    text: text.clone(),
                    boss_lifts,
                },
            );
        }
        tracing::info!(session = %me.id, refusal = %r, "the line's loop guard stopped a session; the person is told");
        let it = Party::session(me);
        self.note(Event::new(Kind::NeedsYou, it.clone(), Some(it), why));
        if let Some(boss) = self.boss_of_session(me.id) {
            let mut item = crate::open_item::NewItem::ask(
                &boss,
                crate::open_item::OpenKind::Todo,
                Some(me.id),
                &text,
            );
            item.dedupe_key = crate::open_item::stalled_key(me.id);
            if let Err(e) = self.0.store.item_open(&item).await {
                tracing::warn!(session = %me.id, error = %e, "couldn't keep a stalled session for its boss's updates");
            }
            // Lifted while it opened: its close may have run first.
            if !self.0.state.lock().lines.stalled.contains_key(&me.id) {
                let key = crate::open_item::stalled_key(me.id);
                if let Err(e) = self
                    .0
                    .store
                    .item_close_of_key(&key, ClosedBy::Superseded, "It carried on.")
                    .await
                {
                    tracing::warn!(session = %me.id, error = %e, "couldn't close a stalled session's item");
                }
            }
        }
    }

    /// `id`'s stall is over: said in Activity (so the Floor reads it
    /// gone), and its boss's item closes.
    fn stall_lifted(&self, id: Uuid, by: ClosedBy, why: &'static str) {
        if let Ok(v) = self.view(id) {
            let it = Party::session(&v);
            self.note(Event::new(
                Kind::Resumed,
                it.clone(),
                Some(it),
                format!("can carry on: {}", why.to_lowercase().trim_end_matches('.')),
            ));
        }
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            tracing::warn!(session = %id, "no runtime to close a stalled session's item; a restart closes it");
            return;
        };
        let store = self.0.store.clone();
        rt.spawn(async move {
            let key = crate::open_item::stalled_key(id);
            if let Err(e) = store.item_close_of_key(&key, by, why).await {
                tracing::warn!(session = %id, error = %e, "couldn't close a stalled session's item");
            }
        });
    }

    /// When the person last took part in `id` in the session itself: typed
    /// in its terminal or Desk's composer, or prompted it. Never an answer
    /// given from Desk's buttons (that is one ask's, not the session's), nor
    /// Desk's own deliveries for them. Kept in memory: what it settles is
    /// kept by closing the item.
    pub fn person_input_at(&self, id: Uuid) -> Option<DateTime<Utc>> {
        let st = self.0.state.lock();
        Desk::last_input(&st, id)
    }

    /// When the person last spoke to `id` while the hub ran, by prompt,
    /// message or answer.
    pub fn person_spoke_at(&self, id: Uuid) -> Option<DateTime<Utc>> {
        self.0.state.lock().lines.spoke.get(&id).copied()
    }

    /// The person's keystroke in `id`'s terminal that holds what Desk would
    /// type in there now, if one does: within the hold of the boss that
    /// runs it, since its last turn started.
    pub fn line_keystroke(&self, id: Uuid) -> Option<line::Keystroke> {
        let st = self.0.state.lock();
        let pty = &st.live.get(&id)?.pty;
        line::keystroke(
            pty.typed_at(),
            pty.turned_at(),
            Desk::hold_on(&st, id),
            Utc::now(),
        )
    }

    /// How the person's draft in `id`'s prompt holds what Desk would type
    /// in there, if it does: within the hold of the boss that runs it, and
    /// past that while its screen still shows it.
    fn line_draft_held(&self, id: Uuid) -> Option<DraftHold> {
        let st = self.0.state.lock();
        let pty = &st.live.get(&id)?.pty;
        let ends = pty.draft_at()? + Desk::hold_on(&st, id);
        match ends > Utc::now() {
            true => Some(DraftHold::Until(ends)),
            false => pty.draft_shown().then_some(DraftHold::Shown),
        }
    }

    /// A turn started in `id`, whoever prompted it: what waited in its
    /// prompt went in with it.
    pub(super) fn line_turn_started(&self, id: Uuid) {
        if let Some(l) = self.0.state.lock().live.get(&id) {
            l.pty.turn_started();
        }
    }

    /// `id`'s line waits on the person's keystroke `k`: said once for each,
    /// with its age, and the line looked at again once its hold is up.
    fn line_typing(&self, id: Uuid, k: line::Keystroke) {
        if self.0.state.lock().lines.typing.insert(id, k.at) != Some(k.at) {
            let now = Utc::now();
            tracing::info!(
                session = %id,
                typed_ms_ago = (now - k.at).num_milliseconds(),
                holds_ms = (k.ends - now).num_milliseconds(),
                "a message waits on the person's keystroke in its terminal"
            );
        }
        self.line_wake_at(id, k.ends);
    }

    /// `id`'s line is looked at again just after `at`, when a hold on it is
    /// up, unless it already is by then: a look that finds it still held
    /// wakes it again.
    fn line_wake_at(&self, id: Uuid, at: DateTime<Utc>) {
        {
            let wakes = &mut self.0.state.lock().lines.wakes;
            if wakes.get(&id).is_some_and(|w| *w <= at) {
                return;
            }
            wakes.insert(id, at);
        }
        let desk = self.clone();
        let after = (at - Utc::now() + WAKE_AFTER).to_std().unwrap_or_default();
        tokio::spawn(async move {
            tokio::select! {
                _ = desk.0.cancel.cancelled() => {}
                _ = tokio::time::sleep(after) => {
                    {
                        let wakes = &mut desk.0.state.lock().lines.wakes;
                        if wakes.get(&id) == Some(&at) {
                            wakes.remove(&id);
                        }
                    }
                    desk.line_pump(id).await;
                }
            }
        });
    }

    /// Rows put back in the queue from a hand-off, told of. A boss's tell to
    /// a session it no longer runs (let go, or passed to another boss since
    /// it was handed) is withdrawn instead: it never goes in. A session no
    /// boss ever ran keeps the overseer's nudges, and so does one while
    /// Desk can't yet read who runs it (its line holds them meanwhile).
    pub(super) async fn line_requeued(&self, back: Vec<LineMessage>) {
        for m in back {
            let let_go = m.from.kind == PartyKind::Manager
                && m.kind == LineKind::Tell
                && self.charges_loaded()
                && m.to_session()
                    .and_then(|s| self.charge_of(s))
                    .is_some_and(|c| !c.live() || c.boss != m.from.id);
            if !let_go {
                self.line_announce(&m);
                continue;
            }
            match self.0.store.line_withdraw_queued(m.id).await {
                Ok(Some(withdrawn)) => self.line_announce(&withdrawn),
                Ok(None) => {}
                Err(e) => {
                    tracing::warn!(id = %m.id, error = %e, "couldn't withdraw a boss's message to a session it let go");
                    self.line_announce(&m);
                }
            }
        }
    }

    /// `id` moved from group `from` to `to`: across a boss boundary, what
    /// [`crate::scope::move_effects`] says is done, as Desk. Its rows stay
    /// where they were written.
    pub(super) async fn moved_across(&self, id: Uuid, from: Option<&str>, to: Option<&str>) {
        let bossed = self.bossed();
        if crate::scope::scope_of(from, &bossed) == crate::scope::scope_of(to, &bossed) || {
            let s = self.0.scopes.lock();
            s.placing.contains(&id) || s.moving.contains(&id)
        } {
            return;
        }
        let was = self.seen_by(&crate::scope::scope_of(from, &bossed));
        let mut tickets = Vec::new();
        match self.0.store.session_tickets(id).await {
            Ok(mine) => {
                for t in mine {
                    let group = self.group_of_board(t.board).await.ok().flatten();
                    let open = !matches!(
                        t.state,
                        crate::board::TicketState::Done | crate::board::TicketState::Dropped
                    );
                    if open && was.sees(group.as_deref()) {
                        tickets.push((t.id, t.state));
                    }
                }
            }
            Err(e) => tracing::warn!(%id, error = %e, "couldn't read a moved session's tickets"),
        }
        // A charge of the new scope's boss stays.
        let new_scope = crate::scope::scope_of(to, &bossed);
        let charged = self.charge_of(id).is_some_and(|c| {
            c.live() && crate::scope::scope_of(c.group.as_deref(), &bossed) != new_scope
        });
        let ids: Vec<Uuid> = tickets.iter().map(|(t, _)| *t).collect();
        let by = By {
            party: Party::desk(),
            reason: Some("It moved to another group.".into()),
            suggestion_id: None,
            hop: 0,
            preference: None,
            outside: None,
            desks_words: false,
        };
        let mut said = Vec::new();
        for effect in crate::scope::move_effects(from, to, &ids, charged, &bossed) {
            match effect {
                crate::scope::Effect::Unassign { ticket } => {
                    let doing = tickets
                        .iter()
                        .any(|(t, s)| *t == ticket && !crate::board::unassigns(*s));
                    let done = match doing {
                        true => {
                            let mv = crate::service::Move {
                                state: crate::board::TicketState::Todo,
                                before: None,
                                after: None,
                            };
                            self.move_ticket(ticket, mv, &by).await.map(drop)
                        }
                        false => self.assign_ticket(ticket, None, &by).await.map(drop),
                    };
                    match done {
                        Ok(()) => said
                            .push("Your ticket from there is back in To do, and no longer yours."),
                        Err(e) => {
                            tracing::warn!(%id, error = %e, "a moved session's ticket wasn't unassigned")
                        }
                    }
                }
                crate::scope::Effect::WithdrawAsks => {
                    let asks = match self.0.store.line_open_asks(None).await {
                        Ok(asks) => asks,
                        Err(e) => {
                            tracing::warn!(%id, error = %e, "couldn't read a moved session's questions");
                            continue;
                        }
                    };
                    let mut withdrawn = false;
                    for ask in asks.into_iter().filter(|a| {
                        a.from_session() == Some(id)
                            && a.to.kind == PartyKind::Manager
                            && a.asked == Some(Asked::Open)
                    }) {
                        // One statement: an answer that came first stands.
                        match self.0.store.line_withdraw_ask(ask.id, &[Asked::Open]).await {
                            Ok(Some(ask)) => {
                                self.line_announce(&ask);
                                withdrawn = true;
                            }
                            Ok(None) => {}
                            Err(e) => {
                                tracing::warn!(error = %e, "couldn't withdraw a moved session's question")
                            }
                        }
                    }
                    if withdrawn {
                        said.push("Your questions to the boss you had are withdrawn.");
                    }
                }
                crate::scope::Effect::Release => {
                    if let Err(e) = self.release(id, &by).await {
                        tracing::warn!(%id, error = %e, "a moved session's boss didn't let it go");
                    }
                }
                crate::scope::Effect::Tell => {
                    let Ok(view) = self.view(id) else {
                        continue;
                    };
                    let place = to
                        .and_then(|g| self.group_name(g))
                        .unwrap_or_else(|| "no group".into());
                    let text = std::iter::once(format!(
                        "You were moved to {place}, which another boss oversees."
                    ))
                    .chain(said.iter().map(|s| s.to_string()))
                    .collect::<Vec<_>>()
                    .join(" ");
                    let mut note = LineMessage::new(
                        Party::desk(),
                        Party::session(&view),
                        LineKind::Tell,
                        text,
                        0,
                    );
                    note.group = to.map(str::to_string);
                    if !view.live {
                        note.delivery = Delivery::Held;
                    }
                    match self.0.store.put_line(&note).await {
                        Ok(()) => {
                            self.line_announce(&note);
                            self.line_pump_later(id);
                        }
                        Err(e) => tracing::warn!(%id, error = %e, "a moved session wasn't told"),
                    }
                }
            }
        }
    }

    /// Whether the prompt `p` in session `id` is what phones said, sent in
    /// by Desk, and nothing else: one message, or several that went in as
    /// one. Its bosses were told of each as the phone's when it went.
    pub(super) fn line_phoned(&self, id: Uuid, p: &str) -> bool {
        let mut left = line::submitted(p);
        let mut st = self.0.state.lock();
        let Some(said) = st.lines.phoned.get_mut(&id) else {
            return false;
        };
        said.retain(|s| s.at.elapsed() < PHONED_FOR);
        let mut shown: Vec<Uuid> = Vec::new();
        while !left.is_empty() {
            let next = said
                .iter()
                .filter(|s| !s.text.is_empty() && !shown.contains(&s.row))
                .filter_map(|s| Some((s.row, left.strip_prefix(s.text.as_str())?)))
                .min_by_key(|(_, after)| after.len());
            let Some((row, after)) = next else {
                return false;
            };
            shown.push(row);
            left = after.trim_start();
        }
        said.retain(|s| !shown.contains(&s.row));
        !shown.is_empty()
    }

    /// `m` goes into its session as `text`: a phone's words are kept to know
    /// its prompt by.
    fn line_goes_in(&self, m: &LineMessage, text: &str) {
        let (Some(_), Some(id)) = (m.via, m.to_session()) else {
            return;
        };
        let mut st = self.0.state.lock();
        let said = st.lines.phoned.entry(id).or_default();
        said.retain(|s| s.row != m.id && s.at.elapsed() < PHONED_FOR);
        said.push(Phoned {
            row: m.id,
            text: line::submitted(&line::typable(text)).to_string(),
            at: Instant::now(),
        });
    }

    /// Takes `m` as `how` to go into its session as `text`, keeping whose
    /// words it holds and what Desk says before them; a marked one's are
    /// kept with it. The person's go in though that fails: they are told as
    /// theirs unkept.
    async fn line_take_as(
        &self,
        m: &LineMessage,
        text: &str,
        how: Delivery,
    ) -> eyre::Result<Option<LineMessage>> {
        let store = &self.0.store;
        if line::marked(m) {
            return store.line_take(m.id, how).await;
        }
        let giver = m.words.unwrap_or(Giver::Person);
        let own = line::typable(&m.text);
        let given = match text.strip_suffix(own.as_str()) {
            Some(before) => Given::around(before, &own, "", giver),
            None => Given::new(text, giver),
        };
        match store.line_take_given(m.id, how, &given).await {
            Err(e) if giver == Giver::Person => {
                tracing::warn!(message = %m.id, error = format!("{e:#}"), "couldn't keep who gave a prompt");
                store.line_take(m.id, how).await
            }
            taken => taken,
        }
    }

    /// Row `m` didn't go into its session after all.
    fn line_kept_out(st: &mut super::State, m: &LineMessage) {
        if let Some(said) = m.to_session().and_then(|id| st.lines.phoned.get_mut(&id)) {
            said.retain(|s| s.row != m.id);
        }
    }

    /// Withdraws what phones sent that they may no longer send: a removed
    /// phone's, and what has a session work of one that may no longer run
    /// things.
    pub async fn line_phones_changed(&self) -> eyre::Result<()> {
        let changed = self.0.store.line_withdraw_phones().await?;
        for m in &changed {
            tracing::info!(row = %m.id, delivery = m.delivery.as_str(), "a phone's waiting message was withdrawn, or its question asked again");
            self.line_announce(m);
        }
        if changed.iter().any(|m| m.kind == LineKind::Ask) {
            if let Some(crew) = self.reader() {
                crew.asked_again().await;
            }
        }
        Ok(())
    }

    /// Records `m` in Activity and tells every window, and what its
    /// sessions' threads are unread by.
    pub(super) fn line_announce(&self, m: &LineMessage) {
        {
            let mut st = self.0.state.lock();
            for id in [m.from_session(), m.to_session()].into_iter().flatten() {
                st.lines.seen.entry(id).or_default().heard(m);
            }
            if let Some(to) = m.to_session() {
                if m.waits() {
                    st.lines.pending.insert(to);
                }
            }
            match needs_you(m) {
                true => st.lines.for_you.insert(m.id, m.clone()),
                false => st.lines.for_you.remove(&m.id),
            };
            match m.kind == LineKind::Ask && m.asked == Some(Asked::Lapsed) {
                true => st.lines.went_ahead.insert(m.id, m.clone()),
                false => st.lines.went_ahead.remove(&m.id),
            };
            if !matches!(m.delivery, Delivery::Handed | Delivery::Delivered) {
                Self::line_kept_out(&mut st, m);
            }
            // A hand-off is judged while it is one, and a retry until it
            // has gone for good.
            if m.delivery != Delivery::Handed {
                st.lines.handoffs.remove(&m.id);
            }
            if !m.waits() {
                st.lines.retried.remove(&m.id);
            }
        }
        let _ = self.0.events.send(DeskEvent::Line {
            message: Box::new(m.clone()),
            removed: false,
        });
    }

    fn line_noted(&self, m: &LineMessage) {
        let what = crew::one_line(line::unstamped(m.headline(), &m.from.name), 120);
        let (kind, text) = match m.kind {
            LineKind::Ask => (Kind::Asked, format!("asked {} “{what}”", m.to.name)),
            LineKind::Tell => (Kind::Told, format!("told {} “{what}”", m.to.name)),
            LineKind::Answer => (Kind::Answered, format!("answered {} “{what}”", m.to.name)),
        };
        self.note(Event::new(kind, m.from.clone(), Some(m.to.clone()), text).hop(m.hop));
    }

    /// Sends on a line, as `from`, under the line's rules; delivered once
    /// its recipient can take it.
    pub async fn line_send(
        &self,
        from: impl Into<Worded>,
        send: Send,
    ) -> Result<LineMessage, LineError> {
        Ok(self.line_send_with(from, send, None).await?.0)
    }

    /// [`Self::line_send`], with how urgently: a boss's tell or ask with
    /// `urgency` to a session that is working goes into its running turn
    /// (design note §4), and what became of that is said. Urgency is a
    /// boss's to give (the person's Send now is [`When::Now`]); from anyone
    /// else, and for a reply, it is refused or unused.
    pub async fn line_send_with(
        &self,
        from: impl Into<Worded>,
        send: Send,
        urgency: Option<line::Urgency>,
    ) -> Result<(LineMessage, Option<line::Rushed>), LineError> {
        let went = self.line_send_threaded(from.into(), send, urgency, None, None);
        went.await.map(|w| (w.message, w.rushed))
    }

    /// [`Self::line_send_with`], as a reply to the line message
    /// `in_reply_to` when one is given: it says what it replies to. Under
    /// the id `named` when its sender gave it one: sent again under that, it
    /// is the message kept then ([`Self::line_sent_as`]).
    async fn line_send_threaded(
        &self,
        Worded {
            from,
            words,
            offered,
            asked_turn,
        }: Worded,
        send: Send,
        urgency: Option<line::Urgency>,
        in_reply_to: Option<Uuid>,
        named: Option<&Named>,
    ) -> Result<Went, LineError> {
        if urgency.is_some() && !matches!(from, Sender::Overseer(_)) {
            return Err(Refusal::NotYours.into());
        }
        let hop_send = send.clone();
        // The question a boss's answer answers, read with its mark.
        let mut answered = None;
        let (to, text, kind, when) = match send {
            Send::Reply { to, text } => {
                let from = from.in_words_of(words);
                return Ok(Went {
                    message: self.line_answer(to, from, text).await?,
                    rushed: None,
                    anew: true,
                });
            }
            Send::Ask { to, text, .. } => (to, text, LineKind::Ask, When::Queue),
            Send::Tell { to, text, when } => (to, text, LineKind::Tell, when),
            Send::Answer { .. } if matches!(from, Sender::Session(_)) => {
                return Err(Refusal::NotYours.into())
            }
            Send::Answer { to, text, turn } => match self.asked_now(to) {
                Some((asked, now)) if now == turn => {
                    answered = Some(asked.ask);
                    (Target::Session(to), text, LineKind::Answer, When::Queue)
                }
                _ => return Err(Refusal::Passed.into()),
            },
        };
        let text = line::typable(&text).trim().to_string();
        if text.is_empty() {
            return Err(Refusal::Missing("what to say").into());
        }
        let sessions = self.line_sessions();
        let bossed = self.bossed();
        let find = |id: Uuid| sessions.iter().find(|s| s.id == id);
        let (party, hop, group, recipient) = match &from {
            Sender::Session(id) => {
                let me = find(*id).ok_or(DeskError::NotFound)?;
                let run = self.line_run(*id);
                let hop = line::hop_of(&hop_send, run.cause, None);
                // Past its hops a chain can still ask the person: that is
                // what the refusal tells it to do.
                let checked = match to {
                    Target::Person => hop.min(crate::rooms::MAX_HOPS),
                    Target::Overseer | Target::Session(_) => hop,
                };
                let overseer = self.session_overseer(me);
                let recipient = line::reach(
                    me,
                    &to,
                    &sessions,
                    overseer.as_ref(),
                    self.line_reach(),
                    &bossed,
                )?;
                // Who it can't reach is said before any count: one over its
                // budget writing to a wrong name is told that, sends
                // nothing, and stalls on its next send that could go.
                let report = kind == LineKind::Tell && self.its_acting_boss(me.id, &recipient);
                let to_session = recipient.kind == PartyKind::Session;
                if let Err(r) = line::guard(checked, &run, to_session, report) {
                    // Only the budget its boss's answers renew is lifted
                    // by them.
                    self.line_stalled(me, &r, r == Refusal::Budget).await;
                    return Err(r.into());
                }
                (
                    Party::session(me),
                    hop,
                    me.group.as_ref().map(|g| g.id.clone()),
                    recipient,
                )
            }
            Sender::Person | Sender::Overseer(_) => {
                let (party, hop) = match &from {
                    Sender::Overseer(by) => (by.party.clone(), by.hop.max(1)),
                    _ => (Party::you(), 0),
                };
                line::hops(hop)?;
                let recipient = match to {
                    Target::Session(id) => {
                        let them = find(id).ok_or(DeskError::NotFound)?;
                        // A boss writes only to its own scope's sessions:
                        // another's is refused as one that isn't there, before
                        // anything is said of it.
                        if let Sender::Overseer(by) = &from {
                            let group = them.group.as_ref().map(|g| g.id.as_str());
                            if !self.boss_reaches(&by.party.id, group, Some(id)) {
                                return Err(Refusal::NoSuchSession(id.to_string()).into());
                            }
                            // Taken back by the person: no boss writes to
                            // it until they hand it to one again.
                            if self.taken_back(id) {
                                return Err(Refusal::TakenBack(crate::charge::left_alone(
                                    them.label(),
                                ))
                                .into());
                            }
                        }
                        if them.state == SessionState::Closed {
                            return Err(Refusal::Gone(them.label().into()).into());
                        }
                        if them.origin == Origin::External || them.caps.line == Deliver::None {
                            return Err(Refusal::Unreachable(
                                them.label().into(),
                                "it has no line from Desk",
                            )
                            .into());
                        }
                        Party::session(them)
                    }
                    Target::Person if party.kind == PartyKind::You => {
                        return Err(Refusal::Unreachable("You".into(), "that is you").into())
                    }
                    Target::Person => Party::you(),
                    Target::Overseer => match self.line_overseer(None) {
                        // An overseer never messages another.
                        Some(o) if o.id != party.id && !matches!(from, Sender::Overseer(_)) => o,
                        o => {
                            return Err(Refusal::Unreachable(
                                o.map_or_else(|| "Desk".to_string(), |o| o.name),
                                "message a session or the person",
                            )
                            .into())
                        }
                    },
                };
                (party, hop, None, recipient)
            }
        };
        let mut m = LineMessage::new(party, recipient, kind, text, hop);
        m.id = named.map_or(m.id, |n| n.id);
        m.in_reply_to = in_reply_to;
        m.words = words;
        m.offered = offered;
        m.asked_turn = asked_turn;
        if let Sender::Overseer(by) = &from {
            m.outside = self.carried_by(by);
        }
        // The person's and the overseer's to a session are its group's.
        m.group = group.or_else(|| self.line_group(&m));
        if let Send::Answer { to, turn, .. } = &hop_send {
            m.about = answered;
            self.0.state.lock().lines.answers.insert(m.id, (*to, *turn));
        }
        if let Send::Ask { chose, parts, .. } = &hop_send {
            let clean = |v: &Option<String>| {
                v.as_deref()
                    .map(|c| line::typable(c).trim().to_string())
                    .filter(|c| !c.is_empty())
            };
            m.chose = clean(chose);
            m.about = clean(&parts.about);
            m.why = clean(&parts.why);
            m.details = clean(&parts.details);
            m.shape();
        }
        let recipient = m.to_session().and_then(find).cloned();
        let steering = match &recipient {
            Some(v) => line::steering(
                when,
                matches!(from, Sender::Person),
                v.caps.steer,
                v.state,
                v.label(),
            )?,
            None => Steering::Queue,
        };
        match &recipient {
            // Shown to the person, or heard by the overseer: there now.
            None => {
                m.delivery = Delivery::Delivered;
                m.delivered_at = Some(m.at);
            }
            Some(v) if !v.live => m.delivery = Delivery::Held,
            Some(_) => {}
        }
        // How a boss's urgent words reach it, decided and counted before
        // they are kept (the count's lock held until they are).
        let plan = match (urgency, &recipient) {
            (Some(u), Some(v)) => match self.rush_plan(v, &mut m, u).await {
                Ok(p) => Some(p),
                Err(e) => {
                    self.0.state.lock().lines.answers.remove(&m.id);
                    return Err(e);
                }
            },
            _ => None,
        };
        let kept = match named {
            Some(n) => self.0.store.put_line_once(&m, &n.request).await,
            None => self.0.store.put_line(&m).await.map(|()| true),
        };
        match kept {
            Ok(true) => {}
            Ok(false) => {
                return Ok(Went {
                    message: self.line_sent_as(named).await?.ok_or(Refusal::IdTaken)?,
                    rushed: None,
                    anew: false,
                })
            }
            Err(e) => {
                self.0.state.lock().lines.answers.remove(&m.id);
                return Err(e.into());
            }
        }
        let (rushed, mark) = match plan {
            Some(p) => {
                // Kept: the next urgent send to it counts this one.
                drop(p.counted);
                (Some(p.rushed), p.mark)
            }
            None => (None, None),
        };
        // A session's question is waited on from the moment it is told of:
        // whoever takes it up (the overseer giving it to the person) finds
        // its call still waiting, not gone ahead.
        if let (Sender::Session(_), Send::Ask { wait, .. }) = (&from, &hop_send) {
            self.0
                .state
                .lock()
                .lines
                .waiting
                .insert(m.id, Waited::by_call(Instant::now() + *wait));
        }
        match &from {
            Sender::Session(id) => {
                let report = kind == LineKind::Tell && self.its_acting_boss(*id, &m.to);
                self.0
                    .state
                    .lock()
                    .lines
                    .runs
                    .entry(*id)
                    .or_default()
                    .sent_one(m.to.kind == PartyKind::Session, report);
                let what = match kind {
                    LineKind::Ask => crate::picture::What::SessionAsked,
                    _ => crate::picture::What::SessionReported,
                };
                self.picture_session_said(*id, what, &m.text, m.id);
            }
            Sender::Person => {
                if let Some(v) = &recipient {
                    self.person_spoke(v.id);
                }
            }
            // Its own boss speaking to it is the designed conversation:
            // its budget starts again.
            Sender::Overseer(by) => {
                if let Some(v) = &recipient {
                    self.boss_spoke(v.id, &by.party.id);
                }
            }
        }
        self.line_noted(&m);
        self.line_announce(&m);
        if let Some(v) = recipient {
            match (rushed, &from) {
                (Some(r), Sender::Overseer(by)) => {
                    self.rush_deliver(&mut m, v.id, r, mark, by).await?
                }
                _ => match steering {
                    Steering::Queue => self.line_pump_later(v.id),
                    Steering::PasteNow | Steering::TurnSteer => {
                        self.line_steer(&mut m, steering).await?
                    }
                },
            }
        }
        Ok(Went {
            message: m,
            rushed,
            anew: true,
        })
    }

    /// Says the person's `m` into its recipient's running turn now.
    pub(super) async fn line_steer(
        &self,
        m: &mut LineMessage,
        how: Steering,
    ) -> Result<(), LineError> {
        let Some(id) = m.to_session() else {
            return Ok(());
        };
        let text = match how {
            Steering::Queue => return Ok(()),
            Steering::PasteNow => m.text.clone(),
            Steering::TurnSteer => masked_text(&m.text),
        };
        // Said before it is sent: a refusal can come back at once, and must
        // find it said to put it back in the queue. Taken, it can't go in
        // at its turn's end too.
        let Some(taken) = self.line_take_as(m, &text, Delivery::Delivered).await? else {
            return Ok(());
        };
        *m = taken;
        self.line_goes_in(m, &text);
        self.line_announce(m);
        let sent = match how {
            Steering::PasteNow => self.type_in(id, &text, Some(&By::you())).map(drop),
            // With no observer to steer through, it goes in at the turn's
            // end.
            _ => {
                let steered = self
                    .0
                    .state
                    .lock()
                    .live
                    .get(&id)
                    .and_then(|l| l._codex.as_ref())
                    .is_some_and(|c| c.line_steers.send((m.id, text)).is_ok());
                if !steered {
                    self.line_steer_refused(id, m.id).await;
                }
                Ok(())
            }
        };
        if sent.is_err() {
            Self::line_kept_out(&mut self.0.state.lock(), m);
            self.line_steer_refused(id, m.id).await;
        }
        sent.map_err(LineError::from)
    }

    /// The line message `row` didn't go into `id`'s turn: it goes in
    /// at the next idle instead. Each refusal names its own message, so
    /// however many were said, each comes back and only it.
    pub(super) async fn line_steer_refused(&self, id: Uuid, row: Uuid) {
        let back = async {
            // Only one said to this session and not yet back: a message
            // that was taken some other way stays taken.
            let Some(m) = self.0.store.line_untake(row, &id.to_string()).await? else {
                return Ok(None);
            };
            Ok::<_, eyre::Report>(Some(m))
        };
        match back.await {
            Ok(None) => {}
            Ok(Some(m)) => {
                self.line_announce(&m);
                self.rush_refused(id, &m);
                self.line_pump_later(id);
            }
            Err(e) => {
                tracing::warn!(session = %id, error = %e, "couldn't queue a refused steer again")
            }
        }
    }

    /// Answers the question `ask` as `by`: the first answer stands. The
    /// person may answer any question asked on Desk.
    ///
    /// A reply is never refused into the void: one to a line message that
    /// is no question waiting on `by` (a plain message, or a question
    /// answered, set aside or gone ahead since) goes to whoever wrote it,
    /// as a message saying what it replies to ([`Self::line_reply_told`]).
    /// The person's own answers keep their question's rules.
    pub async fn line_answer(
        &self,
        ask: Uuid,
        by: impl Into<Worded>,
        text: String,
    ) -> Result<LineMessage, LineError> {
        self.line_answer_as(None, ask, by, text).await
    }

    /// [`Self::line_answer`], under the id `named` when its sender gave it
    /// one: sent again under that, it is the answer kept then.
    pub async fn line_answer_as(
        &self,
        named: Option<&Named>,
        ask: Uuid,
        by: impl Into<Worded>,
        text: String,
    ) -> Result<LineMessage, LineError> {
        if let Some(sent) = self.line_sent_as(named).await? {
            return Ok(sent);
        }
        let by = by.into();
        let answered = self.line_answer_ask(named, ask, by.clone(), text.clone());
        match answered.await {
            Err(LineError::Refused(r)) if line::replies_as_message(&r, by.from.replier()) => {
                self.line_reply_told(named, ask, by, text, r).await
            }
            // The same answer, sent twice at once: the other of them.
            Err(LineError::Refused(Refusal::Answered)) => match self.line_sent_as(named).await? {
                Some(sent) => Ok(sent),
                None => Err(Refusal::Answered.into()),
            },
            answered => answered,
        }
    }

    /// The person's message sent as `named` before; None when nothing was
    /// sent under its id, or it has none. Refused when something else was,
    /// and when it never goes in: they took it back, or Desk gave up on it.
    pub async fn line_sent_as(
        &self,
        named: Option<&Named>,
    ) -> Result<Option<LineMessage>, LineError> {
        let Some(named) = named else {
            return Ok(None);
        };
        let Some(request) = self.0.store.line_sent_for(named.id).await? else {
            return Ok(None);
        };
        if request != named.request {
            return Err(Refusal::IdTaken.into());
        }
        let kept = self.0.store.line_message(named.id).await?;
        let kept = kept.ok_or(Refusal::TookBack)?;
        match kept.delivery {
            Delivery::Refused | Delivery::Withdrawn | Delivery::Unreceived => {
                Err(Refusal::NeverWentIn.into())
            }
            Delivery::Queued
            | Delivery::Held
            | Delivery::Handed
            | Delivery::Noted
            | Delivery::Delivered => Ok(Some(kept)),
        }
    }

    /// `by`'s reply to the line message `to`, that answered no question
    /// waiting on it (`refused`, said again when it can't go either): a
    /// message to the one who wrote `to`, in reply to it, under the line's
    /// rules for any other message between them.
    async fn line_reply_told(
        &self,
        named: Option<&Named>,
        to: Uuid,
        by: Worded,
        text: String,
        refused: Refusal,
    ) -> Result<LineMessage, LineError> {
        // A question keeps its rules: only a plain message is replied to so.
        let Some(original) = self
            .0
            .store
            .line_message(to)
            .await?
            .filter(|m| m.kind != LineKind::Ask)
        else {
            return Err(refused.into());
        };
        let Some(target) = line::reply_target(&original, by.from.replier()) else {
            return Err(refused.into());
        };
        tracing::info!(message = %to, kind = original.kind.as_str(), "a reply to what no longer waits on its sender goes as a message in reply to it");
        let send = Send::Tell {
            to: target,
            text,
            when: When::Queue,
        };
        // Boxed: a send of a reply comes back here.
        let went = Box::pin(self.line_send_threaded(by, send, None, Some(original.id), named));
        Ok(went.await?.message)
    }

    async fn line_answer_ask(
        &self,
        named: Option<&Named>,
        ask: Uuid,
        Worded {
            from: by,
            words,
            offered,
            ..
        }: Worded,
        text: String,
    ) -> Result<LineMessage, LineError> {
        let text = line::typable(&text).trim().to_string();
        if text.is_empty() {
            return Err(Refusal::Missing("your answer").into());
        }
        let question = self
            .0
            .store
            .line_message(ask)
            .await?
            .filter(|q| q.kind == LineKind::Ask)
            .ok_or(Refusal::NoSuchAsk(ask))?;
        if question.asked == Some(Asked::Dismissed) {
            return Err(Refusal::SetAside.into());
        }
        let party = match &by {
            Sender::Session(id) if question.to_session() == Some(*id) => {
                Party::session(&self.view(*id)?)
            }
            Sender::Overseer(b)
                if question.to.kind == PartyKind::Manager
                    && question.to.id == b.party.id
                    && self.boss_reaches(
                        &b.party.id,
                        question.group.as_deref(),
                        question.from_session(),
                    ) =>
            {
                if let Some(asker) = question.from_session() {
                    self.boss_holds(asker, Some(b))?;
                    self.mode_lets(asker, Some(b))?;
                }
                b.party.clone()
            }
            Sender::Person => Party::you(),
            Sender::Session(_) | Sender::Overseer(_) => return Err(Refusal::NoSuchAsk(ask).into()),
        };
        let offered = offers(&question, &text, offered);
        let mut a = LineMessage::new(
            party,
            question.from.clone(),
            LineKind::Answer,
            text,
            question.hop,
        );
        a.id = named.map_or(a.id, |n| n.id);
        a.in_reply_to = Some(question.id);
        a.words = words;
        a.offered = offered;
        a.group = question.group.clone().or_else(|| self.line_group(&a));
        let asker = question.from_session().and_then(|id| self.view(id).ok());
        match &asker {
            Some(v) if !v.live => a.delivery = Delivery::Held,
            Some(_) => {}
            None => {
                a.delivery = Delivery::Delivered;
                a.delivered_at = Some(a.at);
            }
        }
        let request = named.map(|n| n.request.as_str());
        let asked = match self.0.store.line_answer(question.id, &a, request).await? {
            Ok(asked) => asked,
            Err(NotAnswered::Already) => return Err(Refusal::Answered.into()),
            Err(NotAnswered::NoSuchAsk) => return Err(Refusal::NoSuchAsk(ask).into()),
        };
        // What the boss owed the person on it is settled in this request.
        let (closer, why) = crate::open_item::answered_by(&a.from);
        self.close_line_item(question.id, closer, &why).await;
        match (&by, &asker) {
            (Sender::Person, Some(v)) => {
                // Their answer, not them taking the wheel: what a boss has
                // waiting for the session isn't overtaken by it.
                self.picture_person_answered(v.id, &a.text);
                self.person_spoke(v.id)
            }
            // Its answer to a question the boss that runs it asked is
            // paced by the turns that asked it, as a report is.
            (Sender::Session(id), _) => {
                let report = self.its_acting_boss(*id, &question.from);
                self.0
                    .state
                    .lock()
                    .lines
                    .runs
                    .entry(*id)
                    .or_default()
                    .sent_one(question.from.kind == PartyKind::Session, report);
            }
            // Its own boss's answer starts the asker's budget again; any
            // other overseer's counts against it: its budget holds the
            // exchange, not the overseer's.
            (Sender::Overseer(b), Some(v)) => {
                if !self.boss_spoke(v.id, &b.party.id) {
                    self.0.state.lock().lines.runs.entry(v.id).or_default().sent += 1;
                }
            }
            _ => {}
        }
        self.line_announce(&asked);
        self.line_noted(&a);
        self.line_announce(&a);
        if let Some(v) = asker {
            self.line_pump_later(v.id);
        }
        Ok(a)
    }

    /// Waits up to `wait` for the answer to `ask` a tool call waits on,
    /// and takes it as the call's result. The question stays the call's
    /// until `until`, so its answer isn't also sent as a message.
    pub(super) async fn line_wait_answer(
        &self,
        ask: Uuid,
        wait: Duration,
        until: Instant,
    ) -> Result<Option<LineMessage>, LineError> {
        self.0
            .state
            .lock()
            .lines
            .waiting
            .insert(ask, Waited::by_call(until));
        let mut rx = self.0.events.subscribe();
        // Set aside between the plugin's polls: its event has gone by.
        if self.set_aside(ask).await {
            return Ok(None);
        }
        let deadline = tokio::time::Instant::now() + wait;
        let found = loop {
            if let Some(a) = self.0.store.line_reply_to(ask).await? {
                break Some(a);
            }
            match tokio::time::timeout_at(deadline, rx.recv()).await {
                Err(_) => break None,
                Ok(Ok(DeskEvent::Line { message, .. }))
                    if message.in_reply_to == Some(ask) && message.kind == LineKind::Answer => {}
                // The person set it aside, or it never reached its
                // session: no answer is coming.
                Ok(Ok(DeskEvent::Line { message, .. }))
                    if message.id == ask
                        && (message.asked == Some(Asked::Dismissed)
                            || message.delivery == Delivery::Unreceived) =>
                {
                    break None
                }
                Ok(Ok(_)) | Ok(Err(broadcast::error::RecvError::Lagged(_))) => continue,
                Ok(Err(broadcast::error::RecvError::Closed)) => break None,
            }
        };
        let Some(answer) = found else {
            return Ok(None);
        };
        self.0.state.lock().lines.waiting.remove(&ask);
        if answer.waits() {
            if let Some(taken) = self
                .0
                .store
                .line_take(answer.id, Delivery::Delivered)
                .await?
            {
                if let Some(asker) = taken.to_session() {
                    self.run_heard(asker, &taken);
                }
                self.line_announce(&taken);
                return Ok(Some(taken));
            }
            // Kept back since it was read (its phone may no longer send it),
            // or gone in another way.
            let now = self.0.store.line_message(answer.id).await?;
            return Ok(now.filter(|a| a.delivery == Delivery::Delivered));
        }
        Ok(Some(answer))
    }

    /// What an `ask` call answers: the answer; that the person set it
    /// aside; or, once it waited all it would, that the session goes on
    /// without one, which may still come later.
    fn ask_result(m: &LineMessage, answer: Option<&LineMessage>, more: bool) -> Value {
        match answer {
            Some(a) => line::answered(a),
            None if m.asked == Some(Asked::Dismissed) => json!({
                "pending": "The person dismissed this question; carry on with your best judgement and say what you chose.",
                "id": m.id,
                "more": false,
            }),
            None if m.delivery == Delivery::Unreceived => json!({
                "pending": format!(
                    "Desk couldn't show your question reached {}'s session, so it is withdrawn. Check its last reply before you ask again, and otherwise go on with your own judgement.",
                    m.to.name
                ),
                "id": m.id,
                "more": false,
            }),
            None if !more => {
                let routed = (m.to.kind == PartyKind::You).then_some(
                    "Desk has no overseer answering sessions, so your question went to the person.",
                );
                json!({
                    "pending": format!(
                        "No answer from {} in time. Go on with your own judgement; if they answer later, it reaches you as a message quoting your question.",
                        m.to.name
                    ),
                    "id": m.id,
                    "note": routed,
                    "more": false,
                })
            }
            None => {
                let routed = (m.to.kind == PartyKind::You).then_some(
                    "Desk has no overseer answering sessions, so your question went to the person.",
                );
                json!({
                    "pending": format!(
                        "No answer from {} yet; it reaches you as a message on Desk's line when it comes.",
                        m.to.name
                    ),
                    "id": m.id,
                    "note": routed,
                    "more": more,
                })
            }
        }
    }

    /// Runs one of the line's tools for the session `caller`: the result a
    /// tool returns, or the words of its error. `step` is how long one
    /// request may wait for an answer (Desk's plugin keeps asking, through
    /// [`Self::line_await`], while the result says `more`). A result says
    /// who answers it on "desk" (`desk_now`) when that changed since it
    /// was last told.
    pub async fn line_call(
        &self,
        caller: Uuid,
        name: &str,
        input: &Value,
        step: Option<Duration>,
    ) -> Result<Value, String> {
        let result = self.line_call_now(caller, name, input, step).await?;
        Ok(self.told_now(caller, result))
    }

    /// `result`, saying who answers `caller` on "desk" (`desk_now`) when
    /// that changed since it was last told.
    fn told_now(&self, caller: Uuid, mut result: Value) -> Value {
        if let Value::Object(fields) = &mut result {
            if let Some(now) = self.line_stance_changed(caller) {
                fields.insert("desk_now".into(), now.said().into());
            }
        }
        result
    }

    /// What `caller`'s ask `m` returns at once when it is to a boss that
    /// won't answer it: no call takes its answer then.
    fn unanswered_ask(&self, caller: Uuid, m: &LineMessage) -> Option<Value> {
        let said = (m.to.kind == PartyKind::Manager)
            .then(|| self.line_stance(caller))
            .flatten()?
            .unanswered()?;
        self.no_call_waits(m.id);
        Some(json!({ "pending": said, "id": m.id, "more": false }))
    }

    /// What `caller`'s ask `m` returns ([`Self::ask_result`]), with the
    /// level of the boss it asked.
    fn ask_said(
        &self,
        caller: Uuid,
        m: &LineMessage,
        answer: Option<&LineMessage>,
        more: bool,
    ) -> Value {
        let mut result = Self::ask_result(m, answer, more);
        let level = (m.to.kind == PartyKind::Manager)
            .then(|| self.line_stance(caller))
            .flatten()
            .and_then(|s| s.level());
        if let (Value::Object(fields), Some(level)) = (&mut result, level) {
            fields.insert("level".into(), level.into());
        }
        result
    }

    async fn line_call_now(
        &self,
        caller: Uuid,
        name: &str,
        input: &Value,
        step: Option<Duration>,
    ) -> Result<Value, String> {
        let call = line::call_of(name, input).inspect_err(|e| {
            // A recall asked of what it can't name is refused before anything
            // is searched: kept in the log, as a refused read is.
            if name.starts_with("recall") {
                tracing::info!(session = %caller, tool = name, refused = %e, "a session's recall was refused as asked");
            }
        })?;
        // On a machine, Desk's memory is the person's own computer's.
        if self.0.opts.memory.machine
            && matches!(
                call,
                Call::Recall { .. } | Call::RecallRead { .. } | Call::Brief
            )
        {
            return self.memory_carried(caller, name, input).await;
        }
        let sessions = self.line_sessions();
        let say = |e: LineError| match e {
            LineError::Refused(r) => r.to_string(),
            LineError::Desk(DeskError::NotFound) => "Desk doesn't know this session.".into(),
            LineError::Desk(e) => {
                tracing::warn!(session = %caller, error = %e, "a line tool failed");
                "Desk can't be reached right now; carry on without it.".into()
            }
        };
        match call {
            Call::Ask {
                to,
                text,
                wait,
                chose,
                parts,
            } => {
                let to = line::target_of(&to, &sessions).map_err(|r| r.to_string())?;
                let m = self
                    .line_send(
                        Sender::Session(caller),
                        Send::Ask {
                            to,
                            text,
                            wait,
                            chose,
                            parts,
                        },
                    )
                    .await
                    .map_err(say)?;
                if let Some(at_once) = self.unanswered_ask(caller, &m) {
                    return Ok(at_once);
                }
                let now = wait.min(step.unwrap_or(wait));
                let answer = self
                    .line_wait_answer(m.id, now, Instant::now() + wait)
                    .await
                    .map_err(say)?;
                let more = answer.is_none() && now < wait && !self.set_aside(m.id).await;
                let m = match answer.is_none() && !more {
                    true => self.line_waited_out(m).await,
                    false => m,
                };
                Ok(self.ask_said(caller, &m, answer.as_ref(), more))
            }
            Call::Tell { to, text } => {
                let to = line::target_of(&to, &sessions).map_err(|r| r.to_string())?;
                let m = self
                    .line_send(
                        Sender::Session(caller),
                        Send::Tell {
                            to,
                            text,
                            when: When::Queue,
                        },
                    )
                    .await
                    .map_err(say)?;
                // A boss that won't answer it (it only watches, or the
                // person took the session back) keeps what it is told.
                let note = match m.delivery {
                    Delivery::Held => Some(format!(
                        "{} is stopped; it gets this when it runs again.",
                        m.to.name
                    )),
                    _ if m.to.kind == PartyKind::Manager => self
                        .line_stance(caller)
                        .filter(|s| s.unanswered().is_some())
                        .map(|s| s.said()),
                    _ => None,
                };
                Ok(json!({ "id": m.id, "delivery": m.delivery, "note": note }))
            }
            Call::Reply { to, text } => {
                // A mark is the question's to this session that it opens.
                let to = match to {
                    line::ReplyTo::Id(id) => id,
                    line::ReplyTo::Mark(mark) => self
                        .0
                        .store
                        .line_marked(&caller.to_string(), &mark)
                        .await
                        .map_err(|e| say(e.into()))?
                        .map(|m| m.id)
                        .ok_or_else(|| {
                            format!("No question to you on Desk's line has the mark {mark}.")
                        })?,
                };
                let a = self
                    .line_answer(to, Sender::Session(caller), text)
                    .await
                    .map_err(say)?;
                Ok(json!({ "id": a.id }))
            }
            Call::Ticket(call) => self.ticket_call(caller, call).await,
            Call::Recall {
                query,
                reach,
                kinds,
                limit,
            } => self.recall_call(caller, query, reach, kinds, limit).await,
            Call::RecallRead { reference } => self.recall_read_call(caller, reference).await,
            Call::Brief => self.brief_call(caller).await,
            Call::Issue(asked) => self.issue_call(caller, asked).await,
            Call::Inbox => {
                let taken = self.line_take_inbox(caller).await.map_err(say)?;
                Ok(json!({ "messages": taken }))
            }
            Call::Peers => {
                let me = sessions
                    .iter()
                    .find(|s| s.id == caller)
                    .ok_or_else(|| "Desk doesn't know this session.".to_string())?;
                // A work is listed once: the session it went on in, not
                // those it left.
                let lineage = self.lineage();
                let peers: Vec<Value> =
                    line::peers(me, &sessions, self.line_reach(), &self.bossed())
                        .into_iter()
                        .filter(|s| !lineage.handed_off(s.id))
                        .map(|s| {
                            json!({
                                "id": s.id,
                                "name": s.label(),
                                "engine": s.engine.title(),
                                "folder": s.cwd,
                                "state": s.state,
                            })
                        })
                        .collect();
                let desk = self.stance_of(me).map_or_else(
                    || "\"desk\" reaches the person's overseer".to_string(),
                    |s| s.said(),
                );
                Ok(json!({
                    "desk": desk,
                    "you": "The person: to \"you\"",
                    "sessions": peers,
                    "reach": self.line_reach(),
                }))
            }
        }
    }

    /// Keeps waiting, for Desk's plugin, on the answer to `ask` that
    /// `caller` asked.
    pub async fn line_await(
        &self,
        caller: Uuid,
        ask: Uuid,
        step: Duration,
    ) -> Result<Value, String> {
        let m = self
            .0
            .store
            .line_message(ask)
            .await
            .ok()
            .flatten()
            .filter(|m| m.from_session() == Some(caller) && m.kind == LineKind::Ask)
            .ok_or_else(|| Refusal::NoSuchAsk(ask).to_string())?;
        // Its boss stopped answering while it waited: it comes back now.
        if let Some(at_once) = self.unanswered_ask(caller, &m) {
            return Ok(self.told_now(caller, at_once));
        }
        let until = self
            .0
            .state
            .lock()
            .lines
            .waiting
            .get(&ask)
            .map_or_else(Instant::now, |w| w.until);
        let left = until.saturating_duration_since(Instant::now());
        let now = left.min(step);
        let answer = self
            .line_wait_answer(ask, now, until)
            .await
            .map_err(|e| e.to_string())?;
        let more = answer.is_none() && now < left && !self.set_aside(ask).await;
        let m = match answer.is_none() && !more {
            true => self.line_waited_out(m).await,
            false => m,
        };
        Ok(self.told_now(caller, self.ask_said(caller, &m, answer.as_ref(), more)))
    }

    /// No tool call waits on `ask` any more: the session goes on without
    /// an answer, and one given later comes as a message. A question that
    /// waited on the person no longer does. The ask as it now is.
    async fn line_waited_out(&self, ask: LineMessage) -> LineMessage {
        self.0.state.lock().lines.waiting.remove(&ask.id);
        self.line_went_ahead(ask.id).await.unwrap_or(ask)
    }

    /// `ask` went ahead without the person's answer, when it waited on
    /// them; told of. The row as it now is, when it moved.
    async fn line_went_ahead(&self, ask: Uuid) -> Option<LineMessage> {
        match self.0.store.line_went_ahead(ask, true).await {
            Ok(Some(m)) => {
                self.line_announce(&m);
                Some(m)
            }
            Ok(None) => self.0.store.line_message(ask).await.ok().flatten(),
            Err(e) => {
                tracing::warn!(%ask, error = %e, "couldn't say a question went ahead without its answer");
                None
            }
        }
    }

    /// Questions no `ask` call waits on any more stop waiting on the
    /// person: a wait that ran out with no one asking again (the turn was
    /// stopped, the engine quit), and, after a restart, any older than the
    /// longest wait.
    pub(super) async fn line_sweep_waits(&self) {
        let now = Instant::now();
        let expired: Vec<Uuid> = {
            let mut st = self.0.state.lock();
            let gone: Vec<Uuid> = st
                .lines
                .waiting
                .iter()
                .filter(|(_, w)| w.until <= now)
                .map(|(id, _)| *id)
                .collect();
            for id in &gone {
                st.lines.waiting.remove(id);
            }
            gone
        };
        for ask in expired {
            self.line_went_ahead(ask).await;
        }
        let before = Utc::now()
            - chrono::Duration::from_std(line::ASK_WAIT_MAX + PUMP_EVERY).unwrap_or_default();
        let stale = match self.0.store.line_stale_asks(before).await {
            Ok(stale) => stale,
            Err(e) => {
                tracing::warn!(error = %e, "couldn't read the questions no one waits on");
                return;
            }
        };
        for ask in stale {
            if self.0.state.lock().lines.waiting.contains_key(&ask.id) {
                continue;
            }
            self.line_went_ahead(ask.id).await;
        }
    }

    /// The person sets the question `ask` aside unanswered: it leaves what
    /// needs them, and nothing goes to the session (an `ask` call still
    /// waiting on it is told to go on).
    pub async fn line_dismiss(&self, ask: Uuid) -> Result<LineMessage, LineError> {
        match self.0.store.line_dismiss(ask).await? {
            Some(m) => {
                self.close_line_item(ask, ClosedBy::Person, crate::open_item::SET_ASIDE_WHY)
                    .await;
                self.line_announce(&m);
                Ok(m)
            }
            None => match self.0.store.line_message(ask).await? {
                Some(q) if q.kind == LineKind::Ask => Err(match q.asked {
                    Some(Asked::Answered) => Refusal::Answered,
                    Some(Asked::Dismissed) => Refusal::SetAside,
                    _ => Refusal::NotWaitingOnYou,
                }
                .into()),
                _ => Err(Refusal::NoSuchAsk(ask).into()),
            },
        }
    }

    /// Closes the boss's open item on the question `ask`, if one: a failure
    /// is logged and never fails the answer (the hub's closers catch it).
    pub async fn close_line_item(&self, ask: Uuid, by: ClosedBy, why: &str) {
        if let Err(e) = self.0.store.item_close_of_line(ask, by, why).await {
            tracing::warn!(%ask, error = %e, "closing the open item of an answered question failed");
        }
    }

    /// Whether no answer comes to the question `ask`: the person set it
    /// aside, or it never reached its session.
    async fn set_aside(&self, ask: Uuid) -> bool {
        self.0
            .store
            .line_message(ask)
            .await
            .ok()
            .flatten()
            .is_some_and(|q| {
                q.asked == Some(Asked::Dismissed) || q.delivery == Delivery::Unreceived
            })
    }

    /// Whether any session's call still waits on one of its questions.
    pub fn asks_waited_on(&self) -> bool {
        let now = Instant::now();
        self.0
            .state
            .lock()
            .lines
            .waiting
            .values()
            .any(|w| w.until > now)
    }

    /// Whether the question `ask` is still waited on.
    fn waited_on_ask(&self, ask: Uuid) -> bool {
        self.0
            .state
            .lock()
            .lines
            .waiting
            .get(&ask)
            .is_some_and(Waited::live)
    }

    /// Whether the answer `m` is one a tool call still waits on.
    pub(super) fn waited_on(&self, m: &LineMessage) -> bool {
        let st = self.0.state.lock();
        m.in_reply_to
            .and_then(|a| st.lines.waiting.get(&a))
            .is_some_and(|w| w.call && w.live())
    }

    /// No tool call takes the answer to `ask` now: it came back at once,
    /// its boss won't answer. It is still waited on for the person to be
    /// given it, and their answer goes to its session as a message.
    fn no_call_waits(&self, ask: Uuid) {
        if let Some(w) = self.0.state.lock().lines.waiting.get_mut(&ask) {
            w.call = false;
        }
    }

    /// Takes everything waiting for `caller`, as its `inbox` tool reads it.
    async fn line_take_inbox(&self, caller: Uuid) -> Result<Vec<Value>, LineError> {
        let view = self.view(caller)?;
        let mut out = Vec::new();
        for m in self.0.store.line_inbox(&caller.to_string()).await? {
            // What waits for the person (a breaker's hold, their answer,
            // their wheel) waits here too.
            if m.delivery == Delivery::Handed
                || self.waited_on(&m)
                || self.line_gate(&view, &m).is_some()
            {
                continue;
            }
            if let Some(taken) = self.0.store.line_take(m.id, Delivery::Delivered).await? {
                after_take(caller);
                if !self.still_goes_in(caller, &taken) {
                    self.put_back(caller, &taken, Delivery::Delivered).await?;
                    continue;
                }
                self.line_delivered_into(caller, &taken);
                out.push(json!({
                    "id": taken.id,
                    "from": line::label_of(&taken.from, taken.hop),
                    "kind": taken.kind,
                    "text": self.rendered(&taken).await,
                }));
            }
        }
        Ok(out)
    }

    pub(super) fn line_delivered_into(&self, id: Uuid, m: &LineMessage) {
        self.run_heard(id, m);
        self.0.state.lock().lines.answers.remove(&m.id);
        self.line_announce(m);
    }

    /// What `m` reads as to its session.
    pub(super) async fn rendered(&self, m: &LineMessage) -> String {
        let question = match m.in_reply_to {
            Some(ask) => self.0.store.line_message(ask).await.ok().flatten(),
            None => None,
        };
        line::render(m, question.as_ref().map(|q| q.headline()))
    }

    /// The next message for Desk's plugin to submit into `caller`, handed
    /// to it, waiting up to `wait` for one. One at a time, in order.
    pub async fn line_next(&self, caller: Uuid, wait: Duration) -> Option<Value> {
        self.plugin_heard_from(caller);
        let mut rx = self.0.events.subscribe();
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            match self.line_next_now(caller).await {
                Ok(Some(next)) => return Some(next),
                Ok(None) => {}
                Err(e) => {
                    tracing::warn!(session = %caller, error = %e, "couldn't read a session's line");
                    return None;
                }
            }
            loop {
                match tokio::time::timeout_at(deadline, rx.recv()).await {
                    Err(_) | Ok(Err(broadcast::error::RecvError::Closed)) => return None,
                    Ok(Ok(DeskEvent::Line { message, .. }))
                        if message.to_session() == Some(caller) =>
                    {
                        break
                    }
                    // Its turn ended: what Desk kept through it is handed
                    // now, not at the plugin's next look.
                    Ok(Ok(DeskEvent::Session { session }))
                        if session.id == caller && !line::in_turn(session.state) =>
                    {
                        break
                    }
                    Ok(Err(broadcast::error::RecvError::Lagged(_))) => break,
                    Ok(Ok(_)) => {}
                }
            }
        }
    }

    /// Why `m` mustn't go into `view` now, whatever its engine could take:
    /// a session Desk's breaker paused takes only the person's own
    /// messages; one the person drives, none of its boss's; one whose turn
    /// ended asking the person something, only theirs, a boss's that runs
    /// it, or a boss's answer ([`Send::Answer`]), which goes in as the
    /// answer. A dialog on its screen holds every message earlier, in
    /// [`line::deliverable`], until it is answered and its turn ends.
    pub(super) fn line_gate(&self, view: &SessionView, m: &LineMessage) -> Option<Wait> {
        if m.from.kind == PartyKind::You {
            return None;
        }
        if self.breaker_refuses_prompt(view.id, None).is_err() {
            return Some(Wait::Paused);
        }
        // Still in a mode that doesn't ask, from a boss that may no longer
        // keep it there: nothing but the person's goes in until Desk has
        // started it again in its own mode.
        if self.mode_ending(view.id) {
            return Some(Wait::ModeEnding);
        }
        // Nor in the permissions it was started in, once they no longer
        // fit: never read, nor cut off as it is started again.
        if self.permissions_due(view.id) {
            return Some(Wait::Restarting);
        }
        let boss = m.from.kind == PartyKind::Manager;
        // Its reply still read for whether it asks: its turn is open until
        // that is said, and what the boss said before it never answers it.
        if boss && view.reading {
            return Some(Wait::Working);
        }
        let driving = self.person_driving(view.id);
        if boss && (m.kind == LineKind::Tell || m.answers_turn()) && driving {
            return Some(Wait::PersonDriving);
        }
        // While the person drives, its boss's asks wait on their answer.
        // What its running boss said before the turn ended on a question
        // was not said to that question: the boss answers it on its own.
        // With no turn end known (none seen here yet), none was.
        let ended_at = self
            .0
            .state
            .lock()
            .live
            .get(&view.id)
            .and_then(|l| l.ended_at);
        let may_answer = boss
            && (m.answers_turn()
                || (!driving
                    && ended_at.is_some_and(|t| m.at > t)
                    && self
                        .charge_of(view.id)
                        .is_some_and(|c| c.live() && c.boss == m.from.id)));
        (view.state == SessionState::Asking && !may_answer).then_some(Wait::Asking)
    }

    /// Desk's plugin in `id`, waiting on its line, looks again now: a turn
    /// Desk kept its messages through ended without a state of its own to
    /// say so (Esc).
    pub(super) fn line_wake(&self, id: Uuid) {
        let desk = self.clone();
        tokio::spawn(async move {
            if let Ok(inbox) = desk.0.store.line_inbox(&id.to_string()).await {
                if let Some(m) = inbox.iter().find(|m| m.delivery == Delivery::Queued) {
                    desk.line_announce(m);
                }
            }
        });
    }

    /// Whether `view` is inside a turn Desk keeps its line's messages
    /// through, Desk's plugin handed none until it ends: running, working
    /// or on a dialog, and not a turn Esc ended (which Desk may still read
    /// as working, no Stop following it).
    pub(super) fn in_a_turn(&self, view: &SessionView) -> bool {
        view.live && line::in_turn(view.state) && !self.esc_ended(view.id)
    }

    /// Who a message is typed in for: the person's own, as theirs.
    pub(super) fn typed_by(m: &LineMessage) -> Option<By> {
        (m.from.kind == PartyKind::You).then(By::you)
    }

    /// Whether `taken`, taken to go into session `id`, still goes in: what
    /// the gate let through can have moved since it looked. An answer to a
    /// question that passed doesn't, nor what its boss said that waits on the
    /// person's wheel once they have taken it.
    pub(super) fn still_goes_in(&self, id: Uuid, taken: &LineMessage) -> bool {
        if taken.asked_turn.is_some_and(|turn| !self.asks_at(id, turn)) {
            return false;
        }
        if taken.from.kind != PartyKind::Manager {
            return true;
        }
        let held = taken.kind == LineKind::Tell || taken.answers_turn();
        let passed = taken.answers_turn() && !self.still_asks(id, taken);
        let wheel = held && self.person_driving(id);
        !(passed || wheel)
    }

    /// `taken` (`how`) to go into session `id`, which no longer goes in
    /// ([`Self::still_goes_in`]): back in the queue, and withdrawn there when
    /// what it answered has passed. Whether it was withdrawn.
    pub(super) async fn put_back(
        &self,
        id: Uuid,
        taken: &LineMessage,
        how: Delivery,
    ) -> Result<bool, LineError> {
        let Some(back) = self.untake(id, taken, how).await? else {
            return Ok(false);
        };
        if self.line_overtaken(&back).await {
            return Ok(true);
        }
        self.line_announce(&back);
        Ok(false)
    }

    /// `taken` (`how`) for session `id` back in the queue, as it now is:
    /// `None` when it moved on since.
    async fn untake(
        &self,
        id: Uuid,
        taken: &LineMessage,
        how: Delivery,
    ) -> Result<Option<LineMessage>, LineError> {
        Ok(match how {
            Delivery::Handed => self
                .0
                .store
                .line_requeue(Some(taken.id), None)
                .await?
                .into_iter()
                .next(),
            _ => self.0.store.line_untake(taken.id, &id.to_string()).await?,
        })
    }

    async fn line_next_now(&self, caller: Uuid) -> Result<Option<Value>, LineError> {
        let inbox = self.0.store.line_inbox(&caller.to_string()).await?;
        let at = self.line_at(self.view(caller)?, &inbox);
        let mut kept = HashMap::new();
        let mut next = None;
        for m in inbox.iter().filter(|m| m.delivery != Delivery::Handed) {
            if let Some(why) = self.line_hold(&at, m) {
                kept.insert(m.id, why);
                continue;
            }
            // Decided before the person's own words there: never handed in.
            if self.line_overtaken(m).await {
                continue;
            }
            let text = self.rendered(m).await;
            let Some(taken) = self.line_take_as(m, &text, Delivery::Handed).await? else {
                continue;
            };
            after_take(caller);
            if taken.text != m.text || !self.still_goes_in(caller, &taken) {
                self.put_back(caller, &taken, Delivery::Handed).await?;
                continue;
            }
            self.line_handed(caller, taken.id);
            self.line_announce(&taken);
            self.line_goes_in(&taken, &text);
            next = Some(json!({ "id": taken.id, "text": text }));
            break;
        }
        self.line_kept(caller, kept);
        Ok(next)
    }

    /// `id`'s rows kept from Desk's plugin this look, each with why: a
    /// reason not logged for its row before is, once.
    fn line_kept(&self, id: Uuid, kept: HashMap<Uuid, Wait>) {
        let new: Vec<(Uuid, Wait)> = {
            let mut st = self.0.state.lock();
            let before = st.lines.skipped.remove(&id).unwrap_or_default();
            let new = kept
                .iter()
                .filter(|(row, why)| before.get(row) != Some(why))
                .map(|(row, why)| (*row, *why))
                .collect();
            if !kept.is_empty() {
                st.lines.skipped.insert(id, kept);
            }
            new
        };
        // Only one held behind a hand-off never said to have gone in is
        // out of the ordinary.
        for (row, why) in new {
            match why {
                Wait::Behind => {
                    tracing::warn!(session = %id, message = %row, waiting = ?why, "a message wasn't handed to Desk's plugin: it waits")
                }
                _ => {
                    tracing::debug!(session = %id, message = %row, waiting = ?why, "a message wasn't handed to Desk's plugin: it waits")
                }
            }
        }
    }

    /// `view`'s line as `inbox` (what waits for it) has it now.
    pub(super) fn line_at(&self, view: SessionView, inbox: &[LineMessage]) -> LineAt {
        LineAt {
            typed: self.line_keystroke(view.id),
            draft: self.line_draft_held(view.id),
            plugin: self.plugin_heard(view.id),
            ahead: inbox
                .iter()
                .find(|m| m.delivery == Delivery::Handed)
                .map(|m| m.id),
            view,
        }
    }

    /// Why `m` doesn't go into its session now, as its line `at` reads:
    /// the one gate Desk's plugin is handed by, the pump types in by and
    /// the thread says why by, so whatever is kept says why. None for a
    /// row that goes in now, or isn't waiting.
    pub(super) fn line_hold(&self, at: &LineAt, m: &LineMessage) -> Option<Wait> {
        match m.delivery {
            Delivery::Held => Some(Wait::Stopped),
            Delivery::Queued => self.queued_hold(at, m),
            Delivery::Handed
            | Delivery::Delivered
            | Delivery::Refused
            | Delivery::Withdrawn
            | Delivery::Noted
            | Delivery::Unreceived => None,
        }
    }

    fn queued_hold(&self, at: &LineAt, m: &LineMessage) -> Option<Wait> {
        let view = &at.view;
        if self.waited_on(m) {
            return Some(Wait::Awaited);
        }
        if self.steered(view.id, m.id) {
            return Some(Wait::NextCall);
        }
        if view.pending.is_some() {
            return Some(Wait::Dialog);
        }
        if self.steer_reserved(view.id, m) {
            return Some(Wait::NextCall);
        }
        match line::deliverable(view, at.typed.is_some(), at.draft.is_some(), at.plugin) {
            // A turn Esc ended: the plugin takes it now.
            Err(Wait::Working)
                if at.plugin && view.caps.line == Deliver::Submit && !self.in_a_turn(view) =>
            {
                self.line_gate(view, m)
            }
            // The person at its wheel holds its boss's words past the
            // turn they wait on.
            Err(Wait::Working) if self.line_gate(view, m) == Some(Wait::PersonDriving) => {
                Some(Wait::PersonDriving)
            }
            Err(why) => Some(why),
            Ok(_) => self.line_gate(view, m),
        }
        // One on its way at a time: the order they were sent in holds.
        .or_else(|| at.ahead.filter(|ahead| *ahead != m.id).map(|_| Wait::Behind))
    }

    /// Hand-offs never shown to have gone in by `now`, lost: their marker
    /// didn't come back within [`MARK_WITHIN`] of their being said to have
    /// gone in, or of the first turn end after they were handed, or nothing
    /// was said of them in [`HANDED_FOR`] (the plugin died between taking
    /// and submitting one). Not one a session's turn may still hold
    /// ([`Self::turn_holds`]). A lost one goes again only once its
    /// session's transcript shows it isn't in, then is given up on.
    pub async fn line_requeue_stale(&self, now: DateTime<Utc>) {
        let handed = match self.0.store.line_handed_before(now).await {
            Ok(handed) => handed,
            Err(e) => {
                tracing::warn!(error = %e, "couldn't read line hand-offs");
                return;
            }
        };
        let lost: Vec<&LineMessage> = handed.iter().filter(|m| self.lost(m, now)).collect();
        for m in lost {
            if let Err(e) = self.line_lost(m, now).await {
                tracing::warn!(id = %m.id, error = %e, "couldn't put back a lost line hand-off");
            }
        }
    }

    /// Whether the hand-off `m` is lost by `now`, as its record has it
    /// (none for one handed before Desk last started), which notes its
    /// session's first turn end since.
    fn lost(&self, m: &LineMessage, now: DateTime<Utc>) -> bool {
        let Some(view) = m.to_session().and_then(|s| self.view(s).ok()) else {
            return true;
        };
        let in_turn = self.in_a_turn(&view);
        let mut st = self.0.state.lock();
        let (ends, ended_at) = st
            .live
            .get(&view.id)
            .map_or((0, None), |l| (l.ends, l.ended_at));
        let handoff = st.lines.handoffs.get_mut(&m.id).map(|h| {
            if ends > h.ends {
                h.ended.get_or_insert(ended_at.unwrap_or(now));
            }
            *h
        });
        if Self::turn_holds(in_turn, ends, handoff) {
            return false;
        }
        let taken_by = m
            .handed_at
            .filter(|_| handoff.is_none_or(|h| h.acked.is_none()))
            .map(|at| at + HANDED_FOR);
        let marked_by = handoff
            .and_then(|h| h.acked.max(h.ended))
            .map(|at| at + MARK_WITHIN);
        taken_by.max(marked_by).is_none_or(|due| due < now)
    }

    /// Whether a turn its session is in may still hold a hand-off:
    /// Claude Code keeps a prompt submitted mid-turn behind that turn and
    /// submits it as the turn ends. Not once a turn has ended since it was
    /// handed (`handoff`, with `ends` now); with no record of it (handed
    /// before Desk last started), any turn may.
    fn turn_holds(in_turn: bool, ends: u64, handoff: Option<Handoff>) -> bool {
        in_turn && handoff.is_none_or(|h| h.ends == ends)
    }

    /// `m`, handed before `now` and never shown to have gone in. Its
    /// marker in its session's transcript puts it in. Shown not to be
    /// there, it is queued to go again the first time; otherwise (a second
    /// miss, or no transcript to show it) it is given up on, its sender
    /// told: a message twice in a session is worse than one said late not
    /// to have reached it. Still handed from then: one dropped and handed
    /// again since is the new hand-off's.
    async fn line_lost(&self, m: &LineMessage, now: DateTime<Utc>) -> Result<(), LineError> {
        let Some(session) = m.to_session() else {
            return Ok(());
        };
        let shown = self.marker_in_transcript(session, m.id).await;
        if shown == Some(true) {
            tracing::info!(message = %m.id, %session, "a hand-off's marker never came back, but its session's transcript has it: it is in");
            self.line_in(session, m.id).await?;
            return Ok(());
        }
        let again = shown == Some(false) && self.0.state.lock().lines.retried.insert(m.id);
        if again {
            let back = self.0.store.line_requeue(Some(m.id), Some(now)).await?;
            if !back.is_empty() {
                tracing::warn!(message = %m.id, %session, handed_at = ?m.handed_at, "a message handed to a session never went in: it goes again once");
            }
            self.line_requeued(back).await;
        } else {
            let twice = self.0.state.lock().lines.retried.contains(&m.id);
            if let Some(gone) = self.0.store.line_unreceived(m.id, now).await? {
                tracing::warn!(message = %m.id, %session, handed_at = ?m.handed_at, transcript = ?shown, twice, "a message handed to a session was never shown to have gone in: it isn't put in again");
                self.line_announce(&gone);
                self.line_tell_sender(&gone, twice).await;
            }
        }
        Ok(())
    }

    /// Whether `session`'s transcript (Claude Code's, or Codex's rollout)
    /// holds the marker of `row`, read whole: `None` when it has none, it
    /// can't be read, or it is too long to read whole.
    async fn marker_in_transcript(&self, session: Uuid, row: Uuid) -> Option<bool> {
        let path = self.record(session).ok()?.transcript?;
        let mark = line::marker(row);
        tokio::task::spawn_blocking(move || {
            crate::transcript::mentions(std::path::Path::new(&path), &mark)
        })
        .await
        .ok()?
        .inspect_err(|e| tracing::warn!(%session, error = %e, "couldn't read a session's transcript for a marker"))
        .ok()
        .flatten()
    }

    /// Desk's plugin says what became of a message it was handed: submitted
    /// (`ok`), or dropped (the person interrupted), to go again unless its
    /// marker came back in a prompt, which put it in already
    /// ([`Self::line_heard`]). Submitted, it is in only once it is shown to
    /// be ([`Self::shown_in`]): a submit can go nowhere. One nothing can
    /// show is taken as in.
    pub async fn line_ack(&self, caller: Uuid, id: Uuid, ok: bool) -> Result<(), LineError> {
        let m = self
            .0
            .store
            .line_message(id)
            .await?
            .filter(|m| m.to_session() == Some(caller))
            .ok_or(DeskError::NotFound)?;
        match (ok, self.shown_in(caller, &m)) {
            (true, true) => {
                if m.delivery == Delivery::Handed {
                    self.line_said_in(caller, m.id);
                }
            }
            (true, false) => {
                if let Some(m) = self.0.store.line_ack(m.id).await? {
                    self.line_delivered_into(caller, &m);
                }
            }
            (false, _) => {
                let back = self.0.store.line_requeue(Some(m.id), None).await?;
                if !back.is_empty() {
                    tracing::info!(session = %caller, message = %m.id, "Desk's plugin dropped a message before it went in: it goes again");
                }
                self.line_requeued(back).await;
            }
        }
        Ok(())
    }

    /// A line message's marker came back in a prompt `id` started: it is
    /// in, at its hop, and delivered, whatever Desk's plugin says of it
    /// after (a turn interrupted as it began drops the submit, though the
    /// session has the prompt).
    pub(super) async fn line_heard(&self, id: Uuid, mark: &str) {
        self.prompts_seen_from(id);
        let heard = match self.0.store.line_marked(&id.to_string(), mark).await {
            Ok(Some(m)) => self.line_in(id, m.id).await.map(|d| d.ok_or(m)),
            Ok(None) => return,
            Err(e) => Err(e.into()),
        };
        match heard {
            Ok(Ok(_)) => {}
            Ok(Err(m)) => self.run_heard(id, &m),
            Err(e) => {
                tracing::warn!(session = %id, error = %e, "couldn't read a line message back")
            }
        }
    }

    /// `row` is shown to be in `id`: delivered, and, given up on before,
    /// said to have arrived after all. `None` when it had gone already.
    async fn line_in(&self, id: Uuid, row: Uuid) -> Result<Option<LineMessage>, LineError> {
        let Some((mut m, was)) = self.0.store.line_went_in(row).await? else {
            return Ok(None);
        };
        m.late = was == Delivery::Unreceived;
        self.line_delivered_into(id, &m);
        if m.late {
            tracing::info!(message = %m.id, session = %id, "a message given up on went in after all");
            self.line_tell_sender(&m, false).await;
        }
        Ok(Some(m))
    }

    /// What `m`'s sender, a session, is told of it: given up on (after it
    /// went `twice`, or at once), or in after all once it was (a boss hears
    /// of it from its crew).
    async fn line_tell_sender(&self, m: &LineMessage, twice: bool) {
        let Some(sender) = m.from_session() else {
            return;
        };
        let what = crew::one_line(line::unstamped(m.headline(), &m.from.name), 120);
        let to = &m.to.name;
        let text = match (m.delivery, m.kind == LineKind::Ask) {
            (Delivery::Unreceived, ask) => {
                let (noun, withdrawn, again) = match ask {
                    true => ("question", ", and your question is withdrawn", "ask again"),
                    false => ("message", "", "send it again"),
                };
                let why = match twice {
                    true => "Desk tried twice and it never showed in the session",
                    false => "Desk couldn't show it reached the session",
                };
                format!(
                    "Your {noun} to {to} (“{what}”) may never have reached it: {why}, so it won't put it in again{withdrawn}. Check its last reply before you {again}."
                )
            }
            (_, true) => format!(
                "Your question to {to} (“{what}”) reached it after all, after Desk said it never showed. It stays withdrawn: ask again only if you still need its answer."
            ),
            (_, false) => format!(
                "Your message to {to} (“{what}”) reached it after all, after Desk said it never showed: don't send it again."
            ),
        };
        let mut note = LineMessage::new(Party::desk(), m.from.clone(), LineKind::Tell, text, m.hop);
        note.group = m.group.clone().or_else(|| self.line_group(&note));
        self.line_note(sender, note).await;
    }

    /// `note` to session `to`, kept to go in once it runs.
    async fn line_note(&self, to: Uuid, mut note: LineMessage) {
        if !self.view(to).is_ok_and(|v| v.live) {
            note.delivery = Delivery::Held;
        }
        match self.0.store.put_line(&note).await {
            Ok(()) => {
                self.line_announce(&note);
                self.line_pump_later(to);
            }
            Err(e) => tracing::warn!(session = %to, error = %e, "a session wasn't told something"),
        }
    }

    /// `id` runs now: what its line held for it is delivered, soon.
    pub(super) fn line_went_live(&self, id: Uuid) {
        if self.0.state.lock().lines.pending.contains(&id) {
            self.line_pump_later(id);
        }
    }

    /// Delivers what waits for `id`, soon.
    pub(super) fn line_pump_later(&self, id: Uuid) {
        let desk = self.clone();
        tokio::spawn(async move { desk.line_pump(id).await });
    }

    /// Delivers what waits for `id` that it can take now, in order: one
    /// typed in per idle, the rest held or queued with why.
    pub(super) async fn line_pump(&self, id: Uuid) {
        let _one = self.0.line_pump.lock().await;
        if let Err(e) = self.line_pump_now(id).await {
            tracing::warn!(session = %id, error = %e, "couldn't deliver a session's line messages");
        }
    }

    async fn line_pump_now(&self, id: Uuid) -> Result<(), LineError> {
        let Ok(view) = self.view(id) else {
            self.0.state.lock().lines.pending.remove(&id);
            return Ok(());
        };
        let inbox = self.0.store.line_inbox(&id.to_string()).await?;
        if inbox.is_empty() {
            self.0.state.lock().lines.pending.remove(&id);
            return Ok(());
        }
        let at = self.line_at(view, &inbox);
        let mut typed_in = false;
        for mut m in inbox {
            // One its running turn's next tool call takes is left to it.
            if m.delivery == Delivery::Handed || self.waited_on(&m) || self.steer_reserved(id, &m) {
                continue;
            }
            // Decided before the person's own words there: never typed in.
            if self.line_overtaken(&m).await {
                continue;
            }
            let now =
                line::deliverable(&at.view, at.typed.is_some(), at.draft.is_some(), at.plugin);
            match (now, at.typed, at.draft) {
                (Err(Wait::Typing), Some(k), _) => self.line_typing(id, k),
                (Err(Wait::Draft), _, Some(DraftHold::Until(ends))) => self.line_wake_at(id, ends),
                (Err(Wait::Draft), _, Some(DraftHold::Shown)) => {
                    self.line_wake_at(id, Utc::now() + DRAFT_LOOK_EVERY)
                }
                _ => {}
            }
            let held = matches!(now, Err(Wait::Stopped));
            let wanted = if held {
                Delivery::Held
            } else {
                Delivery::Queued
            };
            if m.delivery != wanted {
                // One statement: a row taken, withdrawn or edited since
                // the inbox was read is left as it is.
                match self.0.store.line_set_waiting(m.id, wanted).await? {
                    Some(set) => {
                        self.line_announce(&set);
                        m = set;
                    }
                    None => continue,
                }
            }
            if now != Ok(Deliver::Paste) || typed_in || self.line_hold(&at, &m).is_some() {
                continue;
            }
            // In once it is shown to be, as a hand-off to Desk's plugin is
            // ([`Self::shown_in`]).
            let how = match self.shown_in(id, &m) {
                true => Delivery::Handed,
                false => Delivery::Delivered,
            };
            let text = self.rendered(&m).await;
            let Some(taken) = self.line_take_as(&m, &text, how).await? else {
                continue;
            };
            after_take(id);
            // What moved while it was taken (its words were changed, its
            // question passed, the person took the wheel) keeps it out.
            if taken.text != m.text || !self.still_goes_in(id, &taken) {
                self.put_back(id, &taken, how).await?;
                continue;
            }
            if how == Delivery::Handed {
                self.line_handed(id, taken.id);
                self.line_announce(&taken);
            }
            self.line_goes_in(&taken, &text);
            if let Err(e) = self.type_in(id, &text, Self::typed_by(&taken).as_ref()) {
                // Not typed in: it waits on.
                if let Some(back) = self.untake(id, &taken, how).await? {
                    self.line_announce(&back);
                }
                tracing::debug!(session = %id, error = %e, "a line message couldn't be typed in");
                continue;
            }
            match how {
                Delivery::Handed => self.line_said_in(id, taken.id),
                _ => self.line_delivered_into(id, &taken),
            }
            typed_in = true;
        }
        Ok(())
    }

    /// What the lines hold at the start, read before `start` returns: a
    /// snapshot read by a task running beside the first calls could be
    /// taken before a question is dismissed and laid down after it, putting
    /// the question back among what waits on the person.
    pub(super) async fn line_load(&self) {
        match self.0.store.line_waiting().await {
            Ok(rows) => {
                let mut st = self.0.state.lock();
                st.lines
                    .pending
                    .extend(rows.iter().filter_map(LineMessage::to_session));
            }
            Err(e) => tracing::warn!(error = %e, "couldn't read what waits on Desk's lines"),
        }
        // After a restart no call waits on what was asked before it.
        self.line_sweep_waits().await;
        // Nor is any session stopped: its run starts again, so what the
        // bosses were told of stalls before it no longer holds.
        if let Err(e) = self
            .0
            .store
            .item_close_of_key_prefix(
                crate::open_item::STALLED_KEY,
                ClosedBy::Lapsed,
                "Desk restarted, so the session can carry on.",
            )
            .await
        {
            tracing::warn!(error = %e, "couldn't close the stalled sessions' items from before a restart");
        }
        match self.0.store.line_open_asks(None).await {
            Ok(asks) => {
                let mut st = self.0.state.lock();
                for ask in asks {
                    if needs_you(&ask) {
                        st.lines.for_you.insert(ask.id, ask);
                    } else if ask.asked == Some(Asked::Lapsed) {
                        st.lines.went_ahead.insert(ask.id, ask);
                    }
                }
            }
            Err(e) => tracing::warn!(error = %e, "couldn't read the questions waiting on you"),
        }
        match self.0.store.line_latest().await {
            Ok(latest) => {
                let mut st = self.0.state.lock();
                for (id, for_you, new) in latest {
                    st.lines.seen.insert(id, Seen { for_you, new });
                }
            }
            Err(e) => tracing::warn!(error = %e, "couldn't read when Desk's lines were last used"),
        }
    }

    /// The pump's own loop: a session coming to its prompt (or running
    /// again) gets what waits for it, and a hand-off the plugin never
    /// finished goes again.
    pub(super) async fn line_loop(self) {
        let mut rx = self.0.events.subscribe();
        let mut tick = tokio::time::interval(PUMP_EVERY);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = self.0.cancel.cancelled() => return,
                _ = tick.tick() => {
                    self.line_requeue_stale(Utc::now()).await;
                    self.line_pump_pending().await;
                    self.line_sweep_waits().await;
                }
                ev = rx.recv() => match ev {
                    Ok(DeskEvent::Session { session }) => {
                        // Its turn ended in a mode that is ending: it goes
                        // back to its own first, and what waits for it after.
                        if self.mode_ending(session.id) {
                            self.modes_changed();
                            continue;
                        }
                        let waits = self.0.state.lock().lines.pending.contains(&session.id);
                        if waits && matches!(
                            session.state,
                            SessionState::Idle | SessionState::Done | SessionState::Asking
                                | SessionState::Starting | SessionState::Interrupted
                                | SessionState::Stopped
                        ) {
                            self.line_pump(session.id).await;
                        }
                    }
                    Ok(_) => {}
                    Err(broadcast::error::RecvError::Lagged(_)) => self.line_pump_pending().await,
                    Err(broadcast::error::RecvError::Closed) => return,
                },
            }
        }
    }

    async fn line_pump_pending(&self) {
        let pending: Vec<Uuid> = self.0.state.lock().lines.pending.iter().copied().collect();
        for id in pending {
            self.line_pump(id).await;
        }
    }

    /// `id` is being forgotten: questions to and from it are withdrawn,
    /// and whoever asked it is told.
    pub(super) async fn line_forgotten(&self, gone: &SessionView) {
        let id = gone.id;
        self.rush_forget(id);
        let asks = match self.0.store.line_open_asks(None).await {
            Ok(asks) => asks,
            Err(e) => {
                tracing::warn!(session = %id, error = %e, "couldn't withdraw a forgotten session's questions");
                return;
            }
        };
        for ask in asks {
            let to_it = ask.to_session() == Some(id);
            if !to_it && ask.from_session() != Some(id) {
                continue;
            }
            // One statement: an answer or a dismissal that came first
            // stands, and is not withdrawn over.
            let ask = match self
                .0
                .store
                .line_withdraw_ask(ask.id, &[Asked::Open, Asked::Escalated, Asked::Lapsed])
                .await
            {
                Ok(Some(ask)) => ask,
                Ok(None) => continue,
                Err(e) => {
                    tracing::warn!(error = %e, "couldn't withdraw a question");
                    continue;
                }
            };
            self.line_announce(&ask);
            let Some(asker) = ask.from_session().filter(|_| to_it) else {
                continue;
            };
            let mut note = LineMessage::new(
                Party::session(gone),
                ask.from.clone(),
                LineKind::Tell,
                format!(
                    "{} has ended, so your question “{}” to it is withdrawn.",
                    gone.label(),
                    crew::one_line(line::unstamped(ask.headline(), &ask.from.name), 120)
                ),
                ask.hop,
            );
            note.group = ask.group.clone().or_else(|| self.line_group(&note));
            self.line_note(asker, note).await;
        }
        let mut st = self.0.state.lock();
        st.lines.runs.remove(&id);
        st.lines.stalled.remove(&id);
        st.lines.spoke.remove(&id);
        st.lines.pending.remove(&id);
        st.lines.plugin.remove(&id);
        st.lines.prompted.remove(&id);
        st.lines.skipped.remove(&id);
        st.lines.typing.remove(&id);
        st.lines.wakes.remove(&id);
        st.lines.told.remove(&id);
        st.lines.phoned.remove(&id);
        st.lines
            .for_you
            .retain(|_, m| m.from_session() != Some(id) && m.to_session() != Some(id));
        st.lines
            .went_ahead
            .retain(|_, m| m.from_session() != Some(id) && m.to_session() != Some(id));
        st.lines.seen.remove(&id);
        st.lines.answers.retain(|_, (s, _)| *s != id);
    }

    /// Each of `rows`' reason to wait to go into `view` (a hand-off behind
    /// its running turn waits on that), or none while Desk holds any of them
    /// on purpose, whatever its turn ([`Wait::on_purpose`]).
    pub fn rows_wait(&self, view: &SessionView, rows: &[LineMessage]) -> Option<Vec<Option<Wait>>> {
        let in_turn = self.in_a_turn(view);
        let at = self.line_at(view.clone(), rows);
        let waits: Vec<Option<Wait>> = rows
            .iter()
            .map(|m| match m.delivery {
                Delivery::Handed if in_turn => Some(Wait::Working),
                _ => self.line_hold(&at, m),
            })
            .collect();
        let on_purpose = rows
            .iter()
            .filter_map(|m| self.line_gate(view, m))
            .chain(waits.iter().flatten().copied())
            .any(Wait::on_purpose);
        (!on_purpose).then_some(waits)
    }

    /// A session's thread, oldest first, the page before `before`; each
    /// waiting message says why it waits.
    pub async fn line_thread(
        &self,
        id: Uuid,
        before: Option<DateTime<Utc>>,
        limit: Option<i64>,
    ) -> Result<Vec<LineMessage>, DeskError> {
        let at = self.line_at_now(id).await?;
        let mut rows = self
            .0
            .store
            .line_thread(id, before, limit.unwrap_or(THREAD_MAX).clamp(1, THREAD_MAX))
            .await?;
        rows.reverse();
        for m in rows.iter_mut().filter(|m| m.to_session() == Some(id)) {
            m.waiting = self.line_hold(&at, m);
            m.actions = self.line_actions(&at.view, m);
        }
        Ok(rows)
    }

    /// Session `id`'s line, read now.
    async fn line_at_now(&self, id: Uuid) -> Result<LineAt, DeskError> {
        let view = self.view(id)?;
        let inbox = self.0.store.line_inbox(&id.to_string()).await?;
        Ok(self.line_at(view, &inbox))
    }

    /// Why `m`, sent to a session, waits now: none once it has gone.
    pub async fn line_waits(&self, m: &LineMessage) -> Option<Wait> {
        let at = match self.line_at_now(m.to_session()?).await {
            Ok(at) => at,
            Err(e) => {
                tracing::warn!(message = %m.id, error = %e, "couldn't read why a message waits");
                return None;
            }
        };
        self.line_hold(&at, m)
    }

    /// What the person can do now with `m`, to `view`, while it waits.
    fn line_actions(&self, view: &SessionView, m: &LineMessage) -> Vec<LineAction> {
        if !matches!(m.delivery, Delivery::Queued | Delivery::Held) {
            return Vec::new();
        }
        let mut can = Vec::new();
        if self.send_now_how(view, m).is_ok() {
            can.push(LineAction::SendNow);
        }
        let theirs = m.from.kind == PartyKind::You;
        if theirs {
            can.push(LineAction::Edit);
        }
        if theirs || Self::boss_word(m) {
            can.push(LineAction::Withdraw);
        }
        can
    }

    /// Whether `m` is a boss's tell or answer, which the person may take
    /// back unsent ([`Self::line_take_back`]).
    fn boss_word(m: &LineMessage) -> bool {
        m.from.kind == PartyKind::Manager && matches!(m.kind, LineKind::Tell | LineKind::Answer)
    }

    /// The person takes back `id`, waiting to go into a session: their own
    /// is gone, as if never sent; a boss's tell or answer is withdrawn
    /// unsent, kept on the line, and its boss's picture says the person
    /// took it back (an answer's question comes back to them).
    pub async fn line_take_back(&self, id: Uuid) -> Result<(), DeskError> {
        let m = self
            .0
            .store
            .line_message(id)
            .await?
            .ok_or(DeskError::NotFound)?;
        if m.from.kind == PartyKind::You {
            return self.line_edit(id, None).await;
        }
        let Some(session) = m.to_session().filter(|_| Self::boss_word(&m)) else {
            return Err(DeskError::Conflict(
                "Only your own messages and a boss's can be taken back.".into(),
            ));
        };
        match self.line_withdraw(id).await? {
            Some((withdrawn, _)) => {
                self.picture_note(
                    crate::picture::Note::new(
                        crate::picture::What::TakenBack,
                        withdrawn.text.clone(),
                    )
                    .boss(&withdrawn.from.id)
                    .session(session),
                );
                Ok(())
            }
            None => Err(DeskError::Conflict("It's already on its way.".into())),
        }
    }

    /// The person writes to a session from Desk: queued for its next idle,
    /// or `When::Now` into its running turn where its engine can take it.
    pub async fn line_post(
        &self,
        id: Uuid,
        text: String,
        when: When,
    ) -> Result<LineMessage, LineError> {
        self.line_post_as(None, id, text, when, None).await
    }

    /// [`Self::line_post`], under the id `named` when their app gave it one:
    /// sent again under that, it is the message kept then, and goes in once.
    /// In answer to what is `meant`, when that is said, it is refused once
    /// that has passed.
    pub async fn line_post_as(
        &self,
        named: Option<&Named>,
        id: Uuid,
        text: String,
        when: When,
        meant: Option<Meant>,
    ) -> Result<LineMessage, LineError> {
        if let Some(sent) = self.line_sent_as(named).await? {
            return Ok(sent);
        }
        if meant.is_some_and(|meant| !self.still_meant(id, meant)) {
            return Err(DeskError::AskedAnew.into());
        }
        let person = Worded {
            asked_turn: meant.and_then(Meant::turn),
            ..Sender::Person.into()
        };
        self.person_writes(person, named, id, text, when).await
    }

    /// `text` of the `person`, to session `id`.
    pub(super) async fn person_writes(
        &self,
        person: Worded,
        named: Option<&Named>,
        id: Uuid,
        text: String,
        when: When,
    ) -> Result<LineMessage, LineError> {
        // Theirs before it is queued: a boss's message waiting for the same
        // idle can't go in ahead of it, and in the bosses' picture before
        // anything else is done of it. (What Desk writes on the person's
        // side, a ticket's notice or an undo, goes through `line_send`
        // and isn't their words.)
        self.person_drove(id);
        let tell = Send::Tell {
            to: Target::Session(id),
            text,
            when,
        };
        let went = self
            .line_send_threaded(person, tell, None, None, named)
            .await?;
        // Taken (a refused one isn't their word to it), and once.
        if went.anew {
            self.picture_person_said(id, &went.message.text);
        }
        Ok(went.message)
    }

    /// Whether session `id` still waits on what is `meant`.
    fn still_meant(&self, id: Uuid, meant: Meant) -> bool {
        match meant {
            Meant::Turn(turn) => self.asks_at(id, turn),
            Meant::Stall(since) => {
                let st = self.0.state.lock();
                st.lines
                    .stalled
                    .get(&id)
                    .is_some_and(|s| s.since.timestamp_millis() == since.timestamp_millis())
            }
        }
    }

    /// The line message `saying` would send, sending nothing: what a phone
    /// is let send it by. None when there is nothing it says it to.
    pub async fn line_as_said(&self, saying: Words<'_>) -> Result<Option<LineMessage>, LineError> {
        let row = async |id| self.0.store.line_message(id).await;
        Ok(match saying {
            Words::To(id, text) => Some(LineMessage::new(
                Party::you(),
                Party::session(&self.view(id)?),
                LineKind::Tell,
                typed(text),
                0,
            )),
            Words::Answered { ask, text, offered } => row(ask).await?.map(|ask| {
                let offered = offers(&ask, text, offered);
                let kind = LineKind::Answer;
                let mut a = LineMessage::new(Party::you(), ask.from, kind, typed(text), ask.hop);
                a.in_reply_to = Some(ask.id);
                a.offered = offered;
                a
            }),
            Words::Changed(id, text) => row(id).await?.map(|m| LineMessage {
                text: typed(text),
                words: None,
                offered: false,
                ..m
            }),
            Words::Kept(id) => row(id).await?,
        })
    }

    /// Takes back the one message `id` a boss sent a session, while it is
    /// queued or held (an Undo of its decision): it never goes in. An
    /// answer taken back puts its question back with the person. The
    /// message as it now is, and the question put back; `None` when it is
    /// no longer waiting.
    pub async fn line_withdraw(
        &self,
        id: Uuid,
    ) -> Result<Option<(LineMessage, Option<LineMessage>)>, DeskError> {
        let back = line::Escalation {
            why: "You took back Desk's answer, so this is yours to answer.".into(),
            options: Vec::new(),
            draft: None,
        };
        let Some((withdrawn, reopened)) = self.0.store.line_withdraw_one(id, &back).await? else {
            return Ok(None);
        };
        self.0.state.lock().lines.answers.remove(&withdrawn.id);
        self.line_announce(&withdrawn);
        if let Some(q) = &reopened {
            self.line_announce(q);
        }
        Ok(Some((withdrawn, reopened)))
    }

    /// The person changes (`Some`) or takes back (`None`) a message of
    /// theirs that hasn't gone out.
    pub async fn line_edit(&self, id: Uuid, text: Option<String>) -> Result<(), DeskError> {
        let text = text.map(|t| line::typable(&t).trim().to_string());
        if text.as_deref().is_some_and(str::is_empty) {
            return Err(DeskError::Invalid("the message is empty".into()));
        }
        let via = crate::phone::speaker();
        match self.0.store.line_edit(id, text.as_deref(), via).await? {
            Some(m) => {
                let _ = self.0.events.send(DeskEvent::Line {
                    message: Box::new(m),
                    removed: text.is_none(),
                });
                Ok(())
            }
            None => match self.0.store.line_message(id).await? {
                Some(_) => Err(DeskError::Conflict("It's already on its way.".into())),
                None => Err(DeskError::NotFound),
            },
        }
    }

    /// The overseer gives the question `ask` to the person, saying why and
    /// offering `escalation`'s answers and draft. It waits on them (and
    /// still on the overseer, who may answer first).
    pub async fn line_escalate(
        &self,
        ask: Uuid,
        by: &By,
        escalation: line::Escalation,
    ) -> Result<LineMessage, LineError> {
        let mut q = self
            .0
            .store
            .line_message(ask)
            .await?
            .filter(|q| q.kind == LineKind::Ask)
            .ok_or(Refusal::NoSuchAsk(ask))?;
        match q.asked {
            Some(Asked::Open | Asked::Escalated) => {}
            // The session went on without an answer: nothing to give the
            // person now.
            Some(Asked::Lapsed) => return Err(Refusal::WentAhead.into()),
            Some(Asked::Dismissed) => return Err(Refusal::SetAside.into()),
            Some(Asked::Answered | Asked::Withdrawn) | None => return Err(Refusal::Answered.into()),
        }
        // Given to the person after its call stopped waiting: it went
        // ahead without them.
        if q.from_session().is_some() && !self.waited_on_ask(q.id) {
            return match self.0.store.line_went_ahead(q.id, false).await? {
                Some(m) => {
                    self.line_announce(&m);
                    Err(Refusal::WentAhead.into())
                }
                None => Err(Refusal::WentAhead.into()),
            };
        }
        // One statement: an answer, a dismissal or a lapse that came first
        // stands.
        let Some(given) = self.0.store.line_escalate_ask(q.id, &escalation).await? else {
            return Err(
                match self.0.store.line_message(ask).await?.and_then(|q| q.asked) {
                    Some(Asked::Lapsed) => Refusal::WentAhead,
                    Some(Asked::Dismissed) => Refusal::SetAside,
                    _ => Refusal::Answered,
                }
                .into(),
            );
        };
        q = given;
        let why = q.escalation.as_ref().map_or("", |e| e.why.as_str());
        self.note(
            by.event(
                Kind::NeedsYou,
                Some(q.from.clone()),
                format!(
                    "gave you {}'s question “{}”",
                    q.from.name,
                    crew::one_line(line::unstamped(q.headline(), &q.from.name), 120)
                ),
            )
            .reason(why)
            .hop(q.hop),
        );
        self.line_announce(&q);
        Ok(q)
    }

    /// The questions on Desk's lines waiting on the person, as the Floor
    /// counts its needs: answered by a reply.
    pub fn line_needs(&self) -> Vec<crate::floor::Need> {
        let st = self.0.state.lock();
        let stalled = st.lines.stalled.iter().map(|(id, s)| {
            let view = st.records.get(id).map(|r| Self::view_of(&st, r));
            crate::floor::Need::new(
                stall_need(*id),
                crate::floor::NeedKind::Question,
                crate::floor::Who {
                    kind: PartyKind::Session,
                    id: id.to_string(),
                    name: view
                        .as_ref()
                        .map_or_else(|| "A session".into(), |v| v.label().to_string()),
                    engine: view.as_ref().map(|v| v.engine),
                },
                s.text.clone(),
                s.since,
                crate::floor::Place::Session,
                crate::floor::Answer::Reply,
            )
        });
        st.lines
            .for_you
            .values()
            .map(need_of)
            .chain(stalled)
            .collect()
    }

    /// The questions to the person their sessions went ahead without,
    /// oldest first, until answered or set aside: what the Floor lists
    /// under "went ahead without you".
    pub fn line_went_ahead_list(&self) -> Vec<crate::floor::WentAhead> {
        let st = self.0.state.lock();
        let mut out: Vec<_> = st
            .lines
            .went_ahead
            .values()
            .map(|m| {
                let need = need_of(m).revised();
                crate::floor::WentAhead {
                    id: need.id,
                    who: need.who,
                    ask: need.ask,
                    chose: need.chose,
                    asked_at: m.at,
                    // No later than its longest wait: one found after a restart
                    // went ahead long before it was marked.
                    went_ahead_at: m.updated_at.min(
                        m.at + chrono::Duration::from_std(line::ASK_WAIT_MAX).unwrap_or_default(),
                    ),
                    revision: need.revision,
                }
            })
            .collect();
        out.sort_by_key(|w| w.asked_at);
        out
    }

    /// The person's draft for `id`, put in its prompt without sending it:
    /// typed in as a paste, with no Enter, for them to add to and send
    /// themselves. Refused while a dialog (a permission, or its CLI's own
    /// before it starts) has the terminal, where it would answer the dialog
    /// instead.
    pub fn line_draft(&self, id: Uuid, text: &str) -> Result<SessionView, DeskError> {
        let text = line::typable(text);
        if text.trim().is_empty() {
            return Err(DeskError::Invalid("there is nothing to put in".into()));
        }
        let view = self.view(id)?;
        if view.state == SessionState::Blocked {
            return Err(DeskError::Conflict(
                "It's showing a dialog in its terminal; answer that first.".into(),
            ));
        }
        self.keys_reach(id)?;
        let pty = self.attach(id)?;
        pty.write(&draft_bytes(&text))?;
        // Theirs, waiting in the prompt: nothing is typed in over it.
        pty.drafted(&text);
        Ok(view)
    }

    /// Whether `steer` lets the person's message into a working turn: what
    /// the composer offers.
    pub fn line_steers(&self, id: Uuid) -> Result<Steer, DeskError> {
        Ok(self.view(id)?.caps.steer)
    }
}

#[cfg(test)]
#[path = "line_tests.rs"]
mod tests;

/// What a test does to session `id` between a pump's take and its look
/// again: the race the look again is there for.
#[cfg(test)]
type AfterTake = Box<dyn FnOnce() + std::marker::Send>;

#[cfg(test)]
pub(super) static AFTER_TAKE: parking_lot::Mutex<Vec<(Uuid, AfterTake)>> =
    parking_lot::Mutex::new(Vec::new());

pub(super) fn after_take(id: Uuid) {
    #[cfg(test)]
    {
        let mut hooks = AFTER_TAKE.lock();
        let at = hooks.iter().position(|(s, _)| *s == id);
        let hook = at.map(|i| hooks.remove(i).1);
        drop(hooks);
        if let Some(hook) = hook {
            hook();
        }
    }
    #[cfg(not(test))]
    let _ = id;
}
