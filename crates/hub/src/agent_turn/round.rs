//! One round of a CLI turn: a single run of the CLI on the turn's
//! transcript, and what comes in while it runs.

#[cfg(test)]
use crate::subscription::test_support::Scoped as _;
use std::path::PathBuf;
use std::sync::Arc;

use eyre::{eyre, Result};
use serde_json::Value;
use tokio::sync::mpsc;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use workforce_agent::llm::provider::thinking_budget_override;
use workforce_agent::llm::types::{ContentBlock, ImageSource, LlmMessage, Role, TokenUsage};
use workforce_agent::runner::{
    takes_in, InjectedMessage, InjectedUserMessage, ProgressEvent, FOLLOW_UP,
};

use super::cli::{raster_extension, CliTurn, Instructions, Placed};
use super::conversation::{Reading, Transcript};
use super::pulse::{Pulse, SILENCE};
use super::CliKind;
use crate::claude_code::{
    self, ClaudeCodeConfig, ClaudeCodeResult, Completion, Contained, Interrupted, RemotePlacement,
};
use crate::cli_input::{self, Feed, Intake};
use crate::coding_engine::{CodingRound, Continuity};
use crate::coding_sandbox::CodingSandbox;
use crate::mcp_turn::RoundTools;
use crate::serve::AgentService;
use crate::subscription::completion::{render, split};
use crate::subscription::{Login, MidRunInput};

/// The CLI's only built-in: the loader for the MCP tools' deferred schemas.
pub const TOOL_SEARCH: &str = "ToolSearch";

/// How long a CLI asked to end its turn is given to report that it has,
/// before its run is cut short.
pub(super) const STOP_GRACE: std::time::Duration = std::time::Duration::from_secs(5);

/// What a turn is told when the person asks it to stop.
const STOP_REQUEST: &str = "[SYSTEM] The user asked you to stop. Wrap up your current operation, \
summarize what you've done so far, and acknowledge the user's request. Do NOT start any new tool \
calls.";

/// What one round saw besides its result.
#[derive(Default)]
pub(super) struct Seen {
    /// The model answered at least once.
    replied: bool,
    /// The text it streamed, for a round cut short.
    pub(super) streamed: String,
    /// The follow-ups written into the running CLI that a turn of it
    /// answered.
    pub(super) answered: Vec<InjectedUserMessage>,
    /// The person asked the turn to stop while the round ran.
    pub(super) stopped: bool,
}

impl Seen {
    /// Whether the round put anything before the person.
    pub(super) fn produced(&self) -> bool {
        self.replied || !self.streamed.is_empty()
    }
}

/// How one round ended.
pub(super) enum RoundEnd {
    Finished(Box<ClaudeCodeResult>),
    /// The person asked the turn to stop and the round was cut short, having
    /// spent `spent`, its CLI having said `read` of its transcript.
    Stopped {
        spent: TokenUsage,
        read: Reading,
    },
}

/// A round's input: its content blocks, and the round's turn cap.
pub(crate) struct RoundInput {
    blocks: Vec<ContentBlock>,
    max_turns: u32,
}

impl RoundInput {
    /// `blocks`, then the `follow_ups` the round takes, then — when the turn
    /// is `stopping` — the request to wrap up, with one turn to answer in.
    pub(crate) fn of(
        blocks: Vec<ContentBlock>,
        follow_ups: &[InjectedUserMessage],
        stopping: bool,
        max_turns: u32,
    ) -> Self {
        Self {
            blocks: blocks
                .into_iter()
                .chain(follow_up_block(follow_ups))
                .chain(stopping.then(|| ContentBlock::Text {
                    text: STOP_REQUEST.to_string(),
                }))
                .collect(),
            max_turns: if stopping { 1 } else { max_turns },
        }
    }
}

/// One round of a turn: its command and what it runs against.
pub(crate) struct Round<'a> {
    pub(crate) service: &'a AgentService,
    pub(crate) turn: &'a CliTurn,
    pub(crate) model: &'a str,
    pub(crate) login: &'a Login,
    pub(crate) sandbox: &'a Arc<dyn CodingSandbox>,
    pub(crate) instructions: &'a Instructions,
    pub(crate) tools: Option<&'a RoundTools>,
    /// Whether the turn is still heard, when its progress goes anywhere.
    pub(crate) pulse: Option<&'a Pulse>,
    pub(crate) transcript: &'a Transcript,
    /// The effort the session's thread was opened at (`effort:` on a `/cc`
    /// or `/cx` command), which beats the agent's configured one.
    pub(crate) pinned_effort: Option<&'a str>,
    /// The hub's data directory, under which a Codex round seated on this
    /// host keeps its thread's home.
    pub(crate) data_dir: &'a std::path::Path,
    pub(crate) deadline: Instant,
    #[cfg(test)]
    pub(crate) program: Option<&'a PathBuf>,
}

/// A round ready to run on its CLI.
enum Invocation {
    Claude(Box<ClaudeCodeConfig>),
    Codex {
        round: Box<CodingRound>,
        /// The images its prompt shows, in the workspace for the round.
        images: Option<(Placed, Vec<PathBuf>)>,
    },
}

impl Round<'_> {
    /// Run the round on `input`. Follow-ups arriving meanwhile are written
    /// into the running CLI when it takes them, and otherwise wait in
    /// `pending` for the next round, after those already waiting, as do
    /// those it took but never answered; a stop asks the CLI to end its
    /// turn, or cuts the round short. A round unheard for [`SILENCE`] while
    /// none of its tools runs is cut, and fails as stalled.
    pub(super) async fn run(
        &self,
        input: &RoundInput,
        mut inbox: Option<&mut mpsc::Receiver<InjectedMessage>>,
        pending: &mut Vec<InjectedUserMessage>,
    ) -> Result<(RoundEnd, Seen)> {
        if self.deadline.saturating_duration_since(Instant::now()) < LEAST_ROUND {
            return Ok((RoundEnd::Finished(Box::new(out_of_time())), Seen::default()));
        }
        let cancel = self.turn.cancel.child_token();
        let (progress, watched) = mpsc::channel(64);
        if let Some(pulse) = self.pulse {
            pulse.round();
        }
        let watcher = tokio::spawn(watch(
            watched,
            self.turn.progress.clone(),
            self.pulse.cloned(),
        ));
        let held = pending.len();
        let (feed, intake) = match (self.turn.cli.mid_run_input(), &inbox) {
            (MidRunInput::Yes, Some(_)) => {
                let (feed, intake) = cli_input::feed();
                (Some(feed), Some(intake))
            }
            _ => (None, None),
        };
        let token = cancel.clone();
        let run = Box::pin(async move {
            let invocation = self.invocation(input).await?;
            self.invoke(invocation, intake, token, progress).await
        });
        tokio::pin!(run);
        let mut stopped = false;
        let mut stalled = false;
        let mut cut_at = None;
        let mut written = Vec::new();
        let outcome = loop {
            tokio::select! {
                outcome = &mut run => break outcome,
                () = until(cut_at) => {
                    cut_at = None;
                    cancel.cancel();
                }
                () = unheard(self.pulse), if !stalled => {
                    stalled = true;
                    cancel.cancel();
                }
                Some(message) = next(inbox.as_deref_mut()) => match message {
                    InjectedMessage::SteerStop { .. } => {
                        stopped = true;
                        match feed.as_ref().is_some_and(Feed::interrupt) {
                            true => cut_at = cut_at.or(Some(Instant::now() + STOP_GRACE)),
                            false => cancel.cancel(),
                        }
                    }
                    InjectedMessage::UserMessage { text, user, external_id } => {
                        let message = InjectedUserMessage { user, text, external_id };
                        // One held back is looked at as the next round takes it.
                        if feed.is_some() && !taken_in(&message).await {
                            continue;
                        }
                        match feed.as_ref().is_some_and(|feed| self.write(feed, &message)) {
                            true => written.push(message),
                            false => pending.push(message),
                        }
                    }
                    InjectedMessage::ApprovalResponse { .. } => {}
                },
            }
        };
        let fates = outcome
            .as_ref()
            .map(|result| result.answered_follow_ups.clone())
            .unwrap_or_default();
        let (answered, unanswered): (Vec<_>, Vec<_>) = written
            .into_iter()
            .enumerate()
            .partition(|(i, _)| fates.get(*i).copied().unwrap_or(false));
        pending.splice(
            held..held,
            unanswered.into_iter().map(|(_, message)| message),
        );
        let mut seen = watcher.await.unwrap_or_default();
        seen.answered = answered.into_iter().map(|(_, message)| message).collect();
        seen.stopped = stopped;
        let finished = outcome
            .as_ref()
            .is_ok_and(|result| result.completion.is_usable());
        if stalled && !finished && !self.turn.cancel.is_cancelled() {
            let cut = stalled_round(outcome.unwrap_or_default());
            return Ok((RoundEnd::Finished(Box::new(cut)), seen));
        }
        match outcome {
            Ok(result) if stopped && !result.completion.is_usable() => Ok((
                RoundEnd::Stopped {
                    spent: result.usage(),
                    read: Reading::of(&result),
                },
                seen,
            )),
            Ok(result) => Ok((RoundEnd::Finished(Box::new(result)), seen)),
            Err(e) if self.turn.cancel.is_cancelled() => Err(e),
            Err(e) if stopped => {
                let cut = e.downcast_ref::<Interrupted>();
                Ok((
                    RoundEnd::Stopped {
                        spent: cut.map(|c| c.spent.clone()).unwrap_or_default(),
                        read: Reading {
                            compacted: cut.is_some_and(|c| c.compacted),
                            ..Reading::default()
                        },
                    },
                    seen,
                ))
            }
            Err(e) => Ok((
                RoundEnd::Finished(Box::new(ClaudeCodeResult {
                    text: format!("{e:#}"),
                    completion: Completion::Failed,
                    exit_code: -1,
                    ..ClaudeCodeResult::default()
                })),
                seen,
            )),
        }
    }

    /// Write `message` into the running CLI as the follow-up block a round
    /// after it would carry; false when the CLI takes it no more.
    fn write(&self, feed: &Feed, message: &InjectedUserMessage) -> bool {
        let follow_up = [LlmMessage {
            role: Role::User,
            content: follow_up_block(std::slice::from_ref(message))
                .into_iter()
                .collect(),
        }];
        render(self.turn.cli.route(), &follow_up).is_ok_and(|content| feed.send(&content))
    }

    /// What runs the round on `input` on the turn's CLI.
    async fn invocation(&self, input: &RoundInput) -> Result<Invocation> {
        let message = [LlmMessage {
            role: Role::User,
            content: input.blocks.clone(),
        }];
        match self.turn.cli {
            CliKind::ClaudeCode => {
                let prompt = self
                    .instructions
                    .file
                    .as_ref()
                    .ok_or_else(|| eyre!("the system prompt was never placed"))?;
                Ok(Invocation::Claude(Box::new(self.config(
                    input.max_turns,
                    render(self.turn.cli.route(), &message)?,
                    &prompt.path,
                ))))
            }
            CliKind::Codex => self.codex(&message).await,
        }
    }

    /// Run `invocation` until it ends or `cancel` cuts it short, its stdin
    /// held for what `intake` carries when the CLI takes follow-ups.
    async fn invoke(
        &self,
        invocation: Invocation,
        intake: Option<Intake>,
        cancel: CancellationToken,
        progress: mpsc::Sender<ProgressEvent>,
    ) -> Result<ClaudeCodeResult> {
        let run = async {
            match (invocation, intake) {
                (Invocation::Claude(config), Some(intake)) => {
                    claude_code::run_fed(&config, intake, Some(cancel), Some(progress)).await
                }
                (Invocation::Claude(config), None) => {
                    claude_code::run(&config, None, None, Some(cancel), Some(progress)).await
                }
                (Invocation::Codex { round, images }, _) => {
                    let (_placed, images) = images.unzip();
                    crate::coding_engine::CodexEngine::drive_contained(
                        self.service.subscriptions(),
                        Some(self.data_dir),
                        self.sandbox.as_ref(),
                        &round,
                        self.login,
                        self.tools.cloned(),
                        images.unwrap_or_default(),
                        Some(cancel),
                        Some(progress),
                    )
                    .await
                }
            }
        };
        #[cfg(test)]
        let run = async {
            match self.program {
                Some(program) => self.turn.cli.scoped(program.clone(), run).await,
                None => run.await,
            }
        };
        run.await
    }

    /// The effort the turn's CLI is asked for: the session's pinned choice
    /// when the CLI takes it, then the agent's `[llm] effort` (unless a
    /// voice turn's budget replaces it), then what its thinking budget asks.
    fn effort(&self) -> Option<String> {
        let cli = self.turn.cli;
        self.pinned_effort
            .filter(|pinned| cli.accepts(pinned))
            .map(str::to_ascii_lowercase)
            .or_else(|| {
                workforce_agent::llm::provider::effective_effort()
                    .map(|effort| cli.effort_for(effort).to_string())
            })
            .or_else(|| {
                thinking_budget_override()
                    .or(self.service.effective_llm.thinking_budget_tokens)
                    .and_then(|budget| cli.effort(budget))
                    .map(str::to_string)
            })
    }

    /// The contained Claude Code invocation for one round of the turn, sent
    /// `input` and the system prompt in `prompt_file`, held to `max_turns`.
    pub(crate) fn config(
        &self,
        max_turns: u32,
        input: Vec<Value>,
        prompt_file: &std::path::Path,
    ) -> ClaudeCodeConfig {
        let session_id = self.transcript.slot.as_ref().map(|slot| slot.id);
        ClaudeCodeConfig {
            max_turns: Some(max_turns),
            allowed_tools: self
                .tools
                .map(RoundTools::allowed_tools)
                .unwrap_or_default(),
            effort: self.effort(),
            mcp: self.tools.cloned(),
            session_id,
            resume: self.transcript.resume,
            persist_session: session_id.is_some(),
            remote: self.sandbox.placement().map(|placement| RemotePlacement {
                jobs: false,
                ..placement
            }),
            ..ClaudeCodeConfig::contained(
                self.sandbox.workdir().to_path_buf(),
                self.login.clone(),
                Contained {
                    tools: self
                        .tools
                        .map(|_| vec![TOOL_SEARCH.to_string()])
                        .unwrap_or_default(),
                    system_prompt_file: self.sandbox.workdir().join(prompt_file),
                    input,
                    tool_timeout: self.tools.map(|tools| tools.client_timeout().client),
                    exclude_dynamic: true,
                },
                self.model.to_string(),
                self.deadline.saturating_duration_since(Instant::now()),
            )
        }
    }

    /// The contained Codex round sent `message`'s text with the agent's
    /// prompt, and its images as files in the workspace; it continues the
    /// transcript's thread when there is one. Codex takes no turn cap, and is
    /// shown raster images alone: any other is named to it instead.
    async fn codex(&self, message: &[LlmMessage]) -> Result<Invocation> {
        let (text, images) = split(self.turn.cli.route(), message)?;
        let shown: Vec<(&str, &ImageSource)> = images
            .iter()
            .filter_map(|image| Some((raster_extension(&image.media_type)?, image)))
            .collect();
        let task = images
            .iter()
            .filter(|image| raster_extension(&image.media_type).is_none())
            .fold(text, |task, image| {
                format!(
                    "{task}\n[An attached {} image can't be shown here: only PNG, JPEG, GIF \
                     and WebP images can be.]",
                    image.media_type
                )
            });
        let images = match shown.is_empty() {
            true => None,
            false => Some(Placed::images(self.sandbox, &shown).await?),
        };
        let round = CodingRound {
            model: Some(self.model.to_string()),
            effort: self.effort(),
            system_prompt: Some(self.instructions.text.clone()),
            continuity: self
                .transcript
                .slot
                .as_ref()
                .map_or(Continuity::OneShot, |slot| Continuity::Session {
                    id: slot.id,
                    resume: self.transcript.resume,
                }),
            ..CodingRound::one_shot(
                task,
                self.deadline.saturating_duration_since(Instant::now()),
            )
        };
        Ok(Invocation::Codex {
            round: Box::new(round),
            images,
        })
    }
}

/// The least of a turn's time a round is started with: one with less would
/// be cut as it starts.
const LEAST_ROUND: std::time::Duration = std::time::Duration::from_secs(5);

/// What a round the turn had no time left for ends with, never started.
fn out_of_time() -> ClaudeCodeResult {
    ClaudeCodeResult {
        text: "the turn ran out of time, so it was ended".to_string(),
        completion: Completion::Failed,
        exit_code: -1,
        ..ClaudeCodeResult::default()
    }
}

/// Resolves once a turn whose progress is heard by `pulse` went unheard for
/// [`SILENCE`]; never for a turn whose progress goes nowhere.
async fn unheard(pulse: Option<&Pulse>) {
    match pulse {
        Some(pulse) => pulse.stalled(SILENCE).await,
        None => std::future::pending().await,
    }
}

/// What a round cut for going unheard ends with: what it spent before, and
/// why it failed.
fn stalled_round(before: ClaudeCodeResult) -> ClaudeCodeResult {
    ClaudeCodeResult {
        text: format!(
            "it went {} minutes without a word from its model or a tool of the turn \
             running, so it was cut",
            SILENCE.as_secs() / 60
        ),
        completion: Completion::Failed,
        exit_code: -1,
        ..before
    }
}

/// Relay a round's progress to the turn's watcher, heard by `pulse` on its
/// way, noting whether the model answered and what it streamed. Relayed
/// here, not through a task of its own, so all of it has reached the
/// watcher once this ends, before what the turn says after it.
async fn watch(
    mut events: mpsc::Receiver<ProgressEvent>,
    progress: Option<mpsc::Sender<ProgressEvent>>,
    pulse: Option<Pulse>,
) -> Seen {
    let mut seen = Seen::default();
    while let Some(event) = events.recv().await {
        if let Some(pulse) = &pulse {
            pulse.heard(&event);
        }
        match &event {
            ProgressEvent::LlmCall { .. } => seen.replied = true,
            ProgressEvent::StreamDelta { text } => seen.streamed.push_str(text),
            _ => {}
        }
        if let Some(progress) = &progress {
            let _ = progress.send(event).await;
        }
    }
    seen
}

/// Resolves at `at`; never, without one.
async fn until(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

/// The next message on `inbox`; never, without one.
async fn next(inbox: Option<&mut mpsc::Receiver<InjectedMessage>>) -> Option<InjectedMessage> {
    match inbox {
        Some(inbox) => inbox.recv().await,
        None => std::future::pending().await,
    }
}

/// The follow-ups a round held back and those waiting on `inbox`, in the
/// order they came, and whether a stop is among them.
pub(super) fn drain(
    inbox: Option<&mut mpsc::Receiver<InjectedMessage>>,
    pending: &mut Vec<InjectedUserMessage>,
) -> (Vec<InjectedUserMessage>, bool) {
    let waiting: Vec<InjectedMessage> = inbox
        .map(|inbox| std::iter::from_fn(|| inbox.try_recv().ok()).collect())
        .unwrap_or_default();
    waiting.into_iter().fold(
        (std::mem::take(pending), false),
        |(mut follow_ups, stop), message| match message {
            InjectedMessage::UserMessage {
                text,
                user,
                external_id,
            } => {
                follow_ups.push(InjectedUserMessage {
                    user,
                    text,
                    external_id,
                });
                (follow_ups, stop)
            }
            InjectedMessage::SteerStop { .. } => (follow_ups, true),
            InjectedMessage::ApprovalResponse { .. } => (follow_ups, stop),
        },
    )
}

async fn taken_in(message: &InjectedUserMessage) -> bool {
    takes_in(message.external_id.as_deref(), &message.text).await
}

/// Of `follow_ups`, about to go into a round's input, those the turn takes
/// in now.
pub(super) async fn let_in(follow_ups: Vec<InjectedUserMessage>) -> Vec<InjectedUserMessage> {
    let mut let_in = Vec::with_capacity(follow_ups.len());
    for message in follow_ups {
        if taken_in(&message).await {
            let_in.push(message);
        }
    }
    let_in
}

/// The follow-ups a round takes, as a block of its input.
fn follow_up_block(follow_ups: &[InjectedUserMessage]) -> Option<ContentBlock> {
    (!follow_ups.is_empty()).then(|| ContentBlock::Text {
        text: format!(
            "{}\n\n{}",
            FOLLOW_UP,
            follow_ups
                .iter()
                .map(|f| f.text.as_str())
                .collect::<Vec<_>>()
                .join("\n\n")
        ),
    })
}

/// What a round after `previous` starts from: nothing more than its own
/// messages when it `resumes` the transcript, else the previous input and
/// the answer it drafted.
pub(super) fn continued(resumes: bool, previous: &RoundInput, draft: &str) -> Vec<ContentBlock> {
    match resumes {
        true => Vec::new(),
        false => previous
            .blocks
            .iter()
            .cloned()
            .chain((!draft.is_empty()).then(|| ContentBlock::Text {
                text: format!("[YOUR ANSWER SO FAR]\n{draft}"),
            }))
            .collect(),
    }
}
