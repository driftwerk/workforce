//! A session's own questions, answered in Desk while their dialog waits, or
//! before it opens.

use std::collections::HashMap;
use std::time::Duration;

use serde_json::{json, Value};
use uuid::Uuid;
use workforce_postgres::test_support::with_test_pool;

use super::questions::Given;
use super::tests::{desk, new_session, post};
use super::{Desk, DeskError, DialogAnswerer, LineError, ALREADY_ANSWERED, ASKED_IN_TERMINAL};
use crate::claude::tests::two_questions;
use crate::model::{PendingApproval, SessionState};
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

fn conflicts<T: std::fmt::Debug>(answered: Result<T, LineError>, why: &str) {
    match answered {
        Err(LineError::Desk(DeskError::Conflict(said))) => assert_eq!(said, why),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn a_dialogs_questions_are_answered_once_by_a_message_behind_it() {
    with_test_pool(build_pool, |pool| async move {
        let dir = tempfile::tempdir().unwrap();
        let d = desk(pool, dir.path()).await;
        let s = new_session(&d, dir.path()).await;
        let prompt = json!({"hook_event_name": "UserPromptSubmit", "prompt": "plan it"});
        post(&d, s.id, prompt).await;
        let p = asks(&d, s.id, "q1").await;
        let both = [pick(1), say("Only the first")];
        conflicts(
            d.questions_answer(s.id, p.id, &both).await,
            ASKED_IN_TERMINAL,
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
        let waits = d.view(s.id).unwrap().pending.map(|p| p.id);
        assert_eq!(waits, Some(p.id), "nothing answered yet");

        let (one, two) = tokio::join!(
            d.questions_answer(s.id, p.id, &both),
            d.questions_answer(s.id, p.id, &both)
        );
        one.unwrap();
        conflicts(two, ALREADY_ANSWERED);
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
        let d = desk(pool, dir.path()).await;
        let s = new_session(&d, dir.path()).await;
        d.plugin_heard_from(s.id);
        let first = asks(&d, s.id, "q1").await;
        let done = json!({"hook_event_name": "PostToolUse", "tool_name": "AskUserQuestion",
            "tool_use_id": "q1"});
        post(&d, s.id, done).await;
        let next = asks(&d, s.id, "q2").await;
        let both = [pick(0), pick(0)];
        conflicts(
            d.questions_answer(s.id, first.id, &both).await,
            ALREADY_ANSWERED,
        );
        conflicts(
            d.interrupt_when(s.id, None, Some(super::Only::Ask(first.id)))
                .map_err(LineError::from),
            ALREADY_ANSWERED,
        );
        assert_eq!(d.view(s.id).unwrap().pending.map(|p| p.id), Some(next.id));
        assert!(d.line_thread(s.id, None, None).await.unwrap().is_empty());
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
