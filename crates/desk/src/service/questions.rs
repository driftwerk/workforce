//! What a session asks the person in its terminal's dialog (Claude Code's
//! AskUserQuestion, Codex's request for input), answered from Desk: every
//! question and its options as they are asked, and the person's answers,
//! given once and only while that very dialog is what the session waits on.
//! No key but Esc is pressed in a dialog, and no words are typed in one: they
//! go as the person's message once it is closed.

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use uuid::Uuid;

use super::line::Sender;
use super::{
    answerer, claude, codex, Desk, DeskError, LineError, Live, Only, State, ALREADY_ANSWERED,
    ASKED_IN_TERMINAL,
};
use crate::crew::{By, Party};
use crate::line::{LineKind, LineMessage, When};
use crate::model::{Decision, Engine, SessionState, SessionView};

/// What a hub declares that has a session's dialog answered in Desk.
pub const FEATURE: &str = "desk.questions";

/// One question of a dialog.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Question {
    /// Its engine's id for it, where it has one (Codex).
    #[serde(skip)]
    id: String,
    pub question: String,
    pub options: Vec<Choice>,
    /// Whether it takes more than one of them.
    pub many: bool,
    /// Whether it takes other words than its options.
    pub other: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Choice {
    pub label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// The person's answer to one question: its options, by their place, and
/// their own words.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Given {
    #[serde(default)]
    pub options: Vec<usize>,
    #[serde(default)]
    pub text: String,
}

/// The questions the request `approval` asks, as its session raised it.
pub(super) struct Dialog {
    approval: Uuid,
    questions: Arc<[Question]>,
    /// An answer to it is on its way in.
    answering: bool,
}

/// How an answer reaches the session that asks.
enum Way {
    /// Its engine takes the answers themselves.
    Codex,
    /// Its call waits at its start, its dialog not open yet.
    Held,
    /// Its dialog is closed, and its answer is the person's next message.
    Message,
}

impl Question {
    /// `asked` as `engine` has it; None when it can't be shown whole.
    fn of(asked: &Value, engine: Engine) -> Option<Self> {
        let text = |v: &Value, k: &str| {
            let text = v.get(k).and_then(Value::as_str).map(str::trim);
            text.filter(|t| !t.is_empty()).map(str::to_string)
        };
        let is = |k: &str| asked.get(k).and_then(Value::as_bool) == Some(true);
        let listed = asked.get("options").and_then(Value::as_array);
        let options = listed
            .into_iter()
            .flatten()
            .map(|o| {
                Some(Choice {
                    label: text(o, "label")?,
                    description: text(o, "description"),
                })
            })
            .collect::<Option<Vec<_>>>()?;
        Some(Self {
            id: text(asked, "id").unwrap_or_default(),
            question: text(asked, "question").or_else(|| text(asked, "header"))?,
            many: is("multiSelect"),
            other: engine != Engine::Codex || options.is_empty() || is("isOther"),
            options,
        })
    }

    /// What `given` answers it with, or why it answers nothing.
    fn answered(&self, given: &Given) -> Result<Vec<String>, String> {
        let picked = given.options.iter().map(|at| self.options.get(*at));
        let words = crate::line::typable(&given.text).trim().to_string();
        let answers = picked
            .map(|o| o.map(|o| o.label.clone()))
            .chain((!words.is_empty()).then_some(Some(words)))
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| format!("“{}” has no such option", self.question))?;
        match answers.len() {
            0 => Err(format!("“{}” isn't answered yet", self.question)),
            2.. if !self.many => Err(format!("“{}” takes one answer", self.question)),
            _ if !given.text.trim().is_empty() && !self.other => {
                Err(format!("“{}” takes one of its options", self.question))
            }
            _ => Ok(answers),
        }
    }
}

impl Dialog {
    /// What `approval` asks, `asked` being its engine's list of questions;
    /// None when not every one of them can be shown whole.
    pub(super) fn of(approval: Uuid, asked: Option<&Value>, engine: Engine) -> Option<Self> {
        let questions = asked?.as_array().filter(|asked| !asked.is_empty())?;
        let read = questions.iter().map(|q| Question::of(q, engine));
        Some(Self {
            approval,
            questions: read.collect::<Option<_>>()?,
            answering: false,
        })
    }
}

/// Each of `questions` with what `given` answers it.
fn answered<'a>(
    questions: &'a [Question],
    given: &[Given],
) -> Result<Vec<(&'a Question, Vec<String>)>, DeskError> {
    if questions.len() != given.len() {
        return Err(DeskError::Invalid("answer each of its questions".into()));
    }
    questions
        .iter()
        .zip(given)
        .map(|(q, given)| Ok((q, q.answered(given)?)))
        .collect::<Result<_, String>>()
        .map_err(DeskError::Invalid)
}

/// Whether `given` is only of what the questions offer.
fn offered(given: &[Given]) -> bool {
    given.iter().all(|g| g.text.trim().is_empty())
}

/// The answers as the session reads them, each after its question.
fn in_words(answers: &[(&Question, Vec<String>)]) -> String {
    let told = answers.iter().map(|(q, answers)| {
        let answers = answers.join(", ");
        format!("You asked: “{}”\nMy answer: {answers}", q.question)
    });
    told.collect::<Vec<_>>().join("\n\n")
}

/// The answers as Codex takes them (`ToolRequestUserInputResponse.answers`).
fn for_codex(answers: &[(&Question, Vec<String>)]) -> Value {
    let each = answers
        .iter()
        .map(|(q, answers)| (q.id.clone(), json!({ "answers": answers })));
    Value::Object(each.collect())
}

/// The questions of `id`'s request `approval`, and how their answer reaches
/// it: refused when it waits on something else by now, or its terminal alone
/// answers it. `never_typed`: its messages go in at its prompt alone.
fn open(
    st: &mut State,
    id: Uuid,
    approval: Uuid,
    never_typed: bool,
) -> Result<(&mut Live, Way), DeskError> {
    let claude = st.records.get(&id).map(|r| r.engine) == Some(Engine::Claude);
    let live = st
        .live
        .get_mut(&id)
        .ok_or_else(|| DeskError::Conflict("session is not running".into()))?;
    let answerable = match live.pending.as_ref().filter(|p| p.id == approval) {
        Some(p) => p.answerable,
        None => return Err(DeskError::Conflict(ALREADY_ANSWERED.into())),
    };
    let asked = live.dialog.as_ref().filter(|d| d.approval == approval);
    let codex = live.codex_question.as_ref();
    let way = match asked {
        Some(d) if d.answering => return Err(DeskError::Conflict(ALREADY_ANSWERED.into())),
        Some(_) if codex.is_some_and(|(_, q)| q.id == approval) => Way::Codex,
        Some(_) if answerable && live.answer.as_ref().is_some_and(|a| !a.is_closed()) => Way::Held,
        Some(_) if !answerable && claude && never_typed => Way::Message,
        _ => return Err(DeskError::Conflict(ASKED_IN_TERMINAL.into())),
    };
    Ok((live, way))
}

impl Desk {
    /// The questions session `id`'s request `approval` asks, for the person
    /// to answer in Desk.
    pub fn questions_asked(&self, id: Uuid, approval: Uuid) -> Result<Arc<[Question]>, DeskError> {
        let never_typed = self.plugin_heard(id);
        let mut st = self.0.state.lock();
        let (live, _) = open(&mut st, id, approval, never_typed)?;
        let asked = live.dialog.as_ref().map(|d| Arc::clone(&d.questions));
        asked.ok_or_else(|| DeskError::Conflict(ASKED_IN_TERMINAL.into()))
    }

    /// What answering `approval` with `given` says to its session, saying
    /// nothing.
    pub fn questions_as_said(
        &self,
        id: Uuid,
        approval: Uuid,
        given: &[Given],
    ) -> Result<LineMessage, DeskError> {
        let questions = self.questions_asked(id, approval)?;
        let text = in_words(&answered(&questions, given)?);
        let (you, to) = (Party::you(), Party::session(&self.view(id)?));
        Ok(LineMessage {
            offered: offered(given),
            ..LineMessage::new(you, to, LineKind::Tell, text, 0)
        })
    }

    /// The person answers every question of session `id`'s request
    /// `approval`: the first answer stands, here or in its terminal.
    pub async fn questions_answer(
        &self,
        id: Uuid,
        approval: Uuid,
        given: &[Given],
    ) -> Result<(), LineError> {
        let questions = self.questions_asked(id, approval)?;
        let answers = answered(&questions, given)?;
        let text = in_words(&answers);
        let Some((seen, codex)) = self.answer_now(id, approval, &answers, &text)? else {
            return self
                .answer_after_dialog(id, approval, text, offered(given))
                .await;
        };
        if codex {
            self.view_after(seen, id)?;
        } else {
            self.change_since(seen, id, |r, l| {
                if l.is_some_and(|l| l.pending.is_none()) {
                    r.state = SessionState::Working;
                }
            });
        }
        self.picture_person_answered(id, &text);
        self.person_spoke(id);
        self.close_item_of(id, approval, answerer(Some(&By::you())));
        Ok(())
    }

    /// Gives `answers` to what asks `approval` and takes them itself: the
    /// session as it was seen before, and whether that is Codex. None when a
    /// dialog must close first, which no other answer closes from here on.
    fn answer_now(
        &self,
        id: Uuid,
        approval: Uuid,
        answers: &[(&Question, Vec<String>)],
        text: &str,
    ) -> Result<Option<(Option<SessionView>, bool)>, DeskError> {
        let never_typed = self.plugin_heard(id);
        let mut guard = self.0.state.lock();
        let st = &mut *guard;
        let seen = st.records.get(&id).map(|r| Self::view_of(st, r));
        let (live, way) = open(st, id, approval, never_typed)?;
        let codex = match way {
            Way::Codex => {
                let asked = live.codex_question.as_ref();
                let reply = asked.map(|(request, _)| codex::Reply {
                    request: request.clone(),
                    decision: Decision::Deny,
                    answers: Some(for_codex(answers)),
                });
                let sent = live._codex.as_ref().zip(reply);
                if !sent.is_some_and(|(link, reply)| link.replies.send(reply).is_ok()) {
                    return Err(DeskError::Conflict(ASKED_IN_TERMINAL.into()));
                }
                live.codex_question = None;
                true
            }
            Way::Held => {
                let answer = live.answer.take();
                live.open_question = None;
                live.ask_ended();
                if let Some(answer) = answer {
                    let told = format!("The person answered this in Desk.\n{text}");
                    let _ = answer.send(claude::answered_for(&told));
                }
                false
            }
            Way::Message => {
                if let Some(dialog) = live.dialog.as_mut() {
                    dialog.answering = true;
                }
                return Ok(None);
            }
        };
        st.decided.insert(approval);
        st.answered.keep(approval, Some(&By::you()));
        Ok(Some((seen, codex)))
    }

    /// Closes the dialog that asks `approval`, with `text` waiting as the
    /// person's message for the prompt behind it: neither, when the dialog
    /// was answered meanwhile.
    async fn answer_after_dialog(
        &self,
        id: Uuid,
        approval: Uuid,
        text: String,
        offered: bool,
    ) -> Result<(), LineError> {
        let by = By::you();
        let person = Sender::Person.offered(offered);
        let queued = self.person_writes(person, None, id, text, When::Queue);
        let done = match queued.await {
            Ok(m) => match self.interrupt_when(id, Some(by.clone()), Some(Only::Ask(approval))) {
                Ok(_) => Ok(()),
                Err(e) => {
                    if let Err(kept) = self.line_edit(m.id, None).await {
                        tracing::warn!(session = %id, error = %kept, "an answer to a dialog that was gone couldn't be taken back");
                    }
                    Err(e.into())
                }
            },
            Err(e) => Err(e),
        };
        let mut st = self.0.state.lock();
        match &done {
            Ok(()) => {
                st.decided.insert(approval);
                st.answered.keep(approval, Some(&by));
            }
            Err(_) => {
                let live = st.live.get_mut(&id).and_then(|l| l.dialog.as_mut());
                if let Some(dialog) = live.filter(|d| d.approval == approval) {
                    dialog.answering = false;
                }
            }
        }
        drop(st);
        if done.is_ok() {
            self.close_item_of(id, approval, answerer(Some(&by)));
        }
        done
    }
}
