//! A boss conversation's turns on this hub, run on the boss agent's own
//! route (Claude Code, Codex or a runner model) as the person's own turns
//! there are: [`HubHands`] for one on this hub's Desk, in its DM, and the
//! [`Turns`] every conversation's turns share, wherever it is had.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::{Arc, Weak};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use chrono_tz::Tz;
use eyre::{eyre, Result};
use parking_lot::Mutex;
use serde_json::{json, Value};
use uuid::Uuid;
use workforce_agent::runner::{InjectedMessage, RunResult};
use workforce_agent::tools::approval::SelfServe;
use workforce_common::channels::desk::{DeskScope, DeskTarget};
use workforce_common::channels::DESK_CHANNEL;
use workforce_common::oversight::{Cadence, Oversight, COMPACT_PERCENT};
use workforce_common::session::{
    CompactionConfig, EngineSlot, ReservedContext, Session, SessionStore,
};
use workforce_common::trust::TrustLevel;
use workforce_common::work_use::{self, Work};
use workforce_core::origin::MessageOrigin;
use workforce_desk::crew::Extras;
use workforce_desk::model::SessionState;
use workforce_desk::open_item::{OpenItem, OpenState};
use workforce_desk::update::MentionedUpdate;
use workforce_desk::update_write::SessionLink;
use workforce_nats::chat::ChatProgress;

use super::closing::BossTurn;
use super::deliver::{Carded, Word};
use super::inbox::given_as;
use super::limit::Round;
use super::roundup::Beside;
use super::runner::{Ended, Hands};
use super::store::{BossStore, Conversation, Notice};
use super::transcript::KeptTranscripts;
use super::turns_claim::TurnsClaim;
use super::{conversation, BossKey, Bosses};
use crate::agent_turn::AgentTurnRig;
use crate::cli_session::{ran_in, resumable};
use crate::coding_session_tool::InFlightGuard;
use crate::desk_crew::conversing::cards::has_row;
use crate::desk_crew::CrewHub;
use crate::desk_surface::Once;
use crate::hub_core::live_turns::{Applied, Control};
use crate::hub_core::subscriptions::CliKind;
use crate::live_turns::{Ending, Shown, Unfreed};
use crate::quick_reply::QuickTo;
use crate::serve::AgentService;
use crate::session_turn_claim::SessionTurnClaim;
use crate::turn_loop::{Compactor, Pass};

/// The session metadata key of where the conversation's context stood when
/// its last kept turn ended.
const CONTEXT_KEY: &str = "boss_context";

/// The most decisions a roundup reads, the newest.
const DECIDED_MOST: i64 = 200;

pub(crate) struct HubHands {
    crew: Weak<CrewHub>,
    bosses: Bosses,
    turns: Turns,
}

impl HubHands {
    pub(crate) fn new(crew: &Arc<CrewHub>, bosses: Bosses) -> Self {
        Self {
            crew: Arc::downgrade(crew),
            turns: Turns::new(bosses.clone()),
            bosses,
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
        keep_transcripts(service, &self.bosses, crew.desk().timezone());
        let Some(c) = conversation::ensure(crew, &self.bosses, service, o).await? else {
            return Ok(None);
        };
        // Switched back, it stays paused until the person's marked words
        // are closed.
        if !crew.words_left(&self.bosses, service, &c).await? {
            return Ok(None);
        }
        conversation::readied(crew, &self.bosses, &c).await?;
        crew.move_held_cards(&self.bosses, &c).await;
        self.kept_up(service, &c).await;
        Ok(Some(c))
    }

    /// Hands back every main conversation of `person`'s its boss no longer
    /// runs, its children with it: it runs classic now, oversees another
    /// scope, or nothing. One a boss here has with them for a Desk
    /// elsewhere isn't this Desk's to hand back.
    async fn hand_back_others(&self, crew: &CrewHub, person: &str) -> Result<()> {
        let theirs = self.bosses.store.of_person(person).await?;
        for c in theirs.into_iter().filter(|c| c.child.is_none()) {
            if self.conversing(&c)
                || crew
                    .service(&c.key.agent)
                    .is_some_and(|s| super::remote::is_remote(&s, &c))
            {
                continue;
            }
            let left = crew.overseer_named(&c.key.agent).is_some_and(|(_, o)| {
                BossKey::of(&c.key.agent, person, &o.scope).scope != c.key.family()
            });
            conversation::switched_off(&self.bosses, &c, left).await?;
            // Its agent's sessions are read where it is live.
            if let Some(service) = crew.service(&c.key.agent) {
                if let Err(e) = crew.words_left(&self.bosses, &service, &c).await {
                    tracing::warn!(conversation = %c.id, error = %format!("{e:#}"), "the person's lines about words left open couldn't be kept: the next sweep tries again");
                }
            }
        }
        Ok(())
    }

    /// Retires the channels of `c`, a main conversation of `service`'s
    /// boss ([`retire`]); then keeps up its Watch and helpers
    /// ([`super::channels::kept_up`]).
    async fn kept_up(&self, service: &AgentService, c: &Conversation) {
        retire(&self.bosses, service, c.id).await;
        let sessions = service.sessions.as_ref();
        if let Err(e) = super::channels::kept_up(&self.bosses, sessions, c).await {
            tracing::warn!(conversation = %c.id, error = %format!("{e:#}"), "a boss's Watch and helpers couldn't be kept up");
        }
    }

    /// `c`'s boss and how it oversees, while it does.
    fn boss(&self, c: &Conversation) -> Option<(Arc<CrewHub>, Arc<AgentService>, Oversight)> {
        let crew = self.crew.upgrade()?;
        let (service, o) = crew.overseer_named(&c.key.agent)?;
        Some((crew, service, o))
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

/// Retires `main`'s channels ([`super::channels::retire`]), a main
/// conversation of `service`'s boss, each one's turn stopped
/// ([`stopped_turns`]): left for the next sweep when they can't be.
pub(crate) async fn retire(bosses: &Bosses, service: &AgentService, main: Uuid) {
    match super::channels::retire(bosses, main).await {
        Ok(retired) => stopped_turns(Some(service), &retired).await,
        Err(e) => {
            tracing::warn!(conversation = %main, error = %format!("{e:#}"), "a boss's channels couldn't be retired: the next sweep tries again");
        }
    }
}

/// Stops the turn of each of `children`, wherever it runs for `service`,
/// all at once, and tells their person's Desks their threads changed:
/// children just retired, or the Watch of a main the person stopped.
pub(crate) async fn stopped_turns(service: Option<&AgentService>, children: &[Conversation]) {
    futures::future::join_all(children.iter().map(|child| async move {
        if let Some(service) = service {
            crate::gateway::steer(
                service.nats().as_ref(),
                service,
                &child.id.to_string(),
                workforce_nats::chat::TurnControl::Cancel,
            )
            .await;
        }
        if let (Some(anchor), Some(push)) = (child.anchor(), crate::session_push::installed()) {
            push.channel_turning(
                &child.key.person,
                &child.key.agent,
                &workforce_common::channels::desk::dm_thread_channel(anchor),
            )
            .await;
        }
    }))
    .await;
}

tokio::task_local! {
    /// Set over a turn a conversation's runner runs.
    static BOSS_TURN: Arc<BossTurn>;
}

/// Whether the turn in scope is one a boss conversation's runner runs: its
/// session is compacted apart from its turns ([`compact`]), never on one,
/// so the person's next word never waits on it. A classic turn in the same
/// DM, once its boss runs classic again, compacts as any other.
pub(crate) fn in_round() -> bool {
    boss_turn().is_some()
}

/// The turn in scope, when a boss conversation's runner runs it.
pub(crate) fn boss_turn() -> Option<Arc<BossTurn>> {
    BOSS_TURN.try_with(Arc::clone).ok()
}

/// Notes that the setting up of the turn in scope, when a boss
/// conversation's runner runs it, reached `step`.
pub(crate) fn reached(step: &'static str) {
    if let Some(turn) = boss_turn() {
        turn.reached(step);
    }
}

/// `fut` in the turn `turn`, a [`boss_turn`] carried across a spawn.
pub(crate) fn within_boss_turn<F>(
    turn: Option<Arc<BossTurn>>,
    fut: F,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = F::Output> + Send>>
where
    F: std::future::Future + Send + 'static,
    F::Output: Send + 'static,
{
    match turn {
        Some(turn) => Box::pin(BOSS_TURN.scope(turn, fut)),
        None => Box::pin(fut),
    }
}

/// The most of the context main, the person's front conversation, keeps
/// before it compacts, however wide its window: what it replays each time
/// the person speaks stays small, so its answer starts in seconds.
pub(crate) const FRONT_BUDGET: u32 = 60_000;

/// The share of a `window`-token context `c` compacts past: `percent` of
/// it, and for main no more than [`FRONT_BUDGET`].
fn share_of(c: &Conversation, percent: u32, window: u32) -> f32 {
    let share = percent as f32 / 100.0;
    match c.child {
        Some(_) => share,
        None => share.min(FRONT_BUDGET as f32 / window.max(1) as f32),
    }
}

/// Compacts `c`, its session `found` with the service it is of, once it
/// has grown past `percent` of its model's window, or a CLI transcript of
/// it has, which then starts afresh from the summary; under a claim of its
/// own and on its person's plan, as their turns are: a turn that comes
/// meanwhile runs at once, and the compaction, finding the session moved
/// on, gives way, or is carried onto what that turn added.
pub(crate) async fn compact(
    found: Result<(Arc<AgentService>, Session)>,
    c: &Conversation,
    percent: u32,
) {
    if let Err(e) = compacted(found, c, percent).await {
        tracing::warn!(conversation = %c.id, error = %format!("{e:#}"), "a boss conversation couldn't be compacted");
    }
}

async fn compacted(
    found: Result<(Arc<AgentService>, Session)>,
    c: &Conversation,
    percent: u32,
) -> Result<()> {
    let (service, session) = found?;
    let model = service.resolve_model(&session, None, None);
    let config = service.compaction_config_for(&model).await;
    let share = share_of(c, percent, config.max_context_tokens);
    let config = CompactionConfig {
        compaction_threshold: config.compaction_threshold.min(share),
        ..config
    };
    let reserved = ReservedContext::default();
    let front = c.child.is_none();
    let restarting = outgrown(&session, &model, percent, front);
    read_out(c, &session, &model, percent, front, &restarting);
    let pass = match (
        session.needs_compaction(&config, reserved),
        restarting.is_empty(),
    ) {
        (true, _) => Pass::IfNeeded(reserved),
        (false, false) => Pass::Summary,
        (false, true) => return Ok(()),
    };
    if crate::shutdown::in_progress() {
        return Ok(());
    }
    let key = conversation::compaction_key(c.id);
    let Some(_claim) = SessionTurnClaim::try_acquire(&service.sessions, &key)? else {
        return Ok(());
    };
    let principal = crate::desk_calls::principal(&service, Some(&c.key.person));
    crate::desk_calls::counted(
        &service,
        &principal,
        crate::user_config::billed_to(
            c.key.person.parse().ok(),
            Compactor::of(&service).compact_restarting(
                &session.id,
                config,
                Some(model),
                pass,
                &restarting,
            ),
        ),
    )
    .await;
    Ok(())
}

/// The CLI transcripts of `session` on `model` past where they start
/// afresh ([`restart_at`]), main's when `front`, which the hub's own
/// context of it is small beside: a CLI's turns carry that whole
/// transcript, so each starts afresh from a summary of the session, and its
/// work given again, once the session is compacted. Those its newest
/// summary starts afresh already are left out.
pub(crate) fn outgrown(session: &Session, model: &str, percent: u32, front: bool) -> Vec<Uuid> {
    [CliKind::ClaudeCode, CliKind::Codex]
        .into_iter()
        .filter_map(|cli| session.engine_slot(cli.slot_key()))
        .filter(|slot| {
            slot.context_tokens > restart_at(slot, model, percent, front)
                && !session.restarts_transcript(slot.id)
        })
        .map(|slot| slot.id)
        .collect()
}

/// Logs, under [`super::TIMING`], how big the context of `c`, its session
/// `session` on `model`, is: what the hub replays of it, and each CLI
/// transcript of it with where it starts afresh at `percent`, main's when
/// `front`; of a channel only those `restarting`.
fn read_out(
    c: &Conversation,
    session: &Session,
    model: &str,
    percent: u32,
    front: bool,
    restarting: &[Uuid],
) {
    [CliKind::ClaudeCode, CliKind::Codex]
        .into_iter()
        .filter_map(|cli| Some((cli, session.engine_slot(cli.slot_key())?)))
        .filter(|(_, slot)| front || restarting.contains(&slot.id))
        .for_each(|(cli, slot)| {
            tracing::info!(
                target: super::TIMING,
                conversation = %c.id,
                main = front,
                cli = cli.slot_key(),
                turns = slot.turns,
                opened_tokens = slot.opened_tokens,
                context_tokens = slot.context_tokens,
                window = ran_in(&slot, model),
                restart_at = restart_at(&slot, model, percent, front),
                restarting = restarting.contains(&slot.id),
                replayed_tokens = session.non_system_message_tokens(),
                "a boss conversation's transcript"
            )
        });
}

/// The context past which transcript `slot` on `model` starts afresh:
/// `percent` of the window it ran in; for main, `front`, no more than
/// [`FRONT_BUDGET`] tokens but never below one and a half times what it
/// opened at, and for the rest never below twice that, so a restart frees a
/// third of it or more however much it opens with; never past resuming.
fn restart_at(slot: &EngineSlot, model: &str, percent: u32, front: bool) -> u64 {
    let window = ran_in(slot, model);
    let set = u64::from(window) * u64::from(percent) / 100;
    let opened = slot.opened_tokens;
    let most = match front {
        true => set
            .min(u64::from(FRONT_BUDGET))
            .max(opened.saturating_add(opened / 2)),
        false => set.max(opened.saturating_mul(2)),
    };
    most.min(resumable(window))
}

/// Keeps the transcripts of `service`'s conversations in `bosses`' store
/// from now on, their times read in `tz`.
pub(crate) fn keep_transcripts(service: &AgentService, bosses: &Bosses, tz: Tz) {
    if let Some(rig) = service.turn_rig.get::<AgentTurnRig>() {
        rig.keep_transcripts_with(Arc::new(KeptTranscripts {
            store: Arc::clone(&bosses.store),
            tz,
        }));
    }
}

/// Where `session`'s context stands: each CLI transcript it has and how
/// many times that compacted, and the summary the hub last compacted the
/// session into. A CLI's turns read its own transcript, but a turn that
/// fails over to a runner reads the session, so the hub's compaction starts
/// the context over too.
pub(crate) fn context_mark(session: &Session) -> Value {
    let slot = |cli: CliKind| {
        session
            .engine_slot(cli.slot_key())
            .map(|s| json!({ "id": s.id, "compactions": s.compactions }))
    };
    let summary = session
        .messages
        .iter()
        .rfind(|m| m.is_compaction_summary())
        .map(|m| m.id.as_str());
    json!({
        "claude": slot(CliKind::ClaudeCode),
        "codex": slot(CliKind::Codex),
        "summary": summary,
    })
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
        let Some(crew) = self.crew.upgrade() else {
            return;
        };
        let _giving = super::slack::sweep(&crew, &self.bosses, super::slack::SWEPT_AFTER).await;
        super::slack::close_retired(&crew, &self.bosses).await;
        if let Some(notices) = crew.conversation_notices().cloned() {
            drop(crew);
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

    fn claim(&self, c: &Conversation, slots: u32) -> Result<Option<Box<dyn Send + Sync>>> {
        let (_, service, _) = self
            .boss(c)
            .ok_or_else(|| eyre!("the boss {} is gone", c.key.agent))?;
        claim(&self.bosses, &service, c, slots)
    }

    async fn context(&self, c: &Conversation) -> Result<Value> {
        Ok(context_mark(&self.session(c)?.1))
    }

    async fn kept_context(&self, c: &Conversation) -> Result<Option<Value>> {
        Ok(kept_context(&self.session(c)?.1))
    }

    async fn keep_context(&self, c: &Conversation, mark: &Value) -> Result<()> {
        keep_context(&self.session(c)?.0, c, mark)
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

    async fn limited(&self, phones: HashSet<Uuid>) -> HashSet<Uuid> {
        match self.crew.upgrade() {
            Some(crew) => crew.limited(phones).await,
            None => phones,
        }
    }

    async fn show(&self, c: &Conversation, given: &[Notice]) -> Result<()> {
        let (_, service, _) = self
            .boss(c)
            .ok_or_else(|| eyre!("the boss {} is gone", c.key.agent))?;
        super::dm::show(service.sessions.as_ref(), c.id, given)
    }

    fn came_from(&self, c: &Conversation, given: &[Notice]) -> Vec<MessageOrigin> {
        self.boss(c)
            .map(|(_, service, _)| super::person::came_from(service.sessions.as_ref(), c, given))
            .unwrap_or_default()
    }

    async fn watch(&self, c: &Conversation) -> Result<Option<Conversation>> {
        match self.boss(c).filter(|_| super::channels::keeps_watch(c)) {
            Some((_, service, _)) => {
                super::channels::kept_watch(&self.bosses, service.sessions.as_ref(), c)
                    .await
                    .map(Some)
            }
            None => Ok(None),
        }
    }

    async fn run(&self, c: &Conversation, input: &str, turn: &Arc<BossTurn>, work: Work) -> Ended {
        let Some((crew, service, o)) = self.boss(c) else {
            return Ended::Failed(format!("the boss {} is gone", c.key.agent));
        };
        let system = match super::channels::system(self.bosses.store.as_ref(), &o, c).await {
            Ok(system) => system,
            Err(e) => return Ended::Failed(format!("{e:#}")),
        };
        let seat = Seat {
            channel: DESK_CHANNEL.to_string(),
            told: super::person::told_in,
            desk: Some(DeskScope {
                target: super::person::told_in(c, None),
                owner: c.key.person.clone(),
                attended: true,
                relayed: true,
                relayed_by: None,
            }),
            system,
            trust: Some(TrustLevel::Paired),
            origin: None,
            broadcast: crew.broadcast_tx(),
            free_within: crew.timing().free_within,
            front_soft: Some(crew.timing().front_soft),
            crew: Some(Arc::downgrade(&crew)),
            teller: super::reply::Teller::Crew(Arc::downgrade(&crew)),
        };
        let _running = crew.running_turn(c.id, turn);
        self.turns.run(&service, c, input, turn, work, seat).await
    }

    async fn follow_up(&self, c: &Conversation, text: String, external_id: String) -> bool {
        match self.boss(c) {
            Some((_, service, _)) => self.turns.follow_up(&service, c, text, external_id).await,
            None => false,
        }
    }

    fn updates(&self, c: &Conversation) -> Option<(Cadence, Tz)> {
        let crew = self.crew.upgrade()?;
        let (_, o) = conversation::running(&crew, c)?;
        Some((o.updates.cadence, crew.desk().timezone()))
    }

    fn hushed(&self, c: &Conversation, id: &str, at: DateTime<Utc>) -> bool {
        let Some((crew, _, _)) = self.boss(c) else {
            return false;
        };
        id.parse().is_ok_and(|id| crew.desk().hushed(id, at))
    }

    async fn muted(&self, c: &Conversation, about: &str) -> bool {
        match self.boss(c) {
            Some((crew, _, _)) => crew.of_muted(about).await,
            None => false,
        }
    }

    fn session_link(&self, c: &Conversation, id: &str) -> Option<SessionLink> {
        let (crew, _, _) = self.boss(c)?;
        let v = crew.desk().view(id.parse().ok()?).ok()?;
        Some(SessionLink {
            session_id: v.id.to_string(),
            name: v.label().to_string(),
            closed: v.state == SessionState::Closed,
        })
    }

    async fn post_roundup(
        &self,
        c: &Conversation,
        row: Uuid,
        text: &str,
        update: &MentionedUpdate,
        items: &[Uuid],
    ) -> Result<()> {
        let (crew, service, _) = self
            .boss(c)
            .ok_or_else(|| eyre!("the boss {} is gone", c.key.agent))?;
        if has_row(service.sessions.as_ref(), DESK_CHANNEL, &c.key.person, row)? {
            return Ok(());
        }
        let extras = Extras {
            update: Some(update.clone()),
            ..Default::default()
        };
        crew.keep_extras_of(&row.to_string(), service.agent_id.as_str(), &extras)
            .await;
        crate::desk_surface::deliver_as(
            &service,
            &c.key.person,
            &super::person::told_target(None),
            super::roundup::delivery(text),
            row.to_string(),
        )
        .await?;
        let Some(roundup) = &update.roundup else {
            return Ok(());
        };
        if let Err(e) = super::channels::roundup_lines(
            self.bosses.store.as_ref(),
            service.sessions.as_ref(),
            c,
            row,
            roundup,
        )
        .await
        {
            tracing::warn!(conversation = %c.id, error = %format!("{e:#}"), "a boss's roundup lines weren't kept in its channels");
        }
        let blocks = super::slack::Post::Roundup {
            headline: &update.headline,
            roundup,
            tz: crew.desk().timezone(),
        };
        if let Some(Err(why)) = super::slack::post(&crew, c, blocks).await {
            tracing::warn!(conversation = %c.id, why, "a boss's roundup couldn't be put in its Slack thread");
            return Ok(());
        }
        let cards = match crew.desk().store().open_items_of(items).await {
            Ok(cards) => cards,
            Err(e) => {
                tracing::warn!(conversation = %c.id, error = %format!("{e:#}"), "the cards of a boss's roundup couldn't be read for its Slack thread");
                return Ok(());
            }
        };
        for i in &cards {
            if let Some(Err(why)) = super::slack::post(&crew, c, super::slack::Post::Card(i)).await
            {
                tracing::warn!(conversation = %c.id, item = %i.id, why, "a card of a boss's roundup couldn't be put in its Slack thread");
            }
        }
        Ok(())
    }

    async fn beside(&self, c: &Conversation, since: DateTime<Utc>) -> Result<Beside> {
        let (crew, _, _) = self
            .boss(c)
            .ok_or_else(|| eyre!("the boss {} is gone", c.key.agent))?;
        let boss = c.key.agent.as_str();
        let store = crew.desk().store();
        // What a muted session asks has a card of its own, put to them
        // silently once the mute is over: in a roundup it would ring.
        let (quiet, waiting): (Vec<_>, Vec<_>) = store
            .items_not_closed(Some(boss))
            .await?
            .into_iter()
            .filter(OpenItem::waits_on_answer)
            .filter(|i| i.said() && i.state == OpenState::Open)
            .partition(|i| crew.item_quiet(i));
        let (silent, decided): (Vec<_>, Vec<_>) = store
            .decisions_since(boss, since, DECIDED_MOST)
            .await?
            .into_iter()
            .partition(|d| d.session.is_some_and(|s| crew.desk().hushed(s, d.at)));
        Ok(Beside {
            waiting,
            decided,
            full: crew.acts_fully(boss),
            muted: !(quiet.is_empty() && silent.is_empty()),
        })
    }

    async fn post_card(&self, c: &Conversation, card: &Carded, id: Uuid) -> Result<()> {
        let (crew, service, _) = self
            .boss(c)
            .ok_or_else(|| eyre!("the boss {} is gone", c.key.agent))?;
        crew.post_held_card(&service, c, card, id).await
    }

    async fn still_needs(&self, _: &Conversation, about: &str) -> bool {
        match self.crew.upgrade() {
            Some(crew) => crew.still_needs(about).await,
            None => true,
        }
    }

    async fn at_work(&self, sessions: Vec<String>) -> Option<bool> {
        self.crew.upgrade()?.at_work(&sessions)
    }

    async fn went_in(&self, lines: Vec<Uuid>) -> crate::boss::work::waits::WentIn {
        match self.crew.upgrade() {
            Some(crew) => crew.went_in(&lines).await,
            None => BTreeMap::new(),
        }
    }

    async fn keep_up(&self, c: &Conversation) {
        if let Some((_, service, _)) = self.boss(c) {
            self.kept_up(&service, c).await;
        }
    }

    async fn stop_turns(&self, children: &[Conversation]) {
        let service = children
            .first()
            .zip(self.crew.upgrade())
            .and_then(|(c, crew)| crew.service(&c.key.agent));
        stopped_turns(service.as_deref(), children).await;
    }

    async fn say(&self, c: &Conversation, word: Word) {
        let Some((crew, service, o)) = self.boss(c) else {
            return;
        };
        let delivered = super::deliver::deliver(
            self.bosses.store.as_ref(),
            c,
            &o.updates.cadence,
            crew.desk().timezone(),
            &word,
            |stamp| super::deliver::notice(&service, c, &word, stamp),
        )
        .await;
        if let Err(e) = delivered {
            tracing::warn!(conversation = %c.id, error = %format!("{e:#}"), "the boss's word in its DM couldn't be posted");
        }
    }

    async fn say_once(&self, c: &Conversation, word: &Word) -> Result<()> {
        let (crew, service, o) = self
            .boss(c)
            .ok_or_else(|| eyre!("the boss {} is gone", c.key.agent))?;
        // Never the thread `c` hangs on: main may be who tries it again.
        let to = super::person::told_target(word.thread.clone());
        super::deliver::deliver_once(
            self.bosses.store.as_ref(),
            c,
            &o.updates.cadence,
            crew.desk().timezone(),
            word,
            |row| has_row(service.sessions.as_ref(), &to.channel, &c.key.person, row),
            |stamp, row| super::deliver::notice_as(&service, c, &to, word, stamp, row),
        )
        .await
    }

    async fn compact(&self, c: &Conversation) {
        let percent = self
            .boss(c)
            .map_or(COMPACT_PERCENT, |(_, _, o)| o.wake.compact_percent);
        compact(self.session(c), c, percent).await;
    }

    fn settle(&self, c: &Conversation) -> std::time::Duration {
        self.boss(c).map_or(std::time::Duration::ZERO, |(_, _, o)| {
            std::time::Duration::from_secs(o.wake.settle_seconds.into())
        })
    }

    fn timezone(&self) -> Tz {
        self.crew
            .upgrade()
            .map_or(chrono_tz::UTC, |crew| crew.desk().timezone())
    }
}

/// The claim on the turns of `c`, one of `bosses`', among `service`'s
/// sessions, and for a child one of its family's `slots` too; `None` while
/// another holds it, or every slot is taken.
pub(crate) fn claim(
    bosses: &Bosses,
    service: &AgentService,
    c: &Conversation,
    slots: u32,
) -> Result<Option<Box<dyn Send + Sync>>> {
    claim_in(bosses, &service.sessions, c, slots)
}

/// The slots of a family this process's turns hold. A fleet claim is its
/// holder's to take again, so a turn here never takes one another turn
/// here holds; the fleet claim keeps other replicas from it.
static SLOTS_HERE: std::sync::LazyLock<Arc<std::sync::Mutex<HashSet<String>>>> =
    std::sync::LazyLock::new(Arc::default);

/// [`claim`], among `sessions`.
fn claim_in(
    bosses: &Bosses,
    sessions: &Arc<dyn SessionStore>,
    c: &Conversation,
    slots: u32,
) -> Result<Option<Box<dyn Send + Sync>>> {
    let Some(own) = TurnsClaim::take(bosses, sessions, c.id)? else {
        return Ok(None);
    };
    if c.child.is_none() {
        return Ok(Some(Box::new(own)));
    }
    let slot = (0..slots)
        .find_map(|n| {
            let key = super::channels::slot_key(c, n);
            let here = InFlightGuard::claim(&SLOTS_HERE, key.clone())?;
            SessionTurnClaim::try_acquire(sessions, &key)
                .transpose()
                .map(|fleet| fleet.map(|fleet| (here, fleet)))
        })
        .transpose()?;
    Ok(slot.map(|slot| Box::new((own, slot)) as Box<dyn Send + Sync>))
}

/// Where `session`'s context stood when its last kept turn ended.
pub(crate) fn kept_context(session: &Session) -> Option<Value> {
    session.metadata.get(CONTEXT_KEY).cloned()
}

/// Keeps `mark` as where `c`'s context stands now.
pub(crate) fn keep_context(service: &AgentService, c: &Conversation, mark: &Value) -> Result<()> {
    service.sessions.merge_metadata(
        &c.id.to_string(),
        serde_json::Map::from_iter([(CONTEXT_KEY.to_string(), mark.clone())]),
        &[],
    )
}

/// Where a conversation's turns run and how they are shown.
pub(crate) struct Seat {
    /// The channel of its session.
    pub channel: String,
    /// The Desk its turns are had on, when on this hub's own.
    pub desk: Option<DeskScope>,
    /// Where its words to the person go, in a thread of theirs or not.
    pub told: fn(&Conversation, Option<String>) -> DeskTarget,
    pub system: String,
    pub trust: Option<TrustLevel>,
    /// The automated origin its turns run under, when nobody is there.
    pub origin: Option<&'static str>,
    pub broadcast: tokio::sync::broadcast::Sender<crate::broadcast::BroadcastMessage>,
    /// How long a turn waits for its session to be free of another.
    pub free_within: std::time::Duration,
    /// How long main's turn runs before it is told to hand what is left to
    /// a helper ([`super::front::FRONT_SOFT`]): `None` for a main with no
    /// helpers, whose turns are no front.
    pub front_soft: Option<std::time::Duration>,
    /// The crew whose asks of the person its quick replies weigh as open,
    /// when on this hub's own Desk.
    pub crew: Option<Weak<CrewHub>>,
    /// Where its turns' replies to the person are told.
    pub teller: super::reply::Teller,
}

/// The turns of conversations on this hub: which run here now, so what a
/// kick brings goes into its own turn, never into a turn of the person's.
pub(crate) struct Turns {
    bosses: Bosses,
    live: Arc<Mutex<HashSet<Uuid>>>,
}

impl Turns {
    pub(crate) fn new(bosses: Bosses) -> Self {
        Self {
            bosses,
            live: Arc::default(),
        }
    }

    /// Runs `turn`, a turn of `c`, `service`'s, on `input` within `work`, as
    /// `seat` says.
    pub(crate) async fn run(
        &self,
        service: &Arc<AgentService>,
        c: &Conversation,
        input: &str,
        turn: &Arc<BossTurn>,
        work: Work,
        seat: Seat,
    ) -> Ended {
        let sid = c.id.to_string();
        let after_a_stall = super::runner::follows_a_stall(c);
        match crate::live_turns::when_free(
            service,
            || Some(sid.clone()),
            claim_wait(after_a_stall, seat.free_within),
            crate::shutdown::begun(),
            || {
                let attempted = BOSS_TURN.scope(
                    Arc::clone(turn),
                    attempt(self, service, &seat, c, &sid, input, turn),
                );
                let origin = seat.origin.map(str::to_string);
                work_use::within(work.clone(), async move {
                    match origin {
                        Some(origin) => {
                            workforce_agent::runner::CURRENT_AUTOMATED_ORIGIN
                                .scope(origin, attempted)
                                .await
                        }
                        None => attempted.await,
                    }
                })
            },
        )
        .await
        {
            Ok(ended) => ended,
            Err(e) => unrun(after_a_stall, &e),
        }
    }

    /// Gives `text` to `c`'s own turn live here, as `external_id`.
    pub(crate) async fn follow_up(
        &self,
        service: &AgentService,
        c: &Conversation,
        text: String,
        external_id: String,
    ) -> bool {
        let given = injected(&self.live, service, c, text, external_id.clone()).await;
        if given {
            super::front::followed(c.id, &external_id);
        }
        given
    }
}

/// Gives `text` to `c`'s own turn, while `live` says it runs here, as
/// `external_id`.
async fn injected(
    live: &Mutex<HashSet<Uuid>>,
    service: &AgentService,
    c: &Conversation,
    text: String,
    external_id: String,
) -> bool {
    if !live.lock().contains(&c.id) {
        return false;
    }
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

/// Tells main's `turn` of `c`, live here, once it has run `after` on the
/// person's words, as its front's clock counts it, to hand what is left to
/// a helper: told once, never cut. Nothing for a child.
fn running_long(
    live: &Arc<Mutex<HashSet<Uuid>>>,
    service: &Arc<AgentService>,
    c: &Conversation,
    turn: &str,
    after: Option<std::time::Duration>,
) -> Option<tokio_util::task::AbortOnDropHandle<()>> {
    let after = after.filter(|_| c.child.is_none())?;
    let (live, service, c) = (Arc::clone(live), Arc::clone(service), c.clone());
    let told_as = super::front::long_as(turn);
    Some(tokio_util::task::AbortOnDropHandle::new(tokio::spawn(
        async move {
            super::front::ran_past(c.id, after).await;
            let note = super::front::RUNNING_LONG.to_string();
            if injected(&live, &service, &c, note, told_as).await {
                tracing::info!(target: super::HELPERS, main = %c.id, "main told it runs long");
            }
        },
    )))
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

/// One turn of `c` on `input` in its session, its progress shown where its
/// person sees the conversation. Unrun when `c` was paused before it went
/// live: a stop made since finds it live, to cut it, or this sees it. A
/// child's session is marked its boss conversation first, as one opened
/// before children were marked isn't.
async fn attempt(
    turns: &Turns,
    service: &Arc<AgentService>,
    seat: &Seat,
    c: &Conversation,
    sid: &str,
    input: &str,
    turn: &Arc<BossTurn>,
) -> Result<Ended> {
    let (mut live, inbox) = service
        .begin_live_turn_on(
            sid,
            SelfServe::answerable_if(false),
            None,
            Some(&given_as(turn.id())),
        )
        .await?;
    turn.reached("live");
    turn.work(|w| w.runs_with(live.untaken()));
    if turns
        .bosses
        .store
        .conversation(c.id)
        .await?
        .is_none_or(|now| now.pause.is_some())
    {
        return Ok(Ended::Unrun);
    }
    if c.child.is_some() {
        super::conversation::mark(service.sessions.as_ref(), sid, &c.key)?;
    }
    let ours = Own::mark(&turns.live, c.id);
    let _front = (c.child.is_none() && seat.front_soft.is_some())
        .then(|| super::front::Front::mark(&turns.bosses.store, c, turn));
    let _long = running_long(&turns.live, service, c, turn.id(), seat.front_soft);
    turn.hears_in(live.heard_log());
    turn.live(Utc::now());
    let shown = Shown::of(&seat.broadcast, service, sid);
    shown.say(sid, ChatProgress::Typing).await;
    let quick = QuickTo {
        service: Arc::clone(service),
        person: c.key.person.clone(),
        target: Arc::new({
            let (c, turn, told) = (c.clone(), Arc::clone(turn), seat.told);
            move || told(&c, turn.thread())
        }),
        words: Arc::new({
            let turn = Arc::clone(turn);
            move |heard| {
                heard
                    .external_id
                    .as_deref()
                    .and_then(|id| turn.person_words_in(id))
            }
        }),
        held: Arc::new({
            let (turn, person, untaken) = (Arc::clone(turn), c.key.person.clone(), live.untaken());
            move || turn.waiting_words(&person, &untaken.waiting(), Utc::now())
        }),
        after: Arc::new({
            let (c, turn) = (c.clone(), Arc::clone(turn));
            move |heard| super::quick::after(&c, turn.spoken_in(heard.external_id.as_deref()))
        }),
        context: super::quick::context(
            turns.bosses.clone(),
            Arc::clone(service),
            c.clone(),
            seat.crew.clone(),
        ),
        delivered: Arc::new({
            let turn = Arc::clone(turn);
            move |at| turn.replied_quickly(at)
        }),
    };
    if turn.heard_again() {
        let replied = service.sessions.get(sid).ok().flatten();
        if let Some(at) = replied.as_ref().and_then(crate::quick_reply::last_replied) {
            turn.replied_quickly(at);
        }
    }
    let quickly = crate::quick_reply::watch(quick, sid.to_string(), live.untaken());
    let setting_up = {
        let (service, desk, carried) = (
            Arc::clone(service),
            seat.desk.clone(),
            workforce_agent::runner::SessionContext::capture(),
        );
        let (channel, person, input, sid, system, trust, cancel) = (
            seat.channel.clone(),
            c.key.person.clone(),
            input.to_string(),
            sid.to_string(),
            seat.system.clone(),
            seat.trust,
            live.cancel_token(),
        );
        within_boss_turn(
            Some(Arc::clone(turn)),
            carried.scope(work_use::within_if_present(
                work_use::current(),
                workforce_agent::runner::with_desk(desk, async move {
                    service
                        .process_message_with_progress(
                            &channel,
                            &person,
                            None,
                            &input,
                            None,
                            Some(sid.as_str()),
                            None,
                            Some(system.as_str()),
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
                            trust,
                            Some(cancel),
                            None,
                            None,
                        )
                        .await
                }),
            )),
        )
    };
    let (set_up, watching) = set_up_watched(c.id, turn, live.cancel_token(), setting_up).await;
    let progress = match set_up {
        Some(Ok(progress)) => progress,
        Some(Err(e)) => {
            if !crate::session_turn_claim::held(&e) {
                shown
                    .say(sid, ChatProgress::TurnEnd(unanswered_end()))
                    .await;
            }
            return Err(e);
        }
        None => {
            shown
                .say(sid, ChatProgress::TurnEnd(unanswered_end()))
                .await;
            return Ok(cut_before_run(turn.stalled()));
        }
    };
    turn.ran_from(Utc::now());
    super::front::runs(c.id);
    let session_id = progress.session_id.clone();
    let alive = shown.alive(&session_id, {
        let turn = Arc::clone(turn);
        move || turn.beat(Utc::now())
    });
    let forward = shown.forward(&session_id, None);
    let conducted = crate::live_turns::conduct_handing_over(
        &mut live,
        service,
        progress,
        forward,
        Some(quickly),
        || turn.handover(),
    )
    .await;
    drop(watching);
    alive.abort();
    let _ = alive.await;
    let store = turns.bosses.store.as_ref();
    let kept = match &conducted.ending {
        Ending::Finished(Ok(_)) if !turn.stalled() => true,
        Ending::Finished(Ok(result)) => {
            let session = service.sessions.get(&session_id);
            finished_kept(store, c, turn, result, &session).await
        }
        _ => false,
    };
    let told = match &conducted.ending {
        Ending::Finished(Ok(result)) if kept => {
            super::reply::delivered(&seat.teller, store, c, turn, result).await
        }
        _ => None,
    };
    let (ended, reply_id) = match &conducted.ending {
        Ending::Finished(Ok(result)) if kept => {
            let closing = turn.closing(store, c, result).await;
            let still: &[String] = match &closing {
                super::closing::Closing::Unanswered(still) => {
                    turn.noted_told(super::reply::stood(store, c, turn, result, still).await);
                    still.as_slice()
                }
                super::closing::Closing::Answered => &[],
            };
            Box::pin(super::reply::close_replied(
                &turns.bosses,
                c,
                turn,
                result,
                told.as_ref(),
                still,
            ))
            .await;
            super::reply::reply_told(store, c, turn, told.as_ref()).await;
            (
                Ended::Kept {
                    took: result
                        .injected_user_messages
                        .iter()
                        .filter_map(|m| m.external_id.clone())
                        .collect(),
                    closing,
                    out_of_rounds: result.hit_round_cap,
                },
                answered_by(
                    service.sessions.as_ref(),
                    &session_id,
                    turn,
                    told.as_ref().map(super::reply::Reply::once),
                ),
            )
        }
        _ if crate::shutdown::in_progress() => (Ended::Cut, None),
        Ending::Finished(Ok(_)) => (Ended::Stalled, None),
        Ending::Finished(Err(e)) => (Ended::Failed(format!("{e:#}")), None),
        Ending::Stopped => (stopped(turn.stalled()), None),
        Ending::Failed(e) => (Ended::Failed(e.clone()), None),
    };
    drop(ours);
    shown
        .close(&session_id, &conducted, service, None, reply_id)
        .await;
    drop(live);
    Ok(ended)
}

/// The row of session `session_id` that answers `turn`: once its reply was
/// `told` in that session, the row it was posted as, by this turn or one
/// lost before it, its closing note taken out when that says the same, else
/// kept for the model and weighed routine; once told elsewhere, none, its closing note kept and weighed routine; else
/// none, as its closing words reached no one (held by the gate, or no
/// reply at all) and its closing note is the model's alone.
fn answered_by(
    sessions: &dyn SessionStore,
    session_id: &str,
    turn: &BossTurn,
    told: Option<Once<'_>>,
) -> Option<String> {
    let session = sessions.get(session_id).ok().flatten()?;
    let row = super::closing::closing_row(&session, turn);
    let said = |id: &str| {
        session
            .messages
            .iter()
            .find(|m| m.id == id)
            .map(|m| m.content.trim())
    };
    let reply = told.map(|once| session.messages.iter().find(|m| once.is(m)));
    match (reply, row) {
        (Some(Some(reply)), row) => {
            if let Some(row) = row {
                match said(&row) == Some(reply.content.trim()) {
                    true => super::closing::unshown(sessions, session_id, &row),
                    false => super::closing::quieted(sessions, session_id, &row),
                }
            }
            Some(reply.id.clone())
        }
        (Some(None), row) => {
            if let Some(row) = row {
                super::closing::quieted(sessions, session_id, &row);
            }
            None
        }
        (None, _) => None,
    }
}

/// How often a live turn is looked at for going silent.
const WATCH: std::time::Duration = std::time::Duration::from_secs(5);

/// Watches `turn`, a live turn of conversation `conversation`, every
/// [`WATCH`] until dropped, and cuts it through `token` once it stalls.
fn watch(
    conversation: Uuid,
    turn: Arc<BossTurn>,
    token: tokio_util::sync::CancellationToken,
) -> tokio_util::task::AbortOnDropHandle<()> {
    tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
        let mut tick = tokio::time::interval(WATCH);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            if watched(&turn, &token, Utc::now()) {
                tracing::warn!(%conversation, turn = turn.id(), "a boss turn stalled and was cut");
                return;
            }
        }
    }))
}

/// Cuts `turn` through `token` when it has stalled at `now`: whether it
/// did. A turn already stopped, as by the person's Stop, is left as it is.
fn watched(
    turn: &BossTurn,
    token: &tokio_util::sync::CancellationToken,
    now: DateTime<Utc>,
) -> bool {
    let stalls = !token.is_cancelled() && turn.silent(now);
    if stalls {
        turn.cut_stalled();
        token.cancel();
    }
    stalls
}

/// How long a turn waits for its session's claim: no longer than a stall
/// once it follows one (`after_a_stall`), whose cut setup may hold the claim
/// still, else up to `free_within`.
fn claim_wait(after_a_stall: bool, free_within: std::time::Duration) -> std::time::Duration {
    match after_a_stall {
        true => free_within.min(super::liveness::STALL),
        false => free_within,
    }
}

/// How a turn that never ran for `e` ended, as [`crate::live_turns::when_free`]
/// gave it up: unrun while another turn held its session, or stalled once
/// that outlasted a turn after a stall (`after_a_stall`), so the
/// conversation backs off; cut by the hub shutting down; else failed. A
/// held session is never `e` itself: the wait goes on past it.
fn unrun(after_a_stall: bool, e: &eyre::Report) -> Ended {
    match e.downcast_ref::<Unfreed>() {
        Some(Unfreed::Busy) if after_a_stall => Ended::Stalled,
        Some(_) => Ended::Unrun,
        None if crate::shutdown::in_progress() => Ended::Cut,
        None => Ended::Failed(format!("{e:#}")),
    }
}

/// How a turn that was stopped ended: cut for stalling when it was, else
/// stopped by the person.
fn stopped(stalled: bool) -> Ended {
    match stalled {
        true => Ended::Stalled,
        false => Ended::Stopped,
    }
}

/// Sets up `turn`'s run with `setting_up` on a task of its own, watched
/// for stalling through `cut` from now: what it comes to, or `None` once it
/// is cut, before it comes or failing after. The watch goes on with the
/// run, which has its whole time from its setup.
async fn set_up_watched<T: Send + 'static>(
    conversation: Uuid,
    turn: &Arc<BossTurn>,
    cut: tokio_util::sync::CancellationToken,
    setting_up: impl std::future::Future<Output = Result<T>> + Send + 'static,
) -> (Option<Result<T>>, tokio_util::task::AbortOnDropHandle<()>) {
    let watching = watch(conversation, Arc::clone(turn), cut.clone());
    let mut setting_up = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(setting_up));
    let set_up = tokio::select! {
        biased;
        set_up = &mut setting_up => {
            Some(set_up.unwrap_or_else(|e| Err(eyre!("the turn's setup ended: {e}"))))
        }
        () = cut.cancelled() => None,
    }
    .filter(|set_up| set_up.is_ok() || !cut.is_cancelled());
    if set_up.is_some() {
        turn.live(Utc::now());
    }
    (set_up, watching)
}

/// Whether `turn` of `c`, cut for stalling and its run finished with
/// `result` all the same, is kept: once it answered, saying something in
/// `session` or replying to the person's asks (`store`). A session that
/// couldn't be read keeps it.
async fn finished_kept(
    store: &dyn BossStore,
    c: &Conversation,
    turn: &BossTurn,
    result: &RunResult,
    session: &Result<Option<Session>>,
) -> bool {
    match session {
        Ok(Some(session)) if super::closing::wrote_in(session, turn) => true,
        Ok(_) => turn.replied(store, c, result).await,
        Err(e) => {
            tracing::warn!(turn = turn.id(), error = %format!("{e:#}"), "a run back after its stall cut couldn't be read: its turn is kept");
            true
        }
    }
}

/// How a turn cut before its run was set up ended: cut by the hub shutting
/// down, else as [`stopped`].
fn cut_before_run(stalled: bool) -> Ended {
    match crate::shutdown::in_progress() {
        true => Ended::Cut,
        false => stopped(stalled),
    }
}

/// What Desk is shown of a turn that ended before its run had anything to
/// say.
fn unanswered_end() -> workforce_common::channels::desk::TurnEnd {
    workforce_common::channels::desk::TurnEnd {
        turn_ref: None,
        reply_id: None,
        command: false,
    }
}

#[cfg(test)]
mod tests {
    use workforce_common::session::CompactionKind;

    use super::*;
    use crate::boss::closing::tests::said_in;
    use crate::boss::store::MemoryBossStore;
    use crate::boss::BossStore;

    /// A reply told in the session of the turn takes the closing note out
    /// when it says the same; one saying only what the compile gate added
    /// leaves the note to the model, weighed routine.
    #[test]
    fn a_told_reply_takes_out_only_the_closing_note_it_says_again() {
        use workforce_common::channels::desk::{DeskMark, Weight};

        let notice = "The build still fails: cargo check found 2 errors.";
        let closing = format!("Fixed the parser.\n\n{notice}");
        for (reply, kept) in [(closing.clone(), false), (notice.to_string(), true)] {
            let sessions = workforce_common::session::InMemorySessionStore::new();
            let mut session = sessions.get_or_create("desk", "person", "desk").unwrap();
            let note = session.add_assistant_message(&closing, 4);
            session.messages.last_mut().unwrap().desk = Some(DeskMark {
                note: true,
                turn: Some("c:1".into()),
                ..DeskMark::default()
            });
            let told = session.add_assistant_message(&reply, 4);
            sessions.save(&session).unwrap();
            let turn = BossTurn::new("c:1".into(), &[said_in("dm:m1")]);

            let answered = answered_by(&sessions, &session.id, &turn, Some(Once::of(&told)));
            assert_eq!(answered.as_deref(), Some(told.as_str()), "{reply}");
            let left = sessions.get(&session.id).unwrap().unwrap();
            let note = left.messages.iter().find(|m| m.id == note);
            assert_eq!(note.is_some(), kept, "{reply}");
            if let Some(note) = note {
                assert_eq!(note.desk.as_ref().unwrap().weight, Some(Weight::Routine));
            }
        }
    }

    /// A reply a turn lost before it ended posted, and this one worded
    /// another way, answers it: the row the person has, not the id this one
    /// would have been posted as.
    #[test]
    fn a_reply_a_lost_turn_posted_is_the_row_that_answers_the_turn_after_it() {
        use workforce_common::channels::desk::DeskMark;

        let sessions = workforce_common::session::InMemorySessionStore::new();
        let mut session = sessions.get_or_create("desk", "person", "desk").unwrap();
        let posted = session.add_assistant_message("PR 12 is merged.", 4);
        session.messages.last_mut().unwrap().desk = Some(DeskMark {
            told: true,
            heard: Some("m1".into()),
            finishes: true,
            ..DeskMark::default()
        });
        sessions.save(&session).unwrap();
        let turn = BossTurn::new("c:2".into(), &[said_in("dm:m1")]);
        for (regiven, answered) in [(true, Some(posted)), (false, None)] {
            let reworded = Once {
                heard: Some("m1"),
                regiven,
                finishes: true,
                ..Once::of("another")
            };
            let row = answered_by(&sessions, &session.id, &turn, Some(reworded));
            assert_eq!(row, answered);
        }
    }

    /// A turn whose closing words were told to no one, held by the gate or
    /// owed to no one, is answered by no row: its closing note, kept for
    /// the model, is never shown as its reply.
    #[test]
    fn a_turn_told_nothing_is_answered_by_no_row_and_keeps_its_note() {
        use workforce_common::channels::desk::DeskMark;

        let sessions = workforce_common::session::InMemorySessionStore::new();
        let mut session = sessions.get_or_create("desk", "person", "desk").unwrap();
        let note = session.add_assistant_message("Checking now, then I'll let you know.", 4);
        session.messages.last_mut().unwrap().desk = Some(DeskMark {
            note: true,
            turn: Some("c:1".into()),
            ..DeskMark::default()
        });
        sessions.save(&session).unwrap();
        let turn = BossTurn::new("c:1".into(), &[said_in("dm:m1")]);

        assert_eq!(answered_by(&sessions, &session.id, &turn, None), None);
        let left = sessions.get(&session.id).unwrap().unwrap();
        assert!(left.messages.iter().any(|m| m.id == note), "kept");
    }

    #[tokio::test]
    async fn main_compacts_within_its_front_budget_whatever_its_window_and_children_as_set() {
        let store = MemoryBossStore::default();
        let main = store
            .ensure(Uuid::new_v4(), &BossKey::main("desk", "person"))
            .await
            .unwrap();
        let child = store
            .ensure_child(Uuid::new_v4(), &main, None, "row-1")
            .await
            .unwrap();
        assert_eq!(share_of(&main, 80, 1_000_000), 0.06);
        assert_eq!(share_of(&main, 20, 200_000), 0.2, "set lower already");
        assert_eq!(share_of(&child, 80, 1_000_000), 0.8);
    }

    #[tokio::test]
    async fn a_familys_children_turn_in_its_slots_while_main_always_turns() {
        let bosses = Bosses::local(Arc::new(MemoryBossStore::default()));
        let store = &bosses.store;
        let sessions: Arc<dyn SessionStore> =
            Arc::new(workforce_common::session::InMemorySessionStore::new());
        let family = store
            .ensure(Uuid::new_v4(), &BossKey::main("desk", "person"))
            .await
            .unwrap();
        let other = store
            .ensure(Uuid::new_v4(), &BossKey::main("desk", "sam"))
            .await
            .unwrap();
        let mut children = Vec::new();
        for (main, row) in [
            (&family, "a"),
            (&family, "b"),
            (&family, "c"),
            (&family, "d"),
            (&other, "e"),
        ] {
            children.push(
                store
                    .ensure_child(Uuid::new_v4(), main, None, row)
                    .await
                    .unwrap(),
            );
        }

        let mut held: Vec<_> = children[..3]
            .iter()
            .map(|c| {
                claim_in(&bosses, &sessions, c, 3)
                    .unwrap()
                    .expect("a slot is free")
            })
            .collect();
        assert!(
            claim_in(&bosses, &sessions, &children[3], 3)
                .unwrap()
                .is_none(),
            "a fourth child waits, though the fleet claim is this process's own to take again"
        );
        assert!(
            claim_in(&bosses, &sessions, &family, 3).unwrap().is_some(),
            "main takes no slot"
        );
        assert!(
            claim_in(&bosses, &sessions, &children[4], 3)
                .unwrap()
                .is_some(),
            "another family has slots of its own"
        );
        held.pop();
        assert!(
            claim_in(&bosses, &sessions, &children[3], 3)
                .unwrap()
                .is_some(),
            "a freed slot is taken"
        );
    }

    #[test]
    fn a_stopped_turn_ends_as_stalled_when_cut_for_it_else_as_the_person_s_stop() {
        assert_eq!(stopped(true), Ended::Stalled);
        assert_eq!(stopped(false), Ended::Stopped);
        assert_eq!(cut_before_run(true), Ended::Stalled);
        assert_eq!(cut_before_run(false), Ended::Stopped);
    }

    fn stalled_since(id: &str, ago: std::time::Duration) -> Arc<BossTurn> {
        let turn = BossTurn::new(id.into(), &[]);
        turn.live(Utc::now() - chrono::TimeDelta::from_std(ago).unwrap());
        turn
    }

    /// DW-1302: a setup that hangs is cut once the turn has stalled, so the
    /// turn on the person's words ends stalled and is started again.
    #[tokio::test]
    async fn a_setup_that_hangs_is_cut_as_a_stalled_turn() {
        let turn = stalled_since("c:1", crate::boss::liveness::STALL);
        let token = tokio_util::sync::CancellationToken::new();
        let (set_up, _watching) = tokio::time::timeout(
            WATCH * 3,
            set_up_watched(
                Uuid::nil(),
                &turn,
                token.clone(),
                std::future::pending::<Result<()>>(),
            ),
        )
        .await
        .expect("a hung setup is cut, never waited on");
        assert!(set_up.is_none());
        assert!(token.is_cancelled() && turn.stalled());
        assert_eq!(cut_before_run(turn.stalled()), Ended::Stalled);
    }

    /// DW-1302: a setup blocking its thread, as a store read made
    /// synchronously does, is cut as one waiting is: it runs on a task of
    /// its own.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_setup_that_blocks_its_thread_is_cut_as_a_stalled_turn() {
        let turn = stalled_since("c:1", crate::boss::liveness::STALL);
        let token = tokio_util::sync::CancellationToken::new();
        let began = std::time::Instant::now();
        let (set_up, _watching) = set_up_watched(Uuid::nil(), &turn, token.clone(), async {
            std::thread::sleep(std::time::Duration::from_secs(3));
            Ok(())
        })
        .await;
        assert!(set_up.is_none());
        assert!(began.elapsed() < std::time::Duration::from_secs(2));
        assert!(turn.stalled());
    }

    /// DW-1302: a setup that fails for the cut, as one that sees its token
    /// cancelled does, ends as the cut, never as a failing turn.
    #[tokio::test]
    async fn a_setup_failing_for_its_cut_ends_as_the_cut() {
        let turn = stalled_since("c:1", std::time::Duration::ZERO);
        let token = tokio_util::sync::CancellationToken::new();
        let cut = token.clone();
        let (set_up, _watching) = set_up_watched(Uuid::nil(), &turn, token, async move {
            cut.cancel();
            Err::<(), _>(eyre!("turn cancelled during setup"))
        })
        .await;
        assert!(set_up.is_none());
        assert_eq!(cut_before_run(turn.stalled()), Ended::Stopped);
    }

    /// DW-1302: a setup that took long but came gives the run its whole
    /// time from then: it isn't cut as the run begins. One still at work,
    /// reaching its steps, is heard as it goes.
    #[tokio::test]
    async fn a_slow_setup_that_comes_gives_its_run_the_whole_time() {
        use crate::boss::liveness::STALL;
        let turn = stalled_since("c:2", STALL - std::time::Duration::from_secs(30));
        let token = tokio_util::sync::CancellationToken::new();
        let (set_up, _watching) =
            set_up_watched(Uuid::nil(), &turn, token.clone(), async { Ok(7) }).await;
        assert_eq!(set_up.map(Result::unwrap), Some(7));
        let soon = Utc::now() + chrono::TimeDelta::seconds(60);
        assert!(
            !watched(&turn, &token, soon),
            "its run's time starts once set up"
        );
        assert!(!token.is_cancelled());

        let working = stalled_since("c:3", STALL);
        working.reached("crew");
        assert!(!working.silent(Utc::now()), "a step reached is heard");
    }

    /// A turn of the person's words `dm:m1`, cut for stalling, its store,
    /// conversation and run with nothing said at its end, and a boss
    /// session given its round.
    async fn cut_on_words() -> (
        Arc<dyn BossStore>,
        Conversation,
        Arc<BossTurn>,
        RunResult,
        Session,
    ) {
        use crate::boss::closing::tests::{asked, result};
        let given = [said_in("dm:m1")];
        let (store, c) = asked(&given).await;
        let turn = BossTurn::new("c:1".into(), &given);
        let token = tokio_util::sync::CancellationToken::new();
        let later = Utc::now() + chrono::TimeDelta::from_std(crate::boss::liveness::STALL).unwrap();
        assert!(watched(&turn, &token, later));
        let mut session = Session::new("desk", "ann", "desk");
        session.metadata = serde_json::json!({
            (workforce_common::session::BOSS_KEY): { "runtime": "conversation" }
        });
        session.add_user_message(crate::desk_surface::CHECK_IN, None);
        (store, c, turn, result("", &[]), session)
    }

    /// DW-1302: a run that came back once it was cut is kept when it had
    /// answered, as a turn whose answer was whole before the cut has: by
    /// what it said, or by a word told the person elsewhere with nothing
    /// said at its end. What it answered is done, never given to the next
    /// turn. Only one that answered nothing is the cut's, and stalled.
    #[tokio::test]
    async fn a_run_finished_after_its_cut_is_kept_once_it_answered() {
        let (store, c, turn, ended, mut session) = cut_on_words().await;
        let kept = |session: Result<Option<Session>>| {
            let (store, c, turn, ended) = (Arc::clone(&store), c.clone(), &turn, &ended);
            async move { finished_kept(store.as_ref(), &c, turn, ended, &session).await }
        };
        assert!(
            !kept(Ok(Some(session.clone()))).await,
            "cut, it answered nothing"
        );
        assert!(!kept(Ok(None)).await);
        assert!(
            kept(Err(eyre!("the store is down"))).await,
            "unread, never given again"
        );

        session.add_assistant_message("Here is the form.", 4);
        session.messages.last_mut().unwrap().desk =
            Some(workforce_common::channels::desk::DeskMark {
                turn: Some("c:1".into()),
                ..Default::default()
            });
        assert!(
            kept(Ok(Some(session))).await,
            "its answer was whole before the cut"
        );

        crate::boss::work::asks::replied(store.as_ref(), &c, Some(crate::boss::person::DM))
            .await
            .unwrap();
        assert!(
            kept(Ok(None)).await,
            "told the person elsewhere, its end saying nothing"
        );
    }

    /// DW-1302: the closing row every round saves, empty when the run said
    /// nothing at its end, is no answer: a cut run that left only it is
    /// stalled, and its words go to the next turn.
    #[tokio::test]
    async fn an_empty_closing_row_is_no_answer_from_a_cut_run() {
        let (store, c, turn, ended, mut session) = cut_on_words().await;
        let session = within_boss_turn(Some(Arc::clone(&turn)), async move {
            crate::turn_loop::records::add_redacted_assistant_message(&mut session, "", None, None);
            session
        })
        .await;
        assert_eq!(
            session
                .messages
                .last()
                .and_then(|m| m.desk.as_ref()?.turn.clone()),
            Some("c:1".to_string()),
            "its closing row, saved as any round's"
        );
        assert!(!finished_kept(store.as_ref(), &c, &turn, &ended, &Ok(Some(session))).await);
    }

    /// DW-1302: a turn started again after a stall, whose cut setup may
    /// hold the session's claim still, waits for it no longer than a stall;
    /// any other turn waits as long as it may.
    #[tokio::test]
    async fn a_held_claim_after_a_stall_cut_is_waited_on_no_longer_than_a_stall() {
        use crate::boss::liveness::STALL;
        let free_within = std::time::Duration::from_secs(600);
        let store = MemoryBossStore::default();
        let c = store
            .ensure(Uuid::new_v4(), &BossKey::main("desk", "ann"))
            .await
            .unwrap();
        assert!(!super::super::runner::follows_a_stall(&c));
        assert_eq!(claim_wait(false, free_within), free_within);
        store
            .failed(c.id, super::super::runner::STALLED)
            .await
            .unwrap();
        let c = store.conversation(c.id).await.unwrap().unwrap();
        assert!(super::super::runner::follows_a_stall(&c));
        assert_eq!(claim_wait(true, free_within), STALL);
    }

    /// DW-1302: a turn after a stall whose wait for the session ran out
    /// ends stalled, so the conversation backs off saying when it tries
    /// again; any other wait that ran out leaves the turn unrun.
    #[test]
    fn a_wait_run_out_after_a_stall_ends_stalled() {
        let busy = || eyre::Report::new(Unfreed::Busy);
        assert_eq!(unrun(true, &busy()), Ended::Stalled, "backs off");
        assert_eq!(unrun(false, &busy()), Ended::Unrun);
        assert_eq!(
            unrun(true, &eyre::Report::new(Unfreed::Stopped)),
            Ended::Unrun
        );
        assert!(matches!(
            unrun(true, &eyre!("the model refused")),
            Ended::Failed(_)
        ));
    }

    #[test]
    fn the_person_s_words_never_cut_a_turn_and_only_a_stall_does() {
        use crate::boss::liveness::STALL;
        let start = Utc::now();
        let after = |d: std::time::Duration| start + chrono::TimeDelta::from_std(d).unwrap();
        let turn = BossTurn::new("c:1".into(), &[]);
        turn.live(start);
        turn.followed_up("f-1", &[said_in("dm:m2")]);
        let token = tokio_util::sync::CancellationToken::new();
        let short_of_a_stall = STALL - std::time::Duration::from_secs(1);
        assert!(!watched(&turn, &token, after(short_of_a_stall)));
        assert!(!token.is_cancelled(), "words waiting on it never cut it");

        let stopped_by_person = tokio_util::sync::CancellationToken::new();
        stopped_by_person.cancel();
        assert!(!watched(&turn, &stopped_by_person, after(STALL)));
        assert!(!turn.stalled(), "the person's Stop stands");

        assert!(watched(&turn, &token, after(STALL)));
        assert!(token.is_cancelled());
        assert!(turn.stalled());
    }

    #[tokio::test(start_paused = true)]
    async fn each_beat_names_the_thread_the_turn_answers_in_as_it_stands() {
        let (tx, mut rx) = tokio::sync::broadcast::channel(8);
        let turn = BossTurn::new("c:1".into(), &[said_in("thread:p-1:m1")]);
        let beats = Shown::Here(tx).alive("s1", {
            let turn = Arc::clone(&turn);
            move || turn.beat(Utc::now())
        });
        let first = rx.recv().await.unwrap();
        assert_eq!(first.msg_type, crate::broadcast::TURN_ALIVE);
        assert_eq!(
            first.session_id, "s1",
            "beats go to the DM, whose turn it is"
        );
        assert_eq!(first.thread.as_deref(), Some("p-1"));
        assert_eq!(first.doing, None, "it has only just begun");
        turn.followed_up("f-1", &[said_in("dm:m2")]);
        let next = rx.recv().await.unwrap();
        assert_eq!(
            next.thread, None,
            "they wrote in the DM last: it answers there"
        );
        assert_eq!(next.since, first.since);
        drop(beats);
    }

    #[test]
    fn every_compaction_of_the_session_starts_its_context_over_on_any_engine() {
        let mut session = Session::new("desk", "person", "desk");
        session.set_engine_slot(CliKind::ClaudeCode.slot_key(), &EngineSlot::fresh());
        let mut marks = vec![context_mark(&session)];
        for n in 0..2 {
            for _ in 0..4 {
                session.add_user_message(&format!("Ticket {n} finished."), None);
            }
            session.compact_with_summary("what came before", 2, CompactionKind::Summarisation);
            marks.push(context_mark(&session));
        }
        assert_eq!(
            session
                .messages
                .iter()
                .filter(|m| m.is_compaction_summary())
                .count(),
            1,
            "a compaction folds the summary before it in"
        );
        assert!(
            marks[0] != marks[1] && marks[1] != marks[2],
            "each compaction the hub makes moves the mark, though a CLI holds the context, as a failover to a runner reads the session: {marks:?}"
        );
        session.add_user_message("PR #618 is green.", None);
        assert_eq!(
            context_mark(&session),
            marks[2],
            "a turn alone moves nothing"
        );
    }

    struct Summary;

    #[async_trait]
    impl workforce_agent::llm::provider::LlmProvider for Summary {
        async fn create_message(
            &self,
            _system_prompt: Option<&str>,
            _messages: &[workforce_agent::llm::types::LlmMessage],
            _tools: &[workforce_agent::llm::types::LlmToolDef],
            _model: Option<&str>,
            _max_tokens: Option<u32>,
            _enable_cache: bool,
        ) -> Result<workforce_agent::llm::types::LlmResponse> {
            Ok(workforce_agent::llm::types::LlmResponse {
                content: vec![workforce_agent::llm::types::ContentBlock::Text {
                    text: "All of it.".into(),
                }],
                stop_reason: workforce_agent::llm::types::StopReason::EndTurn,
                usage: Default::default(),
                model: "summary".into(),
            })
        }
    }

    #[tokio::test]
    async fn a_cli_transcript_past_where_it_restarts_is_summarised_once_to_start_afresh() {
        let mut session = Session::new("desk:checkin:boss", "person", "boss");
        let model = "claude-opus-5-6";
        let slot = |context_tokens, opened_tokens, window| EngineSlot {
            context_tokens,
            opened_tokens,
            window,
            ..EngineSlot::fresh()
        };
        let (claude, codex) = (slot(130_000, 0, 0), slot(110_000, 0, 0));
        session.set_engine_slot(CliKind::ClaudeCode.slot_key(), &claude);
        session.set_engine_slot(CliKind::Codex.slot_key(), &codex);
        assert_eq!(outgrown(&session, model, 60, false), [claude.id]);
        assert_eq!(outgrown(&session, model, 50, false), [claude.id, codex.id]);
        assert!(
            outgrown(&session, "opus[1m]", 60, false).is_empty(),
            "a 1M window is far off"
        );
        session.set_engine_slot(CliKind::Codex.slot_key(), &slot(0, 0, 0));

        let said = slot(277_000, 75_000, 1_000_000);
        session.set_engine_slot(CliKind::ClaudeCode.slot_key(), &said);
        assert!(
            outgrown(&session, model, 60, false).is_empty(),
            "its CLI said it runs in 1M"
        );
        let floored = slot(140_000, 75_000, 0);
        session.set_engine_slot(CliKind::ClaudeCode.slot_key(), &floored);
        assert!(
            outgrown(&session, model, 60, false).is_empty(),
            "starting afresh at 75k would free less than half of it"
        );
        let high = slot(161_000, 110_000, 0);
        session.set_engine_slot(CliKind::ClaudeCode.slot_key(), &high);
        assert_eq!(
            outgrown(&session, model, 60, false),
            [high.id],
            "a floor past 200k's resuming is never waited for"
        );
        assert_eq!(
            outgrown(&session, model, 90, false),
            [high.id],
            "nor a share past it"
        );
        let doubled = slot(151_000, 75_000, 0);
        session.set_engine_slot(CliKind::ClaudeCode.slot_key(), &doubled);
        assert_eq!(outgrown(&session, model, 60, false), [doubled.id]);

        let front = |percent, context_tokens, opened_tokens, window| {
            let mut main = session.clone();
            main.set_engine_slot(
                CliKind::ClaudeCode.slot_key(),
                &slot(context_tokens, opened_tokens, window),
            );
            !outgrown(&main, model, percent, true).is_empty()
        };
        assert!(
            front(80, 61_000, 30_000, 1_000_000),
            "main holds to its budget in a 1M window"
        );
        assert!(front(80, 61_000, 30_000, 200_000), "and in 200k");
        assert!(!front(80, 59_000, 30_000, 1_000_000));
        assert!(
            !front(80, 74_000, 50_000, 1_000_000) && front(80, 76_000, 50_000, 1_000_000),
            "a restart frees at least a third of a large opening"
        );
        assert!(
            !front(80, 112_000, 75_000, 0) && front(80, 113_000, 75_000, 0),
            "in 200k too"
        );
        assert!(
            front(20, 45_000, 10_000, 0) && !front(80, 45_000, 10_000, 0),
            "a lower share set is kept"
        );

        let config = CompactionConfig {
            enable_memory_flush: false,
            ..CompactionConfig::default()
        };
        let engine = workforce_agent::compaction::CompactionEngine::new(
            config.clone(),
            Arc::new(Summary),
            None,
        );
        session.add_user_message("Ticket 0 finished.", None);
        assert!(
            !engine.summarise(&mut session.clone()).await.unwrap(),
            "too little to summarise is left as it is"
        );
        for n in 1..30 {
            session.add_user_message(&format!("Ticket {n} finished."), None);
            session.add_tool_message(
                "desk.sessions",
                &json!({}),
                &json!({ "rows": "a long listing ".repeat(400) }),
                true,
                1,
                None,
            );
        }
        assert!(
            !session.needs_compaction(&config, ReservedContext::default()),
            "its own context is small"
        );
        assert!(engine.summarise(&mut session).await.unwrap());
        session.restart_from_summary(None, &[doubled.id]);
        assert_eq!(
            session
                .newest_summary()
                .map(|m| m.content.contains("All of it.")),
            Some(true),
            "a summary is made, though pruning the tool rows alone would have done"
        );
        assert!(session.restarts_transcript(doubled.id));
        assert!(
            outgrown(&session, model, 60, false).is_empty(),
            "a transcript its summary starts afresh already isn't summarised again"
        );
    }
}
