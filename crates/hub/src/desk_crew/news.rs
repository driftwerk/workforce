//! News of Desk's own that no look finds again (an assignment that wasn't
//! sent, a stall, a promise due), told by `CrewHub::wake_on_its_own`: what
//! becomes of it when its boss's turn didn't run, or failed.
//!
//! - **Held by another turn in the DM**, it goes to the wake loop once that
//!   turn is over (`CrewHub::after_the_dms_turn`).
//! - **Failed, or not run otherwise**, it waits here, wherever it was told:
//!   told again a minute later, then each half hour, all of it in one
//!   check-in; never past the person's Stop, and not while they type to the
//!   boss, Desk's breaker holds it, its check-ins are spent, or the news'
//!   group is another boss's by then.
//! - **A turn that began and failed may have acted.** News is told in
//!   [`MAX_FAILED`] of those at most; a turn that never ran counts for
//!   nothing, with no limit on how often it is tried again. At Act fully a
//!   notice whose turn failed is `super::orchestrator`'s to try again.
//! - **A boss gone for a moment** (its config reloading) is told once it is
//!   back; one gone for good lets its news go.
//! - **The newest word stands.** News that newer news about the same thing
//!   replaced isn't told, wherever it waited (here, for the DM's turn, in
//!   the wake loop, or for its boss's mind).
//! - **Only what still holds is told**, the first time too: a promise may
//!   close while its news waits.

use std::collections::{HashMap, HashSet};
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
use super::watcher::{marked, unmarked, Budget, Trigger, Unanswered};
use super::CrewHub;
use crate::serve::AgentService;

/// How long, in minutes, news whose turn failed waits before it is told
/// again, and before each time after that.
const TOLD_AGAIN: (u32, u32) = (1, 30);

/// How many turns that began and then failed news is told in.
const MAX_FAILED: u32 = 3;

/// How long what was said of a thing is kept once nothing waits to be told
/// of it.
const KEPT_FOR: chrono::Duration = chrono::Duration::days(1);

/// The latest news about one thing.
struct Latest {
    /// What it says, as it was first told.
    line: String,
    /// When it was news.
    at: DateTime<Utc>,
    /// What it said before: said no more.
    replaced: HashSet<String>,
    /// The turns it was told in that began and then failed.
    failed: u32,
    /// When it was last told, or kept to be, or a notices turn took it.
    used: DateTime<Utc>,
}

/// One boss's news.
#[derive(Default)]
pub(super) struct News {
    /// The latest about each thing (a trigger's `about`), wherever it waits.
    latest: HashMap<String, Latest>,
    /// What waits here to be told again.
    waiting: Vec<Trigger>,
    /// When that is told.
    due: Option<Instant>,
    /// Wakes what tells it: more came.
    came: Arc<Notify>,
    /// What tells it, while it runs ([`tell`]).
    telling: Option<JoinHandle<()>>,
}

impl News {
    /// The latest about what `t` is about; none when `t` is no news, or
    /// newer news replaced it.
    fn of(&mut self, t: &Trigger) -> Option<&mut Latest> {
        self.latest
            .get_mut(t.about.as_deref()?)
            .filter(|l| !l.replaced.contains(first_told(t)))
    }

    /// Whether newer news about the same thing replaced `t`. Another line
    /// about it, that was never news, is not replaced.
    fn replaced(&self, t: &Trigger) -> bool {
        t.about
            .as_ref()
            .and_then(|about| self.latest.get(about))
            .is_some_and(|l| l.replaced.contains(first_told(t)))
    }

    /// `t` is the latest about what it is about, from `now` on. What was said
    /// of anything else is let go after [`KEPT_FOR`], unless it still waits,
    /// here or as a notice (what those are about, `queued`).
    fn begun(&mut self, t: &Trigger, now: DateTime<Utc>, queued: &HashSet<String>) {
        let Some(about) = t.about.clone() else {
            return;
        };
        self.waiting.retain(|w| w.about.as_ref() != Some(&about));
        let waiting = &self.waiting;
        self.latest.retain(|about, l| {
            now - l.used < KEPT_FOR
                || queued.contains(about)
                || waiting.iter().any(|w| w.about.as_ref() == Some(about))
        });
        let line = first_told(t).to_string();
        let mut replaced = HashSet::new();
        if let Some(before) = self.latest.remove(&about) {
            replaced = before.replaced;
            replaced.insert(before.line);
        }
        replaced.remove(&line);
        self.latest.insert(
            about,
            Latest {
                line,
                at: now,
                replaced,
                failed: 0,
                used: now,
            },
        );
    }
}

/// What `t` says, without the mark of one told again.
fn first_told(t: &Trigger) -> &str {
    unmarked(&t.line).0
}

impl CrewHub {
    /// `t` is news for `boss` from now on ([`Self::is_news`]).
    pub(super) fn news_begun(&self, boss: &str, t: &Trigger) {
        // Read first: the notices' lock is never taken under the news'.
        let queued = self.notices_queued(boss);
        let mut all = self.news.lock();
        all.entry(boss.to_string())
            .or_default()
            .begun(t, Utc::now(), &queued);
    }

    /// A notices turn of `boss`'s takes what is `about` these: what was said
    /// of them is kept from now on, however long they waited for it.
    pub(super) fn news_taken<'a>(&self, boss: &str, about: impl Iterator<Item = &'a str>) {
        let mut all = self.news.lock();
        let Some(news) = all.get_mut(boss) else {
            return;
        };
        let now = Utc::now();
        for about in about {
            if let Some(latest) = news.latest.get_mut(about) {
                latest.used = now;
            }
        }
    }

    /// Takes out of `triggers` for `boss` the news that newer news replaced.
    pub(super) fn drop_replaced(&self, boss: &str, triggers: &mut Vec<Trigger>) {
        let all = self.news.lock();
        let Some(news) = all.get(boss) else {
            return;
        };
        triggers.retain(|t| {
            let replaced = news.replaced(t);
            if replaced {
                tracing::info!(%boss, line = %t.line, "newer news took this one's place: it isn't told");
            }
            !replaced
        });
    }

    /// Takes out of `triggers` for `boss` the news that newer news replaced,
    /// or that no longer holds.
    pub(super) async fn drop_stale(&self, boss: &str, triggers: &mut Vec<Trigger>) {
        self.drop_replaced(boss, triggers);
        for t in std::mem::take(triggers) {
            let at = {
                let mut all = self.news.lock();
                all.get_mut(boss)
                    .and_then(|n| n.of(&t))
                    .filter(|l| l.line == first_told(&t))
                    .map(|l| l.at)
            };
            let holds = match at {
                Some(at) => self.still_holds(t.about.as_deref(), at).await,
                None => true,
            };
            if holds {
                triggers.push(t);
            } else {
                tracing::info!(%boss, line = %t.line, "news that no longer holds isn't told");
            }
        }
    }

    /// Whether news of `at` still holds, by what it is `about`: what can't
    /// be told, or read, does.
    pub(super) async fn still_holds(&self, about: Option<&str>, at: DateTime<Utc>) -> bool {
        use AssignmentState::{Cancelled, Done, Lapsed, Open, Superseded};
        if let Some(about) = about {
            if let Some(still) = self.still_to_see_to(about).await {
                return still;
            }
        }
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

    /// Whether `t` is news for `boss`, told again from here when its turn
    /// fails.
    pub(super) fn is_news(&self, boss: &str, t: &Trigger) -> bool {
        let all = self.news.lock();
        all.get(boss).is_some_and(|n| {
            t.about
                .as_ref()
                .is_some_and(|about| n.latest.contains_key(about))
        })
    }

    /// The news of `triggers`, whose check-in gave `boss` no answer (`why`),
    /// waits to be told again: not what failed too often, nor what newer
    /// news replaced meanwhile.
    pub(super) fn news_failed(&self, boss: &str, triggers: Vec<Trigger>, why: Unanswered) {
        let mut again = Vec::new();
        let mut minutes = TOLD_AGAIN.0;
        {
            let mut all = self.news.lock();
            let Some(news) = all.get_mut(boss) else {
                return;
            };
            for mut t in triggers {
                let Some(latest) = news.of(&t) else {
                    continue;
                };
                if why == Unanswered::Failed {
                    latest.failed += 1;
                }
                if latest.failed >= MAX_FAILED {
                    tracing::warn!(%boss, line = %t.line, failed = latest.failed, "news is let go: each turn it was told in failed");
                    continue;
                }
                if unmarked(&t.line).1 {
                    minutes = TOLD_AGAIN.1;
                }
                t.line = marked(&t.line, why);
                // Desk's own look by now: never past the person's Stop.
                t.routine = true;
                again.push(t);
            }
        }
        self.news_waits(boss, again, minutes);
    }

    /// The news of `triggers` waits here, for `minutes`, or as long as what
    /// waits here already does: the pace is the boss's, not each item's.
    pub(super) fn news_waits(&self, boss: &str, triggers: Vec<Trigger>, minutes: u32) {
        let mut all = self.news.lock();
        let Some(news) = all.get_mut(boss) else {
            return;
        };
        let now = Utc::now();
        let mut came = Vec::new();
        for t in triggers {
            if let Some(latest) = news.of(&t) {
                latest.used = now;
                tracing::info!(%boss, line = %t.line, minutes, "news waits to be told");
                came.push(t);
            }
        }
        if came.is_empty() {
            return;
        }
        if news.waiting.is_empty() || minutes == TOLD_AGAIN.1 {
            news.due = Some(Instant::now() + self.timing.minute * minutes);
        }
        news.waiting.extend(came);
        news.came.notify_one();
        // One tells a boss's news at a time; one that panicked is followed
        // by another.
        if news.telling.as_ref().is_none_or(JoinHandle::is_finished) {
            let (me, came) = (self.me.clone(), Arc::clone(&news.came));
            let telling = tell(me, boss.to_string(), came, self.timing.minute);
            news.telling = Some(tokio::spawn(telling));
        }
    }

    /// How long until `boss` is told what waits here; none once nothing
    /// does, and what tells it is done.
    fn news_due(&self, boss: &str) -> Option<Duration> {
        let mut all = self.news.lock();
        let news = all.get_mut(boss)?;
        if news.waiting.is_empty() {
            news.telling = None;
            return None;
        }
        let due = news.due.unwrap_or_else(Instant::now);
        Some(due.saturating_duration_since(Instant::now()))
    }

    /// Whether `boss` may be told now, as the wake loop would check in:
    /// Desk's breaker doesn't hold it, its check-ins aren't spent, and the
    /// person isn't typing to it where the check-in would speak.
    async fn news_open(&self, boss: &str, o: &Oversight) -> bool {
        let quiet = self.level_now(boss, o).0.acts() && o.updates.enabled;
        let typing = !quiet && self.typing_release(boss).is_some();
        if typing || self.desk.agent_held(boss).is_some() {
            return false;
        }
        matches!(self.budget(boss, o).await, Ok(Budget::Open))
    }

    /// Tells `service`'s boss, whose mind is held unless it is told by a
    /// notice, all that waits here, in one check-in: what was told, and why
    /// it got no answer.
    async fn tell_waiting(
        &self,
        service: &Arc<AgentService>,
        o: Oversight,
    ) -> (Vec<Trigger>, Result<(), Unanswered>) {
        let boss = service.agent_id.as_str();
        let seen = self.desk.seen_by(&o.scope);
        let mut due = {
            let mut all = self.news.lock();
            all.get_mut(boss)
                .map(|n| std::mem::take(&mut n.waiting))
                .unwrap_or_default()
        };
        // News of no session that came while its boss was gone is the boss's
        // own group's (`CrewHub::news_about`), or the wake loop, handed it,
        // would take it for another boss's.
        for t in due.iter_mut().filter(|t| t.group.is_none()) {
            t.group = self.boss_group(service, &o);
        }
        // What waited of a group that has since become another's boundary is
        // not its any more.
        due.retain(|t| t.group.is_none() || seen.sees(t.group.as_deref()));
        if due.is_empty() {
            return (due, Ok(()));
        }
        let told = self.woken(Arc::clone(service), o, due.clone()).await;
        (due, told)
    }

    /// All that was said to `boss` was said `by` longer ago, for tests.
    #[cfg(test)]
    pub(super) fn news_aged(&self, boss: &str, by: chrono::Duration) {
        if let Some(news) = self.news.lock().get_mut(boss) {
            for latest in news.latest.values_mut() {
                latest.used -= by;
            }
        }
    }

    /// Whether no news waits here for `boss`, nor is being told it from
    /// here, for tests.
    #[cfg(test)]
    pub(super) fn news_settled(&self, boss: &str) -> bool {
        let all = self.news.lock();
        all.get(boss).is_none_or(|n| {
            n.waiting.is_empty() && n.telling.as_ref().is_none_or(JoinHandle::is_finished)
        })
    }
}

/// Tells `boss` the news that waits for it here, until none does. Holds the
/// crew only while it tells: what still waits never keeps it alive.
async fn tell(me: Weak<CrewHub>, boss: String, came: Arc<Notify>, minute: Duration) {
    let mut misses = 0;
    loop {
        let Some(crew) = me.upgrade() else {
            return;
        };
        let Some(wait) = crew.news_due(&boss) else {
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
        // A notice waits for nothing: its own turn does.
        if !crew.orchestrates(&boss) {
            crew.yield_to_person(&boss).await;
        }
        let notices = crew.orchestrates(&boss);
        let Some((service, o)) = crew
            .overseer_named(&boss)
            .filter(|_| notices || crew.runs_classic(&boss))
        else {
            // Gone for a moment (a config reloading) or for good, as its
            // notices take it (`super::orchestrator`).
            misses += 1;
            if misses < MAX_MISSES && crew.state.registry.get(&boss).is_some() {
                drop(crew);
                tokio::time::sleep(minute).await;
                continue;
            }
            let mut all = crew.news.lock();
            if let Some(news) = all.get_mut(&boss) {
                let gone = std::mem::take(&mut news.waiting).len();
                news.telling = None;
                tracing::warn!(%boss, gone, "news for a boss that no longer takes check-ins here is let go");
            }
            return;
        };
        misses = 0;
        if !notices && !crew.news_open(&boss, &o).await {
            if let Some(news) = crew.news.lock().get_mut(&boss) {
                news.due = Some(Instant::now() + minute);
            }
            continue;
        }
        let telling = crew.tell_waiting(&service, o);
        let (told, answer) = match notices {
            true => telling.await,
            false => crew.with_mind(&boss, "a check-in", telling).await,
        };
        match answer {
            Ok(()) => {}
            Err(Unanswered::Stopped) => {
                tracing::info!(%boss, news = told.len(), "the person stopped the turn that told the boss its news: it isn't told again");
            }
            Err(Unanswered::Held) => crew.after_the_dms_turn(&service, told).await,
            Err(why) => crew.news_failed(&boss, told, why),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn about(about: &str, line: &str) -> Trigger {
        Trigger {
            about: Some(about.into()),
            ..Trigger::line(line.into())
        }
    }

    #[test]
    fn only_what_newer_news_replaced_is_dropped() {
        let (older, newer) = (
            about("unreceived:1", "lost"),
            about("unreceived:1", "found"),
        );
        let mut news = News::default();
        let none = HashSet::new();
        news.begun(&older, Utc::now(), &none);
        news.waiting.push(older.clone());
        assert!(!news.replaced(&older));

        news.begun(&newer, Utc::now(), &none);
        assert!(news.replaced(&older));
        assert!(news.of(&older).is_none(), "its failure isn't the newer's");
        assert!(news.waiting.is_empty(), "nor does it wait on");
        for why in [Unanswered::NotRun, Unanswered::Failed] {
            let again = about("unreceived:1", &marked("lost", why));
            assert!(news.replaced(&again), "marked as told again");
        }
        assert!(!news.replaced(&newer));
        assert!(!news.replaced(&about("unreceived:1", "a look's own line")));
        assert!(!news.replaced(&about("unreceived:2", "lost")));
        assert!(!news.replaced(&Trigger::line("lost".into())));

        // The same news once more is the newest.
        news.begun(&older, Utc::now(), &none);
        assert!(!news.replaced(&older));
        assert!(news.replaced(&newer));
    }

    #[test]
    fn what_was_said_is_let_go_after_a_day_unless_it_still_waits() {
        let [told, here, notice, next] =
            ["told", "here", "notice", "next"].map(|of| about(of, "a line"));
        let (none, queued) = (HashSet::new(), HashSet::from(["notice".to_string()]));
        let mut news = News::default();
        let then = Utc::now();
        for t in [&told, &here, &notice] {
            news.begun(t, then, &none);
        }
        news.waiting.push(here.clone());

        news.begun(&next, then + KEPT_FOR / 2, &none);
        assert!(news.of(&told).is_some(), "within the day");
        news.begun(&next, then + KEPT_FOR, &queued);
        assert!(news.of(&told).is_none(), "nothing waits on it");
        assert!(news.of(&here).is_some(), "it waits here");
        assert!(news.of(&notice).is_some(), "a notice of it waits");
    }
}
