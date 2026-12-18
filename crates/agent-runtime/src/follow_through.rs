//! Follow-through: a turn does not end on an answer that leaves what was
//! asked undone while the agent could still do the rest itself.
//!
//! When the agent would answer after working with its tools, the
//! [`FollowThrough`] check reads the request beside the answer. An answer
//! that reports the request unfinished (built but not installed, saved but
//! not scheduled, "not live yet") and names no blocker only a person can
//! clear goes back to the agent once, as a note to carry it through or name
//! that blocker. Which answers stop short is the check's business; when to
//! ask, and how often, is the loop's, here.

use std::sync::Arc;

use async_trait::async_trait;

use crate::llm::types::ContentBlock;
use crate::runner::ToolInvocation;

/// Decides whether an answer stops short of the request it answers.
#[async_trait]
pub trait FollowThrough: Send + Sync {
    /// What `answer` leaves undone of `request`, given the calls the turn
    /// made; `None` when it does not stop short, or when that cannot be told.
    async fn left_undone(
        &self,
        request: &str,
        answer: &str,
        calls: &[ToolInvocation],
    ) -> Option<String>;
}

/// The note that sends the agent back to finish what `left` names.
pub fn carry_on_note(left: &str) -> String {
    format!(
        "[SYSTEM: Your answer leaves what was asked undone: {left}. Carry it through now with \
         your tools: build, install, save, schedule and run whatever it needs, and check that it \
         works. Stop only for something just the person can do (a credential or grant they \
         provide, an approval, a choice the request leaves open), and then name that one \
         blocker and the exact step they take.]"
    )
}

/// A turn's follow-through check, asked at most once.
pub(crate) struct FollowTurn {
    check: Arc<dyn FollowThrough>,
    request: String,
    asked: bool,
}

impl FollowTurn {
    /// The check for a turn asked `task`; `None` when the agent runs none or
    /// the task has no words to hold an answer to.
    pub(crate) fn new(
        check: Option<&Arc<dyn FollowThrough>>,
        task: &[ContentBlock],
    ) -> Option<Self> {
        let check = Arc::clone(check?);
        let request = task
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        (!request.trim().is_empty()).then_some(Self {
            check,
            request,
            asked: false,
        })
    }

    /// The note to take another round with, when `answer` stops short. Asked
    /// once a turn, only of a turn that worked with its tools and has a round
    /// left to carry on in.
    pub(crate) async fn note(
        &mut self,
        answer: &str,
        calls: &[ToolInvocation],
        room: bool,
    ) -> Option<String> {
        if self.asked || !room || calls.is_empty() || answer.trim().is_empty() {
            return None;
        }
        self.asked = true;
        self.check
            .left_undone(&self.request, answer, calls)
            .await
            .map(|left| carry_on_note(&left))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Says {
        left: Option<&'static str>,
        asked: AtomicUsize,
    }

    #[async_trait]
    impl FollowThrough for Says {
        async fn left_undone(
            &self,
            request: &str,
            _: &str,
            _: &[ToolInvocation],
        ) -> Option<String> {
            assert_eq!(request, "context\nbuild it and schedule it");
            self.asked.fetch_add(1, Ordering::SeqCst);
            self.left.map(str::to_string)
        }
    }

    fn call() -> ToolInvocation {
        ToolInvocation {
            tool_name: "workflow".into(),
            input: serde_json::Value::Null,
            output: serde_json::Value::Null,
            success: true,
            policy_decision: "allow".into(),
            duration_ms: 1,
            denial_reason: None,
            error: None,
        }
    }

    fn turn(left: Option<&'static str>) -> (Arc<Says>, FollowTurn) {
        let says = Arc::new(Says {
            left,
            asked: AtomicUsize::new(0),
        });
        let check: Arc<dyn FollowThrough> = says.clone();
        let task = [
            ContentBlock::Text {
                text: "context".into(),
            },
            ContentBlock::Text {
                text: "build it and schedule it".into(),
            },
        ];
        (says, FollowTurn::new(Some(&check), &task).unwrap())
    }

    #[tokio::test]
    async fn an_answer_that_stops_short_goes_back_once() {
        let (says, mut turn) = turn(Some("the schedule is not saved"));
        let note = turn
            .note("built, not live yet", &[call()], true)
            .await
            .unwrap();
        assert!(note.contains("the schedule is not saved"));
        assert!(note.contains("name that one blocker"));
        assert_eq!(turn.note("still not live", &[call()], true).await, None);
        assert_eq!(says.asked.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_finished_answer_ends_the_turn() {
        let (_, mut turn) = turn(None);
        assert_eq!(turn.note("live and scheduled", &[call()], true).await, None);
    }

    #[tokio::test]
    async fn nothing_is_asked_without_tools_used_a_round_left_or_words_to_judge() {
        let (says, mut turn) = turn(Some("x"));
        assert_eq!(turn.note("hello", &[], true).await, None);
        assert_eq!(turn.note("hello", &[call()], false).await, None);
        assert_eq!(turn.note("  ", &[call()], true).await, None);
        assert_eq!(says.asked.load(Ordering::SeqCst), 0);

        let check: Arc<dyn FollowThrough> = says;
        let image_only = [ContentBlock::Text { text: " ".into() }];
        assert!(FollowTurn::new(Some(&check), &image_only).is_none());
        assert!(FollowTurn::new(None, &image_only).is_none());
    }
}
