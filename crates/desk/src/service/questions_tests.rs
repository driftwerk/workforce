//! A session's own questions, answered in Desk while their dialog waits, or
//! before it opens.

use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use futures::FutureExt;
use serde_json::{json, Value};
use uuid::Uuid;
use workforce_postgres::test_support::with_test_pool;
use workforce_postgres::PostgresPool;

use super::breaker::Steer;
use super::line::Sender;
use super::questions::{Given, Unanswered};
use super::tests::{desk, desk_on, new_session, options, post};
use super::{Desk, DeskError, DialogAnswerer, LineError, Options};
use crate::claude::tests::two_questions;
use crate::line::{Delivery, When};
use crate::model::{PendingApproval, SessionState, SessionView};
use crate::store::build_pool;

fn pick(option: usize) -> Given {
    Given {
        options: vec![option],
        ..Default::default()
    }
}

fn say(text: &str) -> Given {
    Given {
        text: text.into(),
        ..Default::default()
    }
}

fn start(call: &str) -> Value {
    json!({"hook_event_name": "PreToolUse", "tool_name": "AskUserQuestion",
        "tool_input": two_questions(), "tool_use_id": call})
}

/// `id` asks its two questions, in the call `call`.
async fn asks(d: &Desk, id: Uuid, call: &str) -> PendingApproval {
    post(d, id, start(call)).await;
    d.view(id).unwrap().pending.expect("it asks")
}

fn refuses<T: std::fmt::Debug>(answered: Result<T, LineError>, why: Unanswered) {
    match answered {
        Err(LineError::Desk(DeskError::Unanswered(said))) => assert_eq!(said, why),
        other => panic!("{other:?}"),
    }
}

/// A desk whose Claude Code writes to its transcript, when Esc is pressed in
/// it, what [`esc_closes`] left for that: nothing, while its dialog stays open.
pub(super) async fn dialog_desk(pool: PostgresPool, dir: &Path) -> Desk {
    let cli = dir.join("dialog-cli");
    let script = format!(
        "#!/bin/sh\nstty raw -echo\necho ready\n\
         while k=$(dd bs=1 count=1 2>/dev/null | od -An -tx1 | tr -d ' \\n') && [ -n \"$k\" ]; do\n\
         [ \"$k\" = 1b ] && [ -e '{d}/closes' ] && cat '{d}/closes' >> '{d}/t.jsonl'\n\
         [ \"$k\" = 1b ] && echo pressed\ndone\n",
        d = dir.display()
    );
    workforce_common::executable::write(&cli, script).unwrap();
    std::fs::write(dir.join("t.jsonl"), "").unwrap();
    let options = Options {
        programs: crate::testing::programs(cli.clone(), cli),
        ..options(dir)
    };
    desk_on(pool, options).await
}

/// How the transcript says that the dialog of `call` ended: turned down, as
/// Esc does, or answered.
fn ended(call: &str, declined: bool) -> String {
    let mut line = json!({"type": "user", "message": {"role": "user", "content": [
        {"type": "tool_result", "tool_use_id": call, "content": "done"}]}});
    if declined {
        line["toolDenialKind"] = json!("user-rejected");
        line["message"]["content"][0]["is_error"] = json!(true);
    }
    format!("{line}\n")
}

/// [`ended`] is what the transcript gets once Esc is pressed.
pub(super) fn esc_closes(dir: &Path, call: &str, declined: bool) {
    std::fs::write(dir.join("closes"), ended(call, declined)).unwrap();
}

/// A session of [`dialog_desk`]'s, at work.
pub(super) async fn at_work(d: &Desk, dir: &Path) -> SessionView {
    let s = new_session(d, dir).await;
    crate::pty::tests::wait_for(&d.attach(s.id).unwrap(), "ready").await;
    let started = json!({"hook_event_name": "SessionStart", "session_id": "cc-1",
        "transcript_path": dir.join("t.jsonl").to_string_lossy()});
    post(d, s.id, started).await;
    let prompt = json!({"hook_event_name": "UserPromptSubmit", "prompt": "plan it"});
    post(d, s.id, prompt).await;
    s
}

fn waits(d: &Desk, id: Uuid) -> Option<Uuid> {
    d.view(id).unwrap().pending.map(|p| p.id)
}

/// `id`'s question is shown as over, though no hook says so.
async fn is_over(d: &Desk, id: Uuid) {
    let over = async {
        while waits(d, id).is_some() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let over = tokio::time::timeout(Duration::from_secs(5), over).await;
    over.expect("its dialog closed");
    assert_eq!(d.view(id).unwrap().state, SessionState::Done);
}

#[tokio::test]
async fn a_dialogs_questions_are_answered_once_by_a_message_behind_it() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = dialog_desk(pool, dir.path()).await;
        let s = at_work(&d, dir.path()).await;
        esc_closes(dir.path(), "q1", true);
        let p = asks(&d, s.id, "q1").await;
        let both = [pick(1), say("Only the first")];
        refuses(
            d.questions_answer(s.id, p.id, &both).await,
            Unanswered::InTerminal,
        );
        d.plugin_heard_from(s.id);

        let asked = d.questions_asked(s.id, p.id).unwrap();
        assert_eq!(
            json!(asked[1]),
            json!({"question": "Run the read-only counts first?", "many": false, "other": true,
                "options": [{"label": "Yes", "description": "Before the change."},
                    {"label": "No", "description": "Skip them."}]})
        );
        for wrong in [
            vec![pick(1)],
            vec![pick(1), Given::default()],
            vec![pick(1), pick(2)],
            vec![
                pick(1),
                Given {
                    options: vec![0, 1],
                    ..Default::default()
                },
            ],
        ] {
            assert!(matches!(
                d.questions_answer(s.id, p.id, &wrong).await,
                Err(LineError::Desk(DeskError::Invalid(_)))
            ));
        }
        assert_eq!(waits(&d, s.id), Some(p.id), "nothing answered yet");

        let (one, two) = tokio::join!(
            d.questions_answer(s.id, p.id, &both),
            d.questions_answer(s.id, p.id, &both)
        );
        one.unwrap();
        refuses(two, Unanswered::Already);
        let v = d.view(s.id).unwrap();
        assert_eq!((v.state, v.pending), (SessionState::Done, None));
        let next = d.line_next(s.id, Duration::from_secs(5)).await.unwrap();
        assert_eq!(
            next["text"],
            "You asked: “Send the three messages at once or one after another?”\n\
             My answer: One after another\n\n\
             You asked: “Run the read-only counts first?”\nMy answer: Only the first"
        );
        assert_eq!(d.line_thread(s.id, None, None).await.unwrap().len(), 1);
    })
    .await;
}

#[tokio::test]
async fn an_answer_to_a_question_answered_in_its_terminal_goes_nowhere() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = dialog_desk(pool, dir.path()).await;
        let s = at_work(&d, dir.path()).await;
        d.plugin_heard_from(s.id);
        let first = asks(&d, s.id, "q1").await;
        let done = json!({"hook_event_name": "PostToolUse", "tool_name": "AskUserQuestion",
            "tool_use_id": "q1"});
        post(&d, s.id, done).await;
        let next = asks(&d, s.id, "q2").await;
        let both = [pick(0), pick(0)];
        refuses(
            d.questions_answer(s.id, first.id, &both).await,
            Unanswered::Already,
        );
        refuses(
            d.press_interrupt(s.id, None, Some(super::Only::Ask(first.id)))
                .map_err(LineError::from),
            Unanswered::Already,
        );
        assert_eq!(waits(&d, s.id), Some(next.id));

        // Answered there as Desk's own Esc comes, before its hook says so.
        esc_closes(dir.path(), "q2", false);
        refuses(
            d.questions_answer(s.id, next.id, &both).await,
            Unanswered::Already,
        );
        assert!(d.line_thread(s.id, None, None).await.unwrap().is_empty());
    })
    .await;
}

/// Esc in the box a person types in there may leave only that box.
#[tokio::test]
async fn an_answer_is_given_only_once_its_own_dialog_is_seen_closed() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = dialog_desk(pool, dir.path()).await;
        let s = at_work(&d, dir.path()).await;
        d.plugin_heard_from(s.id);
        esc_closes(dir.path(), "another", true);
        let p = asks(&d, s.id, "q1").await;
        let both = [pick(0), pick(0)];
        refuses(
            d.questions_answer(s.id, p.id, &both).await,
            Unanswered::StillOpen,
        );
        assert_eq!(waits(&d, s.id), Some(p.id), "it still asks");
        assert!(d.line_thread(s.id, None, None).await.unwrap().is_empty());

        esc_closes(dir.path(), "q1", true);
        d.questions_answer(s.id, p.id, &both).await.unwrap();
        assert_eq!(waits(&d, s.id), None);
        let next = d.line_next(s.id, Duration::from_secs(5)).await;
        assert!(next.is_some(), "it goes in now");
    })
    .await;
}

#[tokio::test]
async fn a_dialog_seen_closed_too_late_is_over_without_the_answer() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = dialog_desk(pool, dir.path()).await;
        let s = at_work(&d, dir.path()).await;
        d.plugin_heard_from(s.id);
        let transcript = dir.path().join("t.jsonl");
        let p = asks(&d, s.id, "q1").await;
        let both = [pick(0), pick(0)];
        refuses(
            d.questions_answer(s.id, p.id, &both).await,
            Unanswered::StillOpen,
        );
        std::fs::write(&transcript, ended("q1", true)).unwrap();
        is_over(&d, s.id).await;
        assert!(d.line_thread(s.id, None, None).await.unwrap().is_empty());

        // One turned down there, which Desk first sees as it answers.
        let p = asks(&d, s.id, "q2").await;
        std::fs::write(&transcript, ended("q2", true)).unwrap();
        refuses(
            d.questions_answer(s.id, p.id, &both).await,
            Unanswered::Closed,
        );
        assert_eq!(waits(&d, s.id), None);
        assert!(d.line_thread(s.id, None, None).await.unwrap().is_empty());
    })
    .await;
}

#[tokio::test]
async fn nothing_is_pressed_where_the_transcript_cant_be_read() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = dialog_desk(pool, dir.path()).await;
        let s = at_work(&d, dir.path()).await;
        d.plugin_heard_from(s.id);
        std::fs::remove_file(dir.path().join("t.jsonl")).unwrap();
        let p = asks(&d, s.id, "q1").await;
        refuses(
            d.questions_answer(s.id, p.id, &[pick(0), pick(0)]).await,
            Unanswered::InTerminal,
        );
        assert_eq!(waits(&d, s.id), Some(p.id));
        assert!(!d.attach(s.id).unwrap().text().contains("pressed"));
        assert!(d.line_thread(s.id, None, None).await.unwrap().is_empty());
    })
    .await;
}

#[tokio::test]
async fn an_answer_taken_back_as_its_dialog_closes_isnt_said_to_be_given() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = dialog_desk(pool, dir.path()).await;
        let s = at_work(&d, dir.path()).await;
        d.plugin_heard_from(s.id);
        let p = asks(&d, s.id, "q1").await;
        let both = [pick(0), pick(0)];
        let takes_back = async {
            crate::pty::tests::wait_for(&d.attach(s.id).unwrap(), "pressed").await;
            let [answer] = &d.line_thread(s.id, None, None).await.unwrap()[..] else {
                panic!("one message waits");
            };
            d.line_edit(answer.id, None).await.unwrap();
            std::fs::write(dir.path().join("t.jsonl"), ended("q1", true)).unwrap();
        };
        let (given, ()) = tokio::join!(d.questions_answer(s.id, p.id, &both), takes_back);
        refuses(given, Unanswered::Closed);
        assert_eq!(waits(&d, s.id), None);
    })
    .await;
}

#[tokio::test]
async fn a_dialog_its_own_hook_ends_takes_no_answer_from_then_on() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = dialog_desk(pool, dir.path()).await;
        let s = at_work(&d, dir.path()).await;
        d.plugin_heard_from(s.id);
        let p = asks(&d, s.id, "q1").await;
        let both = [pick(0), pick(0)];
        let answered_there = async {
            crate::pty::tests::wait_for(&d.attach(s.id).unwrap(), "pressed").await;
            let done = json!({"hook_event_name": "PostToolUse", "tool_name": "AskUserQuestion",
                "tool_use_id": "q1"});
            post(&d, s.id, done).await;
            assert!(d.0.state.lock().live[&s.id].dialog.is_none());
            std::fs::write(dir.path().join("t.jsonl"), ended("q1", false)).unwrap();
        };
        let (given, ()) = tokio::join!(d.questions_answer(s.id, p.id, &both), answered_there);
        refuses(given, Unanswered::Already);
        assert!(d.line_thread(s.id, None, None).await.unwrap().is_empty());
    })
    .await;
}

#[tokio::test]
async fn what_waited_for_the_turn_a_closed_dialog_ended_waits_for_it_no_longer() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = dialog_desk(pool, dir.path()).await;
        let s = at_work(&d, dir.path()).await;
        asks(&d, s.id, "q1").await;
        let steer = Steer::Line {
            row: Uuid::new_v4(),
        };
        let steers = |d: &Desk| d.0.state.lock().live[&s.id].breaker.steers.len();
        d.interrupt(s.id, None).unwrap();
        d.0.state
            .lock()
            .live
            .get_mut(&s.id)
            .unwrap()
            .breaker
            .steers
            .push_back(steer);
        std::fs::write(dir.path().join("t.jsonl"), ended("q1", true)).unwrap();
        is_over(&d, s.id).await;
        let released = async {
            while steers(&d) > 0 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        let released = tokio::time::timeout(Duration::from_secs(5), released).await;
        released.expect("it goes in at the prompt");
    })
    .await;
}

#[tokio::test]
async fn a_dialog_closed_behind_another_request_doesnt_come_back() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = dialog_desk(pool, dir.path()).await;
        let s = at_work(&d, dir.path()).await;
        let p = asks(&d, s.id, "q1").await;
        d.interrupt(s.id, None).unwrap();
        let other = PendingApproval {
            id: Uuid::new_v4(),
            ..p
        };
        let front = Some(other.id);
        d.0.state.lock().live.get_mut(&s.id).unwrap().pending = Some(other);
        std::fs::write(dir.path().join("t.jsonl"), ended("q1", true)).unwrap();
        let gone = async {
            while d.0.state.lock().live[&s.id].open_question.is_some() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        let gone = tokio::time::timeout(Duration::from_secs(5), gone).await;
        gone.expect("its question is over");
        assert_eq!(waits(&d, s.id), front, "the other still asks");
    })
    .await;
}

#[tokio::test]
async fn an_answer_is_given_whole_though_who_gave_it_is_gone() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = dialog_desk(pool, dir.path()).await;
        let s = at_work(&d, dir.path()).await;
        d.plugin_heard_from(s.id);
        esc_closes(dir.path(), "q1", true);
        let p = asks(&d, s.id, "q1").await;
        let both = [pick(0), pick(0)];
        let gone = d.questions_answer(s.id, p.id, &both).now_or_never();
        assert!(gone.is_none(), "dropped on its way");
        let next = d.line_next(s.id, Duration::from_secs(10)).await;
        assert!(next.is_some(), "it goes in");
        let v = d.view(s.id).unwrap();
        assert_eq!((v.state, v.pending), (SessionState::Done, None));
    })
    .await;
}

#[tokio::test]
async fn an_answer_left_behind_a_dialog_desk_never_closed_goes_nowhere() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = dialog_desk(pool, dir.path()).await;
        let s = at_work(&d, dir.path()).await;
        d.plugin_heard_from(s.id);
        let p = asks(&d, s.id, "q1").await;
        let left = Sender::Person.offered(true).answering(p.id);
        let left = d.person_writes(left, None, s.id, "the first".into(), When::Queue);
        let left = left.await.unwrap().id;
        for over in [
            json!({"hook_event_name": "PostToolUse", "tool_name": "AskUserQuestion", "tool_use_id": "q1"}),
            json!({"hook_event_name": "Stop", "last_assistant_message": "Done."}),
        ] {
            post(&d, s.id, over).await;
        }
        assert!(d.line_next(s.id, Duration::from_secs(1)).await.is_none());
        let left = d.store().line_message(left).await.unwrap().unwrap();
        assert_eq!(left.delivery, Delivery::Withdrawn);
    })
    .await;
}

#[tokio::test]
async fn a_question_stopped_in_its_dialog_waits_until_that_is_seen_closed() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = dialog_desk(pool, dir.path()).await;
        let s = at_work(&d, dir.path()).await;
        esc_closes(dir.path(), "q1", true);
        let p = asks(&d, s.id, "q1").await;
        let v = d.interrupt(s.id, None).unwrap();
        assert_eq!(v.pending.map(|p| p.id), Some(p.id), "not seen closed yet");
        is_over(&d, s.id).await;
    })
    .await;
}

#[tokio::test]
async fn what_a_question_hides_or_cant_show_stays_so() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = dialog_desk(pool, dir.path()).await;
        let s = at_work(&d, dir.path()).await;
        d.plugin_heard_from(s.id);
        let asked = async |call: &str, option: Value| {
            let asks = json!({"hook_event_name": "PreToolUse", "tool_name": "AskUserQuestion",
                "tool_use_id": call, "tool_input": {"questions": [{
                    "question": "Use password=hunter2hunter2 there?", "options": [option]}]}});
            post(&d, s.id, asks).await;
            waits(&d, s.id).unwrap()
        };
        let plain = asked("q1", json!({"label": "Yes"})).await;
        let said = d.questions_as_said(s.id, plain, &[pick(0)]).unwrap();
        assert!(!said.text.contains("hunter2"), "{}", said.text);
        assert!(said.text.ends_with("My answer: Yes"), "{}", said.text);
        let sketched = asked("q2", json!({"label": "Yes", "preview": "+--+"})).await;
        assert_ne!(plain, sketched);
        refuses(
            d.questions_asked(s.id, sketched).map_err(LineError::from),
            Unanswered::InTerminal,
        );
    })
    .await;
}

/// While its boss may still answer it, its dialog isn't open: the person's
/// answer is what its call returns.
#[tokio::test]
async fn a_question_held_for_its_boss_takes_the_persons_answer_in_its_place() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let s = new_session(&d, dir.path()).await;
        d.set_dialog_answerers(HashMap::from([(
            s.id,
            DialogAnswerer {
                boss: "crew".into(),
                gap: chrono::Duration::zero(),
            },
        )]));
        let (desk, id) = (d.clone(), s.id);
        let held = tokio::spawn(async move { post(&desk, id, start("q1")).await });
        let pending = async || loop {
            if let Some(p) = d.view(s.id).unwrap().pending {
                return p;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        let p = tokio::time::timeout(Duration::from_secs(10), pending());
        let p = p.await.expect("it asks");
        assert!(p.answerable);
        let both = [pick(2), pick(0)];
        d.questions_answer(s.id, p.id, &both).await.unwrap();
        let answer = held.await.unwrap();
        let output = &answer["hookSpecificOutput"];
        assert_eq!(output["permissionDecision"], "deny");
        let told = output["permissionDecisionReason"].as_str().unwrap();
        assert!(told.contains("My answer: Leave it"), "{told}");
        let v = d.view(s.id).unwrap();
        assert_eq!((v.state, v.pending), (SessionState::Working, None));
        assert!(d.line_thread(s.id, None, None).await.unwrap().is_empty());
    })
    .await;
}
