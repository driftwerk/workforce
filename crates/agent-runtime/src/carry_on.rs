//! What a run does when it reaches its round cap, and how an answer says it
//! is blocked.
//!
//! An automated run summarises where it stopped; a conversation that is not
//! a person's own request answers from what it found. A person's request
//! never stops there while it has a pass left: it hands its work over in a
//! short working note and the hub carries it straight on in a fresh pass.
//! With none left it reports, plainly blocked, what it needs from them.

use crate::llm::anthropic::CACHE_BREAK_MARKER;

/// What leads an answer that cannot go on without the person.
pub const BLOCKED: &str = "Blocked:";

/// Something only the person can clear, and what they give to clear it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Blocked {
    pub what: String,
    pub need: String,
}

impl Blocked {
    pub fn new(what: impl Into<String>, need: impl Into<String>) -> Self {
        Self {
            what: what.into(),
            need: need.into(),
        }
    }

    /// The line an answer starts with.
    pub fn lead(&self) -> String {
        format!(
            "{BLOCKED} {} — I need {} from you.",
            self.what.trim().trim_end_matches('.'),
            self.need.trim().trim_end_matches('.')
        )
    }

    /// `answer`, led by this blocker unless it already says it is blocked.
    pub fn led(&self, answer: &str) -> String {
        match blocked_line(answer) {
            Some(_) => answer.to_string(),
            None if answer.trim().is_empty() => self.lead(),
            None => format!("{}\n\n{}", self.lead(), answer.trim_start()),
        }
    }
}

/// The line `answer` says it is blocked in, when it leads with one.
pub fn blocked_line(answer: &str) -> Option<&str> {
    answer
        .trim_start()
        .lines()
        .next()
        .filter(|line| line.starts_with(BLOCKED))
}

/// A person's request carrying on: the passes it has taken past its round
/// cap, the most it may take, and what the pass before did
/// ([`crate::follow_through::did`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pass {
    pub taken: u32,
    pub most: u32,
    pub last: Option<String>,
}

/// What stops a request whose pass only repeated what the one before did,
/// or whose calls all failed.
pub fn stuck() -> Blocked {
    Blocked::new(
        "I'm stuck: my last pass at this only repeated what the one before it did",
        "a pointer on how to get past it",
    )
}

/// What a run does once its round budget is spent.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum AtCap {
    /// An automated run: its last round may act, then it summarises where
    /// it stopped so the work can be resumed.
    #[default]
    Summarise,
    /// A conversation that is not a person's own request: its last round
    /// answers, and a reader who wants more says "continue".
    Answer,
    /// A person's request with a pass left: it works to the cap, then hands
    /// over in a working note and carries straight on.
    CarryOn(Pass),
    /// A person's request with no pass left: its last round answers, led by
    /// what blocks it from going on.
    Report(Blocked),
}

impl AtCap {
    /// What the run does now its rounds are spent after `calls`: a pass
    /// that did nothing new since the last reports it is stuck rather than
    /// carry on.
    pub fn spent(&self, calls: &[crate::runner::ToolInvocation]) -> Self {
        match self {
            Self::CarryOn(pass) => match crate::follow_through::did(calls) {
                Some(did) if pass.last.as_ref() != Some(&did) => self.clone(),
                _ => Self::Report(stuck()),
            },
            other => other.clone(),
        }
    }

    /// Whether a person waits on the run, as opposed to a job.
    pub fn is_interactive(&self) -> bool {
        !matches!(self, Self::Summarise)
    }

    /// Whether the run's last round answers rather than acts.
    pub fn answers_last_round(&self) -> bool {
        matches!(self, Self::Answer | Self::Report(_))
    }

    /// What stops a run that reports at its cap.
    pub fn blocker(&self) -> Option<&Blocked> {
        match self {
            Self::Report(blocked) => Some(blocked),
            _ => None,
        }
    }

    /// Whether the run goes on past its cap, so a round after the last is
    /// still one to work in.
    pub fn carries_on(&self) -> bool {
        matches!(self, Self::CarryOn(_))
    }

    /// The notice the run's last round is given; none for a run that
    /// carries on, which never winds down.
    pub fn wind_down(&self) -> Option<&'static str> {
        match self {
            Self::Summarise => Some(
                "[SYSTEM] You have reached your final execution round. \
                 After this response, you will not be able to use any \
                 more tools. Please: (1) finish or abandon your current \
                 tool operations, (2) summarize what you accomplished and \
                 what remains, (3) save any important state or artifacts. \
                 This is your last chance to use tools.",
            ),
            Self::Answer => Some(
                "[SYSTEM] This is your final round. Answer the user's question NOW, \
                 directly and completely, from everything you have learned above. Do \
                 not call tools — tool calls in this round will not be executed. Note \
                 explicitly anything you could not verify. If work remains, end by \
                 telling the user: \"If you want me to keep going, say 'continue'.\"",
            ),
            Self::Report(_) => Some(
                "[SYSTEM] This is your final round. Answer the user NOW, directly and \
                 completely, from everything you have learned above. Do not call tools \
                 — tool calls in this round will not be executed. Say plainly what is \
                 done, what you could not verify and exactly what is left.",
            ),
            Self::CarryOn(_) => None,
        }
    }

    /// The tool-less prompt the run's wrap-up is asked with once its
    /// `max_rounds` are spent. The banner joins as an uncached third segment
    /// so the stable prompt's cached segments are still read.
    pub fn wrapup_prompt(&self, system_prompt: &str, max_rounds: u32) -> String {
        let banner = format!(
            "{system_prompt}{CACHE_BREAK_MARKER}[SYSTEM — ROUND LIMIT REACHED]\n\
             You have used all {max_rounds} execution rounds"
        );
        match self {
            Self::Summarise => format!(
                "{banner}. You cannot use any more tools.\n\
                 Provide a concise summary of:\n\
                 1. What was accomplished\n\
                 2. What remains unfinished\n\
                 3. Any artifacts or state saved\n\
                 4. Exactly where you stopped so work can be resumed"
            ),
            Self::Answer => format!(
                "{banner} and cannot use any more tools.\n\
                 Using everything you learned above, ANSWER THE USER'S QUESTION now, as \
                 completely as the evidence allows. State plainly anything you could not \
                 verify. If work remains, end by telling the user: \"If you want me to \
                 keep going, say 'continue'.\""
            ),
            Self::Report(_) => format!(
                "{banner} and cannot use any more tools.\n\
                 Using everything you learned above, answer the user now, as completely as \
                 the evidence allows: what is done, what you could not verify, and exactly \
                 what is left."
            ),
            Self::CarryOn(_) => format!(
                "{banner} for this pass. You cannot use tools in this reply. The work is NOT \
                 over: a fresh pass carries it straight on after this note, with this \
                 conversation and its tool results.\n\
                 Write a short working note for the person, at most four lines: what is done \
                 so far and the exact next step you take. Do not ask them anything and do not \
                 present it as a final answer."
            ),
        }
    }

    /// The reply a run that spent its rounds gives, from its `wrapup`.
    pub fn ending(&self, wrapup: &str) -> String {
        match self {
            Self::Summarise | Self::Answer => wrapup.to_string(),
            Self::Report(blocked) => blocked.led(wrapup),
            Self::CarryOn(pass) => working_note(pass, wrapup),
        }
    }
}

/// What leads the note a pass that carries on shows the person.
const WORKING: &str = "_Still working on this:";

/// The note a pass that carries on shows the person.
pub fn working_note(pass: &Pass, handover: &str) -> String {
    let lead = format!(
        "{WORKING} carrying straight on by myself (pass {} of up to {})._",
        pass.taken + 2,
        pass.most + 1
    );
    match handover.trim() {
        "" => lead,
        handover => format!("{lead}\n\n{handover}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pass(taken: u32) -> Pass {
        Pass {
            taken,
            most: 6,
            last: None,
        }
    }

    fn every() -> [AtCap; 4] {
        [
            AtCap::Summarise,
            AtCap::Answer,
            AtCap::CarryOn(pass(0)),
            AtCap::Report(Blocked::new("x", "y")),
        ]
    }

    #[test]
    fn only_a_conversation_that_is_not_a_persons_request_offers_continue() {
        for at_cap in every() {
            let says = |text: &str| text.contains("say 'continue'");
            let offers =
                at_cap.wind_down().is_some_and(says) || says(&at_cap.wrapup_prompt("system", 5));
            assert_eq!(offers, at_cap == AtCap::Answer, "{at_cap:?}");
        }
    }

    #[test]
    fn the_wrapup_keeps_the_banner_in_its_own_segment() {
        let stable = format!("static{CACHE_BREAK_MARKER}semi");
        for at_cap in every() {
            let prompt = at_cap.wrapup_prompt(&stable, 5);
            let segments = crate::llm::anthropic::cache_segments(&prompt);
            assert_eq!(segments.len(), 3);
            assert_eq!(&segments[..2], ["static", "semi"]);
            assert!(segments[2].contains("ROUND LIMIT REACHED"));
        }
    }

    #[test]
    fn a_run_that_carries_on_never_winds_down_nor_answers_its_last_round() {
        let carry = AtCap::CarryOn(pass(2));
        assert!(carry.carries_on());
        assert!(carry.wind_down().is_none());
        assert!(!carry.answers_last_round());
        let automated = AtCap::Summarise;
        assert!(automated
            .wind_down()
            .is_some_and(|text| text.contains("last chance to use tools")));
        assert!(!automated.answers_last_round());
        for answers in [AtCap::Answer, AtCap::Report(Blocked::new("x", "y"))] {
            assert!(answers.answers_last_round());
            assert!(answers
                .wind_down()
                .is_some_and(|text| text.contains("Do not call tools")));
        }
    }

    #[test]
    fn a_pass_ends_in_a_working_note_and_a_spent_request_in_its_blocker() {
        let note = AtCap::CarryOn(pass(0)).ending("built the scaffold");
        assert!(note.starts_with("_Still working on this"));
        assert!(note.contains("pass 2 of up to 7"));
        assert!(note.ends_with("built the scaffold"));
        let report = AtCap::Report(Blocked::new(
            "I have carried this on 6 times",
            "a go-ahead to keep going",
        ))
        .ending("the skill builds, not yet installed");
        assert!(report.starts_with(
            "Blocked: I have carried this on 6 times — I need a go-ahead to keep going from you."
        ));
        assert!(report.ends_with("not yet installed"));
        assert_eq!(AtCap::Summarise.ending("summary"), "summary");
    }

    #[test]
    fn a_pass_that_did_nothing_new_reports_it_is_stuck() {
        let call = |path: &str, success: bool| crate::runner::ToolInvocation {
            tool_name: "file_read".into(),
            input: serde_json::json!({ "path": path }),
            output: serde_json::Value::Null,
            success,
            policy_decision: "allow".into(),
            duration_ms: 0,
            denial_reason: None,
            error: None,
        };
        let read_a = [call("a", true)];
        let after_a = AtCap::CarryOn(Pass {
            last: crate::follow_through::did(&read_a),
            ..pass(1)
        });
        assert_eq!(after_a.spent(&read_a), AtCap::Report(stuck()));
        assert_eq!(after_a.spent(&[call("b", false)]), AtCap::Report(stuck()));
        let read_b = [call("a", true), call("b", true)];
        assert_eq!(after_a.spent(&read_b), after_a);
        assert_eq!(AtCap::CarryOn(pass(0)).spent(&[]), AtCap::Report(stuck()));
        assert_eq!(AtCap::Answer.spent(&[]), AtCap::Answer);
        assert!(AtCap::Report(stuck())
            .ending("a is built")
            .starts_with("Blocked: I'm stuck: my last pass at this only repeated"));
    }

    #[test]
    fn an_answer_is_led_by_its_blocker_once() {
        let blocked = Blocked::new("the GitHub token is missing.", "a token with repo scope");
        let led = blocked.led("I built it.");
        assert_eq!(
            led,
            "Blocked: the GitHub token is missing — I need a token with repo scope from you.\n\nI built it."
        );
        assert_eq!(blocked.led(&led), led);
        assert_eq!(blocked_line(&led), Some(blocked.lead().as_str()));
        assert_eq!(blocked.led("  "), blocked.lead());
        assert_eq!(blocked_line("All done. Blocked: no"), None);
    }
}
