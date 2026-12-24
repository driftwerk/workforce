//! What a phone may allow with no signature: only what is known to be taken
//! back. Everything else, and whatever can't be told, waits until it can be
//! signed for with Face ID, or is allowed at the computer. It may turn
//! anything down.

use futures::StreamExt as _;
use workforce_desk::floor::{Answer, DecideRef, Need};
use workforce_desk::model::Request;
use workforce_desk::phone::PhoneRefused;
use workforce_desk::shown_request::ShownRequest;
use workforce_desk::{Desk, DeskError};

use crate::agent_registry::AgentRegistry;
use crate::approvals::decide::kept_in;
use crate::approvals::PendingApproval;
use crate::desk_floor::Choice;

/// How many needs of a floor are looked into at once.
const LOOKED_AT_ONCE: usize = 4;

/// How much of its sessions' requests one floor shows, in bytes.
const REQUESTS_MAX: usize = 128 * 1024;

/// What a request that stopped waiting as the floor was read asks.
const ANSWERED: &str = "Answered just now";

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
    let needs = futures::stream::iter(needs)
        .map(|need| shown(registry, desk, need))
        .buffered(LOOKED_AT_ONCE)
        .collect()
        .await;
    within(needs, REQUESTS_MAX)
}

/// `needs` with the requests that `room` bytes hold, those a phone may allow
/// first: any more say they aren't shown.
pub(super) fn within(needs: Vec<Need>, mut room: usize) -> Vec<Need> {
    let allowable = |need: &Need| {
        !need.needs_face_id && need.request.as_ref().is_some_and(|request| request.whole)
    };
    let mut fits = vec![true; needs.len()];
    let (first, rest): (Vec<_>, Vec<_>) = needs
        .iter()
        .enumerate()
        .partition(|(_, need)| allowable(need));
    for (i, need) in first.into_iter().chain(rest) {
        let size = need.request.as_ref().map_or(0, ShownRequest::size);
        match room.checked_sub(size) {
            Some(left) => room = left,
            None => fits[i] = false,
        }
    }
    needs
        .into_iter()
        .zip(fits)
        .map(|(need, fits)| match fits {
            true => need,
            false => Need {
                needs_face_id: false,
                request: need.request.map(ShownRequest::without_fields),
                ..need
            },
        })
        .collect()
}

/// `need` as [`foretold`] shows it, however much others show.
async fn shown(registry: &AgentRegistry, desk: Option<&Desk>, need: Need) -> Need {
    let Answer::Decide { at } = &need.answer else {
        return need;
    };
    if let (Some((session, approval, _)), Some(desk)) = (at.of_session(), desk) {
        return match desk
            .shown_on_phone(session, approval, need.ask.clone())
            .await
        {
            Some(on_phone) => Need {
                request: on_phone.request,
                ask: on_phone.ask,
                needs_face_id: on_phone.needs_face_id,
                ..need
            },
            None => Need {
                ask: ANSWERED.into(),
                ..need
            },
        };
    }
    let may = may_decide(registry, desk, at, Choice::Allow).await;
    Need {
        needs_face_id: matches!(may, Ok(Err(PhoneRefused::NeedsFaceId))),
        ..need
    }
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
