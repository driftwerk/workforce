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

use crate::llm::types::{ContentBlock, LlmMessage, Role};
use crate::runner::ToolInvocation;
use crate::turn_event::is_notice_block;

/// Decides whether an answer stops short of the request it answers.
#[async_trait]
pub trait FollowThrough: Send + Sync {
    /// What `answer` leaves undone of `request`, the text of the person's
    /// latest messages oldest first, given the calls the turn made; `None`
    /// when it does not stop short, or when that cannot be told.
    async fn left_undone(
        &self,
        request: &[String],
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

/// How many of the person's messages before this turn's a request is read
/// from: a turn is often a bare "go ahead" to what was asked earlier.
const EARLIER_MESSAGES: usize = 3;

/// A turn's follow-through check, asked at most once.
pub(crate) struct FollowTurn {
    check: Arc<dyn FollowThrough>,
    request: Vec<String>,
    asked: bool,
}

/// The person's words in `content`, block by block: never a notice the
/// runner or the hub put there.
fn said(content: &[ContentBlock]) -> Vec<String> {
    content
        .iter()
        .filter(|block| !is_notice_block(block))
        .filter_map(|block| match block {
            ContentBlock::Text { text } if !text.trim().is_empty() => Some(text.clone()),
            _ => None,
        })
        .collect()
}

impl FollowTurn {
    /// The check for a turn asked `task` after `earlier`; `None` when the
    /// agent runs none or the task has no words to hold an answer to.
    pub(crate) fn new(
        check: Option<&Arc<dyn FollowThrough>>,
        earlier: &[LlmMessage],
        task: &[ContentBlock],
    ) -> Option<Self> {
        let check = Arc::clone(check?);
        let now = said(task);
        if now.is_empty() {
            return None;
        }
        let mut before: Vec<Vec<String>> = earlier
            .iter()
            .rev()
            .filter(|message| message.role == Role::User)
            .map(|message| said(&message.content))
            .filter(|words| !words.is_empty())
            .take(EARLIER_MESSAGES)
            .collect();
        before.reverse();
        Some(Self {
            check,
            request: before.into_iter().flatten().chain(now).collect(),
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
        shown: std::sync::Mutex<Vec<String>>,
    }

    #[async_trait]
    impl FollowThrough for Says {
        async fn left_undone(
            &self,
            request: &[String],
            _: &str,
            _: &[ToolInvocation],
        ) -> Option<String> {
            *self.shown.lock().unwrap() = request.to_vec();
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

    fn text(text: &str) -> ContentBlock {
        ContentBlock::Text { text: text.into() }
    }

    fn says(left: Option<&'static str>) -> Arc<Says> {
        Arc::new(Says {
            left,
            asked: AtomicUsize::new(0),
            shown: std::sync::Mutex::default(),
        })
    }

    fn turn(says: &Arc<Says>, earlier: &[LlmMessage], task: &[ContentBlock]) -> Option<FollowTurn> {
        let check: Arc<dyn FollowThrough> = says.clone();
        FollowTurn::new(Some(&check), earlier, task)
    }

    #[tokio::test]
    async fn an_answer_that_stops_short_goes_back_once() {
        let says = says(Some("the schedule is not saved"));
        let mut turn = turn(&says, &[], &[text("build it and schedule it")]).unwrap();
        let note = turn
            .note("built, not live yet", &[call()], true)
            .await
            .unwrap();
        assert!(note.contains("the schedule is not saved"));
        assert!(note.contains("name that one"));
        assert_eq!(turn.note("still not live", &[call()], true).await, None);
        assert_eq!(says.asked.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_bare_go_ahead_is_read_with_what_was_asked_before_it() {
        let says = says(None);
        let earlier = [
            LlmMessage::user("an old question"),
            LlmMessage::user("build a scan and run it twice daily"),
            LlmMessage {
                role: Role::Assistant,
                content: vec![text("research done; shall I build it?")],
            },
            LlmMessage::user("yes"),
            LlmMessage::user("and keep it small"),
        ];
        let mut turn = turn(
            &says,
            &earlier,
            &[text("[SYSTEM CONTEXT] the hub's context"), text("go ahead")],
        )
        .unwrap();
        turn.note("done", &[call()], true).await;
        assert_eq!(
            *says.shown.lock().unwrap(),
            [
                "build a scan and run it twice daily",
                "yes",
                "and keep it small",
                "go ahead"
            ]
        );
    }

    #[tokio::test]
    async fn a_finished_answer_ends_the_turn() {
        let says = says(None);
        let mut turn = turn(&says, &[], &[text("build it")]).unwrap();
        assert_eq!(turn.note("live and scheduled", &[call()], true).await, None);
    }

    #[tokio::test]
    async fn nothing_is_asked_without_tools_used_a_round_left_or_words_to_judge() {
        let says = says(Some("x"));
        let mut follow = turn(&says, &[], &[text("build it")]).unwrap();
        assert_eq!(follow.note("hello", &[], true).await, None);
        assert_eq!(follow.note("hello", &[call()], false).await, None);
        assert_eq!(follow.note("  ", &[call()], true).await, None);
        assert_eq!(says.asked.load(Ordering::SeqCst), 0);

        let earlier = [LlmMessage::user("build it")];
        assert!(turn(&says, &earlier, &[text(" ")]).is_none());
        assert!(FollowTurn::new(None, &earlier, &[text("build it")]).is_none());
    }
}
