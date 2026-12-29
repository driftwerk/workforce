//! The person's asks: each thing they write to the boss is on its work list
//! as an ask the hub keeps, not the model, tied to their words by their
//! notice's key wherever they wrote them. An ask the boss leaves open with
//! nothing it waits on when its turn ends comes back to it to carry on, at
//! most [`CARRIES_MAX`] times and further apart each time, but one replied
//! to by a turn that left sessions at work only once a turn heard all that
//! work end and told the person nothing that answers it, or as due after
//! the longest of those waits ([`wait_on_work`]); past that the
//! person is told the boss stalled on it, and only once they were does it
//! wait on them ([`given_up`]); words of theirs still to be heard come first,
//! for a day at most (`helpers::words_wait`). An ask is closed only once
//! the boss replied to them where they asked it ([`replied`]): with
//! `crew.work`, by saying `done` as it tells the person, by a reaction that
//! is the whole answer, or by ending a turn with its reply to them while it
//! waits on nothing for it ([`closed_by_reply`]); and, answered stays
//! answered, by a turn that heard it, replied to it and left nothing of it
//! going on, however many of their words that reply answered
//! ([`REPLIED`]).

use std::collections::HashSet;

use chrono::{DateTime, Utc};
use eyre::Result;
use uuid::Uuid;
use workforce_agent::security::external_content::{unfenced, unfenced_from_last};
use workforce_desk::phone::speaking;

use super::{beyond_title, blank, clip, fenced, first_line, handle, line, Told, TEXT_MAX};
use crate::boss::person::{self, Via};
use crate::boss::store::{
    BossStore, Conversation, Holder, ItemKind, ItemState, NewNotice, Notice, NoticeKind,
    NoticeState, WorkItem,
};
use crate::desk_crew::deliver::phone_of;

/// What an ask's `source` starts with, before its notice's key.
const SOURCE: &str = "asked:";
/// How many times an ask comes back to the boss before the person is told.
pub const CARRIES_MAX: i32 = 3;
/// How long an ask waits before it first comes back; each time after waits
/// [`CARRY_GROWS`] times as long.
const CARRY_FIRST: chrono::Duration = chrono::Duration::minutes(1);
const CARRY_GROWS: i32 = 4;

/// The id of the ask of the person's words whose notice in `conversation`
/// is keyed `dedupe`.
pub fn ask_id(conversation: Uuid, dedupe: &str) -> Uuid {
    Uuid::new_v5(&conversation, format!("{SOURCE}{dedupe}").as_bytes())
}

/// Whether `item` is the ask of the person's words.
pub fn is_ask(item: &WorkItem) -> bool {
    item.source
        .as_deref()
        .is_some_and(|s| s.starts_with(SOURCE))
}

/// The key of the notice of the person's words `ask` is the ask of.
pub fn words_key(ask: &WorkItem) -> Option<&str> {
    ask.source.as_deref()?.strip_prefix(SOURCE)
}

/// The thread of the person's DM the words of `ask` were said in, if any:
/// where what is said of it goes.
pub fn thread(ask: &WorkItem) -> Option<String> {
    ask.source
        .as_deref()
        .and_then(|s| s.strip_prefix(SOURCE))
        .and_then(person::thread_of)
}

/// The phone the words of `ask` came from, if one.
fn phone(ask: &WorkItem) -> Option<Uuid> {
    let dedupe = ask.source.as_deref()?.strip_prefix(SOURCE)?;
    Via::of_dedupe(dedupe).and_then(|(_, id)| phone_of(id))
}

/// The person's own words of `text`, their notice's: the message of the DM
/// their thread is on, quoted before them, left out.
fn words_of(text: &str) -> String {
    unfenced_from_last(text).unwrap_or_else(|| unfenced(text))
}

/// The handle of the ask of `n`, when it is the person's words.
pub fn ask_handle(n: &Notice) -> Option<String> {
    (n.notice.kind == NoticeKind::Person)
        .then(|| handle(ask_id(n.notice.conversation, &n.notice.dedupe)))
}

/// The ask of `n`, when it is the person's words, made at `now`, held by
/// `c` ([`asked`]).
fn ask_of(c: &Conversation, n: &Notice, now: DateTime<Utc>) -> Option<WorkItem> {
    asked(c.id, c.root(), &n.notice, now).map(|ask| WorkItem {
        held_by: c.holds(),
        ..ask
    })
}

/// The ask of `notice`, when it is the person's words given the
/// conversation `to` of the family whose main is `root`, made at `now`:
/// open, main's and the boss's, titled by their first line with all of them
/// in its detail.
pub fn asked(to: Uuid, root: Uuid, notice: &NewNotice, now: DateTime<Utc>) -> Option<WorkItem> {
    let words = (notice.kind == NoticeKind::Person).then(|| words_of(&notice.text))?;
    let dedupe = &notice.dedupe;
    Some(WorkItem {
        kind: ItemKind::Ask,
        title: first_line(&words),
        detail: beyond_title(&words)
            .map(|w| clip(&w, TEXT_MAX))
            .unwrap_or_default(),
        source: Some(format!("{SOURCE}{dedupe}")),
        ..blank(ask_id(to, dedupe), root, notice.at, now)
    })
}

/// Puts the ask of each of the person's words in `given`, notices of `c`,
/// on its family's work list, held by `c`, once however often they are
/// given and by whichever replica.
pub async fn track(store: &dyn BossStore, c: &Conversation, given: &[Notice]) -> Result<()> {
    let now = store.now().await?;
    for ask in given.iter().filter_map(|n| ask_of(c, n, now)) {
        store.add_item(&ask).await?;
    }
    Ok(())
}

/// Whether `item` is an ask the boss holds itself, open or taken on.
pub(crate) fn the_boss_holds(item: &WorkItem) -> bool {
    is_ask(item)
        && matches!(item.state, ItemState::Open | ItemState::Doing)
        && item.holder == Holder::Boss
}

/// Marks replied to, and done, shown by `evidence`, while the boss holds
/// it, the ask of the person's words whose notice in `c` is keyed `dedupe`:
/// a reaction to them that is the whole answer.
pub async fn answered(
    store: &dyn BossStore,
    c: &Conversation,
    dedupe: &str,
    evidence: &str,
) -> Result<()> {
    let id = ask_id(c.id, dedupe);
    let now = store.now().await?;
    store.replied(&[id], now).await?;
    let open = store
        .item(id)
        .await?
        .filter(|i| i.conversation == c.root() && the_boss_holds(i));
    if let Some(ask) = open {
        close(store, ask, evidence, now).await?;
    }
    Ok(())
}

/// What the evidence of an ask a reaction to the person's words answered
/// whole starts with ([`reacted`]).
const REACTED: &str = "Reacted ";

/// What shows an ask done that the reaction `emoji` to the person's words
/// answered whole.
pub(crate) fn reacted(emoji: &str) -> String {
    format!("{REACTED}{emoji}: it needed no answer.")
}

/// Whether `ask` was closed by what answered the person: a reaction to
/// their words, a tell that said it finished it, the boss's or its
/// helper's, or a turn's reply that left nothing of it going on; not by
/// marking it done with `crew.work`, which tells them nothing.
pub(crate) fn answered_whole(ask: &WorkItem) -> bool {
    ask.state == ItemState::Done
        && ask.evidence.as_deref().is_some_and(|e| {
            [ANSWERED, HELPER_ANSWERED, REPLIED].contains(&e) || e.starts_with(REACTED)
        })
}

/// Whether a word of the boss's reached the person where they asked `ask`
/// since they asked it.
pub(crate) fn replied_since(ask: &WorkItem) -> bool {
    ask.replied_at.is_some_and(|at| at >= ask.created_at)
}

/// What the boss is told when it closes an ask it never replied to.
pub const UNREPLIED: &str = "Not closed: you haven't replied to the person since they asked \
     this. Tell them your answer with crew.tell_person (done: true closes it as you tell them). \
     Only in a turn given their words alone does ending it with your answer reach them, closing \
     it unless it waits on something.";

/// Whether the person still waits on a reply to `ask`, one of theirs: it is
/// open, and nothing the boss said since reached them where they asked it.
pub fn unreplied(ask: &WorkItem) -> bool {
    is_ask(ask) && ask.state.is_open() && ask.replied_at.is_none()
}

/// Has the boss replied to the person on each open ask of their words to
/// `c` said where it named `place` ([`Via::said_in`]), or anywhere when it
/// named none: a word of its reached them there now.
pub async fn replied(store: &dyn BossStore, c: &Conversation, place: Option<&str>) -> Result<()> {
    let now = store.now().await?;
    let asks: Vec<Uuid> = store
        .items(c.root(), true)
        .await?
        .iter()
        .filter(|i| asked_of(c, i).is_some_and(|via| place.is_none_or(|p| via.said_in(p))))
        .map(|i| i.id)
        .collect();
    store.replied(&asks, now).await
}

/// Forgets what the boss told the person on the asks of their words to `c`
/// keyed `dedupes`, given to its turn in a follow-up the turn never took: it
/// never heard them, so nothing it said replied to them.
pub async fn untaken(store: &dyn BossStore, c: &Conversation, dedupes: &[String]) -> Result<()> {
    let asks: Vec<Uuid> = dedupes.iter().map(|d| ask_id(c.id, d)).collect();
    store.unreplied(&asks).await
}

/// Where the person's words `item` is the ask of were said, when they were
/// said to `c`.
fn asked_of<'a>(c: &Conversation, item: &'a WorkItem) -> Option<Via<'a>> {
    let dedupe = item.source.as_deref()?.strip_prefix(SOURCE)?;
    match item.id == ask_id(c.id, dedupe) {
        true => Via::of_dedupe(dedupe).map(|(via, _)| via),
        false => None,
    }
}

/// Saves `ask` done at `now`, shown by `evidence`: whether it was, not when
/// it is gone or another conversation took it meanwhile.
pub(crate) async fn close(
    store: &dyn BossStore,
    ask: WorkItem,
    evidence: &str,
    now: DateTime<Utc>,
) -> Result<bool> {
    Ok(store
        .save_item(&WorkItem {
            state: ItemState::Done,
            evidence: Some(evidence.into()),
            done_at: Some(now),
            ..ask
        })
        .await?
        .is_some())
}

/// How far back the person's words a running turn was given are looked for.
pub const GIVEN_WITHIN: chrono::Duration = chrono::Duration::days(1);
/// What shows an ask done that the boss answered in its turn.
pub(crate) const ANSWERED: &str = "You told the person it was done, in the turn you were given it.";
/// What shows an ask done that a helper answered.
pub(crate) const HELPER_ANSWERED: &str = "Your helper told the person it was done.";
/// What shows an ask done that a turn which heard it replied to, leaving
/// nothing of it going on.
pub(crate) const REPLIED: &str =
    "You replied to the person in the turn you were given it, and it waited on nothing.";

/// The turns whose given words `c`'s running turn answers: those the turn
/// in scope answers ([`crate::boss::closing::BossTurn::answering`]), else
/// `c`'s latest.
fn answering(c: &Conversation) -> Vec<String> {
    crate::boss::hands::boss_turn().map_or_else(
        || vec![c.latest_turn()],
        |turn| turn.answering().map(str::to_string).collect(),
    )
}

/// Whether `n` is the person's words given to one of `turns` and in hand.
fn given_to(turns: &[String], n: &Notice) -> bool {
    n.notice.kind == NoticeKind::Person && in_hand(turns, n)
}

/// Whether `n` was given to one of `turns` and is in hand.
fn in_hand(turns: &[String], n: &Notice) -> bool {
    let of_turn = |given: &str| {
        turns
            .iter()
            .any(|turn| crate::boss::newer_word::given_to_turn(given, turn))
    };
    n.state == NoticeState::Given && n.given_turn.as_deref().is_some_and(of_turn)
}

/// Whether `n`, the person's words, were given to `c`'s running turn or the
/// turn it answers for: what the boss tells them then answers them.
pub(crate) fn given_this_turn(c: &Conversation, n: &Notice) -> bool {
    given_to(&answering(c), n)
}

/// Whether `n`, of any kind, was given to `c`'s running turn or the turn it
/// answers for.
pub(crate) fn in_this_turn(c: &Conversation, n: &Notice) -> bool {
    in_hand(&answering(c), n)
}

/// The asks of the person's words given to `c`'s running turn, or to the
/// turn it was given to answer, said where it named `place`
/// ([`Via::said_in`]) or anywhere when it named none, in whatever state
/// and whoever holds them.
pub(crate) async fn given_asks(
    store: &dyn BossStore,
    c: &Conversation,
    place: Option<&str>,
) -> Result<Vec<Uuid>> {
    let turns = answering(c);
    let now = store.now().await?;
    Ok(store
        .person_words(c.id, now - GIVEN_WITHIN)
        .await?
        .iter()
        .filter(|n| given_to(&turns, n))
        .filter(|n| {
            place.is_none_or(|place| {
                Via::of_dedupe(&n.notice.dedupe).is_some_and(|(via, _)| via.said_in(place))
            })
        })
        .map(|n| ask_id(c.id, &n.notice.dedupe))
        .collect())
}

/// The open asks of the person's words given to `c`'s running turn, or to
/// the turn it was given to answer, that `c` holds itself, said where it
/// named `place` ([`Via::said_in`]) or anywhere when it named none: what a
/// tell of its there answers.
pub(crate) async fn given_open(
    store: &dyn BossStore,
    c: &Conversation,
    place: Option<&str>,
) -> Result<Vec<WorkItem>> {
    let mut open = Vec::new();
    for id in given_asks(store, c, place).await? {
        open.extend(store.item(id).await?.filter(|i| holds(c, i)));
    }
    Ok(open)
}

/// What a session start is refused with when the person's request it is
/// for has no name yet and the start gives it none.
pub const UNNAMED: &str = "Not started: name this piece of work in a few words (name).";

/// The person's request a session `c` starts is for: the ask `c` answers,
/// when it is a helper, else the one open ask of theirs given its running
/// turn, if just one is.
async fn started_for(store: &dyn BossStore, c: &Conversation) -> Result<Option<WorkItem>> {
    let ask = match c.child.as_ref().and_then(|k| k.helps()) {
        Some(own) => store.item(own).await?,
        None => match given_open(store, c, None).await?.as_slice() {
            [one] => Some(one.clone()),
            _ => None,
        },
    };
    Ok(ask.filter(is_ask))
}

/// Names the person's request a session `c` starts is for
/// ([`started_for`]) `named`, when it has no name yet; why not, said to the
/// boss, when it has none and `named` gives it none it can take. Its title,
/// their own words, stays as it is.
pub(crate) async fn named_for_start(
    store: &dyn BossStore,
    c: &Conversation,
    named: Option<&str>,
) -> std::result::Result<(), String> {
    let unread = |e: eyre::Report| {
        tracing::warn!(conversation = %c.id, error = %format!("{e:#}"), "the request a session is started for couldn't be read");
        "Not started: Desk couldn't read the request it is for; try again in a moment.".to_string()
    };
    let Some(ask) = started_for(store, c)
        .await
        .map_err(unread)?
        .filter(|a| a.name.is_none())
    else {
        return Ok(());
    };
    let name = match named.map(str::trim).filter(|n| !n.is_empty()) {
        Some(said) => super::work_name(said).map_err(|why| format!("Not started: {why}"))?,
        None => return Err(UNNAMED.into()),
    };
    store
        .name_item(ask.id, ask.conversation, &name)
        .await
        .map_err(unread)?;
    Ok(())
}

/// Closes as answered the asks `named` that `c` holds open, or those
/// [`given_open`] gives when it names none, now `c`'s boss has told the
/// person it is done with them; their handles.
async fn told(
    store: &dyn BossStore,
    c: &Conversation,
    place: Option<&str>,
    named: &[Uuid],
) -> Result<Vec<String>> {
    let now = store.now().await?;
    let open = match named {
        [] => given_open(store, c, place).await?,
        named => {
            let mut held = Vec::with_capacity(named.len());
            for id in named {
                held.extend(store.item(*id).await?.filter(|i| holds(c, i)));
            }
            held
        }
    };
    let mut closed = Vec::new();
    for ask in open {
        let id = ask.id;
        if close(store, ask, ANSWERED, now).await? {
            closed.push(handle(id));
        }
    }
    Ok(closed)
}

/// Whether `ask` is one of the person's that `c` holds open itself.
fn holds(c: &Conversation, ask: &WorkItem) -> bool {
    ask.conversation == c.root() && ask.held_by == c.holds() && the_boss_holds(ask)
}

/// `said`, what a post of the boss's to the person of `c` that reached
/// them where it named `place` is answered with, once it is kept as its
/// reply there ([`replied`]), and the asks it closed as answered ([`told`])
/// when it said it is `done` with them: a post of progress closes none.
pub async fn told_with(
    store: &dyn BossStore,
    c: &Conversation,
    said: String,
    done: bool,
    place: Option<&str>,
) -> String {
    told_naming(store, c, said, done, place, &[]).await
}

/// [`told_with`], closing those of the asks it answers `named` alone when
/// it names any.
pub async fn told_naming(
    store: &dyn BossStore,
    c: &Conversation,
    said: String,
    done: bool,
    place: Option<&str>,
    named: &[Uuid],
) -> String {
    if let Err(e) = replied(store, c, place).await {
        tracing::warn!(conversation = %c.id, error = %format!("{e:#}"), "a boss's reply to the person wasn't kept on their asks");
    }
    if !done {
        return said;
    }
    match told(store, c, place, named).await {
        Ok(closed) if !closed.is_empty() => {
            format!("{said} Closed as answered: ask {}.", closed.join(", "))
        }
        Ok(_) => said,
        Err(e) => {
            tracing::warn!(conversation = %c.id, error = %format!("{e:#}"), "the asks a boss answered couldn't be closed");
            said
        }
    }
}

/// Whether the boss's reply to the person, ending its turn, closes `ask`,
/// one of theirs to `c`: `c` holds it open itself, with nothing it waits on.
pub(crate) fn closed_by_reply(c: &Conversation, ask: &WorkItem) -> bool {
    holds(c, ask) && stalled(ask)
}

/// Whether `item` is an ask the boss holds open with nothing it waits on:
/// no session or person holds it, and no watch, due time or wait is said.
fn stalled(item: &WorkItem) -> bool {
    the_boss_holds(item) && item.watch.is_none() && item.due_at.is_none() && item.waits_on.is_none()
}

/// Whether the boss is given up on for `item`: stalled past its most times
/// back, with its person still to be told, since its `carry_at`.
fn is_given_up(item: &WorkItem) -> bool {
    stalled(item) && item.carries >= CARRIES_MAX && item.carry_at.is_some()
}

/// How long an ask that came back `carries` times waits to come back again.
fn carry_wait(carries: i32) -> chrono::Duration {
    CARRY_FIRST * CARRY_GROWS.pow(u32::try_from(carries.clamp(0, CARRIES_MAX)).unwrap_or(0))
}

/// The `carry_on` notice of `item`, owed at `at`: one per time it comes back.
fn carry_notice(item: &WorkItem, at: DateTime<Utc>) -> NewNotice {
    let time = item.carries + 1;
    NewNotice {
        conversation: item.acting(),
        kind: NoticeKind::CarryOn,
        source: "hub".into(),
        about: Some(format!("item:{}", item.id)),
        dedupe: format!("carry_on:{}:{}", item.id, at.timestamp_micros()),
        text: format!(
            "Not finished: the person asked this, and it is still open on your work list with \
             nothing it waits on. Carry it on to its end now: do it, or hand it to a session, and \
             mark it done with crew.work once it is; if it waits on something, update it to \
             waiting with what it waits on, and a watch or a due time. If you told the person the \
             whole answer with crew.tell_person already, mark it done with crew.work and tell them \
             nothing more. The words you end this turn with reach no one: tell them what you \
             found with crew.tell_person (done: true closes it). \
             Time {time} of \
             {CARRIES_MAX} it comes back: after that the person is told you stalled on it.\n{}",
            fenced(
                &std::iter::once(line(item))
                    .chain((!item.detail.is_empty()).then(|| item.detail.clone()))
                    .collect::<Vec<_>>()
                    .join("\n")
            )
        ),
        at,
        digest: None,
    }
}

/// Brings back to their bosses up to `limit` asks whose time to carry on
/// has come, each once however many replicas sweep, past the items in
/// `skipping`; one no longer stalled is let be, and one given up on is left
/// to its conversation, which tells the person.
pub async fn tell_carried(
    store: &dyn BossStore,
    limit: usize,
    skipping: &HashSet<Uuid>,
) -> Result<Told> {
    let mut told = Told::default();
    let owed = store.carried_items(limit + skipping.len()).await?;
    for item in owed
        .into_iter()
        .filter(|i| !skipping.contains(&i.id))
        .take(limit)
    {
        let Some(at) = item.carry_at else { continue };
        if is_given_up(&item) {
            told.given_up.push((item.acting(), item.id));
            continue;
        }
        let notice = stalled(&item).then(|| carry_notice(&item, at));
        let fired = store.fire_carry(item.id, at, notice.as_ref());
        match speaking(phone(&item), fired).await {
            Ok(Some(seq)) => told.told.push((item.acting(), seq)),
            Ok(None) => {}
            Err(e) => {
                tracing::warn!(item = %item.id, error = %e, "an ask's carry-on notice wasn't recorded");
                told.failed.push(item.id);
            }
        }
    }
    Ok(told)
}

/// The notices that say a session's work ended: its turn ended or failed.
/// A question it asked holds its work, which goes on once it is answered.
const ENDS_WORK: [NoticeKind; 2] = [NoticeKind::TurnEnd, NoticeKind::Failed];

/// What an ask replied to waits on while the sessions its reply left at
/// work run ([`wait_on_work`]), before their ids, which [`SESSIONS`] parts.
const WORK_GOES_ON: &str = "the work your reply to them left going on, in session ";
const SESSIONS: &str = ", ";

/// Session `id` however it was named: a uuid as one is written, with any
/// `engine/` or `machine/` it was named under left off.
pub(crate) fn session_key(id: &str) -> String {
    let bare = id.trim().rsplit('/').next().unwrap_or_default().trim();
    Uuid::parse_str(bare).map_or_else(|_| bare.to_string(), |id| id.to_string())
}

/// What `ask` waits on, when it is the work its reply left going on
/// ([`wait_on_work`]).
pub(crate) fn work_waited(ask: &WorkItem) -> Option<&str> {
    ask.waits_on
        .as_deref()
        .filter(|w| w.starts_with(WORK_GOES_ON))
}

/// The sessions `waits_on`, what an ask waits on while its work goes on,
/// names.
fn waits_for(waits_on: &str) -> impl Iterator<Item = &str> {
    waits_on
        .strip_prefix(WORK_GOES_ON)
        .into_iter()
        .flat_map(|ids| ids.split(SESSIONS))
}

/// What an ask waits on while `sessions` are at work.
fn work_of<S: AsRef<str>>(sessions: &[S]) -> String {
    let ids: Vec<&str> = sessions.iter().map(AsRef::as_ref).collect();
    format!("{WORK_GOES_ON}{}", ids.join(SESSIONS))
}

/// Leaves each of `asks`, replied to by a turn that left `sessions` at
/// work, waiting on that work (DW-1302 §7.2): answered stays answered, so
/// none comes back to the boss while it goes on, but once a turn hears all
/// of it end ([`work_ended`]), or as due after the longest wait between its
/// times back should it never be heard to end. One the boss holds waiting
/// on anything already is let be, and none is when no session was left at
/// work.
pub(crate) async fn wait_on_work(
    store: &dyn BossStore,
    asks: &[Uuid],
    sessions: &[String],
) -> Result<()> {
    if sessions.is_empty() {
        return Ok(());
    }
    let waits_on = work_of(sessions);
    let due_at = store.now().await? + carry_wait(CARRIES_MAX);
    for ask in asks {
        store.wait_on_work(*ask, &waits_on, due_at).await?;
    }
    Ok(())
}

/// An ask whose work a turn heard all end, released for that turn to
/// answer ([`work_ended`]), and settled once it ends ([`settle`]) or put
/// back should it never end kept ([`unrelease`]).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Released {
    pub(crate) ask: Uuid,
    /// What it waited on, and when it was due.
    waits_on: String,
    due_at: DateTime<Utc>,
    /// Whether the turn told the person what answers it
    /// ([`crate::boss::reply::answered_released`]).
    pub(crate) answered: bool,
}

impl Released {
    /// The sessions whose work it waited on.
    pub(crate) fn sessions(&self) -> impl Iterator<Item = &str> {
        waits_for(&self.waits_on)
    }
}

/// Hears the end of the work of each session whose end `given` tells, for
/// each open ask of `c`'s family waiting on it, whichever of the family
/// heard it, before the turn given it runs: one still waiting on other
/// sessions waits on those alone; one whose work all ended waits on
/// nothing, released for that turn to answer, and comes back to the boss
/// when it was due should that turn never end. Each is heard once, however
/// many replicas hear it.
pub(crate) async fn work_ended(
    store: &dyn BossStore,
    c: &Conversation,
    given: &[Notice],
) -> Result<Vec<Released>> {
    let ended: HashSet<String> = given
        .iter()
        .filter(|n| ENDS_WORK.contains(&n.notice.kind))
        .filter_map(|n| n.notice.about.as_deref()?.strip_prefix("session:"))
        .map(session_key)
        .collect();
    if ended.is_empty() {
        return Ok(Vec::new());
    }
    let mut released = Vec::new();
    for ask in store.items(c.root(), true).await? {
        let (Some(waits_on), Some(due_at)) = (work_waited(&ask), ask.due_at) else {
            continue;
        };
        let (heard, unheard): (Vec<&str>, Vec<&str>) =
            waits_for(waits_on).partition(|s| ended.contains(*s));
        match (heard.is_empty(), unheard.is_empty()) {
            (true, _) => {}
            (false, false) => {
                store
                    .rewait_on_work(ask.id, waits_on, &work_of(&unheard))
                    .await?;
            }
            (false, true) => {
                if store.back_from_work(ask.id, waits_on, due_at).await? {
                    released.push(Released {
                        ask: ask.id,
                        waits_on: waits_on.to_string(),
                        due_at,
                        answered: false,
                    });
                }
            }
        }
    }
    Ok(released)
}

/// Settles each of `released` the turn of `c` that heard its work end left
/// open and waiting on nothing: those that turn told the person what
/// answers ([`Released::answered`]), held by main or by `c` itself, to be
/// closed as replied, which it gives; the rest back to the boss in their
/// time, still owed their answer.
pub(crate) async fn settle(
    store: &dyn BossStore,
    c: &Conversation,
    released: &[Released],
) -> Result<Vec<WorkItem>> {
    let now = store.now().await?;
    let mut answered = Vec::new();
    for r in released {
        let Some(ask) = store.item(r.ask).await?.filter(stalled) else {
            continue;
        };
        let back = owed_at(&ask, now);
        if r.answered && (ask.held_by.is_none() || ask.held_by == c.holds()) {
            answered.push(ask);
        } else if let Some(was) = ask.carry_at {
            store.carry_again(ask.id, was, back).await?;
        } else {
            store.carry(ask.id, back).await?;
        }
    }
    Ok(answered)
}

/// Puts each of `released` back to wait on its work as it did, when the
/// turn that heard its work end was never kept: the end it is given again
/// releases it again. One that turn closed, or left waiting on other work,
/// is let be.
pub(crate) async fn unrelease(store: &dyn BossStore, released: &[Released]) -> Result<()> {
    for r in released {
        store.wait_on_work(r.ask, &r.waits_on, r.due_at).await?;
    }
    Ok(())
}

/// What a kept turn of `c` leaves its work list owing: stale items brought
/// from the classic boss archived, each stalled ask owed back to the boss
/// in its time, and one that came back its most times given up on; those,
/// to tell the person of ([`given_up`]).
pub async fn after_turn(store: &dyn BossStore, c: &Conversation) -> Result<Vec<WorkItem>> {
    let now = store.now().await?;
    let items = super::held(store, c).await?;
    for item in super::stale::archived(&items, c.imported_at, now) {
        store.save_item(&item).await?;
    }
    for ask in items.iter().filter(|i| stalled(i) && i.carry_at.is_none()) {
        store.carry(ask.id, owed_at(ask, now)).await?;
    }
    given_up(store, c).await
}

/// When `ask`, stalled at `now`, comes back to the boss: in its time,
/// further apart each time, and at once past its most.
fn owed_at(ask: &WorkItem, now: DateTime<Utc>) -> DateTime<Utc> {
    match ask.carries >= CARRIES_MAX {
        true => now,
        false => now + carry_wait(ask.carries),
    }
}

/// The asks of `c` the boss is given up on, whose person is still to be
/// told: each stays the boss's, and owed, until they were
/// ([`left_to_person`]), so a hub that stops in between tells them later.
pub async fn given_up(store: &dyn BossStore, c: &Conversation) -> Result<Vec<WorkItem>> {
    let mut items = super::held(store, c).await?;
    items.retain(is_given_up);
    Ok(items)
}

/// Leaves `ask`, given up on, waiting on the person, who was told: whether
/// it was still given up on as it is here.
pub async fn left_to_person(store: &dyn BossStore, ask: &WorkItem) -> Result<bool> {
    let Some(at) = ask.carry_at else {
        return Ok(false);
    };
    let waits_on = format!(
        "the person: it came back to you {} times unfinished, and they were told",
        ask.carries
    );
    store.leave_to_person(ask.id, at, &waits_on).await
}

/// What telling the person of `ask`, given up on, is known by: the same
/// however often it is tried, and another should the ask stall again.
pub fn stuck_event(ask: &WorkItem) -> String {
    format!(
        "stuck:{}:{}",
        ask.id,
        ask.carry_at.map_or(0, |at| at.timestamp_micros())
    )
}

/// What the person is told of `ask`, which the boss stalled on.
pub fn stuck(ask: &WorkItem) -> String {
    format!(
        "I haven't finished what you asked: “{}”. I came back to it {} times and it is still \
         open, so I've stopped, and it waits on you: tell me to carry on with it, or that it can \
         be dropped.",
        clip(&ask.title, 120),
        ask.carries
    )
}
