//! Whether a boss is down, not slow: Desk's breaker holds it, or its own
//! turns (a session's line, a plan's, its notices) failed [`DOWN_AFTER`]
//! times in a row, the last within [`DOWN_MINUTES`]. At Act fully what
//! waits on a boss that is only slow stays its own, tried again; only a
//! boss that is down gives it to the person, saying why.

use std::time::Instant;

use workforce_desk::open_item::{ClosedBy, NewItem, OpenKind};
use workforce_desk::open_item_store::Opened;

use super::CrewHub;
use crate::hub_core::live_turns::TurnBusy;
use crate::serve::AgentService;

/// How many of a boss's turns fail in a row before it is down.
pub(super) const DOWN_AFTER: u32 = 3;

/// How many of the crew's minutes after its last failed turn a boss stays
/// down: past them it is tried again as only slow, so a boss whose model
/// came back isn't down for want of a turn.
const DOWN_MINUTES: u32 = 10;

/// How many times one thing a boss's turn failed on is tried again, each
/// wait longer ([`super::backoff`]), before the person is told.
pub(super) const TRIES: u32 = 5;

impl CrewHub {
    /// Notes how a turn of `boss`'s went: one that ran ends its failures;
    /// one that `failed`, as said, adds to them.
    pub(super) fn turn_went(&self, boss: &str, failed: Option<&str>) {
        let mut failing = self.turns_failing.lock();
        match failed {
            None => {
                failing.remove(boss);
            }
            Some(why) => {
                let (n, last, at) = failing
                    .entry(boss.to_string())
                    .or_insert_with(|| (0, String::new(), Instant::now()));
                *n += 1;
                *last = workforce_desk::crew::one_line(why, 200);
                *at = Instant::now();
            }
        }
    }

    /// [`Self::turn_went`] for a turn of `boss`'s that `ran`: one the
    /// person stopped, or that didn't start for another turn running or the
    /// plan guard, says nothing of its model.
    pub(super) fn turn_ran<T>(&self, boss: &str, ran: &eyre::Result<T>) {
        match ran {
            Ok(_) => self.turn_went(boss, None),
            Err(e)
                if super::deliver::stopped(e)
                    || super::deliver::held(e)
                    || e.chain().any(|c| c.is::<TurnBusy>()) => {}
            Err(e) => self.turn_went(boss, Some(&format!("{e:#}"))),
        }
    }

    /// Why `boss` is down, if it is.
    pub(super) fn boss_down(&self, boss: &str) -> Option<String> {
        self.desk
            .agent_held_why(boss)
            .map(|held| format!("it is {held}"))
            .or_else(|| {
                self.turns_failing
                    .lock()
                    .get(boss)
                    .filter(|(n, _, at)| {
                        *n >= DOWN_AFTER && at.elapsed() < self.timing.minute * DOWN_MINUTES
                    })
                    .map(|(n, why, _)| format!("its last {n} turns failed ({why})"))
            })
    }
}

/// What a boss can't get past by itself, for the person: one needs-you
/// item a `key`, kept current while it lasts.
pub(super) struct Stuck {
    pub key: String,
    /// What is stuck, in one line.
    pub headline: String,
    /// What is stuck, why, and the fix.
    pub text: String,
    pub holding_up: String,
    /// Why the boss can't settle it itself.
    pub why: String,
}

impl CrewHub {
    /// Gives the person `stuck` of `boss`'s: posted once as it opens, its
    /// words kept current after.
    pub(super) async fn raise_stuck(&self, boss: &str, stuck: Stuck) {
        let mut new = NewItem::ask(boss, OpenKind::Ask, None, &stuck.text);
        new.dedupe_key = stuck.key;
        new.layout.question = Some(stuck.headline);
        new.holding_up = Some(stuck.holding_up);
        new.cant_decide = Some(stuck.why);
        match self.desk.store().item_open(&new).await {
            Ok(Opened::New(i)) => {
                self.post_item(boss, &i, super::items::needs_you(&i), Vec::new())
                    .await;
            }
            Ok(Opened::Again(_)) => {}
            Err(e) => {
                tracing::warn!(%boss, error = %format!("{e:#}"), "telling the person what a boss is stuck on failed");
            }
        }
    }

    /// Closes the item keyed `key`, if one is open: what was stuck went
    /// through again, as `why`.
    pub(super) async fn unstuck(&self, key: &str, why: &str) {
        if let Err(e) = self
            .desk
            .store()
            .item_close_of_key(key, ClosedBy::Boss, why)
            .await
        {
            tracing::info!(key, error = %format!("{e:#}"), "an item saying a boss was stuck wasn't closed");
        }
    }
}

/// Gives the person the item keyed `key` saying `service`'s data volume is
/// filling up, as `headline` and `text` say, when Desk is on for its hub.
pub(crate) async fn data_volume_filling(
    service: &AgentService,
    key: &str,
    headline: String,
    text: String,
) {
    let stuck = Stuck {
        key: key.to_string(),
        headline,
        text,
        holding_up: format!("{}'s sessions, builds and saves", super::name_of(service)),
        why: "Only you can free space on the volume or give it more.".to_string(),
    };
    raise(service, stuck).await;
}

/// Gives the person the item keyed `key` saying a skill's call of
/// `service`'s agent was refused for want of anyone to ask, as `headline`
/// and `text` say, when Desk is on for its hub.
pub(crate) async fn skill_call_refused(
    service: &AgentService,
    key: &str,
    headline: String,
    text: String,
) {
    let stuck = Stuck {
        key: key.to_string(),
        headline,
        text,
        holding_up: format!("{}'s workflow", super::name_of(service)),
        why: "Only you can approve the call, and a workflow's step can't wait for your answer."
            .to_string(),
    };
    raise(service, stuck).await;
}

/// Gives the person `stuck` of `service`'s agent, when Desk is on for its
/// hub.
async fn raise(service: &AgentService, stuck: Stuck) {
    if let Some(crew) = super::for_service(service) {
        crew.raise_stuck(service.agent_id.as_str(), stuck).await;
    }
}

/// Closes the item keyed `key` saying `service`'s data volume was filling
/// up, as `why`, when Desk is on for its hub.
pub(crate) async fn data_volume_ok(service: &AgentService, key: &str, why: &str) {
    if let Some(crew) = super::for_service(service) {
        crew.unstuck(key, why).await;
    }
}
