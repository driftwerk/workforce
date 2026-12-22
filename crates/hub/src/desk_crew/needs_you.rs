//! The person's Needs you list (DW-972): the open items that wait on them,
//! each popped up once its card is in its boss's DM, its channel the thread
//! on that card, answered, snoozed, dismissed, left to Desk, done or taken
//! back from Desk's form. Every popup of an item is settled once the item
//! no longer waits on them, however it closed ([`CrewHub::settle_alerts`]).

use std::collections::HashSet;

use chrono::Utc;
use futures::StreamExt;
use uuid::Uuid;
use workforce_core::desk::Importance;
use workforce_desk::crew::{ItemRefused, NeedsAct};
use workforce_desk::needs_you::{
    choices_of, listed, needs_item, snoozed_till, NeedsItem, NeedsState, KEPT_SETTLED,
};
use workforce_desk::open_item::{ClosedBy, OpenItem, OpenState, DELEGATED_WHY};

use super::CrewHub;
use crate::notices::send::{ride, Ride, Sending};
use crate::notices::{Action, BODY_MAX, TITLE_MAX};
use crate::serve::AgentService;

/// Where a popup settled because its item no longer waits was acted on.
const SETTLED_ON: &str = "Desk";

/// The key that makes an item's popup one, however often it is sent.
fn popup_key(item: Uuid) -> String {
    format!("needs:{item}")
}

/// What an item's popup says under its title: what it holds up, else why
/// it needs the person, else who it is from.
fn popup_body(n: &NeedsItem) -> String {
    n.holding_up
        .as_deref()
        .or(n.why.as_deref())
        .or(n.source.as_deref())
        .unwrap_or_default()
        .chars()
        .take(BODY_MAX)
        .collect()
}

impl CrewHub {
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
        let n = needs_item(&i, self.acts_fully(&i.boss), Utc::now())
            .filter(|n| n.state == NeedsState::Open)?;
        let sending = Sending {
            title: n.title.chars().take(TITLE_MAX).collect(),
            body: popup_body(&n),
            open: None,
            importance: match n.blocking {
                true => Importance::Important,
                false => Importance::Normal,
            },
            key: Some(popup_key(n.id)),
            exempt: true,
            item: Some(n.id),
        };
        ride(store, service, owner, sending, Utc::now())
            .await
            .inspect_err(|e| tracing::warn!(item = %item, error = %format!("{e:#}"), "an item of the person's Needs you didn't pop up: it is in their list"))
            .ok()
            .flatten()
    }

    /// Item `item`'s card was posted as `message`: its first is the anchor
    /// its channel is the thread on.
    pub(super) async fn anchor(&self, item: Uuid, message: &str) {
        if let Err(e) = self.desk.store().item_anchor(item, message).await {
            tracing::warn!(item = %item, error = %format!("{e:#}"), "keeping where an item's card is failed: its channel waits for its next card");
        }
    }

    /// Settles every popup of an item that no longer waits on the person
    /// (closed or snoozed), on every computer: how many it settled.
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
            .filter(|i| i.state == OpenState::Closed || i.snoozed_until.is_some_and(|t| t > now))
            .map(|i| i.id)
            .collect();
        let (notices, owner) = (&notices, &owner);
        let settled = futures::stream::iter(open.into_iter().filter(|(_, i)| waits_not.contains(i)))
            .filter_map(|(notice, _)| async move {
                notices
                    .act(owner, notice, Action::Dismissed, Some(SETTLED_ON), now)
                    .await
                    .inspect_err(|e| tracing::warn!(notice = %notice, error = %format!("{e:#}"), "a popup of a settled item wasn't settled"))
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

    /// The person's Needs you list, in the order it is shown.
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
                .filter_map(|i| needs_item(i, self.acts_fully(&i.boss), now))
                .collect(),
        ))
    }

    /// The person does `act` with item `id` of their Needs you list: every
    /// popup of it settled, every Desk told, and the item as it is now.
    pub(crate) async fn needs_act(
        &self,
        id: Uuid,
        act: NeedsAct,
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
        let kept = |r: eyre::Result<Option<OpenItem>>| {
            r.map_err(|e| ItemRefused::Cant(Self::item_err(e)))?
                .map(drop)
                .ok_or(ItemRefused::Closed)
        };
        match act {
            NeedsAct::Answer(answer) => {
                let said = format!("{}{answer}", workforce_desk::goal::YOU_ANSWERED);
                self.answer_needs(&item, &answer, &said).await?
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
        needs_item(&now, self.acts_fully(&now.boss), Utc::now()).ok_or(ItemRefused::NotFound)
    }

    /// The person answers `item` with `answer`, which its result says
    /// as `said`.
    async fn answer_needs(
        &self,
        item: &OpenItem,
        answer: &str,
        said: &str,
    ) -> Result<(), ItemRefused> {
        self.answer_item(item.id, answer).await?;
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
        let suggested = choices_of(item, self.acts_fully(&item.boss))
            .into_iter()
            .find(|c| c.suggested);
        if let Some(choice) = suggested {
            let said = format!("{DELEGATED_WHY}: it went with “{}”.", choice.label);
            return self.answer_needs(item, &choice.label, &said).await;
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
            crate::boss::notices::quoted_own(&closed.headline(), "their item")
        );
        let how = format!(
            "delegated:{}",
            closed.closed_at.unwrap_or_default().timestamp_millis()
        );
        self.closed_noticed(&closed, &how, said).await
    }

    /// Takes back how the person settled `item`: it waits on them again,
    /// and its boss is told. A session's question whose answer the session
    /// already has can't be taken back here.
    async fn undo_needs(&self, item: &OpenItem) -> Result<(), ItemRefused> {
        let n = needs_item(item, false, Utc::now()).ok_or(ItemRefused::NotFound)?;
        if n.state == NeedsState::Snoozed {
            return self
                .desk
                .store()
                .item_snooze(item.id, None)
                .await
                .map_err(|e| ItemRefused::Cant(Self::item_err(e)))
                .map(drop);
        }
        if !n.undo {
            return Err(ItemRefused::Cant(match item.line_message {
                Some(_) if item.state == OpenState::Closed => {
                    "The session already has your answer: tell it in its chat if you've changed your mind."
                }
                _ => "There is nothing to take back.",
            }
            .into()));
        }
        if !self.runs_classic(&item.boss) {
            let said = format!(
                "The person took back what they did with {}: it waits on them again. Don't act on their earlier answer.",
                crate::boss::notices::quoted_own(&item.headline(), "their item")
            );
            let how = format!(
                "item:{}:undone:{}",
                item.id,
                item.closed_at.unwrap_or_default().timestamp_millis()
            );
            self.notice_conversing(
                &item.boss,
                Some(item.id),
                item.session.map(|s| format!("session:{s}")),
                how,
                said,
            )
            .await
            .map_err(|_| {
                ItemRefused::Cant(
                    "That didn't reach Desk just now, so nothing changed: try again.".into(),
                )
            })?;
        }
        let reopened = self
            .desk
            .store()
            .item_reopen(item.id)
            .await
            .map_err(|e| ItemRefused::Cant(Self::item_err(e)))?;
        match reopened {
            true => Ok(()),
            false => Err(ItemRefused::Cant(
                "It was asked again meanwhile: answer the newer one.".into(),
            )),
        }
    }
}
