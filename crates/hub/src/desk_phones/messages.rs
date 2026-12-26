//! Where each message a phone sent an agent stands: waiting for its turn,
//! held until something lifts, being answered, or over and how. The turns
//! keep it as they go ([`workforce_desk::phone_message_store`]); what a boss
//! that runs as one conversation was given, its inbox says. Told the same by
//! every copy of the hub.

use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use eyre::Result;
use serde::Serialize;
use tokio::time::{sleep, Instant};
use uuid::Uuid;
use workforce_common::channels::DESK_CHANNEL;
use workforce_common::session::InterruptedTurn;
use workforce_desk::phone_message_store::{MessageState, Named, PhoneMessage};
use workforce_nats::chat::TurnControl;

use crate::boss::front::long_as;
use crate::boss::helpers;
use crate::boss::inbox::{given_as, heard_as};
use crate::boss::newer_word::answering;
use crate::boss::person::Via;
use crate::boss::state::{pause_words, pause_words_on_phone};
use crate::boss::store::{BossStore, Conversation, Notice, NoticeKind, NoticeState, PauseWhy};
use crate::boss::work::asks;
use crate::desk_crew::deliver::theirs_mark;
use crate::desk_crew::phone_said::{answer_kept, picked_up};
use crate::desk_crew::plan_limit::at_time;
use crate::desk_crew::CrewHub;
use crate::gateway::{steer, GatewayState};
use crate::hub_core::live_turns::Applied;
use crate::serve::AgentService;
use crate::slack_manager::{hand_over, INTERRUPTED_DIRECTIVE};

/// How long a stop has to show in where the message stands.
const STOPPED_WITHIN: Duration = Duration::from_secs(10);
const LOOK_AGAIN: Duration = Duration::from_millis(200);
/// How soon a boss whose turn left the person's words without a reply is
/// given another to answer them in.
const GOES_ON_WITHIN: chrono::Duration = chrono::Duration::seconds(5);

/// Why a message no turn has is still being answered.
const HELPED: &str = "A helper is on it.";

/// How a message stands, in a word the phone's app reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Stand {
    /// The hub has no such message.
    Unknown,
    Waiting,
    Held,
    Answering,
    Answered,
    Unanswered,
    Failed,
    Stopped,
}

impl From<MessageState> for Stand {
    fn from(state: MessageState) -> Self {
        match state {
            MessageState::Waiting => Self::Waiting,
            MessageState::Answering => Self::Answering,
            MessageState::Answered => Self::Answered,
            MessageState::Unanswered => Self::Unanswered,
            MessageState::Failed => Self::Failed,
            MessageState::Stopped => Self::Stopped,
        }
    }
}

/// Whose doing it is that a message is held, failed or stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum By {
    Person,
    Hub,
}

/// One message, as the phone is told it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct Message {
    /// As the phone named it.
    pub(super) id: Uuid,
    pub(super) state: Stand,
    /// Whether the agent's conversation holds it.
    pub(super) kept: bool,
    by: Option<By>,
    why: Option<String>,
    /// The conversation's messages that answer it.
    replies: Vec<String>,
    /// Whether a helper has it, which no stop of the message reaches.
    #[serde(skip)]
    helped: bool,
}

impl Message {
    fn unknown(id: Uuid) -> Self {
        Self {
            id,
            state: Stand::Unknown,
            kept: false,
            by: None,
            why: None,
            replies: Vec::new(),
            helped: false,
        }
    }

    /// Whether its turn is over, or it will have none.
    pub(super) fn over(&self) -> bool {
        matches!(
            self.state,
            Stand::Answered | Stand::Unanswered | Stand::Failed | Stand::Stopped
        )
    }
}

impl From<PhoneMessage> for Message {
    fn from(kept: PhoneMessage) -> Self {
        Self {
            state: kept.state.into(),
            kept: kept.kept,
            by: match kept.state {
                MessageState::Stopped => Some(By::Person),
                MessageState::Failed => Some(By::Hub),
                _ => None,
            },
            replies: kept.replies,
            ..Self::unknown(kept.id)
        }
    }
}

/// Why a boss isn't answering, and whose doing it is.
pub(super) struct Paused {
    by: By,
    pub(super) why: String,
}

/// Why the boss of `c` won't answer yet, when something pauses it, and what
/// on `phone` or off it lets it go on.
pub(super) async fn paused(crew: &CrewHub, phone: Uuid, c: &Conversation) -> Option<Paused> {
    let pause = c.pause.as_ref()?;
    let at = |at| at_time(at, Utc::now(), crew.desk().timezone());
    // What the person writes goes to main, so it lifts no helper's pause.
    let words_lift = !helpers::is_helper(c) && crew.phone_runs(phone).await.is_ok_and(|runs| runs);
    Some(Paused {
        by: match pause.why {
            PauseWhy::Stop | PauseWhy::GlobalStop => By::Person,
            _ => By::Hub,
        },
        why: match words_lift {
            true => pause_words(pause, c.failures, at),
            false => pause_words_on_phone(pause, c.failures, at),
        },
    })
}

/// A boss that runs as one conversation, and what pauses it.
struct Boss {
    store: Arc<dyn BossStore>,
    conversation: Conversation,
    paused: Option<Paused>,
}

/// What stops the turn of `c`, given `notices`, as far as it is on the
/// person's words kept under `dedupe`: why nothing does, when it hasn't them
/// or has newer ones.
pub(crate) fn given_in(
    notices: &[Notice],
    c: &Conversation,
    dedupe: &str,
) -> Result<TurnControl, Applied> {
    let given = |n: &&Notice| n.state == NoticeState::Given;
    let words = notices
        .iter()
        .filter(given)
        .find(|n| n.notice.dedupe == dedupe)
        .ok_or(Applied::NotLive)?;
    let newer = |n: &Notice| n.notice.kind == NoticeKind::Person && n.seq > words.seq;
    if notices.iter().filter(given).any(newer) {
        return Err(Applied::Newer);
    }
    let turn = c.latest_turn();
    let follow_up = |given: &&str| *given != turn && *given != answering(&turn);
    let given_under = words.given_turn.as_deref().filter(follow_up);
    let known = notices.iter().flat_map(|n| {
        let given = n.given_turn.as_deref().map(given_as);
        given.into_iter().chain([heard_as(n.seq)])
    });
    let known = known.chain([long_as(&turn)]);
    Ok(TurnControl::CancelMessage {
        id: given_as(given_under.unwrap_or(&turn)),
        known: known.collect(),
    })
}

/// What a phone sent one agent.
#[derive(Clone, Copy)]
pub(super) struct Sent<'a> {
    pub(super) state: &'a GatewayState,
    pub(super) crew: &'a CrewHub,
    pub(super) service: &'a Arc<AgentService>,
    pub(super) phone: Uuid,
    pub(super) person: &'a str,
}

impl Sent<'_> {
    fn agent(&self) -> &str {
        self.service.agent_id.as_str()
    }

    fn of(&self, id: Uuid) -> Named {
        (self.phone, id)
    }

    fn mark(&self, id: Uuid) -> String {
        theirs_mark(Some(self.phone), &id.to_string())
    }

    /// Where the messages the phone sent stand, oldest first: those `named`,
    /// those not over and those over lately; then those named that it never
    /// sent.
    pub(super) async fn read(&self, named: &[Uuid]) -> Result<Vec<Message>> {
        let store = self.crew.desk().store();
        let kept = store.phone_messages(self.phone, self.agent(), named);
        let kept = kept.await?;
        let unknown: Vec<Message> = named
            .iter()
            .filter(|id| !kept.iter().any(|m| m.id == **id))
            .map(|id| Message::unknown(*id))
            .collect();
        let boss = match kept.iter().any(|m| !m.state.over()) {
            true => self.boss().await?,
            false => None,
        };
        let mut told = Vec::with_capacity(kept.len() + unknown.len());
        for message in kept {
            told.push(match message.state.over() {
                true => message.into(),
                false => self.stands(message, boss.as_ref()).await?,
            });
        }
        Ok(told.into_iter().chain(unknown).collect())
    }

    async fn one(&self, id: Uuid) -> Result<Message> {
        let read = self.read(&[id]).await?;
        let found = read.into_iter().find(|m| m.id == id);
        Ok(found.unwrap_or_else(|| Message::unknown(id)))
    }

    /// The conversation the agent runs as, when it is a boss that does.
    async fn boss(&self) -> Result<Option<Boss>> {
        if self.crew.runs_classic(self.agent()) {
            return Ok(None);
        }
        let bosses = self.crew.bosses().or(self.state.boss.as_ref());
        let Some(store) = bosses.map(|bosses| Arc::clone(&bosses.store)) else {
            return Ok(None);
        };
        let dm = self.service.sessions.find(DESK_CHANNEL, self.person)?;
        let Some(id) = dm.and_then(|dm| dm.id.parse().ok()) else {
            return Ok(None);
        };
        let Some(conversation) = store.conversation(id).await? else {
            return Ok(None);
        };
        Ok(Some(Boss {
            paused: paused(self.crew, self.phone, &conversation).await,
            store,
            conversation,
        }))
    }

    /// Where `message`, which isn't known to be over, stands.
    async fn stands(&self, message: PhoneMessage, boss: Option<&Boss>) -> Result<Message> {
        let Some(boss) = boss else {
            return match message.quiet {
                true => self.lost(message).await,
                false => Ok(message.into()),
            };
        };
        let dedupe = Via::Desk.dedupe(&self.mark(message.id));
        let given = boss.store.noticed(boss.conversation.id, &dedupe).await?;
        let as_kept = |state| Message {
            state,
            kept: true,
            ..Message::from(message.clone())
        };
        let held = |paused: &Paused| Message {
            by: Some(paused.by),
            why: Some(paused.why.clone()),
            ..as_kept(Stand::Held)
        };
        let done_at = given.as_ref().and_then(|n| n.done_at);
        let may_go_on = match done_at {
            Some(at) => boss.store.now().await? - at < GOES_ON_WITHIN,
            None => false,
        };
        // Its runner took it back, to go on to what the person said since.
        let taken_back = given
            .as_ref()
            .is_some_and(|n| n.note.as_deref() == Some(asks::TAKEN_BACK));
        if taken_back {
            let phones = self.crew.desk().store();
            phones
                .phone_message_withdrawn(self.agent(), self.of(message.id))
                .await?;
            return self.now(message).await;
        }
        let store = boss.store.as_ref();
        if let Some(helper) = helpers::on_words(store, boss.conversation.id, &dedupe).await? {
            let stands = match paused(self.crew, self.phone, &helper).await {
                Some(paused) => held(&paused),
                None => Message {
                    why: Some(HELPED.into()),
                    ..as_kept(Stand::Answering)
                },
            };
            return Ok(Message {
                helped: true,
                ..stands
            });
        }
        Ok(match (given.map(|n| n.state), &boss.paused) {
            (Some(NoticeState::Given), _) => as_kept(Stand::Answering),
            (Some(NoticeState::Pending), None) => as_kept(Stand::Waiting),
            (Some(NoticeState::Pending), Some(paused)) => held(paused),
            (Some(NoticeState::Done), _) if message.replies.is_empty() && may_go_on => {
                as_kept(Stand::Answering)
            }
            (Some(NoticeState::Done), _) => self.had_its_turn(message).await?,
            (None, _) if !message.quiet => message.into(),
            // Its notice, once answered, is kept no longer than others.
            (None, _) if message.kept => self.had_its_turn(message).await?,
            (None, _) => {
                let store = self.crew.desk().store();
                let of = self.of(message.id);
                store.phone_message_failed(self.agent(), of).await?;
                self.now(message).await?
            }
        })
    }

    async fn had_its_turn(&self, message: PhoneMessage) -> Result<Message> {
        let store = self.crew.desk().store();
        let over = store.phone_message_over(self.agent(), self.of(message.id));
        Ok(over.await?.unwrap_or(message).into())
    }

    /// `message`, as it is kept now.
    async fn now(&self, message: PhoneMessage) -> Result<Message> {
        let store = self.crew.desk().store();
        let id = [message.id];
        let read = store.phone_messages(self.phone, self.agent(), &id).await?;
        let now = read.into_iter().find(|m| m.id == message.id);
        Ok(now.unwrap_or(message).into())
    }

    /// Whether a turn of the DM kept as session `sid` runs, on any copy of
    /// the hub, or one a restart cut is to go on.
    async fn has_a_turn(&self, sid: &str) -> Result<bool> {
        let nats = self.state.nats.as_ref();
        let runs = steer(nats, self.service, sid, TurnControl::Snapshot).await;
        Ok(runs.applied() || self.claimed(sid).await? || self.cut_short(sid).await?.is_some())
    }

    /// Whether a turn holds session `sid`.
    async fn claimed(&self, sid: &str) -> Result<bool> {
        let (sessions, sid) = (Arc::clone(&self.service.sessions), sid.to_string());
        let holder = tokio::task::spawn_blocking(move || sessions.turn_claim_holder(&sid));
        Ok(holder.await??.is_some())
    }

    /// Whether a copy of the hub still at work holds session `sid` for the
    /// turn it is on record for: a copy that is gone may have left its claim.
    async fn held_by_its_turn(&self, sid: &str) -> Result<bool> {
        let (sessions, on) = (Arc::clone(&self.service.sessions), [sid.to_string()]);
        let live = tokio::task::spawn_blocking(move || sessions.live_turns(&on)).await??;
        Ok(live.contains_key(sid) && self.claimed(sid).await?)
    }

    /// The turn of session `sid` another copy of the hub began and hasn't
    /// ended: one a restart cut is gone on with.
    async fn cut_short(&self, sid: &str) -> Result<Option<InterruptedTurn>> {
        let sessions = Arc::clone(&self.service.sessions);
        let cut = tokio::task::spawn_blocking(move || sessions.interrupted_turns()).await??;
        Ok(cut.into_iter().find(|turn| turn.session_id == sid))
    }

    /// Where `message`, to an agent whose DM runs in turns of its own, stands
    /// when no copy of the hub has said for a while that it is on its way:
    /// with the DM's turn while it has one, else as the conversation shows.
    async fn lost(&self, message: PhoneMessage) -> Result<Message> {
        let (store, of) = (self.crew.desk().store(), self.of(message.id));
        if let Some(dm) = self.service.sessions.find(DESK_CHANNEL, self.person)? {
            if self.has_a_turn(&dm.id).await? {
                store.phone_message_stands(self.agent(), of).await?;
                return Ok(message.into());
            }
        }
        let (service, person) = (Arc::clone(self.service), self.person.to_string());
        let mark = self.mark(message.id);
        let kept =
            tokio::task::spawn_blocking(move || answer_kept(&service, &person, &mark)).await??;
        match kept {
            None => store.phone_message_failed(self.agent(), of).await?,
            Some(answer) => {
                // One a later message's turn gave is that message's.
                let theirs = match &answer {
                    Some(reply) => {
                        let laters = store.phone_reply_is_a_laters(self.agent(), of, reply);
                        !laters.await?
                    }
                    None => false,
                };
                let answer = answer.filter(|_| theirs);
                let state = match answer {
                    Some(_) => MessageState::Answered,
                    None => MessageState::Failed,
                };
                store
                    .phone_messages_ended(self.agent(), &[of], state, answer.as_deref())
                    .await?;
            }
        }
        self.now(message).await
    }

    /// Stops message `id`: takes it back when no turn has it, else stops the
    /// turn that does, unless newer words of the person's are in it. A helper
    /// that has it goes on. Where it stands then, once that is certain, and
    /// whether it is stopped; none when it wasn't in time.
    pub(super) async fn stop(&self, id: Uuid) -> Result<Option<(bool, Message)>> {
        let until = Instant::now() + STOPPED_WITHIN;
        let mut cut = false;
        loop {
            let message = self.one(id).await?;
            // Kept by an agent whose DM runs in turns, it is a turn's.
            let is_a_turns = message.state == Stand::Answering
                || message.kept && self.crew.runs_classic(self.agent());
            let taken_back = match message.state {
                _ if message.helped => return Ok(Some((false, message))),
                Stand::Answered | Stand::Unanswered => return Ok(Some((false, message))),
                Stand::Stopped => return Ok(Some((true, message))),
                Stand::Failed if message.kept => return Ok(Some((false, message))),
                Stand::Held if cut && message.by == Some(By::Person) => {
                    return Ok(Some((true, message)))
                }
                Stand::Answering | Stand::Waiting if is_a_turns => {
                    match self.cut(id).await? {
                        Applied::Newer => return Ok(Some((false, message))),
                        applied => cut |= applied.applied(),
                    }
                    false
                }
                _ => self.take_back(id).await?,
            };
            if Instant::now() > until {
                return Ok(None);
            }
            if !taken_back {
                sleep(LOOK_AGAIN).await;
            }
        }
    }

    /// Takes back message `id`, stopped as it was being given to its boss.
    pub(super) async fn unsay(&self, id: Uuid) -> Result<()> {
        if !self.take_back(id).await? {
            self.cut(id).await?;
            self.take_back(id).await?;
        }
        Ok(())
    }

    /// Stops the turn that has message `id`, wherever it runs, as far as it
    /// is on that message: [`Applied::Newer`] when the person said more that
    /// is in it, judged where it runs, as it is cut.
    async fn cut(&self, id: Uuid) -> Result<Applied> {
        let Some(dm) = self.service.sessions.find(DESK_CHANNEL, self.person)? else {
            return Ok(Applied::NotLive);
        };
        let control = match self.boss().await? {
            None => TurnControl::CancelMessage {
                id: self.mark(id),
                known: Vec::new(),
            },
            Some(boss) => {
                let (store, c) = (boss.store.as_ref(), &boss.conversation);
                let dedupe = Via::Desk.dedupe(&self.mark(id));
                match given_in(&store.given(c.id, &c.latest_turn()).await?, c, &dedupe) {
                    Ok(control) => control,
                    Err(why) => return Ok(why),
                }
            }
        };
        let nats = self.state.nats.as_ref();
        let classic = self.crew.runs_classic(self.agent());
        let applied = match steer(nats, self.service, &dm.id, control).await {
            // What reached it isn't in the inbox yet, which says whose it is.
            Applied::Newer if !classic => Applied::NotLive,
            Applied::NotLive if classic => self.cut_before_it_goes_on(id, &dm.id).await?,
            applied => applied,
        };
        if applied.applied() {
            crate::session_handlers::browser_stopped(&dm.id).await;
        }
        Ok(applied)
    }

    /// Stops the turn a restart cut that is on message `id` of session `sid`
    /// before a copy of the hub goes on with it: as [`Self::cut`] does one
    /// that runs.
    async fn cut_before_it_goes_on(&self, id: Uuid, sid: &str) -> Result<Applied> {
        let Some(turn) = self.cut_short(sid).await? else {
            return Ok(Applied::NotLive);
        };
        let session = self.service.sessions.get(sid)?;
        let began_on = session.as_ref().zip(turn.message_id.as_deref());
        let Some((_, theirs)) = began_on.and_then(|(session, on)| picked_up(session, on)) else {
            return Ok(Applied::NotLive);
        };
        let mark = self.mark(id);
        let since = theirs.marks().skip_while(|m| *m != Some(mark.as_str()));
        match since.count() {
            0 => return Ok(Applied::NotLive),
            1 if self.held_by_its_turn(sid).await? => return Ok(Applied::NotLive),
            1 => {}
            _ => return Ok(Applied::Newer),
        }
        let of = theirs.named();
        let store = self.crew.desk().store();
        store
            .phone_messages_ended(self.agent(), &of, MessageState::Stopped, None)
            .await?;
        // One that went on meanwhile is on it by now, or never runs.
        let control = TurnControl::CancelMessage {
            id: mark,
            known: Vec::new(),
        };
        let running = steer(self.state.nats.as_ref(), self.service, sid, control).await;
        if running != Applied::Newer {
            let token = Some(turn.token.as_str());
            hand_over(self.service, sid, token, INTERRUPTED_DIRECTIVE, []).await;
        }
        Ok(Applied::Settled)
    }

    /// Takes message `id` back, unless a turn has it by now: whether it did.
    async fn take_back(&self, id: Uuid) -> Result<bool> {
        let mut taken = false;
        if let Some(boss) = self.boss().await? {
            let (store, c) = (boss.store.as_ref(), &boss.conversation);
            let dedupe = Via::Desk.dedupe(&self.mark(id));
            if store.noticed(c.id, &dedupe).await?.is_some() {
                if !store.take_back(c.id, &dedupe, asks::TAKEN_BACK).await? {
                    return Ok(false);
                }
                asks::taken_back(store, c, &dedupe).await?;
                taken = true;
            }
        }
        let (phones, of) = (self.crew.desk().store(), self.of(id));
        Ok(match taken {
            true => phones.phone_message_withdrawn(self.agent(), of).await? || taken,
            false => phones.phone_message_stops(self.agent(), of).await?,
        })
    }
}
