//! Agents' turns, as activity: a [`TurnHost`] that runs the turn loop it
//! wraps unchanged and records each turn's start (a line of what was asked)
//! and end (a line of the answer, the question it asks the person, or the
//! failure), from the digest helpers — no model call of its own. Turns of a
//! hub without the desk pass straight through.

use std::sync::atomic::Ordering;
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use eyre::Result;
use serde_json::json;
use tokio::sync::mpsc;
use workforce_agent::runner::ProgressEvent;
use workforce_common::channels::DESK_CHANNEL;
use workforce_common::session::SessionAttachment;
use workforce_desk::crew::{self, Event, Kind, Party};
use workforce_desk::floor::{Outcome, Place};

use super::{CrewHub, Running, CHECK_IN};
use crate::desk_floor::Origin;
use crate::floor::agents::AgentTurn;
use crate::hosts::TurnHost;
use crate::serve::{AgentService, IsolatedRun, MessageProgress, RunAuthor, TurnInbox, TurnOutcome};

/// The turn loop `T`, with its turns recorded for the crew.
pub struct Observed<T>(pub T);

/// One turn being recorded.
pub(super) struct Track {
    crew: Arc<CrewHub>,
    key: String,
    party: Party,
    task: Option<String>,
    hop: i16,
    /// The overseer's own turn in its DM: not activity, but what its
    /// answer mentions is kept.
    manager_session: Option<String>,
    /// Another agent's reply in its DM, by session: kept in `dm_turns`
    /// while it runs.
    dm_session: Option<String>,
    /// The picture's key for this turn (`super::picture`): ended with it.
    deciding: Option<String>,
    /// The person's own turn in the boss's DM, counted while it runs: no
    /// crew turn of the boss's starts meanwhile ([`super::mind`]).
    _person: Option<super::mind::PersonTurn>,
    /// The room the turn was asked in (or answers to), and the message it
    /// answers, stamped on each of its events.
    place: Option<Place>,
    message: Option<uuid::Uuid>,
    /// A boss's line or work turn: its end is held, by boss, channel and
    /// the turn's number among those begun, for its caller to say once it
    /// knows whether the turn did anything.
    held: Option<(String, String, u64)>,
    done: bool,
}

fn line(text: &str) -> Option<String> {
    crate::session_digest::first_sentence(text)
}

impl CrewHub {
    /// One of the turns running in another agent's DM `sid` ended: what
    /// waited on the reply may go once none runs.
    fn dm_turn_ended(&self, sid: &str) {
        let mut turns = self.dm_turns.lock();
        if let Some(n) = turns.get_mut(sid) {
            *n -= 1;
            if *n == 0 {
                turns.remove(sid);
            }
        }
        drop(turns);
        self.update_poke.notify_one();
    }

    /// Starts recording a turn of `service`'s, unless it is one the crew
    /// leaves out.
    pub(super) fn track(
        &self,
        service: &AgentService,
        channel: &str,
        user: &str,
        message: &str,
        session_id: Option<&str>,
        (place, asked): (Option<Place>, Option<uuid::Uuid>),
    ) -> Option<Track> {
        // Housekeeping: heartbeat checks and monitors report to their own
        // channels; they are not the crew's work.
        if !workforce_common::subscription::personalizes_prompt(user) {
            return None;
        }
        let agent_id = service.agent_id.as_str().to_string();
        let overseer = self.overseer_named(service.agent_id.as_str()).is_some();
        let party = Party::agent(&agent_id, &super::name_of(service));
        let hop = session_id
            .and_then(|sid| self.hops.lock().remove(sid))
            .unwrap_or(0);
        let mut deciding = None;
        if let (true, Some(sid)) = (overseer, session_id) {
            // The person's word lands first: in the picture before anything
            // of this turn's is done. Then the turn decides on the picture
            // as it is (`super::picture`), whatever its channel.
            if channel == DESK_CHANNEL
                && !message.starts_with(CHECK_IN)
                && !self.relayed_turns.lock().contains(sid)
            {
                self.picture_person_told(&agent_id, message);
            }
            deciding = Some(self.picture_turn_began(sid));
        }
        if overseer && channel == DESK_CHANNEL {
            let sid = session_id?.to_string();
            if !message.starts_with(CHECK_IN) && self.speaker_runs() {
                self.person_spoke();
            }
            // The reply is running before anything waiting on the person
            // looks again, so nothing posts into the middle of it.
            self.manager_turns.lock().insert(sid.clone(), crew::now());
            let theirs =
                !message.starts_with(CHECK_IN) && !self.relayed_turns.lock().contains(&sid);
            let person = theirs.then(|| self.person_turn_began(&agent_id));
            if theirs {
                // Sent: no longer typing it, and here.
                self.dm_sent(&agent_id);
                // Messages queued into one turn are all its asks.
                let mut turns = self.person_turns.lock();
                let asked = turns.entry(sid.clone()).or_default();
                if !asked.is_empty() {
                    asked.push('\n');
                }
                asked.push_str(message);
            }
            return Some(Track {
                crew: self.me(),
                key: String::new(),
                party,
                task: None,
                hop,
                manager_session: Some(sid),
                dm_session: None,
                deciding,
                _person: person,
                place,
                message: asked,
                held: None,
                done: false,
            });
        }
        if message.starts_with(CHECK_IN) {
            return None;
        }
        let held = (overseer && woken(message)).then(|| {
            let began = self.turns_begun.fetch_add(1, Ordering::SeqCst);
            (agent_id.clone(), channel.to_string(), began)
        });
        // Its reply in the DM is running: what it would post there on its
        // own waits, so nothing lands in the middle of it.
        let dm_session = session_id
            .filter(|_| channel == DESK_CHANNEL)
            .map(str::to_string);
        if let Some(sid) = &dm_session {
            *self.dm_turns.lock().entry(sid.clone()).or_default() += 1;
            // The person's own message: no longer typing it. A boss's relayed
            // turn there isn't theirs, and leaves their typing as it is.
            if !self.relayed_turns.lock().contains(sid) {
                self.dm_sent(&agent_id);
            }
        }
        let task = line(message);
        let key = uuid::Uuid::new_v4().to_string();
        let now = Utc::now();
        self.running.lock().insert(
            key.clone(),
            Running {
                agent_id,
                task: task.clone(),
                detail: None,
                since: now,
                last_activity: now,
            },
        );
        if held.is_none() {
            self.desk.note(
                Event::new(
                    Kind::Started,
                    party.clone(),
                    Some(party.clone()),
                    match &task {
                        Some(t) => format!("started “{t}”"),
                        None => "started".to_string(),
                    },
                )
                .hop(hop)
                .detail(json!({ "task": task }))
                .at_place(place.clone(), asked),
            );
        }
        Some(Track {
            crew: self.me(),
            key,
            party,
            task,
            hop,
            manager_session: None,
            dm_session,
            deciding,
            _person: None,
            place,
            message: asked,
            held,
            done: false,
        })
    }

    fn tool_started(&self, key: &str, name: &str) {
        if let Some(r) = self.running.lock().get_mut(key) {
            r.detail = Some(format!("● {name}"));
            r.last_activity = Utc::now();
        }
    }
}

impl Track {
    /// The turn ended with `outcome` (the answer, or why it failed).
    async fn finish(mut self, outcome: Result<&str, String>) {
        self.done = true;
        let crew = Arc::clone(&self.crew);
        if let Some(sid) = self.manager_session.take() {
            if let Ok(answer) = outcome {
                crew.keep_extras(&self.party.id, &sid, answer).await;
                // A classic boss's reply that ends on a question to the
                // person is what it owes them, unless the turn asked with
                // crew.ask_person: one conversation's replies are its notes.
                let started = crew
                    .manager_turns
                    .lock()
                    .get(&sid)
                    .copied()
                    .filter(|_| crew.runs_classic(&self.party.id));
                if let Some(started) = started {
                    crew.ask_from_reply(&self.party.id, started, answer).await;
                    // What the person asked for, when the turn acted on
                    // sessions for it, is an order kept to done.
                    let asked = crew.person_turns.lock().get(&sid).cloned();
                    let service = crew.state.registry.get(&self.party.id);
                    if let (Some(asked), Some(service)) = (asked, service) {
                        crew.order_from_turn(&service, &sid, started, &asked).await;
                    }
                }
            }
            crew.manager_turns.lock().remove(&sid);
            crew.person_turns.lock().remove(&sid);
            if let Some(turn) = self.deciding.take() {
                crew.picture_turn_ended(&sid, &turn);
            }
            // An update held for this reply may go now.
            crew.update_poke.notify_one();
            return;
        }
        crew.running.lock().remove(&self.key);
        if let Some(sid) = self.dm_session.take() {
            crew.dm_turn_ended(&sid);
        }
        let (ended, answer, question) =
            crew::outcome_of(outcome.as_deref().map_err(String::as_str));
        let text = match (ended, &answer, &question) {
            (Outcome::Limit, _, _) => "hit a usage limit".to_string(),
            (Outcome::Asked, _, Some(q)) => format!("asked “{}”", q.text),
            (Outcome::Failed, Some(a), _) => format!("failed: {a}"),
            (Outcome::Finished, Some(a), _) => format!("finished · {a}"),
            (outcome, _, _) => outcome.as_str().to_string(),
        };
        let event = Event::new(
            crew::ended_kind(ended),
            self.party.clone(),
            Some(self.party.clone()),
            text,
        )
        .detail(json!({ "task": self.task, "answer": answer, "question": question }))
        .at_place(self.place.clone(), self.message)
        .hop(self.hop);
        match self.held.take().filter(|_| ended == Outcome::Finished) {
            Some(key) => {
                let mut held = crew.quiet_ends.lock();
                held.retain(|_, end| end.at.elapsed() < HELD_FOR);
                held.insert(
                    key,
                    HeldEnd {
                        at: std::time::Instant::now(),
                        event,
                    },
                );
            }
            None => crew.desk.note(event),
        }
    }
}

/// How long a held turn end waits for its caller: one no caller came back
/// for (a cancelled one) is let go as later ends are held or said.
const HELD_FOR: std::time::Duration = std::time::Duration::from_secs(600);

/// A line or work turn's end, held for its caller.
pub(super) struct HeldEnd {
    pub(super) at: std::time::Instant,
    pub(super) event: Event,
}

impl CrewHub {
    /// How many line and work turns have begun: one its caller starts
    /// after reading it is numbered at least this.
    pub(super) fn turns_begun(&self) -> u64 {
        self.turns_begun.load(Ordering::SeqCst)
    }

    /// Says the end of `boss`'s line or work turn on `channel`, numbered at
    /// least `since` ([`Self::turns_begun`]), once its caller has settled
    /// what the turn did: only when it did something. An end held from an
    /// earlier turn there, whose caller was cancelled before it came back
    /// for it, is dropped, never said for this one. One turn runs on a
    /// channel at a time (`begin_live_turn` refuses a second), so every
    /// end there numbered at least `since` is this caller's.
    pub(super) fn turn_end_said(&self, boss: &str, channel: &str, since: u64, acted: bool) {
        let ends: Vec<(u64, HeldEnd)> = {
            let mut held = self.quiet_ends.lock();
            held.retain(|_, end| end.at.elapsed() < HELD_FOR);
            let keys: Vec<_> = held
                .keys()
                .filter(|(b, c, _)| b == boss && c == channel)
                .cloned()
                .collect();
            keys.into_iter()
                .filter_map(|k| held.remove(&k).map(|end| (k.2, end)))
                .collect()
        };
        ends.into_iter()
            .filter(|(began, _)| acted && *began >= since)
            .for_each(|(_, end)| self.desk.note(end.event));
    }
}

impl Drop for Track {
    /// A turn stopped before it ended is no longer running.
    fn drop(&mut self) {
        if self.done {
            return;
        }
        if let Some(sid) = &self.manager_session {
            self.crew.manager_turns.lock().remove(sid);
            self.crew.person_turns.lock().remove(sid);
            if let Some(turn) = &self.deciding {
                self.crew.picture_turn_ended(sid, turn);
            }
            self.crew.update_poke.notify_one();
            return;
        }
        self.crew.running.lock().remove(&self.key);
        if let Some(sid) = self.dm_session.take() {
            self.crew.dm_turn_ended(&sid);
        }
        self.crew.desk.note(
            Event::new(
                Kind::Stopped,
                self.party.clone(),
                Some(self.party.clone()),
                "was stopped",
            )
            .hop(self.hop)
            .at_place(self.place.clone(), self.message),
        );
    }
}

/// Whether `message` woke a boss on a session's line or turn end, which
/// its caller settles ([`CrewHub::turn_end_said`]).
fn woken(message: &str) -> bool {
    [super::line::LINE, super::work::WORK]
        .iter()
        .any(|p| message.starts_with(p))
}

/// The room a turn was asked in, or that an unattended run answers to,
/// and the room message a live turn answers; neither off a room.
fn room_of(origin: &Origin<'_>) -> (Option<Place>, Option<uuid::Uuid>) {
    match crate::desk_floor::place_of(origin) {
        place @ Place::Room { .. } => (Some(place), origin.desk.and_then(|d| d.turn.message)),
        _ => (None, None),
    }
}

/// What the turn host keeps of one turn: the crew's activity and the floor's
/// log, each when it applies.
struct Watch {
    track: Option<Track>,
    floor: Option<AgentTurn>,
}

impl Watch {
    fn new(service: &AgentService, origin: &Origin<'_>, session_id: Option<&str>) -> Self {
        Self {
            track: super::for_service(service).and_then(|c| {
                c.track(
                    service,
                    origin.channel,
                    origin.user,
                    &workforce_common::financial::mask(&crate::commands::loggable(origin.message)),
                    session_id,
                    room_of(origin),
                )
            }),
            floor: None,
        }
    }

    /// Logs the turn, begun at `started`, on the floor.
    fn begin_floor(
        &mut self,
        service: &AgentService,
        origin: &Origin<'_>,
        session_id: Option<&str>,
        token: Option<&str>,
        started: DateTime<Utc>,
    ) {
        self.floor = crate::floor::turns().and_then(|log| {
            AgentTurn::begin(
                log,
                service.agent_id.as_str(),
                super::name_of(service),
                origin,
                session_id,
                token,
                started,
            )
        });
    }

    fn is_empty(&self) -> bool {
        self.track.is_none() && self.floor.is_none()
    }

    /// The turn ended with `outcome`; what it says is kept as a turn that
    /// `read` something private may be ([`workforce_common::seal::shown_for`]).
    async fn finish(self, outcome: Result<&str, String>, read: bool) {
        let Self { track, floor } = self;
        let shown = |text: &str| workforce_common::seal::shown_for(read, text).into_owned();
        let outcome = outcome.map(shown).map_err(|e| shown(&e));
        if let Some(floor) = floor {
            floor.end(outcome.as_deref().map_err(String::as_str));
        }
        if let Some(track) = track {
            track
                .finish(outcome.as_deref().map_err(String::clone))
                .await;
        }
    }

    /// The turn ran to an outcome other than an answer: it was skipped, or
    /// stopped for want of the person's standing; the floor says why.
    fn unanswered(self, outcome: &TurnOutcome) {
        let Self { track, floor } = self;
        if let Some(mut track) = track {
            track.done = true;
            track.crew.running.lock().remove(&track.key);
        }
        if let Some(floor) = floor {
            floor.end(Err(&outcome.clone().into_reply()));
        }
    }
}

/// Aborts the turn it guards when dropped: an aborted wrapper stops the
/// turn inside it, as aborting the turn itself would.
struct AbortOnDrop(tokio::task::AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// A turn in a conversation the desk keeps files for, which, once ended,
/// puts the files it delivered on its answer (see
/// [`crate::desk_attachments::bind_turn`]).
pub(super) struct Bind {
    service: Arc<AgentService>,
    since: chrono::DateTime<Utc>,
    /// The id its answer is saved under, when the turn was promised one.
    reply_id: Option<String>,
}

impl Bind {
    /// A turn of `service`'s starting now on `channel`, answering under
    /// `reply_id` when it was given one, when the desk is on and `channel`
    /// is one of its conversations.
    fn starting(
        service: &Arc<AgentService>,
        channel: &str,
        reply_id: Option<&str>,
    ) -> Option<Self> {
        crate::desk_driver::desk()?;
        workforce_common::channels::is_desk_conversation(channel).then(|| Self {
            service: Arc::clone(service),
            since: Utc::now(),
            reply_id: reply_id.map(str::to_string),
        })
    }

    /// The turn ended in `session_id`.
    async fn ended(self, session_id: &str) {
        if let Some(desk) = crate::desk_driver::desk() {
            crate::desk_attachments::bind_turn(
                desk,
                &self.service,
                session_id,
                self.since,
                self.reply_id.as_deref(),
            )
            .await;
        }
    }

    /// The turn on `channel` for `user` ended, in their conversation's
    /// current session.
    async fn ended_for(self, channel: &str, user: &str) {
        if let Ok(Some(session)) = self.service.sessions.find(channel, user) {
            self.ended(&session.id).await;
        }
    }
}

/// Whether the turn that gave `result` in session `session_id` read
/// something private: a call that brought it in, or the session read before.
fn read_private(
    result: Option<&workforce_agent::runner::RunResult>,
    sessions: &dyn workforce_common::session::SessionStore,
    session_id: &str,
) -> bool {
    result.is_some_and(|r| {
        r.tool_invocations
            .iter()
            .any(|i| workforce_common::seal::answer_read(&i.tool_name, &i.output))
    }) || sessions
        .get(session_id)
        .ok()
        .flatten()
        .is_some_and(|s| s.read_personal())
}

/// `progress` with its turn recorded: its tools mark the agent busy, and
/// its end is recorded once the turn's own task ends; the files it
/// delivered are put on its answer.
fn observed(
    progress: MessageProgress,
    watch: Watch,
    bind: Option<Bind>,
    sessions: Arc<dyn workforce_common::session::SessionStore>,
) -> MessageProgress {
    let MessageProgress {
        progress_rx: mut inner_rx,
        handle: inner,
        session_id,
        turn_token,
        turn_claim_id,
        cancel_token,
        code_citations,
        served,
    } = progress;
    let (tx, progress_rx) = mpsc::channel(64);
    let crew = watch
        .track
        .as_ref()
        .map(|t| (Arc::clone(&t.crew), t.key.clone()));
    let mut heard = watch.floor.as_ref().map(AgentTurn::heard);
    let ran_in = session_id.clone();
    tokio::spawn(async move {
        let mut reading = true;
        while let Some(event) = inner_rx.recv().await {
            if let (ProgressEvent::ToolStart { name, .. }, Some((crew, key))) = (&event, &crew) {
                crew.tool_started(key, name);
            }
            if let Some(heard) = heard.as_mut() {
                heard.saw(&event);
            }
            // Once nobody reads the progress, keep draining it so the turn
            // never blocks on it.
            if reading && tx.send(event).await.is_err() {
                reading = false;
            }
        }
    });
    let handle = tokio::spawn(async move {
        let guard = AbortOnDrop(inner.abort_handle());
        let joined = inner.await;
        drop(guard);
        match joined {
            Ok(result) => {
                let read = read_private(result.as_ref().ok(), sessions.as_ref(), &ran_in);
                let outcome = match &result {
                    Ok(r) => Ok(r.response.as_str()),
                    Err(e) => Err(format!("{e:#}")),
                };
                watch.finish(outcome, read).await;
                if let Some(bind) = bind {
                    bind.ended(&ran_in).await;
                }
                result
            }
            Err(e) if e.is_panic() => std::panic::resume_unwind(e.into_panic()),
            Err(_) => {
                drop(watch);
                if let Some(bind) = bind {
                    bind.ended(&ran_in).await;
                }
                Err(eyre::eyre!("the turn was cancelled"))
            }
        }
    });
    MessageProgress {
        progress_rx,
        handle,
        session_id,
        turn_token,
        turn_claim_id,
        cancel_token,
        code_citations,
        served,
    }
}

#[async_trait]
impl<T: TurnHost> TurnHost for Observed<T> {
    #[allow(clippy::too_many_arguments)]
    async fn process_message(
        &self,
        service: &Arc<AgentService>,
        channel: &str,
        user: &str,
        message: &str,
        external_id: Option<&str>,
        channel_system_prompt: Option<&str>,
        channel_id: Option<&str>,
        thread_id: Option<&str>,
        attachments: Option<Vec<SessionAttachment>>,
        max_rounds_override: Option<u32>,
        model_override: Option<&str>,
        task_id: Option<&str>,
        trust_level: Option<workforce_common::trust::TrustLevel>,
        run_as: Option<&str>,
    ) -> Result<String> {
        let scope = workforce_agent::runner::current_desk();
        let origin = Origin {
            channel,
            user,
            run_as,
            message,
            channel_id,
            thread_id,
            desk: None,
            answers_to: scope.as_ref().map(|s| &s.target.place),
        };
        let mut watch = Watch::new(service, &origin, None);
        watch.begin_floor(service, &origin, None, None, crew::now());
        let bind = Bind::starting(service, channel, None);
        let (result, read) = workforce_agent::personal::noting(self.0.process_message(
            service,
            channel,
            user,
            message,
            external_id,
            channel_system_prompt,
            channel_id,
            thread_id,
            attachments,
            max_rounds_override,
            model_override,
            task_id,
            trust_level,
            run_as,
        ))
        .await;
        watch
            .finish(result.as_deref().map_err(|e| format!("{e:#}")), read)
            .await;
        if let Some(bind) = bind {
            bind.ended_for(channel, user).await;
        }
        result
    }

    #[allow(clippy::too_many_arguments)]
    async fn process_message_with_progress(
        &self,
        service: &Arc<AgentService>,
        channel: &str,
        user: &str,
        run_as: Option<&str>,
        message: &str,
        external_id: Option<&str>,
        session_id: Option<&str>,
        attachments: Option<Vec<SessionAttachment>>,
        channel_system_prompt: Option<&str>,
        channel_id: Option<&str>,
        thread_id: Option<&str>,
        inbox: Option<TurnInbox>,
        display_content: Option<&str>,
        ticket_id: Option<&str>,
        step_max_rounds: Option<u32>,
        step_model: Option<&str>,
        step_context_eviction_interval: Option<u32>,
        step_context_eviction_keep_last: Option<u32>,
        tool_whitelist: Option<&[String]>,
        persona_override: Option<&str>,
        workspace_id: Option<&str>,
        trust_level: Option<workforce_common::trust::TrustLevel>,
        cancel_token: Option<tokio_util::sync::CancellationToken>,
        voice_channel: Option<&str>,
        desk: Option<&workforce_common::channels::desk::DeskTurnContext>,
    ) -> Result<MessageProgress> {
        let started = crew::now();
        let scope = workforce_agent::runner::current_desk();
        let origin = Origin {
            channel,
            user,
            run_as,
            message,
            channel_id,
            thread_id,
            desk,
            answers_to: scope.as_ref().map(|s| &s.target.place),
        };
        let mut watch = Watch::new(service, &origin, session_id);
        let bind = Bind::starting(service, channel, desk.map(|d| d.reply_id.as_str()));
        let progress = self
            .0
            .process_message_with_progress(
                service,
                channel,
                user,
                run_as,
                message,
                external_id,
                session_id,
                attachments,
                channel_system_prompt,
                channel_id,
                thread_id,
                inbox,
                display_content,
                ticket_id,
                step_max_rounds,
                step_model,
                step_context_eviction_interval,
                step_context_eviction_keep_last,
                tool_whitelist,
                persona_override,
                workspace_id,
                trust_level,
                cancel_token,
                voice_channel,
                desk,
            )
            .await;
        match progress {
            Ok(progress) => {
                watch.begin_floor(
                    service,
                    &origin,
                    Some(&progress.session_id),
                    Some(&progress.turn_token),
                    started,
                );
                Ok(match (watch.is_empty(), bind) {
                    (true, None) => progress,
                    (_, bind) => observed(progress, watch, bind, Arc::clone(&service.sessions)),
                })
            }
            Err(e) => {
                watch.finish(Err(format!("{e:#}")), false).await;
                Err(e)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn process_turn(
        &self,
        service: &Arc<AgentService>,
        channel: &str,
        user: &str,
        message: &str,
        external_id: Option<&str>,
        channel_system_prompt: Option<&str>,
        channel_id: Option<&str>,
        thread_id: Option<&str>,
        attachments: Option<Vec<SessionAttachment>>,
        max_rounds_override: Option<u32>,
        model_override: Option<&str>,
        task_id: Option<&str>,
        trust_level: Option<workforce_common::trust::TrustLevel>,
        run_as: Option<&str>,
        author: RunAuthor,
    ) -> Result<TurnOutcome> {
        let scope = workforce_agent::runner::current_desk();
        let origin = Origin {
            channel,
            user,
            run_as,
            message,
            channel_id,
            thread_id,
            desk: None,
            answers_to: scope.as_ref().map(|s| &s.target.place),
        };
        let mut watch = Watch::new(service, &origin, None);
        watch.begin_floor(service, &origin, None, None, crew::now());
        let bind = Bind::starting(service, channel, None);
        let (result, read) = workforce_agent::personal::noting(self.0.process_turn(
            service,
            channel,
            user,
            message,
            external_id,
            channel_system_prompt,
            channel_id,
            thread_id,
            attachments,
            max_rounds_override,
            model_override,
            task_id,
            trust_level,
            run_as,
            author,
        ))
        .await;
        match &result {
            Ok(TurnOutcome::Answered(answer)) => watch.finish(Ok(answer), read).await,
            Ok(other) => watch.unanswered(other),
            Err(e) => watch.finish(Err(format!("{e:#}")), read).await,
        }
        if let Some(bind) = bind {
            bind.ended_for(channel, user).await;
        }
        result
    }

    async fn run_isolated(
        &self,
        service: &Arc<AgentService>,
        channel: &str,
        task: &str,
        model_override: Option<&str>,
        system_prompt_override: Option<&str>,
        run: &IsolatedRun,
        profile: crate::hub_core::jobs::AgentProfile,
        curation: Option<(
            crate::hub_core::curation::CurationCtx,
            workforce_common::learning_plan::CurationMode,
        )>,
        task_label: Option<&str>,
    ) -> Result<crate::hub_core::jobs::AgentRunResult> {
        self.0
            .run_isolated(
                service,
                channel,
                task,
                model_override,
                system_prompt_override,
                run,
                profile,
                curation,
                task_label,
            )
            .await
    }

    async fn has_route(&self, service: &AgentService, model: Option<&str>) -> bool {
        self.0.has_route(service, model).await
    }

    async fn admit_turn_or_deny(
        &self,
        service: &AgentService,
        identity: Option<&str>,
        channel_id: Option<&str>,
        model: Option<&str>,
    ) -> Option<String> {
        self.0
            .admit_turn_or_deny(service, identity, channel_id, model)
            .await
    }
}

#[cfg(test)]
mod tests {
    use workforce_desk::floor::{TurnLog, TurnOp};

    use super::*;
    use crate::floor::agents::tests::Recorded;
    use crate::serve::Skip;

    #[test]
    fn a_turn_that_did_not_run_says_why_on_the_floor() {
        let recorded = Arc::new(Recorded::default());
        let log: Arc<dyn TurnLog> = recorded.clone();
        let origin = Origin {
            channel: "desk",
            user: "u1",
            run_as: None,
            message: "Deploy main.",
            channel_id: None,
            thread_id: None,
            desk: None,
            answers_to: None,
        };
        let watch = Watch {
            track: None,
            floor: AgentTurn::begin(
                &log,
                "scout",
                "Scout".into(),
                &origin,
                None,
                None,
                crew::now(),
            ),
        };
        watch.unanswered(&TurnOutcome::Skipped(Skip::NoLogin));
        let ended: Vec<_> = recorded
            .0
            .lock()
            .iter()
            .filter_map(|op| match op {
                TurnOp::End {
                    outcome, answer, ..
                } => Some((*outcome, answer.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(
            ended,
            [(Outcome::Failed, Some("no login to run on".to_string()))]
        );
    }

    fn watched(log: &Arc<dyn TurnLog>, message: &str) -> Watch {
        let origin = Origin {
            channel: "desk",
            user: "u1",
            run_as: None,
            message,
            channel_id: None,
            thread_id: None,
            desk: None,
            answers_to: None,
        };
        Watch {
            track: None,
            floor: AgentTurn::begin(
                log,
                "robin",
                "Robin".into(),
                &origin,
                None,
                None,
                crew::now(),
            ),
        }
    }

    fn floor_said(recorded: &Recorded) -> Vec<String> {
        recorded
            .0
            .lock()
            .iter()
            .filter_map(|op| match op {
                TurnOp::Begin { turn, .. } => turn.task.clone(),
                TurnOp::Progress { doing, .. } => doing.clone(),
                TurnOp::End { answer, .. } => answer.clone(),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn the_floor_names_a_command_and_not_what_it_carries() {
        let recorded = Arc::new(Recorded::default());
        let log: Arc<dyn TurnLog> = recorded.clone();
        let _watch = watched(&log, "cmd: secret bank_key hunter2");
        assert_eq!(floor_said(&recorded).first().unwrap(), "cmd: secret");
    }

    #[tokio::test]
    async fn the_floor_never_shows_a_read_turn() {
        let recorded = Arc::new(Recorded::default());
        let log: Arc<dyn TurnLog> = recorded.clone();
        let watch = watched(&log, "What did I spend at Tesco?");
        let mut heard = watch.floor.as_ref().map(AgentTurn::heard).unwrap();
        heard.saw(&ProgressEvent::ToolStart {
            name: "bank.transactions".into(),
            round: 1,
            detail: "Tesco since 1 December".into(),
        });
        watch.finish(Ok("You spent £84.20 at Tesco."), true).await;
        assert_eq!(
            floor_said(&recorded),
            [
                "What did I spend at Tesco?".to_string(),
                "● bank.transactions".to_string(),
                workforce_common::seal::PRIVATE_TEXT.to_string(),
            ]
        );
    }

    #[tokio::test]
    async fn an_unread_turn_s_answer_is_kept_masked() {
        let recorded = Arc::new(Recorded::default());
        let log: Arc<dyn TurnLog> = recorded.clone();
        watched(&log, "Send the invoice.")
            .finish(Ok("Sent; card 4111 1111 1111 1111 was charged."), false)
            .await;
        assert_eq!(
            floor_said(&recorded).last().map(String::as_str),
            Some("Sent; card •••• 1111 was charged.")
        );
    }
}
