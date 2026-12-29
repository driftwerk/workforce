//! The person's requests whose work goes on (DW-1302 §7.2): every request
//! a boss's call may serve waits on the session it sets to work, so none
//! comes back to be answered again meanwhile. That work is a request's
//! alone, tied to it, when it was the one request the call served, or the
//! one of them the turn's words named; one the turn gave no words at all,
//! while another the call served was tied or answered, is let go of it as
//! the turn ends ([`TurnWork::take_ending`]). Once a turn of the family
//! hears all of a request's work end, it closes as replied when the person
//! was told what each of its sessions came to and each was tied, or the
//! turn answered it as its last work ended; else it comes back to the boss
//! once, told what the person heard of that work ([`settle`]). It comes
//! back when due too, should its end never be heard while none of its
//! sessions is at work, and once its work ran past [`WORK_RUNS_MAX`]
//! whatever it is at ([`come_due`]).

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

/// The one of `sessions` that `about`, what a word to the person is about,
/// names: as the hub names it, or by the start of its id, under the
/// machine or engine it is on when it says one, `session:` before it or
/// not.
fn named_session<'a>(about: &str, sessions: impl Iterator<Item = &'a str>) -> Option<String> {
    let about = about.trim();
    let about = about.strip_prefix("session:").unwrap_or(about).trim();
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
}

impl TurnWork {
    /// Notes `asks`, whose work it heard end.
    pub(crate) fn release(&mut self, asks: Vec<Released>) {
        self.released.extend(asks);
    }

    /// Notes `asks`, come back to carry on, as given it.
    pub(crate) fn carried(&mut self, asks: impl IntoIterator<Item = Uuid>) {
        self.carried_on.extend(asks);
    }

    /// Notes that it told the person `said`, words of `to`, if only to hold
    /// them on, which named those when `named`, and answers `answers` of
    /// them: those released for it are answered by it.
    pub(crate) fn said(&mut self, to: &[Uuid], named: bool, answers: &[Uuid], said: &str) {
        self.worded.extend(to);
        if named {
            self.named.extend(to);
        }
        self.answered.extend(answers);
        self.released
            .iter_mut()
            .filter(|r| answers.contains(&r.ask))
            .for_each(|r| r.answered = Some(told_as(said)));
    }

    /// Notes that its closing words, `said`, replied to `to` ([`answering`]).
    pub(crate) fn replied(&mut self, to: &[Uuid], said: &str) {
        let outcome = tells_outcome(said, None, false);
        self.said(to, false, answering(outcome, false, false, to), said);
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

    /// Notes the work a call of it set going for `asks`, in `session`.
    fn set_to_work(&mut self, session: String, asks: Vec<(Uuid, bool)>) {
        if !asks.is_empty() {
            self.working.push(Working { session, asks });
        }
    }

    /// Takes the requests released for it that `of` picks, to settle or
    /// put back once.
    pub(crate) fn take_released(&mut self, of: impl Fn(&Released) -> bool) -> Vec<Released> {
        let (taken, kept) = std::mem::take(&mut self.released).into_iter().partition(of);
        self.released = kept;
        taken
    }

    /// Takes what becomes of the work it set going as it ends
    /// ([`Self::ending_of`]).
    pub(crate) fn take_ending(&mut self) -> Ending {
        let working = std::mem::take(&mut self.working);
        working
            .iter()
            .fold(Ending::default(), |ending, w| ending.and(self.ending_of(w)))
    }

    /// What becomes of `w`, work a call of it set going, as it ends: it is
    /// tied to the one request it served alone, or else to the one of them
    /// its words named; and once one of them was tied, or told what answers
    /// it, those it gave no words at all are let go of it.
    fn ending_of(&self, Working { session, asks }: &Working) -> Ending {
        let ids = || asks.iter().map(|(ask, _)| *ask);
        let alone = asks.iter().find(|(_, tied)| *tied).map(|(ask, _)| *ask);
        let named: Vec<Uuid> = ids().filter(|ask| self.named.contains(ask)).collect();
        let by_name = match (alone, named.as_slice()) {
            (None, [one]) => Some(*one),
            _ => None,
        };
        let tied = alone.or(by_name);
        let lets_go = tied.is_some() || ids().any(|ask| self.answered.contains(&ask));
        let of = |ask: Uuid| (ask, session.clone());
        Ending {
            tied: by_name.into_iter().map(of).collect(),
            unserved: ids()
                .filter(|ask| lets_go && Some(*ask) != tied && !self.worded.contains(ask))
                .map(of)
                .collect(),
        }
    }
}

/// What becomes of the work a turn set going as it ends
/// ([`TurnWork::take_ending`]): each by the request and the session.
#[derive(Debug, Default, Clone, PartialEq)]
pub(crate) struct Ending {
    /// The work its words tied to a request.
    tied: Vec<(Uuid, String)>,
    /// The work let go of by a request it was never for.
    unserved: Vec<(Uuid, String)>,
}

impl Ending {
    /// Whether nothing becomes of any of it.
    pub(crate) fn is_empty(&self) -> bool {
        self.tied.is_empty() && self.unserved.is_empty()
    }

    /// It, and what becomes of `more`.
    fn and(mut self, more: Self) -> Self {
        self.tied.extend(more.tied);
        self.unserved.extend(more.unserved);
        self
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
fn owed(w: &Waited) -> bool {
    w.ended.is_some() && w.told.is_none()
}

/// `ask`'s work as `each` has it, when that changes it.
fn reworked(ask: &WorkItem, each: impl Fn(&Waited) -> Waited) -> Option<WorkWait> {
    let work: Vec<Waited> = ask.work.iter().map(each).collect();
    (work != ask.work).then(|| WorkWait {
        work,
        ..ask.work_wait()
    })
}

/// `ask` waiting on `going`'s session too, tied to it when `tied`, its
/// work counted from `since`: due at `due_at`, or later when it was due
/// later already, and keeping the ended work whose outcome the person is
/// still owed. None when the boss doesn't hold it, or it waits on, or is
/// watched for, anything else.
fn work_for(
    ask: &WorkItem,
    going: &Going,
    tied: bool,
    since: DateTime<Utc>,
    due_at: DateTime<Utc>,
) -> Option<WorkWait> {
    let waiting = work_waited(ask);
    let free = ask.waits_on.is_none() && ask.due_at.is_none();
    (ask.holder == Holder::Boss && ask.watch.is_none() && (waiting || free)).then(|| WorkWait {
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
            .filter(|w| w.session != going.session && (waiting || owed(w)))
            .cloned()
            .chain(std::iter::once(Waited {
                session: going.session.clone(),
                since,
                ended: None,
                told: None,
                behind: going.behind.then_some(Behind::Turn),
                tied,
                line: going.line,
            }))
            .collect(),
    })
}

/// `ask` once the end `n` of `session`'s work is heard: its work there
/// ended, or, when it went in behind the turn `n` ends, that turn passed;
/// as it is when `n`, given again, ended it already, its outcome still
/// owed. None when it ended otherwise, or `n` is of work before it: from
/// before it was set going, or before its line message went in, as
/// `went_in` has when each did, the one not there still to.
fn heard(
    ask: &WorkItem,
    session: &str,
    n: &Notice,
    went_in: &BTreeMap<Uuid, DateTime<Utc>>,
) -> Option<WorkWait> {
    let end = &n.notice.dedupe;
    let at = ask.work.iter().position(|w| w.session == session)?;
    let was = &ask.work[at];
    if was.ended.as_ref() == Some(end) {
        return (n.gives > 1 && was.told.is_none()).then(|| ask.work_wait());
    }
    let before_line = was
        .line
        .is_some_and(|line| went_in.get(&line).is_none_or(|went| *went > n.notice.at));
    if was.ended.is_some() || !work_waited(ask) || n.recorded_at < was.since || before_line {
        return None;
    }
    let now = match &was.behind {
        Some(Behind::Turn) => Waited {
            behind: Some(Behind::Passed(end.clone())),
            ..was.clone()
        },
        Some(Behind::Passed(passed)) if passed == end => return None,
        _ => Waited {
            ended: Some(end.clone()),
            ..was.clone()
        },
    };
    let work = ask
        .work
        .iter()
        .enumerate()
        .map(|(i, w)| match i == at {
            true => now.clone(),
            false => w.clone(),
        })
        .collect();
    Some(settled(ask.work_wait(), work, ask.due_at))
}

/// `ask` with the work of `ended` going on again, when it still waits on
/// it, or waits on nothing still owed back when it was due.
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

/// `ask` no longer waiting on the work of `sessions`: with none of its
/// work left going on, owed back to the boss at `now` unless it is already.
fn unworked(ask: &WorkItem, sessions: &[String], now: DateTime<Utc>) -> Option<WorkWait> {
    let work = ask
        .work
        .iter()
        .filter(|w| !sessions.contains(&w.session))
        .cloned()
        .collect();
    work_waited(ask).then(|| settled(ask.work_wait(), work, ask.carry_at.or(Some(now))))
}

/// `ask` with the work of `sessions` tied to it.
fn tie(ask: &WorkItem, sessions: &[String]) -> Option<WorkWait> {
    reworked(ask, |w| Waited {
        tied: w.tied || sessions.contains(&w.session),
        ..w.clone()
    })
}

/// `ask` with the person told `said` of what the ended work of `sessions`
/// came to, where they weren't told of it yet.
fn told_of(ask: &WorkItem, sessions: &[String], said: &str) -> Option<WorkWait> {
    reworked(ask, |w| Waited {
        told: w.told.clone().or_else(|| {
            (w.ended.is_some() && sessions.contains(&w.session)).then(|| told_as(said))
        }),
        ..w.clone()
    })
}

/// Leaves the person's requests `going`'s session is set to work for
/// ([`served`]) waiting on it, tied to it when it serves one alone, due
/// after the longest wait between times back should its end never be
/// heard.
pub(crate) async fn set_going(store: &dyn BossStore, c: &Conversation, going: Option<Going>) {
    let Some(going) = going else {
        return;
    };
    let read = async { eyre::Ok((served(store, c).await?, store.now().await?)) };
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
        turn.work(|w| w.set_to_work(going.session.clone(), left));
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

/// The work a call of a running turn set going ([`set_going`]): its
/// session, and the requests it left waiting on it, each with whether it
/// was the one it served.
#[derive(Debug, Clone)]
pub(crate) struct Working {
    session: String,
    asks: Vec<(Uuid, bool)>,
}

/// Leaves the requests of `ending` as their turn, `kept` or not, left
/// them ([`TurnWork::take_ending`]): each tied to the work its words tied
/// it to, when it was kept; each let go of the work never its, to come
/// back to be answered.
pub(crate) async fn turn_ended(store: &dyn BossStore, ending: &Ending, kept: bool) -> Result<()> {
    if ending.is_empty() {
        return Ok(());
    }
    if kept {
        for (id, sessions) in by_ask(ending.tied.iter().map(|(ask, s)| (*ask, s))) {
            logged(id, rewaited(store, id, |ask| tie(ask, &sessions)).await);
        }
    }
    let now = store.now().await?;
    for (id, sessions) in by_ask(ending.unserved.iter().map(|(ask, s)| (*ask, s))) {
        logged(
            id,
            rewaited(store, id, |ask| unworked(ask, &sessions, now)).await,
        );
    }
    Ok(())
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
    Fut: Future<Output = BTreeMap<Uuid, DateTime<Utc>>>,
{
    let ends: Vec<(String, &Notice)> = given
        .iter()
        .filter(|n| ENDS_WORK.contains(&n.notice.kind))
        .filter_map(|n| {
            let about = n.notice.about.as_deref()?.strip_prefix("session:")?;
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
/// again.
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
    let noted = async {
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
        let of_session = asks.is_empty() && about.is_some();
        let answers = answering(outcome, named, of_session, &to);
        let released = turn.work(|w| {
            w.said(&to, named, answers, text);
            w.released.clone()
        });
        let Some((session, of)) = about
            .filter(|_| outcome)
            .and_then(|about| told_about(&released, about))
        else {
            return Ok(());
        };
        let sessions = [session];
        let mut heard = Vec::new();
        for ask in of {
            let changed = rewaited(store, ask, |i| told_of(i, &sessions, text)).await;
            heard.extend(logged(ask, changed).flatten().map(|_| ask));
        }
        match heard.is_empty() {
            true => Ok(()),
            false => store.replied(&heard, store.now().await?).await,
        }
    };
    if let Err(e) = noted.await {
        tracing::warn!(conversation = %c.id, error = %format!("{e:#}"), "what a tell did for the person's requests wasn't noted: those whose work ended come back to the boss");
    }
}

/// The session of `released` that a word to the person `about` it names,
/// and the requests whose work ended there.
fn told_about(released: &[Released], about: &str) -> Option<(String, BTreeSet<Uuid>)> {
    let session = named_session(about, released.iter().map(|r| r.session.as_str()))?;
    let of = released
        .iter()
        .filter(|r| r.session == session)
        .map(|r| r.ask)
        .collect();
    Some((session, of))
}

/// The sessions of `work`, by the request each is at work for.
fn by_ask<'a>(work: impl Iterator<Item = (Uuid, &'a String)>) -> BTreeMap<Uuid, Vec<String>> {
    work.fold(BTreeMap::new(), |mut of, (ask, session)| {
        of.entry(ask).or_default().push(session.clone());
        of
    })
}

/// Whether `ask`, all its work ended in `released`, is answered: the turn
/// it was released for answered it as its last work ended, or the person
/// was told what each of its sessions came to, each tied to it.
fn closes(ask: &WorkItem, released: &[Released]) -> bool {
    released
        .iter()
        .any(|r| r.ask == ask.id && r.all && r.answered.is_some())
        || (!ask.work.is_empty() && ask.work.iter().all(|w| w.tied && w.told.is_some()))
}

/// Settles each request whose work all ended in `released`: those answered
/// ([`closes`]) to be closed as replied, which it gives; the rest back to
/// the boss once in their time, still owed their answer, never closed
/// unasked. One that can't be read or changed is let be, to come back when
/// it was due.
pub(crate) async fn settle(store: &dyn BossStore, released: &[Released]) -> Result<Vec<WorkItem>> {
    for r in released {
        if let Some(said) = &r.answered {
            let sessions = [r.session.clone()];
            logged(
                r.ask,
                rewaited(store, r.ask, |i| told_of(i, &sessions, said)).await,
            );
        }
    }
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
/// given again ends it again. A request closed or set waiting on other
/// work meanwhile is let be.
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
            behind: None,
            tied: true,
            line: None,
        }],
    }
}

/// When the line messages of `lines` went in, read where none can be.
#[cfg(test)]
pub(crate) async fn unlined(_: Vec<Uuid>) -> BTreeMap<Uuid, DateTime<Utc>> {
    BTreeMap::new()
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

    /// What a request's work wait meets, in the table below: sessions and
    /// requests are named by their place.
    #[derive(Debug, Clone, Copy)]
    enum Event {
        /// A turn begins, given the person's words of `given` and `carried`
        /// come back to carry on.
        Turn {
            given: &'static [usize],
            carried: &'static [usize],
        },
        /// A call sets session `s` to work, by a line message the hub reads
        /// when `line`.
        Send { s: usize, line: bool },
        /// The line message last sent session `s` goes in.
        GoesIn(usize),
        /// A tell of `text` to `to`, those given when none, which names them
        /// when `named`, about session `about`.
        Tell {
            to: &'static [usize],
            named: bool,
            text: &'static str,
            about: Option<usize>,
        },
        /// The turn's closing words to those it was given.
        Reply(&'static str),
        /// Session `s`'s turn ends.
        End(usize),
        /// The turn ends, kept.
        TurnEnd,
        /// `minutes` pass, then what is due comes due, `at_work` finding its
        /// sessions so.
        Due { minutes: i64, at_work: Option<bool> },
    }
    use Event::*;

    /// What became of a request.
    #[derive(Debug, Clone, PartialEq)]
    enum Became {
        /// It waits on its work.
        Waits,
        /// It closes as replied.
        Closes,
        /// It comes back to the boss once, with what the person was told of
        /// its work, if anything.
        Back(Option<&'static str>),
        /// Nothing holds it: it was never set waiting.
        Open,
    }

    const HOLDING: &str = "On it: checking that now.";

    /// The requests and the turn as the table's events leave them, by the
    /// pure transitions the store's changes are made of.
    struct World {
        now: DateTime<Utc>,
        asks: Vec<WorkItem>,
        closed: BTreeSet<usize>,
        sessions: Vec<String>,
        lines: BTreeMap<usize, Uuid>,
        went_in: BTreeMap<Uuid, DateTime<Utc>>,
        turn: TurnWork,
        given: Vec<Uuid>,
        ends: usize,
    }

    impl World {
        fn new() -> Self {
            let now = Utc::now();
            let c = Uuid::new_v4();
            Self {
                now,
                asks: (0..3)
                    .map(|m| WorkItem {
                        kind: crate::boss::store::ItemKind::Ask,
                        source: Some(format!("asked:dm:m{m}")),
                        ..super::super::blank(Uuid::new_v4(), c, now, now)
                    })
                    .collect(),
                closed: BTreeSet::new(),
                sessions: (0..3).map(|_| Uuid::new_v4().to_string()).collect(),
                lines: BTreeMap::new(),
                went_in: BTreeMap::new(),
                turn: TurnWork::default(),
                given: Vec::new(),
                ends: 0,
            }
        }

        fn ids(&self, of: &[usize]) -> Vec<Uuid> {
            of.iter().map(|&i| self.asks[i].id).collect()
        }

        fn at(&self, id: Uuid) -> usize {
            self.asks.iter().position(|a| a.id == id).unwrap()
        }

        fn rewait(&mut self, id: Uuid, to: impl Fn(&WorkItem) -> Option<WorkWait>) -> bool {
            let at = self.at(id);
            match to(&self.asks[at]) {
                Some(wait) => {
                    self.asks[at] = self.asks[at].with_wait(wait);
                    true
                }
                None => false,
            }
        }

        fn tick(&mut self) {
            self.now += Duration::seconds(1);
        }

        fn apply(&mut self, event: Event) {
            self.tick();
            match event {
                Turn { given, carried } => {
                    let carried = self.ids(carried);
                    self.turn = TurnWork::default();
                    self.turn.carried(carried);
                    self.given = self.ids(given);
                }
                Send { s, line } => {
                    let line = line.then(Uuid::new_v4);
                    if let Some(line) = line {
                        self.lines.insert(s, line);
                    }
                    let going = Going::of(&self.sessions[s], None).unwrap().line(line);
                    let open: Vec<Uuid> = self
                        .given
                        .iter()
                        .copied()
                        .filter(|id| !self.closed.contains(&self.at(*id)))
                        .collect();
                    let asks = self.turn.serving(open);
                    let tied = asks.len() == 1;
                    let due_at = self.now + carry_wait(CARRIES_MAX);
                    let now = self.now;
                    let left = asks
                        .into_iter()
                        .filter(|id| self.rewait(*id, |a| work_for(a, &going, tied, now, due_at)))
                        .map(|id| (id, tied))
                        .collect();
                    self.turn.set_to_work(going.session, left);
                }
                GoesIn(s) => {
                    self.went_in.insert(self.lines[&s], self.now);
                }
                Tell {
                    to,
                    named,
                    text,
                    about,
                } => {
                    let asks = self.ids(to);
                    let to = match asks.is_empty() {
                        true => self.given.clone(),
                        false => asks.clone(),
                    };
                    let named = named && !asks.is_empty();
                    let outcome = tells_outcome(text, None, false);
                    let answers =
                        answering(outcome, named, asks.is_empty() && about.is_some(), &to);
                    self.turn.said(&to, named, answers, text);
                    let about = about.filter(|_| outcome).map(|s| self.sessions[s].clone());
                    let told = about.and_then(|about| told_about(&self.turn.released, &about));
                    if let Some((session, of)) = told {
                        let sessions = [session];
                        for id in of {
                            self.rewait(id, |a| told_of(a, &sessions, text));
                        }
                    }
                }
                Reply(text) => {
                    let given = self.given.clone();
                    self.turn.replied(&given, text);
                }
                End(s) => {
                    self.ends += 1;
                    let session = self.sessions[s].clone();
                    let n = ending(&session, self.ends, self.now);
                    let mut released = Vec::new();
                    for ask in &mut self.asks {
                        if let Some(wait) = heard(ask, &session, &n, &self.went_in) {
                            let now = ask.with_wait(wait);
                            let was = std::mem::replace(ask, now);
                            released.extend(released_by(&was, ask, &session, &n, "t"));
                        }
                    }
                    self.turn.release(released);
                }
                TurnEnd => {
                    let ending = self.turn.take_ending();
                    let released = self.turn.take_released(|_| true);
                    let now = self.now;
                    for (id, sessions) in by_ask(ending.tied.iter().map(|(a, s)| (*a, s))) {
                        self.rewait(id, |a| tie(a, &sessions));
                    }
                    for (id, sessions) in by_ask(ending.unserved.iter().map(|(a, s)| (*a, s))) {
                        self.rewait(id, |a| unworked(a, &sessions, now));
                    }
                    for r in &released {
                        if let Some(said) = &r.answered {
                            let sessions = [r.session.clone()];
                            self.rewait(r.ask, |a| told_of(a, &sessions, said));
                        }
                    }
                    let all: BTreeSet<Uuid> =
                        released.iter().filter(|r| r.all).map(|r| r.ask).collect();
                    for id in all {
                        let at = self.at(id);
                        if stalled(&self.asks[at]) {
                            match closes(&self.asks[at], &released) {
                                true => {
                                    self.closed.insert(at);
                                }
                                false => {
                                    self.asks[at].carry_at = Some(owed_at(&self.asks[at], now))
                                }
                            }
                        }
                    }
                }
                Due { minutes, at_work } => {
                    self.now += Duration::minutes(minutes);
                    let now = self.now;
                    for ask in &mut self.asks {
                        if work_waited(ask) && ask.due_at.is_some_and(|d| d <= now) {
                            *ask = ask.with_wait(due(ask, now, at_work));
                        }
                    }
                }
            }
        }

        fn became(&self, at: usize) -> Became {
            let ask = &self.asks[at];
            match (self.closed.contains(&at), work_waited(ask), ask.carry_at) {
                (true, ..) => Became::Closes,
                (false, true, _) => Became::Waits,
                (false, false, Some(_)) => Became::Back(
                    TOLD.iter()
                        .copied()
                        .find(|t| ask.work.iter().any(|w| w.told.as_deref() == Some(*t))),
                ),
                (false, false, None) => Became::Open,
            }
        }
    }

    /// The words of the table's tells, as a request keeps them.
    const TOLD: [&str; 3] = [
        "The build is green.",
        "The tests pass.",
        "Fixed and merged.",
    ];

    /// The end of `session`'s turn, the `nth`, at `at`.
    fn ending(session: &str, nth: usize, at: DateTime<Utc>) -> Notice {
        Notice {
            seq: i64::try_from(nth).unwrap(),
            notice: crate::boss::store::NewNotice {
                conversation: Uuid::nil(),
                kind: NoticeKind::TurnEnd,
                source: "crew".into(),
                about: Some(format!("session:{session}")),
                dedupe: format!("end:{session}:{nth}"),
                text: "A session finished its turn.".into(),
                at,
                digest: None,
            },
            recorded_at: at,
            state: crate::boss::store::NoticeState::Pending,
            given_turn: None,
            given_at: None,
            gives: 1,
            done_at: None,
            note: None,
            waited_at: None,
            wait_claimed_at: None,
            ended_well: None,
            phone: None,
        }
    }

    fn tell(to: &'static [usize], named: bool, text: &'static str, about: Option<usize>) -> Event {
        Tell {
            to,
            named,
            text,
            about,
        }
    }

    fn about(s: usize, text: &'static str) -> Event {
        tell(&[], false, text, Some(s))
    }

    const fn given(given: &'static [usize]) -> Event {
        Turn {
            given,
            carried: &[],
        }
    }

    const NOTICES: Event = Turn {
        given: &[],
        carried: &[],
    };

    const fn send(s: usize) -> Event {
        Send { s, line: false }
    }

    #[test]
    fn a_requests_work_wait_waits_closes_or_comes_back_as_its_rules_say() {
        let (green, pass, fixed) = (TOLD[0], TOLD[1], TOLD[2]);
        let rows: &[(&str, &[Event], &[Became])] = &[
            (
                "one request, its work told: it closes",
                &[
                    given(&[0]),
                    send(0),
                    Reply(HOLDING),
                    TurnEnd,
                    NOTICES,
                    End(0),
                    about(0, green),
                    TurnEnd,
                ],
                &[Became::Closes],
            ),
            (
                "F3: set going again, its second end told, not its first: it comes back",
                &[
                    given(&[0]),
                    send(0),
                    TurnEnd,
                    NOTICES,
                    End(0),
                    send(1),
                    TurnEnd,
                    NOTICES,
                    End(1),
                    about(1, pass),
                    TurnEnd,
                ],
                &[Became::Back(Some(pass))],
            ),
            (
                "F3: told of both ends, it closes",
                &[
                    given(&[0]),
                    send(0),
                    TurnEnd,
                    NOTICES,
                    End(0),
                    about(0, green),
                    send(1),
                    TurnEnd,
                    NOTICES,
                    End(1),
                    about(1, pass),
                    TurnEnd,
                ],
                &[Became::Closes],
            ),
            (
                "F3: its work ended, set going again beside another: both wait",
                &[
                    given(&[0]),
                    send(0),
                    TurnEnd,
                    given(&[0, 1]),
                    End(0),
                    send(1),
                    TurnEnd,
                ],
                &[Became::Waits, Became::Waits],
            ),
            (
                "F3: that work told of, both come back, the first end still owed",
                &[
                    given(&[0]),
                    send(0),
                    TurnEnd,
                    given(&[0, 1]),
                    End(0),
                    send(1),
                    TurnEnd,
                    NOTICES,
                    End(1),
                    about(1, pass),
                    TurnEnd,
                ],
                &[Became::Back(Some(pass)), Became::Back(Some(pass))],
            ),
            (
                "F4: answered at a partial end, it is owed its last outcome",
                &[
                    given(&[0]),
                    send(0),
                    send(1),
                    TurnEnd,
                    NOTICES,
                    End(0),
                    about(0, green),
                    TurnEnd,
                    NOTICES,
                    End(1),
                    TurnEnd,
                ],
                &[Became::Back(Some(green))],
            ),
            (
                "F4: told its last outcome too, it closes",
                &[
                    given(&[0]),
                    send(0),
                    send(1),
                    TurnEnd,
                    NOTICES,
                    End(0),
                    about(0, green),
                    TurnEnd,
                    NOTICES,
                    End(1),
                    about(1, pass),
                    TurnEnd,
                ],
                &[Became::Closes],
            ),
            (
                "F6: two carried, a send named for one: the other, given no words, is let go",
                &[
                    Turn {
                        given: &[],
                        carried: &[0, 1],
                    },
                    send(0),
                    tell(&[0], true, HOLDING, None),
                    TurnEnd,
                ],
                &[Became::Waits, Became::Back(None)],
            ),
            (
                "F6: two carried, a send naming neither: both wait",
                &[
                    Turn {
                        given: &[],
                        carried: &[0, 1],
                    },
                    send(0),
                    TurnEnd,
                ],
                &[Became::Waits, Became::Waits],
            ),
            (
                "M1: two requests, a holding reply only: both wait, and both come back",
                &[given(&[0, 1]), send(0), Reply(HOLDING), TurnEnd],
                &[Became::Waits, Became::Waits],
            ),
            (
                "M1: their work ends untold",
                &[
                    given(&[0, 1]),
                    send(0),
                    Reply(HOLDING),
                    TurnEnd,
                    NOTICES,
                    End(0),
                    TurnEnd,
                ],
                &[Became::Back(None), Became::Back(None)],
            ),
            (
                "rule 3: the other answered, the one given no words is let go",
                &[
                    given(&[0]),
                    Turn {
                        given: &[0],
                        carried: &[1],
                    },
                    send(0),
                    tell(&[0], true, fixed, None),
                    TurnEnd,
                ],
                &[Became::Waits, Became::Back(None)],
            ),
            (
                "rule 3: the other answered unnamed, the one given no words is let go",
                &[
                    Turn {
                        given: &[0],
                        carried: &[1],
                    },
                    send(0),
                    Reply(fixed),
                    TurnEnd,
                ],
                &[Became::Waits, Became::Back(None)],
            ),
            (
                "M3: running past due while at work, it waits",
                &[
                    given(&[0]),
                    send(0),
                    TurnEnd,
                    Due {
                        minutes: 120,
                        at_work: Some(true),
                    },
                ],
                &[Became::Waits],
            ),
            (
                "M3: running past its most, it comes back all the same",
                &[
                    given(&[0]),
                    send(0),
                    TurnEnd,
                    Due {
                        minutes: 120,
                        at_work: Some(true),
                    },
                    Due {
                        minutes: 180,
                        at_work: Some(true),
                    },
                ],
                &[Became::Back(None)],
            ),
            (
                "M3: due, none of it at work, it comes back",
                &[
                    given(&[0]),
                    send(0),
                    TurnEnd,
                    Due {
                        minutes: 120,
                        at_work: Some(false),
                    },
                ],
                &[Became::Back(None)],
            ),
            (
                "M3: work added late, it is due after the last of it",
                &[
                    given(&[0]),
                    send(0),
                    TurnEnd,
                    Due {
                        minutes: 30,
                        at_work: Some(false),
                    },
                    given(&[0]),
                    send(1),
                    TurnEnd,
                    Due {
                        minutes: 40,
                        at_work: Some(false),
                    },
                ],
                &[Became::Waits],
            ),
            (
                "H2-A: two kept by S, a tell about S: neither closes, both come back told",
                &[
                    given(&[0, 1]),
                    send(0),
                    Reply(HOLDING),
                    TurnEnd,
                    NOTICES,
                    End(0),
                    about(0, green),
                    TurnEnd,
                ],
                &[Became::Back(Some(green)), Became::Back(Some(green))],
            ),
            (
                "H2-B: carried A, new B named in a holding tell: A let go, B closes told",
                &[
                    Turn {
                        given: &[1],
                        carried: &[0],
                    },
                    send(0),
                    tell(&[1], true, HOLDING, None),
                    TurnEnd,
                    NOTICES,
                    End(0),
                    about(0, fixed),
                    TurnEnd,
                ],
                &[Became::Back(None), Became::Closes],
            ),
            (
                "H2-B: a holding reply naming neither: both wait, both come back told",
                &[
                    Turn {
                        given: &[1],
                        carried: &[0],
                    },
                    send(0),
                    Reply(HOLDING),
                    TurnEnd,
                    NOTICES,
                    End(0),
                    about(0, fixed),
                    TurnEnd,
                ],
                &[Became::Back(Some(fixed)), Became::Back(Some(fixed))],
            ),
            (
                "H2: a tell naming both ties neither",
                &[
                    given(&[0, 1]),
                    send(0),
                    tell(&[0, 1], true, HOLDING, None),
                    TurnEnd,
                    NOTICES,
                    End(0),
                    about(0, green),
                    TurnEnd,
                ],
                &[Became::Back(Some(green)), Became::Back(Some(green))],
            ),
            (
                "H3: a machine's session the hub can't tell is at work: it waits",
                &[
                    given(&[0]),
                    send(0),
                    TurnEnd,
                    Due {
                        minutes: 120,
                        at_work: None,
                    },
                ],
                &[Became::Waits],
            ),
            (
                "H3: past its most, unknown or not, it comes back",
                &[
                    given(&[0]),
                    send(0),
                    TurnEnd,
                    Due {
                        minutes: 120,
                        at_work: None,
                    },
                    Due {
                        minutes: 180,
                        at_work: None,
                    },
                ],
                &[Became::Back(None)],
            ),
            (
                "M-a: steered into a turn that ends with no call, that end is not its",
                &[
                    given(&[0]),
                    Send { s: 0, line: true },
                    TurnEnd,
                    NOTICES,
                    End(0),
                    TurnEnd,
                ],
                &[Became::Waits],
            ),
            (
                "M-a: the end of the turn it went in at the idle is",
                &[
                    given(&[0]),
                    Send { s: 0, line: true },
                    TurnEnd,
                    NOTICES,
                    End(0),
                    GoesIn(0),
                    End(0),
                    about(0, green),
                    TurnEnd,
                ],
                &[Became::Closes],
            ),
            (
                "M-a: what went in before its turn ended counts that end",
                &[
                    given(&[0]),
                    Send { s: 0, line: true },
                    GoesIn(0),
                    TurnEnd,
                    NOTICES,
                    End(0),
                    TurnEnd,
                ],
                &[Became::Back(None)],
            ),
        ];
        for &(row, events, became) in rows {
            let mut world = World::new();
            events.iter().for_each(|e| world.apply(*e));
            let now: Vec<Became> = (0..became.len()).map(|at| world.became(at)).collect();
            assert_eq!(now, became, "{row}");
        }
    }
}
