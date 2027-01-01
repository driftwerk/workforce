//! Runs every boss conversation's turns, on whichever replica takes them:
//! one at a time fleet-wide, woken by a kick or the sweep, given its
//! pending notices oldest first, and given what arrives while it runs.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use chrono_tz::Tz;
use eyre::Result;
use futures::StreamExt;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use workforce_common::marks::Marks;
use workforce_common::oversight::Cadence;
use workforce_common::session::BOARD_HEAD;
use workforce_core::origin::MessageOrigin;
use workforce_desk::update::MentionedUpdate;
use workforce_desk::update_cadence::Saying;
use workforce_desk::update_write::SessionLink;

use super::inbox::{given_as, heard_as, laid_out, next_batch, Heard, ROUND_NOTICES};
use workforce_common::work_use::Work;

use super::channels::Event;
use super::closing::{BossTurn, Closing};
use super::deliver::{self, Carded, Word};
use super::limit::{Round, PAUSES};
use super::store::{BossStore, Conversation, Notice, NoticeKind, PauseWhy, WorkItem};
use super::work::waits;
use super::{roundup, work, Bosses};
use crate::agent_turn::kept::OwedAgain;
use crate::notices::promises::open_lines;
use crate::notices::NoticeStore;

/// How often every replica looks for conversations a kick missed, and how
/// long a notice waits before the sweep takes it.
pub(crate) const SWEEP: Duration = Duration::from_secs(30);
const WAITING: Duration = Duration::from_secs(10);
/// Due items, and asks owed back, told per sweep.
const DUE_PER_SWEEP: usize = 100;
/// How often a replica prunes what boss conversations are done with, and
/// how long that is kept.
const PRUNE_EVERY: Duration = Duration::from_secs(24 * 60 * 60);
const KEPT_FOR: chrono::Duration = chrono::Duration::days(30);
/// How far back the person's own words are given again when a context
/// starts over.
const OWN_AGAIN_FOR: chrono::Duration = chrono::Duration::days(1);
/// The most characters of them given again, from the newest back.
const OWN_AGAIN: usize = 12_000;
/// The most characters of any one of them given again.
const OWN_AGAIN_EACH: usize = 4_000;
/// The most characters of open watches a round is given again, the newest
/// first; the rest are counted, and read with crew.watch.
const WATCHES_AGAIN: usize = 2_000;
/// What the person's own words given again are headed with.
pub(crate) const OWN_AGAIN_HEAD: &str = "[What the person said to you in the last day, in \
     their own words, oldest first: what they said before, not new asks; your work list says \
     what is still open]";
/// Where the person's own words given again are from, as they are fenced.
const OWN_AGAIN_FROM: &str = "the person, earlier in your conversation";
/// Failed turns in a row before the person is told, and the longest wait
/// between tries.
pub(crate) const SAY_FAILING_AT: i32 = 3;
const MOST_BACKOFF: Duration = Duration::from_secs(15 * 60);
/// How much of each open watch's note is given again; crew.watch's list
/// reads it whole.
const NOTE_SHOWN: usize = 300;
/// What a stalled turn is logged and counted as failing with.
pub(super) const STALLED: &str = "it went silent too long, so it was cut";

/// Whether `c`'s last turn was cut for going silent, with none kept since.
pub(super) fn follows_a_stall(c: &Conversation) -> bool {
    c.last_failure.as_deref() == Some(STALLED)
}

/// The first and the longest wait between tries of a write that settles
/// what a turn ran on, and how long after each run ends all of them are
/// tried for: through a store away for a while, and within the turn's
/// claim.
const LANDING_FIRST: Duration = Duration::from_millis(250);
const LANDING_MOST: Duration = Duration::from_secs(30);
const LANDING_FOR: Duration = Duration::from_secs(10 * 60);
/// How long a round that owed no turn must take for its timing to be
/// logged.
const SLOW_ROUND: chrono::Duration = chrono::Duration::seconds(5);

/// The hub's side of a conversation's turns: who its boss is now, the
/// claim that keeps its turns one at a time across the fleet, and the
/// engine its turns run on.
#[async_trait]
pub(crate) trait Hands: Send + Sync {
    /// Makes every conversing boss's conversation and brings it what its
    /// classic boss held; hands back those whose boss no longer runs them.
    async fn ready(&self);
    /// Records what the hub itself sees its conversations owed: sessions
    /// gone quiet, tickets left with no session, and questions their bosses
    /// left unanswered, given to the person.
    async fn look(&self);
    /// Whether `c`'s boss runs it as one conversation now.
    fn conversing(&self, c: &Conversation) -> bool;
    /// The fleet-wide claim on `c`'s turns, held while what it gives lives,
    /// and for a child one of its family's `slots`; `None` while another
    /// holds it.
    fn claim(&self, c: &Conversation, slots: u32) -> Result<Option<Box<dyn Send + Sync>>>;
    /// Where `c`'s context stands now, and where its last kept turn left it:
    /// a change between them is a context that started over.
    async fn context(&self, c: &Conversation) -> Result<Value>;
    async fn kept_context(&self, c: &Conversation) -> Result<Option<Value>>;
    async fn keep_context(&self, c: &Conversation, mark: &Value) -> Result<()>;
    /// What `c`'s next round runs within, or that its plan limit or budget
    /// holds it, which was said ([`super::limit::Limits::before_round`]).
    async fn before_round(&self, c: &Conversation) -> Result<Round>;
    /// The conversations whose limit's pause is over and lifted now
    /// ([`super::limit::Limits::sweep`]).
    async fn lifted(&self) -> Vec<Uuid>;
    /// Of the person's `phones`, those that may not run things now, or that
    /// can't be told of: a turn on their words is held to what they may do.
    async fn limited(&self, phones: HashSet<Uuid>) -> HashSet<Uuid>;
    /// Shows `given`, notices of `c` a round gave it, in its DM.
    async fn show(&self, c: &Conversation, given: &[Notice]) -> Result<()>;
    /// Where the person's words among `given` came from
    /// ([`super::person::came_from`]).
    fn came_from(&self, _c: &Conversation, _given: &[Notice]) -> Vec<MessageOrigin> {
        Vec::new()
    }
    /// The Watch of `c`, open, made at its first need, when `c` is a main
    /// conversation that keeps one ([`super::channels::keeps_watch`]): what
    /// of main's notices is Watch's lane goes to it ([`super::inbox::lane`]).
    async fn watch(&self, c: &Conversation) -> Result<Option<Conversation>>;
    /// Runs `turn`, a turn of `c`, on `input` within `work`.
    async fn run(&self, c: &Conversation, input: &str, turn: &Arc<BossTurn>, work: Work) -> Ended;
    /// Gives `text` to `c`'s own turn running here, known as `external_id`
    /// once taken; whether it went in.
    async fn follow_up(&self, c: &Conversation, text: String, external_id: String) -> bool;
    /// Tells `c`'s person `word`, the hub's own, as their update settings
    /// let it: in the thread of its DM it names, or the DM.
    async fn say(&self, c: &Conversation, word: Word);
    /// [`Self::say`], once for the word's event however often it is tried,
    /// by whichever replica and whichever of `c`'s family: in the thread of
    /// main's DM it names, or that DM. An error while it isn't known to have
    /// been.
    async fn say_once(&self, c: &Conversation, word: &Word) -> Result<()>;
    /// `c`'s boss's update settings, as its config gives them, and its
    /// person's timezone, while it runs `c` as one conversation here: the
    /// person's own, laid over them, are [`super::updates::settings`].
    fn updates(&self, c: &Conversation) -> Option<(Cadence, Tz)>;
    /// Whether the person has the session `id` of `c`'s boss muted now, or
    /// had it at `at`: a roundup says nothing that came of it then.
    fn hushed(&self, c: &Conversation, id: &str, at: DateTime<Utc>) -> bool;
    /// Whether what `about` names, an item or a card, is of a session `c`'s
    /// person has muted now.
    async fn muted(&self, c: &Conversation, about: &str) -> bool;
    /// The session `id` of `c`'s boss, as a roundup links it.
    fn session_link(&self, c: &Conversation, id: &str) -> Option<SessionLink>;
    /// Posts `c`'s roundup as the DM row `row`, once however often asked:
    /// `text`, with `update` where Desk keeps a row's extras, and the cards
    /// of `items`, which it puts before the person first, wherever else
    /// they are shown.
    async fn post_roundup(
        &self,
        c: &Conversation,
        row: Uuid,
        text: &str,
        update: &MentionedUpdate,
        items: &[Uuid],
    ) -> Result<()>;
    /// Puts `card`, held as `id` for `c`'s roundup, before its person now,
    /// once however often asked.
    async fn post_card(&self, c: &Conversation, card: &Carded, id: Uuid) -> Result<()>;
    /// What `c`'s roundup since `since` tells beside its sessions: what
    /// waits on its person, and what its boss decided without them.
    async fn beside(&self, c: &Conversation, since: DateTime<Utc>) -> Result<roundup::Beside>;
    /// Whether what `about` names still needs `c`'s person: an item still
    /// open, a card still unanswered.
    async fn still_needs(&self, c: &Conversation, about: &str) -> bool;
    /// Whether any of `sessions`, as the hub names them, is at work now:
    /// working, or waiting on a question of its own; none when that can't
    /// be told of one not found at work.
    async fn at_work(&self, sessions: Vec<String>) -> Option<bool>;
    /// When each of `lines`, line messages to sessions, went in, as
    /// [`waits::WentIn`] has it.
    async fn went_in(&self, lines: Vec<Uuid>) -> waits::WentIn;
    /// Stops the turn of each of `children`, wherever it runs, and tells
    /// their person's Desks: children just retired
    /// ([`super::channels::retire`]), or the Watch of a main the person
    /// stopped.
    async fn stop_turns(&self, children: &[Conversation]);
    /// Retires the channels of `c`, a main conversation, once its turn is
    /// over ([`super::channels::retire`]), then keeps up its Watch and
    /// helpers, as a sweep does ([`super::channels::kept_up`]): a helper an
    /// earlier build paused as a channel goes on at once, not a sweep later.
    async fn keep_up(&self, c: &Conversation);
    /// Compacts `c`'s context ahead of its next round, between its rounds
    /// or while it is idle, when it has grown enough to: apart from its
    /// turns, which run meanwhile as ever.
    async fn compact(&self, c: &Conversation);
    /// How long `c`'s sessions' turn ends and stops gather before a round on
    /// them alone ([`super::notices::settles`]), as its boss's config says
    /// now.
    fn settle(&self, c: &Conversation) -> Duration;
    fn timezone(&self) -> Tz;
}

/// How a conversation's family keeps its lanes (DW-1302 §3.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lanes {
    /// It has none: every notice its rounds take is its own.
    Off,
    /// It is a main with a Watch, hearing only its own lane.
    Main,
    /// It is a main's Watch, Desk's own lane.
    Watch,
}

/// What a conversation is owed of its notices pending.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Owed {
    Nothing,
    /// A round now.
    Now,
    /// A round once its notices have settled, this long from now.
    In(Duration),
}

/// What a turn given only what is waited on is told of the rest.
pub(crate) const HELD: &str =
    "[Other notices wait for your next turn, some from before these: what \
     you know of your sessions may be behind them.]";

/// How a turn ended, for its notices.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Ended {
    /// Answered: what it was given is done but the follow-ups it never
    /// took, by their external ids; how it closed toward the person; and
    /// whether it ran out of rounds, so may have left some of it undone.
    Kept {
        took: HashSet<String>,
        closing: Closing,
        out_of_rounds: bool,
    },
    /// The person stopped it: the conversation pauses, its notices wait.
    Stopped,
    /// Cut off by the hub shutting down: tried again, on any replica.
    Cut,
    /// Never begun: the DM stayed busy with the person's own turn, the
    /// conversation was paused, or the hub began shutting down first. What
    /// it was given is as never given.
    Unrun,
    /// Cut for going silent too long: started again.
    Stalled,
    Failed(String),
}

/// The boss conversations' runner of one replica.
pub(crate) struct Runner {
    hands: Arc<dyn Hands>,
    bosses: Bosses,
    /// The conversations this replica runs turns of now, and what the turn
    /// running was given.
    running: Mutex<HashMap<Uuid, Arc<tokio::sync::Mutex<Gives>>>>,
    /// Work items whose due or carry-on notice failed to record of late, or
    /// whose person was still to be told they were given up on: tried after
    /// the rest.
    items_failing: Mutex<HashSet<Uuid>>,
    /// The conversations this replica compacts now.
    compacting: Mutex<HashSet<Uuid>>,
    /// When this replica wakes each conversation whose notices settle: only
    /// a nudge, the store's notices say when one is due, and the sweep
    /// wakes it on any replica all the same.
    settling: Mutex<HashMap<Uuid, std::time::Instant>>,
    /// When this replica last pruned what the store keeps done with: as
    /// pruning twice prunes nothing more, any replica may, once a day.
    pruned: Mutex<Option<std::time::Instant>>,
    /// Where the next sweep reads on from of the conversations owed the
    /// line that their boss follows their update settings.
    following: Mutex<Option<Uuid>>,
    /// The same, of those owed the line that their sessions' turns reach
    /// them as cards.
    carding: Mutex<Option<Uuid>>,
    /// Its hub stopping: no turn begins once it is.
    cancel: CancellationToken,
}

/// A conversation this replica compacts, for as long as it does.
struct Compacting(Arc<Runner>, Uuid);

impl Drop for Compacting {
    fn drop(&mut self) {
        self.0.compacting.lock().remove(&self.1);
    }
}

/// What a running turn was given: the turn once it has begun, and the ids
/// its follow-ups were given under.
#[derive(Default)]
struct Gives {
    turn: Option<Arc<BossTurn>>,
    follow_ups: Vec<String>,
}

impl Runner {
    pub(crate) fn new(
        hands: Arc<dyn Hands>,
        bosses: Bosses,
        cancel: CancellationToken,
    ) -> Arc<Self> {
        Arc::new(Self {
            hands,
            bosses,
            running: Mutex::default(),
            items_failing: Mutex::default(),
            compacting: Mutex::default(),
            settling: Mutex::default(),
            pruned: Mutex::default(),
            following: Mutex::default(),
            carding: Mutex::default(),
            cancel,
        })
    }

    /// Runs the kicks and the sweep until it is cancelled.
    pub(crate) fn spawn(self: &Arc<Self>) {
        let kicks = Arc::clone(self);
        tokio::spawn(async move {
            let mut stream = match kicks.bosses.bus.kicks().await {
                Ok(stream) => stream,
                Err(e) => {
                    tracing::warn!(error = %format!("{e:#}"), "the boss runner can't hear kicks; only its sweep wakes conversations");
                    return;
                }
            };
            loop {
                tokio::select! {
                    biased;
                    () = kicks.cancel.cancelled() => return,
                    kick = stream.next() => match kick {
                        Some(id) => kicks.wake(id),
                        None => {
                            tracing::warn!("the boss runner stopped hearing kicks; only its sweep wakes conversations");
                            return;
                        }
                    },
                }
            }
        });
        let sweeper = Arc::clone(self);
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(SWEEP);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    biased;
                    () = sweeper.cancel.cancelled() => return,
                    _ = tick.tick() => {}
                }
                if let Err(e) = sweeper.sweep().await {
                    tracing::warn!(error = %format!("{e:#}"), "the boss conversations couldn't be swept");
                }
            }
        });
    }

    /// Readies every conversing boss's conversation; looks for what the hub
    /// sees it owed; lifts the pauses whose time came; records the due
    /// items' notices and the asks' owed back to carry on; and wakes every
    /// conversation with notices waiting, or held by a turn that was lost.
    pub(crate) async fn sweep(self: &Arc<Self>) -> Result<()> {
        self.swept(WAITING).await
    }

    /// [`Self::sweep`], waking those with a notice `waiting` that long.
    pub(crate) async fn swept(self: &Arc<Self>, waiting: Duration) -> Result<()> {
        self.hands.ready().await;
        self.hands.look().await;
        let store = self.bosses.store.as_ref();
        for c in store.lapsed().await? {
            match &c.pause {
                Some(pause) if PAUSES.contains(&pause.why) => continue,
                Some(pause) => {
                    store.resume(c.id, &[pause.why]).await?;
                }
                None => {}
            }
            self.wake(c.id);
        }
        for id in self.hands.lifted().await {
            self.wake(id);
        }
        let skipping = self.items_failing.lock().clone();
        let due = work::tell_due(store, DUE_PER_SWEEP, &skipping, |sessions| {
            self.hands.at_work(sessions)
        })
        .await?;
        let carried = work::asks::tell_carried(store, DUE_PER_SWEEP, &skipping).await?;
        *self.items_failing.lock() = due
            .failed
            .into_iter()
            .chain(carried.failed)
            .chain(carried.given_up.iter().map(|&(_, ask)| ask))
            .collect();
        for (conversation, _) in due.told.into_iter().chain(carried.told) {
            self.wake(conversation);
        }
        let given_up: HashSet<Uuid> = carried.given_up.into_iter().map(|(c, _)| c).collect();
        for conversation in given_up {
            self.wake(conversation);
        }
        for c in store.waiting(waiting).await? {
            if !matches!(self.held(&c).await, Ok(true)) {
                self.wake(c.id);
            }
        }
        for id in roundup::sweep(store, self.hands.as_ref()).await? {
            self.wake(id);
        }
        let after = *self.following.lock();
        let followed = super::updates::tell_following(store, self.hands.as_ref(), after).await?;
        *self.following.lock() = followed.next;
        for id in followed.told {
            self.wake(id);
        }
        let after = *self.carding.lock();
        let carded = super::updates::tell_owed(
            store,
            self.hands.as_ref(),
            super::digest::CARDS,
            after,
            super::digest::cards_said,
        )
        .await?;
        *self.carding.lock() = carded.next;
        for id in carded.told {
            store.set_reseed(id, true).await?;
            self.wake(id);
        }
        super::channels::archive(store).await?;
        self.prune();
        Ok(())
    }

    /// Prunes what the store keeps done with, kept a month, once a day,
    /// beside the sweeps: again at the next sweep when it failed.
    fn prune(self: &Arc<Self>) {
        {
            let mut pruned = self.pruned.lock();
            if pruned.is_some_and(|at| at.elapsed() < PRUNE_EVERY) {
                return;
            }
            *pruned = Some(std::time::Instant::now());
        }
        let me = Arc::clone(self);
        tokio::spawn(async move {
            let store = me.bosses.store.as_ref();
            let pruned = async { store.prune(store.now().await? - KEPT_FOR).await }.await;
            match pruned {
                Ok(pruned) => {
                    tracing::debug!(pruned, "pruned what boss conversations were done with");
                }
                Err(e) => {
                    *me.pruned.lock() = None;
                    tracing::warn!(error = %format!("{e:#}"), "what boss conversations were done with couldn't be pruned");
                }
            }
        });
    }

    /// Wakes `conversation`: what is pending goes into its turn running
    /// here, or a turn starts on it unless another replica runs one.
    pub(crate) fn wake(self: &Arc<Self>, conversation: Uuid) {
        let me = Arc::clone(self);
        tokio::spawn(async move {
            if let Err(e) = me.woken(conversation).await {
                tracing::warn!(%conversation, error = %format!("{e:#}"), "a boss conversation's turn couldn't be run");
            }
        });
    }

    /// [`Self::wake`], to its end: nothing once the runner is cancelled.
    pub(crate) async fn woken(self: &Arc<Self>, conversation: Uuid) -> Result<()> {
        if self.cancel.is_cancelled() {
            return Ok(());
        }
        let running = self.running.lock().get(&conversation).cloned();
        match running {
            Some(gives) => self.follow_up(conversation, &gives).await,
            None => self.run(conversation).await,
        }
    }

    /// Runs `id`'s turns while it has notices pending, holding its claim,
    /// and looks once more after letting it go for what came meanwhile:
    /// woken again once what settles is due.
    async fn run(self: &Arc<Self>, id: Uuid) -> Result<()> {
        loop {
            let gives = Arc::new(tokio::sync::Mutex::new(Gives::default()));
            {
                let mut running = self.running.lock();
                if running.contains_key(&id) {
                    return Ok(());
                }
                running.insert(id, Arc::clone(&gives));
            }
            let ran = self.claimed(id, &gives).await;
            self.running.lock().remove(&id);
            if !ran? {
                return Ok(());
            }
            match self.owed(id).await? {
                Owed::Now => {}
                Owed::In(wait) => {
                    self.wake_in(id, wait);
                    return Ok(());
                }
                Owed::Nothing => return Ok(()),
            }
        }
    }

    /// Wakes `id` in `wait`, unless this replica wakes it sooner already.
    fn wake_in(self: &Arc<Self>, id: Uuid, wait: Duration) {
        let at = std::time::Instant::now() + wait;
        {
            let mut settling = self.settling.lock();
            if settling.get(&id).is_some_and(|&sooner| sooner <= at) {
                return;
            }
            settling.insert(id, at);
        }
        let me = Arc::clone(self);
        tokio::spawn(async move {
            let due = tokio::select! {
                () = me.cancel.cancelled() => false,
                () = tokio::time::sleep_until(at.into()) => true,
            };
            {
                let mut settling = me.settling.lock();
                if settling.get(&id) == Some(&at) {
                    settling.remove(&id);
                }
            }
            if due {
                me.wake(id);
            }
        });
    }

    /// Wakes the children of `c`'s family that wait for one of its slots
    /// (`max_parallel`), once `c`, a child, let its own go.
    async fn freed(&self, c: &Conversation) -> Result<()> {
        let store = self.bosses.store.as_ref();
        let Some(child) = &c.child else {
            return Ok(());
        };
        for sibling in store.children(child.parent, false).await? {
            if sibling.id != c.id
                && sibling.pause.is_none()
                && !store.pending(sibling.id, 1).await?.is_empty()
            {
                self.bosses.bus.kick(sibling.id).await;
            }
        }
        Ok(())
    }

    /// What `id`, unpaused and no helper that ended, is owed of its notices
    /// pending.
    async fn owed(&self, id: Uuid) -> Result<Owed> {
        let store = self.bosses.store.as_ref();
        let Some(c) = store.conversation(id).await? else {
            return Ok(Owed::Nothing);
        };
        let lanes = self.lanes(&c).await;
        if self.held(&c).await? || super::helpers::is_ended(&c) {
            return Ok(Owed::Nothing);
        }
        let pending = self.pending(&c, lanes).await?;
        self.due(&c, &pending).await
    }

    /// Whether `c` runs no round now: it is paused, or it is a Watch whose
    /// main the person stopped, as their stop is of main's whole family
    /// (DW-1302 §3.3) and they see, stop and resume main alone. Main's
    /// other pauses hold no Watch: one for failing turns would halt all of
    /// Desk's own work, and a limit reaches Watch itself.
    async fn held(&self, c: &Conversation) -> Result<bool> {
        if c.pause.is_some() {
            return Ok(true);
        }
        if !c.is_watch() {
            return Ok(false);
        }
        Ok(self
            .bosses
            .store
            .conversation(c.root())
            .await?
            .is_none_or(|main| main.pause.is_some_and(|p| p.why.stops())))
    }

    /// What `c`'s next round may be given of its pending notices, oldest
    /// first, its family's lanes being `lanes`: the person's words alone
    /// while any wait, in main or its Watch, else the rest of its own lane,
    /// so a round of main's never mixes them and Watch's answers them first.
    async fn pending(&self, c: &Conversation, lanes: Lanes) -> Result<Vec<Notice>> {
        let store = self.bosses.store.as_ref();
        if lanes == Lanes::Off {
            return store.pending(c.id, ROUND_NOTICES).await;
        }
        let words = store
            .pending_heard(c.id, Heard::Words, ROUND_NOTICES)
            .await?;
        if !words.is_empty() {
            return Ok(words);
        }
        match lanes {
            Lanes::Main => store.pending_heard(c.id, Heard::Front, ROUND_NOTICES).await,
            Lanes::Off | Lanes::Watch => store.pending(c.id, ROUND_NOTICES).await,
        }
    }

    /// The lanes of `c`'s family, what of main's pending notices is Watch's
    /// lane handed to its Watch first, whatever either's pause, Watch woken
    /// for them when they came by main. A main whose Watch can't be had now
    /// keeps its lane apart all the same, the rest waiting for the next
    /// hand-over, so the person's words never wait on it.
    async fn lanes(&self, c: &Conversation) -> Lanes {
        let (main, watch, lanes) = match &c.child {
            None => match self.hands.watch(c).await {
                Ok(Some(watch)) => (c.id, watch.id, Lanes::Main),
                Ok(None) => return Lanes::Off,
                Err(e) => {
                    tracing::warn!(conversation = %c.id, error = %format!("{e:#}"), "main's Watch couldn't be kept: what is its lane waits in main");
                    return Lanes::Main;
                }
            },
            Some(child) if child.watch => (child.parent, c.id, Lanes::Watch),
            Some(_) => return Lanes::Off,
        };
        match self.bosses.store.hand_to_watch(main, watch).await {
            Ok(handed) if handed > 0 && watch != c.id => {
                tracing::debug!(conversation = %main, handed, "main's notices of Watch's lane were handed to it");
                self.bosses.bus.kick(watch).await;
            }
            Ok(_) => {}
            Err(e) => {
                tracing::warn!(conversation = %main, error = %format!("{e:#}"), "main's notices of Watch's lane weren't handed to it: the next round tries again");
            }
        }
        lanes
    }

    /// When a fresh round of `c` is owed on `pending`, oldest first: never
    /// for its children's routine words alone ([`super::channels::wakes`]),
    /// which wait for the next, but at once when they fill a round, as what
    /// wakes it may wait behind them; else at once, unless every one that
    /// wakes it only settles and a round would not be full, when the oldest
    /// of those has waited [`Hands::settle`], as the store's clock reads, so
    /// a burst of them is one round on any replica; and not before the cards
    /// on their way of the turns it tells of have come, or waited long
    /// enough ([`super::digest::awaiting`]).
    async fn due(&self, c: &Conversation, pending: &[Notice]) -> Result<Owed> {
        let waking: Vec<&Notice> = pending
            .iter()
            .filter(|n| super::channels::wakes(&n.notice))
            .collect();
        let Some(oldest) = waking.first() else {
            return Ok(match pending.len() < ROUND_NOTICES {
                true => Owed::Nothing,
                false => Owed::Now,
            });
        };
        let store = self.bosses.store.as_ref();
        let settle = self.hands.settle(c);
        let settles = !settle.is_zero()
            && pending.len() < ROUND_NOTICES
            && waking.iter().all(|n| super::notices::settles(&n.notice));
        let settled = match settles {
            false => None,
            true => {
                let waited = (store.now().await? - oldest.recorded_at)
                    .to_std()
                    .unwrap_or_default();
                settle.checked_sub(waited).filter(|left| !left.is_zero())
            }
        };
        let carded = super::digest::awaiting(store, pending).await?;
        Ok(settled
            .into_iter()
            .chain(carded)
            .min()
            .map_or(Owed::Now, Owed::In))
    }

    /// Takes `id`'s claim and runs its turns while notices are owed;
    /// whether it held the claim and ran them all. Between its rounds, and
    /// once none is owed, it is compacted apart from them.
    async fn claimed(
        self: &Arc<Self>,
        id: Uuid,
        gives: &tokio::sync::Mutex<Gives>,
    ) -> Result<bool> {
        let store = self.bosses.store.as_ref();
        let mut timing = Timing::starting(id, Utc::now());
        let Some(c) = store.conversation(id).await? else {
            timing.ends("gone");
            return Ok(false);
        };
        timing.read(&c);
        if !self.hands.conversing(&c) {
            timing.ends("elsewhere");
            return Ok(false);
        }
        let slots = match &c.child {
            None => 0,
            Some(child) => super::updates::settings(store, self.hands.as_ref(), &c)
                .await
                .map(|(cadence, _)| cadence)
                .unwrap_or_default()
                .slots(child.helper),
        };
        let Some(claim) = self.hands.claim(&c, slots)? else {
            timing.ends("unclaimed");
            return Ok(false);
        };
        timing.reached("claimed");
        let ran = self.holding(id, gives, timing).await;
        drop(claim);
        if let Err(e) = self.freed(&c).await {
            tracing::warn!(conversation = %id, error = %format!("{e:#}"), "the channels waiting for a boss's slot weren't woken: the sweep wakes them");
        }
        ran
    }

    /// Runs `id`'s turns, its claim held, while notices are pending, each
    /// round timed by `timing` and the next from the one before.
    async fn holding(
        self: &Arc<Self>,
        id: Uuid,
        gives: &tokio::sync::Mutex<Gives>,
        mut timing: Timing,
    ) -> Result<bool> {
        let store = self.bosses.store.as_ref();
        store.release(id, None).await?;
        timing.reached("released");
        let mut between = false;
        loop {
            let Some(c) = store.conversation(id).await? else {
                timing.ends("gone");
                return Ok(true);
            };
            timing.read(&c);
            if super::helpers::is_ended(&c) {
                match super::helpers::ended(&self.bosses, &c).await? {
                    true => {
                        timing.ends("ended");
                        return Ok(true);
                    }
                    false => continue,
                }
            }
            if let Some(main) = retired(&c) {
                let retired = super::channels::retire(&self.bosses, main).await?;
                self.hands.stop_turns(&retired).await;
                timing.ends("retired");
                return Ok(true);
            }
            let lanes = self.lanes(&c).await;
            if self.held(&c).await? {
                timing.ends("paused");
                return Ok(true);
            }
            if !between {
                self.give_up(&c, work::asks::given_up(store, &c).await)
                    .await;
            }
            // Weighed first: what a crossing of the limit tells the boss is
            // in this round.
            let work = match self.hands.before_round(&c).await {
                Ok(Round::Run(work)) => work,
                Ok(Round::Held) => {
                    timing.ends("held");
                    return Ok(true);
                }
                Err(e) => {
                    timing.ends("unweighed");
                    self.failed(&c, &format!("its plan limit couldn't be read: {e:#}"))
                        .await?;
                    return Ok(false);
                }
            };
            timing.reached("weighed");
            let pending = self.pending(&c, lanes).await?;
            timing.reached("pending");
            if !matches!(self.due(&c, &pending).await?, Owed::Now) {
                timing.ends("unowed");
                self.compact(c);
                return Ok(true);
            }
            timing.owes();
            if self.cancel.is_cancelled() {
                timing.ends("stopping");
                return Ok(false);
            }
            if between {
                self.compact(c.clone());
            }
            let went_on = self.turn(&c, &pending, gives, work, &mut timing).await;
            super::channels::changed(&c).await;
            if !went_on? {
                return Ok(false);
            }
            between = true;
            timing = Timing::starting(id, Utc::now());
        }
    }

    /// One turn of `c` on `pending`, within `work`, its steps noted in
    /// `timing`; whether the next goes on at once: its notices were kept,
    /// or it was cut for going silent and what it was given is answered
    /// afresh.
    async fn turn(
        &self,
        c: &Conversation,
        pending: &[Notice],
        gives: &tokio::sync::Mutex<Gives>,
        work: Work,
        timing: &mut Timing,
    ) -> Result<bool> {
        let store = self.bosses.store.as_ref();
        let mark = self.hands.context(c).await?;
        timing.reached("context");
        let kept = Held::of(self.hands.kept_context(c).await?);
        timing.reached("kept");
        let owed = c.reseed || kept.context.as_ref() != Some(&mark);
        let given = match owed {
            true => BTreeMap::new(),
            false => kept.given,
        };
        let owed_whole = match owed {
            true => Some(owed_again(store, c, None, self.hands.timezone()).await?),
            false => None,
        };
        timing.reached("owed");
        let turn = super::newer_word::turn_id(c.id, store.begin_turn(c.id).await?);
        timing.reached("numbered");
        let first = pending
            .iter()
            .find(|n| super::channels::wakes(&n.notice))
            .or(pending.first());
        let oldest = super::inbox::phones(first.map(std::slice::from_ref).unwrap_or_default());
        let pending = self.alike(pending, oldest).await;
        timing.reached("limited");
        let batch = self.give(c, &pending, &turn).await?;
        timing.reached("given");
        timing.given(&batch);
        if batch.is_empty() {
            timing.ends("ungiven");
            return Ok(true);
        }
        if let Err(e) = self.shown(c, &batch, &turn).await {
            timing.ends("unshown");
            self.failed(
                c,
                &format!("its notices couldn't be shown in its DM: {e:#}"),
            )
            .await?;
            return Ok(false);
        }
        timing.reached("shown");
        super::channels::turning(c, &batch).await;
        timing.reached("turning");
        let board = super::board::of(
            store,
            c,
            |about| async move { self.hands.still_needs(c, &about).await },
            store.now().await?,
            self.hands.timezone(),
        )
        .await?;
        timing.reached("board");
        let promised = promised(
            crate::notices::installed().as_deref(),
            c,
            self.hands.timezone(),
        )
        .await;
        timing.reached("promised");
        let (changed, given) = regive(
            [
                Regiven {
                    key: "channels",
                    now: Some(None),
                    gone: CHANNELS_GONE,
                },
                Regiven {
                    key: "board",
                    now: Some(board),
                    gone: super::board::BOARD_GONE,
                },
                Regiven {
                    key: "promises",
                    now: promised,
                    gone: PROMISES_GONE,
                },
            ],
            &given,
        );
        let boarded = changed
            .iter()
            .find(|block| block.starts_with(BOARD_HEAD))
            .map(String::len);
        let regiven = owed_whole
            .as_ref()
            .map(|o| o.text.clone())
            .into_iter()
            .chain(changed)
            .collect::<Vec<_>>();
        let regiven = (!regiven.is_empty()).then(|| regiven.join("\n\n"));
        let (input, words) = laid_out(regiven.as_deref(), &batch, self.hands.timezone());
        let turn = BossTurn::new(turn, &batch);
        turn.origins().take_in(self.hands.came_from(c, &batch));
        turn.began_at(store.now().await?);
        self.release(c, &turn, &batch, turn.id()).await;
        let (turned, kept) = Box::pin(async {
            turn.lays_out(None, words);
            turn.regives(owed_whole.map(|o| o.words).unwrap_or_default());
            if let Some(len) = boarded {
                turn.carries_board(len);
            }
            timing.begins(&turn);
            let (ended, until) = match self.ran(c, &input, &turn, gives, work.clone()).await {
                Ok(ran) => ran,
                Err(e) => return (Err(e), None),
            };
            timing.ends(how(&ended));
            if let Ended::Kept { closing, .. } = &ended {
                let kept = async {
                    let stopped = self.closed(c, &turn, closing, gives, work, until).await?;
                    let after = self.hands.context(c).await?;
                    self.hands
                        .keep_context(c, &Held::kept(&after, given))
                        .await?;
                    store.set_reseed(c.id, after != mark).await?;
                    if store.succeeded(c.id).await? >= SAY_FAILING_AT {
                        self.hands
                            .say(
                                c,
                                Word {
                                    text: "Back: I'm running again.".into(),
                                    thread: None,
                                    saying: Saying::Stopped,
                                    event: format!("back:{}", turn.id()),
                                },
                            )
                            .await;
                    }
                    if let Err(e) = super::channels::settle(&self.bosses, c).await {
                        tracing::warn!(conversation = %c.id, error = %format!("{e:#}"), "the channels whose work closed weren't marked done");
                    }
                    eyre::Ok(stopped)
                }
                .await;
                let goes_on = matches!(kept, Ok(false));
                return (kept.map(|_| true), Some(goes_on));
            }
            (self.unkept(c, &turn, &ended).await, None)
        })
        .await;
        self.left_over(c, &turn, kept.is_some()).await;
        if kept == Some(true) {
            self.carry_on(c).await;
        }
        turned
    }

    /// What `c`'s `turn`, `ended` without being kept, leaves: whether the
    /// next goes on at once. One of a conversation retired meanwhile is let
    /// be.
    async fn unkept(&self, c: &Conversation, turn: &BossTurn, ended: &Ended) -> Result<bool> {
        if self.retired_now(c).await? {
            return Ok(true);
        }
        Ok(match ended {
            Ended::Stopped => !c.is_watch(),
            Ended::Kept { .. } | Ended::Cut | Ended::Unrun => false,
            Ended::Stalled => self.stalled(c, turn).await?,
            // A turn refused for a spent plan pauses until its reset, said as
            // that, never as failing.
            Ended::Failed(_) if matches!(self.hands.before_round(c).await, Ok(Round::Held)) => {
                false
            }
            Ended::Failed(error) => {
                self.failed(c, error).await?;
                super::helpers::is_helper(c)
            }
        })
    }

    /// Whether `c` was retired since it was read: how its turn ended is let
    /// be, and what it left is told to main by the next pass.
    async fn retired_now(&self, c: &Conversation) -> Result<bool> {
        let now = self.bosses.store.conversation(c.id).await?;
        Ok(now.as_ref().and_then(retired).is_some())
    }

    /// `c`'s `turn` stalled: counted as failing, started again at once the
    /// first time in a row, else backed off as failing turns are; the person
    /// told which, until they are told it keeps failing. Whether it starts
    /// again at once.
    async fn stalled(&self, c: &Conversation, turn: &BossTurn) -> Result<bool> {
        let failures = self.bosses.store.failed(c.id, STALLED).await?;
        let until = match failures {
            1 => None,
            n => Some(self.back_off(c, STALLED, n, backoff(n - 1)).await?),
        };
        if failures < SAY_FAILING_AT {
            let tz = self.hands.timezone();
            self.hands
                .say(
                    c,
                    Word {
                        text: stalled_words(
                            until.map(|at| crate::desk_crew::at_time(at, Utc::now(), tz)),
                        ),
                        thread: turn.thread(),
                        saying: Saying::Stopped,
                        event: format!("stalled:{}", turn.id()),
                    },
                )
                .await;
        }
        Ok(until.is_none())
    }

    /// Runs `turn` of `c` on `input` within `work`, given what comes for `c`
    /// meanwhile, and settles what it was given as it ended; how it ended,
    /// and by when what settles it is tried, [`LANDING_FOR`] from its run's
    /// end, so every run's settling has the same time.
    async fn ran(
        &self,
        c: &Conversation,
        input: &str,
        turn: &Arc<BossTurn>,
        gives: &tokio::sync::Mutex<Gives>,
        work: Work,
    ) -> Result<(Ended, tokio::time::Instant)> {
        let store = self.bosses.store.as_ref();
        *gives.lock().await = Gives {
            turn: Some(Arc::clone(turn)),
            follow_ups: Vec::new(),
        };
        let ended = self.hands.run(c, input, turn, work).await;
        let until = tokio::time::Instant::now() + LANDING_FOR;
        let gives = std::mem::take(&mut *gives.lock().await);
        if let Ended::Kept {
            out_of_rounds: true,
            ..
        } = &ended
        {
            self.goes_on(c, turn, until).await?;
        }
        let given = match ended {
            Ended::Stopped => {
                self.landed(until, "given", move || store.given(c.id, turn.id()))
                    .await?
            }
            _ => Vec::new(),
        };
        for id in std::iter::once(turn.id()).chain(gives.follow_ups.iter().map(String::as_str)) {
            match &ended {
                Ended::Kept { took, .. } if id == turn.id() || took.contains(&given_as(id)) => {
                    self.landed(until, "settle", move || store.settle(c.id, id))
                        .await?
                }
                Ended::Kept { .. } | Ended::Unrun => {
                    self.untaken(c, turn, id).await;
                    let untaken = &turn.given_in(&given_as(id));
                    self.landed(until, "withdraw", move || async move {
                        work::asks::untaken(store, c, untaken).await?;
                        store.withdraw(c.id, id).await
                    })
                    .await?
                }
                Ended::Stopped | Ended::Cut | Ended::Stalled | Ended::Failed(_) => {
                    self.untaken(c, turn, id).await;
                    self.landed(until, "release", move || store.release(c.id, Some(id)))
                        .await?
                }
            };
        }
        if ended == Ended::Stopped {
            if turn.cut_knowing().is_some() {
                let answering = super::newer_word::answering(turn.id());
                let answering = answering.as_str();
                self.landed(until, "release", move || {
                    store.release(c.id, Some(answering))
                })
                .await?;
            }
            // One retired is stopped for that, by nobody who would resume it.
            if !self.retired_now(c).await? {
                self.stopped(c, turn, &given).await?;
            }
        }
        Ok((ended, until))
    }

    /// Tries `write` until it lands, waiting longer each time, until
    /// `until` or the hub stops: once a turn has run, what it ran on is
    /// settled through a store away for a while, never left to be given
    /// again. A write the store refuses fails at once.
    async fn landed<T, W>(
        &self,
        until: tokio::time::Instant,
        what: &'static str,
        write: impl Fn() -> W,
    ) -> Result<T>
    where
        W: std::future::Future<Output = Result<T>>,
    {
        let mut wait = LANDING_FIRST;
        loop {
            let error = match write().await {
                Ok(done) => return Ok(done),
                Err(e) => e,
            };
            if !workforce_postgres::passes(&error) || tokio::time::Instant::now() + wait > until {
                return Err(error);
            }
            tracing::warn!(write = what, error = %format!("{error:#}"), retry_in = ?wait, "a write settling a boss turn didn't land: it is tried again");
            tokio::select! {
                () = self.cancel.cancelled() => return Err(error),
                () = tokio::time::sleep(wait) => {}
            }
            wait = (wait * 2).min(LANDING_MOST);
        }
    }

    /// Pauses `c`, the person having stopped `turn`, which was `given` those.
    /// Stopped for one message, it goes on at once to what they have said
    /// since, without that message: a pause would hold their newer words.
    /// One a helper is on by then is the helper's: nothing pauses for it. A
    /// helper that has ended, or was started again since, is left as it is,
    /// and so is Watch, whose pause is main's ([`Self::held`]).
    async fn stopped(&self, c: &Conversation, turn: &BossTurn, given: &[Notice]) -> Result<()> {
        if c.is_watch() {
            return Ok(());
        }
        let store = self.bosses.store.as_ref();
        // Words given to it as it was cut are newer ones too.
        let on = turn.cut_knowing().and_then(|known| {
            given
                .iter()
                .filter(|n| n.notice.kind == NoticeKind::Person)
                .filter(|n| known.contains(&heard_as(n.seq)))
                .max_by_key(|n| n.seq)
        });
        let Some(on) = on else {
            match c.child.as_ref().filter(|k| k.helper) {
                Some(helper) => {
                    store.stop_helper(c.id, helper.starts).await?;
                }
                None => {
                    store.pause(c.id, PauseWhy::Stop, None).await?;
                    self.stops_watch(c).await;
                }
            }
            return Ok(());
        };
        let dedupe = &on.notice.dedupe;
        let helped = super::helpers::on_words(store, c.id, dedupe).await?;
        if helped.is_some() {
            return Ok(());
        }
        if store.stop_unless_said_since(c.id, on.seq).await? {
            self.stops_watch(c).await;
            return Ok(());
        }
        if store
            .take_back(c.id, dedupe, work::asks::TAKEN_BACK)
            .await?
        {
            work::asks::taken_back(store, c, dedupe).await?;
        }
        Ok(())
    }

    /// Stops the turn of the Watch of `c`, when `c` is a main conversation:
    /// it was just paused by the person's Stop, which holds both.
    async fn stops_watch(&self, c: &Conversation) {
        if c.child.is_some() {
            return;
        }
        match super::channels::watching(self.bosses.store.as_ref(), c.id).await {
            Ok(watch) => self.hands.stop_turns(watch.as_slice()).await,
            Err(e) => {
                tracing::warn!(conversation = %c.id, error = %format!("{e:#}"), "main's Watch couldn't be read as main stopped: its turn ends on its own, held while main is");
            }
        }
    }

    /// Keeps for `c`'s next turn that `turn` ran out of rounds, before what
    /// it was given is done with: as from the phone `turn` was held to, if
    /// one's, so what goes on may do no more than it might.
    async fn goes_on(
        &self,
        c: &Conversation,
        turn: &BossTurn,
        until: tokio::time::Instant,
    ) -> Result<()> {
        let Some(notice) = turn.goes_on(c.id) else {
            tracing::warn!(conversation = %c.id, turn = turn.id(), "a boss's turns keep running out of rounds: no further one goes on");
            return Ok(());
        };
        let phones = turn.phones();
        let limited = self.hands.limited(phones.clone()).await;
        let phone = limited.iter().chain(&phones).next().copied();
        let (store, notice) = (self.bosses.store.as_ref(), &notice);
        self.landed(until, "go on", move || {
            workforce_desk::phone::speaking(phone, store.record(notice))
        })
        .await?;
        Ok(())
    }

    /// Sees that a kept turn of `c` that heard the person replied to them,
    /// as it `closing` closed: a turn that left their words without a reply
    /// is given one more, to tell them; and when that one doesn't either,
    /// they are told plainly it didn't finish. Whether the person stopped
    /// that one.
    async fn closed(
        &self,
        c: &Conversation,
        turn: &BossTurn,
        closing: &Closing,
        gives: &tokio::sync::Mutex<Gives>,
        work: Work,
        until: tokio::time::Instant,
    ) -> Result<bool> {
        let Closing::Unanswered(owed) = closing else {
            return Ok(false);
        };
        let store = self.bosses.store.as_ref();
        let numbered = self
            .landed(until, "number", move || store.begin_turn(c.id))
            .await?;
        let again = BossTurn::answering_for(
            super::newer_word::turn_id(c.id, numbered),
            turn,
            owed.clone(),
        );
        let begun = self.landed(until, "now", move || store.now()).await?;
        again.began_at(begun);
        let answering = &super::newer_word::answering(again.id());
        self.landed(until, "regive", move || {
            store.regive(c.id, turn.id(), answering)
        })
        .await?;
        let ran = self
            .ran(
                c,
                &super::closing::unanswered(c, owed, turn.told_them().as_deref()),
                &again,
                gives,
                work,
            )
            .await;
        let until = ran.as_ref().map_or(until, |(_, until)| *until);
        self.landed(until, "settle", move || store.settle(c.id, answering))
            .await?;
        match ran?.0 {
            Ended::Kept {
                closing: Closing::Unanswered(left),
                ..
            } => self.unfinished(c, &again, &left).await,
            Ended::Kept { .. } | Ended::Cut | Ended::Unrun => {}
            Ended::Stalled => self.unfinished(c, &again, owed).await,
            Ended::Stopped => return Ok(true),
            Ended::Failed(error) => {
                self.unfinished(c, &again, owed).await;
                if !matches!(self.hands.before_round(c).await, Ok(Round::Held)) {
                    self.failed(c, &error).await?;
                }
            }
        }
        Ok(false)
    }

    /// Tells `c`'s person plainly, in each place of their DM they wrote the
    /// words keyed `owed`, that `turn` left those unanswered; for a child,
    /// where it answers them.
    async fn unfinished(&self, c: &Conversation, turn: &BossTurn, owed: &[String]) {
        tracing::warn!(conversation = %c.id, "a boss turn left the person's words unanswered");
        let threads: BTreeSet<Option<String>> = match c.child {
            Some(_) => BTreeSet::from([turn.thread()]),
            None => owed
                .iter()
                .map(|key| super::person::thread_of(key))
                .collect(),
        };
        for thread in threads {
            let place = thread.as_deref().unwrap_or(super::person::DM);
            let event = format!("unfinished:{}:{place}", turn.id());
            self.hands
                .say(
                    c,
                    Word {
                        text: super::closing::UNFINISHED.into(),
                        thread,
                        saying: deliver::answering(turn.heard_at(), Utc::now()),
                        event,
                    },
                )
                .await;
        }
    }

    /// Hears, for `turn` of `c`, the end of the work `given` as `give`
    /// tells ([`waits::work_ended`]): before it runs, so what it tells the
    /// person settles the requests it releases. Those not released come
    /// back when they were due.
    async fn release(&self, c: &Conversation, turn: &BossTurn, given: &[Notice], give: &str) {
        let went_in = |lines: Vec<Uuid>| self.hands.went_in(lines);
        let store = self.bosses.store.as_ref();
        if let Err(e) = waits::hear_ends(store, c, turn, (given, give), went_in).await {
            tracing::warn!(conversation = %c.id, error = %format!("{e:#}"), "the requests waiting on work a turn heard end weren't released");
        }
    }

    /// Settles what `turn` of `c` heard end and set going, however it
    /// ended, `kept` or not ([`waits::turn_left`]), closing as replied the
    /// requests that answered.
    async fn left_over(&self, c: &Conversation, turn: &BossTurn, kept: bool) {
        let store = self.bosses.store.as_ref();
        let left = async {
            let closing = waits::turn_left(store, turn, kept).await?;
            let now = store.now().await?;
            for ask in closing {
                let id = ask.id;
                if let Err(e) = super::reply::closed_as_replied(&self.bosses, c, ask, now).await {
                    tracing::warn!(conversation = %c.id, ask = %id, error = %format!("{e:#}"), "a request whose work's outcome was told wasn't closed: it comes back to the boss");
                }
            }
            eyre::Ok(())
        };
        if let Err(e) = left.await {
            tracing::warn!(conversation = %c.id, kept, error = %format!("{e:#}"), "what a turn heard and set going of the requests' work wasn't settled: they come back when due");
        }
    }

    /// Puts back to wait on their work the requests released for `turn` of
    /// `c` by `give`, which it never took ([`waits::untaken`]).
    async fn untaken(&self, c: &Conversation, turn: &BossTurn, give: &str) {
        if let Err(e) = waits::untaken(self.bosses.store.as_ref(), turn, give).await {
            tracing::warn!(conversation = %c.id, error = %format!("{e:#}"), "the requests a give never taken released weren't put back to wait on their work: they come back when due");
        }
    }

    /// Leaves `c`'s work list owing what its kept turn left undone, as
    /// [`work::asks::after_turn`] has it, and gives up on each ask the boss
    /// stalled on.
    async fn carry_on(&self, c: &Conversation) {
        if c.child.is_none() {
            self.hands.keep_up(c).await;
        }
        let asks = work::asks::after_turn(self.bosses.store.as_ref(), c).await;
        Box::pin(self.give_up(c, asks)).await;
    }

    /// Tells `c`'s person of each of `asks` the boss is given up on, where
    /// they asked it, and only then leaves it waiting on them: what fails
    /// or is cut short, the sweep tries again, saying nothing twice, and the
    /// asks after it too while a store is away: `c` isn't held for each to
    /// wait on it. What fails otherwise holds up none after it. One the
    /// person's words wait for is let be until the boss heard them
    /// ([`super::helpers::words_wait`]): their turn's end looks at it again,
    /// else the sweep. `c`'s claim is held. How many it skipped.
    async fn give_up(&self, c: &Conversation, asks: Result<Vec<WorkItem>>) -> usize {
        let asks = match asks {
            Ok(asks) => asks,
            Err(e) => {
                tracing::warn!(conversation = %c.id, error = %format!("{e:#}"), "what a boss turn left owing couldn't be kept");
                return 0;
            }
        };
        for (n, ask) in asks.iter().enumerate() {
            let word = Word {
                text: work::asks::stuck(ask),
                thread: work::asks::thread(ask),
                saying: deliver::answering(Some(ask.created_at), Utc::now()),
                event: work::asks::stuck_event(ask),
            };
            let told = async {
                let store = self.bosses.store.as_ref();
                if super::helpers::words_wait(store, ask).await? {
                    return Ok(());
                }
                self.hands.say_once(c, &word).await?;
                // They may have written as they were told.
                if !super::helpers::words_wait(store, ask).await? {
                    work::asks::left_to_person(store, ask).await?;
                }
                eyre::Ok(())
            };
            if let Err(e) = told.await {
                let away = workforce_postgres::store_away(&e);
                let skipped = if away { asks.len() - n - 1 } else { 0 };
                tracing::warn!(conversation = %c.id, ask = %ask.id, skipped, error = %format!("{e:#}"), "the person couldn't be told of an ask the boss stalled on: the sweep tries again, those skipped after it too");
                if away {
                    return skipped;
                }
            }
        }
        0
    }

    /// Compacts `c` apart from its turns and from what wakes it, so the
    /// person's next message never waits on it; once at a time here, and
    /// fleet-wide by the compaction's own claim.
    fn compact(self: &Arc<Self>, c: Conversation) {
        if !self.compacting.lock().insert(c.id) {
            return;
        }
        let compacting = Compacting(Arc::clone(self), c.id);
        tokio::spawn(async move { compacting.0.hands.compact(&c).await });
    }

    /// `c`'s turn failed with `error`: it waits longer each time, and the
    /// person is told once it keeps failing.
    async fn failed(&self, c: &Conversation, error: &str) -> Result<()> {
        if super::helpers::is_helper(c) {
            tracing::warn!(conversation = %c.id, error, "a helper's turn failed");
            return super::helpers::failed(&self.bosses, c, error).await;
        }
        let failures = self.bosses.store.failed(c.id, error).await?;
        self.back_off(c, error, failures, backoff(failures))
            .await
            .map(|_| ())
    }

    /// Pauses `c`, its turns failing `failures` times in a row, the last
    /// with `error`, for `wait`, telling the person once it keeps failing:
    /// when it tries again.
    async fn back_off(
        &self,
        c: &Conversation,
        error: &str,
        failures: i32,
        wait: Duration,
    ) -> Result<DateTime<Utc>> {
        let store = self.bosses.store.as_ref();
        tracing::warn!(conversation = %c.id, error, failures, "a boss conversation's turn failed");
        let until = Utc::now() + chrono::Duration::from_std(wait)?;
        store.pause(c.id, PauseWhy::Failing, Some(until)).await?;
        if failures == SAY_FAILING_AT {
            if let Err(e) =
                super::channels::tell_main(&self.bosses, c, Event::Failing, &c.latest_turn(), error)
                    .await
            {
                tracing::warn!(conversation = %c.id, error = %format!("{e:#}"), "main wasn't told its channel keeps failing");
            }
            let said = format!(
                "{}. I'll keep trying; Resume tries again now.",
                super::state::failing(failures)
            );
            self.hands
                .say(
                    c,
                    Word {
                        text: said,
                        thread: None,
                        saying: Saying::Stopped,
                        event: format!("failing:{}", c.latest_turn()),
                    },
                )
                .await;
        }
        Ok(until)
    }

    /// What of `pending` goes in a turn on words from `phones`
    /// ([`super::inbox::alike`]).
    async fn alike(&self, pending: &[Notice], phones: HashSet<Uuid>) -> Vec<Notice> {
        let all: HashSet<Uuid> = super::inbox::phones(pending)
            .union(&phones)
            .copied()
            .collect();
        let limited = match all.is_empty() {
            true => all,
            false => self.hands.limited(all).await,
        };
        super::inbox::alike(pending, &phones, &limited)
    }

    /// Gives as many of `pending` as one round holds to `give`, what wakes
    /// it before what rides along ([`super::channels::wakes`]), the person's
    /// words among them on the work list as asks first; those it gave,
    /// oldest first, each turn they tell of shown by its card.
    async fn give(&self, c: &Conversation, pending: &[Notice], give: &str) -> Result<Vec<Notice>> {
        let id = c.id;
        let store = self.bosses.store.as_ref();
        let (waking, riding): (Vec<&Notice>, Vec<&Notice>) = pending
            .iter()
            .partition(|n| super::channels::wakes(&n.notice));
        let ordered: Vec<Notice> = waking.into_iter().chain(riding).cloned().collect();
        let batch = &ordered[..next_batch(&ordered)];
        work::asks::track(store, c, batch).await?;
        let seqs: Vec<i64> = batch.iter().map(|n| n.seq).collect();
        let given: HashSet<i64> = store.give(id, &seqs, give).await?.into_iter().collect();
        super::digest::carded(
            store,
            pending
                .iter()
                .filter(|n| given.contains(&n.seq))
                .cloned()
                .collect(),
        )
        .await
    }

    /// Shows `batch`, given to `c`'s `give`, in its DM before the boss has
    /// it: when it can't be, it is as never given, and tried again.
    async fn shown(&self, c: &Conversation, batch: &[Notice], give: &str) -> Result<()> {
        if let Err(e) = self.hands.show(c, batch).await {
            self.bosses.store.withdraw(c.id, give).await?;
            return Err(e);
        }
        Ok(())
    }

    /// Gives what is pending for `id` to its turn running here, as a
    /// follow-up it takes at its next step (Claude Code) or its next round
    /// (Codex, once its run ends). A main with a Watch is given only the
    /// person's words ([`Self::lanes`]); any other turn that winds down only
    /// what is waited on ([`NoticeKind::WAITED_ON`]), and told that the rest
    /// is its next turn's.
    async fn follow_up(&self, id: Uuid, gives: &tokio::sync::Mutex<Gives>) -> Result<()> {
        let store = self.bosses.store.as_ref();
        let mut gives = gives.lock().await;
        let Some(turn) = gives.turn.clone() else {
            return Ok(());
        };
        let turn_id = turn.id();
        let Some(c) = store.conversation(id).await? else {
            return Ok(());
        };
        // The turn answering for one that left the person's words
        // unanswered is given only theirs, so its closing words stay their
        // reply.
        let alone = |pending: &[Notice]| {
            turn.answers_for_another() && pending.iter().any(super::inbox::beside)
        };
        let (pending, held, alone) = match self.lanes(&c).await {
            Lanes::Main => {
                let pending = store.pending_heard(id, Heard::Words, ROUND_NOTICES).await?;
                match alone(&pending) {
                    true => (
                        store
                            .pending_of(id, Some(&[NoticeKind::Person]), ROUND_NOTICES)
                            .await?,
                        false,
                        true,
                    ),
                    false => (pending, false, false),
                }
            }
            Lanes::Off | Lanes::Watch => {
                let pending = store.pending(id, ROUND_NOTICES).await?;
                let waited_on = NoticeKind::WAITED_ON;
                let held = turn.winds_down()
                    && pending.iter().any(|n| !waited_on.contains(&n.notice.kind));
                let alone = alone(&pending);
                let pending = match (alone, held) {
                    (true, _) => {
                        store
                            .pending_of(id, Some(&[NoticeKind::Person]), ROUND_NOTICES)
                            .await?
                    }
                    (false, true) => {
                        store
                            .pending_of(id, Some(&waited_on), ROUND_NOTICES)
                            .await?
                    }
                    (false, false) => pending,
                };
                (pending, held, alone)
            }
        };
        let pending = self.alike(&pending, turn.phones()).await;
        let give = format!("{turn_id}:{}", gives.follow_ups.len() + 1);
        let batch = self.give(&c, &pending, &give).await?;
        if batch.is_empty() {
            return Ok(());
        }
        self.shown(&c, &batch, &give).await?;
        let (text, words) = super::inbox::followed_up(
            (held || alone).then_some(HELD),
            &batch,
            self.hands.timezone(),
            turn.before(),
        );
        turn.followed_up(&given_as(&give), &batch);
        turn.lays_out(Some(&given_as(&give)), words);
        self.release(&c, &turn, &batch, &give).await;
        let taken = self.hands.follow_up(&c, text, given_as(&give)).await;
        tracing::info!(
            target: super::TIMING,
            conversation = %c.id,
            main = c.child.is_none(),
            notices = batch.len(),
            kinds = %kinds(&batch),
            taken,
            "a boss turn was followed up"
        );
        match taken {
            true => {
                turn.followed_from(&give, self.hands.came_from(&c, &batch));
                turn.work(|w| w.handed(&give));
                gives.follow_ups.push(give);
            }
            false => {
                self.untaken(&c, &turn, &give).await;
                store.withdraw(id, &give).await?;
            }
        }
        Ok(())
    }
}

/// A round of a conversation's turns as it is timed, from its claim or
/// the round before: each step it reached and, of the turn it ran, what
/// it was given and how it ended, "unfinished" when it failed or was
/// dropped. Logged however the round ends, unless it owed no turn and was
/// quick.
struct Timing {
    conversation: Uuid,
    lane: Option<&'static str>,
    from: DateTime<Utc>,
    marks: Marks,
    owed: bool,
    given: Option<Given>,
    run: Option<(DateTime<Utc>, Arc<BossTurn>)>,
    ended: Option<(&'static str, DateTime<Utc>)>,
}

/// What a timed turn was given.
struct Given {
    notices: usize,
    kinds: String,
    person: usize,
    heard: Option<DateTime<Utc>>,
}

impl Timing {
    fn starting(conversation: Uuid, from: DateTime<Utc>) -> Self {
        Self {
            conversation,
            lane: None,
            from,
            marks: Marks::default(),
            owed: false,
            given: None,
            run: None,
            ended: None,
        }
    }

    fn read(&mut self, c: &Conversation) {
        self.lane = Some(role_of(c));
        self.reached("read");
    }

    fn reached(&mut self, step: &'static str) {
        self.marks.reached(step);
    }

    fn owes(&mut self) {
        self.owed = true;
    }

    fn given(&mut self, batch: &[Notice]) {
        let person = batch.iter().filter(|n| n.notice.kind == NoticeKind::Person);
        self.given = Some(Given {
            notices: batch.len(),
            kinds: kinds(batch),
            person: person.clone().count(),
            heard: person.map(|n| n.recorded_at).min(),
        });
    }

    fn begins(&mut self, turn: &Arc<BossTurn>) {
        self.run = Some((Utc::now(), Arc::clone(turn)));
    }

    fn ends(&mut self, how: &'static str) {
        self.ended = Some((how, Utc::now()));
    }
}

impl Drop for Timing {
    fn drop(&mut self) {
        let now = Utc::now();
        if !self.owed && now - self.from < SLOW_ROUND {
            return;
        }
        let since = |from: Option<DateTime<Utc>>, to: Option<DateTime<Utc>>| {
            from.zip(to)
                .map(|(from, to)| (to - from).num_milliseconds().max(0))
        };
        let (how, ended) = self.ended.unwrap_or(("unfinished", now));
        let begun = self.run.as_ref().map(|(at, _)| *at);
        let turn = self.run.as_ref().map(|(_, turn)| turn);
        let (set_up, first_call) = turn.map(|t| t.under_way()).unwrap_or_default();
        let [set_up_steps, first_call_steps] = self
            .run
            .as_ref()
            .map(|(begun, turn)| turn.steps_taken(*begun))
            .unwrap_or_default();
        let given = self.given.as_ref();
        let heard = given.and_then(|g| g.heard);
        tracing::info!(
            target: super::TIMING,
            conversation = %self.conversation,
            main = self.lane == Some("main"),
            lane = self.lane.unwrap_or("unread"),
            notices = given.map_or(0, |g| g.notices),
            kinds = given.map_or("", |g| g.kinds.as_str()),
            person = given.map_or(0, |g| g.person),
            waited_ms = since(heard, begun),
            built_ms = since(Some(self.from), begun.or(Some(ended))),
            built_steps = %self.marks.taken(self.from),
            set_up_ms = since(begun, set_up),
            set_up_steps = %set_up_steps,
            first_call_ms = since(begun, first_call),
            first_call_steps = %first_call_steps,
            first_words_ms = since(heard, turn.and_then(|t| t.first_words())),
            took_ms = since(begun, Some(ended)),
            ended = how,
            "a boss turn ended"
        );
    }
}

/// How `ended` is said in a turn's timing.
fn how(ended: &Ended) -> &'static str {
    match ended {
        Ended::Kept { .. } => "kept",
        Ended::Stopped => "stopped",
        Ended::Cut => "cut",
        Ended::Unrun => "unrun",
        Ended::Stalled => "stalled",
        Ended::Failed(_) => "failed",
    }
}

/// The main conversation of `c`, when `c` is a retired child.
fn retired(c: &Conversation) -> Option<Uuid> {
    c.child
        .as_ref()
        .filter(|k| k.is_retired())
        .map(|k| k.parent)
}

/// What `c` is to its family, as its turns' timings say.
fn role_of(c: &Conversation) -> &'static str {
    match &c.child {
        None => "main",
        Some(child) if child.helper => "helper",
        Some(child) if child.watch => "watch",
        Some(child) if child.is_thread() => "thread",
        Some(_) => "channel",
    }
}

/// How many of `batch` are of each kind, a channel's by the event it tells
/// of, as `channel.needs=2,person=1`.
fn kinds(batch: &[Notice]) -> String {
    batch
        .iter()
        .map(|n| match super::channels::event_of(&n.notice.dedupe) {
            Some(event) if n.notice.kind == NoticeKind::Channel => {
                format!("{}.{}", n.notice.kind.as_str(), event.as_str())
            }
            _ => n.notice.kind.as_str().to_string(),
        })
        .fold(BTreeMap::<String, usize>::new(), |mut counts, kind| {
            *counts.entry(kind).or_default() += 1;
            counts
        })
        .into_iter()
        .map(|(kind, n)| format!("{kind}={n}"))
        .collect::<Vec<_>>()
        .join(",")
}

/// What is owed again to a round of `c` when its context
/// started over: the index of its family's work list, its open watches and
/// the person's own words of the last day but those of the turn `carried`
/// whose input holds them already, their times read in `tz`; and which of
/// those words it gives whole.
pub(crate) async fn owed_again(
    store: &dyn BossStore,
    c: &Conversation,
    carried: Option<&str>,
    tz: Tz,
) -> Result<OwedAgain> {
    let items = store.items(c.root(), false).await?;
    let words = store
        .person_words(c.id, store.now().await? - OWN_AGAIN_FOR)
        .await?;
    owed_with(store, c, work::regiven(&items), &words, carried, tz).await
}

/// What a helper of `main` at work on `ask` is briefed with of main's
/// work (DW-1302 §7.2): the index of the family's other open work, said to
/// be answered elsewhere, and main's open watches; none of the person's
/// words, so it answers only its own request.
pub(crate) async fn owed_again_for(
    store: &dyn BossStore,
    main: &Conversation,
    ask: &WorkItem,
    tz: Tz,
) -> Result<OwedAgain> {
    let items = store.items(main.root(), false).await?;
    let own: HashSet<Uuid> = std::iter::once(ask.id)
        .chain(work::under(&items, ask.id).into_iter().map(|i| i.id))
        .collect();
    let others: Vec<WorkItem> = items.into_iter().filter(|i| !own.contains(&i.id)).collect();
    owed_with(
        store,
        main,
        work::regiven_as(NOT_YOURS, &others),
        &[],
        None,
        tz,
    )
    .await
}

/// What heads the index of the rest of the work list a helper is briefed
/// with, in place of [`work::INDEX`].
pub(crate) const NOT_YOURS: &str = "[Other requests, being answered elsewhere: not yours]";

/// `listed`, a work list's index, with `c`'s open watches and the person's
/// own words of `words` ([`own_again`]) but those of the turn `carried`,
/// their times read in `tz`.
async fn owed_with(
    store: &dyn BossStore,
    c: &Conversation,
    listed: String,
    words: &[Notice],
    carried: Option<&str>,
    tz: Tz,
) -> Result<OwedAgain> {
    let watches = store.watches(c.id).await?;
    let open = match watches.is_empty() {
        true => "No watch is open.".to_string(),
        false => within(
            watches
                .iter()
                .rev()
                .map(|w| {
                    format!(
                        "- {} (watch_id {}, until {}): {}",
                        super::watch::what(w),
                        w.id,
                        w.expires_at.with_timezone(&tz).format("%Y-%m-%d %H:%M"),
                        work::clip(&w.note, NOTE_SHOWN)
                    )
                })
                .collect(),
            "more open: crew.watch with action list lists them all",
        ),
    };
    let listed = format!(
        "{listed}\n\n[Your open watches, newest first, as crew.watch with action list gives \
         them]\n{open}"
    );
    Ok(match own_again(words, carried, tz) {
        Some(own) => OwedAgain {
            text: format!("{listed}\n\n{}", own.text),
            ..own
        },
        None => OwedAgain {
            text: listed,
            ..OwedAgain::default()
        },
    })
}

/// `lines` within [`WATCHES_AGAIN`] characters, each with its newline, in
/// their order, then how many more there are and, as `rest` says, where
/// they are read.
fn within(lines: Vec<String>, rest: &str) -> String {
    let (shown, left) = work::cut(lines, usize::MAX, WATCHES_AGAIN);
    shown
        .into_iter()
        .chain((left > 0).then(|| format!("{left} {rest}.")))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The person's own words of `words` a turn was given, said to the boss
/// before its context started over, but those of the turn `carried`, as
/// given again: oldest first, the newest within [`OWN_AGAIN`] characters,
/// each within [`OWN_AGAIN_EACH`] and fenced as theirs, their times read in
/// `tz`; how many earlier ones there are, and where they are read; and
/// which are given whole. None when there are none.
fn own_again(words: &[Notice], carried: Option<&str>, tz: Tz) -> Option<OwedAgain> {
    let mut given: Vec<&Notice> = words
        .iter()
        .filter(|n| {
            n.given_at.is_some() && carried.is_none_or(|turn| n.given_turn.as_deref() != Some(turn))
        })
        .collect();
    given.sort_by_key(|n| n.notice.at);
    let lines: Vec<(&Notice, String, Option<String>)> = given
        .iter()
        .map(|n| {
            let said = n
                .notice
                .at
                .with_timezone(&tz)
                .format("%a %H:%M")
                .to_string();
            let text = n.notice.text.trim();
            let shown = super::notices::refenced(text, OWN_AGAIN_EACH, OWN_AGAIN_FROM);
            let line = format!("- {said}:\n{shown}");
            (*n, line, (shown == text).then_some(said))
        })
        .collect();
    let mut kept: Vec<&(&Notice, String, Option<String>)> = lines
        .iter()
        .rev()
        .scan(0, |chars, line| {
            *chars += line.1.chars().count() + 1;
            (*chars <= OWN_AGAIN).then_some(line)
        })
        .collect();
    kept.reverse();
    let earlier = match lines.len() - kept.len() {
        0 => None,
        n => Some(format!(
            "({n} earlier of their messages in the last day aren't repeated here: this \
             conversation's summary holds them, and each ask of them is on your work list, \
             {} by its handle.)",
            work::NAME
        )),
    };
    (!lines.is_empty()).then(|| OwedAgain {
        text: std::iter::once(OWN_AGAIN_HEAD.to_string())
            .chain(earlier)
            .chain(kept.iter().map(|(_, line, _)| line.clone()))
            .collect::<Vec<_>>()
            .join("\n"),
        words: kept
            .iter()
            .filter_map(|(n, _, whole)| Some((n.notice.dedupe.clone(), whole.clone()?)))
            .collect(),
    })
}

/// What `c`'s boss waits to tell its person: the promises `c` made, or its
/// whole family's when it is main, Watch or a helper (main itself at work on one
/// request), their times read in `tz`; `Some(None)`
/// when none waits, and `None` when the hub keeps no notifications or they
/// couldn't be read, which leaves them as the boss was last given them,
/// never the round undone: they wait in `store` all the same.
pub(crate) async fn promised(
    store: Option<&dyn NoticeStore>,
    c: &Conversation,
    tz: Tz,
) -> Option<Option<String>> {
    let made_in = super::person::own_thread(c)
        .filter(|_| !super::helpers::is_helper(c))
        .map(|thread| super::person::told_target(Some(thread.to_string())).place);
    let lines = open_lines(store?, &c.key.agent, &c.key.person, made_in.as_ref(), tz)
        .await
        .inspect_err(|e| tracing::warn!(conversation = %c.id, error = %format!("{e:#}"), "the boss's open promises couldn't be read"))
        .ok()?;
    Some((!lines.is_empty()).then(|| {
        format!(
            "[Your open promises to them, as notify's promises gives them: the hub tells them \
             each, so there is nothing to remember]\n{}",
            lines.join("\n")
        )
    }))
}

/// Said once the boss's channels, given it before, are all gone.
const CHANNELS_GONE: &str =
    "[Your channels] This block is gone: the situation board shows each channel now.";
/// Said once the promises it was given have all ended.
const PROMISES_GONE: &str = "[Your open promises to them] None waits now.";

/// What a conversation's last kept turn left its context as: where it
/// stood, and the digest of each block it was given that is given again
/// only once it changes.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Held {
    context: Option<Value>,
    #[serde(default)]
    given: BTreeMap<String, String>,
}

impl Held {
    /// `kept` as a kept turn left it: one kept before blocks were, its
    /// context alone, reads as none, so its next round is given them all.
    fn of(kept: Option<Value>) -> Self {
        kept.and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default()
    }

    fn kept(context: &Value, given: BTreeMap<String, String>) -> Value {
        serde_json::json!(Self {
            context: Some(context.clone()),
            given,
        })
    }
}

/// A block of a round given again only once it changed: `now` as it reads,
/// `None` when it couldn't be read, and what is said once it is gone.
struct Regiven {
    key: &'static str,
    now: Option<Option<String>>,
    gone: &'static str,
}

/// What of `blocks` a round is given, `given` the digests of those it was
/// given before: each changed since, or said gone; and the digests it
/// leaves given. One that couldn't be read is left as it was.
fn regive(
    blocks: impl IntoIterator<Item = Regiven>,
    given: &BTreeMap<String, String>,
) -> (Vec<String>, BTreeMap<String, String>) {
    blocks.into_iter().fold(
        (Vec::new(), given.clone()),
        |(mut said, mut digests), block| {
            match block.now {
                None => {}
                Some(Some(text)) => {
                    let digest = hex::encode(Sha256::digest(text.as_bytes()));
                    if digests.get(block.key) != Some(&digest) {
                        said.push(text);
                        digests.insert(block.key.to_string(), digest);
                    }
                }
                Some(None) => {
                    if digests.remove(block.key).is_some() {
                        said.push(block.gone.to_string());
                    }
                }
            }
            (said, digests)
        },
    )
}

/// What the person is told of a turn cut as stalled: started again at once,
/// or tried again `at`.
fn stalled_words(at: Option<String>) -> String {
    let silent = format!(
        "That turn went {} minutes without a word, so I stopped it",
        super::liveness::STALL.as_secs() / 60
    );
    match at {
        None => format!("{silent} and started again."),
        Some(at) => format!("{silent}. I'll try again at {at}; Resume tries now."),
    }
}

/// How long the conversation waits after `failures` turns failed in a row.
fn backoff(failures: i32) -> Duration {
    let doublings = u32::try_from(failures.clamp(1, 16) - 1).unwrap_or(0);
    SWEEP
        .saturating_mul(2u32.saturating_pow(doublings))
        .min(MOST_BACKOFF)
}

#[cfg(test)]
#[path = "runner/tests.rs"]
mod tests;
