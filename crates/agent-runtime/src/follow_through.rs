//! Follow-through: a person's request does not end on an answer that leaves
//! what was asked undone while the agent could still do the rest itself.
//!
//! A tool that makes something says in its output, as [`WorkMark`]s, what
//! it left staged (a skill built but not installed, a workflow saved with no
//! trigger, a job paused) and what it put live. When a turn that made calls
//! would answer, the [`FollowThrough`] check reads the request beside the
//! answer and that staged work: an answer that leaves the work undone goes
//! back to the agent as a note to carry it through, as many times as each
//! try changes something, and one that names a blocker only the person can
//! clear says so plainly, led by it. A try that changed nothing since the
//! last note is stuck, and says that plainly instead.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::carry_on::Blocked;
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

/// What the check makes of an answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Judged {
    /// It does what was asked, or stops where the request said to.
    Done,
    /// It leaves this undone, with nothing in the way the agent can't clear.
    Undone(String),
    /// It stops at something only the person can clear.
    Blocked(Blocked),
}

/// Decides whether an answer stops short of the request it answers.
#[async_trait]
pub trait FollowThrough: Send + Sync {
    /// What `answer` makes of `request`, the text of the person's latest
    /// messages oldest first, given the work the turn left `staged`; `None`
    /// when that cannot be told.
    async fn judge(&self, request: &[String], answer: &str, staged: &[String]) -> Option<Judged>;
}

/// The note that sends the agent back to finish what `left` names.
pub fn carry_on_note(left: &str) -> String {
    format!(
        "[SYSTEM: Your answer leaves what was asked undone: {left}. Carry it through now with \
         your tools: build, install, save, schedule and run whatever it needs, and check that it \
         works. Stop only at a hard blocker: a credential or access the person must give, a \
         decision only they can make, a spend limit, an outage that outlasts retries, or a tool \
         that does not exist. Then start your answer with \"Blocked: <what> — I need <what> \
         from you\".]"
    )
}

/// The blocker a request is at when a try changed nothing since the last
/// note sent it back for `left`.
fn stuck(left: &str) -> Blocked {
    Blocked::new(
        format!("I'm stuck: {left} is still undone, and my last try changed nothing"),
        "a pointer on how to get past it",
    )
}

/// What a turn about to answer does next.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Next {
    /// Takes another round, with this note.
    CarryOn(String),
    /// Answers, led by this blocker.
    Blocked(Blocked),
}

/// Whether a turn about to answer has a round left to work in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Room<'a> {
    /// A round after this one can still call tools.
    Left,
    /// None can: work left ends on the run's own blocker, when it reports
    /// one, else as it is.
    Spent(Option<&'a Blocked>),
}

/// How many of the person's messages before this turn's a request is read
/// from: a turn is often a bare "go ahead" to what was asked earlier.
const EARLIER_MESSAGES: usize = 3;

/// A turn's follow-through check.
pub(crate) struct FollowTurn {
    check: Arc<dyn FollowThrough>,
    request: Vec<String>,
    /// What the turn's calls had done when the last note sent it back.
    noted: Option<BTreeSet<String>>,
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

/// What `calls` did, each successful call once by its tool and input.
fn effects(calls: &[ToolInvocation]) -> BTreeSet<String> {
    calls
        .iter()
        .filter(|call| call.success)
        .map(|call| format!("{}:{}", call.tool_name, call.input))
        .collect()
}

/// A digest of what `calls` did, the same on every replica, for telling a
/// pass that only repeats the last one; `None` when no call succeeded.
pub fn did(calls: &[ToolInvocation]) -> Option<String> {
    use sha2::{Digest, Sha256};
    let done = effects(calls);
    (!done.is_empty()).then(|| {
        let digest = done.iter().fold(Sha256::new(), |hash, effect| {
            hash.chain_update(effect.as_bytes()).chain_update([0])
        });
        format!("{:x}", digest.finalize())[..16].to_string()
    })
}

impl FollowTurn {
    /// The check for a turn asked `task` after `earlier`; `None` when the
    /// agent runs none or the request has no words to hold an answer to. A
    /// task of notices alone (a carry-on, a resume) is read by the person's
    /// messages before it.
    pub(crate) fn new(
        check: Option<&Arc<dyn FollowThrough>>,
        earlier: &[LlmMessage],
        task: &[ContentBlock],
    ) -> Option<Self> {
        let check = Arc::clone(check?);
        let mut before: Vec<Vec<String>> = earlier
            .iter()
            .rev()
            .filter(|message| message.role == Role::User)
            .map(|message| said(&message.content))
            .filter(|words| !words.is_empty())
            .take(EARLIER_MESSAGES)
            .collect();
        before.reverse();
        let request: Vec<String> = before.into_iter().flatten().chain(said(task)).collect();
        (!request.is_empty()).then_some(Self {
            check,
            request,
            noted: None,
        })
    }

    /// What the turn does before it gives `answer`, after `calls`: `None`
    /// to answer as it is. Asked only of a turn that made a call; one that
    /// leaves work undone carries on while it has `room`, unless its calls
    /// did nothing new since the last note, when it is stuck.
    pub(crate) async fn next(
        &mut self,
        answer: &str,
        calls: &[ToolInvocation],
        room: Room<'_>,
    ) -> Option<Next> {
        let done = effects(calls);
        if done.is_empty() || answer.trim().is_empty() {
            return None;
        }
        match self
            .check
            .judge(&self.request, answer, &staged(calls))
            .await?
        {
            Judged::Done => None,
            Judged::Blocked(blocked) => Some(Next::Blocked(blocked)),
            Judged::Undone(left) if self.noted.as_ref() == Some(&done) => {
                Some(Next::Blocked(stuck(&left)))
            }
            Judged::Undone(left) => match room {
                Room::Left => {
                    self.noted = Some(done);
                    Some(Next::CarryOn(carry_on_note(&left)))
                }
                Room::Spent(blocked) => blocked.cloned().map(Next::Blocked),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Says {
        judged: Option<Judged>,
        asked: AtomicUsize,
        shown: std::sync::Mutex<(Vec<String>, Vec<String>)>,
    }

    #[async_trait]
    impl FollowThrough for Says {
        async fn judge(&self, request: &[String], _: &str, staged: &[String]) -> Option<Judged> {
            *self.shown.lock().unwrap() = (request.to_vec(), staged.to_vec());
            self.asked.fetch_add(1, Ordering::SeqCst);
            self.judged.clone()
        }
    }

    fn invocation(
        tool: &str,
        input: serde_json::Value,
        output: serde_json::Value,
    ) -> ToolInvocation {
        ToolInvocation {
            tool_name: tool.into(),
            input,
            output,
            success: true,
            policy_decision: "allow".into(),
            duration_ms: 1,
            denial_reason: None,
            error: None,
        }
    }

    fn marked(marks: Vec<WorkMark>) -> ToolInvocation {
        let mut output = serde_json::json!({});
        mark(&mut output, marks);
        invocation("wasm_skill.build", serde_json::Value::Null, output)
    }

    fn call() -> ToolInvocation {
        marked(vec![WorkMark::staged(
            "skill:watch",
            "built, not installed",
        )])
    }

    fn read(path: &str) -> ToolInvocation {
        invocation(
            "file_read",
            serde_json::json!({ "path": path }),
            serde_json::json!("contents"),
        )
    }

    fn text(text: &str) -> ContentBlock {
        ContentBlock::Text { text: text.into() }
    }

    fn says(judged: Option<Judged>) -> Arc<Says> {
        Arc::new(Says {
            judged,
            asked: AtomicUsize::new(0),
            shown: std::sync::Mutex::default(),
        })
    }

    fn undone(left: &str) -> Arc<Says> {
        says(Some(Judged::Undone(left.into())))
    }

    fn turn(says: &Arc<Says>, earlier: &[LlmMessage], task: &[ContentBlock]) -> Option<FollowTurn> {
        let check: Arc<dyn FollowThrough> = says.clone();
        FollowTurn::new(Some(&check), earlier, task)
    }

    fn carried(next: Option<Next>) -> String {
        match next {
            Some(Next::CarryOn(note)) => note,
            other => panic!("expected a note, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn an_answer_that_stops_short_goes_back_while_each_try_does_something_new() {
        let says = undone("the schedule is not saved");
        let mut turn = turn(&says, &[], &[text("build it and schedule it")]).unwrap();
        let mut calls = vec![call()];
        let note = carried(turn.next("built, not live yet", &calls, Room::Left).await);
        assert!(note.contains("the schedule is not saved"));
        assert!(note.contains("Blocked: <what> — I need <what>"));
        for path in ["a", "b", "c"] {
            calls.push(read(path));
            carried(turn.next("still not live", &calls, Room::Left).await);
        }
        assert_eq!(says.asked.load(Ordering::SeqCst), 4);
    }

    #[tokio::test]
    async fn a_try_that_changes_nothing_since_the_last_note_is_stuck() {
        let says = undone("the skill is not installed");
        let mut turn = turn(&says, &[], &[text("build and install it")]).unwrap();
        let mut calls = vec![call(), read("a")];
        carried(turn.next("built", &calls, Room::Left).await);
        calls.push(read("a"));
        let Some(Next::Blocked(blocked)) = turn.next("built", &calls, Room::Left).await else {
            panic!("a repeat of the same call is no new effect");
        };
        assert!(blocked
            .lead()
            .starts_with("Blocked: I'm stuck: the skill is not installed is still undone"));
    }

    #[tokio::test]
    async fn a_blocker_the_check_names_leads_the_answer_even_without_room() {
        let blocked = Blocked::new("the vault has no GitHub token", "a token with repo scope");
        let says = says(Some(Judged::Blocked(blocked.clone())));
        let mut turn = turn(&says, &[], &[text("publish it")]).unwrap();
        assert_eq!(
            turn.next("I could not publish", &[call()], Room::Spent(None))
                .await,
            Some(Next::Blocked(blocked))
        );
    }

    #[tokio::test]
    async fn work_left_with_no_room_answers_as_it_is() {
        let says = undone("x");
        let mut turn = turn(&says, &[], &[text("build it")]).unwrap();
        assert_eq!(turn.next("built", &[call()], Room::Spent(None)).await, None);
    }

    #[tokio::test]
    async fn work_left_with_no_room_in_a_run_that_reports_ends_on_its_blocker() {
        let blocked = Blocked::new("I have carried this on 6 times", "a go-ahead");
        let says = undone("x");
        let mut turn = turn(&says, &[], &[text("build it")]).unwrap();
        assert_eq!(
            turn.next("built", &[call()], Room::Spent(Some(&blocked)))
                .await,
            Some(Next::Blocked(blocked))
        );
    }

    #[tokio::test]
    async fn any_turn_that_made_a_call_is_checked_with_the_work_it_left_staged() {
        let says = says(Some(Judged::Done));
        let mut turn = turn(&says, &[], &[text("look it up")]).unwrap();
        assert_eq!(turn.next("found it", &[read("a")], Room::Left).await, None);
        assert!(says.shown.lock().unwrap().1.is_empty());
        assert_eq!(
            turn.next("found it", &[read("a"), call()], Room::Left)
                .await,
            None
        );
        assert_eq!(
            says.shown.lock().unwrap().1,
            ["skill:watch: built, not installed"]
        );
        assert_eq!(says.asked.load(Ordering::SeqCst), 2);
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
        turn.next("done", &[call()], Room::Left).await;
        assert_eq!(
            says.shown.lock().unwrap().0,
            [
                "build a scan and run it twice daily",
                "yes",
                "and keep it small",
                "go ahead"
            ]
        );
    }

    #[tokio::test]
    async fn a_carry_on_is_read_by_the_persons_messages_before_it() {
        let says = says(None);
        let earlier = [LlmMessage::user("build the audit skill")];
        let mut carried = turn(&says, &earlier, &[text("[SYSTEM: carry on]")]).unwrap();
        carried.next("working", &[call()], Room::Left).await;
        assert_eq!(says.shown.lock().unwrap().0, ["build the audit skill"]);
        assert!(turn(&says, &[], &[text("[SYSTEM: carry on]")]).is_none());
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

    #[test]
    fn what_calls_did_is_digested_by_their_successes_alone_in_any_order() {
        let (a, b) = (read("a"), read("b"));
        let failed = ToolInvocation {
            success: false,
            ..read("c")
        };
        assert_eq!(did(&[]), None);
        assert_eq!(did(std::slice::from_ref(&failed)), None);
        let both = did(&[a.clone(), b.clone()]).unwrap();
        assert_eq!(both.len(), 16);
        assert_eq!(
            did(&[b.clone(), a.clone(), failed, a.clone()]),
            Some(both.clone())
        );
        assert_ne!(did(&[a]), Some(both));
    }

    #[tokio::test]
    async fn nothing_is_asked_without_a_call_made_or_words_to_judge() {
        let says = undone("x");
        let mut follow = turn(&says, &[], &[text("build it")]).unwrap();
        assert_eq!(follow.next("hello", &[], Room::Left).await, None);
        let failed = ToolInvocation {
            success: false,
            ..call()
        };
        assert_eq!(follow.next("hello", &[failed], Room::Left).await, None);
        assert_eq!(follow.next("  ", &[call()], Room::Left).await, None);
        assert_eq!(says.asked.load(Ordering::SeqCst), 0);

        assert!(turn(&says, &[], &[text(" ")]).is_none());
        assert!(FollowTurn::new(None, &[], &[text("build it")]).is_none());
    }
}
