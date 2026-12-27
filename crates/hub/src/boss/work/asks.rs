//! The person's asks: each thing they write to the boss is on its work list
//! as an ask the hub keeps, not the model, tied to their words by their
//! notice's key wherever they wrote them. An ask the boss leaves open with
//! nothing it waits on when its turn ends comes back to it to carry on, at
//! most [`CARRIES_MAX`] times and further apart each time; past that it
//! waits on the person, who is told the boss stalled on it. Only the boss
//! closes an ask, never the hub on its behalf: with `crew.work`, by saying
//! `done` as it tells the person, by a reaction that is the whole answer,
//! or by ending a turn with its reply to them while it waits on nothing for
//! it ([`closed_by_reply`]); and only once it replied to them where they
//! asked it ([`replied`]).

use std::collections::HashSet;

use chrono::{DateTime, Utc};
use eyre::Result;
use uuid::Uuid;
use workforce_agent::security::external_content::{unfenced, unfenced_from_last};
use workforce_desk::phone::speaking;

use super::{beyond_title, blank, clip, fenced, first_line, handle, line, Told, TEXT_MAX};
use crate::boss::closing::{goes_on_from, OUT_OF_ROUNDS_MOST};
use crate::boss::person::{self, Via};
use crate::boss::store::{
    BossStore, Conversation, Holder, ItemKind, ItemState, NewNotice, Notice, NoticeKind,
    NoticeState, WorkItem,
};
use crate::desk_crew::deliver::phone_of;

/// What is said of words the person took back before they were answered.
pub(crate) const TAKEN_BACK: &str = "The person stopped it before it was answered.";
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

/// What the person's DM keeps the message `ask` was asked in under, when it
/// was asked there and in no thread.
pub(crate) fn message_of(ask: &WorkItem) -> Option<&str> {
    match words_key(ask).and_then(Via::of_dedupe) {
        Some((Via::Desk, mark)) => Some(mark),
        _ => None,
    }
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

/// The person's messages in the DM of `conversation` that its turn `turn`
/// answers, by what the DM keeps them under: those it was given, and those
/// what it carries on was asked in.
pub(crate) async fn messages_of(
    store: &dyn BossStore,
    conversation: Uuid,
    turn: &str,
) -> Result<Vec<String>> {
    let given = store.given(conversation, turn).await?;
    messages_in(store, conversation, given).await
}

/// [`messages_of`] the turn that was given `given`.
pub(crate) async fn messages_in(
    store: &dyn BossStore,
    conversation: Uuid,
    mut given: Vec<Notice>,
) -> Result<Vec<String>> {
    let mut found: Vec<String> = Vec::new();
    for _ in 0..=OUT_OF_ROUNDS_MOST {
        let mut before = None;
        for n in given {
            let dedupe = match n.notice.kind {
                NoticeKind::Person => Some(n.notice.dedupe.clone()),
                NoticeKind::CarryOn => {
                    before = before.or_else(|| goes_on_from(&n.notice).map(str::to_string));
                    carried(store, &n.notice).await?
                }
                _ => None,
            };
            match dedupe.as_deref().and_then(Via::of_dedupe) {
                Some((Via::Desk, mark)) if !found.iter().any(|m| m == mark) => {
                    found.push(mark.to_string());
                }
                _ => {}
            }
        }
        let Some(turn) = before else { break };
        given = store.given(conversation, &turn).await?;
    }
    Ok(found)
}

/// The key of the person's words `notice` has its boss carry on, if any.
async fn carried(store: &dyn BossStore, notice: &NewNotice) -> Result<Option<String>> {
    let item = notice
        .about
        .as_deref()
        .and_then(|a| a.strip_prefix("item:"));
    let Some(id) = item.and_then(|id| id.parse().ok()) else {
        return Ok(None);
    };
    let source = store.item(id).await?.and_then(|item| item.source);
    Ok(source.and_then(|s| s.strip_prefix(SOURCE).map(str::to_string)))
}

/// Drops the ask the boss holds of the person's words whose notice in `c`
/// is keyed `dedupe`: they took them back.
pub(crate) async fn taken_back(
    store: &dyn BossStore,
    c: &Conversation,
    dedupe: &str,
) -> Result<()> {
    let ask = store
        .item(ask_id(c.id, dedupe))
        .await?
        .filter(|i| i.conversation == c.root() && the_boss_holds(i));
    if let Some(ask) = ask {
        let now = store.now().await?;
        let dropped = WorkItem {
            state: ItemState::Dropped,
            evidence: Some(TAKEN_BACK.into()),
            done_at: Some(now),
            ..ask
        };
        store.save_item(&dropped).await?;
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

/// What the boss is told when it closes an ask it never replied to.
pub const UNREPLIED: &str = "Not closed: you haven't replied to the person since they asked \
     this. Tell them your answer with crew.tell_person (done: true closes it as you tell them). \
     Only in a turn given their words does ending it with your answer reach them, closing it \
     unless it waits on something.";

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
const ANSWERED: &str = "You told the person it was done, in the turn you were given it.";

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
    let of_turn = |given: &str| {
        turns
            .iter()
            .any(|turn| crate::boss::newer_word::given_to_turn(given, turn))
    };
    n.notice.kind == NoticeKind::Person
        && n.state == NoticeState::Given
        && n.given_turn.as_deref().is_some_and(of_turn)
}

/// Whether `n`, the person's words, were given to `c`'s running turn or the
/// turn it answers for: what the boss tells them then answers them.
pub(crate) fn given_this_turn(c: &Conversation, n: &Notice) -> bool {
    given_to(&answering(c), n)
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
    let turns = answering(c);
    let now = store.now().await?;
    let mut open = Vec::new();
    for n in store
        .person_words(c.id, now - GIVEN_WITHIN)
        .await?
        .iter()
        .filter(|n| given_to(&turns, n))
        .filter(|n| {
            place.is_none_or(|place| {
                Via::of_dedupe(&n.notice.dedupe).is_some_and(|(via, _)| via.said_in(place))
            })
        })
    {
        let held = store
            .item(ask_id(c.id, &n.notice.dedupe))
            .await?
            .filter(|i| holds(c, i));
        open.extend(held);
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
             nothing more. The words you end this turn with reach no one: tell them what you found \
             with crew.tell_person (done: true closes it). Time {time} of \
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
/// `skipping`; one no longer stalled is let be.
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

/// What a kept turn of `c` leaves its work list owing: stale items brought
/// from the classic boss archived, each stalled ask owed back to the boss
/// in its time, and one that came back its most times left waiting on the
/// person; those, to tell the person of.
pub async fn after_turn(store: &dyn BossStore, c: &Conversation) -> Result<Vec<WorkItem>> {
    let items = super::held(store, c).await?;
    let now = store.now().await?;
    for item in super::stale::archived(&items, c.imported_at, now) {
        store.save_item(&item).await?;
    }
    let mut stuck = Vec::new();
    for ask in items.iter().filter(|i| stalled(i)) {
        match ask.carries >= CARRIES_MAX {
            true => {
                store.uncarry(ask.id).await?;
                stuck.extend(store.save_item(&left_to_person(ask)).await?);
            }
            false if ask.carry_at.is_none() => {
                store.carry(ask.id, now + carry_wait(ask.carries)).await?;
            }
            false => {}
        }
    }
    Ok(stuck)
}

/// `ask`, stalled past its most times back, waiting on the person.
fn left_to_person(ask: &WorkItem) -> WorkItem {
    WorkItem {
        state: ItemState::Waiting,
        holder: Holder::Person,
        waits_on: Some(format!(
            "the person: it came back to you {} times unfinished, and they were told",
            ask.carries
        )),
        ..ask.clone()
    }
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
