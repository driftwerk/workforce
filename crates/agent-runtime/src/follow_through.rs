//! Follow-through: a turn does not end on an answer that leaves what was
//! asked undone while the agent could still do the rest itself.
//!
//! A tool that makes something says in its output, as [`WorkMark`]s, what
//! it left staged (a skill built but not installed, a workflow saved with no
//! trigger, a job paused) and what it put live. Only a turn that would answer
//! with staged work no later call put live is held: the [`FollowThrough`]
//! check reads the request beside the answer, and one that leaves that work
//! as it is while naming no blocker only a person can clear goes back to the
//! agent once, as a note to carry it through or name that blocker. Every
//! other turn ends as it would have, without the check.

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::llm::types::{ContentBlock, LlmMessage, Role};
use crate::runner::ToolInvocation;
use crate::turn_event::is_notice_block;

/// The key of a tool's output that holds its [`WorkMark`]s.
pub const WORK_MARKS: &str = "work_marks";

/// What a call did to a piece of work the turn is making.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkMark {
    /// The work, as `kind:name` (`skill:cve-watch`, `workflow:cve-scan`).
    pub work: String,
    /// What is left before it is live; `None` once it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub left: Option<String>,
}

impl WorkMark {
    pub fn staged(work: impl Into<String>, left: impl Into<String>) -> Self {
        Self {
            work: work.into(),
            left: Some(left.into()),
        }
    }

    pub fn live(work: impl Into<String>) -> Self {
        Self {
            work: work.into(),
            left: None,
        }
    }
}

/// Add `marks` to a tool's `output`, when it is an object.
pub fn mark(output: &mut serde_json::Value, marks: impl IntoIterator<Item = WorkMark>) {
    let Some(object) = output.as_object_mut() else {
        return;
    };
    let added = marks
        .into_iter()
        .filter_map(|m| serde_json::to_value(m).ok());
    if let serde_json::Value::Array(held) = object
        .entry(WORK_MARKS)
        .or_insert_with(|| serde_json::Value::Array(Vec::new()))
    {
        held.extend(added);
    }
}

/// The work the turn's `calls` left staged, as `work: what is left`: each
/// piece of work as its last successful call left it.
pub fn staged(calls: &[ToolInvocation]) -> Vec<String> {
    calls
        .iter()
        .filter(|call| call.success)
        .filter_map(|call| call.output.get(WORK_MARKS))
        .filter_map(|marks| Vec::<WorkMark>::deserialize(marks).ok())
        .flatten()
        .fold(BTreeMap::new(), |mut last, mark| {
            last.insert(mark.work, mark.left);
            last
        })
        .into_iter()
        .filter_map(|(work, left)| Some(format!("{work}: {}", left?)))
        .collect()
}

/// Decides whether an answer stops short of the request it answers.
#[async_trait]
pub trait FollowThrough: Send + Sync {
    /// What `answer` leaves undone of `request`, the text of the person's
    /// latest messages oldest first, given the work the turn left `staged`;
    /// `None` when it does not stop short, or when that cannot be told.
    async fn left_undone(
        &self,
        request: &[String],
        answer: &str,
        staged: &[String],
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
    /// once a turn, only of a turn whose calls left work staged and that has
    /// a round left to carry on in.
    pub(crate) async fn note(
        &mut self,
        answer: &str,
        calls: &[ToolInvocation],
        room: bool,
    ) -> Option<String> {
        if self.asked || !room || answer.trim().is_empty() {
            return None;
        }
        let staged = staged(calls);
        if staged.is_empty() {
            return None;
        }
        self.asked = true;
        self.check
            .left_undone(&self.request, answer, &staged)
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
            staged: &[String],
        ) -> Option<String> {
            assert!(!staged.is_empty(), "asked only with work staged");
            *self.shown.lock().unwrap() = request.to_vec();
            self.asked.fetch_add(1, Ordering::SeqCst);
            self.left.map(str::to_string)
        }
    }

    fn marked(marks: Vec<WorkMark>) -> ToolInvocation {
        let mut output = serde_json::json!({});
        mark(&mut output, marks);
        ToolInvocation {
            tool_name: "wasm_skill.build".into(),
            input: serde_json::Value::Null,
            output,
            success: true,
            policy_decision: "allow".into(),
            duration_ms: 1,
            denial_reason: None,
            error: None,
        }
    }

    fn call() -> ToolInvocation {
        marked(vec![WorkMark::staged(
            "skill:watch",
            "built, not installed",
        )])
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

    #[test]
    fn work_is_staged_as_its_last_successful_call_left_it() {
        let installed = marked(vec![WorkMark::live("skill:watch")]);
        let failed = ToolInvocation {
            success: false,
            ..marked(vec![WorkMark::live("workflow:scan")])
        };
        let calls = [
            marked(vec![
                WorkMark::staged("skill:watch", "built, not installed"),
                WorkMark::staged("workflow:scan", "saved with no trigger"),
            ]),
            installed,
            failed,
            marked(vec![WorkMark::staged("job:1", "paused")]),
        ];
        assert_eq!(
            staged(&calls),
            ["job:1: paused", "workflow:scan: saved with no trigger"]
        );
        assert!(staged(&calls[..2]).len() == 1);
        assert!(staged(&[]).is_empty());
    }

    #[test]
    fn marks_are_added_only_to_an_object_output() {
        let mut output = serde_json::json!({"installed": true});
        mark(&mut output, [WorkMark::live("skill:a")]);
        mark(&mut output, [WorkMark::staged("skill:b", "built")]);
        assert_eq!(
            output[WORK_MARKS],
            serde_json::json!([{"work": "skill:a"}, {"work": "skill:b", "left": "built"}])
        );
        let mut text = serde_json::json!("done");
        mark(&mut text, [WorkMark::live("skill:a")]);
        assert_eq!(text, serde_json::json!("done"));
    }

    #[tokio::test]
    async fn nothing_is_asked_without_work_staged_a_round_left_or_words_to_judge() {
        let says = says(Some("x"));
        let mut follow = turn(&says, &[], &[text("build it")]).unwrap();
        assert_eq!(follow.note("hello", &[], true).await, None);
        let live = marked(vec![WorkMark::live("skill:watch")]);
        assert_eq!(follow.note("hello", &[call(), live], true).await, None);
        assert_eq!(follow.note("hello", &[call()], false).await, None);
        assert_eq!(follow.note("  ", &[call()], true).await, None);
        assert_eq!(says.asked.load(Ordering::SeqCst), 0);

        let earlier = [LlmMessage::user("build it")];
        assert!(turn(&says, &earlier, &[text(" ")]).is_none());
        assert!(FollowTurn::new(None, &earlier, &[text("build it")]).is_none());
    }
}
