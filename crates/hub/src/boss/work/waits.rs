//! The person's requests whose work goes on (DW-1302 §7.2): every request
//! a boss's call may serve waits on the session it sets to work, so none
//! comes back to be answered again meanwhile. That work is a request's
//! alone, tied to it, when it was the one request the call served, or the
//! one of them the turn's words named; one the turn gave no words at all,
//! while another the call served was tied or answered, is let go of it as
//! the kept turn ends ([`TurnWork::take_ending`]). What the person is told
//! an ended work came to is kept the moment they are ([`told`]), however
//! the turn ends. Once a turn of the family hears all of a request's work
//! end, it closes as replied when the person was told what each of its
//! sessions came to, and each was tied or the turn answered it as its last
//! work ended; else it comes back to the boss once, told what the person
//! heard of that work ([`settle`]). It comes back when due too, should its
//! end never be heard while none of its sessions is at work, and once its
//! work ran past [`WORK_RUNS_MAX`] whatever it is at ([`come_due`]).

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;

use chrono::{DateTime, Duration, Utc};
use eyre::{eyre, Result};
use uuid::Uuid;
use workforce_desk::update_write::EventKind;

use super::asks::{self, carry_wait, owed_at, stalled, CARRIES_MAX};
use crate::boss::store::{
    Behind, BossStore, Conversation, Holder, Notice, NoticeKind, Waited, WorkItem, WorkWait,
};
use crate::hub_core::live_turns::Untaken;

/// What a request waits on while the sessions at work for it run.
pub(crate) const WORK_WAIT: &str =
    "the sessions at work for it: it comes back to you once their work ends";

/// The notices that say a session's work ended: its turn ended or failed.
const ENDS_WORK: [NoticeKind; 2] = [NoticeKind::TurnEnd, NoticeKind::Failed];

/// How many times a request's work is read again while other replicas
/// change it, before it is let be.
const REWAITS: usize = 8;

/// How long a request waits on work still at work, or work the hub can't
/// tell is, once it was due, before it comes back to the boss all the same.
pub(crate) const WORK_RUNS_MAX: Duration = Duration::hours(4);

/// The most of what the person was told a session's work came to that a
/// request keeps, to tell the boss when it comes back.
const TOLD_MOST: usize = 400;

/// How long before an end of its session's turn a line message that set it
/// to work must have gone in for that end to be its: the two are stamped
/// by different clocks.
const LINE_SKEW: Duration = Duration::seconds(2);

/// How soon a request whose end its line message went in too near to tell
/// is due, so that whether its session is at work is asked then.
const SKEWED_DUE: Duration = Duration::minutes(3);

/// The line messages to sessions whose going in holds an end of their
/// work: when each went in, or none for one still to go. One not here
/// went no way it can (refused, withdrawn, or unread), so ends count.
pub(crate) type WentIn = BTreeMap<Uuid, Option<DateTime<Utc>>>;

/// Session `id` as the hub names it: its uuid as one is written, under the
/// machine or engine it was named on (`devbox/<id>`); none when it names no
/// session's uuid.
pub(crate) fn session_key(id: &str) -> Option<String> {
    let id = id.trim();
    let (on, bare) = id
        .rsplit_once('/')
        .map_or((None, id), |(on, bare)| (Some(on.trim()), bare.trim()));
    let uuid = Uuid::parse_str(bare).ok()?;
    Some(match on {
        Some(on) if !on.is_empty() => format!("{on}/{uuid}"),
        _ => uuid.to_string(),
    })
}

/// The session `about`, what a word to the person or a notice is about,
/// names by the `session:` before it; none when it says none.
fn session_named(about: &str) -> Option<&str> {
    about.trim().strip_prefix("session:").map(str::trim)
}

/// `about` as it names a session, the `session:` before it or not.
fn session_said(about: &str) -> &str {
    session_named(about).unwrap_or(about.trim())
}

/// The one of `sessions` that `about`, what a word to the person is about,
/// names: as the hub names it, or by the start of its id, under the
/// machine or engine it is on when it says one, `session:` before it or
/// not.
fn named_session<'a>(about: &str, sessions: impl Iterator<Item = &'a str>) -> Option<String> {
    let about = session_said(about);
    let whole = session_key(about);
    let (on, start) = about
        .rsplit_once('/')
        .map_or((None, about), |(on, start)| (Some(on), start));
    let start = start.to_lowercase();
    let short = start.len() >= 4 && start.chars().all(|c| c.is_ascii_hexdigit() || c == '-');
    let named: BTreeSet<&str> = sessions
        .filter(|s| {
            let (its_on, id) = s
                .rsplit_once('/')
                .map_or((None, *s), |(on, id)| (Some(on), id));
            let starts = |id: &str| id.starts_with(&start);
            whole.as_deref() == Some(*s)
                || (short
                    && on.is_none_or(|on| its_on == Some(on))
                    && (starts(id) || starts(&id.replace('-', ""))))
        })
        .collect();
    let mut named = named.into_iter();
    match (named.next(), named.next()) {
        (Some(one), None) => Some(one.to_string()),
        _ => None,
    }
}

/// Whether `ask` waits on the sessions at work for it.
pub(crate) fn work_waited(ask: &WorkItem) -> bool {
    ask.waits_on.as_deref() == Some(WORK_WAIT)
}

/// The crew tool that restarts a session, cutting the turn it is in.
const RESTART: &str = "crew.restart";
/// The crew tools whose call sets a session it names to work: a message
/// or a question sent to it, a resume, a restart.
pub(crate) const SETS_GOING: [&str; 4] = ["crew.nudge", "crew.ask_session", "crew.resume", RESTART];
/// The crew tools whose call starts a session, which its answer names.
const STARTS: [&str; 3] = ["crew.start_session", "crew.handoff", "crew.assign_ticket"];

/// Whether the work a call of crew tool `tool` sets going counts from
/// before it is sent ([`Going::since`]): what that call sets going may end
/// before it answers. An end of the turn its session was in heard between
/// then and the call taking effect counts as its too, unless what it sent
/// is known to have gone in after that end: by its line message here
/// ([`Waited::line`]), or by a machine saying it went in behind that turn
/// ([`BEHIND`]), which it can say only as that turn was running when it
/// was sent. Not a restart's: a turn finishing as the restart stops it
/// ends, finished or failed, as the work before it.
pub(crate) fn counts_before(tool: &str) -> bool {
    tool != RESTART && (SETS_GOING.contains(&tool) || STARTS.contains(&tool))
}
/// What a served call's answer says, true, when what it sent its session
/// goes in only once the turn that session is in ends.
pub(crate) const BEHIND: &str = "behind";

/// A session a boss's call set to work.
#[derive(Debug, PartialEq)]
pub(crate) struct Going {
    /// The session, as [`session_key`] names it.
    session: String,
    /// Whether what it was sent goes in only once its turn now ends.
    behind: bool,
    /// The line message it was sent, when the hub can read when it went in.
    line: Option<Uuid>,
    /// When its work counts from: what is heard of it from before then is
    /// of other work.
    since: Option<DateTime<Utc>>,
}

impl Going {
    /// Session `id`, named on `on` (a machine or an engine) when it was,
    /// set to work; none when `id` names no session.
    pub(crate) fn of(id: &str, on: Option<&str>) -> Option<Self> {
        let named = on.map_or_else(|| id.to_string(), |on| format!("{on}/{id}"));
        session_key(&named).map(|session| Self {
            session,
            behind: false,
            line: None,
            since: None,
        })
    }

    /// As it is, what it was sent going in only once its turn now ends
    /// when `behind`.
    pub(crate) fn behind(self, behind: bool) -> Self {
        Self { behind, ..self }
    }

    /// As it is, sent as line message `line`, whose going in the hub reads.
    pub(crate) fn line(self, line: Option<Uuid>) -> Self {
        Self { line, ..self }
    }

    /// As it is, its work counted from `since`, when the call that set it
    /// going was sent then; else from when it is noted.
    pub(crate) fn since(self, since: Option<DateTime<Utc>>) -> Self {
        Self { since, ..self }
    }

    /// The session a done call of crew tool `tool` with `input` set to
    /// work, by what it answered with, `output`: the session it started,
    /// and whether what it sent goes in behind the turn that one is in.
    pub(crate) fn by_call(
        tool: &str,
        input: &serde_json::Value,
        output: &serde_json::Value,
        on: Option<&str>,
    ) -> Option<Self> {
        fn named(of: &serde_json::Value) -> Option<&str> {
            of["session_id"].as_str()
        }
        match tool {
            tool if STARTS.contains(&tool) => Self::of(named(output)?, on),
            tool if SETS_GOING.contains(&tool) => Self::of(named(input)?, on)
                .map(|going| going.behind(output[BEHIND].as_bool() == Some(true))),
            _ => None,
        }
    }
}

/// What a boss's running turn heard and did of the work for the person's
/// requests, shared with the turn given to answer for it.
#[derive(Debug, Default)]
pub(crate) struct TurnWork {
    /// The requests whose work it heard end ([`work_ended`]).
    released: Vec<Released>,
    /// The work it set going, with those it left waiting on it
    /// ([`set_going`]).
    working: Vec<Working>,
    /// Those come back to carry on that it was given.
    carried_on: Vec<Uuid>,
    /// Those it gave the person any words of, holding words too.
    worded: BTreeSet<Uuid>,
    /// Those its words to the person named, by handle or as what they were
    /// about.
    named: BTreeSet<Uuid>,
    /// Those it told the person what answers them.
    answered: BTreeSet<Uuid>,
    /// The gives of the follow-ups it heard work end in, each with whether
    /// it was handed to its run.
    follow_ups: BTreeMap<String, bool>,
    /// The follow-ups handed to its run that it hasn't taken in yet, where
    /// its run says.
    untaken: Option<Untaken>,
    /// What its words told of work a follow-up's give heard end, by that
    /// give: made once it ends having taken it in ([`turn_left`]).
    held: Vec<(String, (Uuid, Change))>,
}

impl TurnWork {
    /// Notes `asks`, whose work it heard end.
    pub(crate) fn release(&mut self, asks: Vec<Released>) {
        self.released.extend(asks);
    }

    /// Notes that it heard work end in the follow-up given as `give`.
    fn followed(&mut self, give: &str) {
        self.follow_ups.entry(give.to_string()).or_default();
    }

    /// Notes that the follow-up given as `give` was handed to its run.
    pub(crate) fn handed(&mut self, give: &str) {
        self.follow_ups.insert(give.to_string(), true);
    }

    /// Notes `untaken`, what of the follow-ups handed to its run it hasn't
    /// taken in yet.
    pub(crate) fn runs_with(&mut self, untaken: Untaken) {
        self.untaken = Some(untaken);
    }

    /// What of the follow-ups handed to its run it hasn't taken in yet,
    /// where its run says.
    pub(crate) fn untaken(&self) -> Option<Untaken> {
        self.untaken.clone()
    }

    /// Notes `asks`, come back to carry on, as given it.
    pub(crate) fn carried(&mut self, asks: impl IntoIterator<Item = Uuid>) {
        self.carried_on.extend(asks);
    }

    /// Notes that it told the person `said`: words of `to`, if only to hold
    /// them on, naming them when `named`; the answer of `answers`, which it
    /// names as those it was for; and, `about` a session, what that
    /// session's ended work came to. Gives the changes that makes: each
    /// request released for it that it answers, or whose work it heard end
    /// in that session, told of that work, and so given words, as it read
    /// that end ([`told_in`]); those of a follow-up's it holds. None of
    /// `uncounted`, on which its word is no reply.
    fn said(
        &mut self,
        (to, named): (&[Uuid], bool),
        (answers, uncounted): (&[Uuid], &BTreeSet<Uuid>),
        said: &str,
        about: Option<&str>,
    ) -> Vec<(Uuid, Change)> {
        let counted: Vec<Uuid> = answers
            .iter()
            .copied()
            .filter(|ask| !uncounted.contains(ask))
            .collect();
        self.worded.extend(to);
        if named {
            self.named.extend(to);
        }
        self.named.extend(&counted);
        self.answered.extend(counted);
        let session = about.and_then(|about| self.released_in(about));
        let said = told_as(said);
        let (follow_ups, untaken) = (&self.follow_ups, self.untaken.as_ref());
        let (worded, held) = (&mut self.worded, &mut self.held);
        self.released
            .iter_mut()
            .filter(|r| reaches(r, answers, session.as_deref()))
            .filter(|r| !uncounted.contains(&r.ask))
            .filter_map(|r| {
                let reading = told_in(follow_ups, untaken, &r.give);
                if reading == Told::Unread {
                    return None;
                }
                if answers.contains(&r.ask) {
                    r.answered = Some(said.clone());
                }
                worded.insert(r.ask);
                let told = Change::ToldOf {
                    session: r.session.clone(),
                    end: r.end.clone(),
                    said: said.clone(),
                };
                match reading {
                    Told::Held(give) => {
                        held.push((give, (r.ask, told)));
                        None
                    }
                    _ => Some((r.ask, told)),
                }
            })
            .collect()
    }

    /// The session of the work it heard end that `about`, what a word to
    /// the person is about, names.
    fn released_in(&self, about: &str) -> Option<String> {
        named_session(about, self.released.iter().map(|r| r.session.as_str()))
    }

    /// Whether a word to the person for `asks`, `about` what it is about,
    /// is about a session: one named to no request, about a session's id,
    /// or one whose work it heard end.
    fn of_session(&self, asks: &[Uuid], about: Option<&str>) -> bool {
        asks.is_empty() && about.is_some_and(|a| names_session(a) || self.released_in(a).is_some())
    }

    /// Notes that its closing words, `said`, replied to `to`, answering
    /// `answers` ([`replies_to`]), but for `uncounted`: the changes that
    /// makes.
    fn replied(
        &mut self,
        (to, answers): (&[Uuid], &[Uuid]),
        said: &str,
        uncounted: &BTreeSet<Uuid>,
    ) -> Vec<(Uuid, Change)> {
        self.said((to, false), (answers, uncounted), said, None)
    }

    /// The requests whose work it heard end that a word to the person
    /// answering `answers`, `about` what it is about, tells of.
    fn reached(&self, answers: &[Uuid], about: Option<&str>) -> BTreeSet<Uuid> {
        let session = about.and_then(|about| self.released_in(about));
        self.released
            .iter()
            .filter(|r| reaches(r, answers, session.as_deref()))
            .map(|r| r.ask)
            .collect()
    }

    /// The person's requests the work a call it makes sets going may serve,
    /// beside those it was `given` in their words: those come back to carry
    /// on, and those whose work it heard end ([`work_ended`]).
    fn serving(&self, given: impl IntoIterator<Item = Uuid>) -> BTreeSet<Uuid> {
        self.carried_on
            .iter()
            .copied()
            .chain(self.released.iter().map(|r| r.ask))
            .chain(given)
            .collect()
    }

    /// Notes the work a call of it set going for `asks`, as `run`.
    fn set_to_work(&mut self, run: Run, asks: Vec<(Uuid, bool)>) {
        if !asks.is_empty() {
            self.working.push(Working { run, asks });
        }
    }

    /// Takes what its words told of work a follow-up's give heard end
    /// ([`Self::said`]), when that is `give`'s or any give's.
    fn take_held(&mut self, give: Option<&str>) -> Vec<(Uuid, Change)> {
        let (taken, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut self.held)
            .into_iter()
            .partition(|(of, _)| give.is_none_or(|give| give == of.as_str()));
        self.held = kept;
        taken.into_iter().map(|(_, change)| change).collect()
    }

    /// Takes the requests released for it that `of` picks, to settle or
    /// put back once.
    pub(crate) fn take_released(&mut self, of: impl Fn(&Released) -> bool) -> Vec<Released> {
        let (taken, kept) = std::mem::take(&mut self.released).into_iter().partition(of);
        self.released = kept;
        taken
    }

    /// Takes what becomes of the work it set going as it ends at `now`
    /// ([`Self::ending_of`]): nothing, when it wasn't `kept`.
    pub(crate) fn take_ending(&mut self, kept: bool, now: DateTime<Utc>) -> Vec<(Uuid, Change)> {
        let working = std::mem::take(&mut self.working);
        working
            .iter()
            .filter(|_| kept)
            .flat_map(|w| self.ending_of(w, now))
            .collect()
    }

    /// What becomes of `w`, work a call of it set going, as it ends at
    /// `now`: it is tied to the one request it served alone, or else to the
    /// one of them its words named; and once one of them was tied, or told
    /// what answers it, those it gave no words at all are let go of it.
    fn ending_of(
        &self,
        Working { run, asks }: &Working,
        now: DateTime<Utc>,
    ) -> Vec<(Uuid, Change)> {
        let ids = || asks.iter().map(|(ask, _)| *ask);
        let alone = asks.iter().find(|(_, tied)| *tied).map(|(ask, _)| *ask);
        let named: Vec<Uuid> = ids().filter(|ask| self.named.contains(ask)).collect();
        let by_name = match (alone, named.as_slice()) {
            (None, [one]) => Some(*one),
            _ => None,
        };
        let tied = alone.or(by_name);
        // As its words named them, though a tie made no change to an unclear run.
        let lets_go = tied.is_some() || ids().any(|ask| self.answered.contains(&ask));
        by_name
            .map(|ask| (ask, Change::Tie(run.clone())))
            .into_iter()
            .chain(
                ids()
                    .filter(|ask| lets_go && Some(*ask) != tied && !self.worded.contains(ask))
                    .map(|ask| (ask, Change::LetGo(run.clone(), now))),
            )
            .collect()
    }
}

/// Reads item `id` and has it wait as `to` gives for it, read again while
/// others change it meanwhile: it as it was and as it is then, when open,
/// and `to` gives it a wait.
pub(super) async fn rewaited(
    store: &dyn BossStore,
    id: Uuid,
    to: impl Fn(&WorkItem) -> Option<WorkWait>,
) -> Result<Option<(WorkItem, WorkItem)>> {
    for _ in 0..REWAITS {
        let Some(was) = store.item(id).await?.filter(|i| i.state.is_open()) else {
            return Ok(None);
        };
        let Some(wait) = to(&was) else {
            return Ok(None);
        };
        if store.rewait(&was, &wait).await? {
            let now = was.with_wait(wait);
            return Ok(Some((was, now)));
        }
    }
    Err(eyre!("item {id} kept changing as its work was"))
}

/// What `changed`, a change of request `ask`'s work wait, came to: none,
/// its error logged, when it failed, so those after it still change.
fn logged<T>(ask: Uuid, changed: Result<T>) -> Option<T> {
    changed
        .inspect_err(|e| tracing::warn!(ask = %ask, error = %format!("{e:#}"), "a request's work wait wasn't changed: it is left as it was"))
        .ok()
}

/// `said`, a word to the person, as a request keeps it.
fn told_as(said: &str) -> String {
    super::clip(said, TOLD_MOST)
}

/// How a word to the person tells of work a turn heard end in a give, as
/// the turn read that end ([`told_in`]).
#[derive(Debug, PartialEq)]
enum Told {
    /// At once: the give is the turn's own.
    Now,
    /// Held for the follow-up of this give, to count only should the turn
    /// end having taken it.
    Held(String),
    /// Not at all: the word came before the end was read.
    Unread,
}

/// How a word to the person tells of work a turn heard end in `give`: at
/// once when that is the turn's own give; held for that follow-up once it
/// was handed to the run and, where `untaken` says, taken in; not at all
/// before. `follow_ups` has the follow-ups' gives, each with whether it was
/// handed to the run.
fn told_in(follow_ups: &BTreeMap<String, bool>, untaken: Option<&Untaken>, give: &str) -> Told {
    let waits = || {
        let id = crate::boss::inbox::given_as(give);
        untaken.is_some_and(|u| u.waits(&id))
    };
    match follow_ups.get(give).copied() {
        None => Told::Now,
        Some(true) if !waits() => Told::Held(give.to_string()),
        Some(_) => Told::Unread,
    }
}

/// `wait`, with its work `work`, waiting on nothing, due at no time, and
/// owed back to the boss at `carry_at`, once none of `work` goes on.
fn settled(wait: WorkWait, work: Vec<Waited>, carry_at: Option<DateTime<Utc>>) -> WorkWait {
    match work.iter().all(|w| w.ended.is_some()) {
        true => WorkWait {
            waits_on: None,
            due_at: None,
            due_told_at: None,
            carry_at,
            work,
        },
        false => WorkWait { work, ..wait },
    }
}

/// Whether the person is still owed what `w`'s ended work came to.
pub(crate) fn owed(w: &Waited) -> bool {
    w.ended.is_some() && w.told.is_none()
}

/// Whether `w`'s ended work stays as more work is set going: its outcome
/// still owed, or told of work tied to it, which may close it.
fn stays(w: &Waited) -> bool {
    owed(w) || (w.ended.is_some() && w.tied)
}

/// `ask`'s work as `each` has it, when that changes it.
fn reworked(ask: &WorkItem, each: impl Fn(&Waited) -> Waited) -> Option<WorkWait> {
    let work: Vec<Waited> = ask.work.iter().map(each).collect();
    (work != ask.work).then(|| WorkWait {
        work,
        ..ask.work_wait()
    })
}

/// `ask` waiting on `going`'s session too, the work it sets going there
/// apart from any it was set going before, tied to it when `tied`, counted
/// from `since`: due at `due_at`, or later when it was due later already,
/// and keeping the ended work that stays ([`stays`]), of that session's
/// too. Each end heard there ends the first of its work going on
/// ([`heard`]). None when it doesn't take it on ([`takes`]).
fn work_for(
    ask: &WorkItem,
    going: &Going,
    tied: bool,
    since: DateTime<Utc>,
    due_at: DateTime<Utc>,
) -> Option<WorkWait> {
    let waiting = work_waited(ask);
    takes(ask).then(|| WorkWait {
        waits_on: Some(WORK_WAIT.to_string()),
        due_at: Some(
            ask.due_at
                .filter(|_| waiting)
                .map_or(due_at, |was| was.max(due_at)),
        ),
        due_told_at: None,
        carry_at: None,
        work: ask
            .work
            .iter()
            .filter(|w| {
                (w.session != going.session || w.ended.is_none() || stays(w))
                    && (waiting || stays(w))
            })
            .cloned()
            .chain(std::iter::once(Waited {
                session: going.session.clone(),
                since,
                ended: None,
                told: None,
                told_end: None,
                behind: going.behind.then_some(Behind::Turn),
                tied,
                unclear: false,
                line: going.line,
            }))
            .collect(),
    })
}

/// `ask` once the end `n` of `session`'s work is heard, as `n` is to each
/// of its work there going on ([`reads`]): the turn passed of each that
/// went in behind it; the first that can end ended, and with it each whose
/// line message is known to have gone in before ([`ended_by`]); due soon
/// ([`SKEWED_DUE`]) when one went in too near `n` to tell, that one untied
/// for good ([`Waited::unclear`]), as a later end may be taken for its. As
/// it is when `n`, given again, ended its work already, its outcome still
/// owed. None when `n` changes none of it.
fn heard(ask: &WorkItem, session: &str, n: &Notice, went_in: &WentIn) -> Option<WorkWait> {
    let end = &n.notice.dedupe;
    if let Some(was) = ask
        .work
        .iter()
        .find(|w| w.session == session && w.ended.as_ref() == Some(end))
    {
        return (n.gives > 1 && was.told.is_none()).then(|| ask.work_wait());
    }
    if !work_waited(ask) {
        return None;
    }
    let readings: Vec<Reads> = ask
        .work
        .iter()
        .map(|w| reads(w, session, n, went_in))
        .collect();
    let first = readings
        .iter()
        .position(|r| matches!(r, Reads::Ends { .. }));
    let work: Vec<Waited> = ask
        .work
        .iter()
        .zip(&readings)
        .enumerate()
        .map(|(at, (w, read))| match read {
            Reads::Passes => Waited {
                behind: Some(Behind::Passed(end.clone())),
                ..w.clone()
            },
            Reads::Near => Waited {
                tied: false,
                unclear: true,
                ..w.clone()
            },
            Reads::Ends { lined } if *lined || first == Some(at) => ended_by(w, end),
            _ => w.clone(),
        })
        .collect();
    let soon = Some(n.recorded_at + SKEWED_DUE).filter(|_| readings.contains(&Reads::Near));
    let due_at = match (ask.due_at, soon) {
        (Some(due), Some(soon)) => Some(due.min(soon)),
        (due, _) => due,
    };
    (work != ask.work || due_at != ask.due_at).then(|| {
        settled(
            WorkWait {
                due_at,
                ..ask.work_wait()
            },
            work,
            ask.due_at,
        )
    })
}

/// What the end `n` of `session`'s work is to `w`, work of a request
/// ([`heard`]).
#[derive(Debug, PartialEq)]
enum Reads {
    /// Nothing: other work, or work from after it, or ended already.
    Not,
    /// The turn it went in behind passed.
    Passes,
    /// Too near when its line message went in to tell.
    Near,
    /// Its end, though only the first such counts unless `lined`, its line
    /// message known to have gone in before.
    Ends { lined: bool },
}

/// What `n`, the end of `session`'s work, is to `w`, as `went_in` has when
/// its line message went in, the one not there still to ([`Reads`]). When
/// that is known it tells more than that `w` went in behind a turn.
fn reads(w: &Waited, session: &str, n: &Notice, went_in: &WentIn) -> Reads {
    if w.session != session || w.ended.is_some() || n.recorded_at < w.since {
        return Reads::Not;
    }
    match w.line.and_then(|line| went_in.get(&line)) {
        Some(None) => Reads::Not,
        Some(Some(went)) if *went > n.notice.at => Reads::Not,
        Some(Some(went)) if *went + LINE_SKEW >= n.notice.at => Reads::Near,
        Some(Some(_)) => Reads::Ends { lined: true },
        None => match &w.behind {
            Some(Behind::Turn) => Reads::Passes,
            Some(Behind::Passed(passed)) if *passed == n.notice.dedupe => Reads::Not,
            _ => Reads::Ends { lined: false },
        },
    }
}

/// `w` ended by `end`, what the person was told of it kept unless that
/// was of another end.
fn ended_by(w: &Waited, end: &str) -> Waited {
    let same = w.told_end.as_deref().is_none_or(|told| told == end);
    Waited {
        ended: Some(end.to_string()),
        told: w.told.clone().filter(|_| same),
        told_end: w.told_end.clone().filter(|_| same),
        ..w.clone()
    }
}

/// `ask` with the work of `ended` going on again, what the person was told
/// of it kept, when it still waits on it, or waits on nothing still owed
/// back when it was due.
fn unended(ask: &WorkItem, ended: &[&Released]) -> Option<WorkWait> {
    let work: Vec<Waited> = ask
        .work
        .iter()
        .map(|w| {
            match ended
                .iter()
                .any(|r| r.session == w.session && w.ended.as_ref() == Some(&r.end))
            {
                true => Waited {
                    ended: None,
                    ..w.clone()
                },
                false => w.clone(),
            }
        })
        .collect();
    if work == ask.work {
        return None;
    }
    if work_waited(ask) {
        return Some(WorkWait {
            work,
            ..ask.work_wait()
        });
    }
    let due_at = ended.iter().find(|r| r.all).map(|r| r.due_at)?;
    (ask.waits_on.is_none() && ask.due_at.is_none() && ask.carry_at == Some(due_at)).then(|| {
        WorkWait {
            waits_on: Some(WORK_WAIT.to_string()),
            due_at: Some(due_at),
            due_told_at: None,
            carry_at: None,
            work,
        }
    })
}

/// `ask` no longer waiting on `run` while it goes on untied to it: with
/// none of its work left going on, owed back to the boss at `now` unless it
/// is already. None when it waits on no such run.
fn unworked(ask: &WorkItem, run: &Run, now: DateTime<Utc>) -> Option<WorkWait> {
    let work: Vec<Waited> = ask
        .work
        .iter()
        .filter(|w| !run.going(w) || w.tied)
        .cloned()
        .collect();
    (work_waited(ask) && work != ask.work)
        .then(|| settled(ask.work_wait(), work, ask.carry_at.or(Some(now))))
}

/// `ask` with `run`, going on still, tied to it, unless an end too near to
/// tell made it unclear. Its other work is left as it is: ended before, it
/// brings its request back once more, never closes it unanswered.
fn tie(ask: &WorkItem, run: &Run) -> Option<WorkWait> {
    reworked(ask, |w| Waited {
        tied: w.tied || (run.going(w) && !w.unclear),
        ..w.clone()
    })
}

/// `ask` with the person told `said`, as a request keeps it ([`told_as`]),
/// of what its work in `session`, ended by `end`, came to, where they
/// weren't told of it yet.
fn told_of(ask: &WorkItem, session: &str, end: &str, said: &str) -> Option<WorkWait> {
    reworked(ask, |w| {
        match w.told.is_none() && w.session == session && w.ended.as_deref() == Some(end) {
            true => Waited {
                told: Some(said.to_string()),
                told_end: Some(end.to_string()),
                ..w.clone()
            },
            false => w.clone(),
        }
    })
}

/// A change of one request's work wait that its turn's words or end make.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Change {
    /// The run tied to it ([`tie`]).
    Tie(Run),
    /// Let go of the run, as at the time ([`unworked`]).
    LetGo(Run, DateTime<Utc>),
    /// The person told what its work in a session, ended by an end, came
    /// to ([`told_of`]).
    ToldOf {
        session: String,
        end: String,
        said: String,
    },
}

impl Change {
    /// `ask` as it makes it, when that changes it.
    fn of(&self, ask: &WorkItem) -> Option<WorkWait> {
        match self {
            Self::Tie(run) => tie(ask, run),
            Self::LetGo(run, now) => unworked(ask, run, *now),
            Self::ToldOf { session, end, said } => told_of(ask, session, end, said),
        }
    }
}

/// Makes each of `changes`, by the request it changes: those it changed.
/// One that fails is logged and let be.
async fn noted(store: &dyn BossStore, changes: &[(Uuid, Change)]) -> BTreeSet<Uuid> {
    let mut changed = BTreeSet::new();
    for (ask, change) in changes {
        let made = rewaited(store, *ask, |i| change.of(i)).await;
        if logged(*ask, made).flatten().is_some() {
            changed.insert(*ask);
        }
    }
    changed
}

/// Whether `ask` takes on work set going for it: the boss holds it, it is
/// watched for nothing, and it waits on nothing but work.
fn takes(ask: &WorkItem) -> bool {
    ask.state.is_open()
        && ask.holder == Holder::Boss
        && ask.watch.is_none()
        && (work_waited(ask) || (ask.waits_on.is_none() && ask.due_at.is_none()))
}

/// Leaves the person's requests `going`'s session is set to work for
/// ([`served`]) that take it on ([`takes`]) waiting on it, tied to it when
/// it serves one alone, due after the longest wait between times back
/// should its end never be heard.
pub(crate) async fn set_going(store: &dyn BossStore, c: &Conversation, going: Option<Going>) {
    let Some(going) = going else {
        return;
    };
    let read = async {
        let mut taking = Vec::new();
        for id in served(store, c).await? {
            taking.extend(store.item(id).await?.filter(takes).map(|ask| ask.id));
        }
        eyre::Ok((taking, store.now().await?))
    };
    let (asks, now) = match read.await {
        Ok(read) => read,
        Err(e) => {
            tracing::warn!(conversation = %c.id, session = %going.session, error = %format!("{e:#}"), "the requests a session was set to work for weren't left waiting on it: they come back to the boss as any");
            return;
        }
    };
    let (since, due_at) = (going.since.unwrap_or(now), now + carry_wait(CARRIES_MAX));
    let tied = asks.len() == 1;
    let mut left = Vec::new();
    for ask in asks {
        let set = rewaited(store, ask, |item| {
            work_for(item, &going, tied, since, due_at)
        })
        .await;
        if logged(ask, set).flatten().is_some() {
            left.push((ask, tied));
        }
    }
    if let Some(turn) = crate::boss::hands::boss_turn() {
        let run = Run {
            session: going.session.clone(),
            since,
        };
        turn.work(|w| w.set_to_work(run, left));
    }
}

/// The person's requests the work a call of `c`'s running turn sets going
/// may serve: a helper's own; else those its turn may serve
/// ([`TurnWork::serving`]) given those `c` holds open that it was given in
/// their words.
async fn served(store: &dyn BossStore, c: &Conversation) -> Result<BTreeSet<Uuid>> {
    if let Some(own) = c.child.as_ref().and_then(|k| k.helps()) {
        return Ok(BTreeSet::from([own]));
    }
    let given = asks::given_open(store, c, None).await?;
    let given = given.into_iter().map(|ask| ask.id);
    Ok(match crate::boss::hands::boss_turn() {
        Some(turn) => turn.work(|w| w.serving(given)),
        None => given.collect(),
    })
}

/// The work a call of a running turn set going ([`set_going`]): its run,
/// and the requests it left waiting on it, each with whether it was the
/// one it served.
#[derive(Debug, Clone)]
pub(crate) struct Working {
    run: Run,
    asks: Vec<(Uuid, bool)>,
}

/// The work one call set going in a session, as each request it serves
/// waits on it: in that session, counted from `since`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Run {
    session: String,
    since: DateTime<Utc>,
}

impl Run {
    /// Whether `w` is this run's, going on still.
    fn going(&self, w: &Waited) -> bool {
        w.session == self.session && w.since == self.since && w.ended.is_none()
    }
}

/// Settles what `turn` heard end and set going of the person's requests'
/// work, however it ended: once it was `kept`, makes what its words and
/// end changed ([`TurnWork::take_ending`]), and what they told of work its
/// follow-ups heard end, those it took in, the requests told replied to,
/// and gives the requests to close as replied ([`settle`]); else puts back
/// to wait on their work those it heard it end for ([`unrelease`]),
/// letting go of nothing and telling none.
pub(crate) async fn turn_left(
    store: &dyn BossStore,
    turn: &crate::boss::closing::BossTurn,
    kept: bool,
) -> Result<Vec<WorkItem>> {
    if turn.work(|w| w.released.is_empty() && w.working.is_empty()) {
        return Ok(Vec::new());
    }
    let now = store.now().await?;
    let (released, ending, held) = turn.work(|w| {
        (
            w.take_released(|_| true),
            w.take_ending(kept, now),
            w.take_held(None),
        )
    });
    if !kept {
        unrelease(store, &released).await?;
        return Ok(Vec::new());
    }
    noted(store, &ending).await;
    let told: Vec<Uuid> = noted(store, &held).await.into_iter().collect();
    if !told.is_empty() {
        if let Err(e) = store.replied(&told, now).await {
            tracing::warn!(error = %format!("{e:#}"), "the requests a turn's follow-ups told of weren't marked replied to");
        }
    }
    settle(store, &released).await
}

/// A request a turn heard the work of one of its sessions end for
/// ([`work_ended`]).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Released {
    pub(crate) ask: Uuid,
    /// The session whose work ended.
    session: String,
    /// The key of the end it ended by.
    end: String,
    /// The give of the turn it was heard in.
    pub(crate) give: String,
    /// When the request was due, should its work never be heard to end.
    due_at: DateTime<Utc>,
    /// Whether that was the last of its work, so it waits on nothing.
    all: bool,
    /// What the turn told the person that answers the request itself.
    answered: Option<String>,
}

/// Ends, for the turn given `given` as `give`, in the order they came, the
/// work of each session whose end they tell, for each open request of
/// `c`'s family set it: those it ended, though one could not be. Work sent
/// as a line message counts only an end after `went_in` says it went in.
pub(crate) async fn work_ended<F, Fut>(
    store: &dyn BossStore,
    c: &Conversation,
    given: &[Notice],
    give: &str,
    went_in: F,
) -> Result<Vec<Released>>
where
    F: FnOnce(Vec<Uuid>) -> Fut,
    Fut: Future<Output = WentIn>,
{
    let ends: Vec<(String, &Notice)> = given
        .iter()
        .filter(|n| ENDS_WORK.contains(&n.notice.kind))
        .filter_map(|n| {
            let about = session_named(n.notice.about.as_deref()?)?;
            Some((session_key(about)?, n))
        })
        .collect();
    if ends.is_empty() {
        return Ok(Vec::new());
    }
    let items: Vec<WorkItem> = store
        .items(c.root(), true)
        .await?
        .into_iter()
        .filter(|i| !i.work.is_empty())
        .collect();
    let lines: BTreeSet<Uuid> = items
        .iter()
        .flat_map(|i| &i.work)
        .filter(|w| w.ended.is_none())
        .filter_map(|w| w.line)
        .collect();
    let went_in = match lines.is_empty() {
        true => BTreeMap::new(),
        false => went_in(lines.into_iter().collect()).await,
    };
    let mut released = Vec::new();
    for (session, n) in &ends {
        for ask in items.iter().map(|i| i.id) {
            let changed = rewaited(store, ask, |i| heard(i, session, n, &went_in)).await;
            if let Some((was, now)) = logged(ask, changed).flatten() {
                released.extend(released_by(&was, &now, session, n, give));
            }
        }
    }
    Ok(released)
}

/// Hears, for `turn`, given `given` as `give`, the end of the work they tell
/// ([`work_ended`]): the requests it ends for released for it, to settle
/// by what it tells the person.
pub(crate) async fn hear_ends<F, Fut>(
    store: &dyn BossStore,
    c: &Conversation,
    turn: &crate::boss::closing::BossTurn,
    (given, give): (&[Notice], &str),
    went_in: F,
) -> Result<()>
where
    F: FnOnce(Vec<Uuid>) -> Fut,
    Fut: Future<Output = WentIn>,
{
    let released = work_ended(store, c, given, give, went_in).await?;
    turn.work(|w| {
        if give != turn.id() {
            w.followed(give);
        }
        w.release(released)
    });
    Ok(())
}

/// Puts back to wait on their work the requests released for `turn` by
/// `give`, which it never took or never ran to its end ([`unrelease`]),
/// what it held of a follow-up's tells forgotten.
pub(crate) async fn untaken(
    store: &dyn BossStore,
    turn: &crate::boss::closing::BossTurn,
    give: &str,
) -> Result<()> {
    let released = turn.work(|w| {
        w.take_held(Some(give));
        w.take_released(|r| r.give == give)
    });
    unrelease(store, &released).await
}

/// `now`, a request that was `was` before `n`, the end of `session`'s work,
/// was heard by the turn given it as `give`, released for that turn, when
/// `n` ended its work there.
fn released_by(
    was: &WorkItem,
    now: &WorkItem,
    session: &str,
    n: &Notice,
    give: &str,
) -> Option<Released> {
    let ended = now
        .work
        .iter()
        .any(|w| w.session == session && w.ended.as_ref() == Some(&n.notice.dedupe));
    let due_at = was.due_at.or(was.carry_at).filter(|_| ended)?;
    Some(Released {
        ask: now.id,
        session: session.to_string(),
        end: n.notice.dedupe.clone(),
        give: give.to_string(),
        due_at,
        all: !work_waited(now),
        answered: None,
    })
}

/// Whether a word to the person, `text`, of the event `kind`, finishing
/// what they asked when `done`, tells them what work came to: more than to
/// hold them off, as an answer, a finish or a problem.
pub(crate) fn tells_outcome(text: &str, kind: Option<EventKind>, done: bool) -> bool {
    !crate::quick_reply::holds_off(text)
        && (done || matches!(kind, None | Some(EventKind::Finished | EventKind::Problem)))
}

/// Those of `to`, the requests a word to the person was for, that it
/// answers, when it tells what their work came to ([`tells_outcome`]):
/// those it was for, when `named` names them; else the one it was for,
/// when it was for one and isn't about a session (`of_session`).
fn answering(outcome: bool, named: bool, of_session: bool, to: &[Uuid]) -> &[Uuid] {
    match (outcome, named, to) {
        (true, true, to) => to,
        (true, false, [_]) if !of_session => to,
        _ => &[],
    }
}

/// Notes what a word for the person by `c`'s running turn, once it was
/// sent them or kept to reach them, does for the person's requests:
/// `said`, its text, the event it reports, and whether it finishes what
/// they asked, to `asks`, which it `named` when the boss named them, or,
/// for none, a helper's own and those the turn was given in their words
/// where it was told, `place`. Any word is words of theirs; telling what
/// work came to, it answers them ([`answering`]); `about` a session, it
/// tells what the ended work of that session came to, so that each request
/// it ended for, the person told of it, may be closed without telling them
/// again: none it is no reply on ([`uncounted`]).
pub(crate) async fn told(
    store: &dyn BossStore,
    c: &Conversation,
    (text, kind, done): (&str, Option<EventKind>, bool),
    (asks, named): (&[Uuid], bool),
    place: Option<&str>,
    about: Option<&str>,
) {
    let Some(turn) = crate::boss::hands::boss_turn() else {
        return;
    };
    let outcome = tells_outcome(text, kind, done);
    let noting = async {
        let to = match asks.is_empty() {
            false => asks.to_vec(),
            true => c
                .child
                .as_ref()
                .and_then(|k| k.helps())
                .into_iter()
                .chain(asks::given_asks(store, c, place).await?)
                .collect(),
        };
        let named = named && !asks.is_empty();
        let of_session = turn.work(|w| w.of_session(asks, about));
        let answers = answering(outcome, named, of_session, &to);
        let about = about.filter(|_| outcome);
        let naming: &[Uuid] = match named {
            true => &to,
            false => &[],
        };
        let no_reply = uncounted(store, c, &turn, (answers, about), (naming, place)).await;
        let changes = turn.work(|w| w.said((&to, named), (answers, &no_reply), text, about));
        let heard: Vec<Uuid> = noted(store, &changes).await.into_iter().collect();
        match heard.is_empty() {
            true => Ok(()),
            false => store.replied(&heard, store.now().await?).await,
        }
    };
    if let Err(e) = noting.await {
        tracing::warn!(conversation = %c.id, error = %format!("{e:#}"), "what a tell did for the person's requests wasn't noted: those whose work ended come back to the boss");
    }
}

/// Those of the requests `turn` heard the work of end that a word of
/// `c`'s answering `answers`, `about` what it is about, tells of but is
/// no reply on: when it is main's, those it didn't name among `named` that
/// a word of it where it landed, `place`, is none on
/// ([`asks::counts_unnamed`]), and any that can't be read. Told of their
/// work, they come back for it to name them.
async fn uncounted(
    store: &dyn BossStore,
    c: &Conversation,
    turn: &crate::boss::closing::BossTurn,
    (answers, about): (&[Uuid], Option<&str>),
    (named, place): (&[Uuid], Option<&str>),
) -> BTreeSet<Uuid> {
    let mut uncounted = BTreeSet::new();
    if c.child.is_some() {
        return uncounted;
    }
    let reached = turn.work(|w| w.reached(answers, about));
    for id in reached.into_iter().filter(|id| !named.contains(id)) {
        let counts = match store.item(id).await {
            Ok(Some(item)) => asks::counts_unnamed(c, place, &item),
            Ok(None) => {
                tracing::warn!(conversation = %c.id, ask = %id, "a request a word to the person told of is gone: the word is no reply on it");
                false
            }
            Err(e) => {
                tracing::warn!(conversation = %c.id, ask = %id, error = %format!("{e:#}"), "a request a word to the person told of couldn't be read: the word is no reply on it");
                false
            }
        };
        if !counts {
            uncounted.insert(id);
        }
    }
    uncounted
}

/// Those of `to` that closing words, `said`, answer ([`answering`]).
fn replies_to<'a>(to: &'a [Uuid], said: &str) -> &'a [Uuid] {
    answering(tells_outcome(said, None, false), false, false, to)
}

/// Whether a word to the person answering `answers`, about the work of
/// `session` that ended, tells of `r`.
fn reaches(r: &Released, answers: &[Uuid], session: Option<&str>) -> bool {
    answers.contains(&r.ask) || session == Some(r.session.as_str())
}

/// Whether `about`, what a word to the person is about, names a session.
fn names_session(about: &str) -> bool {
    session_key(session_said(about)).is_some()
}

/// Notes on `turn` of `c` that its closing words, `said` where it landed,
/// `place`, replied to `to`, the requests it was given
/// ([`TurnWork::replied`]), none it is no reply on ([`uncounted`]), and
/// makes what that changes of their work. A guard: `owed` gives main only
/// its own requests.
pub(crate) async fn reply_told(
    store: &dyn BossStore,
    c: &Conversation,
    turn: &crate::boss::closing::BossTurn,
    (to, place): (&[Uuid], Option<&str>),
    said: &str,
) {
    let answers = replies_to(to, said);
    let no_reply = uncounted(store, c, turn, (answers, None), (&[], place)).await;
    let changes = turn.work(|w| w.replied((to, answers), said, &no_reply));
    noted(store, &changes).await;
}

/// Whether `ask`, all its work ended in `released`, is answered: the
/// person was told what each of its sessions came to, and each was tied
/// to it, or the turn it was released for answered it as its last work
/// ended.
fn closes(ask: &WorkItem, released: &[Released]) -> bool {
    let answered = || {
        released
            .iter()
            .any(|r| r.ask == ask.id && r.all && r.answered.is_some())
    };
    !ask.work.is_empty()
        && ask.work.iter().all(|w| w.told.is_some())
        && (ask.work.iter().all(|w| w.tied) || answered())
}

/// Settles each request whose work all ended in `released`: those answered
/// ([`closes`]) to be closed as replied, which it gives; the rest back to
/// the boss once in their time, still owed their answer, never closed
/// unasked. One that can't be read or changed is let be, to come back when
/// it was due.
pub(crate) async fn settle(store: &dyn BossStore, released: &[Released]) -> Result<Vec<WorkItem>> {
    let now = store.now().await?;
    let ended: BTreeSet<Uuid> = released.iter().filter(|r| r.all).map(|r| r.ask).collect();
    let mut closing = Vec::new();
    for id in ended {
        let Some(ask) = logged(id, store.item(id).await).flatten().filter(stalled) else {
            continue;
        };
        match closes(&ask, released) {
            true => closing.push(ask),
            false => {
                logged(id, store.carry(id, ask.carry_at, owed_at(&ask, now)).await);
            }
        }
    }
    Ok(closing)
}

/// Puts the work `released` heard end back to going on, when the turn that
/// heard it was never kept, or never took the give that told it: the end
/// given again ends it again, what the person was told of it kept: a
/// follow-up's tells are held till its turn ends ([`turn_left`]). A request
/// closed or set waiting on other work meanwhile is let be.
pub(crate) async fn unrelease(store: &dyn BossStore, released: &[Released]) -> Result<()> {
    let by: BTreeMap<Uuid, Vec<&Released>> = released.iter().fold(BTreeMap::new(), |mut by, r| {
        by.entry(r.ask).or_default().push(r);
        by
    });
    for (ask, ended) in by {
        logged(ask, rewaited(store, ask, |i| unended(i, &ended)).await);
    }
    Ok(())
}

/// When the work of `ask` that goes on has run [`WORK_RUNS_MAX`], while
/// that is after `now`.
fn runs_to(ask: &WorkItem, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    ask.work
        .iter()
        .filter(|w| w.ended.is_none())
        .map(|w| w.since + WORK_RUNS_MAX)
        .min()
        .filter(|at| *at > now)
}

/// `ask`, due at `now`, as `at_work` finds its sessions whose work goes on:
/// put off while any is at work, or the hub can't tell, and that work has
/// run less than [`WORK_RUNS_MAX`], due again after the longest wait
/// between times back, by that at the latest; else back to the boss now.
fn due(ask: &WorkItem, now: DateTime<Utc>, at_work: Option<bool>) -> WorkWait {
    match runs_to(ask, now).filter(|_| at_work != Some(false)) {
        Some(at) => WorkWait {
            due_at: Some((now + carry_wait(CARRIES_MAX)).min(at)),
            due_told_at: None,
            ..ask.work_wait()
        },
        None => WorkWait {
            waits_on: None,
            due_at: None,
            due_told_at: None,
            carry_at: Some(now),
            work: ask.work.clone(),
        },
    }
}

/// Brings `item`, a request waiting on its work and due now, back to the
/// boss, or puts it off, as `at_work` finds those of its sessions whose
/// work goes on, asked only while that work may run on ([`due`]).
pub(crate) async fn come_due<F, Fut>(
    store: &dyn BossStore,
    item: &WorkItem,
    at_work: F,
) -> Result<()>
where
    F: FnOnce(Vec<String>) -> Fut,
    Fut: Future<Output = Option<bool>>,
{
    let now = store.now().await?;
    let at_work = match runs_to(item, now) {
        Some(_) => {
            let going = item.work.iter().filter(|w| w.ended.is_none());
            at_work(going.map(|w| w.session.clone()).collect()).await
        }
        None => Some(false),
    };
    let due_at = item.due_at;
    rewaited(store, item.id, |ask| {
        (work_waited(ask) && ask.due_at == due_at).then(|| due(ask, now, at_work))
    })
    .await
    .map(drop)
}

/// A request's wait on `session`'s work alone, set going at `since` and due
/// at `due_at`.
#[cfg(test)]
pub(crate) fn waiting_on(session: &str, since: DateTime<Utc>, due_at: DateTime<Utc>) -> WorkWait {
    WorkWait {
        waits_on: Some(WORK_WAIT.to_string()),
        due_at: Some(due_at),
        due_told_at: None,
        carry_at: None,
        work: vec![Waited {
            session: session.to_string(),
            since,
            ended: None,
            told: None,
            told_end: None,
            behind: None,
            tied: true,
            unclear: false,
            line: None,
        }],
    }
}

/// When the line messages of `lines` went in, read where none can be.
#[cfg(test)]
pub(crate) async fn unlined(_: Vec<Uuid>) -> WentIn {
    WentIn::new()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_session_is_named_by_its_uuid_on_the_engine_or_machine_it_is_on() {
        let id = Uuid::new_v4();
        assert_eq!(
            session_key(&format!(" {} ", id.simple())),
            Some(id.to_string())
        );
        assert_eq!(
            session_key(&format!("claude/{}", id.to_string().to_uppercase())),
            Some(format!("claude/{id}"))
        );
        assert_eq!(session_key("the build"), None, "a name is no session's id");
        assert_eq!(session_key("devbox/the build"), None);
    }

    #[test]
    fn a_tell_names_a_session_as_a_boss_says_it() {
        let (one, two) = (Uuid::new_v4(), Uuid::new_v4());
        let on = format!("devbox/{two}");
        let sessions = [one.to_string(), on.clone()];
        let named = |about: &str| named_session(about, sessions.iter().map(String::as_str));
        assert_eq!(named(&format!("session:{one}")), Some(one.to_string()));
        assert_eq!(
            named(&one.to_string()[..8]),
            Some(one.to_string()),
            "by a short id"
        );
        assert_eq!(
            named(&format!("session:{}", &one.simple().to_string()[..8])),
            Some(one.to_string())
        );
        assert_eq!(
            named(&format!("session:devbox/{}", &two.to_string()[..8])),
            Some(on.clone())
        );
        assert_eq!(
            named(&format!("laptop/{}", &two.to_string()[..8])),
            None,
            "on another machine"
        );
        assert_eq!(named("ab"), None, "too short to name one");
        assert_eq!(named("the build"), None);
        let alike = [
            format!("{}-1111-4111-8111-111111111111", &one.to_string()[..8]),
            one.to_string(),
        ];
        assert_eq!(
            named_session(&one.to_string()[..8], alike.iter().map(String::as_str)),
            None,
            "a start two share names neither"
        );
    }

    #[test]
    fn a_word_is_about_a_session_by_its_whole_id_or_the_start_of_one_heard_end() {
        let session = Uuid::new_v4().to_string();
        let mut heard = TurnWork::default();
        heard.release(vec![Released {
            ask: Uuid::new_v4(),
            session: session.clone(),
            end: "end:1".into(),
            give: "t:1".into(),
            due_at: Utc::now(),
            all: true,
            answered: None,
        }]);
        let short = format!("session:{}", &session[..8]);
        assert!(
            heard.of_session(&[], Some(&short)),
            "by the start of its id"
        );
        assert!(TurnWork::default().of_session(&[], Some(&session)));
        assert!(
            !TurnWork::default().of_session(&[], Some(&short)),
            "the start of the id of no work heard end"
        );
        assert!(
            !heard.of_session(&[Uuid::new_v4()], Some(&session)),
            "named"
        );
        assert!(!heard.of_session(&[], Some("the nightly build")));
    }

    #[test]
    fn work_a_call_sets_going_counts_from_before_it_is_sent_but_a_restarts() {
        for tool in [
            "crew.nudge",
            "crew.ask_session",
            "crew.resume",
            "crew.start_session",
        ] {
            assert!(counts_before(tool), "{tool}");
        }
        assert!(
            !counts_before("crew.restart"),
            "the turn it cuts ends as it goes"
        );
        assert!(!counts_before("crew.approve"), "it sets nothing going");
        assert!(
            !counts_before("crew.take_on"),
            "taking a session on starts no turn of it"
        );
    }

    #[test]
    fn the_sessions_calls_set_to_work_are_named_as_their_ends_name_them() {
        let id = Uuid::new_v4();
        let to = json!({ "session_id": id.to_string() });
        let session = |going: Option<Going>| going.map(|g| (g.session, g.behind));
        for tool in SETS_GOING {
            assert_eq!(
                session(Going::by_call(tool, &to, &json!({}), Some("devbox"))),
                Some((format!("devbox/{id}"), false)),
                "{tool}"
            );
        }
        assert_eq!(
            session(Going::by_call(
                "crew.nudge",
                &to,
                &json!({ (BEHIND): true }),
                None
            )),
            Some((id.to_string(), true)),
            "what goes in once its turn ends is behind it"
        );
        assert_eq!(
            session(Going::by_call(
                "crew.start_session",
                &json!({}),
                &json!({ "session_id": id.to_string() }),
                None
            )),
            Some((id.to_string(), false))
        );
        assert_eq!(
            session(Going::by_call(
                "crew.start_session",
                &json!({}),
                &json!({ "id": id.to_string() }),
                None
            )),
            None,
            "only the session it started is named"
        );
        assert_eq!(
            session(Going::by_call("crew.stop", &to, &json!({}), None)),
            None
        );
        assert_eq!(
            session(Going::by_call(
                "crew.nudge",
                &json!({ "session_id": "the build" }),
                &json!({}),
                None
            )),
            None,
            "only a session's id is waited on"
        );
    }

    #[test]
    fn an_end_keeps_what_was_told_of_it_or_of_an_end_never_kept() {
        let told = |told_end: Option<&str>| Waited {
            session: "s".into(),
            since: Utc::now(),
            ended: None,
            told: Some("green".into()),
            told_end: told_end.map(Into::into),
            behind: None,
            tied: true,
            unclear: false,
            line: None,
        };
        let after = |w: Waited, end: &str| ended_by(&w, end).told;
        assert_eq!(after(told(Some("e1")), "e1").as_deref(), Some("green"));
        assert_eq!(
            after(told(None), "e1").as_deref(),
            Some("green"),
            "told before ends were kept with it"
        );
        assert_eq!(after(told(Some("e1")), "e2"), None, "of another end");
    }

    /// DW-1308: a word to the person tells of an end a follow-up gave only
    /// once the turn's run took that follow-up in, as its live turn says,
    /// and then holds it for when the turn ends.
    #[tokio::test]
    async fn a_word_tells_of_a_follow_ups_end_only_once_the_run_takes_it_in() {
        use crate::hub_core::live_turns::{relay, Applied, Control, LiveTurns};
        use workforce_agent::runner::{InjectedMessage, ProgressEvent};
        use workforce_agent::tools::approval::SelfServe;

        let turns = LiveTurns::new("agent");
        let (live, _inbox) = turns
            .begin("s1", SelfServe::Unanswerable, None, None)
            .await
            .unwrap();
        let (give, session) = ("t:1:1", Uuid::new_v4().to_string());
        let mut work = TurnWork::default();
        work.runs_with(live.untaken());
        work.followed(give);
        work.release(vec![Released {
            ask: Uuid::new_v4(),
            session: session.clone(),
            end: "end:1".into(),
            give: give.into(),
            due_at: Utc::now(),
            all: true,
            answered: None,
        }]);
        let injected = InjectedMessage::UserMessage {
            text: "A session finished its turn.".into(),
            user: "person".into(),
            external_id: Some(crate::boss::inbox::given_as(give)),
        };
        assert_eq!(
            turns.apply("s1", Control::Inject(injected)).await,
            Applied::Injected
        );
        work.handed(give);
        let about = format!("session:{session}");
        let tells = |work: &mut TurnWork| {
            let now = work.said(
                (&[], false),
                (&[], &BTreeSet::new()),
                "The tests passed.",
                Some(&about),
            );
            (now.len(), work.held.len())
        };
        assert_eq!(
            tells(&mut work),
            (0, 0),
            "handed, not taken in: no word of it"
        );

        let (progress, events) = tokio::sync::mpsc::channel(4);
        let (relayed, mut heard) = tokio::sync::mpsc::channel(4);
        tokio::spawn(relay(events, relayed, live.watch()));
        progress
            .send(ProgressEvent::InjectedMessage { count: 1 })
            .await
            .unwrap();
        heard.recv().await.unwrap();
        assert_eq!(
            tells(&mut work),
            (0, 1),
            "taken in: held for the turn's end"
        );
    }
}
