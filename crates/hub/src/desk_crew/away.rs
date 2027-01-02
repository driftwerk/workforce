//! The person typing to a boss, and away from it (overseer H8).
//!
//! - **The typing hold.** Desk pings `POST /api/desk/dm/{agent}/typing`
//!   while the person types in a boss's DM. Its updates and needs-you wait
//!   for a pause, never longer than three minutes from when the typing
//!   began. Updates also wait for a reply the boss is writing in the DM,
//!   so they never land in the middle of it; needs-you don't, since the
//!   boss often asks inside that very turn.
//! - **Away.** Judged from how far the person read the DM: once the
//!   boss's posts there have gone unread `away_after_minutes`, they are
//!   away from it, however busy they are elsewhere in Desk. Desk's
//!   presence pings (`POST /api/desk/presence`) say when the DM is on
//!   screen; when they stop, the read point alone decides. `away_since` is
//!   kept in Postgres. A hub whose sessions keep no read points never
//!   counts the person away.
//! - **The catch-up.** On their return (the DM read or on screen again,
//!   or they wrote), one message covers the absence, in place of the
//!   updates it gathered: see [`workforce_desk::away`].

use std::sync::Arc;

use chrono::{DateTime, Duration, SubsecRound, Utc};
use uuid::Uuid;
use workforce_common::channels::desk::DeliveryKind;
use workforce_common::channels::DESK_CHANNEL;
use workforce_common::oversight::Oversight;
use workforce_common::session::MessageRole;
use workforce_desk::away::{self, MentionedAway, ParkedItem, Presence, Typing};
use workforce_desk::crew::Extras;
use workforce_desk::decision::{BossDecision, Handled};
use workforce_desk::model::SessionState;
use workforce_desk::open_item::{OpenItem, OpenState};
use workforce_desk::update::{
    Change, MentionedUpdate, NeedsYou, Pending, UpdateState, WaitingItem,
};
use workforce_desk::update_store::HeldCard;

use super::conversing::cards::conversation_of;
use super::{CrewHub, CHECK_IN};
use crate::boss::deliver::{Carded, Delivered};
use crate::boss::store::Conversation;
use crate::serve::AgentService;

/// What the updates' look found of a boss's DM.
pub(super) struct DmLook {
    /// The DM's session, while there is one.
    pub session: Option<String>,
    /// Since when the person is away from it, or none.
    pub away: Option<DateTime<Utc>>,
}

/// `owner`'s DM with `service`, while there is one: an error when it can't
/// be read, so what it holds is never taken as missing.
fn dm_of(
    service: &AgentService,
    owner: &str,
) -> eyre::Result<Option<workforce_common::session::Session>> {
    let sessions = service.sessions.as_ref();
    match sessions.find(DESK_CHANNEL, owner)? {
        Some(head) => sessions.get(&head.id),
        None => Ok(None),
    }
}

/// The message in `owner`'s DM with `service` posted for `request`.
pub(super) fn posted_for(
    service: &AgentService,
    owner: &str,
    request: &str,
) -> eyre::Result<Option<String>> {
    Ok(dm_of(service, owner)?.and_then(|dm| {
        dm.messages
            .iter()
            .rev()
            .find(|m| m.desk.as_ref().and_then(|d| d.request_id.as_deref()) == Some(request))
            .map(|m| m.id.clone())
    }))
}

/// What `service` answered in `owner`'s DM to the check-in whose prompt
/// carries `marker`: the settled answer its turn ended on, before any next
/// words of theirs. Desk's own posts between (a card, an update) are no
/// answer of the turn's, and a turn ending on a tool call has none.
pub(super) fn answered_after(
    service: &AgentService,
    owner: &str,
    marker: &str,
) -> eyre::Result<Option<String>> {
    Ok(dm_of(service, owner)?.and_then(|dm| {
        let asked = dm
            .messages
            .iter()
            .rposition(|m| m.role == MessageRole::User && m.content.contains(marker))?;
        dm.messages[asked + 1..]
            .iter()
            .take_while(|m| m.role != MessageRole::User)
            .filter(|m| m.desk.as_ref().is_none_or(|d| d.delivery.is_none()))
            // The hub's own word that the rerun of a turn cut off by a
            // restart failed too, which bears no mark of Desk's.
            .filter(|m| m.content != crate::slack_manager::RESUME_APOLOGY)
            .last()
            .filter(|m| {
                m.role == MessageRole::Assistant
                    && m.tool_data.is_none()
                    && !m.content.trim().is_empty()
            })
            .map(|m| m.content.clone())
    }))
}

impl CrewHub {
    /// `minutes` of the crew's minute.
    fn of_minutes(&self, minutes: f64) -> Duration {
        Duration::from_std(self.timing.minute.mul_f64(minutes)).unwrap_or_default()
    }

    fn quiet(&self) -> Duration {
        self.of_minutes(away::QUIET)
    }

    fn cap(&self) -> Duration {
        self.of_minutes(away::CAP)
    }

    /// The person typed in `boss`'s DM (any agent's: what it posts on its
    /// own, a boss's updates or what monitors saw, waits); false when there
    /// is no agent by that name here.
    pub(super) fn typing_in(&self, boss: &str) -> bool {
        if self.state.registry.get(boss).is_none() {
            return false;
        }
        let quiet = self.quiet();
        let mut typing = self.dm_typing.lock();
        let was = typing.get(boss).copied();
        typing.insert(boss.to_string(), Typing::ping(was, Utc::now(), quiet));
        true
    }

    /// When the person's typing in `boss`'s DM lets its posts go, while it
    /// holds them. A stretch past the cap holds nothing, however long it
    /// goes on: it is only forgotten when they send.
    pub(super) fn typing_release(&self, boss: &str) -> Option<DateTime<Utc>> {
        let (quiet, cap) = (self.quiet(), self.cap());
        let t = *self.dm_typing.lock().get(boss)?;
        t.holds(Utc::now(), quiet, cap)
            .then(|| t.release_at(quiet, cap))
    }

    /// The person sent `boss` a message: they aren't typing it any more,
    /// and they are here.
    pub(crate) fn dm_sent(&self, boss: &str) {
        self.dm_typing.lock().remove(boss);
        // What waits on their typing goes now.
        self.typing_done.notify_waiters();
        self.update_poke.notify_one();
    }

    /// What Desk says of the person now.
    pub(super) fn present(&self, attending: bool, dm_on_screen: Option<&str>) {
        let now = Utc::now();
        let dm = dm_on_screen.filter(|_| attending).map(str::to_string);
        if let Some(dm) = &dm {
            let fresh = self.of_minutes(away::PRESENCE_FRESH);
            let was = self.presence.lock().clone();
            self.on_screen.lock().insert(dm.clone(), now);
            // Back on screen: a catch-up may be due at once.
            if !was.is_some_and(|p| p.shows(dm, now, fresh)) {
                self.update_poke.notify_one();
            }
        }
        *self.presence.lock() = Some(Presence {
            at: now,
            attending,
            dm_on_screen: dm,
        });
    }

    /// Whether the person is away from `boss`'s DM, as last judged.
    pub(super) async fn away_now(&self, boss: &str) -> bool {
        match self.desk.store().update_state(boss, Utc::now()).await {
            Ok(state) => state.away_since.is_some(),
            Err(e) => {
                tracing::info!(error = %format!("{e:#}"), "whether the person is away couldn't be read");
                false
            }
        }
    }

    /// Waits while the person types in `boss`'s DM, at most the cap from
    /// now: until they pause, or send.
    pub(super) async fn after_typing(&self, boss: &str) {
        let until = Utc::now() + self.cap();
        loop {
            let sent = self.typing_done.notified();
            tokio::pin!(sent);
            sent.as_mut().enable();
            let Some(release) = self.typing_release(boss) else {
                return;
            };
            let at = release.min(until);
            let now = Utc::now();
            if at <= now {
                return;
            }
            let wait = (at - now).to_std().unwrap_or_default();
            tokio::select! {
                () = tokio::time::sleep(wait) => {}
                () = &mut sent => {}
            }
        }
    }

    /// Puts a needs-you card (`text`, with `extras`' buttons) in `boss`'s
    /// DM as the person's update settings let it: a conversation boss's
    /// through [`Self::card_waits`], a classic boss's held
    /// to its roundup in Postgres. While the person types to the boss it
    /// goes once they pause or send, at most three minutes from when the
    /// typing began, and only while its item (`item_id`) is still open.
    /// What became of it, unless it went nowhere.
    pub(super) async fn card(
        &self,
        boss: &str,
        item_id: Option<Uuid>,
        text: String,
        extras: Extras,
    ) -> Option<Delivered> {
        let (_, o) = self.overseer_named(boss)?;
        if self.card_muted(item_id).await {
            return self.hold_muted(boss, item_id, text, extras).await;
        }
        if !self.runs_classic(boss) {
            let carded = Carded::Posted {
                kind: DeliveryKind::Question,
                item: item_id,
                text: text.clone(),
                extras: Box::new(extras.clone()),
            };
            if let Some(waits) = self.card_waits(boss, &carded).await {
                return Some(waits);
            }
            return self.card_now(boss, item_id, text, extras).await;
        }
        let now = Utc::now();
        let c = o.updates.cadence;
        if let Some(at) = workforce_desk::update_cadence::held_until(&c, now, &self.desk.timezone())
        {
            let card = HeldCard {
                id: Uuid::new_v4(),
                boss: boss.to_string(),
                item_id,
                text,
                extras,
                post_by: at,
            };
            return match self.desk.store().card_hold(&card).await {
                Ok(()) => Some(Delivered::Held(Some(at))),
                Err(e) => {
                    tracing::warn!(error = %format!("{e:#}"), "keeping a needs-you for the person's cadence failed: it goes now");
                    self.deliver_card(
                        boss,
                        DeliveryKind::Question,
                        &card.text,
                        &card.extras,
                        None,
                        card.item_id,
                    )
                    .await
                    .then_some(Delivered::Now)
                }
            };
        }
        self.card_now(boss, item_id, text, extras).await
    }

    /// Whether `carded`, a card of the conversation boss `boss`, waits as
    /// its person's update settings say: held for their roundup or kept on
    /// the Floor, which is said. None when it goes now: their settings let
    /// it, its boss has no conversation yet, or weighing it failed.
    pub(crate) async fn card_waits(&self, boss: &str, carded: &Carded) -> Option<Delivered> {
        let (_, o) = self.overseer_named(boss)?;
        let store = self.bosses()?.store.clone();
        let c = match self.conversing_boss(boss).await {
            Ok(c) => c?.1,
            Err(e) => {
                tracing::warn!(boss, error = %format!("{e:#}"), "a boss's conversation couldn't be read to weigh its card: it goes now");
                return None;
            }
        };
        let weighed = crate::boss::deliver::deliver_card(
            store.as_ref(),
            &c,
            &o.updates.cadence,
            self.desk.timezone(),
            carded,
            || async { Ok(()) },
        )
        .await;
        match weighed {
            Ok(Delivered::Now) => None,
            Ok(d) => Some(d),
            Err(e) => {
                tracing::warn!(boss, error = %format!("{e:#}"), "a boss's card couldn't be weighed by the person's settings: it goes now");
                None
            }
        }
    }

    /// Puts a needs-you card in `boss`'s DM now, or once the person's
    /// typing to it pauses: a held one kept in Postgres, so a restart still
    /// posts it. Whether it went out, or when it will at the latest.
    pub(super) async fn card_now(
        &self,
        boss: &str,
        item_id: Option<Uuid>,
        text: String,
        extras: Extras,
    ) -> Option<Delivered> {
        if self.card_muted(item_id).await {
            return self.hold_muted(boss, item_id, text, extras).await;
        }
        let (quiet, cap) = (self.quiet(), self.cap());
        let typing = self
            .dm_typing
            .lock()
            .get(boss)
            .copied()
            .filter(|t| t.holds(Utc::now(), quiet, cap));
        let Some(typing) = typing else {
            return self
                .deliver_card(boss, DeliveryKind::Question, &text, &extras, None, item_id)
                .await
                .then_some(Delivered::Now);
        };
        let card = HeldCard {
            id: Uuid::new_v4(),
            boss: boss.to_string(),
            item_id,
            text,
            extras,
            post_by: typing.first + cap,
        };
        let kept = match self.desk.store().card_hold(&card).await {
            Ok(()) => true,
            Err(e) => {
                tracing::warn!(error = %format!("{e:#}"), "keeping a held needs-you failed: it waits in memory only");
                false
            }
        };
        let by = card.post_by;
        let crew = self.me();
        tokio::spawn(async move {
            crew.after_typing(&card.boss).await;
            crew.post_held(card, kept).await;
        });
        Some(Delivered::AfterTyping(by))
    }

    /// Posts the held `card` (kept in Postgres when `kept`) unless another
    /// look has it, it already went, or its item was settled while it
    /// waited. A kept card is forgotten only once it went out (or never
    /// will), so a failed post or a restart midway posts it later, once.
    pub(super) async fn post_held(&self, card: HeldCard, kept: bool) -> bool {
        self.post_held_as(card, kept, DeliveryKind::Question).await == Some(true)
    }

    /// [`Self::post_held`], the card a message of `kind`: whether it is in
    /// the DM now, or none when it is left to try again.
    pub(super) async fn post_held_as(
        &self,
        card: HeldCard,
        kept: bool,
        kind: DeliveryKind,
    ) -> Option<bool> {
        let store = self.desk.store();
        if kept {
            match store.card_take(card.id).await {
                Ok(true) => {}
                Ok(false) => return Some(false),
                Err(e) => {
                    // Left kept: the next look past its time posts it.
                    tracing::info!(error = %format!("{e:#}"), "taking a held needs-you failed");
                    return None;
                }
            }
        }
        let done = |posted: bool| async move {
            if kept {
                if let Err(e) = store.card_done(card.id).await {
                    tracing::info!(error = %format!("{e:#}"), "forgetting a held needs-you failed");
                }
            }
            Some(posted)
        };
        let mut hushed = false;
        if let Some(id) = card.item_id {
            match store.open_item(id).await {
                // Its session muted since: it waits until that is over.
                Ok(Some(i)) if i.state == OpenState::Open && self.item_muted(&i) => {
                    return self.keep_muted(&card).await.then_some(false);
                }
                Ok(Some(i)) if i.state == OpenState::Open => hushed = self.item_hushed(&i),
                Ok(_) => return done(false).await,
                Err(e) => {
                    tracing::info!(error = %format!("{e:#}"), "a held needs-you's item couldn't be read: it goes");
                }
            }
        }
        // Its boss gone, or no person to post to: it never will.
        let reachable = self
            .overseer_named(&card.boss)
            .is_some_and(|(service, _)| self.person(Some(&service)).is_some());
        if !reachable {
            return done(false).await;
        }
        let request = held_request(&card);
        if self.in_dm(&card.boss, &request) {
            // Posted before a restart cut it short.
            return done(true).await;
        }
        // Held by a mute, now over, it goes at once and silently: held on
        // for a roundup by their update settings, that would pop up.
        if self
            .deliver_card(
                &card.boss,
                kind,
                &card.text,
                &card.extras,
                Some(request),
                card.item_id,
            )
            .await
        {
            // Said now for the first time: said again only from here.
            if let Some(id) = card.item_id.filter(|_| hushed) {
                if let Err(e) = store.item_shown(id, Utc::now()).await {
                    tracing::warn!(item = %id, error = %format!("{e:#}"), "when a muted session's card was put to the person wasn't kept");
                }
            }
            return done(true).await;
        }
        // Left taken: tried again once its minute is past.
        None
    }

    /// Whether `boss`'s DM already has the post made for `request`.
    pub(super) fn in_dm(&self, boss: &str, request: &str) -> bool {
        let Some((service, _)) = self.overseer_named(boss) else {
            return false;
        };
        let Some(owner) = self.person(Some(&service)) else {
            return false;
        };
        posted_for(&service, &owner, request)
            .inspect_err(|e| tracing::warn!(%boss, error = %format!("{e:#}"), "the DM couldn't be read for a post already made"))
            .is_ok_and(|found| found.is_some())
    }

    /// Moves the cards the Desk store holds for `c`'s boss, a conversation
    /// boss, to `c`'s next roundup in `bosses`: those its cadence held, not
    /// those waiting only for the person's typing to pause, which go then.
    /// Each is copied before it is forgotten, so a second look, or another
    /// replica's, keeps one.
    pub(crate) async fn move_held_cards(&self, bosses: &crate::boss::Bosses, c: &Conversation) {
        let store = self.desk.store();
        let cards = match store.cards_held(&c.key.agent).await {
            Ok(cards) => cards,
            Err(e) => {
                tracing::info!(boss = %c.key.agent, error = %format!("{e:#}"), "a boss's held needs-you couldn't be read to move them to its roundup");
                return;
            }
        };
        let typing_ends = Utc::now() + self.cap();
        for card in cards.into_iter().filter(|card| card.post_by > typing_ends) {
            // Held by a mute: it goes silently when that is over, never in
            // a roundup.
            if self.card_hushed(card.item_id).await {
                continue;
            }
            let carded = Carded::Posted {
                kind: DeliveryKind::Question,
                item: card.item_id,
                text: card.text,
                extras: Box::new(card.extras),
            };
            let kept = crate::boss::deliver::keep_card(
                bosses.store.as_ref(),
                c,
                &carded,
                card.id,
                Utc::now(),
            )
            .await;
            let moved = match kept {
                Ok(()) => store.card_done(card.id).await,
                Err(e) => Err(e),
            };
            if let Err(e) = moved {
                tracing::warn!(boss = %c.key.agent, card = %card.id, error = %format!("{e:#}"), "a held needs-you wasn't moved to its boss's roundup: the next look moves it");
            }
        }
    }

    /// Posts the held cards whose time is past that no wait is left to
    /// post, as after a restart.
    pub(super) async fn post_due_cards(&self) {
        let due = match self.desk.store().cards_due(Utc::now()).await {
            Ok(due) => due,
            Err(e) => {
                tracing::info!(error = %format!("{e:#}"), "the held needs-you couldn't be read");
                return;
            }
        };
        for card in due {
            self.post_held(card, true).await;
        }
    }

    /// Puts a needs-you card, a message of `kind`, in `boss`'s DM now, and
    /// keeps its buttons.
    async fn deliver_card(
        &self,
        boss: &str,
        kind: DeliveryKind,
        text: &str,
        extras: &Extras,
        request: Option<String>,
        item: Option<Uuid>,
    ) -> bool {
        let Some((service, _)) = self.overseer_named(boss) else {
            return false;
        };
        let Some(owner) = self.person(Some(&service)) else {
            return false;
        };
        let ride = match item {
            Some(item) => self.pops_up(&service, &owner, item).await,
            None => None,
        };
        let delivery = crate::desk_surface::Delivery {
            request_id: request,
            notification: ride.as_ref().map(|r| r.shown.clone()),
            // A mute held it back: it is there to read, and Desk doesn't
            // notify them of each now that the mute is over.
            stamp: self
                .card_hushed(item)
                .await
                .then_some(crate::desk_surface::Stamp::MUTED),
            ..crate::desk_surface::Delivery::text(kind, text.to_string())
        };
        // Its buttons kept first: the person's Desk reads the card whole
        // the moment it is in the DM.
        let posted = self
            .deliver_with_extras(&service, &owner, delivery, extras)
            .await
            .inspect_err(|e| tracing::warn!(error = %e, "putting what needs the person in the boss's DM failed"))
            .ok();
        if let (Some(item), Some(posted)) = (item, &posted) {
            self.anchor(item, &posted.message_id).await;
        }
        if let Some(ride) = ride {
            crate::notices::send::rode(&service, &owner, ride, posted.as_ref()).await;
        }
        posted.is_some()
    }

    /// Looks at the updates again once the person's typing in `boss`'s DM
    /// lets them go, rather than at the next minute's look.
    pub(super) fn poke_at_release(&self, boss: &str) {
        let Some(at) = self.typing_release(boss) else {
            return;
        };
        let wait = (at - Utc::now()).to_std().unwrap_or_default();
        let crew = self.me();
        tokio::spawn(async move {
            tokio::time::sleep(wait).await;
            crew.update_poke.notify_one();
        });
    }

    /// Whether `boss`'s updates wait now: the person is typing to it, or
    /// its reply in the DM (`session`) is being written.
    pub(super) fn update_held(&self, boss: &str, session: Option<&str>) -> bool {
        self.typing_release(boss).is_some()
            || session.is_some_and(|sid| self.manager_turns.lock().contains_key(sid))
    }

    /// Whether what `agent` would post on its own in the DM (`session`)
    /// waits now, any agent's: as [`Self::update_held`], with the replies
    /// of agents that oversee nothing.
    pub(super) fn dm_held(&self, agent: &str, session: Option<&str>) -> bool {
        self.update_held(agent, session)
            || session.is_some_and(|sid| self.dm_turns.lock().contains_key(sid))
    }

    /// How far `owner` has read `service`'s DM: their read point, or when
    /// the points began if they never read it; none when the hub keeps no
    /// read points.
    fn read_point(&self, service: &AgentService, owner: &str) -> Option<DateTime<Utc>> {
        #[cfg(test)]
        if let Some(at) = self.test_reads.lock().get(service.agent_id.as_str()) {
            return Some(*at);
        }
        match service.sessions.desk_read(owner, DESK_CHANNEL) {
            Ok(Some(r)) => Some(r.at),
            Ok(None) => service.sessions.desk_read_floor(owner).ok().flatten(),
            Err(e) => {
                tracing::info!(error = %e, "the DM's read point couldn't be read");
                None
            }
        }
    }

    /// `service`'s DM with `owner` as the updates see it now: its session,
    /// and whether the person is away from it.
    pub(super) fn dm_look(&self, service: &AgentService, owner: &str, o: &Oversight) -> DmLook {
        let boss = service.agent_id.as_str();
        let now = Utc::now();
        let Some(dm) = service.sessions.find(DESK_CHANNEL, owner).ok().flatten() else {
            return DmLook {
                session: None,
                away: None,
            };
        };
        let session = Some(dm.id.to_string());
        let Some(read) = self.read_point(service, owner) else {
            return DmLook {
                session,
                away: None,
            };
        };
        // What they wrote there they saw; a check-in's prompt is not theirs.
        let wrote = dm
            .messages
            .iter()
            .filter(|m| m.role == MessageRole::User && !m.content.starts_with(CHECK_IN))
            .map(|m| m.timestamp)
            .max();
        let screen = self.on_screen.lock().get(boss).copied();
        let seen = [Some(read), wrote, screen]
            .into_iter()
            .flatten()
            .max()
            .unwrap_or(read);
        let fresh = self.of_minutes(away::PRESENCE_FRESH);
        let on = self
            .presence
            .lock()
            .as_ref()
            .is_some_and(|p| p.shows(boss, now, fresh));
        let posts: Vec<DateTime<Utc>> = dm
            .messages
            .iter()
            .filter(|m| m.role == MessageRole::Assistant)
            .map(|m| m.timestamp)
            .collect();
        let after = self.of_minutes(f64::from(o.updates.away_after_minutes));
        DmLook {
            session,
            away: away::away_since(&posts, seen, on, now, after),
        }
    }

    /// The person is back after an absence since `since`: one catch-up,
    /// in place of the updates it gathered, then updates go on. Nothing to
    /// say is no message; the absence is over either way.
    pub(super) async fn catch_up(
        &self,
        service: &Arc<AgentService>,
        owner: &str,
        o: &Oversight,
        state: &UpdateState,
        since: DateTime<Utc>,
    ) -> eyre::Result<()> {
        let boss = service.agent_id.as_str();
        let now = Utc::now();
        let store = self.desk.store();
        // All since the last post they read: the one that began the absence
        // went unread too.
        let read_post = conversation_of(service.sessions.as_ref(), DESK_CHANNEL, owner)
            .and_then(|dm| {
                dm.messages
                    .iter()
                    .filter(|m| {
                        m.role == MessageRole::Assistant && m.timestamp.trunc_subsecs(6) < since
                    })
                    .map(|m| m.timestamp)
                    .max()
            })
            // No earlier post (a new DM, or one that rolled over): from
            // when the boss began, but never more than a day before the
            // absence.
            .unwrap_or_else(|| state.since.max(since - Duration::hours(24)));
        let b = self.batch(service, o, state, now, Some(read_post)).await;
        // Written as any update is, before what waits is read: each stall
        // owned, and what it gave the person listed with the rest.
        let written = match b.sessions.is_empty() {
            true => None,
            false => Some(self.written(boss, owner, o, &b, now).await.0),
        };
        let open = store.items_not_closed(Some(boss)).await.unwrap_or_default();
        let asks = |i: &&OpenItem| i.waits_on_answer();
        let gap = self.answer_gap(o);
        // What a mute still holds comes with its own card.
        let held = self.held_by_mute(&open).await;
        let waiting: Vec<&OpenItem> = open
            .iter()
            .filter(asks)
            .filter(|i| i.state == OpenState::Open && !self.item_muted(i))
            .filter(|i| !held.contains(&i.id))
            .filter(|i| {
                i.session
                    .is_none_or(|s| !self.person_in_for(s, i.opened_at, gap))
            })
            .collect();
        // What came of sessions while they were muted brings no catch-up of
        // its own: listed when something else does.
        let loud = |i: &OpenItem| !self.item_quiet(i);
        let waits = waiting.iter().copied().any(loud)
            || open
                .iter()
                .filter(asks)
                .any(|i| i.state == OpenState::Parked && loud(i));
        let parked: Vec<ParkedItem> = open
            .iter()
            .filter(asks)
            .filter(|i| i.state == OpenState::Parked && !self.item_muted(i))
            .map(|i| ParkedItem {
                item_id: i.id.to_string(),
                text: i.text.clone(),
            })
            .collect();
        if b.sessions.is_empty() && b.decisions.is_empty() && b.kept.is_empty() && !waits {
            store.update_back(boss, since).await?;
            if b.change == Change::None && state.gather_since.is_some() {
                store.update_regather(boss, &b.told).await?;
            } else {
                self.keep_quieted(boss, state, &b).await?;
            }
            return Ok(());
        }
        let written = match written {
            Some(w) => w,
            None => self.written(boss, owner, o, &b, now).await.0,
        };
        let (sessions, decisions) = (written.sessions, written.decisions);
        let full = self.level_now(boss, o).0 == workforce_common::oversight::Level::Full;
        let finished: Vec<(String, String)> = b
            .sessions
            .iter()
            .filter(|s| {
                self.desk
                    .view(s.id)
                    .is_ok_and(|v| matches!(v.state, SessionState::Done))
            })
            .map(|s| (s.id.to_string(), s.name.clone()))
            .collect();
        let names: Vec<&str> = finished.iter().map(|(_, n)| n.as_str()).collect();
        let tz = self.desk.timezone();
        let decided: Vec<String> = b.decisions.iter().map(|d| timed(d, tz)).collect();
        let footer = match self.desk.cheap_today().await {
            Ok(today) => workforce_desk::update::footer(&today),
            Err(_) => None,
        };
        let u = MentionedUpdate {
            sessions,
            decisions,
            kept: b.kept.clone(),
            waiting: waiting
                .iter()
                .map(|i| WaitingItem::of(i, now, full))
                .collect(),
            needs_you: waiting.iter().map(|i| NeedsYou::of(i, now, full)).collect(),
            footer,
            ..Default::default()
        };
        let a = MentionedAway {
            since,
            until: now,
            headline: away::headline(waiting.len(), &names),
            finished: finished.into_iter().map(|(id, _)| id).collect(),
            handled: away::handled_line(&Handled::of(&b.decisions)),
            parked,
        };
        let text = away::render(&a, &u, &decided);
        let p = Pending {
            id: Uuid::new_v4(),
            text,
            update: u,
            told: b.told.clone(),
            // Each open ask is said again; none parks for it.
            restated: waiting.iter().map(|i| (i.id, false)).collect(),
            cutoff: Some(now),
            handed: false,
            sent: None,
            away: Some(a),
        };
        store.update_pend(boss, &p).await?;
        self.send(service, owner, state, p).await
    }
}

/// A decision as the catch-up lists it: its time, then the row's own
/// words.
fn timed(d: &BossDecision, tz: chrono_tz::Tz) -> String {
    let at = d.at.with_timezone(&tz).format("%H:%M");
    format!("{at} {}", d.said())
}

/// What the post of the held `card` is kept under in the DM: a plan's card
/// by the revision it shows, as however else it is posted; any other by
/// its own id.
fn held_request(card: &HeldCard) -> String {
    card.extras.plan.as_ref().map_or_else(
        || card.id.to_string(),
        |p| super::plan::plan_request(p.id, p.revision),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use workforce_desk::crew::MentionedPlan;

    /// A held plan card is looked for in the DM under the key its post
    /// is kept under, so a restart midway never posts it twice.
    #[test]
    fn a_held_plan_card_is_kept_under_its_plan_and_revision() {
        let plan = Uuid::new_v4();
        let card = |extras| HeldCard {
            id: Uuid::new_v4(),
            boss: "desk".into(),
            item_id: None,
            text: "A plan to review".into(),
            extras,
            post_by: Utc::now(),
        };
        let planned = card(Extras {
            plan: Some(MentionedPlan {
                id: plan,
                revision: 3,
            }),
            ..Extras::default()
        });
        assert_eq!(
            held_request(&planned),
            super::super::plan::plan_request(plan, 3)
        );
        let other = card(Extras::default());
        assert_eq!(held_request(&other), other.id.to_string());
    }
}
