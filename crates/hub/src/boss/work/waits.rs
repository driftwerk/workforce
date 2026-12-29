//! The person's requests whose work goes on (DW-1302 §7.2): each session a
//! turn sets to work for the requests it serves holds them open as it
//! does, so none comes back to the boss to be answered again meanwhile.
//! Once a turn of the family hears all of a request's work end, it closes
//! as replied when the person was told what it came to, and else comes
//! back to the boss still owed its answer; as it does when due, should its
//! end never be heard while none of its sessions is at work, and once its
//! work ran past [`WORK_RUNS_MAX`] whatever it is at.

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

/// How long a request waits on work still at work, once it was due,
/// before it comes back to the boss all the same.
pub(crate) const WORK_RUNS_MAX: Duration = Duration::hours(4);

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
/// or a question sent to it, a resume, a restart, taking it on.
pub(crate) const SETS_GOING: [&str; 5] = [
    "crew.nudge",
    "crew.ask_session",
    "crew.resume",
    RESTART,
    "crew.take_on",
];
/// The crew tools whose call starts a session, which its answer names.
const STARTS: [&str; 3] = ["crew.start_session", "crew.handoff", "crew.assign_ticket"];

/// Whether the work a call of crew tool `tool` sets going counts from
/// before it is sent ([`Going::since`]): what that call sets going may end
/// before it answers. Not a restart's: the end of the turn it cuts, heard
/// as it goes, is of the work before it.
pub(crate) fn counts_before(tool: &str) -> bool {
    tool != RESTART && (SETS_GOING.contains(&tool) || STARTS.contains(&tool))
}
/// What a served call's answer says, true, when what it sent its session
/// goes in only once the turn that session is in ends.
pub(crate) const BEHIND: &str = "behind";

/// A session a boss's call set to work.
pub(crate) struct Going {
    /// The session, as [`session_key`] names it.
    session: String,
    /// Whether the call started it.
    started: bool,
    /// Whether what it was sent goes in only once its turn now ends.
    behind: bool,
    /// When its work counts from: what is heard of it from before then is
    /// of other work.
    since: Option<DateTime<Utc>>,
}

impl Going {
    /// Session `id`, named on `on` (a machine or an engine) when it was,
    /// set to work, or `started`; none when `id` names no session.
    pub(crate) fn of(id: &str, on: Option<&str>, started: bool) -> Option<Self> {
        let named = on.map_or_else(|| id.to_string(), |on| format!("{on}/{id}"));
        session_key(&named).map(|session| Self {
            session,
            started,
            behind: false,
            since: None,
        })
    }

    /// As it is, what it was sent going in only once its turn now ends
    /// when `behind`.
    pub(crate) fn behind(self, behind: bool) -> Self {
        Self { behind, ..self }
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
            tool if STARTS.contains(&tool) => Self::of(named(output)?, on, true),
            tool if SETS_GOING.contains(&tool) => Self::of(named(input)?, on, false)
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
    /// Those it told the person more of than to hold on.
    replied: BTreeSet<Uuid>,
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

    /// Notes that it told the person more of `asks` than to hold on.
    pub(crate) fn replied_to(&mut self, asks: &[Uuid]) {
        self.replied.extend(asks);
    }

    /// Notes that it told the person what answers `asks`: those of them
    /// released for it are answered.
    pub(crate) fn answered(&mut self, asks: &[Uuid]) {
        self.replied_to(asks);
        self.released
            .iter_mut()
            .filter(|r| asks.contains(&r.ask))
            .for_each(|r| r.answered = true);
    }

    /// Takes the requests released for it that `of` picks, to settle or
    /// put back once.
    pub(crate) fn take_released(&mut self, of: impl Fn(&Released) -> bool) -> Vec<Released> {
        let (taken, kept) = std::mem::take(&mut self.released).into_iter().partition(of);
        self.released = kept;
        taken
    }

    /// Takes, of the work it set going for another request it was tied to
    /// or told more than to hold on, the requests it was neither: that
    /// work was never theirs ([`unserved`]). Work none of whose requests
    /// it was either for is kept by them all.
    pub(crate) fn take_unserved(&mut self) -> Vec<Working> {
        let replied = &self.replied;
        let theirs = |(ask, tied): &(Uuid, bool)| *tied || replied.contains(ask);
        std::mem::take(&mut self.working)
            .into_iter()
            .filter(|w| w.asks.iter().any(theirs))
            .map(|w| Working {
                asks: w.asks.into_iter().filter(|a| !theirs(a)).collect(),
                ..w
            })
            .filter(|w| !w.asks.is_empty())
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
    w.ended.is_some() && !w.told
}

/// `ask` waiting on `going`'s session too, its work counted from `since`:
/// due at `due_at`, or later when it was due later already, and keeping
/// the ended work whose outcome the person is still owed. None when the
/// boss doesn't hold it, or it waits on, or is watched for, anything else.
fn work_for(
    ask: &WorkItem,
    going: &Going,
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
                told: false,
                behind: going.behind.then_some(Behind::Turn),
            }))
            .collect(),
    })
}

/// `ask` once the end `n` of `session`'s work is heard: its work there
/// ended, or, when it went in behind the turn `n` ends, that turn passed;
/// as it is when `n`, given again, ended it already, its outcome still
/// owed. None when it ended otherwise, or `n` is of work before it.
fn heard(ask: &WorkItem, session: &str, n: &Notice) -> Option<WorkWait> {
    let end = &n.notice.dedupe;
    let at = ask.work.iter().position(|w| w.session == session)?;
    let was = &ask.work[at];
    if was.ended.as_ref() == Some(end) {
        return (n.gives > 1 && !was.told).then(|| ask.work_wait());
    }
    if was.ended.is_some() || !work_waited(ask) || n.recorded_at < was.since {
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

/// `ask` with the person told what the ended work of `sessions` came to.
fn told_of(ask: &WorkItem, sessions: &[String]) -> Option<WorkWait> {
    let work: Vec<Waited> = ask
        .work
        .iter()
        .map(|w| Waited {
            told: w.told || (w.ended.is_some() && sessions.contains(&w.session)),
            ..w.clone()
        })
        .collect();
    (work != ask.work).then(|| WorkWait {
        work,
        ..ask.work_wait()
    })
}

/// Leaves the person's requests `going`'s session is set to work for
/// ([`served`]) waiting on it, due after the longest wait between times
/// back should its end never be heard.
pub(crate) async fn set_going(store: &dyn BossStore, c: &Conversation, going: Option<Going>) {
    let Some(going) = going else {
        return;
    };
    let read = async { eyre::Ok((served(store, c, &going).await?, store.now().await?)) };
    let (asks, now) = match read.await {
        Ok(read) => read,
        Err(e) => {
            tracing::warn!(conversation = %c.id, session = %going.session, error = %format!("{e:#}"), "the requests a session was set to work for weren't left waiting on it: they come back to the boss as any");
            return;
        }
    };
    let (since, due_at) = (going.since.unwrap_or(now), now + carry_wait(CARRIES_MAX));
    let mut left = Vec::new();
    for (ask, tied) in asks {
        let set = rewaited(store, ask, |item| work_for(item, &going, since, due_at)).await;
        if logged(ask, set).flatten().is_some() {
            left.push((ask, tied));
        }
    }
    if let Some(turn) = crate::boss::hands::boss_turn().filter(|_| !left.is_empty()) {
        turn.work(|w| {
            w.working.push(Working {
                session: going.session.clone(),
                asks: left,
            });
        });
    }
}

/// The person's requests the work `going` sets going in `c`'s running turn
/// is for, each with whether it is tied to it: the one a session it
/// started is for, when it is for one alone ([`asks::started_for`]), or a
/// helper helps with; else, tied, those come back to carry on that the
/// turn was given and those whose work in that same session it heard end
/// ([`work_ended`]), and those `c` holds open that the turn was given in
/// their words, tied when one alone is served.
async fn served(
    store: &dyn BossStore,
    c: &Conversation,
    going: &Going,
) -> Result<Vec<(Uuid, bool)>> {
    if let Some(one) = match going.started {
        true => asks::started_for(store, c).await?,
        false => None,
    } {
        return Ok(vec![(one.id, true)]);
    }
    if let Some(own) = c.child.as_ref().and_then(|k| k.helps()) {
        return Ok(vec![(own, true)]);
    }
    let tied: BTreeSet<Uuid> = crate::boss::hands::boss_turn()
        .map(|turn| {
            turn.work(|w| {
                w.carried_on
                    .iter()
                    .copied()
                    .chain(
                        w.released
                            .iter()
                            .filter(|r| r.session == going.session)
                            .map(|r| r.ask),
                    )
                    .collect()
            })
        })
        .unwrap_or_default();
    let given: BTreeSet<Uuid> = asks::given_open(store, c, None)
        .await?
        .into_iter()
        .map(|ask| ask.id)
        .filter(|id| !tied.contains(id))
        .collect();
    let alone = tied.is_empty() && given.len() == 1;
    Ok(tied
        .into_iter()
        .map(|id| (id, true))
        .chain(given.into_iter().map(|id| (id, alone)))
        .collect())
}

/// The work a call of a running turn set going ([`set_going`]): its
/// session, and the requests it left waiting on it, each with whether that
/// work is for it alone ([`served`]).
#[derive(Debug, Clone)]
pub(crate) struct Working {
    session: String,
    asks: Vec<(Uuid, bool)>,
}

/// Lets go of the work a turn set going for requests it never served
/// ([`TurnWork::take_unserved`]): each comes back to be answered.
pub(crate) async fn unserved(store: &dyn BossStore, unserved: &[Working]) -> Result<()> {
    if unserved.is_empty() {
        return Ok(());
    }
    let now = store.now().await?;
    let work = unserved
        .iter()
        .flat_map(|w| w.asks.iter().map(move |(ask, _)| (*ask, &w.session)));
    for (id, sessions) in by_ask(work) {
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
    /// Whether the turn told the person what answers the request itself.
    answered: bool,
}

/// Ends, for the turn given `given` as `give`, in the order they came, the
/// work of each session whose end they tell, for each open request of
/// `c`'s family set it: those it ended, though one could not be.
pub(crate) async fn work_ended(
    store: &dyn BossStore,
    c: &Conversation,
    given: &[Notice],
    give: &str,
) -> Result<Vec<Released>> {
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
    let asks: Vec<Uuid> = store
        .items(c.root(), true)
        .await?
        .into_iter()
        .filter(|i| !i.work.is_empty())
        .map(|i| i.id)
        .collect();
    let mut released = Vec::new();
    for (session, n) in &ends {
        for &ask in &asks {
            let changed = rewaited(store, ask, |i| heard(i, session, n)).await;
            let Some((was, now)) = logged(ask, changed).flatten() else {
                continue;
            };
            let ended = now
                .work
                .iter()
                .any(|w| &w.session == session && w.ended.as_ref() == Some(&n.notice.dedupe));
            if let Some(due_at) = was.due_at.or(was.carry_at).filter(|_| ended) {
                released.push(Released {
                    ask,
                    session: session.clone(),
                    end: n.notice.dedupe.clone(),
                    give: give.to_string(),
                    due_at,
                    all: !work_waited(&now),
                    answered: false,
                });
            }
        }
    }
    Ok(released)
}

/// Whether a word to the person, `text`, of the event `kind`, finishing
/// what they asked when `done`, tells them what work came to: more than to
/// hold them off, as an answer, a finish or a problem.
pub(crate) fn tells_outcome(text: &str, kind: Option<EventKind>, done: bool) -> bool {
    !crate::quick_reply::holds_off(text)
        && (done || matches!(kind, None | Some(EventKind::Finished | EventKind::Problem)))
}

/// Notes what a word for the person by `c`'s running turn, once it was
/// sent them or kept to reach them, does for the person's requests:
/// `said`, its text, the event it reports, and whether it finishes what
/// they asked, to `asks`, or, naming none, a helper's own and those the
/// turn was given in their words where it was told, `place`. Saying more
/// than to hold on, it replies to them; telling what work came to
/// ([`tells_outcome`]), it answers them, but for those it only replies to
/// while it is `about` something, and tells what the ended work of the
/// session it is about came to.
pub(crate) async fn told(
    store: &dyn BossStore,
    c: &Conversation,
    (text, kind, done): (&str, Option<EventKind>, bool),
    asks: &[Uuid],
    place: Option<&str>,
    about: Option<&str>,
) {
    let Some(turn) = crate::boss::hands::boss_turn() else {
        return;
    };
    if crate::quick_reply::holds_off(text) {
        return;
    }
    let outcome = tells_outcome(text, kind, done);
    let noted = async {
        let replied = match asks.is_empty() {
            false => asks.to_vec(),
            true => c
                .child
                .as_ref()
                .and_then(|k| k.helps())
                .into_iter()
                .chain(asks::given_asks(store, c, place).await?)
                .collect(),
        };
        let answered: &[Uuid] = match (outcome, asks.is_empty() && about.is_some()) {
            (true, false) => replied.as_slice(),
            _ => &[],
        };
        let released = turn.work(|w| {
            w.replied_to(&replied);
            w.answered(answered);
            w.released.clone()
        });
        let session = about
            .filter(|_| outcome)
            .and_then(|about| named_session(about, released.iter().map(|r| r.session.as_str())));
        if let Some(session) = session {
            let of: BTreeSet<Uuid> = released
                .iter()
                .filter(|r| r.session == session)
                .map(|r| r.ask)
                .collect();
            let told = [session];
            for ask in of {
                logged(ask, rewaited(store, ask, |i| told_of(i, &told)).await);
            }
        }
        eyre::Ok(())
    };
    if let Err(e) = noted.await {
        tracing::warn!(conversation = %c.id, error = %format!("{e:#}"), "what a tell did for the person's requests wasn't noted: those whose work ended come back to the boss");
    }
}

/// The sessions of `work`, by the request each is at work for.
fn by_ask<'a>(work: impl Iterator<Item = (Uuid, &'a String)>) -> BTreeMap<Uuid, Vec<String>> {
    work.fold(BTreeMap::new(), |mut of, (ask, session)| {
        of.entry(ask).or_default().push(session.clone());
        of
    })
}

/// Settles each request whose work all ended in `released`: those the
/// turn it was released for answered as its last work ended, or whose
/// every session's outcome the person was told, to be closed as replied,
/// which it gives; the rest back to the boss in their time, still owed
/// their answer. One that can't be read or changed is let be, to come back
/// when it was due.
pub(crate) async fn settle(store: &dyn BossStore, released: &[Released]) -> Result<Vec<WorkItem>> {
    let answered = released.iter().filter(|r| r.answered);
    for (ask, sessions) in by_ask(answered.map(|r| (r.ask, &r.session))) {
        logged(ask, rewaited(store, ask, |i| told_of(i, &sessions)).await);
    }
    let now = store.now().await?;
    let ended: BTreeSet<Uuid> = released.iter().filter(|r| r.all).map(|r| r.ask).collect();
    let mut closing = Vec::new();
    for id in ended {
        let Some(ask) = logged(id, store.item(id).await).flatten().filter(stalled) else {
            continue;
        };
        let told = released.iter().any(|r| r.ask == id && r.all && r.answered)
            || (!ask.work.is_empty() && ask.work.iter().all(|w| w.told));
        match told {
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

/// Brings `item`, a request waiting on its work and due now, back to the
/// boss, unless `at_work` finds any of its sessions whose work goes on
/// still at work while that work has run less than [`WORK_RUNS_MAX`]: then
/// it is due again after the longest wait between times back, by that at
/// the latest.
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
    let going: Vec<&Waited> = item.work.iter().filter(|w| w.ended.is_none()).collect();
    let runs_to = going
        .iter()
        .map(|w| w.since + WORK_RUNS_MAX)
        .min()
        .filter(|at| *at > now);
    let put_off = match runs_to {
        Some(at) => {
            let sessions = going.iter().map(|w| w.session.clone()).collect();
            (at_work(sessions).await == Some(true)).then_some(at)
        }
        None => None,
    };
    let due_at = item.due_at;
    rewaited(store, item.id, |ask| {
        (work_waited(ask) && ask.due_at == due_at).then(|| match put_off {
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
        })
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
            told: false,
            behind: None,
        }],
    }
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
    }

    #[test]
    fn the_sessions_calls_set_to_work_are_named_as_their_ends_name_them() {
        let id = Uuid::new_v4();
        let to = json!({ "session_id": id.to_string() });
        let session = |going: Option<Going>| going.map(|g| (g.session, g.started, g.behind));
        for tool in SETS_GOING {
            assert_eq!(
                session(Going::by_call(tool, &to, &json!({}), Some("devbox"))),
                Some((format!("devbox/{id}"), false, false)),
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
            Some((id.to_string(), false, true)),
            "what goes in once its turn ends is behind it"
        );
        assert_eq!(
            session(Going::by_call(
                "crew.start_session",
                &json!({}),
                &json!({ "session_id": id.to_string() }),
                None
            )),
            Some((id.to_string(), true, false))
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
}
