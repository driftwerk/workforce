//! The morning roundup of the person's Needs you list (DW-972 §4.4): once a
//! day, at the time their boss's cadence names in their time zone, one
//! message in its DM of what waits on them, work it holds up first, each
//! line opening its item, and what was done without them since the last.
//! The day is taken in Postgres, so however many replicas look it comes
//! once.

use std::collections::HashSet;

use chrono::{DateTime, Duration, NaiveDate, Utc};
use workforce_common::oversight::Route;
use workforce_core::desk::{DeliveryKind, Importance};
use workforce_desk::crew::Extras;
use workforce_desk::needs_you::{
    listed, loudness_of, roundup_due, roundup_words, state_of, Done, NeedsItem, NeedsState,
    Roundup, SourceSetting,
};
use workforce_desk::open_item::OpenItem;

use super::CrewHub;
use crate::boss::store::{Holder, ItemState};
use crate::notices::send::{ride, rode, Sending};
use crate::notices::{BODY_MAX, TITLE_MAX};

/// How far back what was done is counted when no roundup came before.
const DONE_SINCE: Duration = Duration::hours(24);

/// `items` of `boss` that the roundup lists at `now`, by `sources`: those
/// that wait on the person, not snoozed, from a source louder than the
/// list alone, in the list's order.
fn roundup_open(
    crew: &CrewHub,
    items: &[OpenItem],
    boss: &str,
    sources: &[SourceSetting],
    now: DateTime<Utc>,
) -> Vec<NeedsItem> {
    listed(
        items
            .iter()
            .filter(|i| i.boss == boss && loudness_of(sources, &i.dedupe_key) != Route::Ask)
            .filter(|i| !crew.item_muted(i))
            .filter_map(|i| crew.needs_shown(i, now))
            .filter(|n| n.state == NeedsState::Open)
            .collect(),
    )
}

impl CrewHub {
    /// Posts each boss's morning roundup that is due, once a day across
    /// replicas: how many were posted.
    pub(crate) async fn roundup_needs(&self, sources: &[SourceSetting]) -> usize {
        let now = Utc::now();
        let tz = self.desk.timezone();
        let mut due = Vec::new();
        for (service, o) in self.overseers() {
            let boss = service.agent_id.as_str().to_string();
            let c = self.person_cadence(&boss, &o).await;
            if let Some((day, _)) = roundup_due(&c, &tz, now) {
                due.push((boss, day));
            }
        }
        let mut posted = 0;
        for (boss, day) in due {
            posted += usize::from(self.roundup_of(&boss, day, sources, now).await);
        }
        posted
    }

    /// Takes `boss`'s roundup of `day` and posts it, from what is open once
    /// it is taken: whether it was posted by this replica.
    async fn roundup_of(
        &self,
        boss: &str,
        day: NaiveDate,
        sources: &[SourceSetting],
        now: DateTime<Utc>,
    ) -> bool {
        let store = self.desk.store();
        match store.roundup_take(boss, day, now).await {
            Ok(true) => {}
            Ok(false) => return false,
            Err(e) => {
                tracing::warn!(boss, error = %format!("{e:#}"), "the morning roundup couldn't be taken: the next look tries");
                return false;
            }
        }
        let since = match store.roundup_before(boss, day).await {
            Ok(before) => before.unwrap_or(now - DONE_SINCE),
            Err(e) => {
                tracing::warn!(boss, error = %format!("{e:#}"), "the last morning roundup couldn't be read: the last day is counted");
                now - DONE_SINCE
            }
        };
        let mut quiet = HashSet::new();
        let open = match store.items_not_closed(Some(boss)).await {
            Ok(items) => {
                quiet.extend(items.iter().filter(|i| self.item_quiet(i)).map(|i| i.id));
                roundup_open(self, &items, boss, sources, now)
            }
            Err(e) => {
                tracing::warn!(boss, error = %format!("{e:#}"), "what waits for the morning roundup couldn't be read: the next look tries");
                self.roundup_let_go(boss, day).await;
                return false;
            }
        };
        let done = self.done_since(boss, since, now).await;
        // Nothing but what sessions asked while the person had them muted:
        // it has its own silent cards, and brings no roundup.
        let muted = |n: &NeedsItem| quiet.contains(&n.id);
        if done == Done::default() && open.iter().all(muted) {
            return false;
        }
        let Some(roundup) = roundup_words(&open, done) else {
            return false;
        };
        let posted = self.post_roundup(boss, day, &roundup, now).await;
        if !posted {
            self.roundup_let_go(boss, day).await;
        }
        posted
    }

    /// Lets `boss`'s taken roundup of `day` go, for the next look to post.
    async fn roundup_let_go(&self, boss: &str, day: NaiveDate) {
        if let Err(e) = self.desk.store().roundup_release(boss, day).await {
            tracing::warn!(boss, error = %format!("{e:#}"), "an unposted morning roundup couldn't be let go: today's is skipped");
        }
    }

    /// What `boss` saw done without the person since `since`: its items of
    /// their list that settled, and for one that runs as a conversation,
    /// its work finished; none of it by sessions muted then.
    async fn done_since(&self, boss: &str, since: DateTime<Utc>, now: DateTime<Utc>) -> Done {
        let settled = self
            .desk
            .store()
            .needs_closed_since(boss, since)
            .await
            .inspect_err(|e| tracing::warn!(boss, error = %format!("{e:#}"), "what settled without the person couldn't be read for the roundup"))
            .map_or(0, |closed| {
                closed
                    .iter()
                    .filter(|i| state_of(i, now) == NeedsState::Resolved)
                    .filter(|i| !i.closed_at.is_some_and(|at| self.item_quiet_at(i, at)))
                    .count()
            });
        let work = match (self.state.boss.as_ref(), self.conversing_boss(boss).await) {
            (Some(bosses), Ok(Some((_, c)))) => bosses
                .store
                .items(c.root(), false)
                .await
                .inspect_err(|e| tracing::warn!(boss, error = %format!("{e:#}"), "the boss's finished work couldn't be read for the roundup"))
                .unwrap_or_default(),
            _ => Vec::new(),
        };
        let (merged, finished) = work
            .iter()
            .filter(|w| w.state == ItemState::Done && w.done_at.is_some_and(|at| at >= since))
            .filter(|w| match (&w.holder, w.done_at) {
                (Holder::Session(s), Some(at)) => !self.desk.hushed(*s, at),
                _ => true,
            })
            .fold((0, 0), |(m, f), w| match w.pr.is_some() {
                true => (m + 1, f),
                false => (m, f + 1),
            });
        Done {
            merged,
            finished,
            settled,
        }
    }

    /// Posts `roundup` in `boss`'s DM, popping up once as `boss`'s of
    /// `day`: whether it was saved.
    async fn post_roundup(
        &self,
        boss: &str,
        day: NaiveDate,
        roundup: &Roundup,
        now: DateTime<Utc>,
    ) -> bool {
        let Some((service, _)) = self.overseer_named(boss) else {
            return false;
        };
        let Some(owner) = self.person(Some(&service)) else {
            return false;
        };
        let riding = match crate::notices::installed() {
            Some(notices) => {
                let sending = Sending {
                    title: roundup.title.chars().take(TITLE_MAX).collect(),
                    body: roundup.body.chars().take(BODY_MAX).collect(),
                    open: None,
                    importance: Importance::Normal,
                    key: Some(format!("roundup:{boss}:{day}")),
                    exempt: false,
                    item: None,
                };
                ride(notices, &service, &owner, sending, now)
                    .await
                    .inspect_err(|e| tracing::warn!(boss, error = %format!("{e:#}"), "the morning roundup's popup wasn't taken: it is posted without one"))
                    .ok()
                    .flatten()
            }
            None => None,
        };
        let delivery = crate::desk_surface::Delivery {
            notification: riding.as_ref().map(|r| r.shown.clone()),
            ..crate::desk_surface::Delivery::text(DeliveryKind::Update, roundup.text.clone())
        };
        let extras = Extras {
            needs_list: roundup.ids.clone(),
            ..Extras::default()
        };
        let posted = self
            .deliver_with_extras(&service, &owner, delivery, &extras)
            .await
            .inspect_err(|e| tracing::warn!(boss, error = %e, "the morning roundup couldn't be posted: the next look tries"))
            .ok();
        if let Some(riding) = riding {
            rode(&service, &owner, riding, posted.as_ref()).await;
        }
        posted.is_some()
    }
}
