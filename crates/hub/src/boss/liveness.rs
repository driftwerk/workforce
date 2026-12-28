//! How alive a boss's turn is across its rounds (DW-979): when it was last
//! heard, the tools it runs, and what Desk is shown of it once it has said
//! nothing for a while. Pure: every reading is at the time it is handed.
//! The person's words never cut it (DW-1098): they join it, and a quick
//! reply answers them meanwhile ([`crate::quick_reply`]).

use std::time::Duration;

use chrono::{DateTime, Utc};
use workforce_agent::runner::ProgressEvent;
use workforce_core::desk::Doing;

/// How long any turn may go unheard, no tool of its running, before it is
/// cut as stalled: what Desk calls stuck. The sessions store's
/// `TURN_END_WAIT` is held under it.
pub(crate) const STALL: Duration = Duration::from_secs(3 * 60);
/// How long a turn says nothing the person can read before Desk is shown
/// what it is doing.
pub(crate) const SHOW_QUIET: Duration = Duration::from_secs(2 * 60);
/// How lately a turn was heard for its model to read as at work.
const THINKING: Duration = Duration::from_secs(30);

#[derive(Debug, Clone)]
pub(crate) struct Liveness {
    /// When it was last heard, or as good as: a model call the CLI tries
    /// again counts as heard until its wait is over.
    heard: DateTime<Utc>,
    /// When it last said words the person can read.
    said: DateTime<Utc>,
    /// Since when its model has been at work on its current step.
    busy: DateTime<Utc>,
    /// The tools it runs now, each with when it started.
    tools: Vec<(String, DateTime<Utc>)>,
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
            tools: Vec::new(),
            compacting: false,
        }
    }

    /// The turn went live at `now`: heard then, whatever it waited on
    /// before.
    pub(crate) fn begin(&mut self, now: DateTime<Utc>) {
        *self = Self::new(now);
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
            ProgressEvent::RateLimited { wait_secs, .. } => {
                let wait =
                    chrono::TimeDelta::seconds(i64::try_from(*wait_secs).unwrap_or(i64::MAX));
                self.heard = self.heard.max(now.checked_add_signed(wait).unwrap_or(now));
            }
            _ => {}
        }
    }

    /// Whether the turn has stalled at `now`: unheard for [`STALL`], never
    /// while a tool of its runs, which answers to its own timeout, or while
    /// it compacts.
    pub(crate) fn stalled(&self, now: DateTime<Utc>) -> bool {
        self.tools.is_empty() && !self.compacting && at_least(now - self.heard, STALL)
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
    fn a_turn_is_cut_only_once_it_has_stalled_and_each_beat_puts_that_off() {
        let mut l = Liveness::new(at(0));
        assert!(!l.stalled(at(secs(STALL) - 1)));
        assert!(l.stalled(at(secs(STALL))));

        l.hear(&ProgressEvent::Thinking, at(50));
        assert!(
            !l.stalled(at(50 + secs(STALL) - 1)),
            "each beat puts it off"
        );
        assert!(l.stalled(at(50 + secs(STALL))));
    }

    #[test]
    fn a_turn_is_heard_from_when_it_goes_live() {
        let mut l = Liveness::new(at(0));
        l.begin(at(500));
        assert!(!l.stalled(at(500 + secs(STALL) - 1)));
        assert!(l.stalled(at(500 + secs(STALL))));
    }

    #[test]
    fn a_tool_running_holds_a_stall_off_until_it_ends_or_a_model_call_follows() {
        let mut l = Liveness::new(at(0));
        l.hear(&tool("crew.wait"), at(1));
        assert!(!l.stalled(at(10 * secs(STALL))), "however long it runs");

        l.hear(&ended("crew.wait"), at(100));
        assert!(l.stalled(at(100 + secs(STALL))));

        l.hear(&tool("crew.read"), at(200));
        l.hear(&ProgressEvent::LlmCall { round: 2 }, at(201));
        assert!(
            l.stalled(at(201 + secs(STALL))),
            "a round's abandoned tool never keeps it alive"
        );
    }

    #[test]
    fn a_turn_compacting_its_transcript_is_never_cut_and_reads_as_at_work() {
        let mut l = Liveness::new(at(0));
        l.hear(&ProgressEvent::CompactStart, at(1));
        assert!(!l.stalled(at(10 * secs(STALL))));
        assert_eq!(
            l.doing(at(10 * secs(STALL))),
            Some(Doing::Thinking { since: at(1) })
        );
        l.hear(&ProgressEvent::CompactEnd, at(400));
        assert!(l.stalled(at(400 + secs(STALL))));
    }

    #[test]
    fn the_person_s_words_never_cut_a_turn_however_long_they_wait() {
        let mut l = Liveness::new(at(0));
        l.hear(&ProgressEvent::LlmCall { round: 1 }, at(10));
        l.hear(&ProgressEvent::InjectedMessage { count: 1 }, at(20));
        for step in 2..20 {
            l.hear(
                &ProgressEvent::LlmCall { round: step },
                at(i64::from(step) * 60),
            );
            assert!(!l.stalled(at(i64::from(step) * 60 + 59)), "step {step}");
        }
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
        assert!(!l.stalled(at(130 + secs(STALL) - 1)));
        assert!(l.stalled(at(130 + secs(STALL))));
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

    /// DW-1302: a turn whose end waits out a busy pool, and then the writes
    /// it waits on after its save (its journal cleared and its record ended,
    /// each held to the pool's borrow and connect waits) and its claim's
    /// release, is never cut as stalled meanwhile.
    #[cfg(feature = "postgres")]
    #[test]
    fn a_turns_end_waiting_on_a_busy_pool_stays_under_the_stall_cut() {
        let waits = workforce_postgres::PoolWaits::default();
        let write = waits.borrow + waits.connect;
        let ending = workforce_common::session_postgres::TURN_END_WAIT
            + write * 2
            + crate::session_turn_claim::RELEASE_AWAITED;
        assert!(ending < STALL, "{ending:?}");
    }
}
