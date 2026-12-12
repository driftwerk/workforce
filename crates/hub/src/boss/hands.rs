//! A boss conversation's turns on this hub: its Desk DM session, run on the
//! boss agent's own route (Claude Code, Codex or a runner model) as the
//! person's own turns there are.

use std::collections::{BTreeSet, HashSet};
use std::sync::{Arc, Weak};

use async_trait::async_trait;
use chrono_tz::Tz;
use eyre::{eyre, Result};
use futures::future::{BoxFuture, FutureExt};
use parking_lot::Mutex;
use serde_json::{json, Value};
use uuid::Uuid;
use workforce_agent::runner::{InjectedMessage, ProgressEvent};
use workforce_agent::tools::approval::SelfServe;
use workforce_common::channels::desk::{DeskPlace, DeskScope, DeskTarget, TurnEnd};
use workforce_common::channels::DESK_CHANNEL;
use workforce_common::oversight::Oversight;
use workforce_common::session::{CompactionConfig, ReservedContext, Session};
use workforce_common::trust::TrustLevel;
use workforce_common::work_use::{self, Work};
use workforce_nats::chat::ChatProgress;

use super::limit::Round;
use super::runner::{Ended, Hands};
use super::store::{Conversation, Notice};
use super::transcript::KeptTranscripts;
use super::{conversation, BossKey, Bosses};
use crate::agent_turn::AgentTurnRig;
use crate::desk_crew::CrewHub;
use crate::hub_core::live_turns::{Applied, Control};
use crate::hub_core::subscriptions::CliKind;
use crate::live_turns::{Ending, Unfreed};
use crate::serve::AgentService;
use crate::session_turn_claim::{held, SessionTurnClaim};
use crate::turn_loop::Compactor;

/// The session metadata key of where the conversation's context stood when
/// its last kept turn ended.
const CONTEXT_KEY: &str = "boss_context";

/// The share of its model's window past which an idle conversation is
/// compacted ahead of its next turn: well below where a turn would compact,
/// so a round of notices never carries it there.
const IDLE_SHARE: f32 = 0.6;

pub(crate) struct HubHands {
    crew: Weak<CrewHub>,
    bosses: Bosses,
    /// The conversations whose own turn is live here now: what a kick
    /// brings goes into it, never into a turn of the person's.
    live: Arc<Mutex<HashSet<Uuid>>>,
}

impl HubHands {
    pub(crate) fn new(crew: &Arc<CrewHub>, bosses: Bosses) -> Self {
        Self {
            crew: Arc::downgrade(crew),
            bosses,
            live: Arc::default(),
        }
    }

    /// The conversation of the boss `service` overseeing as `o`, made and
    /// readied, its transcripts kept from now on.
    async fn ready_one(
        &self,
        crew: &CrewHub,
        service: &Arc<AgentService>,
        o: &Oversight,
    ) -> Result<Option<Conversation>> {
        if let Some(rig) = service.turn_rig.get::<AgentTurnRig>() {
            rig.keep_transcripts_with(Arc::new(KeptTranscripts {
                store: Arc::clone(&self.bosses.store),
                tz: crew.desk().timezone(),
            }));
        }
        let Some(c) = conversation::ensure(crew, &self.bosses, service, o).await? else {
            return Ok(None);
        };
        conversation::readied(crew, &self.bosses, &c).await?;
        Ok(Some(c))
    }

    /// Hands back every conversation of `person`'s its boss no longer runs:
    /// it runs classic now, oversees another scope, or nothing.
    async fn hand_back_others(&self, crew: &CrewHub, person: &str) -> Result<()> {
        for c in self.bosses.store.of_person(person).await? {
            if self.conversing(&c) {
                continue;
            }
            let left = crew.overseer_named(&c.key.agent).is_some_and(|(_, o)| {
                BossKey::of(&c.key.agent, person, &o.scope).scope != c.key.scope
            });
            conversation::switched_off(&self.bosses, &c, left).await?;
        }
        Ok(())
    }

    /// `c`'s boss and how it oversees, while it does.
    fn boss(&self, c: &Conversation) -> Option<(Arc<CrewHub>, Arc<AgentService>, Oversight)> {
        let crew = self.crew.upgrade()?;
        let (service, o) = crew.overseer_named(&c.key.agent)?;
        Some((crew, service, o))
    }

    /// Compacts `c` once it has grown past [`IDLE_SHARE`] of its model's
    /// window, under a claim of its own: a turn that comes meanwhile runs at
    /// once, and the compaction, finding the session moved on, gives way.
    async fn compacted(&self, c: &Conversation) -> Result<()> {
        let (service, session) = self.session(c)?;
        let model = service.resolve_model(&session, None, None);
        let config = service.compaction_config_for(&model).await;
        let config = CompactionConfig {
            compaction_threshold: config.compaction_threshold.min(IDLE_SHARE),
            ..config
        };
        let reserved = ReservedContext::default();
        if !session.needs_compaction(&config, reserved) {
            return Ok(());
        }
        let key = conversation::compaction_key(c.id);
        let Some(_claim) = SessionTurnClaim::try_acquire(&service.sessions, &key)? else {
            return Ok(());
        };
        Compactor::of(&service)
            .compact(&session.id, config, Some(model), reserved)
            .await;
        Ok(())
    }

    fn session(&self, c: &Conversation) -> Result<(Arc<AgentService>, Session)> {
        let (_, service, _) = self
            .boss(c)
            .ok_or_else(|| eyre!("the boss {} is gone", c.key.agent))?;
        let session = service
            .sessions
            .get(&c.id.to_string())?
            .ok_or_else(|| eyre!("the boss conversation's session {} is gone", c.id))?;
        Ok((service, session))
    }
}

/// Where `session`'s context stands: each CLI transcript it has and how
/// many times that compacted, else the summaries a runner compacted into
/// it. A CLI's turns read its own transcript, never the session's, so what
/// the hub compacted there starts no context over.
fn context_mark(session: &Session) -> Value {
    let slot = |cli: CliKind| {
        session
            .engine_slot(cli.slot_key())
            .map(|s| json!({ "id": s.id, "compactions": s.compactions }))
    };
    let (claude, codex) = (slot(CliKind::ClaudeCode), slot(CliKind::Codex));
    let summaries = (claude.is_none() && codex.is_none()).then(|| {
        session
            .messages
            .iter()
            .filter(|m| m.is_compaction_summary())
            .count()
    });
    json!({ "claude": claude, "codex": codex, "summaries": summaries })
}

#[async_trait]
impl Hands for HubHands {
    async fn ready(&self) {
        let Some(crew) = self.crew.upgrade() else {
            return;
        };
        let mut people: BTreeSet<String> = crew.person(None).into_iter().collect();
        for (service, o) in crew.conversing() {
            match self.ready_one(&crew, &service, &o).await {
                Ok(c) => people.extend(c.map(|c| c.key.person)),
                Err(e) => {
                    tracing::warn!(agent = %service.agent_id, error = %format!("{e:#}"), "a boss's conversation couldn't be readied");
                }
            }
        }
        for person in people {
            if let Err(e) = self.hand_back_others(&crew, &person).await {
                tracing::warn!(error = %format!("{e:#}"), "the conversations of bosses that no longer run them couldn't be handed back");
            }
        }
    }

    async fn look(&self) {
        if let Some(notices) = self
            .crew
            .upgrade()
            .and_then(|crew| crew.conversation_notices().cloned())
        {
            notices.sweep().await;
        }
    }

    /// A conversation of a scope its boss has left is done with, as is one
    /// of a boss switched back to classic.
    fn conversing(&self, c: &Conversation) -> bool {
        self.crew
            .upgrade()
            .is_some_and(|crew| conversation::running(&crew, c).is_some())
    }

    fn claim(&self, c: &Conversation) -> Result<Option<Box<dyn Send + Sync>>> {
        let (_, service, _) = self
            .boss(c)
            .ok_or_else(|| eyre!("the boss {} is gone", c.key.agent))?;
        Ok(
            SessionTurnClaim::try_acquire(&service.sessions, &conversation::claim_key(c.id))?
                .map(|claim| Box::new(claim) as Box<dyn Send + Sync>),
        )
    }

    async fn context(&self, c: &Conversation) -> Result<Value> {
        Ok(context_mark(&self.session(c)?.1))
    }

    async fn kept_context(&self, c: &Conversation) -> Result<Option<Value>> {
        Ok(self.session(c)?.1.metadata.get(CONTEXT_KEY).cloned())
    }

    async fn keep_context(&self, c: &Conversation, mark: &Value) -> Result<()> {
        let (service, _) = self.session(c)?;
        service.sessions.merge_metadata(
            &c.id.to_string(),
            serde_json::Map::from_iter([(CONTEXT_KEY.to_string(), mark.clone())]),
            &[],
        )
    }

    async fn before_round(&self, c: &Conversation) -> Result<Round> {
        let Some((crew, service, _)) = self.boss(c) else {
            return Ok(Round::Held);
        };
        match crew.conversation_limits() {
            Some(limits) => limits.before_round(c).await,
            None => Ok(Round::Run(Work::coordination(
                &c.key.agent,
                &c.key.person,
                &crate::desk_crew::name_of(&service),
            ))),
        }
    }

    async fn lifted(&self) -> Vec<Uuid> {
        let limits = self
            .crew
            .upgrade()
            .and_then(|crew| crew.conversation_limits().cloned());
        match limits {
            Some(limits) => limits.sweep().await,
            None => Vec::new(),
        }
    }

    async fn show(&self, c: &Conversation, given: &[Notice]) -> Result<()> {
        let (_, service, _) = self
            .boss(c)
            .ok_or_else(|| eyre!("the boss {} is gone", c.key.agent))?;
        super::dm::show(service.sessions.as_ref(), c.id, given)
    }

    async fn run(&self, c: &Conversation, input: &str, work: Work) -> Ended {
        let Some((crew, service, o)) = self.boss(c) else {
            return Ended::Failed(format!("the boss {} is gone", c.key.agent));
        };
        let sid = c.id.to_string();
        match crate::live_turns::when_free(
            &service,
            || Some(sid.clone()),
            crew.timing().free_within,
            crate::shutdown::begun(),
            || {
                work_use::within(
                    work.clone(),
                    attempt(self, &crew, &service, &o, c, &sid, input),
                )
            },
        )
        .await
        {
            Ok(ended) => ended,
            Err(e) if held(&e) || e.downcast_ref::<Unfreed>().is_some() => Ended::Unrun,
            Err(_) if crate::shutdown::in_progress() => Ended::Cut,
            Err(e) => Ended::Failed(format!("{e:#}")),
        }
    }

    async fn follow_up(&self, c: &Conversation, text: String, external_id: String) -> bool {
        let Some((_, service, _)) = self.boss(c).filter(|_| self.live.lock().contains(&c.id))
        else {
            return false;
        };
        let message = InjectedMessage::UserMessage {
            text,
            user: c.key.person.clone(),
            external_id: Some(external_id),
        };
        service
            .live_turns
            .apply(&c.id.to_string(), Control::Inject(message))
            .await
            == Applied::Injected
    }

    async fn say(&self, c: &Conversation, text: String) {
        let Some((_, service, _)) = self.boss(c) else {
            return;
        };
        if let Err(e) = crate::desk_surface::notice(&service, &c.key.person, text).await {
            tracing::warn!(error = %e, "the boss's word in its DM couldn't be posted");
        }
    }

    async fn compact(&self, c: &Conversation) {
        if let Err(e) = self.compacted(c).await {
            tracing::warn!(conversation = %c.id, error = %format!("{e:#}"), "an idle boss conversation couldn't be compacted");
        }
    }

    fn timezone(&self) -> Tz {
        self.crew
            .upgrade()
            .map_or(chrono_tz::UTC, |crew| crew.desk().timezone())
    }
}

/// A conversation's own turn live here, for as long as it is.
struct Own(Arc<Mutex<HashSet<Uuid>>>, Uuid);

impl Own {
    fn mark(live: &Arc<Mutex<HashSet<Uuid>>>, id: Uuid) -> Self {
        live.lock().insert(id);
        Self(Arc::clone(live), id)
    }
}

impl Drop for Own {
    fn drop(&mut self) {
        self.0.lock().remove(&self.1);
    }
}

/// One turn of `c` on `input` in its session, its progress shown in the DM
/// as the person's own turns' is. Unrun when `c` was paused before it went
/// live: a stop made since finds it live, to cut it, or this sees it.
async fn attempt(
    hands: &HubHands,
    crew: &CrewHub,
    service: &Arc<AgentService>,
    o: &Oversight,
    c: &Conversation,
    sid: &str,
    input: &str,
) -> Result<Ended> {
    let (mut live, inbox) = service
        .begin_live_turn(sid, SelfServe::answerable_if(false), None)
        .await?;
    if hands
        .bosses
        .store
        .conversation(c.id)
        .await?
        .is_none_or(|now| now.pause.is_some())
    {
        return Ok(Ended::Unrun);
    }
    let ours = Own::mark(&hands.live, c.id);
    let person = c.key.person.as_str();
    let scope = DeskScope {
        target: DeskTarget::of_turn(&DeskPlace::Dm { thread: None }, DESK_CHANNEL, None, false),
        owner: person.to_string(),
        attended: true,
        relayed: true,
        relayed_by: None,
    };
    let system = super::prompt::system(o);
    let progress = Box::pin(workforce_agent::runner::with_desk(
        Some(scope),
        service.process_message_with_progress(
            DESK_CHANNEL,
            person,
            None,
            input,
            None,
            Some(sid),
            None,
            Some(&system),
            None,
            None,
            Some(inbox),
            None,
            None,
            None,
            None,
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
    ))
    .await?;
    let session_id = progress.session_id.clone();
    let shown = Shown::of(crew, service, &session_id);
    shown.say(&session_id, ChatProgress::Typing).await;
    let forward = shown.forward(service, &session_id);
    let conducted = crate::live_turns::conduct(&mut live, service, progress, forward).await;
    let ended = match &conducted.ending {
        Ending::Finished(Ok(result)) => Ended::Kept {
            took: result
                .injected_user_messages
                .iter()
                .filter_map(|m| m.external_id.clone())
                .collect(),
        },
        _ if crate::shutdown::in_progress() => Ended::Cut,
        Ending::Finished(Err(e)) => Ended::Failed(format!("{e:#}")),
        Ending::Stopped => Ended::Stopped,
        Ending::Failed(e) => Ended::Failed(e.clone()),
    };
    drop(ours);
    let end = ChatProgress::TurnEnd(TurnEnd {
        turn_ref: None,
        reply_id: None,
        command: false,
    });
    // A turn that failed is said in words by the runner, once it keeps
    // failing: its raw error is logged, never shown.
    let closing = conducted
        .closing(service)
        .into_iter()
        .filter(|p| !matches!(p, ChatProgress::Error { .. }));
    for p in closing.chain([end]) {
        shown.say(&session_id, p).await;
    }
    drop(live);
    Ok(ended)
}

/// Where a boss's turn shows in its DM, from its start to its end, so Desk
/// shows it working and offers Stop though the person never wrote: to the
/// Desk connections of every replica by the hub's bus, where it has one,
/// else to this one's.
#[derive(Clone)]
enum Shown {
    Bus {
        nats: async_nats::Client,
        subject: String,
    },
    Here(tokio::sync::broadcast::Sender<crate::broadcast::BroadcastMessage>),
}

impl Shown {
    fn of(crew: &CrewHub, service: &AgentService, sid: &str) -> Self {
        match service.nats() {
            Some(nats) => Self::Bus {
                nats,
                subject: workforce_nats::subjects::agent_progress(service.agent_id.as_str(), sid),
            },
            None => Self::Here(crew.broadcast_tx()),
        }
    }

    async fn say(&self, sid: &str, progress: ChatProgress) {
        match self {
            Self::Bus { nats, subject } => {
                crate::chat_worker::publish_progress(nats, subject, progress).await
            }
            Self::Here(tx) => {
                if let Some(message) = crate::gateway::chat_progress_to_broadcast(progress, sid) {
                    let _ = tx.send(message);
                }
            }
        }
    }

    /// What passes the turn's progress on, as [`Self::say`] does.
    fn forward(
        &self,
        service: &AgentService,
        sid: &str,
    ) -> impl FnOnce(tokio::sync::mpsc::Receiver<ProgressEvent>) -> BoxFuture<'static, ()> {
        let (shown, sid) = (self.clone(), sid.to_string());
        let mentions = matches!(shown, Self::Here(_))
            .then(|| crate::gateway::mentions_for(service, &sid))
            .flatten();
        move |rx| match shown {
            Self::Bus { nats, subject } => {
                crate::chat_worker::forward_progress(rx, nats, subject, true).boxed()
            }
            Self::Here(tx) => {
                crate::gateway::forward_local_progress(rx, tx, sid, false, mentions, None).boxed()
            }
        }
    }
}
