//! How a boss conversation's turn ends toward the person (DW-868): a turn
//! given the person's own words answers them, whatever else it did. Its
//! closing words are a working note once it has told them, where they
//! wrote, that it finished what they asked (DW-884), when it last spoke to
//! them, or when they say again a word it told them; else they are its
//! answer to them. A turn that worked on after it last spoke to them and
//! closed with nothing to say left them unanswered, which its runner sees
//! to. Words it said between its calls after it heard them, more than a
//! line of progress, are told them as its answer too, and closing words
//! that are no more than a line of progress are then a working note
//! (DW-929).
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use parking_lot::Mutex;
use tokio::sync::{mpsc, oneshot};
use workforce_agent::runner::{ProgressEvent, RunResult, StreamDiscardReason, ToolInvocation};
use workforce_agent::security::monitor::keeps_its_own;
use workforce_common::channels::desk::{DeliveryKind, DeskMark, Weight};
use workforce_common::session::{estimate_tokens, MessageRole, Session, SessionMessage};
use workforce_core::desk::dm_thread_channel;

use super::store::{Notice, NoticeKind};
use crate::desk_crew::conversing::{route, Call};

/// The tool that tells the person a word.
const TELL: &str = "crew.tell_person";
/// The tools whose call speaks to the person: a word, a card, a reaction.
const SPEAKS: [&str; 3] = [TELL, "crew.ask_person", "crew.react"];
/// The tools that keep the boss's own books, which a turn may call after it
/// has spoken without leaving the person anything more to hear.
const KEEPS: [&str; 3] = [super::work::NAME, super::channels::NAME, "crew.watch"];
/// How long words said between a turn's calls run, past which they are
/// more than a line of progress.
const PROGRESS_CHARS: usize = 280;

/// A turn of a boss's conversation: its id, and whether it was given the
/// person's own words, at its start or in a follow-up it took.
#[derive(Debug)]
pub(crate) struct BossTurn {
    id: String,
    opened_on_person: bool,
    /// The turn it was given to answer the person's words of, which that
    /// one left unanswered.
    answers_for: Option<String>,
    /// The external ids of the follow-ups given to it that carry them.
    person_follow_ups: Mutex<HashSet<String>>,
    /// The thread of the person's DM their words it was given last were
    /// said in, where what it answers them goes.
    thread: Mutex<Option<String>>,
    /// When they said the words it was given last.
    heard_at: Mutex<Option<DateTime<Utc>>>,
    /// Whether it was given a notice that matters ([`super::dm::weight`]).
    given_important: AtomicBool,
    /// The first of what it said between its calls once it had the
    /// person's words, by its place in `said`: as it took them in, else as
    /// they were given it.
    heard_from: Mutex<Option<usize>>,
    /// Where in `said` it was when it was first given their words in a
    /// follow-up.
    given_from: Mutex<Option<usize>>,
    /// The words it is saying between its calls, as they stream.
    saying: Mutex<String>,
    /// The words it said between its calls, each run of them as it ended.
    said: Mutex<Vec<Said>>,
    /// Those of them [`keep`] kept as its answers to the person, for its
    /// runner to tell them: how it closed is weighed by them.
    kept: Mutex<Vec<Reply>>,
}

/// How many of a boss turn's progress events wait to be heard.
const HEARD_BUFFER: usize = 64;

/// A boss turn hearing its own progress on the way ([`BossTurn::hear`]),
/// in the turn's own task, so what it kept is heard whole before it is
/// saved.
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

impl BossTurn {
    /// Turn `id`, begun on `given`.
    pub(crate) fn new(id: String, given: &[Notice]) -> Arc<Self> {
        let turn = Self::opened(id, carries_person(given));
        turn.heard_in(given);
        turn.weighed(given);
        turn
    }

    /// Turn `id`, begun on the person's words when `on_person`.
    pub(crate) fn opened(id: String, on_person: bool) -> Arc<Self> {
        Arc::new(Self {
            opened_on_person: on_person,
            heard_from: Mutex::new(on_person.then_some(0)),
            ..Self::bare(id)
        })
    }

    fn bare(id: String) -> Self {
        Self {
            id,
            opened_on_person: false,
            answers_for: None,
            person_follow_ups: Mutex::default(),
            thread: Mutex::default(),
            heard_at: Mutex::default(),
            given_important: AtomicBool::default(),
            heard_from: Mutex::default(),
            given_from: Mutex::default(),
            saying: Mutex::default(),
            said: Mutex::default(),
            kept: Mutex::default(),
        }
    }

    /// Turn `id`, given to answer the person's words `unanswered` heard and
    /// closed on without a word to them, where that one would have.
    pub(crate) fn answering_for(id: String, unanswered: &Self) -> Arc<Self> {
        Arc::new(Self {
            opened_on_person: true,
            answers_for: Some(unanswered.id.clone()),
            thread: Mutex::new(unanswered.thread()),
            heard_at: Mutex::new(unanswered.heard_at()),
            given_important: AtomicBool::new(unanswered.given_important.load(Ordering::Relaxed)),
            heard_from: Mutex::new(Some(0)),
            ..Self::bare(id)
        })
    }

    pub(crate) fn id(&self) -> &str {
        &self.id
    }

    /// The thread of the person's DM it answers them in, if any.
    pub(crate) fn thread(&self) -> Option<String> {
        self.thread.lock().clone()
    }

    /// Whether it answers the person in `session`: their DM, or the thread
    /// of it that is a child's own session.
    fn answers_in(&self, session: &Session) -> bool {
        self.thread()
            .is_none_or(|thread| session.channel == dm_thread_channel(&thread))
    }

    /// When the person said the words it was given last.
    pub(crate) fn heard_at(&self) -> Option<DateTime<Utc>> {
        *self.heard_at.lock()
    }

    /// The turns whose given words it answers: its own, and those of the
    /// turn it was given to answer for.
    pub(crate) fn answering(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.id.as_str()).chain(self.answers_for.as_deref())
    }

    /// `given`, given to the turn as the follow-up known as `external_id`.
    pub(crate) fn followed_up(&self, external_id: &str, given: &[Notice]) {
        if carries_person(given) {
            self.person_follow_ups
                .lock()
                .insert(external_id.to_string());
            let from = self.said.lock().len();
            self.given_from.lock().get_or_insert(from);
        }
        self.heard_in(given);
        self.weighed(given);
    }

    /// Notes whether `given`, given to it, carries a notice that matters.
    fn weighed(&self, given: &[Notice]) {
        if given
            .iter()
            .any(|n| super::dm::weight(n) == Weight::Important)
        {
            self.given_important.store(true, Ordering::Relaxed);
        }
    }

    /// Answers the person where the last of their words in `given` were
    /// said, when it carries any.
    fn heard_in(&self, given: &[Notice]) {
        if let Some(last) = given
            .iter()
            .rev()
            .find(|n| n.notice.kind == NoticeKind::Person)
        {
            *self.thread.lock() = super::person::thread_of(&last.notice.dedupe);
            *self.heard_at.lock() = Some(last.notice.at);
        }
    }

    /// Whether the turn that left `result` took the person's own words in
    /// a follow-up.
    fn took_person(&self, result: &RunResult) -> bool {
        let follow_ups = self.person_follow_ups.lock();
        result
            .injected_user_messages
            .iter()
            .filter_map(|m| m.external_id.as_deref())
            .any(|id| follow_ups.contains(id))
    }

    /// Whether `calls` told the person, where it answers them, that it
    /// finished what they asked: a word told with `done`, as closes their
    /// asks there.
    fn finished(&self, calls: &[ToolInvocation]) -> bool {
        let thread = self.thread();
        tells(calls)
            .filter(|call| call.input["done"].as_bool() == Some(true))
            .any(|call| {
                call.input["thread"].as_str().is_none_or(|place| {
                    thread
                        .as_deref()
                        .map_or(place == super::person::DM, |t| t == place)
                })
            })
    }

    /// Notes what the turn says between its calls from `event`, one of its
    /// progress: a run of words is said between its calls once a call, or a
    /// further round taking its place, follows it, or the turn takes in a
    /// follow-up. Words the turn takes back are none, and those it closes
    /// on are its closing words.
    fn hear(&self, event: &ProgressEvent) {
        match event {
            ProgressEvent::StreamDelta { text } => self.saying.lock().push_str(text),
            ProgressEvent::StreamDiscard {
                reason: StreamDiscardReason::Superseded,
            }
            | ProgressEvent::ToolStart { .. } => self.ended_saying(),
            ProgressEvent::StreamDiscard { .. } => self.saying.lock().clear(),
            ProgressEvent::InjectedMessage { .. } => {
                self.ended_saying();
                if self.given_from.lock().is_some() {
                    let from = self.said.lock().len();
                    self.heard_from.lock().get_or_insert(from);
                }
            }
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

    /// Whether the turn that left `result` heard the person: it began on
    /// their words, or took them in a follow-up.
    fn heard(&self, result: &RunResult) -> bool {
        self.opened_on_person || self.took_person(result)
    }

    /// What the turn that left `result` said between its calls that answers
    /// the person: once it heard them, more than a line of progress, and
    /// neither its closing words nor a word it told them; none once it told
    /// them an answer, or that it finished what they asked.
    fn answers_said(&self, result: &RunResult) -> Vec<Said> {
        let Some(from) = self.heard_from.lock().or(*self.given_from.lock()) else {
            return Vec::new();
        };
        let calls = &result.tool_invocations;
        let told_an_answer = tells(calls)
            .filter_map(|call| call.input.get("text").and_then(|text| text.as_str()))
            .any(more_than_progress);
        if !self.heard(result) || told_an_answer || self.finished(calls) {
            return Vec::new();
        }
        let closing = words(&result.response);
        self.said
            .lock()
            .iter()
            .skip(from)
            .filter(|said| more_than_progress(&said.text))
            .filter(|said| words(&said.text) != closing && !told_already(calls, &said.text))
            .cloned()
            .collect()
    }

    /// The answers [`keep`] kept of what the turn said between its calls,
    /// which its runner tells the person.
    pub(crate) fn told_between(&self) -> Vec<Reply> {
        self.kept.lock().clone()
    }

    /// How the turn that left `result` closed toward the person. Where a
    /// follow-up of theirs came among its calls is unknown, so a word it
    /// told them finished answers no turn that took one.
    pub(crate) fn closing(&self, result: &RunResult) -> Closing {
        let calls = &result.tool_invocations;
        let said = result.response.trim();
        let took = self.took_person(result);
        let answered_between = !self.kept.lock().is_empty();
        match (self.heard(result), last_turn(calls), said.is_empty()) {
            (false, ..) | (true, Some(Last::Spoke), _) | (true, None, true) => Closing::Note,
            (true, ..) if answered_between && !more_than_progress(said) => Closing::Note,
            (true, ..) if !took && self.finished(calls) => Closing::Note,
            (true, _, false) if told_already(calls, said) => Closing::Note,
            (true, _, false) => Closing::Told,
            (true, Some(Last::Worked), true) => Closing::Unsaid,
        }
    }
}

/// What a turn last turned to, its own books aside.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Last {
    /// The person, in a call that reached them now.
    Spoke,
    /// Its work, or a word to the person that didn't reach them now:
    /// refused, held for the roundup, kept for when they ask, or asked
    /// already.
    Worked,
}

/// How a turn closed toward the person.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Closing {
    /// Its closing words are a working note: it had nothing of theirs to
    /// answer, or it answered them already.
    Note,
    /// Its closing words answer the person, and are told them.
    Told,
    /// It heard the person and closed without a word to them.
    Unsaid,
}

/// A turn's closing words, as its DM keeps them, and the thread of the DM
/// they answer the person in, if any.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Reply {
    pub id: String,
    pub text: String,
    pub thread: Option<String>,
}

impl Reply {
    /// The closing words turn `turn` kept in `session`: its own row, never
    /// one it delivered there on the way (a word told, a card), and only
    /// when it said something.
    pub(crate) fn of(session: &Session, turn: &BossTurn) -> Option<Self> {
        session
            .messages
            .iter()
            .rev()
            .find(|m| {
                m.role == MessageRole::Assistant
                    && !m.content.trim().is_empty()
                    && m.desk.as_ref().is_some_and(|mark| {
                        mark.delivery.is_none() && mark.turn.as_deref() == Some(turn.id())
                    })
            })
            .map(|m| Self {
                id: m.id.clone(),
                text: m.content.clone(),
                thread: turn.thread(),
            })
    }
}

/// What a turn is given when the one before it heard the person and closed
/// without a word to them.
pub(crate) fn unanswered() -> String {
    format!(
        "{}

[Unanswered] Your last turn worked on what the person wrote but ended without \
         telling them anything after that work. Tell them now with crew.tell_person what you \
         found or did, and what is still to do.",
        crate::desk_surface::CHECK_IN
    )
}

/// What the person is told when a turn left their words unanswered and the
/// one given to answer them didn't either.
pub(crate) const UNFINISHED: &str = "I didn't finish answering you: I worked on it but stopped \
     before telling you what I found. It's still on my work list, so I'll come back to it.";

/// Whether `given` carries the person's own words.
fn carries_person(given: &[Notice]) -> bool {
    given.iter().any(|n| n.notice.kind == NoticeKind::Person)
}

/// What the turn that made `calls` last turned to, when it called anything
/// but its books.
fn last_turn(calls: &[ToolInvocation]) -> Option<Last> {
    calls
        .iter()
        .rev()
        .find(|call| !KEEPS.contains(&call.tool_name.as_str()))
        .map(|call| match speaks(call) && reached(call) {
            true => Last::Spoke,
            false => Last::Worked,
        })
}

/// Whether `call` is to the person: a word, a reaction or a card asking
/// them, never a look over or settling of what it asked.
fn speaks(call: &ToolInvocation) -> bool {
    SPEAKS.contains(&call.tool_name.as_str())
        && matches!(call.input["action"].as_str(), None | Some("ask"))
}

/// Whether `call` went through and put something new before the person
/// now.
fn reached(call: &ToolInvocation) -> bool {
    call.success && !super::deliver::went_unsent(&call.output)
}

/// The calls of `calls` that told the person a word and reached them now.
fn tells(calls: &[ToolInvocation]) -> impl Iterator<Item = &ToolInvocation> {
    calls
        .iter()
        .filter(|call| call.tool_name == TELL && reached(call))
}

/// Whether `said` is a word `calls` told the person already, said again.
fn told_already(calls: &[ToolInvocation], said: &str) -> bool {
    let said = words(said);
    tells(calls)
        .filter_map(|call| call.input.get("text").and_then(|text| text.as_str()))
        .any(|told| words(told) == said)
}

/// Whether `text` says more than a line of progress: more than a line, or
/// longer than a line of progress runs.
fn more_than_progress(text: &str) -> bool {
    let text = text.trim();
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .nth(1)
        .is_some()
        || text.chars().count() > PROGRESS_CHARS
}

/// `text`'s words, single-spaced.
fn words(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Keeps the closing words of the turn in scope that `result` left, just
/// saved last in `session` as a working note, as its told answer instead
/// when they answer the person: one row, never a note beside it. Words
/// answering them in a thread of the DM that isn't `session` stay a note
/// here, told in it. A
/// note it stays is weighed ([`note_weight`]). What it said between its
/// calls that answers them is kept before them as its told answers, for
/// its runner to tell them (in a thread, told there alone); the last word
/// told them notifies them, never each.
pub(crate) fn keep(session: &mut Session, result: &RunResult) {
    let Some(turn) = super::hands::boss_turn() else {
        return;
    };
    let noted = session.messages.last().is_some_and(|m| {
        m.role == MessageRole::Assistant && m.desk.as_ref().is_some_and(|mark| mark.note)
    });
    if !noted {
        return;
    }
    let kept = told_before_closing(session, &turn, turn.answers_said(result));
    let told_last = kept.last().map(|reply| reply.id.clone());
    *turn.kept.lock() = kept;
    let told = turn.closing(result) == Closing::Told && turn.answers_in(session);
    let notified = match told {
        true => session.messages.last().map(|m| m.id.clone()),
        false => told_last,
    };
    if let Some(mark) = session.messages.last_mut().and_then(|m| m.desk.as_mut()) {
        match told {
            true => {
                mark.note = false;
                mark.told = true;
            }
            false => mark.weight = Some(note_weight(&turn, &result.tool_invocations)),
        }
    }
    if let Some(mark) = session
        .messages
        .iter_mut()
        .rev()
        .find(|m| Some(&m.id) == notified.as_ref())
        .and_then(|m| m.desk.as_mut())
    {
        mark.notify = Some(true);
    }
}

/// Keeps `answers`, what `turn` said between its calls that answers the
/// person, in `session` before its closing words, saved last, as its told
/// answers to them, when it answers them in `session`; their replies,
/// where they are told.
fn told_before_closing(session: &mut Session, turn: &BossTurn, answers: Vec<Said>) -> Vec<Reply> {
    let thread = turn.thread();
    let told: Vec<(Reply, DateTime<Utc>)> = answers
        .into_iter()
        .map(|said| {
            let reply = Reply {
                id: uuid::Uuid::new_v4().to_string(),
                text: workforce_common::redact::redact_secrets(&said.text),
                thread: thread.clone(),
            };
            (reply, said.at)
        })
        .collect();
    if turn.answers_in(session) && !told.is_empty() {
        let rows: Vec<SessionMessage> = told
            .iter()
            .map(|(reply, at)| SessionMessage {
                id: reply.id.clone(),
                role: MessageRole::Assistant,
                content: reply.text.clone(),
                tool_data: None,
                timestamp: *at,
                tokens: estimate_tokens(&reply.text),
                external_id: None,
                attachments: None,
                trust_level: None,
                actor: None,
                desk: Some(DeskMark {
                    delivery: Some(DeliveryKind::Update),
                    told: true,
                    turn: Some(turn.id().to_string()),
                    notify: Some(false),
                    ..DeskMark::default()
                }),
            })
            .collect();
        session.total_tokens += rows.iter().map(|row| u64::from(row.tokens)).sum::<u64>();
        let closing = session.messages.len() - 1;
        session.messages.splice(closing..closing, rows);
    }
    told.into_iter().map(|(reply, _)| reply).collect()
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
pub(super) mod tests {
    use super::*;
    use workforce_agent::runner::InjectedUserMessage;
    use workforce_common::channels::desk::DeskMark;

    use uuid::Uuid;

    use crate::boss::store::{NewNotice, NoticeState};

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
        }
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

    fn call(tool: &str, success: bool) -> ToolInvocation {
        ToolInvocation {
            tool_name: tool.into(),
            input: serde_json::json!({ "text": "On it: grouping the board." }),
            output: serde_json::Value::Null,
            success,
            policy_decision: "allow".into(),
            duration_ms: 1,
            denial_reason: None,
            error: None,
        }
    }

    fn result(response: &str, calls: &[(&str, bool)], took: &[&str]) -> RunResult {
        RunResult {
            response: response.into(),
            total_usage: Default::default(),
            rounds: 1,
            tool_invocations: calls.iter().map(|(t, ok)| call(t, *ok)).collect(),
            round_details: Vec::new(),
            duration_ms: 0,
            model: String::new(),
            model_switches: Vec::new(),
            budget_capped: false,
            hit_round_cap: false,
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

    /// `result`, its tells given with `done`, in `thread` when it names one.
    fn finishing(mut result: RunResult, thread: Option<&str>) -> RunResult {
        result
            .tool_invocations
            .iter_mut()
            .filter(|call| call.tool_name == TELL)
            .for_each(|call| {
                call.input["done"] = true.into();
                if let Some(thread) = thread {
                    call.input["thread"] = thread.into();
                }
            });
        result
    }

    #[test]
    fn a_turn_the_person_spoke_in_answers_them_once() {
        let asked = BossTurn::new("c:1".into(), &[notice(NoticeKind::Person)]);
        let worked_on = [
            ("crew.tell_person", true),
            ("linear.comment_add", true),
            ("data.query", true),
        ];
        assert_eq!(
            asked.closing(&finishing(
                result(
                    "Two tickets are blocked; I noted it on both.",
                    &worked_on,
                    &[]
                ),
                None
            )),
            Closing::Note,
            "told them it finished, then worked: its closing words are never told again"
        );
        assert_eq!(
            asked.closing(&finishing(result("", &worked_on, &[]), None)),
            Closing::Note,
            "nothing is owed them once it told them it finished"
        );
        assert_eq!(
            asked.closing(&result(
                "Two tickets are blocked; I noted it on both.",
                &worked_on,
                &[]
            )),
            Closing::Told,
            "progress told on the way is no answer"
        );
        assert_eq!(
            asked.closing(&result(
                "Here are the 136 tickets by theme…",
                &[("linear.issue_list", true), ("data.query", true)],
                &[]
            )),
            Closing::Told,
            "nothing reached them: its closing words are its answer"
        );
        assert_eq!(
            asked.closing(&result(
                "Here are the 136 tickets by theme…",
                &[("crew.tell_person", false), ("data.query", true)],
                &[]
            )),
            Closing::Told,
            "a word that wasn't told reached nobody"
        );
        assert_eq!(
            asked.closing(&result("  ", &worked_on, &[])),
            Closing::Unsaid
        );
        assert_eq!(
            asked.closing(&result(
                "Grouped and told.",
                &[
                    ("data.query", true),
                    ("crew.tell_person", true),
                    ("crew.work", true),
                    ("crew.watch", true),
                ],
                &[],
            )),
            Closing::Note,
            "its books kept after it answered leave nothing unsaid"
        );
        assert_eq!(
            asked.closing(&result("", &[("crew.react", true)], &[])),
            Closing::Note
        );
        assert_eq!(
            asked.closing(&result("", &[("crew.tell_person", false)], &[])),
            Closing::Unsaid,
            "a word that wasn't told answers nothing"
        );
    }

    /// A word or card the person's settings held for the roundup or kept
    /// for when they ask never reached them: what the turn closes on is
    /// its answer, said once, and with nothing to close on it is owed one.
    #[test]
    fn a_word_or_card_their_settings_held_answers_nothing() {
        let asked = BossTurn::new("c:1".into(), &[notice(NoticeKind::Person)]);
        let held = |r: RunResult| RunResult {
            tool_invocations: r
                .tool_invocations
                .into_iter()
                .map(|call| ToolInvocation {
                    output: crate::boss::deliver::unsent_answer(
                        "Held for the 09:00 roundup.".into(),
                    ),
                    ..call
                })
                .collect(),
            ..r
        };
        let closed = "MAN-662 is closed; MAN-904 waits on your plan: say go on.";
        for speaking in ["crew.tell_person", "crew.ask_person"] {
            let spoke = [("data.query", true), (speaking, true), ("crew.work", true)];
            assert_eq!(
                asked.closing(&result(closed, &spoke, &[])),
                Closing::Note,
                "{speaking} reached them"
            );
            assert_eq!(
                asked.closing(&held(result(closed, &spoke, &[]))),
                Closing::Told,
                "{speaking} held: its closing words are its answer"
            );
            assert_eq!(
                asked.closing(&held(result("", &spoke, &[]))),
                Closing::Unsaid,
                "{speaking} held, and nothing to close on"
            );
        }
        let worked_on = [("crew.tell_person", true), ("linear.issue_list", true)];
        assert_eq!(
            asked.closing(&held(finishing(result(closed, &worked_on, &[]), None))),
            Closing::Told,
            "a held word said finished finishes nothing"
        );
        assert_eq!(
            asked.closing(&held(result(
                " On it: grouping the board. ",
                &worked_on,
                &[]
            ))),
            Closing::Told,
            "closing words that say again a held word are the first to reach them"
        );
    }

    /// Looking over or settling what it asked the person says nothing to
    /// them: only a card asked of them does.
    #[test]
    fn a_look_over_its_asks_answers_nothing() {
        let asked = BossTurn::new("c:1".into(), &[notice(NoticeKind::Person)]);
        let closed = "Nothing of yours is still open.";
        let after = |action: Option<&str>| {
            let mut r = result(closed, &[("crew.ask_person", true)], &[]);
            if let Some(action) = action {
                r.tool_invocations[0].input["action"] = action.into();
            }
            asked.closing(&r)
        };
        assert_eq!(after(None), Closing::Note, "asked them");
        assert_eq!(after(Some("ask")), Closing::Note, "asked them");
        assert_eq!(after(Some("open")), Closing::Told, "looked over its asks");
        assert_eq!(after(Some("settle")), Closing::Told, "settled one");
    }

    #[test]
    fn a_turn_that_did_nothing_and_said_nothing_chose_to_leave_it_there() {
        let thanked = BossTurn::new("c:1".into(), &[notice(NoticeKind::Person)]);
        assert_eq!(thanked.closing(&result("", &[], &[])), Closing::Note);
        assert_eq!(
            thanked.closing(&result("", &[("crew.work", true)], &[])),
            Closing::Note,
            "its books alone are no work for them"
        );
        assert_eq!(
            thanked.closing(&result("You're welcome.", &[], &[])),
            Closing::Told,
            "words it closed on with nothing done are its answer"
        );
    }

    #[test]
    fn closing_words_that_say_again_what_it_told_them_are_a_note() {
        let asked = BossTurn::new("c:1".into(), &[notice(NoticeKind::Person)]);
        let worked_on = [("crew.tell_person", true), ("linear.issue_list", true)];
        assert_eq!(
            asked.closing(&result(" On it:\ngrouping  the board. ", &worked_on, &[])),
            Closing::Note,
            "never told twice"
        );
        assert_eq!(
            asked.closing(&result(
                "On it: grouping the board. 3 themes.",
                &worked_on,
                &[]
            )),
            Closing::Told,
            "more than it told them is an answer"
        );
    }

    #[test]
    fn a_word_told_them_finished_answers_only_where_they_wrote_and_before_no_follow_up() {
        let worked_on = [("crew.tell_person", true), ("linear.issue_list", true)];
        let answer = "And the epics are on track.";
        let in_thread = BossTurn::new("c:1".into(), &[said_in("thread:p-1:m1")]);
        let finished_in = |thread| finishing(result(answer, &worked_on, &[]), thread);
        assert_eq!(in_thread.closing(&finished_in(Some("p-1"))), Closing::Note);
        assert_eq!(
            in_thread.closing(&finished_in(Some("dm"))),
            Closing::Told,
            "finished where they didn't write"
        );
        let in_dm = BossTurn::new("c:1".into(), &[said_in("dm:m1")]);
        assert_eq!(in_dm.closing(&finished_in(Some("dm"))), Closing::Note);
        assert_eq!(in_dm.closing(&finished_in(Some("p-1"))), Closing::Told);

        let round = BossTurn::new("c:2".into(), &[notice(NoticeKind::Person)]);
        round.followed_up("boss:c:2:1", &[notice(NoticeKind::Person)]);
        let took = ["boss:c:2:1"];
        assert_eq!(
            round.closing(&finishing(result(answer, &worked_on, &took), None)),
            Closing::Told,
            "its word may have come before their follow-up"
        );
        assert_eq!(
            round.closing(&finishing(
                result("On it: grouping the board.", &worked_on, &took),
                None
            )),
            Closing::Note,
            "said again"
        );
        assert_eq!(
            round.closing(&result(
                answer,
                &[("linear.issue_list", true), ("crew.tell_person", true)],
                &took
            )),
            Closing::Note,
            "told last"
        );
    }

    #[test]
    fn the_turn_given_to_answer_what_one_left_unanswered_answers_it_once() {
        let unanswered = BossTurn::new("c:1".into(), &[notice(NoticeKind::Person)]);
        assert_eq!(
            unanswered.closing(&result("", &[("data.query", true)], &[])),
            Closing::Unsaid
        );
        let again = BossTurn::answering_for("c:2".into(), &unanswered);
        let told_then_worked = [("crew.tell_person", true), ("crew.github", true)];
        assert_eq!(
            again.closing(&finishing(
                result("Both wait on review.", &told_then_worked, &[]),
                None
            )),
            Closing::Note,
            "told them it finished, its closing words are a note"
        );
        assert_eq!(
            again.closing(&result(
                "Both wait on review.",
                &[("crew.github", true)],
                &[]
            )),
            Closing::Told
        );
        assert_eq!(
            again.closing(&finishing(result("", &told_then_worked, &[]), None)),
            Closing::Note
        );
        assert_eq!(
            again.closing(&result("", &told_then_worked, &[])),
            Closing::Unsaid,
            "worked on after it told them progress, it still owes them what it found"
        );
    }

    #[test]
    fn a_turn_of_crew_notices_alone_closes_on_a_note_until_it_takes_the_person_s_follow_up() {
        let round = BossTurn::new("c:2".into(), &[notice(NoticeKind::TurnEnd)]);
        assert_eq!(
            round.closing(&result("Merged #618.", &[("crew.github", true)], &[])),
            Closing::Note
        );
        round.followed_up("boss:c:2:1", &[notice(NoticeKind::TurnEnd)]);
        round.followed_up("boss:c:2:2", &[notice(NoticeKind::Person)]);
        let merged = [("crew.github", true)];
        assert_eq!(
            round.closing(&result("", &merged, &["boss:c:2:1"])),
            Closing::Note,
            "a follow-up of the crew's alone"
        );
        assert_eq!(
            round.closing(&result("", &merged, &["boss:c:2:1", "boss:c:2:2"])),
            Closing::Unsaid
        );
    }

    #[test]
    fn a_note_matters_when_its_turn_acted_or_was_given_what_matters() {
        let acting = |tool: &str, input: serde_json::Value| ToolInvocation {
            input,
            ..call(tool, false)
        };
        let read = [
            acting("crew.sessions", serde_json::json!({})),
            acting("crew.read", serde_json::json!({ "session_id": "s" })),
            acting(
                super::super::work::NAME,
                serde_json::json!({ "action": "list" }),
            ),
            acting("crew.watch", serde_json::json!({ "action": "list" })),
            acting("crew.control", serde_json::json!({ "action": "?" })),
            acting("data.query", serde_json::json!({ "sql": "select 1" })),
        ];
        let quiet = BossTurn::new("c:1".into(), &[notice(NoticeKind::TurnEnd)]);
        assert_eq!(note_weight(&quiet, &read), Weight::Routine, "it only read");
        assert_eq!(
            note_weight(
                &quiet,
                &[acting(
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
                &[acting(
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
            note_weight(&BossTurn::answering_for("c:2".into(), &failed), &read),
            Weight::Important,
            "answering on, it still carries what it was given"
        );
    }

    /// What a turn streamed: each of `said` the words it said before the
    /// calls it then made, by name, and its closing words last.
    fn streamed(turn: &BossTurn, said: &[(&str, &[&str])], closing: &str) {
        let delta = |text: &str| ProgressEvent::StreamDelta { text: text.into() };
        said.iter()
            .flat_map(|(text, calls)| {
                std::iter::once(delta(text)).chain(calls.iter().map(|name| {
                    ProgressEvent::ToolStart {
                        name: (*name).into(),
                        round: 1,
                        detail: String::new(),
                    }
                }))
            })
            .chain([
                delta(closing),
                ProgressEvent::AnswerSettled,
                ProgressEvent::Done {
                    rounds: 2,
                    input_tokens: 0,
                    output_tokens: 0,
                    cache_read_tokens: 0,
                    tool_count: 0,
                },
            ])
            .for_each(|event| turn.hear(&event));
    }

    const LOOKING: &str = "Pulling the live status of all 35 tickets to draw the diagram.";
    const DIAGRAM: &str = "Here is the build, by status:\n\n```mermaid\nflowchart LR\n  A[Done] --> B[In progress]\n```";
    const PLAN: &str = "I'll check:\n- the board\n- the PRs";
    const PR_NOTE: &str = "Working note: PR #12 merged; its ticket is Done.";
    const GATHER: [&str; 7] = [
        "system.enable_skill",
        "system.enable_skill",
        "linear.issue_children",
        "linear.issue_list",
        "data.query",
        "data.query",
        "crew.work",
    ];
    const PR_WORK: [&str; 2] = ["linear.issue_update", "linear.comment_add"];

    /// The person's question given with a watch's end, answered between its
    /// calls with a diagram, then the merged pull request seen to.
    fn asked_with_a_watch_end() -> (Arc<BossTurn>, RunResult) {
        let turn = BossTurn::new(
            "c:1".into(),
            &[said_in("dm:m1"), notice(NoticeKind::WatchEnd)],
        );
        streamed(&turn, &[(LOOKING, &GATHER), (DIAGRAM, &PR_WORK)], PR_NOTE);
        let calls: Vec<(&str, bool)> = GATHER.iter().chain(&PR_WORK).map(|t| (*t, true)).collect();
        (turn, result(PR_NOTE, &calls, &[]))
    }

    fn texts(said: Vec<Said>) -> Vec<String> {
        said.into_iter().map(|s| s.text).collect()
    }

    /// The DM `turn` left closing on `done`, its closing words kept as
    /// [`keep`] keeps them, what it told between its calls, and `done`.
    async fn kept_in_dm(turn: Arc<BossTurn>, done: RunResult) -> (Session, Vec<Reply>, RunResult) {
        kept_in("desk", turn, done).await
    }

    /// As [`kept_in_dm`], in the session of `channel`.
    async fn kept_in(
        channel: &str,
        turn: Arc<BossTurn>,
        done: RunResult,
    ) -> (Session, Vec<Reply>, RunResult) {
        let mut session = Session::new(channel, "person", "desk");
        session.add_user_message("draw me the work by status", None);
        session.add_assistant_message(&done.response, 4);
        session.messages.last_mut().unwrap().desk = Some(DeskMark {
            note: true,
            turn: Some(turn.id().to_string()),
            ..DeskMark::default()
        });
        crate::boss::hands::within_boss_turn(Some(Arc::clone(&turn)), async move {
            keep(&mut session, &done);
            (session, turn.told_between(), done)
        })
        .await
    }

    #[test]
    fn what_a_turn_said_between_its_calls_once_it_heard_the_person_answers_them() {
        let (turn, done) = asked_with_a_watch_end();
        assert_eq!(
            texts(turn.answers_said(&done)),
            [DIAGRAM],
            "progress, and its closing words, are no answer between its calls"
        );

        let crew_only = BossTurn::new("c:2".into(), &[notice(NoticeKind::WatchEnd)]);
        streamed(&crew_only, &[(DIAGRAM, &PR_WORK)], PR_NOTE);
        assert!(
            crew_only.answers_said(&done).is_empty(),
            "nothing of the person's to answer"
        );

        let told = BossTurn::new("c:3".into(), &[said_in("dm:m1")]);
        streamed(&told, &[(DIAGRAM, &["crew.tell_person"])], "");
        let mut tell = result("", &[("crew.tell_person", true)], &[]);
        tell.tool_invocations[0].input["text"] = DIAGRAM.into();
        assert!(
            told.answers_said(&tell).is_empty(),
            "a word told them is told once"
        );

        let planned = BossTurn::new("c:5".into(), &[said_in("dm:m1")]);
        streamed(&planned, &[(PLAN, &["crew.tell_person"])], "");
        assert!(
            planned.answers_said(&tell).is_empty(),
            "its plan is no answer once it told them one"
        );
        assert!(
            planned
                .answers_said(&finishing(
                    result("", &[("crew.tell_person", true)], &[]),
                    None
                ))
                .is_empty(),
            "nor once it told them it finished"
        );

        let closed_on_it = BossTurn::new("c:4".into(), &[said_in("dm:m1")]);
        streamed(&closed_on_it, &[(LOOKING, &GATHER)], DIAGRAM);
        assert!(closed_on_it
            .answers_said(&result(DIAGRAM, &[("data.query", true)], &[]))
            .is_empty());
    }

    #[test]
    fn what_a_turn_said_before_the_person_s_follow_up_or_took_back_answers_nothing() {
        let round = BossTurn::new("c:1".into(), &[notice(NoticeKind::WatchEnd)]);
        streamed(&round, &[(DIAGRAM, &PR_WORK)], "");
        round.followed_up("boss:c:1:1", &[said_in("dm:m1")]);
        streamed(
            &round,
            &[("And the epics:\n- two open", &["data.query"])],
            PR_NOTE,
        );
        let took = result(PR_NOTE, &[("data.query", true)], &["boss:c:1:1"]);
        assert_eq!(
            texts(round.answers_said(&took)),
            ["And the epics:\n- two open"],
            "only what it said once it had their words"
        );
        assert!(
            round.answers_said(&result(PR_NOTE, &[], &[])).is_empty(),
            "a follow-up it never took"
        );

        let lagged = BossTurn::new("c:3".into(), &[notice(NoticeKind::WatchEnd)]);
        lagged.hear(&ProgressEvent::StreamDelta {
            text: DIAGRAM.into(),
        });
        lagged.followed_up("boss:c:3:1", &[said_in("dm:m1")]);
        lagged.hear(&ProgressEvent::InjectedMessage { count: 1 });
        streamed(
            &lagged,
            &[("And the epics:\n- two open", &["data.query"])],
            PR_NOTE,
        );
        assert_eq!(
            texts(lagged.answers_said(&result(PR_NOTE, &[("data.query", true)], &["boss:c:3:1"]))),
            ["And the epics:\n- two open"],
            "what it said before it took their words in, however late heard"
        );

        let rounds = BossTurn::new("c:2".into(), &[said_in("dm:m1")]);
        [
            ProgressEvent::StreamDelta {
                text: DIAGRAM.into(),
            },
            ProgressEvent::StreamDiscard {
                reason: StreamDiscardReason::Superseded,
            },
            ProgressEvent::StreamDelta {
                text: "garbled\ncall".into(),
            },
            ProgressEvent::StreamDiscard {
                reason: StreamDiscardReason::Retry,
            },
            ProgressEvent::StreamDelta {
                text: "cut\npart-way".into(),
            },
            ProgressEvent::StreamDiscard {
                reason: StreamDiscardReason::Interrupted,
            },
            ProgressEvent::StreamDelta {
                text: "Noted.".into(),
            },
            ProgressEvent::AnswerSettled,
        ]
        .iter()
        .for_each(|event| rounds.hear(event));
        assert_eq!(
            texts(rounds.answers_said(&result("Noted.", &[("crew.work", true)], &[]))),
            [DIAGRAM],
            "a round a further one took the place of said it; a retried or cut one didn't"
        );
    }

    #[tokio::test]
    async fn an_answer_said_between_its_calls_is_kept_told_before_its_closing_note() {
        let (turn, done) = asked_with_a_watch_end();
        let (session, answers, done) = kept_in_dm(Arc::clone(&turn), done).await;
        let [.., answer, closing] = session.messages.as_slice() else {
            panic!("{:?}", session.messages);
        };
        assert_eq!(answer.content, DIAGRAM);
        let told = answer.desk.clone().unwrap();
        assert!(
            told.told && !told.note && told.weight.is_none(),
            "never hidden: {told:?}"
        );
        assert_eq!(told.notify, Some(true), "the last word told them notifies");
        assert_eq!(told.turn.as_deref(), Some("c:1"));
        let note = closing.desk.clone().unwrap();
        assert!(
            note.note && !note.told,
            "the PR's words stay a note: {note:?}"
        );
        assert_eq!(
            note.weight,
            Some(Weight::Important),
            "weighed as the updates say"
        );
        assert_eq!(
            turn.closing(&done),
            Closing::Note,
            "the merged PR's words after the answer are never the reply"
        );
        assert_eq!(
            answers,
            [Reply {
                id: answer.id.clone(),
                text: DIAGRAM.into(),
                thread: None
            }]
        );
        assert_eq!(
            Reply::of(&session, &turn).unwrap().text,
            PR_NOTE,
            "the closing row is still the turn's own"
        );

        let threaded = BossTurn::new("c:1".into(), &[said_in("thread:p-1:m1")]);
        streamed(
            &threaded,
            &[(LOOKING, &GATHER), (DIAGRAM, &PR_WORK)],
            PR_NOTE,
        );
        let (session, answers, _) =
            kept_in_dm(threaded, result(PR_NOTE, &[("data.query", true)], &[])).await;
        assert_eq!(
            session.messages.len(),
            2,
            "told in their thread, never in the DM"
        );
        assert_eq!(answers.len(), 1);
        assert_eq!(answers[0].thread.as_deref(), Some("p-1"));
        assert_eq!(answers[0].text, DIAGRAM);
    }

    #[tokio::test]
    async fn a_threads_own_conversation_tells_its_answers_in_its_session() {
        const ANSWER: &str = "Two tickets are blocked:\n- the login fix\n- the export";
        let turn = BossTurn::new("c:1".into(), &[said_in("thread:p-1:m1")]);
        streamed(&turn, &[(LOOKING, &GATHER), (DIAGRAM, &PR_WORK)], ANSWER);
        let done = result(ANSWER, &[("data.query", true)], &[]);
        let (session, answers, done) =
            kept_in(&dm_thread_channel("p-1"), Arc::clone(&turn), done).await;
        assert_eq!(turn.closing(&done), Closing::Told);
        assert_eq!(answers.len(), 1);
        assert_eq!(answers[0].text, DIAGRAM);
        let between = session
            .messages
            .iter()
            .find(|m| m.id == answers[0].id)
            .expect("kept in the thread, where its runner announces it");
        assert!(between.desk.as_ref().is_some_and(|mark| mark.told));
        let reply = Reply::of(&session, &turn).expect("its answer is found");
        assert_eq!(reply.text, ANSWER);
        let mark = session.messages.last().unwrap().desk.clone().unwrap();
        assert!(mark.told && !mark.note, "told, never a note: {mark:?}");

        let elsewhere = BossTurn::new("c:1".into(), &[said_in("thread:p-2:m1")]);
        streamed(&elsewhere, &[(LOOKING, &GATHER)], ANSWER);
        let (session, _, _) = kept_in(
            &dm_thread_channel("p-1"),
            elsewhere,
            result(ANSWER, &[("data.query", true)], &[]),
        )
        .await;
        assert!(
            session.messages.last().unwrap().desk.as_ref().unwrap().note,
            "another thread's answer is told there"
        );
    }

    #[tokio::test]
    async fn closing_words_that_answer_stay_its_reply_beside_what_it_said_between_its_calls() {
        const ANSWER: &str = "Two tickets are blocked:\n- the login fix\n- the export";
        let turn = BossTurn::new("c:1".into(), &[said_in("dm:m1")]);
        streamed(&turn, &[(PLAN, &GATHER)], ANSWER);
        let done = result(ANSWER, &[("data.query", true)], &[]);
        let (session, answers, done) = kept_in_dm(Arc::clone(&turn), done).await;
        assert_eq!(answers.len(), 1, "its plan shows, never hidden");
        assert_eq!(
            turn.closing(&done),
            Closing::Told,
            "its answer is never a note"
        );
        let marks: Vec<(String, bool, bool, Option<bool>)> = session.messages[1..]
            .iter()
            .map(|m| {
                let mark = m.desk.clone().unwrap();
                (m.content.clone(), mark.told, mark.note, mark.notify)
            })
            .collect();
        assert_eq!(
            marks,
            [
                (PLAN.to_string(), true, false, Some(false)),
                (ANSWER.to_string(), true, false, Some(true)),
            ],
            "the person is notified once, of its answer"
        );

        const LONG_NOTE: &str = "PR #12 merged:\n- its ticket is Done\n- the watch ended";
        let turn = BossTurn::new(
            "c:1".into(),
            &[said_in("dm:m1"), notice(NoticeKind::WatchEnd)],
        );
        streamed(&turn, &[(LOOKING, &GATHER), (DIAGRAM, &PR_WORK)], LONG_NOTE);
        let calls: Vec<(&str, bool)> = GATHER.iter().chain(&PR_WORK).map(|t| (*t, true)).collect();
        let (session, _, _) = kept_in_dm(turn, result(LONG_NOTE, &calls, &[])).await;
        let marks: Vec<(String, bool, Option<bool>)> = session.messages[1..]
            .iter()
            .map(|m| {
                let mark = m.desk.clone().unwrap();
                (m.content.clone(), mark.told, mark.notify)
            })
            .collect();
        assert_eq!(
            marks,
            [
                (DIAGRAM.to_string(), true, Some(false)),
                (LONG_NOTE.to_string(), true, Some(true)),
            ],
            "closing words more than a line stay told, after the answer"
        );
    }

    #[tokio::test]
    async fn a_turn_that_answered_between_its_calls_and_closed_on_nothing_left_no_one_unanswered() {
        let turn = BossTurn::new("c:1".into(), &[said_in("dm:m1")]);
        streamed(&turn, &[(DIAGRAM, &PR_WORK)], "");
        let done = result("", &[("linear.issue_update", true)], &[]);
        assert_eq!(
            turn.closing(&done),
            Closing::Unsaid,
            "nothing told them until its answer is kept"
        );
        let (_, answers, done) = kept_in_dm(Arc::clone(&turn), done).await;
        assert_eq!(answers.len(), 1);
        assert_eq!(turn.closing(&done), Closing::Note);
    }

    #[tokio::test]
    async fn a_boss_turn_hears_all_it_said_before_its_answer_is_kept() {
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
        assert_eq!(texts(turn.answers_said(&result("", &[], &[]))), [DIAGRAM]);
        drop(heard);
        assert_eq!(shown.await.unwrap(), 2, "passed on, each once");

        let (onward, _shown) = mpsc::channel(1);
        let (_, outside) = Hearing::tap(onward);
        outside.caught_up().await;
    }

    #[tokio::test]
    async fn closing_words_that_answer_are_kept_told_never_as_a_note_beside_them() {
        let noted = || {
            let mut session = Session::new("desk", "kingsley", "desk");
            session.add_assistant_message("Here is the summary.", 4);
            session.messages.last_mut().unwrap().desk = Some(DeskMark {
                note: true,
                turn: Some("c:1".into()),
                ..DeskMark::default()
            });
            session
        };
        let kept_after = |turn: Option<Arc<BossTurn>>, answered: RunResult| {
            let mut session = noted();
            async move {
                crate::boss::hands::within_boss_turn(turn, async move {
                    keep(&mut session, &answered);
                    session.messages.last().unwrap().desk.clone().unwrap()
                })
                .await
            }
        };

        let kept = |turn: Option<Arc<BossTurn>>| {
            kept_after(
                turn,
                result("Here is the summary.", &[("data.query", true)], &[]),
            )
        };
        let told = kept(Some(BossTurn::opened("c:1".into(), true))).await;
        assert!(told.told && !told.note, "{told:?}");
        let finished_before = kept_after(
            Some(BossTurn::opened("c:1".into(), true)),
            finishing(
                result(
                    "Here is the summary.",
                    &[("crew.tell_person", true), ("data.query", true)],
                    &[],
                ),
                None,
            ),
        )
        .await;
        assert!(
            finished_before.note && !finished_before.told,
            "told them it finished already, a note: {finished_before:?}"
        );
        let crew_only = kept(Some(BossTurn::opened("c:1".into(), false))).await;
        assert!(crew_only.note && !crew_only.told, "{crew_only:?}");
        assert_eq!(
            crew_only.weight,
            Some(Weight::Routine),
            "weighed as it stays"
        );
        assert_eq!(told.weight, None, "a word to the person is never hidden");
        let outside = kept(None).await;
        assert!(
            outside.note && !outside.told,
            "no boss turn in scope: {outside:?}"
        );
        let threaded = BossTurn::new("c:1".into(), &[said_in("dm:m0"), said_in("thread:p-1:m1")]);
        assert_eq!(threaded.thread().as_deref(), Some("p-1"));
        let in_thread = kept(Some(Arc::clone(&threaded))).await;
        assert!(
            in_thread.note && !in_thread.told,
            "told in their thread, a note in the DM: {in_thread:?}"
        );
        threaded.followed_up("f-1", &[said_in("dm:m2")]);
        assert_eq!(threaded.thread(), None, "they wrote in the DM last");
        let again = BossTurn::answering_for(
            "c:2".into(),
            &BossTurn::new("c:1".into(), &[said_in("thread:p-1:m1")]),
        );
        assert_eq!(again.thread().as_deref(), Some("p-1"));
    }
}
