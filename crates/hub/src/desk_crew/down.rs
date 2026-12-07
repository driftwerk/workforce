//! Whether a boss is down, not slow: Desk's breaker holds it, or its own
//! turns (a session's line, a plan's, its notices) failed [`DOWN_AFTER`]
//! times in a row. At Act fully what waits on a boss that is only slow
//! stays its own, tried again; only a boss that is down gives it to the
//! person, saying why.

use workforce_desk::open_item::{ClosedBy, NewItem, OpenKind};
use workforce_desk::open_item_store::Opened;

use super::CrewHub;

/// How many of a boss's turns fail in a row before it is down.
pub(super) const DOWN_AFTER: u32 = 3;

/// How many times one thing a boss's turn failed on is tried again, each
/// wait longer ([`super::backoff`]), before the person is told.
pub(super) const TRIES: u32 = 5;

impl CrewHub {
    /// Notes how a turn of `boss`'s went: one that ran ends its failures;
    /// one that failed, as `why`, adds to them.
    pub(super) fn turn_went<E: std::fmt::Display>(&self, boss: &str, ran: Result<(), E>) {
        let mut failing = self.turns_failing.lock();
        match ran {
            Ok(()) => {
                failing.remove(boss);
            }
            Err(why) => {
                let (n, last) = failing.entry(boss.to_string()).or_default();
                *n += 1;
                *last = workforce_desk::crew::one_line(&format!("{why:#}"), 200);
            }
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
                    .filter(|(n, _)| *n >= DOWN_AFTER)
                    .map(|(n, why)| format!("its last {n} turns failed ({why})"))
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
