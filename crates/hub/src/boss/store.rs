//! Where a boss conversation keeps everything that must outlive a turn, a
//! restart and a replica: the conversation's own state, its inbox, its
//! watches, its work list and its kept CLI transcript. Pure row mapping:
//! what a row means is decided by the modules that read it.
//!
//! Postgres (schema `boss`) wherever the hub has it; this process's memory
//! otherwise, where it is the only instance.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use eyre::{eyre, Result};
use serde::{Deserialize, Serialize};
use uuid::Uuid;
use workforce_common::channels::desk::Weight;
use workforce_common::channels::SharedFile;
use workforce_common::session::SessionAttachment;
use workforce_common::settings::WorkforceConfig;
use workforce_core::text_enum;

use super::BossKey;
use crate::hub_core::subscriptions::CliKind;

mod memory;
#[cfg(feature = "postgres")]
pub mod postgres;
#[cfg(test)]
mod tests;

pub use memory::MemoryBossStore;
#[cfg(test)]
pub(crate) use memory::Unanswered;

text_enum!(PauseWhy {
    Stop => "stop",
    GlobalStop => "global_stop",
    Config => "config",
    Plan => "plan",
    Limit => "limit",
    Budget => "budget",
    Runaway => "runaway",
    Failing => "failing",
    Channels => "channels",
});

impl PauseWhy {
    pub const ALL: [Self; 9] = [
        Self::Stop,
        Self::GlobalStop,
        Self::Config,
        Self::Plan,
        Self::Limit,
        Self::Budget,
        Self::Runaway,
        Self::Failing,
        Self::Channels,
    ];

    /// What starting a helper lifts ([`BossStore::start_helper`]): its stop,
    /// and the pause a build before helpers put on it as a channel.
    pub const STARTED: [Self; 2] = [Self::Stop, Self::Channels];

    /// The person's global stop outranks their stop of one conversation,
    /// which outranks a missing agent or channels off, which outrank a
    /// limit: a pause never replaces one that outranks it, so lifting one
    /// can't lift what the person asked for, and resuming one conversation
    /// never undoes the global stop.
    fn rank(self) -> u8 {
        match self {
            Self::GlobalStop => 3,
            Self::Stop => 2,
            Self::Config | Self::Channels => 1,
            Self::Plan | Self::Limit | Self::Budget | Self::Runaway | Self::Failing => 0,
        }
    }

    /// Whether pausing for `self` a conversation paused for `current` goes
    /// beneath the person's stop of all their conversations, to hold once
    /// it lifts: any pause but a stop, which the stop of all is already.
    pub fn goes_beneath(self, current: Option<Self>) -> bool {
        current == Some(Self::GlobalStop) && !matches!(self, Self::Stop | Self::GlobalStop)
    }

    /// What lifts a pause for `self`, each kind once: a new kind can't be
    /// added without saying.
    pub fn lifted_by(self) -> Lifter {
        match self {
            Self::Stop | Self::GlobalStop => Lifter::Person,
            Self::Runaway | Self::Limit => Lifter::GoOn,
            Self::Plan | Self::Budget => Lifter::Recheck,
            Self::Failing => Lifter::Retry,
            Self::Config | Self::Channels => Lifter::Setting,
        }
    }

    /// Whether the person's Resume lifts a pause for `self`, or reads it
    /// again now: all but their stop of everything and a setting, which are
    /// changed where they are set.
    pub fn resumable(self) -> bool {
        match self.lifted_by() {
            Lifter::Person => self == Self::Stop,
            Lifter::Setting => false,
            Lifter::GoOn | Lifter::Recheck | Lifter::Retry => true,
        }
    }

    /// Whether `self` is the person's stop: of one conversation, or of
    /// everything. A main's holds its Watch too (DW-1302 §3.3).
    pub fn stops(self) -> bool {
        matches!(self, Self::Stop | Self::GlobalStop)
    }

    /// What pausing for `self` does to a conversation paused for `current`.
    pub fn over(self, current: Option<Self>) -> Pausing {
        match current {
            None => Pausing::Paused,
            Some(held) if held == self => Pausing::Renewed,
            Some(held) if held.rank() <= self.rank() => Pausing::Paused,
            Some(_) => Pausing::Outranked,
        }
    }
}

/// What lifts a pause. Each but the person's own word is also lifted by
/// every replica's sweep once what made it no longer holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lifter {
    /// Their Stop of it, or of everything: lifted only by their word.
    Person,
    /// The person's go on, or the plan's limit or the runaway's stop being
    /// over, read on the limits' sweep.
    GoOn,
    /// A spent plan or budget being over, read on the sweep, or now when
    /// asked.
    Recheck,
    /// Its back-off lapsing, or the person asking it to try now.
    Retry,
    /// A setting changed back: the boss runs as one conversation, or work
    /// channels are on, as every sweep readies its conversations.
    Setting,
}

/// The answer to a pause.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pausing {
    /// It is paused for this reason now, and wasn't before: say so.
    Paused,
    /// It was already paused for this reason; only its end moved.
    Renewed,
    /// A pause that outranks it holds, and stays.
    Outranked,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pause {
    pub why: PauseWhy,
    pub at: DateTime<Utc>,
    /// When it lifts on its own: a plan's reset, a budget's midnight.
    pub until: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conversation {
    /// The hub session it runs in.
    pub id: Uuid,
    pub key: BossKey,
    pub created_at: DateTime<Utc>,
    /// Turns begun: the number of the latest.
    pub turns: i64,
    pub pause: Option<Pause>,
    /// The pause the person's stop of all their conversations took the
    /// place of, back when it lifts.
    pub beneath: Option<Pause>,
    /// Until when the person's "go on" lifts the refusal to start work.
    pub go_on_until: Option<DateTime<Utc>>,
    /// Turns failed in a row, and the latest failure.
    pub failures: i32,
    pub last_failure: Option<String>,
    /// The work list, watches and preferences are owed whole to the next
    /// round, after a compaction or a fresh transcript.
    pub reseed: bool,
    /// When classic state was imported into it.
    pub imported_at: Option<DateTime<Utc>>,
    /// What it is beside its main conversation, when it is a child of one.
    pub child: Option<Child>,
}

impl Conversation {
    /// The id of its latest turn: the one running, while one runs.
    pub fn latest_turn(&self) -> String {
        super::newer_word::turn_id(self.id, self.turns)
    }

    /// The main conversation of its family: its parent's, or its own.
    pub fn root(&self) -> Uuid {
        self.child.as_ref().map_or(self.id, |c| c.parent)
    }

    /// Whether it is its family's Watch.
    pub fn is_watch(&self) -> bool {
        self.child.as_ref().is_some_and(|c| c.watch)
    }

    /// Whether it is its family's Watch, open.
    pub fn is_open_watch(&self) -> bool {
        self.child
            .as_ref()
            .is_some_and(|c| c.watch && c.state == ChannelState::Open)
    }

    /// Whether the person stopped it themselves ([`PauseWhy::Stop`]), under
    /// their stop of everything too.
    pub fn stopped_by_person(&self) -> bool {
        [&self.pause, &self.beneath]
            .into_iter()
            .flatten()
            .any(|p| p.why == PauseWhy::Stop)
    }

    /// Whether it was handed back ([`BossStore::switch_off`]) after it was
    /// read as this, `now` being how it stands: it has another key, a pause
    /// for its boss's settings, or its classic state owed again.
    pub fn handed_back_since(&self, now: &Self) -> bool {
        let off = |c: &Self| {
            [&c.pause, &c.beneath]
                .into_iter()
                .flatten()
                .any(|p| p.why == PauseWhy::Config)
        };
        now.key != self.key
            || (off(now) && !off(self))
            || (now.imported_at.is_none() && self.imported_at.is_some())
    }

    /// The row of its main conversation's DM it is the thread of, when it
    /// is a child: where Desk shows it.
    pub fn anchor(&self) -> Option<&str> {
        self.child.as_ref().map(|c| c.anchor.as_str())
    }

    /// The child acting on what it adds to its family's work: itself, when
    /// it is one.
    pub fn holds(&self) -> Option<Uuid> {
        self.child.as_ref().map(|_| self.id)
    }

    /// When it is archived, a child whose work is `item` done for `after`:
    /// once that work closed, when it had a ticket, else `after` it was
    /// done. Never unless it is done, nor while it waits with channels off.
    pub fn archives_at(
        &self,
        item: Option<&WorkItem>,
        after: chrono::Duration,
    ) -> Option<DateTime<Utc>> {
        let child = self
            .child
            .as_ref()
            .filter(|c| c.state == ChannelState::Done)?;
        let off = [&self.pause, &self.beneath]
            .into_iter()
            .flatten()
            .any(|p| p.why == PauseWhy::Channels);
        let closed = item
            .filter(|i| i.ticket.is_some() && !i.state.is_open())
            .map(|i| i.done_at.unwrap_or(i.updated_at));
        let lapsed = child.done_at.map(|at| at + after);
        (!off)
            .then(|| closed.into_iter().chain(lapsed).min())
            .flatten()
    }
}

text_enum!(ChannelState {
    Open => "open",
    Done => "done",
    Archived => "archived",
});

/// A conversation beside the person's main one, running its own turns: a
/// channel for one piece of work, a helper for one of the person's asks, or
/// a thread of main's DM.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Child {
    pub parent: Uuid,
    /// The work it is for, or the ask a helper answers: none for a thread.
    pub item: Option<Uuid>,
    /// The row of main's DM it hangs on.
    pub anchor: String,
    pub state: ChannelState,
    pub done_at: Option<DateTime<Utc>>,
    pub archived_at: Option<DateTime<Utc>>,
    /// It is its family's Watch: the standing child that hears of the
    /// sessions no channel holds.
    pub watch: bool,
    /// It is a helper (DW-1231): main itself, at work on its ask `item`
    /// beside it.
    pub helper: bool,
    /// How many times it was started as a helper: an end decided on before
    /// the last start leaves it be.
    pub starts: i64,
    /// When it was retired (DW-1231 §3.5): a channel or a plain thread
    /// kept, read-only, as a thread of main's DM.
    pub retired_at: Option<DateTime<Utc>>,
    /// The work it was for before it was retired.
    pub retired_item: Option<Uuid>,
}

impl Child {
    /// Whether it is a thread of main's DM: neither a channel, a helper nor
    /// Watch.
    pub fn is_thread(&self) -> bool {
        self.item.is_none() && !self.watch
    }

    /// Whether it is the channel for a piece of work.
    pub fn is_channel(&self) -> bool {
        self.item.is_some() && !self.helper
    }

    /// The ask it answers, when it is a helper.
    pub fn helps(&self) -> Option<Uuid> {
        self.item.filter(|_| self.helper)
    }

    /// Whether the person's words in its thread reach it, and Desk lists
    /// it: a helper's do; Watch's, a channel's or a plain thread's reach
    /// main, as Watch hears only Desk's own lane (DW-1302 §3.2).
    pub fn hears_the_person(&self) -> bool {
        self.helper
    }

    /// Whether it was retired.
    pub fn is_retired(&self) -> bool {
        self.retired_at.is_some()
    }

    /// Whether it is a work channel that was retired and no helper took up
    /// since.
    pub fn is_retired_channel(&self) -> bool {
        self.is_retired() && self.retired_item.is_some() && self.helps().is_none()
    }
}

/// The single conversation of a family that acts on a crew session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Charge {
    pub session: String,
    pub conversation: Uuid,
    pub root: Uuid,
    pub since: DateTime<Utc>,
}

/// What a conversation holds now: the notices it hasn't been given that
/// wake it, those a turn has in hand (while any has, a turn runs), and what
/// it owes and waits on.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Tally {
    pub pending: u64,
    pub given: u64,
    pub open_work: u64,
    pub open_watches: u64,
}

text_enum!(NoticeKind {
    TurnEnd => "turn_end",
    Asked => "asked",
    Request => "request",
    Failed => "failed",
    Delivery => "delivery",
    PersonElsewhere => "person_elsewhere",
    WatchEnd => "watch_end",
    Limit => "limit",
    Person => "person",
    Handed => "handed",
    Preference => "preference",
    Due => "due",
    Quiet => "quiet",
    CarryOn => "carry_on",
    Roundup => "roundup",
    Plan => "plan",
    Channel => "channel",
    Talk => "talk",
    Draft => "draft",
});

impl NoticeKind {
    /// How much a row of this kind matters in the boss's DM: what went
    /// wrong, waits on the person, was handed to them or a channel tells
    /// main of is important; its sessions' turns, its own books, its plans'
    /// moves, its roundups, its talks with agents on other hubs and its
    /// Slack drafts (shown live on their own cards) are routine. A
    /// watch's end is weighed by how it ended ([`super::dm::weight`]).
    pub fn weight(self) -> Weight {
        match self {
            Self::Failed
            | Self::Asked
            | Self::Request
            | Self::Limit
            | Self::Quiet
            | Self::Delivery
            | Self::PersonElsewhere
            | Self::Handed
            | Self::WatchEnd
            | Self::Channel
            | Self::Person => Weight::Important,
            Self::TurnEnd
            | Self::Due
            | Self::CarryOn
            | Self::Preference
            | Self::Roundup
            | Self::Plan
            | Self::Talk
            | Self::Draft => Weight::Routine,
        }
    }

    /// What a turn takes in however far on it is: the person's words, and
    /// what a session stands still for until its boss answers.
    pub const WAITED_ON: [Self; 3] = [Self::Person, Self::Asked, Self::Request];

    /// The person's own words, wherever they wrote them.
    pub const WORDS: [Self; 2] = [Self::Person, Self::PersonElsewhere];

    /// What the sessions a boss runs did: each is in the next roundup.
    pub const ACTIVITY: [Self; 6] = [
        Self::TurnEnd,
        Self::Asked,
        Self::Request,
        Self::Failed,
        Self::WatchEnd,
        Self::Quiet,
    ];
}

text_enum!(NoticeState {
    Pending => "pending",
    Given => "given",
    Done => "done",
});

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewNotice {
    pub conversation: Uuid,
    pub kind: NoticeKind,
    /// Where it came from: `desk`, `machine:<id>`, `link:<id>`, `slack` or
    /// `hub`.
    pub source: String,
    /// What it is about: `session:<id>`, `ticket:<key>`, `watch:<id>` or
    /// `item:<id>`.
    pub about: Option<String>,
    /// The same event recorded twice has the same key, and is one row.
    pub dedupe: String,
    pub text: String,
    pub at: DateTime<Utc>,
    /// The turn digest it tells of, whose card a round shows in its place.
    pub digest: Option<Uuid>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub seq: i64,
    pub notice: NewNotice,
    pub recorded_at: DateTime<Utc>,
    pub state: NoticeState,
    pub given_turn: Option<String>,
    pub given_at: Option<DateTime<Utc>>,
    /// How many turns were given it: past 0, it may have been seen.
    pub gives: i32,
    pub done_at: Option<DateTime<Utc>>,
    pub note: Option<String>,
    /// When the hub looked past it, as a question waiting on the boss
    /// ([`BossStore::mark_waited`]).
    pub waited_at: Option<DateTime<Utc>>,
    /// When a replica last claimed it to give it to the person
    /// ([`BossStore::claim_ask`]).
    pub wait_claimed_at: Option<DateTime<Utc>>,
    /// Whether the watch a `watch_end` ends ended as it was waited for
    /// ([`BossStore::end_watch`]): unsaid on any other.
    pub ended_well: Option<bool>,
    /// The person's phone it came from, if one.
    pub phone: Option<Uuid>,
}

impl Notice {
    /// Whether it is the person's words marked [`LEFT`], still to be told of.
    pub fn left(&self) -> bool {
        self.state != NoticeState::Done && self.note.as_deref() == Some(LEFT)
    }

    /// Whether it is a question its boss was asked that no replica looked
    /// past, nor claimed to give the person since `lapsed_before`
    /// ([`BossStore::claim_ask`]).
    pub fn asked_open(&self, lapsed_before: DateTime<Utc>) -> bool {
        self.notice.kind == NoticeKind::Asked
            && self.waited_at.is_none()
            && self.wait_claimed_at.is_none_or(|at| at < lapsed_before)
    }

    /// Whether it is a question a close of its conversation asks of its
    /// main ([`BossStore::retire`], [`BossStore::end_helper`]): open
    /// ([`asked_open`](Self::asked_open)), or looked past while no turn
    /// finished it and no replica gave it the person.
    pub fn asked_left(&self, lapsed_before: DateTime<Utc>) -> bool {
        self.asked_open(lapsed_before)
            || (self.notice.kind == NoticeKind::Asked
                && self.state != NoticeState::Done
                && self.wait_claimed_at.is_none())
    }
}

text_enum!(Outcome {
    Finished => "finished",
    Asked => "asked",
    Failed => "failed",
    Stopped => "stopped",
});

text_enum!(DigestState {
    Pending => "pending",
    Digesting => "digesting",
    Ready => "ready",
    Plain => "plain",
});

/// How many times a turn digest's card is tried before it stays plain.
pub const DIGEST_ATTEMPTS: i32 = 2;

/// What is read from a session's turn as it ends, by rule alone.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Facts {
    /// The session as the person names it.
    pub label: String,
    pub headline: String,
    pub branch: Option<String>,
    /// Its ticket's key and title.
    pub ticket: Option<(String, String)>,
    pub prs: Vec<String>,
    pub tickets: Vec<String>,
    pub files: Vec<String>,
    pub questions: Vec<String>,
    pub waits_on: usize,
    pub failure: Option<String>,
    /// The person has been in the session lately: its questions are theirs.
    pub persons: bool,
    /// The person stopped it, closing it in its terminal.
    pub by_person: bool,
}

/// The card the light model makes of a turn.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Digest {
    pub headline: String,
    pub did: Vec<String>,
    pub changed: Vec<String>,
    pub asks: Vec<String>,
    pub blockers: Vec<String>,
    pub failures: Vec<String>,
    pub next: Option<String>,
}

/// A session's turn as it ended, kept once for every boss that hears of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewDigest {
    pub id: Uuid,
    pub session: Uuid,
    pub ended_at: DateTime<Utc>,
    pub outcome: Outcome,
    /// The whole reply, every secret in it hidden.
    pub reply: String,
    pub facts: Facts,
}

impl NewDigest {
    /// The id of `session`'s turn ended at `ended_at`: the same on every
    /// replica and every retry of the change that reports it.
    pub fn id_of(session: Uuid, ended_at: DateTime<Utc>) -> Uuid {
        Uuid::new_v5(&session, &ended_at.timestamp_micros().to_be_bytes())
    }
}

/// A [`NewDigest`] kept, and where its card stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnDigest {
    pub turn: NewDigest,
    pub reply_chars: i32,
    pub digest: Option<Digest>,
    pub state: DigestState,
    /// When a replica last claimed it to make its card: what the claim is
    /// known by.
    pub claimed_at: Option<DateTime<Utc>>,
    /// How many times its card was claimed.
    pub attempts: i32,
    pub recorded_at: DateTime<Utc>,
}

impl TurnDigest {
    /// Whether its card may still come.
    pub fn awaited(&self) -> bool {
        matches!(self.state, DigestState::Pending | DigestState::Digesting)
    }
}

text_enum!(WatchKind {
    Pr => "pr",
    Run => "run",
    Branch => "branch",
    Time => "time",
});

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Watch {
    pub id: Uuid,
    pub conversation: Uuid,
    pub kind: WatchKind,
    pub repo: Option<String>,
    pub number: Option<i64>,
    pub run_id: Option<i64>,
    pub branch: Option<String>,
    pub until_merged: bool,
    /// The boss's own words: why it waits and what it does next.
    pub note: String,
    pub session: Option<Uuid>,
    /// The work item it serves.
    pub item: Option<Uuid>,
    pub created_at: DateTime<Utc>,
    pub due_at: Option<DateTime<Utc>>,
    pub expires_at: DateTime<Utc>,
    pub next_poll_at: DateTime<Utc>,
    pub polled_at: Option<DateTime<Utc>>,
    /// Polls in a row that failed.
    pub failures: i32,
    pub ended_at: Option<DateTime<Utc>>,
    pub outcome: Option<String>,
}

impl Watch {
    /// Whether `self` waits on what `other` does: two times never do.
    pub fn same_wait(&self, other: &Watch) -> bool {
        let on = |w: &Watch| {
            (
                w.kind,
                w.repo.clone(),
                w.number,
                w.run_id,
                w.branch.clone(),
                w.until_merged,
            )
        };
        self.kind != WatchKind::Time && on(self) == on(other)
    }
}

/// The answer to opening a watch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Opened {
    New(Watch),
    /// One with its id, or an open one of its conversation's that waits on
    /// the same, was there already, as it is.
    Exists(Watch),
    /// The conversation has its most open already: these.
    Full(Vec<Watch>),
}

text_enum!(ItemKind {
    Goal => "goal",
    Task => "task",
    Ask => "ask",
    Promise => "promise",
});

text_enum!(ItemState {
    Open => "open",
    Doing => "doing",
    Waiting => "waiting",
    Done => "done",
    Dropped => "dropped",
});

impl ItemState {
    pub fn is_open(self) -> bool {
        !matches!(self, Self::Done | Self::Dropped)
    }
}

/// Who holds a work item.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Holder {
    Session(Uuid),
    Person,
    Boss,
    Outside(String),
}

impl Holder {
    pub fn parse(text: &str) -> Result<Self> {
        match text.split_once(':') {
            None if text == "person" => Ok(Self::Person),
            None if text == "boss" => Ok(Self::Boss),
            Some(("session", id)) => Ok(Self::Session(id.parse()?)),
            Some(("outside", who)) if !who.is_empty() => Ok(Self::Outside(who.into())),
            _ => Err(eyre!("unknown holder {text:?}")),
        }
    }
}

impl std::fmt::Display for Holder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Session(id) => write!(f, "session:{id}"),
            Self::Person => f.write_str("person"),
            Self::Boss => f.write_str("boss"),
            Self::Outside(who) => write!(f, "outside:{who}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkItem {
    pub id: Uuid,
    pub conversation: Uuid,
    pub parent: Option<Uuid>,
    /// Its place among its parent's children.
    pub position: i32,
    pub kind: ItemKind,
    pub title: String,
    /// Its short name in plain words (DW-1231 §2.2), kept apart from its
    /// title, which holds the person's own words of an ask.
    pub name: Option<String>,
    pub detail: String,
    pub state: ItemState,
    pub holder: Holder,
    pub ticket: Option<String>,
    pub pr: Option<String>,
    pub watch: Option<Uuid>,
    pub waits_on: Option<String>,
    pub due_at: Option<DateTime<Utc>>,
    pub due_told_at: Option<DateTime<Utc>>,
    /// What shows it done: the merged PR, the green run, the ticket's column.
    pub evidence: Option<String>,
    /// The classic row it was imported from, or the person's words it is
    /// the ask of.
    pub source: Option<String>,
    /// How many times it came back to the boss to carry on.
    pub carries: i32,
    /// When it comes back to the boss next to carry on.
    pub carry_at: Option<DateTime<Utc>>,
    /// When the boss last replied to the person where they asked it, once
    /// it was on the list: the person's ask is answered only once it has.
    pub replied_at: Option<DateTime<Utc>>,
    /// The sessions at work for it, kept by [`BossStore::rewait`] alone.
    pub work: Vec<Waited>,
    /// How many times its work wait was changed: a write of one read
    /// before the last ([`BossStore::rewait`]) changes nothing.
    pub work_rev: i64,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub done_at: Option<DateTime<Utc>>,
    /// The child of its family's main conversation that acts on it: none
    /// when the main one does. Set when it is added and by
    /// [`BossStore::hand`] alone.
    pub held_by: Option<Uuid>,
}

/// A session set to work for a work item, as the hub names it
/// (`machine/id` for one on a machine), since when; the key of the end its
/// work ended by, and what the person was told it came to, as they were.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Waited {
    pub session: String,
    pub since: DateTime<Utc>,
    #[serde(default)]
    pub ended: Option<String>,
    #[serde(default)]
    pub told: Option<String>,
    /// The key of the end what the person was told came to was of.
    #[serde(default)]
    pub told_end: Option<String>,
    /// Set going behind the turn the session was in, whose end is not its.
    #[serde(default)]
    pub behind: Option<Behind>,
    /// Whether its work is the item's alone, so that telling the person
    /// what it came to answers the item.
    #[serde(default)]
    pub tied: bool,
    /// Whether an end came too near its line message going in to tell
    /// whose it was, so it is never tied: a tell about its session never
    /// closes its item, though an answer by name, or a later run of it told
    /// of, may.
    #[serde(default)]
    pub unclear: bool,
    /// The line message that set it to work, when the hub can read when it
    /// went in: an end heard before then is of other work.
    #[serde(default)]
    pub line: Option<Uuid>,
}

/// The turn a session's work was set going behind ([`Waited::behind`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Behind {
    /// Its end is still to come.
    Turn,
    /// It ended, by the end of this key.
    Passed(String),
}

/// What of a work item its work for it changes ([`BossStore::rewait`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkWait {
    pub waits_on: Option<String>,
    pub due_at: Option<DateTime<Utc>>,
    pub due_told_at: Option<DateTime<Utc>>,
    pub carry_at: Option<DateTime<Utc>>,
    pub work: Vec<Waited>,
}

/// Notes `matter`, an ask at Act fully, asked at `now` in `checked`,
/// forgetting those asked longer than `within` ago: whether it was not
/// asked within it ([`BossStore::check_ask`]).
pub(crate) fn check_ask_in(
    checked: &mut std::collections::HashMap<String, DateTime<Utc>>,
    matter: &str,
    within: Duration,
    now: DateTime<Utc>,
) -> bool {
    let within = chrono::TimeDelta::from_std(within).unwrap_or(chrono::TimeDelta::MAX);
    checked.retain(|_, at| now - *at <= within);
    checked.insert(matter.to_string(), now).is_none()
}

impl WorkItem {
    /// What its work for it changes, as it is.
    pub fn work_wait(&self) -> WorkWait {
        WorkWait {
            waits_on: self.waits_on.clone(),
            due_at: self.due_at,
            due_told_at: self.due_told_at,
            carry_at: self.carry_at,
            work: self.work.clone(),
        }
    }

    /// As it is once its work wait is changed to `wait`.
    pub fn with_wait(&self, wait: WorkWait) -> Self {
        Self {
            waits_on: wait.waits_on,
            due_at: wait.due_at,
            due_told_at: wait.due_told_at,
            carry_at: wait.carry_at,
            work: wait.work,
            work_rev: self.work_rev + 1,
            ..self.clone()
        }
    }

    /// The conversation of its family that acts on it.
    pub fn acting(&self) -> Uuid {
        self.held_by.unwrap_or(self.conversation)
    }

    /// Whether its `due` notice is owed by `now`.
    pub fn due_by(&self, now: DateTime<Utc>) -> bool {
        self.state.is_open()
            && self
                .due_at
                .is_some_and(|due| due <= now && self.due_told_at.is_none_or(|told| told < due))
    }
}

/// A CLI's transcript file as kept: `body` is compressed, `sha256` and
/// `size` are of the file itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Transcript {
    pub conversation: Uuid,
    pub engine: CliKind,
    /// Its engine slot's id: Claude Code's session, or the home of Codex's
    /// thread.
    pub thread: String,
    pub body: Vec<u8>,
    pub sha256: Vec<u8>,
    pub size: i64,
    /// The conversation's turn that kept it.
    pub turn: i64,
    pub kept_at: DateTime<Utc>,
}

/// The Slack thread a conversation is had in beside Desk, in its person's
/// DM with its agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlackThread {
    pub conversation: Uuid,
    pub workspace: String,
    /// The DM it is in.
    pub channel: String,
    /// Its first message's ts: `None` while a replica opens it.
    pub ts: Option<String>,
    /// When its opening was claimed: what a replica's claim is known by.
    pub claimed_at: DateTime<Utc>,
}

/// What the person did in their conversation's Slack thread.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "did", rename_all = "snake_case")]
pub enum SlackDone {
    /// Wrote `text`, its message `id`, with `files` as Slack describes them.
    Wrote {
        id: String,
        text: String,
        files: Vec<SharedFile>,
    },
    /// Changed a message of theirs to `text`, their edit's `id`.
    Edited { id: String, text: String },
    /// Deleted their message `id`.
    Deleted { id: String },
}

/// Something the person did in their conversation's Slack thread, waiting
/// to be given to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewSlackLine {
    pub conversation: Uuid,
    /// Slack's own id for it: heard again, it is kept once.
    pub key: String,
    /// When they did it, by Slack's clock: the order it is given in.
    pub said_at: DateTime<Utc>,
    pub workspace: String,
    pub channel: String,
    pub thread: String,
    pub done: SlackDone,
}

/// A [`NewSlackLine`] kept, claimed by `holder` to be given.
#[derive(Debug, Clone, PartialEq)]
pub struct SlackLine {
    pub id: i64,
    pub line: NewSlackLine,
    /// What the conversation is to be told of its files that it can't see,
    /// once they were fetched.
    pub missed: Option<Vec<String>>,
    /// Those of its files it can see, once they were fetched and are held by
    /// reference.
    pub fetched: Option<Vec<SessionAttachment>>,
    /// How often it was claimed, this time included.
    pub tries: i32,
    pub taken_in_at: DateTime<Utc>,
    /// Since when no replica that claimed it could reach Slack for its files.
    pub unfetched_since: Option<DateTime<Utc>>,
    pub holder: Uuid,
}

/// What waits in a conversation's Slack line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LineWaits {
    /// Whether a claim on any of it holds.
    pub held: bool,
    /// Since when the longest waiting has.
    pub since: DateTime<Utc>,
}

text_enum!(SetBy {
    Desk => "desk",
    Chat => "chat",
});

/// The person's own update settings for a conversation whose boss's config
/// isn't theirs: only the keys they set, by their `[oversight.updates]`
/// names, laid over the boss's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateSettings {
    pub conversation: Uuid,
    pub settings: serde_json::Map<String, serde_json::Value>,
    pub updated_at: DateTime<Utc>,
    pub updated_by: SetBy,
}

text_enum!(HeldKind {
    Problem => "problem",
    Finished => "finished",
    Progress => "progress",
    Routine => "routine",
    NeedsYou => "needs_you",
    Stopped => "stopped",
    Decision => "decision",
});

text_enum!(Keeping {
    Hold => "hold",
    Keep => "keep",
});

/// What the hub held back from the person in place of telling them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Held {
    pub id: Uuid,
    pub conversation: Uuid,
    pub kind: HeldKind,
    /// Held for the next roundup, or kept for when the person asks and
    /// counted in it.
    pub keeping: Keeping,
    /// `session:<id>` or `item:<id>`.
    pub about: Option<String>,
    pub text: String,
    /// A needs-you card, as it would have been posted.
    pub card: Option<serde_json::Value>,
    pub at: DateTime<Utc>,
    /// The roundup it was folded into.
    pub roundup: Option<Uuid>,
    /// When its card was answered meanwhile, so no roundup says it.
    pub settled_at: Option<DateTime<Utc>>,
}

impl Held {
    /// Whether no roundup took it and none settled it.
    pub fn is_open(&self) -> bool {
        self.roundup.is_none() && self.settled_at.is_none()
    }
}

text_enum!(RoundupState {
    Due => "due",
    Posting => "posting",
    Told => "told",
    Skipped => "skipped",
});

/// One roundup slot of a conversation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoundupSlot {
    pub id: Uuid,
    pub conversation: Uuid,
    /// Its time (RFC 3339), or `now:<id>` or `flush:<id>`.
    pub slot: String,
    /// Due, being posted (`Posting`) by its boss or, as the boss didn't
    /// tell it in time, plainly by a replica, told, or skipped with nothing
    /// to say.
    pub state: RoundupState,
    pub due_at: DateTime<Utc>,
    /// When its boss or a replica claimed posting it: what the claim is
    /// known by.
    pub claimed_at: Option<DateTime<Utc>>,
    pub told_at: Option<DateTime<Utc>>,
    /// The DM row it was told as.
    pub row_id: Option<String>,
    /// Told in the boss's own words.
    pub by_boss: bool,
}

impl RoundupSlot {
    /// What the notice of the roundup `slot` is known by.
    pub fn dedupe(slot: &str) -> String {
        format!("roundup:{slot}")
    }

    /// Whether it is late: due before `due_before` and not told, or claimed
    /// before `lapsed_before` and never told.
    pub fn late(&self, due_before: DateTime<Utc>, lapsed_before: DateTime<Utc>) -> bool {
        match self.state {
            RoundupState::Due => self.due_at < due_before,
            RoundupState::Posting => self.claimed_at.is_some_and(|at| at < lapsed_before),
            RoundupState::Told | RoundupState::Skipped => false,
        }
    }
}

/// `row`, which must be `conversation`'s: an id is never shared between
/// two conversations.
fn owned_by<T>(row: T, conversation: Uuid, of: impl Fn(&T) -> Uuid) -> Result<T> {
    match of(&row) == conversation {
        true => Ok(row),
        false => Err(eyre!("the id is another boss conversation's")),
    }
}

/// The note of the person's words marked by [`BossStore::leave`]: open, given
/// to no round ([`Notice::left`]), and for their person to be told of.
pub const LEFT: &str = "left";

/// What a retired child with a Slack thread is owed: one line there
/// saying its work moved to main ([`BossStore::retire`]).
pub const CLOSING_LINE: &str = "retired:slack";

/// What the open work a channel the person stopped held waits on once
/// [`BossStore::retire`] hands it back to main: never carried on until
/// they say.
pub const STOPPED_WAITS_ON: &str =
    "the person: they stopped the channel it was in, so carry it on only once they say so";

/// Whether a notice kept under a `dedupe`, given that, tells of the same
/// event as one to be recorded ([`BossStore::record_unless`]).
pub type SameEvent<'a> = dyn Fn(&str) -> bool + Send + Sync + 'a;

#[async_trait]
pub trait BossStore: Send + Sync {
    /// The store's clock, which every time it keeps is read on: a time
    /// compared with one it kept, such as [`BossStore::person_words`]'s
    /// `since`, is taken from here, never from a replica's own clock.
    async fn now(&self) -> Result<DateTime<Utc>>;

    /// The conversation for `key`, made with `id` when there is none: one
    /// made while its person has stopped all theirs is paused for it.
    async fn ensure(&self, id: Uuid, key: &BossKey) -> Result<Conversation>;
    async fn conversation(&self, id: Uuid) -> Result<Option<Conversation>>;
    async fn find(&self, key: &BossKey) -> Result<Option<Conversation>>;
    /// The child of `parent`, a main conversation, for the work `item` or,
    /// with none, the thread on `anchor`, made with `id` when there is none,
    /// as builds before channels were retired (DW-1231 §3.5) made the rows a
    /// sweep now retires. An error when `parent` is a child itself, when the
    /// child its key names is another conversation's, or when one would be
    /// made while [`MAX_OPEN`](crate::boss::channels::MAX_OPEN) are open
    /// beside it already.
    #[cfg(test)]
    async fn ensure_child(
        &self,
        id: Uuid,
        parent: &Conversation,
        item: Option<Uuid>,
        anchor: &str,
    ) -> Result<Conversation>;
    /// The helper of `parent`, a main conversation, for its ask `ask`, its
    /// view the thread on `anchor`: made with `id` when there is none, or
    /// the open or retired thread `id` is, adopted (a retired one opened
    /// again while there is room); else the helper `id` is already, made
    /// for another of the person's asks on the same thread. An error when
    /// `parent` is a child, `ask` has a channel, `id` is another's, or
    /// [`MAX_OPEN`](crate::boss::channels::MAX_OPEN) are open beside it: one
    /// helper an ask, and one a thread, however many replicas start it.
    async fn ensure_helper(
        &self,
        id: Uuid,
        parent: &Conversation,
        ask: Uuid,
        anchor: &str,
    ) -> Result<Conversation>;
    /// Starts the helper `id` once more, as it stood when it had been
    /// started `starts` times ([`Child::starts`]), in one step: opened (one
    /// that ended taken up for `ask`, its key and work moved onto it), its
    /// ask `ask` handed to it, the notices `given` (its brief, and the
    /// person's words that started it) recorded for it and its pauses of
    /// [`PauseWhy::STARTED`] lifted. The helper as it
    /// is now, or `None` when another start came first, it is open and at
    /// work on `ask` already (it holds it and has notices not done), the
    /// person's words in `given` were recorded for another of its family
    /// already (one never started put by then, ended and for no ask), or it
    /// is no helper; an error when `ask` can't be handed to it.
    async fn start_helper(
        &self,
        id: Uuid,
        starts: i64,
        ask: Uuid,
        given: &[NewNotice],
    ) -> Result<Option<Conversation>>;
    /// Ends the helper `id`, as it stood when it had been started `starts`
    /// times, in one step: archived, each question it left
    /// ([`Notice::asked_left`], a claim to give it the person lapsed before
    /// `lapsed_before`), but for those `settled` names, asked of its main
    /// and looked past, while one a replica gives the person now is left to
    /// it; each notice of its not done that `told` words for its main
    /// recorded there, oldest first, each watch's end as well as it ended,
    /// and the person's words among them an ask of main's unless they have
    /// one, so they are owed until they are answered: one dropped, or
    /// closed by what answered them or by another that had it, is told main
    /// no more, and one it marked done any other way is opened again,
    /// unreplied, at its next revision, its work wait kept as it was, as
    /// that work may still go on;
    /// what it holds handed back to main with the sessions on it, and every
    /// notice of its not done left done with `note`. The helper as it is now
    /// and whether main was told or asked anything, or `None` when it was
    /// started again since or is no helper.
    async fn end_helper(
        &self,
        id: Uuid,
        starts: i64,
        note: &str,
        settled: &[i64],
        lapsed_before: DateTime<Utc>,
        told: &(dyn for<'n> Fn(&'n Notice) -> Option<NewNotice> + Send + Sync),
    ) -> Result<Option<(Conversation, bool)>>;
    /// The Watch of `parent`, a main conversation, on `anchor`, made with
    /// `id` when it has none and opened again when it was done or archived:
    /// never counted among its open children.
    async fn ensure_watch(
        &self,
        id: Uuid,
        parent: &Conversation,
        anchor: &str,
    ) -> Result<Conversation>;
    /// `parent`'s children, oldest first: those archived too when
    /// `archived`.
    async fn children(&self, parent: Uuid, archived: bool) -> Result<Vec<Conversation>>;
    /// Whether [`retire`](Self::retire) has a child of `main`'s to retire,
    /// claims lapsed before `lapsed_before`, read without a lock.
    async fn retire_due(&self, main: Uuid, lapsed_before: DateTime<Utc>) -> Result<bool>;
    /// `main`'s ended helpers, oldest first, that hold a question
    /// [`Notice::asked_open`] since `lapsed_before`: one an earlier build
    /// ended, or whose replica stopped while it gave the person one.
    async fn helpers_left(
        &self,
        main: Uuid,
        lapsed_before: DateTime<Utc>,
    ) -> Result<Vec<Conversation>>;
    /// Retires `main`'s channels and plain threads (DW-1231 §3.5) in one
    /// step, under its family's hand lock, so however many replicas retire
    /// it at once each is retired once: each child neither a helper nor the
    /// Watch that isn't retired, or was opened, handed work, sent a notice
    /// or left a question unanswered since, archived and marked retired,
    /// its work kept as [`Child::retired_item`] and let go of so a helper
    /// may take it up; what it acts on handed back to main with the sessions
    /// on it, and its charges main's; each question it left
    /// ([`Notice::asked_left`], a claim to give it the person lapsed before
    /// `lapsed_before`), but for those `settled` names, asked of main and
    /// looked past, while one a replica gives the person now is left to it,
    /// and the child retired again once that claim lapses; each notice of
    /// its not done that `told` words for main recorded there, oldest
    /// first, from the phone it came from, the person's words an ask of
    /// main's unless they have one, as [`BossStore::end_helper`] tells
    /// them, and left done with `note`; and,
    /// retired for the first time, not archived already, with a Slack
    /// thread, owed [`CLOSING_LINE`]. What came back open from a child the
    /// person stopped ([`Conversation::stopped_by_person`]) is left waiting
    /// on [`STOPPED_WAITS_ON`] when open or under way. Then the notice
    /// `back` words of the open work that came back, but for what is under
    /// other open work that came back, to carry on and stopped by the
    /// person apart, when it words one, recorded in main. The children it
    /// retired, as they are now: none when there were none to retire.
    async fn retire(
        &self,
        main: Uuid,
        note: &str,
        settled: &[i64],
        lapsed_before: DateTime<Utc>,
        told: &(dyn for<'n> Fn(&'n Conversation, &'n Notice) -> Option<NewNotice> + Send + Sync),
        back: &(dyn for<'w> Fn(&'w [WorkItem], &'w [WorkItem]) -> Option<NewNotice> + Send + Sync),
    ) -> Result<Vec<Conversation>>;
    /// Moves the child `id` to `state`, from when it is done or archived
    /// first: the child as it is now, or `None` when there is no such child
    /// or it is retired.
    async fn set_channel_state(
        &self,
        id: Uuid,
        state: ChannelState,
    ) -> Result<Option<Conversation>>;
    /// Archives, in one statement, each done child whose time is up: its
    /// work, with a ticket, closed, or the child done before `done_before`;
    /// never one paused while its family's channels are off. How many.
    async fn archive_due(&self, done_before: DateTime<Utc>) -> Result<u64>;
    /// Has `to`, the root of `item`'s family or an open child of it, act on
    /// `item`, everything under it and the sessions holding any of them, at
    /// once; but for one that holds open work still of the child the root
    /// takes `item` from, which goes on hearing it. Whether it did: not when
    /// there is no such item, or `to` is neither.
    async fn hand(&self, item: Uuid, to: Uuid) -> Result<bool>;
    /// [`hand`](Self::hand), only while `from` acts on `item` (`None`: its
    /// root), so of two asking at once one hands it, and only what of it
    /// `from` acts on, so what was handed elsewhere stays: whether it did.
    async fn hand_from(&self, item: Uuid, from: Option<Uuid>, to: Uuid) -> Result<bool>;
    /// Charges `conversation` of the family of `root` with `session` unless
    /// one is already: the charge that holds now.
    async fn charge(&self, session: &str, conversation: Uuid, root: Uuid) -> Result<Charge>;
    /// The charge on `session`, if any.
    async fn charged_to(&self, session: &str) -> Result<Option<Charge>>;
    /// The charges on `conversation`, oldest first.
    async fn charges_of(&self, conversation: Uuid) -> Result<Vec<Charge>>;
    /// `person`'s main conversations; their children are each one's
    /// [`children`](Self::children).
    async fn of_person(&self, person: &str) -> Result<Vec<Conversation>>;
    /// Counts a turn begun; its number.
    async fn begin_turn(&self, id: Uuid) -> Result<i64>;
    /// Pauses the conversation for `why`; under the person's stop of all
    /// their conversations, beneath it ([`PauseWhy::goes_beneath`]), said
    /// as outranked.
    async fn pause(&self, id: Uuid, why: PauseWhy, until: Option<DateTime<Utc>>)
        -> Result<Pausing>;
    /// Pauses the conversation for the person's Stop, or, when words of
    /// theirs after the notice `seq` wait, none marked [`LEFT`], leaves it
    /// as it is: whether it is stopped. It is in one step, so no Stop but the person's own is ever
    /// there to lift.
    async fn stop_unless_said_since(&self, id: Uuid, seq: i64) -> Result<bool>;
    /// Pauses the helper `id` for the person's Stop, as it stood when it had
    /// been started `starts` times ([`Child::starts`]), in one step: whether
    /// it did, not when it has ended or was started again since.
    async fn stop_helper(&self, id: Uuid, starts: i64) -> Result<bool>;
    /// Lifts the pause when it is for one of `whys`, or the one the
    /// person's stop of all their conversations holds beneath it: the pause
    /// lifted, when none is left.
    async fn resume(&self, id: Uuid, whys: &[PauseWhy]) -> Result<Option<Pause>>;
    /// Those whose pause has an end that has passed.
    async fn lapsed(&self) -> Result<Vec<Conversation>>;
    async fn go_on(&self, id: Uuid, until: Option<DateTime<Utc>>) -> Result<()>;
    async fn set_reseed(&self, id: Uuid, owed: bool) -> Result<()>;
    /// Marks classic state imported; true only the first time.
    async fn mark_imported(&self, id: Uuid) -> Result<bool>;
    /// Lifts the pause for its boss's settings off `main`, a main
    /// conversation as its boss's sweep read it, and off its children, all
    /// at once: those it lifted. `None`, nothing changed, when another sweep
    /// handed it back since ([`Conversation::handed_back_since`]).
    async fn switch_on(&self, main: &Conversation) -> Result<Option<Vec<Uuid>>>;
    /// Pauses `main`, a main conversation, for its boss's settings and owes
    /// it its classic state again, its children paused with it, and moves
    /// them all to the scope `aside` when given, all at once: a
    /// [`switch_on`](Self::switch_on) of it comes whole before or after. One
    /// another sweep moved since `main` was read stays where it is.
    async fn switch_off(&self, main: &Conversation, aside: Option<&str>) -> Result<()>;
    /// Owes the conversation its classic state again: it was handed back.
    #[cfg(test)]
    async fn owe_import(&self, id: Uuid) -> Result<()>;
    /// Moves the conversation to `scope` of its agent and person, out of its
    /// key's way, its children with it; an error when another has that key.
    #[cfg(test)]
    async fn rescope(&self, id: Uuid, scope: &str) -> Result<()>;
    /// Counts a failed turn; the failures in a row now.
    async fn failed(&self, id: Uuid, error: &str) -> Result<i32>;
    /// Ends a run of failures; how many there were.
    async fn succeeded(&self, id: Uuid) -> Result<i32>;
    /// Stops all of `person`'s conversations, and each one made while the
    /// stop lasts, each pause it takes the place of kept beneath it, or
    /// lifts that stop, those pauses back: the conversations it changed.
    async fn stop_person(&self, person: &str, stopped: bool) -> Result<Vec<Conversation>>;
    /// Since when `person` has stopped all their conversations.
    async fn person_stopped(&self, person: &str) -> Result<Option<DateTime<Utc>>>;
    /// Everyone with a conversation, and how many main ones each has.
    async fn people(&self) -> Result<Vec<(String, u64)>>;
    /// Removes the person's conversations and all they hold.
    async fn forget_person(&self, person: &str) -> Result<u64>;
    /// Gives `from`'s conversations to `to`. One whose key `to` already has
    /// is kept beside it, its scope marked with `tag`. They are stopped as
    /// `to` is: `from`'s stop goes with `from`.
    async fn reassign_person(&self, from: &str, to: &str, tag: &str) -> Result<u64>;

    /// Records a notice, as from the phone speaking
    /// ([`workforce_desk::phone::speaker`]) when one is; its `seq`, or
    /// `None` when its `dedupe` was there.
    async fn record(&self, notice: &NewNotice) -> Result<Option<i64>>;
    /// [`BossStore::record`], unless a notice kept for its conversation
    /// whose `dedupe` begins with `prefix` is the same event by `same`,
    /// given that `dedupe`: `None` then too. However many replicas record
    /// one event at once, under whatever keys, it is one row.
    async fn record_unless(
        &self,
        notice: &NewNotice,
        prefix: &str,
        same: &SameEvent<'_>,
    ) -> Result<Option<i64>>;
    /// The notice recorded for `conversation` known by `dedupe`, whatever
    /// became of it since, until it is pruned.
    async fn noticed(&self, conversation: Uuid, dedupe: &str) -> Result<Option<Notice>>;
    /// The person's words
    /// ([`persons_words`](crate::boss::channels::persons_words)) in any
    /// conversation of `agent` with `person`, those it no longer runs too,
    /// whose key is or ends in `id`, oldest first: those sent under it, and
    /// a child's copy of them in main, never what else a child told of them.
    /// Until they are pruned.
    async fn words_known(&self, agent: &str, person: &str, id: &str) -> Result<Vec<Notice>>;
    /// The child of `main`'s, ended and archived ones too, that a notice
    /// known by `dedupe` was recorded for, the first when more were; until
    /// it is pruned.
    async fn noticed_beside(&self, main: Uuid, dedupe: &str) -> Result<Option<Uuid>>;
    /// Records `notice` for its conversation while that is a helper at
    /// work, its end waiting until it is: whether it wasn't recorded
    /// already, `None` when the conversation is no open helper or another
    /// of its family has it recorded already.
    async fn record_open(&self, notice: &NewNotice) -> Result<Option<bool>>;
    /// The oldest `limit` pending notices.
    async fn pending(&self, conversation: Uuid, limit: usize) -> Result<Vec<Notice>> {
        self.pending_of(conversation, None, limit).await
    }
    /// [`BossStore::pending`], of `kinds` alone when given.
    async fn pending_of(
        &self,
        conversation: Uuid,
        kinds: Option<&[NoticeKind]>,
        limit: usize,
    ) -> Result<Vec<Notice>>;
    /// [`BossStore::pending`], those `heard` takes alone
    /// ([`super::inbox::Heard`]).
    async fn pending_heard(
        &self,
        conversation: Uuid,
        heard: super::inbox::Heard,
        limit: usize,
    ) -> Result<Vec<Notice>>;
    /// Hands `watch` the notices pending for `main` whose lane is Watch's
    /// ([`super::inbox::lane`]), in one step any replica may take however
    /// often: one already there by its `dedupe`, or that `watch` told main
    /// itself, is done instead. How many it handed.
    async fn hand_to_watch(&self, main: Uuid, watch: Uuid) -> Result<u64>;
    /// Marks those of `seqs` still pending as given to `turn`; those it marked.
    async fn give(&self, conversation: Uuid, seqs: &[i64], turn: &str) -> Result<Vec<i64>>;
    /// What `turn` and its follow-ups were given, oldest first, settled
    /// since or not.
    async fn given(&self, conversation: Uuid, turn: &str) -> Result<Vec<Notice>>;
    /// Leaves its notice known by `dedupe` done, with `note`, while no turn
    /// has it: whether this call did.
    async fn take_back(&self, conversation: Uuid, dedupe: &str, note: &str) -> Result<bool>;
    /// The phones whose words its running turn was given.
    async fn phones_in(&self, conversation: Uuid) -> Result<Vec<Uuid>>;
    /// Marks what `turn` was given done.
    async fn settle(&self, conversation: Uuid, turn: &str) -> Result<u64>;
    /// Gives `to` the person's words `from` and its follow-ups were given
    /// and settled, for a turn that answers them; how many. What else they
    /// were given and settled is `to`'s from then on too, still done.
    async fn regive(&self, conversation: Uuid, from: &str, to: &str) -> Result<u64>;
    /// Returns what `turn` was given to pending, its turn having ended
    /// unkept; with no `turn`, what every turn was given, its claim having
    /// been found stale. What came to it with [`BossStore::regive`] goes
    /// back whole, the done with the rest.
    async fn release(&self, conversation: Uuid, turn: Option<&str>) -> Result<u64>;
    /// Returns what `turn` was given to pending as never given, as it never
    /// reached the boss.
    async fn withdraw(&self, conversation: Uuid, turn: &str) -> Result<u64>;
    /// The person's words the model may not have seen: still pending, or
    /// given after `since`, a time read from [`BossStore::now`].
    async fn person_words(&self, conversation: Uuid, since: DateTime<Utc>) -> Result<Vec<Notice>>;
    /// Whether its turn `turn`, its follow-ups with it, was given the
    /// person's own words and nothing else: words given again count only
    /// when nothing else went back to be given again since they came.
    async fn heard(&self, conversation: Uuid, turn: &str) -> Result<bool>;
    /// Unpaused conversations with a notice pending, or given to a turn, for
    /// longer than `age`: one a kick missed, or whose turn was lost with its
    /// replica. A routine channel notice pending wakes none: it waits for
    /// its conversation's next turn.
    async fn waiting(&self, age: Duration) -> Result<Vec<Conversation>>;
    /// Up to `limit` of its `asked` notices the hub hasn't looked past yet,
    /// oldest first.
    async fn open_asks(&self, conversation: Uuid, limit: usize) -> Result<Vec<Notice>>;
    /// Its `asked` notices not looked past or not done, oldest first: all a
    /// close may ask of its main ([`Notice::asked_left`]).
    async fn unfinished_asks(&self, conversation: Uuid) -> Result<Vec<Notice>>;
    /// Claims its `asked` notice `seq`, not looked past and claimed by no
    /// replica since `lapsed_before`, to give it to the person; whether
    /// this call claimed it, so of every replica claiming one only one is
    /// told it did.
    async fn claim_ask(
        &self,
        conversation: Uuid,
        seq: i64,
        lapsed_before: DateTime<Utc>,
    ) -> Result<bool>;
    /// Marks its `asked` notice `seq` looked past; whether this call did.
    async fn mark_waited(&self, conversation: Uuid, seq: i64) -> Result<bool>;
    /// What `conversation` holds now.
    async fn tally(&self, conversation: Uuid) -> Result<Tally>;
    /// Leaves every notice not done done, with `note`.
    async fn hand_back(&self, conversation: Uuid, note: &str) -> Result<u64>;
    /// [`hand_back`](Self::hand_back), but for the person's words
    /// ([`persons_words`](crate::boss::channels::persons_words)): those stay
    /// as they are, marked [`LEFT`].
    async fn leave(&self, conversation: Uuid, note: &str) -> Result<()>;
    /// Marks the notice `seq` [`LEFT`] while no round was ever given it:
    /// whether it is now.
    async fn mark_left(&self, seq: i64) -> Result<bool>;
    /// The notices marked [`LEFT`] and not done in `main` or a child of its,
    /// archived or not, oldest first.
    async fn words_left(&self, main: Uuid) -> Result<Vec<Notice>>;
    /// Leaves the notice `seq` done with `note`, and no turn's any more, so
    /// nothing gives it again: whether it wasn't done yet.
    async fn close_words(&self, seq: i64, note: &str) -> Result<bool>;
    /// [`close_words`](Self::close_words) of the notices `seqs` in the
    /// family of `main`, one message's that no round had, and with them, in
    /// one step, drops the ask of each while nothing was done on it
    /// ([`untouched`](crate::boss::work::asks::AskOfWords::untouched)). The
    /// person's own words with none yet are left a dropped one, so none is
    /// added after.
    async fn close_unheard(&self, main: Uuid, seqs: &[i64], note: &str) -> Result<()>;
    /// Deletes the notices done, the watches ended, the roundups told or
    /// skipped (with the held rows folded into them) and the held rows
    /// settled, before `before`, and the charges made before it that went
    /// stale: an ask, or a session no hub sees running that holds no open
    /// work of its family; and what was kept in a Slack line before it, its
    /// boss not having been back to be given it; and the turn digests
    /// recorded before it whose card is settled; and the asks checked
    /// last before it.
    async fn prune(&self, before: DateTime<Utc>) -> Result<u64>;

    /// Keeps `digest` unless its id is kept already: whether this call did.
    async fn record_digest(&self, digest: &NewDigest) -> Result<bool>;
    /// The turn digests of `ids` that are kept.
    async fn digests(&self, ids: &[Uuid]) -> Result<Vec<TurnDigest>>;
    /// `session`'s last `limit` turn digests, newest first.
    async fn digests_of(&self, session: Uuid, limit: usize) -> Result<Vec<TurnDigest>>;
    /// The newest turn digest of each of `sessions` that has one.
    async fn latest_digests(&self, sessions: &[Uuid]) -> Result<Vec<TurnDigest>>;
    /// The newest turn digest of each session `conversation` heard of, in
    /// a notice recorded after `since`, a turn of that ended after it.
    async fn heard_digests(
        &self,
        conversation: Uuid,
        since: DateTime<Utc>,
    ) -> Result<Vec<TurnDigest>>;
    /// Claims up to `limit` turn digests whose card is owed, oldest first:
    /// pending, or claimed longer than `stale` ago and never finished. Each
    /// claim counts an attempt; of every replica claiming at once, each
    /// digest goes to one.
    async fn claim_digests(&self, limit: usize, stale: Duration) -> Result<Vec<TurnDigest>>;
    /// Finishes the claim made at `claimed_at` on the digest `id`: ready
    /// with `card`, or with none pending again, plain once
    /// [`DIGEST_ATTEMPTS`] were made. Where it stands now, or `None` when
    /// that claim no longer held.
    async fn finish_digest(
        &self,
        id: Uuid,
        claimed_at: DateTime<Utc>,
        card: Option<&Digest>,
    ) -> Result<Option<DigestState>>;
    /// The notices that tell of the turn digest `id`, oldest first.
    async fn digest_notices(&self, id: Uuid) -> Result<Vec<Notice>>;

    /// Stamps `sessions` as all `holder` runs, each stamp holding for
    /// `holds` unless renewed: a session it stamped before and leaves out
    /// now is no longer its, and every stamp past its hold goes.
    async fn seen_running(&self, sessions: &[Uuid], holder: &str, holds: Duration) -> Result<()>;
    /// The sessions some holder's stamp says run now.
    async fn running(&self) -> Result<HashSet<Uuid>>;

    /// Opens `watch` unless the conversation has `max_open` open already, or
    /// an open one that waits on the same ([`Watch::same_wait`]). An id
    /// another conversation's watch has is an error.
    async fn open_watch(&self, watch: &Watch, max_open: usize) -> Result<Opened>;
    /// The conversation's open watches, oldest first.
    async fn watches(&self, conversation: Uuid) -> Result<Vec<Watch>>;
    /// Takes up to `limit` open watches due a poll, every replica's poll
    /// excluded from them for `lease`.
    async fn take_due_watches(&self, lease: Duration, limit: usize) -> Result<Vec<Watch>>;
    /// Records a poll; the next is due `after` from now.
    async fn polled(&self, id: Uuid, failures: i32, after: Duration) -> Result<()>;
    /// Ends an open watch, `well` or not, and records `notice` with it, at
    /// once; the notice's `seq`, or `None` when it had ended already.
    async fn end_watch(
        &self,
        id: Uuid,
        outcome: &str,
        well: bool,
        notice: &NewNotice,
    ) -> Result<Option<i64>>;
    /// Ends `conversation`'s open watch `id` as the boss asked, with no
    /// notice: it knows. Whether there was one.
    async fn cancel_watch(&self, conversation: Uuid, id: Uuid, outcome: &str) -> Result<bool>;

    /// Adds `item`; the one there already when its id or its `source` is in
    /// its conversation. An id another conversation's item has is an error.
    /// An item under another is acted on by whoever acts on its parent;
    /// one under none by the child it says, or its conversation, which has
    /// it too when that child is a helper that ended.
    async fn add_item(&self, item: &WorkItem) -> Result<WorkItem>;
    /// Saves `item`'s changes while the conversation acting on it is still
    /// the one it says; `None` when there is no such item, or another
    /// conversation of its family took it meanwhile. A save neither sets
    /// nor lets go a wait on the work for it (its waits on and due time):
    /// only a wait on something else said in their place replaces it.
    async fn save_item(&self, item: &WorkItem) -> Result<Option<WorkItem>>;
    /// [`save_item`](Self::save_item), the root of its family taking it in
    /// the same step from the child that acts on it, with what of
    /// everything under it that child acts on and the sessions, as
    /// [`hand`](Self::hand) takes them: the item as it is now.
    async fn save_taken(&self, item: &WorkItem) -> Result<Option<WorkItem>>;
    /// Names the item `id` of `conversation`'s list `name`, whoever acts on
    /// it, its title left as it is: the item as it is now, or `None` when
    /// there is no such item.
    async fn name_item(&self, id: Uuid, conversation: Uuid, name: &str)
        -> Result<Option<WorkItem>>;
    /// Forgets the item `id` while no conversation acts on it, none is
    /// for it, and nothing is under it: whether it did.
    async fn forget_unheld(&self, id: Uuid) -> Result<bool>;
    /// The conversation's items, ordered by position, then age.
    async fn items(&self, conversation: Uuid, open_only: bool) -> Result<Vec<WorkItem>>;
    async fn item(&self, id: Uuid) -> Result<Option<WorkItem>>;
    /// Up to `limit` items whose `due` notice is owed, earliest first.
    async fn due_items(&self, limit: usize) -> Result<Vec<WorkItem>>;
    /// Marks the open item's `due_at` told and records `notice`, for the
    /// conversation acting on it, with it, at once; the notice's `seq`, or
    /// `None` when it was told already, its `due_at` moved, or it is done
    /// or dropped.
    async fn fire_due(
        &self,
        id: Uuid,
        due_at: DateTime<Utc>,
        notice: &NewNotice,
    ) -> Result<Option<i64>>;

    /// Has the open item come back to the boss to carry on at `at`, unless
    /// it is owed at another time than `was` (at none, for none); whether
    /// this call owed it, so one call of any replica's does.
    async fn carry(&self, id: Uuid, was: Option<DateTime<Utc>>, at: DateTime<Utc>) -> Result<bool>;
    /// Has the open item `was` wait as `to` says, unless it changed since
    /// it was read as `was`, its state, holder or watch included; whether
    /// it was so, so of replicas changing it at once one does.
    async fn rewait(&self, was: &WorkItem, to: &WorkWait) -> Result<bool>;
    /// Closes the open item `was` as done at `at`, shown by `evidence`,
    /// unless its wait changed since it was read as `was`, or another
    /// conversation of its family took it; whether it did.
    async fn close_item(&self, was: &WorkItem, evidence: &str, at: DateTime<Utc>) -> Result<bool>;
    /// Has the open item the boss holds, owed at `carry_at`, wait on the
    /// person for `waits_on`, come back no times yet and owed at no time:
    /// should it stall again, it comes back afresh. Whether it was still so.
    async fn leave_to_person(
        &self,
        id: Uuid,
        carry_at: DateTime<Utc>,
        waits_on: &str,
    ) -> Result<bool>;
    /// Has the boss replied to the person on the items `ids` at `at`.
    async fn replied(&self, ids: &[Uuid], at: DateTime<Utc>) -> Result<()>;
    /// Has the boss not replied to the person on the items `ids`.
    async fn unreplied(&self, ids: &[Uuid]) -> Result<()>;
    /// Up to `limit` items owed back to the boss by now, earliest first,
    /// of conversations not paused: one closed since is owed only to be let
    /// be.
    async fn carried_items(&self, limit: usize) -> Result<Vec<WorkItem>>;
    /// Takes the item's carry owed at `carry_at` and, with `notice` while
    /// it is open, counts it, records the notice and forgets the work it
    /// waited on, at once; the notice's `seq`, or `None` when none was
    /// recorded or the carry was taken already.
    async fn fire_carry(
        &self,
        id: Uuid,
        carry_at: DateTime<Utc>,
        notice: Option<&NewNotice>,
    ) -> Result<Option<i64>>;

    /// The conversation's Slack thread, opened or being opened.
    async fn slack_thread(&self, conversation: Uuid) -> Result<Option<SlackThread>>;
    /// The opened thread `ts` of the DM `channel` in `workspace`.
    async fn slack_thread_at(
        &self,
        workspace: &str,
        channel: &str,
        ts: &str,
    ) -> Result<Option<SlackThread>>;
    /// Claims the opening of the conversation's thread in the DM `channel`
    /// of `workspace`: it has none, or one whose opening was claimed before
    /// `lapsed_before` and never finished. The claim, when this call made
    /// it, so of every replica claiming it only one is told it did.
    async fn claim_slack_thread(
        &self,
        conversation: Uuid,
        workspace: &str,
        channel: &str,
        lapsed_before: DateTime<Utc>,
    ) -> Result<Option<DateTime<Utc>>>;
    /// Marks the thread claimed at `claimed_at` opened at `ts`; whether that
    /// claim still held it.
    async fn open_slack_thread(
        &self,
        conversation: Uuid,
        claimed_at: DateTime<Utc>,
        ts: &str,
    ) -> Result<bool>;
    /// Drops `thread` while it is as read; whether this call dropped it.
    async fn drop_slack_thread(&self, thread: &SlackThread) -> Result<bool>;

    /// Keeps `line` until it is given; whether it wasn't kept already.
    async fn put_line(&self, line: &NewSlackLine) -> Result<bool>;
    /// Claims for `holder`, for `lease` unless renewed, the oldest of what
    /// waits in the conversation's Slack line: `None` when nothing does, or
    /// while a claim on any of it holds.
    async fn take_line(
        &self,
        conversation: Uuid,
        holder: Uuid,
        lease: Duration,
    ) -> Result<Option<SlackLine>>;
    /// Has `holder`'s claim on the line `id` hold for `lease` from now;
    /// whether it still held.
    async fn renew_line(&self, id: i64, holder: Uuid, lease: Duration) -> Result<bool>;
    /// Counts that `holder`, which can reach Slack, begins to fetch the files
    /// of the line `id`: how often that was begun and not let go of, now
    /// included. `None` when `holder` no longer claims it.
    async fn fetching_line(&self, id: i64, holder: Uuid) -> Result<Option<i32>>;
    /// Keeps what the conversation is to be told of the files of the line
    /// `id` it can't see, and the `fetched` ones, each held by reference;
    /// whether `holder` still claims it.
    async fn note_line(
        &self,
        id: i64,
        holder: Uuid,
        missed: &[String],
        fetched: Option<&[SessionAttachment]>,
    ) -> Result<bool>;
    /// Lets `holder`'s claim on the line `id` go, its try not counted, nor
    /// the fetching it had begun: `unreached` when Slack couldn't be reached
    /// for its files, so none was. Whether
    /// `holder` still claimed it.
    async fn leave_line(&self, id: i64, holder: Uuid, unreached: bool) -> Result<bool>;
    /// Drops the line `id`, given; whether `holder` still claimed it.
    async fn drop_line(&self, id: i64, holder: Uuid) -> Result<bool>;
    /// How the conversation's Slack line waits: `None` when nothing does.
    async fn line_waits(&self, conversation: Uuid) -> Result<Option<LineWaits>>;
    /// The conversations with something kept before `before` in their Slack
    /// line, and no claim on any of it that holds.
    async fn lines_waiting(&self, before: DateTime<Utc>) -> Result<Vec<Uuid>>;

    /// The person's own update settings for the conversation.
    async fn update_settings(&self, conversation: Uuid) -> Result<Option<UpdateSettings>>;
    /// Sets the person's own update settings for the conversation to
    /// `settings`, as `by` changed them, while they are still `was` (None:
    /// it has none): what they are now, or None when another change came
    /// first.
    async fn set_update_settings(
        &self,
        conversation: Uuid,
        was: Option<&serde_json::Map<String, serde_json::Value>>,
        settings: &serde_json::Map<String, serde_json::Value>,
        by: SetBy,
    ) -> Result<Option<UpdateSettings>>;
    /// Drops them; whether there were any.
    async fn drop_update_settings(&self, conversation: Uuid) -> Result<bool>;

    /// The conversations owed `what`, a word said once in each made before
    /// it was owed: at most `limit`, by id, past `after` when given.
    async fn owed(
        &self,
        what: &str,
        after: Option<Uuid>,
        limit: usize,
    ) -> Result<Vec<Conversation>>;
    /// Records `notice` in its conversation when it is owed `what`, paying
    /// the debt in the same step: whether this call did.
    async fn pay(&self, what: &str, notice: &NewNotice) -> Result<bool>;
    /// Takes `conversation`'s debt of `what` to pay it: whether this call
    /// did, so of replicas paying at once one does.
    async fn claim_owed(&self, conversation: Uuid, what: &str) -> Result<bool>;
    /// Owes `conversation` `what` again, its payment having failed.
    async fn owe_again(&self, conversation: Uuid, what: &str) -> Result<()>;
    /// Notes `matter`, an ask at Act fully, asked now: whether this call
    /// found it not asked within `within` (none asked it, or last longer
    /// ago), so of replicas asked at once one does.
    async fn check_ask(&self, matter: &str, within: Duration) -> Result<bool>;

    /// Keeps `held`, open whatever its `roundup` and `settled_at` say,
    /// unless its id is kept already, or it is a card needing the person
    /// whose `about` an open one of the conversation's has; whether this
    /// call kept it. An id another conversation's row has is an error.
    async fn hold(&self, held: &Held) -> Result<bool>;
    /// Whether a held row was kept as `id`, whatever became of it since.
    async fn was_held(&self, id: Uuid) -> Result<bool>;
    /// The conversation's held rows no roundup took and none settled,
    /// oldest first.
    async fn held(&self, conversation: Uuid) -> Result<Vec<Held>>;
    /// Settles the open held rows `about` of the conversation's family, held
    /// by its main: their card was answered. How many.
    async fn settle_held(&self, conversation: Uuid, about: &str) -> Result<u64>;

    /// Makes the conversation's roundup `slot`, due at `due_at`, unless it
    /// is made already or another of its roundups is still to go: due with
    /// `notice`, for it or one of its children, recorded with it, at once,
    /// or skipped with none. Whether this call made it.
    async fn open_roundup(
        &self,
        conversation: Uuid,
        slot: &str,
        due_at: DateTime<Utc>,
        notice: Option<&NewNotice>,
    ) -> Result<bool>;
    /// The conversation's roundup `slot`.
    async fn roundup_at(&self, conversation: Uuid, slot: &str) -> Result<Option<RoundupSlot>>;
    /// The conversation's last `limit` roundups, latest due first.
    async fn roundups(&self, conversation: Uuid, limit: usize) -> Result<Vec<RoundupSlot>>;
    /// The main conversations with a held row open, or a notice of
    /// [`NoticeKind::ACTIVITY`] recorded since their last roundup was due:
    /// a child's roundup is its main's.
    async fn owing_roundups(&self) -> Result<Vec<Conversation>>;
    /// The notices of [`NoticeKind::ACTIVITY`] of the conversation and its
    /// children recorded after `since` and by `until`, oldest first.
    async fn activity(
        &self,
        conversation: Uuid,
        since: DateTime<Utc>,
        until: DateTime<Utc>,
    ) -> Result<Vec<Notice>>;
    /// The conversations with a roundup late: due before `due_before` and
    /// not told, or claimed before `lapsed_before` and never told.
    async fn late_roundups(
        &self,
        due_before: DateTime<Utc>,
        lapsed_before: DateTime<Utc>,
    ) -> Result<Vec<Conversation>>;
    /// Claims posting up to `limit` of `conversations`' roundups late as
    /// [`BossStore::late_roundups`] says, earliest first: of every replica
    /// claiming one only one is given it.
    async fn claim_roundups(
        &self,
        conversations: &[Uuid],
        due_before: DateTime<Utc>,
        lapsed_before: DateTime<Utc>,
        limit: usize,
    ) -> Result<Vec<RoundupSlot>>;
    /// Claims posting the roundup `id` for its boss while it is due: the
    /// claim, or none once its boss or a replica took it.
    async fn claim_roundup(&self, id: Uuid) -> Result<Option<DateTime<Utc>>>;
    /// Leaves the roundup `id` due again, its post under `claim` having
    /// failed; whether it was.
    async fn release_roundup(&self, id: Uuid, claim: DateTime<Utc>) -> Result<bool>;
    /// Marks the roundup `id` told as the DM row `row_id`, the
    /// conversation's open held rows `folded` as in it, and its notice done
    /// if it was never given, in the conversation or its Watch, at once,
    /// while `claim` holds. Whether it was.
    async fn tell_roundup(
        &self,
        id: Uuid,
        claim: DateTime<Utc>,
        row_id: &str,
        folded: &[Uuid],
    ) -> Result<bool>;

    /// Keeps `transcript` unless a later turn's copy is kept; whether it was.
    async fn keep_transcript(&self, transcript: &Transcript) -> Result<bool>;
    async fn transcript(&self, conversation: Uuid, engine: CliKind) -> Result<Option<Transcript>>;
}

/// The install's store: Postgres when it is on, else this process's memory.
pub async fn open(config: &WorkforceConfig) -> Result<Arc<dyn BossStore>> {
    #[cfg(feature = "postgres")]
    if let Some(pg) = config.postgres.as_ref().filter(|p| p.enabled) {
        return Ok(Arc::new(postgres::PostgresBossStore::new(pg).await?));
    }
    let _ = config;
    Ok(Arc::new(MemoryBossStore::default()))
}

/// The install's kept store, looked for now and never made, for the
/// identity lifecycle: a memory store is only reachable by the process
/// holding it, and goes with it.
async fn kept(config: &WorkforceConfig) -> Result<Option<Arc<dyn BossStore>>> {
    #[cfg(feature = "postgres")]
    if let Some(pg) = config.postgres.as_ref().filter(|p| p.enabled) {
        return Ok(postgres::PostgresBossStore::existing(pg)
            .await?
            .map(|store| Arc::new(store) as Arc<dyn BossStore>));
    }
    let _ = config;
    Ok(None)
}

/// Everyone with a kept conversation, and how many each has.
pub async fn people(config: &WorkforceConfig) -> Result<Vec<(String, u64)>> {
    match kept(config).await? {
        Some(store) => store.people().await,
        None => Ok(Vec::new()),
    }
}

/// The kept conversations of anyone in `names`.
pub async fn of_people(config: &WorkforceConfig, names: &[String]) -> Result<Vec<Conversation>> {
    let Some(store) = kept(config).await? else {
        return Ok(Vec::new());
    };
    let mut theirs = Vec::new();
    for name in names {
        theirs.extend(store.of_person(name).await?);
    }
    Ok(theirs)
}

/// Gives the kept conversations of anyone in `names` to `to`, one whose key
/// `to` has already marked with `tag`; how many moved.
pub async fn reassign_people(
    config: &WorkforceConfig,
    names: &[String],
    to: &str,
    tag: &str,
) -> Result<u64> {
    let Some(store) = kept(config).await? else {
        return Ok(0);
    };
    let mut moved = 0;
    for name in names {
        moved += store.reassign_person(name, to, tag).await?;
    }
    Ok(moved)
}

/// Removes the kept conversations of anyone in `names`; how many went.
pub async fn forget_people(config: &WorkforceConfig, names: &[String]) -> Result<u64> {
    let Some(store) = kept(config).await? else {
        return Ok(0);
    };
    let mut removed = 0;
    for name in names {
        removed += store.forget_person(name).await?;
    }
    Ok(removed)
}
