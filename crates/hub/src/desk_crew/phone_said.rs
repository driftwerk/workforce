//! What the person says from a phone to an agent whose DM runs in turns of
//! its own. A phone that may run things says it into the turn running, as
//! the person's computer does; one that may not waits for a turn of its own,
//! which is what holds the agent to what that phone may have done. The
//! messages waiting on a DM each get their turn in the order they came, and
//! one sent again while it waits is the same message.
//!
//! Whether the phone still reaches the agent is looked at again. For a
//! message with a turn of its own: as that turn is about to begin, once more
//! when it has the DM, and last just before the message is kept there. For
//! one offered to the turn running: as it is offered, and each time that
//! turn's run is about to take it in or, the run having ended without an
//! answer, just before it is kept ([`super::phone_intake`]). A message that
//! turn didn't have is looked at again here once the turn is over: it is
//! said in a turn of its own, or its sender is told why not.
//!
//! What waits is kept in this process alone: its sender is told it isn't
//! kept yet, and sends it again until it is. Where each stands, and what its
//! turn came to, is kept for every copy of the hub
//! ([`workforce_desk::phone_message_store`]).

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use eyre::Result;
use futures::FutureExt;
use tokio::sync::{watch, Mutex};
use uuid::Uuid;
use workforce_common::channels::DESK_CHANNEL;
use workforce_common::session::{MessageRole, Session, SessionMessage, SessionStore};
use workforce_core::desk::DeliveryKind;
use workforce_desk::phone::{self, speaker, speaking, Allowed};
use workforce_desk::phone_message_store::{Begun, MessageState, Named};
use workforce_desk::store::DeskStore;
use workforce_nats::chat::TurnControl;

use super::deliver::{dm_turn_on, sent_from, theirs_mark, told_when_asked};
use super::CrewHub;
use crate::boss::store::{BossStore, Conversation, WorkItem};
use crate::boss::work::asks::{message_of, messages_of};
use crate::desk_phones::reach::{Reach, Unreached};
use crate::desk_surface::message_in_chain;
use crate::gateway::steer;
use crate::hub_core::live_turns::TurnBusy;
use crate::live_turns::{Ending, LiveTurn, PickedUp, Unfreed};
use crate::serve::{chat_turn, AgentService};
use crate::session_turn_claim;
use crate::shutdown::Settling;
use crate::turn_loop::carry_on::continues;
use crate::turn_loop::kept_if::Look;

/// The most messages one DM has waiting.
const WAITING_MAX: usize = 20;
/// How many sessions before a DM's own a message sent again is looked for
/// in: it was sent moments ago, or while the phone was offline.
const EARLIER_SESSIONS: usize = 5;
/// How often a message on its way to its turn is said to be.
const STANDS: Duration = Duration::from_secs(20);

/// Where a message from a phone is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Said {
    Waiting,
    /// In the DM.
    Kept,
    /// Its phone no longer reaches the agent.
    Refused(Unreached),
    /// It couldn't be said.
    Lost,
    /// The person took it back before it had its turn.
    TakenBack,
}

/// What a turn fails to begin with on a message its person took back.
#[derive(Debug)]
struct TakenBack;

impl std::fmt::Display for TakenBack {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the person took the message back")
    }
}

impl std::error::Error for TakenBack {}

/// The messages phones sent each DM (an agent's, with its person) that
/// aren't answered yet.
pub(super) type PhoneLines = parking_lot::Mutex<HashMap<(String, String), Line>>;

/// One DM's.
#[derive(Default)]
pub(super) struct Line {
    /// Held by the one whose turn is next or runs: fair, so the rest go in
    /// the order they came.
    turn: Arc<Mutex<()>>,
    /// Each by the mark it is kept under.
    said: HashMap<String, watch::Receiver<Said>>,
}

/// One message's place in its DM's line, given up when this is dropped.
struct Place {
    crew: Arc<CrewHub>,
    dm: (String, String),
    mark: String,
}

impl Drop for Place {
    fn drop(&mut self) {
        let mut lines = self.crew.phone_lines.lock();
        if let Some(line) = lines.get_mut(&self.dm) {
            line.said.remove(&self.mark);
            if line.said.is_empty() {
                lines.remove(&self.dm);
            }
        }
    }
}

/// Whether the DM `head`, or a session it went on from lately, holds the
/// message kept under `mark`, for a turn of it: not a row that only shows
/// it, as a boss's conversation keeps before it is given it.
pub(crate) fn holds(sessions: &dyn SessionStore, head: &str, mark: &str) -> Result<bool> {
    let mut next = sessions.get(head)?;
    for _ in 0..=EARLIER_SESSIONS {
        let Some(session) = next else {
            return Ok(false);
        };
        if session.messages.iter().any(|m| m.asks(mark)) {
            return Ok(true);
        }
        // Asked which of them a turn has only for the few it has at all.
        if sessions.archived_as(&session.id, mark)? {
            let (agent, owner) = (&session.agent_id, &session.owner);
            let asked = sessions.archive_asks(agent, owner, &session.channel, mark)?;
            if asked.is_some() {
                return Ok(true);
            }
        }
        next = match session.prev_session_id() {
            Some(earlier) => sessions.get(earlier)?,
            None => None,
        };
    }
    Ok(false)
}

/// Whether the DM of `owner` with the agent of `service` holds the message
/// kept under `mark`.
fn dm_holds(service: &AgentService, owner: &str, mark: &str) -> Result<bool> {
    let sessions = service.sessions.as_ref();
    let dm = sessions.get_or_create(DESK_CHANNEL, owner, service.agent_id.as_str())?;
    holds(sessions, &dm.id, mark)
}

/// A reply the DM shows to a phone's message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Reply {
    /// The row that answers it.
    pub(crate) id: String,
    /// The messages from that phone said before it that the same row is the
    /// first to answer.
    pub(crate) with: Vec<Named>,
}

/// What answers the message kept under `mark` in the DM of `owner` with the
/// agent of `service`: none when the DM doesn't hold it, and no reply when
/// nothing does. What comes after words the person said elsewhere may answer
/// those, and isn't taken for this one's.
pub(crate) fn answer_kept(
    service: &AgentService,
    owner: &str,
    mark: &str,
) -> Result<Option<Option<Reply>>> {
    if !dm_holds(service, owner, mark)? {
        return Ok(None);
    }
    let dm = service.sessions.find(DESK_CHANNEL, owner)?;
    let phone_of = |mark: &str| sent_from(mark).map(|(phone, _)| phone);
    let elsewhere = |m: &&SessionMessage| {
        let theirs = m.role == MessageRole::User && !continues(&m.content);
        theirs && m.external_id.as_deref().and_then(phone_of) != phone_of(mark)
    };
    let rows = dm.as_ref().map_or(&[][..], |dm| dm.messages.as_slice());
    let said = |m: &SessionMessage| m.external_id.as_deref() == Some(mark);
    let (before, since) = rows.split_at(rows.iter().position(said).unwrap_or(rows.len()));
    let answers = |m: &SessionMessage| {
        let beside = |kind| kind != DeliveryKind::Resumed;
        let aside = m
            .desk
            .as_ref()
            .is_some_and(|d| d.delivery.is_some_and(beside));
        m.answers() && !aside && !m.content.trim().is_empty()
    };
    let mut after = since.iter().take_while(|m| !elsewhere(m));
    let Some(reply) = after.find(|m| answers(m)) else {
        return Ok(Some(None));
    };
    let with = before
        .iter()
        .rev()
        .take_while(|m| !answers(m) && !elsewhere(m))
        // A row only shown asks nothing.
        .filter_map(|m| m.external_id.as_deref().filter(|id| m.asks(id)))
        .filter_map(sent_from)
        .collect();
    Ok(Some(Some(Reply {
        id: reply.id.clone(),
        with,
    })))
}

/// The messages from a phone, and that phone, that the turn of `session`
/// begun on its message `id` answered, when it began on one's: those the
/// person said since are in the turn that goes on with it.
pub(crate) fn picked_up(session: &Session, id: &str) -> Option<(Uuid, PickedUp)> {
    let theirs = |m: &&SessionMessage| m.role == MessageRole::User && !continues(&m.content);
    let began = session.messages.iter().position(|m| m.id == id)?;
    let began = session.messages[..=began]
        .iter()
        .rposition(|m| theirs(&m))?;
    let mut marks = session.messages[began..]
        .iter()
        .filter(theirs)
        .map(|m| m.external_id.clone());
    let opening = marks.next().flatten()?;
    let (phone, id) = sent_from(&opening)?;
    let picked_up = PickedUp {
        desk: dm_turn_on(id),
        opening,
        joined: marks.collect(),
    };
    Some((phone, picked_up))
}

impl PickedUp {
    /// What each message is kept under, oldest first.
    pub(crate) fn marks(&self) -> impl Iterator<Item = Option<&str>> {
        let joined = self.joined.iter().map(Option::as_deref);
        std::iter::once(Some(self.opening.as_str())).chain(joined)
    }

    /// Those that came from phones.
    pub(crate) fn named(&self) -> Vec<Named> {
        self.marks().flatten().filter_map(sent_from).collect()
    }
}

/// Has the turn going on with `theirs` begin on them: whether it may, which
/// it may not once the person stopped the one it began on.
pub(crate) async fn goes_on(service: &AgentService, theirs: &PickedUp) -> bool {
    let Some((crew, _)) = super::for_agent(service) else {
        return true;
    };
    let (store, agent) = (crew.desk.store(), service.agent_id.as_str());
    let mut may = true;
    let begin = async {
        for (n, of) in theirs.named().into_iter().enumerate() {
            let begun = store.phone_message_begins(agent, of).await?;
            may &= n > 0 || begun != Begun::Stopped;
        }
        eyre::Ok(())
    };
    noted(agent, begin).await;
    may
}

/// Keeps that the turn going on with `theirs` never ran, for `why`, or as
/// the person `stopped` it: they wait for it still while another holds the
/// session.
pub(crate) async fn never_ran(
    service: &AgentService,
    theirs: &PickedUp,
    stopped: bool,
    why: &eyre::Report,
) {
    let held = !stopped && session_turn_claim::held(why);
    let Some((crew, _)) = super::for_agent(service).filter(|_| !held) else {
        return;
    };
    let (store, agent) = (crew.desk.store(), service.agent_id.as_str());
    let state = match stopped {
        true => MessageState::Stopped,
        false => MessageState::Failed,
    };
    let of = theirs.named();
    noted(agent, store.phone_messages_ended(agent, &of, state, None)).await;
}

/// Keeps what `turn`, ended as `ending` says, came to for the messages from
/// phones it was asked with: before its end is told. One it never read, or
/// may not have, waits again, and one the hub cut short as it stops is left
/// as it is, for the hub that goes on with it.
pub(crate) async fn turn_over(service: &AgentService, turn: &LiveTurn, ending: &Ending) {
    let Some((stamp, joined)) = turn.asked_as() else {
        return;
    };
    let asked = speaker().zip(stamp.turn_ref.and_then(|id| id.parse().ok()));
    let log = turn.heard_log();
    let read = |mark: &String| match ending {
        Ending::Finished(Ok(result)) => {
            let mut taken = result.injected_user_messages.iter();
            log.begun_with(mark) || taken.any(|m| m.external_id.as_ref() == Some(mark))
        }
        _ => true,
    };
    let (read, unread): (Vec<String>, Vec<String>) = joined.into_iter().partition(read);
    let of = |marks: Vec<String>| marks.into_iter().filter_map(|mark| sent_from(&mark));
    let had: Vec<Named> = asked.into_iter().chain(of(read)).collect();
    let unread: Vec<Named> = of(unread).chain(of(log.refused())).collect();
    if had.is_empty() && unread.is_empty() {
        return;
    }
    let (state, reply) = match ending {
        Ending::Finished(Ok(result)) if result.response.trim().is_empty() => {
            (MessageState::Unanswered, None)
        }
        Ending::Finished(Ok(_)) => (MessageState::Answered, Some(stamp.reply_id.as_str())),
        Ending::Stopped if crate::shutdown::in_progress() => return,
        Ending::Stopped => (MessageState::Stopped, None),
        Ending::Finished(Err(_)) | Ending::Failed(_) => (MessageState::Failed, None),
    };
    let Some((crew, _)) = super::for_agent(service) else {
        return;
    };
    let (store, agent) = (crew.desk.store(), service.agent_id.as_str());
    let kept = async {
        store
            .phone_messages_ended(agent, &had, state, reply)
            .await?;
        store.phone_messages_unread(agent, &unread).await
    };
    noted(agent, kept).await;
}

/// Waits for `kept`, which keeps where a phone's messages to `agent` stand:
/// what couldn't be is found out later from the conversation.
async fn noted(agent: &str, kept: impl Future<Output = Result<()>>) {
    if let Err(e) = kept.await {
        tracing::warn!(%agent, error = %format!("{e:#}"), "where a phone's message to an agent stands wasn't kept");
    }
}

/// A message from a phone on its way to an agent.
struct Message<'a> {
    service: &'a Arc<AgentService>,
    owner: &'a str,
    phone: Uuid,
    id: &'a str,
    mark: &'a str,
    text: &'a str,
    spoken: bool,
    kept: Kept<'a>,
}

impl Message<'_> {
    fn held(&self) -> Result<bool> {
        dm_holds(self.service, self.owner, self.mark)
    }
}

/// A message on its way, as every copy of the hub knows it.
#[derive(Clone, Copy)]
struct Kept<'a> {
    store: &'a DeskStore,
    agent: &'a str,
    of: Named,
}

impl<'a> Kept<'a> {
    /// Its turn begins: an error, [`TakenBack`], once the person did.
    async fn begins(self) -> Result<Begins<'a>> {
        match self.store.phone_message_begins(self.agent, self.of).await? {
            Begun::Stopped => Err(TakenBack.into()),
            begun => Ok(Begins(self, begun)),
        }
    }

    async fn held(self) {
        noted(
            self.agent,
            self.store.phone_message_kept(self.agent, self.of),
        )
        .await;
    }

    async fn failed(self) {
        noted(
            self.agent,
            self.store.phone_message_failed(self.agent, self.of),
        )
        .await;
    }

    /// `answered`, saying throughout that the message is on its way.
    async fn while_answered<T>(self, answered: impl Future<Output = T>) -> T {
        let stands = async {
            loop {
                tokio::time::sleep(STANDS).await;
                let stands = self.store.phone_message_stands(self.agent, self.of);
                noted(self.agent, stands).await;
            }
        };
        tokio::select! {
            answered = answered => answered,
            never = stands => never,
        }
    }
}

/// A message whose turn was to begin, and whether it had already: on
/// another copy of the hub, it is that copy's to say that it didn't.
#[derive(Clone, Copy)]
struct Begins<'a>(Kept<'a>, Begun);

impl Begins<'_> {
    /// The turn it was to have didn't take it.
    async fn waits(self) {
        let Self(Kept { store, agent, of }, Begun::Now(begun)) = self else {
            return;
        };
        noted(agent, store.phone_message_waits(agent, of, begun)).await;
    }
}

impl CrewHub {
    /// Where the message `id` that `owner` sent the agent of `service` from
    /// `phone` is, as that changes, when it came before: on its way through
    /// this copy of the hub, or in the DM. None for one that is new here.
    pub(crate) fn phone_sent(
        &self,
        service: &AgentService,
        owner: &str,
        phone: Uuid,
        id: Uuid,
    ) -> Result<Option<watch::Receiver<Said>>> {
        let mark = theirs_mark(Some(phone), &id.to_string());
        let dm = (service.agent_id.as_str().to_string(), owner.to_string());
        let on_its_way = self
            .phone_lines
            .lock()
            .get(&dm)
            .and_then(|line| line.said.get(&mark).cloned());
        if on_its_way.is_some() {
            return Ok(on_its_way);
        }
        let held = dm_holds(service, owner, &mark)?;
        Ok(held.then(|| watch::channel(Said::Kept).1))
    }

    /// Has the agent of `service` answer `text`, which `owner` sent it from
    /// `phone` as message `id`, aloud when it was `spoken`: where it is, as
    /// that changes. One already on its way is that one. None when too many
    /// wait on its DM.
    pub(crate) fn phone_said(
        &self,
        service: Arc<AgentService>,
        owner: String,
        phone: Uuid,
        id: Uuid,
        text: String,
        spoken: bool,
    ) -> Option<watch::Receiver<Said>> {
        let (named, id) = (id, id.to_string());
        let mark = theirs_mark(Some(phone), &id);
        let dm = (service.agent_id.as_str().to_string(), owner.clone());
        let (at, seen) = watch::channel(Said::Waiting);
        let turn = {
            let mut lines = self.phone_lines.lock();
            let line = lines.entry(dm.clone()).or_default();
            if let Some(on_its_way) = line.said.get(&mark) {
                return Some(on_its_way.clone());
            }
            if line.said.len() >= WAITING_MAX {
                return None;
            }
            line.said.insert(mark.clone(), seen.clone());
            Arc::clone(&line.turn)
        };
        let crew = self.me();
        let place = Place {
            crew: Arc::clone(&crew),
            dm,
            mark: mark.clone(),
        };
        let settling = Settling::begin();
        tokio::spawn(speaking(Some(phone), async move {
            let _held = (settling, place);
            let kept = Kept {
                store: crew.desk.store(),
                agent: service.agent_id.as_str(),
                of: (phone, named),
            };
            let message = Message {
                service: &service,
                owner: &owner,
                phone,
                id: &id,
                mark: &mark,
                text: &text,
                spoken,
                kept,
            };
            let answered = crew.phone_answered(&message, &turn, &at);
            let unsaid = match kept.while_answered(answered).await {
                Ok(()) => Said::Lost,
                Err(e) if e.is::<TakenBack>() => Said::TakenBack,
                Err(e) => {
                    let stopping = crew.state.drain_token.is_cancelled();
                    if !stopping {
                        kept.failed().await;
                    }
                    tracing::warn!(agent_id = %service.agent_id, error = %format!("{e:#}"), "a phone's message to an agent wasn't answered");
                    let unreached = e.downcast_ref::<Unreached>();
                    unreached.cloned().map_or(Said::Lost, Said::Refused)
                }
            };
            at.send_if_modified(|at| {
                let waited = *at == Said::Waiting;
                if waited {
                    *at = unsaid;
                }
                waited
            });
        }));
        Some(seen)
    }

    /// Has `message` answered: in the turn running when its phone may run
    /// things, else, or when that turn never read it, in one of its own once
    /// it is its `turn` and the DM is free. One the DM holds isn't said
    /// again, nor any whose phone no longer reaches the agent.
    async fn phone_answered(
        &self,
        message: &Message<'_>,
        turn: &Mutex<()>,
        at: &watch::Sender<Said>,
    ) -> Result<()> {
        let kept = || async {
            message.kept.held().await;
            at.send_replace(Said::Kept);
        };
        if message.held()? {
            kept().await;
            return Ok(());
        }
        let mut taken = self.phone_steers(message).await?;
        let _turn = tokio::select! {
            () = self.state.drain_token.cancelled() => return Err(Unfreed::Stopped.into()),
            turn = turn.lock() => turn,
        };
        self.run_dm_turn_queued(message.service, message.owner, move || {
            // In the turn that runs: nothing to do before it ends.
            let waits = std::mem::take(&mut taken);
            async move {
                if waits {
                    return Err(TurnBusy.into());
                }
                if message.held()? {
                    kept().await;
                    return Ok(());
                }
                if self.phone_steers(message).await? {
                    return Err(TurnBusy.into());
                }
                // A turn on another copy may have taken it in, saved it and
                // ended since.
                if message.held()? {
                    kept().await;
                    return Ok(());
                }
                let begins = message.kept.begins().await?;
                let (asked, heard) = tokio::sync::oneshot::channel();
                let turn = told_when_asked(
                    asked,
                    chat_turn(crate::message_origin::came_from(
                        Some(crate::message_origin::of_phone(message.spoken)),
                        self.run_dm_turn_as(
                            message.service,
                            message.owner,
                            message.text,
                            message.id.to_string(),
                            message.spoken,
                        ),
                    )),
                );
                let told = async {
                    if heard.await.is_ok() {
                        self.has_its_turn(message, begins, true).await;
                        at.send_replace(Said::Kept);
                    }
                };
                let answered = tokio::join!(turn, told).0.map(drop);
                if answered.as_ref().is_err_and(session_turn_claim::held) {
                    begins.waits().await;
                }
                answered
            }
        })
        .await
    }

    /// Offers `message` to the turn running in its DM, when its phone may
    /// run things: whether that turn has it. An error, [`Unreached`], when
    /// the agent doesn't take the phone's messages now.
    async fn phone_steers(&self, message: &Message<'_>) -> Result<bool> {
        let allowed = self.phone_reaches(message.service, message.phone).await?;
        if !allowed.may_run {
            return Ok(false);
        }
        let begins = message.kept.begins().await?;
        let taken = self
            .offered(
                message.service,
                message.owner,
                message.mark,
                message.text,
                Some(crate::message_origin::of_phone(message.spoken)),
            )
            .await;
        match taken {
            true => {
                self.has_its_turn(message, begins, false).await;
                self.shown_anew(message.service, message.owner).await;
            }
            false => begins.waits().await,
        }
        Ok(taken)
    }

    /// Keeps that the turn that `begins` has `message`, which the DM `holds`
    /// or not yet, though another copy of the hub whose turn didn't take it
    /// has it wait again: that turn is cut when the person took it back
    /// meanwhile.
    async fn has_its_turn(&self, message: &Message<'_>, begins: Begins<'_>, holds: bool) {
        let Begins(Kept { store, agent, of }, begun) = begins;
        let has = async {
            let stands = store.phone_message_has_turn(agent, of, begun.known_by(), holds);
            if stands.await? != Some(MessageState::Stopped) {
                return Ok(());
            }
            let service = message.service;
            if let Some(dm) = service.sessions.find(DESK_CHANNEL, message.owner)? {
                let stop = TurnControl::CancelMessage {
                    id: message.mark.to_string(),
                    known: Vec::new(),
                };
                steer(service.nats().as_ref(), service, &dm.id, stop).await;
            }
            eyre::Ok(())
        };
        noted(agent, has).await;
    }

    /// Posts `row` with `post`, what `c` tells the person in their DM, kept
    /// before it is announced as the answer to `messages`, so a phone that
    /// listens hears it as that; and no longer when it was never posted.
    pub(super) async fn posted_to_phones<T>(
        &self,
        service: &AgentService,
        c: &Conversation,
        messages: &[Named],
        row: &str,
        post: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        self.phone_told(c, messages, row).await;
        let posted = post.await;
        if posted.is_err() && !messages.is_empty() {
            let agent = c.key.agent.as_str();
            let unsaid = async {
                // A post may fail once its row is there.
                let sessions = service.sessions.as_ref();
                let there = match sessions.find(DESK_CHANNEL, &c.key.person)? {
                    Some(dm) => message_in_chain(sessions, &dm.id, row)?.is_some(),
                    None => false,
                };
                match there {
                    true => eyre::Ok(()),
                    false => self.desk.store().phone_reply_unsaid(agent, row).await,
                }
            };
            noted(agent, unsaid).await;
        }
        posted
    }

    /// Keeps that `row`, which `c` tells the person in their DM, answers the
    /// `messages` from phones.
    pub(super) async fn phone_told(&self, c: &Conversation, messages: &[Named], row: &str) {
        let agent = c.key.agent.as_str();
        let phones = self.desk.store();
        noted(agent, phones.phone_messages_replied(agent, messages, row)).await;
    }

    /// Has the turn running in `owner`'s DM with the agent of `service` say
    /// again how it stands, with the messages that joined it.
    async fn shown_anew(&self, service: &AgentService, owner: &str) {
        if let Ok(Some(dm)) = service.sessions.find(DESK_CHANNEL, owner) {
            let nats = service.nats();
            steer(nats.as_ref(), service, &dm.id, TurnControl::Snapshot).await;
        }
    }

    /// What `phone` may do, read now, when the agent of `service` takes its
    /// messages; else why not.
    pub(crate) async fn phone_reaches(
        &self,
        service: &AgentService,
        phone: Uuid,
    ) -> Result<Allowed, Unreached> {
        let holds = crate::desk_phones::holds(&self.state);
        let allowed = phone::allowed(&self.desk, phone, &holds)
            .await
            .map_err(Unreached::Refused)?;
        Reach::new(&self.state, self, &allowed).talks_with(service.agent_id.as_str())?;
        Ok(allowed)
    }

    /// [`Self::phone_reaches`] as the look a turn's message is kept by.
    pub(super) fn phone_look(&self, service: &Arc<AgentService>, phone: Uuid) -> Look {
        let (crew, service) = (self.me(), Arc::clone(service));
        Arc::new(move || {
            let (crew, service) = (Arc::clone(&crew), Arc::clone(&service));
            async move {
                crew.phone_reaches(&service, phone).await?;
                Ok(())
            }
            .boxed()
        })
    }
}

/// The messages from phones that `asks` were asked in.
pub(super) fn from_phones(asks: &[WorkItem]) -> Vec<Named> {
    let marks = asks.iter().filter_map(message_of);
    marks.filter_map(sent_from).collect()
}

/// The messages from phones that the turn `c` runs is on.
pub(super) async fn from_phones_given(store: &dyn BossStore, c: &Conversation) -> Vec<Named> {
    let marks = messages_of(store, c.id, &c.latest_turn()).await;
    let marks = marks.inspect_err(|e| {
        tracing::warn!(conversation = %c.id, error = %format!("{e:#}"), "which messages from phones a boss's turn is on couldn't be read");
    });
    let marks = marks.unwrap_or_default();
    marks.iter().filter_map(|mark| sent_from(mark)).collect()
}

#[cfg(test)]
mod tests {
    use workforce_common::channels::desk::DeskMark;
    use workforce_common::session::JsonlSessionStore;

    use super::*;

    /// A message sent again is found once its session went on without it,
    /// or into another.
    #[test]
    fn a_message_is_held_in_the_archive_and_in_the_sessions_before() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = JsonlSessionStore::new(dir.path()).unwrap();
        let first = sessions.get_or_create(DESK_CHANNEL, "sam", "desk").unwrap();
        let held = |head: &str| holds(&sessions, head, "m1").unwrap();
        assert!(!held(&first.id));
        let said = SessionMessage::user("Don't merge that.", Some("m1"), None, None);
        sessions.append_to_archive(&first.id, &said).unwrap();
        assert!(held(&first.id), "though its live messages lost it");

        let mut next = sessions.get_or_create("cli", "sam", "desk").unwrap();
        assert!(!held(&next.id));
        next.set_prev_session_id(&first.id);
        sessions.save(&next).unwrap();
        assert!(held(&next.id));
        assert!(!holds(&sessions, &next.id, "m2").unwrap());

        // Only shown there, no turn has it.
        let mut shown = SessionMessage::user("Merge it.", Some("m3"), None, None);
        shown.desk = Some(DeskMark {
            noticed: true,
            ..DeskMark::default()
        });
        next.messages.push(shown.clone());
        sessions.save(&next).unwrap();
        sessions.append_to_archive(&next.id, &shown).unwrap();
        assert!(!holds(&sessions, &next.id, "m3").unwrap());
    }
}
