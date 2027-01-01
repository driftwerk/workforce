//! What a turn records: its session turn record, usage, telemetry and
//! the prefixes it observes.

use std::sync::Arc;
use workforce_agent::llm::prefix::{ReplayPrefix, SystemPrefix};
use workforce_agent::llm::types::LlmMessage;
use workforce_agent::runner::RunResult;
use workforce_common::cost::CostTracker;
use workforce_common::persistence::{
    RoundTelemetryRecord, TaskTelemetryRecord, ToolTelemetryRecord,
};
use workforce_common::session::{estimate_tokens, Session, SessionMessage, TurnPrincipal};
use workforce_common::settings::LlmConfig;
use workforce_common::subscription::is_automated_source;
use workforce_common::telemetry::TelemetryStore;

/// Open the session's turn record, naming the user message the turn answers
/// and the principal it runs as, and return the token that ends it. Failure
/// is logged, not propagated — see [`end_turn_record`] — and yields an empty
/// token, which matches no record, so a turn that could not open one can
/// never clear another's.
pub(crate) fn begin_turn_record(
    sessions: &Arc<dyn workforce_common::session::SessionStore>,
    session_id: &str,
    message_id: Option<&str>,
    principal: &TurnPrincipal,
) -> String {
    match sessions.begin_turn(session_id, message_id, principal) {
        Ok(token) => token,
        Err(e) => {
            tracing::warn!(error = %e, session_id, "Failed to open session turn record");
            String::new()
        }
    }
}

/// A turn's record, its session's claim, and the scheduler's messaging
/// context once it is set, held by a setup whose run's task hasn't taken
/// them over: given up when the setup is dropped first, as a turn cut while
/// it sets up is, so no sweep runs it again and no later job is stamped
/// with its place. The claim is let go only once the record is closed, so
/// no turn after it begins on the session while the record is open.
pub(crate) struct Unhanded {
    sessions: Arc<dyn workforce_common::session::SessionStore>,
    session_id: String,
    token: String,
    claim_id: String,
    claim: Option<crate::session_turn_claim::SessionTurnClaim>,
    context: Option<(Arc<dyn crate::hosts::SchedulerHost>, String)>,
}

impl Unhanded {
    pub(crate) fn opened(
        sessions: &Arc<dyn workforce_common::session::SessionStore>,
        session_id: &str,
        token: &str,
        claim: crate::session_turn_claim::SessionTurnClaim,
    ) -> Self {
        Self {
            sessions: Arc::clone(sessions),
            session_id: session_id.to_string(),
            token: token.to_string(),
            claim_id: claim.claim_id().to_string(),
            claim: Some(claim),
            context: None,
        }
    }

    /// The id of the session's claim it holds.
    pub(crate) fn claim_id(&self) -> &str {
        &self.claim_id
    }

    /// Notes that `scheduler`'s messaging context was set for `key`.
    pub(crate) fn set_context(
        &mut self,
        scheduler: &Arc<dyn crate::hosts::SchedulerHost>,
        key: &str,
    ) {
        self.context = Some((Arc::clone(scheduler), key.to_string()));
    }

    /// The run's task takes them over: the claim, for it to hold.
    pub(crate) fn handed(mut self) -> crate::session_turn_claim::SessionTurnClaim {
        self.claim.take().expect("held until handed or given up")
    }

    /// Gives them up now, as a setup that stops itself does ([`Self::given_up`]),
    /// waiting on it; dropped meanwhile, it goes on as a dropped one does.
    pub(crate) async fn close(mut self) {
        if let Some((scheduler, key)) = self.context.clone() {
            scheduler.clear_messaging_context(&key).await;
            self.context = None;
        }
        let given_up = self.given_up();
        if let Err(e) = tokio::task::spawn_blocking(given_up).await {
            tracing::warn!(error = %e, session_id = %self.session_id, "a stopped setup's turn record couldn't be closed");
        }
    }

    /// What gives up its record and claim, run as one: the record closed,
    /// unless the hub is shutting down, whose restart resumes it, and only
    /// then the claim let go, waited on.
    fn given_up(&mut self) -> impl FnOnce() + Send + 'static {
        let (sessions, session_id, token, claim) = (
            Arc::clone(&self.sessions),
            self.session_id.clone(),
            self.token.clone(),
            self.claim.take(),
        );
        move || {
            if !crate::shutdown::in_progress() {
                crate::serve::stop_turn_record(&sessions, &session_id, &token);
            }
            if let Some(claim) = claim {
                claim.release_blocking();
            }
        }
    }
}

impl Drop for Unhanded {
    fn drop(&mut self) {
        if self.claim.is_none() {
            return;
        }
        let runtime = tokio::runtime::Handle::try_current().ok();
        if let (Some((scheduler, key)), Some(runtime)) = (self.context.take(), &runtime) {
            runtime.spawn(async move { scheduler.clear_messaging_context(&key).await });
        }
        let given_up = self.given_up();
        // The store calls block: on the blocking pool when there is one.
        match runtime {
            Some(runtime) => {
                runtime.spawn_blocking(given_up);
            }
            None => given_up(),
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn record_task_telemetry_from_result(
    store: &dyn TelemetryStore,
    cost_tracker: &CostTracker,
    agent_id: &str,
    provider: &str,
    result: &RunResult,
    started_at: chrono::DateTime<chrono::Utc>,
    task_type: Option<&str>,
    ticket_id: Option<&str>,
    description: Option<&str>,
    task_id: Option<&str>,
) {
    let completed_at = chrono::Utc::now();
    let cost_usd = cost_tracker.calculate_cost(
        &result.model,
        result.total_usage.input_tokens as u64,
        result.total_usage.output_tokens as u64,
        result.total_usage.cache_creation_input_tokens as u64,
        result.total_usage.cache_read_input_tokens as u64,
    );

    let round_records: Vec<RoundTelemetryRecord> = result
        .round_details
        .iter()
        .map(|rd| RoundTelemetryRecord {
            round_number: rd.round_number,
            input_tokens: rd.usage.input_tokens as u64,
            output_tokens: rd.usage.output_tokens as u64,
            latency_ms: rd.latency_ms,
            cache_creation_tokens: rd.usage.cache_creation_input_tokens as u64,
            cache_read_tokens: rd.usage.cache_read_input_tokens as u64,
            prompt_size_bytes: rd.prompt_size_bytes as u64,
            response_size_bytes: rd.response_size_bytes as u64,
            tool_count: rd.tool_count,
            stop_reason: rd.stop_reason.clone(),
        })
        .collect();

    let tool_records: Vec<ToolTelemetryRecord> = result
        .tool_invocations
        .iter()
        .map(|inv| ToolTelemetryRecord {
            round_number: 0,
            tool_name: inv.tool_name.clone(),
            success: inv.success,
            duration_ms: inv.duration_ms,
            policy_decision: inv.policy_decision.clone(),
            input_size_bytes: serde_json::to_string(&inv.input)
                .map(|s| s.len() as u64)
                .unwrap_or(0),
            output_size_bytes: serde_json::to_string(&inv.output)
                .map(|s| s.len() as u64)
                .unwrap_or(0),
            denial_reason: inv.denial_reason.clone(),
        })
        .collect();

    if let Err(e) = store.record_task_telemetry(
        &TaskTelemetryRecord {
            agent_id: agent_id.to_string(),
            model: result.model.clone(),
            provider: provider.to_string(),
            input_tokens: result.total_usage.input_tokens as u64,
            output_tokens: result.total_usage.output_tokens as u64,
            cache_creation_input_tokens: result.total_usage.cache_creation_input_tokens as u64,
            cache_read_input_tokens: result.total_usage.cache_read_input_tokens as u64,
            cost_usd,
            rounds: result.rounds,
            duration_ms: result.duration_ms,
            tool_invocation_count: result.tool_invocations.len() as u32,
            success: true,
            error_type: None,
            retry_count: 0,
            task_type: task_type.map(String::from),
            task_id: task_id.map(String::from),
            started_at: started_at.to_rfc3339(),
            completed_at: completed_at.to_rfc3339(),
            // No forecast available for direct serve calls (DW-249)
            forecast_cost_usd: None,
            forecast_rounds: None,
            forecast_confidence: None,
            team_id: None,
            session_id: None,
            model_switches: if result.model_switches.is_empty() {
                None
            } else {
                serde_json::to_string(&result.model_switches).ok()
            },
            ticket_id: ticket_id.map(String::from),
            identity_id: crate::user_config::current_billing_identity_id(),
            description: description.map(String::from),
        },
        &round_records,
        &tool_records,
    ) {
        tracing::warn!("Failed to record telemetry: {}", e);
    }
}

/// How many rounds a conversation that is not a person's own request
/// answers in (a boss's, another agent's hand-off, a check-in), unless
/// `[llm] interactive_max_rounds` says otherwise.
const CONVERSATION_ROUNDS: u32 = 16;

/// Who a turn's rounds are for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Asker {
    /// A job, heartbeat, monitor or workflow step.
    Automated,
    /// A person's own request, which carries on past its cap.
    Person,
    /// Any other conversation, which answers at its cap.
    Conversation,
}

impl Asker {
    /// Who the turn `user` takes on `request` is for.
    pub(crate) fn of(user: &str, request: Option<&super::carry_on::Carrying>) -> Self {
        match (is_automated_source(user), request) {
            (true, _) => Self::Automated,
            (false, Some(_)) => Self::Person,
            (false, None) => Self::Conversation,
        }
    }
}

/// Where a turn's round cap came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RoundCapSource {
    /// The caller's own cap for this one call (a scheduled job, a step).
    Call,
    /// The agent's runtime override (`system.set_max_rounds`).
    Runtime,
    /// `[llm] interactive_max_rounds`, for a person waiting on the turn.
    Interactive,
    /// `[llm] max_rounds`.
    MaxRounds,
    /// [`CONVERSATION_ROUNDS`].
    Conversation,
}

impl RoundCapSource {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Call => "call",
            Self::Runtime => "runtime",
            Self::Interactive => "llm.interactive_max_rounds",
            Self::MaxRounds => "llm.max_rounds",
            Self::Conversation => "conversation default",
        }
    }
}

/// The runner's `max_rounds` for one turn, and where it came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RoundCap {
    pub rounds: u32,
    pub source: RoundCapSource,
}

impl RoundCap {
    /// The cap a turn for `asker` runs with. Priority: the call's own
    /// override, the runtime override, then the agent's configured rounds.
    /// A person's request takes `max_rounds` unless `interactive_max_rounds`
    /// is set, so an agent's rounds reach its people as well as its jobs;
    /// any other conversation keeps the tighter budget it always had.
    pub(crate) fn of(
        call: Option<u32>,
        runtime: Option<u32>,
        asker: Asker,
        llm: &LlmConfig,
    ) -> Self {
        let interactive = llm
            .interactive_max_rounds
            .map(|rounds| Self::from(rounds, RoundCapSource::Interactive));
        let configured = || match asker {
            Asker::Automated => Self::from(llm.max_rounds, RoundCapSource::MaxRounds),
            Asker::Person => {
                interactive.unwrap_or_else(|| Self::from(llm.max_rounds, RoundCapSource::MaxRounds))
            }
            Asker::Conversation => interactive
                .unwrap_or_else(|| Self::from(CONVERSATION_ROUNDS, RoundCapSource::Conversation)),
        };
        call.map(|rounds| Self::from(rounds, RoundCapSource::Call))
            .or_else(|| runtime.map(|rounds| Self::from(rounds, RoundCapSource::Runtime)))
            .unwrap_or_else(configured)
    }

    const fn from(rounds: u32, source: RoundCapSource) -> Self {
        Self { rounds, source }
    }

    /// Say in the log the cap `agent`'s turn runs with.
    pub(crate) fn logged(self, agent: &str) -> u32 {
        tracing::info!(
            agent,
            max_rounds = self.rounds,
            source = self.source.as_str(),
            "Round cap for this turn"
        );
        self.rounds
    }
}

/// Apply a builder's `with_cancel` when the caller has a token, leaving the
/// value untouched when it does not. Keeps the three review construction sites
/// free of the same `match` written three times.
pub(crate) fn with_cancel_opt<T>(
    value: T,
    cancel: Option<&tokio_util::sync::CancellationToken>,
    with: impl FnOnce(T, tokio_util::sync::CancellationToken) -> T,
) -> T {
    match cancel {
        Some(token) => with(value, token.clone()),
        None => value,
    }
}

/// Record this turn's replayed history and say when it did not extend the
/// previous turn's: that is the one moment the message cache re-bills.
/// Returns whether the previous prefix was extended (`true` with none stored).
pub(crate) fn observe_replay_prefix(session: &mut Session, prior: &[LlmMessage]) -> bool {
    let extended = session
        .replay_prefix()
        .and_then(|v| serde_json::from_value::<ReplayPrefix>(v.clone()).ok())
        .is_none_or(|previous| previous.is_extended_by(prior));
    if !extended {
        tracing::info!(
            session_id = %session.id,
            messages = prior.len(),
            "Replayed history is not an extension of the previous turn's"
        );
    }
    if let Ok(value) = serde_json::to_value(ReplayPrefix::of(prior)) {
        session.set_replay_prefix(value);
    }
    extended
}

/// Record this turn's stable system prompt and say when it is not the
/// previous turn's: with the per-turn tail in the task message, that is the
/// only way the system prefix can move between turns. Returns whether it was
/// unchanged (`true` with none stored).
pub(crate) fn observe_system_prefix(session: &mut Session, stable: &str) -> bool {
    let current = SystemPrefix::of(stable);
    let changed = session
        .system_prefix()
        .and_then(|v| serde_json::from_value::<SystemPrefix>(v.clone()).ok())
        .filter(|previous| *previous != current);
    if let Some(previous) = changed {
        tracing::info!(
            session_id = %session.id,
            len_before = previous.len,
            len_after = current.len,
            "Stable system prompt changed since the previous turn"
        );
    }
    if let Ok(value) = serde_json::to_value(current) {
        session.set_system_prefix(value);
    }
    changed.is_none()
}

/// Store the assistant's response with secrets and bank identifiers masked
/// at rest. Unlike
/// ingress (which tokenizes), assistant output is masked — a model echo
/// of a credential must not become a cache-backed marker the agent could
/// later resolve back to cleartext at a sink.
pub(crate) fn add_redacted_assistant_message(
    session: &mut Session,
    response: &str,
    desk: Option<&workforce_common::channels::desk::DeskTurnContext>,
    reply_id: Option<&str>,
) {
    let origin = crate::message_origin::answered(session, desk.and_then(|desk| desk.turn.message));
    add_answer(session, response, desk, reply_id, origin);
}

/// [`add_redacted_assistant_message`], in answer to the message from
/// `origin`.
pub(crate) fn add_answer(
    session: &mut Session,
    response: &str,
    desk: Option<&workforce_common::channels::desk::DeskTurnContext>,
    reply_id: Option<&str>,
    origin: Option<workforce_core::origin::MessageOrigin>,
) {
    let masked = workforce_common::financial::scrubbed(response);
    let tokens = estimate_tokens(&masked);
    let (id, mark) = reply_slot(desk, &session.channel);
    let round = desk.is_none() && answers_boss_round(session);
    let turn = round.then(crate::boss::hands::boss_turn).flatten();
    let mark = match round {
        true => Some(workforce_common::channels::desk::DeskMark {
            note: true,
            turn: turn.map(|turn| turn.id().to_string()),
            ..mark.unwrap_or_default()
        }),
        false => mark,
    };
    session.add_assistant_message_with_id(
        id.or_else(|| reply_id.map(str::to_string))
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
        &masked,
        tokens,
    );
    if let Some(reply) = session.messages.last_mut() {
        reply.desk = mark;
        reply.origin = origin;
    }
}

/// Whether `session`'s turn answers a round of a boss's conversation: its
/// notices, never the person's own message, so what it says is a note. The
/// round is the last user row the model was given, past the rows only the
/// DM shows and the notes the hub wrote since (a compaction's orientation).
pub(crate) fn answers_boss_round(session: &Session) -> bool {
    let check_in = |m: &SessionMessage| m.content.starts_with(crate::desk_surface::CHECK_IN);
    session.is_boss_conversation()
        && session
            .messages
            .iter()
            .rev()
            .find(|m| {
                m.role == workforce_common::session::MessageRole::User
                    && m.is_replayed()
                    && (check_in(m) || !crate::desk_surface::hub_note(m.content.trim()))
            })
            .is_some_and(check_in)
}

/// What a live Desk turn's `invocations`, or a boss conversation's, leave
/// on the answer it just saved in `session`: the files they delivered, so a
/// Desk that missed them live reads them with it, and the tools they ran,
/// as steps.
pub(crate) fn carry_turn(
    session: &mut Session,
    invocations: &[workforce_agent::runner::ToolInvocation],
) {
    let files = crate::desk_attachments::delivered_in(session, invocations);
    let steps = steps_of(invocations);
    if files.is_empty() && steps.is_empty() {
        return;
    }
    let Some(reply) = session.messages.last_mut() else {
        return;
    };
    if !files.is_empty() {
        reply.attachments = Some(files.iter().map(Into::into).collect());
    }
    let mark = reply.desk.get_or_insert_with(Default::default);
    mark.files = files;
    mark.steps = steps;
}

/// The steps a turn's tool runs make, at most
/// [`workforce_common::channels::desk::MAX_STEPS`] of them, the first kept;
/// an advisor call's with what it was asked and said.
pub(crate) fn steps_of(
    invocations: &[workforce_agent::runner::ToolInvocation],
) -> Vec<workforce_common::channels::desk::DeskStep> {
    use workforce_common::channels::desk::{DeskStep, ADVICE_MESSAGE_CHARS, MAX_STEPS};
    let mut room = ADVICE_MESSAGE_CHARS;
    invocations
        .iter()
        .take(MAX_STEPS)
        .map(|i| {
            let step = DeskStep::of(&i.tool_name, i.success, i.duration_ms);
            match advice_of(i, room) {
                Some(advice) => {
                    room = room.saturating_sub(advice.answer.chars().count());
                    step.with_advice(advice)
                }
                None => step,
            }
        })
        .collect()
}

/// What an advisor call asked and was told, secrets hidden and then
/// clipped (so no cut leaves part of one a pattern can't find), its answer
/// to at most `room` characters; `None` for any other tool's call.
fn advice_of(
    i: &workforce_agent::runner::ToolInvocation,
    room: usize,
) -> Option<workforce_common::channels::desk::DeskAdvice> {
    if i.tool_name != crate::advisor::AdvisorTool::NAME {
        return None;
    }
    let text = |v: &serde_json::Value, key: &str| {
        v.get(key)
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
    };
    let (answer, unavailable) = match (
        text(&i.output, "advice"),
        text(&i.output, "advisor_unavailable"),
    ) {
        (Some(advice), _) => (advice, false),
        (None, Some(why)) => (why, true),
        (None, None) => (i.error.clone()?, true),
    };
    let redact = crate::redact::hide_secrets;
    // Past the message's room, the question alone.
    let (answer, room) = match room {
        0 => (
            "This answer is past what one message keeps; the agent has it whole.".to_string(),
            usize::MAX,
        ),
        _ => (redact(&answer), room),
    };
    Some(workforce_common::channels::desk::DeskAdvice::new(
        &redact(&text(&i.input, "question").unwrap_or_default()),
        &answer,
        text(&i.output, "model").map(|m| redact(&m)).as_deref(),
        unavailable,
        room,
    ))
}

/// The id and Desk mark a turn's answer in a session on `channel` is saved
/// with: for a live Desk turn, the id its client was promised and its
/// place; for a turn re-run in a Desk conversation nobody is attending (an
/// approval's resume, a recovered turn), its place, as resumed.
pub(crate) fn reply_slot(
    desk: Option<&workforce_common::channels::desk::DeskTurnContext>,
    channel: &str,
) -> (
    Option<String>,
    Option<workforce_common::channels::desk::DeskMark>,
) {
    match desk {
        Some(desk) => (
            Some(desk.reply_id.clone()),
            Some(workforce_common::channels::desk::DeskMark {
                in_reply_to: desk.turn.message,
                ..desk.turn.place.mark()
            }),
        ),
        None => (
            None,
            workforce_agent::runner::current_desk()
                .filter(|scope| !scope.attended && scope.target.channel == channel)
                .map(|scope| workforce_common::channels::desk::DeskMark {
                    delivery: Some(workforce_common::channels::desk::DeliveryKind::Resumed),
                    ..scope.target.place.mark()
                }),
        ),
    }
}

/// Save a served turn's answer in `session` and keep what its route leaves
/// behind: a CLI route's transcript slot, else the observed usage that
/// calibrates the session's estimate — a CLI's input tokens measure its own
/// transcript, not this conversation. The provider task telemetry files the
/// turn under, when its route names one.
pub(crate) fn settle_served(
    session: &mut Session,
    result: &RunResult,
    route: crate::agent_turn::RouteTag,
    reserved: workforce_common::session::ReservedContext,
    desk: Option<&workforce_common::channels::desk::DeskTurnContext>,
    reply_id: Option<&str>,
    origin: Option<workforce_core::origin::MessageOrigin>,
) -> Option<&'static str> {
    // A spoken reply can be nothing but a direction: said, but with nothing to
    // read, and so nothing to keep. Tools it ran still need their message.
    let nothing_to_read = session.is_voice_turn()
        && result.response.trim().is_empty()
        && result.tool_invocations.is_empty();
    if !nothing_to_read {
        add_answer(session, &result.response, desk, reply_id, origin);
        crate::boss::closing::weigh(session, result);
    }
    if desk.is_some() || session.is_boss_conversation() {
        carry_turn(session, &result.tool_invocations);
    }
    if !route.is_cli() {
        record_observed_usage(session, result, reserved);
    }
    let label = route.label();
    route.settle(session);
    label
}

/// Record the LAST round's provider-reported prompt size on the session so
/// the next turn's compaction check sees the REAL context, and log when
/// reality runs well ahead of the estimate — the drift is ephemeral per-turn
/// content (code-context injection, thread history) the stored-message
/// accounting cannot see, and it is exactly what makes "why didn't
/// compaction fire" undiagnosable without this line.
///
/// Deliberately NOT `total_usage.input_tokens`: that is the SUM of every
/// round's prompt across a multi-round tool turn, which overstates the
/// context several-fold and would grind healthy sessions through emergency
/// compaction (the compaction-storm failure class).
pub(crate) fn record_observed_usage(
    session: &mut Session,
    result: &RunResult,
    reserved: workforce_common::session::ReservedContext,
) {
    let observed = result
        .round_details
        .last()
        .map(|r| {
            r.usage
                .input_tokens
                .saturating_add(r.usage.cache_read_input_tokens)
                .saturating_add(r.usage.cache_creation_input_tokens)
        })
        .unwrap_or(0);
    if observed == 0 {
        return;
    }
    session.record_estimate_calibration(observed, reserved);
    let estimate = session.estimated_total_with_reserved(reserved);
    if observed > estimate.saturating_add(estimate / 5) {
        tracing::info!(
            session_id = %session.id,
            observed,
            estimate,
            calibration = session.estimate_calibration(),
            "Prompt estimate drift: real input tokens ran ahead of stored-message accounting"
        );
    }
    session.record_observed_input_tokens(observed);
}

/// Adds the person's follow-ups a live turn took in (`heard`) to `session`,
/// as they arrived: each under the client's id for it, stamped when it came
/// rather than when the turn saved, and in the turn's Desk place, said by
/// the person.
pub(crate) fn keep_heard(
    session: &mut Session,
    heard: Vec<crate::hub_core::live_turns::Heard>,
    trust_level: Option<workforce_common::trust::TrustLevel>,
    desk: Option<&workforce_common::channels::desk::DeskTurnContext>,
) {
    for follow_up in heard {
        let row = session.add_user_message_with_trust(
            &follow_up.text,
            follow_up.external_id.as_deref(),
            None,
            trust_level,
        );
        if let Some(external_id) = follow_up.external_id.as_deref() {
            crate::boss::closing::mark_round(session, &row, Some(external_id));
        }
        if let Some(said) = session.messages.last_mut() {
            said.timestamp = follow_up.at;
            said.origin = follow_up.origin;
            said.desk = desk.map(|desk| workforce_common::channels::desk::DeskMark {
                speaker: Some(workforce_common::channels::desk::DeskSpeaker::Person),
                ..desk.turn.place.mark()
            });
        }
    }
}

/// The follow-ups `heard` that the run read (`absorbed`), and those it never
/// did, each in the order it arrived. One the client named is known by its
/// id; one it didn't, by who said what.
pub(crate) fn read_by_run(
    heard: Vec<crate::hub_core::live_turns::Heard>,
    absorbed: &[workforce_agent::runner::InjectedUserMessage],
) -> (
    Vec<crate::hub_core::live_turns::Heard>,
    Vec<crate::hub_core::live_turns::Heard>,
) {
    let mut left: Vec<&workforce_agent::runner::InjectedUserMessage> = absorbed.iter().collect();
    heard.into_iter().partition(|h| {
        let found = left.iter().position(|a| match &h.external_id {
            Some(id) => a.external_id.as_deref() == Some(id.as_str()),
            None => a.external_id.is_none() && a.text == h.text && a.user == h.user,
        });
        found.map(|at| left.remove(at)).is_some()
    })
}

/// Once `over` (the turn's task has ended, however), keeps the follow-ups
/// still in `heard`: those of a turn stopped or cut short, which no end path
/// took. They are added to the session's transcript and its archive as they
/// arrived, a phone's only when it may still speak into the turn.
pub(crate) async fn keep_heard_left(
    over: tokio_util::sync::CancellationToken,
    intake: crate::desk_crew::phone_intake::PhoneIntake,
    sessions: Arc<dyn workforce_common::session::SessionStore>,
    session_id: String,
    trust_level: Option<workforce_common::trust::TrustLevel>,
    desk: Option<workforce_common::channels::desk::DeskTurnContext>,
) {
    over.cancelled().await;
    let heard = intake.heard();
    let left = intake.left().await;
    if left.is_empty() {
        heard.kept();
        return;
    }
    let kept = tokio::task::spawn_blocking(move || -> eyre::Result<()> {
        let Some(mut session) = sessions.get(&session_id)? else {
            return Ok(());
        };
        let from = session.messages.len();
        keep_heard(&mut session, left, trust_level, desk.as_ref());
        for msg in crate::serve::save_refreshing_archiving(&sessions, &mut session, from..)? {
            sessions.append_to_archive(&session.id, &msg)?;
        }
        Ok(())
    })
    .await;
    match kept {
        Ok(Ok(())) => {}
        Ok(Err(e)) => tracing::warn!(error = %e, "Failed to keep a stopped turn's follow-ups"),
        Err(e) => tracing::warn!(error = %e, "Keeping a stopped turn's follow-ups panicked"),
    }
    heard.kept();
}

/// What a turn that failed leaves to keep: where its messages start in the
/// session, the follow-ups it took in, and what it failed with after
/// running which tools.
pub(crate) struct FailedTurn<'a> {
    pub archive_base: usize,
    /// Where the messages not archived yet start: the question went before
    /// the run.
    pub archived_upto: usize,
    pub heard: Vec<crate::hub_core::live_turns::Heard>,
    pub trust_level: Option<workforce_common::trust::TrustLevel>,
    pub desk: Option<&'a workforce_common::channels::desk::DeskTurnContext>,
    /// Who asked, in a shared session.
    pub asker: Option<&'a str>,
    /// What the client was told the turn failed with.
    pub error: &'a str,
    /// The tool rows the turn's journal holds.
    pub ran: &'a [workforce_common::session::SessionMessage],
}

/// Keeps what a failed turn was asked: its prompt is saved and archived
/// already, and the follow-ups it took in go to the transcript and the
/// archive, so the conversation still reads them after a restart. A DM
/// turn's failure is archived too, as the agent's row marked failed,
/// pointing at the message the turn was asked with and carrying the tools it
/// ran, and a boss conversation's, when it ran any, as a working note
/// carrying them ([`failed_note`]). Either row is for the person's DM alone:
/// it never enters the transcript the model replays, and a room's turn
/// leaves none, since what a room's conversation keeps is posted to the room
/// as the agent's reply.
pub(crate) fn keep_failed_turn(
    sessions: &Arc<dyn workforce_common::session::SessionStore>,
    session: &mut Session,
    turn: FailedTurn<'_>,
) {
    // Read before its follow-ups are kept: it failed the message it began on.
    let asked = turn.desk.and_then(|desk| desk.turn.message);
    let origin = crate::message_origin::answered(session, asked);
    let unsaved = |session: &Session| {
        session
            .messages
            .get(turn.archived_upto..)
            .unwrap_or_default()
            .to_vec()
    };
    let unarchived = match turn.heard.is_empty() {
        true => unsaved(session),
        false => {
            keep_heard(session, turn.heard, turn.trust_level, turn.desk);
            if let Some(asker) = turn.asker {
                session.attribute_messages_from(turn.archive_base, asker);
            }
            crate::serve::save_refreshing_archiving(sessions, session, turn.archived_upto..)
                .unwrap_or_else(|e| {
                    tracing::warn!(error = %e, "Failed to save a failed turn's follow-ups");
                    unsaved(session)
                })
        }
    };
    for msg in unarchived
        .iter()
        .filter(|m| m.role == workforce_common::session::MessageRole::User)
    {
        if let Err(e) = sessions.append_to_archive(&session.id, msg) {
            tracing::warn!(error = %e, "Failed to archive a failed turn's message");
        }
    }
    let failure = match turn.desk {
        Some(desk) => matches!(
            desk.turn.place,
            workforce_common::channels::desk::DeskPlace::Dm { .. }
        )
        .then(|| failure_row(desk, turn.error, turn.ran)),
        None if session.is_boss_conversation() => failed_note(turn.ran),
        None => None,
    };
    let Some(mut failure) = failure else {
        return;
    };
    failure.origin = origin;
    if let Err(e) = sessions.append_to_archive(&session.id, &failure) {
        tracing::warn!(error = %e, "Failed to archive a turn's failure");
    }
}

/// Keeps in `session` what the boss turn in scope said between its calls
/// before the hub's shutdown cut it off, as its working notes: the turn
/// given its notices again, on any replica, reads them there.
pub(crate) fn keep_cut_notes(
    sessions: &Arc<dyn workforce_common::session::SessionStore>,
    session: &mut Session,
) {
    let notes = crate::boss::hands::boss_turn().map_or_else(Vec::new, |turn| turn.cut_notes());
    if notes.is_empty() {
        return;
    }
    let from = session.messages.len();
    session.total_tokens += notes.iter().map(|m| u64::from(m.tokens)).sum::<u64>();
    session.messages.extend(notes);
    let kept = match crate::serve::save_refreshing_archiving(sessions, session, from..) {
        Ok(kept) => kept,
        Err(e) => {
            tracing::warn!(session_id = %session.id, error = %e, "a cut boss turn's working notes weren't kept");
            return;
        }
    };
    for note in &kept {
        if let Err(e) = sessions.append_to_archive(&session.id, note) {
            tracing::warn!(session_id = %session.id, error = %e, "a cut boss turn's working note wasn't archived");
        }
    }
}

/// The archive row a Desk turn's failure is: the agent's, saying what the
/// client was told, marked failed and pointing at the message the turn was
/// asked with, with the tools the turn ran as its steps.
pub(crate) fn failure_row(
    desk: &workforce_common::channels::desk::DeskTurnContext,
    error: &str,
    ran: &[workforce_common::session::SessionMessage],
) -> workforce_common::session::SessionMessage {
    archive_row(
        workforce_common::financial::scrubbed(error),
        workforce_common::channels::desk::DeskMark {
            in_reply_to: desk.turn.message,
            steps: steps_ran(ran),
            failed: true,
            ..desk.turn.place.mark()
        },
    )
}

/// The archive row a boss conversation's failed turn leaves when it ran
/// tools: a working note saying nothing, with them as its steps, so the
/// cards they left stay in its DM, weighed important as something went
/// wrong. Its error is never shown: the boss's runner says in words when its
/// turns keep failing.
pub(crate) fn failed_note(
    ran: &[workforce_common::session::SessionMessage],
) -> Option<workforce_common::session::SessionMessage> {
    let steps = steps_ran(ran);
    (!steps.is_empty()).then(|| {
        archive_row(
            String::new(),
            workforce_common::channels::desk::DeskMark {
                note: true,
                turn: crate::boss::hands::boss_turn().map(|turn| turn.id().to_string()),
                steps,
                weight: Some(workforce_common::channels::desk::Weight::Important),
                ..Default::default()
            },
        )
    })
}

/// The steps the tool rows `ran` make, the first
/// [`workforce_common::channels::desk::MAX_STEPS`] of them.
fn steps_ran(
    ran: &[workforce_common::session::SessionMessage],
) -> Vec<workforce_common::channels::desk::DeskStep> {
    ran.iter()
        .filter_map(|row| {
            workforce_common::session::message_to_transcript_entry("", row).tool_metadata
        })
        .take(workforce_common::channels::desk::MAX_STEPS)
        .map(|tool| {
            workforce_common::channels::desk::DeskStep::of(
                &tool.name,
                tool.success,
                tool.duration_ms,
            )
        })
        .collect()
}

/// An agent's row for the person's DM alone, saying `content`, marked `mark`.
fn archive_row(
    content: String,
    mark: workforce_common::channels::desk::DeskMark,
) -> workforce_common::session::SessionMessage {
    workforce_common::session::SessionMessage {
        id: uuid::Uuid::new_v4().to_string(),
        role: workforce_common::session::MessageRole::Assistant,
        content,
        tool_data: None,
        timestamp: chrono::Utc::now(),
        tokens: 0,
        external_id: None,
        attachments: None,
        trust_level: None,
        actor: None,
        desk: Some(mark),
        origin: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session_turn_claim::SessionTurnClaim;
    use std::collections::{BTreeMap, HashMap};
    use workforce_common::session::{
        ArchivePage, DeletedMessage, InMemorySessionStore, InterruptedTurn, JournalEntry,
        RedactionStats, SessionContextUsage, SessionExport, SessionSearchResult, SessionStats,
        SessionStore, SetAside, SetAsideRows, ToolCallRecord, TranscriptEntry,
    };

    fn opened(sessions: &Arc<dyn SessionStore>, session: &Session) -> (Unhanded, String) {
        let token = sessions
            .begin_turn(&session.id, None, &TurnPrincipal::default())
            .unwrap();
        let claim = SessionTurnClaim::acquire_or_held(sessions, &session.id).unwrap();
        (
            Unhanded::opened(sessions, &session.id, &token, claim),
            token,
        )
    }

    /// A store keeping what was done to its turns, in order: each turn
    /// record ended, which takes it `slow`, and turn claim released.
    #[derive(Default)]
    struct Ordered {
        inner: InMemorySessionStore,
        slow: std::time::Duration,
        ending: std::sync::atomic::AtomicBool,
        done: parking_lot::Mutex<Vec<&'static str>>,
    }

    impl Ordered {
        /// Until both were done, the order they were.
        async fn both_done(&self) -> Vec<&'static str> {
            let both = async {
                while self.done.lock().len() < 2 {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            };
            tokio::time::timeout(std::time::Duration::from_secs(5), both)
                .await
                .expect("given up on the blocking pool");
            self.done.lock().clone()
        }
    }

    macro_rules! delegated {
        ($($name:ident($($arg:ident: $ty:ty),*) -> $ret:ty;)*) => {
            $(fn $name(&self, $($arg: $ty),*) -> $ret {
                self.inner.$name($($arg),*)
            })*
        };
    }

    impl SessionStore for Ordered {
        fn end_turn(&self, session_id: &str, token: &str) -> eyre::Result<bool> {
            self.ending.store(true, std::sync::atomic::Ordering::SeqCst);
            std::thread::sleep(self.slow);
            let ended = self.inner.end_turn(session_id, token);
            self.done.lock().push("record ended");
            ended
        }

        fn release_turn_claim(&self, session_id: &str, claim_id: &str) -> eyre::Result<()> {
            self.done.lock().push("claim released");
            self.inner.release_turn_claim(session_id, claim_id)
        }

        delegated! {
        find(channel: &str, owner: &str) -> eyre::Result<Option<Session>>;
        get_or_create(channel: &str, owner: &str, agent_id: &str) -> eyre::Result<Session>;
        save(session: &Session) -> eyre::Result<()>;
        begin_turn(session_id: &str, message_id: Option<&str>, principal: &TurnPrincipal) -> eyre::Result<String>;
        live_turns(session_ids: &[String]) -> eyre::Result<HashMap<String, String>>;
        journal_append(session_id: &str, entry: &JournalEntry) -> eyre::Result<()>;
        journal(session_id: &str) -> eyre::Result<Vec<JournalEntry>>;
        journal_clear(session_id: &str) -> eyre::Result<()>;
        journals(prefix: &str) -> eyre::Result<Vec<String>>;
        merge_metadata(session_id: &str, patch: serde_json::Map<String, serde_json::Value>, remove: &[&str]) -> eyre::Result<()>;
        take_pass(session_id: &str, passes: u32) -> eyre::Result<bool>;
        claim_store_owned(session_id: &str, key: &str) -> eyre::Result<Option<serde_json::Value>>;
        settle_store_owned(session_id: &str, key: &str, value: Option<serde_json::Value>) -> eyre::Result<bool>;
        interrupted_turns() -> eyre::Result<Vec<InterruptedTurn>>;
        get(session_id: &str) -> eyre::Result<Option<Session>>;
        list(channel: Option<&str>, limit: usize) -> eyre::Result<Vec<Session>>;
        owners() -> eyre::Result<BTreeMap<String, usize>>;
        delete(session_id: &str) -> eyre::Result<()>;
        read_transcript(session_id: &str) -> eyre::Result<Vec<TranscriptEntry>>;
        export_session(session_id: &str) -> eyre::Result<SessionExport>;
        session_stats(session_id: &str) -> eyre::Result<SessionStats>;
        reset_session(session_id: &str) -> eyre::Result<()>;
        set_session_model(session_id: &str, model: Option<String>) -> eyre::Result<()>;
        set_session_label(session_id: &str, label: Option<String>) -> eyre::Result<()>;
        set_session_owner(session_id: &str, owner: &str, label: Option<String>) -> eyre::Result<()>;
        get_context_usage(session_id: &str) -> eyre::Result<SessionContextUsage>;
        get_session_tool_calls(session_id: &str) -> eyre::Result<Vec<ToolCallRecord>>;
        delete_message(session_id: &str, message_id: &str) -> eyre::Result<()>;
        search_sessions(query: &str, limit: usize) -> eyre::Result<Vec<SessionSearchResult>>;
        truncate_from_message(session_id: &str, message_id: &str) -> eyre::Result<()>;
        delete_person_message(session_id: &str, message_id: &str) -> eyre::Result<DeletedMessage>;
        set_aside_from(session_id: &str, aside: &SetAside<'_>) -> eyre::Result<SetAsideRows>;
        scrub_session(session_id: &str, dry_run: bool) -> eyre::Result<RedactionStats>;
        append_to_archive(session_id: &str, message: &SessionMessage) -> eyre::Result<()>;
        read_archive_page(session_id: &str, before_id: Option<&str>, limit: usize) -> eyre::Result<ArchivePage>;
        read_archive_message(session_id: &str, message_id: &str) -> eyre::Result<Option<TranscriptEntry>>;
        }
    }

    const BOTH: [&str; 2] = ["record ended", "claim released"];

    /// A session saved in `store`, and the store as the hub has it.
    fn saved(store: &Arc<Ordered>) -> (Arc<dyn SessionStore>, Session) {
        let sessions: Arc<dyn SessionStore> = store.clone();
        let session = Session::new("desk", "ann", "robin");
        sessions.save(&session).unwrap();
        (sessions, session)
    }

    /// DW-1302: a setup given up, dropped or stopping itself, lets its
    /// claim go only once its record is closed, so another hub's turn
    /// never takes the session while it still looks taken.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_setup_given_up_closes_its_record_before_it_lets_its_claim_go() {
        let ordered = Arc::new(Ordered::default());
        let (sessions, session) = saved(&ordered);
        let (stopped, _) = opened(&sessions, &session);
        stopped.close().await;
        assert_eq!(*ordered.done.lock(), BOTH);

        ordered.done.lock().clear();
        let (dropped, _) = opened(&sessions, &session);
        drop(dropped);
        assert_eq!(ordered.both_done().await, BOTH);
    }

    /// DW-1302: one stopping itself, dropped while it closes its record, as
    /// a turn cut then is, still lets its claim go only after.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_setup_dropped_while_it_stops_lets_its_claim_go_after_its_record() {
        let ordered = Arc::new(Ordered {
            slow: std::time::Duration::from_millis(300),
            ..Default::default()
        });
        let (sessions, session) = saved(&ordered);
        let (stopping, _) = opened(&sessions, &session);
        let closing = tokio::spawn(stopping.close());
        while !ordered.ending.load(std::sync::atomic::Ordering::SeqCst) {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        closing.abort();
        assert_eq!(ordered.both_done().await, BOTH);
    }

    /// Whether `session`'s turn record `token` is still open, read without
    /// changing it.
    fn open(sessions: &Arc<dyn SessionStore>, session: &Session, token: &str) -> bool {
        sessions
            .live_turns(std::slice::from_ref(&session.id))
            .unwrap()
            .get(&session.id)
            .is_some_and(|open| open == token)
    }

    /// DW-1302: a setup dropped before its run's task took its record over,
    /// as a turn cut while it sets up is, closes the record on the blocking
    /// pool; one that stops itself has closed it once it returns; one handed
    /// over leaves both to the run.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_setup_given_up_before_its_run_closes_its_record_and_one_handed_over_leaves_it() {
        let sessions: Arc<dyn SessionStore> = Arc::new(InMemorySessionStore::new());
        let session = Session::new("desk", "ann", "robin");
        sessions.save(&session).unwrap();

        let (dropped, token) = opened(&sessions, &session);
        assert!(open(&sessions, &session, &token));
        drop(dropped);
        let closed = async {
            while open(&sessions, &session, &token) {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(5), closed)
            .await
            .expect("closed on the blocking pool");

        let (stopped, token) = opened(&sessions, &session);
        stopped.close().await;
        assert!(
            !open(&sessions, &session, &token),
            "closed before it returns"
        );

        let (handed, token) = opened(&sessions, &session);
        let _claim = handed.handed();
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(open(&sessions, &session, &token), "the run's to close");
    }
}
