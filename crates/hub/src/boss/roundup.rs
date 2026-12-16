//! A conversation boss's roundups (DW-871 §4): when each is due, what its
//! boss is given to write it, what the hub posts of it, and the plain one
//! the hub posts itself when the boss writes none in time.

use std::collections::{BTreeMap, HashSet};

use chrono::{DateTime, Duration, Utc};
use chrono_tz::Tz;
use eyre::{eyre, Result};
use uuid::Uuid;
use workforce_common::channels::desk::DeliveryKind;
use workforce_common::oversight::Cadence;
use workforce_desk::update::MentionedUpdate;
use workforce_desk::update_cadence::{self as cadence, gate, Gate, Roundup, Saying, SectionKey};
use workforce_desk::update_write::{EventKind, Said, SessionLink};

use super::deliver::Carded;
use super::runner::Hands;
use super::store::{
    BossStore, Conversation, Held, HeldKind, Keeping, NewNotice, Notice, NoticeKind, RoundupSlot,
    RoundupState,
};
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
    let oldest = held.iter().find(|h| for_roundup(h))?;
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

/// `held` as `cadence` has it now: what goes out with a roundup and what is
/// kept for asking, and how many cards wait on the Floor only, needs-you
/// being Off.
fn on_floor(cadence: &Cadence, held: Vec<Held>) -> (Vec<Held>, usize) {
    let off = gate(Saying::NeedsYou, cadence, false) == Gate::Keep;
    let (waiting, held): (Vec<Held>, Vec<Held>) = held
        .into_iter()
        .partition(|h| off && h.kind == HeldKind::NeedsYou);
    (held, waiting.len())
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
    let waiting = held.iter().filter(|h| carded(h)).count();
    let since = time(due.since);
    [
        format!("[Roundup due · {} · since {since}]", time(due.at)),
        format!("Since {since}, by session (what you told and what happened):"),
    ]
    .into_iter()
    .chain(lines)
    .chain((kept > 0).then(|| format!("Kept for asking: {kept} (routine)")))
    .chain((waiting > 0).then(|| {
        format!("Waiting on the person: {waiting} cards (the hub puts them before the person with your roundup)")
    }))
    .chain([format!(
        "Write the roundup with crew.tell_person kind: \"roundup\", roundup: \"{}\": text is its \
         headline line, and sessions one line a session saying what happened in plain words, each \
         naming the items it covers. Every session listed gets a line. The hub adds anything you \
         leave out.",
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

/// The roundup since `since` of `held` and `activity`, in the boss's words
/// where `written` has them: each of its lines in the section of the most
/// that matters it covers, every held row it leaves out added under its
/// session in its own words, a line for every session that did something
/// and has none, the `waiting` cards on the Floor counted in one, and what
/// was kept for asking counted. Nothing is dropped.
pub(crate) fn assemble(
    since: DateTime<Utc>,
    held: &[Held],
    waiting: usize,
    activity: &[Notice],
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
    let on_floor = (waiting > 0).then(|| {
        let things = match waiting {
            1 => "1 thing waits".to_string(),
            n => format!("{n} things wait"),
        };
        (
            None,
            EventKind::NeedsYou,
            format!("{things} on you · on the Floor"),
        )
    });
    let lines: Vec<(SectionKey, Said)> = said
        .into_iter()
        .chain(unsaid)
        .chain(on_floor)
        .map(|(session, kind, text)| {
            let line = Said {
                session: session.as_deref().and_then(link),
                ..Said::line(kind, text)
            };
            (SectionKey::of(kind), line)
        })
        .collect();
    let runs = kept
        .iter()
        .map(|h| Said {
            session: session_of(h.about.as_deref()).and_then(link),
            ..Said::line(EventKind::Routine, h.text.clone())
        })
        .collect();
    let roundup = Roundup::of(since, lines, kept.len() as u32, runs);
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
/// with a notice for its boss when there is something to tell, else
/// skipped. Whether it is to be woken.
async fn open(
    store: &dyn BossStore,
    hands: &dyn Hands,
    c: &Conversation,
    now: DateTime<Utc>,
) -> Result<bool> {
    let Some((cadence, tz)) = hands.updates(c) else {
        return Ok(false);
    };
    let last = store.roundups(c.id, 1).await?.into_iter().next();
    if last
        .as_ref()
        .is_some_and(|r| matches!(r.state, RoundupState::Due | RoundupState::Posting))
    {
        return Ok(false);
    }
    let last = last.map(|r| r.due_at);
    let (held, _) = on_floor(&cadence, store.held(c.id).await?);
    let Some(due) =
        due(&cadence, last, now, &tz).or_else(|| flush(&cadence, &held, last, now, &tz))
    else {
        return Ok(false);
    };
    let activity = store.activity(c.id, due.since, now).await?;
    let says = !activity.is_empty() || held.iter().any(for_roundup);
    let notice = says.then(|| NewNotice {
        conversation: c.id,
        kind: NoticeKind::Roundup,
        source: "hub".into(),
        about: None,
        dedupe: RoundupSlot::dedupe(&due.slot),
        text: brief(&due, &held, &activity, tz, &|s| hands.session_link(c, s)),
        at: now,
    });
    let made = store
        .open_roundup(c.id, &due.slot, now, notice.as_ref())
        .await?;
    Ok(made && says)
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
        DateTime::parse_from_rfc3339(&slot.slot).map_or(slot.due_at - FIRST_SINCE, |at| {
            before(cadence, at.with_timezone(&Utc), tz)
        })
    })
}

/// Posts `slot`, a roundup of `c`, in the boss's words where `written` has
/// them, and keeps it told with what it folded in, under `claim`. Whether
/// it was.
async fn post(
    store: &dyn BossStore,
    hands: &dyn Hands,
    c: &Conversation,
    slot: &RoundupSlot,
    written: Option<&Written>,
    claim: DateTime<Utc>,
) -> Result<bool> {
    let (cadence, tz) = hands
        .updates(c)
        .ok_or_else(|| eyre!("its boss no longer runs it as one conversation"))?;
    let earlier = store
        .roundups(c.id, 2)
        .await?
        .into_iter()
        .map(|r| r.due_at)
        .find(|at| *at < slot.due_at);
    let since = since(slot, earlier, &cadence, &tz);
    let (held, waiting) = on_floor(&cadence, still_held(store, hands, c).await?);
    let activity = store.activity(c.id, since, slot.due_at).await?;
    let a = assemble(since, &held, waiting, &activity, written, &|s| {
        hands.session_link(c, s)
    });
    let now = store.now().await?;
    let roundup = Roundup {
        next: cadence::next_roundup(&cadence, now.max(slot.due_at), &tz),
        ..a.roundup
    };
    let text = cadence::render(&a.headline, &roundup);
    let update = MentionedUpdate {
        headline: a.headline,
        roundup: Some(roundup),
        ..Default::default()
    };
    let row = row_id(c.id, &slot.slot);
    hands.post_roundup(c, row, &text, &update).await?;
    for (h, card) in held
        .iter()
        .filter(|h| carded(h))
        .filter_map(|h| Some((h, Carded::of(h)?)))
    {
        hands.post_card(c, &card, h.id).await?;
    }
    store
        .tell_roundup(slot.id, claim, &row.to_string(), &a.folded)
        .await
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
            Ok(true) => woken.push(c.id),
            Ok(false) => {}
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
        Ok(_) => Ok("Posted the roundup.".into()),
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
