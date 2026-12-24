//! What a phone may allow with no signature: only what is known to be taken
//! back. Everything else, and whatever can't be told, waits until it can be
//! signed for with Face ID, or is allowed at the computer. It may turn
//! anything down.

use workforce_desk::floor::{Answer, DecideRef, Need};
use workforce_desk::model::{Decision, Request};
use workforce_desk::phone::PhoneRefused;
use workforce_desk::{Desk, DeskError};

use crate::agent_registry::AgentRegistry;
use crate::approvals::decide::kept_in;
use crate::approvals::PendingApproval;
use crate::desk_floor::Choice;

/// Whether a phone may answer the need `at` with `choice`, and the session's
/// request that was judged, if one was; the error is one that no longer
/// waits.
pub(crate) async fn may_decide(
    registry: &AgentRegistry,
    desk: Option<&Desk>,
    at: &DecideRef,
    choice: Choice,
) -> Result<Result<Option<Request>, PhoneRefused>, DeskError> {
    if matches!(choice, Choice::Deny | Choice::Cancel) {
        return Ok(Ok(None));
    }
    if let (Some((session, approval, revision)), Some(desk)) = (at.of_session(), desk) {
        return desk
            .phone_may_decide(session, approval, choice.decision(), revision)
            .await;
    }
    Ok(match at {
        DecideRef::Routed { request_id, .. } => {
            requests_undoable(registry, std::slice::from_ref(request_id))
        }
        DecideRef::Batch { request_ids, .. } => requests_undoable(registry, request_ids),
        DecideRef::Session { .. }
        | DecideRef::Codex { .. }
        | DecideRef::Prompt { .. }
        | DecideRef::Config { .. }
        | DecideRef::Breaker { .. }
        | DecideRef::Plan { .. }
        | DecideRef::Hand { .. }
        | DecideRef::Other => Err(PhoneRefused::NeedsFaceId),
    }
    .map(|()| None))
}

/// `needs` as a phone's floor shows them: a session's with all its request
/// asks to do, and each saying beforehand whether [`may_decide`] keeps its
/// Allow for Face ID.
pub(crate) async fn foretold(
    registry: &AgentRegistry,
    desk: Option<&Desk>,
    needs: Vec<Need>,
) -> Vec<Need> {
    futures::future::join_all(needs.into_iter().map(|need| async move {
        let Answer::Decide { at } = &need.answer else {
            return need;
        };
        let session = at.of_session().zip(desk);
        let (request, ask) = session
            .and_then(|((id, approval, _), desk)| {
                desk.request_for_phone(id, approval, need.ask.clone())
            })
            .map_or_else(
                || (None, need.ask.clone()),
                |(request, ask)| (Some(request), ask),
            );
        let may = match (session, &request) {
            (Some(((id, approval, _), desk)), Some(shown)) => {
                desk.phone_may_decide(id, approval, Decision::Allow, Some(&shown.revision))
                    .await
            }
            _ => may_decide(registry, desk, at, Choice::Allow).await,
        };
        Need {
            needs_face_id: matches!(may, Ok(Err(PhoneRefused::NeedsFaceId))),
            request,
            ask,
            ..need
        }
    }))
    .await
}

/// Whether every one of the agents' requests `ids` is known to be undoable.
fn requests_undoable(registry: &AgentRegistry, ids: &[String]) -> Result<(), PhoneRefused> {
    let rows = kept_in(registry).ok().and_then(|(_, store)| {
        ids.iter()
            .map(|id| store.get(id).ok().flatten())
            .collect::<Option<Vec<_>>>()
    });
    undoable(registry, &rows.unwrap_or_default())
}

/// Whether every one of `rows` is known to be undoable, as its agent's own
/// tool says of the call; none at all aren't.
pub(crate) fn undoable(
    registry: &AgentRegistry,
    rows: &[PendingApproval],
) -> Result<(), PhoneRefused> {
    let known = !rows.is_empty()
        && rows
            .iter()
            .all(|row| crate::approvals::trust::undoable(registry, row).is_some());
    known.then_some(()).ok_or(PhoneRefused::NeedsFaceId)
}
