//! What a turn extracts after it ends, and as whom.

use workforce_common::seal::{
    personal_scopes, scope_of_tool, scopes_in, Scopes, SEALED_SCOPES_KEY,
};
use workforce_common::subscription::{is_automated_source, personalizes_prompt};

use crate::serve::prompt_visibility;

pub(crate) fn run_as_principal<'a>(run_as: Option<&'a str>, user: &'a str) -> &'a str {
    run_as.filter(|s| !s.is_empty()).unwrap_or(user)
}

/// Turn-shape gates for the recent-sessions digest, layered on top of the
/// session-shape gates in [`crate::session_digest::digest_target_eligible`]:
/// no automated sources (their sessions are user-keyed `Dm`-classified but
/// nobody is reading), no monitor-style non-personalizing turns, and a
/// private delivery destination — belt-and-braces for a DM-classified
/// session delivering to a channel (e.g. a `run_as` job posting publicly).
pub(crate) fn digest_turn_admits(
    session: &workforce_common::session::Session,
    user: &str,
    channel_id: Option<&str>,
) -> bool {
    personalizes_prompt(user)
        && !is_automated_source(user)
        && prompt_visibility(session, channel_id).is_private()
        && !session.read_personal()
}

/// Mark `session`, for good, with the scopes a turn of it read
/// ([`workforce_common::seal`]): a personal connector a call of
/// `invocations` read, or a tool message it still holds did (a turn that
/// ended before it settled), or a sealed memory or conversation it read
/// back, or what the turn's own flag says (a call through a CLI engine's
/// gate), asked inside the turn's scope. Kept by a patch, so no other
/// writer's save of the session drops it.
pub(crate) fn note_personal_read(
    sessions: &std::sync::Arc<dyn workforce_common::session::SessionStore>,
    session: &mut workforce_common::session::Session,
    invocations: &[workforce_agent::runner::ToolInvocation],
) {
    let scopes: Scopes = workforce_agent::personal::scopes()
        .into_iter()
        .chain(invocations.iter().flat_map(scopes_read))
        .chain(message_scopes(&session.messages))
        .collect();
    if scopes.is_subset(&session.read_scopes()) {
        return;
    }
    session.mark_read_scopes(&scopes);
    let patch = serde_json::Map::from_iter([
        (
            workforce_common::session::PERSONAL_READ_KEY.to_string(),
            serde_json::Value::Bool(true),
        ),
        (
            SEALED_SCOPES_KEY.to_string(),
            serde_json::json!(session.read_scopes()),
        ),
    ]);
    if let Err(e) = sessions.merge_metadata(&session.id, patch, &[]) {
        tracing::warn!(error = %e, session_id = %session.id, "a session that read something private wasn't marked");
    }
}

/// The scopes `call` brought into the turn: its personal connector's, when
/// it answered, and those a sealed memory or a conversation it read back
/// says (every personal connector's when it says none).
fn scopes_read(call: &workforce_agent::runner::ToolInvocation) -> Scopes {
    let read_back = (call
        .output
        .get(workforce_common::session::PERSONAL_READ_KEY)
        == Some(&serde_json::Value::Bool(true)))
    .then(|| {
        scopes_in(&call.output[SEALED_SCOPES_KEY])
            .filter(|scopes| !scopes.is_empty())
            .unwrap_or_else(personal_scopes)
    });
    match call.success {
        false => Scopes::new(),
        true => scope_of_tool(&call.tool_name)
            .map(str::to_string)
            .into_iter()
            .chain(read_back.into_iter().flatten())
            .collect(),
    }
}

/// The personal connectors whose tool messages `messages` hold.
pub(crate) fn message_scopes(
    messages: &[workforce_common::session::SessionMessage],
) -> impl Iterator<Item = String> + '_ {
    messages
        .iter()
        .filter(|m| matches!(m.role, workforce_common::session::MessageRole::Tool))
        .filter_map(|m| {
            m.tool_data
                .as_ref()
                .and_then(|d| d.get("name"))
                .and_then(|n| n.as_str())
                .and_then(scope_of_tool)
                .map(str::to_string)
        })
}

/// Decide whether a completed turn should run passive-memory extraction and/or
/// relationship capture. Pure so both interactive entry points
/// ([`AgentService::process_message`] and
/// [`AgentService::process_message_with_progress`]) share one decision and
/// can't drift — relationship capture was once wired into only the former,
/// silently disabling it for every Slack/web turn (which use the latter).
///
/// Relationship capture is restricted to DM turns (the only context that
/// attributes unambiguously to one human) and to a non-empty principal (the
/// canonical identity the per-user view reads back).
///
/// Both passes are suppressed in a shared (multi-human) session: its turns
/// belong to no single user, so extracting them would widen one room's content
/// — a private channel included — into the agent's global memory, recalled for
/// people who were never in the room.
pub(crate) fn plan_turn_extraction(
    mem: &workforce_common::settings::MemoryConfig,
    turn_tokens: u32,
    is_dm: bool,
    is_shared: bool,
    memory_store_present: bool,
    game_sandboxed: bool,
    principal: &str,
) -> (bool, bool) {
    let want_passive = mem.passive
        && turn_tokens >= mem.passive_min_turn_tokens
        && memory_store_present
        && !game_sandboxed
        && !is_shared;
    let want_relationship = mem.relationship
        && turn_tokens >= mem.relationship_min_turn_tokens
        && is_dm
        && !principal.trim().is_empty();
    (want_passive, want_relationship)
}
