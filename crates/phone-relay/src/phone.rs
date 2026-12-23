use std::sync::Arc;

use axum::extract::ws::WebSocket;
use workforce_phone_link::envelope::{Opening, Reason};

use crate::connection::{attach, Visitor};
use crate::copies;
use crate::limits::Subject;
use crate::store::Holding;
use crate::wire::Wire;
use crate::Relay;

/// Serves a phone's socket: here when its computer is connected here, and
/// otherwise through the copy it is connected to.
pub(crate) async fn serve(relay: Arc<Relay>, socket: WebSocket) {
    let mut wire = relay.wire(socket, relay.settings.limits.bytes_per_second);
    let found = relay.unless_stopping(find(&relay, &mut wire)).await;
    match found {
        Ok((copy, holding, visitor)) if copy == relay.name => match relay.rooms.at(holding) {
            Some(room) => attach(&relay, room, visitor, wire).await,
            None => wire.farewell(Reason::Away).await,
        },
        Ok((copy, holding, visitor)) => {
            copies::bridge(&relay, &copy, holding, visitor, wire).await;
        }
        Err(reason) => wire.farewell(reason).await,
    }
}

/// Which copy the phone's computer is connected to, once its pass is known.
async fn find(
    relay: &Relay,
    wire: &mut Wire<WebSocket>,
) -> Result<(String, Holding, Visitor), Reason> {
    let opening: Opening = relay.in_time(wire.reader.json()).await?;
    let (room, who, pass) = (opening.room(), opening.who(), opening.pass());
    let at = relay.store.find(room, who, pass).await?;
    relay
        .attempt(
            Subject::Phones(room),
            relay.settings.limits.attempts_per_room,
        )
        .await?;
    let holding = Holding {
        room,
        epoch: at.epoch,
    };
    let visitor = Visitor {
        who,
        pass,
        version: opening.version(),
    };
    Ok((at.copy, holding, visitor))
}
