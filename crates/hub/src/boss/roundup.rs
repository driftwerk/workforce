//! A conversation boss's roundups (DW-871 §4): when each is due, what its
//! boss is given to write it, what the hub posts of it, and the plain one
//! the hub posts itself when the boss writes none in time.

use std::collections::{BTreeMap, HashMap, HashSet};

use chrono::{DateTime, Duration, Utc};
use chrono_tz::Tz;
use eyre::{eyre, Result};
use uuid::Uuid;
use workforce_common::channels::desk::DeliveryKind;
use workforce_common::oversight::Cadence;
use workforce_desk::decision::{BossDecision, DecisionLine};
use workforce_desk::open_item::OpenItem;
use workforce_desk::update::{closed_line, decision_lines, ClosedLine, MentionedUpdate, NeedsYou};
use workforce_desk::update_cadence::{self as cadence, gate, Gate, Roundup, Saying, SectionKey};
use workforce_desk::update_routine as routine;
use workforce_desk::update_write::{EventKind, Said, SessionLink, HEADLINE_WORDS};

use super::deliver::Carded;
use super::runner::Hands;
use super::store::{
    BossStore, Conversation, Held, HeldKind, Keeping, NewNotice, Notice, NoticeKind, RoundupSlot,
    RoundupState,
};
use super::Bosses;
use crate::desk_surface::{Delivery, Stamp};

/// How long after its time the hub posts a roundup its boss hasn't.
pub(crate) const PLAIN_AFTER: Duration = Duration::minutes(10);
/// How long a replica's claim on posting a roundup holds.
const CLAIM_HOLDS: Duration = Duration::minutes(5);
/// The most late roundups one sweep posts.
const PER_SWEEP: usize = 20;
/// How far back a roundup with none before it tells, when no earlier time
/// of the person's says.
const FIRST_SINCE: Duration = Duration::days(1);
/// What the slot of a roundup the person asked for begins with.
const ASKED: &str = "now:";
/// The most of a session's latest notice its line in a roundup says.
const LINE_CHARS: usize = 200;

/// A roundup that has come: its slot, its time, and since when it tells.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Due {
    pub slot: String,
    pub at: DateTime<Utc>,
    pub since: DateTime<Utc>,
}

/// The roundup by `c` due at `now` after `last`, when the latest one made
/// was: the latest time come, any missed since folded into it; none while
/// the next is still to come.
pub(crate) fn due(
    c: &Cadence,
    last: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
    tz: &Tz,
) -> Option<Due> {
    let at = cadence::last_roundup(c, now, tz)?;
    let since = match last {
        Some(last) if at <= last => return None,
        Some(last) => last,
        None => before(c, at, tz),
    };
    Some(Due {
        slot: at.to_rfc3339(),
        at,
        since,
    })
}

/// The roundup time by `c` before `at`, or a day before it.
fn before(c: &Cadence, at: DateTime<Utc>, tz: &Tz) -> DateTime<Utc> {
    cadence::last_roundup(c, at - Duration::seconds(1), tz).unwrap_or(at - FIRST_SINCE)
}

/// With no roundup ever to come by `c`, the one that tells what was held
/// before, at once: once, by the oldest row held.
pub(crate) fn flush(
    c: &Cadence,
    held: &[Held],
    last: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
    tz: &Tz,
) -> Option<Due> {
    if cadence::next_roundup(c, now, tz).is_some() {
        return None;
    }
    let off = needs_you_only(c);
    let oldest = held
        .iter()
        .find(|h| for_roundup(h) && !(off && h.kind == HeldKind::NeedsYou))?;
    Some(Due {
        slot: format!("flush:{}", oldest.id),
        at: now,
        since: last.unwrap_or(now - FIRST_SINCE),
    })
}

/// A roundup as it is posted: told by the boss, an update, ringing.
pub(crate) fn delivery(text: &str) -> Delivery {
    Delivery {
        kind: DeliveryKind::Update,
        ..Delivery::told(text, None)
    }
    .stamped(Stamp {
        notify: true,
        said: Some("roundup"),
    })
}

/// The DM row a roundup of `conversation` is posted as, whoever posts it.
pub(crate) fn row_id(conversation: Uuid, slot: &str) -> Uuid {
    Uuid::new_v5(&conversation, slot.as_bytes())
}

/// What a held row is known by in a roundup's notice and its covers.
fn held_handle(h: &Held) -> String {
    format!("h{}", &h.id.simple().to_string()[..6])
}

/// What a session's notice is known by there.
fn notice_handle(n: &Notice) -> String {
    format!("a{}", n.seq)
}

/// The session `about` names (`session:<id>`).
fn session_of(about: Option<&str>) -> Option<&str> {
    about?.strip_prefix("session:")
}

/// What a session's notice of `kind` says it did.
fn did(kind: NoticeKind) -> &'static str {
    match kind {
        NoticeKind::Failed => "failed",
        NoticeKind::Asked => "asked a question",
        NoticeKind::Request => "asked to go on",
        NoticeKind::WatchEnd => "had a wait end",
        NoticeKind::Quiet => "went quiet",
        _ => "finished a turn",
    }
}

/// The report kind a held row is.
fn kind_of(kind: HeldKind) -> EventKind {
    match kind {
        HeldKind::NeedsYou => EventKind::NeedsYou,
        HeldKind::Problem => EventKind::Problem,
        HeldKind::Stopped => EventKind::Stopped,
        HeldKind::Finished => EventKind::Finished,
        HeldKind::Progress => EventKind::Progress,
        HeldKind::Routine | HeldKind::Decision => EventKind::Routine,
    }
}

/// How much `kind` matters in a roundup: the least first.
fn weight(kind: EventKind) -> u8 {
    match kind {
        EventKind::NeedsYou => 0,
        EventKind::Problem | EventKind::Stopped => 1,
        EventKind::Finished => 2,
        EventKind::Progress => 3,
        EventKind::Routine => 4,
    }
}

/// Whether `h` is a card that needs the person, which the hub puts before
/// them itself.
fn carded(h: &Held) -> bool {
    h.kind == HeldKind::NeedsYou && h.card.is_some()
}

/// Whether `h` goes out with a roundup: held for it, or a card that needs
/// the person, however it was kept.
fn for_roundup(h: &Held) -> bool {
    h.keeping == Keeping::Hold || h.kind == HeldKind::NeedsYou
}

/// The item `h` puts before the person, when it is a card of one.
fn item_of(h: &Held) -> Option<Uuid> {
    let about = h
        .about
        .as_deref()
        .filter(|_| h.kind == HeldKind::NeedsYou)?;
    about.strip_prefix("item:")?.parse().ok()
}

/// Whether what needs the person waits in Needs you only by `cadence`,
/// needs-you being Off.
fn needs_you_only(cadence: &Cadence) -> bool {
    gate(Saying::NeedsYou, cadence, false) == Gate::Keep
}

/// `held` as `cadence` has it now: what goes out with a roundup and what is
/// kept for asking, and how many cards wait in Needs you only, needs-you
/// being Off, past the items of `listed`, which the roundup counts itself.
fn waiting_aside(cadence: &Cadence, held: Vec<Held>, listed: &HashSet<Uuid>) -> (Vec<Held>, usize) {
    let off = needs_you_only(cadence);
    let (waiting, held): (Vec<Held>, Vec<Held>) = held
        .into_iter()
        .partition(|h| off && h.kind == HeldKind::NeedsYou);
    let elsewhere = waiting
        .iter()
        .filter(|h| item_of(h).is_none_or(|i| !listed.contains(&i)))
        .count();
    (held, elsewhere)
}

/// What is left to tell of `held`, once what the person muted is out of it.
struct Sifted {
    held: Vec<Held>,
    /// What came of a session while it was muted: folded in unsaid.
    unsaid: Vec<Uuid>,
    /// The handles of all that is left out ([`held_handle`]).
    quiet: HashSet<String>,
}

/// `held` of `c` without what is about sessions the person muted: a card
/// of one muted now stays held as it is, for a roundup after the mute.
async fn sift(hands: &dyn Hands, c: &Conversation, held: Vec<Held>) -> Sifted {
    let mut sifted = Sifted {
        held: Vec::new(),
        unsaid: Vec::new(),
        quiet: HashSet::new(),
    };
    for h in held {
        if session_of(h.about.as_deref()).is_some_and(|s| hands.hushed(c, s, h.at)) {
            sifted.quiet.insert(held_handle(&h));
            sifted.unsaid.push(h.id);
            continue;
        }
        match h.about.as_deref() {
            Some(about) if hands.muted(c, about).await => {
                sifted.quiet.insert(held_handle(&h));
            }
            _ => sifted.held.push(h),
        }
    }
    sifted
}

/// `activity` of `c`: what is told, and apart, what came of sessions while
/// the person had them muted.
fn heard(hands: &dyn Hands, c: &Conversation, activity: Vec<Notice>) -> (Vec<Notice>, Vec<Notice>) {
    activity.into_iter().partition(|n| {
        !session_of(n.notice.about.as_deref())
            .is_some_and(|s| hands.hushed(c, s, n.recorded_at) || hands.hushed(c, s, n.notice.at))
    })
}

/// The sessions `quiet` is about that `told` isn't.
fn quiet_alone(quiet: &[Notice], told: &[Notice]) -> HashSet<String> {
    let named = |ns: &[Notice]| -> HashSet<String> {
        ns.iter()
            .filter_map(|n| session_of(n.notice.about.as_deref()))
            .map(str::to_string)
            .collect()
    };
    let told = named(told);
    named(quiet)
        .into_iter()
        .filter(|s| !told.contains(s))
        .collect()
}

/// `w` without its lines about a session `muted` says is, or that cover
/// anything of the handles `quiet`, which came of a muted one: what else
/// such a line covers the hub says in its own words. With any such line,
/// its headline, which may say the same, is the hub's plain one.
fn unmuted(w: &Written, quiet: &HashSet<String>, muted: &dyn Fn(&str) -> bool) -> Written {
    let lines: Vec<Line> = w
        .lines
        .iter()
        .filter(|l| {
            !l.session.as_deref().is_some_and(muted) && !l.covers.iter().any(|h| quiet.contains(h))
        })
        .cloned()
        .collect();
    Written {
        slot: w.slot.clone(),
        headline: match lines.len() == w.lines.len() {
            true => w.headline.clone(),
            false => String::new(),
        },
        lines,
    }
}

/// The first line of `text`, at most [`LINE_CHARS`].
fn first_line(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or_default()
        .chars()
        .take(LINE_CHARS)
        .collect()
}

/// What the boss is given to write the roundup `due` of: what it held and
/// what each session did since, each by its handle, and how to write it.
pub(crate) fn brief(
    due: &Due,
    held: &[Held],
    activity: &[Notice],
    aside: &Aside,
    tz: Tz,
    link: &dyn Fn(&str) -> Option<SessionLink>,
) -> String {
    let time = |at: DateTime<Utc>| at.with_timezone(&tz).format("%H:%M").to_string();
    let mut sessions: BTreeMap<Option<&str>, Vec<String>> = BTreeMap::new();
    for h in held
        .iter()
        .filter(|h| h.keeping == Keeping::Hold && !carded(h))
    {
        sessions
            .entry(session_of(h.about.as_deref()))
            .or_default()
            .push(format!(
                "{} told, {}: \"{}\"",
                held_handle(h),
                h.kind.as_str(),
                first_line(&h.text)
            ));
    }
    for n in activity {
        sessions
            .entry(session_of(n.notice.about.as_deref()))
            .or_default()
            .push(format!(
                "{} {} {}",
                notice_handle(n),
                n.notice.kind.as_str(),
                time(n.recorded_at)
            ));
    }
    let lines = sessions.into_iter().map(|(session, items)| {
        let who = match session {
            Some(id) => match link(id) {
                Some(l) => format!("\"{}\" (session {id})", l.name),
                None => format!("session {id}"),
            },
            None => "About no session".into(),
        };
        format!("  {who}: {}", items.join("; "))
    });
    let kept = held.iter().filter(|h| !for_roundup(h)).count();
    let waiting = aside.waiting + held.iter().filter(|h| carded(h)).count();
    let decided = aside
        .lines
        .iter()
        .filter(|(k, _)| *k == SectionKey::Decided)
        .count();
    let since = time(due.since);
    [
        format!("[Roundup due · {} · since {since}]", time(due.at)),
        format!("Since {since}, by session (what you told and what happened):"),
    ]
    .into_iter()
    .chain(lines)
    .chain((kept > 0).then(|| format!("Kept for asking: {kept} (routine)")))
    .chain((waiting > 0).then(|| {
        format!("Waiting on the person: {waiting} (the hub shows them with your roundup)")
    }))
    .chain(
        (decided > 0).then(|| {
            format!("Decided without the person, sessions: {decided} (the hub lists them)")
        }),
    )
    .chain([format!(
        "Write the roundup with crew.tell_person kind: \"roundup\", roundup: \"{}\": text is its \
         headline alone: one short sentence, at most {HEADLINE_WORDS} words, with no markdown, \
         links or lists. Everything else goes in sessions: one line a session saying what \
         happened in plain words, each naming the items it covers. Every session \
         listed gets a line. The hub adds anything you leave out.",
        due.slot
    )])
    .collect::<Vec<_>>()
    .join("\n")
}

/// A roundup as its boss wrote it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Written {
    pub slot: String,
    pub headline: String,
    pub lines: Vec<Line>,
}

/// One line of a written roundup: about a session, what it covers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Line {
    pub session: Option<String>,
    pub text: String,
    pub covers: Vec<String>,
}

/// A roundup put together: its headline, what it says, and the held rows
/// it folds in.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Assembled {
    pub headline: String,
    pub roundup: Roundup,
    pub folded: Vec<Uuid>,
}

/// What a roundup tells beside what its sessions did, as its boss's hands
/// read it: what waits on the person, and what the boss decided without
/// them.
#[derive(Debug, Clone, Default)]
pub(crate) struct Beside {
    /// Its open questions to the person.
    pub waiting: Vec<OpenItem>,
    /// What it decided since the last roundup, oldest first.
    pub decided: Vec<BossDecision>,
    /// Whether it acts fully, so it recommends nothing.
    pub full: bool,
    /// Whether any was left out, as of a session the person muted.
    pub muted: bool,
}

/// [`Beside`] as a roundup says it: its lines, the routine decisions
/// counted and run, and the buttons and Undo its update carries.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Aside {
    pub lines: Vec<(SectionKey, Said)>,
    pub routine: u32,
    pub runs: Vec<Said>,
    pub needs_you: Vec<NeedsYou>,
    pub decisions: Vec<DecisionLine>,
    pub closed: Option<ClosedLine>,
    /// How many things wait on the person.
    pub waiting: usize,
    /// [`Beside::muted`].
    pub muted: bool,
}

impl Aside {
    /// `b` said by `c`'s settings at `now` in `tz`: what waits on the
    /// person with its buttons, or with needs-you Off counted in one line
    /// with the `elsewhere` cards that wait in Needs you too; the decisions
    /// listed as they chose, a session at a time.
    pub(crate) fn of(
        b: &Beside,
        elsewhere: usize,
        c: &Cadence,
        now: DateTime<Utc>,
        tz: &Tz,
        link: &dyn Fn(&str) -> Option<SessionLink>,
    ) -> Self {
        let session = |id: Option<Uuid>| id.and_then(|id| link(&id.to_string()));
        let label = |id: Uuid| link(&id.to_string()).map(|l| l.name);
        let waiting = b.waiting.len() + elsewhere;
        let needs_you: Vec<NeedsYou> = match needs_you_only(c) {
            true => Vec::new(),
            false => b
                .waiting
                .iter()
                .map(|i| NeedsYou::of(i, now, b.full))
                .collect(),
        };
        let up_to_you: Vec<Said> = match (needs_you_only(c), waiting) {
            (_, 0) => Vec::new(),
            (true, n) => vec![Said::line(EventKind::NeedsYou, in_needs_you(n))],
            (false, _) => b
                .waiting
                .iter()
                .zip(&needs_you)
                .map(|(i, n)| Said {
                    body: n.not_blocking.clone().unwrap_or_default(),
                    session: session(i.session),
                    ..Said::line(EventKind::NeedsYou, n.question.clone())
                })
                .collect(),
        };
        let decisions = decision_lines(&b.decided, &HashMap::new());
        let told = routine::told(&b.decided, c.decisions, &label, tz);
        let listed = told
            .listed
            .iter()
            .copied()
            .chain(told.listed_runs.iter().flat_map(|r| r.rows.iter().copied()));
        let decided = routine::by_session(listed, &label)
            .into_iter()
            .map(|e| e.said(&decisions, session(e.session), tz))
            .filter(|s| !s.did.is_empty());
        let lines = up_to_you
            .into_iter()
            .map(|s| (SectionKey::UpToYou, s))
            .chain(decided.map(|s| (SectionKey::Decided, s)))
            .collect();
        Self {
            lines,
            routine: told.routine_count(),
            runs: told
                .routine
                .iter()
                .map(|r| r.said(&decisions, session(r.session)))
                .collect(),
            needs_you,
            decisions,
            closed: closed_line(&b.decided),
            waiting,
            muted: b.muted,
        }
    }

    /// Whether it says anything to the person.
    pub(crate) fn says(&self) -> bool {
        !self.lines.is_empty()
    }
}

/// The line that counts `n` things waiting on the person in Needs you.
fn in_needs_you(n: usize) -> String {
    match n {
        1 => "1 thing waits on you · in Needs you".into(),
        n => format!("{n} things wait on you · in Needs you"),
    }
}

/// The roundup since `since` of `held` and `activity`, in the boss's words
/// where `written` has them: each of its lines in the section of the most
/// that matters it covers, every held row it leaves out added under its
/// session in its own words, a line for every session that did something
/// and has none, what `aside` says beside them, and what was kept for
/// asking counted. Nothing is dropped.
pub(crate) fn assemble(
    since: DateTime<Utc>,
    held: &[Held],
    activity: &[Notice],
    aside: &Aside,
    written: Option<&Written>,
    link: &dyn Fn(&str) -> Option<SessionLink>,
) -> Assembled {
    let (holds, kept): (Vec<&Held>, Vec<&Held>) = held.iter().partition(|h| for_roundup(h));
    let boss_lines = written.map_or(&[][..], |w| w.lines.as_slice());
    let covered: HashSet<&str> = boss_lines
        .iter()
        .flat_map(|l| l.covers.iter().map(String::as_str))
        .collect();
    let told = boss_lines.iter().map(|l| {
        let holds_covered = holds
            .iter()
            .filter(|h| l.covers.contains(&held_handle(h)))
            .map(|h| (kind_of(h.kind), session_of(h.about.as_deref())));
        let notices = activity
            .iter()
            .filter(|n| l.covers.contains(&notice_handle(n)))
            .map(|n| {
                let kind = match n.notice.kind {
                    NoticeKind::Failed => EventKind::Problem,
                    _ => EventKind::Progress,
                };
                (kind, session_of(n.notice.about.as_deref()))
            });
        let covers: Vec<(EventKind, Option<&str>)> = holds_covered.chain(notices).collect();
        let kind = covers
            .iter()
            .map(|(k, _)| *k)
            .min_by_key(|k| weight(*k))
            .unwrap_or(EventKind::Progress);
        let session = l
            .session
            .as_deref()
            .or_else(|| covers.iter().find_map(|(_, s)| *s));
        (session.map(str::to_string), kind, l.text.clone())
    });
    let left = holds
        .iter()
        .filter(|h| !covered.contains(held_handle(h).as_str()))
        .map(|h| {
            (
                session_of(h.about.as_deref()).map(str::to_string),
                kind_of(h.kind),
                h.text.clone(),
            )
        });
    let said: Vec<(Option<String>, EventKind, String)> = told.chain(left).collect();
    let spoken: HashSet<String> = said.iter().filter_map(|(s, _, _)| s.clone()).collect();
    let mut quiet: BTreeMap<&str, Vec<&Notice>> = BTreeMap::new();
    for n in activity
        .iter()
        .filter(|n| !covered.contains(notice_handle(n).as_str()))
    {
        if let Some(s) = session_of(n.notice.about.as_deref()).filter(|s| !spoken.contains(*s)) {
            quiet.entry(s).or_default().push(n);
        }
    }
    let unsaid = quiet.into_iter().map(|(session, notices)| {
        let kind = match notices.iter().any(|n| n.notice.kind == NoticeKind::Failed) {
            true => EventKind::Problem,
            false => EventKind::Progress,
        };
        let latest = notices[notices.len() - 1];
        let name = link(session).map_or_else(|| "A session".to_string(), |l| l.name);
        let text = format!(
            "{name} {}: {}",
            did(latest.notice.kind),
            first_line(&latest.notice.text)
        );
        (Some(session.to_string()), kind, text)
    });
    let lines: Vec<(SectionKey, Said)> = aside
        .lines
        .iter()
        .cloned()
        .chain(said.into_iter().chain(unsaid).map(|(session, kind, text)| {
            let line = Said {
                session: session.as_deref().and_then(link),
                ..Said::line(kind, text)
            };
            (SectionKey::of(kind), line)
        }))
        .collect();
    let runs = kept
        .iter()
        .map(|h| Said {
            session: session_of(h.about.as_deref()).and_then(link),
            ..Said::line(EventKind::Routine, h.text.clone())
        })
        .chain(aside.runs.iter().cloned())
        .collect();
    let roundup = Roundup::of(since, lines, kept.len() as u32 + aside.routine, runs);
    let headline = written
        .map(|w| w.headline.trim().to_string())
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| roundup.plain_headline());
    Assembled {
        headline,
        roundup,
        folded: held.iter().map(|h| h.id).collect(),
    }
}

/// Makes `c`'s roundup when one has come and the last is told: due now,
/// with a notice for its writer ([`writer`]) when there is something to
/// tell, else skipped. Who is to be woken for it.
async fn open(
    store: &dyn BossStore,
    hands: &dyn Hands,
    c: &Conversation,
    now: DateTime<Utc>,
) -> Result<Option<Uuid>> {
    let Some((cadence, tz)) = super::updates::settings(store, hands, c).await else {
        return Ok(None);
    };
    let Some(last) = settled(store, c).await? else {
        return Ok(None);
    };
    let held = sift(hands, c, store.held(c.id).await?).await.held;
    let Some(due) =
        due(&cadence, last, now, &tz).or_else(|| flush(&cadence, &held, last, now, &tz))
    else {
        return Ok(None);
    };
    let notice = notice_of(store, hands, c, (&cadence, &tz), &due, held, now).await?;
    let made = store
        .open_roundup(c.id, &due.slot, now, notice.as_ref())
        .await?;
    Ok(notice.filter(|_| made).map(|n| n.conversation))
}

/// Who of `c`'s family writes its roundup: its Watch, which holds the
/// sessions it tells of, so main's turns stay the person's; main where it
/// has none.
async fn writer(store: &dyn BossStore, c: &Conversation) -> Result<Uuid> {
    Ok(super::channels::watching(store, c.id)
        .await?
        .map_or(c.id, |watch| watch.id))
}

/// When `c`'s last roundup was due, once it went: `None` while one is
/// still to go, `Some(None)` when there was none.
async fn settled(store: &dyn BossStore, c: &Conversation) -> Result<Option<Option<DateTime<Utc>>>> {
    let last = store.roundups(c.id, 1).await?.into_iter().next();
    Ok(match last {
        Some(r) if matches!(r.state, RoundupState::Due | RoundupState::Posting) => None,
        last => Some(last.map(|r| r.due_at)),
    })
}

/// What a roundup takes of its held rows, and says beside its sessions.
struct Gathered {
    /// The rows it says or puts before the person itself.
    held: Vec<Held>,
    /// The rows of the items its "Up to you" lists with their buttons.
    listed: Vec<Held>,
    aside: Aside,
}

/// `held` as `c`'s roundup since `since`, by its cadence in its time zone,
/// takes it at `now`, beside what waits on the person and what its boss
/// decided without them.
async fn gather(
    hands: &dyn Hands,
    c: &Conversation,
    (cadence, tz): (&Cadence, &Tz),
    since: DateTime<Utc>,
    now: DateTime<Utc>,
    held: Vec<Held>,
) -> Result<Gathered> {
    let beside = hands.beside(c, since).await?;
    let shown: HashSet<Uuid> = beside.waiting.iter().map(|i| i.id).collect();
    let (held, elsewhere) = waiting_aside(cadence, held, &shown);
    let (listed, held) = held
        .into_iter()
        .partition(|h| item_of(h).is_some_and(|i| shown.contains(&i)));
    let link = |s: &str| hands.session_link(c, s);
    Ok(Gathered {
        held,
        listed,
        aside: Aside::of(&beside, elsewhere, cadence, now, tz, &link),
    })
}

/// The notice that gives `due`, a roundup of `c` by `settings` with
/// `held`, to its boss at `now`, when it has something to tell: never what
/// sessions did while the person had them muted.
async fn notice_of(
    store: &dyn BossStore,
    hands: &dyn Hands,
    c: &Conversation,
    settings: (&Cadence, &Tz),
    due: &Due,
    held: Vec<Held>,
    now: DateTime<Utc>,
) -> Result<Option<NewNotice>> {
    let g = gather(hands, c, settings, due.since, now, held).await?;
    let (activity, _) = heard(hands, c, store.activity(c.id, due.since, now).await?);
    let says = !activity.is_empty() || g.held.iter().any(for_roundup) || g.aside.says();
    let link = |s: &str| hands.session_link(c, s);
    let to = writer(store, c).await?;
    Ok(says.then(|| NewNotice {
        conversation: to,
        kind: NoticeKind::Roundup,
        source: "hub".into(),
        about: None,
        dedupe: RoundupSlot::dedupe(&due.slot),
        text: brief(due, &g.held, &activity, &g.aside, *settings.1, &link),
        at: now,
        digest: None,
    }))
}

/// What came of the person asking for a roundup now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Asked {
    /// One comes: made now, or already on its way.
    Coming,
    /// Nothing happened since the last: what they are told.
    Nothing(String),
}

/// The person asks for `c`'s roundup now: made at once under a key of its
/// own, unless one is already on its way, made by another ask, on any
/// replica, or by its time coming: then that is the one they get. With
/// nothing to tell since the last, none.
pub(crate) async fn now(
    store: &dyn BossStore,
    hands: &dyn Hands,
    c: &Conversation,
) -> Result<Asked> {
    let (cadence, tz) = super::updates::settings(store, hands, c)
        .await
        .ok_or_else(|| eyre!("its boss no longer runs it as one conversation"))?;
    let Some(last) = settled(store, c).await? else {
        return Ok(Asked::Coming);
    };
    let at = store.now().await?;
    let due = Due {
        slot: format!("{ASKED}{}", Uuid::new_v4()),
        at,
        since: last.unwrap_or_else(|| before(&cadence, at, &tz)),
    };
    let held = sift(hands, c, store.held(c.id).await?).await.held;
    let Some(notice) = notice_of(store, hands, c, (&cadence, &tz), &due, held, at).await? else {
        return Ok(Asked::Nothing(format!(
            "Nothing new since {}.",
            due.since.with_timezone(&tz).format("%H:%M")
        )));
    };
    store
        .open_roundup(c.id, &due.slot, at, Some(&notice))
        .await?;
    Ok(Asked::Coming)
}

/// The person asks for `c`'s roundup now, as [`now`], its writer woken
/// when one is made, on whichever replica runs it.
pub(crate) async fn asked(bosses: &Bosses, hands: &dyn Hands, c: &Conversation) -> Result<Asked> {
    let store = bosses.store.as_ref();
    let asked = now(store, hands, c).await?;
    if asked == Asked::Coming {
        bosses.bus.kick(writer(store, c).await?).await;
    }
    Ok(asked)
}

/// Since when `slot`, a roundup by `cadence`, tells, `earlier` being when
/// the one before it was made: from then, or with none, as [`due`] said
/// when it was made.
fn since(
    slot: &RoundupSlot,
    earlier: Option<DateTime<Utc>>,
    cadence: &Cadence,
    tz: &Tz,
) -> DateTime<Utc> {
    earlier.unwrap_or_else(|| {
        DateTime::parse_from_rfc3339(&slot.slot)
            .map(|at| at.with_timezone(&Utc))
            .ok()
            .or_else(|| slot.slot.starts_with(ASKED).then_some(slot.due_at))
            .map_or(slot.due_at - FIRST_SINCE, |at| before(cadence, at, tz))
    })
}

/// What became of a roundup being posted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Posting {
    Posted,
    /// All it had to say was of sessions the person muted since it was
    /// made: kept told, and nothing posted.
    Muted,
}

/// Posts `slot`, a roundup of `c`, in the boss's words where `written` has
/// them, and keeps it told with what it folded in, under `claim`.
async fn post(
    store: &dyn BossStore,
    hands: &dyn Hands,
    c: &Conversation,
    slot: &RoundupSlot,
    written: Option<&Written>,
    claim: DateTime<Utc>,
) -> Result<Posting> {
    let (cadence, tz) = super::updates::settings(store, hands, c)
        .await
        .ok_or_else(|| eyre!("its boss no longer runs it as one conversation"))?;
    let earlier = store
        .roundups(c.id, 2)
        .await?
        .into_iter()
        .map(|r| r.due_at)
        .find(|at| *at < slot.due_at);
    let since = since(slot, earlier, &cadence, &tz);
    let (activity, silent) = heard(hands, c, store.activity(c.id, since, slot.due_at).await?);
    let now = store.now().await?;
    let Sifted {
        held,
        unsaid,
        mut quiet,
    } = sift(hands, c, still_held(store, hands, c).await?).await;
    quiet.extend(silent.iter().map(notice_handle));
    let alone = quiet_alone(&silent, &activity);
    let boss_lines = written.map_or(0, |w| w.lines.len());
    let written =
        written.map(|w| unmuted(w, &quiet, &|s| alone.contains(s) || hands.hushed(c, s, now)));
    let g = gather(hands, c, (&cadence, &tz), since, now, held).await?;
    let muted = g.aside.muted
        || !quiet.is_empty()
        || written.as_ref().is_some_and(|w| w.lines.len() < boss_lines);
    let a = assemble(
        since,
        &g.held,
        &activity,
        &g.aside,
        written.as_ref(),
        &|s| hands.session_link(c, s),
    );
    let row = row_id(c.id, &slot.slot);
    let folded: Vec<Uuid> = a
        .folded
        .into_iter()
        .chain(g.listed.iter().map(|h| h.id))
        .chain(unsaid)
        .collect();
    if muted && a.roundup.is_empty() && g.aside.closed.is_none() {
        // Its claim settled all the same, or each sweep would take it again.
        store
            .tell_roundup(slot.id, claim, &row.to_string(), &folded)
            .await?;
        return Ok(Posting::Muted);
    }
    let roundup = Roundup {
        next: cadence::next_roundup(&cadence, now.max(slot.due_at), &tz),
        ..a.roundup
    };
    let text = cadence::render(&a.headline, &roundup);
    let update = MentionedUpdate {
        headline: a.headline,
        roundup: Some(roundup),
        needs_you: g.aside.needs_you,
        decisions: g.aside.decisions,
        closed: g.aside.closed.into_iter().collect(),
        ..Default::default()
    };
    let cards: Vec<Uuid> = g
        .listed
        .iter()
        .chain(g.held.iter().filter(|h| carded(h)))
        .filter_map(item_of)
        .collect();
    hands.post_roundup(c, row, &text, &update, &cards).await?;
    for (h, card) in g
        .held
        .iter()
        .filter(|h| carded(h))
        .filter_map(|h| Some((h, Carded::of(h)?)))
    {
        hands.post_card(c, &card, h.id).await?;
    }
    store
        .tell_roundup(slot.id, claim, &row.to_string(), &folded)
        .await?;
    Ok(Posting::Posted)
}

/// `c`'s held rows, those whose card the person answered meanwhile, or
/// that no longer needs them, settled and left out.
async fn still_held(
    store: &dyn BossStore,
    hands: &dyn Hands,
    c: &Conversation,
) -> Result<Vec<Held>> {
    let mut held = Vec::new();
    for h in store.held(c.id).await? {
        match h.about.as_deref().filter(|_| h.kind == HeldKind::NeedsYou) {
            Some(about) if !hands.still_needs(c, about).await => {
                store.settle_held(c.id, about).await?;
            }
            _ => held.push(h),
        }
    }
    Ok(held)
}

/// Makes each roundup that has come, and posts plainly each its boss left
/// late, of the conversations `hands` runs. Those to wake for theirs.
pub(crate) async fn sweep(store: &dyn BossStore, hands: &dyn Hands) -> Result<Vec<Uuid>> {
    let now = store.now().await?;
    let mut woken = Vec::new();
    for c in store.owing_roundups().await? {
        match open(store, hands, &c, now).await {
            Ok(Some(to)) => woken.push(to),
            Ok(None) => {}
            Err(e) => {
                tracing::warn!(conversation = %c.id, error = %format!("{e:#}"), "a boss conversation's roundup couldn't be made");
            }
        }
    }
    let (due_before, lapsed_before) = (now - PLAIN_AFTER, now - CLAIM_HOLDS);
    let mine: BTreeMap<Uuid, Conversation> = store
        .late_roundups(due_before, lapsed_before)
        .await?
        .into_iter()
        .filter(|c| hands.updates(c).is_some())
        .map(|c| (c.id, c))
        .collect();
    if mine.is_empty() {
        return Ok(woken);
    }
    let ids: Vec<Uuid> = mine.keys().copied().collect();
    for slot in store
        .claim_roundups(&ids, due_before, lapsed_before, PER_SWEEP)
        .await?
    {
        let (Some(c), Some(claim)) = (mine.get(&slot.conversation), slot.claimed_at) else {
            continue;
        };
        if let Err(e) = post(store, hands, c, &slot, None, claim).await {
            tracing::warn!(conversation = %c.id, error = %format!("{e:#}"), "a boss conversation's late roundup couldn't be posted");
        }
    }
    Ok(woken)
}

/// Posts `written`, the boss's roundup of `c`, unless it went out without
/// its words: what the boss is answered.
pub(crate) async fn by_boss(
    store: &dyn BossStore,
    hands: &dyn Hands,
    c: &Conversation,
    written: &Written,
) -> Result<String, String> {
    const UNPOSTED: &str =
        "Not posted: Desk couldn't post the roundup just now; try again in a moment.";
    let unposted = |e: eyre::Report| {
        tracing::warn!(conversation = %c.id, error = %format!("{e:#}"), "a boss's roundup couldn't be posted");
        UNPOSTED.to_string()
    };
    let slot = store
        .roundup_at(c.id, &written.slot)
        .await
        .map_err(unposted)?
        .ok_or_else(|| {
            format!(
                "There is no roundup \"{}\": write one only for the roundup notice you are given, by its roundup.",
                written.slot
            )
        })?;
    let claim = match slot.state {
        RoundupState::Due => store.claim_roundup(slot.id).await.map_err(unposted)?,
        _ => None,
    };
    let Some(claim) = claim else {
        let slot = store
            .roundup_at(c.id, &written.slot)
            .await
            .map_err(unposted)?
            .unwrap_or(slot);
        return Err(taken(
            &slot,
            hands.updates(c).map_or(chrono_tz::UTC, |(_, tz)| tz),
        ));
    };
    match post(store, hands, c, &slot, Some(written), claim).await {
        Ok(Posting::Posted) => Ok("Posted the roundup.".into()),
        Ok(Posting::Muted) => Ok(
            "Not posted: all it had to say was of sessions the person muted. Nothing more to do."
                .into(),
        ),
        Err(e) => {
            if let Err(e) = store.release_roundup(slot.id, claim).await {
                tracing::warn!(conversation = %c.id, error = %format!("{e:#}"), "a boss's roundup claim couldn't be released");
            }
            Err(unposted(e))
        }
    }
}

/// Why the boss can't post `slot`, its time in `tz`: it went out, is going
/// out, or was skipped.
fn taken(slot: &RoundupSlot, tz: Tz) -> String {
    let said = match (slot.state, slot.told_at, slot.by_boss) {
        (RoundupState::Skipped, _, _) => "That roundup had nothing to tell and was skipped".into(),
        (RoundupState::Told, Some(at), false) => format!(
            "That roundup went out at {} without your words",
            at.with_timezone(&tz).format("%H:%M")
        ),
        (RoundupState::Told, _, true) => "That roundup went out in your words already".into(),
        _ => "That roundup is going out now".to_string(),
    };
    format!("{said}; say anything new as a report.")
}

#[cfg(test)]
mod tests;
