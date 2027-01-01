//! The person's Needs you list (DW-972): the open items that wait on them,
//! each popped up once its card is in its boss's DM, its channel the thread
//! on that card, answered, snoozed, dismissed, left to Desk, done or taken
//! back from Desk's form. Every popup of an item is settled once the item
//! no longer waits on them, however it closed ([`CrewHub::settle_alerts`]).

use std::collections::HashSet;

use chrono::{DateTime, Utc};
use futures::StreamExt;
use uuid::Uuid;
use workforce_common::oversight::Route;
use workforce_core::desk::Importance;
use workforce_desk::crew::{ItemRefused, NeedsAct};
use workforce_desk::needs_you::approvals::{decided_only, DECIDED_ONLY};
use workforce_desk::needs_you::{
    choices_of, listed, loudness_of, needs_item, sessions_own, snoozed_till, NeedsItem, NeedsState,
    KEPT_SETTLED,
};
use workforce_desk::open_item::{ClosedBy, OpenItem, OpenState, DELEGATED_WHY};
use workforce_desk::phone::{speaker, speaking};

use super::CrewHub;
use crate::notices::send::{ride, send, NeedsRef, Reach, Ride, Sending};
use crate::notices::{Action, BODY_MAX, TITLE_MAX};
use crate::serve::AgentService;

/// Where a popup settled because its item no longer waits was acted on.
const SETTLED_ON: &str = "Desk";

/// The key that makes an item's popup one, however often it is sent.
pub(super) fn popup_key(item: Uuid) -> String {
    format!("needs:{item}")
}

/// What an item's popup says under its title: what it holds up, else why
/// it needs the person, else who it is from.
pub(super) fn popup_body(n: &NeedsItem) -> String {
    n.holding_up
        .as_deref()
        .or(n.why.as_deref())
        .or(n.source.as_deref())
        .unwrap_or_default()
        .chars()
        .take(BODY_MAX)
        .collect()
}

/// Whether `state` is the person's answer, theirs or left to Desk.
fn answered(state: NeedsState) -> bool {
    matches!(state, NeedsState::Answered | NeedsState::Delegated)
}

impl CrewHub {
    /// `item` as the person's Needs you list shows it at `now`: nothing
    /// suggested at Act fully, and no Undo of an answer a boss that can't
    /// be told otherwise already has.
    pub(super) fn needs_shown(&self, item: &OpenItem, now: DateTime<Utc>) -> Option<NeedsItem> {
        needs_item(item, self.acts_fully(&item.boss), now).map(|n| NeedsItem {
            revision: self.with_waiting(&n),
            undo: n.undo && !(answered(n.state) && self.runs_classic(&item.boss)),
            ..n
        })
    }

    /// The popup item `item`'s card in `service`'s DM with `owner` carries:
    /// its first card's, while it waits on them in their Needs you list,
    /// once however many replicas post it.
    pub(super) async fn pops_up(
        &self,
        service: &AgentService,
        owner: &str,
        item: Uuid,
    ) -> Option<Ride> {
        let store = crate::notices::installed()?;
        let i = self
            .desk
            .store()
            .open_item(item)
            .await
            .inspect_err(|e| tracing::warn!(item = %item, error = %format!("{e:#}"), "an item's card couldn't be read for its popup: it is in their list"))
            .ok()
            .flatten()
            .filter(|i| i.anchor.is_none())?;
        let sending = self.opening(&i).await?;
        ride(store, service, owner, sending, Utc::now())
            .await
            .inspect_err(|e| tracing::warn!(item = %item, error = %format!("{e:#}"), "an item of the person's Needs you didn't pop up: it is in their list"))
            .ok()
            .flatten()
    }

    /// Sends `item`'s opening popup from `service` to `owner` on its own,
    /// for a card already in the DM: once however many replicas send it.
    pub(super) async fn send_opening(&self, service: &AgentService, owner: &str, item: &OpenItem) {
        let (Some(store), Some(sending)) = (crate::notices::installed(), self.opening(item).await)
        else {
            return;
        };
        let reach = Reach {
            service,
            voice: None,
        };
        if let Err(e) = send(store.as_ref(), reach, owner, sending, Utc::now()).await {
            tracing::warn!(item = %item.id, error = %format!("{e:#}"), "an item of the person's Needs you didn't pop up: it is in their list");
        }
    }

    /// `item`'s opening popup, while it waits on the person in their list
    /// and its source pops up right away.
    /// None of one that came while its session was muted.
    async fn opening(&self, i: &OpenItem) -> Option<Sending> {
        if self.item_hushed(i) {
            return None;
        }
        let n = self
            .needs_shown(i, Utc::now())
            .filter(|n| n.state == NeedsState::Open)?;
        if loudness_of(&self.needs_sources_now().await, &i.dedupe_key) != Route::RightAway {
            return None;
        }
        Some(Sending {
            title: n.title.chars().take(TITLE_MAX).collect(),
            body: popup_body(&n),
            open: None,
            importance: match n.blocking {
                true => Importance::Important,
                false => Importance::Normal,
            },
            key: Some(popup_key(n.id)),
            exempt: true,
            item: Some(NeedsRef {
                id: n.id,
                kind: n.kind,
            }),
        })
    }

    /// Item `item`'s card was posted as `message`: its first is the anchor
    /// its channel is the thread on.
    pub(super) async fn anchor(&self, item: Uuid, message: &str) {
        if let Err(e) = self.desk.store().item_anchor(item, message).await {
            tracing::warn!(item = %item, error = %format!("{e:#}"), "keeping where an item's card is failed: its channel waits for its next card");
        }
    }

    /// Settles every popup of an item that no longer waits on the person
    /// (closed or snoozed, or its session muted), on every computer: how
    /// many it settled.
    /// First-wins in the ledger, so replicas settling at once settle each
    /// once.
    pub(crate) async fn settle_alerts(&self) -> usize {
        let (Some(notices), Some(owner)) = (crate::notices::installed(), self.person(None)) else {
            return 0;
        };
        let open = match notices.open_items(&owner).await {
            Ok(open) if !open.is_empty() => open,
            Ok(_) => return 0,
            Err(e) => {
                tracing::warn!(error = %format!("{e:#}"), "the person's Needs you popups couldn't be read to settle them");
                return 0;
            }
        };
        let ids: Vec<Uuid> = open
            .iter()
            .map(|(_, item)| *item)
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        let items = match self.desk.store().open_items_of(&ids).await {
            Ok(items) => items,
            Err(e) => {
                tracing::warn!(error = %format!("{e:#}"), "the items of the person's popups couldn't be read to settle them");
                return 0;
            }
        };
        let now = Utc::now();
        let waits_not: HashSet<Uuid> = items
            .iter()
            .filter(|i| {
                i.state == OpenState::Closed
                    || i.snoozed_until.is_some_and(|t| t > now)
                    || self.item_muted(i)
            })
            .map(|i| i.id)
            .collect();
        Self::dismiss_popups(
            notices.as_ref(),
            &owner,
            open.into_iter()
                .filter(|(_, i)| waits_not.contains(i))
                .map(|(notice, _)| notice),
        )
        .await
    }

    /// Acts on each of `owner`'s popups `notices` as dismissed on Desk,
    /// first-wins, and tells every Desk of theirs once if any moved: how
    /// many moved.
    pub(super) async fn dismiss_popups(
        store: &dyn crate::notices::NoticeStore,
        owner: &str,
        notices: impl Iterator<Item = Uuid>,
    ) -> usize {
        let now = Utc::now();
        let settled = futures::stream::iter(notices)
            .filter_map(|notice| async move {
                store
                    .act(owner, notice, Action::Dismissed, Some(SETTLED_ON), now)
                    .await
                    .inspect_err(|e| tracing::warn!(notice = %notice, error = %format!("{e:#}"), "a popup of an item that no longer waits wasn't settled"))
                    .ok()
                    .flatten()
                    .filter(|(_, moved)| *moved)
            })
            .count()
            .await;
        if settled > 0 {
            crate::notices::changed(owner).await;
        }
        settled
    }

    /// The person settled one of their items: its popups are settled, and
    /// every Desk of theirs reads their list again.
    pub(crate) async fn needs_moved(&self) {
        if self.settle_alerts().await > 0 {
            return;
        }
        if let Some(owner) = self.person(None) {
            crate::notices::changed(&owner).await;
        }
    }

    /// The person's Needs you list, in the order it is shown: what is about
    /// a session they muted is left out until that is over.
    pub(crate) async fn needs_listed(&self) -> Result<Vec<NeedsItem>, String> {
        let now = Utc::now();
        let items = self
            .desk
            .store()
            .needs_listed(now - KEPT_SETTLED)
            .await
            .map_err(Self::item_err)?;
        Ok(listed(
            items
                .iter()
                .filter(|i| i.state == OpenState::Closed || !self.item_muted(i))
                .filter_map(|i| self.needs_shown(i, now))
                .collect(),
        ))
    }

    /// The person does `act` with item `id` of their Needs you list: every
    /// popup of it settled, every Desk told, and the item as it is now.
    /// Refused when it waits on them reworded since revision `seen`, and when
    /// a phone answers it, or leaves it to Desk, without saying what it read.
    pub(crate) async fn needs_act(
        &self,
        id: Uuid,
        act: NeedsAct,
        seen: Option<&str>,
    ) -> Result<NeedsItem, ItemRefused> {
        let store = self.desk.store();
        let read = |id| async move {
            store
                .open_item(id)
                .await
                .map_err(|e| ItemRefused::Cant(Self::item_err(e)))?
                .filter(|i| i.needs.is_some())
                .ok_or(ItemRefused::NotFound)
        };
        let item = read(id).await?;
        let now = Utc::now();
        let reworded = |seen: &str| {
            self.needs_shown(&item, now)
                .is_some_and(|shown| shown.revision != seen)
        };
        let unsaid = seen.is_none()
            && speaker().is_some()
            && matches!(act, NeedsAct::Answer(_) | NeedsAct::Delegate);
        if item.state != OpenState::Closed && (unsaid || seen.is_some_and(reworded)) {
            return Err(ItemRefused::Reworded);
        }
        let kept = |r: eyre::Result<Option<OpenItem>>| {
            r.map_err(|e| ItemRefused::Cant(Self::item_err(e)))?
                .map(drop)
                .ok_or(ItemRefused::Closed)
        };
        match act {
            NeedsAct::Answer(answer) => {
                let said = format!("{}{answer}", workforce_desk::goal::YOU_ANSWERED);
                self.answer_needs(&item, &answer, &said, seen).await?
            }
            NeedsAct::Snooze(s) => kept(
                store
                    .item_snooze(id, Some(snoozed_till(s, now, &self.desk.timezone())))
                    .await,
            )?,
            NeedsAct::Wake => kept(store.item_snooze(id, None).await)?,
            NeedsAct::Dismiss => self.drop_item(id).await.map(drop)?,
            NeedsAct::Done => self.done_item(id).await.map(drop)?,
            NeedsAct::Delegate => self.delegate(&item).await?,
            NeedsAct::Undo => self.undo_needs(&item).await?,
        }
        self.show_asks().await;
        self.needs_moved().await;
        let now = read(id).await?;
        self.needs_shown(&now, Utc::now())
            .ok_or(ItemRefused::NotFound)
    }

    /// The person answers `item` with `answer`, which its result says
    /// as `said`; read at revision `seen`, when that is said.
    async fn answer_needs(
        &self,
        item: &OpenItem,
        answer: &str,
        said: &str,
        seen: Option<&str>,
    ) -> Result<(), ItemRefused> {
        self.answer_item_read(item.id, answer, seen).await?;
        if decided_only(&item.dedupe_key) {
            return Ok(());
        }
        let store = self.desk.store();
        let closed = store
            .open_item(item.id)
            .await
            .map_err(|e| ItemRefused::Cant(Self::item_err(e)))?;
        let Some(was) = closed
            .filter(|c| c.state == OpenState::Closed && c.closed_by == Some(ClosedBy::Person))
            .and_then(|c| c.closed_why)
            .filter(|was| was != said)
        else {
            return Ok(());
        };
        store
            .item_answer_reworded(item.id, &was, said)
            .await
            .map_err(|e| ItemRefused::Cant(Self::item_err(e)))
            .map(drop)
    }

    /// "You decide, Desk": the person hands `item` over. With a suggestion
    /// it is their answer with it; with none its boss is told to decide it
    /// and tell them. Either way it is the person's decision, never the
    /// boss's own.
    async fn delegate(&self, item: &OpenItem) -> Result<(), ItemRefused> {
        if decided_only(&item.dedupe_key) {
            return Err(ItemRefused::Cant(DECIDED_ONLY.into()));
        }
        let suggested = choices_of(item, self.acts_fully(&item.boss))
            .into_iter()
            .find(|c| c.suggested);
        if let Some(choice) = suggested {
            let said = format!("{DELEGATED_WHY}: it went with “{}”.", choice.label);
            return self.answer_needs(item, &choice.label, &said, None).await;
        }
        if self.runs_classic(&item.boss) {
            return Err(ItemRefused::Cant(
                "Desk has no suggestion for this one: pick an answer, or say what you want.".into(),
            ));
        }
        let closed = self
            .desk
            .store()
            .item_close(
                item.id,
                ClosedBy::Person,
                &format!("{DELEGATED_WHY}: Desk decides it."),
            )
            .await
            .map_err(|e| ItemRefused::Cant(Self::item_err(e)))?
            .ok_or(ItemRefused::Closed)?;
        let said = format!(
            "The person left this to you to decide: {}. Decide it, carry it out (for a session's question, answer it with crew.send reply_to), and tell them what you chose.",
            crate::boss::notices::quoted_item(&closed, &closed.headline(), "their item")
        );
        let how = format!(
            "delegated:{}",
            closed.closed_at.unwrap_or_default().timestamp_millis()
        );
        self.closed_noticed(&closed, &how, said).await
    }

    /// Takes back how the person settled `item`: it waits on them again,
    /// and a boss that runs as one conversation is told not to act on
    /// what they did. Reopened first, so of two at once only one tells it;
    /// when it can't be told, `item` is closed again as it was.
    async fn undo_needs(&self, item: &OpenItem) -> Result<(), ItemRefused> {
        let store = self.desk.store();
        let n = self
            .needs_shown(item, Utc::now())
            .ok_or(ItemRefused::NotFound)?;
        if n.state == NeedsState::Snoozed {
            return store
                .item_snooze(item.id, None)
                .await
                .map_err(|e| ItemRefused::Cant(Self::item_err(e)))
                .map(drop);
        }
        if !n.undo {
            return Err(ItemRefused::Cant(
                match n.state {
                    _ if decided_only(&item.dedupe_key) => {
                        "A decision can't be taken back here: the request, or the plan, has your answer."
                    }
                    NeedsState::Dismissed if sessions_own(item) => {
                        "You set the session's question aside: tell it in its chat if you want to answer after all."
                    }
                    s if answered(s) && sessions_own(item) => {
                        "The session already has your answer: tell it in its chat if you've changed your mind."
                    }
                    s if answered(s) => {
                        "Desk already has your answer: tell it in your DM if you've changed your mind."
                    }
                    _ => "There is nothing to take back.",
                }
                .into(),
            ));
        }
        if !store
            .item_reopen(item.id)
            .await
            .map_err(|e| ItemRefused::Cant(Self::item_err(e)))?
        {
            return Err(ItemRefused::Cant(
                "It was asked again meanwhile: answer the newer one.".into(),
            ));
        }
        if self.runs_classic(&item.boss) {
            return Ok(());
        }
        let said = format!(
            "The person took back what they did with {}: it waits on them again. Don't act on their earlier answer.",
            crate::boss::notices::quoted_item(item, &item.headline(), "their item")
        );
        let how = format!(
            "item:{}:undone:{}",
            item.id,
            item.closed_at.unwrap_or_default().timestamp_millis()
        );
        // Desk's own words, not a phone's.
        let told = speaking(
            None,
            self.notice_conversing(
                &item.boss,
                Some(item.id),
                item.session.map(|s| format!("session:{s}")),
                how,
                said,
            ),
        )
        .await;
        if told.is_ok() {
            return Ok(());
        }
        let (by, why) = (
            item.closed_by.unwrap_or(ClosedBy::Person),
            item.closed_why.as_deref().unwrap_or_default(),
        );
        // Closed when it was: the notice of their answer is known by that.
        let again = store.item_close_again(item.id, by, why, item.closed_at);
        if let Err(e) = again.await {
            tracing::warn!(item = %item.id, error = %format!("{e:#}"), "an item taken back that its boss wasn't told of didn't close again");
        }
        Err(ItemRefused::Cant(
            "That didn't reach Desk just now, so nothing changed: try again.".into(),
        ))
    }
}
