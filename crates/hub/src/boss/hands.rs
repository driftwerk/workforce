//! A boss conversation's turns on this hub, run on the boss agent's own
//! route (Claude Code, Codex or a runner model) as the person's own turns
//! there are: [`HubHands`] for one on this hub's Desk, in its DM, and the
//! [`Turns`] every conversation's turns share, wherever it is had.

use std::collections::{BTreeSet, HashSet};
use std::sync::{Arc, Weak};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use chrono_tz::Tz;
use eyre::{eyre, Result};
use futures::future::{BoxFuture, FutureExt};
use parking_lot::Mutex;
use serde_json::{json, Value};
use uuid::Uuid;
use workforce_agent::runner::{InjectedMessage, ProgressEvent};
use workforce_agent::tools::approval::SelfServe;
use workforce_common::channels::desk::{DeskScope, DeskTarget, TurnEnd};
use workforce_common::channels::DESK_CHANNEL;
use workforce_common::oversight::{Cadence, Oversight};
use workforce_common::session::{CompactionConfig, ReservedContext, Session, SessionStore};
use workforce_common::trust::TrustLevel;
use workforce_common::work_use::{self, Work};
use workforce_desk::crew::Extras;
use workforce_desk::model::SessionState;
use workforce_desk::open_item::{OpenKind, OpenState};
use workforce_desk::update::MentionedUpdate;
use workforce_desk::update_write::SessionLink;
use workforce_nats::chat::ChatProgress;

use super::closing::{BossTurn, Reply};
use super::deliver::{Carded, Word};
use super::limit::Round;
use super::roundup::Beside;
use super::runner::{Ended, Hands};
use super::store::{Conversation, Notice};
use super::transcript::KeptTranscripts;
use super::{conversation, BossKey, Bosses};
use crate::agent_turn::AgentTurnRig;
use crate::coding_session_tool::InFlightGuard;
use crate::desk_crew::conversing::cards::has_row;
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

/// The most decisions a roundup reads, the newest.
const DECIDED_MOST: i64 = 200;

/// How often a running turn says it still runs.
const ALIVE: std::time::Duration = std::time::Duration::from_secs(15);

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
        conversation::readied(crew, &self.bosses, &c).await?;
        crew.move_held_cards(&self.bosses, &c).await;
        self.switched(&c).await;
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
        }
        Ok(())
    }

    /// Brings the channels of `c`, a main conversation, to what its
    /// person's `channels` setting and their Desk say
    /// ([`super::channels::kept`], [`super::channels::switched`]): its
    /// boss's service and whether they are on, while it oversees.
    async fn switched(&self, c: &Conversation) -> Option<(Arc<AgentService>, bool)> {
        let (_, service, o) = self.boss(c)?;
        let setting = super::updates::of(self.bosses.store.as_ref(), c, o.updates.cadence)
            .await
            .channels;
        let on = match super::channels::kept(service.sessions.as_ref(), c, setting) {
            Ok(on) => on,
            Err(e) => {
                tracing::warn!(conversation = %c.id, error = %format!("{e:#}"), "whether the person's Desk shows work channels couldn't be read: they are left as they are");
                return None;
            }
        };
        if let Err(e) =
            super::channels::switched(&self.bosses, service.sessions.as_ref(), c, on).await
        {
            tracing::warn!(conversation = %c.id, on, error = %format!("{e:#}"), "a boss's channels couldn't be switched as its person's setting says");
        }
        Some((service, on))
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

tokio::task_local! {
    /// Set over a turn a conversation's runner runs.
    static BOSS_TURN: Arc<BossTurn>;
}

/// Whether the turn in scope is one a boss conversation's runner runs: its
/// session is compacted while idle ([`compact_idle`]), never on the turn,
/// so the person's next word never waits on it. A classic turn in the same
/// DM, once its boss runs classic again, compacts as any other.
pub(crate) fn in_round() -> bool {
    boss_turn().is_some()
}

/// The turn in scope, when a boss conversation's runner runs it.
pub(crate) fn boss_turn() -> Option<Arc<BossTurn>> {
    BOSS_TURN.try_with(Arc::clone).ok()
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

/// Compacts `c`, its session `found` with the service it is of, once it
/// has grown past [`IDLE_SHARE`] of its model's window, under a claim of its
/// own and on its person's plan, as their turns are: a turn that comes
/// meanwhile runs at once, and the compaction, finding the session moved
/// on, gives way.
pub(crate) async fn compact_idle(found: Result<(Arc<AgentService>, Session)>, c: &Conversation) {
    if let Err(e) = compacted(found, c).await {
        tracing::warn!(conversation = %c.id, error = %format!("{e:#}"), "an idle boss conversation couldn't be compacted");
    }
}

async fn compacted(found: Result<(Arc<AgentService>, Session)>, c: &Conversation) -> Result<()> {
    let (service, session) = found?;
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
    if crate::shutdown::in_progress() {
        return Ok(());
    }
    let key = conversation::compaction_key(c.id);
    let Some(_claim) = SessionTurnClaim::try_acquire(&service.sessions, &key)? else {
        return Ok(());
    };
    crate::user_config::billed_to(
        c.key.person.parse().ok(),
        Compactor::of(&service).compact(&session.id, config, Some(model), reserved),
    )
    .await;
    Ok(())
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

    fn claim(&self, c: &Conversation, slots: u32) -> Result<Option<Box<dyn Send + Sync>>> {
        let (_, service, _) = self
            .boss(c)
            .ok_or_else(|| eyre!("the boss {} is gone", c.key.agent))?;
        claim(&service, c, slots)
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

    async fn show(&self, c: &Conversation, given: &[Notice]) -> Result<()> {
        let (_, service, _) = self
            .boss(c)
            .ok_or_else(|| eyre!("the boss {} is gone", c.key.agent))?;
        super::dm::show(service.sessions.as_ref(), c.id, given)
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
        };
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
        if has_row(service.sessions.as_ref(), DESK_CHANNEL, &c.key.person, row) {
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
        let waiting = store
            .items_not_closed(Some(boss))
            .await?
            .into_iter()
            .filter(|i| matches!(i.kind, OpenKind::Ask | OpenKind::Confirm))
            .filter(|i| i.said() && i.state == OpenState::Open)
            .collect();
        Ok(Beside {
            waiting,
            decided: store.decisions_since(boss, since, DECIDED_MOST).await?,
            full: crew.acts_fully(boss),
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

    async fn told(&self, c: &Conversation, reply: &Reply) {
        let Some((crew, service, _)) = self.boss(c) else {
            return;
        };
        match reply.thread.as_deref().filter(|_| c.child.is_none()) {
            None => tell(&service, c, &super::person::told_in(c, None), reply).await,
            Some(thread) => {
                let delivery =
                    crate::desk_surface::Delivery::told(&reply.text, Some(c.latest_turn()))
                        .stamped(crate::desk_surface::Stamp::ANSWER);
                let target = super::person::told_target(Some(thread.to_string()));
                if let Err(e) =
                    crate::desk_surface::deliver(&service, &c.key.person, &target, delivery).await
                {
                    tracing::warn!(conversation = %c.id, error = %format!("{e:#}"), "a boss's answer didn't reach the person's thread");
                }
            }
        }
        if let Some(Err(why)) =
            super::slack::post(&crew, c, super::slack::Post::Text(&reply.text)).await
        {
            tracing::warn!(conversation = %c.id, why, "a boss's answer didn't reach its Slack thread");
        }
    }

    async fn spread(&self, c: &Conversation) {
        let Some((service, on)) = self.switched(c).await else {
            return;
        };
        if !on {
            return;
        }
        if let Err(e) = super::channels::spread(&self.bosses, service.sessions.as_ref(), c).await {
            tracing::warn!(conversation = %c.id, error = %format!("{e:#}"), "the channels of a boss's work couldn't be opened");
        }
    }

    async fn compact(&self, c: &Conversation) {
        compact_idle(self.session(c), c).await;
    }

    fn timezone(&self) -> Tz {
        self.crew
            .upgrade()
            .map_or(chrono_tz::UTC, |crew| crew.desk().timezone())
    }
}

/// The claim on `c`'s turns, among `service`'s sessions, and for a child
/// one of its family's `slots` too; `None` while another holds it, or every
/// slot is taken.
pub(crate) fn claim(
    service: &AgentService,
    c: &Conversation,
    slots: u32,
) -> Result<Option<Box<dyn Send + Sync>>> {
    claim_in(&service.sessions, c, slots)
}

/// The slots of a family this process's turns hold. A fleet claim is its
/// holder's to take again, so a turn here never takes one another turn
/// here holds; the fleet claim keeps other replicas from it.
static SLOTS_HERE: std::sync::LazyLock<Arc<std::sync::Mutex<HashSet<String>>>> =
    std::sync::LazyLock::new(Arc::default);

/// [`claim`], among `sessions`.
fn claim_in(
    sessions: &Arc<dyn SessionStore>,
    c: &Conversation,
    slots: u32,
) -> Result<Option<Box<dyn Send + Sync>>> {
    let take = |key: &str| SessionTurnClaim::try_acquire(sessions, key);
    let Some(own) = take(&conversation::claim_key(c.id))? else {
        return Ok(None);
    };
    if c.child.is_none() {
        return Ok(Some(Box::new(own)));
    }
    let slot = (0..slots)
        .find_map(|n| {
            let key = super::channels::slot_key(c.root(), n);
            let here = InFlightGuard::claim(&SLOTS_HERE, key.clone())?;
            take(&key)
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
    pub system: String,
    pub trust: Option<TrustLevel>,
    /// The automated origin its turns run under, when nobody is there.
    pub origin: Option<&'static str>,
    pub broadcast: tokio::sync::broadcast::Sender<crate::broadcast::BroadcastMessage>,
    /// How long a turn waits for its session to be free of another.
    pub free_within: std::time::Duration,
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
        match crate::live_turns::when_free(
            service,
            || Some(sid.clone()),
            seat.free_within,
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
            Err(e) if held(&e) || e.downcast_ref::<Unfreed>().is_some() => Ended::Unrun,
            Err(_) if crate::shutdown::in_progress() => Ended::Cut,
            Err(e) => Ended::Failed(format!("{e:#}")),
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
        if !self.live.lock().contains(&c.id) {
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
/// live: a stop made since finds it live, to cut it, or this sees it.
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
        .begin_live_turn(sid, SelfServe::answerable_if(false), None)
        .await?;
    if turns
        .bosses
        .store
        .conversation(c.id)
        .await?
        .is_none_or(|now| now.pause.is_some())
    {
        return Ok(Ended::Unrun);
    }
    let ours = Own::mark(&turns.live, c.id);
    let person = c.key.person.as_str();
    let progress = Box::pin(workforce_agent::runner::with_desk(
        seat.desk.clone(),
        service.process_message_with_progress(
            &seat.channel,
            person,
            None,
            input,
            None,
            Some(sid),
            None,
            Some(&seat.system),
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
            seat.trust,
            Some(live.cancel_token()),
            None,
            None,
        ),
    ))
    .await?;
    let session_id = progress.session_id.clone();
    let shown = Shown::of(&seat.broadcast, service, &session_id);
    shown.say(&session_id, ChatProgress::Typing).await;
    let alive = shown.alive(&session_id, Arc::clone(turn));
    let forward = shown.forward(&session_id);
    let conducted = crate::live_turns::conduct(&mut live, service, progress, forward).await;
    alive.abort();
    let _ = alive.await;
    let ended = match &conducted.ending {
        Ending::Finished(Ok(result)) => Ended::Kept {
            took: result
                .injected_user_messages
                .iter()
                .filter_map(|m| m.external_id.clone())
                .collect(),
            closing: turn.closing(result),
            answers: turn.told_between(),
            reply: service
                .sessions
                .get(&session_id)
                .ok()
                .flatten()
                .and_then(|session| Reply::of(&session, turn)),
        },
        _ if crate::shutdown::in_progress() => Ended::Cut,
        Ending::Finished(Err(e)) => Ended::Failed(format!("{e:#}")),
        Ending::Stopped => Ended::Stopped,
        Ending::Failed(e) => Ended::Failed(e.clone()),
    };
    drop(ours);
    let end = ChatProgress::TurnEnd(TurnEnd {
        turn_ref: None,
        reply_id: match &ended {
            Ended::Kept { reply, .. } => reply.as_ref().map(|reply| reply.id.clone()),
            _ => None,
        },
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

/// Tells whoever watches `c`'s conversation at `target`, and the person's
/// Desk hub links on every replica, that `reply`, kept in it already, is a
/// word to them.
pub(crate) async fn tell(
    service: &AgentService,
    c: &Conversation,
    target: &DeskTarget,
    reply: &Reply,
) {
    crate::desk_surface::announce(
        service.into(),
        &c.key.person,
        target,
        &crate::desk_surface::Delivered {
            session_id: c.id.to_string(),
            message_id: reply.id.clone(),
        },
        &reply.text,
        workforce_common::channels::desk::DeliveryKind::Update,
        &[],
    )
    .await;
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
    fn of(
        broadcast: &tokio::sync::broadcast::Sender<crate::broadcast::BroadcastMessage>,
        service: &AgentService,
        sid: &str,
    ) -> Self {
        match service.nats() {
            Some(nats) => Self::Bus {
                nats,
                subject: workforce_nats::subjects::agent_progress(service.agent_id.as_str(), sid),
            },
            None => Self::Here(broadcast.clone()),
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

    /// Says every [`ALIVE`] that `turn`, begun now, still runs, and the
    /// thread of the DM it answers the person in as it stands, until
    /// dropped: Desk shows it working from that alone, between its answers
    /// and through its longest calls, where it answers.
    fn alive(&self, sid: &str, turn: Arc<BossTurn>) -> tokio_util::task::AbortOnDropHandle<()> {
        let (shown, sid, since) = (self.clone(), sid.to_string(), chrono::Utc::now());
        tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
            let mut beat = tokio::time::interval(ALIVE);
            beat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                beat.tick().await;
                let thread = turn.thread();
                shown.say(&sid, ChatProgress::Alive { since, thread }).await;
            }
        }))
    }

    /// What passes the turn's progress on, as [`Self::say`] does.
    fn forward(
        &self,
        sid: &str,
    ) -> impl FnOnce(tokio::sync::mpsc::Receiver<ProgressEvent>) -> BoxFuture<'static, ()> {
        let (shown, sid) = (self.clone(), sid.to_string());
        move |rx| match shown {
            Self::Bus { nats, subject } => {
                crate::chat_worker::forward_progress(rx, nats, subject, true).boxed()
            }
            Self::Here(tx) => {
                crate::gateway::forward_local_progress(rx, tx, sid, false, None, None).boxed()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use workforce_common::session::{CompactionKind, EngineSlot};

    use super::*;
    use crate::boss::closing::tests::said_in;
    use crate::boss::store::MemoryBossStore;
    use crate::boss::BossStore;

    #[tokio::test]
    async fn a_familys_children_turn_in_its_slots_while_main_always_turns() {
        let store = MemoryBossStore::default();
        let sessions: Arc<dyn SessionStore> =
            Arc::new(workforce_common::session::InMemorySessionStore::new());
        let family = store
            .ensure(Uuid::new_v4(), &BossKey::main("desk", "kingsley"))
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
            .map(|c| claim_in(&sessions, c, 3).unwrap().expect("a slot is free"))
            .collect();
        assert!(
            claim_in(&sessions, &children[3], 3).unwrap().is_none(),
            "a fourth child waits, though the fleet claim is this process's own to take again"
        );
        assert!(
            claim_in(&sessions, &family, 3).unwrap().is_some(),
            "main takes no slot"
        );
        assert!(
            claim_in(&sessions, &children[4], 3).unwrap().is_some(),
            "another family has slots of its own"
        );
        held.pop();
        assert!(
            claim_in(&sessions, &children[3], 3).unwrap().is_some(),
            "a freed slot is taken"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn each_beat_names_the_thread_the_turn_answers_in_as_it_stands() {
        let (tx, mut rx) = tokio::sync::broadcast::channel(8);
        let turn = BossTurn::new("c:1".into(), &[said_in("thread:p-1:m1")]);
        let beats = Shown::Here(tx).alive("s1", Arc::clone(&turn));
        let first = rx.recv().await.unwrap();
        assert_eq!(first.msg_type, crate::broadcast::TURN_ALIVE);
        assert_eq!(
            first.session_id, "s1",
            "beats go to the DM, whose turn it is"
        );
        assert_eq!(first.thread.as_deref(), Some("p-1"));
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
        let mut session = Session::new("desk", "kingsley", "desk");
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
}
