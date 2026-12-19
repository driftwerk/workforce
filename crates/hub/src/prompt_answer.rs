//! Answering an agent's prompt in a live turn, however the person answers:
//! the card in their conversation (`permission_response` on `/ws`) or a
//! quick action on Desk's floor (`POST /api/desk/needs/decide`). Both reach
//! the turn the same way, on whichever replica runs it. A prompt the turn
//! no longer waits on because it was routed durably (an agent that acts on
//! its own asks so) is decided on its row instead, as its approver.

use workforce_core::policy::PermissionChoice;
use workforce_nats::chat::TurnControl;

use crate::agent_registry::AgentRegistry;
use crate::approvals::decide::{decide, Decided, Decider};
use crate::gateway::{owns_session, steer};
use crate::serve::AgentService;

/// Why an answer reached no prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Unanswered {
    /// The session is not the answerer's.
    NotYours,
    /// No live turn took the answer: it ended, or the prompt went.
    NotLive,
}

/// Answer `request_id` in `session_id`'s live turn with `choice`, as
/// `owner`, the person the session's turns run as, from paired `device`
/// where the answer names one.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn answer(
    nats: Option<&async_nats::Client>,
    registry: &std::sync::Arc<AgentRegistry>,
    service: &AgentService,
    owner: &str,
    device: Option<&str>,
    session_id: &str,
    request_id: &str,
    choice: PermissionChoice,
) -> Result<(), Unanswered> {
    if !owns_session(service.sessions.as_ref(), session_id, owner) {
        return Err(Unanswered::NotYours);
    }
    // Only an answer that may answer is noted as answering: the activity
    // names the device it came from.
    #[cfg(feature = "postgres")]
    crate::desk_computer::answered_from(request_id, device);
    #[cfg(not(feature = "postgres"))]
    let _ = device;
    let control = TurnControl::Approval {
        request_id: request_id.to_string(),
        approved: choice.is_allow(),
        user: owner.to_string(),
        choice: Some(choice),
    };
    if steer(nats, service, session_id, control).await.applied() {
        return Ok(());
    }
    match decide(registry, request_id, Decider::Person(owner), choice).await {
        Ok(Decided::Resolved(_)) => Ok(()),
        _ => Err(Unanswered::NotLive),
    }
}
