//! How a boss conversation's turn ends toward the person (DW-868, DW-954).
//! A word it tells them with `crew.tell_person`, a reaction that is the
//! whole answer, and the reply of a turn that heard their words
//! ([`super::reply`]) reach them, kept on their asks as its reply there
//! ([`super::work::asks::replied`]). Every other word of its turn, between
//! its calls or closing one that heard none of theirs, is a working note.
//! A turn that heard the person and left an ask of theirs with no reply
//! since they asked it left them unanswered, which its runner sees to; a
//! turn cut off keeps what it said between its calls as its notes, for the
//! turn given its notices again to see.
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, OnceLock};

use chrono::{DateTime, Utc};
use parking_lot::Mutex;
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;
use workforce_agent::origins::TurnOrigins;
use workforce_agent::runner::{ProgressEvent, RunResult, StreamDiscardReason, ToolInvocation};
use workforce_agent::security::monitor::keeps_its_own;
use workforce_common::channels::desk::{DeskMark, Weight};
use workforce_common::marks::Marks;
use workforce_common::session::{
    estimate_tokens, MessageRole, Session, SessionMessage, SessionStore, WordsAt,
};
use workforce_core::origin::MessageOrigin;

use super::liveness::Liveness;
use super::store::{BossStore, Conversation, NewNotice, Notice, NoticeKind, WorkItem};
use super::work::{asks, waits};
use crate::desk_crew::conversing::{route, Call};
use crate::hub_core::live_turns::{Heard as LiveHeard, HeardLog};
use crate::live_turns::{Beat, Handover};
use crate::quick_reply::only_thanks;
use crate::serve::TurnSteps;

/// A turn of a boss's conversation: its id, and the person's words it was
/// given, at its start or in a follow-up it took.
#[derive(Debug)]
pub(crate) struct BossTurn {
    id: String,
    /// When it began, by the store's clock once it is told
    /// ([`Self::began_at`]).
    begun: Mutex<DateTime<Utc>>,
    /// The turn it was given to answer the person's words of, which that
    /// one left unanswered, and the keys of those words.
    answers_for: Option<(String, Vec<String>)>,
    /// The keys of the person's words it was given, each with the external
    /// id of the follow-up that carried it, if one did.
    heard: Mutex<Vec<Heard>>,
    /// The thread of the person's DM their words it was given last were
    /// said in, where what it says of them goes.
    thread: Mutex<Option<String>>,
    /// When they said the words it was given last.
    heard_at: Mutex<Option<DateTime<Utc>>>,
    /// The phones whose words it was given.
    phones: Mutex<HashSet<Uuid>>,
    /// Where the person's words it was given came from.
    origins: Arc<TurnOrigins>,
    /// What the person says into its live turn, once it is live.
    log: OnceLock<HeardLog>,
    /// Whether it was given a notice that matters ([`super::dm::weight`]).
    given_important: AtomicBool,
    /// Whether it was given a helper's brief on the person's ask it helps
    /// with ([`super::inbox::briefs`]): their words are its to answer.
    briefed: AtomicBool,
    /// Whether an earlier turn was given that brief too.
    briefed_again: AtomicBool,
    /// Where it was given other notices beside the person's words: `None`
    /// for its start, else the external id of the follow-up that carried
    /// them ([`Self::mixed`]).
    beside: Mutex<Vec<Option<String>>>,
    /// The words it is saying between its calls, as they stream.
    saying: Mutex<String>,
    /// The words it said between its calls, each run of them as it ended.
    said: Mutex<Vec<Said>>,
    /// How alive it is, from its progress.
    liveness: Mutex<Liveness>,
    /// Whether it was cut for stalling.
    stalled: AtomicBool,
    /// The tools it finished and those it still runs.
    steps: Mutex<TurnSteps>,
    /// When the person was first sent words of it: told, or a quick reply.
    first_words: Mutex<Option<DateTime<Utc>>>,
    /// When it last told the person something ([`TELLS`]).
    told: Mutex<Option<DateTime<Utc>>>,
    /// What its run last told the person of their words it left
    /// unanswered, without finishing them ([`Self::noted_told`]).
    told_them: Mutex<Option<String>>,
    /// The keys of the person's words its reply answers, told in another
    /// place than they said them ([`Self::noted_unheard`]).
    unheard: Mutex<Vec<String>>,
    /// When the person was last sent a quick reply, by where: a thread of
    /// their DM, or the DM itself (`None`).
    quick: Mutex<HashMap<Option<String>, DateTime<Utc>>>,
    /// When its run was set up and handed to its engine.
    set_up: OnceLock<DateTime<Utc>>,
    /// When its engine first called its model.
    first_call: OnceLock<DateTime<Utc>>,
    /// Each step its setting up reached, and when, until its first call.
    reached: Mutex<Marks>,
    /// How long, in bytes, the situation board its input carries is.
    board: Mutex<Option<usize>>,
    /// Where the person's words sit in its input at its start (`None`) and
    /// in each follow-up's, by its id.
    laid: Mutex<HashMap<Option<String>, Vec<WordsAt>>>,
    /// The person's words its input gives whole again, by their key, each
    /// with the time it is given under.
    regiven: Mutex<BTreeMap<String, String>>,
    /// The round it is in, from its progress.
    round: AtomicU32,
    /// The most rounds it runs, once its run is set up.
    most_rounds: OnceLock<u32>,
    /// How many turns in a row ran out of rounds before it, when all it was
    /// given is to go on from them.
    out_of_rounds: AtomicU32,
    /// What it heard and did of the work for the person's requests.
    work: Arc<Mutex<waits::TurnWork>>,
}

/// The person's words a turn was given, by their notice's key, and the
/// follow-up that carried them.
#[derive(Debug, Clone)]
struct Heard {
    dedupe: String,
    text: String,
    follow_up: Option<String>,
    spoken: bool,
    /// When they said it.
    at: DateTime<Utc>,
    /// When the turn took them in: at its start, or once a follow-up no
    /// longer waits untaken.
    taken: Option<DateTime<Utc>>,
    /// Whether an earlier turn was given them too.
    again: bool,
}

impl Heard {
    /// The thread of the person's DM they were said in, if any.
    fn thread(&self) -> Option<String> {
        super::person::thread_of(&self.dedupe)
    }

    /// Whether they are for a quick reply in `thread` of the person's DM, or
    /// the DM itself: said there, and more than thanks ([`only_thanks`]).
    fn quick_in(&self, thread: Option<&str>) -> bool {
        self.thread().as_deref() == thread && !only_thanks(&self.text)
    }
}

/// The boss's tools whose success reaches the person: only its words told
/// them, and a reaction that is the whole answer.
const TELLS: [&str; 2] = ["crew.tell_person", "crew.react"];

/// How many of a boss turn's progress events wait to be heard.
const HEARD_BUFFER: usize = 64;

/// A boss turn hearing its own progress on the way ([`BossTurn::hear`]),
/// in the turn's own task, so what it said is heard whole before a cut turn
/// keeps it.
pub(crate) struct Hearing(Option<mpsc::UnboundedSender<oneshot::Sender<()>>>);

impl Hearing {
    /// `progress`, heard on its way by the boss turn in scope, if any.
    pub(crate) fn tap(
        progress: mpsc::Sender<ProgressEvent>,
    ) -> (mpsc::Sender<ProgressEvent>, Self) {
        let Some(turn) = super::hands::boss_turn() else {
            return (progress, Self(None));
        };
        let (heard, mut events) = mpsc::channel(HEARD_BUFFER);
        let (asks, mut asked) = mpsc::unbounded_channel::<oneshot::Sender<()>>();
        tokio::spawn(async move {
            let mut onward = Some(progress);
            loop {
                tokio::select! {
                    biased;
                    event = events.recv() => {
                        let Some(event) = event else { return };
                        turn.hear(&event);
                        if let Some(to) = &onward {
                            if to.send(event).await.is_err() {
                                onward = None;
                            }
                        }
                    }
                    Some(caught_up) = asked.recv() => {
                        let _ = caught_up.send(());
                    }
                }
            }
        });
        (heard, Self(Some(asks)))
    }

    /// Once every event sent before now has been heard.
    pub(crate) async fn caught_up(&self) {
        if let Some(asks) = &self.0 {
            let (caught_up, heard) = oneshot::channel();
            if asks.send(caught_up).is_ok() {
                let _ = heard.await;
            }
        }
    }
}

/// A run of words a turn said between its calls, and when it ended.
#[derive(Debug, Clone)]
struct Said {
    text: String,
    at: DateTime<Utc>,
}

/// How a turn closed toward the person.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Closing {
    /// Every ask of the person's words it heard had a reply since they
    /// asked it, or it heard none.
    Answered,
    /// It heard the person and left these of their words, by their notice's
    /// key, with no reply since they asked.
    Unanswered(Vec<String>),
}

impl BossTurn {
    /// Turn `id`, begun on `given`.
    pub(crate) fn new(id: String, given: &[Notice]) -> Arc<Self> {
        let turn = Arc::new(Self::bare(id));
        turn.given(None, given);
        turn
    }

    fn bare(id: String) -> Self {
        Self {
            id,
            begun: Mutex::new(Utc::now()),
            answers_for: None,
            heard: Mutex::default(),
            thread: Mutex::default(),
            heard_at: Mutex::default(),
            phones: Mutex::default(),
            origins: Arc::default(),
            log: OnceLock::new(),
            given_important: AtomicBool::default(),
            briefed: AtomicBool::default(),
            briefed_again: AtomicBool::default(),
            beside: Mutex::default(),
            saying: Mutex::default(),
            said: Mutex::default(),
            liveness: Mutex::new(Liveness::new(Utc::now())),
            stalled: AtomicBool::default(),
            steps: Mutex::default(),
            first_words: Mutex::default(),
            told: Mutex::default(),
            told_them: Mutex::default(),
            unheard: Mutex::default(),
            quick: Mutex::default(),
            set_up: OnceLock::new(),
            first_call: OnceLock::new(),
            reached: Mutex::default(),
            board: Mutex::default(),
            laid: Mutex::default(),
            regiven: Mutex::default(),
            round: AtomicU32::default(),
            most_rounds: OnceLock::new(),
            out_of_rounds: AtomicU32::default(),
            work: Arc::default(),
        }
    }

    /// Turn `id`, given to answer the person's words keyed `owed` that
    /// `unanswered` heard and closed on without a reply to, where that one
    /// would have.
    pub(crate) fn answering_for(id: String, unanswered: &Self, owed: Vec<String>) -> Arc<Self> {
        Arc::new(Self {
            answers_for: Some((unanswered.id.clone(), owed)),
            thread: Mutex::new(unanswered.thread()),
            heard_at: Mutex::new(unanswered.heard_at()),
            phones: Mutex::new(unanswered.phones()),
            origins: TurnOrigins::of(unanswered.origins.so_far()),
            log: OnceLock::new(),
            given_important: AtomicBool::new(unanswered.given_important.load(Ordering::Relaxed)),
            briefed: AtomicBool::new(unanswered.briefed()),
            out_of_rounds: AtomicU32::new(unanswered.out_of_rounds.load(Ordering::Relaxed)),
            work: Arc::clone(&unanswered.work),
            ..Self::bare(id)
        })
    }

    pub(crate) fn id(&self) -> &str {
        &self.id
    }

    /// Notes that the person was sent a quick reply at `at`, in `thread` of
    /// their DM or the DM itself.
    pub(crate) fn replied_quickly(&self, thread: Option<String>, at: DateTime<Utc>) {
        self.first_words.lock().get_or_insert(at);
        self.quick.lock().insert(thread, at);
    }

    /// Where the person said the words it was given, each place once: a
    /// thread of their DM, or the DM itself (`None`).
    pub(crate) fn places(&self) -> Vec<Option<String>> {
        self.heard.lock().iter().fold(Vec::new(), |mut places, h| {
            let place = h.thread();
            if !places.contains(&place) {
                places.push(place);
            }
            places
        })
    }

    /// Notes `told`, what its run last told the person of their words it
    /// left unanswered ([`super::reply::stood`]).
    pub(crate) fn noted_told(&self, told: Option<String>) {
        *self.told_them.lock() = told;
    }

    /// What its run last told the person of their words it left unanswered
    /// ([`Self::noted_told`]).
    pub(crate) fn told_them(&self) -> Option<String> {
        self.told_them.lock().clone()
    }

    /// Notes `keys`, of the person's words its reply answers where they
    /// didn't say them: it left those unanswered, whatever it told them
    /// there before ([`super::reply`]).
    pub(crate) fn noted_unheard(&self, keys: Vec<String>) {
        *self.unheard.lock() = keys;
    }

    /// Notes that it told the person something at `at`.
    fn told(&self, at: DateTime<Utc>) {
        self.first_words.lock().get_or_insert(at);
        *self.told.lock() = Some(at);
    }

    /// Whether it was given a helper's brief on the person's ask it helps
    /// with.
    pub(crate) fn briefed(&self) -> bool {
        self.briefed.load(Ordering::Relaxed)
    }

    /// Whether an earlier turn was given any of the person's words it was.
    pub(crate) fn heard_again(&self) -> bool {
        self.heard.lock().iter().any(|h| h.again)
    }

    /// Whether an earlier turn was given any of the person's words it was,
    /// or the brief on them it was given as a helper.
    pub(crate) fn given_again(&self) -> bool {
        self.heard_again() || self.briefed_again.load(Ordering::Relaxed)
    }

    /// When the person was first sent words of it.
    pub(crate) fn first_words(&self) -> Option<DateTime<Utc>> {
        *self.first_words.lock()
    }

    /// Notes that its run was set up at `at`.
    pub(crate) fn ran_from(&self, at: DateTime<Utc>) {
        let _ = self.set_up.set(at);
    }

    /// Notes that its setting up reached `step`, until its engine first
    /// calls its model: heard then, as a setup at work is no stalled one.
    pub(crate) fn reached(&self, step: &'static str) {
        if self.first_call.get().is_none() {
            self.reached.lock().reached(step);
            self.liveness.lock().stirred(Utc::now());
        }
    }

    /// How long each step it reached took, as `step=ms` in the order
    /// reached: those up to its run being set up, from `begun`, and those
    /// after it, until its first call.
    pub(crate) fn steps_taken(&self, begun: DateTime<Utc>) -> [String; 2] {
        let set_up = self.set_up.get().copied();
        let [before, after] = self.reached.lock().parted(set_up);
        [before.taken(begun), after.taken(set_up.unwrap_or(begun))]
    }

    /// When its run was set up, and when its engine first called its model.
    pub(crate) fn under_way(&self) -> (Option<DateTime<Utc>>, Option<DateTime<Utc>>) {
        (self.set_up.get().copied(), self.first_call.get().copied())
    }

    /// Notes that its input carries a situation board of `len` bytes.
    pub(crate) fn carries_board(&self, len: usize) {
        *self.board.lock() = Some(len);
    }

    /// Notes where the person's words sit in its input at its start, or in
    /// the follow-up known as `follow_up`.
    pub(crate) fn lays_out(&self, follow_up: Option<&str>, words: Vec<WordsAt>) {
        self.laid
            .lock()
            .insert(follow_up.map(str::to_string), words);
    }

    /// Notes that its input gives the person's `words` whole again.
    pub(crate) fn regives(&self, words: BTreeMap<String, String>) {
        *self.regiven.lock() = words;
    }

    /// The person's words its input gives whole again, by their key, each
    /// with the time it is given under.
    pub(crate) fn regiven(&self) -> BTreeMap<String, String> {
        self.regiven.lock().clone()
    }

    /// Notes that it runs `most` rounds at most.
    pub(crate) fn capped(&self, most: u32) {
        let _ = self.most_rounds.set(most);
    }

    /// Whether half its rounds are spent: what it was given already may need
    /// the rest.
    pub(crate) fn winds_down(&self) -> bool {
        self.most_rounds
            .get()
            .is_some_and(|most| self.round.load(Ordering::Relaxed) >= most.div_ceil(2))
    }

    /// What `conversation` is owed now that the turn ran out of rounds, for
    /// its next turn to go on with what this one left; none once
    /// [`OUT_OF_ROUNDS_MOST`] in a row did.
    pub(crate) fn goes_on(&self, conversation: Uuid) -> Option<NewNotice> {
        let time = self.out_of_rounds.load(Ordering::Relaxed) + 1;
        (time <= OUT_OF_ROUNDS_MOST).then(|| NewNotice {
            conversation,
            kind: NoticeKind::CarryOn,
            source: "hub".into(),
            about: None,
            dedupe: format!("{OUT_OF_ROUNDS}{time}:{}", self.id),
            text: GO_ON.into(),
            at: Utc::now(),
            digest: None,
        })
    }

    /// The thread of the person's DM it answers them in, if any.
    pub(crate) fn thread(&self) -> Option<String> {
        self.thread.lock().clone()
    }

    /// When the person said the words it was given last.
    pub(crate) fn heard_at(&self) -> Option<DateTime<Utc>> {
        *self.heard_at.lock()
    }

    /// Notes the phones `words`, given to the turn, came from.
    pub(crate) fn spoken_from(&self, words: &[Notice]) {
        self.phones.lock().extend(super::inbox::phones(words));
    }

    /// Where the person's words it was given came from, as it is given them.
    pub(crate) fn origins(&self) -> Arc<TurnOrigins> {
        Arc::clone(&self.origins)
    }

    /// Notes that the follow-up given as `give`, handed to its run, holds
    /// words of the person's from `origins`: its own once the run has it,
    /// where the run says.
    pub(crate) fn followed_from(&self, give: &str, origins: Vec<MessageOrigin>) {
        let id = super::inbox::given_as(give);
        match self.work(|w| w.untaken()) {
            Some(untaken) => self
                .origins
                .take_in_once(origins, move || !untaken.waits(&id)),
            None => self.origins.take_in(origins),
        }
    }

    /// The phones whose words it was given.
    pub(crate) fn phones(&self) -> HashSet<Uuid> {
        self.phones.lock().clone()
    }

    /// The turns whose given words it answers: its own, and those of the
    /// turn it was given to answer for.
    pub(crate) fn answering(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.id.as_str())
            .chain(self.answers_for.as_ref().map(|(id, _)| id.as_str()))
    }

    /// Whether the turn was given the person's words, or answers for a turn
    /// that was, and other notices beside them, so far.
    pub(crate) fn before(&self) -> super::inbox::Before {
        super::inbox::Before {
            words: self.answers_for.is_some() || self.briefed() || !self.heard.lock().is_empty(),
            beside: !self.beside.lock().is_empty(),
        }
    }

    /// Whether the turn answers for one that left the person's words
    /// unanswered, so it is given their words alone.
    pub(crate) fn answers_for_another(&self) -> bool {
        self.answers_for.is_some()
    }

    /// `given`, given to the turn as the follow-up known as `external_id`.
    pub(crate) fn followed_up(&self, external_id: &str, given: &[Notice]) {
        self.given(Some(external_id), given);
    }

    /// Notes that `words`, given to the turn, reach it in the result of a
    /// call: before they are given, so no stop of an earlier message cuts it
    /// from then on.
    pub(crate) fn hears_beside(&self, words: &[Notice]) {
        if let Some(log) = self.log.get() {
            words
                .iter()
                .for_each(|n| log.beside(super::inbox::heard_as(n.seq)));
        }
    }

    /// What it was known to have when it was stopped for one message of the
    /// person's ([`HeardLog::cut_knowing`]).
    pub(crate) fn cut_knowing(&self) -> Option<Vec<String>> {
        self.log.get()?.cut_knowing()
    }

    /// Notes that what the person says into the turn, once it is live, is
    /// kept in `log`.
    pub(crate) fn hears_in(&self, log: HeardLog) {
        let _ = self.log.set(log);
    }

    /// The turn went live at `now` ([`Liveness::begin`]).
    pub(crate) fn live(&self, now: DateTime<Utc>) {
        self.liveness.lock().begin(now);
    }

    /// Whether the turn has stalled at `now` ([`Liveness::stalled`]).
    pub(crate) fn silent(&self, now: DateTime<Utc>) -> bool {
        self.liveness.lock().stalled(now)
    }

    /// Notes that the turn was cut for stalling.
    pub(crate) fn cut_stalled(&self) {
        self.stalled.store(true, Ordering::Relaxed);
    }

    /// Whether the turn was cut for stalling.
    pub(crate) fn stalled(&self) -> bool {
        self.stalled.load(Ordering::Relaxed)
    }

    /// What the next turn is told of this one once it was stopped: why,
    /// the tools it got through, and the words it had said.
    pub(crate) fn handover(&self) -> Handover {
        let directive = match self.stalled() {
            true => crate::slack_manager::STALLED_DIRECTIVE,
            false => crate::slack_manager::INTERRUPTED_DIRECTIVE,
        };
        let said = self
            .cut_notes()
            .into_iter()
            .map(|note| note.content)
            .collect::<Vec<_>>()
            .join("\n\n");
        Handover {
            directive,
            notes: crate::slack_manager::stopped_steps_note(&self.steps.lock())
                .into_iter()
                .chain(
                    (!said.is_empty()).then(|| {
                        format!("[Before it stopped, this turn had told the user: {said}]")
                    }),
                )
                .collect(),
        }
    }

    /// What each alive beat of the turn says at `now`.
    pub(crate) fn beat(&self, now: DateTime<Utc>) -> Beat {
        Beat {
            thread: self.thread(),
            doing: self.liveness.lock().doing(now),
        }
    }

    /// The keys of the person's words given to the turn in the follow-up
    /// known as `external_id`.
    pub(crate) fn given_in(&self, external_id: &str) -> Vec<String> {
        self.heard
            .lock()
            .iter()
            .filter(|h| h.follow_up.as_deref() == Some(external_id))
            .map(|h| h.dedupe.clone())
            .collect()
    }

    /// What the person wrote in `thread` of their DM, or the DM itself, among
    /// what was given to the turn in the follow-up known as `external_id`,
    /// if anything a quick reply answers.
    pub(crate) fn person_words_in(
        &self,
        external_id: &str,
        thread: Option<&str>,
    ) -> Option<String> {
        let words: Vec<String> = self
            .heard
            .lock()
            .iter()
            .filter(|h| h.follow_up.as_deref() == Some(external_id) && h.quick_in(thread))
            .map(|h| h.text.trim().to_string())
            .collect();
        (!words.is_empty()).then(|| words.join("\n\n"))
    }

    /// Whether the person said aloud any of their words given to the turn
    /// in the follow-up known as `follow_up`, or at its start when that is
    /// `None`.
    pub(crate) fn spoken_in(&self, follow_up: Option<&str>) -> bool {
        self.heard
            .lock()
            .iter()
            .any(|h| h.follow_up.as_deref() == follow_up && h.spoken)
    }

    /// The person's words, `person`'s, said in `thread` of their DM or the DM
    /// itself, it took in and has told them nothing since, as a quick reply
    /// there hears them at `now`, mere thanks left out: those of its start, and
    /// of each follow-up by its id, together, as of when the first of them
    /// was said. A follow-up's are taken once `untaken` no longer holds
    /// them; words an earlier turn was given wait only while no quick reply
    /// came there after them.
    pub(crate) fn waiting_words(
        &self,
        person: &str,
        thread: Option<&str>,
        untaken: &[LiveHeard],
        now: DateTime<Utc>,
    ) -> Vec<LiveHeard> {
        let told = *self.told.lock();
        let quick = self.quick.lock().get(&thread.map(str::to_string)).copied();
        let mut heard = self.heard.lock();
        heard
            .iter_mut()
            .filter(|h| h.taken.is_none() && !untaken.iter().any(|u| u.external_id == h.follow_up))
            .for_each(|h| h.taken = Some(now));
        let waiting: Vec<&Heard> = heard
            .iter()
            .filter(|h| {
                h.taken
                    .is_some_and(|taken| told.is_none_or(|told| told < taken))
            })
            .filter(|h| !h.again || quick.is_none_or(|quick| quick < h.at))
            .filter(|h| h.quick_in(thread))
            .collect();
        let carried = waiting.iter().fold(Vec::new(), |mut carried, h| {
            if !carried.contains(&h.follow_up.as_deref()) {
                carried.push(h.follow_up.as_deref());
            }
            carried
        });
        carried
            .into_iter()
            .filter_map(|follow_up| {
                let of: Vec<&&Heard> = waiting
                    .iter()
                    .filter(|h| h.follow_up.as_deref() == follow_up)
                    .collect();
                Some(LiveHeard {
                    text: of
                        .iter()
                        .map(|h| h.text.trim())
                        .collect::<Vec<_>>()
                        .join("\n\n"),
                    user: person.to_string(),
                    external_id: follow_up.map(str::to_string),
                    at: of.iter().map(|h| h.at).min()?,
                    origin: None,
                })
            })
            .collect()
    }

    /// Whether it was given the person's words in the follow-up known as
    /// `follow_up`, or at its start when that is `None`.
    pub(super) fn given_words(&self, follow_up: Option<&str>) -> bool {
        self.heard
            .lock()
            .iter()
            .any(|h| h.follow_up.as_deref() == follow_up)
    }

    /// Notes the person's words in `given`, given to it in the follow-up
    /// `follow_up` names or at its start, where it answers them, and
    /// whether it carries a notice that matters.
    fn given(&self, follow_up: Option<&str>, given: &[Notice]) {
        self.spoken_from(given);
        let times = given
            .iter()
            .try_fold(0, |most, n| Some(out_of_rounds(&n.notice)?.max(most)));
        self.out_of_rounds
            .store(times.unwrap_or_default(), Ordering::Relaxed);
        let person: Vec<&Notice> = given
            .iter()
            .filter(|n| n.notice.kind == NoticeKind::Person)
            .collect();
        self.heard.lock().extend(person.iter().map(|n| Heard {
            dedupe: n.notice.dedupe.clone(),
            text: n.notice.text.clone(),
            follow_up: follow_up.map(str::to_string),
            spoken: n.notice.source == super::person::SPOKEN,
            at: n.notice.at,
            taken: follow_up.is_none().then(Utc::now),
            again: n.gives > 0,
        }));
        if let Some(last) = person.last() {
            *self.thread.lock() = super::person::thread_of(&last.notice.dedupe);
            *self.heard_at.lock() = Some(last.notice.at);
        }
        if given
            .iter()
            .any(|n| super::dm::weight(n) == Weight::Important)
        {
            self.given_important.store(true, Ordering::Relaxed);
        }
        if given.iter().any(super::inbox::briefs) {
            self.briefed.store(true, Ordering::Relaxed);
        }
        if given.iter().any(|n| super::inbox::briefs(n) && n.gives > 0) {
            self.briefed_again.store(true, Ordering::Relaxed);
        }
        if given.iter().any(super::inbox::beside) {
            self.beside.lock().push(follow_up.map(str::to_string));
        }
        self.work.lock().carried(
            given
                .iter()
                .filter(|n| n.notice.kind == NoticeKind::CarryOn)
                .filter_map(|n| {
                    n.notice
                        .about
                        .as_deref()?
                        .strip_prefix("item:")?
                        .parse::<Uuid>()
                        .ok()
                }),
        );
    }

    /// Notes what the turn says between its calls from `event`, one of its
    /// progress: a run of words is said between its calls once a call, or a
    /// further round taking its place, follows it, or the turn takes in a
    /// follow-up. Words the turn takes back are none.
    pub(super) fn hear(&self, event: &ProgressEvent) {
        self.liveness.lock().hear(event, Utc::now());
        match event {
            ProgressEvent::LlmCall { round } => {
                let _ = self.first_call.set(Utc::now());
                self.round.store(*round, Ordering::Relaxed);
            }
            ProgressEvent::ToolStart { name, .. } => self.steps.lock().started(name),
            ProgressEvent::ToolEnd { name, success, .. } => {
                self.steps.lock().finished(name, *success);
                if *success && TELLS.contains(&name.as_str()) {
                    self.told(Utc::now());
                }
            }
            _ => {}
        }
        match event {
            ProgressEvent::StreamDelta { text } => self.saying.lock().push_str(text),
            ProgressEvent::StreamDiscard {
                reason: StreamDiscardReason::Superseded,
            }
            | ProgressEvent::ToolStart { .. }
            | ProgressEvent::InjectedMessage { .. } => self.ended_saying(),
            ProgressEvent::StreamDiscard { .. } => self.saying.lock().clear(),
            _ => {}
        }
    }

    fn ended_saying(&self) {
        let text = std::mem::take(&mut *self.saying.lock());
        if !text.trim().is_empty() {
            self.said.lock().push(Said {
                text,
                at: Utc::now(),
            });
        }
    }

    /// Whether the turn that left `result` was given other notices beside
    /// the person's words, at its start or in a follow-up it took: then its
    /// closing words may be about those, and reach no one.
    pub(crate) fn mixed(&self, result: &RunResult) -> bool {
        let took = follow_ups_taken(result);
        self.beside
            .lock()
            .iter()
            .any(|at| at.as_deref().is_none_or(|id| took.contains(id)))
    }

    /// The keys of the person's words the turn that left `result` heard:
    /// those it was given at its start, in the follow-ups it took, and
    /// those it was given to answer for.
    pub(super) fn heard(&self, result: &RunResult) -> Vec<String> {
        let took = follow_ups_taken(result);
        self.heard
            .lock()
            .iter()
            .filter(|h| h.follow_up.as_deref().is_none_or(|id| took.contains(id)))
            .map(|h| h.dedupe.clone())
            .chain(
                self.answers_for
                    .iter()
                    .flat_map(|(_, owed)| owed.iter().cloned()),
            )
            .collect()
    }

    /// How the turn of `c` that left `result` closed toward the person, as
    /// `store` keeps their asks: unanswered when an ask of words it heard,
    /// or of the ask a helper's turn was briefed on, still its own, waits on
    /// a reply, or was told no answer in a round that gave it other notices
    /// beside them, whose closing words reach no one
    /// ([`super::reply::untold`]), or is answered by a reply told in another
    /// place ([`Self::noted_unheard`]); one it handed to a helper is the
    /// helper's to answer. Asks that can't be read are left to come back as
    /// any open ask does ([`asks::after_turn`]).
    pub(crate) async fn closing(
        &self,
        store: &dyn BossStore,
        c: &Conversation,
        result: &RunResult,
    ) -> Closing {
        let untold = super::reply::untold(store, c, self, result).await;
        let unheard = self.unheard.lock().clone();
        let owed: Vec<String> = self
            .asks(store, c, result)
            .await
            .into_iter()
            .filter(|a| {
                a.ask
                    .as_ref()
                    .ok()
                    .and_then(Option::as_ref)
                    .is_some_and(|ask| {
                        ask.held_by == c.holds()
                            && (asks::unreplied(ask)
                                || untold.contains(&a.key)
                                || (ask.state.is_open() && unheard.contains(&a.key)))
                    })
            })
            .map(|a| a.key)
            .collect();
        match owed.is_empty() {
            true => Closing::Answered,
            false => Closing::Unanswered(owed),
        }
    }

    /// Whether the turn of `c` that left `result` replied to an ask of words
    /// it heard ([`Self::asks`]), by telling the person or closing it since
    /// it began: what a turn before it did is that one's. One that can't be
    /// read counts, so its words are never given again.
    pub(crate) async fn replied(
        &self,
        store: &dyn BossStore,
        c: &Conversation,
        result: &RunResult,
    ) -> bool {
        self.asks(store, c, result)
            .await
            .iter()
            .any(|a| self.replied_to(a))
    }

    /// Whether it replied to `a` since it began, or `a` couldn't be read.
    fn replied_to(&self, a: &Asked) -> bool {
        match &a.ask {
            Ok(ask) => ask.as_ref().is_some_and(|ask| self.answered(ask)),
            Err(_) => true,
        }
    }

    /// The person's words the turn of `c` that left `result` heard, by their
    /// keys, each with its ask as `store` has it, and when it is a helper's
    /// turn briefed on the ask it helps with, that ask ([`helped`]).
    pub(crate) async fn asks(
        &self,
        store: &dyn BossStore,
        c: &Conversation,
        result: &RunResult,
    ) -> Vec<Asked> {
        let read = |id: Uuid| async move {
            let ask = store.item(id).await.inspect_err(|e| {
                tracing::warn!(conversation = %c.id, error = %format!("{e:#}"), "the person's ask couldn't be read");
            });
            (id, ask)
        };
        let helped = match c.child.as_ref().and_then(|k| k.helps()) {
            Some(id) if self.briefed() => helped(read(id).await),
            _ => None,
        };
        let mut found: Vec<Asked> = Vec::new();
        for key in self.heard(result) {
            let taken =
                helped.as_ref().is_some_and(|h| h.key == key) || found.iter().any(|a| a.key == key);
            if !taken {
                let (id, ask) = read(asks::ask_id(c.id, &key)).await;
                found.push(Asked { key, id, ask });
            }
        }
        found.extend(helped);
        found
    }

    /// The keys of the person's words it was given before any of its calls:
    /// at its start, and those it was given to answer for.
    pub(super) fn opened_on(&self) -> HashSet<String> {
        self.heard
            .lock()
            .iter()
            .filter(|h| h.follow_up.is_none())
            .map(|h| h.dedupe.clone())
            .chain(
                self.answers_for
                    .iter()
                    .flat_map(|(_, owed)| owed.iter().cloned()),
            )
            .collect()
    }

    /// Notes that it began at `at`, by the clock of the store that keeps
    /// the person's asks, as their replies are.
    pub(crate) fn began_at(&self, at: DateTime<Utc>) {
        *self.begun.lock() = at;
    }

    /// `f` of what it heard and did of the work for the person's requests.
    pub(crate) fn work<T>(&self, f: impl FnOnce(&mut waits::TurnWork) -> T) -> T {
        f(&mut self.work.lock())
    }

    /// Whether it replied to `ask`, or closed it: either since it began.
    fn answered(&self, ask: &WorkItem) -> bool {
        ask.replied_at
            .into_iter()
            .chain(ask.done_at)
            .any(|at| at >= *self.begun.lock())
    }

    /// What the turn said between its calls, the words it was saying when
    /// it was cut off last, as its working notes: what the turn given its
    /// notices again sees of it.
    pub(crate) fn cut_notes(&self) -> Vec<SessionMessage> {
        self.ended_saying();
        self.said
            .lock()
            .iter()
            .map(|said| {
                let text = workforce_common::financial::scrubbed(&said.text);
                SessionMessage {
                    id: uuid::Uuid::new_v4().to_string(),
                    role: MessageRole::Assistant,
                    tokens: estimate_tokens(&text),
                    content: text,
                    tool_data: None,
                    timestamp: said.at,
                    external_id: None,
                    attachments: None,
                    trust_level: None,
                    actor: None,
                    desk: Some(DeskMark {
                        note: true,
                        turn: Some(self.id.clone()),
                        weight: Some(Weight::Important),
                        ..DeskMark::default()
                    }),
                    origin: None,
                }
            })
            .collect()
    }
}

/// The person's ask of words a turn heard: their words' key, the ask's id,
/// and the ask as the store has it, `None` once it is gone, an error when it
/// couldn't be read.
#[derive(Debug)]
pub(crate) struct Asked {
    /// Its words' key: empty for a helped ask that couldn't be read, whose
    /// words are unknown.
    pub(crate) key: String,
    pub(crate) id: Uuid,
    pub(crate) ask: eyre::Result<Option<WorkItem>>,
}

/// The ask `id` a helper's turn was briefed on, as `read`: by its words' key
/// once read, none once gone; one that couldn't be read is kept, its key
/// unknown, so it is never taken for answered.
fn helped((id, read): (Uuid, eyre::Result<Option<WorkItem>>)) -> Option<Asked> {
    match read {
        Ok(ask) => {
            let ask = ask?;
            let key = asks::words_key(&ask)?.to_string();
            Some(Asked {
                key,
                id,
                ask: Ok(Some(ask)),
            })
        }
        Err(e) => Some(Asked {
            key: String::new(),
            id,
            ask: Err(e),
        }),
    }
}

/// The id of the closing words turn `turn` kept in `session`: its own row,
/// never one it delivered there on the way (a word told, a card), and only
/// when it said something.
pub(crate) fn closing_row(session: &Session, turn: &BossTurn) -> Option<String> {
    session
        .messages
        .iter()
        .rev()
        .filter_map(|m| said(m, turn))
        .find(|(_, mark)| mark.delivery.is_none())
        .map(|(m, _)| m.id.clone())
}

/// Whether `session` holds words `turn` said, to the person or as its own:
/// what a run saves once it has an answer.
pub(crate) fn wrote_in(session: &Session, turn: &BossTurn) -> bool {
    session.messages.iter().any(|m| said(m, turn).is_some())
}

/// `m`, with its Desk mark, when it holds words `turn` said.
fn said<'a>(m: &'a SessionMessage, turn: &BossTurn) -> Option<(&'a SessionMessage, &'a DeskMark)> {
    let mark = m.desk.as_ref()?;
    (m.role == MessageRole::Assistant
        && !m.content.trim().is_empty()
        && mark.turn.as_deref() == Some(turn.id()))
    .then_some((m, mark))
}

/// How often the closing note of a turn whose reply was told is weighed
/// again before it is left as it was.
const QUIETING: usize = 3;

/// Weighs the closing note `row` of session `session_id` routine, its words
/// told the person as the turn's reply in another session, where the model
/// that said them never reads them, or the reply saying other words: kept
/// for it, never shown as news, live and in the archive the conversation
/// is read from. Against the session as it is stored; one that couldn't be
/// is logged and left.
pub(crate) fn quieted(sessions: &dyn SessionStore, session_id: &str, row: &str) {
    archived(sessions, session_id, row, &|mark| {
        mark.weight = Some(Weight::Routine)
    });
    let quiet = || -> eyre::Result<bool> {
        let Some(mut session) = sessions.get(session_id)? else {
            return Ok(true);
        };
        let Some(mark) = session
            .messages
            .iter_mut()
            .find(|m| m.id == row)
            .and_then(|m| m.desk.as_mut())
        else {
            return Ok(true);
        };
        mark.weight = Some(Weight::Routine);
        sessions.save_if_current(&session, &[])
    };
    for _ in 0..QUIETING {
        match quiet() {
            Ok(false) => continue,
            Ok(true) => return,
            Err(e) => {
                tracing::warn!(session = session_id, error = %format!("{e:#}"), "a told reply's closing note couldn't be weighed routine");
                return;
            }
        }
    }
    tracing::warn!(
        session = session_id,
        tries = QUIETING,
        "a told reply's closing note couldn't be weighed routine, its session changing under every try"
    );
}

/// Takes the closing note `row` out of session `session_id`, its words
/// told the person as the turn's reply on a row of their own in the same
/// session, which the model reads instead; and marks it retold in the
/// archive the conversation is read from, where it keeps the turn's files
/// and steps, so no setting ever shows them twice. One that couldn't be is
/// logged and left.
pub(crate) fn unshown(sessions: &dyn SessionStore, session_id: &str, row: &str) {
    archived(sessions, session_id, row, &|mark| mark.retold = true);
    if let Err(e) = sessions.delete_message(session_id, row) {
        tracing::warn!(session = session_id, error = %format!("{e:#}"), "a told reply's closing note couldn't be taken out");
    }
}

/// Changes the Desk mark of the closing note `row` archived for session
/// `session_id` as `remark` says. One that couldn't be is logged and left.
fn archived(
    sessions: &dyn SessionStore,
    session_id: &str,
    row: &str,
    remark: &dyn Fn(&mut DeskMark),
) {
    if let Err(e) = sessions.remark_archived(session_id, row, remark) {
        tracing::warn!(session = session_id, error = %format!("{e:#}"), "a told reply's archived closing note couldn't be marked");
    }
}

/// How much of what the turn before told the person [`unanswered`] says
/// again.
const TOLD_SHOWN: usize = 300;

/// What a turn of `c` is given when the one before it heard the person and
/// left their words keyed `owed` without a reply, having told them `told`
/// last, if anything.
pub(crate) fn unanswered(c: &Conversation, owed: &[String], told: Option<&str>) -> String {
    let helped = c.child.as_ref().and_then(|k| k.helps());
    let handles: Vec<String> = owed
        .iter()
        .map(|dedupe| {
            let on_main = asks::ask_id(c.root(), dedupe);
            let id = match helped == Some(on_main) {
                true => on_main,
                false => asks::ask_id(c.id, dedupe),
            };
            super::work::handle(id)
        })
        .collect();
    let reaching = match super::helpers::is_helper(c) {
        true => "under their message as your reply".to_string(),
        false => format!(
            "as your reply where they wrote the last of these; answer what they wrote anywhere \
             else with crew.tell_person, naming its thread, or {} for the DM",
            super::person::DM
        ),
    };
    let answer = format!(
        "the words you end this turn with reach them {reaching}. Give them your answer whole, \
         every diagram, table, code block or image in it, never a pointer to your earlier words, \
         which they never saw; and what is still to do. These words close nothing: if nothing is \
         left to do, answer them with crew.tell_person, done: true, instead."
    );
    let asks = handles.join(", ");
    let said = match told.map(str::trim).filter(|t| !t.is_empty()) {
        Some(told) => {
            let shown: String = told.chars().take(TOLD_SHOWN).collect();
            let cut = if shown.len() < told.len() { "…" } else { "" };
            format!(
                "[Unanswered] Your last turn told the person where it stood on what they wrote \
                 (ask {asks}), and no more. You told them: {shown}{cut} If that was your whole \
                 answer, mark it done with crew.work and end with no words. If that is where it \
                 stands, hold it with crew.work as waiting on what it waits for and end with no \
                 words. Otherwise answer them: {answer}"
            )
        }
        None => format!(
            "[Unanswered] Your last turn ended without a reply to what the person wrote (ask \
             {asks}). Reply to them now: {answer}"
        ),
    };
    format!("{}\n\n{said}", crate::desk_surface::CHECK_IN)
}

/// The external ids of the follow-ups the run that left `result` took in.
fn follow_ups_taken(result: &RunResult) -> HashSet<&str> {
    result
        .injected_user_messages
        .iter()
        .filter_map(|m| m.external_id.as_deref())
        .collect()
}

/// How many turns in a row may run out of rounds and still be gone on from.
pub(crate) const OUT_OF_ROUNDS_MOST: u32 = 3;
/// What leads the key of a notice that a turn ran out of rounds, before how
/// many in a row have.
const OUT_OF_ROUNDS: &str = "out_of_rounds:";
/// What the turn after one that ran out of rounds is told.
pub(crate) const GO_ON: &str =
    "An earlier turn of yours used up its rounds or its time, so what it \
     called at the very end may not have run. Check what was done before you repeat any of it, \
     then do what is left of what that turn was given; when nothing is, there is nothing to do. \
     The words you end this turn with reach no one: tell the person what they would want to know \
     with crew.tell_person (done: true closes what it finishes).";

/// How many turns in a row had run out of rounds when `notice` was kept, if
/// it says one did.
fn out_of_rounds(notice: &NewNotice) -> Option<u32> {
    let (times, _) = notice.dedupe.strip_prefix(OUT_OF_ROUNDS)?.split_once(':')?;
    times.parse().ok()
}

/// The turn `notice` has another go on from, if it says one ran out of
/// rounds.
pub(crate) fn goes_on_from(notice: &NewNotice) -> Option<&str> {
    let (_, turn) = notice.dedupe.strip_prefix(OUT_OF_ROUNDS)?.split_once(':')?;
    Some(turn)
}

/// What the person is told when a turn left their words unanswered and the
/// one given to answer them didn't either.
pub(crate) const UNFINISHED: &str = "I didn't finish answering you: I worked on it but stopped \
     before telling you what I found. It's still on my work list, so I'll come back to it.";

/// Marks `session`'s row `id`, which carries the input of the boss turn in
/// scope at its start (`follow_up` is `None`) or the follow-up known as
/// `follow_up`: as holding the person's words when it was given them there,
/// which no cut to fit a prompt ever shortens, with where they sit; and at
/// its start, as carrying its situation board, which a later one
/// supersedes.
pub(crate) fn mark_round(session: &mut Session, id: &str, follow_up: Option<&str>) {
    let Some(turn) = super::hands::boss_turn() else {
        return;
    };
    if turn.given_words(follow_up) {
        let laid = turn
            .laid
            .lock()
            .get(&follow_up.map(str::to_string))
            .cloned()
            .unwrap_or_default();
        session.hold_person_words(id, laid);
    }
    if let Some(len) = follow_up.is_none().then(|| *turn.board.lock()).flatten() {
        session.hold_board(id, len);
    }
}

/// Weighs the closing words of the turn in scope that `result` left, just
/// saved last in `session`, as the working note they are ([`note_weight`]).
pub(crate) fn weigh(session: &mut Session, result: &RunResult) {
    let Some(turn) = super::hands::boss_turn() else {
        return;
    };
    let note = session
        .messages
        .last_mut()
        .filter(|m| m.role == MessageRole::Assistant)
        .and_then(|m| m.desk.as_mut())
        .filter(|mark| mark.note);
    if let Some(mark) = note {
        mark.weight = Some(note_weight(&turn, &result.tool_invocations));
    }
}

/// How much the working note of `turn`, which made `calls`, matters: it
/// acted (whether what it did ran, was refused or waits as a card), or was
/// given a notice that matters; else it only read and kept its books, and
/// is routine.
pub(crate) fn note_weight(turn: &BossTurn, calls: &[ToolInvocation]) -> Weight {
    let acted = calls.iter().any(|call| acts(&call.tool_name, &call.input));
    match acted || turn.given_important.load(Ordering::Relaxed) {
        true => Weight::Important,
        false => Weight::Routine,
    }
}

/// Whether a call of `tool` with `input` acts: one of the boss's own tools
/// as it routes, or any other it has whose calls don't stay with the agent
/// ([`keeps_its_own`]), which the hub can't tell only read.
fn acts(tool: &str, input: &serde_json::Value) -> bool {
    match route(tool, input) {
        Ok(call) => matches!(call, Call::Act(..)),
        Err(_) => !super::tools::NAMES.contains(&tool) && !keeps_its_own(tool),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::slice::from_ref;

    use super::*;
    use workforce_agent::runner::InjectedUserMessage;

    use uuid::Uuid;

    use crate::boss::store::MemoryBossStore;
    use crate::boss::store::{ItemState, NoticeState};
    use crate::boss::BossKey;

    fn notice(kind: NoticeKind) -> Notice {
        Notice {
            seq: 1,
            notice: NewNotice {
                conversation: Uuid::nil(),
                kind,
                source: "desk".into(),
                about: None,
                dedupe: "a".into(),
                text: "can you summarise the board?".into(),
                at: chrono::Utc::now(),
                digest: None,
            },
            recorded_at: chrono::Utc::now(),
            state: NoticeState::Pending,
            given_turn: None,
            given_at: None,
            gives: 0,
            done_at: None,
            note: None,
            waited_at: None,
            wait_claimed_at: None,
            ended_well: None,
            phone: None,
        }
    }

    #[test]
    fn a_turn_s_steps_are_parted_at_its_set_up_and_end_at_its_first_call() {
        let pause = || std::thread::sleep(std::time::Duration::from_millis(2));
        let turn = BossTurn::new("t".into(), &[]);
        let begun = Utc::now();
        turn.reached("live");
        pause();
        turn.reached("prompt");
        pause();
        turn.ran_from(Utc::now());
        pause();
        turn.reached("spawned");
        turn.hear(&ProgressEvent::LlmCall { round: 1 });
        turn.reached("after");
        let names = |steps: &str| -> Vec<String> {
            steps
                .split(',')
                .map(|step| step.split_once('=').unwrap().0.to_string())
                .collect()
        };
        let [before, after] = turn.steps_taken(begun);
        assert_eq!(names(&before), ["live", "prompt"], "{before}");
        assert_eq!(names(&after), ["spawned"], "{after}");
    }

    #[test]
    fn a_turn_given_new_work_beside_what_it_goes_on_with_counts_afresh() {
        let went = |given: &[Notice]| {
            BossTurn::new("t".into(), given)
                .goes_on(Uuid::nil())
                .map(|owed| Notice {
                    notice: owed,
                    ..notice(NoticeKind::CarryOn)
                })
        };
        let new = notice(NoticeKind::WatchEnd);
        let first = went(from_ref(&new)).unwrap();
        let second = went(from_ref(&first)).unwrap();
        let third = went(from_ref(&second)).unwrap();
        assert_eq!(out_of_rounds(&third.notice), Some(OUT_OF_ROUNDS_MOST));
        assert!(went(from_ref(&third)).is_none());
        let afresh = went(&[third, new]).unwrap();
        assert_eq!(out_of_rounds(&afresh.notice), Some(1));
    }

    #[test]
    fn a_turn_answering_for_another_leaves_its_own_notice_to_go_on() {
        let new = notice(NoticeKind::WatchEnd);
        let unanswered = BossTurn::new("t:1".into(), from_ref(&new));
        let answering = BossTurn::answering_for("t:2".into(), &unanswered, Vec::new());
        let left = unanswered.goes_on(Uuid::nil()).unwrap();
        let goes_on = Notice {
            notice: left.clone(),
            ..notice(NoticeKind::CarryOn)
        };
        answering.followed_up("boss:t:2:1", &[goes_on, new]);
        let own = answering.goes_on(Uuid::nil()).unwrap();
        assert_ne!(own.dedupe, left.dedupe);
    }

    /// The person's words, in the place their notice's key `dedupe` names.
    pub(crate) fn said_in(dedupe: &str) -> Notice {
        Notice {
            notice: NewNotice {
                dedupe: dedupe.into(),
                ..notice(NoticeKind::Person).notice
            },
            ..notice(NoticeKind::Person)
        }
    }

    fn call(tool: &str, input: serde_json::Value) -> ToolInvocation {
        ToolInvocation {
            tool_name: tool.into(),
            input,
            output: serde_json::Value::Null,
            success: false,
            policy_decision: "allow".into(),
            duration_ms: 1,
            denial_reason: None,
            error: None,
        }
    }

    /// What a turn left, closing on `response` and taking the follow-ups
    /// known as `took`.
    pub(crate) fn result(response: &str, took: &[&str]) -> RunResult {
        RunResult {
            response: response.into(),
            total_usage: Default::default(),
            rounds: 1,
            tool_invocations: Vec::new(),
            round_details: Vec::new(),
            duration_ms: 0,
            model: String::new(),
            model_switches: Vec::new(),
            budget_capped: false,
            hit_round_cap: false,
            refused: false,
            footer: String::new(),
            injected_user_messages: took
                .iter()
                .map(|id| InjectedUserMessage {
                    user: "kingsley".into(),
                    text: "and the epics?".into(),
                    external_id: Some((*id).into()),
                })
                .collect(),
            gate_notice: None,
            guard: None,
        }
    }

    /// A conversation in a store of its own, with the asks of `given`.
    pub(crate) async fn asked(given: &[Notice]) -> (Arc<dyn BossStore>, Conversation) {
        let store: Arc<dyn BossStore> = Arc::new(MemoryBossStore::default());
        let c = store
            .ensure(Uuid::new_v4(), &BossKey::main("desk", "kingsley"))
            .await
            .unwrap();
        asks::track(store.as_ref(), &c, given).await.unwrap();
        (store, c)
    }

    /// DW-1302: a turn replied to the person's words only by what it did
    /// since it began: a reply an earlier turn gave them is that one's.
    #[tokio::test]
    async fn a_turn_replied_only_by_what_it_did_since_it_began() {
        let given = [said_in("dm:m1")];
        let (store, c) = asked(&given).await;
        asks::replied(store.as_ref(), &c, None).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        let turn = BossTurn::new("c:2".into(), &given);
        let ended = result("", &[]);
        assert!(
            !turn.replied(store.as_ref(), &c, &ended).await,
            "replied by a turn before it"
        );
        asks::replied(store.as_ref(), &c, None).await.unwrap();
        assert!(turn.replied(store.as_ref(), &c, &ended).await);
    }

    const DIAGRAM: &str = "Here is the build, by status:\n\n```mermaid\nflowchart LR\n  A[Done] --> B[In progress]\n```";

    /// The 19 Dec shape: the person asked for a diagram, given with a
    /// watch's end, and the boss drew it between its calls, never telling
    /// them. Words between its calls or closing it are no reply, however
    /// long; a tell where they asked is, and only there.
    #[tokio::test]
    async fn a_turn_that_heard_the_person_is_answered_only_once_a_reply_reached_them() {
        let given = [said_in("dm:m1"), notice(NoticeKind::WatchEnd)];
        let (store, c) = asked(&given).await;
        let turn = BossTurn::new("c:1".into(), &given);
        for event in [
            ProgressEvent::StreamDelta {
                text: DIAGRAM.into(),
            },
            ProgressEvent::ToolStart {
                name: "linear.issue_update".into(),
                round: 1,
                detail: String::new(),
            },
        ] {
            turn.hear(&event);
        }
        let drew = result(DIAGRAM, &[]);
        assert_eq!(
            turn.closing(store.as_ref(), &c, &drew).await,
            Closing::Unanswered(vec!["dm:m1".into()])
        );
        asks::replied(store.as_ref(), &c, Some("p-1"))
            .await
            .unwrap();
        assert_eq!(
            turn.closing(store.as_ref(), &c, &drew).await,
            Closing::Unanswered(vec!["dm:m1".into()]),
            "a word in another thread is no reply to them"
        );
        asks::replied(store.as_ref(), &c, Some(super::super::person::DM))
            .await
            .unwrap();
        assert_eq!(
            turn.closing(store.as_ref(), &c, &drew).await,
            Closing::Unanswered(vec!["dm:m1".into()]),
            "beside other notices, its closing words answer no one"
        );
        let told = RunResult {
            tool_invocations: vec![ToolInvocation {
                success: true,
                ..call(
                    "crew.tell_person",
                    serde_json::json!({ "text": DIAGRAM, "done": true }),
                )
            }],
            ..drew
        };
        assert_eq!(
            turn.closing(store.as_ref(), &c, &told).await,
            Closing::Answered,
            "a tell answers them"
        );

        let crew_only = [notice(NoticeKind::WatchEnd)];
        let (store, c) = asked(&crew_only).await;
        assert_eq!(
            BossTurn::new("c:2".into(), &crew_only)
                .closing(store.as_ref(), &c, &result("Merged.", &[]))
                .await,
            Closing::Answered,
            "a turn of crew notices owes the person nothing"
        );
    }

    /// Words given in a follow-up are heard once the turn took them; the
    /// turn given to answer for one that left words unanswered owes them;
    /// a reaction replies, and an ask closed or dropped owes nothing.
    #[tokio::test]
    async fn a_turn_owes_a_reply_to_the_words_it_heard_and_those_it_answers_for() {
        let given = [said_in("dm:m1"), said_in("thread:p-1:m2")];
        let (store, c) = asked(&given).await;
        let turn = BossTurn::new("c:1".into(), &given[..1]);
        turn.followed_up("given:c:1:1", &given[1..]);
        assert_eq!(turn.given_in("given:c:1:1"), ["thread:p-1:m2"]);
        assert_eq!(
            turn.thread().as_deref(),
            Some("p-1"),
            "they wrote there last"
        );
        asks::replied(store.as_ref(), &c, Some(super::super::person::DM))
            .await
            .unwrap();
        assert_eq!(
            turn.closing(store.as_ref(), &c, &result("", &[])).await,
            Closing::Answered,
            "a follow-up it never took is given again, never heard"
        );
        assert_eq!(
            turn.closing(store.as_ref(), &c, &result("", &["given:c:1:1"]))
                .await,
            Closing::Unanswered(vec!["thread:p-1:m2".into()])
        );

        let again = BossTurn::answering_for("c:2".into(), &turn, vec!["thread:p-1:m2".into()]);
        assert_eq!(again.thread().as_deref(), Some("p-1"));
        assert_eq!(again.answering().collect::<Vec<_>>(), ["c:2", "c:1"]);
        assert_eq!(
            again.closing(store.as_ref(), &c, &result("", &[])).await,
            Closing::Unanswered(vec!["thread:p-1:m2".into()]),
            "answering for it, it owes their words still"
        );
        let ask = store
            .item(asks::ask_id(c.id, "thread:p-1:m2"))
            .await
            .unwrap()
            .unwrap();
        for (state, why) in [
            (ItemState::Done, "closed before replies were kept"),
            (ItemState::Dropped, "dropped"),
        ] {
            store
                .save_item(&WorkItem {
                    state,
                    ..ask.clone()
                })
                .await
                .unwrap();
            assert_eq!(
                again.closing(store.as_ref(), &c, &result("", &[])).await,
                Closing::Answered,
                "{why}, it is owed nothing"
            );
        }

        let thanks = [said_in("dm:m3")];
        let (store, c) = asked(&thanks).await;
        asks::answered(store.as_ref(), &c, "dm:m3", "Reacted 👍")
            .await
            .unwrap();
        assert_eq!(
            BossTurn::new("c:1".into(), &thanks)
                .closing(store.as_ref(), &c, &result("", &[]))
                .await,
            Closing::Answered,
            "a reaction is the whole answer"
        );
    }

    #[tokio::test]
    async fn the_turn_given_its_unanswered_words_is_told_which_and_how_to_reply() {
        let (_, c) = asked(&[]).await;
        let said = unanswered(&c, &["dm:m1".into(), "thread:p-1:m2".into()], None);
        assert!(said.starts_with(crate::desk_surface::CHECK_IN), "{said}");
        for dedupe in ["dm:m1", "thread:p-1:m2"] {
            let handle = super::super::work::handle(asks::ask_id(c.id, dedupe));
            assert!(said.contains(&handle), "{said}");
        }
        assert!(said.contains("crew.tell_person"), "{said}");
        assert!(
            said.contains("where they wrote the last of these")
                && said.contains("naming its thread, or dm for the DM"),
            "{said}"
        );
    }

    #[tokio::test]
    async fn a_helper_given_its_unanswered_words_is_told_its_reply_goes_under_their_message() {
        let (store, main) = asked(&[said_in("dm:m1")]).await;
        let ask = asks::ask_id(main.id, "dm:m1");
        let helper = store
            .ensure_helper(Uuid::new_v4(), &main, ask, "row-1")
            .await
            .unwrap();
        let said = unanswered(&helper, &["dm:m1".into()], None);
        assert!(
            said.contains("reach them under their message as your reply"),
            "{said}"
        );
        assert!(!said.contains("naming its thread"), "{said}");
        assert!(said.contains(&super::super::work::handle(ask)), "{said}");
    }

    /// The person's words a turn took in wait for a quick reply until it
    /// tells them something: those it opened on and each follow-up's once
    /// taken, apart, as of when they were said. Its working notes and a
    /// failed tell answer nothing; words an earlier turn was given wait only
    /// while no quick reply came after them.
    #[test]
    fn the_person_s_words_wait_on_a_turn_until_it_tells_them_something() {
        let t0 = Utc::now() - chrono::TimeDelta::seconds(10);
        let at = |dedupe: &str, secs: i64, text: &str| {
            let mut n = said_in(dedupe);
            n.notice.at = t0 + chrono::TimeDelta::seconds(secs);
            n.notice.text = text.into();
            n
        };
        let tool = |name: &str, success: bool| ProgressEvent::ToolEnd {
            name: name.into(),
            success,
            duration_ms: 1,
            round: 1,
        };
        let turn = BossTurn::new(
            "c:1".into(),
            &[
                at("dm:m1", 0, "what's the status?"),
                at("dm:m2", 1, "and the PRs?"),
            ],
        );
        let waiting = turn.waiting_words("kingsley", None, &[], Utc::now());
        assert_eq!(waiting.len(), 1, "its opening together");
        assert_eq!(waiting[0].text, "what's the status?\n\nand the PRs?");
        assert_eq!(
            (
                waiting[0].external_id.as_deref(),
                waiting[0].at,
                waiting[0].user.as_str()
            ),
            (None, t0, "kingsley")
        );
        assert!(!turn.spoken_in(None));

        turn.hear(&ProgressEvent::StreamDelta {
            text: "Let me look.".into(),
        });
        turn.hear(&tool("crew.tell_person", false));
        assert_eq!(
            turn.waiting_words("kingsley", None, &[], Utc::now()).len(),
            1,
            "a working note and a tell that failed answer nothing"
        );
        turn.hear(&tool("crew.tell_person", true));
        assert!(
            turn.waiting_words("kingsley", None, &[], Utc::now())
                .is_empty(),
            "told"
        );
        assert!(turn.first_words().is_some());

        let mut spoken = at("dm:m3", 3, "is the deploy done?");
        spoken.notice.source = super::super::person::SPOKEN.into();
        turn.followed_up("c:1:1", &[notice(NoticeKind::TurnEnd), spoken]);
        let untaken = LiveHeard {
            text: "is the deploy done?".into(),
            user: "kingsley".into(),
            external_id: Some("c:1:1".into()),
            at: t0,
            origin: None,
        };
        assert!(
            turn.waiting_words("kingsley", None, &[untaken], Utc::now())
                .is_empty(),
            "untaken, it waits as untaken"
        );
        let waiting = turn.waiting_words("kingsley", None, &[], Utc::now());
        assert_eq!(
            waiting
                .iter()
                .map(|h| (h.external_id.as_deref(), h.text.as_str()))
                .collect::<Vec<_>>(),
            [(Some("c:1:1"), "is the deploy done?")],
            "taken after the turn last told them, it waits"
        );
        assert!(turn.spoken_in(Some("c:1:1")));
        turn.hear(&tool("crew.react", true));
        assert!(turn
            .waiting_words("kingsley", None, &[], Utc::now())
            .is_empty());

        let mut again = at("dm:m4", 4, "and now?");
        again.gives = 1;
        let given_again = BossTurn::new("c:2".into(), &[again]);
        assert!(given_again.heard_again());
        given_again.replied_quickly(None, t0 + chrono::TimeDelta::seconds(3));
        assert_eq!(
            given_again
                .waiting_words("kingsley", None, &[], Utc::now())
                .len(),
            1,
            "a quick reply before them answers nothing"
        );
        given_again.replied_quickly(None, t0 + chrono::TimeDelta::seconds(5));
        assert!(
            given_again
                .waiting_words("kingsley", None, &[], Utc::now())
                .is_empty(),
            "an earlier turn's quick reply answered them"
        );

        let mut there = at("thread:p-1:m5", 0, "and the docs?");
        there.gives = 1;
        given_again.followed_up("c:2:1", &[there]);
        assert_eq!(given_again.places(), [None, Some("p-1".to_string())]);
        let waits = |thread| given_again.waiting_words("kingsley", thread, &[], Utc::now());
        assert_eq!(
            (waits(None).len(), waits(Some("p-1")).len()),
            (0, 1),
            "a quick reply in the DM answers nothing said in a thread"
        );
    }

    /// The turn after one that left the person's words unanswered is told
    /// what that one told them last, so a word of where it stands is never
    /// called no reply; and is told it ended without one when it told
    /// nothing.
    #[tokio::test]
    async fn the_turn_answering_for_another_is_told_what_that_one_told_them() {
        let (_, c) = asked(&[said_in("dm:m1")]).await;
        let owed = ["dm:m1".to_string()];
        let turn = BossTurn::new("c:1".into(), &[said_in("dm:m1")]);
        let bare = unanswered(&c, &owed, turn.told_them().as_deref());
        assert!(
            bare.contains("ended without a reply") && !bare.contains("You told them"),
            "{bare}"
        );
        turn.noted_told(Some("On it.".into()));
        let on_it = unanswered(&c, &owed, turn.told_them().as_deref());
        for said in [
            "You told them: On it. If that was your whole answer, mark it done with crew.work and \
             end with no words.",
            "If that is where it stands, hold it with crew.work as waiting",
            "Otherwise answer them",
        ] {
            assert!(on_it.contains(said), "{said}: {on_it}");
        }
        assert!(!on_it.contains("ended without a reply"), "{on_it}");
        assert!(
            crate::desk_surface::hub_note(on_it.trim()),
            "what they were told, quoted to the boss, is never shown them again: {on_it}"
        );
        turn.noted_told(Some("x".repeat(TOLD_SHOWN + 50)));
        let long = unanswered(&c, &owed, turn.told_them().as_deref());
        assert!(
            long.contains(&format!("{}… If", "x".repeat(TOLD_SHOWN))),
            "{long}"
        );
    }

    /// A helper's turn given its brief again after a lost turn was given the
    /// person's words again, though it heard none of their own.
    #[test]
    fn a_brief_given_again_is_their_words_given_again() {
        let mut brief = notice(NoticeKind::Handed);
        brief.notice.dedupe = format!("{}1", super::super::inbox::BRIEF);
        let first = BossTurn::new("c:1".into(), std::slice::from_ref(&brief));
        assert!(!first.given_again());
        brief.gives = 1;
        let again = BossTurn::new("c:2".into(), &[brief]);
        assert!(again.given_again() && !again.heard_again());
    }

    /// What a turn was given so far, for laying out a follow-up: a helper
    /// briefed on the person's ask holds their words as their own turn does.
    #[test]
    fn a_turn_says_it_holds_the_person_s_words_when_given_them_or_briefed_on_them() {
        use super::super::inbox::{followed_up, Before, TELLING};
        let mut brief = notice(NoticeKind::Handed);
        brief.notice.dedupe = format!("{}1", super::super::inbox::BRIEF);
        let helper = BossTurn::new("c:1".into(), &[brief]);
        assert_eq!(
            helper.before(),
            Before {
                words: true,
                beside: false
            }
        );
        let (said, _) = followed_up(
            None,
            &[notice(NoticeKind::TurnEnd)],
            chrono_tz::UTC,
            helper.before(),
        );
        assert!(said.contains(TELLING), "{said}");
        helper.followed_up("c:1:1", &[notice(NoticeKind::TurnEnd)]);
        assert_eq!(
            helper.before(),
            Before {
                words: true,
                beside: true
            }
        );
        assert_eq!(
            BossTurn::new("c:2".into(), &[notice(NoticeKind::TurnEnd)]).before(),
            Before {
                words: false,
                beside: true
            }
        );
        assert_eq!(
            BossTurn::new("c:3".into(), &[said_in("dm:m1")]).before(),
            Before {
                words: true,
                beside: false
            }
        );
    }

    /// What a cut turn said between its calls, and what it was saying, are
    /// kept as its notes; what it took back is not.
    #[test]
    fn what_the_person_wrote_is_told_apart_from_the_rest_of_a_follow_up() {
        let turn = BossTurn::new("c:1".into(), &[]);
        turn.followed_up("c:1:1", &[notice(NoticeKind::TurnEnd), said_in("dm:m2")]);
        turn.followed_up("c:1:2", &[notice(NoticeKind::TurnEnd)]);
        assert_eq!(
            turn.person_words_in("c:1:1", None).as_deref(),
            Some("can you summarise the board?")
        );
        assert_eq!(turn.person_words_in("c:1:2", None), None);
        assert_eq!(turn.person_words_in("c:1:3", None), None);
    }

    #[test]
    fn a_cut_turn_keeps_what_it_said_between_its_calls_as_its_notes() {
        let turn = BossTurn::new("c:1".into(), &[said_in("dm:m1")]);
        let delta = |text: &str| ProgressEvent::StreamDelta { text: text.into() };
        for event in [
            delta("Pulling the board."),
            ProgressEvent::ToolStart {
                name: "linear.issue_list".into(),
                round: 1,
                detail: String::new(),
            },
            delta("A draft it took back."),
            ProgressEvent::StreamDiscard {
                reason: StreamDiscardReason::Retry,
            },
            delta(DIAGRAM),
            ProgressEvent::StreamDiscard {
                reason: StreamDiscardReason::Superseded,
            },
            delta("And the epics"),
        ] {
            turn.hear(&event);
        }
        let notes = turn.cut_notes();
        assert_eq!(
            notes.iter().map(|m| m.content.as_str()).collect::<Vec<_>>(),
            ["Pulling the board.", DIAGRAM, "And the epics"]
        );
        for note in &notes {
            let mark = note.desk.clone().unwrap();
            assert!(mark.note && !mark.told, "{mark:?}");
            assert_eq!(mark.turn.as_deref(), Some("c:1"));
            assert_eq!(mark.weight, Some(Weight::Important));
            assert_eq!(note.role, MessageRole::Assistant);
        }
        assert!(BossTurn::new("c:2".into(), &[]).cut_notes().is_empty());
    }

    /// A turn cut for going silent tells the next what cut it, the tools
    /// it got through and what it had said; one the person stopped is told
    /// as theirs.
    #[test]
    fn a_stopped_turn_hands_over_what_stopped_it_and_what_it_got_through() {
        let turn = BossTurn::new("c:1".into(), &[said_in("dm:m1")]);
        let tool = |name: &str| ProgressEvent::ToolStart {
            name: name.into(),
            round: 1,
            detail: String::new(),
        };
        for event in [
            ProgressEvent::StreamDelta {
                text: "Checking the board.".into(),
            },
            tool("linear.issue_list"),
            ProgressEvent::ToolEnd {
                name: "linear.issue_list".into(),
                success: true,
                duration_ms: 1,
                round: 1,
            },
            tool("crew.start"),
        ] {
            turn.hear(&event);
        }
        assert_eq!(
            turn.handover().directive,
            crate::slack_manager::INTERRUPTED_DIRECTIVE
        );
        turn.cut_stalled();
        let handover = turn.handover();
        assert_eq!(handover.directive, crate::slack_manager::STALLED_DIRECTIVE);
        let [steps, said] = handover.notes.as_slice() else {
            panic!("{:?}", handover.notes);
        };
        assert!(
            steps.contains("linear.issue_list") && steps.contains("crew.start"),
            "{steps}"
        );
        assert!(said.contains("Checking the board."), "{said}");
    }

    #[tokio::test]
    async fn a_boss_turn_hears_all_it_said_before_its_notes_are_kept() {
        let turn = BossTurn::new("c:1".into(), &[said_in("dm:m1")]);
        let (onward, mut shown) = mpsc::channel(1);
        let (heard, hearing) =
            crate::boss::hands::within_boss_turn(Some(Arc::clone(&turn)), async move {
                Hearing::tap(onward)
            })
            .await;
        let shown = tokio::spawn(async move {
            let mut n = 0;
            while shown.recv().await.is_some() {
                n += 1;
            }
            n
        });
        for event in [
            ProgressEvent::StreamDelta {
                text: DIAGRAM.into(),
            },
            ProgressEvent::ToolStart {
                name: "data.query".into(),
                round: 1,
                detail: String::new(),
            },
        ] {
            heard.send(event).await.unwrap();
        }
        hearing.caught_up().await;
        let notes = turn.cut_notes();
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].content, DIAGRAM);
        drop(heard);
        assert_eq!(shown.await.unwrap(), 2, "passed on, each once");

        let (onward, _shown) = mpsc::channel(1);
        let (_, outside) = Hearing::tap(onward);
        outside.caught_up().await;
    }

    /// The rows that carry the person's words, at a round's start or in a
    /// follow-up, are held from every cut; a round of notices alone, or a
    /// row outside a boss turn, is not.
    #[tokio::test]
    async fn the_rows_a_round_gave_the_persons_words_in_are_held_from_every_cut() {
        let held = |turn: Option<Arc<BossTurn>>, follow_up: Option<&'static str>| {
            crate::boss::hands::within_boss_turn(turn, async move {
                let mut session = Session::new("desk", "kingsley", "desk");
                let row = session.add_user_message("the round", follow_up);
                mark_round(&mut session, &row, follow_up);
                session.person_words().contains(&row)
            })
        };
        let spoken = || Some(BossTurn::new("c:1".into(), &[notice(NoticeKind::Person)]));
        assert!(held(spoken(), None).await);
        assert!(
            !held(spoken(), Some("f:1")).await,
            "not given in that follow-up"
        );
        assert!(
            !held(
                Some(BossTurn::new("c:2".into(), &[notice(NoticeKind::TurnEnd)])),
                None
            )
            .await
        );
        assert!(!held(None, None).await, "no boss turn in scope");

        let turn = BossTurn::new("c:3".into(), &[notice(NoticeKind::TurnEnd)]);
        turn.followed_up("f:1", &[notice(NoticeKind::Person)]);
        assert!(held(Some(Arc::clone(&turn)), Some("f:1")).await);
        assert!(
            !held(Some(turn), None).await,
            "its start carried notices alone"
        );

        let boarded = |follow_up: Option<&'static str>| {
            let turn = BossTurn::new("c:4".into(), &[notice(NoticeKind::TurnEnd)]);
            turn.carries_board(42);
            crate::boss::hands::within_boss_turn(Some(turn), async move {
                let mut session = Session::new("desk", "kingsley", "desk");
                let row = session.add_user_message("the round", follow_up);
                mark_round(&mut session, &row, follow_up);
                session.boards().get(&row).copied()
            })
        };
        assert_eq!(boarded(None).await, Some(42), "its start carries the board");
        assert_eq!(boarded(Some("f:1")).await, None, "a follow-up carries none");
    }

    /// The closing words of a turn without the person's words are a working
    /// note, whatever they say: weighed, never told.
    #[tokio::test]
    async fn closing_words_of_a_turn_without_the_person_s_words_are_a_working_note() {
        let kept = |turn: Option<Arc<BossTurn>>, calls: Vec<ToolInvocation>| async move {
            let mut session = Session::new("desk", "kingsley", "desk");
            session.add_assistant_message(DIAGRAM, 4);
            session.messages.last_mut().unwrap().desk = Some(DeskMark {
                note: true,
                turn: Some("c:1".into()),
                ..DeskMark::default()
            });
            let done = RunResult {
                tool_invocations: calls,
                ..result(DIAGRAM, &[])
            };
            crate::boss::hands::within_boss_turn(turn, async move {
                weigh(&mut session, &done);
                session.messages.last().unwrap().desk.clone().unwrap()
            })
            .await
        };
        let quiet = || Some(BossTurn::new("c:1".into(), &[notice(NoticeKind::TurnEnd)]));
        let read = kept(
            quiet(),
            vec![call("data.query", serde_json::json!({ "sql": "select 1" }))],
        )
        .await;
        assert!(read.note && !read.told, "{read:?}");
        assert_eq!(read.weight, Some(Weight::Routine));
        let acted = kept(
            quiet(),
            vec![call(
                "linear.issue_update",
                serde_json::json!({ "id": "t" }),
            )],
        )
        .await;
        assert!(acted.note && !acted.told, "{acted:?}");
        assert_eq!(acted.weight, Some(Weight::Important));
        let outside = kept(None, Vec::new()).await;
        assert_eq!(outside.weight, None, "no boss turn in scope");

        let mut session = Session::new("desk", "kingsley", "desk");
        session.add_assistant_message(DIAGRAM, 4);
        let turn = BossTurn::new("c:1".into(), &[]);
        assert_eq!(closing_row(&session, &turn), None, "not of the turn");
        session.messages.last_mut().unwrap().desk = Some(DeskMark {
            note: true,
            turn: Some("c:1".into()),
            ..DeskMark::default()
        });
        assert_eq!(
            closing_row(&session, &turn).as_deref(),
            Some(session.messages[0].id.as_str())
        );
    }

    #[test]
    fn a_note_matters_when_its_turn_acted_or_was_given_what_matters() {
        let read = [
            call("crew.sessions", serde_json::json!({})),
            call("crew.read", serde_json::json!({ "session_id": "s" })),
            call(
                super::super::work::NAME,
                serde_json::json!({ "action": "list" }),
            ),
            call("crew.watch", serde_json::json!({ "action": "list" })),
            call("crew.control", serde_json::json!({ "action": "?" })),
            call("data.query", serde_json::json!({ "sql": "select 1" })),
        ];
        let quiet = BossTurn::new("c:1".into(), &[notice(NoticeKind::TurnEnd)]);
        assert_eq!(note_weight(&quiet, &read), Weight::Routine, "it only read");
        assert_eq!(
            note_weight(
                &quiet,
                &[call(
                    "linear.issue_update",
                    serde_json::json!({ "id": "t" })
                )]
            ),
            Weight::Important,
            "a tool beyond its own may have acted"
        );
        assert_eq!(
            note_weight(
                &quiet,
                &[call(
                    "crew.send",
                    serde_json::json!({ "session_id": "s", "message": "go on" })
                )]
            ),
            Weight::Important,
            "it acted, even refused"
        );
        let failed = BossTurn::new("c:1".into(), &[notice(NoticeKind::Failed)]);
        assert_eq!(
            note_weight(&failed, &read),
            Weight::Important,
            "a session failed"
        );
        quiet.followed_up("f-1", &[notice(NoticeKind::Request)]);
        assert_eq!(
            note_weight(&quiet, &read),
            Weight::Important,
            "a follow-up asked for a permission"
        );
        assert_eq!(
            note_weight(
                &BossTurn::answering_for("c:2".into(), &failed, Vec::new()),
                &read
            ),
            Weight::Important,
            "answering on, it still carries what it was given"
        );
    }
}
