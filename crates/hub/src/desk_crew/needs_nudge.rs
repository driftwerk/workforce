//! Needs you follows up by itself (DW-972 §4.2–4.3): an item left waiting
//! is nudged on a slowing schedule, out of the quiet hours, folded into a
//! roundup that is near, with only ever one live popup of it. Each due item
//! is taken by one replica, and its step is kept guarded by the count it
//! was taken with, so however many replicas look it is nudged once a step.

use std::collections::HashMap;

use chrono::{DateTime, Duration, Utc};
use workforce_common::oversight::{Cadence, Oversight, Runtime};
use workforce_core::desk::Importance;
use workforce_desk::needs_you::{loudness_of, nudge_step, planned, SourceSetting};
use workforce_desk::open_item::OpenItem;

use super::needs_you::{popup_body, popup_key};
use super::CrewHub;
use crate::notices::send::{send, NeedsRef, Reach, Sending, Sent};
use crate::notices::{BODY_MAX, TITLE_MAX};

/// How long a replica that took a due item holds it from the others.
const NUDGE_LEASE: Duration = Duration::minutes(5);
/// The most due items one look takes.
const NUDGES_AT_ONCE: i64 = 20;

/// How far apart the first nudges come of what sessions asked while the
/// person had them muted, all put to them at once when the mute is over.
pub(super) const QUIET_APART: Duration = Duration::minutes(10);

/// The effective cadence of each boss a look meets, read once a look.
pub(super) type Cadences = HashMap<String, Option<Cadence>>;

impl CrewHub {
    /// The cadence the updates of `boss`, overseeing as `o`, follow with
    /// the person now: their own settings over its config's, for one that
    /// runs as a conversation.
    pub(super) async fn person_cadence(&self, boss: &str, o: &Oversight) -> Cadence {
        let base = o.updates.cadence;
        if o.runtime != Runtime::Conversation {
            return base;
        }
        let (Some(bosses), Ok(Some((_, c)))) =
            (self.state.boss.as_ref(), self.conversing_boss(boss).await)
        else {
            return base;
        };
        crate::boss::updates::of(bosses.store.as_ref(), &c, base).await
    }

    /// [`Self::person_cadence`], read once into `seen` a look.
    async fn cadence_seen(&self, seen: &mut Cadences, boss: &str) -> Option<Cadence> {
        if let Some(c) = seen.get(boss) {
            return *c;
        }
        let c = match self.overseer_named(boss) {
            Some((_, o)) => Some(self.person_cadence(boss, &o).await),
            None => None,
        };
        seen.insert(boss.to_string(), c);
        c
    }

    /// Plans the first nudge of each of `items` that has none, then nudges
    /// the due ones this replica takes: how many popped up. What came while
    /// muted is nudged one by one, [`QUIET_APART`].
    pub(crate) async fn nudge_needs(&self, items: &[OpenItem], sources: &[SourceSetting]) -> usize {
        let now = Utc::now();
        let tz = self.desk.timezone();
        let mut seen = Cadences::new();
        let mut apart = Duration::zero();
        for item in items
            .iter()
            .filter(|i| i.needs.is_some() && i.next_nudge_at.is_none())
        {
            let Some(c) = self.cadence_seen(&mut seen, &item.boss).await else {
                continue;
            };
            let Some(mut next) =
                planned(item, loudness_of(sources, &item.dedupe_key), &c, &tz, now)
            else {
                continue;
            };
            // What they snoozed wakes when they said.
            if item.snoozed_until.is_none() && self.item_quiet(item) {
                next += apart;
                apart += QUIET_APART;
            }
            if let Err(e) = self
                .desk
                .store()
                .item_nudge_planned(item.id, item.nudges, next)
                .await
            {
                tracing::warn!(item = %item.id, error = %format!("{e:#}"), "an item's first nudge wasn't planned: the next look plans it");
            }
        }
        let due = match self
            .desk
            .store()
            .items_nudge_due(now, now + NUDGE_LEASE, NUDGES_AT_ONCE)
            .await
        {
            Ok(due) => due,
            Err(e) => {
                tracing::warn!(error = %format!("{e:#}"), "the items due a nudge couldn't be taken");
                return 0;
            }
        };
        let mut popped = 0;
        for item in due {
            popped += usize::from(self.nudge_one(&item, sources, &mut seen, now).await);
        }
        popped
    }

    /// Takes `item`'s step at `now` and keeps it, whether or not its popup
    /// went: whether it popped up. While the person is away it is left to
    /// its lease, as their catch-up lists what waits.
    async fn nudge_one(
        &self,
        item: &OpenItem,
        sources: &[SourceSetting],
        seen: &mut Cadences,
        now: DateTime<Utc>,
    ) -> bool {
        if self.away_now(&item.boss).await {
            return false;
        }
        let tz = self.desk.timezone();
        let step = self
            .cadence_seen(seen, &item.boss)
            .await
            .map(|c| nudge_step(item, loudness_of(sources, &item.dedupe_key), &c, &tz, now))
            .unwrap_or_default();
        // Muted, its nudge neither comes nor counts: the next is planned as
        // ever, so none is owed all at once when the mute is over.
        let muted = self.item_muted(item);
        let popped = step.pops && !muted && self.nudge_popup(item, now).await;
        if let Err(e) = self
            .desk
            .store()
            .item_nudged(item.id, item.nudges, step.counted && !muted, step.next, now)
            .await
        {
            tracing::warn!(item = %item.id, error = %format!("{e:#}"), "an item's nudge wasn't kept: its lease lets the next look take it");
        }
        popped
    }

    /// Pops `item` up again, from its boss, then settles its earlier
    /// popups so only this one is live; one the person's settings hold
    /// leaves the earlier live: whether it reached them.
    async fn nudge_popup(&self, item: &OpenItem, now: DateTime<Utc>) -> bool {
        let (Some(store), Some((service, _))) =
            (crate::notices::installed(), self.overseer_named(&item.boss))
        else {
            return false;
        };
        let Some(owner) = self.person(Some(&service)) else {
            return false;
        };
        let Some(n) = self.needs_shown(item, now) else {
            return false;
        };
        let sending = Sending {
            title: format!("Still waiting: {}", n.title)
                .chars()
                .take(TITLE_MAX)
                .collect(),
            body: popup_body(&n).chars().take(BODY_MAX).collect(),
            open: None,
            importance: match n.blocking {
                true => Importance::Important,
                false => Importance::Normal,
            },
            key: Some(format!("{}:{}", popup_key(n.id), item.nudges + 1)),
            exempt: false,
            item: Some(NeedsRef {
                id: n.id,
                kind: n.kind,
            }),
        };
        let reach = Reach {
            service: &service,
            voice: None,
        };
        let sent = send(store.as_ref(), reach, &owner, sending, now)
            .await
            .inspect_err(|e| tracing::warn!(item = %item.id, error = %format!("{e:#}"), "an item's nudge didn't reach the person: it is in their list"));
        let (live, delivered) = match sent {
            Ok(Sent::Delivered(id, _)) => (id, true),
            Ok(Sent::Duplicate(id)) => (id, false),
            Ok(Sent::Held(..)) | Err(_) => return false,
        };
        let earlier = match store.open_items(&owner).await {
            Ok(open) => open
                .into_iter()
                .filter(|(notice, of)| *of == item.id && *notice != live)
                .map(|(notice, _)| notice)
                .collect(),
            Err(e) => {
                tracing::warn!(item = %item.id, error = %format!("{e:#}"), "an item's earlier popups couldn't be read: they stay beside its nudge");
                Vec::new()
            }
        };
        Self::dismiss_popups(store.as_ref(), &owner, earlier.into_iter()).await;
        delivered
    }
}
