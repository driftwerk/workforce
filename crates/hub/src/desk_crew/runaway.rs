//! A boss's own turns stopped as a runaway, as the person meets it.
//!
//! The plan guard stops background work using far more of a plan than it
//! usually does. For a boss's own turns the person is asked once a stop,
//! whichever check made it, whether to resume them now; Desk answers, never
//! the boss, and the ask closes once the stop ends.

use chrono::{DateTime, Utc};
use workforce_common::work_use::Work;
use workforce_desk::open_item::{ClosedBy, NewItem, OpenItem, OpenKind};
use workforce_desk::open_item_store::Opened;

use super::CrewHub;
use crate::hub_core::plan_guard::{PlanGuard, Stop};
use crate::serve::AgentService;

const RESUME: &str = "Resume now";
const LEAVE: &str = "Leave it";
const KEY_PREFIX: &str = "runaway:";
/// Why the boss leaves the stop to the person, at any level.
const CANT_DECIDE: &str = "Only you can resume work the plan guard paused.";

/// The person's answer to a runaway ask.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Answer {
    Resume,
    Leave,
}

/// The key of the ask about `work_key`'s stop that began `at`.
fn runaway_key(work_key: &str, at: DateTime<Utc>) -> Option<String> {
    Some(format!(
        "{KEY_PREFIX}{work_key}:{}",
        at.timestamp_nanos_opt()?
    ))
}

/// The work and the stop's beginning a runaway ask's `key` is about.
fn stop_asked(key: &str) -> Option<(&str, DateTime<Utc>)> {
    let (work, at) = key.strip_prefix(KEY_PREFIX)?.rsplit_once(':')?;
    Some((work, DateTime::from_timestamp_nanos(at.parse().ok()?)))
}

/// Whether `key` is a runaway ask's.
pub(super) fn asks_of(key: &str) -> bool {
    stop_asked(key).is_some()
}

/// What `answer` to `item` says, when `item` asks about a runaway and
/// `answer` is one of its options.
fn answer_of(item: &OpenItem, answer: &str) -> Option<Answer> {
    stop_asked(&item.dedupe_key)?;
    let offered = item
        .options
        .iter()
        .map(|o| o.trim())
        .find(|o| o.eq_ignore_ascii_case(answer.trim()))?;
    [(RESUME, Answer::Resume), (LEAVE, Answer::Leave)]
        .into_iter()
        .find(|(label, _)| label.eq_ignore_ascii_case(offered))
        .map(|(_, a)| a)
}

/// Whether `answer` to `item` is the person's word on a runaway, which Desk
/// acts on, never the boss.
pub(super) fn answers(item: &OpenItem, answer: &str) -> bool {
    answer_of(item, answer).is_some()
}

/// Whether `answer` to `item` resumes what was stopped.
pub(super) fn resumes(item: &OpenItem, answer: &str) -> bool {
    answer_of(item, answer) == Some(Answer::Resume)
}

/// The one line the person is asked when `work` is stopped.
fn asked_line(work: &Work) -> String {
    format!(
        "I paused {} for using far more of your plan than usual.",
        work.label
    )
}

/// What the person is told in full when `stop` pauses the work.
fn asked_words(stop: &Stop, now: DateTime<Utc>, tz: chrono_tz::Tz) -> String {
    format!(
        "{} It goes on by itself at {}, or now if you resume it.",
        stop.why,
        super::plan_limit::at_time(stop.until, now, tz)
    )
}

impl CrewHub {
    /// Asks the person, once a stop, whether to resume `work` (a boss's own
    /// turns), when the plan guard has it stopped as a runaway.
    pub(super) async fn tell_stopped(&self, service: &AgentService, work: &Work) {
        let now = Utc::now();
        let Some(stop) = service.cost_governor.plan_guard().stop_of(&work.key, now) else {
            return;
        };
        let Some(key) = runaway_key(&work.key, stop.at) else {
            return;
        };
        let boss = service.agent_id.as_str();
        let store = self.desk.store();
        match store.item_ever_keyed(boss, &key).await {
            Ok(false) => {}
            Ok(true) => return,
            Err(e) => {
                tracing::info!(error = %e, "whether a boss's runaway stop was said couldn't be read");
                return;
            }
        }
        let mut new = NewItem::ask(
            boss,
            OpenKind::Ask,
            None,
            &asked_words(&stop, now, self.desk.timezone()),
        );
        new.dedupe_key = key;
        new.layout.question = Some(asked_line(work));
        new.options = vec![RESUME.into(), LEAVE.into()];
        new.cant_decide = Some(CANT_DECIDE.into());
        new.holding_up = Some(format!(
            "{}'s check-ins, notices and wake-ups",
            super::name_of(service)
        ));
        match store.item_open(&new).await {
            Ok(Opened::New(i)) => {
                self.post_item(boss, &i, super::items::needs_you(&i), Vec::new())
                    .await;
            }
            Ok(Opened::Again(_)) => {}
            Err(e) => {
                tracing::warn!(error = %format!("{e:#}"), "asking the person about a boss's runaway stop failed")
            }
        }
    }

    /// [`Self::tell_stopped`] once a boss's own turn ran, a stop a check
    /// inside it made said at once.
    pub(super) async fn tell_if_stopped(&self, service: &AgentService, work: Option<&Work>) {
        if let Some(work) = work {
            self.tell_stopped(service, work).await;
        }
    }

    /// The plan guard `boss` is judged by.
    fn guard_of(&self, boss: &str) -> Option<std::sync::Arc<PlanGuard>> {
        self.overseer_named(boss)
            .map(|(s, _)| std::sync::Arc::clone(s.cost_governor.plan_guard()))
    }

    /// What the person is told of their `answer` to `closed`, a runaway ask
    /// they settled: none when it asks nothing of a runaway.
    pub(super) fn runaway_answer(&self, closed: &OpenItem, answer: &str) -> Option<String> {
        let answer = answer_of(closed, answer)?;
        let (work, at) = stop_asked(&closed.dedupe_key)?;
        let guard = self.guard_of(&closed.boss);
        if answer == Answer::Resume && guard.as_ref().is_some_and(|g| g.release_stop(work, at)) {
            return Some("Resumed: it goes on with its next check-in or notice.".into());
        }
        let now = Utc::now();
        let until = |s: &Stop| super::plan_limit::at_time(s.until, now, self.desk.timezone());
        Some(match guard.and_then(|g| g.stop_of(work, now)) {
            None => "It had already gone on.".into(),
            Some(s) if s.at != at => format!(
                "It's still paused, under a newer stop: it goes on by itself at {}.",
                until(&s)
            ),
            Some(s) => format!("Left paused: it goes on by itself at {}.", until(&s)),
        })
    }

    /// Whether `i`, a runaway ask, is past: its stop is no longer the plan
    /// guard's (lapsed, released, or forgotten by a restart).
    pub(super) fn runaway_ask_past(&self, i: &OpenItem) -> Option<Option<(ClosedBy, String)>> {
        let (work, at) = stop_asked(&i.dedupe_key)?;
        let current = self
            .guard_of(&i.boss)
            .and_then(|g| g.stop_of(work, Utc::now()))
            .is_some_and(|s| s.at == at);
        Some((!current).then(|| (ClosedBy::Lapsed, "It went on by itself.".into())))
    }
}

#[cfg(test)]
mod tests {
    use super::super::plan_limit::tests::ask;
    use super::*;

    fn at(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().to_utc()
    }

    #[test]
    fn the_key_names_the_work_and_its_stop() {
        let stopped = at("2026-11-24T17:14:05.123456789Z");
        let key = runaway_key("boss:atlas:p1", stopped).unwrap();
        assert_eq!(stop_asked(&key), Some(("boss:atlas:p1", stopped)));
        assert_eq!(stop_asked("plan-limit:x:y"), None);
        assert_eq!(stop_asked("runaway:boss:atlas:p1:soon"), None);
    }

    #[test]
    fn only_an_option_a_runaway_ask_offers_is_read_as_its_answer() {
        let key = runaway_key("boss:atlas:p1", at("2026-11-24T17:14:00Z")).unwrap();
        let item = ask(&key, &[RESUME, LEAVE]);
        assert_eq!(answer_of(&item, "resume now"), Some(Answer::Resume));
        assert_eq!(answer_of(&item, " Leave it "), Some(Answer::Leave));
        assert_eq!(answer_of(&item, "Resume"), None);
        assert_eq!(answer_of(&ask(&key, &[RESUME]), LEAVE), None);
        assert!(!answers(&ask("other", &[RESUME, LEAVE]), RESUME));
        assert!(resumes(&item, RESUME));
        assert!(!resumes(&item, LEAVE));
    }

    #[test]
    fn the_one_line_says_what_was_paused_and_why() {
        assert_eq!(
            asked_line(&Work::boss("atlas", "p1", "Atlas")),
            "I paused Atlas's own turns for using far more of your plan than usual."
        );
    }

    #[test]
    fn the_person_is_told_what_stopped_and_when_it_goes_on() {
        let now = at("2026-11-24T17:14:00Z");
        let stop = Stop {
            at: now,
            until: now + chrono::Duration::hours(1),
            why: "Atlas's own turns used 4.2% of your weekly ChatGPT plan in the last hour. I've paused it.".into(),
        };
        assert_eq!(
            asked_words(&stop, now, chrono_tz::UTC),
            "Atlas's own turns used 4.2% of your weekly ChatGPT plan in the last hour. I've paused it. It goes on by itself at 18:14, or now if you resume it."
        );
    }
}
