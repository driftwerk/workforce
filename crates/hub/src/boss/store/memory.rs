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
    HeldKind, Holder, LineWaits, NewDigest, NewNotice, NewSlackLine, Notice, NoticeKind,
    NoticeState, Opened, Pause, PauseWhy, Pausing, PersonCloses, RoundupSlot, RoundupState, SetBy,
    SlackLine, SlackThread, Tally, Transcript, TurnDigest, UpdateSettings, Watch, WorkItem,
    DIGEST_ATTEMPTS,
};
use crate::boss::channels::MAX_OPEN;
use crate::boss::work::asks::ask_of;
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
    /// Whether looks at what sessions asked in an archived child fail.
    #[cfg(test)]
    failing_asks: std::sync::atomic::AtomicBool,
    /// Whether the next putting back of an archived child fails.
    #[cfg(test)]
    failing_unarchives: std::sync::atomic::AtomicUsize,
}

/// Counts `left` down by one: whether that was its last.
#[cfg(test)]
fn spent(left: &std::sync::atomic::AtomicUsize) -> bool {
    use std::sync::atomic::Ordering;
    left.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1)) == Ok(1)
}

impl MemoryBossStore {
    /// Hands `item` to `to` as [`BossStore::hand`] does, while `from`
    /// acts on it when given.
    fn handed(&self, item: Uuid, from: Option<Option<Uuid>>, to: Uuid) -> Result<bool> {
        let mut rows = self.rows.lock();
        let Some((root, held_by)) = rows.items.get(&item).map(|i| (i.conversation, i.held_by))
        else {
            return Ok(false);
        };
        if from.is_some_and(|from| from != held_by) {
            return Ok(false);
        }
        let taker = rows.conversations.get(&to).is_some_and(|c| {
            c.id == root
                || c.child
                    .as_ref()
                    .is_some_and(|c| c.parent == root && c.state == ChannelState::Open)
        });
        if !taker {
            return Ok(false);
        }
        let mut under = vec![item];
        let mut at = 0;
        while let Some(parent) = under.get(at).copied() {
            under.extend(
                rows.items
                    .values()
                    .filter(|i| i.conversation == root && i.parent == Some(parent))
                    .map(|i| i.id),
            );
            at += 1;
        }
        rows.give(&under, to, root);
        Ok(true)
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

    /// Fails looks at what sessions asked in an archived child, or no more.
    pub(crate) fn fail_archived_asks(&self, fail: bool) {
        self.failing_asks
            .store(fail, std::sync::atomic::Ordering::SeqCst);
    }

    /// Fails the next putting back of an archived child.
    pub(crate) fn fail_unarchive(&self) {
        self.failing_unarchives
            .store(1, std::sync::atomic::Ordering::SeqCst);
    }

    /// Fails the next `n` records.
    pub(crate) fn fail_records(&self, n: usize) {
        self.failing.store(n, std::sync::atomic::Ordering::SeqCst);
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

    /// Whether `id` is `root` or a child of it.
    fn in_family(&self, root: Uuid, id: Uuid) -> bool {
        id == root
            || self
                .conversations
                .get(&id)
                .is_some_and(|c| c.child.as_ref().is_some_and(|c| c.parent == root))
    }

    /// Whether `id` is a child that is open.
    fn is_open(&self, id: Uuid) -> bool {
        self.conversations
            .get(&id)
            .and_then(|c| c.child.as_ref())
            .is_some_and(|c| c.state == ChannelState::Open)
    }

    /// Has `to`, of the family of `root`, act on `items` and the sessions
    /// holding them.
    fn give(&mut self, items: &[Uuid], to: Uuid, root: Uuid) {
        let now = Utc::now();
        for id in items {
            let Some(item) = self.items.get_mut(id) else {
                continue;
            };
            item.held_by = (to != root).then_some(to);
            let Holder::Session(session) = &item.holder else {
                continue;
            };
            let session = session.to_string();
            let charge = self
                .charges
                .entry(session.clone())
                .or_insert_with(|| Charge {
                    session,
                    conversation: to,
                    root,
                    since: now,
                });
            if charge.root == root {
                charge.conversation = to;
                charge.since = now;
            }
        }
    }

    /// What makes the conversation `id` a child.
    fn child(&mut self, id: Uuid) -> Result<Child> {
        self.conversation(id)?
            .child
            .clone()
            .ok_or_else(|| eyre!("boss conversation {id} is no child"))
    }

    /// Closes `child`, `id`, to `to`: all it acts on, and the sessions
    /// holding it that it is charged with, its root's again.
    fn closed(&mut self, id: Uuid, child: Child, to: ChannelState) -> Result<()> {
        let mut sessions = HashSet::new();
        for item in self.items.values_mut().filter(|i| i.held_by == Some(id)) {
            item.held_by = None;
            if let Holder::Session(session) = &item.holder {
                sessions.insert(session.to_string());
            }
        }
        let now = Utc::now();
        for charge in self
            .charges
            .values_mut()
            .filter(|c| c.conversation == id && sessions.contains(&c.session))
        {
            charge.conversation = child.parent;
            charge.since = now;
        }
        self.conversation(id)?.child = Some(Child {
            state: to,
            done_at: child.done_at.or(Some(now)),
            archived_at: (to == ChannelState::Archived).then(|| child.archived_at.unwrap_or(now)),
            ..child
        });
        Ok(())
    }

    /// The item on the list that is `item`: its id's, or its source's.
    fn listed(&self, item: &WorkItem) -> Option<&WorkItem> {
        self.items.get(&item.id).or_else(|| {
            item.source.as_ref().and_then(|source| {
                self.items.values().find(|i| {
                    i.conversation == item.conversation && i.source.as_ref() == Some(source)
                })
            })
        })
    }

    /// Adds `item` as [`BossStore::add_item`] does.
    fn add(&mut self, item: &WorkItem) -> Result<WorkItem> {
        self.conversation(item.conversation)?;
        if let Some(there) = self.listed(item) {
            let there = owned_by(there.clone(), item.conversation, |i| i.conversation)?;
            self.kept(&there);
            return Ok(there);
        }
        self.parent_kept(item)?;
        let added = WorkItem {
            held_by: item
                .parent
                .map_or(item.held_by, |parent| self.items[&parent].held_by)
                .filter(|id| self.is_open(*id)),
            ..item.clone()
        };
        self.items.insert(item.id, added.clone());
        Ok(added)
    }

    fn of(&self, key: &BossKey) -> Option<&Conversation> {
        self.conversations.values().find(|c| &c.key == key)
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
        if notice.kind.calls_back() {
            self.put_back(notice.conversation, ChannelState::Done);
        }
        Ok(Some(self.seq))
    }

    /// Puts the child `id` back to `to` when it is archived; whether it did.
    fn put_back(&mut self, id: Uuid, to: ChannelState) -> bool {
        let child = self
            .conversations
            .get_mut(&id)
            .and_then(|c| c.child.as_mut())
            .filter(|c| c.state == ChannelState::Archived);
        let Some(child) = child else {
            return false;
        };
        child.state = to;
        child.done_at = (to != ChannelState::Open).then(Utc::now);
        child.archived_at = None;
        true
    }

    /// Whether something in the child `id` keeps it from being archived.
    fn keeps(&self, id: Uuid) -> bool {
        self.items
            .values()
            .any(|i| i.held_by == Some(id) && i.state.is_open())
            || self
                .inbox
                .values()
                .filter(|n| n.notice.conversation == id)
                .any(|n| match n.notice.kind {
                    NoticeKind::Asked => n.waited_at.is_none(),
                    kind => n.state == NoticeState::Pending && NoticeKind::UNSEEN.contains(&kind),
                })
            || self
                .slack_line
                .values()
                .any(|(l, _)| l.line.conversation == id)
    }

    /// Whether the time of the child `c`, done before `done_before` or its
    /// ticketed work closed, to be archived is up, with nothing keeping it.
    fn archivable(&self, c: &Conversation, done_before: DateTime<Utc>) -> bool {
        let now = Utc::now();
        let item = c
            .child
            .as_ref()
            .and_then(|child| child.item)
            .and_then(|id| self.items.get(&id));
        c.archives_at(item, now - done_before, self.keeps(c.id))
            .is_some_and(|at| at <= now)
    }

    /// Puts back the child that acts on `item`, open work just kept.
    fn kept(&mut self, item: &WorkItem) {
        if let Some(acting) = item.held_by.filter(|_| item.state.is_open()) {
            self.put_back(acting, ChannelState::Done);
        }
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
            parent: parent.id,
            item,
            anchor: anchor.into(),
            state: ChannelState::Open,
            done_at: None,
            archived_at: None,
            watch: false,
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
        let open = rows
            .conversations
            .values()
            .filter(|c| {
                c.child.as_ref().is_some_and(|c| {
                    c.parent == parent.id && c.state == ChannelState::Open && !c.watch
                })
            })
            .count();
        if open >= MAX_OPEN {
            return Err(eyre!(
                "boss conversation {} has {open} children open",
                parent.id
            ));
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
            child: Some(child),
        };
        rows.conversations.insert(id, made);
        rows.stop_kept(&key.person);
        Ok(rows.conversation(id)?.clone())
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
        if let Some(there) = rows.conversations.values().find(|c| {
            c.child
                .as_ref()
                .is_some_and(|c| c.parent == parent.id && c.watch)
        }) {
            return Ok(there.clone());
        }
        if rows.conversations.contains_key(&id) || rows.of(&key).is_some() {
            return Err(eyre!("boss conversation {id} is another key's"));
        }
        rows.conversations.insert(
            id,
            Conversation {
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
                child: Some(Child {
                    parent: parent.id,
                    item: None,
                    anchor: anchor.into(),
                    state: ChannelState::Open,
                    done_at: None,
                    archived_at: None,
                    watch: true,
                }),
            },
        );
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

    async fn promote(&self, thread: Uuid, item: Uuid) -> Result<Option<Conversation>> {
        let mut rows = self.rows.lock();
        let Some(parent) = rows
            .conversations
            .get(&thread)
            .and_then(|c| c.child.as_ref())
            .filter(|c| c.is_thread() && c.state == ChannelState::Open)
            .map(|c| c.parent)
        else {
            return Ok(None);
        };
        let top = rows
            .items
            .get(&item)
            .is_some_and(|i| i.conversation == parent && i.parent.is_none() && i.state.is_open());
        let taken = rows.conversations.values().any(|c| {
            c.child
                .as_ref()
                .is_some_and(|c| c.parent == parent && c.item == Some(item))
        });
        if !top || taken {
            return Ok(None);
        }
        let c = rows.conversation(thread)?;
        if let Some(child) = c.child.as_mut() {
            child.item = Some(item);
        }
        Ok(Some(c.clone()))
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
        let Some(child) = c.child.as_mut() else {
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

    async fn archivable(&self, done_before: DateTime<Utc>) -> Result<Vec<Conversation>> {
        let rows = self.rows.lock();
        Ok(rows.sorted(|c| rows.archivable(c, done_before)))
    }

    async fn archive_due(&self, id: Uuid, done_before: DateTime<Utc>) -> Result<bool> {
        let mut rows = self.rows.lock();
        if !rows
            .conversations
            .get(&id)
            .is_some_and(|c| rows.archivable(c, done_before))
        {
            return Ok(false);
        }
        if let Some(child) = rows.conversation(id)?.child.as_mut() {
            child.state = ChannelState::Archived;
            child.archived_at = Some(Utc::now());
        }
        Ok(true)
    }

    async fn done_again(&self, id: Uuid) -> Result<()> {
        if let Some(child) = self
            .rows
            .lock()
            .conversations
            .get_mut(&id)
            .and_then(|c| c.child.as_mut())
            .filter(|c| c.state == ChannelState::Done)
        {
            child.done_at = Some(Utc::now());
        }
        Ok(())
    }

    async fn unarchive(&self, id: Uuid, to: ChannelState) -> Result<bool> {
        #[cfg(test)]
        if spent(&self.failing_unarchives) {
            eyre::bail!("the store can't be written to");
        }
        Ok(self.rows.lock().put_back(id, to))
    }

    async fn close(&self, id: Uuid) -> Result<Option<WorkItem>> {
        let mut rows = self.rows.lock();
        let child = rows.child(id)?;
        let own = child.item.and_then(|own| rows.items.get(&own));
        if let Some(open) = own.filter(|i| i.held_by == Some(id) && i.state.is_open()) {
            return Ok(Some(open.clone()));
        }
        rows.closed(id, child, ChannelState::Done)?;
        Ok(None)
    }

    async fn close_for_person(&self, id: Uuid, how: &PersonCloses) -> Result<bool> {
        let mut rows = self.rows.lock();
        let child = rows.child(id)?;
        let (main, was_open) = (child.parent, child.state == ChannelState::Open);
        rows.closed(id, child, how.to)?;
        let now = Utc::now();
        let mut asked = Vec::new();
        for n in rows
            .notices(id)
            .filter(|n| n.notice.kind == NoticeKind::Asked && n.waited_at.is_none())
        {
            n.waited_at = Some(now);
            if !how.settled.contains(&n.seq) {
                asked.push(NewNotice {
                    conversation: main,
                    ..n.notice.clone()
                });
            }
        }
        for notice in &asked {
            rows.record(notice)?;
        }
        let c = rows.conversation(id)?.clone();
        let words: Vec<Notice> = rows
            .notices(id)
            .filter(|n| n.state != NoticeState::Done)
            .map(|n| n.clone())
            .collect();
        for ask in words.iter().filter_map(|n| ask_of(&c, n, now)) {
            if rows.listed(&ask).is_none() {
                let ask = WorkItem {
                    held_by: None,
                    ..ask
                };
                rows.items.insert(ask.id, ask);
            }
        }
        if let Some(told) = how.told.as_ref().filter(|_| was_open) {
            rows.record(told)?;
        }
        Ok(was_open)
    }

    async fn hand(&self, item: Uuid, to: Uuid) -> Result<bool> {
        self.handed(item, None, to)
    }

    async fn hand_from(&self, item: Uuid, from: Option<Uuid>, to: Uuid) -> Result<bool> {
        self.handed(item, Some(from), to)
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
        let mut rows = self.rows.lock();
        let c = rows.conversation(id)?;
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
        Ok(match under {
            true => Pausing::Outranked,
            false => pausing,
        })
    }

    async fn resume(&self, id: Uuid, whys: &[PauseWhy]) -> Result<Option<Pause>> {
        let mut rows = self.rows.lock();
        let c = rows.conversation(id)?;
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

    async fn owe_import(&self, id: Uuid) -> Result<()> {
        self.rows.lock().conversation(id)?.imported_at = None;
        Ok(())
    }

    async fn rescope(&self, id: Uuid, scope: &str) -> Result<()> {
        let mut rows = self.rows.lock();
        let key = BossKey {
            scope: scope.into(),
            ..rows.conversation(id)?.key.clone()
        };
        if rows.of(&key).is_some_and(|c| c.id != id) {
            return Err(eyre!("another boss conversation has the scope {scope}"));
        }
        let was = std::mem::replace(&mut rows.conversation(id)?.key, key).scope;
        rows.conversations
            .values_mut()
            .filter(|c| c.child.as_ref().is_some_and(|child| child.parent == id))
            .for_each(|c| {
                if let Some(place) = c.key.scope.strip_prefix(&was) {
                    c.key.scope = format!("{scope}{place}");
                }
            });
        Ok(())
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
        #[cfg(test)]
        {
            use std::sync::atomic::Ordering;
            let failing = self
                .failing
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1));
            if failing.is_ok() {
                eyre::bail!("the store can't be written to");
            }
        }
        self.rows.lock().record(notice)
    }

    async fn noticed(&self, conversation: Uuid, dedupe: &str) -> Result<Option<Notice>> {
        Ok(self
            .rows
            .lock()
            .inbox
            .values()
            .find(|n| n.notice.conversation == conversation && n.notice.dedupe == dedupe)
            .cloned())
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
            .filter(|n| kinds.is_none_or(|kinds| kinds.contains(&n.notice.kind)))
            .take(limit)
            .cloned()
            .collect())
    }

    async fn give(&self, conversation: Uuid, seqs: &[i64], turn: &str) -> Result<Vec<i64>> {
        let now = Utc::now();
        Ok(self
            .rows
            .lock()
            .notices(conversation)
            .filter(|n| n.state == NoticeState::Pending && seqs.contains(&n.seq))
            .map(|n| {
                n.state = NoticeState::Given;
                n.given_turn = Some(turn.into());
                n.given_at = Some(now);
                n.gives += 1;
                n.seq
            })
            .collect())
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
                    && (n.state == NoticeState::Pending || n.given_at.is_some_and(|at| at > since))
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
                                n.recorded_at < before && crate::boss::channels::wakes(&n.notice)
                            }
                            NoticeState::Given => n.given_at.is_some_and(|at| at < before),
                            NoticeState::Done => false,
                        }
                })
        }))
    }

    async fn open_asks(&self, conversation: Uuid, limit: usize) -> Result<Vec<Notice>> {
        #[cfg(test)]
        if self.failing_asks.load(std::sync::atomic::Ordering::SeqCst)
            && self
                .rows
                .lock()
                .conversation(conversation)?
                .child
                .as_ref()
                .is_some_and(|c| c.state == ChannelState::Archived)
        {
            eyre::bail!("the store can't be read");
        }
        Ok(self
            .rows
            .lock()
            .notices(conversation)
            .filter(|n| n.notice.kind == NoticeKind::Asked && n.waited_at.is_none())
            .take(limit)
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
        let notices = |state: NoticeState, counted: fn(&NewNotice) -> bool| {
            count(
                rows.inbox
                    .values()
                    .filter(|n| {
                        n.notice.conversation == conversation
                            && n.state == state
                            && counted(&n.notice)
                    })
                    .count(),
            )
        };
        Ok(Tally {
            pending: notices(NoticeState::Pending, crate::boss::channels::wakes),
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
        Ok(count(had - left + pruned + lines + digests))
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
        let seq = rows.record(notice)?;
        if let Some(told) = seq.and_then(|seq| rows.inbox.get_mut(&seq)) {
            told.ended_well = Some(well);
        }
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
        self.rows.lock().add(item)
    }

    async fn add_ask(&self, to: Uuid, ask: &WorkItem) -> Result<WorkItem> {
        let mut rows = self.rows.lock();
        if rows.listed(ask).is_none() {
            let opened = Child {
                state: ChannelState::Open,
                done_at: None,
                archived_at: None,
                ..rows.child(to)?
            };
            rows.conversation(to)?.child = Some(opened);
        }
        rows.add(ask)
    }

    async fn save_item(&self, item: &WorkItem) -> Result<Option<WorkItem>> {
        let mut rows = self.rows.lock();
        if rows
            .items
            .get(&item.id)
            .is_none_or(|i| i.conversation != item.conversation)
        {
            return Ok(None);
        }
        rows.parent_kept(item)?;
        let Some(kept) = rows
            .items
            .get_mut(&item.id)
            .filter(|i| i.conversation == item.conversation && i.held_by == item.held_by)
        else {
            return Ok(None);
        };
        *kept = WorkItem {
            due_told_at: kept.due_told_at,
            source: kept.source.clone(),
            carries: kept.carries,
            carry_at: kept.carry_at,
            replied_at: kept.replied_at,
            created_at: kept.created_at,
            updated_at: Utc::now(),
            held_by: kept.held_by,
            ..item.clone()
        };
        let saved = kept.clone();
        rows.kept(&saved);
        Ok(Some(saved))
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

    async fn carry(&self, id: Uuid, at: DateTime<Utc>) -> Result<bool> {
        Ok(self
            .rows
            .lock()
            .items
            .get_mut(&id)
            .filter(|i| i.state.is_open() && i.carry_at.is_none())
            .map(|i| i.carry_at = Some(at))
            .is_some())
    }

    async fn uncarry(&self, id: Uuid) -> Result<()> {
        if let Some(item) = self.rows.lock().items.get_mut(&id) {
            item.carries = 0;
            item.carry_at = None;
        }
        Ok(())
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
        if notice.is_some_and(|n| n.conversation != item.acting()) {
            return Err(eyre!("work item {id}'s notice is for another conversation"));
        }
        let seq = notice.map(|n| rows.record(n)).transpose()?.flatten();
        if let Some(item) = rows.items.get_mut(&id) {
            item.carry_at = None;
            item.carries += i32::from(notice.is_some());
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
        if notice.is_some_and(|n| n.conversation != conversation) {
            return Err(eyre!("roundup {slot}'s notice is for another conversation"));
        }
        let mut rows = self.rows.lock();
        rows.conversation(conversation)?;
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
        rows.notices(conversation)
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
