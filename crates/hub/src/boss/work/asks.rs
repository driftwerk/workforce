//! The person's asks: each thing they write to the boss is on its work list
//! as an ask the hub keeps, not the model, tied to their words by their
//! notice's key wherever they wrote them. An ask the boss leaves open with
//! nothing it waits on when its turn ends comes back to it to carry on, at
//! most [`CARRIES_MAX`] times and further apart each time, but one whose
//! work goes on only once that work ends unanswered ([`super::waits`]);
//! past that the person is told the boss stalled on it, and only once they
//! were does it wait on them ([`given_up`]); words of theirs still to be
//! heard come first, for a day at most (`helpers::words_wait`). An ask is
//! closed only once the boss replied to them where they asked it
//! ([`replied`]): with `crew.work`, by saying `done` as it tells the
//! person, by a reaction that is the whole answer, or by ending a turn with
//! its reply to them while it waits on nothing for it ([`closed_by_reply`]);
//! and, answered stays answered, by a turn that heard it, replied to it and
//! left nothing of it going on, however many of their words that reply
//! answered ([`REPLIED`]).

use std::collections::{BTreeSet, HashSet};

use chrono::{DateTime, Utc};
use eyre::Result;
use uuid::Uuid;
use workforce_agent::security::external_content::{unfenced, unfenced_from_last};
use workforce_desk::phone::speaking;

use super::{beyond_title, blank, clip, fenced, first_line, handle, line, Told, TEXT_MAX};
use crate::boss::channels::{child_of, event_of, own_key, told_by, Event};
use crate::boss::closing::{goes_on_from, OUT_OF_ROUNDS_MOST};
use crate::boss::person::{self, Via};
use crate::boss::resent::{RESENT, TOLD};
use crate::boss::store::{
    BossStore, Conversation, Holder, ItemKind, ItemState, NewNotice, Notice, NoticeKind,
    NoticeState, Waited, WorkItem,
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

/// The ask of the person's words a notice is of, as nobody has taken it up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AskOfWords {
    pub id: Uuid,
    /// The child the words wait for, which may hold it already.
    pub waits_for: Option<Uuid>,
}

/// The ask of the person's words `notice` is of: said to its conversation,
/// or to the child whose copy of them in main it is. None when it is of no
/// words an ask is made of.
pub(crate) fn ask_of_words(notice: &NewNotice) -> Option<AskOfWords> {
    let dedupe = notice.dedupe.as_str();
    match notice.kind {
        NoticeKind::Person => Some(AskOfWords {
            id: ask_id(notice.conversation, dedupe),
            waits_for: Some(notice.conversation),
        }),
        NoticeKind::Channel if event_of(dedupe) == Some(Event::Wrote) => {
            child_of(dedupe).map(|child| AskOfWords {
                id: ask_id(child, own_key(dedupe)),
                waits_for: None,
            })
        }
        _ => None,
    }
}

impl AskOfWords {
    /// Whether nothing was done on `ask`, this one, among its family's
    /// `items`: it is open, the boss's, never replied to nor brought back to
    /// carry on, handed to nobody but who its words wait for, no session was
    /// set to work for it, and nothing is under it.
    pub(crate) fn untouched<'a>(
        self,
        ask: &WorkItem,
        mut items: impl Iterator<Item = &'a WorkItem>,
    ) -> bool {
        ask.state == ItemState::Open
            && ask.holder == Holder::Boss
            && ask.replied_at.is_none()
            && ask.carries == 0
            && ask.work.is_empty()
            && (ask.held_by.is_none() || ask.held_by == self.waits_for)
            && !items.any(|i| i.parent == Some(self.id))
    }
}

/// The ask of `notice`, the person's words to a conversation of the family
/// whose main is `root`, as closing them with `note` at `now` leaves it when
/// they have none yet: dropped, so a round that read them before makes none.
/// It says no time it was done at, as nothing was.
pub(crate) fn dropped(
    root: Uuid,
    notice: &NewNotice,
    note: &str,
    now: DateTime<Utc>,
) -> Option<WorkItem> {
    asked(notice.conversation, root, notice, now).map(|ask| WorkItem {
        state: ItemState::Dropped,
        evidence: Some(note.into()),
        ..ask
    })
}

/// Whether anything was done on the ask of the words `notice` is of
/// ([`ask_of_words`]): not when it has none, or it was dropped.
pub(crate) async fn taken_up(store: &dyn BossStore, notice: &NewNotice) -> Result<bool> {
    let Some(of) = ask_of_words(notice) else {
        return Ok(false);
    };
    let ask = store.item(of.id).await?;
    let Some(ask) = ask.filter(|a| a.state != ItemState::Dropped) else {
        return Ok(false);
    };
    let items = store.items(ask.conversation, false).await?;
    Ok(!of.untouched(&ask, items.iter()))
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

/// Whether nothing more is owed the person on `ask`, of their words to the
/// child `id`, as it ends: it was dropped, on purpose, closed by what
/// answered them ([`answered_whole`]), or closed by another that had it
/// then. One `id` marked done with `crew.work` may wait on its answer yet.
pub(crate) fn no_longer_owed(ask: &WorkItem, id: Uuid) -> bool {
    match ask.state {
        ItemState::Dropped => true,
        ItemState::Done => answered_whole(ask) || ask.held_by != Some(id),
        _ => false,
    }
}

/// Whether the end of the child `id` leaves main the person's words `ask` is
/// of, to answer ([`BossStore::end_helper`]): they were said to `id`, which
/// isn't done with them yet, aren't marked [`LEFT`](crate::boss::store::LEFT),
/// which that end passes over, and are still owed them ([`no_longer_owed`]).
pub(crate) async fn left_to_main(store: &dyn BossStore, ask: &WorkItem, id: Uuid) -> Result<bool> {
    let Some(key) = words_key(ask).filter(|key| ask.id == ask_id(id, key)) else {
        return Ok(false);
    };
    Ok(!no_longer_owed(ask, id)
        && store
            .noticed(id, key)
            .await?
            .is_some_and(|n| n.state != NoticeState::Done && !n.left()))
}

/// Whether the words `ask` is of, said to the child `id` or to its main, are
/// marked [`LEFT`](crate::boss::store::LEFT), or were and their person was
/// told of them or sent them again since: none of them is answered then.
pub(crate) async fn words_left(store: &dyn BossStore, ask: &WorkItem, id: Uuid) -> Result<bool> {
    let Some(key) = words_key(ask) else {
        return Ok(false);
    };
    for to in [id, ask.conversation] {
        if ask.id == ask_id(to, key) {
            let over = |n: &Notice| matches!(n.note.as_deref(), Some(TOLD | RESENT));
            let words = store.noticed(to, key).await?;
            return Ok(words.is_some_and(|n| n.left() || over(&n)));
        }
    }
    Ok(false)
}

/// Whether main alone answers `ask`, the request the child `id` is on, once
/// `id` ends: that end leaves main the words it is of ([`left_to_main`]), or
/// others of the person's to `id`, which may ask after it. One of main's own
/// then comes back to main as it carries on, so only one that does
/// ([`stalled`]) is left to it so.
pub(crate) async fn main_answers(store: &dyn BossStore, ask: &WorkItem, id: Uuid) -> Result<bool> {
    Ok(left_to_main(store, ask, id).await? || (stalled(ask) && leaves_words(store, id).await?))
}

/// Whether the end of the child `id` leaves main any of the person's words
/// to answer: words `id` isn't done with nor marked
/// [`LEFT`](crate::boss::store::LEFT), still owed them
/// ([`no_longer_owed`]).
async fn leaves_words(store: &dyn BossStore, id: Uuid) -> Result<bool> {
    let since = store.now().await? - GIVEN_WITHIN;
    for n in store.person_words(id, since).await? {
        if n.notice.kind != NoticeKind::Person || n.state == NoticeState::Done || n.left() {
            continue;
        }
        let ask = store.item(ask_id(id, &n.notice.dedupe)).await?;
        if ask.is_none_or(|a| !no_longer_owed(&a, id)) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether the end of the child `id` opens `ask`, closed, again, as it
/// leaves main the words it is of ([`left_to_main`]).
pub(crate) async fn opens_again(store: &dyn BossStore, ask: &WorkItem, id: Uuid) -> Result<bool> {
    Ok(!ask.state.is_open() && left_to_main(store, ask, id).await?)
}

/// What the boss is told when it closes an ask it never replied to.
pub const UNREPLIED: &str = "Not closed: you haven't replied to the person since they asked \
     this. Tell them your answer with crew.tell_person (done: true closes it as you tell them), \
     naming it with ask when they wrote it to a helper or a channel, or one has it. If you told \
     them the whole answer with crew.tell_person already, drop it instead, saying so in why. \
     Only in a turn given their words alone does ending it with your answer reach them, closing \
     it unless it waits on something.";

/// Whether the person still waits on a reply to `ask`, one of theirs: it is
/// open, and nothing the boss said since reached them where they asked it.
pub fn unreplied(ask: &WorkItem) -> bool {
    is_ask(ask) && ask.state.is_open() && ask.replied_at.is_none()
}

/// Has the boss replied to the person on each open ask of their words to
/// `c` said where it named `place` ([`Via::said_in`]), or anywhere when it
/// named none: a word of its reached them there now. Not on one a child of
/// `c` has, which that child answers: `c`'s word there is one on it only
/// when it names it ([`told_naming`]).
pub async fn replied(store: &dyn BossStore, c: &Conversation, place: Option<&str>) -> Result<()> {
    let now = store.now().await?;
    let asks: Vec<Uuid> = store
        .items(c.root(), true)
        .await?
        .iter()
        .filter(|i| counts(c, place, i))
        .map(|i| i.id)
        .collect();
    store.replied(&asks, now).await
}

/// Whether a word of `c`'s where it named `place`, naming no ask, replies
/// to `item` ([`replied`]): one of the person's words to `c` said there,
/// or anywhere for no `place`, that no child of `c` has.
pub(super) fn counts(c: &Conversation, place: Option<&str>, item: &WorkItem) -> bool {
    unheld(c, item) && asked_of(c, item).is_some_and(|via| place.is_none_or(|p| via.said_in(p)))
}

/// Whether a word of `c`'s where it landed, `place`, naming nothing, is
/// one on `item`: an ask it [`counts`], or other work no child of `c` has.
pub(super) fn counts_unnamed(c: &Conversation, place: Option<&str>, item: &WorkItem) -> bool {
    unheld(c, item) && (!is_ask(item) || counts(c, place, item))
}

/// Whether `item` is `c`'s to answer: no child of it has it, or `c` is a
/// child itself.
fn unheld(c: &Conversation, item: &WorkItem) -> bool {
    c.child.is_some() || item.held_by.is_none()
}

/// Has the boss replied to the person now on those of the asks `named` that
/// [`replied`] never counts, wherever they were said: one a child of `c`
/// has, or of words never said to `c`. One of its own is replied to only
/// where they said it, though a turn's reply names all it answers.
async fn replied_on(store: &dyn BossStore, c: &Conversation, named: &[Uuid]) -> Result<()> {
    let mut asks = Vec::new();
    for id in named {
        let its = |i: &WorkItem| i.held_by == c.holds() && asked_of(c, i).is_some();
        asks.extend(store.item(*id).await?.filter(|i| !its(i)).map(|i| i.id));
    }
    store.replied(&asks, store.now().await?).await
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

/// Closes `ask` done at `now`, shown by `evidence`: whether it was, not
/// when it is gone, another conversation took it, or its wait changed since
/// it was read ([`BossStore::close_item`]).
pub(crate) async fn close(
    store: &dyn BossStore,
    ask: WorkItem,
    evidence: &str,
    now: DateTime<Utc>,
) -> Result<bool> {
    store.close_item(&ask, evidence, now).await
}

/// Keeps `ask`, marked done before the person was told its answer, as
/// answered at `now`, shown by `evidence`: whether it was, not when it is
/// gone or another conversation took it meanwhile.
pub(crate) async fn marked_answered(
    store: &dyn BossStore,
    ask: WorkItem,
    evidence: &str,
    now: DateTime<Utc>,
) -> Result<bool> {
    Ok(store
        .save_item(&WorkItem {
            evidence: Some(evidence.into()),
            done_at: Some(now),
            ..ask
        })
        .await?
        .is_some())
}

/// Opens `ask`, closed and never answered, again, unreplied and at its next
/// revision, waiting on nothing but the work set going for it, which may
/// still go on, as what closed it was done waiting, and the boss's unless a
/// session holds it, whose end the boss hears: so it comes back to the boss.
/// Whether it did, not when it is gone or another conversation took it
/// meanwhile.
pub(crate) async fn reopened(store: &dyn BossStore, ask: &WorkItem) -> Result<bool> {
    let holder = match &ask.holder {
        Holder::Session(session) => Holder::Session(*session),
        _ => Holder::Boss,
    };
    let open = WorkItem {
        state: ItemState::Open,
        holder,
        watch: None,
        waits_on: None,
        due_at: None,
        evidence: None,
        done_at: None,
        ..ask.clone()
    };
    // Saving keeps its wait on its work.
    let Some(open) = store.save_item(&open).await? else {
        return Ok(false);
    };
    // What the boss said since they asked is no answer, and saving keeps it.
    store.unreplied(&[ask.id]).await?;
    // What read it before it closed then closes nothing. Not so only when it
    // changed since, which moves it on as well.
    store.rewait(&open, &open.work_wait()).await?;
    Ok(true)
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
pub(super) async fn started_for(
    store: &dyn BossStore,
    c: &Conversation,
) -> Result<Option<WorkItem>> {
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

/// Closes as answered the asks `named` that `c` may close by name
/// ([`closes_named`]), or those [`given_open`] gives when it names none, now
/// `c`'s boss has told the person it is done with them; their handles.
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
                held.extend(store.item(*id).await?.filter(|i| closes_named(c, i)));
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

/// Whether `c`, done with `ask` and naming it, closes it: one it holds open
/// itself ([`holds`]), or, the Watch, one its main does, as a request a
/// helper handed back is main's while the Watch sees to it.
fn closes_named(c: &Conversation, ask: &WorkItem) -> bool {
    let mains = c.is_watch()
        && ask.conversation == c.root()
        && ask.held_by.is_none()
        && the_boss_holds(ask);
    holds(c, ask) || mains
}

/// Those of the asks `named` by the Watch `c` that main holds and is still
/// answering: the notice that gave main their words, as the person's own or
/// left by a child that couldn't answer them, isn't done, nor marked
/// [`LEFT`](crate::boss::store::LEFT), as no round is given those. None for
/// any other conversation.
pub(crate) async fn main_at_work_on(
    store: &dyn BossStore,
    c: &Conversation,
    named: &[Uuid],
) -> Result<Vec<Uuid>> {
    let mut at_work = Vec::new();
    if !c.is_watch() {
        return Ok(at_work);
    }
    let main = c.root();
    for id in named {
        let Some(ask) = store
            .item(*id)
            .await?
            .filter(|i| i.conversation == main && i.held_by.is_none())
        else {
            continue;
        };
        let Some(key) = words_key(&ask) else { continue };
        let given_as = match ask.id == ask_id(main, key) {
            true => Some(key.to_string()),
            false => store
                .children(main, true)
                .await?
                .iter()
                .find(|child| ask.id == ask_id(child.id, key))
                .map(|child| told_by(child.id, Event::Wrote, key)),
        };
        let Some(given_as) = given_as else { continue };
        let given = store.noticed(main, &given_as).await?;
        if given.is_some_and(|n| n.state != NoticeState::Done && !n.left()) {
            at_work.push(*id);
        }
    }
    Ok(at_work)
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
/// it names any, and kept as its reply on each it names that a helper has
/// or gave back ([`replied_on`]): nothing else says a word of main's
/// answers what they wrote there.
pub async fn told_naming(
    store: &dyn BossStore,
    c: &Conversation,
    said: String,
    done: bool,
    place: Option<&str>,
    named: &[Uuid],
) -> String {
    let kept = match replied(store, c, place).await {
        Ok(()) if !named.is_empty() => replied_on(store, c, named).await,
        kept => kept,
    };
    if let Err(e) = kept {
        tracing::warn!(conversation = %c.id, error = %format!("{e:#}"), "a boss's reply to the person wasn't kept on their asks");
    }
    done_naming(store, c, said, done, place, named).await
}

/// `said`, what a post of the boss's to the person of `c`, which reached
/// them where it named `place` or is kept to, is answered with, and the
/// asks it closed as answered ([`told`]) when it said it is `done` with
/// them: those of `named` alone when it names any.
pub async fn done_naming(
    store: &dyn BossStore,
    c: &Conversation,
    said: String,
    done: bool,
    place: Option<&str>,
    named: &[Uuid],
) -> String {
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
pub(super) fn stalled(item: &WorkItem) -> bool {
    the_boss_holds(item) && item.watch.is_none() && item.due_at.is_none() && item.waits_on.is_none()
}

/// Whether the boss is given up on for `item`: stalled past its most times
/// back, with its person still to be told, since its `carry_at`.
fn is_given_up(item: &WorkItem) -> bool {
    stalled(item) && item.carries >= CARRIES_MAX && item.carry_at.is_some()
}

/// How long an ask that came back `carries` times waits to come back again.
pub(super) fn carry_wait(carries: i32) -> chrono::Duration {
    CARRY_FIRST * CARRY_GROWS.pow(u32::try_from(carries.clamp(0, CARRIES_MAX)).unwrap_or(0))
}

/// The runs of `session`'s ended `work` whose outcome the person is still
/// owed, as a carry notice names them: by the session alone when they were
/// told of none of its runs, else by which runs they weren't told of.
fn owed_runs(session: &str, work: &[Waited]) -> String {
    let runs: Vec<&Waited> = work
        .iter()
        .filter(|w| w.session == session && w.ended.is_some())
        .collect();
    let owed = runs.iter().filter(|w| super::waits::owed(w)).count();
    let told = runs.iter().filter(|w| w.told.is_some()).count();
    let earlier = |runs: usize| match runs {
        1 => "an earlier run".to_string(),
        runs => format!("{runs} earlier runs"),
    };
    let earlier_told = match told {
        1 => "an earlier run was told",
        _ => "the earlier runs were told",
    };
    match (
        told > 0,
        runs.last().is_some_and(|w| super::waits::owed(w)),
        owed,
    ) {
        (false, ..) => session.to_string(),
        (true, true, 1) => format!("the latest run of {session} ({earlier_told})"),
        (true, true, owed) => format!(
            "the latest run and {} of {session} (the rest were told)",
            earlier(owed - 1)
        ),
        (true, false, owed) => format!("{} of {session} (its latest run was told)", earlier(owed)),
    }
}

/// The `carry_on` notice of `item`, owed at `at`: one per time it comes
/// back, saying what became of the work it waited on, when it did.
pub(super) fn carry_notice(item: &WorkItem, at: DateTime<Utc>) -> NewNotice {
    let time = item.carries + 1;
    // Done is refused while no tell is kept as a reply to it ([`UNREPLIED`]),
    // so an answer that never named it would have to be told them again.
    let told_already = match unreplied(item) {
        true => {
            "drop it with crew.work, saying so in why (it can't be marked done, as no tell of \
             yours is kept as its reply), and tell them nothing more"
        }
        false => "mark it done with crew.work and tell them nothing more",
    };
    let going: Vec<_> = item.work.iter().filter(|w| w.ended.is_none()).collect();
    let runs_long = going
        .iter()
        .any(|w| at - w.since >= super::waits::WORK_RUNS_MAX);
    let told: Vec<String> = item
        .work
        .iter()
        .filter_map(|w| Some((w.session.as_str(), w.told.as_deref()?)))
        .fold(Vec::new(), |mut told, said| {
            if !told.contains(&said) {
                told.push(said);
            }
            told
        })
        .into_iter()
        .map(|(session, told)| format!("{session}: {told}"))
        .collect();
    let owed: Vec<String> = item
        .work
        .iter()
        .filter(|w| super::waits::owed(w))
        .map(|w| w.session.as_str())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .map(|session| owed_runs(session, &item.work))
        .collect();
    let told_all = !item.work.is_empty() && going.is_empty() && owed.is_empty();
    let why = match (item.work.is_empty(), going.is_empty(), runs_long) {
        (true, ..) => "Not finished: the person asked this, and it is still open on your work list with nothing it waits on.".to_string(),
        (false, true, _) if told_all => "Back from its work: the person asked this, and the work you set going for it ended. They were told what it came to, as below, though not as the answer to this alone.".to_string(),
        (false, true, _) if !told.is_empty() => format!(
            "Back from its work: the person asked this, and the work you set going for it ended, but they weren't told what the work of {} came to; what they were told of the rest is below.",
            owed.join(", ")
        ),
        (false, true, _) => "Back from its work: the person asked this, and the work you set going for it ended, but they weren't told what it came to.".to_string(),
        (false, false, true) => format!(
            "Back from its work: the person asked this, and the work you set going for it has run for over {} hours without being heard to end: see where it stands, and tell them if it is still running.",
            super::waits::WORK_RUNS_MAX.num_hours()
        ),
        (false, false, false) => "Back from its work: the person asked this, and the work you set going for it wasn't heard to end by when it was due: see where it stands.".to_string(),
    };
    NewNotice {
        conversation: item.acting(),
        kind: NoticeKind::CarryOn,
        source: "hub".into(),
        about: Some(format!("item:{}", item.id)),
        dedupe: format!("carry_on:{}:{}", item.id, at.timestamp_micros()),
        text: format!(
            "{why} {} Time {time} of \
             {CARRIES_MAX} it comes back: after that the person is told you stalled on it.\n{}{}{}",
            match told_all {
                true => format!(
                    "If that answers it, {told_already}. If it doesn't, find what is still owed \
                     them and tell them only that with crew.tell_person (done: true closes it): \
                     the words you end this turn with reach no one."
                ),
                false => format!(
                    "Carry it on to its end now: do it, or hand it to a session, and mark it done \
                     with crew.work once it is; if it waits on something, update it to waiting \
                     with what it waits on, and a watch or a due time. If you told the person the \
                     whole answer with crew.tell_person already, {told_already}. The words you \
                     end this turn with reach no one: tell them what you found with \
                     crew.tell_person (done: true closes it)."
                ),
            },
            fenced(
                &std::iter::once(line(item))
                    .chain((!item.detail.is_empty()).then(|| item.detail.clone()))
                    .collect::<Vec<_>>()
                    .join("\n")
            ),
            match told.is_empty() {
                true => String::new(),
                false => format!(
                    "\nWhat the person was told of its work, by session:\n{}",
                    fenced(&told.join("\n"))
                ),
            },
            match (owed.is_empty(), going.is_empty()) {
                (false, false) => format!(
                    "\nThey are still owed what the ended work of {} came to.",
                    owed.join(", ")
                ),
                _ => String::new(),
            }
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

/// What a kept turn of `c` leaves its work list owing: stale items brought
/// from the classic boss archived, each stalled ask owed back to the boss
/// in its time, and one that came back its most times given up on; those,
/// to tell the person of ([`given_up`]).
pub async fn after_turn(store: &dyn BossStore, c: &Conversation) -> Result<Vec<WorkItem>> {
    let items = super::held(store, c).await?;
    let now = store.now().await?;
    for item in super::stale::archived(&items, c.imported_at, now) {
        store.save_item(&item).await?;
    }
    for ask in items.iter().filter(|i| stalled(i) && i.carry_at.is_none()) {
        store.carry(ask.id, None, owed_at(ask, now)).await?;
    }
    given_up(store, c).await
}

/// When `ask`, stalled at `now`, comes back to the boss: in its time,
/// further apart each time, and at once past its most.
pub(super) fn owed_at(ask: &WorkItem, now: DateTime<Utc>) -> DateTime<Utc> {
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
