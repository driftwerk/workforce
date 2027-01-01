//! The turns of a group's boss conversation for a Desk elsewhere, on
//! whichever replica takes them: its session is the group's boss
//! conversation, nobody is there as it runs, and what it says to the person
//! is posted where their Desk shows that conversation.

use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use chrono_tz::Tz;
use eyre::{eyre, Result};
use serde_json::Value;
use uuid::Uuid;
use workforce_common::oversight::{Cadence, Wake, COMPACT_PERCENT};
use workforce_common::session::Session;
use workforce_common::work_use::Work;
use workforce_core::origin::MessageOrigin;
use workforce_desk::update::MentionedUpdate;
use workforce_desk::update_write::SessionLink;

use crate::boss::closing::BossTurn;
use crate::boss::deliver::{Carded, Word};
use crate::boss::hands::{self, Seat, Turns};
use crate::boss::limit::Round;
use crate::boss::roundup::Beside;
use crate::boss::runner::{Ended, Hands};
use crate::boss::store::{Conversation, Notice, PauseWhy};
use crate::boss::{conversation, Bosses};
use crate::boss_links::conversation::{group_name, BossConversation};
use crate::desk_crew::conversing::cards::has_row;
use crate::gateway::GatewayState;
use crate::serve::AgentService;

/// How long a turn waits for the conversation's session to be free of
/// another.
const FREE_WITHIN: Duration = Duration::from_secs(10 * 60);
/// How often every group's conversation is readied as its boss runs now: a
/// turn is never run for a boss that no longer converses whatever this
/// says, so it only keeps the books.
const READY_EVERY: Duration = Duration::from_secs(5 * 60);

pub(crate) struct RemoteHands {
    state: Weak<GatewayState>,
    bosses: Bosses,
    turns: Turns,
    readied: parking_lot::Mutex<Option<Instant>>,
}

impl RemoteHands {
    pub(crate) fn new(state: &Arc<GatewayState>, bosses: Bosses) -> Self {
        Self {
            state: Arc::downgrade(state),
            turns: Turns::new(bosses.clone()),
            bosses,
            readied: parking_lot::Mutex::default(),
        }
    }

    /// `c`'s boss and session, when `c` is a group's boss conversation of
    /// its boss and person, over its own group.
    fn boss(&self, c: &Conversation) -> Option<(Arc<GatewayState>, Arc<AgentService>, Session)> {
        let state = self.state.upgrade()?;
        let service = state.registry.get(&c.key.agent)?;
        let session = service.sessions.get(&c.id.to_string()).ok().flatten()?;
        BossConversation::of(&session, &c.key.agent, &c.key.person)
            .filter(|b| b.group_key == c.key.scope)?;
        Some((state, service, session))
    }

    /// When `c`'s boss speaks up, as its config says now.
    fn wake(&self, c: &Conversation) -> Option<Wake> {
        let (state, service, _) = self.boss(c)?;
        Some(state.uplinks.oversight.of(&service).wake)
    }

    fn session(&self, c: &Conversation) -> Result<(Arc<AgentService>, Session)> {
        self.boss(c)
            .map(|(_, service, session)| (service, session))
            .ok_or_else(|| eyre!("the group's boss conversation {} is gone", c.id))
    }

    /// Readies or hands back `c`, a group's main boss conversation here,
    /// its children with it, as its boss's config says it runs now, the
    /// threads an earlier build made of its DM retired. Only that config
    /// hands it back: whatever else keeps its turns from running now (a link
    /// lapsed, the person's record unread) leaves what waits for it as it
    /// is.
    async fn ready_one(
        &self,
        state: &GatewayState,
        c: &Conversation,
        service: &AgentService,
    ) -> Result<()> {
        let store = self.bosses.store.as_ref();
        let config_paused = c.pause.as_ref().is_some_and(|p| p.why == PauseWhy::Config);
        if !super::converses(state, service) {
            if !config_paused {
                conversation::switched_off_elsewhere(&self.bosses, c, false).await?;
            }
            return Ok(());
        }
        hands::keep_transcripts(service, &self.bosses, chrono_tz::UTC);
        if c.imported_at.is_none() {
            store.mark_imported(c.id).await?;
        }
        for c in std::iter::once(c.clone()).chain(store.children(c.id, false).await?) {
            if c.pause.as_ref().is_some_and(|p| p.why == PauseWhy::Config) {
                store.resume(c.id, &[PauseWhy::Config]).await?;
                self.bosses.bus.kick(c.id).await;
            }
        }
        hands::retire(&self.bosses, service, c.id).await;
        Ok(())
    }
}

#[async_trait]
impl Hands for RemoteHands {
    async fn ready(&self) {
        {
            let mut readied = self.readied.lock();
            if readied.is_some_and(|at| at.elapsed() < READY_EVERY) {
                return;
            }
            *readied = Some(Instant::now());
        }
        let store = self.bosses.store.as_ref();
        let people = match store.people().await {
            Ok(people) => people,
            Err(e) => {
                tracing::warn!(error = %format!("{e:#}"), "the groups' boss conversations couldn't be read");
                return;
            }
        };
        for (person, _) in people {
            let theirs = match store.of_person(&person).await {
                Ok(theirs) => theirs,
                Err(e) => {
                    tracing::warn!(error = %format!("{e:#}"), "a person's boss conversations couldn't be read");
                    continue;
                }
            };
            for c in theirs
                .iter()
                .filter(|c| c.child.is_none() && !conversation::set_aside(c))
            {
                let Some((state, service, _)) = self.boss(c) else {
                    continue;
                };
                if let Err(e) = self.ready_one(&state, c, &service).await {
                    tracing::warn!(conversation = %c.id, error = %format!("{e:#}"), "a group's boss conversation couldn't be readied");
                }
            }
        }
    }

    async fn look(&self) {}

    /// Its boss runs as one conversation, and still bosses the group for
    /// its person, with a live link of theirs.
    fn conversing(&self, c: &Conversation) -> bool {
        self.boss(c)
            .is_some_and(|(state, service, _)| super::conversing(&state, &service, c))
    }

    fn claim(&self, c: &Conversation, slots: u32) -> Result<Option<Box<dyn Send + Sync>>> {
        hands::claim(&self.bosses, &self.session(c)?.0, c, slots)
    }

    async fn context(&self, c: &Conversation) -> Result<Value> {
        Ok(hands::context_mark(&self.session(c)?.1))
    }

    async fn kept_context(&self, c: &Conversation) -> Result<Option<Value>> {
        Ok(hands::kept_context(&self.session(c)?.1))
    }

    async fn keep_context(&self, c: &Conversation, mark: &Value) -> Result<()> {
        hands::keep_context(&self.session(c)?.0, c, mark)
    }

    async fn before_round(&self, c: &Conversation) -> Result<Round> {
        Ok(match self.boss(c) {
            Some((_, service, _)) => Round::Run(Work::coordination(
                &c.key.agent,
                &c.key.person,
                &crate::desk_crew::name_of(&service),
            )),
            None => Round::Held,
        })
    }

    async fn lifted(&self) -> Vec<Uuid> {
        Vec::new()
    }

    /// No phone speaks to a boss through its link: one that did would be
    /// held to nothing here.
    async fn limited(&self, phones: HashSet<Uuid>) -> HashSet<Uuid> {
        phones
    }

    async fn show(&self, c: &Conversation, given: &[Notice]) -> Result<()> {
        crate::boss::dm::show(self.session(c)?.0.sessions.as_ref(), c.id, given)
    }

    fn came_from(&self, c: &Conversation, given: &[Notice]) -> Vec<MessageOrigin> {
        self.session(c)
            .map(|(service, _)| crate::boss::person::came_from(service.sessions.as_ref(), c, given))
            .unwrap_or_default()
    }

    async fn watch(&self, _: &Conversation) -> Result<Option<Conversation>> {
        Ok(None)
    }

    async fn run(&self, c: &Conversation, input: &str, turn: &Arc<BossTurn>, work: Work) -> Ended {
        let Some((state, service, session)) = self.boss(c) else {
            return Ended::Failed(format!("the group's boss conversation {} is gone", c.id));
        };
        let seat = Seat {
            channel: session.channel.clone(),
            desk: None,
            told: |c, _| crate::boss::remote::target(c),
            system: super::system(&group_name(&session)),
            trust: None,
            origin: Some(crate::boss_links::wake::ORIGIN),
            broadcast: state.broadcast_tx.clone(),
            free_within: FREE_WITHIN,
            front_soft: None,
            crew: None,
            teller: crate::boss::reply::Teller::Remote(Arc::downgrade(&state)),
        };
        self.turns.run(&service, c, input, turn, work, seat).await
    }

    async fn follow_up(&self, c: &Conversation, text: String, external_id: String) -> bool {
        match self.session(c) {
            Ok((service, _)) => self.turns.follow_up(&service, c, text, external_id).await,
            Err(_) => false,
        }
    }

    async fn say(&self, c: &Conversation, word: Word) {
        let Some((state, service, _)) = self.boss(c) else {
            return;
        };
        if let Err(e) = super::told(
            &state,
            self.bosses.store.as_ref(),
            &service,
            c,
            (&word, false),
            None,
            None,
        )
        .await
        {
            tracing::warn!(conversation = %c.id, error = %format!("{e:#}"), "the boss's word to the person couldn't be posted");
        }
    }

    async fn say_once(&self, c: &Conversation, word: &Word) -> Result<()> {
        let (state, service, _) = self
            .boss(c)
            .ok_or_else(|| eyre!("the boss {} is gone", c.key.agent))?;
        super::told_once(&state, self.bosses.store.as_ref(), &service, c, word).await
    }

    async fn compact(&self, c: &Conversation) {
        let percent = self.wake(c).map_or(COMPACT_PERCENT, |w| w.compact_percent);
        hands::compact(self.session(c), c, percent).await;
    }

    fn settle(&self, c: &Conversation) -> Duration {
        self.wake(c).map_or(Duration::ZERO, |w| {
            Duration::from_secs(w.settle_seconds.into())
        })
    }

    fn updates(&self, c: &Conversation) -> Option<(Cadence, Tz)> {
        let (state, service, _) = self.boss(c)?;
        super::conversing(&state, &service, c).then(|| {
            (
                state.uplinks.oversight.of(&service).updates.cadence,
                service.config.user_timezone(),
            )
        })
    }

    /// The sessions of a Desk elsewhere, and their mutes, are that Desk's:
    /// none is known here.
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
        c: &Conversation,
        row: Uuid,
        text: &str,
        _: &MentionedUpdate,
        _: &[Uuid],
    ) -> Result<()> {
        let (service, _) = self.session(c)?;
        let target = super::target(c);
        if has_row(
            service.sessions.as_ref(),
            &target.channel,
            &c.key.person,
            row,
        )? {
            return Ok(());
        }
        crate::desk_surface::deliver_as(
            &service,
            &c.key.person,
            &target,
            crate::boss::roundup::delivery(text),
            row.to_string(),
        )
        .await?;
        Ok(())
    }

    async fn post_card(&self, c: &Conversation, card: &Carded, _: Uuid) -> Result<()> {
        let (service, _) = self.session(c)?;
        match card {
            Carded::Card { card } => super::card(&service, c, card.clone()).await,
            Carded::Posted { .. } => Err(eyre!(
                "a served boss's held card is a DM message, which only a boss here makes"
            )),
        }
    }

    async fn beside(&self, _: &Conversation, _: DateTime<Utc>) -> Result<Beside> {
        Ok(Beside::default())
    }

    async fn still_needs(&self, _: &Conversation, _: &str) -> bool {
        true
    }

    async fn at_work(&self, _: Vec<String>) -> Option<bool> {
        None
    }

    /// No line of a Desk elsewhere is read here.
    async fn went_in(&self, _: Vec<Uuid>) -> crate::boss::work::waits::WentIn {
        BTreeMap::new()
    }

    /// A group's conversation for a Desk elsewhere keeps no Watch or
    /// helpers of its own here: nothing to keep up after its turns.
    async fn keep_up(&self, _: &Conversation) {}

    async fn stop_turns(&self, children: &[Conversation]) {
        let service = children
            .first()
            .zip(self.state.upgrade())
            .and_then(|(c, state)| state.registry.get(&c.key.agent));
        hands::stopped_turns(service.as_deref(), children).await;
    }

    fn timezone(&self) -> Tz {
        chrono_tz::UTC
    }
}
