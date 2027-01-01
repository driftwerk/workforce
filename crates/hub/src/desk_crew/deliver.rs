//! A turn in an agent's Desk DM that the person didn't type: the overseer's
//! wake-ups and summaries, and the messages it (or you, through a
//! suggestion) sends the crew. It runs in the DM's own session, so it is in
//! the conversation's history, and goes out live to a DM the person has
//! open, as a typed message's answer does.
//!
//! It answers to that DM as a Desk turn does: what it posts goes to Desk
//! unless it names a platform, and a write anywhere else is held for the
//! person, which (no one being on the turn to answer) refuses it, even to a
//! place the person always allows from their own turns. Its prompt is not
//! the person's own words, so it is read at paired trust.

use std::collections::hash_map::Entry;
use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;

use eyre::Result;
use futures::FutureExt;
use serde_json::Value;
use uuid::Uuid;
use workforce_agent::tools::approval::SelfServe;
use workforce_common::channels::desk::{
    DeskPlace, DeskReply, DeskScope, DeskSpeech, DeskTarget, DeskTurn, DeskTurnContext, DeskVoice,
    Relayer,
};
use workforce_common::channels::DESK_CHANNEL;
use workforce_common::session::{MessageRole, Session};
use workforce_common::trust::TrustLevel;
use workforce_desk::conversations::SpeakerKind;
use workforce_desk::crew::MentionedApproval;
use workforce_desk::phone::speaker;
use workforce_desk::Speaker;
use workforce_nats::chat::ChatProgress;

use super::CrewHub;
use crate::desk_phones::reach::Unreached;
use crate::gateway::AgentViewer;
use crate::hub_core::live_turns::{HeardLog, LiveTurn};
use crate::live_turns::{Ending, Shown};
use crate::serve::AgentService;
use crate::spoken_text::{Saying, PLAIN_VOICE};
use crate::turn_loop::kept_if::Look;

/// What a crew turn the person stopped fails with: told by its type,
/// never its words.
#[derive(Debug)]
pub(super) struct TurnStopped;

impl std::fmt::Display for TurnStopped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the turn was stopped")
    }
}

impl std::error::Error for TurnStopped {}

/// Whether `e` is a crew turn the person stopped.
pub(super) fn stopped(e: &eyre::Report) -> bool {
    e.chain().any(|c| c.is::<TurnStopped>())
}

/// What a crew turn that began and then failed fails with: why, in words.
/// What it did before that stands.
#[derive(Debug)]
struct TurnFailed(String);

impl std::fmt::Display for TurnFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for TurnFailed {}

/// Whether `e` is a crew turn that began and then failed.
pub(super) fn failed(e: &eyre::Report) -> bool {
    e.chain().any(|c| c.is::<TurnFailed>())
}

/// Why the turn `live` ended before its run began: the person stopped it,
/// though it wasn't under way yet, else `why`. One on a `message` someone
/// sent is `why` all the same: its words may be kept nowhere, so whoever
/// sent them is told they didn't arrive.
fn ended_early(live: &LiveTurn, message: bool, why: eyre::Report) -> eyre::Report {
    match live.is_cancelled() && !message {
        true => eyre::Report::new(TurnStopped),
        false => why,
    }
}

/// What a crew turn the plan guard held fails with: why, as it says.
#[derive(Debug)]
struct HeldByPlan(String);

impl std::fmt::Display for HeldByPlan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for HeldByPlan {}

/// Whether `e` is a crew turn the plan guard held.
pub(super) fn held(e: &eyre::Report) -> bool {
    e.chain().any(|c| c.is::<HeldByPlan>())
}

/// What a message of the DM that someone other than the person sent on is
/// marked with, before its own id: never read as the person's words.
pub(super) const SENT_ON_MARK: &str = "desk-sent-on:";

/// What a message of the DM Desk sent as the person's own (their answer
/// on the Floor, their go-ahead) is marked with, before its own id.
const THEIRS_MARK: &str = "desk-relay:";
/// In such a mark, before the phone the words came from.
const PHONE_MARK: &str = "phone:";

tokio::task_local! {
    /// Set around a crew turn whose caller is told once its prompt is kept
    /// in the session, before it runs ([`told_when_asked`]).
    static ASKED: std::cell::RefCell<Option<tokio::sync::oneshot::Sender<()>>>;
    /// Set around a crew turn on a message that has an id of its own.
    static SAID_AS: SaidAs;
}

/// How a message with an id of its own was said.
#[derive(Clone)]
struct SaidAs {
    /// What it is kept under in the DM, after its mark.
    id: String,
    /// Aloud, its answer to be heard.
    spoken: bool,
}

/// Runs `turn`, sending on `asked` once the crew turn in it has kept its
/// prompt; dropped unsent when it never does.
pub(super) async fn told_when_asked<F: Future>(
    asked: tokio::sync::oneshot::Sender<()>,
    turn: F,
) -> F::Output {
    ASKED
        .scope(std::cell::RefCell::new(Some(asked)), turn)
        .await
}

impl CrewHub {
    /// Has the follow-ups `owner` typed into a turn of their DM `sid`
    /// answered next, when its own message was refused: `heard`, its inbox
    /// closed. The turn, `live` till then, ends once they are kept.
    async fn answer_heard(
        &self,
        service: &Arc<AgentService>,
        owner: &str,
        live: LiveTurn,
        sid: &str,
        heard: Option<HeardLog>,
    ) {
        let Some(heard) = heard else { return };
        let looks = self.person_looks(service, owner, sid);
        let next = crate::turn_loop::next_turn::answer_heard(service, owner, &heard, live, looks);
        if let Err(e) = next.await {
            tracing::warn!(agent_id = %service.agent_id, error = %format!("{e:#}"), "a refused turn's follow-ups weren't answered");
        }
    }

    /// Whether the agent's access policy lets `owner` talk with it, as the
    /// look a turn on what they typed is kept by, given the ids of those
    /// messages. When it doesn't they are told so of each in their DM `sid`,
    /// on whichever copy of the hub their Desk is connected to.
    fn person_looks(
        &self,
        service: &Arc<AgentService>,
        owner: &str,
        sid: &str,
    ) -> impl Fn(Vec<String>) -> Look + Send + 'static {
        let (crew, agent) = (self.me(), service.agent_id.clone());
        let (owner, sid) = (owner.to_string(), sid.to_string());
        let shown = Shown::of(&self.state.broadcast_tx, service, &sid);
        move |ids| {
            let (crew, agent) = (Arc::clone(&crew), agent.clone());
            let (owner, sid, shown) = (owner.clone(), sid.clone(), shown.clone());
            Arc::new(move || {
                let caller = crate::desk_phones::person_caller(&owner);
                let refusal = AgentViewer::new(&crew.state, caller).access_refusal(agent.as_str());
                let (sid, shown, ids) = (sid.clone(), shown.clone(), ids.clone());
                async move {
                    let Some(why) = refusal else { return Ok(()) };
                    for id in ids {
                        let refused = ChatProgress::Error {
                            message: why.clone(),
                            about: Some(id),
                        };
                        shown.say(&sid, refused).await;
                    }
                    Err(Unreached::Denied(why).into())
                }
                .boxed()
            })
        }
    }

    /// Runs `prompt` as a turn in `service`'s Desk DM with `owner`, at `hop`
    /// hand-offs; `listed` are the requests a wake-up names. A prompt with
    /// an `author` (a nudge or task sent on) is a message of the DM: kept as
    /// theirs and sent live as a `user_message`. The session it ran in and
    /// the answer.
    pub(crate) async fn run_dm_turn(
        &self,
        service: &Arc<AgentService>,
        owner: &str,
        prompt: &str,
        hop: i16,
        listed: Option<Vec<MentionedApproval>>,
        author: Option<Speaker>,
    ) -> Result<(String, String)> {
        self.run_turn(service, owner, DESK_CHANNEL, prompt, hop, listed, author)
            .await
    }

    /// [`Self::run_dm_turn`] on `text`, a message of the person's own that
    /// has the id `id`: kept under it, and answered to be heard when it was
    /// `spoken`. Sent from a phone, it is refused ([`Unreached`]) unless
    /// that phone reaches the agent once the turn has the DM, and still does
    /// as the message is about to be kept. What the person typed into the
    /// turn meanwhile is then the DM's next turn, if they may still talk
    /// with the agent.
    pub(super) async fn run_dm_turn_as(
        &self,
        service: &Arc<AgentService>,
        owner: &str,
        text: &str,
        id: String,
        spoken: bool,
    ) -> Result<(String, String)> {
        let turn = self.run_dm_turn(service, owner, text, 0, None, Some(Speaker::you()));
        SAID_AS.scope(SaidAs { id, spoken }, turn).await
    }

    /// Runs `turn` in `service`'s DM with `owner`, and again each time
    /// another turn held the DM, once it lets go
    /// ([`crate::live_turns::when_free`]): for as long as anything waits for
    /// a boss's mind, and not once the hub drains.
    pub(crate) async fn run_dm_turn_queued<T, Fut>(
        &self,
        service: &AgentService,
        owner: &str,
        turn: impl FnMut() -> Fut,
    ) -> Result<T>
    where
        Fut: Future<Output = Result<T>>,
    {
        crate::live_turns::when_free(
            service,
            || {
                service
                    .sessions
                    .find(DESK_CHANNEL, owner)
                    .ok()
                    .flatten()
                    .map(|s| s.id)
            },
            self.mind_wait_max(),
            self.state.drain_token.cancelled(),
            turn,
        )
        .await
    }

    /// [`Self::run_dm_turn`] for a message a boss (`author`) sent on in
    /// answer to the person's own: `theirs`, their words, are what the
    /// receiving turn answers, so an order of it is kept as theirs.
    pub(crate) async fn run_dm_turn_for_them(
        &self,
        service: &Arc<AgentService>,
        owner: &str,
        prompt: &str,
        hop: i16,
        author: Speaker,
        theirs: String,
    ) -> Result<(String, String)> {
        self.run_turn_with(
            service,
            owner,
            DESK_CHANNEL,
            prompt,
            hop,
            None,
            Some(author),
            Some(theirs),
            None,
        )
        .await
        .map(Ran::said)
    }

    /// [`Self::run_dm_turn`] in `service`'s conversation on `channel`: the
    /// DM, or one of its own off it (a session's line, `desk:line:<id>`),
    /// which keeps that work's context apart from the DM's history. What
    /// such a turn posts goes to the DM, and no one is there to answer
    /// what it asks: a write it would make off Desk is refused.
    pub(crate) async fn run_turn(
        &self,
        service: &Arc<AgentService>,
        owner: &str,
        channel: &str,
        prompt: &str,
        hop: i16,
        listed: Option<Vec<MentionedApproval>>,
        author: Option<Speaker>,
    ) -> Result<(String, String)> {
        self.run_turn_with(
            service, owner, channel, prompt, hop, listed, author, None, None,
        )
        .await
        .map(Ran::said)
    }

    /// [`Self::run_turn`], answering `theirs` (the person's words a boss
    /// sent on) when it is an overseer's message in the DM, and saying too
    /// whether the turn did something: a call of a tool not known only to
    /// look ([`super::tools::only_looks`]). `told` is what the turn is told
    /// beside the message, never kept with it.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn run_turn_with(
        &self,
        service: &Arc<AgentService>,
        owner: &str,
        channel: &str,
        prompt: &str,
        hop: i16,
        listed: Option<Vec<MentionedApproval>>,
        author: Option<Speaker>,
        theirs: Option<String>,
        told: Option<&str>,
    ) -> Result<Ran> {
        self.tooled(service).await;
        let agent_id = service.agent_id.as_str();
        let in_dm = channel == DESK_CHANNEL;
        // The session a DM already open is on: not rolled over here, or an
        // open socket (which only re-points on its own messages) would miss
        // the answer. The person's next connect rolls a stale one.
        let session = service.sessions.get_or_create(channel, owner, agent_id)?;
        let sid = session.id.clone();
        // What another overseer sent on is never the person's word, unless
        // it was sent in answer to theirs: then their own words, relayed,
        // are what this turn answers.
        let by_overseer = in_dm && author.as_ref().is_some_and(|a| a.kind != SpeakerKind::You);
        let _relayed = by_overseer.then(|| Relayed::mark(&self.relayed_turns, &sid));
        let theirs = theirs.filter(|_| by_overseer);
        let said_as = SAID_AS.try_with(SaidAs::clone).ok();
        // A message of the DM is found again by a mark of its own.
        let relay = author.as_ref().map(|a| {
            let id = said_as.as_ref().map_or_else(
                || workforce_desk::crew::new_id().to_string(),
                |said| said.id.clone(),
            );
            match a.kind {
                SpeakerKind::You => theirs_mark(speaker(), &id),
                _ => sent_on_mark(speaker(), &id),
            }
        });
        // The DM's turns are shown on every copy of the hub, named and closed
        // as those asked on a connection are.
        let desk = in_dm.then(|| dm_turn(said_as.as_ref()));
        let shown = match in_dm {
            true => Shown::of(&self.state.broadcast_tx, service, &sid),
            false => Shown::Here(self.state.broadcast_tx.clone()),
        };
        // Theirs, relayed: in this boss's picture as their word, before
        // its turn on it begins.
        if let Some(words) = &theirs {
            self.picture_person_told(service.agent_id.as_str(), words);
        }
        let (mut live, inbox) = match service
            .begin_live_turn_on(
                &sid,
                SelfServe::answerable_if(false),
                desk.as_ref(),
                relay.as_deref(),
            )
            .await
        {
            Ok(begun) => begun,
            Err(busy) => return Err(busy.into()),
        };
        // Looked at with the DM held, before anything of the turn is shown
        // or kept and before a command in it runs.
        let look = speaker()
            .filter(|_| said_as.is_some())
            .map(|phone| self.phone_look(service, phone));
        let heard = inbox.heard.clone();
        if let Some(look) = &look {
            if let Err(refused) = look().await {
                drop(inbox);
                self.answer_heard(service, owner, live, &sid, heard).await;
                return Err(refused);
            }
        }
        let phoned = speaker().map(|phone| Phoned::mark(&self.phone_turns, &sid, phone));
        if hop > 0 {
            self.hops.lock().insert(sid.clone(), hop);
        }
        if let Some(listed) = listed {
            self.listed.lock().insert(sid.clone(), listed);
        }
        // Started holding the boss's mind: its tools hold it too. Marked
        // once the turn is its own, never while the session is busy with
        // another.
        let _under = self.turn_under_mind(agent_id, &sid);
        // Gone with the turn, however it ends, as the person's own are.
        let persons =
            theirs.is_some() || author.as_ref().is_some_and(|a| a.kind == SpeakerKind::You);
        let _theirs = theirs.map(|words| Theirs::keep(&self.person_turns, &sid, words));
        // The crew's own wake-up, by name, for as long as its turn runs:
        // named only once the turn is the crew's (a session busy with the
        // person's own turn is never named).
        let _wake = crate::desk_browser::CrewWake::begin(&sid);
        let scope = DeskScope {
            target: desk.as_ref().map_or_else(
                || DeskTarget::of_turn(&DeskPlace::Dm { thread: None }, DESK_CHANNEL, None, false),
                |desk| desk.target.clone(),
            ),
            owner: owner.to_string(),
            // A quiet check-in is the DM's own turn, off it only so its
            // words aren't posted: it acts as the DM's would.
            attended: in_dm || channel.starts_with(&format!("{DESK_CHANNEL}:checkin:")),
            relayed: true,
            relayed_by: author.as_ref().and_then(|a| match a.kind {
                SpeakerKind::Overseer if by_overseer => Some(Relayer::Boss(a.id.clone())),
                SpeakerKind::You => speaker().map(|_| Relayer::Phone),
                _ => None,
            }),
        };
        // A turn with no author is the agent's own wake (a check-in, a
        // session's line, a summary): its heavy background model's work. A
        // message with one (the person's words, a task the overseer hands
        // on) is real work for the agent, on its own model.
        // An orchestrating boss's own conversation is real work too: on
        // the person's chosen model, as its DM is (`super::orchestrator`).
        let own_conversation =
            channel == super::watcher::check_in_channel(agent_id) && self.orchestrates(agent_id);
        let model = match &author {
            None if own_conversation => None,
            None => crate::turn_loop::heavy_model(service),
            Some(_) => None,
        };
        // The boss's own turn (a check-in, a notice, a wake-up, a session's
        // line) is background work: the plan guard holds it while the
        // person's plan is nearly full. One that answers the person's own
        // words is theirs, and never waits on it.
        // Only the boss's own wake: its DM's turns and quiet check-ins with
        // no word of the person's. What the person set going (a handover
        // they sent, a plan, a session's line) is theirs, never held.
        let own_wake = in_dm || channel.starts_with(&format!("{DESK_CHANNEL}:checkin:"));
        let work = (!persons && own_wake).then(|| {
            workforce_common::work_use::Work::boss(agent_id, owner, &super::name_of(service))
        });
        // Held by the plan guard: not run, and nothing posted. The next
        // wake-up or check-in comes as it would; a runaway is told once.
        // Judged on the plan of the model the turn runs on, as it resolves
        // it: the boss's own, wherever it was switched.
        if let Some(work) = &work {
            let on = TurnOn {
                session: &session,
                prompt,
                model: model.as_deref(),
            };
            if let Some(why) = Box::pin(self.held_by_plan(service, owner, work, on)).await {
                return Err(ended_early(
                    &live,
                    author.is_some(),
                    eyre::Report::new(HeldByPlan(why)),
                ));
            }
        }
        // A message looked at again before it is kept shows nothing until it
        // is.
        let shows_once_kept = look.is_some();
        if !shows_once_kept {
            shown.say(&sid, ChatProgress::Typing).await;
        }
        let said = desk
            .as_ref()
            .filter(|_| said_as.is_some())
            .and_then(|desk| {
                let saying = Saying::of(&desk.turn);
                keep_saying(service, &sid, &saying).map(|before| (saying, before))
            });
        let progress = Box::pin(workforce_common::work_use::within_opt(
            work.clone(),
            workforce_agent::runner::with_desk(
                Some(scope),
                crate::turn_loop::kept_if::kept_if(
                    look,
                    service.process_message_with_progress(
                        channel,
                        owner,
                        None,
                        prompt,
                        relay.as_deref(),
                        Some(&sid),
                        None,
                        told,
                        None,
                        None,
                        Some(inbox),
                        None,
                        None,
                        None,
                        model.as_deref(),
                        None,
                        None,
                        None,
                        None,
                        None,
                        Some(TrustLevel::Paired),
                        Some(live.cancel_token()),
                        None,
                        None,
                    ),
                ),
            ),
        ))
        .await;
        let progress = match progress {
            Ok(progress) => progress,
            Err(e) => {
                self.tell_if_stopped(service, work.as_ref()).await;
                if e.downcast_ref::<Unreached>().is_some() {
                    // Before the DM is free for a turn on what was typed.
                    drop(phoned);
                    let spoken = said.filter(|(s, _)| s.voice_turn || s.dictated);
                    if let Some((saying, before)) = &spoken {
                        resaid(service, &sid, |session| saying.take_back(session, before));
                    }
                    self.answer_heard(service, owner, live, &sid, heard).await;
                    return Err(e);
                }
                if let Some(desk) = desk.filter(|_| !crate::session_turn_claim::held(&e)) {
                    // Held on another copy of the hub, the DM shows that turn.
                    let end = crate::desk_surface::turn_end(service, &sid, &desk, None);
                    shown.say(&sid, ChatProgress::TurnEnd(end)).await;
                }
                return Err(ended_early(&live, author.is_some(), e));
            }
        };
        if shows_once_kept {
            shown.say(&sid, ChatProgress::Typing).await;
        }
        let session_id = progress.session_id.clone();
        if let Some(asked) = ASKED.try_with(|a| a.take()).ok().flatten() {
            let _ = asked.send(());
        }
        let shown = if session_id == sid {
            shown
        } else {
            self.rolled(&sid, &session_id);
            shown.rolled(service, &sid, &session_id)
        };
        if let (Some(author), Some(relay)) = (author, relay.as_deref()) {
            self.relayed(service, &session_id, relay, author, &shown)
                .await;
        }
        let mentions = crate::gateway::mentions_for(service, &session_id);
        let forward = shown.forward(&session_id, mentions);
        let conducted =
            crate::live_turns::conduct(&mut live, service, progress, forward, None).await;
        self.tell_if_stopped(service, work.as_ref()).await;
        let acted = match &conducted.ending {
            Ending::Finished(Ok(result)) => result
                .tool_invocations
                .iter()
                .any(|t| ran_call(t) && !super::tools::only_looks(&t.tool_name, &t.input)),
            _ => false,
        };
        let answer = match &conducted.ending {
            Ending::Finished(Ok(result)) => Ok(result.response.clone()),
            Ending::Finished(Err(e)) => Err(
                match e
                    .chain()
                    .find_map(|c| c.downcast_ref::<crate::session_turn_claim::TurnClaimHeld>())
                {
                    Some(held) => eyre::Report::new(held.clone()),
                    None => eyre::Report::new(TurnFailed(format!("{e:#}"))),
                },
            ),
            Ending::Stopped => Err(eyre::Report::new(TurnStopped)),
            Ending::Failed(e) => Err(eyre::Report::new(TurnFailed(e.clone()))),
        };
        let end = desk.map(|desk| {
            let end = crate::desk_surface::turn_end(service, &session_id, &desk, None);
            ChatProgress::TurnEnd(end)
        });
        for progress in conducted.closing(service).into_iter().chain(end) {
            shown.say(&session_id, progress).await;
        }
        // Before the session is free for a turn on another's words.
        drop(phoned);
        drop(live);
        Ok(Ran {
            session_id,
            answer: answer?,
            acted,
        })
    }
}

/// The DM's turn that goes on with the one begun on the message `id`, as its
/// frames name it.
pub(super) fn dm_turn_on(id: Uuid) -> DeskTurnContext {
    dm_turn(Some(&SaidAs {
        id: id.to_string(),
        spoken: false,
    }))
}

/// A turn of the DM as its frames name it: by the id of the message it runs
/// on, when that has one of its own.
fn dm_turn(said: Option<&SaidAs>) -> DeskTurnContext {
    let spoken = said.is_some_and(|said| said.spoken);
    DeskTurnContext::new(
        said.map_or_else(DeskTurn::in_dm, |said| said_on_phone(said.spoken)),
        DESK_CHANNEL,
        None,
        spoken,
        said.map(|said| said.id.clone()),
        Uuid::new_v4().to_string(),
    )
}

/// Keeps in the session `sid` how the message its next turn runs on was
/// said, as a connection to the DM does for one typed or spoken there. The
/// session's metadata before that, when it changed it.
fn keep_saying(service: &AgentService, sid: &str, saying: &Saying) -> Option<Value> {
    let mut before = None;
    resaid(service, sid, |session| {
        let was = session.metadata.clone();
        let changed = saying.keep(session);
        before = changed.then_some(was);
        changed
    });
    before
}

/// Saves the session `sid` as `change` leaves it, when that says it did.
fn resaid(service: &AgentService, sid: &str, change: impl FnOnce(&mut Session) -> bool) {
    let kept = service.sessions.get(sid).and_then(|session| {
        let changed = session.and_then(|mut session| change(&mut session).then_some(session));
        changed.map_or(Ok(()), |session| service.sessions.save(&session))
    });
    if let Err(e) = kept {
        tracing::warn!(session_id = %sid, error = %format!("{e:#}"), "keeping how a message was said failed");
    }
}

/// The person's turn in the DM on a message from their phone, which reads
/// the answer to one that was `spoken` with a voice that takes no directions.
pub(crate) fn said_on_phone(spoken: bool) -> DeskTurn {
    let voice = || DeskVoice {
        reply: DeskReply::Spoken,
        speech: Some(DeskSpeech {
            provider: PLAIN_VOICE.into(),
            model: None,
        }),
    };
    DeskTurn {
        spoken,
        voice: spoken.then(voice),
        ..DeskTurn::in_dm()
    }
}

/// What a boss's turn runs on: `model` when the turn names one, else the
/// model `session` resolves for `prompt` (its override, the agent's, its
/// default).
pub(super) struct TurnOn<'a> {
    pub(super) session: &'a workforce_common::session::Session,
    pub(super) prompt: &'a str,
    pub(super) model: Option<&'a str>,
}

/// The plan login the boss's own turn `work` for `owner` runs on: the
/// owner's, for the model the turn runs on.
pub(super) async fn wake_login(
    service: &AgentService,
    owner: &str,
    work: &workforce_common::work_use::Work,
    on: TurnOn<'_>,
) -> Option<crate::hub_core::logins::resolve::Login> {
    let runs_on = on.model.map_or_else(
        || service.resolve_chat_model(on.session, on.prompt),
        str::to_string,
    );
    let person = owner.parse::<uuid::Uuid>().ok();
    workforce_common::work_use::within(
        work.clone(),
        crate::user_config::billed_to(
            person,
            crate::turn_loop::plan_login(service, Some(&runs_on)),
        ),
    )
    .await
}

/// The plan guard's word on the boss's own turn `work` for `owner`, on
/// `login`.
fn plan_admits_on(
    service: &AgentService,
    owner: &str,
    work: &workforce_common::work_use::Work,
    login: Option<&crate::hub_core::logins::resolve::Login>,
) -> crate::cost_governor::Admission {
    workforce_common::work_use::sync_within_opt(Some(work.clone()), || {
        service.cost_governor.preflight_on(
            service.agent_id.as_str(),
            Some(owner),
            crate::cost_governor::OnPlan { login },
        )
    })
}

impl CrewHub {
    /// Why the plan guard holds the boss's own turn `work` for `owner`, if
    /// it does. A runaway is asked of the person once, in the DM.
    async fn held_by_plan(
        &self,
        service: &Arc<AgentService>,
        owner: &str,
        work: &workforce_common::work_use::Work,
        on: TurnOn<'_>,
    ) -> Option<String> {
        use crate::cost_governor::Admission;
        let login = wake_login(service, owner, work, on).await;
        let admitted = plan_admits_on(service, owner, work, login.as_ref());
        self.note_wake(service, login, &admitted, chrono::Utc::now());
        match admitted {
            Admission::Waits(why) => Some(why),
            Admission::Stopped { why, .. } => {
                self.tell_stopped(service, work).await;
                Some(why)
            }
            _ => None,
        }
    }
}

/// The person's words a relayed turn answers, kept as that turn's and
/// dropped when it is done.
struct Theirs<'a>(
    &'a parking_lot::Mutex<std::collections::HashMap<String, String>>,
    String,
    String,
);

impl<'a> Theirs<'a> {
    fn keep(
        turns: &'a parking_lot::Mutex<std::collections::HashMap<String, String>>,
        sid: &str,
        words: String,
    ) -> Self {
        turns.lock().insert(sid.to_string(), words.clone());
        Self(turns, sid.to_string(), words)
    }
}

impl Drop for Theirs<'_> {
    /// Only these words: the person's next turn, begun in the same DM by
    /// now, keeps its own.
    fn drop(&mut self) {
        let mut turns = self.0.lock();
        if turns.get(&self.1) == Some(&self.2) {
            turns.remove(&self.1);
        }
    }
}

/// The turns begun on words from a phone: by session, the phone and the
/// turn.
pub(super) type PhoneTurns = parking_lot::Mutex<HashMap<String, (Uuid, Uuid)>>;

/// A turn on a phone's words, known as one until it is done, in whatever
/// session it runs on in.
pub(crate) struct Phoned(Arc<PhoneTurns>, Uuid);

impl Phoned {
    pub(super) fn mark(turns: &Arc<PhoneTurns>, sid: &str, phone: Uuid) -> Self {
        let turn = Uuid::new_v4();
        turns.lock().insert(sid.to_string(), (phone, turn));
        Self(Arc::clone(turns), turn)
    }

    /// [`Self::mark`], but for a turn known already as one on a phone's
    /// words: it stays that phone's.
    pub(super) fn mark_unknown(turns: &Arc<PhoneTurns>, sid: &str, phone: Uuid) -> Option<Self> {
        let turn = Uuid::new_v4();
        match turns.lock().entry(sid.to_string()) {
            Entry::Occupied(_) => return None,
            Entry::Vacant(free) => free.insert((phone, turn)),
        };
        Some(Self(Arc::clone(turns), turn))
    }
}

impl Drop for Phoned {
    fn drop(&mut self) {
        self.0.lock().retain(|_, (_, turn)| *turn != self.1);
    }
}

/// What the person's own words, sent as `id`, are kept in the DM under, from
/// `phone` when they came from one.
pub(crate) fn theirs_mark(phone: Option<Uuid>, id: &str) -> String {
    marked(THEIRS_MARK, phone, id)
}

/// What a message `id` of someone else's is kept under in the DM, sent on
/// `phone`'s words when one asked for it.
pub(crate) fn sent_on_mark(phone: Option<Uuid>, id: &str) -> String {
    marked(SENT_ON_MARK, phone, id)
}

fn marked(mark: &str, phone: Option<Uuid>, id: &str) -> String {
    let phone = phone.map(|p| format!("{PHONE_MARK}{p}:"));
    format!("{mark}{}{id}", phone.unwrap_or_default())
}

/// The phone a DM message kept under `mark` came from, if one.
pub(crate) fn phone_of(mark: &str) -> Option<Uuid> {
    let said = [THEIRS_MARK, SENT_ON_MARK]
        .into_iter()
        .find_map(|theirs| mark.strip_prefix(theirs))?;
    said.strip_prefix(PHONE_MARK)?
        .split_once(':')?
        .0
        .parse()
        .ok()
}

/// The phone a DM message kept under `mark` came from and the id it gave
/// it, if one.
pub(crate) fn sent_from(mark: &str) -> Option<(Uuid, Uuid)> {
    let id = mark.rsplit(':').next()?;
    phone_of(mark).zip(id.parse().ok())
}

/// A DM session marked as running a relayed message, unmarked when the
/// turn is done.
struct Relayed<'a>(
    &'a parking_lot::Mutex<std::collections::HashSet<String>>,
    String,
);

impl<'a> Relayed<'a> {
    fn mark(set: &'a parking_lot::Mutex<std::collections::HashSet<String>>, sid: &str) -> Self {
        set.lock().insert(sid.to_string());
        Self(set, sid.to_string())
    }
}

impl Drop for Relayed<'_> {
    fn drop(&mut self) {
        self.0.lock().remove(&self.1);
    }
}

impl CrewHub {
    /// The prompt just saved in `service`'s DM session `sid`, marked `relay`,
    /// is `author`'s: kept by its message, and sent to an open DM as it
    /// reads in history.
    async fn relayed(
        &self,
        service: &AgentService,
        sid: &str,
        relay: &str,
        author: Speaker,
        shown: &Shown,
    ) {
        // Saved, marked `relay`, before the turn began.
        let message = service.sessions.get(sid).ok().flatten().and_then(|s| {
            s.messages
                .iter()
                .rev()
                .find(|m| m.role == MessageRole::User && m.external_id.as_deref() == Some(relay))
                .map(|m| (m.id.clone(), m.content.clone()))
        });
        let Some((id, content)) = message else {
            tracing::warn!(session_id = %sid, "a message to the crew was not in its DM");
            return;
        };
        if let Err(e) = self
            .desk
            .store()
            .put_author(&id, service.agent_id.as_str(), &author)
            .await
        {
            tracing::warn!(error = %e, "keeping a message's author failed");
        }
        let said = ChatProgress::UserMessage {
            id,
            text: crate::desk_surface::shown(&content),
            author: serde_json::to_value(&author).ok(),
        };
        shown.say(sid, said).await;
    }

    /// The overseer's turn in `old` runs in its successor `new`: what is
    /// kept about the turn follows it.
    fn rolled(&self, old: &str, new: &str) {
        let mut turns = self.manager_turns.lock();
        if let Some(at) = turns.get(old).copied() {
            turns.insert(new.to_string(), at);
        }
        drop(turns);
        let mut listed = self.listed.lock();
        if let Some(l) = listed.get(old).cloned() {
            listed.insert(new.to_string(), l);
        }
        drop(listed);
        self.mind_turn_rolled(old, new);
        let mut phones = self.phone_turns.lock();
        if let Some(turn) = phones.get(old).copied() {
            phones.insert(new.to_string(), turn);
        }
        drop(phones);
        // What it decides on goes with it.
        self.picture_turn_rolled(old, new);
    }
}

/// A turn [`CrewHub::run_turn_with`] ran: the session it ran in, its
/// answer, and whether it did something.
pub(super) struct Ran {
    pub(super) session_id: String,
    pub(super) answer: String,
    pub(super) acted: bool,
}

impl Ran {
    fn said(self) -> (String, String) {
        (self.session_id, self.answer)
    }
}

/// Whether `call` was let run: one that failed may still have changed
/// something on its way.
fn ran_call(call: &workforce_agent::runner::ToolInvocation) -> bool {
    call.success || (call.policy_decision != "deny" && call.denial_reason.is_none())
}

#[cfg(test)]
mod tests {
    use super::{plan_admits_on, wake_login, TurnOn};
    use crate::cost_governor::Admission;
    use crate::serve::AgentService;
    use workforce_common::session::Session;
    use workforce_common::subscription::SubscriptionKind;
    use workforce_common::usage::{Window, SEVEN_DAY};
    use workforce_common::work_use::Work;

    const CLAUDE: &str = "claude-code:sonnet";
    const CHATGPT: &str = "chatgpt:gpt-6.1-sol";

    fn weekly(used: f64) -> Window {
        Window {
            used_percent: used,
            resets_at: Some(chrono::Utc::now() + chrono::Duration::days(3)),
            minutes: SEVEN_DAY,
        }
    }

    /// A boss on ChatGPT by default whose owner has a Claude and a ChatGPT
    /// plan, the Claude one at `claude`% of its week and the ChatGPT one at
    /// `chatgpt`%.
    async fn boss_with_plans(
        dir: &std::path::Path,
        claude: f64,
        chatgpt: f64,
    ) -> (std::sync::Arc<AgentService>, String, wiremock::MockServer) {
        let server = wiremock::MockServer::start().await;
        let service = crate::serve::testing::chatgpt_service(dir, &server, |_| {}).await;
        let owner = uuid::Uuid::new_v4();
        crate::serve::testing::store_chatgpt_login(&service, &owner.to_string());
        service
            .vault
            .as_ref()
            .unwrap()
            .set(
                &format!("users/{owner}/claude_code/oauth_token"),
                &format!("token-{}", uuid::Uuid::new_v4()),
            )
            .unwrap();
        let guard = service.cost_governor.plan_guard();
        for (kind, used) in [
            (SubscriptionKind::Claude, claude),
            (SubscriptionKind::ChatGpt, chatgpt),
        ] {
            let login =
                crate::user_config::billed_to(Some(owner), async { service.logins.resolve(kind) })
                    .await
                    .unwrap();
            guard.observe(&login, &[weekly(used)], chrono::Utc::now());
        }
        (service, owner.to_string(), server)
    }

    /// The plan guard's word on a notices turn of the boss, on the agent's
    /// model `agent` and its session's `session` override.
    async fn notices_turn(
        service: &AgentService,
        owner: &str,
        agent: Option<&str>,
        session: Option<&str>,
    ) -> Admission {
        *service.active_model.write() = agent.map(str::to_string);
        let mut dm = Session::new("desk", owner, service.agent_id.as_str());
        dm.set_model_override(session.map(str::to_string));
        let work = Work::boss(service.agent_id.as_str(), owner, "Desk");
        let on = TurnOn {
            session: &dm,
            prompt: "Notices: MAN-544 is waiting.",
            model: None,
        };
        let login = wake_login(service, owner, &work, on).await;
        plan_admits_on(service, owner, &work, login.as_ref())
    }

    fn waits_on(admitted: &Admission, plan: &str) {
        assert!(
            matches!(admitted, Admission::Waits(why) if why.contains(&format!("your weekly {plan} plan is at"))),
            "{admitted:?}"
        );
    }

    #[tokio::test]
    async fn a_bosss_turn_waits_only_on_the_plan_its_model_runs_on() {
        let dir = tempfile::tempdir().unwrap();
        // Claude nearly used up, ChatGPT not.
        let (service, owner, _server) = boss_with_plans(dir.path(), 95.0, 10.0).await;
        assert_eq!(
            notices_turn(&service, &owner, None, None).await,
            Admission::Proceed,
            "on its ChatGPT default"
        );
        waits_on(
            &notices_turn(&service, &owner, Some(CLAUDE), None).await,
            "Claude",
        );
        assert_eq!(
            notices_turn(&service, &owner, Some(CLAUDE), Some(CHATGPT)).await,
            Admission::Proceed,
            "its session switched back to ChatGPT"
        );
        waits_on(
            &notices_turn(&service, &owner, None, Some(CLAUDE)).await,
            "Claude",
        );
    }

    /// A turn admitted for the model it names is judged, and its turn
    /// counted, on that model's plan, never the agent's default's.
    #[tokio::test]
    async fn a_turn_admitted_on_a_model_is_judged_on_that_models_plan() {
        let dir = tempfile::tempdir().unwrap();
        // Claude nearly used up; the agent's default is on ChatGPT.
        let (service, owner, _server) = boss_with_plans(dir.path(), 95.0, 10.0).await;
        let work = Work::boss(service.agent_id.as_str(), &owner, "Desk");
        let admit = |model: Option<&'static str>| {
            let (service, owner, work) =
                (std::sync::Arc::clone(&service), owner.clone(), work.clone());
            async move {
                crate::user_config::billed_to(
                    owner.parse().ok(),
                    workforce_common::work_use::within(
                        work,
                        service.admit_turn_or_deny(Some(&owner), None, model),
                    ),
                )
                .await
            }
        };
        assert_eq!(admit(None).await, None, "on its ChatGPT default");
        assert!(
            admit(Some(CLAUDE))
                .await
                .is_some_and(|why| why.contains("your weekly Claude plan is at")),
            "on Claude"
        );
    }

    #[tokio::test]
    async fn a_bosss_turn_on_a_plan_with_room_runs_while_its_default_plan_is_nearly_used() {
        let dir = tempfile::tempdir().unwrap();
        // ChatGPT nearly used up, Claude not.
        let (service, owner, _server) = boss_with_plans(dir.path(), 10.0, 95.0).await;
        waits_on(&notices_turn(&service, &owner, None, None).await, "ChatGPT");
        assert_eq!(
            notices_turn(&service, &owner, Some(CLAUDE), None).await,
            Admission::Proceed,
            "the agent switched to Claude"
        );
        assert_eq!(
            notices_turn(&service, &owner, None, Some(CLAUDE)).await,
            Admission::Proceed,
            "its session switched to Claude"
        );
        waits_on(
            &notices_turn(&service, &owner, Some(CLAUDE), Some(CHATGPT)).await,
            "ChatGPT",
        );
    }
}
