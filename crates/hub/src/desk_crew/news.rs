//! News of a boss's own that no look finds again (an assignment that wasn't
//! sent, a stall, a promise due): it waits here, one item for each thing it
//! is about, until a check-in that tells it runs.
//!
//! - **The newest word stands.** News about what an item waits on takes its
//!   place, also while that one is being told.
//! - **Tried again, a few times an hour a boss.** What didn't reach the boss
//!   is told again a minute later, then each half hour, all of it in one
//!   check-in; never past the person's Stop, and not while Desk's breaker
//!   holds the boss or its check-ins are spent.
//! - **Only what still holds is told**, the first time too: a promise may
//!   close while its news waits for the person's own turn.
//! - **A turn that began and failed may have acted.** News is told in
//!   [`MAX_FAILED`] of those at most; a turn that never ran (the person's
//!   own was running) counts for nothing.

use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use uuid::Uuid;
use workforce_common::oversight::Oversight;
use workforce_desk::assignment::AssignmentState;
use workforce_desk::open_item::OpenState;

use super::orchestrator::MAX_MISSES;
use super::watcher::{Budget, Trigger, Unanswered, RETRIED};
use super::CrewHub;
use crate::serve::AgentService;

/// How long, in minutes, news that didn't reach a boss waits before it is
/// told again, and before each time after that.
const TOLD_AGAIN: (u32, u32) = (1, 30);

/// How many turns that began and then failed news is told in.
const MAX_FAILED: u32 = 3;

/// One thing a boss waits to be told.
struct News {
    /// What telling it is, as the boss's mind is held for it.
    what: &'static str,
    trigger: Trigger,
    /// When it was news.
    at: DateTime<Utc>,
    /// It was told before, and didn't reach the boss.
    again: bool,
    /// The turns it was told in that began and then failed.
    failed: u32,
}

impl News {
    /// As it is told again: marked so and, as Desk's own look, never past
    /// the person's Stop.
    fn again(mut self) -> Self {
        if !self.again {
            self.trigger.line = format!("{RETRIED}{}", self.trigger.line);
        }
        self.trigger.routine = true;
        self.again = true;
        self
    }

    fn is_about(&self, other: &Self) -> bool {
        self.trigger.about.is_some() && self.trigger.about == other.trigger.about
    }
}

/// The news one boss waits to be told, while any does.
#[derive(Default)]
pub(super) struct Waiting {
    news: Vec<News>,
    /// When what didn't reach the boss is told again.
    again_at: Option<Instant>,
    /// Wakes what tells it: more came.
    came: Arc<Notify>,
    /// What tells it, while it runs ([`tell`]).
    telling: Option<JoinHandle<()>>,
}

impl CrewHub {
    /// Tells `boss` `trigger`, news no look finds again, as `what`: a
    /// check-in as any begun by itself, after the person's own turn and
    /// holding its mind. One that doesn't reach it is told again as this
    /// module says, while `boss` oversees here.
    pub(super) fn wake_until_told(&self, boss: &str, what: &'static str, trigger: Trigger) {
        let news = News {
            what,
            trigger,
            at: Utc::now(),
            again: false,
            failed: 0,
        };
        let mut all = self.news.lock();
        let waiting = all.entry(boss.to_string()).or_default();
        waiting.news.retain(|n| !n.is_about(&news));
        waiting.news.push(news);
        waiting.came.notify_one();
        // One tells a boss's news at a time; one that panicked is followed
        // by another.
        if waiting.telling.as_ref().is_none_or(JoinHandle::is_finished) {
            let (me, came) = (self.me.clone(), Arc::clone(&waiting.came));
            let telling = tell(me, boss.to_string(), came, self.timing.minute);
            waiting.telling = Some(tokio::spawn(telling));
        }
    }

    /// How long until `boss` is told what waits, and as what; none once
    /// nothing does, and what tells it is done.
    fn news_due(&self, boss: &str) -> Option<(Duration, &'static str)> {
        let mut all = self.news.lock();
        let waiting = all.get(boss)?;
        if let Some(fresh) = waiting.news.iter().find(|n| !n.again) {
            return Some((Duration::ZERO, fresh.what));
        }
        let Some(first) = waiting.news.first() else {
            all.remove(boss);
            return None;
        };
        let wait = waiting
            .again_at
            .map(|at| at.saturating_duration_since(Instant::now()));
        Some((wait.unwrap_or_default(), first.what))
    }

    /// `boss` may not be told anything again now: a minute later. Whether
    /// news that wasn't told yet waits, which goes out all the same.
    fn news_held(&self, boss: &str) -> bool {
        let mut all = self.news.lock();
        let Some(waiting) = all.get_mut(boss) else {
            return false;
        };
        waiting.again_at = waiting
            .again_at
            .max(Some(Instant::now() + self.timing.minute));
        waiting.news.iter().any(|n| !n.again)
    }

    /// Tells `boss`, whose mind is held, what is due of what waits, in one
    /// check-in.
    async fn tell_due(&self, boss: &str, service: Arc<AgentService>, o: Oversight) {
        let due: Vec<News> = {
            let mut all = self.news.lock();
            let Some(waiting) = all.get_mut(boss) else {
                return;
            };
            let again = waiting.again_at.is_none_or(|at| at <= Instant::now());
            let (due, later) = std::mem::take(&mut waiting.news)
                .into_iter()
                .partition(|n| !n.again || again);
            waiting.news = later;
            due
        };
        let mut told = Vec::with_capacity(due.len());
        for n in due {
            if self.still_holds(n.trigger.about.as_deref(), n.at).await {
                told.push(n);
            } else {
                tracing::info!(%boss, what = n.what, line = %n.trigger.line, again = n.again, "news that no longer holds isn't told");
            }
        }
        if told.is_empty() {
            return;
        }
        let triggers = told.iter().map(|n| n.trigger.clone()).collect();
        match self.woken(service, o, triggers).await {
            Ok(()) => {}
            Err(Unanswered::Stopped) => {
                tracing::info!(%boss, news = told.len(), "the person stopped the turn that told the boss its news: it isn't told again");
            }
            Err(Unanswered::NotRun) => self.unreached(boss, told),
            Err(Unanswered::Failed) => {
                told.iter_mut().for_each(|n| n.failed += 1);
                self.unreached(boss, told);
            }
        }
    }

    /// Keeps `told`, which didn't reach `boss`, to be told again: not what
    /// newer news took the place of meanwhile, nor what failed too often.
    fn unreached(&self, boss: &str, told: Vec<News>) {
        let mut all = self.news.lock();
        let waiting = all.entry(boss.to_string()).or_default();
        // The boss's own pace: what is told again already keeps its time.
        let minutes = match told.iter().any(|n| n.again) {
            true => Some(TOLD_AGAIN.1),
            false if waiting.news.iter().any(|n| n.again) => None,
            false => Some(TOLD_AGAIN.0),
        };
        if let Some(minutes) = minutes {
            waiting.again_at = Some(Instant::now() + self.timing.minute * minutes);
        }
        for n in told {
            let (what, line) = (n.what, &n.trigger.line);
            if waiting.news.iter().any(|w| w.is_about(&n)) {
                tracing::info!(%boss, what, %line, "newer news took the place of news that didn't reach the boss");
            } else if n.failed >= MAX_FAILED {
                tracing::warn!(%boss, what, %line, failed = n.failed, "news is let go: each turn it was told in failed");
            } else {
                tracing::warn!(%boss, what, %line, "news didn't reach the boss; it is told again");
                waiting.news.push(n.again());
            }
        }
    }

    /// Whether news of `at` still holds, by what it is `about`: what can't
    /// be told, or read, does.
    pub(super) async fn still_holds(&self, about: Option<&str>, at: DateTime<Utc>) -> bool {
        use AssignmentState::{Cancelled, Done, Lapsed, Open, Superseded};
        let Some((of, id)) = about.and_then(|a| a.split_once(':')) else {
            return true;
        };
        let Ok(id) = id.parse::<Uuid>() else {
            return true;
        };
        let store = self.desk.store();
        match of {
            "owed" => {
                !matches!(store.open_item(id).await, Ok(Some(i)) if i.state == OpenState::Closed)
            }
            "stall" | "recheck" => !self.stall_over(id, at).await,
            "close-asked" => !self.session_ended(id),
            // Held still, or not sent: once it went out or was closed, its
            // boss has nothing left to do for it.
            "assignment" => !matches!(
                store.assignment(id).await,
                Ok(Some(a)) if matches!(a.state, Open | Done | Cancelled | Superseded | Lapsed)
            ),
            _ => true,
        }
    }
}

/// Tells `boss` the news that waits for it, until none does. Holds the crew
/// only while it tells: what still waits never keeps it alive.
async fn tell(me: Weak<CrewHub>, boss: String, came: Arc<Notify>, minute: Duration) {
    let mut misses = 0;
    loop {
        let Some(crew) = me.upgrade() else {
            return;
        };
        let Some((wait, what)) = crew.news_due(&boss) else {
            return;
        };
        if !wait.is_zero() {
            drop(crew);
            tokio::select! {
                () = came.notified() => {}
                () = tokio::time::sleep(wait) => {}
            }
            continue;
        }
        crew.yield_to_person(&boss).await;
        let Some((service, o)) = crew
            .overseer_named(&boss)
            .filter(|_| crew.orchestrates(&boss) || crew.runs_classic(&boss))
        else {
            // Gone for a moment (a config reloading) or for good, as its
            // notices take it (`super::orchestrator`).
            misses += 1;
            if misses < MAX_MISSES && crew.state.registry.get(&boss).is_some() {
                drop(crew);
                tokio::time::sleep(minute).await;
                continue;
            }
            let gone = crew.news.lock().remove(&boss);
            tracing::warn!(%boss, news = gone.map_or(0, |w| w.news.len()), "news for a boss that no longer takes check-ins here is let go");
            return;
        };
        misses = 0;
        let open = crew.desk.agent_held(&boss).is_none()
            && matches!(crew.budget(&boss, &o).await, Ok(Budget::Open));
        if !open && !crew.news_held(&boss) {
            continue;
        }
        crew.with_mind(&boss, what, crew.tell_due(&boss, service, o))
            .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// News told again is Desk's own look, which never lifts a turn the
    /// person stopped, and is marked so once however often it is told.
    #[test]
    fn news_told_again_is_a_look_of_desks_own_marked_once() {
        let news = News {
            what: "a check-in",
            trigger: Trigger::line("it wasn't sent".into()),
            at: Utc::now(),
            again: false,
            failed: 0,
        };
        assert!(!news.trigger.routine);
        let again = news.again().again();
        assert!(again.trigger.routine);
        assert_eq!(again.trigger.line, format!("{RETRIED}it wasn't sent"));
    }
}
