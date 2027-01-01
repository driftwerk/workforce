use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use eyre::{eyre, Result};
use parking_lot::Mutex;
use uuid::Uuid;
use workforce_common::session::{reassigned_channel, SessionAttachment};

use super::{
    owned_by, BossStore, ChannelState, Charge, Child, Conversation, Digest, DigestState, Held,
    HeldKind, Holder, ItemState, LineWaits, NewDigest, NewNotice, NewSlackLine, Notice, NoticeKind,
    NoticeState, Opened, Pause, PauseWhy, Pausing, RoundupSlot, RoundupState, SameEvent, SetBy,
    SlackLine, SlackThread, Tally, Transcript, TurnDigest, UpdateSettings, Watch, WorkItem,
    WorkWait, CLOSING_LINE, DIGEST_ATTEMPTS, LEFT, STOPPED_WAITS_ON,
};
use crate::boss::channels::persons_words;
use crate::boss::channels::MAX_OPEN;
use crate::boss::helpers::is_ended;
use crate::boss::newer_word::given_to_turn;
use crate::boss::work::asks;
use crate::boss::work::waits::WORK_WAIT;
use crate::boss::BossKey;
use crate::hub_core::subscriptions::CliKind;

/// The store of a hub that is its only instance.
#[derive(Default)]
pub struct MemoryBossStore {
    rows: Mutex<Rows>,
    /// How many records from now on fail, as a store that can't be
    /// written to would.
    #[cfg(test)]
    failing: std::sync::atomic::AtomicUsize,
    /// The start of the keys whose records go unanswered, and how.
    #[cfg(test)]
    unanswered: Mutex<Option<(String, Unanswered)>>,
    /// Whether a person's conversations can't be read, as a store that is
    /// down can't.
    #[cfg(test)]
    unread: std::sync::atomic::AtomicBool,
    /// Whether the person's words can't be read.
    #[cfg(test)]
    words_unread: std::sync::atomic::AtomicBool,
    /// Whether work items can't be read, as a store that is down can't.
    #[cfg(test)]
    unread_items: std::sync::atomic::AtomicBool,
    /// Whether a conversation's watches can't be read.
    #[cfg(test)]
    unwatched: std::sync::atomic::AtomicBool,
    /// How many settles from now on fail.
    #[cfg(test)]
    unsettled: std::sync::atomic::AtomicUsize,
}

impl Rows {
    /// Hands `item` to `to` as [`BossStore::hand`] does, while `from`
    /// acts on it when given, and then only what of it `from` acts on.
    fn handed(&mut self, item: Uuid, from: Option<Option<Uuid>>, to: Uuid) -> bool {
        let Some((root, held_by)) = self.items.get(&item).map(|i| (i.conversation, i.held_by))
        else {
            return false;
        };
        if from.is_some_and(|from| from != held_by) {
            return false;
        }
        let taker = self.conversations.get(&to).is_some_and(|c| {
            c.id == root
                || c.child
                    .as_ref()
                    .is_some_and(|c| c.parent == root && c.state == ChannelState::Open)
        });
        if !taker {
            return false;
        }
        let mut under = vec![item];
        let mut at = 0;
        while let Some(parent) = under.get(at).copied() {
            under.extend(
                self.items
                    .values()
                    .filter(|i| i.conversation == root && i.parent == Some(parent))
                    .map(|i| i.id),
            );
            at += 1;
        }
        under.retain(|i| from.is_none_or(|from| self.items[i].held_by == from));
        let mut sessions: Vec<Uuid> = under
            .iter()
            .filter_map(|i| match self.items[i].holder {
                Holder::Session(s) => Some(s),
                _ => None,
            })
            .collect();
        for i in under {
            if let Some(i) = self.items.get_mut(&i) {
                i.held_by = (to != root).then_some(to);
            }
        }
        if let Some(by) = held_by.filter(|_| to == root) {
            sessions.retain(|s| {
                !self.items.values().any(|i| {
                    i.conversation == root
                        && i.held_by == Some(by)
                        && i.state.is_open()
                        && i.holder == Holder::Session(*s)
                })
            });
        }
        let now = Utc::now();
        for session in sessions.iter().map(Uuid::to_string) {
            match self.charges.get_mut(&session) {
                Some(charge) if charge.root != root => {}
                Some(charge) => {
                    charge.conversation = to;
                    charge.since = now;
                }
                None => {
                    self.charges.insert(
                        session.clone(),
                        Charge {
                            session,
                            conversation: to,
                            root,
                            since: now,
                        },
                    );
                }
            }
        }
        true
    }
}

impl Rows {
    /// Leaves every notice of `id`'s not done nor [`LEFT`] done with `note` at `now`,
    /// recording first, oldest first, each one `told` words for its main,
    /// from the phone it came from, the person's words an ask of main's
    /// unless they have one, but for those no longer owed
    /// ([`asks::no_longer_owed`]): whether any was. An ask of theirs `id`
    /// marked done and never answered whole is opened again, unreplied.
    fn left(
        &mut self,
        id: Uuid,
        note: &str,
        now: DateTime<Utc>,
        told: impl Fn(&Notice) -> Option<NewNotice>,
    ) -> Result<bool> {
        let open = |n: &Notice| n.state != NoticeState::Done && !n.left();
        let mut left: Vec<(NewNotice, Option<bool>, Option<Uuid>)> = Vec::new();
        let (mut asked, mut unanswered) = (Vec::<WorkItem>::new(), Vec::new());
        for n in self
            .inbox
            .values()
            .filter(|n| n.notice.conversation == id && open(n))
        {
            let ask = (n.notice.kind == NoticeKind::Person)
                .then(|| self.items.get(&asks::ask_id(id, &n.notice.dedupe)))
                .flatten();
            if let Some(notice) =
                told(n).filter(|_| !ask.is_some_and(|a| asks::no_longer_owed(a, id)))
            {
                unanswered.extend(ask.filter(|a| !a.state.is_open()).map(|a| a.id));
                asked.extend(asks::asked(id, notice.conversation, &n.notice, now));
                left.push((notice, n.ended_well, n.phone));
            }
        }
        let said = self.copied(&left)?;
        for id in unanswered {
            if let Some(ask) = self.items.get_mut(&id) {
                ask.state = ItemState::Open;
                (ask.evidence, ask.done_at, ask.replied_at) = (None, None, None);
                ask.work_rev += 1;
                ask.updated_at = now;
            }
        }
        for ask in asked {
            let there = self.items.values().any(|i| {
                i.id == ask.id || (i.conversation == ask.conversation && i.source == ask.source)
            });
            if !there {
                self.items.insert(ask.id, ask);
            }
        }
        for n in self.notices(id).filter(|n| open(n)) {
            n.state = NoticeState::Done;
            n.done_at = Some(now);
            n.note = Some(note.into());
        }
        Ok(said)
    }

    /// [`BossStore::save_item`].
    fn saved(&mut self, item: &WorkItem) -> Result<Option<WorkItem>> {
        if self
            .items
            .get(&item.id)
            .is_none_or(|i| i.conversation != item.conversation)
        {
            return Ok(None);
        }
        self.parent_kept(item)?;
        let Some(kept) = self
            .items
            .get_mut(&item.id)
            .filter(|i| i.conversation == item.conversation && i.held_by == item.held_by)
        else {
            return Ok(None);
        };
        let worked = [kept.waits_on.as_deref(), item.waits_on.as_deref()];
        let (waits_on, due_at) = match worked {
            [_, Some(WORK_WAIT)] | [Some(WORK_WAIT), None] => (kept.waits_on.clone(), kept.due_at),
            _ => (item.waits_on.clone(), item.due_at),
        };
        *kept = WorkItem {
            waits_on,
            due_at,
            due_told_at: kept.due_told_at,
            source: kept.source.clone(),
            carries: kept.carries,
            carry_at: kept.carry_at,
            replied_at: kept.replied_at,
            work: kept.work.clone(),
            work_rev: kept.work_rev,
            created_at: kept.created_at,
            updated_at: Utc::now(),
            held_by: kept.held_by,
            ..item.clone()
        };
        Ok(Some(kept.clone()))
    }

    /// Records each of `copies`, the watch it tells of having ended as
    /// said, from the phone it came from: whether any was.
    fn copied(&mut self, copies: &[(NewNotice, Option<bool>, Option<Uuid>)]) -> Result<bool> {
        let mut recorded = false;
        for (notice, well, phone) in copies {
            let seq = self.record_ended(notice, *well)?;
            if let Some(n) = seq.and_then(|seq| self.inbox.get_mut(&seq)) {
                n.phone = *phone;
            }
            recorded |= seq.is_some();
        }
        Ok(recorded)
    }

    /// Asks `root` each question its child `id` left
    /// ([`Notice::asked_left`], claims lapsed before `lapsed_before`), but
    /// for those `settled` names, and looks past each at `now`: as it was
    /// asked, from the phone it came from, once however often. Whether
    /// `root` was asked any.
    fn asks_moved(
        &mut self,
        id: Uuid,
        root: Uuid,
        settled: &[i64],
        lapsed_before: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Result<bool> {
        let moved: Vec<(NewNotice, Option<bool>, Option<Uuid>)> = self
            .inbox
            .values()
            .filter(|n| {
                n.notice.conversation == id
                    && n.asked_left(lapsed_before)
                    && !settled.contains(&n.seq)
            })
            .map(|n| {
                let notice = NewNotice {
                    conversation: root,
                    ..n.notice.clone()
                };
                (notice, None, n.phone)
            })
            .collect();
        let asked = self.copied(&moved)?;
        for n in self.notices(id).filter(|n| n.asked_left(lapsed_before)) {
            n.waited_at = Some(now);
        }
        Ok(asked)
    }

    /// Hands what the child `id` acts on back to its main `root`, with the
    /// sessions on it: every item it acted on.
    fn given_back(&mut self, id: Uuid, root: Uuid) -> Vec<Uuid> {
        let held: Vec<(Uuid, Option<Uuid>)> = self
            .items
            .values()
            .filter(|i| i.held_by == Some(id) && i.conversation == root)
            .map(|i| (i.id, i.parent))
            .collect();
        let ids: Vec<Uuid> = held.iter().map(|(item, _)| *item).collect();
        for (item, _) in held
            .iter()
            .filter(|(_, parent)| parent.is_none_or(|p| !ids.contains(&p)))
        {
            self.handed(*item, Some(Some(id)), root);
        }
        ids
    }

    /// Whether [`BossStore::retire`] retires `c`, a child of `main`, claims
    /// lapsed before `lapsed_before`.
    fn retiring(&self, main: Uuid, c: &Conversation, lapsed_before: DateTime<Utc>) -> bool {
        c.child.as_ref().is_some_and(|k| {
            k.parent == main
                && !k.helper
                && !k.watch
                && (k.retired_at.is_none()
                    || k.state != ChannelState::Archived
                    || self.inbox.values().any(|n| {
                        n.notice.conversation == c.id
                            && ((n.state != NoticeState::Done && !n.left())
                                || n.asked_open(lapsed_before))
                    })
                    || self
                        .items
                        .values()
                        .any(|i| i.held_by == Some(c.id) && i.conversation == k.parent))
        })
    }
}

impl MemoryBossStore {
    /// Fails a record while [`Self::fail_records`] has some to fail.
    fn recordable(&self) -> Result<()> {
        #[cfg(test)]
        spend(&self.failing)?;
        Ok(())
    }
}

/// What becomes of a record whose reply never comes.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Unanswered {
    /// It is kept.
    Kept,
    /// It is kept, and can't be read back.
    KeptUnread,
    /// It isn't kept.
    Lost,
}

/// Fails a write while `failing` counts any down, one each time.
#[cfg(test)]
fn spend(failing: &std::sync::atomic::AtomicUsize) -> Result<()> {
    use std::sync::atomic::Ordering;
    match failing.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1)) {
        Ok(_) => Err(workforce_postgres::PostgresError::Starved(
            "the store can't be written to".into(),
        )
        .into()),
        Err(_) => Ok(()),
    }
}

#[cfg(test)]
impl MemoryBossStore {
    /// Owes `conversation` `what`, as a migration owes those made before
    /// a release.
    pub(crate) fn owe(&self, conversation: Uuid, what: &str) {
        self.rows
            .lock()
            .owed
            .insert((conversation, what.to_string()));
    }

    /// Fails the next `n` records.
    pub(crate) fn fail_records(&self, n: usize) {
        self.failing.store(n, std::sync::atomic::Ordering::SeqCst);
    }

    /// Leaves the records of keys that start with `prefix` unanswered from
    /// now on, as `how` says.
    pub(crate) fn unanswer(&self, prefix: &str, how: Unanswered) {
        *self.unanswered.lock() = Some((prefix.to_string(), how));
    }

    fn unanswered(&self, dedupe: &str) -> Option<Unanswered> {
        let unanswered = self.unanswered.lock();
        let (prefix, how) = unanswered.as_ref()?;
        dedupe.starts_with(prefix.as_str()).then_some(*how)
    }

    /// Fails the next `n` settles.
    pub(crate) fn fail_settles(&self, n: usize) {
        self.unsettled.store(n, std::sync::atomic::Ordering::SeqCst);
    }

    /// Fails every read of a person's conversations from now on.
    pub(crate) fn fail_people_reads(&self) {
        self.unread.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Has every read of the person's words fail while `on`.
    pub(crate) fn fail_word_reads(&self, on: bool) {
        self.words_unread
            .store(on, std::sync::atomic::Ordering::SeqCst);
    }

    /// Fails every read of a work item from now on.
    pub(crate) fn fail_item_reads(&self) {
        self.unread_items
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Fails every read of a conversation's watches from now on.
    pub(crate) fn fail_watch_reads(&self) {
        self.unwatched
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

#[derive(Default)]
struct Rows {
    conversations: BTreeMap<Uuid, Conversation>,
    /// Each session's stamps of running, by holder, and until when each holds.
    seen: HashMap<(Uuid, String), DateTime<Utc>>,
    inbox: BTreeMap<i64, Notice>,
    seq: i64,
    watches: BTreeMap<Uuid, Watch>,
    items: BTreeMap<Uuid, WorkItem>,
    charges: HashMap<String, Charge>,
    transcripts: HashMap<(Uuid, CliKind), Transcript>,
    slack_threads: HashMap<Uuid, SlackThread>,
    /// Each conversation's Slack line, by id: what waits, and until when
    /// its holder's claim holds.
    slack_line: BTreeMap<i64, (SlackLine, Option<DateTime<Utc>>)>,
    line: i64,
    /// How often fetching a line's files was begun and cut short.
    fetches: HashMap<i64, i32>,
    update_settings: HashMap<Uuid, UpdateSettings>,
    owed: HashSet<(Uuid, String)>,
    asks_checked: HashMap<String, DateTime<Utc>>,
    held: BTreeMap<Uuid, Held>,
    roundups: BTreeMap<Uuid, RoundupSlot>,
    digests: BTreeMap<Uuid, TurnDigest>,
    /// Who stopped all their conversations, and when.
    stops: HashMap<String, DateTime<Utc>>,
}

impl Rows {
    fn conversation(&mut self, id: Uuid) -> Result<&mut Conversation> {
        self.conversations
            .get_mut(&id)
            .ok_or_else(|| eyre!("no boss conversation {id}"))
    }

    /// The children of `main` not archived, whose pause `is` so.
    fn children_paused(&self, main: Uuid, is: impl Fn(Option<PauseWhy>) -> bool) -> Vec<Uuid> {
        self.conversations
            .values()
            .filter(|c| {
                c.child
                    .as_ref()
                    .is_some_and(|k| k.parent == main && k.state != ChannelState::Archived)
            })
            .filter(|c| is(c.pause.as_ref().map(|p| p.why)))
            .map(|c| c.id)
            .collect()
    }

    /// Moves `id` as [`BossStore::rescope`] does.
    fn rescoped(&mut self, id: Uuid, scope: &str) -> Result<()> {
        let key = BossKey {
            scope: scope.into(),
            ..self.conversation(id)?.key.clone()
        };
        if self.of(&key).is_some_and(|c| c.id != id) {
            return Err(eyre!("another boss conversation has the scope {scope}"));
        }
        let was = std::mem::replace(&mut self.conversation(id)?.key, key).scope;
        self.conversations
            .values_mut()
            .filter(|c| c.child.as_ref().is_some_and(|child| child.parent == id))
            .for_each(|c| {
                if let Some(place) = c.key.scope.strip_prefix(&was) {
                    c.key.scope = format!("{scope}{place}");
                }
            });
        Ok(())
    }

    /// Lifts `id`'s pause as [`BossStore::resume`] does.
    fn resumed(&mut self, id: Uuid, whys: &[PauseWhy]) -> Result<Option<Pause>> {
        let c = self.conversation(id)?;
        Ok(match c.pause.as_ref().map(|p| p.why) {
            Some(PauseWhy::GlobalStop) => {
                if c.beneath.as_ref().is_some_and(|p| whys.contains(&p.why)) {
                    c.beneath = None;
                }
                None
            }
            Some(why) if whys.contains(&why) => c.pause.take(),
            _ => None,
        })
    }

    /// Whether `id` is `root` or a child of it.
    fn in_family(&self, root: Uuid, id: Uuid) -> bool {
        id == root
            || self
                .conversations
                .get(&id)
                .is_some_and(|c| c.child.as_ref().is_some_and(|c| c.parent == root))
    }

    fn of(&self, key: &BossKey) -> Option<&Conversation> {
        self.conversations.values().find(|c| &c.key == key)
    }

    /// Whether the person's words among `given` were recorded for another
    /// child of the family of `id`.
    fn heard_beside(&self, id: Uuid, given: &[&NewNotice]) -> bool {
        let family = |c: &Uuid| {
            self.conversations
                .get(c)
                .and_then(|c| c.child.as_ref())
                .map(|k| k.parent)
        };
        let Some(parent) = family(&id) else {
            return false;
        };
        given
            .iter()
            .filter(|n| n.kind == NoticeKind::Person)
            .any(|words| {
                self.inbox.values().any(|n| {
                    n.notice.dedupe == words.dedupe
                        && n.notice.conversation != id
                        && family(&n.notice.conversation) == Some(parent)
                })
            })
    }

    fn record(&mut self, notice: &NewNotice) -> Result<Option<i64>> {
        self.conversation(notice.conversation)?;
        if let Some(digest) = notice.digest.filter(|d| !self.digests.contains_key(d)) {
            return Err(eyre!("no turn digest {digest}"));
        }
        if self.inbox.values().any(|n| {
            n.notice.conversation == notice.conversation && n.notice.dedupe == notice.dedupe
        }) {
            return Ok(None);
        }
        self.seq += 1;
        self.inbox.insert(
            self.seq,
            Notice {
                seq: self.seq,
                notice: notice.clone(),
                recorded_at: Utc::now(),
                state: NoticeState::Pending,
                given_turn: None,
                given_at: None,
                gives: 0,
                done_at: None,
                note: None,
                waited_at: None,
                wait_claimed_at: None,
                ended_well: None,
                phone: workforce_desk::phone::speaker(),
            },
        );
        Ok(Some(self.seq))
    }

    /// Records `notice` as [`Self::record`] does, the watch it tells of
    /// having ended `well` when said.
    fn record_ended(&mut self, notice: &NewNotice, well: Option<bool>) -> Result<Option<i64>> {
        let seq = self.record(notice)?;
        if let Some(told) = seq.and_then(|seq| self.inbox.get_mut(&seq)) {
            told.ended_well = well;
        }
        Ok(seq)
    }

    fn notices(&mut self, conversation: Uuid) -> impl Iterator<Item = &mut Notice> {
        self.inbox
            .values_mut()
            .filter(move |n| n.notice.conversation == conversation)
    }

    fn open_watches(&self, conversation: Uuid) -> Vec<Watch> {
        let mut open: Vec<Watch> = self
            .watches
            .values()
            .filter(|w| w.conversation == conversation && w.ended_at.is_none())
            .cloned()
            .collect();
        open.sort_by_key(|w| (w.created_at, w.id));
        open
    }

    fn parent_kept(&self, item: &WorkItem) -> Result<()> {
        match item.parent.filter(|p| {
            *p == item.id
                || self
                    .items
                    .get(p)
                    .is_none_or(|parent| parent.conversation != item.conversation)
        }) {
            Some(parent) => Err(eyre!("no work item {parent} to hold {}", item.id)),
            None => Ok(()),
        }
    }

    fn sorted(&self, keep: impl Fn(&Conversation) -> bool) -> Vec<Conversation> {
        let mut kept: Vec<Conversation> = self
            .conversations
            .values()
            .filter(|c| keep(c))
            .cloned()
            .collect();
        kept.sort_by_key(|c| (c.created_at, c.id));
        kept
    }

    /// Brings `person`'s conversations in line with their stop of all of
    /// them: while it lasts each other pause is kept beneath it, and once it
    /// lifts each is back. Those it changed.
    fn stop_kept(&mut self, person: &str) -> Vec<Conversation> {
        let stop = self.stops.get(person).copied();
        self.conversations
            .values_mut()
            .filter(|c| c.key.person == person)
            .filter(|c| {
                c.pause
                    .as_ref()
                    .is_some_and(|p| p.why == PauseWhy::GlobalStop)
                    != stop.is_some()
            })
            .map(|c| {
                match stop {
                    Some(at) => {
                        c.beneath = c.pause.replace(Pause {
                            why: PauseWhy::GlobalStop,
                            at,
                            until: None,
                        })
                    }
                    None => c.pause = c.beneath.take(),
                }
                c.clone()
            })
            .collect()
    }

    /// The line `id`, while `holder` claims it, and until when.
    fn claimed(
        &mut self,
        id: i64,
        holder: Uuid,
    ) -> Option<&mut (SlackLine, Option<DateTime<Utc>>)> {
        self.slack_line
            .get_mut(&id)
            .filter(|(l, until)| until.is_some() && l.holder == holder)
    }

    /// Whether `parent` has room for one more open child: an error when
    /// [`MAX_OPEN`] are open beside it.
    fn room_for(&self, parent: Uuid) -> Result<()> {
        let open = self
            .conversations
            .values()
            .filter(|c| {
                c.child.as_ref().is_some_and(|c| {
                    c.parent == parent && c.state == ChannelState::Open && !c.watch
                })
            })
            .count();
        match open < MAX_OPEN {
            true => Ok(()),
            false => Err(eyre!("boss conversation {parent} has {open} children open")),
        }
    }

    fn drop_conversation(&mut self, id: Uuid) {
        let children: Vec<Uuid> = self
            .conversations
            .values()
            .filter(|c| c.child.as_ref().is_some_and(|child| child.parent == id))
            .map(|c| c.id)
            .collect();
        children.iter().for_each(|c| self.drop_conversation(*c));
        self.conversations.remove(&id);
        self.items
            .values_mut()
            .filter(|i| i.held_by == Some(id))
            .for_each(|i| i.held_by = None);
        self.charges
            .retain(|_, c| c.conversation != id && c.root != id);
        self.inbox.retain(|_, n| n.notice.conversation != id);
        self.watches.retain(|_, w| w.conversation != id);
        self.items.retain(|_, i| i.conversation != id);
        self.transcripts.retain(|(c, _), _| *c != id);
        self.slack_threads.remove(&id);
        self.slack_line
            .retain(|_, (l, _)| l.line.conversation != id);
        self.update_settings.remove(&id);
        self.owed.retain(|(c, _)| *c != id);
        self.held.retain(|_, h| h.conversation != id);
        self.roundups.retain(|_, r| r.conversation != id);
    }
}

fn count(n: usize) -> u64 {
    u64::try_from(n).unwrap_or(u64::MAX)
}

fn after(lease: Duration) -> Result<DateTime<Utc>> {
    Ok(Utc::now() + chrono::Duration::from_std(lease)?)
}

/// Pauses `c` for `why` until then ([`BossStore::pause`]).
fn pause(c: &mut Conversation, why: PauseWhy, until: Option<DateTime<Utc>>) -> Pausing {
    let under = why.goes_beneath(c.pause.as_ref().map(|p| p.why));
    let held = match under {
        true => &mut c.beneath,
        false => &mut c.pause,
    };
    let pausing = why.over(held.as_ref().map(|p| p.why));
    match pausing {
        Pausing::Paused => {
            *held = Some(Pause {
                why,
                at: Utc::now(),
                until,
            })
        }
        Pausing::Renewed => {
            if let Some(pause) = held.as_mut() {
                pause.until = until;
            }
        }
        Pausing::Outranked => {}
    }
    match under {
        true => Pausing::Outranked,
        false => pausing,
    }
}

#[async_trait]
impl BossStore for MemoryBossStore {
    async fn now(&self) -> Result<DateTime<Utc>> {
        Ok(Utc::now())
    }

    async fn ensure(&self, id: Uuid, key: &BossKey) -> Result<Conversation> {
        let mut rows = self.rows.lock();
        if let Some(found) = rows.of(key) {
            return Ok(found.clone());
        }
        if rows.conversations.contains_key(&id) {
            return Err(eyre!("boss conversation {id} is another key's"));
        }
        let made = Conversation {
            id,
            key: key.clone(),
            created_at: Utc::now(),
            turns: 0,
            pause: None,
            beneath: None,
            go_on_until: None,
            failures: 0,
            last_failure: None,
            reseed: false,
            imported_at: None,
            child: None,
        };
        rows.conversations.insert(id, made);
        rows.stop_kept(&key.person);
        Ok(rows.conversation(id)?.clone())
    }

    #[cfg(test)]
    async fn ensure_child(
        &self,
        id: Uuid,
        parent: &Conversation,
        item: Option<Uuid>,
        anchor: &str,
    ) -> Result<Conversation> {
        if parent.child.is_some() {
            return Err(eyre!("boss conversation {} is a child itself", parent.id));
        }
        let key = parent.key.child(item, anchor);
        let child = Child {
            item,
            ..opened(parent.id, anchor)
        };
        let mut rows = self.rows.lock();
        rows.conversation(parent.id)?;
        let there = rows.of(&key).or_else(|| {
            item.and_then(|item| {
                rows.conversations.values().find(|c| {
                    c.child
                        .as_ref()
                        .is_some_and(|c| c.parent == parent.id && c.item == Some(item))
                })
            })
        });
        if let Some(there) = there {
            return match there.child.as_ref().map(|c| c.parent) == Some(parent.id) {
                true => Ok(there.clone()),
                false => Err(eyre!("boss conversation {} is another's child", there.id)),
            };
        }
        if rows.conversations.contains_key(&id) {
            return Err(eyre!("boss conversation {id} is another key's"));
        }
        rows.room_for(parent.id)?;
        rows.conversations.insert(id, fresh(id, key.clone(), child));
        rows.stop_kept(&key.person);
        Ok(rows.conversation(id)?.clone())
    }

    async fn ensure_helper(
        &self,
        id: Uuid,
        parent: &Conversation,
        ask: Uuid,
        anchor: &str,
    ) -> Result<Conversation> {
        if parent.child.is_some() {
            return Err(eyre!("boss conversation {} is a child itself", parent.id));
        }
        let mut rows = self.rows.lock();
        rows.conversation(parent.id)?;
        if let Some(there) = rows.conversations.values().find(|c| {
            c.child
                .as_ref()
                .is_some_and(|c| c.parent == parent.id && c.item == Some(ask))
        }) {
            return match there.child.as_ref().is_some_and(|c| c.helper) {
                true => Ok(there.clone()),
                false => Err(eyre!("ask {ask} has a channel of its own, {}", there.id)),
            };
        }
        if let Some(helper) = rows.conversations.get(&id).filter(|c| {
            c.child
                .as_ref()
                .is_some_and(|k| k.parent == parent.id && k.helper)
        }) {
            return Ok(helper.clone());
        }
        let key = parent.key.helper(ask);
        if let Some(there) = rows.conversations.get(&id) {
            let adopted = there.child.as_ref().is_some_and(|thread| {
                thread.parent == parent.id
                    && thread.is_thread()
                    && (thread.state == ChannelState::Open
                        || (thread.is_retired() && rows.room_for(parent.id).is_ok()))
            });
            if !adopted {
                return Err(eyre!("boss conversation {id} is another's"));
            }
            let there = rows.conversation(id)?;
            if let Some(thread) = there.child.as_mut() {
                *thread = Child {
                    item: Some(ask),
                    helper: true,
                    state: ChannelState::Open,
                    done_at: None,
                    archived_at: None,
                    retired_at: None,
                    ..thread.clone()
                };
            }
            there.key = key;
            return Ok(there.clone());
        }
        rows.room_for(parent.id)?;
        let child = Child {
            item: Some(ask),
            helper: true,
            ..opened(parent.id, anchor)
        };
        rows.conversations.insert(id, fresh(id, key.clone(), child));
        rows.stop_kept(&key.person);
        Ok(rows.conversation(id)?.clone())
    }

    async fn start_helper(
        &self,
        id: Uuid,
        starts: i64,
        ask: Uuid,
        given: &[NewNotice],
    ) -> Result<Option<Conversation>> {
        let mut rows = self.rows.lock();
        if !rows.conversations.contains_key(&id) {
            return Ok(None);
        }
        if rows.heard_beside(id, &given.iter().collect::<Vec<_>>()) {
            let now = Utc::now();
            if let Some(child) = rows
                .conversations
                .get_mut(&id)
                .and_then(|c| c.child.as_mut())
                .filter(|k| k.helper && k.starts == 0 && k.state == ChannelState::Open)
            {
                *child = Child {
                    state: ChannelState::Archived,
                    item: None,
                    done_at: child.done_at.or(Some(now)),
                    archived_at: child.archived_at.or(Some(now)),
                    ..child.clone()
                };
            }
            return Ok(None);
        }
        let Some((parent, state)) = rows
            .conversations
            .get(&id)
            .and_then(|c| c.child.as_ref())
            .filter(|k| k.helper && k.starts == starts)
            .map(|k| (k.parent, k.state))
        else {
            return Ok(None);
        };
        let held = rows.items.get(&ask).map(|i| (i.conversation, i.held_by));
        let busy = rows
            .inbox
            .values()
            .any(|n| n.notice.conversation == id && n.state != NoticeState::Done && !n.left());
        if state == ChannelState::Open && busy && held.is_some_and(|(_, by)| by == Some(id)) {
            return Ok(None);
        }
        if held.is_none_or(|(root, _)| root != parent) {
            return Err(eyre!("ask {ask} can't be handed to the helper {id}"));
        }
        if let Some(there) = rows.conversations.get_mut(&id) {
            let reopened = state != ChannelState::Open;
            if reopened {
                there.key = there.key.helper_for(ask);
            }
            if let Some(child) = there.child.as_mut() {
                *child = Child {
                    state: ChannelState::Open,
                    done_at: None,
                    archived_at: None,
                    starts: starts + 1,
                    item: if reopened { Some(ask) } else { child.item },
                    ..child.clone()
                };
            }
        }
        rows.handed(ask, None, id);
        for notice in given {
            rows.record(notice)?;
        }
        rows.resumed(id, &PauseWhy::STARTED)?;
        Ok(Some(rows.conversation(id)?.clone()))
    }

    async fn end_helper(
        &self,
        id: Uuid,
        starts: i64,
        note: &str,
        settled: &[i64],
        lapsed_before: DateTime<Utc>,
        told: &(dyn for<'n> Fn(&'n Notice) -> Option<NewNotice> + Send + Sync),
    ) -> Result<Option<(Conversation, bool)>> {
        let now = Utc::now();
        let mut rows = self.rows.lock();
        let Some(child) = rows
            .conversations
            .get_mut(&id)
            .and_then(|c| c.child.as_mut())
            .filter(|k| k.helper && k.starts == starts)
        else {
            return Ok(None);
        };
        let root = child.parent;
        *child = Child {
            state: ChannelState::Archived,
            done_at: child.done_at.or(Some(now)),
            archived_at: child.archived_at.or(Some(now)),
            ..child.clone()
        };
        let asked = rows.asks_moved(id, root, settled, lapsed_before, now)?;
        let said = rows.left(id, note, now, told)?;
        rows.given_back(id, root);
        Ok(Some((rows.conversation(id)?.clone(), asked || said)))
    }

    async fn ensure_watch(
        &self,
        id: Uuid,
        parent: &Conversation,
        anchor: &str,
    ) -> Result<Conversation> {
        if parent.child.is_some() {
            return Err(eyre!("boss conversation {} is a child itself", parent.id));
        }
        let key = parent.key.child(None, anchor);
        let mut rows = self.rows.lock();
        rows.conversation(parent.id)?;
        if let Some(there) = rows.conversations.values_mut().find(|c| {
            c.child
                .as_ref()
                .is_some_and(|c| c.parent == parent.id && c.watch)
        }) {
            if let Some(watch) = there.child.as_mut() {
                if watch.state != ChannelState::Open {
                    watch.state = ChannelState::Open;
                    watch.done_at = None;
                    watch.archived_at = None;
                }
            }
            return Ok(there.clone());
        }
        if rows.conversations.contains_key(&id) || rows.of(&key).is_some() {
            return Err(eyre!("boss conversation {id} is another key's"));
        }
        let child = Child {
            watch: true,
            ..opened(parent.id, anchor)
        };
        rows.conversations.insert(id, fresh(id, key.clone(), child));
        rows.stop_kept(&key.person);
        Ok(rows.conversation(id)?.clone())
    }

    async fn children(&self, parent: Uuid, archived: bool) -> Result<Vec<Conversation>> {
        Ok(self.rows.lock().sorted(|c| {
            c.child.as_ref().is_some_and(|child| {
                child.parent == parent && (archived || child.state != ChannelState::Archived)
            })
        }))
    }

    async fn retire_due(&self, main: Uuid, lapsed_before: DateTime<Utc>) -> Result<bool> {
        let rows = self.rows.lock();
        Ok(rows
            .conversations
            .values()
            .any(|c| rows.retiring(main, c, lapsed_before)))
    }

    async fn helpers_left(
        &self,
        main: Uuid,
        lapsed_before: DateTime<Utc>,
    ) -> Result<Vec<Conversation>> {
        let rows = self.rows.lock();
        Ok(rows.sorted(|c| {
            c.child
                .as_ref()
                .is_some_and(|k| k.parent == main && k.helper && k.state == ChannelState::Archived)
                && rows
                    .inbox
                    .values()
                    .any(|n| n.notice.conversation == c.id && n.asked_open(lapsed_before))
        }))
    }

    async fn retire(
        &self,
        main: Uuid,
        note: &str,
        settled: &[i64],
        lapsed_before: DateTime<Utc>,
        told: &(dyn for<'n> Fn(&'n Conversation, &'n Notice) -> Option<NewNotice> + Send + Sync),
        back: &(dyn for<'w> Fn(&'w [WorkItem], &'w [WorkItem]) -> Option<NewNotice> + Send + Sync),
    ) -> Result<Vec<Conversation>> {
        let now = Utc::now();
        let mut rows = self.rows.lock();
        let due: Vec<Uuid> = rows
            .sorted(|c| rows.retiring(main, c, lapsed_before))
            .into_iter()
            .map(|c| c.id)
            .collect();
        let mut retired = Vec::with_capacity(due.len());
        let (mut came_back, mut stopped) = (Vec::new(), Vec::new());
        for id in due {
            let c = rows.conversation(id)?;
            let Some(child) = c.child.as_mut() else {
                continue;
            };
            let closes = child.retired_at.is_none() && child.state != ChannelState::Archived;
            *child = Child {
                state: ChannelState::Archived,
                done_at: child.done_at.or(Some(now)),
                archived_at: child.archived_at.or(Some(now)),
                retired_at: child.retired_at.or(Some(now)),
                retired_item: child.retired_item.or(child.item),
                item: None,
                ..child.clone()
            };
            let c = c.clone();
            rows.asks_moved(id, main, settled, lapsed_before, now)?;
            rows.left(id, note, now, |n| told(&c, n))?;
            let given = rows.given_back(id, main);
            if c.stopped_by_person() {
                for held in &given {
                    if let Some(item) = rows
                        .items
                        .get_mut(held)
                        .filter(|i| matches!(i.state, ItemState::Open | ItemState::Doing))
                    {
                        item.state = ItemState::Waiting;
                        item.waits_on = Some(STOPPED_WAITS_ON.into());
                        item.updated_at = now;
                    }
                }
                stopped.extend(given.iter().copied());
            }
            came_back.extend(given);
            for charge in rows
                .charges
                .values_mut()
                .filter(|charge| charge.conversation == id && charge.root == main)
            {
                charge.conversation = main;
                charge.since = now;
            }
            if closes && rows.slack_threads.get(&id).is_some_and(|t| t.ts.is_some()) {
                rows.owed.insert((id, CLOSING_LINE.to_string()));
            }
            retired.push(c);
        }
        let open_back = |id: &Uuid| {
            rows.items
                .get(id)
                .filter(|i| i.state.is_open() && came_back.contains(id))
        };
        let mut open: Vec<WorkItem> = came_back
            .iter()
            .filter_map(open_back)
            .filter(|i| i.parent.as_ref().and_then(open_back).is_none())
            .cloned()
            .collect();
        open.sort_by_key(|i| (i.created_at, i.id));
        let (held, carried): (Vec<WorkItem>, Vec<WorkItem>) =
            open.into_iter().partition(|i| stopped.contains(&i.id));
        if let Some(notice) = back(&carried, &held) {
            rows.record(&notice)?;
        }
        Ok(retired)
    }

    async fn set_channel_state(
        &self,
        id: Uuid,
        state: ChannelState,
    ) -> Result<Option<Conversation>> {
        let mut rows = self.rows.lock();
        let Some(c) = rows.conversations.get_mut(&id) else {
            return Ok(None);
        };
        let Some(child) = c.child.as_mut().filter(|k| !k.is_retired()) else {
            return Ok(None);
        };
        let now = Utc::now();
        *child = Child {
            state,
            done_at: match state {
                ChannelState::Open => None,
                ChannelState::Done | ChannelState::Archived => child.done_at.or(Some(now)),
            },
            archived_at: match state {
                ChannelState::Archived => child.archived_at.or(Some(now)),
                ChannelState::Open | ChannelState::Done => None,
            },
            ..child.clone()
        };
        Ok(Some(c.clone()))
    }

    async fn archive_due(&self, done_before: DateTime<Utc>) -> Result<u64> {
        let mut rows = self.rows.lock();
        let Rows {
            conversations,
            items,
            ..
        } = &mut *rows;
        let now = Utc::now();
        let mut archived = 0;
        for c in conversations
            .values_mut()
            .filter(|c| c.child.as_ref().is_some_and(|k| !k.helper))
        {
            let item = c
                .child
                .as_ref()
                .and_then(|child| child.item)
                .and_then(|id| items.get(&id));
            if c.archives_at(item, now - done_before)
                .is_none_or(|at| at > now)
            {
                continue;
            }
            if let Some(child) = c.child.as_mut() {
                child.state = ChannelState::Archived;
                child.archived_at = Some(now);
                archived += 1;
            }
        }
        Ok(archived)
    }

    async fn hand(&self, item: Uuid, to: Uuid) -> Result<bool> {
        Ok(self.rows.lock().handed(item, None, to))
    }

    async fn hand_from(&self, item: Uuid, from: Option<Uuid>, to: Uuid) -> Result<bool> {
        Ok(self.rows.lock().handed(item, Some(from), to))
    }

    async fn charge(&self, session: &str, conversation: Uuid, root: Uuid) -> Result<Charge> {
        let mut rows = self.rows.lock();
        rows.conversation(conversation)?;
        rows.conversation(root)?;
        Ok(rows
            .charges
            .entry(session.into())
            .or_insert_with(|| Charge {
                session: session.into(),
                conversation,
                root,
                since: Utc::now(),
            })
            .clone())
    }

    async fn charged_to(&self, session: &str) -> Result<Option<Charge>> {
        Ok(self.rows.lock().charges.get(session).cloned())
    }

    async fn charges_of(&self, conversation: Uuid) -> Result<Vec<Charge>> {
        let mut charges: Vec<Charge> = self
            .rows
            .lock()
            .charges
            .values()
            .filter(|c| c.conversation == conversation)
            .cloned()
            .collect();
        charges.sort_by(|a, b| (a.since, &a.session).cmp(&(b.since, &b.session)));
        Ok(charges)
    }

    async fn conversation(&self, id: Uuid) -> Result<Option<Conversation>> {
        Ok(self.rows.lock().conversations.get(&id).cloned())
    }

    async fn find(&self, key: &BossKey) -> Result<Option<Conversation>> {
        Ok(self.rows.lock().of(key).cloned())
    }

    async fn of_person(&self, person: &str) -> Result<Vec<Conversation>> {
        #[cfg(test)]
        {
            if self.unread.load(std::sync::atomic::Ordering::SeqCst) {
                eyre::bail!("the store can't be read");
            }
        }
        Ok(self
            .rows
            .lock()
            .sorted(|c| c.key.person == person && c.child.is_none()))
    }

    async fn begin_turn(&self, id: Uuid) -> Result<i64> {
        let mut rows = self.rows.lock();
        let conversation = rows.conversation(id)?;
        conversation.turns += 1;
        Ok(conversation.turns)
    }

    async fn pause(
        &self,
        id: Uuid,
        why: PauseWhy,
        until: Option<DateTime<Utc>>,
    ) -> Result<Pausing> {
        Ok(pause(self.rows.lock().conversation(id)?, why, until))
    }

    async fn stop_unless_said_since(&self, id: Uuid, seq: i64) -> Result<bool> {
        let mut rows = self.rows.lock();
        let said = rows.inbox.values().any(|n| {
            n.notice.conversation == id
                && n.notice.kind == NoticeKind::Person
                && n.state == NoticeState::Pending
                && !n.left()
                && n.seq > seq
        });
        let c = rows.conversation(id)?;
        let stopped = c.pause.as_ref().is_some_and(|p| p.why == PauseWhy::Stop);
        if said && !stopped {
            return Ok(false);
        }
        pause(c, PauseWhy::Stop, None);
        Ok(true)
    }

    async fn stop_helper(&self, id: Uuid, starts: i64) -> Result<bool> {
        let mut rows = self.rows.lock();
        let c = rows.conversation(id)?;
        let at_work = c
            .child
            .as_ref()
            .is_some_and(|k| k.helper && k.starts == starts && k.state == ChannelState::Open);
        if at_work {
            pause(c, PauseWhy::Stop, None);
        }
        Ok(at_work)
    }

    async fn resume(&self, id: Uuid, whys: &[PauseWhy]) -> Result<Option<Pause>> {
        self.rows.lock().resumed(id, whys)
    }

    async fn lapsed(&self) -> Result<Vec<Conversation>> {
        let now = Utc::now();
        let until = |c: &Conversation| c.pause.as_ref().and_then(|p| p.until);
        let mut lapsed = self
            .rows
            .lock()
            .sorted(|c| until(c).is_some_and(|until| until <= now));
        lapsed.sort_by_key(|c| (until(c), c.id));
        Ok(lapsed)
    }

    async fn go_on(&self, id: Uuid, until: Option<DateTime<Utc>>) -> Result<()> {
        self.rows.lock().conversation(id)?.go_on_until = until;
        Ok(())
    }

    async fn set_reseed(&self, id: Uuid, owed: bool) -> Result<()> {
        self.rows.lock().conversation(id)?.reseed = owed;
        Ok(())
    }

    async fn mark_imported(&self, id: Uuid) -> Result<bool> {
        let mut rows = self.rows.lock();
        let conversation = rows.conversation(id)?;
        let first = conversation.imported_at.is_none();
        if first {
            conversation.imported_at = Some(Utc::now());
        }
        Ok(first)
    }

    async fn switch_on(&self, main: &Conversation) -> Result<Option<Vec<Uuid>>> {
        const OFF: PauseWhy = PauseWhy::Config;
        let mut rows = self.rows.lock();
        let now = rows.conversation(main.id)?;
        if main.handed_back_since(now) {
            return Ok(None);
        }
        let mut lifted = Vec::new();
        if now.pause.as_ref().is_some_and(|p| p.why == OFF) {
            lifted.push(main.id);
        }
        lifted.extend(rows.children_paused(main.id, |why| why == Some(OFF)));
        for id in &lifted {
            rows.resumed(*id, &[OFF])?;
        }
        Ok(Some(lifted))
    }

    async fn switch_off(&self, main: &Conversation, aside: Option<&str>) -> Result<()> {
        const OFF: PauseWhy = PauseWhy::Config;
        let pauses = |why| OFF.over(why) == Pausing::Paused;
        let mut rows = self.rows.lock();
        let now = rows.conversation(main.id)?.clone();
        if now.imported_at.is_some() || pauses(now.pause.as_ref().map(|p| p.why)) {
            let c = rows.conversation(main.id)?;
            pause(c, OFF, None);
            c.imported_at = None;
        }
        for child in rows.children_paused(main.id, pauses) {
            pause(rows.conversation(child)?, OFF, None);
        }
        match aside {
            Some(scope) if now.key == main.key => rows.rescoped(main.id, scope),
            _ => Ok(()),
        }
    }

    #[cfg(test)]
    async fn owe_import(&self, id: Uuid) -> Result<()> {
        self.rows.lock().conversation(id)?.imported_at = None;
        Ok(())
    }

    #[cfg(test)]
    async fn rescope(&self, id: Uuid, scope: &str) -> Result<()> {
        self.rows.lock().rescoped(id, scope)
    }

    async fn failed(&self, id: Uuid, error: &str) -> Result<i32> {
        let mut rows = self.rows.lock();
        let conversation = rows.conversation(id)?;
        conversation.failures += 1;
        conversation.last_failure = Some(error.into());
        Ok(conversation.failures)
    }

    async fn succeeded(&self, id: Uuid) -> Result<i32> {
        let mut rows = self.rows.lock();
        let conversation = rows.conversation(id)?;
        conversation.last_failure = None;
        Ok(std::mem::take(&mut conversation.failures))
    }

    async fn stop_person(&self, person: &str, stopped: bool) -> Result<Vec<Conversation>> {
        let mut rows = self.rows.lock();
        match stopped {
            true => {
                rows.stops.entry(person.into()).or_insert_with(Utc::now);
            }
            false => {
                rows.stops.remove(person);
            }
        }
        Ok(rows.stop_kept(person))
    }

    async fn person_stopped(&self, person: &str) -> Result<Option<DateTime<Utc>>> {
        Ok(self.rows.lock().stops.get(person).copied())
    }

    async fn people(&self) -> Result<Vec<(String, u64)>> {
        let mut people = BTreeMap::<String, u64>::new();
        for c in self.rows.lock().conversations.values() {
            if c.child.is_none() {
                *people.entry(c.key.person.clone()).or_default() += 1;
            }
        }
        Ok(people.into_iter().collect())
    }

    async fn forget_person(&self, person: &str) -> Result<u64> {
        let mut rows = self.rows.lock();
        let theirs: Vec<Uuid> = rows
            .conversations
            .values()
            .filter(|c| c.key.person == person)
            .map(|c| c.id)
            .collect();
        theirs.iter().for_each(|id| rows.drop_conversation(*id));
        rows.stops.remove(person);
        Ok(count(theirs.len()))
    }

    async fn reassign_person(&self, from: &str, to: &str, tag: &str) -> Result<u64> {
        if from == to {
            return Ok(0);
        }
        let mut rows = self.rows.lock();
        let theirs: Vec<Conversation> = rows
            .conversations
            .values()
            .filter(|c| c.key.person == from)
            .cloned()
            .collect();
        let taken: HashSet<Uuid> = theirs
            .iter()
            .filter(|c| {
                c.child.is_none()
                    && rows
                        .of(&BossKey {
                            person: to.into(),
                            ..c.key.clone()
                        })
                        .is_some()
            })
            .map(|c| c.id)
            .collect();
        for c in &theirs {
            let mut key = c.key.clone();
            key.person = to.into();
            if taken.contains(&c.root()) {
                let family = c.key.family();
                key.scope = format!(
                    "{}{}",
                    reassigned_channel(family, tag),
                    &c.key.scope[family.len()..]
                );
            }
            rows.conversation(c.id)?.key = key;
        }
        rows.stops.remove(from);
        rows.stop_kept(to);
        Ok(count(theirs.len()))
    }

    async fn record(&self, notice: &NewNotice) -> Result<Option<i64>> {
        self.recordable()?;
        #[cfg(test)]
        if let Some(how) = self.unanswered(&notice.dedupe) {
            if how != Unanswered::Lost {
                self.rows.lock().record(notice)?;
            }
            return Err(eyre!("no reply came"));
        }
        self.rows.lock().record(notice)
    }

    async fn record_unless(
        &self,
        notice: &NewNotice,
        prefix: &str,
        same: &SameEvent<'_>,
    ) -> Result<Option<i64>> {
        let mut rows = self.rows.lock();
        let kept = rows
            .notices(notice.conversation)
            .any(|n| n.notice.dedupe.starts_with(prefix) && same(&n.notice.dedupe));
        match kept {
            true => Ok(None),
            false => rows.record(notice),
        }
    }

    async fn noticed(&self, conversation: Uuid, dedupe: &str) -> Result<Option<Notice>> {
        #[cfg(test)]
        if self.unanswered(dedupe) == Some(Unanswered::KeptUnread) {
            return Err(eyre!("the store can't be read"));
        }
        Ok(self
            .rows
            .lock()
            .inbox
            .values()
            .find(|n| n.notice.conversation == conversation && n.notice.dedupe == dedupe)
            .cloned())
    }

    async fn words_known(&self, agent: &str, person: &str, id: &str) -> Result<Vec<Notice>> {
        let rows = self.rows.lock();
        let theirs = |c: &Uuid| {
            let c = rows.conversations.get(c);
            c.is_some_and(|c| c.key.agent == agent && c.key.person == person)
        };
        let known = |dedupe: &str| {
            let before = dedupe.strip_suffix(id);
            before.is_some_and(|before| before.is_empty() || before.ends_with(':'))
        };
        Ok(rows
            .inbox
            .values()
            .filter(|n| known(&n.notice.dedupe) && persons_words(&n.notice))
            .filter(|n| theirs(&n.notice.conversation))
            .cloned()
            .collect())
    }

    async fn noticed_beside(&self, main: Uuid, dedupe: &str) -> Result<Option<Uuid>> {
        let rows = self.rows.lock();
        Ok(rows
            .inbox
            .values()
            .filter(|n| n.notice.dedupe == dedupe)
            .map(|n| n.notice.conversation)
            .find(|c| {
                rows.conversations
                    .get(c)
                    .and_then(|c| c.child.as_ref())
                    .is_some_and(|k| k.parent == main)
            }))
    }

    async fn record_open(&self, notice: &NewNotice) -> Result<Option<bool>> {
        self.recordable()?;
        let mut rows = self.rows.lock();
        let open = rows
            .conversations
            .get(&notice.conversation)
            .and_then(|c| c.child.as_ref())
            .is_some_and(|k| k.helper && k.state == ChannelState::Open);
        match open && !rows.heard_beside(notice.conversation, &[notice]) {
            true => Ok(Some(rows.record(notice)?.is_some())),
            false => Ok(None),
        }
    }

    async fn pending_of(
        &self,
        conversation: Uuid,
        kinds: Option<&[NoticeKind]>,
        limit: usize,
    ) -> Result<Vec<Notice>> {
        Ok(self
            .rows
            .lock()
            .inbox
            .values()
            .filter(|n| n.notice.conversation == conversation && n.state == NoticeState::Pending)
            .filter(|n| !n.left())
            .filter(|n| kinds.is_none_or(|kinds| kinds.contains(&n.notice.kind)))
            .take(limit)
            .cloned()
            .collect())
    }

    async fn pending_heard(
        &self,
        conversation: Uuid,
        heard: crate::boss::inbox::Heard,
        limit: usize,
    ) -> Result<Vec<Notice>> {
        Ok(self
            .rows
            .lock()
            .inbox
            .values()
            .filter(|n| n.notice.conversation == conversation && n.state == NoticeState::Pending)
            .filter(|n| !n.left())
            .filter(|n| heard.of(&n.notice))
            .take(limit)
            .cloned()
            .collect())
    }

    async fn hand_to_watch(&self, main: Uuid, watch: Uuid) -> Result<u64> {
        use crate::boss::inbox::{lane_of, Lane};
        let mut rows = self.rows.lock();
        rows.conversation(watch)?;
        let there: HashSet<String> = rows
            .notices(watch)
            .map(|n| n.notice.dedupe.clone())
            .collect();
        let own = crate::boss::channels::about(watch);
        let now = Utc::now();
        let mut handed = 0;
        for n in rows
            .notices(main)
            .filter(|n| n.state == NoticeState::Pending && lane_of(&n.notice) == Lane::Watch)
        {
            if n.notice.about.as_deref() == Some(own.as_str()) || there.contains(&n.notice.dedupe) {
                n.state = NoticeState::Done;
                n.done_at = Some(now);
            } else {
                n.notice.conversation = watch;
                handed += 1;
            }
        }
        Ok(handed)
    }

    async fn give(&self, conversation: Uuid, seqs: &[i64], turn: &str) -> Result<Vec<i64>> {
        let now = Utc::now();
        Ok(self
            .rows
            .lock()
            .notices(conversation)
            .filter(|n| n.state == NoticeState::Pending && !n.left() && seqs.contains(&n.seq))
            .map(|n| {
                n.state = NoticeState::Given;
                n.given_turn = Some(turn.into());
                n.given_at = Some(now);
                n.gives += 1;
                n.seq
            })
            .collect())
    }

    async fn given(&self, conversation: Uuid, turn: &str) -> Result<Vec<Notice>> {
        Ok(self
            .rows
            .lock()
            .inbox
            .values()
            .filter(|n| {
                n.notice.conversation == conversation
                    && n.given_turn
                        .as_deref()
                        .is_some_and(|given| given_to_turn(given, turn))
            })
            .cloned()
            .collect())
    }

    async fn take_back(&self, conversation: Uuid, dedupe: &str, note: &str) -> Result<bool> {
        let mut rows = self.rows.lock();
        let pending = rows
            .notices(conversation)
            .find(|n| n.notice.dedupe == dedupe && n.state == NoticeState::Pending);
        Ok(pending
            .map(|n| {
                n.state = NoticeState::Done;
                n.done_at = Some(Utc::now());
                n.note = Some(note.into());
            })
            .is_some())
    }

    async fn phones_in(&self, conversation: Uuid) -> Result<Vec<Uuid>> {
        let mut rows = self.rows.lock();
        let running: HashSet<String> = rows
            .notices(conversation)
            .filter(|n| n.state == NoticeState::Given)
            .filter_map(|n| n.given_turn.clone())
            .collect();
        let phones: HashSet<Uuid> = rows
            .notices(conversation)
            .filter(|n| n.given_turn.as_ref().is_some_and(|t| running.contains(t)))
            .filter_map(|n| n.phone)
            .collect();
        Ok(phones.into_iter().collect())
    }

    async fn settle(&self, conversation: Uuid, turn: &str) -> Result<u64> {
        #[cfg(test)]
        spend(&self.unsettled)?;
        let now = Utc::now();
        Ok(count(
            self.rows
                .lock()
                .notices(conversation)
                .filter(|n| n.state == NoticeState::Given && n.given_turn.as_deref() == Some(turn))
                .map(|n| {
                    n.state = NoticeState::Done;
                    n.done_at = Some(now);
                })
                .count(),
        ))
    }

    async fn regive(&self, conversation: Uuid, from: &str, to: &str) -> Result<u64> {
        let mut words = 0;
        for n in self.rows.lock().notices(conversation).filter(|n| {
            n.state == NoticeState::Done
                && n.given_turn
                    .as_deref()
                    .is_some_and(|given| crate::boss::newer_word::given_to_turn(given, from))
        }) {
            n.given_turn = Some(to.into());
            if n.notice.kind == NoticeKind::Person {
                n.state = NoticeState::Given;
                n.done_at = None;
                words += 1;
            }
        }
        Ok(words)
    }

    async fn release(&self, conversation: Uuid, turn: Option<&str>) -> Result<u64> {
        let mut rows = self.rows.lock();
        let held: HashSet<String> = rows
            .notices(conversation)
            .filter(|n| {
                n.state == NoticeState::Given
                    && turn.is_none_or(|turn| n.given_turn.as_deref() == Some(turn))
            })
            .filter_map(|n| n.given_turn.clone())
            .collect();
        Ok(count(
            rows.notices(conversation)
                .filter(|n| {
                    n.given_turn.as_ref().is_some_and(|given| {
                        held.contains(given)
                            && (n.state == NoticeState::Given
                                || given.ends_with(crate::boss::newer_word::ANSWERING))
                    })
                })
                .map(|n| {
                    n.state = NoticeState::Pending;
                    n.given_turn = None;
                    n.given_at = None;
                    n.done_at = None;
                })
                .count(),
        ))
    }

    async fn withdraw(&self, conversation: Uuid, turn: &str) -> Result<u64> {
        Ok(count(
            self.rows
                .lock()
                .notices(conversation)
                .filter(|n| n.state == NoticeState::Given && n.given_turn.as_deref() == Some(turn))
                .map(|n| {
                    n.state = NoticeState::Pending;
                    n.given_turn = None;
                    n.given_at = None;
                    n.gives = (n.gives - 1).max(0);
                })
                .count(),
        ))
    }

    async fn heard(&self, conversation: Uuid, turn: &str) -> Result<bool> {
        let rows = self.rows.lock();
        let all = || {
            rows.inbox
                .values()
                .filter(|n| n.notice.conversation == conversation)
        };
        let alone = |words: &Notice| {
            let since = |at: Option<DateTime<Utc>>| at.is_some_and(|at| at >= words.recorded_at);
            words.gives <= 1
                || !all().any(|n| {
                    n.notice.kind != NoticeKind::Person
                        && ((n.state == NoticeState::Pending && n.gives > 0)
                            || (n.gives > 1 && since(n.given_at))
                            || (n.gives > 0 && n.given_at.is_none() && since(n.done_at)))
                })
        };
        let mut given = all()
            .filter(|n| {
                n.given_turn
                    .as_deref()
                    .is_some_and(|given| crate::boss::newer_word::given_to_turn(given, turn))
            })
            .peekable();
        Ok(
            given.peek().is_some()
                && given.all(|n| n.notice.kind == NoticeKind::Person && alone(n)),
        )
    }

    async fn person_words(&self, conversation: Uuid, since: DateTime<Utc>) -> Result<Vec<Notice>> {
        #[cfg(test)]
        {
            if self.words_unread.load(std::sync::atomic::Ordering::SeqCst) {
                eyre::bail!("the person's words can't be read");
            }
        }
        Ok(self
            .rows
            .lock()
            .inbox
            .values()
            .filter(|n| {
                n.notice.conversation == conversation
                    && matches!(
                        n.notice.kind,
                        NoticeKind::Person | NoticeKind::PersonElsewhere
                    )
                    && ((n.state == NoticeState::Pending && !n.left())
                        || n.given_at.is_some_and(|at| at > since))
            })
            .cloned()
            .collect())
    }

    async fn waiting(&self, age: Duration) -> Result<Vec<Conversation>> {
        let before = Utc::now() - chrono::Duration::from_std(age)?;
        let rows = self.rows.lock();
        Ok(rows.sorted(|c| {
            c.pause.is_none()
                && rows.inbox.values().any(|n| {
                    n.notice.conversation == c.id
                        && match n.state {
                            NoticeState::Pending => {
                                n.recorded_at < before
                                    && !n.left()
                                    && crate::boss::channels::wakes(&n.notice)
                            }
                            NoticeState::Given => n.given_at.is_some_and(|at| at < before),
                            NoticeState::Done => false,
                        }
                })
        }))
    }

    async fn open_asks(&self, conversation: Uuid, limit: usize) -> Result<Vec<Notice>> {
        Ok(self
            .rows
            .lock()
            .notices(conversation)
            .filter(|n| n.notice.kind == NoticeKind::Asked && n.waited_at.is_none())
            .take(limit)
            .map(|n| n.clone())
            .collect())
    }

    async fn unfinished_asks(&self, conversation: Uuid) -> Result<Vec<Notice>> {
        Ok(self
            .rows
            .lock()
            .notices(conversation)
            .filter(|n| {
                n.notice.kind == NoticeKind::Asked
                    && (n.waited_at.is_none() || n.state != NoticeState::Done)
            })
            .map(|n| n.clone())
            .collect())
    }

    async fn claim_ask(
        &self,
        conversation: Uuid,
        seq: i64,
        lapsed_before: DateTime<Utc>,
    ) -> Result<bool> {
        let now = Utc::now();
        Ok(self
            .rows
            .lock()
            .notices(conversation)
            .find(|n| {
                n.seq == seq
                    && n.notice.kind == NoticeKind::Asked
                    && n.waited_at.is_none()
                    && n.wait_claimed_at.is_none_or(|at| at < lapsed_before)
            })
            .map(|n| n.wait_claimed_at = Some(now))
            .is_some())
    }

    async fn mark_waited(&self, conversation: Uuid, seq: i64) -> Result<bool> {
        let now = Utc::now();
        Ok(self
            .rows
            .lock()
            .notices(conversation)
            .find(|n| n.seq == seq && n.notice.kind == NoticeKind::Asked && n.waited_at.is_none())
            .map(|n| n.waited_at = Some(now))
            .is_some())
    }

    async fn tally(&self, conversation: Uuid) -> Result<Tally> {
        let rows = self.rows.lock();
        let notices = |state: NoticeState, counted: fn(&Notice) -> bool| {
            count(
                rows.inbox
                    .values()
                    .filter(|n| {
                        n.notice.conversation == conversation && n.state == state && counted(n)
                    })
                    .count(),
            )
        };
        Ok(Tally {
            pending: notices(NoticeState::Pending, |n| {
                !n.left() && crate::boss::channels::wakes(&n.notice)
            }),
            given: notices(NoticeState::Given, |_| true),
            open_work: count(
                rows.items
                    .values()
                    .filter(|i| i.conversation == conversation && i.state.is_open())
                    .count(),
            ),
            open_watches: count(rows.open_watches(conversation).len()),
        })
    }

    async fn hand_back(&self, conversation: Uuid, note: &str) -> Result<u64> {
        let now = Utc::now();
        Ok(count(
            self.rows
                .lock()
                .notices(conversation)
                .filter(|n| n.state != NoticeState::Done)
                .map(|n| {
                    n.state = NoticeState::Done;
                    n.done_at = Some(now);
                    n.note = Some(note.into());
                })
                .count(),
        ))
    }

    async fn leave(&self, conversation: Uuid, note: &str) -> Result<()> {
        let now = Utc::now();
        let mut rows = self.rows.lock();
        let open = rows.notices(conversation);
        for n in open.filter(|n| n.state != NoticeState::Done && !n.left()) {
            if persons_words(&n.notice) {
                n.note = Some(LEFT.into());
            } else {
                n.state = NoticeState::Done;
                n.done_at = Some(now);
                n.note = Some(note.into());
            }
        }
        Ok(())
    }

    async fn mark_left(&self, seq: i64) -> Result<bool> {
        let mut rows = self.rows.lock();
        let ungiven = rows
            .inbox
            .get_mut(&seq)
            .filter(|n| n.state == NoticeState::Pending && n.gives == 0);
        Ok(ungiven.map(|n| n.note = Some(LEFT.into())).is_some())
    }

    async fn words_left(&self, main: Uuid) -> Result<Vec<Notice>> {
        let rows = self.rows.lock();
        let family = |c: &Uuid| {
            let c = rows.conversations.get(c);
            c.is_some_and(|c| c.root() == main)
        };
        Ok(rows
            .inbox
            .values()
            .filter(|n| n.left() && family(&n.notice.conversation))
            .cloned()
            .collect())
    }

    async fn close_words(&self, seq: i64, note: &str) -> Result<bool> {
        let mut rows = self.rows.lock();
        let open = rows
            .inbox
            .get_mut(&seq)
            .filter(|n| n.state != NoticeState::Done);
        Ok(open
            .map(|n| {
                n.state = NoticeState::Done;
                n.done_at = Some(Utc::now());
                n.note = Some(note.into());
                n.given_turn = None;
            })
            .is_some())
    }

    async fn close_unheard(&self, main: Uuid, seqs: &[i64], note: &str) -> Result<()> {
        let now = Utc::now();
        let mut rows = self.rows.lock();
        let (mut unheard, mut dropped) = (Vec::new(), Vec::new());
        for seq in seqs {
            let open = rows.inbox.get_mut(seq);
            let Some(n) = open.filter(|n| n.state != NoticeState::Done) else {
                continue;
            };
            n.state = NoticeState::Done;
            n.done_at = Some(now);
            n.note = Some(note.into());
            n.given_turn = None;
            if n.gives == 0 {
                unheard.extend(asks::ask_of_words(&n.notice));
                dropped.extend(asks::dropped(main, &n.notice, note, now));
            }
        }
        for ask in dropped {
            let there = rows.items.values().any(|i| {
                i.id == ask.id || (i.conversation == ask.conversation && i.source == ask.source)
            });
            if !there {
                rows.items.insert(ask.id, ask);
            }
        }
        for of in unheard {
            let items = &rows.items;
            let drops = items
                .get(&of.id)
                .is_some_and(|ask| of.untouched(ask, items.values()));
            if let Some(ask) = rows.items.get_mut(&of.id).filter(|_| drops) {
                ask.state = ItemState::Dropped;
                ask.evidence = Some(note.into());
                ask.carry_at = None;
                ask.updated_at = now;
            }
        }
        Ok(())
    }

    async fn prune(&self, before: DateTime<Utc>) -> Result<u64> {
        let mut rows = self.rows.lock();
        let had = rows.inbox.len() + rows.watches.len() + rows.roundups.len() + rows.held.len();
        rows.inbox.retain(|_, n| {
            !(n.state == NoticeState::Done && n.done_at.is_some_and(|at| at < before))
        });
        rows.watches
            .retain(|_, w| w.ended_at.is_none_or(|at| at >= before));
        rows.roundups.retain(|_, r| {
            !(matches!(r.state, RoundupState::Told | RoundupState::Skipped) && r.due_at < before)
        });
        let roundups: HashSet<Uuid> = rows.roundups.keys().copied().collect();
        rows.held.retain(|_, h| {
            h.roundup.is_none_or(|r| roundups.contains(&r))
                && h.settled_at.is_none_or(|at| at >= before)
        });
        let now = Utc::now();
        let Rows {
            charges,
            items,
            seen,
            ..
        } = &mut *rows;
        let charged = charges.len();
        charges.retain(|session, c| {
            let running = seen
                .iter()
                .any(|((s, _), until)| *until >= now && s.to_string() == *session);
            let holding = items.values().any(|i| {
                i.conversation == c.root
                    && i.state.is_open()
                    && matches!(i.holder, Holder::Session(s) if s.to_string() == *session)
            });
            c.since >= before || running || holding
        });
        let pruned = charged - charges.len();
        let left = rows.inbox.len() + rows.watches.len() + rows.roundups.len() + rows.held.len();
        let lines = rows.slack_line.len();
        rows.slack_line.retain(|_, (l, _)| l.taken_in_at >= before);
        let lines = lines - rows.slack_line.len();
        let digests = rows.digests.len();
        rows.digests
            .retain(|_, d| d.awaited() || d.recorded_at >= before);
        let digests = digests - rows.digests.len();
        let kept: HashSet<Uuid> = rows.digests.keys().copied().collect();
        for n in rows.inbox.values_mut() {
            n.notice.digest = n.notice.digest.filter(|d| kept.contains(d));
        }
        let checked = rows.asks_checked.len();
        rows.asks_checked.retain(|_, at| *at >= before);
        let checked = checked - rows.asks_checked.len();
        Ok(count(had - left + pruned + lines + digests + checked))
    }

    async fn record_digest(&self, digest: &NewDigest) -> Result<bool> {
        let mut rows = self.rows.lock();
        let there = rows.digests.contains_key(&digest.id)
            || rows
                .digests
                .values()
                .any(|d| d.turn.session == digest.session && d.turn.ended_at == digest.ended_at);
        if there {
            return Ok(false);
        }
        rows.digests.insert(
            digest.id,
            TurnDigest {
                turn: digest.clone(),
                reply_chars: i32::try_from(digest.reply.chars().count()).unwrap_or(i32::MAX),
                digest: None,
                state: DigestState::Pending,
                claimed_at: None,
                attempts: 0,
                recorded_at: Utc::now(),
            },
        );
        Ok(true)
    }

    async fn digests(&self, ids: &[Uuid]) -> Result<Vec<TurnDigest>> {
        let rows = self.rows.lock();
        Ok(ids
            .iter()
            .filter_map(|id| rows.digests.get(id))
            .cloned()
            .collect())
    }

    async fn digests_of(&self, session: Uuid, limit: usize) -> Result<Vec<TurnDigest>> {
        let mut of: Vec<TurnDigest> = self
            .rows
            .lock()
            .digests
            .values()
            .filter(|d| d.turn.session == session)
            .cloned()
            .collect();
        of.sort_by(|a, b| b.turn.ended_at.cmp(&a.turn.ended_at));
        of.truncate(limit);
        Ok(of)
    }

    async fn latest_digests(&self, sessions: &[Uuid]) -> Result<Vec<TurnDigest>> {
        let rows = self.rows.lock();
        Ok(sessions
            .iter()
            .collect::<HashSet<_>>()
            .into_iter()
            .filter_map(|s| {
                rows.digests
                    .values()
                    .filter(|d| d.turn.session == *s)
                    .max_by_key(|d| d.turn.ended_at)
                    .cloned()
            })
            .collect())
    }

    async fn heard_digests(
        &self,
        conversation: Uuid,
        since: DateTime<Utc>,
    ) -> Result<Vec<TurnDigest>> {
        let rows = self.rows.lock();
        let heard: HashSet<Uuid> = rows
            .inbox
            .values()
            .filter(|n| n.notice.conversation == conversation && n.recorded_at > since)
            .filter_map(|n| n.notice.digest)
            .collect();
        let newest = rows
            .digests
            .values()
            .filter(|d| heard.contains(&d.turn.id) && d.turn.ended_at > since)
            .fold(
                HashMap::new(),
                |mut newest: HashMap<Uuid, &TurnDigest>, d| {
                    let kept = newest.entry(d.turn.session).or_insert(d);
                    if d.turn.ended_at > kept.turn.ended_at {
                        *kept = d;
                    }
                    newest
                },
            );
        Ok(newest.into_values().cloned().collect())
    }

    async fn claim_digests(&self, limit: usize, stale: Duration) -> Result<Vec<TurnDigest>> {
        let now = Utc::now();
        let lapsed = now - chrono::Duration::from_std(stale)?;
        let mut rows = self.rows.lock();
        let mut owed: Vec<&mut TurnDigest> = rows
            .digests
            .values_mut()
            .filter(|d| match d.state {
                DigestState::Pending => true,
                DigestState::Digesting => d.claimed_at.is_some_and(|at| at < lapsed),
                DigestState::Ready | DigestState::Plain => false,
            })
            .collect();
        owed.sort_by_key(|d| d.recorded_at);
        Ok(owed
            .into_iter()
            .take(limit)
            .map(|d| {
                d.state = DigestState::Digesting;
                d.claimed_at = Some(now);
                d.attempts += 1;
                d.clone()
            })
            .collect())
    }

    async fn finish_digest(
        &self,
        id: Uuid,
        claimed_at: DateTime<Utc>,
        card: Option<&Digest>,
    ) -> Result<Option<DigestState>> {
        let mut rows = self.rows.lock();
        let Some(d) = rows
            .digests
            .get_mut(&id)
            .filter(|d| d.state == DigestState::Digesting && d.claimed_at == Some(claimed_at))
        else {
            return Ok(None);
        };
        d.state = match card {
            Some(_) => DigestState::Ready,
            None if d.attempts >= DIGEST_ATTEMPTS => DigestState::Plain,
            None => DigestState::Pending,
        };
        d.digest = card.cloned();
        d.claimed_at = None;
        Ok(Some(d.state))
    }

    async fn digest_notices(&self, id: Uuid) -> Result<Vec<Notice>> {
        Ok(self
            .rows
            .lock()
            .inbox
            .values()
            .filter(|n| n.notice.digest == Some(id))
            .cloned()
            .collect())
    }

    async fn seen_running(&self, sessions: &[Uuid], holder: &str, holds: Duration) -> Result<()> {
        let now = Utc::now();
        let until = now + chrono::Duration::from_std(holds)?;
        let mut rows = self.rows.lock();
        rows.seen
            .retain(|(s, by), at| *at >= now && (by != holder || sessions.contains(s)));
        rows.seen
            .extend(sessions.iter().map(|s| ((*s, holder.to_string()), until)));
        Ok(())
    }

    async fn running(&self) -> Result<HashSet<Uuid>> {
        let now = Utc::now();
        Ok(self
            .rows
            .lock()
            .seen
            .iter()
            .filter(|(_, at)| **at >= now)
            .map(|((s, _), _)| *s)
            .collect())
    }

    async fn open_watch(&self, watch: &Watch, max_open: usize) -> Result<Opened> {
        let mut rows = self.rows.lock();
        rows.conversation(watch.conversation)?;
        if let Some(there) = rows.watches.get(&watch.id) {
            return owned_by(there.clone(), watch.conversation, |w| w.conversation)
                .map(Opened::Exists);
        }
        let open = rows.open_watches(watch.conversation);
        if let Some(same) = open.iter().find(|o| o.same_wait(watch)) {
            return Ok(Opened::Exists(same.clone()));
        }
        if open.len() >= max_open {
            return Ok(Opened::Full(open));
        }
        rows.watches.insert(watch.id, watch.clone());
        Ok(Opened::New(watch.clone()))
    }

    async fn watches(&self, conversation: Uuid) -> Result<Vec<Watch>> {
        #[cfg(test)]
        {
            if self.unwatched.load(std::sync::atomic::Ordering::SeqCst) {
                eyre::bail!("the store can't be read");
            }
        }
        Ok(self.rows.lock().open_watches(conversation))
    }

    async fn take_due_watches(&self, lease: Duration, limit: usize) -> Result<Vec<Watch>> {
        let now = Utc::now();
        let until = after(lease)?;
        let mut rows = self.rows.lock();
        let mut due: Vec<&mut Watch> = rows
            .watches
            .values_mut()
            .filter(|w| w.ended_at.is_none() && w.next_poll_at <= now)
            .collect();
        due.sort_by_key(|w| (w.next_poll_at, w.id));
        let mut taken: Vec<Watch> = due
            .into_iter()
            .take(limit)
            .map(|w| {
                w.next_poll_at = until;
                w.clone()
            })
            .collect();
        taken.sort_by_key(|w| (w.created_at, w.id));
        Ok(taken)
    }

    async fn polled(&self, id: Uuid, failures: i32, after: Duration) -> Result<()> {
        let next_poll_at = self::after(after)?;
        if let Some(watch) = self
            .rows
            .lock()
            .watches
            .get_mut(&id)
            .filter(|w| w.ended_at.is_none())
        {
            watch.polled_at = Some(Utc::now());
            watch.failures = failures;
            watch.next_poll_at = next_poll_at;
        }
        Ok(())
    }

    async fn end_watch(
        &self,
        id: Uuid,
        outcome: &str,
        well: bool,
        notice: &NewNotice,
    ) -> Result<Option<i64>> {
        let mut rows = self.rows.lock();
        let Some(watch) = rows.watches.get(&id).filter(|w| w.ended_at.is_none()) else {
            return Ok(None);
        };
        if watch.conversation != notice.conversation {
            return Err(eyre!("watch {id}'s notice is for another conversation"));
        }
        let seq = rows.record_ended(notice, Some(well))?;
        if let Some(watch) = rows.watches.get_mut(&id) {
            watch.ended_at = Some(Utc::now());
            watch.outcome = Some(outcome.into());
        }
        Ok(seq)
    }

    async fn cancel_watch(&self, conversation: Uuid, id: Uuid, outcome: &str) -> Result<bool> {
        Ok(self
            .rows
            .lock()
            .watches
            .get_mut(&id)
            .filter(|w| w.conversation == conversation && w.ended_at.is_none())
            .map(|w| {
                w.ended_at = Some(Utc::now());
                w.outcome = Some(outcome.into());
            })
            .is_some())
    }

    async fn add_item(&self, item: &WorkItem) -> Result<WorkItem> {
        let mut rows = self.rows.lock();
        rows.conversation(item.conversation)?;
        let there = rows.items.get(&item.id).or_else(|| {
            item.source.as_ref().and_then(|source| {
                rows.items.values().find(|i| {
                    i.conversation == item.conversation && i.source.as_ref() == Some(source)
                })
            })
        });
        if let Some(there) = there {
            return owned_by(there.clone(), item.conversation, |i| i.conversation);
        }
        rows.parent_kept(item)?;
        let open = |by: &Uuid| !rows.conversations.get(by).is_some_and(is_ended);
        let added = WorkItem {
            held_by: item.parent.map_or(item.held_by.filter(open), |parent| {
                rows.items[&parent].held_by
            }),
            work: Vec::new(),
            work_rev: 0,
            ..item.clone()
        };
        rows.items.insert(item.id, added.clone());
        Ok(added)
    }

    async fn save_item(&self, item: &WorkItem) -> Result<Option<WorkItem>> {
        self.rows.lock().saved(item)
    }

    async fn save_taken(&self, item: &WorkItem) -> Result<Option<WorkItem>> {
        let mut rows = self.rows.lock();
        if rows.saved(item)?.is_none() {
            return Ok(None);
        }
        rows.handed(item.id, Some(item.held_by), item.conversation);
        Ok(rows.items.get(&item.id).cloned())
    }

    async fn name_item(
        &self,
        id: Uuid,
        conversation: Uuid,
        name: &str,
    ) -> Result<Option<WorkItem>> {
        let mut rows = self.rows.lock();
        Ok(rows
            .items
            .get_mut(&id)
            .filter(|i| i.conversation == conversation)
            .map(|kept| {
                kept.name = Some(name.to_string());
                kept.updated_at = Utc::now();
                kept.clone()
            }))
    }

    async fn forget_unheld(&self, id: Uuid) -> Result<bool> {
        let mut rows = self.rows.lock();
        let loose = rows.items.get(&id).is_some_and(|i| i.held_by.is_none())
            && !rows.items.values().any(|i| i.parent == Some(id))
            && !rows
                .conversations
                .values()
                .any(|c| c.child.as_ref().is_some_and(|k| k.item == Some(id)));
        if loose {
            rows.items.remove(&id);
        }
        Ok(loose)
    }

    async fn items(&self, conversation: Uuid, open_only: bool) -> Result<Vec<WorkItem>> {
        let mut items: Vec<WorkItem> = self
            .rows
            .lock()
            .items
            .values()
            .filter(|i| i.conversation == conversation && (!open_only || i.state.is_open()))
            .cloned()
            .collect();
        items.sort_by_key(|i| (i.position, i.created_at, i.id));
        Ok(items)
    }

    async fn item(&self, id: Uuid) -> Result<Option<WorkItem>> {
        #[cfg(test)]
        {
            if self.unread_items.load(std::sync::atomic::Ordering::SeqCst) {
                eyre::bail!("the store can't be read");
            }
        }
        Ok(self.rows.lock().items.get(&id).cloned())
    }

    async fn due_items(&self, limit: usize) -> Result<Vec<WorkItem>> {
        let now = Utc::now();
        let mut due: Vec<WorkItem> = self
            .rows
            .lock()
            .items
            .values()
            .filter(|i| i.due_by(now))
            .cloned()
            .collect();
        due.sort_by_key(|i| (i.due_at, i.id));
        due.truncate(limit);
        Ok(due)
    }

    async fn fire_due(
        &self,
        id: Uuid,
        due_at: DateTime<Utc>,
        notice: &NewNotice,
    ) -> Result<Option<i64>> {
        let mut rows = self.rows.lock();
        let Some(item) = rows.items.get(&id).filter(|i| {
            i.state.is_open()
                && i.due_at == Some(due_at)
                && i.due_told_at.is_none_or(|told| told < due_at)
        }) else {
            return Ok(None);
        };
        if item.acting() != notice.conversation {
            return Err(eyre!("work item {id}'s notice is for another conversation"));
        }
        let seq = rows.record(notice)?;
        if let Some(item) = rows.items.get_mut(&id) {
            item.due_told_at = Some(Utc::now().max(due_at));
        }
        Ok(seq)
    }

    async fn carry(&self, id: Uuid, was: Option<DateTime<Utc>>, at: DateTime<Utc>) -> Result<bool> {
        Ok(self
            .rows
            .lock()
            .items
            .get_mut(&id)
            .filter(|i| i.state.is_open() && i.carry_at == was)
            .map(|i| i.carry_at = Some(at))
            .is_some())
    }

    async fn rewait(&self, was: &WorkItem, to: &WorkWait) -> Result<bool> {
        Ok(self
            .rows
            .lock()
            .items
            .get_mut(&was.id)
            .filter(|i| {
                i.state.is_open()
                    && i.state == was.state
                    && i.holder == was.holder
                    && i.watch == was.watch
                    && i.work_rev == was.work_rev
                    && i.work_wait() == was.work_wait()
            })
            .map(|i| {
                *i = WorkItem {
                    updated_at: Utc::now(),
                    ..i.with_wait(to.clone())
                }
            })
            .is_some())
    }

    async fn close_item(&self, was: &WorkItem, evidence: &str, at: DateTime<Utc>) -> Result<bool> {
        Ok(self
            .rows
            .lock()
            .items
            .get_mut(&was.id)
            .filter(|i| {
                i.state.is_open()
                    && i.conversation == was.conversation
                    && i.held_by == was.held_by
                    && i.waits_on == was.waits_on
                    && i.work_rev == was.work_rev
            })
            .map(|i| {
                i.state = ItemState::Done;
                i.evidence = Some(evidence.into());
                i.done_at = Some(at);
                i.updated_at = Utc::now();
            })
            .is_some())
    }

    async fn leave_to_person(
        &self,
        id: Uuid,
        carry_at: DateTime<Utc>,
        waits_on: &str,
    ) -> Result<bool> {
        Ok(self
            .rows
            .lock()
            .items
            .get_mut(&id)
            .filter(|i| {
                i.state.is_open() && i.holder == Holder::Boss && i.carry_at == Some(carry_at)
            })
            .map(|item| {
                item.state = ItemState::Waiting;
                item.holder = Holder::Person;
                item.waits_on = Some(waits_on.into());
                item.carries = 0;
                item.carry_at = None;
                item.updated_at = Utc::now();
            })
            .is_some())
    }

    async fn replied(&self, ids: &[Uuid], at: DateTime<Utc>) -> Result<()> {
        let mut rows = self.rows.lock();
        rows.items
            .iter_mut()
            .filter(|(id, _)| ids.contains(id))
            .for_each(|(_, item)| item.replied_at = item.replied_at.max(Some(at)));
        Ok(())
    }

    async fn unreplied(&self, ids: &[Uuid]) -> Result<()> {
        let mut rows = self.rows.lock();
        rows.items
            .iter_mut()
            .filter(|(id, _)| ids.contains(id))
            .for_each(|(_, item)| item.replied_at = None);
        Ok(())
    }

    async fn carried_items(&self, limit: usize) -> Result<Vec<WorkItem>> {
        let now = Utc::now();
        let rows = self.rows.lock();
        let mut owed: Vec<WorkItem> = rows
            .items
            .values()
            .filter(|i| i.carry_at.is_some_and(|at| at <= now))
            .filter(|i| {
                rows.conversations
                    .get(&i.conversation)
                    .is_some_and(|c| c.pause.is_none())
            })
            .cloned()
            .collect();
        owed.sort_by_key(|i| (i.carry_at, i.id));
        owed.truncate(limit);
        Ok(owed)
    }

    async fn fire_carry(
        &self,
        id: Uuid,
        carry_at: DateTime<Utc>,
        notice: Option<&NewNotice>,
    ) -> Result<Option<i64>> {
        let mut rows = self.rows.lock();
        let Some(item) = rows.items.get(&id).filter(|i| i.carry_at == Some(carry_at)) else {
            return Ok(None);
        };
        let notice = notice.filter(|_| item.state.is_open());
        if notice.is_some_and(|n| n.conversation != item.acting()) {
            return Err(eyre!("work item {id}'s notice is for another conversation"));
        }
        let seq = notice.map(|n| rows.record(n)).transpose()?.flatten();
        if let Some(item) = rows.items.get_mut(&id) {
            item.carry_at = None;
            item.carries += i32::from(notice.is_some());
            if notice.is_some() {
                item.work.clear();
                item.work_rev += 1;
            }
        }
        Ok(seq)
    }

    async fn keep_transcript(&self, transcript: &Transcript) -> Result<bool> {
        let mut rows = self.rows.lock();
        rows.conversation(transcript.conversation)?;
        let key = (transcript.conversation, transcript.engine);
        if rows
            .transcripts
            .get(&key)
            .is_some_and(|kept| kept.turn > transcript.turn)
        {
            return Ok(false);
        }
        rows.transcripts.insert(
            key,
            Transcript {
                kept_at: Utc::now(),
                ..transcript.clone()
            },
        );
        Ok(true)
    }

    async fn transcript(&self, conversation: Uuid, engine: CliKind) -> Result<Option<Transcript>> {
        Ok(self
            .rows
            .lock()
            .transcripts
            .get(&(conversation, engine))
            .cloned())
    }

    async fn update_settings(&self, conversation: Uuid) -> Result<Option<UpdateSettings>> {
        Ok(self.rows.lock().update_settings.get(&conversation).cloned())
    }

    async fn set_update_settings(
        &self,
        conversation: Uuid,
        was: Option<&serde_json::Map<String, serde_json::Value>>,
        settings: &serde_json::Map<String, serde_json::Value>,
        by: SetBy,
    ) -> Result<Option<UpdateSettings>> {
        let mut rows = self.rows.lock();
        rows.conversation(conversation)?;
        if rows.update_settings.get(&conversation).map(|r| &r.settings) != was {
            return Ok(None);
        }
        let set = UpdateSettings {
            conversation,
            settings: settings.clone(),
            updated_at: Utc::now(),
            updated_by: by,
        };
        rows.update_settings.insert(conversation, set.clone());
        Ok(Some(set))
    }

    async fn drop_update_settings(&self, conversation: Uuid) -> Result<bool> {
        Ok(self
            .rows
            .lock()
            .update_settings
            .remove(&conversation)
            .is_some())
    }

    async fn owed(
        &self,
        what: &str,
        after: Option<Uuid>,
        limit: usize,
    ) -> Result<Vec<Conversation>> {
        let rows = self.rows.lock();
        let mut owed: Vec<Conversation> = rows
            .conversations
            .values()
            .filter(|c| {
                after.is_none_or(|after| c.id > after)
                    && rows.owed.contains(&(c.id, what.to_string()))
            })
            .cloned()
            .collect();
        owed.sort_by_key(|c| c.id);
        owed.truncate(limit);
        Ok(owed)
    }

    async fn pay(&self, what: &str, notice: &NewNotice) -> Result<bool> {
        let mut rows = self.rows.lock();
        let paid = rows.owed.remove(&(notice.conversation, what.to_string()));
        if paid {
            rows.record(notice)?;
        }
        Ok(paid)
    }

    async fn claim_owed(&self, conversation: Uuid, what: &str) -> Result<bool> {
        Ok(self
            .rows
            .lock()
            .owed
            .remove(&(conversation, what.to_string())))
    }

    async fn owe_again(&self, conversation: Uuid, what: &str) -> Result<()> {
        self.rows
            .lock()
            .owed
            .insert((conversation, what.to_string()));
        Ok(())
    }

    async fn check_ask(&self, matter: &str, within: Duration) -> Result<bool> {
        let mut rows = self.rows.lock();
        Ok(super::check_ask_in(
            &mut rows.asks_checked,
            matter,
            within,
            Utc::now(),
        ))
    }

    async fn hold(&self, held: &Held) -> Result<bool> {
        let mut rows = self.rows.lock();
        rows.conversation(held.conversation)?;
        let card_waits = held.kind == HeldKind::NeedsYou
            && held.about.is_some()
            && rows.held.values().any(|h| {
                h.conversation == held.conversation
                    && h.kind == HeldKind::NeedsYou
                    && h.about == held.about
                    && h.is_open()
            });
        match rows.held.get(&held.id) {
            Some(there) => owned_by(there, held.conversation, |h| h.conversation).map(|_| false),
            None if card_waits => Ok(false),
            None => {
                rows.held.insert(
                    held.id,
                    Held {
                        roundup: None,
                        settled_at: None,
                        ..held.clone()
                    },
                );
                Ok(true)
            }
        }
    }

    async fn was_held(&self, id: Uuid) -> Result<bool> {
        Ok(self.rows.lock().held.contains_key(&id))
    }

    async fn held(&self, conversation: Uuid) -> Result<Vec<Held>> {
        let mut open: Vec<Held> = self
            .rows
            .lock()
            .held
            .values()
            .filter(|h| h.conversation == conversation && h.is_open())
            .cloned()
            .collect();
        open.sort_by_key(|h| (h.at, h.id));
        Ok(open)
    }

    async fn settle_held(&self, conversation: Uuid, about: &str) -> Result<u64> {
        let now = Utc::now();
        let mut rows = self.rows.lock();
        let root = rows
            .conversations
            .get(&conversation)
            .map_or(conversation, Conversation::root);
        Ok(count(
            rows.held
                .values_mut()
                .filter(|h| {
                    h.conversation == root && h.is_open() && h.about.as_deref() == Some(about)
                })
                .map(|h| h.settled_at = Some(now))
                .count(),
        ))
    }

    async fn open_roundup(
        &self,
        conversation: Uuid,
        slot: &str,
        due_at: DateTime<Utc>,
        notice: Option<&NewNotice>,
    ) -> Result<bool> {
        let mut rows = self.rows.lock();
        rows.conversation(conversation)?;
        let theirs = |n: &NewNotice| {
            n.conversation == conversation
                || rows
                    .conversations
                    .get(&n.conversation)
                    .and_then(|c| c.child.as_ref())
                    .is_some_and(|c| c.parent == conversation)
        };
        if notice.is_some_and(|n| !theirs(n)) {
            return Err(eyre!("roundup {slot}'s notice is for another conversation"));
        }
        if rows.roundups.values().any(|r| {
            r.conversation == conversation
                && (r.slot == slot || matches!(r.state, RoundupState::Due | RoundupState::Posting))
        }) {
            return Ok(false);
        }
        if let Some(notice) = notice {
            rows.record(notice)?;
        }
        let id = Uuid::new_v4();
        rows.roundups.insert(
            id,
            RoundupSlot {
                id,
                conversation,
                slot: slot.into(),
                state: match notice {
                    Some(_) => RoundupState::Due,
                    None => RoundupState::Skipped,
                },
                due_at,
                claimed_at: None,
                told_at: None,
                row_id: None,
                by_boss: false,
            },
        );
        Ok(true)
    }

    async fn roundup_at(&self, conversation: Uuid, slot: &str) -> Result<Option<RoundupSlot>> {
        Ok(self
            .rows
            .lock()
            .roundups
            .values()
            .find(|r| r.conversation == conversation && r.slot == slot)
            .cloned())
    }

    async fn roundups(&self, conversation: Uuid, limit: usize) -> Result<Vec<RoundupSlot>> {
        let mut theirs: Vec<RoundupSlot> = self
            .rows
            .lock()
            .roundups
            .values()
            .filter(|r| r.conversation == conversation)
            .cloned()
            .collect();
        theirs.sort_by_key(|r| (std::cmp::Reverse(r.due_at), r.id));
        theirs.truncate(limit);
        Ok(theirs)
    }

    async fn owing_roundups(&self) -> Result<Vec<Conversation>> {
        let rows = self.rows.lock();
        Ok(rows.sorted(|c| {
            if c.child.is_some() {
                return false;
            }
            let last = rows
                .roundups
                .values()
                .filter(|r| r.conversation == c.id)
                .map(|r| r.due_at)
                .max();
            rows.held
                .values()
                .any(|h| h.conversation == c.id && h.is_open())
                || rows.inbox.values().any(|n| {
                    rows.in_family(c.id, n.notice.conversation)
                        && NoticeKind::ACTIVITY.contains(&n.notice.kind)
                        && last.is_none_or(|last| n.recorded_at > last)
                })
        }))
    }

    async fn activity(
        &self,
        conversation: Uuid,
        since: DateTime<Utc>,
        until: DateTime<Utc>,
    ) -> Result<Vec<Notice>> {
        let rows = self.rows.lock();
        Ok(rows
            .inbox
            .values()
            .filter(|n| {
                rows.in_family(conversation, n.notice.conversation)
                    && NoticeKind::ACTIVITY.contains(&n.notice.kind)
                    && n.recorded_at > since
                    && n.recorded_at <= until
            })
            .cloned()
            .collect())
    }

    async fn late_roundups(
        &self,
        due_before: DateTime<Utc>,
        lapsed_before: DateTime<Utc>,
    ) -> Result<Vec<Conversation>> {
        let rows = self.rows.lock();
        Ok(rows.sorted(|c| {
            rows.roundups
                .values()
                .any(|r| r.conversation == c.id && r.late(due_before, lapsed_before))
        }))
    }

    async fn claim_roundups(
        &self,
        conversations: &[Uuid],
        due_before: DateTime<Utc>,
        lapsed_before: DateTime<Utc>,
        limit: usize,
    ) -> Result<Vec<RoundupSlot>> {
        let now = Utc::now();
        let mut rows = self.rows.lock();
        let mut late: Vec<&mut RoundupSlot> = rows
            .roundups
            .values_mut()
            .filter(|r| {
                conversations.contains(&r.conversation) && r.late(due_before, lapsed_before)
            })
            .collect();
        late.sort_by_key(|r| (r.due_at, r.id));
        Ok(late
            .into_iter()
            .take(limit)
            .map(|r| {
                r.state = RoundupState::Posting;
                r.claimed_at = Some(now);
                r.by_boss = false;
                r.clone()
            })
            .collect())
    }

    async fn claim_roundup(&self, id: Uuid) -> Result<Option<DateTime<Utc>>> {
        let now = Utc::now();
        Ok(self
            .rows
            .lock()
            .roundups
            .get_mut(&id)
            .filter(|r| r.state == RoundupState::Due)
            .map(|r| {
                r.state = RoundupState::Posting;
                r.claimed_at = Some(now);
                r.by_boss = true;
                now
            }))
    }

    async fn release_roundup(&self, id: Uuid, claim: DateTime<Utc>) -> Result<bool> {
        Ok(self
            .rows
            .lock()
            .roundups
            .get_mut(&id)
            .filter(|r| r.state == RoundupState::Posting && r.claimed_at == Some(claim))
            .map(|r| {
                r.state = RoundupState::Due;
                r.claimed_at = None;
                r.by_boss = false;
            })
            .is_some())
    }

    async fn tell_roundup(
        &self,
        id: Uuid,
        claim: DateTime<Utc>,
        row_id: &str,
        folded: &[Uuid],
    ) -> Result<bool> {
        let now = Utc::now();
        let mut rows = self.rows.lock();
        let Some(told) = rows
            .roundups
            .get_mut(&id)
            .filter(|r| r.state == RoundupState::Posting && r.claimed_at == Some(claim))
        else {
            return Ok(false);
        };
        told.state = RoundupState::Told;
        told.told_at = Some(now);
        told.row_id = Some(row_id.into());
        let (conversation, dedupe) = (told.conversation, RoundupSlot::dedupe(&told.slot));
        rows.held
            .values_mut()
            .filter(|h| h.conversation == conversation && h.is_open() && folded.contains(&h.id))
            .for_each(|h| h.roundup = Some(id));
        let watch = rows
            .conversations
            .values()
            .find(|c| c.is_watch() && c.root() == conversation)
            .map(|c| c.id);
        rows.inbox
            .values_mut()
            .filter(|n| {
                n.notice.conversation == conversation || Some(n.notice.conversation) == watch
            })
            .filter(|n| n.state == NoticeState::Pending && n.notice.dedupe == dedupe)
            .for_each(|n| {
                n.state = NoticeState::Done;
                n.done_at = Some(now);
            });
        Ok(true)
    }

    async fn slack_thread(&self, conversation: Uuid) -> Result<Option<SlackThread>> {
        Ok(self.rows.lock().slack_threads.get(&conversation).cloned())
    }

    async fn slack_thread_at(
        &self,
        workspace: &str,
        channel: &str,
        ts: &str,
    ) -> Result<Option<SlackThread>> {
        Ok(self
            .rows
            .lock()
            .slack_threads
            .values()
            .find(|t| {
                t.workspace == workspace && t.channel == channel && t.ts.as_deref() == Some(ts)
            })
            .cloned())
    }

    async fn claim_slack_thread(
        &self,
        conversation: Uuid,
        workspace: &str,
        channel: &str,
        lapsed_before: DateTime<Utc>,
    ) -> Result<Option<DateTime<Utc>>> {
        let mut rows = self.rows.lock();
        rows.conversation(conversation)?;
        let free = rows
            .slack_threads
            .get(&conversation)
            .is_none_or(|t| t.ts.is_none() && t.claimed_at < lapsed_before);
        let claimed_at = Utc::now();
        Ok(free.then(|| {
            rows.slack_threads.insert(
                conversation,
                SlackThread {
                    conversation,
                    workspace: workspace.into(),
                    channel: channel.into(),
                    ts: None,
                    claimed_at,
                },
            );
            claimed_at
        }))
    }

    async fn open_slack_thread(
        &self,
        conversation: Uuid,
        claimed_at: DateTime<Utc>,
        ts: &str,
    ) -> Result<bool> {
        Ok(self
            .rows
            .lock()
            .slack_threads
            .get_mut(&conversation)
            .filter(|t| t.claimed_at == claimed_at && t.ts.is_none())
            .map(|t| t.ts = Some(ts.into()))
            .is_some())
    }

    async fn drop_slack_thread(&self, thread: &SlackThread) -> Result<bool> {
        let mut rows = self.rows.lock();
        let held = rows
            .slack_threads
            .get(&thread.conversation)
            .is_some_and(|t| t.claimed_at == thread.claimed_at && t.ts == thread.ts);
        if held {
            rows.slack_threads.remove(&thread.conversation);
        }
        Ok(held)
    }

    async fn put_line(&self, line: &NewSlackLine) -> Result<bool> {
        let mut rows = self.rows.lock();
        rows.conversation(line.conversation)?;
        if rows
            .slack_line
            .values()
            .any(|(l, _)| l.line.conversation == line.conversation && l.line.key == line.key)
        {
            return Ok(false);
        }
        rows.line += 1;
        let id = rows.line;
        let kept = SlackLine {
            id,
            line: line.clone(),
            missed: None,
            fetched: None,
            tries: 0,
            taken_in_at: Utc::now(),
            unfetched_since: None,
            holder: Uuid::nil(),
        };
        rows.slack_line.insert(id, (kept, None));
        Ok(true)
    }

    async fn take_line(
        &self,
        conversation: Uuid,
        holder: Uuid,
        lease: Duration,
    ) -> Result<Option<SlackLine>> {
        let (now, until) = (Utc::now(), after(lease)?);
        let mut rows = self.rows.lock();
        let mut waiting: Vec<_> = rows
            .slack_line
            .values_mut()
            .filter(|(l, _)| l.line.conversation == conversation)
            .collect();
        if waiting
            .iter()
            .any(|(_, until)| until.is_some_and(|u| u > now))
        {
            return Ok(None);
        }
        waiting.sort_by_key(|(l, _)| (l.line.said_at, l.id));
        Ok(waiting.into_iter().next().map(|(l, held)| {
            *held = Some(until);
            l.holder = holder;
            l.tries += 1;
            l.clone()
        }))
    }

    async fn renew_line(&self, id: i64, holder: Uuid, lease: Duration) -> Result<bool> {
        let (now, until) = (Utc::now(), after(lease)?);
        Ok(self
            .rows
            .lock()
            .claimed(id, holder)
            .filter(|(_, held)| held.is_some_and(|u| u > now))
            .map(|(_, held)| *held = Some(until))
            .is_some())
    }

    async fn fetching_line(&self, id: i64, holder: Uuid) -> Result<Option<i32>> {
        let mut rows = self.rows.lock();
        let Some((line, _)) = rows.claimed(id, holder) else {
            return Ok(None);
        };
        line.unfetched_since = None;
        let begun = rows.fetches.entry(id).or_default();
        *begun += 1;
        Ok(Some(*begun))
    }

    async fn note_line(
        &self,
        id: i64,
        holder: Uuid,
        missed: &[String],
        fetched: Option<&[SessionAttachment]>,
    ) -> Result<bool> {
        let mut rows = self.rows.lock();
        let Some((line, _)) = rows.claimed(id, holder) else {
            return Ok(false);
        };
        line.missed = Some(missed.to_vec());
        line.fetched = fetched.map(<[_]>::to_vec);
        Ok(true)
    }

    async fn leave_line(&self, id: i64, holder: Uuid, unreached: bool) -> Result<bool> {
        let mut rows = self.rows.lock();
        let Some((line, held)) = rows.claimed(id, holder) else {
            return Ok(false);
        };
        *held = None;
        line.tries -= 1;
        if unreached {
            line.unfetched_since.get_or_insert_with(Utc::now);
        } else if let Some(begun) = rows.fetches.get_mut(&id) {
            *begun = (*begun - 1).max(0);
        }
        Ok(true)
    }

    async fn drop_line(&self, id: i64, holder: Uuid) -> Result<bool> {
        let mut rows = self.rows.lock();
        let held = rows.claimed(id, holder).is_some();
        if held {
            rows.slack_line.remove(&id);
            rows.fetches.remove(&id);
        }
        Ok(held)
    }

    async fn line_waits(&self, conversation: Uuid) -> Result<Option<LineWaits>> {
        let now = Utc::now();
        let rows = self.rows.lock();
        Ok(rows
            .slack_line
            .values()
            .filter(|(l, _)| l.line.conversation == conversation)
            .map(|(l, until)| LineWaits {
                held: until.is_some_and(|u| u > now),
                since: l.taken_in_at,
            })
            .reduce(|a, b| LineWaits {
                held: a.held || b.held,
                since: a.since.min(b.since),
            }))
    }

    async fn lines_waiting(&self, before: DateTime<Utc>) -> Result<Vec<Uuid>> {
        let now = Utc::now();
        let rows = self.rows.lock();
        let held: HashSet<Uuid> = rows
            .slack_line
            .values()
            .filter(|(_, until)| until.is_some_and(|u| u > now))
            .map(|(l, _)| l.line.conversation)
            .collect();
        let waiting: HashSet<Uuid> = rows
            .slack_line
            .values()
            .filter(|(l, _)| l.taken_in_at < before)
            .map(|(l, _)| l.line.conversation)
            .filter(|c| !held.contains(c))
            .collect();
        Ok(waiting.into_iter().collect())
    }
}

/// A child of `parent` on its DM's row `anchor`, open: a thread until said.
fn opened(parent: Uuid, anchor: &str) -> Child {
    Child {
        parent,
        item: None,
        anchor: anchor.into(),
        state: ChannelState::Open,
        done_at: None,
        archived_at: None,
        watch: false,
        helper: false,
        starts: 0,
        retired_at: None,
        retired_item: None,
    }
}

/// The conversation `id` for `key`, just made, `child` beside its main.
fn fresh(id: Uuid, key: BossKey, child: Child) -> Conversation {
    Conversation {
        id,
        key,
        created_at: Utc::now(),
        turns: 0,
        pause: None,
        beneath: None,
        go_on_until: None,
        failures: 0,
        last_failure: None,
        reseed: false,
        imported_at: None,
        child: Some(child),
    }
}
