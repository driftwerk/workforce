//! How alive a boss's turn is across its rounds (DW-979): when it was last
//! heard and last began a step, the tools it runs, whether the person's
//! words wait on it, and what Desk is shown of it once it has said nothing
//! for a while. Pure: every reading is at the time it is handed.

use std::time::Duration;

use chrono::{DateTime, Utc};
use workforce_agent::runner::ProgressEvent;
use workforce_core::desk::Doing;

/// How long a turn the person's words wait on may go unheard, no tool of
/// its running, before it is cut so a fresh turn answers them: well past a
/// model call's first token on a warm transcript. As long, too, as it may
/// step on without taking them.
pub(crate) const ANSWER_QUIET: Duration = Duration::from_secs(60);
/// How long any turn may go unheard, no tool of its running, before it is
/// cut as stalled: what Desk calls stuck.
pub(crate) const STALL: Duration = Duration::from_secs(3 * 60);
/// How long a turn says nothing the person can read before Desk is shown
/// what it is doing.
pub(crate) const SHOW_QUIET: Duration = Duration::from_secs(2 * 60);
/// How lately a turn was heard for its model to read as at work.
const THINKING: Duration = Duration::from_secs(30);

/// Why a turn is cut.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Cut {
    /// The person's words wait on it, while it is silent or steps on
    /// without taking them.
    ToAnswer,
    Stalled,
}

#[derive(Debug, Clone)]
pub(crate) struct Liveness {
    /// When it was last heard, or as good as: a model call the CLI tries
    /// again counts as heard until its wait is over.
    heard: DateTime<Utc>,
    /// When it last said words the person can read.
    said: DateTime<Utc>,
    /// Since when its model has been at work on its current step.
    busy: DateTime<Utc>,
    /// When its model last began a step.
    stepped: Option<DateTime<Utc>>,
    /// The tools it runs now, each with when it started.
    tools: Vec<(String, DateTime<Utc>)>,
    /// Since when the person's words, given mid-run, have waited on it.
    waiting: Option<DateTime<Utc>>,
    /// It compacts its transcript, which says nothing until it is done.
    compacting: bool,
}

fn at_least(span: chrono::TimeDelta, least: Duration) -> bool {
    span.to_std().is_ok_and(|span| span >= least)
}

impl Liveness {
    /// A turn begun at `now`.
    pub(crate) fn new(now: DateTime<Utc>) -> Self {
        Self {
            heard: now,
            said: now,
            busy: now,
            stepped: None,
            tools: Vec::new(),
            waiting: None,
            compacting: false,
        }
    }

    /// The turn went live at `now`: heard then, whatever it waited on
    /// before, with the person's words it was given still waiting.
    pub(crate) fn begin(&mut self, now: DateTime<Utc>) {
        *self = Self {
            waiting: self.waiting,
            ..Self::new(now)
        };
    }

    /// Hears `event` of the turn at `now`. A model call follows its tools'
    /// results and any compaction, so it ends every tool a round left
    /// running, and the compaction.
    pub(crate) fn hear(&mut self, event: &ProgressEvent, now: DateTime<Utc>) {
        self.heard = self.heard.max(now);
        match event {
            ProgressEvent::LlmCall { .. } => {
                self.tools.clear();
                self.compacting = false;
                self.busy = now;
                self.stepped = Some(now);
            }
            ProgressEvent::CompactStart => {
                self.compacting = true;
                self.busy = now;
            }
            ProgressEvent::CompactEnd => self.compacting = false,
            ProgressEvent::ToolStart { name, .. } => self.tools.push((name.clone(), now)),
            ProgressEvent::ToolEnd { name, .. } => {
                if let Some(at) = self.tools.iter().position(|(n, _)| n == name) {
                    self.tools.remove(at);
                }
                self.busy = now;
            }
            ProgressEvent::StreamDelta { .. } | ProgressEvent::Response { .. } => self.said = now,
            ProgressEvent::InjectedMessage { .. } => self.waiting = None,
            ProgressEvent::RateLimited { wait_secs, .. } => {
                let wait =
                    chrono::TimeDelta::seconds(i64::try_from(*wait_secs).unwrap_or(i64::MAX));
                self.heard = self.heard.max(now.checked_add_signed(wait).unwrap_or(now));
            }
            _ => {}
        }
    }

    /// The person's words were given to the turn mid-run at `now`.
    pub(crate) fn given(&mut self, now: DateTime<Utc>) {
        self.waiting.get_or_insert(now);
    }

    /// Why the turn is cut at `now`, if it is: never while a tool of its
    /// runs, which answers to its own timeout, or while it compacts. The
    /// person's words cut it once it is silent for [`ANSWER_QUIET`], or
    /// begins a step that long after they were given without taking them:
    /// a run that takes no input mid-run sweeps on otherwise.
    pub(crate) fn cut(&self, now: DateTime<Utc>) -> Option<Cut> {
        if !self.tools.is_empty() || self.compacting {
            return None;
        }
        let quiet = now - self.heard;
        let stepped_past = |since| {
            self.stepped
                .is_some_and(|stepped| at_least(stepped - since, ANSWER_QUIET))
        };
        match self.waiting {
            Some(since) if at_least(quiet, ANSWER_QUIET) || stepped_past(since) => {
                Some(Cut::ToAnswer)
            }
            _ if at_least(quiet, STALL) => Some(Cut::Stalled),
            _ => None,
        }
    }

    /// What the turn is doing at `now`, once it has said nothing the person
    /// can read for [`SHOW_QUIET`].
    pub(crate) fn doing(&self, now: DateTime<Utc>) -> Option<Doing> {
        if !at_least(now - self.said, SHOW_QUIET) {
            return None;
        }
        Some(match self.tools.last() {
            Some((tool, since)) => Doing::Tool {
                tool: tool.clone(),
                since: *since,
            },
            None if self.compacting || !at_least(now - self.heard, THINKING) => Doing::Thinking {
                since: self.busy.max(self.said),
            },
            None => Doing::Quiet { since: self.heard },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(secs: i64) -> DateTime<Utc> {
        DateTime::<Utc>::UNIX_EPOCH + chrono::TimeDelta::seconds(secs)
    }

    fn secs(d: Duration) -> i64 {
        i64::try_from(d.as_secs()).unwrap()
    }

    fn tool(name: &str) -> ProgressEvent {
        ProgressEvent::ToolStart {
            name: name.into(),
            round: 1,
            detail: String::new(),
        }
    }

    fn ended(name: &str) -> ProgressEvent {
        ProgressEvent::ToolEnd {
            name: name.into(),
            success: true,
            duration_ms: 1,
            round: 1,
        }
    }

    #[test]
    fn a_silent_turn_is_cut_sooner_when_the_persons_words_wait_on_it() {
        let mut l = Liveness::new(at(0));
        assert_eq!(l.cut(at(secs(STALL) - 1)), None);
        assert_eq!(l.cut(at(secs(STALL))), Some(Cut::Stalled));

        l.given(at(10));
        assert_eq!(l.cut(at(secs(ANSWER_QUIET) - 1)), None);
        assert_eq!(l.cut(at(secs(ANSWER_QUIET))), Some(Cut::ToAnswer));

        l.hear(&ProgressEvent::Thinking, at(50));
        assert_eq!(
            l.cut(at(50 + secs(ANSWER_QUIET) - 1)),
            None,
            "each beat puts it off"
        );
    }

    #[test]
    fn a_turn_is_heard_from_when_it_goes_live_with_the_words_given_it_still_waiting() {
        let mut l = Liveness::new(at(0));
        l.given(at(1));
        l.begin(at(500));
        assert_eq!(l.cut(at(500 + secs(ANSWER_QUIET) - 1)), None);
        assert_eq!(l.cut(at(500 + secs(ANSWER_QUIET))), Some(Cut::ToAnswer));
    }

    #[test]
    fn a_tool_running_holds_any_cut_off_until_it_ends_or_a_model_call_follows() {
        let mut l = Liveness::new(at(0));
        l.given(at(0));
        l.hear(&tool("crew.wait"), at(1));
        assert_eq!(l.cut(at(10 * secs(STALL))), None, "however long it runs");

        l.hear(&ended("crew.wait"), at(100));
        assert_eq!(l.cut(at(100 + secs(ANSWER_QUIET))), Some(Cut::ToAnswer));

        l.hear(&tool("crew.read"), at(200));
        l.hear(&ProgressEvent::LlmCall { round: 2 }, at(201));
        assert_eq!(
            l.cut(at(201 + secs(ANSWER_QUIET))),
            Some(Cut::ToAnswer),
            "a round's abandoned tool never keeps it alive"
        );
    }

    #[test]
    fn a_turn_compacting_its_transcript_is_never_cut_and_reads_as_at_work() {
        let mut l = Liveness::new(at(0));
        l.given(at(0));
        l.hear(&ProgressEvent::CompactStart, at(1));
        assert_eq!(l.cut(at(10 * secs(STALL))), None);
        assert_eq!(
            l.doing(at(10 * secs(STALL))),
            Some(Doing::Thinking { since: at(1) })
        );
        l.hear(&ProgressEvent::CompactEnd, at(400));
        assert_eq!(l.cut(at(400 + secs(ANSWER_QUIET))), Some(Cut::ToAnswer));
    }

    #[test]
    fn the_person_s_words_stop_waiting_once_the_turn_takes_them() {
        let mut l = Liveness::new(at(0));
        l.given(at(0));
        l.hear(&ProgressEvent::InjectedMessage { count: 1 }, at(5));
        assert_eq!(l.cut(at(5 + secs(ANSWER_QUIET))), None);
        assert_eq!(l.cut(at(5 + secs(STALL))), Some(Cut::Stalled));
    }

    #[test]
    fn a_busy_turn_stepping_on_without_taking_the_person_s_words_is_cut_at_its_next_step() {
        let quiet = secs(ANSWER_QUIET);
        let call = |round| ProgressEvent::LlmCall { round };
        let mut l = Liveness::new(at(0));
        l.given(at(10));
        l.hear(&call(1), at(30));
        l.hear(&tool("crew.sessions"), at(31));
        l.hear(&ended("crew.sessions"), at(10 + quiet));
        assert_eq!(l.cut(at(10 + quiet)), None, "busy, and no step since");
        l.hear(&call(2), at(10 + quiet + 1));
        l.hear(&tool("crew.read"), at(10 + quiet + 2));
        assert_eq!(l.cut(at(10 + quiet + 3)), None, "a tool of its runs");
        l.hear(&ended("crew.read"), at(10 + quiet + 4));
        assert_eq!(l.cut(at(10 + quiet + 4)), Some(Cut::ToAnswer));

        let mut taken = Liveness::new(at(0));
        taken.given(at(10));
        taken.hear(&ProgressEvent::InjectedMessage { count: 1 }, at(10 + quiet));
        taken.hear(&call(2), at(10 + quiet + 1));
        assert_eq!(
            taken.cut(at(10 + quiet + 2)),
            None,
            "the words it took first are answered in it"
        );

        let mut before = Liveness::new(at(0));
        before.hear(&call(1), at(200));
        before.given(at(201));
        assert_eq!(
            before.cut(at(202)),
            None,
            "a step before the words counts for none"
        );
    }

    #[test]
    fn a_model_call_tried_again_is_heard_until_its_wait_is_over() {
        let mut l = Liveness::new(at(0));
        l.hear(
            &ProgressEvent::RateLimited {
                wait_secs: 120,
                attempt: 3,
            },
            at(10),
        );
        assert_eq!(l.cut(at(130 + secs(STALL) - 1)), None);
        assert_eq!(l.cut(at(130 + secs(STALL))), Some(Cut::Stalled));
    }

    #[test]
    fn what_it_is_doing_is_shown_only_once_it_has_said_nothing_for_a_while() {
        let show = secs(SHOW_QUIET);
        let mut l = Liveness::new(at(0));
        l.hear(
            &ProgressEvent::StreamDelta {
                text: "On it.".into(),
            },
            at(5),
        );
        assert_eq!(l.doing(at(5 + show - 1)), None);

        l.hear(&ProgressEvent::Thinking, at(show));
        assert_eq!(
            l.doing(at(5 + show)),
            Some(Doing::Thinking { since: at(5) })
        );

        l.hear(&tool("crew.sessions"), at(show + 10));
        assert_eq!(
            l.doing(at(show + 400)),
            Some(Doing::Tool {
                tool: "crew.sessions".into(),
                since: at(show + 10)
            })
        );

        l.hear(&ended("crew.sessions"), at(show + 500));
        assert_eq!(
            l.doing(at(show + 600)),
            Some(Doing::Quiet {
                since: at(show + 500)
            })
        );
    }
}
