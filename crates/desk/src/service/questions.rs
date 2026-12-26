//! What a session asks the person in its terminal's dialog (Claude Code's
//! AskUserQuestion, Codex's request for input), answered from Desk: every
//! question and its options as they are asked, and the person's answers,
//! given once and only while that very dialog is what the session waits on.
//! No key but Esc is pressed in a dialog, and no words are typed in one: they
//! go as the person's message once it is seen to have closed, as Esc may only
//! leave the box a person types in there (Claude Code's vim mode).

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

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
use crate::memory::Redactor;
use crate::model::{Decision, Engine, SessionState, SessionView};
use crate::phone::{speaker, speaking};
use crate::shown_request::hide_in;
use crate::transcript::{self, Ended};

/// What a hub declares that has a session's dialog answered in Desk.
pub const FEATURE: &str = "desk.questions";

/// How long a dialog has to close once Esc is pressed in it, and how often
/// its session's transcript is read for that.
const CLOSES_WITHIN: Duration = Duration::from_secs(5);
const LOOKS_EVERY: Duration = Duration::from_millis(100);

/// Why a dialog's questions weren't answered from Desk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Unanswered {
    #[error("{}", ALREADY_ANSWERED)]
    Already,
    #[error("{}", ASKED_IN_TERMINAL)]
    InTerminal,
    #[error("the question is still open in its terminal, so your answer wasn't given")]
    StillOpen,
    #[error("the question was closed in its terminal, so your answer wasn't given")]
    Closed,
    #[error("session is not running")]
    NotRunning,
}

impl Unanswered {
    pub const fn code(self) -> &'static str {
        match self {
            Self::Already => "already_answered",
            Self::InTerminal => "question_in_terminal",
            Self::StillOpen => "question_still_open",
            Self::Closed => "question_closed",
            Self::NotRunning => "session_not_running",
        }
    }
}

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
    pub(super) approval: Uuid,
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
    Message(Call),
}

/// The call that opened a dialog, and the transcript its end is read in.
#[derive(Clone)]
struct Call {
    id: String,
    transcript: String,
}

impl Call {
    /// The one session `id` waits on, for its request `approval`.
    fn asking(st: &State, id: Uuid, approval: Uuid) -> Option<Self> {
        let held = st.live.get(&id)?.holder()?;
        Some(Self {
            id: held.call.clone().filter(|_| held.pending == approval)?,
            transcript: st.records.get(&id)?.transcript.clone()?,
        })
    }

    /// How it ended, once its transcript says so.
    async fn ended(&self) -> eyre::Result<Option<Ended>> {
        let Self { id, transcript } = self.clone();
        let read = move || transcript::ended(Path::new(&transcript), &id);
        Ok(tokio::task::spawn_blocking(read).await??)
    }

    /// How it ends, if it does while its dialog has to close.
    async fn ends(&self) -> Option<Ended> {
        let ended = async {
            loop {
                if let Ok(Some(ended)) = self.ended().await {
                    return ended;
                }
                tokio::time::sleep(LOOKS_EVERY).await;
            }
        };
        tokio::time::timeout(CLOSES_WITHIN, ended).await.ok()
    }
}

/// How answers were taken.
enum Taken {
    /// By what asked, itself: the session as it was seen before, and whether
    /// that is Codex.
    Given(Option<Box<SessionView>>, bool),
    /// A dialog must close first, which no other answer closes from here on.
    Closing(Call),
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
            .filter(|o| o.get("preview").is_none_or(Value::is_null))
            .map(|o| {
                Some(Choice {
                    label: text(o, "label")?,
                    description: text(o, "description"),
                })
            })
            .collect::<Option<Vec<_>>>()?;
        // One with a preview isn't whole without it.
        if options.len() != listed.map_or(0, Vec::len) {
            return None;
        }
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

    /// Whether an answer to `approval` is on its way in to it.
    pub(super) fn takes(&self, approval: Uuid) -> bool {
        self.answering && self.approval == approval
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

/// The answers as the session reads them, each after its question. Its line
/// keeps them as they are: the secrets in what it asked are hidden here.
fn in_words(answers: &[(&Question, Vec<String>)], redactor: Option<&dyn Redactor>) -> String {
    let hidden = |text: &str| {
        let mut text = json!(text);
        hide_in(&mut text, redactor);
        text.as_str().unwrap_or_default().to_string()
    };
    let told = answers.iter().map(|(q, answers)| {
        let said = |a: &String| match q.options.iter().any(|o| o.label == *a) {
            true => hidden(a),
            false => a.clone(),
        };
        let answers = answers.iter().map(said).collect::<Vec<_>>().join(", ");
        format!("You asked: “{}”\nMy answer: {answers}", hidden(&q.question))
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
    let call = Call::asking(st, id, approval).filter(|_| claude && never_typed);
    let live = st.live.get_mut(&id).ok_or(Unanswered::NotRunning)?;
    let answerable = match live.pending.as_ref().filter(|p| p.id == approval) {
        Some(p) => p.answerable,
        None => return Err(Unanswered::Already.into()),
    };
    let asked = live.dialog.as_ref().filter(|d| d.approval == approval);
    let codex = live.codex_question.as_ref();
    let way = match (asked, call) {
        (Some(d), _) if d.answering => return Err(Unanswered::Already.into()),
        (Some(_), _) if codex.is_some_and(|(_, q)| q.id == approval) => Way::Codex,
        (Some(_), _) if answerable && live.answer.as_ref().is_some_and(|a| !a.is_closed()) => {
            Way::Held
        }
        (Some(_), Some(call)) if !answerable => Way::Message(call),
        _ => return Err(Unanswered::InTerminal.into()),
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
        Ok(asked.ok_or(Unanswered::InTerminal)?)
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
        let text = in_words(&answered(&questions, given)?, self.redactor());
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
        let text = in_words(&answers, self.redactor());
        let (seen, codex) = match self.answer_now(id, approval, &answers, &text)? {
            Taken::Given(seen, codex) => (seen.map(|seen| *seen), codex),
            // Whole, whether or not who asked for it is still there.
            Taken::Closing(call) => {
                let (desk, offered) = (self.clone(), offered(given));
                let answers = async move {
                    desk.answer_after_dialog(id, approval, call, text, offered)
                        .await
                };
                return tokio::spawn(speaking(speaker(), answers))
                    .await
                    .map_err(eyre::Report::from)?;
            }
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

    /// Gives `answers` to what asks `approval`, if it takes them itself.
    fn answer_now(
        &self,
        id: Uuid,
        approval: Uuid,
        answers: &[(&Question, Vec<String>)],
        text: &str,
    ) -> Result<Taken, DeskError> {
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
                if sent.is_none_or(|(link, reply)| link.replies.send(reply).is_err()) {
                    return Err(Unanswered::InTerminal.into());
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
            Way::Message(call) => {
                if let Some(dialog) = live.dialog.as_mut() {
                    dialog.answering = true;
                }
                return Ok(Taken::Closing(call));
            }
        };
        st.decided.insert(approval);
        st.answered.keep(approval, Some(&By::you()));
        Ok(Taken::Given(seen.map(Box::new), codex))
    }

    /// Closes the dialog that asks `approval`, with `text` waiting as the
    /// person's message for the prompt behind it: neither, unless the dialog
    /// is seen to close unanswered.
    async fn answer_after_dialog(
        &self,
        id: Uuid,
        approval: Uuid,
        call: Call,
        text: String,
        offered: bool,
    ) -> Result<(), LineError> {
        let by = By::you();
        // Bound to what it answers until that dialog is closed: should Desk
        // stop before, it never goes in.
        let person = Sender::Person.offered(offered).answering(approval);
        let queued = self.person_writes(person, None, id, text, When::Queue);
        let done = match queued.await {
            Ok(m) => {
                let closed = self.close_dialog_for(m.id, id, approval, &call).await;
                if closed.is_err() {
                    if let Err(kept) = self.line_edit(m.id, None).await {
                        tracing::warn!(session = %id, error = %kept, "an answer that wasn't given couldn't be taken back");
                    }
                }
                closed
            }
            Err(e) => Err(e),
        };
        {
            let mut st = self.0.state.lock();
            if done.is_ok() {
                st.decided.insert(approval);
                st.answered.keep(approval, Some(&by));
            } else if let Some(dialog) = st
                .live
                .get_mut(&id)
                .and_then(|l| l.dialog.as_mut())
                .filter(|d| d.approval == approval)
            {
                dialog.answering = false;
            }
        }
        if done.is_ok() {
            self.dialog_closed(id, approval, &call);
            self.close_item_of(id, approval, answerer(Some(&by)));
        }
        done
    }

    /// Closes the dialog of `call`, which asks `approval`, with Esc, for the
    /// message `answer` to go in: done once it is seen closed by that, and
    /// by no answer given in it.
    async fn close_dialog_for(
        &self,
        answer: Uuid,
        id: Uuid,
        approval: Uuid,
        call: &Call,
    ) -> Result<(), LineError> {
        let refused =
            |why: Unanswered| -> Result<(), LineError> { Err(DeskError::from(why).into()) };
        match call.ended().await {
            // Not read, it couldn't be seen to close either.
            Err(_) => return refused(Unanswered::InTerminal),
            Ok(Some(Ended::Answered)) => return refused(Unanswered::Already),
            // Turned down in its terminal, which no hook says.
            Ok(Some(Ended::Declined)) => {
                self.dialog_closed(id, approval, call);
                return refused(Unanswered::Closed);
            }
            Ok(None) => {}
        }
        // Taken back, or its phone removed: nothing closes for it.
        let waits = self.0.store.line_message(answer).await?;
        if !waits.is_some_and(|m| m.waits()) {
            return refused(Unanswered::StillOpen);
        }
        if !self.press_interrupt(id, Some(&By::you()), Some(Only::Ask(approval)))? {
            return refused(Unanswered::InTerminal);
        }
        match call.ends().await {
            Some(Ended::Declined) => {
                if self.0.store.line_unbind(answer).await? {
                    return Ok(());
                }
                self.dialog_closed(id, approval, call);
                refused(Unanswered::Closed)
            }
            Some(Ended::Answered) => refused(Unanswered::Already),
            None => {
                self.dialog_closing(id);
                refused(Unanswered::StillOpen)
            }
        }
    }

    /// `id`'s wait on `approval` is over, its dialog closed unanswered: what
    /// waits behind it shows next, else its turn ended there.
    fn dialog_closed(&self, id: Uuid, approval: Uuid, call: &Call) {
        let mut is_over = false;
        self.change(id, |r, l| {
            let Some(l) = l else { return };
            l.landed(&call.id);
            l.open_question.take_if(|(q, _)| q.id == approval);
            // Something else shows in front of it.
            if l.pending.as_ref().map(|p| p.id) != Some(approval) {
                return;
            }
            l.ask_ended();
            is_over = l.pending.is_none();
            r.state = match is_over {
                true => SessionState::Done,
                false => SessionState::Blocked,
            };
        });
        if is_over {
            self.steers_released(id);
        }
    }

    /// Esc was pressed in the question's dialog session `id` shows: its wait
    /// is over once that is seen to have closed it.
    pub(super) fn dialog_closing(&self, id: Uuid) {
        let asking = {
            let st = self.0.state.lock();
            let question = st.live.get(&id).and_then(|l| l.open_question.as_ref());
            question.and_then(|(q, _)| Some((q.id, Call::asking(&st, id, q.id)?)))
        };
        let Some(((approval, call), rt)) = asking.zip(tokio::runtime::Handle::try_current().ok())
        else {
            return;
        };
        let desk = self.clone();
        rt.spawn(async move {
            if call.ends().await == Some(Ended::Declined) {
                desk.dialog_closed(id, approval, &call);
            }
        });
    }
}
