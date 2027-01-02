//! A boss relayed from the home at Act fully: the way back for its
//! decisions (designs/relayed-boss-act-fully-design.md). The home's own
//! overseer bosses a machine's sessions through the relay ([`super::relay`]),
//! which runs one way: the Mac's hub queues a call, Desk's native side
//! carries it to the machine, and the machine's answer comes back. Its
//! decisions ride the same relay, the Mac asking.
//!
//! - **On the machine** a request of a session the relayed boss runs is put
//!   in an outbox, its prompt written as any boss's is ([`super::decide`]),
//!   and waits for its answer, as a remote boss's does on its uplink
//!   ([`super::remote_decide`]).
//! - **On the Mac**, while Act fully is in force for the overseer there, its
//!   pump relays [`TAKE`] under each of its grants on each machine (its
//!   group's, or each of its plans', [`CrewHub::machine_grants_of`]). Each
//!   take hands back what waits, once, and says the home holds it at Act
//!   fully. The Mac makes one decision call on the overseer's own model for
//!   each, as for a local boss, and relays [`DECIDED`] with its text.
//! - **Held there.** A take that finds nothing waiting asks the machine to
//!   hold it (`holdMs`) for up to [`HOLD`] from when it was sent, one grant
//!   per machine at a time: a decision or a notice that comes meanwhile is
//!   handed at once, and the Mac takes again as soon as a held take is back
//!   (`held`), or without it once it is overdue ([`OVERDUE`]): a later take
//!   ends one still held. A machine that doesn't hold, or a take it didn't, is taken
//!   from every second, as before; the home's word still lasts [`FRESH`]
//!   from when each take was sent, and a lapse is told at once, a take held
//!   or not.
//! - **Both must hold.** The machine unbinds the boss only while its own
//!   grant puts it at Act fully (as a remote boss's,
//!   [`CrewHub::served_full`]) and the home said so within [`FRESH`]. A take
//!   saying it isn't in force ends it at once, and what waits is the
//!   person's. Whatever is decided is judged by the machine as it is done,
//!   under its grant, budget and Stop.
//! - **Off, or not heard.** What the home last said is kept past [`FRESH`]
//!   ([`CrewHub::home_word`]): a boss whose home isn't heard from in time
//!   doesn't act fully, as one whose home says it is off, but its sessions
//!   are told the link is down and to try again, never that a call needs
//!   the person ([`CrewHub::held_back`]). [`word_loop`] logs each time a
//!   boss starts or stops acting fully here, and why.
//! - **Off is never lost.** The Mac owes a machine it told Act fully may be
//!   on a take that says it is off, until the machine says it kept it
//!   (`offKept`), however long that takes ([`Pump::owes_off`]), its overseer
//!   turned off meanwhile or not. The machine keeps it past its hub's restart
//!   ([`CrewHub::keep_off`]), and no take sent before it says Act fully is on
//!   again, whichever came first ([`Outbox::off_since`]).
//! - **Clocks.** How old a take is, is told by two computers' clocks. When
//!   those are too far apart to tell, no word counts, and it is said to be
//!   the clocks: the machine can tell a take from the future by itself, and
//!   the Mac tells it of the other way (`clocksApart`), as only the Mac knows
//!   how long the take really took ([`clocks_apart`]).
//!
//! Both tools are the Mac hub's own: no crew tool sends them, and the
//! machine takes them only on its native relay route, from `local:<agent>`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use workforce_common::oversight::{Level, Oversight};
use workforce_desk::charge::HeldBack;
use workforce_desk::crew::MachineRefused;
use workforce_desk::grant::BossRef;
use workforce_desk::update_cadence::Saying;

use super::decide::Called;
use super::left::Left;
use super::remote_decide::Failed;
use super::served::{Ceiling, ServedStatus};
use super::CrewHub;
use crate::boss_links::decide::{Code, MAX_PROMPT};
use crate::serve::AgentService;

/// The take the Mac relays to a machine for what its boss is to decide.
pub const TAKE: &str = "crew.decisions_take";
/// The answer the Mac relays to a machine for one decision.
pub const DECIDED: &str = "crew.decided";

/// How long the home's word that Act fully is in force for its boss holds
/// on a machine.
pub(crate) const FRESH: Duration = Duration::from_secs(5);
/// How often the Mac takes from a machine while Act fully is in force,
/// when its take isn't held there.
const TAKE_EVERY: Duration = Duration::from_secs(1);
/// The longest a machine holds a take that finds nothing for its home,
/// from when it was sent: what waits, or comes, is handed at once. The
/// answer then goes back as long as the take took to come, and the next
/// take has as long to come as any take may ([`TAKE_AGE`]) within the
/// home's word ([`FRESH`]).
pub(crate) const HOLD: Duration = FRESH.saturating_sub(TAKE_AGE);
/// How long after a held take was sent the Mac takes again without its
/// answer: one slow to come back, or lost with its link, never lets the
/// home's word lapse there.
const OVERDUE: Duration = HOLD.saturating_add(Duration::from_millis(500));
/// The longest the Mac waits for a take's answer: one that slow says
/// nothing of now, and its place on the way to the machine is better the
/// next one's.
const TAKE_WITHIN: Duration = Duration::from_secs(8);
/// What a take that doesn't say Act fully is in force says beside it
/// (`why`) when nobody turned it off at home, and it only waits for a count
/// of what was spent.
const UNCONFIRMED: &str = "unconfirmed";
/// How often a machine looks at which relayed bosses act fully, to log it.
const LOOK_EVERY: Duration = Duration::from_secs(1);
/// How often, when the machine says its grant doesn't put the boss at Act
/// fully, or can't be reached.
const IDLE_EVERY: Duration = Duration::from_secs(10);
/// How long after Act fully lapses, or after its last notice for the person
/// since, the Mac still takes from the machine for what it left to them.
const NOTED_FOR: Duration = Duration::from_secs(60);
/// The longest a machine that can't be reached waits between takes, each
/// that fails in a row waiting twice as long as the last, from
/// [`IDLE_EVERY`].
const MOST_IDLE: Duration = Duration::from_secs(300);
/// How lately before a take was refused the machine answered any call, for
/// the refusal to be its own, not that it couldn't be reached.
const UP_FOR: Duration = Duration::from_secs(30);
/// How long no overseer here takes from a machine's grant before the grant
/// is given up here: one is left out for a moment as its settings are saved,
/// or its group is changed.
const GIVEN_UP_IN: Duration = Duration::from_secs(5);
/// What a machine's refusal of a take says beside why (`code`) when it has no
/// such grant for that boss: nothing there acts under it, so there is
/// nothing to tell it.
const NO_GRANT: &str = "no_grant";
/// The takes in a row that may fail before a machine is no longer taken
/// from for what it left the person, until Act fully is in force again.
const GIVEN_UP_AFTER: u32 = 6;
/// The most decisions one take hands out: no more than the Mac has room
/// to decide at once, and fewer when it says so (`most`).
const MOST_TAKEN: usize = AT_ONCE;
/// The most decisions waiting for one boss and group on a machine.
const MOST_WAITING: usize = 32;
/// The most decision calls the Mac makes for one machine's group a minute,
/// and at once.
const PER_MINUTE: usize = 30;
const AT_ONCE: usize = 3;
/// The longest answer taken, in characters.
const MAX_ANSWER: usize = 4_000;
/// The oldest a take may be when it reaches the machine, by the time the
/// Mac sent it (`sentAt`): one later than this (a courier held up) says
/// nothing of Act fully now. Within it, its word holds [`FRESH`] from when
/// it was sent, never from when it came. Assumes the two clocks agree to
/// within a second or so (both keep network time); a Mac clock behind the
/// machine's only binds the boss sooner.
const TAKE_AGE: Duration = Duration::from_millis(2_500);
/// The longest a take may be on its way to the machine, its Mac having given
/// up on it by then ([`TAKE_WITHIN`]).
const ON_ITS_WAY: Duration = TAKE_WITHIN.saturating_add(Duration::from_secs(2));
/// How far ahead of the machine's clock a take's time may be.
const AHEAD: Duration = Duration::from_millis(1_000);
/// How long after the last take that showed the two clocks too far apart a
/// machine says so.
const APART_FOR: Duration = FRESH.saturating_mul(2);
/// How long an answer waits, from when its decision began, for this home to
/// close the jobs whose work is over (GitHub is read for it): well under
/// what its machine waits, so a slow read never costs the answer.
const CLOSES_WITHIN: Duration = Duration::from_secs(15);
/// How long the overseer's model may take: 5 s under the machine's wait.
const HERE_WITHIN: Duration = super::decide::WITHIN.saturating_sub(Duration::from_secs(5));

/// How long a machine's answer that it counts the shared budget
/// ([`super::shared_budget`]) lets the Mac say Act fully is in force there.
const CONFIRMED_FOR: Duration = Duration::from_secs(10);

/// Why a decision waits at home: nobody turned Act fully off there.
const SPEND_UNREAD: &str = "its home hasn't read today's spend just now";

/// What a boss's own allow or deny is told when its home's word lapsed.
pub(super) const NOT_HEARD: &str =
    "Nothing was done: your home wasn't heard from here in time, so \
    Desk can't tell that Act fully is on. That alone doesn't make the request the person's: try \
    again in a moment.";

/// Why the Mac decides no more for a machine: Act fully lapsed for its
/// boss at home.
const NOT_AT_HOME: &str = "Act fully isn't in force for it at home";

/// A boss and group, as the machine keys its relayed decisions: the
/// boss's party (`home/<agent>`) and the group's id.
type Key = (String, String);

/// Whether `party` is a boss relayed from the home (`home/<agent>`).
pub(crate) fn relayed_party(party: &str) -> bool {
    party
        .strip_prefix(workforce_desk::grant::HOME_HUB)
        .is_some_and(|rest| rest.starts_with('/'))
}

/// The home's last word that Act fully is in force for a boss and group,
/// with what its one daily budget counts (designs/act-fully-machines-design.md).
#[derive(Debug, Clone)]
struct Home {
    /// When the home sent it.
    at: Instant,
    /// Where the home counts today from.
    from: chrono::DateTime<chrono::Utc>,
    /// What its sessions here spent since `from`, as read for that take (or
    /// since, [`CrewHub::refresh_relayed_spent`]).
    here: f64,
    /// What the home said was spent everywhere else since `from`.
    elsewhere: f64,
    /// What the home counted of each of the boss's other grants here, by
    /// group: in `elsewhere`, and perhaps behind what they said since.
    others: HashMap<String, f64>,
    /// What it takes beyond requests.
    takes: HashSet<Call>,
}

/// What the home last said of Act fully for a boss and group, kept once it
/// no longer holds.
#[derive(Debug, Clone)]
struct Last {
    /// When the home sent it, by its clock.
    sent: i64,
    /// When it came.
    came: Instant,
    said: Said,
    /// The last word that held, for what it counted as spent.
    home: Option<Home>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Said {
    /// It is in force there (also said by a take that came too late to
    /// count).
    Full,
    /// It is on there, and waits for a count: this machine's, or one that
    /// couldn't be read here.
    Unsettled,
    /// It isn't in force there.
    Off,
}

/// The home's word on Act fully for a boss and group, as it stands now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Word {
    /// In force there, said within [`FRESH`].
    Fresh,
    /// Not said in time, though the home never said it is off.
    Missing(HeldBack),
    /// The home's last word is that it isn't in force.
    Off,
}

/// Whether the two computers' clocks alone keep a take from counting: sent
/// at `sent` by the Mac's, come at `came` by the machine's (both in
/// milliseconds), its answer back `round` after it was sent. Ahead of the
/// machine by more than [`AHEAD`]; or too old by its clock ([`TAKE_AGE`]),
/// and behind it by as much even had the take been on its way there for all
/// of `round`.
fn clocks_apart(sent: i64, came: i64, round: Duration) -> bool {
    let ahead = AHEAD.as_millis() as i64;
    let gap = came.saturating_sub(sent);
    let round = i64::try_from(round.as_millis()).unwrap_or(i64::MAX);
    gap < -ahead || (gap >= TAKE_AGE.as_millis() as i64 && gap.saturating_sub(round) >= ahead)
}

/// What a machine keeps of `key`'s home having said Act fully is off, while
/// that is its last word: when that word was sent, as [`Last`] has it, and
/// what [`SaidOff`] has: the latest sent by the home's clock, and the latest
/// by one that was ahead.
pub(super) type KeptOff = Option<(i64, Option<i64>, Option<i64>)>;

/// The setting a machine keeps that `key`'s home said Act fully is off
/// under.
fn off_setting(key: &Key) -> String {
    format!("relayed_off:{}:{}", key.0, key.1)
}

/// The most any of a boss's fresh words, by grant, counts as spent: its
/// grant's spend here, what the home counted everywhere else, and what each
/// of its other grants here spent past what that word counted of it.
fn most_spent(fresh: &[(&str, &Home)]) -> Option<f64> {
    fresh
        .iter()
        .map(|(g, h)| {
            let ahead: f64 = fresh
                .iter()
                .filter(|(o, _)| o != g)
                .map(|(o, x)| (x.here - h.others.get(*o).copied().unwrap_or(0.0)).max(0.0))
                .sum();
            h.here + h.elsewhere + ahead
        })
        .reduce(f64::max)
}

/// What a relayed boss's decision call is for: a session's request, a
/// question it asks, or the plan it presents ([`super::answer`]). The home
/// answers each with its own instructions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Call {
    Request,
    Question,
    Plan,
}

impl Call {
    /// What a home takes beyond requests, which every home takes: what its
    /// take says it does, so a machine hands an older home none of the
    /// others.
    pub(crate) const BEYOND: [Self; 2] = [Self::Question, Self::Plan];

    /// How a take names it: a request's is said as none, as an older
    /// machine's is.
    fn said(self) -> Option<&'static str> {
        match self {
            Self::Request => None,
            Self::Question => Some("question"),
            Self::Plan => Some("plan"),
        }
    }

    fn of(kind: Option<&str>) -> Option<Self> {
        match kind {
            None => Some(Self::Request),
            Some(k) => Self::BEYOND.into_iter().find(|c| c.said() == Some(k)),
        }
    }

    pub(crate) fn system(self) -> &'static str {
        match self {
            Self::Request => super::decide::SYSTEM,
            Self::Question => super::answer::SYSTEM,
            Self::Plan => super::answer::PLAN_SYSTEM,
        }
    }
}

/// The session's request a relayed decision is for, as its take hands it:
/// what a home's boss that runs as one conversation is told of it, to
/// decide with `crew.decide` while its call decides it too.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Asking {
    pub session: Uuid,
    pub name: String,
    pub approval: Uuid,
    pub tool: String,
    pub detail: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
    /// Desk's class of it ([`workforce_desk::computer::boss::Class`]).
    pub class: String,
    pub since: chrono::DateTime<chrono::Utc>,
}

impl Asking {
    /// `view`'s request `p`, a `class` step, its secrets hidden.
    pub(crate) fn of(
        view: &workforce_desk::model::SessionView,
        p: &workforce_desk::model::PendingApproval,
        class: workforce_desk::computer::boss::Class,
    ) -> Self {
        let hidden = |t: &str| crate::redact::hide_secrets(t);
        Self {
            session: view.id,
            name: view.label().to_string(),
            approval: p.id,
            tool: p.tool.clone(),
            detail: hidden(&p.detail),
            why: p.why.as_deref().map(hidden),
            class: class.as_str().to_string(),
            since: p.since,
        }
    }
}

impl Asking {
    /// Whether its machine may compare it with the jobs its boss holds
    /// (R5): not one that changes nothing.
    fn may_be_compared(&self) -> bool {
        self.class != workforce_desk::computer::boss::Class::Read.as_str()
    }
}

/// The most notices for the person a machine keeps for one boss until its
/// home takes them.
const MOST_NOTES: usize = 16;
/// How long each word of a notice for the person may be.
const MAX_NOTE: usize = 1_000;
/// The most notices the Mac says in one boss's DM a minute: the rest wait
/// on the machine for later takes.
const NOTES_PER_MINUTE: usize = 6;
/// How long the Mac remembers a notice it said, so one a later take hands
/// back again is said once.
const NOTE_KEPT: Duration = Duration::from_secs(600);

/// What a boss relayed from its home leaves to the person, as its machine
/// keeps it for the home's takes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Note {
    pub id: Uuid,
    #[serde(flatten)]
    pub left: Left,
    /// It is of a session the person muted there: in their DM here only to
    /// read. A home older than this reads past it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub quiet: bool,
}

/// It with each word capped, its secrets hidden.
fn tidied(left: Left) -> Left {
    left.with_text(|t| workforce_desk::sees::capped(&crate::redact::hide_secrets(&t), MAX_NOTE))
}

/// What a machine holds of its relayed bosses' decisions.
#[derive(Default)]
pub(crate) struct Outbox {
    /// When the home last said Act fully is in force for each, and what
    /// was spent.
    homes: HashMap<Key, Home>,
    /// What each home last said, whether it still holds or not.
    last: HashMap<Key, Last>,
    /// When a take of each last showed the two clocks too far apart.
    apart: HashMap<Key, Instant>,
    /// What waits to be taken, oldest first, with the request each is for.
    queued: HashMap<Key, VecDeque<(Uuid, String, Call, Option<Asking>)>>,
    /// What each boss (`home/<agent>`) leaves to the person, oldest first,
    /// and whether a take handed it yet: each of its home's takes hands it
    /// until one says it was taken.
    notes: HashMap<String, VecDeque<(Note, bool)>>,
    /// How many of each boss's notices, never handed, made room for newer
    /// ones: each count said as a notice of its own until a take says it
    /// was taken, and one handed already never grows.
    crowded: HashMap<String, Vec<(Note, bool)>>,
    /// Who waits for each answer.
    waiting: HashMap<Uuid, Waiting>,
    /// What a take handed out: only these are answered.
    taken: HashSet<Uuid>,
    /// When the Mac sent the latest take heard for each (its `sentAt`).
    latest: HashMap<Key, i64>,
    /// What each home last said of Act fully being off, whatever it said
    /// since: a take it sent before then never says that it is on.
    offs: HashMap<Key, SaidOff>,
    /// Wakes the takes held here when something is for their homes.
    wake: Arc<tokio::sync::Notify>,
}

/// When a home last said Act fully is off.
#[derive(Debug, Clone, Copy, Default)]
struct SaidOff {
    /// The latest it was sent, by the home's clock.
    sent: Option<i64>,
    /// When the last one was heard that doesn't say when it was sent in a
    /// way to go by, and the latest such a one said lately: nothing, or a
    /// time still to come here.
    undated: Option<(Option<i64>, Instant)>,
}

/// A decision call waiting for its home's answer: whose it is, and the
/// request it is for, when it is one.
struct Waiting {
    key: Key,
    approval: Option<Uuid>,
    tx: oneshot::Sender<Result<Called, Failed>>,
}

/// A notice kept for a take, as it is handed out.
fn handed((note, handed): &mut (Note, bool)) -> Note {
    *handed = true;
    note.clone()
}

impl Outbox {
    /// Keeps `left` for `party`'s home to take. Once [`MOST_NOTES`] wait,
    /// the oldest never handed makes room (or `left` itself, when each was
    /// handed and waits to be said taken), and is counted, never lost
    /// unsaid. A request has one notice waiting to be handed: a newer one
    /// joins it ([`Left::over`]).
    fn leave(&mut self, party: &str, left: Left, quiet: bool) {
        self.wake.notify_waiters();
        let same = left.of().map(|of| of.approval);
        if let Some((older, _)) =
            self.notes
                .get_mut(party)
                .into_iter()
                .flatten()
                .find(|(n, handed)| {
                    !handed && same.is_some() && n.left.of().map(|of| of.approval) == same
                })
        {
            older.left = left.over(older.left.clone());
            older.quiet &= quiet;
            return;
        }
        let note = Note {
            id: Uuid::new_v4(),
            left,
            quiet,
        };
        let notes = self.notes.entry(party.to_string()).or_default();
        if notes.len() < MOST_NOTES {
            notes.push_back((note, false));
            return;
        }
        if let Some(oldest) = notes.iter().position(|(_, handed)| !handed) {
            notes.remove(oldest);
            notes.push_back((note, false));
        }
        let counts = self.crowded.entry(party.to_string()).or_default();
        match counts.last_mut().filter(|(_, handed)| !handed) {
            Some((
                Note {
                    left: Left::Crowded { more },
                    ..
                },
                _,
            )) => *more += 1,
            _ => counts.push((
                Note {
                    id: Uuid::new_v4(),
                    left: Left::Crowded { more: 1 },
                    quiet: false,
                },
                false,
            )),
        }
    }

    /// What `party`'s home takes now, once those it says it took (`said`)
    /// are gone, each handed from now: each notice, then each count of
    /// those that made room.
    fn notes_of(&mut self, party: &str, said: &HashSet<Uuid>) -> Vec<Note> {
        let mut out = Vec::new();
        if let Some(n) = self.notes.get_mut(party) {
            n.retain(|(note, _)| !said.contains(&note.id));
            out.extend(n.iter_mut().map(handed));
        }
        if let Some(c) = self.crowded.get_mut(party) {
            c.retain(|(note, _)| !said.contains(&note.id));
            out.extend(c.iter_mut().map(handed));
        }
        self.notes.retain(|_, n| !n.is_empty());
        self.crowded.retain(|_, c| !c.is_empty());
        out
    }

    /// Up to `most` of what waits for `key`'s home, each handed once.
    fn hand(&mut self, key: &Key, most: usize) -> Vec<Value> {
        let mut handed = Vec::new();
        while handed.len() < most {
            let Some((id, prompt, call, asking)) =
                self.queued.get_mut(key).and_then(VecDeque::pop_front)
            else {
                break;
            };
            if self.waiting.contains_key(&id) {
                self.taken.insert(id);
                let mut d = json!({"decideId": id, "prompt": prompt});
                if let Some(kind) = call.said() {
                    d["kind"] = json!(kind);
                }
                if let Some(a) = asking {
                    d["asking"] = json!(a);
                }
                handed.push(d);
            }
        }
        self.queued.retain(|_, q| !q.is_empty());
        handed
    }

    /// Whether a take for `key` sent at `sent` has more to say than when it
    /// came: a decision or a notice for its home not handed yet, its Act
    /// fully ended, or a later take heard.
    fn news(&self, key: &Key, sent: i64) -> bool {
        let unhanded = |(_, handed): &(Note, bool)| !handed;
        self.queued.get(key).is_some_and(|q| !q.is_empty())
            || self
                .notes
                .get(&key.0)
                .is_some_and(|n| n.iter().any(unhanded))
            || self
                .crowded
                .get(&key.0)
                .is_some_and(|c| c.iter().any(unhanded))
            || !self.homes.contains_key(key)
            || self.latest.get(key) != Some(&sent)
    }

    fn forget(&mut self, id: Uuid) {
        self.waiting.remove(&id);
        self.taken.remove(&id);
        for q in self.queued.values_mut() {
            q.retain(|(i, ..)| *i != id);
        }
        self.queued.retain(|_, q| !q.is_empty());
    }

    /// Ends `key`'s Act fully: what waits for it hears why.
    fn end(&mut self, key: &Key) {
        self.wake.notify_waiters();
        self.homes.remove(key);
        self.queued.remove(key);
        let why = self.lapsed(key);
        let ids: Vec<Uuid> = self
            .waiting
            .iter()
            .filter(|(_, w)| w.key == *key)
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            self.taken.remove(&id);
            if let Some(w) = self.waiting.remove(&id) {
                let _ = w.tx.send(Err(why.clone()));
            }
        }
    }

    /// `key`'s home said Act fully is off, in a take sent at `sent`, by a
    /// clock that is ahead of this computer's or not.
    fn said_off(&mut self, key: &Key, sent: Option<i64>, ahead: bool) {
        let off = self.offs.entry(key.clone()).or_default();
        match sent.filter(|_| !ahead) {
            Some(at) => off.sent = off.sent.max(Some(at)),
            None => {
                let lately = off
                    .undated
                    .filter(|(_, heard)| heard.elapsed() < ON_ITS_WAY)
                    .and_then(|(at, _)| at);
                off.undated = Some((sent.max(lately), Instant::now()));
            }
        }
    }

    /// Whether `key`'s home said Act fully is off after it sent a take at
    /// `sent`, which came at `came`: however late that was heard, and
    /// whatever was heard since, the take doesn't say it is on.
    fn off_since(&self, key: &Key, sent: Option<i64>, came: Instant) -> bool {
        self.offs.get(key).is_some_and(|off| {
            let before = |at: i64| sent.is_none_or(|s| s <= at);
            off.sent.is_some_and(before)
                // Its own clock still tells the two apart, for as long as a
                // take may be on its way: for longer, one put right since
                // would count for nothing until it caught up.
                || off.undated.is_some_and(|(at, heard)| {
                    came <= heard
                        || (came.duration_since(heard) < ON_ITS_WAY && at.is_some_and(before))
                })
        })
    }

    /// What `key`'s sessions here spent couldn't be read: its home's word
    /// ends. One that Act fully is off, heard meanwhile, stays that.
    fn unread(&mut self, key: &Key) {
        if let Some(l) = self.last.get_mut(key).filter(|l| l.said != Said::Off) {
            l.said = Said::Unsettled;
        }
        self.end(key);
    }

    /// Keeps what `key`'s home `said` in a take it sent at `sent`, unless a
    /// later one was heard.
    fn keep(&mut self, key: &Key, sent: i64, said: Said) {
        let last = self.last.get(key);
        if last.is_some_and(|l| sent < l.sent) {
            return;
        }
        let home = self.homes.get(key).or(last.and_then(|l| l.home.as_ref()));
        let home = home.cloned();
        self.last.insert(
            key.clone(),
            Last {
                sent,
                came: Instant::now(),
                said,
                home,
            },
        );
    }

    /// `key`'s home's word now.
    fn word(&self, key: &Key) -> Word {
        if self.homes.get(key).is_some_and(|h| h.at.elapsed() < FRESH) {
            return Word::Fresh;
        }
        match self.last.get(key) {
            Some(l) if l.said == Said::Off => Word::Off,
            _ if self
                .apart
                .get(key)
                .is_some_and(|at| at.elapsed() < APART_FOR) =>
            {
                Word::Missing(HeldBack::ClocksApart)
            }
            Some(l) if l.said == Said::Unsettled && l.came.elapsed() < FRESH => {
                Word::Missing(HeldBack::Settling)
            }
            _ => Word::Missing(HeldBack::LinkDown),
        }
    }

    /// Why `key`'s home decides nothing here while its word isn't fresh:
    /// Act fully is off there, or it only wasn't heard from, which passes.
    fn lapsed(&self, key: &Key) -> Failed {
        match self.word(key) {
            Word::Off => not_in_force(),
            Word::Fresh | Word::Missing(_) => not_heard(),
        }
    }

    /// The call `key` waits on for request `approval`, left waiting.
    fn waits_on(&self, key: &Key, approval: Uuid) -> Option<Uuid> {
        self.waiting
            .iter()
            .find(|(_, w)| w.key == *key && w.approval == Some(approval))
            .map(|(id, _)| *id)
    }

    /// Takes the call `key` waits on for request `approval`, handed out
    /// or not: none when none does.
    fn waiting_on(&mut self, key: &Key, approval: Uuid) -> Option<Waiting> {
        let id = self.waits_on(key, approval)?;
        let w = self.waiting.remove(&id);
        self.forget(id);
        w
    }
}

/// Its home's word isn't here, and it didn't say Act fully is off: decided
/// again once it is heard, never the person's for that.
pub(super) fn not_heard() -> Failed {
    Failed {
        why: "its home wasn't heard from in time".into(),
        code: Some(Code::Link),
    }
}

pub(super) fn not_in_force() -> Failed {
    Failed {
        why: "Act fully isn't in force for it just now".into(),
        code: Some(Code::NotInForce),
    }
}

/// Forgets a decision as its call ends, however it ends.
struct Forget<'a> {
    crew: &'a CrewHub,
    id: Uuid,
}

impl Drop for Forget<'_> {
    fn drop(&mut self) {
        self.crew.relayed.lock().forget(self.id);
    }
}

/// The jobs `input` says its boss's home holds, under `field`: none when it
/// doesn't say, or what it says can't be read.
fn jobs_in(input: &Value, field: &str) -> Option<Vec<workforce_desk::assignment::Assignment>> {
    serde_json::from_value(input.get(field)?.clone()).ok()
}

pub(super) fn key_of(boss: &BossRef, group: &str) -> Option<Key> {
    matches!(boss, BossRef::Local { .. }).then(|| (boss.party_id(), group.to_string()))
}

// ── The machine's side ──────────────────────────────────────────────────

impl CrewHub {
    /// Whether the home said, lately, that Act fully is in force for
    /// `party` (`home/<agent>`) in `group`, and that it takes `call`.
    pub(crate) fn home_takes(&self, party: &str, group: &str, call: Call) -> bool {
        self.relayed
            .lock()
            .homes
            .get(&(party.to_string(), group.to_string()))
            .is_some_and(|h| {
                h.at.elapsed() < FRESH && (call == Call::Request || h.takes.contains(&call))
            })
    }

    /// Whether the home said, lately, that Act fully is in force for
    /// `party` (`home/<agent>`) in `group`.
    pub(crate) fn home_holds_full(&self, party: &str, group: &str) -> bool {
        self.home_takes(party, group, Call::Request)
    }

    /// The home's word on Act fully for `party` (`home/<agent>`) in
    /// `group`, as it stands now.
    pub(super) fn home_word(&self, party: &str, group: &str) -> Word {
        self.relayed
            .lock()
            .word(&(party.to_string(), group.to_string()))
    }

    /// What was spent today for `party` (`home/<agent>`), as its home's last
    /// words counted it, however old: nothing when none did. Only to tell
    /// a budget spent from a home not heard from, never to act on.
    pub(super) fn relayed_spent_last(&self, party: &str) -> f64 {
        let out = self.relayed.lock();
        let last: Vec<(&str, &Home)> = out
            .last
            .iter()
            .filter(|((p, _), _)| p == party)
            .filter_map(|((_, g), l)| {
                let key = (party.to_string(), g.clone());
                Some((g.as_str(), out.homes.get(&key).or(l.home.as_ref())?))
            })
            .collect();
        most_spent(&last).unwrap_or(0.0)
    }

    /// How long ago the home's last word on `party` in `group` came.
    pub(super) fn heard_ago(&self, party: &str, group: &str) -> Option<Duration> {
        let key = (party.to_string(), group.to_string());
        let out = self.relayed.lock();
        out.last.get(&key).map(|l| l.came.elapsed())
    }

    /// What Act fully's one budget counts as spent today for `party`
    /// (`home/<agent>`), by its home's words that are still fresh: each is
    /// one grant's sessions' spend here and what the home counts everywhere
    /// else, its other grants here included, with what those have spent
    /// here past what the home last counted of them; so the most of them.
    /// None without one, so it doesn't act fully.
    pub(crate) fn relayed_spent(&self, party: &str) -> Option<f64> {
        let out = self.relayed.lock();
        let fresh: Vec<(&str, &Home)> = out
            .homes
            .iter()
            .filter(|((p, _), h)| p == party && h.at.elapsed() < FRESH)
            .map(|((_, g), h)| (g.as_str(), h))
            .collect();
        most_spent(&fresh)
    }

    /// What `group`'s sessions here spent since `from` in real money (calls
    /// a key paid for, never the person's plans); none when it can't be
    /// read.
    async fn group_spent(&self, group: &str, from: chrono::DateTime<chrono::Utc>) -> Option<f64> {
        let now = chrono::Utc::now();
        let filter = workforce_desk::ledger_store::Filter {
            seen: Some(
                self.desk
                    .seen_by(&workforce_desk::grant::scope_of_group(group)),
            ),
            ..Default::default()
        };
        match self.desk.billed_usd(from.min(now), now, &filter).await {
            Ok(usd) => super::shared_budget::usd_of(&json!(usd)),
            Err(e) => {
                tracing::warn!(%group, error = %e, "couldn't read a relayed boss's spend; Act fully waits until it can");
                None
            }
        }
    }

    /// Reads again what `party`'s sessions here spent, for each of its
    /// home's words that is still fresh, from where that word counts: after
    /// a decision, before its verdict is judged. One that can't be read
    /// ends the word.
    pub(crate) async fn refresh_relayed_spent(&self, party: &str) {
        let fresh: Vec<(Key, chrono::DateTime<chrono::Utc>)> = self
            .relayed
            .lock()
            .homes
            .iter()
            .filter(|((p, _), h)| p == party && h.at.elapsed() < FRESH)
            .map(|(k, h)| (k.clone(), h.from))
            .collect();
        for (key, from) in fresh {
            let read = self.group_spent(&key.1, from).await;
            let mut out = self.relayed.lock();
            match read {
                Some(usd) => {
                    if let Some(h) = out.homes.get_mut(&key).filter(|h| h.from == from) {
                        h.here = h.here.max(usd);
                    }
                    if let Some(h) = out.last.get_mut(&key).and_then(|l| l.home.as_mut()) {
                        if h.from == from {
                            h.here = h.here.max(usd);
                        }
                    }
                }
                None => out.unread(&key),
            }
        }
    }

    /// Keeps what the boss `party`, relayed from the home, leaves to the
    /// person, for its home's takes to say in the boss's DM there; the
    /// oldest goes first once [`MOST_NOTES`] wait. `quiet`, it is of a
    /// session they muted: there to read only.
    pub(crate) fn relayed_note(&self, party: &str, left: Left, quiet: bool) {
        self.relayed.lock().leave(party, tidied(left), quiet);
    }

    /// One decision call by `boss` (`home/<agent>`), relayed from the home,
    /// for a session of `group`, on `prompt`, for `call` (`asking`, when
    /// it is a request): the text its model answered at home, or why there
    /// is none; and the jobs its home said with it that its boss holds
    /// ([`Called::jobs`]). Its secrets are hidden before it leaves. The
    /// caller bounds how long it waits.
    pub(crate) async fn relayed_decision_call(
        &self,
        boss: &str,
        group: &str,
        prompt: &str,
        call: Call,
        asking: Option<&Asking>,
    ) -> Result<Called, Failed> {
        let prompt = crate::redact::hide_secrets(prompt);
        if prompt.chars().count() > MAX_PROMPT {
            return Err(Failed {
                why: "the request is too long for its home to decide".into(),
                code: Some(Code::TooLong),
            });
        }
        let key = (boss.to_string(), group.to_string());
        let id = Uuid::new_v4();
        let (tx, rx) = oneshot::channel();
        {
            let mut out = self.relayed.lock();
            if out.homes.get(&key).is_none_or(|h| h.at.elapsed() >= FRESH) {
                return Err(out.lapsed(&key));
            }
            let q = out.queued.entry(key.clone()).or_default();
            if q.len() >= MOST_WAITING {
                return Err(Failed {
                    why: "its home has too many decisions waiting just now".into(),
                    code: Some(Code::Paced),
                });
            }
            q.push_back((id, prompt, call, asking.cloned()));
            out.wake.notify_waiters();
            out.waiting.insert(
                id,
                Waiting {
                    key,
                    approval: asking.map(|a| a.approval),
                    tx,
                },
            );
        }
        let _forget = Forget { crew: self, id };
        rx.await.unwrap_or_else(|_| {
            Err(Failed {
                why: "its home's link went down".into(),
                code: Some(Code::Link),
            })
        })
    }

    /// The home's take for `boss`'s decisions in `group` ([`TAKE`]): it
    /// says whether Act fully is in force for it there (`inForce`, at the
    /// level `ceiling` says), where today's count starts there
    /// (`countFrom`) and what was spent everywhere but this grant here
    /// (`spentElsewhereUsd`), and is handed what waits, each once. Its
    /// answer says what the grant's sessions here spent since `countFrom`
    /// (`spentUsd`), for the home to count ([`super::shared_budget`]).
    pub(crate) async fn take_relayed(
        &self,
        boss: &BossRef,
        group: &str,
        input: &Value,
        ceiling: &Ceiling,
    ) -> (ServedStatus, Value) {
        let Some(key) = key_of(boss, group) else {
            return refused("only the home's own boss takes its decisions");
        };
        let ours = self
            .desk
            .grant_live(group)
            .is_ok_and(|g| g.boss.as_ref() == Some(boss));
        // When it came, before anything is read: its word holds from when
        // it was sent, never from when its reading ended.
        let came = Instant::now();
        let sent_at = input["sentAt"].as_i64();
        // How long ago the Mac sent it; none for one too old, from the
        // future, or that doesn't say.
        let age = input["sentAt"]
            .as_i64()
            .map(|at| chrono::Utc::now().timestamp_millis() - at)
            .filter(|ms| (-(AHEAD.as_millis() as i64)..TAKE_AGE.as_millis() as i64).contains(ms))
            .map(|ms| Duration::from_millis(ms.max(0) as u64));
        // Where the home counts today from: not ahead of the clock, and not
        // over a month back.
        let now = chrono::Utc::now();
        let from = input["countFrom"]
            .as_i64()
            .and_then(chrono::DateTime::from_timestamp_millis)
            .filter(|f| *f <= now + chrono::Duration::seconds(5))
            .filter(|f| now - *f <= chrono::Duration::days(32));
        // What was kept of its home's last word before this hub restarted
        // is read first: a take is judged by it, though still by the time
        // it came.
        let known = ours && self.read_off(&key).await;
        let here = match (ours, from) {
            (true, Some(f)) => self.group_spent(group, f).await,
            _ => None,
        };
        let elsewhere = super::shared_budget::usd_of(&input["spentElsewhereUsd"]);
        // A count that can't be read is none: what that grant spent here
        // is then all counted again, never left out.
        let others: HashMap<String, f64> = input["grantsUsd"]
            .as_object()
            .into_iter()
            .flatten()
            .filter_map(|(g, v)| Some((g.clone(), super::shared_budget::usd_of(v)?)))
            .collect();
        let on = ceiling.level == Level::Full && input["inForce"].as_bool() == Some(true);
        // On there when it was sent, and too long on its way to say so of
        // now: it neither gives the home's word nor ends one still fresh.
        let late = on
            && sent_at.is_some_and(|at| {
                now.timestamp_millis().saturating_sub(at) >= TAKE_AGE.as_millis() as i64
            });
        let in_force = known && on && age.is_some() && here.is_some() && elsewhere.is_some();
        // Only waiting for a count at home.
        let unconfirmed = input["why"].as_str() == Some(UNCONFIRMED);
        let takes: HashSet<Call> = input["takes"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|k| Call::of(Some(k.as_str()?)))
            .collect();
        let most = input["most"]
            .as_u64()
            .map_or(MOST_TAKEN, |m| (m as usize).min(MOST_TAKEN));
        let decisions: Vec<Value> = {
            let mut out = self.relayed.lock();
            // Homes not heard from within FRESH: forgotten.
            out.homes.retain(|_, h| h.at.elapsed() < FRESH);
            // Too old by the clocks alone only when its home, which knows
            // how long its takes really take, says so: a slow link looks the
            // same from here.
            let gap = sent_at.map(|at| now.timestamp_millis().saturating_sub(at));
            let apart = gap.is_some_and(|ms| {
                ms < -(AHEAD.as_millis() as i64)
                    || (ms >= TAKE_AGE.as_millis() as i64
                        && input["clocksApart"].as_bool() == Some(true))
            });
            if ours && apart {
                out.apart.insert(key.clone(), Instant::now());
            } else if age.is_some() {
                out.apart.remove(&key);
            }
            // A take the Mac sent before one already heard (held up on its
            // way, or while its spend was read) says nothing of now. A Mac
            // clock that jumps back makes its takes look late for as long:
            // Act fully there lapses within FRESH, which fails safe.
            let latest = out.latest.get(&key).copied();
            // One that says it is on, or only waits for a count, is also
            // stale once its home said, after it, that it is off, though that
            // came too late to be the latest.
            let stale = sent_at.is_some_and(|at| latest.is_some_and(|l| at < l))
                || ((on || unconfirmed) && out.off_since(&key, sent_at, came));
            // What was kept here couldn't be read: nothing that would outlast
            // an off found there later is kept of one that isn't off.
            let unread = ours && !known && (on || unconfirmed);
            // Only a take sent lately counts as the latest: one from the future
            // would hold off every take after it.
            if let Some(at) = sent_at.filter(|_| !stale && !unread && age.is_some()) {
                if out.latest.insert(key.clone(), at) != Some(at) {
                    out.wake.notify_waiters();
                }
            }
            if stale {
                Vec::new()
            } else if unread {
                out.end(&key);
                Vec::new()
            } else if late {
                if let Some(at) = sent_at.filter(|_| ours) {
                    out.keep(&key, at, Said::Full);
                }
                tracing::debug!(boss = %key.0, group = %key.1, "a take came too late to say Act fully is on");
                Vec::new()
            } else if !in_force {
                // On there but for a count is no word that it is off. An
                // older home doesn't say which: taken as off.
                let unsettled = unconfirmed || (on && from.is_some() && here.is_none());
                // From the future, its time is none to go by.
                let ahead = age.is_none() && sent_at.is_some_and(|at| at > now.timestamp_millis());
                if ours && !unsettled && (age.is_some() || !on) {
                    out.said_off(&key, sent_at, ahead);
                }
                if ours && on && ahead {
                    // On there, by a clock too far ahead for it to count: an
                    // earlier word that it is off no longer holds, and it is
                    // the clocks that nothing counts for ([`Outbox::word`]).
                    out.keep(&key, now.timestamp_millis(), Said::Full);
                } else if let Some(at) = sent_at.filter(|_| ours && age.is_some()) {
                    let said = match unsettled {
                        true => Said::Unsettled,
                        false => Said::Off,
                    };
                    out.keep(&key, at, said);
                } else if let Some(at) = sent_at.filter(|_| ours && !on && !unsettled) {
                    // Late, it is still off there. One from the future is
                    // kept as said now, or it would outlast later words.
                    out.keep(&key, at.min(now.timestamp_millis()), Said::Off);
                }
                out.end(&key);
                Vec::new()
            } else {
                let sent = age.and_then(|a| came.checked_sub(a)).unwrap_or(came);
                if let (Some(from), Some(here), Some(elsewhere)) = (from, here, elsewhere) {
                    out.homes.insert(
                        key.clone(),
                        Home {
                            at: sent,
                            from,
                            here,
                            elsewhere,
                            others,
                            takes,
                        },
                    );
                }
                if let Some(at) = sent_at {
                    out.keep(&key, at, Said::Full);
                }
                out.hand(&key, most)
            }
        };
        // Off is kept past this hub's restart before its home hears it was.
        let off_kept = ours && self.keep_off(&key).await;
        // Nothing for its home yet: held, if it asks to be, until something
        // is or its time is up: from when it was sent, as long again as it
        // took to come kept for its answer to go back. Not held for less
        // than the Mac would take again in anyway.
        let hold = input["holdMs"].as_u64().map(Duration::from_millis);
        let held_until = hold
            .zip(age)
            .filter(|_| in_force && decisions.is_empty())
            .map(|(hold, age)| hold.min(HOLD).saturating_sub(age.saturating_mul(2)))
            .filter(|held_for| *held_for >= TAKE_EVERY)
            .map(|held_for| came + held_for);
        let held = match (held_until, sent_at) {
            (Some(until), Some(sent)) => self.hold_take(&key, sent, until).await,
            _ => false,
        };
        let (decisions, here) = match (held, sent_at) {
            (true, Some(sent)) => {
                let handed = {
                    let mut out = self.relayed.lock();
                    let fresh = out.homes.get(&key).is_some_and(|h| h.at.elapsed() < FRESH)
                        && out.latest.get(&key) == Some(&sent);
                    match fresh {
                        true => out.hand(&key, most),
                        false => Vec::new(),
                    }
                };
                let here = match (ours, from) {
                    (true, Some(f)) => self.group_spent(group, f).await,
                    _ => None,
                };
                (handed, here)
            }
            _ => (decisions, here),
        };
        if !ours {
            let (status, mut body) = refused(&workforce_desk::scope::not_ours(None));
            if self.no_grant_for(boss, group) {
                body["code"] = json!(NO_GRANT);
            }
            return (status, body);
        }
        let said: HashSet<Uuid> = input["notesTaken"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str()?.parse().ok())
            .collect();
        let (notes, fresh) = {
            let mut out = self.relayed.lock();
            let fresh = out.homes.get(&key).is_some_and(|h| h.at.elapsed() < FRESH);
            (out.notes_of(&key.0, &said), fresh)
        };
        let full = in_force && fresh && self.served_full(&key.0).is_some();
        let mut body = json!({ "full": full, "decisions": decisions, "notes": notes });
        // Said to a home that asks to be held: one held takes again at once.
        if hold.is_some() {
            body["held"] = json!(held);
        }
        if !on {
            body["offKept"] = json!(off_kept);
        }
        // When it came by this machine's clock, for its home to compare.
        if sent_at.is_some() {
            body["cameAt"] = json!(now.timestamp_millis());
        }
        if let (Some(f), Some(usd)) = (from, here) {
            body["countFrom"] = json!(f.timestamp_millis());
            body["spentUsd"] = json!(usd);
        }
        (ServedStatus::Ok, body)
    }

    /// Whether no grant here names `boss` for `group`: never said while the
    /// grants couldn't be read, nor of one that only doesn't serve it now.
    fn no_grant_for(&self, boss: &BossRef, group: &str) -> bool {
        let named =
            |g: &workforce_desk::grant::Grant| g.group == group && g.boss.as_ref() == Some(boss);
        !self.desk.bosses_paused() && !self.desk.grants_bossed().iter().any(|(g, _)| named(g))
    }

    /// Keeps in the store whether `key`'s home's last word is that Act
    /// fully is off, and when it was sent, whenever either changed: whether
    /// it is, and is kept. One that couldn't be kept is said not to be, so
    /// its home says it again.
    async fn keep_off(&self, key: &Key) -> bool {
        let mut kept = self.relayed_off_kept.lock().await;
        // What is there wasn't read ([`Self::read_off`]): not written over.
        let Some(was) = kept.get(key).copied() else {
            return false;
        };
        let (off, value) = {
            let out = self.relayed.lock();
            let last = out.last.get(key).filter(|l| l.said == Said::Off);
            let said = out.offs.get(key).copied().unwrap_or_default();
            let ahead = said.undated.and_then(|(at, heard)| Some((at?, heard)));
            let off: KeptOff = last.map(|l| (l.sent, said.sent, ahead.map(|(at, _)| at)));
            let heard_ms = ahead.map(|(_, heard)| {
                chrono::Utc::now().timestamp_millis() - heard.elapsed().as_millis() as i64
            });
            let value = off.map(|(sent, latest, ahead)| {
                json!({ "sentAt": sent, "latest": latest, "ahead": ahead, "aheadHeardAt": heard_ms })
            });
            (off, value)
        };
        if was == off {
            return off.is_some();
        }
        match self
            .desk
            .store()
            .put_settings(&[(off_setting(key).as_str(), value)])
            .await
        {
            Ok(()) => {
                kept.insert(key.clone(), off);
                off.is_some()
            }
            Err(e) => {
                kept.remove(key);
                tracing::warn!(boss = %key.0, group = %key.1, error = %format!("{e:#}"), "whether a relayed boss's home said Act fully is off wasn't kept");
                false
            }
        }
    }

    /// Reads back what was kept of `key`'s home having said Act fully is off
    /// before this hub restarted ([`Self::keep_off`]), once: whether that is
    /// known now. Its last word unless one sent later was heard since.
    async fn read_off(&self, key: &Key) -> bool {
        // Held throughout: a word heard meanwhile is kept after this.
        let mut kept = self.relayed_off_kept.lock().await;
        if kept.contains_key(key) {
            return true;
        }
        let value = match self.desk.store().setting(&off_setting(key)).await {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!(boss = %key.0, group = %key.1, error = %format!("{e:#}"), "whether a relayed boss's home said Act fully is off wasn't read: tried again");
                return false;
            }
        };
        let off = value.map(|v| {
            let sent = v["sentAt"].as_i64().unwrap_or(0);
            let (latest, ahead) = (v["latest"].as_i64(), v["ahead"].as_i64());
            let ago = v["aheadHeardAt"].as_i64().map(|at| {
                chrono::Utc::now()
                    .timestamp_millis()
                    .saturating_sub(at)
                    .max(0) as u64
            });
            // One heard before this computer started was heard long ago.
            let heard = ago.and_then(|ms| Instant::now().checked_sub(Duration::from_millis(ms)));
            let mut out = self.relayed.lock();
            if latest.is_some() {
                out.said_off(key, latest, false);
            }
            if let (Some(at), Some(heard)) = (ahead, heard) {
                let off = out.offs.entry(key.clone()).or_default();
                off.undated = Some(off.undated.map_or((Some(at), heard), |(since, later)| {
                    (since.max(Some(at)), later.max(heard))
                }));
            }
            if out.last.get(key).is_none_or(|l| l.sent <= sent) {
                out.keep(key, sent, Said::Off);
            }
            (sent, latest, ahead)
        });
        kept.insert(key.clone(), off);
        true
    }

    /// [`Self::read_off`] for each grant here, whenever it is first seen, and
    /// again only if it couldn't be: its sessions are told right though its
    /// home, with nothing new to say, says nothing.
    async fn load_off(&self) {
        for (g, _) in self.desk.grants_bossed() {
            let Some(key) = g.boss.as_ref().and_then(|b| key_of(b, &g.group)) else {
                continue;
            };
            if !self.read_off(&key).await {
                return;
            }
        }
    }

    /// Holds the take for `key` sent at `sent` until something is for its
    /// home ([`Outbox::news`]) or `until`: whether it held at all.
    async fn hold_take(&self, key: &Key, sent: i64, until: Instant) -> bool {
        let wake = Arc::clone(&self.relayed.lock().wake);
        let until = tokio::time::Instant::from_std(until);
        let mut held = false;
        loop {
            let woken = wake.notified();
            tokio::pin!(woken);
            woken.as_mut().enable();
            if self.relayed.lock().news(key, sent) {
                return held;
            }
            held = true;
            if tokio::time::timeout_at(until, woken).await.is_err() {
                return held;
            }
        }
    }

    /// The home's answer for one of `boss`'s decisions in `group`
    /// ([`DECIDED`]): taken once, and only for one a take handed to that
    /// boss and group. Recorded as the boss's call.
    pub(crate) async fn relayed_decided(
        &self,
        boss: &BossRef,
        group: &str,
        input: &Value,
    ) -> (ServedStatus, Value) {
        let Some(key) = key_of(boss, group) else {
            return refused("only the home's own boss answers its decisions");
        };
        let id = input["decideId"]
            .as_str()
            .and_then(|i| i.parse::<Uuid>().ok());
        let answer = match (input["text"].as_str(), input["error"].as_str()) {
            (Some(t), _) => Ok(t.chars().take(MAX_ANSWER).collect::<String>()),
            (None, Some(e)) => Err(Failed {
                why: workforce_desk::crew::one_line(e, 160),
                code: input["code"].as_str().and_then(Code::parse),
            }),
            (None, None) => Err(Failed::from(
                "its home's answer couldn't be read".to_string(),
            )),
        };
        let said = match &answer {
            Ok(t) => workforce_desk::sees::capped(t, 500),
            Err(f) => f.why.clone(),
        };
        let answer = answer.map(|text| Called {
            jobs: jobs_in(input, "heldJobs"),
            ..Called::from(text)
        });
        let taken = id.and_then(|id| {
            let mut out = self.relayed.lock();
            let ours =
                out.waiting.get(&id).is_some_and(|w| w.key == key) && out.taken.contains(&id);
            if !ours {
                return None;
            }
            // Its home not heard from within FRESH: what it decided isn't
            // taken as said now.
            let fresh = out.homes.get(&key).is_some_and(|h| h.at.elapsed() < FRESH);
            let answer = match fresh {
                true => answer,
                false => Err(out.lapsed(&key)),
            };
            out.taken.remove(&id);
            out.waiting.remove(&id).map(|w| (w.tx, answer))
        });
        let outcome = match taken {
            Some((tx, answer)) => {
                let _ = tx.send(answer);
                "ok"
            }
            None => "refused",
        };
        let row = workforce_desk::grant_store::CallRow {
            caller: format!("boss:{}", key.0),
            boss: Some(boss.key()),
            group: Some(group.to_string()),
            tool: DECIDED,
            input: json!({"decideId": id,
                          "code": input["code"].as_str().and_then(Code::parse).map(Code::as_str)})
            .to_string(),
            input_hash: {
                use sha2::Digest;
                hex::encode(sha2::Sha256::digest(input.to_string().as_bytes()))
            },
            outcome,
            said: Some(said),
            result: json!({}),
        };
        if let Err(e) = self.desk.store().boss_call(&row).await {
            tracing::warn!(
                error = format!("{e:#}"),
                "a relayed decision's answer wasn't recorded"
            );
        }
        match outcome {
            "ok" => (ServedStatus::Ok, json!({"taken": true})),
            _ => refused("no decision waits for that answer"),
        }
    }

    /// `boss`'s own call on request `approval` of a session of `group`,
    /// relayed from one of its turns at home (`crew.decide`): taken by the
    /// decision call waiting on it here as its home's answer, so it is
    /// judged and done as that answer is, by the jobs `input`, the call's,
    /// carries. An allow of what can't be taken back that carries none is
    /// refused, and the call waits on. None when no call waits on it.
    pub(crate) fn relayed_decided_in_turn(
        &self,
        boss: &BossRef,
        group: &str,
        approval: Uuid,
        allow: bool,
        reason: &str,
        input: &Value,
    ) -> Option<(ServedStatus, Value)> {
        let key = key_of(boss, group)?;
        // The jobs its home holds come with an allow, as with its answer to
        // a decision (R5): the request is compared with these.
        let jobs = jobs_in(input, super::assignments::HELD_JOBS);
        let unsaid = allow
            && jobs.is_none()
            && self.desk.list().into_iter().any(|v| {
                v.pending
                    .is_some_and(|p| p.id == approval && super::assignments::cant_be_undone(&p))
            });
        let (waiting, lapsed) = {
            let mut out = self.relayed.lock();
            if unsaid && out.waits_on(&key, approval).is_some() {
                tracing::warn!(boss = %key.0, request = %approval, "a boss's own allow came without its home's jobs: refused, and its decision call waits on");
                return Some(refused(
                    "Not allowed: its home didn't say which jobs its sessions hold, and this looks \
                     like it can't be taken back. Nothing was done: your decision call still has it.",
                ));
            }
            let fresh = out.homes.get(&key).is_some_and(|h| h.at.elapsed() < FRESH);
            let lapsed = (!fresh).then(|| out.lapsed(&key));
            (out.waiting_on(&key, approval)?, lapsed)
        };
        let word = if allow { "ALLOW" } else { "DENY" };
        let verdict = format!(
            "{word}: {}",
            workforce_desk::crew::one_line(reason, MAX_ANSWER)
        );
        let off = lapsed.as_ref().is_some_and(|f| *f == not_in_force());
        let _ = waiting.tx.send(match &lapsed {
            None => Ok(Called {
                jobs,
                ..Called::from(verdict)
            }),
            Some(f) => Err(f.clone()),
        });
        Some(match lapsed.is_none() {
            true => (
                ServedStatus::Ok,
                json!({"said": "Taken as your decision: Desk here checks it and does it as it does your decision call's. If it merges a pull request whose checks have failed, are unfinished or can't be read by then, or that Desk can't tell, it is denied and only its session is told why: neither you nor the person is. The person hears if Desk holds it for them."}),
            ),
            false if off => refused(
                "Act fully isn't in force for you here just now, so the request is the person's.",
            ),
            false => refused(NOT_HEARD),
        })
    }
}

pub(super) fn refused(why: &str) -> (ServedStatus, Value) {
    (ServedStatus::Refused, json!({ "error": why }))
}

/// Logs, on a machine, each time a boss relayed from its home starts or
/// stops acting fully here, and why: a word that lapses does nothing by
/// itself, so nothing else would say so.
pub(crate) async fn word_loop(crew: Arc<CrewHub>, cancel: CancellationToken) {
    let mut acts: HashMap<String, (bool, Instant)> = HashMap::new();
    let mut tick = tokio::time::interval(LOOK_EVERY);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            () = cancel.cancelled() => return,
            _ = tick.tick() => {}
        }
        crew.load_off().await;
        let bosses: HashSet<String> = crew
            .desk
            .grants_bossed()
            .into_iter()
            .filter(|(_, not_live)| not_live.is_none())
            .filter_map(|(g, _)| Some(g.boss.as_ref()?.party_id()))
            .filter(|b| relayed_party(b))
            .collect();
        for (boss, (full, since)) in &acts {
            if *full && !bosses.contains(boss) {
                tracing::warn!(%boss, why = "no live grant names it", for_s = since.elapsed().as_secs(), "a relayed boss stopped acting fully here");
            }
        }
        acts.retain(|b, _| bosses.contains(b));
        for boss in bosses {
            let full = crew.served_full(&boss).is_some();
            let was = acts.get(&boss).copied();
            if was.map(|(f, _)| f) == Some(full) {
                continue;
            }
            let for_s = was.map(|(_, since)| since.elapsed().as_secs());
            acts.insert(boss.clone(), (full, Instant::now()));
            if full {
                tracing::info!(%boss, stopped_for_s = for_s, "a relayed boss acts fully here: its home says so, and its grants allow it");
                continue;
            }
            let (group, why) = crew.why_not_full(&boss);
            let heard_ms = crew
                .heard_ago(&boss, &group)
                .map(|ago| ago.as_millis() as u64);
            tracing::warn!(%boss, %group, %why, last_word_ms_ago = heard_ms, acted_for_s = for_s, "a relayed boss doesn't act fully here");
        }
    }
}

// ── The Mac's side ──────────────────────────────────────────────────────

/// One machine's group, as the Mac's pump keeps it.
struct Pump {
    /// When to take next.
    next: Instant,
    /// A take is out.
    busy: bool,
    /// The take out asked the machine to hold it ([`HOLD`]): when it is
    /// overdue, its answer slow to come back, and another is taken.
    holding: Option<Instant>,
    /// When the take out, held or not, is taken again without its answer
    /// while Act fully is in force ([`OVERDUE`]): one lost on its way never
    /// lets the home's word lapse there for as long as it is waited for.
    overdue: Option<Instant>,
    /// The latest take begun: one that ends after a later one began (a
    /// lapse told while a take was held) leaves the pump to the later.
    took: u64,
    /// The last take said Act fully is in force.
    said: bool,
    /// Until when it is still taken, Act fully having lapsed, for the
    /// notices the machine leaves the person ([`NOTED_FOR`]).
    noting: Option<Instant>,
    /// When the machine last answered with its spend for the count that
    /// starts then ([`super::shared_budget`]): only a machine that counts
    /// the one budget is told Act fully is in force, within
    /// [`CONFIRMED_FOR`] of its answer.
    counts: Option<(chrono::DateTime<chrono::Utc>, Instant)>,
    /// The decision calls made lately, and the room for them at once.
    calls: VecDeque<Instant>,
    at_once: Arc<tokio::sync::Semaphore>,
    /// The notices for the person the last takes handed that were said,
    /// for the next take to say were taken.
    notes_taken: Vec<Uuid>,
    /// The machine may keep notices for the person not yet said taken:
    /// its last take handed some, or none reached it yet.
    notes_waiting: bool,
    /// The takes in a row that didn't reach the machine, and when the last
    /// of them began.
    failed: u32,
    unreached: Option<Instant>,
    /// The takes in a row that were refused ([`Taken::Refused`]).
    refused: u32,
    /// The takes in a row that said Act fully is off, and were answered with
    /// nothing of it being kept: an older machine's Desk holds that in memory
    /// alone. Told now and then until it is updated, and keeps it.
    unkept: u32,
    /// When the last take was begun, if Act fully wasn't in force for it.
    idled: Option<Instant>,
    /// When the machine last answered any grant's call, as last looked at
    /// ([`Self::reached`]).
    up: Option<Instant>,
    /// Since when no overseer here takes from it.
    unseen: Option<Instant>,
    /// The machine may think Act fully is on: a take was begun, and none
    /// since that said it is off was kept there. Owed until one is, however
    /// long, each try waiting longer ([`idle_after`]).
    owes_off: bool,
    /// The last take's answer showed the two clocks too far apart
    /// ([`clocks_apart`]), which the next tells the machine.
    apart: bool,
}

/// How a take ended, for its pump ([`Pump::ended`]).
struct Ended {
    started: Instant,
    /// Whether Act fully was in force here, and whether the take said so.
    in_force: bool,
    says: bool,
    /// It said Act fully is off, not only that it isn't confirmed.
    off: bool,
    /// Its answer's status, and whether the machine kept that it is off, if
    /// it says (an older one doesn't); none when no answer came.
    answer: Option<(ServedStatus, Option<bool>)>,
    /// It handed notices for the person.
    notes: bool,
    /// The machine has no such grant for the boss ([`NO_GRANT`]).
    gone: bool,
}

/// How a take came back, for when to take next ([`Pump::next_after`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Taken {
    /// The machine holds the boss at Act fully on the home's word.
    Full,
    /// Not at Act fully, its spend said for the count the take named.
    Reported,
    /// Answered, with neither.
    Answered,
    /// Refused, by the machine, or by Desk's native side before it was
    /// sent: too late for its turn, or the machine not connected.
    Refused,
    /// It didn't reach the machine.
    Unreached,
}

/// How long after a take a machine is taken from again while Act fully
/// isn't in force, `failed` takes in a row not reaching it.
fn idle_after(failed: u32) -> Duration {
    match failed {
        0 => IDLE_EVERY,
        n => IDLE_EVERY
            .saturating_mul(1 << (n - 1).min(8))
            .min(MOST_IDLE),
    }
}

/// How long after a take a machine is taken from again while Act fully is in
/// force and `refused` takes in a row were refused: soon at first, as one
/// refused for waiting too long is followed by one that needn't.
fn refused_after(refused: u32) -> Duration {
    (TAKE_EVERY * 2)
        .saturating_mul(1 << refused.saturating_sub(2).min(4))
        .min(IDLE_EVERY)
}

/// The notices for the person the Mac said lately, from every machine.
#[derive(Default)]
struct Told {
    /// Each by its id, when it was said.
    said: HashMap<Uuid, Instant>,
    /// When each boss's DM was last said one in.
    at: HashMap<String, VecDeque<Instant>>,
    /// Those its boss couldn't be told itself yet, since when.
    unheard: HashMap<Uuid, Instant>,
}

impl Told {
    /// Whether `note`, which its boss couldn't be told just now, is let go
    /// of: after half as long as one said is known by ([`NOTE_KEPT`]), so
    /// the person is never told it twice.
    fn gives_up(&mut self, note: Uuid, now: Instant) -> bool {
        self.unheard
            .retain(|_, since| now.duration_since(*since) < NOTE_KEPT);
        let since = *self.unheard.entry(note).or_insert(now);
        now.duration_since(since) >= NOTE_KEPT / 2
    }

    /// Whether `note` is to be said in `agent`'s DM now: not said already,
    /// and within [`NOTES_PER_MINUTE`]. One that is, is counted said.
    fn says(&mut self, agent: &str, note: Uuid, now: Instant) -> bool {
        self.said
            .retain(|_, at| now.duration_since(*at) < NOTE_KEPT);
        if self.said.contains_key(&note) {
            return false;
        }
        let at = self.at.entry(agent.to_string()).or_default();
        while at
            .front()
            .is_some_and(|t| now.duration_since(*t) >= Duration::from_secs(60))
        {
            at.pop_front();
        }
        if at.len() >= NOTES_PER_MINUTE {
            return false;
        }
        at.push_back(now);
        self.said.insert(note, now);
        true
    }

    fn said(&self, note: Uuid) -> bool {
        self.said.contains_key(&note)
    }
}

/// The Mac's answers to a machine's decisions that didn't, or may not
/// have, reached it, as it says them in the boss's DM: each once, within
/// their own [`NOTES_PER_MINUTE`]; past that counted, and each count said
/// once there is room, never lost.
#[derive(Default)]
struct Unanswered {
    told: Told,
    /// Those not said yet, by boss and machine.
    more: HashMap<(String, String), usize>,
}

impl Unanswered {
    /// Whether `agent`'s answer `id` that didn't reach `machine` is to be
    /// said now; one there isn't room for is counted.
    fn says(&mut self, agent: &str, machine: &str, id: Uuid, now: Instant) -> bool {
        if self.told.said(id) {
            return false;
        }
        let say = self.told.says(agent, id, now);
        if !say {
            *self
                .more
                .entry((agent.to_string(), machine.to_string()))
                .or_default() += 1;
        }
        say
    }

    /// The counts there is room to say now, by boss and machine: each
    /// taken once.
    fn due(&mut self, now: Instant) -> Vec<((String, String), usize)> {
        let told = &mut self.told;
        let mut due = Vec::new();
        self.more.retain(|k, n| {
            let say = told.says(&k.0, Uuid::new_v4(), now);
            if say {
                due.push((k.clone(), *n));
            }
            !say
        });
        due
    }
}

/// What the boss's DM says of an answer that didn't reach `machine`.
fn unanswered(machine: &str, why: &MachineRefused) -> String {
    let reached = match why {
        MachineRefused::Unknown(_) => "may not have reached it",
        _ => "didn't reach it",
    };
    format!("On {machine}: Desk decided a session's request there, but its answer {reached}, so the request may still wait for you in that session.")
}

/// What the boss's DM says of `n` more answers that didn't reach `machine`.
fn unanswered_more(machine: &str, n: usize) -> String {
    format!("On {machine}: {n} more of Desk's answers to its sessions' requests didn't, or may not have, reached it, so those requests may still wait for you there.")
}

impl Pump {
    /// How many decision calls there is room for now: at once, and within
    /// the minute's.
    fn room(&mut self, now: Instant) -> usize {
        while self
            .calls
            .front()
            .is_some_and(|at| now.duration_since(*at) >= Duration::from_secs(60))
        {
            self.calls.pop_front();
        }
        self.at_once
            .available_permits()
            .min(PER_MINUTE.saturating_sub(self.calls.len()))
    }
}

impl Pump {
    /// Whether to take now. Once Act fully lapses here the machine is told
    /// at once; after, it is still taken now and then for a while, for what
    /// was left to the person there, and while what it left waits.
    /// A take held on the machine doesn't hold up telling it of a lapse, nor
    /// any take slow to come back the next one.
    fn due(&self, in_force: bool, now: Instant) -> bool {
        let lapsed = !in_force && self.said;
        let left = self.notes_waiting || !self.notes_taken.is_empty();
        let wanted = in_force
            || self.owes_off
            || self.noting.is_some_and(|until| now < until)
            || (left && self.failed < GIVEN_UP_AFTER);
        // Once it is in force, the first take isn't put off for longer than
        // [`IDLE_EVERY`] after the last take before it, however long that
        // one had the next wait (it was refused, or its machine is an older
        // one).
        let put_off = in_force
            && self
                .idled
                .is_some_and(|began| now.saturating_duration_since(began) >= IDLE_EVERY);
        match self.busy {
            true => {
                (lapsed && self.holding.is_some())
                    || (in_force && self.overdue.is_some_and(|at| now >= at))
            }
            false => lapsed || (wanted && (now >= self.next || put_off)),
        }
    }

    /// Begins a take now: which it is.
    fn begin(&mut self, now: Instant, in_force: bool, hold: bool) -> u64 {
        self.busy = true;
        self.holding = hold.then_some(now + OVERDUE);
        self.overdue = in_force.then_some(now + OVERDUE);
        self.idled = (!in_force).then_some(now);
        self.owes_off = true;
        self.took += 1;
        self.took
    }

    /// The latest take begun ended as `t` says.
    fn ended(&mut self, t: &Ended, now: Instant) {
        self.busy = false;
        self.holding = None;
        self.overdue = None;
        self.noting = match (t.in_force, self.said || t.notes) {
            (true, _) => None,
            (false, true) => Some(now + NOTED_FOR),
            (false, false) => self.noting,
        };
        self.said = t.says && t.answer.is_some();
        match t.answer {
            Some((status, off_kept)) => {
                self.failed = 0;
                self.notes_waiting = status == ServedStatus::Ok && t.notes;
                match status {
                    ServedStatus::Refused => {
                        self.refused = self.refused.saturating_add(1);
                        self.unreached = Some(t.started);
                        if t.gone {
                            self.owes_off = false;
                        }
                    }
                    _ => {
                        self.refused = 0;
                        self.unreached = None;
                    }
                }
                if t.off && status == ServedStatus::Ok {
                    self.owes_off = off_kept != Some(true);
                    self.unkept = match off_kept {
                        Some(_) => 0,
                        None => self.unkept.saturating_add(1),
                    };
                }
            }
            None => {
                self.failed = self.failed.saturating_add(1);
                self.refused = 0;
                self.unreached = Some(t.started);
            }
        }
    }

    /// When to take next after a take begun at `started`: at once after
    /// one the machine held (`held`) while Act fully is in force there,
    /// else as often as the module says.
    fn next_after(&self, started: Instant, got: Taken, in_force: bool, held: bool) -> Instant {
        match got {
            Taken::Full if held => Instant::now(),
            Taken::Full => started + TAKE_EVERY,
            Taken::Reported if in_force => started + TAKE_EVERY,
            // At once when it was refused for waiting too long: the next is
            // due before the home's word lapses.
            Taken::Refused if in_force => started + refused_after(self.refused),
            Taken::Unreached if in_force => started + TAKE_EVERY * 3,
            Taken::Reported | Taken::Unreached | Taken::Answered | Taken::Refused => {
                // What it left the person isn't waited longer for.
                let noted = self.notes_waiting || self.noting.is_some_and(|until| started < until);
                let unkept = if noted { 0 } else { self.unkept };
                started + idle_after(self.failed.max(self.refused).max(unkept))
            }
        }
    }

    /// The machine answered a call `at`, a take or any other: one that
    /// couldn't be reached since is taken from again now, given up on or not.
    /// Not where it answered other calls all along ([`UP_FOR`]) and refused
    /// this grant's takes: that is its answer to them.
    fn reached(&mut self, at: Instant, now: Instant) {
        let up = self.up.replace(at);
        let refuses = self.refused > 0
            && self
                .unreached
                .zip(up)
                .is_some_and(|(u, up)| u.saturating_duration_since(up) < UP_FOR);
        if !refuses && self.unreached.is_some_and(|u| at > u) {
            self.failed = 0;
            self.refused = 0;
            self.unreached = None;
            self.next = self.next.min(now);
        }
    }

    /// Whether no overseer here takes from it any more, `seen` among those
    /// they take from now or not: at once when the one that did is `off`,
    /// else in [`GIVEN_UP_IN`].
    fn given_up(&mut self, seen: bool, off: bool, now: Instant) -> bool {
        if seen {
            self.unseen = None;
            return false;
        }
        off || now.duration_since(*self.unseen.get_or_insert(now)) >= GIVEN_UP_IN
    }
}

impl Default for Pump {
    fn default() -> Self {
        Self {
            next: Instant::now(),
            busy: false,
            holding: None,
            overdue: None,
            took: 0,
            said: false,
            noting: None,
            counts: None,
            calls: VecDeque::new(),
            at_once: Arc::new(tokio::sync::Semaphore::new(AT_ONCE)),
            notes_taken: Vec::new(),
            notes_waiting: true,
            failed: 0,
            unreached: None,
            refused: 0,
            unkept: 0,
            idled: None,
            up: None,
            unseen: None,
            owes_off: false,
            apart: false,
        }
    }
}

/// How many times in [`SLOW_IN`] a machine's answers come back too late,
/// each [`SLOW_APART`] after the last, before the person is told.
const SLOW_TIMES: usize = 3;
const SLOW_IN: Duration = Duration::from_secs(120);
const SLOW_APART: Duration = Duration::from_secs(5);
/// How long after the person was told a machine is slow they are told again
/// of another time it is.
const SLOW_SAID_EVERY: Duration = Duration::from_secs(1_800);

/// How a machine answers its boss's takes, while Act fully is in force:
/// slow enough, often enough, that the home's word lapses there.
#[derive(Default)]
struct Link {
    /// When answers came back too late, lately.
    late: VecDeque<Instant>,
    slow: bool,
    /// When the person was last told it is slow, and whether they are to
    /// hear that it no longer is.
    said: Option<Instant>,
    tells_back: bool,
    /// The last take doesn't show how fast it answers: it was refused, or
    /// didn't reach it, or Act fully is off.
    unsure: bool,
    /// Its clock and this computer's are too far apart for Act fully to
    /// count there, whether the person was told so of this time, and when
    /// they last were.
    apart: bool,
    apart_told: bool,
    apart_said: Option<Instant>,
}

type Links = Arc<Mutex<HashMap<(String, String), Link>>>;

/// What the person is told of a machine's link.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Turn {
    Slow,
    Back,
    ClocksApart,
}

impl Turn {
    fn words(self, machine: &str) -> String {
        match self {
            Self::Slow => format!(
                "{machine} is slow to answer Desk on this computer, so Act fully keeps pausing there. A session's command waits a few seconds, then is told to try again; none runs unchecked, and there is nothing for you to answer. The link to {machine} may be slow, or this computer very busy."
            ),
            Self::ClocksApart => format!(
                "The clocks of {machine} and of this computer are too far apart, so Act fully can't count there. The link is fine. Set both computers to set their time automatically; until then what a session there needs its boss for doesn't run."
            ),
            Self::Back => format!("{machine} answers in time again: Act fully counts there as before."),
        }
    }
}

impl Link {
    fn slow_at(&mut self, now: Instant) {
        if self
            .late
            .back()
            .is_none_or(|l| now.duration_since(*l) >= SLOW_APART)
        {
            self.late.push_back(now);
        }
    }

    /// Whether a take showed the clocks too far apart, or not.
    fn clocks(&mut self, apart: bool) {
        self.apart = apart;
        self.apart_told &= apart;
    }

    /// Whether it turned slow, or in time again, or its clock is too far
    /// from this computer's, and the person is told so now: once each time.
    fn turns(&mut self, now: Instant) -> Option<Turn> {
        if self.apart && !self.apart_told {
            self.apart_told = true;
            let recent = |at: Instant| now.duration_since(at) < SLOW_SAID_EVERY;
            if !self.apart_said.is_some_and(recent) {
                self.apart_said = Some(now);
                return Some(Turn::ClocksApart);
            }
        }
        self.late.retain(|l| now.duration_since(*l) < SLOW_IN);
        match (self.slow, self.late.len()) {
            (false, n) if n >= SLOW_TIMES => {
                self.slow = true;
                let recent = |at: Instant| now.duration_since(at) < SLOW_SAID_EVERY;
                if self.said.is_some_and(recent) {
                    return None;
                }
                self.said = Some(now);
                self.tells_back = true;
                Some(Turn::Slow)
            }
            // Only once it answers a take in time, never for want of any.
            (true, 0) if !self.unsure => {
                self.slow = false;
                std::mem::take(&mut self.tells_back).then_some(Turn::Back)
            }
            _ => None,
        }
    }
}

type Pumps = Arc<Mutex<HashMap<(String, String), Pump>>>;

impl CrewHub {
    /// The machines named in `group`'s sidebar items here.
    pub(crate) fn machines_in(&self, group: &str) -> Vec<String> {
        let layout = self.desk.layout();
        let mut out: Vec<String> = layout
            .groups
            .iter()
            .filter(|x| x.id == group)
            .flat_map(|x| x.items.iter())
            .filter_map(|i| i.strip_prefix("session:"))
            .filter_map(super::relay::machine_session)
            .map(|(m, _)| m.to_string())
            .collect();
        out.sort();
        out.dedup();
        out
    }

    /// Whether Act fully is in force for the overseer `agent` here, as a
    /// relayed boss's decisions need: its level now, its budget read and
    /// not spent, and nothing of Desk's holding it.
    pub(crate) fn relay_in_force(&self, agent: &str, o: &Oversight) -> bool {
        self.level_now(agent, o).0 == Level::Full
            && self.unbound_given(agent, o)
            && self.desk.agent_held(agent).is_none()
    }

    /// Whether `service`'s settings were read and say it doesn't oversee.
    fn said_off(&self, service: &AgentService) -> bool {
        !self.oversight_of(service).enabled && self.reads.read(service.agent_id.as_str())
    }

    /// Whether all that keeps Act fully from being in force for the overseer
    /// `agent` here is that today's spend isn't read.
    fn only_unread(&self, agent: &str, o: &Oversight) -> bool {
        o.unbound()
            && self.desk.agent_held(agent).is_none()
            && self
                .fully(agent, o)
                .is_err_and(|why| why == super::FULL_SPEND_UNREAD)
    }
}

/// The Mac's pump: while Desk relays, each overseer with grants on the
/// person's machines takes its decisions under each, as the module says,
/// and says so when Act fully ends.
pub(crate) async fn pump_loop(crew: Arc<CrewHub>, cancel: CancellationToken) {
    let pumps: Pumps = Arc::default();
    let told: Arc<Mutex<Told>> = Arc::default();
    let lost: Arc<Mutex<Unanswered>> = Arc::default();
    let links: Links = Arc::default();
    // Who last took from each machine's grant.
    let mut took: HashMap<(String, String), (Arc<AgentService>, Oversight)> = HashMap::new();
    let mut tick = tokio::time::interval(TAKE_EVERY / 4);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            () = cancel.cancelled() => return,
            _ = tick.tick() => {}
        }
        for ((agent, machine), n) in lost.lock().due(Instant::now()) {
            let crew = Arc::clone(&crew);
            tokio::spawn(async move {
                crew.tell_dm(
                    &agent,
                    None,
                    &unanswered_more(&machine, n),
                    Saying::NeedsYou,
                )
                .await
            });
        }
        let turned: Vec<_> = {
            let now = Instant::now();
            let mut links = links.lock();
            if !crew.relaying() {
                links.values_mut().for_each(|l| l.unsure = true);
            }
            links
                .iter_mut()
                .filter_map(|(k, l)| Some((k.clone(), l.turns(now)?)))
                .collect()
        };
        for ((agent, machine), turn) in turned {
            tracing::warn!(%agent, %machine, ?turn, "how a machine answers its boss's takes changed");
            let crew = Arc::clone(&crew);
            tokio::spawn(async move {
                crew.tell_dm(&agent, None, &turn.words(&machine), Saying::Stopped)
                    .await
            });
        }
        // What each pump keeps (the notices said and still to be said taken)
        // waits for the link to come back.
        if !crew.relaying() {
            continue;
        }
        let mut seen = HashSet::new();
        let mut from = Vec::new();
        for (service, o) in crew.overseers() {
            let agent = service.agent_id.as_str().to_string();
            let grants = crew.machine_grants_of(&agent, &o);
            if grants.is_empty() {
                continue;
            }
            let in_force = crew.relay_in_force(&agent, &o);
            for k in grants {
                seen.insert(k.clone());
                from.push((Arc::clone(&service), o.clone(), k, in_force));
            }
        }
        // A machine's grant no overseer here takes from any more (it was
        // turned off, or its group names the machine no more): dropped, once
        // the machine was told that Act fully is off there, by the one that
        // last took from it, which no longer acts fully whatever it did then.
        {
            let mut pumps = pumps.lock();
            let now = Instant::now();
            let mut given_up = Vec::new();
            pumps.retain(|k, p| {
                let seen = seen.contains(k);
                let off = !seen && took.get(k).is_some_and(|(s, _)| crew.said_off(s));
                if !p.given_up(seen, off, now) {
                    return true;
                }
                given_up.push(k.clone());
                p.busy || p.owes_off
            });
            took.retain(|k, _| pumps.contains_key(k));
            for k in &given_up {
                let Some((service, o)) = took.get(k) else {
                    continue;
                };
                let mut o: Oversight = o.clone();
                o.level = Level::Act;
                from.push((Arc::clone(service), o, k.clone(), false));
            }
        }
        for (service, o, k, in_force) in from {
            let (hold, seq) = {
                let now = Instant::now();
                let mut pumps = pumps.lock();
                // One take held per machine, so the courier's turns there
                // stay free for its other calls.
                let other_holds = pumps
                    .iter()
                    .any(|(other, p)| other.0 == k.0 && *other != k && p.holding.is_some());
                let p = pumps.entry(k.clone()).or_default();
                if let Some(at) = crew.machine_reached(&k.0) {
                    p.reached(at, now);
                }
                if !p.due(in_force, now) {
                    continue;
                }
                let hold = in_force && !other_holds;
                (hold, p.begin(now, in_force, hold))
            };
            took.insert(k.clone(), (Arc::clone(&service), o.clone()));
            tokio::spawn(take(
                Arc::clone(&crew),
                service,
                o,
                k,
                in_force,
                (hold, seq),
                Arc::clone(&pumps),
                Arc::clone(&told),
                Arc::clone(&lost),
                Arc::clone(&links),
            ));
        }
    }
}

/// One take from `k`'s machine under its grant, and the decisions it
/// hands back, each decided and answered.
async fn take(
    crew: Arc<CrewHub>,
    service: Arc<AgentService>,
    o: Oversight,
    k: (String, String),
    in_force: bool,
    (hold, seq): (bool, u64),
    pumps: Pumps,
    told: Arc<Mutex<Told>>,
    lost: Arc<Mutex<Unanswered>>,
    links: Links,
) {
    let (machine, group) = &k;
    let agent = service.agent_id.as_str().to_string();
    let ceiling = crew.ceiling_now(&agent, &o);
    let started = Instant::now();
    // One budget across this Mac and every machine: where today's count
    // starts here, what was spent everywhere but this grant there, and what
    // of that is the boss's other grants there.
    let from = crew.count_from(&o);
    let elsewhere = from.and_then(|f| crew.spent_elsewhere(&agent, machine, group, f));
    let others = from.map(|f| crew.grants_spent_on(&agent, machine, group, f));
    // As many as there is room to decide now: none is refused for pace.
    // In force there only once the machine said it counts this budget, so
    // an engine that counts only its own spend never acts fully.
    let (most, says, notes_taken, apart) = {
        let mut p = pumps.lock();
        let p = p.entry(k.clone()).or_default();
        let counts = p
            .counts
            .is_some_and(|(f, at)| Some(f) == from && started.duration_since(at) < CONFIRMED_FOR);
        let says = in_force && counts && elsewhere.is_some();
        // Only a take that says Act fully is in force asks to be held.
        if !says && p.took == seq {
            p.holding = None;
        }
        (p.room(started), says, p.notes_taken.clone(), p.apart)
    };
    let sent = chrono::Utc::now().timestamp_millis();
    let mut input = json!({
        "inForce": says,
        "sentAt": sent,
        "most": most,
        "takes": Call::BEYOND.map(Call::said),
        "notesTaken": notes_taken,
    });
    if let Some(f) = from {
        input["countFrom"] = json!(f.timestamp_millis());
    }
    if let Some(e) = elsewhere {
        input["spentElsewhereUsd"] = json!(e);
    }
    if let Some(o) = others {
        input["grantsUsd"] = json!(o);
    }
    // Off by nobody's word: it waits for this machine's count, or for this
    // computer's own spend to be read.
    let unconfirmed = (in_force && !says) || (!in_force && crew.only_unread(&agent, &o));
    if unconfirmed {
        input["why"] = json!(UNCONFIRMED);
    }
    if apart {
        input["clocksApart"] = json!(true);
    }
    // Held there while nothing is for it: a machine that doesn't hold
    // takes answers at once, and is taken from as often as before.
    if hold && says {
        input["holdMs"] = json!(HOLD.as_millis() as u64);
    }
    let got = crew
        .relay_within(machine, group, TAKE, input, (&agent, &ceiling), TAKE_WITHIN)
        .await;
    let back = Instant::now();
    let round = back.duration_since(started);
    // What its clock says of when the take came: none from a machine that
    // doesn't say, or didn't answer.
    let apart = match &got {
        Ok(a) if a.status == ServedStatus::Ok => a.body["cameAt"]
            .as_i64()
            .map(|came| clocks_apart(sent, came, round)),
        _ => None,
    };
    let (full, decisions) = match &got {
        Ok(a) if a.status == ServedStatus::Ok => (
            says && a.body["full"].as_bool() == Some(true),
            a.body["decisions"].as_array().cloned().unwrap_or_default(),
        ),
        _ => (false, Vec::new()),
    };
    {
        let most = match hold && says {
            true => FRESH,
            false => TAKE_AGE,
        };
        let slow = in_force && round > most;
        let mut links = links.lock();
        let link = (agent.clone(), machine.clone());
        // Kept only for a machine there is something to say of.
        if slow || (in_force && apart == Some(true)) || links.contains_key(&link) {
            let l = links.entry(link).or_default();
            if slow {
                l.slow_at(back);
            }
            l.unsure = !full || slow;
            if let Some(apart) = apart {
                l.clocks(in_force && apart);
            }
        }
    }
    // What the machine said it spent, for the count this take named.
    let reported = match (&got, from) {
        (Ok(a), Some(f)) if a.status == ServedStatus::Ok => {
            let echoed = a.body["countFrom"].as_i64() == Some(f.timestamp_millis());
            super::shared_budget::usd_of(&a.body["spentUsd"])
                .filter(|_| echoed)
                .map(|usd| (f, usd))
        }
        _ => None,
    };
    if let Some((f, usd)) = reported {
        crew.machine_reported(&agent, machine, group, f, usd).await;
    }
    let notes: Vec<Note> = match &got {
        Ok(a) if a.status == ServedStatus::Ok => a.body["notes"]
            .as_array()
            .into_iter()
            .flatten()
            .take(2 * MOST_NOTES)
            .filter_map(|n| serde_json::from_value(n.clone()).ok())
            .collect(),
        _ => Vec::new(),
    };
    {
        let mut p = pumps.lock();
        let p = p.entry(k.clone()).or_default();
        if let Some((f, _)) = reported {
            p.counts = Some((f, Instant::now()));
        }
        // A later take began while this one was out: the pump is its.
        if p.took == seq {
            let ended = Ended {
                started,
                in_force,
                says,
                off: !says && !unconfirmed,
                answer: got
                    .as_ref()
                    .ok()
                    .map(|a| (a.status, a.body["offKept"].as_bool())),
                notes: !notes.is_empty(),
                gone: got.as_ref().is_ok_and(|a| {
                    a.status == ServedStatus::Refused && a.body["code"].as_str() == Some(NO_GRANT)
                }),
            };
            p.ended(&ended, Instant::now());
            if let Some(apart) = apart {
                p.apart = apart;
            }
            // From when it began, so a slow round trip doesn't let Act fully
            // lapse between takes; one that failed is tried again soon. A
            // machine that just said it counts the budget is told at once.
            let taken = match (&got, full) {
                (_, true) => Taken::Full,
                (Ok(_), false) if reported.is_some() => Taken::Reported,
                (Ok(a), false) if a.status == ServedStatus::Refused => Taken::Refused,
                (Ok(_), false) => Taken::Answered,
                (Err(_), false) => Taken::Unreached,
            };
            let held = got
                .as_ref()
                .is_ok_and(|a| a.body["held"].as_bool() == Some(true));
            p.next = p.next_after(started, taken, in_force, held);
        }
    }
    if got.as_ref().is_ok_and(|a| a.status == ServedStatus::Ok) {
        let mut p = pumps.lock();
        let p = p.entry(k.clone()).or_default();
        p.notes_taken.retain(|id| !notes_taken.contains(id));
    }
    for note in notes {
        // A boss that runs as one conversation is told itself, too, of a
        // request no decision call is deciding: what is said in its DM never
        // wakes it (any other boss's work turn is given such a request,
        // [`super::relayed_work`]). One that couldn't be kept is handed
        // again, the person told meanwhile all the same.
        let heard = match o.runtime {
            workforce_common::oversight::Runtime::Conversation => {
                crate::boss::notices::machine::left(
                    machine,
                    note.id,
                    &tidied(note.left.clone()),
                    chrono::Utc::now(),
                )
            }
            _ => None,
        };
        let mut dropped = false;
        let kept = match heard {
            None => true,
            Some(h) => match crate::boss::notices::machine::record(&crew, &service, &o, &[h]).await
            {
                Ok(kept) if !kept.is_empty() => true,
                // No conversation yet, or it couldn't be kept.
                unkept => {
                    let why = unkept
                        .err()
                        .map_or("it has no conversation yet".to_string(), |e| {
                            format!("{e:#}")
                        });
                    let given_up = told.lock().gives_up(note.id, Instant::now());
                    tracing::warn!(%machine, note = %note.id, why, given_up, "what a machine left of a request wasn't kept for its boss");
                    dropped = given_up;
                    given_up
                }
            },
        };
        let taken = || {
            pumps
                .lock()
                .entry(k.clone())
                .or_default()
                .notes_taken
                .push(note.id);
        };
        // The person was told the same of another request: not again, unless
        // its boss never heard of this one.
        if !dropped && note.left.of().is_some_and(|of| of.told) {
            if kept {
                taken();
            }
            continue;
        }
        let (say, said) = {
            let mut t = told.lock();
            let say = t.says(&agent, note.id, Instant::now());
            (say, say || t.said(note.id))
        };
        if say {
            let words = tidied(note.left.clone()).words();
            let words = format!("On {machine}: {words}");
            match note.quiet {
                true => crew.say_quietly(&agent, &words).await,
                false => crew.tell_dm(&agent, None, &words, Saying::NeedsYou).await,
            }
        }
        if said && kept {
            taken();
        }
    }
    // Left to a boss that runs as one conversation: told it as a notice,
    // to decide with `crew.decide`, while its call decides it too.
    if o.runtime == workforce_common::oversight::Runtime::Conversation {
        let asked: Vec<_> = decisions
            .iter()
            .filter_map(|d| serde_json::from_value::<Asking>(d["asking"].clone()).ok())
            .map(|a| crate::boss::notices::machine::asking(machine, &a))
            .collect();
        if let Err(e) = crate::boss::notices::machine::record(&crew, &service, &o, &asked).await {
            tracing::warn!(
                %machine,
                error = %format!("{e:#}"),
                "a machine's request wasn't kept for its boss; its decision call still decides it"
            );
        }
    }
    for d in decisions {
        let (Some(id), Some(prompt)) = (d["decideId"].as_str(), d["prompt"].as_str()) else {
            continue;
        };
        // One said to be read-only is never compared with the jobs held.
        let compared = serde_json::from_value::<Asking>(d["asking"].clone())
            .map_or(true, |a| a.may_be_compared());
        tokio::spawn(decide_one(
            Arc::clone(&crew),
            Arc::clone(&service),
            o.clone(),
            k.clone(),
            id.to_string(),
            prompt.to_string(),
            Call::of(d["kind"].as_str()).map(|c| (c, compared)),
            Arc::clone(&pumps),
            Arc::clone(&lost),
        ));
    }
}

/// One decision a machine handed back, made on the overseer's own model
/// here and answered to it. `call`: what it decides, and whether its machine
/// may compare the request with the jobs held here (R5).
async fn decide_one(
    crew: Arc<CrewHub>,
    service: Arc<AgentService>,
    o: Oversight,
    k: (String, String),
    id: String,
    prompt: String,
    call: Option<(Call, bool)>,
    pumps: Pumps,
    lost: Arc<Mutex<Unanswered>>,
) {
    let (machine, group) = &k;
    let agent = service.agent_id.as_str().to_string();
    let compared = call.is_some_and(|(c, compared)| compared && c == Call::Request);
    let call = call.map(|(c, _)| c);
    let refuse = |code: Code, why: &str| Err::<String, _>((code, why.to_string()));
    let checked = match call.filter(|_| prompt.starts_with(super::decide::MARK)) {
        None => Err((Code::NotADecision, "not a decision its home takes")),
        Some(_) if prompt.chars().count() > MAX_PROMPT => Err((
            Code::TooLong,
            "the request is too long for its home to decide",
        )),
        Some(c) => Ok(c),
    };
    // Only here can a job whose work is over be told, so that it doesn't
    // hold up the request there: while the model answers, and to its end
    // whether or not this waits for it.
    let closes_by = tokio::time::Instant::now() + CLOSES_WITHIN;
    let closing = (compared && checked.is_ok() && crew.relay_in_force(&agent, &o)).then(|| {
        let (crew, agent) = (Arc::clone(&crew), agent.clone());
        tokio::spawn(async move { crew.close_merged_of(&agent).await })
    });
    // Room for it: a take hands out no more than there is, so this waits
    // only on calls just begun; a call counts once it is to be made.
    let slot = match checked {
        Err(_) => None,
        Ok(_) => {
            let at_once = {
                let mut p = pumps.lock();
                let p = p.entry(k.clone()).or_default();
                (p.room(Instant::now()) > 0).then(|| Arc::clone(&p.at_once))
            };
            match at_once {
                Some(s) => tokio::time::timeout(TAKE_EVERY, s.acquire_owned())
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .inspect(|_| {
                        let mut p = pumps.lock();
                        p.entry(k.clone())
                            .or_default()
                            .calls
                            .push_back(Instant::now());
                    }),
                None => None,
            }
        }
    };
    let decided = match checked {
        Err((code, why)) => refuse(code, why),
        Ok(_) if slot.is_none() => refuse(Code::Paced, "its home decides no more for it just now"),
        Ok(_) if crew.only_unread(&agent, &o) => refuse(Code::Paced, SPEND_UNREAD),
        Ok(_) if !crew.relay_in_force(&agent, &o) => refuse(Code::NotInForce, NOT_AT_HOME),
        Ok(call) => match tokio::time::timeout(
            HERE_WITHIN,
            crew.decision_call(&service, call.system(), &prompt),
        )
        .await
        {
            Ok(Ok(called)) => Ok(called.text),
            Ok(Err(e)) => {
                tracing::warn!(%machine, %group, error = %e, "a relayed decision call failed");
                refuse(Code::ModelFailed, "its model failed")
            }
            Err(_) => refuse(
                Code::Timeout,
                &format!(
                    "its model didn't answer within {} seconds",
                    HERE_WITHIN.as_secs()
                ),
            ),
        },
    };
    drop(slot);
    // Stopped, held or spent at home while its model answered: what it
    // decided isn't sent.
    let decided = match decided {
        Ok(_) if crew.only_unread(&agent, &o) => refuse(Code::Paced, SPEND_UNREAD),
        Ok(_) if !crew.relay_in_force(&agent, &o) => refuse(Code::NotInForce, NOT_AT_HOME),
        d => d,
    };
    let input = match decided {
        Ok(text) => json!({"decideId": id,
                           "text": text.chars().take(MAX_ANSWER).collect::<String>()}),
        Err((code, why)) => json!({"decideId": id, "error": why, "code": code.as_str()}),
    };
    let ceiling = crew.ceiling_now(&agent, &o);
    if let (Some(closing), true) = (closing, input.get("text").is_some()) {
        let _ = tokio::time::timeout_at(closes_by, closing).await;
    }
    // The jobs the boss holds here, for the machine to compare the request
    // with (R5); none said when they couldn't be read or don't fit, and the
    // machine then leaves an irreversible one to the person.
    let input = match crew.held_irreversible(&agent).await {
        Ok(held) => super::assignments::with_held(input, "heldJobs", &held, machine, |v| {
            super::relay::carries(machine, group, DECIDED, v, &agent, &ceiling)
        })
        .unwrap_or_else(|without| without),
        Err(_) => input,
    };
    tracing::info!(%machine, %group, %agent, ok = input.get("text").is_some(), "a relayed boss decided a machine's request");
    match crew
        .relay_as(machine, group, DECIDED, input, &agent, &ceiling)
        .await
    {
        Ok(a) if a.status == ServedStatus::Ok => {}
        // Its wait there ran out first: the machine settled the request as
        // one its home didn't answer.
        Ok(a) => {
            tracing::info!(%machine, %group, body = %a.body, "a machine no longer waited for a relayed decision's answer");
        }
        Err(why) => {
            tracing::warn!(%machine, %group, why = %why, "a relayed decision's answer didn't reach its machine");
            // Its session there may wait on it: said to the person, once.
            let say = id
                .parse()
                .is_ok_and(|id| lost.lock().says(&agent, machine, id, Instant::now()));
            if say {
                crew.tell_dm(&agent, None, &unanswered(machine, &why), Saying::NeedsYou)
                    .await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn home(here: f64, elsewhere: f64, others: &[(&str, f64)]) -> Home {
        Home {
            at: Instant::now(),
            from: chrono::Utc::now(),
            here,
            elsewhere,
            others: others.iter().map(|(g, u)| (g.to_string(), *u)).collect(),
            takes: HashSet::new(),
        }
    }

    #[test]
    fn an_answer_that_didnt_reach_its_machine_is_said_once_and_none_is_lost_to_the_pace() {
        const WHY: &str = "send less in it";
        let now = Instant::now();
        let mut lost = Unanswered::default();
        let ids: Vec<Uuid> = (0..NOTES_PER_MINUTE + 3).map(|_| Uuid::new_v4()).collect();
        let said = ids
            .iter()
            .filter(|id| lost.says("sarah", "devbox", **id, now))
            .count();
        assert_eq!(said, NOTES_PER_MINUTE);
        assert!(!lost.says("sarah", "devbox", ids[0], now), "said once");
        assert!(lost.due(now).is_empty(), "no room yet");
        let later = now + Duration::from_secs(61);
        assert_eq!(
            lost.due(later),
            vec![(("sarah".into(), "devbox".into()), 3)]
        );
        assert!(lost.due(later).is_empty(), "each count said once");
        for (why, said) in [
            (
                MachineRefused::Unreached(WHY.into()),
                "its answer didn't reach it",
            ),
            (
                MachineRefused::Refused(WHY.into()),
                "its answer didn't reach it",
            ),
            (
                MachineRefused::Unknown(WHY.into()),
                "its answer may not have reached it",
            ),
        ] {
            let words = unanswered("devbox", &why);
            assert!(words.starts_with("On devbox: Desk decided a session's request there"));
            assert!(words.contains(said), "{words}");
            assert!(!words.contains(WHY), "{words}");
        }
        assert_eq!(
            unanswered_more("devbox", 3),
            "On devbox: 3 more of Desk's answers to its sessions' requests didn't, or may not have, reached it, so those requests may still wait for you there."
        );
    }

    #[test]
    fn a_machine_is_taken_from_at_act_fully_and_for_a_while_after_it_lapses() {
        let now = Instant::now();
        let mut p = Pump {
            next: now,
            ..Pump::default()
        };
        assert!(p.due(false, now), "once, for what it may have left");
        p.notes_waiting = false;
        assert!(!p.due(false, now), "never at Act fully");
        assert!(p.due(true, now));
        p.next = now + TAKE_EVERY;
        assert!(!p.due(true, now));
        p.said = true;
        assert!(p.due(false, now), "told at once that it lapsed");
        p.busy = true;
        assert!(!p.due(false, now));
        p.overdue = Some(now + OVERDUE);
        assert!(!p.due(true, now));
        assert!(
            p.due(true, now + OVERDUE),
            "one not held, its answer lost, is taken again too"
        );
        p.holding = Some(now + OVERDUE);
        assert!(p.due(false, now), "told at once, a take held there or not");
        assert!(!p.due(true, now), "never another while one is held");
        assert!(
            p.due(true, now + OVERDUE),
            "another once its answer is overdue"
        );
        p.holding = None;
        p.overdue = None;
        p.busy = false;
        p.said = false;
        p.noting = Some(now + NOTED_FOR);
        assert!(!p.due(false, now));
        assert!(p.due(false, now + IDLE_EVERY));
        assert!(!p.due(false, now + NOTED_FOR));
        p.notes_taken.push(Uuid::new_v4());
        assert!(
            p.due(false, now + NOTED_FOR),
            "until it hears what was said"
        );
        p.notes_taken.clear();
        p.notes_waiting = true;
        assert!(p.due(false, now + NOTED_FOR), "while what it left waits");
        p.failed = GIVEN_UP_AFTER;
        assert!(!p.due(false, now + NOTED_FOR), "not reached: given up");
        assert!(p.due(true, now + NOTED_FOR));
    }

    #[test]
    fn a_machine_given_up_on_is_taken_from_again_once_it_is_reached() {
        let now = Instant::now();
        let later = now + MOST_IDLE;
        let mut p = Pump {
            failed: GIVEN_UP_AFTER,
            unreached: Some(now),
            next: later + MOST_IDLE,
            ..Pump::default()
        };
        assert!(!p.due(false, later), "given up, its notes waiting");
        // What reached it before the last take that didn't counts for nothing.
        p.reached(now - TAKE_EVERY, later);
        assert!(!p.due(false, later));
        // Reached since, by any call: its notes are taken at once.
        p.reached(now + TAKE_EVERY, later);
        assert!(p.due(false, later), "taken for the notes it keeps");
        assert_eq!((p.failed, p.unreached), (0, None));
        p.notes_waiting = false;
        assert!(!p.due(false, later), "and no more once none waits");
    }

    /// One take of `p` begun at `at` and ended as `answer` says.
    fn takes(
        p: &mut Pump,
        at: Instant,
        in_force: bool,
        answer: Option<(ServedStatus, Option<bool>)>,
    ) {
        assert!(p.due(in_force, at), "a take is due");
        p.begin(at, in_force, false);
        let ended = Ended {
            started: at,
            in_force,
            says: in_force,
            off: !in_force,
            answer,
            notes: false,
            gone: false,
        };
        p.ended(&ended, at);
        let taken = match answer {
            None => Taken::Unreached,
            Some((ServedStatus::Refused, _)) => Taken::Refused,
            Some(_) if in_force => Taken::Full,
            Some(_) => Taken::Reported,
        };
        p.next = p.next_after(at, taken, in_force, false);
    }

    #[test]
    fn off_is_owed_to_a_machine_until_it_keeps_it_however_long_it_isnt_reached() {
        const OK: Option<(ServedStatus, Option<bool>)> = Some((ServedStatus::Ok, Some(true)));
        let t0 = Instant::now();
        let mut p = Pump {
            next: t0,
            ..Pump::default()
        };
        takes(&mut p, t0, true, OK);
        // The last take that said it is on fails, then it goes off, and the
        // machine isn't reached for hours: less and less often, never given up.
        let mut at = p.next;
        takes(&mut p, at, true, None);
        let mut waits = Vec::new();
        for _ in 0..3 * GIVEN_UP_AFTER {
            at = p.next;
            takes(&mut p, at, false, None);
            waits.push(p.next - at);
            assert!(!p.due(false, at), "backed off");
        }
        assert!(at - t0 > NOTED_FOR);
        assert!(waits.windows(2).all(|w| w[0] <= w[1]), "{waits:?}");
        assert_eq!(waits.last(), Some(&MOST_IDLE));
        // Reached again: due at once, and until it says it kept it.
        let back = at + TAKE_EVERY;
        p.reached(back, back);
        takes(
            &mut p,
            back,
            false,
            Some((ServedStatus::Refused, Some(true))),
        );
        at = p.next;
        takes(&mut p, at, false, Some((ServedStatus::Ok, Some(false))));
        at = p.next;
        takes(&mut p, at, false, OK);
        assert!(!p.owes_off);
        assert!(!p.due(false, at + MOST_IDLE), "kept there: no more");
        // Only that it isn't confirmed is no word that it is off.
        p.begin(at, false, false);
        let unconfirmed = Ended {
            started: at,
            in_force: false,
            says: false,
            off: false,
            answer: OK,
            notes: false,
            gone: false,
        };
        p.ended(&unconfirmed, at);
        assert!(p.owes_off);
    }

    #[test]
    fn a_machine_that_refuses_takes_is_taken_from_less_and_less_often() {
        const REFUSED: Option<(ServedStatus, Option<bool>)> =
            Some((ServedStatus::Refused, Some(true)));
        let mut at = Instant::now();
        let mut p = Pump {
            next: at,
            ..Pump::default()
        };
        let mut waits = Vec::new();
        for _ in 0..7 {
            takes(&mut p, at, true, REFUSED);
            waits.push((p.next - at).as_secs());
            at = p.next;
        }
        assert_eq!(waits, [2, 2, 4, 8, 10, 10, 10]);
        // Its own refusal isn't it being reached; any call it does is.
        let next = p.next;
        p.reached(at - UP_FOR * 2, at - Duration::from_secs(1));
        assert_eq!(p.next, next);
        p.reached(at - Duration::from_secs(1), at - Duration::from_secs(1));
        assert_eq!((p.refused, p.next), (0, at - Duration::from_secs(1)));
        // One answered starts the count again.
        p.refused = 5;
        takes(&mut p, at, true, Some((ServedStatus::Ok, Some(true))));
        assert_eq!(p.refused, 0);
    }

    #[test]
    fn an_older_machine_that_keeps_nothing_is_told_off_now_and_then() {
        // What a Desk there that doesn't say it kept it answers.
        const OLDER: Option<(ServedStatus, Option<bool>)> = Some((ServedStatus::Ok, None));
        let mut at = Instant::now();
        let mut p = Pump {
            next: at,
            ..Pump::default()
        };
        takes(&mut p, at, true, OLDER);
        let mut waits = Vec::new();
        at = p.next;
        for _ in 0..12 {
            takes(&mut p, at, false, OLDER);
            assert!(p.owes_off, "it may lose it");
            waits.push(p.next - at);
            at = p.next;
        }
        assert!(waits.windows(2).all(|w| w[0] <= w[1]), "{waits:?}");
        assert_eq!(waits.last(), Some(&MOST_IDLE), "slowly");
        // Turned on meanwhile: that isn't waited for as long.
        let last = at - MOST_IDLE;
        assert!(!p.due(false, last + IDLE_EVERY));
        assert!(p.due(true, last + IDLE_EVERY));
        // One that says it couldn't keep it is told again soon.
        takes(&mut p, at, false, Some((ServedStatus::Ok, Some(false))));
        assert!(p.owes_off);
        assert_eq!(p.next, at + IDLE_EVERY);
        at = p.next;
        // Updated: kept, and no more.
        takes(&mut p, at, false, Some((ServedStatus::Ok, Some(true))));
        assert!(!p.owes_off);
        assert!(!p.due(false, at + MOST_IDLE * 2));
    }

    #[test]
    fn act_fully_turned_on_is_said_soon_however_long_takes_were_put_off() {
        let mut at = Instant::now();
        let mut p = Pump {
            next: at,
            ..Pump::default()
        };
        takes(&mut p, at, true, Some((ServedStatus::Ok, Some(true))));
        at = p.next;
        let mut last = at;
        for _ in 0..6 {
            takes(
                &mut p,
                at,
                false,
                Some((ServedStatus::Refused, Some(false))),
            );
            last = at;
            at = p.next;
        }
        assert_eq!(p.next, last + MOST_IDLE, "put off");
        assert!(!p.due(false, last + IDLE_EVERY));
        assert!(p.due(true, last + IDLE_EVERY));
        assert!(!p.due(true, last + TAKE_EVERY), "not over and over");
    }

    #[test]
    fn another_grants_answers_dont_have_one_the_machine_refuses_ask_over_and_over() {
        const REFUSED: Option<(ServedStatus, Option<bool>)> =
            Some((ServedStatus::Refused, Some(true)));
        let t0 = Instant::now();
        let new = || Pump {
            next: t0,
            ..Pump::default()
        };
        // Both on one machine: it answers one's takes, and refuses the
        // other's, for ten minutes.
        let (mut answered, mut refused) = (new(), new());
        let mut up = None;
        let mut asked = 0;
        for s in 0..600 {
            let now = t0 + TAKE_EVERY * s;
            for p in [&mut answered, &mut refused] {
                if let Some(at) = up {
                    p.reached(at, now);
                }
            }
            if answered.due(true, now) {
                takes(
                    &mut answered,
                    now,
                    true,
                    Some((ServedStatus::Ok, Some(true))),
                );
                up = Some(now);
            }
            if refused.due(false, now) {
                takes(&mut refused, now, false, REFUSED);
                asked += 1;
            }
        }
        assert_eq!(refused.refused, asked);
        assert!((2..8).contains(&asked), "{asked} times");
        // The link was down, so it was Desk that refused both: once the
        // machine answers either, the other is taken from at once.
        let down = t0 + TAKE_EVERY * 600 + MOST_IDLE;
        takes(&mut refused, down, false, REFUSED);
        let back = down + TAKE_EVERY * 5;
        refused.reached(back, back);
        assert!(refused.due(false, back));
    }

    #[test]
    fn a_grant_its_machine_doesnt_have_is_owed_nothing() {
        let at = Instant::now();
        for gone in [false, true] {
            let mut p = Pump {
                next: at,
                ..Pump::default()
            };
            takes(&mut p, at, true, Some((ServedStatus::Ok, Some(true))));
            p.begin(at, false, false);
            let ended = Ended {
                started: at,
                in_force: false,
                says: false,
                off: true,
                answer: Some((ServedStatus::Refused, None)),
                notes: false,
                gone,
            };
            p.ended(&ended, at);
            assert_eq!(p.owes_off, !gone);
            p.next = p.next_after(at, Taken::Refused, false, false);
            assert_eq!(p.due(false, at + NOTED_FOR), !gone);
        }
    }

    #[test]
    fn a_grant_left_out_for_a_moment_isnt_given_up() {
        let t0 = Instant::now();
        let mut p = Pump::default();
        assert!(!p.given_up(false, false, t0));
        assert!(!p.given_up(false, false, t0 + GIVEN_UP_IN / 2));
        assert!(!p.given_up(true, false, t0 + GIVEN_UP_IN), "back");
        assert!(!p.given_up(false, false, t0 + GIVEN_UP_IN * 2), "anew");
        assert!(p.given_up(false, true, t0 + GIVEN_UP_IN * 2), "turned off");
        assert!(p.given_up(false, false, t0 + GIVEN_UP_IN * 3));
    }

    #[test]
    fn clocks_too_far_apart_are_told_from_a_slow_link() {
        let quick = Duration::from_millis(200);
        // 3 s behind the machine's, or 2 s ahead, on a quick link.
        assert!(clocks_apart(0, 3_000, quick));
        assert!(clocks_apart(2_000, 0, quick));
        // The same take on a link that took that long: the link.
        assert!(!clocks_apart(0, 3_000, Duration::from_secs(3)));
        // Slow both ways, the clocks 0.2 s apart: the link too.
        assert!(!clocks_apart(0, 2_600, Duration::from_millis(2_450)));
        // Near enough, either way.
        assert!(!clocks_apart(0, 2_499, quick));
        assert!(!clocks_apart(1_000, 0, quick));

        let t0 = Instant::now();
        let mut l = Link::default();
        l.clocks(true);
        assert_eq!(l.turns(t0), Some(Turn::ClocksApart));
        l.clocks(true);
        assert_eq!(l.turns(t0), None, "said once");
        let words = Turn::ClocksApart.words("devbox");
        assert!(words.contains("clocks of devbox") && words.contains("The link is fine"));
        l.clocks(false);
        l.clocks(true);
        assert_eq!(l.turns(t0), None, "soon after: not over and over");
    }

    #[test]
    fn a_slow_machine_is_said_to_be_back_only_once_it_answers_in_time() {
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut l = Link::default();
        for s in [0, 10, 20] {
            l.slow_at(at(s));
        }
        assert_eq!(l.turns(at(20)), Some(Turn::Slow));
        // Refused at once since, or Act fully off: that shows nothing.
        l.unsure = true;
        assert_eq!(l.turns(at(400)), None);
        l.unsure = false;
        assert_eq!(l.turns(at(401)), Some(Turn::Back));
    }

    #[test]
    fn a_take_the_machine_held_is_followed_at_once_and_one_it_didnt_as_before() {
        let p = Pump::default();
        let started = Instant::now();
        let soon = |at: Instant| at <= Instant::now();
        assert!(soon(p.next_after(started, Taken::Full, true, true)));
        // A machine that doesn't hold, or held nothing: each second, as
        // before.
        assert_eq!(
            p.next_after(started, Taken::Full, true, false),
            started + TAKE_EVERY
        );
        assert_eq!(
            p.next_after(started, Taken::Reported, true, true),
            started + TAKE_EVERY
        );
        assert_eq!(
            p.next_after(started, Taken::Unreached, true, false),
            started + TAKE_EVERY * 3
        );
        // Refused for waiting past its turn: the next is already due.
        let refused = p.next_after(started, Taken::Refused, true, false);
        assert!(refused <= started + TAKE_AGE);
        for taken in [
            Taken::Reported,
            Taken::Answered,
            Taken::Refused,
            Taken::Unreached,
        ] {
            assert_eq!(
                p.next_after(started, taken, false, true),
                started + IDLE_EVERY
            );
        }
    }

    #[test]
    fn a_machine_holds_a_take_no_longer_than_the_homes_word_leaves_room_for() {
        assert_eq!(HOLD + TAKE_AGE, FRESH);
        assert!(HOLD > TAKE_EVERY * 2, "fewer takes than one a second");
        assert!(
            OVERDUE + TAKE_EVERY < FRESH,
            "a take sent once one is overdue has a second to come"
        );
    }

    #[test]
    fn what_a_home_last_said_tells_off_from_not_heard() {
        let key = (SARAH.to_string(), "acme".to_string());
        let old = || Home {
            at: Instant::now() - FRESH,
            ..home(3.0, 4.0, &[])
        };
        let mut out = Outbox::default();
        let missing = Word::Missing(HeldBack::LinkDown);
        assert_eq!(out.word(&key), missing, "never heard");
        out.homes.insert(key.clone(), home(3.0, 4.0, &[]));
        out.keep(&key, 10, Said::Full);
        assert_eq!(out.word(&key), Word::Fresh);
        out.homes.insert(key.clone(), old());
        assert_eq!(out.word(&key), missing, "lapsed");
        // Off, and nothing heard after it: still off, whatever came late.
        out.end(&key);
        out.keep(&key, 20, Said::Off);
        assert_eq!(out.word(&key), Word::Off);
        out.keep(&key, 15, Said::Full);
        assert_eq!(out.word(&key), Word::Off, "sent before it");
        out.last.get_mut(&key).unwrap().came -= FRESH * 10;
        assert_eq!(out.word(&key), Word::Off);
        // On again, said too late to count: no longer off.
        out.keep(&key, 30, Said::Full);
        assert_eq!(out.word(&key), missing);
        out.keep(&key, 40, Said::Unsettled);
        assert_eq!(out.word(&key), Word::Missing(HeldBack::Settling));
        out.last.get_mut(&key).unwrap().came -= FRESH;
        assert_eq!(out.word(&key), missing, "and nothing since");
        assert!(out.last[&key].home.is_some(), "what it counted is kept");
    }

    #[test]
    fn a_take_sent_before_off_was_said_never_says_it_is_on() {
        let key = (SARAH.to_string(), "acme".to_string());
        let mut out = Outbox::default();
        let came = Instant::now();
        assert!(!out.off_since(&key, Some(10), came), "never said off");
        out.said_off(&key, Some(20), false);
        out.keep(&key, 20, Said::Off);
        // Something later heard meanwhile, or an earlier off heard late,
        // makes no difference to it.
        out.keep(&key, 30, Said::Full);
        out.said_off(&key, Some(5), false);
        assert!(out.off_since(&key, Some(10), came));
        assert!(out.off_since(&key, Some(20), came), "at once: off");
        assert!(!out.off_since(&key, Some(21), came), "on again since");
        // One whose time is none to go by: by when each came.
        std::thread::sleep(Duration::from_millis(5));
        out.said_off(&key, None, false);
        std::thread::sleep(Duration::from_millis(5));
        assert!(out.off_since(&key, Some(40), came));
        assert!(!out.off_since(&key, Some(40), Instant::now()));
        // Or, for a while, by the clock it was sent by, though that is ahead:
        // a take sent before it may come after it.
        out.said_off(&key, Some(5_000), true);
        std::thread::sleep(Duration::from_millis(5));
        assert!(out.off_since(&key, Some(4_000), Instant::now()));
        assert!(!out.off_since(&key, Some(6_000), Instant::now()));
        // One sent later still stands, though one sent before it came last.
        out.said_off(&key, Some(3_000), true);
        std::thread::sleep(Duration::from_millis(5));
        assert!(out.off_since(&key, Some(4_000), Instant::now()));
        out.offs.get_mut(&key).unwrap().undated = Some((Some(5_000), came - ON_ITS_WAY));
        assert!(!out.off_since(&key, Some(4_000), Instant::now()));
        // As long as it was on its way, not as long as it then took to judge.
        let in_time = came - Duration::from_secs(1);
        assert!(out.off_since(&key, Some(4_000), in_time));
    }

    #[test]
    fn off_stays_off_when_what_was_spent_cant_be_read() {
        let key = (SARAH.to_string(), "acme".to_string());
        let mut out = Outbox::default();
        out.homes.insert(key.clone(), home(3.0, 4.0, &[]));
        out.keep(&key, 10, Said::Full);
        out.unread(&key);
        assert_eq!(out.word(&key), Word::Missing(HeldBack::Settling));
        out.keep(&key, 20, Said::Off);
        out.unread(&key);
        assert_eq!(out.word(&key), Word::Off);
    }

    #[test]
    fn a_slow_machine_is_said_once_and_that_it_is_back() {
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut l = Link::default();
        // One pause, every grant's take late in it: nothing to say.
        for _ in 0..12 {
            l.slow_at(at(0));
        }
        assert_eq!(l.turns(at(1)), None);
        l.slow_at(at(20));
        assert_eq!(l.turns(at(20)), None);
        l.slow_at(at(40));
        assert_eq!(l.turns(at(40)), Some(Turn::Slow));
        l.slow_at(at(60));
        assert_eq!(l.turns(at(60)), None, "once");
        assert_eq!(l.turns(at(179)), None, "late less than two minutes ago");
        assert_eq!(l.turns(at(180)), Some(Turn::Back));
        assert_eq!(l.turns(at(181)), None);
        // Soon after, again: not said over and over.
        for s in [200, 210, 220] {
            l.slow_at(at(s));
        }
        assert_eq!(l.turns(at(220)), None);
        assert_eq!(l.turns(at(400)), None);
        for s in [2_000, 2_010, 2_020] {
            l.slow_at(at(s));
        }
        assert_eq!(l.turns(at(2_020)), Some(Turn::Slow));
    }

    #[test]
    fn a_machine_that_cant_be_reached_is_taken_from_less_and_less_often() {
        assert_eq!(idle_after(0), IDLE_EVERY);
        assert_eq!(idle_after(1), IDLE_EVERY);
        assert_eq!(idle_after(2), IDLE_EVERY * 2);
        assert_eq!(idle_after(3), IDLE_EVERY * 4);
        assert_eq!(idle_after(40), MOST_IDLE);
    }

    #[test]
    fn notices_past_the_most_kept_are_counted_and_said_never_lost() {
        let mut out = Outbox::default();
        let asks = |i: usize| Left::Asks {
            session: format!("VEL-{i}"),
            ask: "Ship it?".into(),
        };
        for i in 0..MOST_NOTES + 3 {
            out.leave(SARAH, asks(i), false);
        }
        let notes = out.notes_of(SARAH, &HashSet::new());
        assert_eq!(notes.len(), MOST_NOTES + 1);
        assert_eq!(notes[0].left, asks(3), "the oldest made room");
        assert_eq!(notes[MOST_NOTES].left, Left::Crowded { more: 3 });
        // Each handed and not yet said taken: none makes room, and the
        // count handed doesn't grow; the newer are counted on their own.
        out.leave(SARAH, asks(90), false);
        out.leave(SARAH, asks(91), false);
        let again = out.notes_of(SARAH, &HashSet::new());
        assert_eq!(&again[..MOST_NOTES + 1], &notes[..], "as handed");
        assert_eq!(again[MOST_NOTES + 1].left, Left::Crowded { more: 2 });
        let said: HashSet<Uuid> = notes.iter().map(|n| n.id).collect();
        let left = out.notes_of(SARAH, &said);
        assert_eq!(left, again[MOST_NOTES + 1..], "the newer count alone");
        // Taken: each is handed no more.
        let said: HashSet<Uuid> = left.iter().map(|n| n.id).collect();
        assert!(out.notes_of(SARAH, &said).is_empty());
        assert!(out.notes.is_empty() && out.crowded.is_empty());
    }

    /// A note of a muted session says so to its home, and joined with one
    /// said while it wasn't muted it is said as that one.
    #[test]
    fn a_muted_sessions_note_reaches_its_home_as_quiet() {
        let mut out = Outbox::default();
        let left = || Left::Asks {
            session: "VEL-9".into(),
            ask: "Ship it?".into(),
        };
        out.leave(SARAH, left(), true);
        out.leave(SARAH, left(), false);
        let notes = out.notes_of(SARAH, &HashSet::new());
        assert_eq!([notes[0].quiet, notes[1].quiet], [true, false]);
        let wire = serde_json::to_value(&notes).unwrap();
        assert_eq!(wire[0]["quiet"], true);
        assert!(wire[1].get("quiet").is_none(), "as an older one reads it");
        assert_eq!(serde_json::from_value::<Vec<Note>>(wire).unwrap(), notes);

        let of = || super::super::left::Of {
            session: Uuid::nil(),
            approval: Uuid::nil(),
            failed: None,
            told: false,
            terminal: false,
        };
        let waits = |why: &str| Left::Waits {
            session: "VEL-9".into(),
            ask: "`ls`".into(),
            why: why.into(),
            of: Some(of()),
        };
        let mut out = Outbox::default();
        out.leave(SARAH, waits("first"), true);
        out.leave(SARAH, waits("second"), false);
        let notes = out.notes_of(SARAH, &HashSet::new());
        assert_eq!((notes.len(), notes[0].quiet), (1, false));
    }

    #[test]
    fn a_request_has_one_notice_waiting_that_keeps_why_it_was_left() {
        use super::super::left::{Of, GONE};
        let approval = Uuid::new_v4();
        let of = |told: bool, terminal: bool, failed: Option<&str>| {
            Some(Of {
                session: Uuid::nil(),
                approval,
                failed: failed.map(str::to_string),
                told,
                terminal,
            })
        };
        let waits = |why: &str, of: Option<Of>| Left::Waits {
            session: "VEL-9".into(),
            ask: "`gh pr merge 7`".into(),
            why: why.into(),
            of,
        };
        let slow = || Left::Slow {
            session: "VEL-9".into(),
            ask: "`gh pr merge 7`".into(),
            why: "my decision call failed".into(),
            given_up: false,
            of: of(true, false, Some("529 Overloaded")),
        };
        let one = |lefts: Vec<Left>| {
            let mut out = Outbox::default();
            for l in lefts {
                out.leave(SARAH, l, false);
            }
            let notes = out.notes_of(SARAH, &HashSet::new());
            let [note] = &notes[..] else {
                panic!("{notes:?}")
            };
            note.left.clone()
        };
        // The newest, the person having heard neither.
        let left = one(vec![
            waits("first", of(false, false, None)),
            waits("second", of(true, false, None)),
        ]);
        assert_eq!(left, waits("second", of(false, false, None)));
        // Why it was left stays, whichever came first, and that only its
        // terminal asks it now.
        let real = || waits("its home didn't say which jobs", of(false, false, None));
        let gone = || waits(GONE, of(false, true, None));
        let both = waits("its home didn't say which jobs", of(false, true, None));
        assert_eq!(one(vec![real(), gone()]), both);
        assert_eq!(one(vec![gone(), real()]), both);
        // No try is to come once its terminal asks: why the last failed is
        // still said.
        let failed = waits(GONE, of(false, true, Some("529 Overloaded")));
        assert_eq!(one(vec![slow(), gone()]), failed);
        assert_eq!(one(vec![gone(), slow()]), failed);
        // One handed is left as it was handed.
        let mut out = Outbox::default();
        out.leave(SARAH, real(), false);
        let handed = out.notes_of(SARAH, &HashSet::new());
        out.leave(SARAH, gone(), false);
        let notes = out.notes_of(SARAH, &HashSet::new());
        assert_eq!((notes.len(), &notes[0]), (2, &handed[0]));
    }

    #[test]
    fn a_notice_its_boss_cant_be_told_is_let_go_of_before_the_person_hears_it_twice() {
        let (mut told, note, now) = (Told::default(), Uuid::new_v4(), Instant::now());
        assert!(told.says("sarah", note, now));
        assert!(!told.gives_up(note, now));
        let later = now + NOTE_KEPT / 2;
        assert!(told.gives_up(note, later));
        assert!(!told.says("sarah", note, later) && told.said(note));
    }

    const SARAH: &str = "home/sarah";

    /// A word that counted its boss's other grant here before that grant
    /// spent more is never behind it: what it spent since is added, once.
    #[test]
    fn a_grants_spend_since_its_homes_last_word_of_it_is_never_left_out() {
        // The home counted plan B's $4 in plan A's word, and B's $4 in its
        // own; B has spent $3 more since A's word.
        let a = home(3.0, 4.0, &[("plan-b", 4.0)]);
        let b = home(7.0, 3.0, &[("plan-a", 3.0)]);
        assert_eq!(most_spent(&[("plan-a", &a), ("plan-b", &b)]), Some(10.0));
        // A's word, B's own gone stale: A alone, as the home last said.
        assert_eq!(most_spent(&[("plan-a", &a)]), Some(7.0));
        // A word that says nothing of B counts all B spent here again,
        // never less.
        let blind = home(3.0, 4.0, &[]);
        assert_eq!(
            most_spent(&[("plan-a", &blind), ("plan-b", &b)]),
            Some(14.0)
        );
        // A count of B past what B says (B read before) adds nothing.
        let ahead = home(3.0, 9.0, &[("plan-b", 9.0)]);
        assert_eq!(
            most_spent(&[("plan-a", &ahead), ("plan-b", &b)]),
            Some(12.0)
        );
        assert_eq!(most_spent(&[]), None);
    }
}
