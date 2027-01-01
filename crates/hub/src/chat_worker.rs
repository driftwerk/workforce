//! NATS chat workers — bridge between NATS and `process_message_with_progress`.
//!
//! For each registered agent, a worker subscribes to
//! `workforce.agents.{agent_id}.chat.>` and forwards requests to
//! the corresponding [`AgentService`]. Progress events are published back
//! to `workforce.agents.{agent_id}.progress.{session_id}`.

use std::sync::Arc;

use eyre::Result;
use futures::StreamExt;
use tracing::{info, warn};
use workforce_agent::runner::ProgressEvent;
use workforce_agent::tools::approval::SelfServe;
use workforce_common::channels::desk::TurnSnapshot;
use workforce_common::stream_settled::{More, Settled};
use workforce_core::types::AgentId;
use workforce_nats::chat::{ChatProgress, NatsChatRequest};
use workforce_nats::envelope::Envelope;

use crate::agent_registry::AgentRegistry;
use crate::live_turns::LiveTurn;

/// Sanitize agent-controlled UI text for outbound display:
///   1. render any `[[secret:…]]` markers as their `preview` form so
///      a leaked marker reads as `***` rather than the noisy
///      bracket form;
///   2. defensively redact any cleartext credential pattern that
///      somehow reached the response (e.g. a tool-result that bypassed
///      tokenization), each replaced whole by `[REDACTED <LABEL>]`.
///
/// Used for `ToolStart` detail strings and complete (non-streamed)
/// messages; what streams is told by [`Published`].
fn scrub_text(text: &str) -> String {
    let rendered = workforce_common::secret_marker::render_markers_as_preview(text);
    if workforce_common::security_scanner::contains_credentials(&rendered) {
        tracing::warn!(target: "sentinel", "Credential detected in agent output — redacting");
        workforce_common::security_scanner::redact_credentials(&rendered)
    } else {
        rendered
    }
}

/// Spawn one NATS chat worker per registered agent.
///
/// Returns immediately; workers run as background tokio tasks.
pub fn spawn_chat_workers(nats: async_nats::Client, registry: Arc<AgentRegistry>) {
    for agent_id in registry.agent_ids() {
        spawn_chat_worker(nats.clone(), Arc::clone(&registry), agent_id);
    }
}

/// Spawn the chat worker for a single agent — used at startup (above) and
/// when an agent is live-spawned from a config overlay change.
pub fn spawn_chat_worker(
    nats: async_nats::Client,
    registry: Arc<AgentRegistry>,
    agent_id: AgentId,
) {
    tokio::spawn(async move {
        if let Err(e) = run_agent_chat_worker(nats, registry, agent_id.clone()).await {
            tracing::error!(agent = %agent_id, "Chat worker exited with error: {}", e);
        }
    });
}

/// Run the chat worker loop for a single agent.
async fn run_agent_chat_worker(
    nats: async_nats::Client,
    registry: Arc<AgentRegistry>,
    agent_id: AgentId,
) -> Result<()> {
    let subject = workforce_nats::subjects::agent_chat_all(&agent_id.to_string());
    let mut sub = nats
        .queue_subscribe(subject.clone(), "workforce-hub".into())
        .await?;
    info!(agent = %agent_id, subject = %subject, "Chat worker listening");

    while let Some(msg) = sub.next().await {
        let envelope: Envelope<NatsChatRequest> = match Envelope::from_bytes(&msg.payload) {
            Ok(env) => env,
            Err(e) => {
                warn!(agent = %agent_id, "Invalid chat request: {}", e);
                continue;
            }
        };

        let request = envelope.payload;
        let service = match registry.get(&agent_id.to_string()) {
            Some(s) => s,
            None => {
                warn!(agent = %agent_id, "No service found for agent");
                continue;
            }
        };

        let nats = nats.clone();
        let agent_str = agent_id.to_string();

        // Process each chat request concurrently
        tokio::spawn(async move {
            process_chat_request(nats, &agent_str, service, request).await;
        });
    }

    Ok(())
}

/// Process a single chat request: run the turn and publish its progress to
/// NATS, always ending with `Done` so the gateway's forwarder stops. The
/// closing events go out before the live turn is released, so a stop's
/// acknowledgement never overtakes them.
async fn process_chat_request(
    nats: async_nats::Client,
    agent_id: &str,
    service: Arc<crate::serve::AgentService>,
    request: NatsChatRequest,
) {
    let progress_subject = workforce_nats::subjects::agent_progress(agent_id, &request.session_id);
    let desk = request.desk.clone();
    let asked = request.content.clone();
    let (session_id, tail, live) = run_chat_turn(&nats, &progress_subject, &service, request).await;
    // One that failed before it ran is over too.
    if let Some(live) = &live {
        live.over();
    }
    // A turn refused as busy ran nothing, so it was no command.
    let ran = live.as_ref().map(|_| asked.as_str());
    let end = desk.as_ref().map(|desk| {
        ChatProgress::TurnEnd(crate::desk_surface::turn_end(
            &service,
            &session_id,
            desk,
            ran,
        ))
    });
    for progress in closing(tail, end, session_id) {
        publish_progress(&nats, &progress_subject, progress).await;
    }
    drop(live);
}

/// A turn's closing events: its tail, a Desk turn's end, and always `Done`.
fn closing(
    tail: Vec<ChatProgress>,
    end: Option<ChatProgress>,
    session_id: String,
) -> impl Iterator<Item = ChatProgress> {
    tail.into_iter()
        .chain(end)
        .chain(std::iter::once(ChatProgress::Done { session_id }))
}

/// Run one chat turn as a live turn: the session it ran in, the events that
/// close it, and the turn itself, still registered until those are sent.
async fn run_chat_turn(
    nats: &async_nats::Client,
    progress_subject: &str,
    service: &Arc<crate::serve::AgentService>,
    request: NatsChatRequest,
) -> (String, Vec<ChatProgress>, Option<LiveTurn>) {
    let requested = request.session_id.clone();
    let (mut live, inbox) = match service
        .begin_chat_turn(
            &requested,
            SelfServe::answerable_if(request.answers_approvals),
            request.desk.as_ref(),
            crate::boss::opening(request.desk.as_ref()).as_deref(),
        )
        .await
    {
        Ok(begun) => begun,
        Err(busy) => {
            let refused = ChatProgress::Error {
                message: busy.to_string(),
                about: None,
            };
            return (requested, vec![refused], None);
        }
    };
    publish_progress(nats, progress_subject, ChatProgress::Typing).await;

    let session_attachments = (!request.attachments.is_empty()).then(|| {
        request
            .attachments
            .into_iter()
            .map(|a| workforce_common::session::SessionAttachment {
                filename: a.filename,
                mime_type: a.mime_type,
                data: a.data,
                artifact_id: a.artifact_id,
            })
            .collect()
    });
    let started = crate::serve::chat_turn(crate::message_origin::came_from(
        request.origin,
        service.process_message_with_progress(
            &request.channel,
            &request.user,
            None,
            &request.content,
            None,
            Some(&requested),
            session_attachments,
            None,
            None,
            None,
            Some(inbox),
            request.display_content.as_deref(),
            None, // no ticket_id for chat workers
            None, // no step_max_rounds for chat workers
            None, // no step_model for chat workers
            None, // no context_eviction_interval
            None, // no context_eviction_keep_last
            None, // no tool_whitelist
            None, // no persona override
            None, // no workspace_id — chat workers operate outside Slack context
            // No trust classification — chat workers run system-initiated
            // work — save that another agent's hand-off is never the person's.
            crate::desk_surface::hand_off_trust(request.desk.as_ref().map(|desk| &desk.turn), None),
            Some(live.cancel_token()),
            request.voice_channel.as_deref(),
            request.desk.as_ref(),
        ),
    ))
    .await;
    let progress = match started {
        Ok(progress) => progress,
        Err(_) if live.is_cancelled() => return (requested, Vec::new(), Some(live)),
        // A refused edit reads as the gateway's own refusal of it does.
        Err(e)
            if e.chain()
                .any(|cause| cause.is::<crate::desk_surface::edit::EditRefused>()) =>
        {
            let refused = ChatProgress::Error {
                message: crate::desk_surface::edit::ONLY_THE_LATEST.to_string(),
                about: None,
            };
            return (requested, vec![refused], Some(live));
        }
        Err(e) => {
            let failed = ChatProgress::Error {
                message: format!("Failed to process message: {e}"),
                about: None,
            };
            return (requested, vec![failed], Some(live));
        }
    };
    let (nats, subjects) = (nats.clone(), vec![progress_subject.to_string()]);
    let desk = request.desk.is_some();
    let quick = request.desk.as_ref().map(|desk| {
        crate::quick_reply::QuickTo::at(Arc::clone(service), &request.user, desk.target.clone())
    });
    let conducted = crate::live_turns::conduct(
        &mut live,
        service,
        progress,
        move |rx| forward_progress(rx, nats, subjects, desk),
        quick,
    )
    .await;
    let session_id = conducted.session_id.clone();
    (session_id, conducted.closing(service), Some(live))
}

/// Publish a turn's progress; a Desk turn's (`desk`) also carries what only
/// a Desk gateway knows how to show, so an older gateway never meets it.
pub(crate) async fn forward_progress(
    mut progress_rx: tokio::sync::mpsc::Receiver<ProgressEvent>,
    nats: async_nats::Client,
    subjects: Vec<String>,
    desk: bool,
) {
    let mut published = Published::for_desk(desk);
    while let Some(event) = progress_rx.recv().await {
        for progress in published.of(event) {
            for subject in &subjects {
                publish_progress(&nats, subject, progress.clone()).await;
            }
        }
    }
}

/// A turn's progress as it is published: what it writes told word by word,
/// each once nothing that follows can make it part of a secret.
pub(crate) struct Published {
    desk: bool,
    delivery: AnswerDelivery,
    text: Settled,
    /// The text as it is said aloud, from where that first differs.
    spoken: Option<Settled>,
    /// How what comes next is said aloud.
    speech: Option<String>,
}

impl Published {
    pub(crate) fn for_desk(desk: bool) -> Self {
        Self {
            desk,
            delivery: AnswerDelivery::default(),
            text: Settled::new(crate::desk_surface::shown),
            spoken: None,
            speech: None,
        }
    }

    /// What `event` has published, in order.
    pub(crate) fn of(&mut self, event: ProgressEvent) -> Vec<ChatProgress> {
        self.delivery.note(&event);
        match event {
            ProgressEvent::StreamDelta { text } => self.goes_on(&text),
            // How the text or message that comes next is said.
            ProgressEvent::Speech { text } => {
                self.speech = Some(text);
                Vec::new()
            }
            ProgressEvent::StreamStart => self.ends_with(Some(ChatProgress::StreamStart)),
            ProgressEvent::StreamEnd => self.ends_with(Some(ChatProgress::StreamEnd)),
            // This stream is not reconciled against a final answer, so all a
            // settled answer has is what waited of it.
            ProgressEvent::AnswerSettled => self.ends_with(None),
            ProgressEvent::StreamDiscard { reason } if reason.retracts() => {
                self.begins_anew();
                vec![ChatProgress::StreamDiscard { reason }]
            }
            ProgressEvent::Response { text } if self.delivery.delivers_response() => {
                let message = self.message(&text, false);
                let mut rest = self.ends_with(None);
                rest.extend(message);
                rest
            }
            // Periodic progress check-in: a durable message, which may come
            // while the answer is being written.
            ProgressEvent::CheckIn { note } => self.message(&note, true),
            ProgressEvent::Snapshot(snapshot) if self.desk => {
                vec![ChatProgress::Snapshot(TurnSnapshot {
                    text: self.told_of(&snapshot.text),
                    ..snapshot
                })]
            }
            event => chat_progress(event, self.desk).into_iter().collect(),
        }
    }

    fn goes_on(&mut self, text: &str) -> Vec<ChatProgress> {
        let speech = self.speech.take();
        if speech.is_some() && self.spoken.is_none() {
            self.spoken = Some(self.text.clone());
        }
        let said = speech.as_deref().unwrap_or(text);
        let spoken = self.spoken.as_mut().map(|spoken| spoken.goes_on(said));
        piece(self.text.goes_on(text), spoken)
    }

    /// What waited, now what was being written ends, then `last`.
    fn ends_with(&mut self, last: Option<ChatProgress>) -> Vec<ChatProgress> {
        let spoken = self.spoken.as_mut().map(Settled::ends);
        let mut rest = piece(self.text.ends(), spoken);
        self.begins_anew();
        rest.extend(last);
        rest
    }

    fn begins_anew(&mut self) {
        *self = Self {
            delivery: std::mem::take(&mut self.delivery),
            ..Self::for_desk(self.desk)
        };
    }

    /// A whole message, said aloud as the speech before it says.
    fn message(&mut self, text: &str, check_in: bool) -> Vec<ChatProgress> {
        let speech = self.speech.take().map(|speech| ChatProgress::Speech {
            text: scrub_text(&speech),
        });
        let message = ChatProgress::Message {
            text: scrub_text(text),
            check_in,
        };
        speech.into_iter().chain([message]).collect()
    }

    /// `text`, what the turn has written so far, less what still waits.
    fn told_of(&self, text: &str) -> String {
        match text.strip_suffix(self.text.waiting()) {
            Some(told) => crate::desk_surface::shown(told),
            None => Settled::so_far(crate::desk_surface::shown, text).1,
        }
    }
}

/// One more piece of what is written, and how it is said where it differs.
fn piece(text: More, spoken: Option<More>) -> Vec<ChatProgress> {
    let text = text.into_text();
    let spoken = spoken.map(More::into_text).filter(|said| *said != text);
    if text.is_empty() && spoken.as_ref().is_none_or(String::is_empty) {
        return Vec::new();
    }
    if text.contains("[REDACTED ") {
        tracing::warn!(target: "sentinel", "Credential detected in a streamed answer — redacting");
    }
    let spoken = spoken.map(|text| ChatProgress::Speech { text });
    spoken
        .into_iter()
        .chain([ChatProgress::StreamDelta { text }])
        .collect()
}

/// What `event`, none of the turn's own text, is published as.
fn chat_progress(event: ProgressEvent, desk: bool) -> Option<ChatProgress> {
    match event {
        ProgressEvent::ToolStart { name, detail, .. } => Some(ChatProgress::ToolStart {
            name,
            detail: scrub_text(&detail),
        }),
        ProgressEvent::ToolEnd {
            name,
            success,
            duration_ms,
            ..
        } => Some(ChatProgress::ToolEnd {
            name,
            success,
            duration_ms,
            detail: String::new(),
        }),
        ProgressEvent::LlmCall { .. } => Some(ChatProgress::Typing),
        // The turn's own words: [`Published`] tells them, where they are told.
        ProgressEvent::StreamStart
        | ProgressEvent::StreamDelta { .. }
        | ProgressEvent::Speech { .. }
        | ProgressEvent::StreamEnd
        | ProgressEvent::AnswerSettled
        | ProgressEvent::StreamDiscard { .. }
        | ProgressEvent::Response { .. }
        | ProgressEvent::CheckIn { .. }
        | ProgressEvent::Snapshot(_) => None,
        ProgressEvent::CompactStart => Some(ChatProgress::CompactStart),
        ProgressEvent::CompactEnd => Some(ChatProgress::CompactEnd),
        // A chat posts no previews: nothing to mark.
        ProgressEvent::OutsideContent { .. } => None,
        ProgressEvent::ContextUpdate {
            estimated_tokens,
            context_max,
        } => Some(ChatProgress::ContextUpdate {
            estimated_tokens,
            context_max,
        }),
        ProgressEvent::ApprovalRequired {
            request_id,
            agent_id,
            tool_name,
            detail,
            reason,
            options,
            ..
        } => Some(ChatProgress::ApprovalRequired {
            request_id,
            agent_id,
            tool_name,
            detail,
            reason,
            options,
        }),
        ProgressEvent::SubActivity { source, detail } => {
            // Nested activity from a long-running tool (advisor,
            // coding.session); reuse the ToolStart surface so
            // chat clients show it like any other activity.
            Some(ChatProgress::ToolStart {
                name: source,
                detail: scrub_text(&detail),
            })
        }
        ProgressEvent::Done { .. } => None,
        ProgressEvent::Thinking | ProgressEvent::InjectedMessage { .. } => None,
        ProgressEvent::RateLimited { wait_secs, attempt } => {
            desk.then_some(ChatProgress::RateLimited { wait_secs, attempt })
        }
        ProgressEvent::SlowModelFailover {
            model,
            elapsed_secs,
        } => desk.then_some(ChatProgress::SlowModelFailover {
            model,
            elapsed_secs,
        }),
        ProgressEvent::SlowModelRetry { model } => {
            desk.then_some(ChatProgress::SlowModelRetry { model })
        }
        ProgressEvent::Progress(progress) => desk.then_some(ChatProgress::Progress(progress)),
        ProgressEvent::Session(_) | ProgressEvent::Usage { .. } | ProgressEvent::Budget { .. } => {
            None
        }
        ProgressEvent::File(file) => desk.then_some(ChatProgress::File(file)),
        ProgressEvent::SecretConsumed { .. } => None,
        ProgressEvent::ApprovalResolved { .. } => None,
        ProgressEvent::ConnectRequired { prompt } => Some(ChatProgress::ConnectPrompt { prompt }),
    }
}

/// Publish a ChatProgress event to a NATS subject.
/// Whether a turn's `Response` still needs delivering: not when its answer
/// streamed, which the `Response` restates, but again once what streamed was
/// taken back off screen, or for a notice a turn ends on after asking to
/// connect a login, which no stream carried.
#[derive(Debug, Default)]
pub(crate) struct AnswerDelivery {
    streamed: bool,
}

impl AnswerDelivery {
    pub(crate) fn note(&mut self, event: &ProgressEvent) {
        match event {
            ProgressEvent::StreamDelta { .. } => self.streamed = true,
            ProgressEvent::ConnectRequired { .. } => self.streamed = false,
            ProgressEvent::StreamDiscard { reason } if reason.retracts() => self.streamed = false,
            _ => {}
        }
    }

    pub(crate) fn delivers_response(&self) -> bool {
        !self.streamed
    }
}

/// What follows a turn's answer, in order: its deterministic code citations
/// (once, when it grounded any) and the line saying what ran it, when one is
/// shown.
pub(crate) fn after_answer(
    code_citations: Vec<workforce_core::code_citation::CodeCitation>,
    route: Option<String>,
) -> impl Iterator<Item = ChatProgress> {
    (!code_citations.is_empty())
        .then_some(ChatProgress::CodeCitations {
            citations: code_citations,
        })
        .into_iter()
        .chain(route.map(|line| ChatProgress::Route { line }))
}

pub(crate) async fn publish_progress(
    nats: &async_nats::Client,
    subject: &str,
    progress: ChatProgress,
) {
    match serde_json::to_vec(&progress) {
        Ok(bytes) => {
            if let Err(e) = nats.publish(subject.to_string(), bytes.into()).await {
                warn!(subject, "Failed to publish progress: {}", e);
            }
        }
        Err(e) => {
            warn!("Failed to serialize progress event: {}", e);
        }
    }
}

#[cfg(test)]
mod redaction_tests {
    use super::*;

    // A complete Slack bot token: prefix + 50 chars of body, well over the
    // 20-char minimum the regex requires.
    const FULL_TOKEN: &str = concat!(
        "xoxb-",
        "000000000000-00000000000000-EXAMPLEexampleEXAMPLEexa"
    );
    // Plain non-secret prose used as a control.
    const PLAIN: &str = "hello, this is just regular text without any secrets in it.";

    #[test]
    fn scrub_text_passes_clean_strings_through() {
        assert_eq!(scrub_text(PLAIN), PLAIN);
        assert_eq!(scrub_text(""), "");
    }

    #[test]
    fn scrub_text_redacts_known_credentials() {
        let scrubbed = scrub_text(FULL_TOKEN);
        assert!(!scrubbed.contains("hsuXPRNx2gSH2zeqI9DufAHv"));
        assert_ne!(scrubbed, FULL_TOKEN);
    }
}

#[cfg(test)]
mod published_tests {
    use super::*;
    use workforce_agent::runner::StreamDiscardReason;

    const TOKEN: &str = concat!(
        "xoxb-",
        "000000000000-00000000000000-EXAMPLEexampleEXAMPLEexa"
    );

    fn delta(text: &str) -> ProgressEvent {
        ProgressEvent::StreamDelta { text: text.into() }
    }

    fn speech(text: &str) -> ProgressEvent {
        ProgressEvent::Speech { text: text.into() }
    }

    /// What `events` have published: a piece as its text, with how it is
    /// said where that differs, and anything else by its name.
    fn published(events: Vec<ProgressEvent>) -> Vec<String> {
        let mut published = Published::for_desk(true);
        let named = |progress| match progress {
            ChatProgress::StreamDelta { text } => text,
            ChatProgress::Speech { text } => format!("said:{text}"),
            ChatProgress::Message { text, .. } => format!("message:{text}"),
            ChatProgress::Snapshot(snapshot) => format!("snapshot:{}", snapshot.text),
            other => serde_json::to_value(other).unwrap()["type"]
                .as_str()
                .unwrap()
                .to_string(),
        };
        events
            .into_iter()
            .flat_map(|event| published.of(event))
            .map(named)
            .collect()
    }

    #[test]
    fn words_are_published_as_each_is_done_and_the_last_when_the_stream_ends() {
        let told = published(vec![
            ProgressEvent::StreamStart,
            delta("It wen"),
            delta("t out."),
            ProgressEvent::StreamEnd,
        ]);
        assert_eq!(told, ["stream_start", "It ", "went ", "out.", "stream_end"]);
    }

    /// Whatever ends what is being written tells the last of it first.
    #[test]
    fn nothing_that_waits_outlasts_what_ends_it() {
        for (end, then) in [
            (ProgressEvent::AnswerSettled, None),
            (ProgressEvent::StreamStart, Some("stream_start")),
        ] {
            let told = published(vec![delta("All done"), end]);
            assert_eq!(told[..2], ["All ", "done"]);
            assert_eq!(told.get(2).map(String::as_str), then);
        }
        let checks_in = ProgressEvent::CheckIn {
            note: "Still on it.".into(),
        };
        let told = published(vec![delta("All do"), checks_in, delta("ne. ")]);
        assert_eq!(told, ["All ", "message:Still on it.", "done. "]);
        let stopped = published(vec![delta("All done")]);
        assert_eq!(stopped, ["All "], "a stopped turn says no more");
    }

    #[test]
    fn a_token_in_any_two_pieces_is_published_hidden() {
        let text = format!("It is {TOKEN} now.");
        for cut in 1..text.len() {
            let (first, second) = text.split_at(cut);
            let told = published(vec![delta(first), delta(second), ProgressEvent::StreamEnd]);
            let told = told.concat();
            assert_eq!(told, "It is [REDACTED SLACK_TOKEN] now.stream_end");
        }
    }

    /// As a client says it: a piece's speech, or its text where it has none.
    #[test]
    fn what_is_said_aloud_is_published_with_its_words_and_hides_what_they_do() {
        let (half, rest) = TOKEN.split_at(20);
        let told = published(vec![
            delta("So: "),
            speech("(excited) Use "),
            delta("Use "),
            delta(half),
            speech(&format!("{rest} (calm) no")),
            delta(&format!("{rest} no")),
            delta("w."),
            ProgressEvent::StreamEnd,
        ]);
        let hidden = "[REDACTED SLACK_TOKEN]";
        assert_eq!(
            told,
            [
                "So: ",
                "said:(excited) Use ",
                "Use ",
                &format!("said:{hidden} (calm) "),
                "",
                "said:now.",
                &format!("{hidden} now."),
                "stream_end"
            ]
        );
    }

    #[test]
    fn a_snapshot_says_what_was_published_and_what_follows_goes_on_from_it() {
        let snapshot = |text: &str| {
            ProgressEvent::Snapshot(TurnSnapshot {
                stamp: workforce_common::channels::desk::TurnStamp {
                    turn_ref: None,
                    reply_id: "r".into(),
                },
                since: chrono::Utc::now(),
                status: workforce_common::channels::desk::TurnPhase::Writing,
                text: text.into(),
                joined: Vec::new(),
                progress: None,
            })
        };
        let (half, rest) = TOKEN.split_at(20);
        let told = published(vec![
            delta("Looking"),
            ProgressEvent::StreamEnd,
            snapshot("Looking"),
            ProgressEvent::StreamStart,
            delta(&format!("Use {half}")),
            snapshot(&format!("LookingUse {half}")),
            delta(&format!("{rest} now ")),
        ]);
        assert_eq!(
            told,
            [
                "Looking",
                "stream_end",
                "snapshot:Looking",
                "stream_start",
                "Use ",
                "snapshot:LookingUse ",
                "[REDACTED SLACK_TOKEN] now "
            ]
        );
    }

    #[test]
    fn a_retracted_draft_is_taken_back_with_what_waited_of_it() {
        let discard = |reason| ProgressEvent::StreamDiscard { reason };
        let told = published(vec![
            delta("A dra"),
            discard(StreamDiscardReason::Interrupted),
            ProgressEvent::StreamEnd,
        ]);
        assert_eq!(told, ["A ", "stream_discard", "stream_end"]);
        let kept = published(vec![
            delta("A dra"),
            discard(StreamDiscardReason::Superseded),
            ProgressEvent::StreamEnd,
        ]);
        assert_eq!(kept, ["A ", "dra", "stream_end"]);
    }
}

#[cfg(test)]
mod after_answer_tests {
    use super::*;

    fn kinds(progress: impl Iterator<Item = ChatProgress>) -> Vec<String> {
        progress
            .map(|progress| {
                serde_json::to_value(progress).unwrap()["type"]
                    .as_str()
                    .unwrap()
                    .to_string()
            })
            .collect()
    }

    #[test]
    fn route_published_after_completion() {
        let citation = workforce_core::code_citation::CodeCitation {
            repo: "workforce".into(),
            owner: String::new(),
            repo_name: String::new(),
            commit: "abc123".into(),
            path: "src/lib.rs".into(),
            start_line: 1,
            end_line: 2,
            kind: "fn".into(),
            symbol: "main".into(),
        };
        let line = "Claude Code · sonnet · Alice's plan".to_string();
        assert_eq!(
            kinds(after_answer(vec![citation], Some(line.clone()))),
            ["code_citations", "route"]
        );
        assert_eq!(kinds(after_answer(Vec::new(), Some(line))), ["route"]);
        assert!(kinds(after_answer(Vec::new(), None)).is_empty());
    }

    #[test]
    fn every_turn_closes_with_done() {
        let refused = vec![ChatProgress::Error {
            message: crate::hub_core::live_turns::TURN_STILL_RUNNING.into(),
            about: None,
        }];
        assert_eq!(
            kinds(closing(refused, None, "s-1".into())),
            ["error", "done"]
        );
        assert_eq!(kinds(closing(Vec::new(), None, "s-1".into())), ["done"]);
        let end = ChatProgress::TurnEnd(workforce_common::channels::desk::TurnEnd {
            turn_ref: Some("ref-1".into()),
            reply_id: None,
            command: false,
        });
        assert_eq!(
            kinds(closing(Vec::new(), Some(end), "s-1".into())),
            ["turn_end", "done"],
            "a Desk turn ends before its request does"
        );
    }

    /// What only a Desk gateway shows goes to Desk turns alone, so a gateway
    /// on the previous build never meets a variant it cannot read.
    #[test]
    fn waits_and_snapshots_are_published_for_desk_turns_only() {
        let told = |event, desk| Published::for_desk(desk).of(event);
        let waiting = || ProgressEvent::RateLimited {
            wait_secs: 3,
            attempt: 1,
        };
        let switching = || ProgressEvent::SlowModelFailover {
            model: "fast".into(),
            elapsed_secs: 30,
        };
        let snapshot = || {
            ProgressEvent::Snapshot(workforce_common::channels::desk::TurnSnapshot {
                stamp: workforce_common::channels::desk::TurnStamp {
                    turn_ref: None,
                    reply_id: "r".into(),
                },
                since: chrono::Utc::now(),
                status: workforce_common::channels::desk::TurnPhase::Thinking,
                text: String::new(),
                joined: Vec::new(),
                progress: None,
            })
        };
        let card = || ProgressEvent::Progress(Default::default());
        for event in [waiting(), switching(), snapshot(), card()] {
            assert!(told(event, false).is_empty());
        }
        assert!(matches!(
            told(waiting(), true)[..],
            [ChatProgress::RateLimited {
                wait_secs: 3,
                attempt: 1
            }]
        ));
        assert!(matches!(
            told(switching(), true)[..],
            [ChatProgress::SlowModelFailover { .. }]
        ));
        assert!(matches!(
            told(snapshot(), true)[..],
            [ChatProgress::Snapshot(_)]
        ));
        assert!(matches!(
            told(card(), true)[..],
            [ChatProgress::Progress(_)]
        ));
    }

    /// A check-in goes to every gateway as the message it always was, marked
    /// so one serving a Desk that shows the turn's card keeps it off the chat.
    #[test]
    fn a_check_in_is_a_message_marked_as_one() {
        let note = || ProgressEvent::CheckIn {
            note: "⏳ Still working".into(),
        };
        for desk in [false, true] {
            assert!(matches!(
                &Published::for_desk(desk).of(note())[..],
                [ChatProgress::Message { check_in: true, text }] if text == "⏳ Still working"
            ));
        }
    }
}

#[cfg(test)]
mod answer_delivery_tests {
    use super::*;

    fn delivers(events: Vec<ProgressEvent>) -> bool {
        let mut delivery = AnswerDelivery::default();
        events.iter().for_each(|event| delivery.note(event));
        delivery.delivers_response()
    }

    #[test]
    fn connect_notice_after_streamed_rounds_is_delivered() {
        let delta = || ProgressEvent::StreamDelta {
            text: "partial".into(),
        };
        let prompt = workforce_core::subscription::ConnectPrompt {
            kind: workforce_core::subscription::SubscriptionKind::ChatGpt,
            agent_id: "allan".into(),
            flow_id: None,
            reason: "no ChatGPT login of yours".into(),
            private: true,
            resumes: true,
        };
        assert!(delivers(Vec::new()));
        assert!(
            !delivers(vec![delta()]),
            "a streamed answer is not repeated"
        );
        assert!(delivers(vec![
            delta(),
            ProgressEvent::ConnectRequired { prompt }
        ]));
    }

    #[test]
    fn a_response_after_a_retracted_stream_is_delivered() {
        use workforce_agent::runner::StreamDiscardReason;
        let delta = || ProgressEvent::StreamDelta {
            text: "partial".into(),
        };
        let discard = |reason| ProgressEvent::StreamDiscard { reason };
        assert!(delivers(vec![delta(), discard(StreamDiscardReason::Retry)]));
        assert!(!delivers(vec![
            delta(),
            discard(StreamDiscardReason::Interrupted),
            delta()
        ]));
        assert!(
            !delivers(vec![delta(), discard(StreamDiscardReason::Superseded)]),
            "a superseded draft stays on screen"
        );
    }
}

/// The cancel-then-resend sequence a client runs, end to end through a real
/// NATS server: `WORKFORCE_TEST_NATS_URL=nats://localhost:4222`.
#[cfg(test)]
mod live_control_tests {
    use super::*;
    use std::time::Duration;
    use wiremock::matchers::{body_partial_json, method, path};
    use wiremock::{Mock, ResponseTemplate};
    use workforce_nats::chat::{TurnControl, TurnControlReply};

    fn request(session_id: &str, content: &str) -> NatsChatRequest {
        NatsChatRequest {
            session_id: session_id.into(),
            channel: "ios".into(),
            user: "alice".into(),
            content: content.into(),
            display_content: None,
            attachments: Vec::new(),
            voice_channel: None,
            answers_approvals: false,
            desk: None,
            origin: None,
        }
    }

    async fn next_progress(sub: &mut async_nats::Subscriber) -> ChatProgress {
        let msg = tokio::time::timeout(Duration::from_secs(30), sub.next())
            .await
            .expect("progress in time")
            .expect("subscription open");
        serde_json::from_slice(&msg.payload).unwrap()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_cancelled_turn_settles_silently_and_the_next_message_runs() {
        let Ok(url) = std::env::var("WORKFORCE_TEST_NATS_URL") else {
            return;
        };
        let nats = async_nats::connect(url).await.expect("connect");
        workforce_nats::streams::StreamManager::new(async_nats::jetstream::new(nats.clone()), 1)
            .ensure_all_streams()
            .await
            .expect("streams");
        let tmp = tempfile::tempdir().unwrap();
        let (service, server) = crate::serve::testing::service_on_mock_llm(tmp.path()).await;
        service.set_nats(nats.clone());
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(body_partial_json(serde_json::json!({"stream": true})))
            .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(600)))
            .with_priority(1)
            .up_to_n_times(1)
            .mount(&server)
            .await;

        let agent = service.agent_id.as_str().to_string();
        let session_id = uuid::Uuid::new_v4().to_string();
        let mut progress = nats
            .subscribe(workforce_nats::subjects::agent_progress(
                &agent,
                &session_id,
            ))
            .await
            .unwrap();
        let first = tokio::spawn({
            let (nats, agent, service) = (nats.clone(), agent.clone(), Arc::clone(&service));
            let request = request(&session_id, "check the latest workforce changes");
            async move { process_chat_request(nats, &agent, service, request).await }
        });
        assert!(matches!(
            next_progress(&mut progress).await,
            ChatProgress::Typing
        ));
        while !server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .any(|r| String::from_utf8_lossy(&r.body).contains("\"stream\":true"))
        {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        let cancel = serde_json::to_vec(&TurnControl::Cancel).unwrap();
        let reply = nats
            .request(
                workforce_nats::subjects::turn_control(&agent, &session_id),
                cancel.into(),
            )
            .await
            .expect("the owner answers the cancel");
        let reply: TurnControlReply = serde_json::from_slice(&reply.payload).unwrap();
        assert!(reply.applied, "acknowledged only once settled");
        assert!(matches!(
            service
                .live_turns
                .apply(&session_id, crate::hub_core::live_turns::Control::Cancel)
                .await,
            crate::hub_core::live_turns::Applied::NotLive
        ));
        tokio::time::timeout(Duration::from_secs(30), first)
            .await
            .expect("the stopped turn's worker finishes")
            .unwrap();
        let mut tail = Vec::new();
        loop {
            let event = next_progress(&mut progress).await;
            let done = matches!(event, ChatProgress::Done { .. });
            tail.push(event);
            if done {
                break;
            }
        }
        assert!(
            tail.iter().all(|e| !matches!(
                e,
                ChatProgress::StreamEnd
                    | ChatProgress::StreamDelta { .. }
                    | ChatProgress::Error { .. }
            )),
            "nothing of the stopped turn follows the stop: {tail:?}"
        );

        let second = tokio::spawn({
            let (nats, agent, service) = (nats.clone(), agent.clone(), Arc::clone(&service));
            let request = request(&session_id, "just tell me in the background then");
            async move { process_chat_request(nats, &agent, service, request).await }
        });
        let mut answer = String::new();
        loop {
            match next_progress(&mut progress).await {
                ChatProgress::StreamDelta { text } => answer.push_str(&text),
                ChatProgress::Error { message, .. } => {
                    panic!("the next message was refused: {message}")
                }
                ChatProgress::Done { .. } => break,
                _ => {}
            }
        }
        second.await.unwrap();
        assert_eq!(answer, "done", "the next message ran a fresh turn");
    }
}
