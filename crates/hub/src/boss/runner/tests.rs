use std::collections::VecDeque;

use chrono::SubsecRound;
use serde_json::json;
use tokio::sync::Notify;

use super::*;
use crate::boss::closing::{GO_ON, OUT_OF_ROUNDS_MOST};
use crate::boss::inbox::{given_as, heard_as, AGAIN};
use crate::boss::limit::tests::{read, Install};
use crate::boss::limit::Limits;
use crate::boss::store::{
    Holder, ItemState, MemoryBossStore, NewNotice, NoticeKind, NoticeState, WorkItem,
};
use crate::boss::{BossKey, BossStore};
use crate::hub_core::live_turns::{Applied, Control, LiveTurns};
use workforce_agent::runner::ProgressEvent;
use workforce_agent::tools::approval::SelfServe;
use workforce_common::work_use::WorkClass;

/// The key of the person's words an unsaid turn leaves without a reply.
const UNSAID: &str = "dm:m1";

/// What the person says as a turn is stopped for a message.
const SINCE: &str = "dm:since";

/// How a scripted turn ends, once the test lets it.
#[derive(Clone)]
enum Turn {
    Kept,
    /// Kept, having heard the person's words in their DM and replied to
    /// none of them.
    Unsaid,
    /// [`Turn::Unsaid`], of the words keyed so.
    UnsaidOf(&'static [&'static str]),
    /// Kept, the engine having compacted its context on the way.
    Compacted,
    /// Kept, having run out of rounds.
    OutOfRounds,
    /// Kept, taking none of what it was given mid-run.
    TookNothing,
    Failed,
    /// Fails, having set the session it names going in `store`.
    SetsGoingThenFails(Arc<dyn BossStore>, String),
    Stopped,
    /// Stopped for the person's newest message, who says more as it is:
    /// given to the turn already, or not; or says nothing more.
    StoppedForAMessage(Arc<dyn BossStore>, Option<bool>),
    /// So stopped, then as a whole: by its Stop, or paused by one that found
    /// it ending.
    StoppedAsAWhole(Arc<dyn BossStore>, Whole),
    Cut,
    Unrun,
    /// Cut for going silent too long.
    Stalled,
}

/// How a turn is stopped as a whole.
#[derive(Clone, Copy)]
enum Whole {
    Stop,
    Pause,
}

/// The claims of a fleet: one set every replica's hands share.
type Fleet = Arc<Mutex<HashSet<Uuid>>>;

struct Claim(Fleet, Uuid);

impl Drop for Claim {
    fn drop(&mut self) {
        self.0.lock().remove(&self.1);
    }
}

/// A boss's turns as a test scripts them: what each turn does, whether its
/// engine takes input mid-run (Claude Code) or not (Codex), and a gate a
/// turn waits at until the test opens it.
struct Fake {
    fleet: Fleet,
    mid_run: bool,
    script: Mutex<VecDeque<Turn>>,
    /// Each turn's input, with the conversation it was given to: a sweep
    /// on a store the tests share wakes any conversation waiting there.
    inputs: Mutex<Vec<(Uuid, String)>>,
    follow_ups: Mutex<Vec<String>>,
    followed: Mutex<Vec<String>>,
    said: Mutex<Vec<String>>,
    /// The threads of the DM what was said went to.
    said_in: Mutex<Vec<Option<String>>>,
    context: Mutex<Value>,
    kept: Mutex<Option<Value>>,
    held: Mutex<bool>,
    began: Notify,
    gate: Notify,
    /// The plan limit and budget its turns are weighed on, if any.
    limits: Option<Arc<Limits>>,
    /// What each turn ran within.
    works: Mutex<Vec<Work>>,
    /// Its limits can't be read.
    unweighable: Mutex<bool>,
    /// The notices each round showed in the DM, by their seqs.
    shown: Mutex<Vec<Vec<i64>>>,
    /// Its DM can't be written.
    unshowable: Mutex<bool>,
    /// How many idle compactions began, and the gate each waits at while
    /// the test holds it.
    compactions: Mutex<usize>,
    compacting: Mutex<bool>,
    compaction_gate: Notify,
    /// Its idle compactions start its context over, as the hub's own do.
    idle_compacts: Mutex<bool>,
    /// How long its sessions' turn ends settle.
    settle: Mutex<Duration>,
    /// The phones that may not run things.
    limited_phones: Mutex<HashSet<Uuid>>,
    /// The round its turns are in, and the most they run.
    rounds: Mutex<Option<(u32, u32)>>,
    /// The phones whose words each turn began on.
    phones: Mutex<Vec<HashSet<Uuid>>>,
    /// The children whose turns it stopped.
    stopped: Mutex<Vec<Uuid>>,
    /// The words said once that are before the person: each one's row, and
    /// the thread of the DM it is in.
    dm: Mutex<HashSet<(Uuid, Option<String>)>>,
    /// Its hub stops as it says a word once: before it is in the DM, or
    /// after.
    stops_saying: Mutex<Option<Said>>,
    saying: Notify,
    /// A word said once can't be posted.
    unsayable: Mutex<bool>,
    /// The next word said once is cut off by the network.
    cut_saying: Mutex<bool>,
    /// How many times a word said once was tried.
    tries: Mutex<usize>,
    /// Saying a word once waits at `say_gate` until the test opens it.
    holds_saying: Mutex<bool>,
    say_gate: Notify,
    /// The store a main's Watch is kept in, when its mains keep one.
    watched: Mutex<Option<Arc<dyn BossStore>>>,
    /// Whether a main's Watch can't be had.
    watch_away: Mutex<bool>,
}

/// Whether a word is in the DM.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Said {
    NotYet,
    Already,
}

impl Fake {
    fn new(fleet: &Fleet, mid_run: bool, script: impl IntoIterator<Item = Turn>) -> Arc<Self> {
        Arc::new(Self {
            fleet: Arc::clone(fleet),
            mid_run,
            script: Mutex::new(script.into_iter().collect()),
            inputs: Mutex::default(),
            follow_ups: Mutex::default(),
            followed: Mutex::default(),
            said: Mutex::default(),
            said_in: Mutex::default(),
            context: Mutex::new(json!({ "transcript": 1, "compactions": 0 })),
            kept: Mutex::default(),
            held: Mutex::new(false),
            began: Notify::new(),
            gate: Notify::new(),
            limits: None,
            works: Mutex::default(),
            unweighable: Mutex::new(false),
            shown: Mutex::default(),
            unshowable: Mutex::new(false),
            compactions: Mutex::default(),
            compacting: Mutex::new(false),
            compaction_gate: Notify::new(),
            idle_compacts: Mutex::new(false),
            settle: Mutex::new(Duration::ZERO),
            limited_phones: Mutex::default(),
            rounds: Mutex::default(),
            phones: Mutex::default(),
            stopped: Mutex::default(),
            dm: Mutex::default(),
            stops_saying: Mutex::default(),
            saying: Notify::new(),
            unsayable: Mutex::new(false),
            cut_saying: Mutex::new(false),
            tries: Mutex::new(0),
            holds_saying: Mutex::new(false),
            say_gate: Notify::new(),
            watched: Mutex::default(),
            watch_away: Mutex::new(false),
        })
    }

    /// Never goes on, its hub stopped, when it stops with a word `said`.
    async fn stop_if(&self, said: Said) {
        if *self.stops_saying.lock() == Some(said) {
            self.saying.notify_one();
            std::future::pending::<()>().await;
        }
    }

    /// [`Fake::new`], its turns weighed on `limits`.
    fn limited(
        fleet: &Fleet,
        limits: Arc<Limits>,
        script: impl IntoIterator<Item = Turn>,
    ) -> Arc<Self> {
        let mut fake = Arc::into_inner(Self::new(fleet, true, script)).unwrap();
        fake.limits = Some(limits);
        Arc::new(fake)
    }

    /// Its mains keep their Watch in `store` from now on.
    fn watches(&self, store: &Arc<dyn BossStore>) {
        *self.watched.lock() = Some(Arc::clone(store));
    }

    /// Turns from now on wait at the gate until [`Fake::open`].
    fn hold(&self) {
        *self.held.lock() = true;
    }

    fn open(&self) {
        *self.held.lock() = false;
        self.gate.notify_waiters();
    }

    fn inputs(&self) -> Vec<String> {
        self.inputs.lock().iter().map(|(_, i)| i.clone()).collect()
    }

    /// The inputs given to `c`'s turns alone, oldest first.
    fn inputs_of(&self, c: Uuid) -> Vec<String> {
        self.inputs
            .lock()
            .iter()
            .filter(|(of, _)| *of == c)
            .map(|(_, input)| input.clone())
            .collect()
    }
}

#[async_trait]
impl Hands for Fake {
    async fn ready(&self) {}

    async fn look(&self) {}

    fn conversing(&self, _: &Conversation) -> bool {
        true
    }

    fn claim(&self, c: &Conversation, _: u32) -> Result<Option<Box<dyn Send + Sync>>> {
        Ok(self
            .fleet
            .lock()
            .insert(c.id)
            .then(|| Box::new(Claim(Arc::clone(&self.fleet), c.id)) as Box<dyn Send + Sync>))
    }

    async fn context(&self, _: &Conversation) -> Result<Value> {
        Ok(self.context.lock().clone())
    }

    async fn kept_context(&self, _: &Conversation) -> Result<Option<Value>> {
        Ok(self.kept.lock().clone())
    }

    async fn keep_context(&self, _: &Conversation, mark: &Value) -> Result<()> {
        *self.kept.lock() = Some(mark.clone());
        Ok(())
    }

    async fn before_round(&self, c: &Conversation) -> Result<Round> {
        if *self.unweighable.lock() {
            return Err(eyre::eyre!("the store is away"));
        }
        match &self.limits {
            Some(limits) => limits.before_round(c).await,
            None => Ok(Round::Run(Work::coordination(
                &c.key.agent,
                &c.key.person,
                "Desk",
            ))),
        }
    }

    async fn lifted(&self) -> Vec<Uuid> {
        match &self.limits {
            Some(limits) => limits.sweep().await,
            None => Vec::new(),
        }
    }

    async fn limited(&self, phones: HashSet<Uuid>) -> HashSet<Uuid> {
        let limited = self.limited_phones.lock();
        phones.intersection(&limited).copied().collect()
    }

    async fn show(&self, _: &Conversation, given: &[Notice]) -> Result<()> {
        if *self.unshowable.lock() {
            return Err(eyre::eyre!("the DM is away"));
        }
        self.shown
            .lock()
            .push(given.iter().map(|n| n.seq).collect());
        Ok(())
    }

    async fn watch(&self, c: &Conversation) -> Result<Option<Conversation>> {
        if *self.watch_away.lock() {
            return Err(eyre::eyre!("the Watch is away"));
        }
        let store = self.watched.lock().clone();
        match store.filter(|_| crate::boss::channels::keeps_watch(c)) {
            Some(store) => Ok(Some(
                store
                    .ensure_watch(Uuid::new_v5(&c.id, b"watch"), c, "watch")
                    .await?,
            )),
            None => Ok(None),
        }
    }

    async fn run(&self, c: &Conversation, input: &str, turn: &Arc<BossTurn>, work: Work) -> Ended {
        if let Some((round, most)) = *self.rounds.lock() {
            turn.capped(most);
            turn.hear(&ProgressEvent::LlmCall { round });
        }
        self.works.lock().push(work);
        self.phones.lock().push(turn.phones());
        self.inputs.lock().push((c.id, input.to_string()));
        let gate = self.gate.notified();
        self.began.notify_waiters();
        if *self.held.lock() {
            gate.await;
        }
        let kept = |closing| Ended::Kept {
            took: self.follow_ups.lock().drain(..).collect(),
            closing,
            out_of_rounds: false,
        };
        let ends = self.script.lock().pop_front();
        match ends.unwrap_or(Turn::Kept) {
            Turn::Kept => kept(Closing::Answered),
            Turn::Unsaid => kept(Closing::Unanswered(vec![UNSAID.into()])),
            Turn::UnsaidOf(keys) => kept(Closing::Unanswered(
                keys.iter().map(|k| k.to_string()).collect(),
            )),
            Turn::Compacted => {
                self.context.lock()["compactions"] = json!(1);
                kept(Closing::Answered)
            }
            Turn::OutOfRounds => Ended::Kept {
                took: HashSet::new(),
                closing: Closing::Answered,
                out_of_rounds: true,
            },
            Turn::TookNothing => {
                self.follow_ups.lock().clear();
                Ended::Kept {
                    took: HashSet::new(),
                    closing: Closing::Answered,
                    out_of_rounds: false,
                }
            }
            Turn::Failed => Ended::Failed("the plan's limit was reached".into()),
            Turn::SetsGoingThenFails(store, session) => {
                let id = c.id;
                let going = async move {
                    let c = store.conversation(id).await.unwrap().unwrap();
                    let going = work::waits::Going::of(&session, None);
                    work::waits::set_going(store.as_ref(), &c, going).await;
                };
                crate::boss::hands::within_boss_turn(Some(Arc::clone(turn)), going).await;
                Ended::Failed("the engine went away".into())
            }
            Turn::Stopped => Ended::Stopped,
            Turn::StoppedForAMessage(store, given) => {
                stopped_for_a_message(store.as_ref(), c, turn, given, None).await;
                Ended::Stopped
            }
            Turn::StoppedAsAWhole(store, whole) => {
                stopped_for_a_message(store.as_ref(), c, turn, Some(false), Some(whole)).await;
                Ended::Stopped
            }
            Turn::Cut => Ended::Cut,
            Turn::Unrun => Ended::Unrun,
            Turn::Stalled => {
                self.follow_ups.lock().clear();
                Ended::Stalled
            }
        }
    }

    async fn follow_up(&self, _: &Conversation, text: String, external_id: String) -> bool {
        if self.mid_run {
            self.followed.lock().push(text);
            self.follow_ups.lock().push(external_id);
        }
        self.mid_run
    }

    async fn say(&self, _: &Conversation, word: Word) {
        self.said.lock().push(word.text);
        self.said_in.lock().push(word.thread);
    }

    async fn say_once(&self, c: &Conversation, word: &Word) -> Result<()> {
        *self.tries.lock() += 1;
        let holds = *self.holds_saying.lock();
        if holds {
            self.saying.notify_one();
            self.say_gate.notified().await;
        }
        self.stop_if(Said::NotYet).await;
        if *self.unsayable.lock() {
            eyre::bail!("the DM can't be written");
        }
        if std::mem::take(&mut *self.cut_saying.lock()) {
            return Err(std::io::Error::from(std::io::ErrorKind::ConnectionReset).into());
        }
        let row = deliver::once_row(c, word);
        if self.dm.lock().insert((row, word.thread.clone())) {
            self.say(c, word.clone()).await;
        }
        self.stop_if(Said::Already).await;
        Ok(())
    }

    async fn compact(&self, _: &Conversation) {
        let gate = self.compaction_gate.notified();
        *self.compactions.lock() += 1;
        if *self.compacting.lock() {
            gate.await;
        }
        if *self.idle_compacts.lock() {
            self.context.lock()["summary"] = json!(*self.compactions.lock());
        }
    }

    fn settle(&self, _: &Conversation) -> Duration {
        *self.settle.lock()
    }

    fn updates(&self, _: &Conversation) -> Option<(Cadence, Tz)> {
        None
    }

    fn hushed(&self, _: &Conversation, _: &str, _: DateTime<Utc>) -> bool {
        false
    }

    async fn muted(&self, _: &Conversation, _: &str) -> bool {
        false
    }

    fn session_link(&self, _: &Conversation, _: &str) -> Option<SessionLink> {
        None
    }

    async fn post_roundup(
        &self,
        _: &Conversation,
        _: Uuid,
        _: &str,
        _: &MentionedUpdate,
        _: &[Uuid],
    ) -> Result<()> {
        Ok(())
    }

    async fn post_card(&self, _: &Conversation, _: &Carded, _: Uuid) -> Result<()> {
        Ok(())
    }

    async fn beside(&self, _: &Conversation, _: DateTime<Utc>) -> Result<roundup::Beside> {
        Ok(roundup::Beside::default())
    }

    async fn still_needs(&self, _: &Conversation, _: &str) -> bool {
        true
    }

    async fn at_work(&self, _: Vec<String>) -> Option<bool> {
        None
    }

    async fn went_in(&self, _: Vec<Uuid>) -> crate::boss::work::waits::WentIn {
        BTreeMap::new()
    }

    async fn keep_up(&self, _: &Conversation) {}

    async fn stop_turns(&self, children: &[Conversation]) {
        self.stopped.lock().extend(children.iter().map(|c| c.id));
    }

    fn timezone(&self) -> Tz {
        chrono_tz::UTC
    }
}

/// Has `turn` of `c` stopped for the newest of the person's words it has,
/// and them say [`SINCE`], if anything, too late for the stop to know,
/// `given` to the turn or not; then as a `whole`.
async fn stopped_for_a_message(
    store: &dyn BossStore,
    c: &Conversation,
    turn: &BossTurn,
    given: Option<bool>,
    whole: Option<Whole>,
) {
    let opening = given_as(turn.id());
    let live = LiveTurns::new("desk");
    let begun = live.begin_on("s1", SelfServe::Unanswerable, None, Some(&opening), None);
    let (running, _inbox) = begun.await.unwrap();
    turn.hears_in(running.heard_log());
    turn.live(Utc::now());
    let has = store.given(c.id, turn.id()).await.unwrap();
    let stop = Control::CancelMessage {
        id: opening,
        known: has.iter().map(|n| heard_as(n.seq)).collect(),
    };
    let ends = async {
        running.cancel_token().cancelled().await;
        match whole {
            Some(Whole::Stop) => {
                let stop = live.apply("s1", Control::Cancel);
                let settles = tokio::time::timeout(Duration::from_millis(50), stop);
                assert!(settles.await.is_err());
            }
            Some(Whole::Pause) => {
                store.pause(c.id, PauseWhy::Stop, None).await.unwrap();
            }
            None => {}
        }
        drop(running);
    };
    let (applied, ()) = tokio::join!(live.apply("s1", stop), ends);
    assert_eq!(applied, Applied::Settled);
    let Some(given) = given else { return };
    let since = kind_of(store, c, NoticeKind::Person, SINCE).await;
    if given {
        store.give(c.id, &[since], turn.id()).await.unwrap();
    }
}

fn runner(store: &Arc<dyn BossStore>, fake: &Arc<Fake>) -> Arc<Runner> {
    Runner::new(
        Arc::clone(fake) as Arc<dyn Hands>,
        Bosses::local(Arc::clone(store)),
        CancellationToken::new(),
    )
}

async fn conversation(store: &dyn BossStore) -> Conversation {
    store
        .ensure(
            Uuid::new_v4(),
            &BossKey::main("desk", Uuid::new_v4().to_string()),
        )
        .await
        .unwrap()
}

async fn notice(store: &dyn BossStore, c: &Conversation, text: &str) -> i64 {
    kind_of(store, c, NoticeKind::TurnEnd, text).await
}

async fn kind_of(store: &dyn BossStore, c: &Conversation, kind: NoticeKind, text: &str) -> i64 {
    store
        .record(&NewNotice {
            conversation: c.id,
            kind,
            source: "desk".into(),
            about: None,
            dedupe: text.into(),
            text: text.into(),
            at: Utc::now(),
            digest: None,
        })
        .await
        .unwrap()
        .unwrap()
}

/// Waits, a little at most, for `done`.
async fn until<F: std::future::Future<Output = bool>>(done: impl Fn() -> F) {
    for _ in 0..200 {
        if done().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("never came to pass");
}

/// Runs `woken` in the background and waits for its turn to begin.
async fn begun(r: &Arc<Runner>, fake: &Fake, c: &Conversation) -> tokio::task::JoinHandle<()> {
    let began = fake.began.notified();
    let (r, id) = (Arc::clone(r), c.id);
    let task = tokio::spawn(async move { r.woken(id).await.unwrap() });
    began.await;
    task
}

pub(super) async fn notices_are_given_oldest_first_and_done_once_kept(store: Arc<dyn BossStore>) {
    let fleet = Fleet::default();
    let fake = Fake::new(&fleet, true, []);
    let r = runner(&store, &fake);
    let c = conversation(store.as_ref()).await;
    for text in ["alpha", "bravo", "charlie"] {
        notice(store.as_ref(), &c, text).await;
    }
    r.woken(c.id).await.unwrap();

    let inputs = fake.inputs();
    assert_eq!(inputs.len(), 1, "one turn holds them all");
    let said = &inputs[0];
    assert!(said.starts_with(crate::desk_surface::CHECK_IN), "{said}");
    assert!(
        said.contains(crate::boss::work::INDEX),
        "a first turn is given its list: {said}"
    );
    let notices = &said[said.find("[Notices since").unwrap()..];
    let at = |t: &str| notices.find(t).unwrap();
    assert!(at("1. ") < at("alpha") && at("alpha") < at("bravo") && at("bravo") < at("charlie"));
    assert!(
        store.pending(c.id, 10).await.unwrap().is_empty(),
        "all done"
    );
    assert!(!said.contains("(again"), "{said}");
}

pub(super) async fn what_arrives_mid_run_goes_into_the_running_turn(store: Arc<dyn BossStore>) {
    let fleet = Fleet::default();
    let fake = Fake::new(&fleet, true, []);
    let r = runner(&store, &fake);
    let c = conversation(store.as_ref()).await;
    notice(store.as_ref(), &c, "Ticket 1 finished.").await;
    fake.hold();
    let task = begun(&r, &fake, &c).await;
    notice(store.as_ref(), &c, "PR #618 is green.").await;
    r.woken(c.id).await.unwrap();
    let followed = fake.followed.lock().clone();
    assert_eq!(followed.len(), 1);
    assert!(followed[0].contains("PR #618 is green."), "{followed:?}");
    fake.open();
    task.await.unwrap();

    assert_eq!(
        fake.inputs().len(),
        1,
        "no second turn: it was taken mid-run"
    );
    assert!(store.pending(c.id, 10).await.unwrap().is_empty());
}

/// A turn held at its gate in `round` of 16, having begun on one notice.
async fn held_in(
    store: &Arc<dyn BossStore>,
    round: u32,
) -> (
    Arc<Fake>,
    Arc<Runner>,
    Conversation,
    tokio::task::JoinHandle<()>,
) {
    let fake = Fake::new(&Fleet::default(), true, []);
    *fake.rounds.lock() = Some((round, 16));
    let r = runner(store, &fake);
    let c = conversation(store.as_ref()).await;
    notice(store.as_ref(), &c, "Ticket 1 finished.").await;
    fake.hold();
    let task = begun(&r, &fake, &c).await;
    (fake, r, c, task)
}

/// DW-943: a turn that took in notice after notice ran out of rounds on
/// the last.
pub(super) async fn a_turn_past_half_its_rounds_takes_in_only_what_is_waited_on(
    store: Arc<dyn BossStore>,
) {
    for (round, winds_down) in [(7, false), (8, true)] {
        let (fake, r, c, task) = held_in(&store, round).await;
        notice(store.as_ref(), &c, "PR #618 is green.").await;
        r.woken(c.id).await.unwrap();
        assert_eq!(fake.followed.lock().len(), usize::from(!winds_down));
        person(store.as_ref(), &c, "dm:m1", "how is it going?").await;
        kind_of(store.as_ref(), &c, NoticeKind::Asked, "Which bucket?").await;
        r.woken(c.id).await.unwrap();
        let followed = fake.followed.lock().clone();
        let last = followed.last().unwrap();
        assert!(
            last.contains("how is it going?") && last.contains("Which bucket?"),
            "{followed:?}"
        );
        assert!(!last.contains("PR #618"), "{followed:?}");
        assert_eq!(last.contains(HELD), winds_down, "{followed:?}");
        fake.open();
        task.await.unwrap();

        let inputs = fake.inputs();
        assert_eq!(inputs.len(), 1 + usize::from(winds_down), "{inputs:?}");
        if winds_down {
            assert!(inputs[1].contains("PR #618 is green."), "{inputs:?}");
            assert!(!inputs[1].contains("(again"), "never given: {inputs:?}");
        }
        assert!(store.pending(c.id, 10).await.unwrap().is_empty());
    }
}

pub(super) async fn the_persons_words_reach_a_turn_winding_down_past_all_it_leaves(
    store: Arc<dyn BossStore>,
) {
    let (fake, r, c, task) = held_in(&store, 12).await;
    for n in 0..=ROUND_NOTICES {
        notice(store.as_ref(), &c, &format!("Ticket {n} moved.")).await;
    }
    person(store.as_ref(), &c, "dm:m1", "how is it going?").await;
    r.woken(c.id).await.unwrap();
    let followed = fake.followed.lock().clone();
    assert!(followed[0].contains("how is it going?"), "{followed:?}");
    fake.open();
    task.await.unwrap();
    assert!(store.pending(c.id, 1).await.unwrap().is_empty());
}

/// A child's routine word to main, as [`super::channels::tell_main`] keeps
/// a helper's answer.
async fn answered(store: &dyn BossStore, c: &Conversation, n: usize) {
    store
        .record(&NewNotice {
            conversation: c.id,
            kind: NoticeKind::Channel,
            source: "hub".into(),
            about: None,
            dedupe: format!("channel:{}:answered:{n}", Uuid::new_v4()),
            text: format!("A helper answered request {n}."),
            at: Utc::now(),
            digest: None,
        })
        .await
        .unwrap()
        .unwrap();
}

pub(super) async fn routine_words_take_a_round_only_once_they_fill_one(store: Arc<dyn BossStore>) {
    let fleet = Fleet::default();
    let fake = Fake::new(&fleet, true, []);
    let r = runner(&store, &fake);
    let c = conversation(store.as_ref()).await;
    for n in 0..ROUND_NOTICES - 1 {
        answered(store.as_ref(), &c, n).await;
    }
    r.woken(c.id).await.unwrap();
    assert!(fake.inputs().is_empty(), "short of a round, they wait");

    let over = 3;
    for n in ROUND_NOTICES - 1..ROUND_NOTICES + over {
        answered(store.as_ref(), &c, n).await;
    }
    r.woken(c.id).await.unwrap();
    r.woken(c.id).await.unwrap();
    assert_eq!(fake.inputs().len(), 1, "one round of them, never another");
    assert_eq!(
        store.pending(c.id, ROUND_NOTICES).await.unwrap().len(),
        over,
        "what is left of them waits for the next"
    );
}

pub(super) async fn a_turn_out_of_rounds_is_gone_on_from_a_few_times(store: Arc<dyn BossStore>) {
    let most = usize::try_from(OUT_OF_ROUNDS_MOST).unwrap();
    for (ran_out, turns) in [(1, 2), (most, most + 1), (most + 2, most + 1)] {
        let script = std::iter::repeat_n(Turn::OutOfRounds, ran_out);
        let fake = Fake::new(&Fleet::default(), true, script);
        let r = runner(&store, &fake);
        let c = conversation(store.as_ref()).await;
        notice(store.as_ref(), &c, "Ticket 1 finished.").await;
        r.woken(c.id).await.unwrap();
        let inputs = fake.inputs();
        assert_eq!(inputs.len(), turns, "{ran_out} ran out: {inputs:?}");
        assert!(inputs[1..].iter().all(|i| i.contains(GO_ON)), "{inputs:?}");
        assert!(store.pending(c.id, 10).await.unwrap().is_empty());
    }
}

pub(super) async fn what_goes_on_from_a_limited_phones_turn_is_held_to_that_phone(
    store: Arc<dyn BossStore>,
) {
    let phone = Uuid::new_v4();
    let fake = Fake::new(&Fleet::default(), true, [Turn::OutOfRounds]);
    fake.limited_phones.lock().insert(phone);
    let r = runner(&store, &fake);
    let c = conversation(store.as_ref()).await;
    let words = notice(store.as_ref(), &c, "ship it");
    workforce_desk::phone::speaking(Some(phone), words).await;
    r.woken(c.id).await.unwrap();
    assert_eq!(fake.inputs().len(), 2);
    let phones: Vec<_> = fake.phones.lock().clone();
    assert_eq!(phones, [HashSet::from([phone]), HashSet::from([phone])]);
}

pub(super) async fn a_limited_phones_words_have_a_turn_of_their_own(store: Arc<dyn BossStore>) {
    let phone = Uuid::new_v4();
    for limited in [true, false] {
        let fleet = Fleet::default();
        let fake = Fake::new(&fleet, true, []);
        if limited {
            fake.limited_phones.lock().insert(phone);
        }
        let r = runner(&store, &fake);
        let c = conversation(store.as_ref()).await;
        let phoned = |text: &'static str| {
            workforce_desk::phone::speaking(Some(phone), notice(store.as_ref(), &c, text))
        };
        notice(store.as_ref(), &c, "alpha at the computer").await;
        phoned("bravo by phone").await;
        notice(store.as_ref(), &c, "charlie at the computer").await;
        fake.hold();
        let task = begun(&r, &fake, &c).await;
        phoned("delta by phone").await;
        r.woken(c.id).await.unwrap();
        let followed = fake.followed.lock().len();
        fake.open();
        task.await.unwrap();

        let inputs = fake.inputs();
        let holds = |input: &str, words: &[&str]| words.iter().all(|w| input.contains(w));
        let computers = ["alpha at", "charlie at"];
        assert!(holds(&inputs[0], &computers), "{inputs:?}");
        assert_eq!(inputs[0].contains("bravo by"), !limited, "{inputs:?}");
        assert_eq!(followed, usize::from(!limited));
        assert_eq!(inputs.len(), 1 + usize::from(limited), "{inputs:?}");
        if limited {
            assert!(holds(&inputs[1], &["bravo by", "delta by"]), "{inputs:?}");
            assert!(!computers.iter().any(|w| inputs[1].contains(w)));
        }
        assert!(store.pending(c.id, 10).await.unwrap().is_empty());
    }
}

pub(super) async fn a_codex_boss_is_given_what_came_mid_run_once_its_run_ends(
    store: Arc<dyn BossStore>,
) {
    let fleet = Fleet::default();
    let fake = Fake::new(&fleet, false, []);
    let r = runner(&store, &fake);
    let c = conversation(store.as_ref()).await;
    notice(store.as_ref(), &c, "Ticket 1 finished.").await;
    fake.hold();
    let task = begun(&r, &fake, &c).await;
    notice(store.as_ref(), &c, "PR #618 is green.").await;
    r.woken(c.id).await.unwrap();
    assert!(
        store.pending(c.id, 10).await.unwrap().len() == 1,
        "it waits, pending, for the run to end"
    );
    fake.open();
    task.await.unwrap();

    let inputs = fake.inputs();
    assert_eq!(inputs.len(), 2, "the next turn has it");
    assert!(inputs[1].contains("PR #618 is green."), "{}", inputs[1]);
    assert!(
        !inputs[1].contains("(again"),
        "never given before: {}",
        inputs[1]
    );
    assert!(store.pending(c.id, 10).await.unwrap().is_empty());
}

pub(super) async fn a_cancelled_runner_begins_no_turn_and_leaves_its_notices_to_the_next(
    store: Arc<dyn BossStore>,
) {
    let fleet = Fleet::default();
    let fake = Fake::new(&fleet, false, []);
    let r = runner(&store, &fake);
    let c = conversation(store.as_ref()).await;
    notice(store.as_ref(), &c, "Ticket 1 finished.").await;
    fake.hold();
    let task = begun(&r, &fake, &c).await;
    notice(store.as_ref(), &c, "PR #618 is green.").await;
    r.cancel.cancel();
    r.woken(c.id).await.unwrap();
    fake.open();
    task.await.unwrap();
    r.woken(c.id).await.unwrap();

    assert_eq!(fake.inputs().len(), 1, "only the turn begun before");
    runner(&store, &fake).woken(c.id).await.unwrap();
    let inputs = fake.inputs();
    assert_eq!(inputs.len(), 2, "the hub that runs next has it");
    assert!(
        inputs[1].contains("PR #618 is green.") && !inputs[1].contains("(again"),
        "never given before: {}",
        inputs[1]
    );
    assert!(store.pending(c.id, 10).await.unwrap().is_empty());
}

pub(super) async fn two_replicas_run_one_turn_and_give_no_notice_twice(store: Arc<dyn BossStore>) {
    let fleet = Fleet::default();
    let (one, two) = (Fake::new(&fleet, true, []), Fake::new(&fleet, true, []));
    let (a, b) = (runner(&store, &one), runner(&store, &two));
    let c = conversation(store.as_ref()).await;
    notice(store.as_ref(), &c, "Ticket 1 finished.").await;
    one.hold();
    let task = begun(&a, &one, &c).await;
    notice(store.as_ref(), &c, "Ticket 2 finished.").await;
    b.woken(c.id).await.unwrap();
    assert!(two.inputs().is_empty(), "the other replica runs no turn");
    a.woken(c.id).await.unwrap();
    one.open();
    task.await.unwrap();
    b.woken(c.id).await.unwrap();

    assert_eq!(one.inputs().len(), 1);
    assert!(two.inputs().is_empty());
    let given: Vec<String> = one
        .inputs()
        .into_iter()
        .chain(one.followed.lock().clone())
        .collect();
    for ticket in ["Ticket 1 finished.", "Ticket 2 finished."] {
        let times: usize = given.iter().map(|t| t.matches(ticket).count()).sum();
        assert_eq!(times, 1, "{ticket} given once: {given:?}");
    }
    assert!(store.pending(c.id, 10).await.unwrap().is_empty());
}

pub(super) async fn a_turn_lost_with_its_replica_is_given_again_said_so(store: Arc<dyn BossStore>) {
    let fleet = Fleet::default();
    let (lost, next) = (Fake::new(&fleet, true, []), Fake::new(&fleet, true, []));
    let c = conversation(store.as_ref()).await;
    notice(store.as_ref(), &c, "Ticket 1 finished.").await;
    lost.hold();
    let a = runner(&store, &lost);
    let task = begun(&a, &lost, &c).await;
    task.abort();
    let _ = task.await;
    assert!(
        store.pending(c.id, 10).await.unwrap().is_empty(),
        "given to the turn that was lost"
    );

    runner(&store, &next).swept(Duration::ZERO).await.unwrap();
    // The sweep wakes whatever waits in the store, which the Postgres run
    // shares with the tests before this one: only `c`'s turns are counted.
    until(|| async {
        store.pending(c.id, 10).await.unwrap().is_empty() && next.inputs_of(c.id).len() == 1
    })
    .await;
    let inputs = next.inputs_of(c.id);
    assert!(
        inputs[0].contains("(again: you may have seen this"),
        "the sweep found it, no new notice needed: {}",
        inputs[0]
    );
    let left = store.conversation(c.id).await.unwrap().unwrap();
    assert!(left.pause.is_none());
}

pub(super) async fn what_never_reached_the_boss_is_given_again_unmarked(store: Arc<dyn BossStore>) {
    let fleet = Fleet::default();
    let fake = Fake::new(&fleet, true, [Turn::Unrun, Turn::TookNothing, Turn::Cut]);
    let r = runner(&store, &fake);
    let c = conversation(store.as_ref()).await;
    notice(store.as_ref(), &c, "Ticket 1 finished.").await;
    r.woken(c.id).await.unwrap();
    assert_eq!(
        store.pending(c.id, 10).await.unwrap()[0].gives,
        0,
        "the DM stayed busy"
    );

    fake.hold();
    let task = begun(&r, &fake, &c).await;
    notice(store.as_ref(), &c, "PR #618 is green.").await;
    r.woken(c.id).await.unwrap();
    assert_eq!(fake.followed.lock().len(), 1);
    fake.open();
    task.await.unwrap();
    let inputs = fake.inputs();
    assert_eq!(inputs.len(), 3, "the follow-up it never took came next");
    assert!(inputs[2].contains("PR #618 is green."), "{}", inputs[2]);
    assert!(!inputs[2].contains("(again"), "never taken: {}", inputs[2]);

    r.woken(c.id).await.unwrap();
    assert!(
        fake.inputs()[3].contains("(again"),
        "cut off by a shutdown, it may have been seen"
    );
}

/// A reply told while the person's later words waited in a follow-up the
/// turn never took was no reply to them: the turn given them next owes one.
pub(super) async fn a_reply_before_a_follow_up_was_taken_is_none_to_it(store: Arc<dyn BossStore>) {
    let fleet = Fleet::default();
    let fake = Fake::new(&fleet, true, [Turn::TookNothing]);
    let r = runner(&store, &fake);
    let c = conversation(store.as_ref()).await;
    person(store.as_ref(), &c, "dm:m1", "Draw me the board.").await;
    fake.hold();
    let task = begun(&r, &fake, &c).await;
    person(store.as_ref(), &c, "dm:m2", "And the epics?").await;
    r.woken(c.id).await.unwrap();
    assert_eq!(fake.followed.lock().len(), 1);
    work::asks::replied(store.as_ref(), &c, None).await.unwrap();
    fake.open();
    task.await.unwrap();
    let replied = |dedupe: &'static str| {
        let (store, id) = (Arc::clone(&store), work::asks::ask_id(c.id, dedupe));
        async move { store.item(id).await.unwrap().unwrap().replied_at }
    };
    assert!(replied("dm:m1").await.is_some(), "heard, it was replied to");
    assert_eq!(
        replied("dm:m2").await,
        None,
        "never heard, never replied to"
    );
}

pub(super) async fn each_round_shows_what_it_gives_before_the_boss_has_it(
    store: Arc<dyn BossStore>,
) {
    let fleet = Fleet::default();
    let fake = Fake::new(&fleet, true, []);
    let r = runner(&store, &fake);
    let c = conversation(store.as_ref()).await;
    let first = notice(store.as_ref(), &c, "Ticket 1 finished.").await;
    *fake.unshowable.lock() = true;
    r.woken(c.id).await.unwrap();
    assert!(fake.inputs().is_empty(), "never given unshown");
    let pending = store.pending(c.id, 10).await.unwrap();
    assert_eq!(
        (pending.len(), pending[0].gives),
        (1, 0),
        "as never given, and tried again"
    );
    let failing = store.conversation(c.id).await.unwrap().unwrap();
    assert_eq!(
        (failing.pause.map(|p| p.why), failing.failures),
        (Some(PauseWhy::Failing), 1),
        "a failure of its turn, waited out and said as one, never silent"
    );

    store.resume(c.id, &[PauseWhy::Failing]).await.unwrap();
    *fake.unshowable.lock() = false;
    fake.hold();
    let task = begun(&r, &fake, &c).await;
    let second = notice(store.as_ref(), &c, "PR #618 is green.").await;
    r.woken(c.id).await.unwrap();
    fake.open();
    task.await.unwrap();
    assert_eq!(
        fake.shown.lock().clone(),
        [vec![first], vec![second]],
        "the round, then what came into it mid-run"
    );
}

pub(super) async fn stop_pauses_and_keeps_the_notices_until_the_person_speaks(
    store: Arc<dyn BossStore>,
) {
    let fleet = Fleet::default();
    let fake = Fake::new(&fleet, true, [Turn::Stopped]);
    let r = runner(&store, &fake);
    let c = conversation(store.as_ref()).await;
    notice(store.as_ref(), &c, "Ticket 1 finished.").await;
    r.woken(c.id).await.unwrap();
    let paused = store.conversation(c.id).await.unwrap().unwrap().pause;
    assert_eq!(paused.map(|p| p.why), Some(PauseWhy::Stop));
    notice(store.as_ref(), &c, "Ticket 2 finished.").await;
    r.woken(c.id).await.unwrap();
    assert_eq!(
        fake.inputs().len(),
        1,
        "a stopped conversation runs no turn"
    );
    assert_eq!(store.pending(c.id, 10).await.unwrap().len(), 2, "they wait");

    let bosses = Bosses::local(Arc::clone(&store));
    super::super::conversation::person_spoke(&bosses, &c)
        .await
        .unwrap();
    r.woken(c.id).await.unwrap();
    let inputs = fake.inputs();
    assert_eq!(inputs.len(), 2);
    assert!(inputs[1].contains("Ticket 1") && inputs[1].contains("Ticket 2"));
    assert!(store
        .conversation(c.id)
        .await
        .unwrap()
        .unwrap()
        .pause
        .is_none());
}

/// DW-979: the person's words given to a turn mid-run, which it never got
/// to before it stalled and was cut, are answered by the fresh turn.
pub(super) async fn words_given_mid_run_to_a_stalled_turn_are_answered_by_the_next(
    store: Arc<dyn BossStore>,
) {
    let fleet = Fleet::default();
    let fake = Fake::new(&fleet, true, [Turn::Stalled]);
    let r = runner(&store, &fake);
    let c = conversation(store.as_ref()).await;
    notice(store.as_ref(), &c, "Ticket 1 finished.").await;
    fake.hold();
    let task = begun(&r, &fake, &c).await;
    person(store.as_ref(), &c, "dm:m1", "are you there?").await;
    r.woken(c.id).await.unwrap();
    assert_eq!(fake.followed.lock().len(), 1, "given mid-run");
    fake.open();
    task.await.unwrap();

    let inputs = fake.inputs();
    assert_eq!(inputs.len(), 2, "{inputs:?}");
    assert!(
        inputs[1].contains("are you there?") && inputs[1].contains("Ticket 1"),
        "{}",
        inputs[1]
    );
    assert!(store.pending(c.id, 10).await.unwrap().is_empty());
}

/// DW-1302, a regression guard: the person's words handed to a turn that
/// ended without taking them are owed still, and a fresh turn starts on
/// them at once, nothing else waking it. (One cut instead is
/// [`words_given_mid_run_to_a_stalled_turn_are_answered_by_the_next`].)
pub(super) async fn words_handed_to_a_turn_ending_without_them_start_one_at_once(
    store: Arc<dyn BossStore>,
) {
    let fleet = Fleet::default();
    let fake = Fake::new(&fleet, true, [Turn::TookNothing]);
    let r = runner(&store, &fake);
    let c = conversation(store.as_ref()).await;
    notice(store.as_ref(), &c, "Ticket 1 finished.").await;
    fake.hold();
    let task = begun(&r, &fake, &c).await;
    person(store.as_ref(), &c, "dm:m1", "are you there?").await;
    r.woken(c.id).await.unwrap();
    assert_eq!(fake.followed.lock().len(), 1, "handed mid-run");
    fake.open();
    task.await.unwrap();

    let inputs = fake.inputs();
    assert_eq!(inputs.len(), 2, "{inputs:?}");
    assert!(inputs[1].contains("are you there?"), "{}", inputs[1]);
    assert!(store.pending(c.id, 10).await.unwrap().is_empty());
}

/// DW-979: a stalled turn is started again at once the first time, saying
/// so; stalling again backs off as failing turns do, saying when it tries
/// again; and what it was given waits, answered once a turn is kept.
pub(super) async fn a_stalled_turn_starts_again_then_backs_off_and_nothing_is_dropped(
    store: Arc<dyn BossStore>,
) {
    let fleet = Fleet::default();
    let fake = Fake::new(&fleet, true, [Turn::Stalled, Turn::Stalled]);
    let r = runner(&store, &fake);
    let c = conversation(store.as_ref()).await;
    notice(store.as_ref(), &c, "Ticket 1 finished.").await;
    r.woken(c.id).await.unwrap();

    assert_eq!(fake.inputs().len(), 2, "started again once at once");
    let said = fake.said.lock().clone();
    assert_eq!(
        said[0],
        "That turn went 3 minutes without a word, so I stopped it and started again."
    );
    assert!(
        said[1].starts_with(
            "That turn went 3 minutes without a word, so I stopped it. I'll try again at "
        ) && said[1].ends_with("; Resume tries now."),
        "{}",
        said[1]
    );
    let now = store.conversation(c.id).await.unwrap().unwrap();
    assert_eq!(now.pause.as_ref().map(|p| p.why), Some(PauseWhy::Failing));
    assert_eq!(now.failures, 2);
    assert_eq!(
        store.pending(c.id, 10).await.unwrap().len(),
        1,
        "still owed"
    );

    store.resume(c.id, &[PauseWhy::Failing]).await.unwrap();
    r.woken(c.id).await.unwrap();
    assert_eq!(fake.inputs().len(), 3);
    assert!(store.pending(c.id, 10).await.unwrap().is_empty());
    assert_eq!(store.conversation(c.id).await.unwrap().unwrap().failures, 0);
}

/// DW-979: the person writing to a conversation backing off after failing
/// turns has it try again now, as Resume would.
pub(super) async fn writing_to_a_failing_conversation_tries_again_now(store: Arc<dyn BossStore>) {
    let fleet = Fleet::default();
    let fake = Fake::new(&fleet, true, [Turn::Failed]);
    let r = runner(&store, &fake);
    let c = conversation(store.as_ref()).await;
    notice(store.as_ref(), &c, "Ticket 1 finished.").await;
    r.woken(c.id).await.unwrap();
    let paused = store.conversation(c.id).await.unwrap().unwrap().pause;
    assert_eq!(paused.map(|p| p.why), Some(PauseWhy::Failing));

    person(store.as_ref(), &c, "dm:m1", "hello?").await;
    let bosses = Bosses::local(Arc::clone(&store));
    super::super::conversation::person_spoke(&bosses, &c)
        .await
        .unwrap();
    r.woken(c.id).await.unwrap();
    assert_eq!(fake.inputs().len(), 2, "it tried again at once");
    assert!(store.pending(c.id, 10).await.unwrap().is_empty());
}

pub(super) async fn the_list_is_given_again_after_a_compaction_only(store: Arc<dyn BossStore>) {
    let fleet = Fleet::default();
    let fake = Fake::new(
        &fleet,
        true,
        [Turn::Kept, Turn::Compacted, Turn::Kept, Turn::Kept],
    );
    let r = runner(&store, &fake);
    let c = conversation(store.as_ref()).await;
    for n in 1..=4 {
        notice(store.as_ref(), &c, &format!("Ticket {n} finished.")).await;
        r.woken(c.id).await.unwrap();
    }
    let regiven: Vec<bool> = fake
        .inputs()
        .iter()
        .map(|i| i.contains(crate::boss::work::INDEX))
        .collect();
    assert_eq!(
        regiven,
        [true, false, true, false],
        "first, then after the turn that compacted, and once"
    );
}

pub(super) async fn the_list_is_given_again_after_an_idle_compaction(store: Arc<dyn BossStore>) {
    let fleet = Fleet::default();
    let fake = Fake::new(&fleet, true, []);
    *fake.idle_compacts.lock() = true;
    let r = runner(&store, &fake);
    let c = conversation(store.as_ref()).await;
    for n in 1..=2 {
        notice(store.as_ref(), &c, &format!("Ticket {n} finished.")).await;
        r.woken(c.id).await.unwrap();
        until(|| async { *fake.compactions.lock() == n && r.compacting.lock().is_empty() }).await;
    }
    let regiven: Vec<bool> = fake
        .inputs()
        .iter()
        .map(|i| i.contains(crate::boss::work::INDEX))
        .collect();
    assert_eq!(
        regiven,
        [true, true],
        "a compaction the hub made while idle starts the context over, whatever route reads it next"
    );
}

pub(super) async fn failing_turns_back_off_say_so_once_and_say_when_back(
    store: Arc<dyn BossStore>,
) {
    let fleet = Fleet::default();
    let fake = Fake::new(&fleet, true, [Turn::Failed, Turn::Failed, Turn::Failed]);
    let r = runner(&store, &fake);
    let c = conversation(store.as_ref()).await;
    notice(store.as_ref(), &c, "Ticket 1 finished.").await;
    for n in 1..=3 {
        r.woken(c.id).await.unwrap();
        let now = store.conversation(c.id).await.unwrap().unwrap();
        let pause = now.pause.unwrap();
        assert_eq!(pause.why, PauseWhy::Failing);
        assert!(
            pause.until.unwrap() > Utc::now(),
            "a wait before the next try"
        );
        assert_eq!(now.failures, n);
        r.woken(c.id).await.unwrap();
        assert_eq!(
            fake.inputs().len(),
            n as usize,
            "nothing runs while it waits"
        );
        store.resume(c.id, &[PauseWhy::Failing]).await.unwrap();
    }
    assert_eq!(
        fake.said.lock().clone(),
        ["I'm failing to run (3 in a row). I'll keep trying; Resume tries again now."],
        "never the raw error, which is logged"
    );
    assert_eq!(
        store.pending(c.id, 10).await.unwrap().len(),
        1,
        "still owed"
    );

    r.woken(c.id).await.unwrap();
    assert!(fake.inputs()[3].contains("(again"), "it may have been seen");
    assert_eq!(fake.said.lock().last().unwrap(), "Back: I'm running again.");
    assert_eq!(store.conversation(c.id).await.unwrap().unwrap().failures, 0);
    assert!(store.pending(c.id, 10).await.unwrap().is_empty());
}

/// §15.4: past the person's limit a conversing boss's turn still runs, as
/// coordination, its crossing told once with no model call; and it is
/// refused a new session.
pub(super) async fn at_the_limit_a_conversing_boss_keeps_coordinating(store: Arc<dyn BossStore>) {
    let install = Install::new(Arc::clone(&store), Some((95.0, None)));
    let (replica, limits) = install.replica();
    read(&replica, 96.0);
    let fleet = Fleet::default();
    let fake = Fake::limited(&fleet, Arc::clone(&limits), []);
    let r = runner(&store, &fake);
    let c = install.conversation().await;
    notice(store.as_ref(), &c, "Ticket 3 finished.").await;

    r.woken(c.id).await.unwrap();

    assert_eq!(fake.inputs().len(), 1, "its turn ran");
    assert_eq!(fake.works.lock()[0].class, WorkClass::Coordination);
    let said = install.told.said();
    assert_eq!(said.len(), 1, "{said:?}");
    assert!(said[0].contains("I'm still coordinating"), "{}", said[0]);
    assert!(store
        .conversation(c.id)
        .await
        .unwrap()
        .unwrap()
        .pause
        .is_none());
    assert!(limits
        .start_refused(&c)
        .await
        .is_some_and(|why| why.starts_with("Not started: ")));

    notice(store.as_ref(), &c, "Ticket 4 finished.").await;
    r.woken(c.id).await.unwrap();
    assert_eq!(fake.inputs().len(), 2);
    assert_eq!(install.told.said().len(), 1, "told once");
}

/// §15.4: a turn the spent plan refused pauses the conversation for the
/// plan, said once and never as failing; nothing runs while it waits, and
/// at the reset it is back once and one turn runs on what is pending.
pub(super) async fn a_spent_plan_pauses_its_turns_and_is_back_once_at_the_reset(
    store: Arc<dyn BossStore>,
) {
    let install = Install::new(Arc::clone(&store), Some((95.0, None)));
    let (replica, limits) = install.replica();
    let fleet = Fleet::default();
    let fake = Fake::limited(&fleet, limits, [Turn::Failed]);
    let r = runner(&store, &fake);
    let c = install.conversation().await;
    notice(store.as_ref(), &c, "Ticket 3 finished.").await;
    fake.hold();
    let task = begun(&r, &fake, &c).await;
    *replica.spent.lock() = Some(Utc::now() + chrono::Duration::milliseconds(300));
    fake.open();
    task.await.unwrap();

    let now = store.conversation(c.id).await.unwrap().unwrap();
    assert_eq!(now.pause.map(|p| p.why), Some(PauseWhy::Plan));
    assert_eq!(now.failures, 0, "not failing");
    let said = install.told.said();
    assert_eq!(said.len(), 1, "{said:?}");
    assert!(
        said[0].starts_with(
            "I've hit your plan's limit, and no other login of yours could take my turns."
        ),
        "{}",
        said[0]
    );
    notice(store.as_ref(), &c, "PR #618 is green.").await;
    r.woken(c.id).await.unwrap();
    assert_eq!(fake.inputs().len(), 1, "nothing runs while paused");

    tokio::time::sleep(Duration::from_millis(400)).await;
    *replica.spent.lock() = None;
    r.sweep().await.unwrap();
    until(|| async { fake.inputs().len() == 2 }).await;
    let said = install.told.said();
    assert_eq!(
        said.iter().filter(|s| s.starts_with("Back")).count(),
        1,
        "{said:?}"
    );
    let input = &fake.inputs()[1];
    assert!(
        input.contains("Ticket 3 finished.") && input.contains("PR #618 is green."),
        "{input}"
    );
    until(|| async { store.pending(c.id, 10).await.unwrap().is_empty() }).await;
}

/// §15.11: a round whose limits can't be read is never run unweighed nor
/// left silent: it fails as a turn does, waits, and is said if it keeps on.
pub(super) async fn a_round_its_limits_cant_weigh_fails_as_a_turn_does(store: Arc<dyn BossStore>) {
    let fleet = Fleet::default();
    let fake = Fake::new(&fleet, true, []);
    *fake.unweighable.lock() = true;
    let r = runner(&store, &fake);
    let c = conversation(store.as_ref()).await;
    notice(store.as_ref(), &c, "Ticket 1 finished.").await;
    r.woken(c.id).await.unwrap();

    assert!(fake.inputs().is_empty(), "nothing ran unweighed");
    let now = store.conversation(c.id).await.unwrap().unwrap();
    assert_eq!(now.pause.map(|p| p.why), Some(PauseWhy::Failing));
    assert_eq!(now.failures, 1);
    assert_eq!(
        store.pending(c.id, 10).await.unwrap().len(),
        1,
        "still owed"
    );

    *fake.unweighable.lock() = false;
    store.resume(c.id, &[PauseWhy::Failing]).await.unwrap();
    r.woken(c.id).await.unwrap();
    assert_eq!(fake.inputs().len(), 1);
}

#[test]
fn the_wait_doubles_to_its_most() {
    assert_eq!(backoff(1), SWEEP);
    assert_eq!(backoff(2), SWEEP * 2);
    assert_eq!(backoff(30), MOST_BACKOFF);
}

/// The person's words to `c`, their notice keyed `dedupe`.
async fn person(store: &dyn BossStore, c: &Conversation, dedupe: &str, words: &str) {
    store
        .record(&NewNotice {
            conversation: c.id,
            kind: NoticeKind::Person,
            source: "desk".into(),
            about: None,
            dedupe: dedupe.into(),
            text: words.into(),
            at: Utc::now(),
            digest: None,
        })
        .await
        .unwrap()
        .unwrap();
}

/// Makes `c`'s ask of the person's words `dedupe` owed back to the boss
/// now, as its time having come.
async fn time_comes(store: &dyn BossStore, c: &Conversation, dedupe: &str) {
    comes_due(store, work::asks::ask_id(c.id, dedupe)).await;
}

/// [`time_comes`], of the ask `id`.
async fn comes_due(store: &dyn BossStore, id: Uuid) {
    let ask = store.item(id).await.unwrap().unwrap();
    let owed = ask.carry_at.expect("owed back to the boss");
    store.fire_carry(ask.id, owed, None).await.unwrap();
    store
        .carry(ask.id, None, Utc::now() - chrono::Duration::seconds(1))
        .await
        .unwrap();
}

/// A request of `c`'s waiting on a session at work for it: the request,
/// the session, and when it is due should that work never end.
async fn at_work_for(store: &dyn BossStore, c: &Conversation) -> (Uuid, String, DateTime<Utc>) {
    let now = Utc::now().trunc_subsecs(6);
    let ask = store
        .add_item(&WorkItem {
            kind: crate::boss::store::ItemKind::Ask,
            source: Some("asked:dm:m0".into()),
            title: "is the nightly build green?".into(),
            ..work::blank(Uuid::new_v4(), c.id, now, now)
        })
        .await
        .unwrap();
    let session = Uuid::new_v4().to_string();
    let due = now + chrono::Duration::hours(2);
    let since = now - chrono::Duration::seconds(1);
    let waiting = work::waits::waiting_on(&session, since, due);
    assert!(store.rewait(&ask, &waiting).await.unwrap());
    (ask.id, session, due)
}

/// The notice to `c` that `session`'s turn ended.
async fn turn_ended(store: &dyn BossStore, c: &Conversation, session: &str) {
    store
        .record(&NewNotice {
            conversation: c.id,
            kind: NoticeKind::TurnEnd,
            source: "crew".into(),
            about: Some(format!("session:{session}")),
            dedupe: format!("turn_end:{session}:1"),
            text: "The nightly build finished its turn.".into(),
            at: Utc::now(),
            digest: None,
        })
        .await
        .unwrap()
        .unwrap();
}

/// Whether the request `id` still waits on its work as it did, due at
/// `due`.
async fn going_on(store: &dyn BossStore, id: Uuid, due: DateTime<Utc>) -> bool {
    let ask = store.item(id).await.unwrap().unwrap();
    work::waits::work_waited(&ask)
        && ask.due_at == Some(due)
        && ask.carry_at.is_none()
        && ask.work.iter().all(|w| w.ended.is_none())
}

/// Marks done what `c` still has to give its boss, so that no sweep of a
/// later test of the same store runs a turn of it.
async fn nothing_left(store: &dyn BossStore, c: &Conversation) {
    let turn = crate::boss::newer_word::turn_id(c.id, store.begin_turn(c.id).await.unwrap());
    let seqs: Vec<i64> = store
        .pending(c.id, 40)
        .await
        .unwrap()
        .iter()
        .map(|n| n.seq)
        .collect();
    store.give(c.id, &seqs, &turn).await.unwrap();
    store.settle(c.id, &turn).await.unwrap();
}

/// DW-1302 §7.2: the end of a request's work, heard by a turn that never
/// ran, goes on as it was, and is heard again by the next turn; that one
/// kept, telling nothing of it, the request is owed back to the boss, still
/// to be answered.
pub(super) async fn the_end_of_a_requests_work_counts_once_a_turn_that_heard_it_is_kept(
    store: Arc<dyn BossStore>,
) {
    let fleet = Fleet::default();
    let fake = Fake::new(&fleet, true, [Turn::Unrun, Turn::Kept]);
    let r = runner(&store, &fake);
    let c = conversation(store.as_ref()).await;
    let (ask, session, due) = at_work_for(store.as_ref(), &c).await;
    turn_ended(store.as_ref(), &c, &session).await;

    r.woken(c.id).await.unwrap();
    assert!(
        going_on(store.as_ref(), ask, due).await,
        "heard by a turn never run: going on as it was"
    );
    r.woken(c.id).await.unwrap();
    assert_eq!(fake.inputs().len(), 2, "the end given again");
    let owed = store.item(ask).await.unwrap().unwrap();
    assert!(
        owed.state.is_open()
            && owed.waits_on.is_none()
            && owed
                .carry_at
                .is_some_and(|at| at - Utc::now() < chrono::Duration::minutes(2)),
        "told nothing of it: owed back, still to be answered, {owed:?}"
    );
    assert!(store
        .close_item(&owed, "answered", Utc::now())
        .await
        .unwrap());
}

/// DW-1302 §7.2: the end of a request's work heard by a turn that ran and
/// failed goes on as it was, to be heard again by the next.
pub(super) async fn the_end_of_a_requests_work_heard_by_a_failed_turn_goes_on(
    store: Arc<dyn BossStore>,
) {
    let fleet = Fleet::default();
    let fake = Fake::new(&fleet, true, [Turn::Failed]);
    let r = runner(&store, &fake);
    let c = conversation(store.as_ref()).await;
    let (ask, session, due) = at_work_for(store.as_ref(), &c).await;
    turn_ended(store.as_ref(), &c, &session).await;
    r.woken(c.id).await.unwrap();
    assert_eq!(fake.inputs().len(), 1, "a turn ran, and failed");
    assert!(
        going_on(store.as_ref(), ask, due).await,
        "heard by a failed turn: going on as it was"
    );
    nothing_left(store.as_ref(), &c).await;
}

/// DW-1302 §7.2: a turn that heard a request's work end, set other work
/// going for it, then failed, leaves the ended work going on as it was,
/// to be heard again by the next, and the request waiting on both.
pub(super) async fn work_a_failed_turn_heard_end_and_set_going_waits_on_both(
    store: Arc<dyn BossStore>,
) {
    let fleet = Fleet::default();
    let c = conversation(store.as_ref()).await;
    let (x, y) = (Uuid::new_v4().to_string(), Uuid::new_v4().to_string());
    let fake = Fake::new(
        &fleet,
        true,
        [Turn::SetsGoingThenFails(Arc::clone(&store), y.clone())],
    );
    let r = runner(&store, &fake);
    person(store.as_ref(), &c, "dm:m1", "Rerun the nightly build.").await;
    let words = store.pending(c.id, 40).await.unwrap();
    work::asks::track(store.as_ref(), &c, &words).await.unwrap();
    let id = work::asks::ask_id(c.id, "dm:m1");
    let ask = store.item(id).await.unwrap().unwrap();
    let now = Utc::now().trunc_subsecs(6);
    let due = now + chrono::Duration::hours(2);
    let waiting = work::waits::waiting_on(&x, now - chrono::Duration::seconds(1), due);
    assert!(store.rewait(&ask, &waiting).await.unwrap());
    turn_ended(store.as_ref(), &c, &x).await;
    r.woken(c.id).await.unwrap();
    assert_eq!(
        fake.inputs().len(),
        1,
        "a turn ran, set work going, and failed"
    );
    let after = store.item(id).await.unwrap().unwrap();
    let sessions: Vec<(&str, bool)> = after
        .work
        .iter()
        .map(|w| (w.session.as_str(), w.ended.is_some()))
        .collect();
    assert!(
        work::waits::work_waited(&after)
            && after.carry_at.is_none()
            && sessions == [(x.as_str(), false), (y.as_str(), false)],
        "its end heard by a failed turn goes on, and the work it set going is kept: {after:?}"
    );
    nothing_left(store.as_ref(), &c).await;
}

/// DW-1302 §7.2: the end of a request's work given a running turn of a
/// main with no Watch as a follow-up it never takes goes on as it was.
pub(super) async fn the_end_of_a_requests_work_in_a_follow_up_never_taken_goes_on(
    store: Arc<dyn BossStore>,
) {
    let fleet = Fleet::default();
    let fake = Fake::new(&fleet, true, [Turn::TookNothing, Turn::Unrun]);
    let r = runner(&store, &fake);
    let c = conversation(store.as_ref()).await;
    let (ask, session, due) = at_work_for(store.as_ref(), &c).await;
    person(store.as_ref(), &c, "dm:m1", "How is the build?").await;
    fake.hold();
    let task = begun(&r, &fake, &c).await;
    turn_ended(store.as_ref(), &c, &session).await;
    r.woken(c.id).await.unwrap();
    assert_eq!(fake.followed.lock().len(), 1, "given as a follow-up");
    fake.open();
    task.await.unwrap();
    assert!(
        going_on(store.as_ref(), ask, due).await,
        "never taken: going on as it was"
    );
    nothing_left(store.as_ref(), &c).await;
}

/// The 14 Dec shape: the person asks for a clean-up, and the boss's turn
/// ends with it half done. It comes back to the boss, with the person's
/// words, until it is done, and they never write it again.
pub(super) async fn an_ask_that_spans_turns_is_finished_without_the_person_repeating_it(
    store: Arc<dyn BossStore>,
) {
    let fleet = Fleet::default();
    let fake = Fake::new(&fleet, true, []);
    let r = runner(&store, &fake);
    let c = conversation(store.as_ref()).await;
    person(
        store.as_ref(),
        &c,
        "dm:m1",
        "clean up the Todo board: close duplicates and stale ones",
    )
    .await;
    r.woken(c.id).await.unwrap();
    let id = work::asks::ask_id(c.id, "dm:m1");
    assert!(
        fake.inputs()[0].contains(&format!(
            "(On your work list as ask {}.)",
            &id.to_string()[..8]
        )),
        "{}",
        fake.inputs()[0]
    );

    time_comes(store.as_ref(), &c, "dm:m1").await;
    fake.hold();
    let began = fake.began.notified();
    r.swept(Duration::ZERO).await.unwrap();
    began.await;
    let second = fake.inputs()[1].clone();
    assert!(
        second.contains("carry_on") && second.contains("close duplicates and stale ones"),
        "the boss is given the ask back with their words: {second}"
    );
    let ask = store.item(id).await.unwrap().unwrap();
    store
        .save_item(&WorkItem {
            state: ItemState::Done,
            evidence: Some("3 duplicates and 2 stale tickets closed".into()),
            done_at: Some(Utc::now()),
            ..ask
        })
        .await
        .unwrap();
    fake.open();
    until(|| async { store.pending(c.id, 1).await.unwrap().is_empty() && fleet.lock().is_empty() })
        .await;

    r.swept(Duration::ZERO).await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(fake.inputs().len(), 2, "done, it never comes back");
    assert_eq!(store.item(id).await.unwrap().unwrap().carry_at, None);
    assert!(fake.said.lock().is_empty(), "nothing to tell the person");
}

/// An ask the boss keeps leaving open is brought back its most times, and
/// then the person is told, once, that it stalled: in the thread of the DM
/// they asked it in, if they did.
pub(super) async fn an_ask_the_boss_keeps_leaving_is_said_to_the_person_once(
    store: Arc<dyn BossStore>,
) {
    for (dedupe, thread) in [("dm:m1", None), ("thread:p-1:m1", Some("p-1"))] {
        let fleet = Fleet::default();
        let fake = Fake::new(&fleet, true, []);
        let r = runner(&store, &fake);
        let c = conversation(store.as_ref()).await;
        person(store.as_ref(), &c, dedupe, "sweep the Backlog").await;
        r.woken(c.id).await.unwrap();
        let id = work::asks::ask_id(c.id, dedupe);
        for _ in 0..work::asks::CARRIES_MAX {
            left_again(&store, &r, &fake, &c, dedupe).await;
        }
        the_persons(store.as_ref(), id).await;
        let ask = store.item(id).await.unwrap().unwrap();
        assert_eq!(
            (ask.state, ask.holder, ask.carries),
            (ItemState::Waiting, Holder::Person, 0)
        );
        let said = fake.said.lock().clone();
        assert_eq!(said.len(), 1, "{said:?}");
        assert!(
            said[0].contains("“sweep the Backlog”") && said[0].contains("came back to it 3 times"),
            "{said:?}"
        );
        assert_eq!(
            *fake.said_in.lock(),
            [thread.map(str::to_string)],
            "told where they asked it: {dedupe}"
        );
        r.swept(Duration::ZERO).await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            fake.inputs_of(c.id).len(),
            work::asks::CARRIES_MAX as usize + 1
        );
        assert_eq!(fake.said.lock().len(), 1, "told once");

        // Taken back by the boss and left again, it is said again.
        store
            .save_item(&WorkItem {
                state: ItemState::Doing,
                holder: Holder::Boss,
                waits_on: None,
                ..ask
            })
            .await
            .unwrap();
        notice(store.as_ref(), &c, "Ticket 1 finished.").await;
        r.woken(c.id).await.unwrap();
        for _ in 0..work::asks::CARRIES_MAX {
            left_again(&store, &r, &fake, &c, dedupe).await;
        }
        the_persons(store.as_ref(), id).await;
        assert_eq!(fake.said.lock().len(), 2, "each time it stalled");
    }
}

/// Brings `c`'s ask of the person's words `dedupe` back to the boss, whose
/// turn leaves it open again.
async fn left_again(
    store: &Arc<dyn BossStore>,
    r: &Arc<Runner>,
    fake: &Fake,
    c: &Conversation,
    dedupe: &str,
) {
    left_by(store, r, fake, c.id, work::asks::ask_id(c.id, dedupe)).await;
}

/// [`left_again`], of the ask `id` that `acting` acts on.
async fn left_by(store: &Arc<dyn BossStore>, r: &Arc<Runner>, fake: &Fake, acting: Uuid, id: Uuid) {
    let turns = fake.inputs_of(acting).len();
    comes_due(store.as_ref(), id).await;
    r.swept(Duration::ZERO).await.unwrap();
    until(|| async {
        let ask = store.item(id).await.unwrap().unwrap();
        fake.inputs_of(acting).len() == turns + 1
            && (ask.carry_at.is_some() || ask.holder != Holder::Boss)
    })
    .await;
}

/// Waits for the ask `id` to wait on the person.
async fn the_persons(store: &dyn BossStore, id: Uuid) {
    until(|| async { store.item(id).await.unwrap().unwrap().holder == Holder::Person }).await;
}

/// VEL-150: an ask the boss is given up on is the person's only once they
/// were told. A hub that stops before its word is in the DM, or after, says
/// it once in all when it is back, with no turn run for it.
pub(super) async fn a_hub_stopped_as_it_gives_up_on_an_ask_tells_the_person_once(
    store: Arc<dyn BossStore>,
) {
    for said in [Said::NotYet, Said::Already] {
        let fleet = Fleet::default();
        let fake = Fake::new(&fleet, true, []);
        let r = runner(&store, &fake);
        let c = conversation(store.as_ref()).await;
        person(store.as_ref(), &c, "dm:m1", "sweep the Backlog").await;
        r.woken(c.id).await.unwrap();
        let id = work::asks::ask_id(c.id, "dm:m1");
        for _ in 1..work::asks::CARRIES_MAX {
            left_again(&store, &r, &fake, &c, "dm:m1").await;
        }
        until(|| async { !fleet.lock().contains(&c.id) }).await;
        time_comes(store.as_ref(), &c, "dm:m1").await;
        work::asks::tell_carried(store.as_ref(), 10, &HashSet::new())
            .await
            .unwrap();
        *fake.stops_saying.lock() = Some(said);
        let hub = {
            let (r, id) = (runner(&store, &fake), c.id);
            tokio::spawn(async move { r.woken(id).await })
        };
        tokio::time::timeout(Duration::from_secs(10), fake.saying.notified())
            .await
            .expect("it tells the person");
        let ask = store.item(id).await.unwrap().unwrap();
        assert_eq!(
            ask.holder,
            Holder::Boss,
            "{said:?}: not theirs before they are known to be told"
        );
        hub.abort();
        assert!(hub.await.unwrap_err().is_cancelled());

        let back = Fake::new(&fleet, true, []);
        *back.dm.lock() = fake.dm.lock().clone();
        let r = runner(&store, &back);
        r.swept(Duration::ZERO).await.unwrap();
        the_persons(store.as_ref(), id).await;
        r.swept(Duration::ZERO).await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            (fake.said.lock().len(), back.said.lock().len()),
            match said {
                Said::NotYet => (0, 1),
                Said::Already => (1, 0),
            },
            "{said:?}: told once in all"
        );
        assert!(
            back.inputs_of(c.id).is_empty(),
            "with no turn of the boss's"
        );
    }
}

/// VEL-150: an ask whose person couldn't be told stays the boss's, and they
/// are told once they can be.
pub(super) async fn an_ask_given_up_on_is_told_once_the_person_can_be(store: Arc<dyn BossStore>) {
    let fleet = Fleet::default();
    let fake = Fake::new(&fleet, true, []);
    let r = runner(&store, &fake);
    let c = conversation(store.as_ref()).await;
    person(store.as_ref(), &c, "dm:m1", "sweep the Backlog").await;
    r.woken(c.id).await.unwrap();
    let id = work::asks::ask_id(c.id, "dm:m1");
    *fake.unsayable.lock() = true;
    for _ in 0..work::asks::CARRIES_MAX {
        left_again(&store, &r, &fake, &c, "dm:m1").await;
    }
    until(|| async { !fleet.lock().contains(&c.id) }).await;
    let ask = store.item(id).await.unwrap().unwrap();
    assert_eq!((ask.state, ask.holder), (ItemState::Open, Holder::Boss));
    assert!(fake.said.lock().is_empty());

    *fake.unsayable.lock() = false;
    // One that failed lets a sweep pass, for the rest.
    until(|| async {
        r.swept(Duration::ZERO).await.unwrap();
        store.item(id).await.unwrap().unwrap().holder == Holder::Person
    })
    .await;
    assert_eq!(fake.said.lock().len(), 1);
}

/// A helper of `main`'s at work on its ask `ask`, its brief still to be
/// given.
async fn helper_on(store: &dyn BossStore, main: &Conversation, ask: Uuid) -> Conversation {
    let helper = store
        .ensure_helper(Uuid::new_v4(), main, ask, "row-1")
        .await
        .unwrap();
    let brief = NewNotice {
        conversation: helper.id,
        kind: NoticeKind::Handed,
        source: "boss".into(),
        about: None,
        dedupe: "helper:brief:1".into(),
        text: "Sweep the Backlog.".into(),
        at: Utc::now(),
        digest: None,
    };
    store
        .start_helper(helper.id, 0, ask, std::slice::from_ref(&brief))
        .await
        .unwrap()
        .expect("started")
}

/// Runs `id` on `r`'s hub until `fake` stops it, and that hub is gone.
async fn stopped_running(r: Arc<Runner>, fake: &Fake, id: Uuid) {
    let hub = tokio::spawn(async move { r.woken(id).await });
    tokio::time::timeout(Duration::from_secs(10), fake.saying.notified())
        .await
        .expect("it comes to where its hub stops");
    hub.abort();
    assert!(hub.await.unwrap_err().is_cancelled());
}

/// VEL-150: a helper's ask given up on is told once in all, though the hub
/// stops as the helper tells of it and the helper ends before it is back:
/// main, whose ask it is again, never tells of it anew.
pub(super) async fn an_ask_a_helper_gave_up_on_is_told_once_when_main_has_it_again(
    store: Arc<dyn BossStore>,
) {
    for said in [Said::NotYet, Said::Already] {
        let fleet = Fleet::default();
        let fake = Fake::new(&fleet, true, []);
        let r = runner(&store, &fake);
        let c = conversation(store.as_ref()).await;
        person(store.as_ref(), &c, "dm:m1", "sweep the Backlog").await;
        r.woken(c.id).await.unwrap();
        let id = work::asks::ask_id(c.id, "dm:m1");
        let helper = helper_on(store.as_ref(), &c, id).await;
        r.woken(helper.id).await.unwrap();
        for _ in 1..work::asks::CARRIES_MAX {
            left_by(&store, &r, &fake, helper.id, id).await;
        }
        until(|| async { !fleet.lock().contains(&helper.id) }).await;
        comes_due(store.as_ref(), id).await;
        work::asks::tell_carried(store.as_ref(), 10, &HashSet::new())
            .await
            .unwrap();
        *fake.stops_saying.lock() = Some(said);
        stopped_running(runner(&store, &fake), &fake, helper.id).await;

        store
            .end_helper(helper.id, 1, "ended", &[], Utc::now(), &|_: &Notice| None)
            .await
            .unwrap()
            .expect("ended");
        let ask = store.item(id).await.unwrap().unwrap();
        assert_eq!((ask.acting(), &ask.holder), (c.id, &Holder::Boss));

        let back = Fake::new(&fleet, true, []);
        *back.dm.lock() = fake.dm.lock().clone();
        let r = runner(&store, &back);
        r.swept(Duration::ZERO).await.unwrap();
        the_persons(store.as_ref(), id).await;
        assert_eq!(
            (fake.said.lock().len(), back.said.lock().len()),
            match said {
                Said::NotYet => (0, 1),
                Said::Already => (1, 0),
            },
            "{said:?}: told once in all"
        );
    }
}

/// VEL-150: of two hubs that find an ask given up on at once, one alone
/// tells its person.
pub(super) async fn two_hubs_giving_up_on_an_ask_at_once_tell_the_person_once(
    store: Arc<dyn BossStore>,
) {
    let fleet = Fleet::default();
    let fake = Fake::new(&fleet, true, []);
    let r = runner(&store, &fake);
    let c = conversation(store.as_ref()).await;
    person(store.as_ref(), &c, "dm:m1", "sweep the Backlog").await;
    r.woken(c.id).await.unwrap();
    let id = work::asks::ask_id(c.id, "dm:m1");
    *fake.unsayable.lock() = true;
    for _ in 0..work::asks::CARRIES_MAX {
        left_again(&store, &r, &fake, &c, "dm:m1").await;
    }
    until(|| async { !fleet.lock().contains(&c.id) }).await;
    *fake.unsayable.lock() = false;

    *fake.tries.lock() = 0;
    *fake.holds_saying.lock() = true;
    let (one, other) = (runner(&store, &fake), runner(&store, &fake));
    one.swept(Duration::ZERO).await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), fake.saying.notified())
        .await
        .expect("it tells the person");
    tokio::time::timeout(Duration::from_secs(10), other.woken(c.id))
        .await
        .expect("the other leaves it to the one that is telling them")
        .unwrap();
    assert_eq!(*fake.tries.lock(), 1, "tried by one hub alone");

    *fake.holds_saying.lock() = false;
    fake.say_gate.notify_one();
    the_persons(store.as_ref(), id).await;
    until(|| async { !fleet.lock().contains(&c.id) }).await;
    other.woken(c.id).await.unwrap();
    assert_eq!(*fake.tries.lock(), 1, "nor tried again after");
    assert_eq!(fake.said.lock().len(), 1, "told once in all");
}

/// An ask of the person's words `dedupe` that a new conversation's boss was
/// given up on, its person not told yet as the DM couldn't be written, on
/// `fake`, which can again: the conversation and the ask. Nothing of it runs
/// on.
async fn given_up_untold(
    store: &Arc<dyn BossStore>,
    fake: &Arc<Fake>,
    dedupe: &str,
) -> (Conversation, Uuid) {
    let r = runner(store, fake);
    let c = conversation(store.as_ref()).await;
    person(store.as_ref(), &c, dedupe, "sweep the Backlog").await;
    r.woken(c.id).await.unwrap();
    *fake.unsayable.lock() = true;
    for _ in 0..work::asks::CARRIES_MAX {
        time_comes(store.as_ref(), &c, dedupe).await;
        work::asks::tell_carried(store.as_ref(), DUE_PER_SWEEP, &HashSet::new())
            .await
            .unwrap();
        r.woken(c.id).await.unwrap();
    }
    *fake.unsayable.lock() = false;
    let id = work::asks::ask_id(c.id, dedupe);
    let ask = store.item(id).await.unwrap().unwrap();
    assert_eq!(ask.carries, work::asks::CARRIES_MAX, "given up on");
    untold(store.as_ref(), fake, id, "the DM can't be written").await;
    (c, id)
}

/// How many times `fake`'s person was told the boss stalled on an ask.
fn stalls_said(fake: &Fake) -> usize {
    let said = fake.said.lock();
    said.iter()
        .filter(|s| s.contains("so I've stopped"))
        .count()
}

/// Checks that the ask `id` is the boss's still, `fake`'s person not told of
/// it, `when`.
async fn untold(store: &dyn BossStore, fake: &Fake, id: Uuid, when: &str) {
    let ask = store.item(id).await.unwrap().unwrap();
    assert_eq!(
        (stalls_said(fake), ask.state, ask.holder),
        (0, ItemState::Open, Holder::Boss),
        "{when}: neither told nor left to the person"
    );
}

/// The person's reply that comes before they were told the boss stopped on
/// an ask, to the helper it starts when `helped`, else in the DM: heard
/// before they are told, though the hub `stops` as it is, and told after
/// that turn, once, unless it leaves the ask `done`.
async fn replied_before_told(store: Arc<dyn BossStore>, (helped, stops, done): (bool, bool, bool)) {
    let fleet = Fleet::default();
    let mut fake = Fake::new(&fleet, true, []);
    let (c, id) = given_up_untold(&store, &fake, "dm:m1").await;
    let hears = match helped {
        true => helper_on(store.as_ref(), &c, id).await,
        false => c.clone(),
    };
    person(store.as_ref(), &hears, "dm:m2", "Carry on with it.").await;
    let mut before = 0;
    if stops {
        fake.hold();
        let turn = begun(&runner(&store, &fake), &fake, &hears).await;
        turn.abort();
        assert!(turn.await.unwrap_err().is_cancelled());
        before = stalls_said(&fake);
        fake = Fake::new(&fleet, true, []);
    }
    fake.hold();
    let turn = begun(&runner(&store, &fake), &fake, &hears).await;
    untold(store.as_ref(), &fake, id, "the boss is hearing them").await;
    let input = fake.inputs_of(hears.id).pop().unwrap();
    assert!(input.contains("Carry on with it."), "{input}");
    if done {
        let ask = store.item(id).await.unwrap().unwrap();
        store
            .save_item(&WorkItem {
                state: ItemState::Done,
                evidence: Some("Swept".into()),
                done_at: Some(Utc::now()),
                ..ask
            })
            .await
            .unwrap();
    }
    fake.open();
    turn.await.unwrap();
    let r = runner(&store, &fake);
    r.woken(hears.id).await.unwrap();
    r.woken(c.id).await.unwrap();
    let ask = store.item(id).await.unwrap().unwrap();
    let ends = match done {
        true => (0, ItemState::Done),
        false => (1, ItemState::Waiting),
    };
    assert_eq!(
        (before + stalls_said(&fake), ask.state),
        ends,
        "told in all, after their turn"
    );
}

/// VEL-150: words that come before the person was told of an ask given up on
/// are heard first; left open after, they are told once.
pub(super) async fn a_reply_in_the_dm_before_a_stall_is_told_is_heard_first(
    store: Arc<dyn BossStore>,
) {
    replied_before_told(store, (false, false, false)).await;
}

/// VEL-150: the same of a reply that starts a helper on the ask.
pub(super) async fn a_reply_that_starts_a_helper_before_a_stall_is_told_is_heard_first(
    store: Arc<dyn BossStore>,
) {
    replied_before_told(store, (true, false, false)).await;
}

/// VEL-150: the same when the hub stops as the helper hears it.
pub(super) async fn a_reply_heard_as_the_hub_stops_is_heard_again_before_a_stall_is_told(
    store: Arc<dyn BossStore>,
) {
    replied_before_told(store, (true, true, false)).await;
}

/// VEL-150: a reply that gets the ask done has its person never told it
/// stalled.
pub(super) async fn a_reply_that_gets_an_ask_done_has_its_stall_never_told(
    store: Arc<dyn BossStore>,
) {
    replied_before_told(store, (true, false, true)).await;
}

/// VEL-150: the same reply, when the helper it started fails before it
/// heard it: main, whose ask it is again, hears it before the person is
/// told.
pub(super) async fn a_reply_a_failed_helper_leaves_main_is_heard_before_the_ask_is_told(
    store: Arc<dyn BossStore>,
) {
    let fleet = Fleet::default();
    let fake = Fake::new(&fleet, true, []);
    let (c, id) = given_up_untold(&store, &fake, "dm:m1").await;
    let helper = helper_on(store.as_ref(), &c, id).await;
    person(store.as_ref(), &helper, "dm:m2", "Carry on with it.").await;
    fake.script.lock().push_back(Turn::Failed);
    runner(&store, &fake).woken(helper.id).await.unwrap();
    let ask = store.item(id).await.unwrap().unwrap();
    assert_eq!(ask.acting(), c.id, "main's again");

    fake.hold();
    let turn = begun(&runner(&store, &fake), &fake, &c).await;
    untold(store.as_ref(), &fake, id, "main hears it").await;
    let input = fake.inputs_of(c.id).pop().unwrap();
    assert!(input.contains("Carry on with it."), "{input}");
    fake.open();
    turn.await.unwrap();
    let ask = store.item(id).await.unwrap().unwrap();
    assert_eq!((stalls_said(&fake), ask.holder), (1, Holder::Person));
}

/// VEL-150: an ask of main's waits for the reply to it that a helper at
/// work on its row is still to hear.
pub(super) async fn a_reply_a_helper_beside_it_is_to_hear_puts_off_telling_of_mains_ask(
    store: Arc<dyn BossStore>,
) {
    let fleet = Fleet::default();
    let fake = Fake::new(&fleet, true, []);
    let (c, id) = given_up_untold(&store, &fake, "thread:row-1:m1").await;
    let r = runner(&store, &fake);
    *fake.unsayable.lock() = true;
    person(store.as_ref(), &c, "dm:m2", "and the Todo board").await;
    r.woken(c.id).await.unwrap();
    *fake.unsayable.lock() = false;
    let other = work::asks::ask_id(c.id, "dm:m2");
    let helper = helper_on(store.as_ref(), &c, other).await;
    person(store.as_ref(), &helper, "thread:row-1:m3", "Carry on.").await;

    r.woken(c.id).await.unwrap();
    untold(store.as_ref(), &fake, id, "the helper is to hear them").await;
    r.woken(helper.id).await.unwrap();
    r.woken(c.id).await.unwrap();
    let ask = store.item(id).await.unwrap().unwrap();
    assert_eq!((stalls_said(&fake), ask.holder), (1, Holder::Person));
}

/// VEL-150: the same when the helper began on the reply before main's last
/// try at its own ask ended.
pub(super) async fn a_reply_a_helper_beside_it_hears_already_puts_off_telling_of_mains_ask(
    store: Arc<dyn BossStore>,
) {
    let fleet = Fleet::default();
    let fake = Fake::new(&fleet, true, []);
    let r = runner(&store, &fake);
    let c = conversation(store.as_ref()).await;
    let asked = "thread:row-1:m1";
    for (dedupe, words) in [
        (asked, "sweep the Backlog"),
        ("dm:m2", "and the Todo board"),
    ] {
        person(store.as_ref(), &c, dedupe, words).await;
        r.woken(c.id).await.unwrap();
    }
    let comes_back = || async {
        time_comes(store.as_ref(), &c, asked).await;
        work::asks::tell_carried(store.as_ref(), DUE_PER_SWEEP, &HashSet::new())
            .await
            .unwrap();
        r.woken(c.id).await.unwrap();
    };
    for _ in 1..work::asks::CARRIES_MAX {
        comes_back().await;
    }
    let helper = helper_on(store.as_ref(), &c, work::asks::ask_id(c.id, "dm:m2")).await;
    person(store.as_ref(), &helper, "thread:row-1:m3", "Carry on.").await;
    // A hub of its own, so main's turns run on as the helper's waits.
    let beside = Fake::new(&fleet, true, []);
    beside.hold();
    let hears = begun(&runner(&store, &beside), &beside, &helper).await;

    comes_back().await;
    let id = work::asks::ask_id(c.id, asked);
    let ask = store.item(id).await.unwrap().unwrap();
    assert_eq!(ask.carries, work::asks::CARRIES_MAX, "given up on");
    assert!(!hears.is_finished());
    untold(store.as_ref(), &fake, id, "the helper is hearing them").await;
    beside.open();
    hears.await.unwrap();
    r.woken(c.id).await.unwrap();
    let ask = store.item(id).await.unwrap().unwrap();
    assert_eq!((stalls_said(&fake), ask.holder), (1, Holder::Person));
}

/// VEL-150: words that come as the person is being told keep the ask the
/// boss's until they are heard; it is theirs then, and they aren't told
/// again.
pub(super) async fn a_reply_as_a_stall_is_told_keeps_the_ask_the_bosss_until_it_is_heard(
    store: Arc<dyn BossStore>,
) {
    let fleet = Fleet::default();
    let fake = Fake::new(&fleet, true, []);
    let (c, id) = given_up_untold(&store, &fake, "dm:m1").await;
    *fake.holds_saying.lock() = true;
    let hub = {
        let (r, id) = (runner(&store, &fake), c.id);
        tokio::spawn(async move { r.woken(id).await })
    };
    tokio::time::timeout(Duration::from_secs(10), fake.saying.notified())
        .await
        .expect("it tells the person");
    person(store.as_ref(), &c, "dm:m2", "Carry on with it.").await;
    fake.hold();
    let began = fake.began.notified();
    *fake.holds_saying.lock() = false;
    fake.say_gate.notify_one();
    tokio::time::timeout(Duration::from_secs(10), began)
        .await
        .expect("it hears them");
    let ask = store.item(id).await.unwrap().unwrap();
    assert_eq!(
        (stalls_said(&fake), ask.state, ask.holder),
        (1, ItemState::Open, Holder::Boss),
        "told, their words still being heard"
    );
    fake.open();
    hub.await.unwrap().unwrap();
    let ask = store.item(id).await.unwrap().unwrap();
    assert_eq!((stalls_said(&fake), ask.holder), (1, Holder::Person));
}

/// VEL-150: while it can't be read whether words of the person's wait, they
/// aren't told; once it can, they are.
#[tokio::test]
async fn an_ask_given_up_on_isnt_told_while_the_persons_words_cant_be_read() {
    let memory = Arc::new(MemoryBossStore::default());
    let store: Arc<dyn BossStore> = Arc::clone(&memory) as Arc<dyn BossStore>;
    let fake = Fake::new(&Fleet::default(), true, []);
    let (c, id) = given_up_untold(&store, &fake, "dm:m1").await;
    let r = runner(&store, &fake);
    memory.fail_word_reads(true);
    r.woken(c.id).await.unwrap();
    untold(store.as_ref(), &fake, id, "their words can't be read").await;
    memory.fail_word_reads(false);
    r.woken(c.id).await.unwrap();
    let ask = store.item(id).await.unwrap().unwrap();
    assert_eq!((stalls_said(&fake), ask.holder), (1, Holder::Person));
}

macro_rules! contract {
    ($($name:ident),+ $(,)?) => {
        mod memory {
            use super::*;
            $(
                #[tokio::test]
                async fn $name() {
                    super::$name(Arc::new(MemoryBossStore::default())).await;
                }
            )+
        }

        #[cfg(feature = "postgres")]
        mod postgres {
            use std::sync::atomic::{AtomicBool, Ordering};

            use workforce_postgres::test_support::with_test_pool;

            use super::*;
            use crate::boss::store::postgres::PostgresBossStore;

            #[tokio::test(flavor = "multi_thread")]
            async fn postgres_runs_the_conversations() {
                let ran = Arc::new(AtomicBool::new(false));
                let reached = Arc::clone(&ran);
                with_test_pool(PostgresBossStore::build_pool, |pool| async move {
                    let store: Arc<dyn BossStore> =
                        Arc::new(PostgresBossStore::with_pool(pool).await.expect("store"));
                    $( super::$name(Arc::clone(&store)).await; )+
                    reached.store(true, Ordering::SeqCst);
                })
                .await;
                assert!(
                    ran.load(Ordering::SeqCst) || std::env::var("WORKFORCE_SKIP_POSTGRES_TESTS").is_ok(),
                    "the Postgres test body ran"
                );
            }
        }
    };
}

pub(super) async fn an_idle_conversation_compacts_apart_from_the_turns_that_come_meanwhile(
    store: Arc<dyn BossStore>,
) {
    let fleet = Fleet::default();
    let fake = Fake::new(&fleet, true, []);
    *fake.compacting.lock() = true;
    let r = runner(&store, &fake);
    let c = conversation(store.as_ref()).await;
    notice(store.as_ref(), &c, "Ticket 1 finished.").await;
    r.woken(c.id).await.unwrap();
    until(|| async { *fake.compactions.lock() == 1 }).await;

    notice(store.as_ref(), &c, "ok thanks").await;
    r.woken(c.id).await.unwrap();
    assert_eq!(fake.inputs().len(), 2, "the next turn never waits on it");
    assert!(store.pending(c.id, 10).await.unwrap().is_empty());
    assert_eq!(*fake.compactions.lock(), 1, "one compaction at a time here");

    *fake.compacting.lock() = false;
    fake.compaction_gate.notify_waiters();
    until(|| async { r.compacting.lock().is_empty() }).await;
    notice(store.as_ref(), &c, "PR #618 is green.").await;
    r.woken(c.id).await.unwrap();
    until(|| async { *fake.compactions.lock() == 2 }).await;
    assert!(!fleet.lock().contains(&c.id), "no turn's claim held");
}

pub(super) async fn turn_ends_in_a_burst_settle_into_one_round(store: Arc<dyn BossStore>) {
    let fleet = Fleet::default();
    let fake = Fake::new(&fleet, true, []);
    *fake.settle.lock() = Duration::from_secs(1);
    let r = runner(&store, &fake);
    let c = conversation(store.as_ref()).await;
    for text in ["Ticket 1 finished.", "Ticket 2 finished."] {
        notice(store.as_ref(), &c, text).await;
        r.woken(c.id).await.unwrap();
    }
    assert!(fake.inputs().is_empty(), "no round while they settle");
    notice(store.as_ref(), &c, "Ticket 3 finished.").await;
    r.woken(c.id).await.unwrap();
    until(|| async { !fake.inputs().is_empty() }).await;
    let inputs = fake.inputs();
    assert_eq!(inputs.len(), 1, "the burst is one round: {inputs:?}");
    for n in 1..=3 {
        assert!(
            inputs[0].contains(&format!("Ticket {n} finished.")),
            "{inputs:?}"
        );
    }
    assert!(store.pending(c.id, 10).await.unwrap().is_empty());
    until(|| async { r.settling.lock().is_empty() }).await;
}

pub(super) async fn what_needs_the_boss_or_the_person_never_waits_to_settle(
    store: Arc<dyn BossStore>,
) {
    let fleet = Fleet::default();
    let fake = Fake::new(&fleet, true, []);
    *fake.settle.lock() = Duration::from_secs(600);
    let r = runner(&store, &fake);
    let c = conversation(store.as_ref()).await;
    notice(store.as_ref(), &c, "Ticket 1 finished.").await;
    r.woken(c.id).await.unwrap();
    assert!(fake.inputs().is_empty(), "a turn end alone settles");
    person(store.as_ref(), &c, "dm:m1", "How is it going?").await;
    r.woken(c.id).await.unwrap();
    let inputs = fake.inputs();
    assert_eq!(inputs.len(), 1, "the person's words start a round at once");
    assert!(
        inputs[0].contains("How is it going?") && inputs[0].contains("Ticket 1 finished."),
        "what settled goes with them: {inputs:?}"
    );

    let asked = store
        .record(&NewNotice {
            conversation: c.id,
            kind: NoticeKind::Asked,
            source: "desk".into(),
            about: None,
            dedupe: "asked:1".into(),
            text: "Session 1 asks which branch to use.".into(),
            at: Utc::now(),
            digest: None,
        })
        .await
        .unwrap();
    assert!(asked.is_some());
    r.woken(c.id).await.unwrap();
    assert_eq!(fake.inputs().len(), 2, "a session's question never waits");
}

async fn told_main(store: &dyn BossStore, c: &Conversation, event: Event, text: &str) {
    store
        .record(&NewNotice {
            conversation: c.id,
            kind: NoticeKind::Channel,
            source: "hub".into(),
            about: None,
            dedupe: format!("channel:{}:{}:k", Uuid::new_v4(), event.as_str()),
            text: text.into(),
            at: Utc::now(),
            digest: None,
        })
        .await
        .unwrap()
        .unwrap();
}

pub(super) async fn what_needs_nothing_of_main_rides_along_with_its_next_round(
    store: Arc<dyn BossStore>,
) {
    let fleet = Fleet::default();
    let fake = Fake::new(&fleet, true, []);
    let r = runner(&store, &fake);
    let c = conversation(store.as_ref()).await;
    for (event, text) in [
        (Event::Told, "Billing told the person its PR is up."),
        (Event::Notes, "Billing notes the deploy window moved."),
        (Event::Opened, "Opened Billing."),
    ] {
        told_main(store.as_ref(), &c, event, text).await;
        r.woken(c.id).await.unwrap();
    }
    assert!(fake.inputs().is_empty(), "no round of its own");
    assert!(
        !store
            .waiting(Duration::ZERO)
            .await
            .unwrap()
            .iter()
            .any(|w| w.id == c.id),
        "no sweep wakes it"
    );
    assert_eq!(store.pending(c.id, 10).await.unwrap().len(), 3);

    person(store.as_ref(), &c, "dm:m1", "Anything new?").await;
    r.woken(c.id).await.unwrap();
    let inputs = fake.inputs();
    assert_eq!(inputs.len(), 1, "one round, on the person's words");
    for said in [
        "Anything new?",
        "its PR is up.",
        "the deploy window moved.",
        "Opened Billing.",
    ] {
        assert!(inputs[0].contains(said), "{said}: {inputs:?}");
    }
    assert!(store.pending(c.id, 10).await.unwrap().is_empty());
}

pub(super) async fn the_person_s_words_lead_the_round_they_wake_whatever_rides_before_them(
    store: Arc<dyn BossStore>,
) {
    let fleet = Fleet::default();
    let fake = Fake::new(&fleet, true, []);
    let r = runner(&store, &fake);
    let c = conversation(store.as_ref()).await;
    let long = "x".repeat(2_000);
    for n in 0..30 {
        told_main(
            store.as_ref(),
            &c,
            Event::Notes,
            &format!("note {n} {long}"),
        )
        .await;
    }
    person(store.as_ref(), &c, "dm:m1", "Anything new?").await;
    r.woken(c.id).await.unwrap();
    let inputs = fake.inputs();
    assert!(inputs[0].contains("Anything new?"), "{inputs:?}");

    let phone = Uuid::new_v4();
    let fleet = Fleet::default();
    let fake = Fake::new(&fleet, true, []);
    fake.limited_phones.lock().insert(phone);
    let r = runner(&store, &fake);
    let c = conversation(store.as_ref()).await;
    told_main(
        store.as_ref(),
        &c,
        Event::Notes,
        "Billing notes the window moved.",
    )
    .await;
    workforce_desk::phone::speaking(
        Some(phone),
        person(store.as_ref(), &c, "dm:m2", "Ship it by phone."),
    )
    .await;
    r.woken(c.id).await.unwrap();
    let inputs = fake.inputs();
    assert_eq!(inputs.len(), 1, "{inputs:?}");
    assert!(inputs[0].contains("Ship it by phone."), "{inputs:?}");
    assert_eq!(fake.phones.lock().clone(), [HashSet::from([phone])]);
}

pub(super) async fn what_a_channel_needs_of_main_wakes_it_and_a_burst_settles(
    store: Arc<dyn BossStore>,
) {
    let fleet = Fleet::default();
    let fake = Fake::new(&fleet, true, []);
    *fake.settle.lock() = Duration::from_secs(600);
    let r = runner(&store, &fake);
    let c = conversation(store.as_ref()).await;
    told_main(
        store.as_ref(),
        &c,
        Event::Blocked,
        "Billing has a session blocked.",
    )
    .await;
    told_main(store.as_ref(), &c, Event::Told, "Billing told the person.").await;
    r.woken(c.id).await.unwrap();
    assert!(fake.inputs().is_empty(), "a blocked session settles");
    told_main(
        store.as_ref(),
        &c,
        Event::Needs,
        "Billing asked the person.",
    )
    .await;
    r.woken(c.id).await.unwrap();
    let inputs = fake.inputs();
    assert_eq!(inputs.len(), 1, "what asks the person never waits");
    for said in ["session blocked", "told the person", "asked the person"] {
        assert!(inputs[0].contains(said), "{said}: {inputs:?}");
    }
}

pub(super) async fn a_turn_running_takes_what_settles_at_once(store: Arc<dyn BossStore>) {
    let fleet = Fleet::default();
    let fake = Fake::new(&fleet, true, []);
    *fake.settle.lock() = Duration::from_secs(600);
    let r = runner(&store, &fake);
    let c = conversation(store.as_ref()).await;
    person(store.as_ref(), &c, "dm:m1", "Ship it.").await;
    fake.hold();
    let task = begun(&r, &fake, &c).await;
    notice(store.as_ref(), &c, "Ticket 1 finished.").await;
    r.woken(c.id).await.unwrap();
    assert_eq!(
        fake.followed.lock().len(),
        1,
        "a follow-up goes into the running turn without settling"
    );
    fake.open();
    task.await.unwrap();
    assert!(store.pending(c.id, 10).await.unwrap().is_empty());
}

pub(super) async fn a_busy_conversation_compacts_between_its_rounds(store: Arc<dyn BossStore>) {
    let fleet = Fleet::default();
    let fake = Fake::new(&fleet, false, []);
    let r = runner(&store, &fake);
    let c = conversation(store.as_ref()).await;
    notice(store.as_ref(), &c, "Ticket 1 finished.").await;
    fake.hold();
    let task = begun(&r, &fake, &c).await;
    notice(store.as_ref(), &c, "Ticket 2 finished.").await;
    r.woken(c.id).await.unwrap();
    assert_eq!(*fake.compactions.lock(), 0);
    let second = fake.began.notified();
    fake.gate.notify_waiters();
    second.await;
    until(|| async { *fake.compactions.lock() == 1 && r.compacting.lock().is_empty() }).await;
    fake.open();
    task.await.unwrap();
    assert_eq!(fake.inputs().len(), 2);
    until(|| async { *fake.compactions.lock() == 2 && r.compacting.lock().is_empty() }).await;
}

/// A piece of work at the top of `c`'s list, titled `title`.
async fn on_the_list(store: &dyn BossStore, c: &Conversation, title: &str) -> WorkItem {
    let now = Utc::now();
    store
        .add_item(&WorkItem {
            title: title.into(),
            ..work::blank(Uuid::new_v4(), c.id, now, now)
        })
        .await
        .unwrap()
}

pub(super) async fn the_board_is_given_again_only_once_it_changes(store: Arc<dyn BossStore>) {
    let fleet = Fleet::default();
    let fake = Fake::new(&fleet, true, []);
    let r = runner(&store, &fake);
    let c = conversation(store.as_ref()).await;
    let item = on_the_list(store.as_ref(), &c, "Billing export").await;
    for n in 1..=2 {
        notice(store.as_ref(), &c, &format!("Ticket {n} finished.")).await;
        r.woken(c.id).await.unwrap();
    }
    store
        .save_item(&WorkItem {
            state: ItemState::Doing,
            ..item.clone()
        })
        .await
        .unwrap();
    notice(store.as_ref(), &c, "Ticket 3 finished.").await;
    r.woken(c.id).await.unwrap();
    let long_ago = Utc::now() - chrono::Duration::days(2);
    store
        .save_item(&WorkItem {
            state: ItemState::Done,
            done_at: Some(long_ago),
            updated_at: long_ago,
            ..item
        })
        .await
        .unwrap();
    notice(store.as_ref(), &c, "Ticket 4 finished.").await;
    r.woken(c.id).await.unwrap();
    let given: Vec<(bool, bool)> = fake
        .inputs()
        .iter()
        .map(|i| {
            (
                i.contains("- Billing export ["),
                i.contains(super::super::board::BOARD_GONE),
            )
        })
        .collect();
    assert_eq!(
        given,
        [(true, false), (false, false), (true, false), (false, true)],
        "first, not again unchanged, again once it changed, and said gone"
    );
    assert!(
        fake.inputs().iter().all(|i| !i.contains(CHANNELS_GONE)),
        "a channels block never given is never said gone"
    );
}

pub(super) async fn a_context_started_over_is_given_the_board_whole(store: Arc<dyn BossStore>) {
    let fleet = Fleet::default();
    let fake = Fake::new(&fleet, true, [Turn::Kept, Turn::Compacted]);
    let r = runner(&store, &fake);
    let c = conversation(store.as_ref()).await;
    on_the_list(store.as_ref(), &c, "Billing export").await;
    for n in 1..=4 {
        notice(store.as_ref(), &c, &format!("Ticket {n} finished.")).await;
        r.woken(c.id).await.unwrap();
    }
    let given: Vec<bool> = fake
        .inputs()
        .iter()
        .map(|i| i.contains("- Billing export ["))
        .collect();
    assert_eq!(
        given,
        [true, false, true, false],
        "given again once the context it was given in started over"
    );
}

/// A turn that replied to every word of the person's it heard is given
/// no more, and nothing is said for it.
pub(super) async fn a_turn_that_replied_to_the_person_is_given_no_more(store: Arc<dyn BossStore>) {
    let fleet = Fleet::default();
    let fake = Fake::new(&fleet, true, [Turn::Kept]);
    let r = runner(&store, &fake);
    let c = conversation(store.as_ref()).await;
    person(store.as_ref(), &c, "dm:m1", "Draw me the work by status.").await;
    notice(store.as_ref(), &c, "Watch ended: PR #12 merged.").await;
    r.woken(c.id).await.unwrap();

    assert_eq!(fake.inputs().len(), 1, "no turn more: it replied");
    assert!(fake.said.lock().is_empty());
}

pub(super) async fn a_turn_that_left_the_person_unanswered_is_given_one_more_to_answer_them(
    store: Arc<dyn BossStore>,
) {
    let fleet = Fleet::default();
    let fake = Fake::new(&fleet, true, [Turn::Unsaid, Turn::Kept]);
    let r = runner(&store, &fake);
    let c = conversation(store.as_ref()).await;
    person(store.as_ref(), &c, UNSAID, "Categorise the todo tickets.").await;
    r.woken(c.id).await.unwrap();

    let inputs = fake.inputs();
    assert_eq!(inputs.len(), 2, "{inputs:?}");
    assert!(
        inputs[1].starts_with(crate::desk_surface::CHECK_IN),
        "{}",
        inputs[1]
    );
    assert!(inputs[1].contains("[Unanswered]"), "{}", inputs[1]);
    assert!(
        inputs[1].contains(&format!(
            "naming its thread, or {} for the DM",
            crate::boss::person::DM
        )),
        "names how the DM is named: {}",
        inputs[1]
    );
    assert!(
        inputs[1].contains(&work::handle(work::asks::ask_id(c.id, UNSAID))),
        "names the ask it owes a reply: {}",
        inputs[1]
    );
    assert!(fake.said.lock().is_empty());
    assert!(
        store.pending(c.id, 10).await.unwrap().is_empty(),
        "nothing given again"
    );
}

/// The turn that answers for one that left the person unanswered is theirs
/// only where that one was.
pub(super) async fn a_turn_answering_for_another_is_the_persons_as_that_one_was(
    store: Arc<dyn BossStore>,
) {
    for alone in [true, false] {
        let fleet = Fleet::default();
        let fake = Fake::new(&fleet, true, [Turn::Unsaid, Turn::Kept]);
        let r = runner(&store, &fake);
        let c = conversation(store.as_ref()).await;
        person(store.as_ref(), &c, UNSAID, "Categorise the todo tickets.").await;
        fake.hold();
        let task = begun(&r, &fake, &c).await;
        if !alone {
            notice(store.as_ref(), &c, "Ticket 1 finished.").await;
            r.woken(c.id).await.unwrap();
            assert_eq!(fake.followed.lock().len(), 1, "taken by the running turn");
        }
        let theirs = async || {
            let now = store.conversation(c.id).await.unwrap().unwrap();
            let theirs = store.heard(c.id, &now.latest_turn()).await.unwrap();
            (now.turns, theirs)
        };
        assert_eq!(theirs().await, (1, alone));

        let answering = fake.began.notified();
        fake.gate.notify_waiters();
        answering.await;
        assert_eq!(theirs().await, (2, alone));
        fake.open();
        task.await.unwrap();
        assert!(store.pending(c.id, 10).await.unwrap().is_empty());
    }
}

/// The turn that answers for one that left the person unanswered takes in
/// only their words mid-run, so its closing words stay their reply; other
/// notices wait for the turn after it.
pub(super) async fn a_turn_answering_for_another_takes_in_only_the_persons_words(
    store: Arc<dyn BossStore>,
) {
    let fleet = Fleet::default();
    let fake = Fake::new(&fleet, true, [Turn::Unsaid, Turn::Kept]);
    let r = runner(&store, &fake);
    let c = conversation(store.as_ref()).await;
    person(store.as_ref(), &c, UNSAID, "Categorise the todo tickets.").await;
    fake.hold();
    let task = begun(&r, &fake, &c).await;
    let answering = fake.began.notified();
    fake.gate.notify_waiters();
    answering.await;
    notice(store.as_ref(), &c, "Ticket 1 finished.").await;
    person(store.as_ref(), &c, "dm:m2", "And the done ones?").await;
    r.woken(c.id).await.unwrap();
    let followed = fake.followed.lock().clone();
    assert_eq!(followed.len(), 1, "{followed:?}");
    assert!(
        followed[0].contains("And the done ones?") && !followed[0].contains("Ticket 1 finished."),
        "{followed:?}"
    );
    assert!(
        followed[0].contains(crate::boss::inbox::REPLYING),
        "{followed:?}"
    );
    fake.open();
    task.await.unwrap();
    let inputs = fake.inputs();
    assert!(
        inputs.last().unwrap().contains("Ticket 1 finished."),
        "given the turn after it: {inputs:?}"
    );
}

/// A follow-up is laid out for the running turn as a whole: the person's
/// words into a turn begun on other notices are answered with a tell.
pub(super) async fn the_persons_words_followed_up_into_a_turn_of_notices_are_answered_with_a_tell(
    store: Arc<dyn BossStore>,
) {
    let (fake, r, c, task) = held_in(&store, 1).await;
    person(store.as_ref(), &c, "dm:m1", "how is it going?").await;
    r.woken(c.id).await.unwrap();
    let followed = fake.followed.lock().clone();
    assert_eq!(followed.len(), 1, "{followed:?}");
    assert!(
        followed[0].contains(crate::boss::inbox::TELLING)
            && !followed[0].contains(crate::boss::inbox::REPLYING),
        "{followed:?}"
    );
    fake.open();
    task.await.unwrap();
}

pub(super) async fn a_person_left_unanswered_twice_is_told_plainly_it_didn_t_finish(
    store: Arc<dyn BossStore>,
) {
    for (second, paused) in [
        (Turn::Unsaid, None),
        (Turn::Failed, Some(PauseWhy::Failing)),
    ] {
        let fleet = Fleet::default();
        let fake = Fake::new(&fleet, true, [Turn::Unsaid, second]);
        let r = runner(&store, &fake);
        let c = conversation(store.as_ref()).await;
        notice(store.as_ref(), &c, "Categorise the todo tickets.").await;
        r.woken(c.id).await.unwrap();

        assert_eq!(fake.inputs().len(), 2, "one more turn, never a loop");
        assert_eq!(fake.said.lock().clone(), [crate::boss::closing::UNFINISHED]);
        let pause = store.conversation(c.id).await.unwrap().unwrap().pause;
        assert_eq!(pause.map(|p| p.why), paused, "failing as any failed turn");
    }
}

/// That the turns given the person's words didn't finish is said in each
/// place they wrote what is left, wherever they wrote last.
pub(super) async fn what_answers_words_written_in_a_thread_goes_to_that_thread(
    store: Arc<dyn BossStore>,
) {
    const IN_DM: &str = "dm:m0";
    const IN_THREAD: &str = "thread:p-1:m1";
    let both = || Turn::UnsaidOf(&[IN_DM, IN_THREAD]);
    let there = || Some("p-1".to_string());
    for (script, said) in [
        (vec![both(), Turn::Kept], vec![]),
        (vec![both(), Turn::UnsaidOf(&[IN_THREAD])], vec![there()]),
        (vec![both(), Turn::UnsaidOf(&[IN_DM])], vec![None]),
        (vec![both(), both()], vec![None, there()]),
        (vec![Turn::UnsaidOf(&[IN_DM]), Turn::Failed], vec![None]),
    ] {
        let fleet = Fleet::default();
        let fake = Fake::new(&fleet, true, script);
        let r = runner(&store, &fake);
        let c = conversation(store.as_ref()).await;
        person(store.as_ref(), &c, IN_DM, "Categorise the todo tickets.").await;
        person(store.as_ref(), &c, IN_THREAD, "Only the open ones.").await;
        r.woken(c.id).await.unwrap();

        assert_eq!(*fake.said_in.lock(), said);
    }
}

pub(super) async fn an_answer_the_person_stopped_or_the_hub_cut_says_nothing_more(
    store: Arc<dyn BossStore>,
) {
    for (second, paused) in [
        (Turn::Stopped, Some(PauseWhy::Stop)),
        (Turn::Cut, None),
        (Turn::Unrun, None),
        (Turn::Kept, None),
    ] {
        let fleet = Fleet::default();
        let fake = Fake::new(&fleet, true, [Turn::Unsaid, second]);
        let r = runner(&store, &fake);
        let c = conversation(store.as_ref()).await;
        person(store.as_ref(), &c, "dm:m1", "Categorise the todo tickets.").await;
        r.woken(c.id).await.unwrap();

        assert_eq!(fake.inputs().len(), 2, "one more turn, never a loop");
        assert!(fake.said.lock().is_empty(), "{:?}", fake.said.lock());
        let pause = store.conversation(c.id).await.unwrap().unwrap().pause;
        assert_eq!(pause.map(|p| p.why), paused);
        let ask = store
            .item(work::asks::ask_id(c.id, "dm:m1"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            ask.carry_at.is_some(),
            paused.is_none(),
            "stopped, it waits on the person rather than coming back"
        );
    }
}

/// A turn stopped for one message, the one that answers for another too,
/// goes on to what the person said since, though the turn was given it as it
/// was cut: the message is taken back, and nothing is held.
pub(super) async fn a_turn_stopped_for_a_message_goes_on_to_what_was_said_since(
    store: Arc<dyn BossStore>,
) {
    for (answers_for, given) in [(false, false), (false, true), (true, false), (true, true)] {
        let fleet = Fleet::default();
        let stopped = Turn::StoppedForAMessage(Arc::clone(&store), Some(given));
        let script = answers_for.then_some(Turn::Unsaid).into_iter();
        let fake = Fake::new(&fleet, true, script.chain([stopped, Turn::Kept]));
        let r = runner(&store, &fake);
        let c = conversation(store.as_ref()).await;
        person(store.as_ref(), &c, UNSAID, "Categorise the todo tickets.").await;
        r.woken(c.id).await.unwrap();

        let case = format!("answers for another: {answers_for}, given: {given}");
        let pause = store.conversation(c.id).await.unwrap().unwrap().pause;
        assert_eq!(pause, None, "{case}");
        assert_eq!(fake.inputs().len(), 2 + usize::from(answers_for), "{case}");
        assert!(fake.inputs().last().unwrap().contains(SINCE), "{case}");
        let kept = async |dedupe: &str| store.noticed(c.id, dedupe).await.unwrap().unwrap();
        let stopped = kept(UNSAID).await;
        assert_eq!(
            (stopped.state, stopped.note.as_deref()),
            (NoticeState::Done, Some(work::asks::TAKEN_BACK)),
            "{case}"
        );
        assert_eq!(kept(SINCE).await.state, NoticeState::Done, "{case}");
    }
}

/// Stopped as a whole beside, it stays paused: what the person said since
/// waits for them to resume.
pub(super) async fn a_turn_stopped_for_a_message_and_as_a_whole_stays_paused(
    store: Arc<dyn BossStore>,
) {
    for whole in [Whole::Stop, Whole::Pause] {
        let fleet = Fleet::default();
        let stopped = Turn::StoppedAsAWhole(Arc::clone(&store), whole);
        let fake = Fake::new(&fleet, true, [stopped, Turn::Kept]);
        let r = runner(&store, &fake);
        let c = conversation(store.as_ref()).await;
        person(store.as_ref(), &c, UNSAID, "Categorise the todo tickets.").await;
        r.woken(c.id).await.unwrap();

        let pause = store.conversation(c.id).await.unwrap().unwrap().pause;
        assert_eq!(pause.map(|p| p.why), Some(PauseWhy::Stop));
        assert_eq!(fake.inputs().len(), 1);
        let since = store.noticed(c.id, SINCE).await.unwrap().unwrap();
        assert_eq!(since.state, NoticeState::Pending);
    }
}

/// A message a helper is on is neither taken back nor held when the turn it
/// came in is stopped for it, whether the person said more since or not: the
/// helper answers it still, and nothing is paused.
pub(super) async fn a_turn_stopped_for_a_message_a_helper_is_on_leaves_it_to_the_helper(
    store: Arc<dyn BossStore>,
) {
    for since in [None, Some(false)] {
        let stopped = Turn::StoppedForAMessage(Arc::clone(&store), since);
        let fake = Fake::new(&Fleet::default(), true, [stopped, Turn::Kept]);
        let r = runner(&store, &fake);
        let c = conversation(store.as_ref()).await;
        person(store.as_ref(), &c, UNSAID, "Categorise the todo tickets.").await;
        let said = store.pending(c.id, 1).await.unwrap();
        work::asks::track(store.as_ref(), &c, &said).await.unwrap();
        let ask = work::asks::ask_id(c.id, UNSAID);
        let helper = store
            .ensure_helper(Uuid::new_v4(), &c, ask, "row-1")
            .await
            .unwrap();
        assert!(store.hand(ask, helper.id).await.unwrap());
        r.woken(c.id).await.unwrap();

        let pause = store.conversation(c.id).await.unwrap().unwrap().pause;
        assert_eq!(pause, None, "{since:?}");
        let inputs = fake.inputs();
        assert_eq!(inputs.len(), 2, "{since:?}");
        assert!(inputs[1].contains(AGAIN), "{since:?}");
        assert_eq!(inputs[1].contains(SINCE), since.is_some());
        let kept = store.noticed(c.id, UNSAID).await.unwrap().unwrap();
        assert_eq!((kept.state, kept.note), (NoticeState::Done, None));
        let ask = store.item(ask).await.unwrap().unwrap();
        assert!(ask.state.is_open());
        assert_eq!(ask.held_by, Some(helper.id));
    }
}

/// A child retired while its turn runs: the turn, stopped, ends there,
/// what it was given reaches main, and it takes no turn again.
pub(super) async fn a_child_retired_mid_turn_takes_no_more_and_what_it_was_given_reaches_main(
    store: Arc<dyn BossStore>,
) {
    let fake = Fake::new(&Fleet::default(), true, [Turn::Stopped, Turn::Kept]);
    let r = runner(&store, &fake);
    let main = conversation(store.as_ref()).await;
    let child = store
        .ensure_child(Uuid::new_v4(), &main, None, "row-1")
        .await
        .unwrap();
    person(
        store.as_ref(),
        &child,
        "thread:row-1:m1",
        "Is the deploy out?",
    )
    .await;
    fake.hold();
    let task = begun(&r, &fake, &child).await;
    let retired = crate::boss::channels::retire(&r.bosses, main.id)
        .await
        .unwrap();
    assert_eq!(retired.iter().map(|c| c.id).collect::<Vec<_>>(), [child.id]);
    fake.open();
    task.await.unwrap();

    person(store.as_ref(), &child, "thread:row-1:m2", "And the docs?").await;
    r.woken(child.id).await.unwrap();
    assert_eq!(fake.inputs().len(), 1, "no turn after it was retired");
    assert_eq!(
        *fake.stopped.lock(),
        [child.id],
        "retired again for what reached it, its turn stopped"
    );
    let now = store.conversation(child.id).await.unwrap().unwrap();
    assert!(now.pause.is_none(), "its stop pauses nothing");
    assert_eq!(store.tally(child.id).await.unwrap().pending, 0);
    let told: Vec<String> = store
        .pending(main.id, 10)
        .await
        .unwrap()
        .into_iter()
        .map(|n| n.notice.text)
        .collect();
    for words in ["Is the deploy out?", "And the docs?"] {
        assert!(
            told.iter().any(|t| t.contains(words)),
            "{words} reaches main: {told:?}"
        );
    }
}

/// `main`'s Watch, as [`Fake::watch`] keeps it.
async fn watch_of(store: &dyn BossStore, main: &Conversation) -> Conversation {
    store
        .conversation(Uuid::new_v5(&main.id, b"watch"))
        .await
        .unwrap()
        .expect("its Watch was kept")
}

/// What is pending for `c`, by its text.
async fn pending_texts(store: &dyn BossStore, c: Uuid) -> Vec<String> {
    store
        .pending(c, 100)
        .await
        .unwrap()
        .into_iter()
        .map(|n| n.notice.text)
        .collect()
}

/// Waits, a little at most, for a kick of `id` among `kicks`.
async fn kicked(kicks: &mut futures::stream::BoxStream<'static, Uuid>, id: Uuid) {
    use futures::StreamExt;
    tokio::time::timeout(Duration::from_secs(2), async {
        while let Some(kicked) = kicks.next().await {
            if kicked == id {
                return;
            }
        }
    })
    .await
    .expect("kicked");
}

/// DW-1302 §3.2: a burst of due items, a helper's word and a plan's move
/// are Watch's, in one round of its own, Watch kicked for them; main takes
/// no turn for them.
pub(super) async fn what_is_watch_s_lane_goes_to_watch_and_main_takes_no_turn_for_it(
    store: Arc<dyn BossStore>,
) {
    let fake = Fake::new(&Fleet::default(), true, []);
    fake.watches(&store);
    let r = runner(&store, &fake);
    let mut kicks = r.bosses.bus.kicks().await.unwrap();
    let main = conversation(store.as_ref()).await;
    for n in 0..3 {
        kind_of(store.as_ref(), &main, NoticeKind::Due, &format!("Due {n}.")).await;
    }
    told_main(
        store.as_ref(),
        &main,
        Event::Says,
        "The helper says CI moved.",
    )
    .await;
    kind_of(store.as_ref(), &main, NoticeKind::Plan, "Ticket 2 started.").await;
    r.woken(main.id).await.unwrap();

    assert!(fake.inputs_of(main.id).is_empty(), "{:?}", fake.inputs());
    assert!(store.pending(main.id, 10).await.unwrap().is_empty());
    let watch = watch_of(store.as_ref(), &main).await;
    kicked(&mut kicks, watch.id).await;
    assert_eq!(pending_texts(store.as_ref(), watch.id).await.len(), 5);
    r.woken(watch.id).await.unwrap();
    let [round] = fake.inputs_of(watch.id).try_into().unwrap();
    for said in ["Due 0.", "Due 2.", "CI moved.", "Ticket 2 started."] {
        assert!(round.contains(said), "{said}: {round}");
    }
    assert!(store.pending(watch.id, 10).await.unwrap().is_empty());
}

/// DW-1302 §3.2: the person's words beside thirty notices are a round of
/// main's alone, answered there; the notices are Watch's. A main that
/// keeps no Watch hears them all together, as ever.
pub(super) async fn the_person_s_words_beside_thirty_notices_are_a_round_of_their_own(
    store: Arc<dyn BossStore>,
) {
    let fake = Fake::new(&Fleet::default(), true, []);
    fake.watches(&store);
    let r = runner(&store, &fake);
    let main = conversation(store.as_ref()).await;
    for n in 0..30 {
        notice(store.as_ref(), &main, &format!("Session {n} finished.")).await;
    }
    person(store.as_ref(), &main, "dm:m1", "Where is the export?").await;
    r.woken(main.id).await.unwrap();
    let [round] = fake.inputs_of(main.id).try_into().unwrap();
    assert!(round.contains("Where is the export?"), "{round}");
    assert!(!round.contains("finished."), "{round}");
    let watch = watch_of(store.as_ref(), &main).await;
    assert_eq!(pending_texts(store.as_ref(), watch.id).await.len(), 30);
    assert!(store.pending(main.id, 10).await.unwrap().is_empty());

    let group = store
        .ensure(
            Uuid::new_v4(),
            &BossKey {
                scope: "team-billing".into(),
                ..BossKey::main("desk", Uuid::new_v4().to_string())
            },
        )
        .await
        .unwrap();
    notice(store.as_ref(), &group, "Billing finished.").await;
    person(store.as_ref(), &group, "dm:m1", "And billing?").await;
    r.woken(group.id).await.unwrap();
    let [round] = fake.inputs_of(group.id).try_into().unwrap();
    assert!(
        round.contains("And billing?") && round.contains("Billing finished."),
        "a main with no Watch hears everything: {round}"
    );
}

/// DW-1302 §3.2: what comes while main's turn on the person's words runs
/// reaches Watch at once; the turn is given only their next words.
pub(super) async fn a_turn_of_main_is_followed_up_with_the_person_s_words_alone(
    store: Arc<dyn BossStore>,
) {
    let fake = Fake::new(&Fleet::default(), true, []);
    fake.watches(&store);
    let r = runner(&store, &fake);
    let main = conversation(store.as_ref()).await;
    person(store.as_ref(), &main, "dm:m1", "Ship the export.").await;
    fake.hold();
    let task = begun(&r, &fake, &main).await;
    notice(store.as_ref(), &main, "PR #618 is green.").await;
    r.woken(main.id).await.unwrap();
    assert!(fake.followed.lock().is_empty(), "nothing for main");
    let watch = watch_of(store.as_ref(), &main).await;
    assert_eq!(
        pending_texts(store.as_ref(), watch.id).await,
        ["PR #618 is green."]
    );
    person(store.as_ref(), &main, "dm:m2", "And the docs.").await;
    notice(store.as_ref(), &main, "Ticket 3 finished.").await;
    r.woken(main.id).await.unwrap();
    let [followed] = fake.followed.lock().clone().try_into().unwrap();
    assert!(followed.contains("And the docs."), "{followed}");
    assert!(!followed.contains("finished."), "{followed}");
    fake.open();
    task.await.unwrap();

    assert_eq!(fake.inputs_of(main.id).len(), 1);
    assert!(store.pending(main.id, 10).await.unwrap().is_empty());
    assert_eq!(pending_texts(store.as_ref(), watch.id).await.len(), 2);
}

/// DW-1302 M2: what came for main while it is paused is handed to Watch
/// all the same, Watch kicked for it, main taking no turn.
pub(super) async fn a_paused_main_holds_back_none_of_watch_s_lane(store: Arc<dyn BossStore>) {
    let fake = Fake::new(&Fleet::default(), true, []);
    fake.watches(&store);
    let r = runner(&store, &fake);
    let mut kicks = r.bosses.bus.kicks().await.unwrap();
    let main = conversation(store.as_ref()).await;
    store.pause(main.id, PauseWhy::Stop, None).await.unwrap();
    kind_of(store.as_ref(), &main, NoticeKind::Due, "Renew the domain.").await;
    r.woken(main.id).await.unwrap();

    let watch = watch_of(store.as_ref(), &main).await;
    kicked(&mut kicks, watch.id).await;
    assert_eq!(
        pending_texts(store.as_ref(), watch.id).await,
        ["Renew the domain."]
    );
    assert!(store.pending(main.id, 10).await.unwrap().is_empty());
    assert!(fake.inputs().is_empty(), "{:?}", fake.inputs());
}

/// DW-1302 M3: a main whose Watch can't be had keeps its lane apart all
/// the same: a round's worth of Watch's notices hides none of the person's
/// words, a child's of theirs among them, nor the rest of main's lane, each
/// a round of its own; Watch's wait in main for the next hand-over.
pub(super) async fn a_main_whose_watch_is_away_still_hears_its_own_lane_first(
    store: Arc<dyn BossStore>,
) {
    let fake = Fake::new(&Fleet::default(), true, []);
    fake.watches(&store);
    *fake.watch_away.lock() = true;
    let r = runner(&store, &fake);
    let main = conversation(store.as_ref()).await;
    for n in 0..ROUND_NOTICES {
        kind_of(store.as_ref(), &main, NoticeKind::Due, &format!("Due {n}.")).await;
    }
    kind_of(store.as_ref(), &main, NoticeKind::Preference, "Prefer CSV.").await;
    told_main(store.as_ref(), &main, Event::Wrote, "Is the export out?").await;
    r.woken(main.id).await.unwrap();

    let [words, front] = fake.inputs_of(main.id).try_into().unwrap();
    assert!(words.contains("Is the export out?"), "{words}");
    assert!(
        !words.contains("Prefer CSV.") && !words.contains("Due 0."),
        "{words}"
    );
    assert!(front.contains("Prefer CSV."), "{front}");
    assert!(!front.contains("Due 0."), "{front}");
    assert_eq!(
        pending_texts(store.as_ref(), main.id).await.len(),
        ROUND_NOTICES
    );
}

/// DW-1302 M1: Watch, too, answers the person's words first: their answer
/// to what it asked is a round of its own, before what else waits.
pub(super) async fn watch_answers_the_person_s_words_before_its_notices(store: Arc<dyn BossStore>) {
    let fake = Fake::new(&Fleet::default(), true, []);
    fake.watches(&store);
    let r = runner(&store, &fake);
    let main = conversation(store.as_ref()).await;
    let watch = fake.watch(&main).await.unwrap().unwrap();
    notice(store.as_ref(), &watch, "Session 4 finished.").await;
    person(store.as_ref(), &watch, "card:1", "Yes, ship it.").await;
    r.woken(watch.id).await.unwrap();

    let [words, rest] = fake.inputs_of(watch.id).try_into().unwrap();
    assert!(
        words.contains("Yes, ship it.") && !words.contains("finished."),
        "{words}"
    );
    assert!(rest.contains("Session 4 finished."), "{rest}");
}

/// The pause of `id` now, and the one beneath it.
async fn pauses(store: &dyn BossStore, id: Uuid) -> (Option<PauseWhy>, Option<PauseWhy>) {
    let c = store.conversation(id).await.unwrap().unwrap();
    (c.pause.map(|p| p.why), c.beneath.map(|p| p.why))
}

/// DW-1302 H1: Watch's turn cut by the person's stop of everything puts no
/// Stop of its own on it: once they let everything go on, it runs again.
pub(super) async fn watch_runs_again_once_everything_stopped_mid_turn_goes_on(
    store: Arc<dyn BossStore>,
) {
    let fake = Fake::new(&Fleet::default(), true, [Turn::Stopped]);
    fake.watches(&store);
    let r = runner(&store, &fake);
    let main = conversation(store.as_ref()).await;
    let watch = fake.watch(&main).await.unwrap().unwrap();
    notice(store.as_ref(), &watch, "Session 4 finished.").await;
    fake.hold();
    let task = begun(&r, &fake, &watch).await;
    store.stop_person(&main.key.person, true).await.unwrap();
    fake.open();
    task.await.unwrap();
    assert_eq!(
        pauses(store.as_ref(), watch.id).await,
        (Some(PauseWhy::GlobalStop), None)
    );

    store.stop_person(&main.key.person, false).await.unwrap();
    assert_eq!(pauses(store.as_ref(), watch.id).await, (None, None));
    r.woken(watch.id).await.unwrap();
    let inputs = fake.inputs_of(watch.id);
    assert_eq!(inputs.len(), 2, "{inputs:?}");
    assert!(inputs[1].contains("Session 4 finished."), "{}", inputs[1]);
}

/// DW-1302 H1: Watch's pause is main's: the person's stop of main stops
/// Watch's turn and holds it back, with no pause of its own, and their
/// words lift both.
pub(super) async fn stopping_main_stops_watch_and_the_person_s_words_lift_both(
    store: Arc<dyn BossStore>,
) {
    let fake = Fake::new(&Fleet::default(), true, [Turn::Stopped]);
    fake.watches(&store);
    let r = runner(&store, &fake);
    let main = conversation(store.as_ref()).await;
    let watch = fake.watch(&main).await.unwrap().unwrap();
    person(store.as_ref(), &main, "dm:m1", "Ship the export.").await;
    r.woken(main.id).await.unwrap();
    assert_eq!(
        pauses(store.as_ref(), main.id).await,
        (Some(PauseWhy::Stop), None)
    );
    assert_eq!(*fake.stopped.lock(), [watch.id], "stopped with main");
    assert_eq!(pauses(store.as_ref(), watch.id).await, (None, None));
    notice(store.as_ref(), &watch, "Session 4 finished.").await;
    r.woken(watch.id).await.unwrap();
    assert!(fake.inputs_of(watch.id).is_empty(), "held while main is");

    super::super::conversation::person_spoke(&r.bosses, &main)
        .await
        .unwrap();
    r.woken(main.id).await.unwrap();
    r.woken(watch.id).await.unwrap();
    assert_eq!(fake.inputs_of(main.id).len(), 2);
    let [watched] = fake.inputs_of(watch.id).try_into().unwrap();
    assert!(watched.contains("Session 4 finished."), "{watched}");
}

/// DW-1302 H1: only the person's stop of main holds Watch: a main backing
/// off its failing turns leaves Watch working its lane.
pub(super) async fn a_failing_main_leaves_watch_working_and_a_stopped_one_holds_it(
    store: Arc<dyn BossStore>,
) {
    let fake = Fake::new(&Fleet::default(), true, []);
    fake.watches(&store);
    let r = runner(&store, &fake);
    let main = conversation(store.as_ref()).await;
    let watch = fake.watch(&main).await.unwrap().unwrap();
    store.pause(main.id, PauseWhy::Failing, None).await.unwrap();
    notice(store.as_ref(), &watch, "Session 4 finished.").await;
    r.woken(watch.id).await.unwrap();
    assert_eq!(
        fake.inputs_of(watch.id).len(),
        1,
        "it runs beside a failing main"
    );

    store.resume(main.id, &[PauseWhy::Failing]).await.unwrap();
    store.pause(main.id, PauseWhy::Stop, None).await.unwrap();
    notice(store.as_ref(), &watch, "Session 5 finished.").await;
    r.woken(watch.id).await.unwrap();
    assert_eq!(
        fake.inputs_of(watch.id).len(),
        1,
        "held while main is stopped"
    );
}

/// DW-1302 H1: a Stop an earlier build put on Watch for its own cut turn
/// is lifted as main goes on, and by the sweep that keeps it up.
pub(super) async fn a_stop_left_on_watch_is_lifted_as_main_goes_on(store: Arc<dyn BossStore>) {
    let fake = Fake::new(&Fleet::default(), true, []);
    fake.watches(&store);
    let r = runner(&store, &fake);
    let main = conversation(store.as_ref()).await;
    let watch = fake.watch(&main).await.unwrap().unwrap();
    store.pause(watch.id, PauseWhy::Stop, None).await.unwrap();
    super::super::conversation::person_spoke(&r.bosses, &main)
        .await
        .unwrap();
    assert_eq!(pauses(store.as_ref(), watch.id).await, (None, None));

    store.pause(watch.id, PauseWhy::Stop, None).await.unwrap();
    let sessions = workforce_common::session::InMemorySessionStore::default();
    super::super::channels::kept_up(&r.bosses, &sessions, &main)
        .await
        .unwrap();
    assert_eq!(pauses(store.as_ref(), watch.id).await, (None, None));
}

/// DW-1302: the person's Resume of a stopped main lets its Watch go on
/// too, woken for what waited.
pub(super) async fn resuming_a_stopped_main_wakes_its_watch_for_what_waited(
    store: Arc<dyn BossStore>,
) {
    let fake = Fake::new(&Fleet::default(), true, []);
    fake.watches(&store);
    let r = runner(&store, &fake);
    let mut kicks = r.bosses.bus.kicks().await.unwrap();
    let main = conversation(store.as_ref()).await;
    let watch = fake.watch(&main).await.unwrap().unwrap();
    store.pause(main.id, PauseWhy::Stop, None).await.unwrap();
    notice(store.as_ref(), &watch, "Session 4 finished.").await;
    r.woken(watch.id).await.unwrap();
    assert!(fake.inputs_of(watch.id).is_empty(), "held while main is");

    let resumed = super::super::resume::resume(&r.bosses, None, &main)
        .await
        .unwrap();
    assert_eq!(
        resumed,
        super::super::resume::Resumed::Lifted(PauseWhy::Stop)
    );
    kicked(&mut kicks, watch.id).await;
    r.woken(watch.id).await.unwrap();
    let [watched] = fake.inputs_of(watch.id).try_into().unwrap();
    assert!(watched.contains("Session 4 finished."), "{watched}");
}

contract!(
    a_turn_stopped_for_a_message_and_as_a_whole_stays_paused,
    a_turn_stopped_for_a_message_a_helper_is_on_leaves_it_to_the_helper,
    a_turn_stopped_for_a_message_goes_on_to_what_was_said_since,
    resuming_a_stopped_main_wakes_its_watch_for_what_waited,
    a_failing_main_leaves_watch_working_and_a_stopped_one_holds_it,
    watch_runs_again_once_everything_stopped_mid_turn_goes_on,
    stopping_main_stops_watch_and_the_person_s_words_lift_both,
    a_stop_left_on_watch_is_lifted_as_main_goes_on,
    a_paused_main_holds_back_none_of_watch_s_lane,
    a_main_whose_watch_is_away_still_hears_its_own_lane_first,
    watch_answers_the_person_s_words_before_its_notices,
    what_is_watch_s_lane_goes_to_watch_and_main_takes_no_turn_for_it,
    the_person_s_words_beside_thirty_notices_are_a_round_of_their_own,
    a_turn_of_main_is_followed_up_with_the_person_s_words_alone,
    a_child_retired_mid_turn_takes_no_more_and_what_it_was_given_reaches_main,
    a_turn_that_replied_to_the_person_is_given_no_more,
    a_turn_answering_for_another_is_the_persons_as_that_one_was,
    a_turn_answering_for_another_takes_in_only_the_persons_words,
    the_persons_words_followed_up_into_a_turn_of_notices_are_answered_with_a_tell,
    a_turn_that_left_the_person_unanswered_is_given_one_more_to_answer_them,
    a_person_left_unanswered_twice_is_told_plainly_it_didn_t_finish,
    an_answer_the_person_stopped_or_the_hub_cut_says_nothing_more,
    what_answers_words_written_in_a_thread_goes_to_that_thread,
    an_idle_conversation_compacts_apart_from_the_turns_that_come_meanwhile,
    turn_ends_in_a_burst_settle_into_one_round,
    what_needs_the_boss_or_the_person_never_waits_to_settle,
    what_needs_nothing_of_main_rides_along_with_its_next_round,
    what_a_channel_needs_of_main_wakes_it_and_a_burst_settles,
    the_person_s_words_lead_the_round_they_wake_whatever_rides_before_them,
    a_turn_running_takes_what_settles_at_once,
    a_busy_conversation_compacts_between_its_rounds,
    the_board_is_given_again_only_once_it_changes,
    a_context_started_over_is_given_the_board_whole,
    notices_are_given_oldest_first_and_done_once_kept,
    what_arrives_mid_run_goes_into_the_running_turn,
    a_turn_past_half_its_rounds_takes_in_only_what_is_waited_on,
    the_persons_words_reach_a_turn_winding_down_past_all_it_leaves,
    routine_words_take_a_round_only_once_they_fill_one,
    a_turn_out_of_rounds_is_gone_on_from_a_few_times,
    what_goes_on_from_a_limited_phones_turn_is_held_to_that_phone,
    a_limited_phones_words_have_a_turn_of_their_own,
    a_codex_boss_is_given_what_came_mid_run_once_its_run_ends,
    a_cancelled_runner_begins_no_turn_and_leaves_its_notices_to_the_next,
    two_replicas_run_one_turn_and_give_no_notice_twice,
    a_turn_lost_with_its_replica_is_given_again_said_so,
    what_never_reached_the_boss_is_given_again_unmarked,
    a_reply_before_a_follow_up_was_taken_is_none_to_it,
    each_round_shows_what_it_gives_before_the_boss_has_it,
    stop_pauses_and_keeps_the_notices_until_the_person_speaks,
    words_given_mid_run_to_a_stalled_turn_are_answered_by_the_next,
    words_handed_to_a_turn_ending_without_them_start_one_at_once,
    a_stalled_turn_starts_again_then_backs_off_and_nothing_is_dropped,
    writing_to_a_failing_conversation_tries_again_now,
    the_list_is_given_again_after_a_compaction_only,
    the_list_is_given_again_after_an_idle_compaction,
    failing_turns_back_off_say_so_once_and_say_when_back,
    at_the_limit_a_conversing_boss_keeps_coordinating,
    a_spent_plan_pauses_its_turns_and_is_back_once_at_the_reset,
    a_round_its_limits_cant_weigh_fails_as_a_turn_does,
    an_ask_that_spans_turns_is_finished_without_the_person_repeating_it,
    the_end_of_a_requests_work_counts_once_a_turn_that_heard_it_is_kept,
    the_end_of_a_requests_work_in_a_follow_up_never_taken_goes_on,
    the_end_of_a_requests_work_heard_by_a_failed_turn_goes_on,
    work_a_failed_turn_heard_end_and_set_going_waits_on_both,
    an_ask_the_boss_keeps_leaving_is_said_to_the_person_once,
    a_hub_stopped_as_it_gives_up_on_an_ask_tells_the_person_once,
    an_ask_given_up_on_is_told_once_the_person_can_be,
    an_ask_a_helper_gave_up_on_is_told_once_when_main_has_it_again,
    two_hubs_giving_up_on_an_ask_at_once_tell_the_person_once,
    a_reply_in_the_dm_before_a_stall_is_told_is_heard_first,
    a_reply_that_starts_a_helper_before_a_stall_is_told_is_heard_first,
    a_reply_heard_as_the_hub_stops_is_heard_again_before_a_stall_is_told,
    a_reply_that_gets_an_ask_done_has_its_stall_never_told,
    a_reply_a_failed_helper_leaves_main_is_heard_before_the_ask_is_told,
    a_reply_a_helper_beside_it_is_to_hear_puts_off_telling_of_mains_ask,
    a_reply_a_helper_beside_it_hears_already_puts_off_telling_of_mains_ask,
    a_reply_as_a_stall_is_told_keeps_the_ask_the_bosss_until_it_is_heard,
);

#[test]
fn only_turn_ends_stops_and_a_child_s_bursts_settle() {
    let of = |kind, dedupe: &str| NewNotice {
        conversation: Uuid::nil(),
        kind,
        source: "desk".into(),
        about: None,
        dedupe: dedupe.into(),
        text: String::new(),
        at: Utc::now(),
        digest: None,
    };
    let settles = |kind, dedupe: &str| crate::boss::notices::settles(&of(kind, dedupe));
    assert!(settles(NoticeKind::TurnEnd, "turn_end:s:1"));
    assert!(settles(NoticeKind::Failed, "stopped:s:1"));
    assert!(!settles(NoticeKind::Failed, "failed:s:1"));
    assert!(!settles(NoticeKind::Failed, "stoppedx:s:1"));
    let channel = |event: Event| format!("channel:{}:{}:k", Uuid::nil(), event.as_str());
    for event in [
        Event::Failing,
        Event::Closed,
        Event::Says,
        Event::Blocked,
        Event::Followed,
        Event::Notes,
        Event::Answered,
    ] {
        assert!(settles(NoticeKind::Channel, &channel(event)), "{event:?}");
    }
    for event in [Event::Needs, Event::Wrote, Event::Off, Event::Told] {
        assert!(!settles(NoticeKind::Channel, &channel(event)), "{event:?}");
    }
    for kind in [
        NoticeKind::Person,
        NoticeKind::Asked,
        NoticeKind::Request,
        NoticeKind::Limit,
        NoticeKind::Handed,
        NoticeKind::Quiet,
    ] {
        assert!(!settles(kind, "x:1"), "{kind:?}");
    }
}

#[test]
fn only_what_a_channel_tells_main_that_needs_nothing_of_it_rides_along() {
    let of = |kind, dedupe: String| NewNotice {
        conversation: Uuid::nil(),
        kind,
        source: "hub".into(),
        about: None,
        dedupe,
        text: String::new(),
        at: Utc::now(),
        digest: None,
    };
    let wakes = |event: Event| {
        crate::boss::channels::wakes(&of(
            NoticeKind::Channel,
            format!("channel:{}:{}:k", Uuid::nil(), event.as_str()),
        ))
    };
    for event in [Event::Opened, Event::Told, Event::Notes] {
        assert!(!wakes(event), "{event:?}");
    }
    for event in [
        Event::Needs,
        Event::Closed,
        Event::Failing,
        Event::Says,
        Event::Off,
        Event::Wrote,
        Event::Blocked,
        Event::Followed,
    ] {
        assert!(wakes(event), "{event:?}");
    }
    assert!(crate::boss::channels::wakes(&of(
        NoticeKind::Channel,
        "channel:brief".into()
    )));
    for kind in [
        NoticeKind::Person,
        NoticeKind::TurnEnd,
        NoticeKind::Preference,
    ] {
        assert!(
            crate::boss::channels::wakes(&of(kind, "x:1".into())),
            "{kind:?}"
        );
    }
}

#[test]
fn a_turn_s_notices_are_counted_by_kind_and_a_channel_s_by_event() {
    let at = Utc::now();
    let notice = |kind, dedupe: String| Notice {
        seq: 0,
        notice: NewNotice {
            conversation: Uuid::nil(),
            kind,
            source: "hub".into(),
            about: None,
            dedupe,
            text: String::new(),
            at,
            digest: None,
        },
        recorded_at: at,
        state: crate::boss::store::NoticeState::Pending,
        given_turn: None,
        given_at: None,
        gives: 0,
        done_at: None,
        note: None,
        waited_at: None,
        wait_claimed_at: None,
        ended_well: None,
        phone: None,
    };
    let needs = || {
        notice(
            NoticeKind::Channel,
            format!("channel:{}:needs:k", Uuid::nil()),
        )
    };
    let batch = [
        notice(NoticeKind::Person, "dm:m1".into()),
        needs(),
        needs(),
        notice(NoticeKind::Channel, "channel:brief".into()),
    ];
    assert_eq!(kinds(&batch), "channel=1,channel.needs=2,person=1");
    assert_eq!(kinds(&[]), "");
}

#[test]
fn a_block_is_given_again_only_once_it_changed() {
    let block = |now: Option<Option<&str>>| Regiven {
        key: "channels",
        now: now.map(|n| n.map(str::to_string)),
        gone: CHANNELS_GONE,
    };
    let (said, given) = regive([block(Some(Some("A")))], &BTreeMap::new());
    assert_eq!(said, ["A"]);
    let (said, same) = regive([block(Some(Some("A")))], &given);
    assert!(said.is_empty(), "unchanged: {said:?}");
    assert_eq!(same, given);
    let (said, unread) = regive([block(None)], &given);
    assert!(
        said.is_empty() && unread == given,
        "unread is left as it was"
    );
    let (said, changed) = regive([block(Some(Some("B")))], &given);
    assert_eq!(said, ["B"]);
    let (said, gone) = regive([block(Some(None))], &changed);
    assert_eq!(said, [CHANNELS_GONE]);
    assert!(gone.is_empty());
    let (said, _) = regive([block(Some(None))], &gone);
    assert!(said.is_empty(), "none, never given, is said nothing of");
}

#[test]
fn a_context_kept_before_blocks_were_owes_them_all() {
    let mark = json!({ "claude": null, "codex": null, "summary": null });
    assert!(Held::of(Some(mark.clone())).context.is_none());
    let kept = Held::of(Some(Held::kept(
        &mark,
        BTreeMap::from([("channels".into(), "d".into())]),
    )));
    assert_eq!(kept.context, Some(mark));
    assert_eq!(kept.given.get("channels").map(String::as_str), Some("d"));
}

/// A light model that cards every turn alike.
struct Steady;

#[async_trait]
impl crate::boss::digest::Carding for Steady {
    async fn card(&self, _: &BossKey, _: &str) -> Option<crate::boss::store::Digest> {
        Some(crate::boss::store::Digest {
            headline: "It moved on.".into(),
            ..crate::boss::store::Digest::default()
        })
    }
}

/// With thirty sessions busy, a hundred turn ends of 20,000 characters
/// each reach Watch, and main, asked by the person every tenth, replays
/// its board and what needs it alone: within its front budget all told.
#[tokio::test]
async fn main_stays_within_its_front_budget_through_a_hundred_turn_ends_of_thirty_sessions() {
    use crate::boss::store::{Facts, NewDigest, Outcome};
    let store: Arc<dyn BossStore> = Arc::new(MemoryBossStore::default());
    let fleet = Fleet::default();
    let fake = Fake::new(&fleet, true, []);
    let r = runner(&store, &fake);
    let main = conversation(store.as_ref()).await;
    let watch = store
        .ensure_watch(Uuid::new_v4(), &main, "watch-row")
        .await
        .unwrap();
    let digester = crate::boss::digest::Digester::new(
        Bosses::local(Arc::clone(&store)),
        Arc::new(Steady),
        CancellationToken::new(),
    );
    let sessions: Vec<Uuid> = (0..30).map(|_| Uuid::new_v4()).collect();
    let started = Utc::now();
    for n in 0..100_i64 {
        let session = sessions[usize::try_from(n).unwrap() % sessions.len()];
        let ended = started + chrono::Duration::milliseconds(n);
        let reply = format!("Turn {n} is done.\n{}", "x".repeat(20_000));
        let d = NewDigest {
            id: NewDigest::id_of(session, ended),
            session,
            ended_at: ended,
            outcome: match n % 25 {
                0 => Outcome::Failed,
                _ => Outcome::Finished,
            },
            facts: Facts {
                label: format!("Session {}", n % 30),
                headline: format!("Turn {n} is done."),
                ..Facts::default()
            },
            reply,
        };
        store.record_digest(&d).await.unwrap();
        let routed = crate::boss::channels::routed(
            store.as_ref(),
            NewNotice {
                conversation: main.id,
                kind: NoticeKind::TurnEnd,
                source: "desk".into(),
                about: Some(format!("session:{session}")),
                dedupe: format!("turn_end:{}", d.id),
                text: crate::boss::digest::stub("It ended.", &d),
                at: ended,
                digest: Some(d.id),
            },
        )
        .await;
        assert_eq!(routed.conversation, watch.id);
        store.record(&routed).await.unwrap();
        if n % 10 == 9 {
            while digester.pass().await.unwrap() > 0 {}
            person(
                store.as_ref(),
                &main,
                &format!("dm:m{n}"),
                "how is it going?",
            )
            .await;
            r.woken(main.id).await.unwrap();
        }
    }

    let inputs = fake.inputs();
    assert_eq!(inputs.len(), 10, "a round each time the person spoke");
    let replayed: u32 = inputs
        .iter()
        .map(|i| workforce_common::session::estimate_tokens(i))
        .sum();
    assert!(
        replayed < crate::boss::hands::FRONT_BUDGET,
        "main replayed {replayed} tokens"
    );
    assert!(
        inputs.iter().all(|i| !i.contains("xxxxxxxxxx")),
        "no session's reply reaches main"
    );
    assert!(
        inputs[0].contains(workforce_common::session::BOARD_HEAD),
        "{}",
        inputs[0]
    );
    assert!(
        inputs
            .iter()
            .all(|i| !i.contains(", beside you, heard that session")),
        "Watch tells main none of its turn ends, failed or not"
    );
    assert_eq!(store.pending(watch.id, 200).await.unwrap().len(), 100);
}

/// A context that starts over is given again the person's own words of the
/// last day that turns were given, oldest first, the newest whole within
/// its budget, and how many earlier ones only the summary holds; their
/// words still pending are the round's own, and words of before are not.
#[tokio::test]
async fn a_context_started_over_is_given_the_person_s_own_words_again() {
    let store = MemoryBossStore::default();
    let c = conversation(&store).await;
    let alone = owed_again(&store, &c, None, chrono_tz::UTC).await.unwrap();
    assert!(!alone.text.contains(OWN_AGAIN_HEAD), "{alone:?}");
    assert!(alone.words.is_empty());

    let asks = [
        "Ship the export by Friday.",
        "Keep the old CSV columns.",
        "Is the deploy done?",
    ];
    let mut seqs = Vec::new();
    for ask in asks {
        seqs.push(kind_of(&store, &c, NoticeKind::Person, ask).await);
    }
    let pending = kind_of(&store, &c, NoticeKind::Person, "and the PRs?").await;
    store.give(c.id, &seqs, "c:1").await.unwrap();
    let given = owed_again(&store, &c, None, chrono_tz::UTC).await.unwrap();
    assert_eq!(
        given.words.keys().map(String::as_str).collect::<Vec<_>>(),
        {
            let mut keys = asks.to_vec();
            keys.sort_unstable();
            keys
        },
        "each given whole, by its notice's key"
    );
    assert!(
        given
            .words
            .values()
            .all(|said| given.text.contains(&format!("- {said}:\n"))),
        "under the time it is given under: {given:?}"
    );
    let owed = given.text;
    let own = &owed[owed.find(OWN_AGAIN_HEAD).expect("given again")..];
    let at = |text: &str| own.find(text).unwrap_or_else(|| panic!("{text} in {own}"));
    assert!(
        at(asks[0]) < at(asks[1]) && at(asks[1]) < at(asks[2]),
        "{own}"
    );
    assert!(!own.contains("and the PRs?"), "pending, it is this round's");
    assert!(!own.contains("earlier of their messages"), "{own}");
    assert!(owed.contains(work::INDEX), "beside the work list");

    let long = "a long brief ".repeat(1_000);
    let briefs: Vec<String> = (0..5).map(|n| format!("{n} {long}")).collect();
    let many: Vec<i64> = futures::future::join_all(
        briefs
            .iter()
            .map(|brief| kind_of(&store, &c, NoticeKind::Person, brief)),
    )
    .await;
    store.give(c.id, &[pending], "c:2").await.unwrap();
    store.give(c.id, &many, "c:3").await.unwrap();
    let cut = owed_again(&store, &c, None, chrono_tz::UTC).await.unwrap();
    assert!(
        cut.words.is_empty(),
        "neither words cut to their end nor those past the budget are given whole: {:?}",
        cut.words
    );
    let owed = cut.text;
    let own = &owed[owed.find(OWN_AGAIN_HEAD).unwrap()..];
    assert!(
        own.chars().count() <= OWN_AGAIN + OWN_AGAIN_HEAD.len() + 300,
        "{}",
        own.len()
    );
    assert!(
        own.contains("earlier of their messages in the last day") && own.contains(work::NAME),
        "{own}"
    );
    let newest = own.rsplit("\n- ").next().unwrap_or_default();
    assert!(
        newest.contains("a long brief")
            && newest.contains(&format!("(its last {OWN_AGAIN_EACH} of"))
            && newest.trim_end().ends_with(">>>"),
        "cut to its end, and fenced whole as theirs: {newest}"
    );

    let carried = owed_again(&store, &c, Some("c:3"), chrono_tz::UTC)
        .await
        .unwrap()
        .text;
    assert!(
        !carried.contains("a long brief") && carried.contains(asks[2]),
        "the words a fresh transcript's own input carries aren't given twice"
    );
}

/// The person's Stop of a conversation, put on as the runner goes on from a
/// turn stopped for one message, stays.
#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread")]
async fn a_stop_put_on_as_a_boss_goes_on_from_a_message_stays() {
    use crate::boss::store::postgres::PostgresBossStore;

    let build = PostgresBossStore::build_pool;
    workforce_postgres::test_support::with_test_pool(build, |pool| async move {
        let store = PostgresBossStore::with_pool(pool.clone()).await.unwrap();
        let store: Arc<dyn BossStore> = Arc::new(store);
        let stops = format!(
            "CREATE FUNCTION stops() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN \
             UPDATE boss.conversations SET paused_why = 'stop', paused_at = now(), \
             paused_until = NULL WHERE id = NEW.conversation; RETURN NEW; END $$; \
             CREATE TRIGGER stops AFTER UPDATE ON boss.inbox FOR EACH ROW \
             WHEN (NEW.note = '{}') EXECUTE FUNCTION stops()",
            work::asks::TAKEN_BACK
        );
        pool.get()
            .await
            .unwrap()
            .batch_execute(&stops)
            .await
            .unwrap();
        let fleet = Fleet::default();
        let stopped = Turn::StoppedForAMessage(Arc::clone(&store), Some(false));
        let fake = Fake::new(&fleet, true, [stopped, Turn::Kept]);
        let r = runner(&store, &fake);
        let c = conversation(store.as_ref()).await;
        person(store.as_ref(), &c, UNSAID, "Categorise the todo tickets.").await;
        r.woken(c.id).await.unwrap();

        let pause = store.conversation(c.id).await.unwrap().unwrap().pause;
        assert_eq!(pause.map(|p| p.why), Some(PauseWhy::Stop));
        assert_eq!(fake.inputs().len(), 1);
        let since = store.noticed(c.id, SINCE).await.unwrap().unwrap();
        assert_eq!(since.state, NoticeState::Pending);
    })
    .await;
}

/// A work list fuller than any it is given of: 200 items, a third under
/// way and a fifth waiting on the person.
fn a_full_work_list(c: Uuid, now: DateTime<Utc>) -> Vec<WorkItem> {
    (0..200)
        .map(|n| WorkItem {
            title: format!(
                "DW-{n} {}",
                "make the export write its rows in batches ".repeat(3)
            ),
            state: match n % 3 {
                0 => ItemState::Doing,
                _ => ItemState::Open,
            },
            holder: match n % 5 {
                0 => Holder::Person,
                _ => Holder::Boss,
            },
            position: n,
            ..crate::boss::work::blank(Uuid::new_v4(), c, now, now)
        })
        .collect()
}

/// A notice of `kind` in `c`, its `n`th, saying `text` at `at`.
fn noticed(c: Uuid, n: i64, kind: NoticeKind, text: String, at: DateTime<Utc>) -> Notice {
    Notice {
        seq: n,
        notice: NewNotice {
            conversation: c,
            kind,
            source: "desk".into(),
            about: None,
            dedupe: format!("dm:m{n}"),
            text,
            at,
            digest: None,
        },
        recorded_at: at,
        state: crate::boss::store::NoticeState::Done,
        given_turn: Some(format!("t{n}")),
        given_at: Some(at),
        gives: 1,
        done_at: Some(at),
        note: None,
        waited_at: None,
        wait_claimed_at: None,
        ended_well: None,
        phone: None,
    }
}

/// A day of the person's long words in `c`, the newest last.
fn a_day_of_words(c: Uuid, now: DateTime<Utc>) -> Vec<Notice> {
    (0..40)
        .map(|n| {
            noticed(
                c,
                n,
                NoticeKind::Person,
                format!("{}word {n}.", "please ship the export first ".repeat(140)),
                now - chrono::Duration::minutes(60 - n),
            )
        })
        .collect()
}

/// As many long open watches as a conversation keeps, given again.
fn all_watches_given() -> String {
    within(
        (0..crate::boss::watch::MAX_OPEN)
            .map(|n| format!("- watch {n}: {}", "x".repeat(200)))
            .collect(),
        "more open: crew.watch with action list lists them all",
    )
}

/// As many long open promises as wait at once, given whole.
fn all_promises_given() -> String {
    (0..crate::notices::promises::MAX_WAITING)
        .map(|n| {
            format!(
                "- \"{}\" (promise_id {}): waiting for driftwerk/workforce#{n} to merge, since \
                 Wed 25 Dec 10:00, until Sat 28 Dec 10:00",
                "p".repeat(crate::notices::TITLE_MAX),
                Uuid::new_v4()
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// What a fresh transcript of main is given beside its round, every
/// source full: its work list, open watches, its open promises whole, the
/// person's words of the last day and the board, then the catch-up's
/// budget.
#[test]
fn a_fresh_opening_s_own_blocks_stay_small_however_full_their_sources() {
    use workforce_common::session::estimate_tokens;
    let c = Uuid::new_v4();
    let now = Utc::now();
    let items = a_full_work_list(c, now);
    let words = a_day_of_words(c, now);
    let watches = all_watches_given();
    let promises = all_promises_given();
    let own = own_again(&words, None, chrono_tz::UTC).unwrap().text;
    let blocks = [
        crate::boss::work::regiven(&items),
        watches.clone(),
        promises.clone(),
        own.clone(),
        "b".repeat(crate::boss::board::BOARD_CHARS),
        "c".repeat(crate::agent_turn::BOSS_CATCH_UP),
    ];
    let tokens: u32 = blocks.iter().map(|b| estimate_tokens(b)).sum();
    assert!(tokens <= 12_000, "{tokens} tokens");
    assert!(
        watches.ends_with("41 more open: crew.watch with action list lists them all."),
        "{watches}"
    );
    assert!(own.contains("word 39."), "the newest of the person's words");
    assert!(blocks[0].contains("not shown: crew.work list reads them."));
}

/// A day of the person's words as they write them: a few lines each, and
/// one long spec among the newest, past what their own block gives whole.
fn a_day_of_everyday_words(c: Uuid, now: DateTime<Utc>) -> Vec<Notice> {
    (0..40)
        .map(|n| {
            let said = match n {
                37 => "here is the whole spec for the export, every column of it ".repeat(80),
                _ => "please ship the export first, then the PRs ".repeat(7),
            };
            noticed(
                c,
                n,
                NoticeKind::Person,
                format!("{said}word {n}."),
                now - chrono::Duration::minutes(60 - n),
            )
        })
        .collect()
}

/// Each part of a fresh opening of main, the person's words of the last
/// day `words`, from fixtures with every source full: its system prompt,
/// the person's preferences, its turn's context with each part that can
/// grow at its hold, the Desk work digest at its cap, its channel's own
/// words, what it is owed again, its catch-up on a compacted conversation
/// whose rows are as a real main's are, and a round of notices. The parts
/// bounded where they are built and empty here are left out: lessons,
/// training, self-learned knowledge, deep expertise and other sessions.
#[cfg(feature = "postgres")]
async fn a_fresh_opening_of_main(
    words: fn(Uuid, DateTime<Utc>) -> Vec<Notice>,
) -> Vec<(&'static str, String)> {
    use crate::turn_loop::held;
    use workforce_common::channels::desk::DeskMark;
    use workforce_common::rich::RichFeatures;
    use workforce_common::session::{Session, BOSS_KEY};
    use workforce_memory::types::{Memory, MemoryLayer};

    let tmp = tempfile::tempdir().unwrap();
    let service = crate::serve::testing::plain_service(tmp.path()).await;
    std::fs::write(
        service.workspace.join("config.toml"),
        "[rich]\ntables = true\ncharts = true\nforms = true\nmaps = true\ndiagrams = true\nimages = true\nlearning = true\n",
    )
    .unwrap();
    service.reload_config().await.unwrap();
    crate::boss::tools::NAMES.into_iter().for_each(|name| {
        service
            .tools
            .register(crate::turn_loop::tools::tests::named(name))
    });
    let mut main = Session::new(
        workforce_common::channels::DESK_CHANNEL,
        "person",
        service.agent_id.as_str(),
    );
    let c = Uuid::new_v4();
    let now = Utc::now();
    let words = words(c, now);
    main.id = c.to_string();
    main.metadata_object_mut()
        .insert(BOSS_KEY.into(), json!({}));
    main.set_rendered_rich(RichFeatures::ALL);
    main.add_system_message(&format!(
        "[Compaction Summary — earlier conversation condensed]\n\n{}",
        "What was decided, what is open and what the person asked for. ".repeat(100)
    ));
    for (n, said) in words.iter().enumerate() {
        main.add_user_message(&said.notice.text, None);
        if let Some(row) = main.messages.last_mut() {
            row.desk = Some(DeskMark {
                noticed: true,
                ..DeskMark::default()
            });
        }
        let given = std::slice::from_ref(said);
        let (round, laid) = crate::boss::inbox::laid_out(None, given, chrono_tz::UTC);
        let turn = BossTurn::new(format!("t{n}"), given);
        turn.lays_out(None, laid);
        main = crate::boss::hands::within_boss_turn(Some(turn), async move {
            let row = main.add_user_message(&round, None);
            crate::boss::closing::mark_round(&mut main, &row, None);
            main
        })
        .await;
        main.add_assistant_message(
            &format!(
                "Reply {n}: {}",
                "I checked the export's branch and its CI, and the session on it is still at work. "
                    .repeat(6)
            ),
            1,
        );
    }
    main.add_user_message("Where is the export now?", None);
    service.sessions.save(&main).unwrap();
    let opened = crate::turn_loop::build_enhanced_prompt_with_context(
        &service,
        Some(&main.id),
        Some("person"),
        true,
        Some("Where is the export now?"),
        None,
        crate::serve::PromptPrivacy::Private,
        false,
        crate::turn_loop::tools::PromptSurface::Full,
    )
    .await;

    let agent = workforce_core::types::AgentId::new("boss");
    let preferences: Vec<Memory> = (0..30)
        .map(|n| {
            Memory::new(
                format!(
                    "Preference {n}: {}",
                    "keep the person told of what you do ".repeat(13)
                ),
                MemoryLayer::Semantic,
                agent.clone(),
            )
        })
        .collect();
    let recalled: Vec<String> = (0..8)
        .map(|n| {
            format!(
                "- (2 days ago) {}",
                held::head(
                    &format!("memory {n}: {}", "m".repeat(3_000)),
                    held::MEMORY_SHOWN
                )
            )
        })
        .collect();
    let day = held::newest(
        &"- a note of the day\n".repeat(400),
        held::DAY_SHOWN,
        held::DAY_MORE,
    );
    let digest: String = "- a session of the person's: at work on the export, waiting on CI\n"
        .repeat(200)
        .chars()
        .take(crate::desk_knows::tools::DIGEST_CHARS)
        .collect();
    let desk_work = crate::desk_knows::tools::block(&format!("{digest}…"));

    let items = a_full_work_list(c, now);
    let watches = all_watches_given();
    let promises = all_promises_given();
    let own = own_again(&words, None, chrono_tz::UTC).unwrap();
    let crew_said = "the session finished its step and waits for the next one. ".repeat(7);
    let batch: Vec<Notice> =
        std::iter::once((NoticeKind::Person, "Where is the export now?".to_string()))
            .chain((0..4).map(|_| (NoticeKind::TurnEnd, crew_said.clone())))
            .enumerate()
            .map(|(n, (kind, text))| noticed(c, 100 + n as i64, kind, text, now))
            .collect();
    let caught_up = crate::agent_turn::catch_up(
        &service.sessions.get(&main.id).unwrap().unwrap(),
        None,
        None,
        &own.words,
    )
    .unwrap();
    let oversight = workforce_common::oversight::Oversight {
        level: workforce_common::oversight::Level::Full,
        ..Default::default()
    };

    vec![
        ("system", opened.stable),
        (
            "preferences",
            crate::preferences::format_preferences_for_prompt(
                &preferences,
                crate::turn_loop::BOSS_PREFERENCES,
            ),
        ),
        ("context", opened.turn_context),
        (
            "memories",
            format!("{}{}", recalled.join("\n"), held::MEMORY_MORE),
        ),
        ("daily_notes", [day.clone(), day].concat()),
        ("desk_work", desk_work),
        ("crew", "k".repeat(crate::desk_crew::context::CAP_CHARS)),
        ("channel", crate::boss::prompt::system(&oversight)),
        ("work", crate::boss::work::regiven(&items)),
        ("watches", watches),
        ("promises", promises),
        ("own_words", own.text),
        ("board", "b".repeat(crate::boss::board::BOARD_CHARS)),
        ("catch_up", caught_up),
        (
            "round",
            crate::boss::inbox::laid_out(None, &batch, chrono_tz::UTC).0,
        ),
    ]
}

/// A fresh opening of main with every source full, beside the tool names
/// its engine defers, on an everyday day and on the worst case, where
/// every message is past what their own block gives whole: about 33,300
/// and 32,400 tokens. The person's words are given once, and what that
/// frees of the catch-up's budget goes to more of Desk's replies. Desk's
/// newest reply, its promises and where the rest is read stay.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn a_fresh_opening_of_main_is_held_beside_its_tool_names() {
    use workforce_common::session::estimate_tokens;
    let sized = |parts: &[(&'static str, String)]| {
        let each: Vec<(&'static str, u32)> = parts
            .iter()
            .map(|(name, text)| (*name, estimate_tokens(text)))
            .collect();
        (each.iter().map(|(_, t)| t).sum::<u32>(), each)
    };
    let everyday = a_fresh_opening_of_main(a_day_of_everyday_words).await;
    let worst = a_fresh_opening_of_main(a_day_of_words).await;
    let ((tokens, each), (at_worst, worst_each)) = (sized(&everyday), sized(&worst));
    assert!(
        tokens < 33_500 && at_worst < 33_000,
        "{tokens} tokens: {each:?}; at worst {at_worst}: {worst_each:?}"
    );
    let part = |parts: &[(&str, String)], name: &str| {
        parts
            .iter()
            .find(|(n, _)| *n == name)
            .map(|(_, text)| text.clone())
            .unwrap()
    };
    let (caught_up, own) = (part(&everyday, "catch_up"), part(&everyday, "own_words"));
    let said = |n: i64| {
        everyday
            .iter()
            .map(|(_, text)| text.matches(&format!("word {n}.")).count())
            .sum::<usize>()
    };
    assert_eq!(said(39), 1, "the person's newest words, once");
    assert!(
        (0..40).filter(|n| *n != 37).all(|n| said(n) <= 1),
        "{caught_up}"
    );
    assert!(
        caught_up.contains("given whole again with what the person said to you in the last day"),
        "{caught_up}"
    );
    assert!(
        own.contains(&format!("(its last {OWN_AGAIN_EACH} of"))
            && caught_up.contains("word 37.")
            && caught_up.contains("here is the whole spec for the export"),
        "the words their block cuts to their end keep their start in the catch-up: {caught_up}"
    );
    let replies = |text: &str| {
        (0..40)
            .filter(|n| text.contains(&format!("Reply {n}: ")))
            .collect::<Vec<_>>()
    };
    let shown = replies(&caught_up);
    assert!(
        shown.last() == Some(&39) && shown.windows(2).all(|w| w[1] == w[0] + 1),
        "Desk's replies, the newest back, none left out: {shown:?}"
    );
    assert!(
        shown.len() > replies(&part(&worst, "catch_up")).len(),
        "the words given once leave the catch-up's budget to more of them"
    );
    assert!(
        caught_up.contains("What was decided") && caught_up.contains("limit up to 100"),
        "{caught_up}"
    );
    assert!(
        part(&everyday, "system").contains(crate::turn_loop::held::RICH_GUIDES[0].1)
            && !part(&everyday, "system").contains("```wf-"),
        "the rich blocks are read on demand"
    );
    assert_eq!(
        part(&everyday, "promises").lines().count(),
        crate::notices::promises::MAX_WAITING,
        "every promise whole"
    );
    assert!(part(&everyday, "watches").ends_with("lists them all."));
    assert!(part(&everyday, "round").contains("Where is the export now?"));
    assert!(part(&worst, "own_words").contains("word 39."));
    assert!(part(&worst, "catch_up").contains("Reply 39: "));
}

#[test]
fn watches_given_again_are_held_to_their_budget_and_say_where_the_rest_are() {
    let lines = |n: usize| -> Vec<String> { (0..n).map(|i| format!("- line {i}")).collect() };
    assert_eq!(within(lines(2), "more"), "- line 0\n- line 1");
    assert_eq!(within(Vec::new(), "more"), "");
    let held = within(
        vec!["x".repeat(WATCHES_AGAIN), "y".into()],
        "more: read them",
    );
    assert_eq!(
        held, "2 more: read them.",
        "what follows a line past the budget is counted too"
    );
}

#[tokio::test]
async fn the_newest_open_watches_are_given_again_and_the_rest_counted() {
    let store = MemoryBossStore::default();
    let c = conversation(&store).await;
    let now = Utc::now();
    let watches: Vec<crate::boss::store::Watch> = (0..30)
        .map(|n| crate::boss::store::Watch {
            created_at: now + chrono::Duration::seconds(n),
            note: "w".repeat(NOTE_SHOWN),
            ..crate::boss::tests::pr_watch(c.id, n, Uuid::new_v4(), Uuid::new_v4())
        })
        .collect();
    for w in &watches {
        store
            .open_watch(w, crate::boss::watch::MAX_OPEN)
            .await
            .unwrap();
    }
    let owed = owed_again(&store, &c, None, chrono_tz::UTC)
        .await
        .unwrap()
        .text;
    let at = |w: &crate::boss::store::Watch| owed.find(&w.id.to_string());
    assert!(
        matches!((at(&watches[29]), at(&watches[28])), (Some(newest), Some(next)) if newest < next),
        "the newest first: {owed}"
    );
    assert!(at(&watches[0]).is_none(), "the oldest are counted");
    assert!(
        owed.contains("more open: crew.watch with action list lists them all."),
        "{owed}"
    );
}

/// DW-1302: a turn that replied, whose settle the store failed, is
/// settled on a later try: the person's words are never answered twice.
#[tokio::test]
async fn a_settle_failing_after_a_reply_lands_later_and_the_words_are_not_given_again() {
    let memory = Arc::new(MemoryBossStore::default());
    let store = Arc::clone(&memory) as Arc<dyn BossStore>;
    let fake = Fake::new(&Fleet::default(), true, []);
    let r = runner(&store, &fake);
    let c = conversation(store.as_ref()).await;
    person(store.as_ref(), &c, UNSAID, "how is it going?").await;
    memory.fail_settles(1);
    r.woken(c.id).await.unwrap();
    assert!(store.pending(c.id, 10).await.unwrap().is_empty());

    r.swept(Duration::ZERO).await.unwrap();
    r.woken(c.id).await.unwrap();
    assert_eq!(fake.inputs().len(), 1, "{:?}", fake.inputs());
}

/// DW-1302: a turn that ends before it runs is timed too, step by step
/// from its claim, as one that runs is.
#[tokio::test]
async fn a_turn_ending_before_it_runs_is_timed_from_its_claim() {
    let (lines, _logging, _others) = crate::log_testing::Lines::capture();
    let store: Arc<dyn BossStore> = Arc::new(MemoryBossStore::default());
    let fake = Fake::new(&Fleet::default(), true, []);
    *fake.unshowable.lock() = true;
    let r = runner(&store, &fake);
    let c = conversation(store.as_ref()).await;
    notice(store.as_ref(), &c, "Ticket 1 finished.").await;
    r.woken(c.id).await.unwrap();
    assert!(fake.inputs().is_empty());

    let timed = lines.at("INFO", "a boss turn ended");
    let line = timed.first().expect("the turn was timed");
    assert!(line.contains("unshown"), "{line}");
    let steps = [
        "read=",
        "claimed=",
        "released=",
        "weighed=",
        "pending=",
        "given=",
    ];
    let at = |step: &str| line.find(step).unwrap_or_else(|| panic!("{step}: {line}"));
    assert!(steps.windows(2).all(|w| at(w[0]) < at(w[1])), "{line}");
    assert!(!line.contains("shown="), "{line}");
}

/// DW-1302: a settling write is tried again only while the store is away
/// for a moment; one the store refuses fails at once.
#[tokio::test]
async fn only_a_write_the_store_was_away_for_is_tried_again() {
    let store: Arc<dyn BossStore> = Arc::new(MemoryBossStore::default());
    let r = runner(&store, &Fake::new(&Fleet::default(), true, []));
    let until = tokio::time::Instant::now() + Duration::from_secs(5);
    let tries = std::sync::atomic::AtomicUsize::new(0);
    let tried = &|| tries.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;

    let refused = r
        .landed(until, "refused", move || async move {
            tried();
            Err::<(), _>(eyre::eyre!("violates a check"))
        })
        .await;
    assert!(refused.is_err());
    assert_eq!(tries.swap(0, std::sync::atomic::Ordering::SeqCst), 1);

    let landed = r
        .landed(until, "away", move || async move {
            match tried() {
                1 | 2 => Err(workforce_postgres::PostgresError::Starved("no slot".into()).into()),
                n => Ok(n),
            }
        })
        .await;
    assert_eq!(landed.unwrap(), 3);
}

/// DW-1302: a store away for longer than a turn's settling deadline is
/// given up on by it, not tried for ever.
#[tokio::test]
async fn a_write_the_store_stays_away_for_is_given_up_at_the_deadline() {
    let store: Arc<dyn BossStore> = Arc::new(MemoryBossStore::default());
    let r = runner(&store, &Fake::new(&Fleet::default(), true, []));
    let began = tokio::time::Instant::now();
    let away = r
        .landed(began + Duration::from_millis(600), "away", || async {
            Err::<(), _>(workforce_postgres::PostgresError::Starved("no slot".into()).into())
        })
        .await;
    assert!(away.is_err());
    assert!(
        began.elapsed() < Duration::from_secs(2),
        "{:?}",
        began.elapsed()
    );
}

/// DW-1302: the run that answers what a turn left unanswered has its own
/// time to settle from its end, however long the turn's own settling took.
#[tokio::test(start_paused = true)]
async fn the_answering_run_s_settling_has_its_own_time() {
    let memory = Arc::new(MemoryBossStore::default());
    let store = Arc::clone(&memory) as Arc<dyn BossStore>;
    let fake = Fake::new(&Fleet::default(), true, [Turn::Unsaid, Turn::Kept]);
    let r = runner(&store, &fake);
    let c = conversation(store.as_ref()).await;
    person(store.as_ref(), &c, UNSAID, "how is it going?").await;
    fake.hold();
    let task = begun(&r, &fake, &c).await;

    // Twenty-four failures take the turn's settle some nine minutes of its
    // ten; eight more take the answering run's a minute, past what the
    // turn's own time leaves it.
    memory.fail_settles(24);
    let answering = fake.began.notified();
    fake.open();
    tokio::time::sleep(Duration::from_secs(1)).await;
    fake.hold();
    answering.await;
    memory.fail_settles(8);
    fake.open();
    task.await.unwrap();

    assert_eq!(fake.inputs().len(), 2, "{:?}", fake.inputs());
    assert!(store.pending(c.id, 10).await.unwrap().is_empty());
}

/// DW-1311: an ask whose word fails on its way, while the store answers,
/// holds up none after it.
#[tokio::test(flavor = "multi_thread")]
async fn a_given_up_ask_that_cant_be_told_holds_up_none_after_it() {
    let store: Arc<dyn BossStore> = Arc::new(MemoryBossStore::default());
    let fake = Fake::new(&Fleet::default(), true, []);
    let (c, id) = given_up_untold(&store, &fake, "dm:m1").await;
    let r = runner(&store, &fake);
    let ask = store.item(id).await.unwrap().unwrap();
    *fake.tries.lock() = 0;
    *fake.cut_saying.lock() = true;
    assert_eq!(r.give_up(&c, Ok(vec![ask; 2])).await, 0, "none is skipped");
    assert_eq!(*fake.tries.lock(), 2, "each is tried");
    the_persons(store.as_ref(), id).await;
    assert_eq!(stalls_said(&fake), 1);
}

/// DW-1311: a statement of the store's that hangs, as one does on a lock
/// that is never let go, fails in time, and the conversation goes on.
#[cfg(feature = "postgres")]
mod hangs {
    use workforce_postgres::test_support::with_test_database;
    use workforce_postgres::{PostgresConfig, PostgresPool};

    use super::*;
    use crate::boss::store::postgres::PostgresBossStore;

    /// How long a statement of the store's may take here.
    const LIMIT: Duration = Duration::from_secs(1);
    /// By when a conversation whose store hangs is let go, on a slow
    /// machine too: far sooner than never.
    const FREED: Duration = Duration::from_secs(15);

    /// The store, each statement held to [`LIMIT`], and a pool of its
    /// database's to hang it with.
    async fn opened(config: &PostgresConfig) -> (Arc<dyn BossStore>, PostgresPool) {
        let pool = PostgresBossStore::build_pool_within(config, LIMIT).unwrap();
        let store = PostgresBossStore::with_pool(pool).await.unwrap();
        let other = PostgresPool::from_config(config).unwrap();
        (Arc::new(store), other)
    }

    /// Every statement on `table` hangs until this is dropped.
    async fn hung(other: &PostgresPool, table: &str) -> workforce_postgres::HeldTransaction {
        let conn = other.get().await.unwrap();
        let lock = format!("BEGIN; LOCK TABLE boss.{table} IN ACCESS EXCLUSIVE MODE");
        workforce_postgres::HeldTransaction::begin(conn, &lock)
            .await
            .unwrap()
    }

    /// The statement that has waited longest on a table [`hung`], once it is
    /// one that `is` so: its process, and when it began.
    async fn waiting(
        other: &PostgresPool,
        is: impl Fn(&Option<(i32, String)>) -> bool,
    ) -> Option<(i32, String)> {
        let conn = other.get().await.unwrap();
        let longest = "SELECT pid, query_start::text FROM pg_stat_activity \
             WHERE datname = current_database() AND wait_event_type = 'Lock' \
             ORDER BY query_start LIMIT 1";
        tokio::time::timeout(FREED, async {
            loop {
                let row = conn.query_opt(longest, &[]).await.unwrap();
                let found = row.map(|r| (r.get(0), r.get(1)));
                if is(&found) {
                    return found;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("it comes to wait so")
    }

    /// What `woken`, running, comes to, which it must by [`FREED`].
    async fn freed(woken: tokio::task::JoinHandle<Result<()>>) -> Result<()> {
        tokio::time::timeout(FREED, woken)
            .await
            .expect("the conversation is let go")
            .unwrap()
    }

    fn woken(r: &Arc<Runner>, id: Uuid) -> tokio::task::JoinHandle<Result<()>> {
        let r = Arc::clone(r);
        tokio::spawn(async move { r.woken(id).await })
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_store_hanging_before_a_turn_lets_the_conversation_go_for_its_next() {
        with_test_database(|config| async move {
            let (store, other) = opened(&config).await;
            for table in ["conversations", "inbox"] {
                let fleet = Fleet::default();
                let fake = Fake::new(&fleet, true, []);
                let r = runner(&store, &fake);
                let c = conversation(store.as_ref()).await;
                notice(store.as_ref(), &c, "Ticket 1 finished.").await;

                let hang = hung(&other, table).await;
                let e = freed(woken(&r, c.id)).await.expect_err(table);
                assert!(workforce_postgres::passes(&e), "{table}: {e:#}");
                assert!(r.running.lock().is_empty(), "{table}");
                assert!(fleet.lock().is_empty(), "{table}");
                assert!(fake.inputs().is_empty(), "{table}");

                hang.rollback().await.unwrap();
                r.swept(Duration::ZERO).await.unwrap();
                until(|| async { fake.inputs().len() == 1 }).await;
                until(|| async { fleet.lock().is_empty() }).await;
            }
        })
        .await;
    }

    /// A kept turn hangs as it writes that its context is known, one that
    /// stalled as its conversation is read again.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_store_hanging_after_a_turn_lets_the_conversation_go_for_its_next() {
        with_test_database(|config| async move {
            let (store, other) = opened(&config).await;
            for (ends, given_again) in [(Turn::Kept, false), (Turn::Stalled, true)] {
                let fleet = Fleet::default();
                let fake = Fake::new(&fleet, true, [ends]);
                let r = runner(&store, &fake);
                let c = conversation(store.as_ref()).await;
                notice(store.as_ref(), &c, "Ticket 1 finished.").await;
                fake.hold();
                let began = fake.began.notified();
                let turn = woken(&r, c.id);
                began.await;

                let hang = hung(&other, "conversations").await;
                fake.open();
                let e = freed(turn).await.expect_err("the store hung");
                assert!(workforce_postgres::passes(&e), "{e:#}");
                assert!(r.running.lock().is_empty() && fleet.lock().is_empty());

                hang.rollback().await.unwrap();
                notice(store.as_ref(), &c, "Ticket 2 finished.").await;
                r.swept(Duration::ZERO).await.unwrap();
                until(|| async { fake.inputs().len() == 2 }).await;
                let next = fake.inputs().remove(1);
                assert!(next.contains("Ticket 2 finished."), "{next}");
                assert_eq!(next.contains("Ticket 1 finished."), given_again, "{next}");
                until(|| async { fleet.lock().is_empty() }).await;
            }
        })
        .await;
    }

    /// What settles a turn is tried again past the statement that hung.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_settle_that_hangs_lands_once_the_store_answers() {
        with_test_database(|config| async move {
            let (store, other) = opened(&config).await;
            let fake = Fake::new(&Fleet::default(), true, []);
            let r = runner(&store, &fake);
            let c = conversation(store.as_ref()).await;
            notice(store.as_ref(), &c, "Ticket 1 finished.").await;
            fake.hold();
            let began = fake.began.notified();
            let turn = woken(&r, c.id);
            began.await;

            let hang = hung(&other, "inbox").await;
            fake.open();
            // The table is locked still, so a try that waits no more failed.
            let first = waiting(&other, Option::is_some).await;
            waiting(&other, |now| *now != first).await;
            assert!(!turn.is_finished(), "it is tried again");
            hang.rollback().await.unwrap();
            freed(turn).await.unwrap();
            assert!(store.pending(c.id, 10).await.unwrap().is_empty());
            assert_eq!(fake.inputs().len(), 1);
        })
        .await;
    }

    /// Nobody is told while it can't be read whether their words wait, and
    /// the asks after the first don't each wait on the store.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_store_hanging_before_a_given_up_ask_is_told_leaves_it_the_bosss() {
        with_test_database(|config| async move {
            let (store, other) = opened(&config).await;
            let fake = Fake::new(&Fleet::default(), true, []);
            let (c, id) = given_up_untold(&store, &fake, "dm:m1").await;
            let r = runner(&store, &fake);
            let ask = store.item(id).await.unwrap().unwrap();

            let hang = hung(&other, "inbox").await;
            let skipped = tokio::time::timeout(FREED, r.give_up(&c, Ok(vec![ask; 10])))
                .await
                .expect("it gives up on the store");
            assert_eq!(skipped, 9, "one is tried");
            untold(store.as_ref(), &fake, id, "the store hangs").await;

            hang.rollback().await.unwrap();
            r.swept(Duration::ZERO).await.unwrap();
            the_persons(store.as_ref(), id).await;
            assert_eq!(stalls_said(&fake), 1);
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_store_hanging_once_a_given_up_ask_is_told_tells_the_person_once() {
        with_test_database(|config| async move {
            let (store, other) = opened(&config).await;
            // What reads whether their words wait, and what leaves it theirs.
            for table in ["inbox", "work_items"] {
                let fleet = Fleet::default();
                let fake = Fake::new(&fleet, true, []);
                let (c, id) = given_up_untold(&store, &fake, "dm:m1").await;
                let r = runner(&store, &fake);
                *fake.holds_saying.lock() = true;
                let telling = woken(&r, c.id);
                tokio::time::timeout(FREED, fake.saying.notified())
                    .await
                    .expect("it tells the person");

                let hang = hung(&other, table).await;
                *fake.holds_saying.lock() = false;
                fake.say_gate.notify_one();
                let _ = freed(telling).await;
                assert!(r.running.lock().is_empty(), "{table}");
                hang.rollback().await.unwrap();
                let ask = store.item(id).await.unwrap().unwrap();
                assert_eq!(
                    (stalls_said(&fake), ask.state, ask.holder),
                    (1, ItemState::Open, Holder::Boss),
                    "{table}: told, and not left to them yet"
                );

                r.swept(Duration::ZERO).await.unwrap();
                the_persons(store.as_ref(), id).await;
                assert_eq!(stalls_said(&fake), 1, "{table}: told once");
                until(|| async { fleet.lock().is_empty() }).await;
            }
        })
        .await;
    }

    /// What a turn reads its open promises with answers in time, with none,
    /// while they can't be read, and with them again once they can.
    #[tokio::test(flavor = "multi_thread")]
    async fn promised_gives_none_while_the_notices_store_hangs_and_them_all_after() {
        use crate::notices::postgres::PostgresNotices;
        use crate::notices::{promises::Condition, Limits, Made, NewPromise, NoticeStore};

        with_test_database(|config| async move {
            let pool = PostgresNotices::build_pool_within(&config, LIMIT).unwrap();
            let notices = PostgresNotices::with_pool(pool).await.unwrap();
            let other = PostgresPool::from_config(&config).unwrap();
            let c = conversation(&MemoryBossStore::default()).await;
            let made = notices
                .make(
                    &NewPromise {
                        owner: c.key.person.clone(),
                        agent_id: c.key.agent.clone(),
                        title: "All merged".into(),
                        body: "on main".into(),
                        open: None,
                        importance: workforce_core::desk::Importance::Normal,
                        condition: Condition::Prs {
                            repo: "acme/web".into(),
                            numbers: vec![412],
                        },
                        target: None,
                        at: Utc::now(),
                        expires_at: Utc::now() + chrono::TimeDelta::hours(1),
                    },
                    1,
                    Limits {
                        per_hour: 1,
                        important_per_hour: 1,
                    },
                )
                .await
                .unwrap();
            assert!(matches!(made, Made::New(_)));
            let given = || {
                let asked = promised(Some(&notices as &dyn NoticeStore), &c, chrono_tz::UTC);
                tokio::time::timeout(FREED, asked)
            };

            let conn = other.get().await.unwrap();
            let lock = "BEGIN; LOCK TABLE notices.promises IN ACCESS EXCLUSIVE MODE";
            let hang = workforce_postgres::HeldTransaction::begin(conn, lock)
                .await
                .unwrap();
            assert_eq!(given().await.expect("it answers in time"), None);

            hang.rollback().await.unwrap();
            let again = given().await.unwrap().flatten().expect("it waits still");
            assert!(again.contains("All merged"), "{again}");
        })
        .await;
    }

    /// The store as the hub opens it, and as the identity lifecycle does.
    #[tokio::test]
    async fn the_boss_store_limits_its_statements_but_not_the_identity_lifecycles() {
        with_test_database(|config| async move {
            let limit = async |pool: &PostgresPool| {
                let conn = pool.get().await.unwrap();
                let row = conn.query_one("SHOW statement_timeout", &[]).await.unwrap();
                row.get::<_, String>(0)
            };
            let store = PostgresBossStore::new(&config).await.unwrap();
            assert_eq!(limit(store.pool()).await, "30s");
            let kept = PostgresBossStore::existing(&config).await.unwrap();
            assert_eq!(limit(kept.expect("it is there").pool()).await, "0");
        })
        .await;
    }

    /// The hub's own way of saying a word once, on the session store it is
    /// posted in: cut off before the word is there or after, it is said
    /// once in all.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_word_said_once_is_there_once_however_the_session_store_hangs() {
        use workforce_common::channels::desk::DeliveryKind;
        use workforce_common::session::SessionStore;
        use workforce_common::session_postgres::{run_session_migrations, PostgresSessionStore};

        with_test_database(|config| async move {
            let pool = PostgresSessionStore::build_pool_within(&config, LIMIT).unwrap();
            run_session_migrations(&pool).await.unwrap();
            let sessions = PostgresSessionStore::with_shared_pool(pool, "desk");
            let other = PostgresPool::from_config(&config).unwrap();
            let store = MemoryBossStore::default();
            let c = conversation(&store).await;
            let word = Word {
                text: "I've stopped, and it waits on you.".into(),
                thread: None,
                saying: Saying::Answer,
                event: "stuck:1".into(),
            };
            let to = crate::boss::person::told_target(None);
            // Says it, failing once it is posted when `cut`.
            let say = async |cut: bool| {
                deliver::deliver_once(
                    &store,
                    &c,
                    &Cadence::default(),
                    chrono_tz::UTC,
                    &word,
                    |row| {
                        crate::desk_crew::conversing::cards::has_row(
                            sessions.as_ref(),
                            &to.channel,
                            &c.key.person,
                            row,
                        )
                    },
                    async |stamp, row: Uuid| {
                        let outbox = crate::desk_surface::Outbox {
                            agent_id: "desk",
                            sessions: sessions.as_ref(),
                        };
                        let delivery =
                            crate::desk_surface::Delivery::text(DeliveryKind::Notice, &word.text)
                                .stamped(stamp);
                        crate::desk_surface::deliver_as(
                            outbox,
                            &c.key.person,
                            &to,
                            delivery,
                            row.to_string(),
                        )
                        .await?;
                        eyre::ensure!(!cut, "cut off once it was posted");
                        Ok(())
                    },
                )
                .await
            };
            let there = || {
                let dm = sessions.find(&to.channel, &c.key.person).unwrap();
                dm.and_then(|dm| sessions.get(&dm.id).unwrap())
                    .map_or(0, |dm| dm.messages.len())
            };
            let conn = other.get().await.unwrap();
            let lock = "BEGIN; LOCK TABLE sessions.sessions IN ACCESS EXCLUSIVE MODE";
            let hang = workforce_postgres::HeldTransaction::begin(conn, lock)
                .await
                .unwrap();
            // Let go in the end whatever comes, as the session store's calls
            // hold their thread and no timeout here could end one.
            let (seen, mut over) = tokio::sync::oneshot::channel::<()>();
            let hanging = tokio::spawn(async move {
                let _ = tokio::time::timeout(FREED, &mut over).await;
                hang.rollback().await.unwrap();
            });
            let e = say(false).await.expect_err("the session store hangs");
            assert!(workforce_postgres::passes(&e), "{e:#}");
            seen.send(()).expect("it hangs still");
            hanging.await.unwrap();
            assert_eq!(there(), 0);

            let e = say(true).await.expect_err("cut off after it was posted");
            assert!(e.to_string().contains("once it was posted"), "{e:#}");
            assert_eq!(there(), 1);
            say(false).await.unwrap();
            assert_eq!(there(), 1, "said once");
        })
        .await;
    }

    /// The notices store as the hub opens it.
    #[tokio::test]
    async fn the_notices_store_limits_its_statements() {
        with_test_database(|config| async move {
            let pool = crate::notices::postgres::PostgresNotices::build_pool(&config).unwrap();
            let conn = pool.get().await.unwrap();
            let row = conn.query_one("SHOW statement_timeout", &[]).await.unwrap();
            assert_eq!(row.get::<_, &str>(0), "30s");
        })
        .await;
    }

    /// The other stores a boss's turn waits on, as the hub opens them.
    #[tokio::test]
    async fn the_session_and_desk_stores_limit_their_statements() {
        use workforce_common::session_postgres::PostgresSessionStore;
        with_test_database(|config| async move {
            for (pool, limit) in [
                (PostgresSessionStore::build_serving_pool(&config), "2min"),
                (workforce_desk::store::build_pool(&config), "2min"),
            ] {
                let conn = pool.unwrap().get().await.unwrap();
                let row = conn.query_one("SHOW statement_timeout", &[]).await.unwrap();
                assert_eq!(row.get::<_, &str>(0), limit);
            }
        })
        .await;
    }
}
