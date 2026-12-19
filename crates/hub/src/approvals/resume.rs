//! Resume launcher — deterministic pre-execution of the approved action.
//!
//! On **approve** a fresh turn runs in the original session as the
//! requester; the runner pre-executes the persisted `(tool, input)` via
//! the [`CURRENT_PREEXECUTE`] task-local, seeds the real result into
//! history, and continues. On **deny**/**expire** the same turn runs with
//! no pre-execution and a directive so the agent reacts (tells the user /
//! picks another path) instead of silently dropping the thread.

use std::sync::Arc;

use workforce_agent::runner::{
    with_desk, PreExecutedTool, CURRENT_CHANNEL_ID, CURRENT_PREEXECUTE, CURRENT_THREAD_ID,
};
use workforce_common::channels::OutboundMessage;

use super::store::{ApprovalOutcome, PendingApproval};
use crate::agent_registry::AgentRegistry;
use crate::serve::AgentService;

/// Resolve the [`AgentService`] for a pending row's agent. The resume turn
/// MUST run on the agent that requested the approval — its system prompt
/// and tool registry are what the pre-executed action depends on — so we
/// look it up by `row.agent_id` and only fall back to the default service
/// when that agent is unknown (e.g. renamed since the request was filed).
pub fn resume_service(
    registry: &Arc<AgentRegistry>,
    row: &PendingApproval,
) -> Option<Arc<AgentService>> {
    registry
        .get(&row.agent_id)
        .or_else(|| registry.resolve(None))
}

/// Launch the resume turn for a resolved approval and deliver the agent's
/// response into the original conversation. Runs on the requesting agent's
/// service. `resolver_display` is a human-readable mention/name for the
/// directive.
pub async fn launch_resume(
    registry: &Arc<AgentRegistry>,
    row: &PendingApproval,
    outcome: ApprovalOutcome,
    resolver_display: &str,
) {
    // A linked engine's ask: nothing here asked it, so nothing resumes.
    if row.tool_name == crate::boss_links::asks::TOOL {
        return;
    }
    let Some(svc) = resume_service(registry, row) else {
        tracing::warn!(request = %row.request_id, agent = %row.agent_id, "no service to resume approval");
        return;
    };
    let svc = &svc;
    let kept = svc
        .pending_approval_store
        .read()
        .clone()
        .and_then(|store| store.kept(&row.request_id).ok().flatten());
    // A declined ask offered again that isn't taken up: the turn that asked
    // already finished without it and said so.
    if kept == Some(super::store::Kept::Redo) && outcome != ApprovalOutcome::Approved {
        return;
    }
    let declined =
        outcome == ApprovalOutcome::Expired && kept == Some(super::store::Kept::Reminded);
    let directive = directive_for(row, outcome, resolver_display, declined);
    let channel_id = row.channel_id.clone().unwrap_or_default();
    // The thread its answer goes to, so what the turn says beside it (a
    // notice) is said there too.
    let thread_id = row.thread_ts.clone().unwrap_or_default();
    // A request made in a Desk conversation, or by a run made in one, is
    // resumed answering to it, unattended.
    let session = svc
        .sessions
        .find(&row.session_key, &row.requester_id)
        .ok()
        .flatten();
    // A Desk group's boss conversation is resumed with nobody there, as the
    // wake it came from was: what else it would ask goes to its person.
    let boss = session.as_ref().is_some_and(|s| {
        crate::boss_links::conversation::BossConversation::of(
            s,
            svc.agent_id.as_str(),
            &row.requester_id,
        )
        .is_some()
    });
    let desk = session.and_then(|session| {
        session
            .desk_origin()
            .map(|target| workforce_common::channels::desk::DeskScope {
                target,
                owner: session.owner,
                attended: false,
                relayed: false,
                relayed_by: None,
            })
    });

    // Mirror the scheduler: scope the delivery channel so the resumed
    // turn loads the right per-user visibility, then (for approve) scope
    // the exact tool the human authorised so the runner pre-executes it.
    // It carries the origin the turn that asked carried, not the one of
    // whoever answered.
    let origin = match boss {
        true => crate::boss_links::wake::ORIGIN.to_string(),
        false => row.origin.clone().unwrap_or_default(),
    };
    // Whether the resumed turn read outside content: its answer is then
    // posted marked so.
    let armed = workforce_agent::security::monitor::Armed::new();
    // The asking turn's guard, kept on its row: the continuation runs under
    // it, whatever the session's other turns did meanwhile.
    let kept = row
        .content_scope
        .as_ref()
        .map(|kept| crate::monitor::scope::guard_of(kept, &row.request_id));
    if let Some(guard) = &kept {
        guard.kept_by(armed.keeper());
    }
    let result = workforce_agent::runner::CURRENT_AUTOMATED_ORIGIN
        .scope(
            origin,
            workforce_agent::runner::with_content_guard(
                kept,
                workforce_agent::runner::with_guard_keeper(Some(armed.keeper()), async {
                    match outcome {
                        ApprovalOutcome::Approved => {
                            let pre = PreExecutedTool {
                                tool_name: row.tool_name.clone(),
                                tool_input: row.tool_input.clone(),
                            };
                            with_desk(
                                desk,
                                CURRENT_CHANNEL_ID.scope(
                                    channel_id.clone(),
                                    CURRENT_THREAD_ID.scope(
                                        thread_id.clone(),
                                        CURRENT_PREEXECUTE
                                            .scope(pre, run_turn(svc, row, &directive)),
                                    ),
                                ),
                            )
                            .await
                        }
                        ApprovalOutcome::Denied | ApprovalOutcome::Expired => {
                            with_desk(
                                desk,
                                CURRENT_CHANNEL_ID.scope(
                                    channel_id.clone(),
                                    CURRENT_THREAD_ID
                                        .scope(thread_id.clone(), run_turn(svc, row, &directive)),
                                ),
                            )
                            .await
                        }
                    }
                }),
            ),
        )
        .await;

    match result {
        Ok(response) if !response.trim().is_empty() => {
            deliver(svc, row, &response, armed.is_armed()).await;
        }
        Ok(_) => {}
        Err(e) => {
            tracing::warn!(error = %e, request = %row.request_id, "approval resume turn failed")
        }
    }
}

async fn run_turn(
    svc: &Arc<AgentService>,
    row: &PendingApproval,
    directive: &str,
) -> eyre::Result<String> {
    // The session is keyed on `(channel = session_key, owner = user)`, so the
    // resume must pass the requester as `user` to reload the *original*
    // conversation (with the agent's "I've requested approval…" turn) rather
    // than minting a fresh empty session. `run_as` resolves the requester's
    // creds/memory the same way the original turn did. A person's message
    // started the turn that asked: this one carries it on, as a chat turn
    // (a scheduled job's, a monitor's or a wake's stays as it was).
    crate::serve::chat_turn_if(
        row.chat,
        svc.process_message(
            &row.session_key,
            &row.requester_id,
            directive,
            None,
            None,
            row.channel_id.as_deref(),
            row.thread_ts.as_deref(),
            None,
            None,
            None,
            None,
            None,
            Some(&row.requester_id),
        ),
    )
    .await
}

/// What every turn resumed on a decided approval is told first.
pub(crate) const APPROVAL_DIRECTIVE: &str = "[Approval] ";

/// `declined` when the request was an ask of an agent acting on its own,
/// which silence declines.
fn directive_for(
    row: &PendingApproval,
    outcome: ApprovalOutcome,
    resolver: &str,
    declined: bool,
) -> String {
    let tool = &row.tool_name;
    match outcome {
        ApprovalOutcome::Expired if declined => format!(
            "{APPROVAL_DIRECTIVE}Not done: nobody answered your request to run `{tool}`, so it \
             was declined. Finish without it and say so."
        ),
        ApprovalOutcome::Approved => format!(
            "{APPROVAL_DIRECTIVE}{resolver} approved your request to run `{tool}`; the action has been \
             carried out — its result is above. Continue from that result."
        ),
        ApprovalOutcome::Denied => format!(
            "{APPROVAL_DIRECTIVE}{resolver} denied your request to run `{tool}`; do not perform it. \
             Inform the user and proceed accordingly."
        ),
        ApprovalOutcome::Expired => format!(
            "{APPROVAL_DIRECTIVE}your request to run `{tool}` expired without approval and was not \
             carried out. Inform the user and pick another path if appropriate."
        ),
    }
}

/// Deliver the resumed turn's `response` to the original conversation:
/// its Slack thread, mirroring the scheduler's surface fan-out, else the
/// Desk conversation it answers to. `outside` when that turn read outside
/// content, so the post is marked so.
async fn deliver(svc: &Arc<AgentService>, row: &PendingApproval, response: &str, outside: bool) {
    let Some(channel) = row.channel_id.clone().filter(|c| !c.is_empty()) else {
        let session = svc
            .sessions
            .find(&row.session_key, &row.requester_id)
            .ok()
            .flatten();
        if let Some(session) = session {
            match crate::desk_surface::resumed(svc, &session, &row.requester_id, response).await {
                // A Desk group's boss conversation has no Desk origin: its
                // answer goes to whoever watches the conversation.
                Ok(false) if session.claims_desk_boss() => {
                    if let Some(push) = crate::session_push::installed() {
                        push.deliver(&session.id, response).await;
                    }
                }
                Ok(_) => {}
                Err(e) => {
                    tracing::warn!(error = %e, request = %row.request_id, "failed to deliver approval-resume response to Desk")
                }
            }
        }
        return;
    };
    let registry = svc.surface_registry.read().await;
    let surfaces = match &row.workspace_id {
        Some(ws) => {
            let key = workforce_common::channels::SurfaceKey::workspace("slack", ws.clone());
            registry
                .get(&key)
                .map(|s| vec![Arc::clone(s)])
                .unwrap_or_else(|| registry.all_for("slack"))
        }
        None => registry.all_for("slack"),
    };
    for surface in surfaces {
        if let Err(e) = surface
            .send_message(&OutboundMessage {
                channel: channel.clone(),
                text: response.to_string(),
                thread_id: row.thread_ts.clone(),
                username: None,
                icon_url: None,
                blocks: None,
                outside,
            })
            .await
        {
            tracing::warn!(error = %e, "failed to deliver approval-resume response");
        }
    }
}
