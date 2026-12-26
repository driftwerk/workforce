//! Says that the floor of the person who holds this hub's Desk moved, as
//! what waits on them there comes and goes outside agents' turns: sessions'
//! questions on Desk's lines and the ones that stopped to be heard from,
//! breakers, plans, and agents asking to hand their boss requests.

use tokio::sync::broadcast::error::RecvError;
use tokio::sync::broadcast::Receiver;
use tokio_util::sync::CancellationToken;
use workforce_desk::crew::Kind;
use workforce_desk::line::LineKind;
use workforce_desk::model::DeskEvent;
use workforce_desk::HAND_NEED;

/// Whether `event` may have moved what the floor lists from Desk.
fn moves_floor(event: &DeskEvent) -> bool {
    match event {
        DeskEvent::Line { message, .. } => message.kind == LineKind::Ask,
        DeskEvent::Activity { event } => matches!(event.kind, Kind::NeedsYou | Kind::Resumed),
        DeskEvent::Breaker { .. }
        | DeskEvent::Plan { .. }
        | DeskEvent::PlanRemoved { .. }
        | DeskEvent::Removed { .. } => true,
        DeskEvent::Setting { key } => key.starts_with(HAND_NEED),
        _ => false,
    }
}

/// Calls `moved` for each of `events` that may have moved the floor, and
/// once when some were missed, until `cancel` or Desk stops.
pub(super) async fn floor_moves_loop(
    mut events: Receiver<DeskEvent>,
    cancel: CancellationToken,
    moved: impl Fn(),
) {
    loop {
        tokio::select! {
            () = cancel.cancelled() => return,
            received = events.recv() => match received {
                Ok(event) if !moves_floor(&event) => {}
                Ok(_) | Err(RecvError::Lagged(_)) => moved(),
                Err(RecvError::Closed) => return,
            },
        }
    }
}
