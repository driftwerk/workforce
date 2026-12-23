use std::convert::Infallible;
use std::pin::pin;
use std::sync::Arc;

use axum::extract::ws::{Message, WebSocket};
use bytes::Bytes;
use futures::future::FusedFuture;
use futures::FutureExt;
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot};
use workforce_phone_link::envelope::{
    ConnectionNo, PassHash, Reason, ToComputer, CONNECTION_WINDOW,
};
use workforce_phone_link::{Who, MAX_MESSAGE};

use crate::limits::Pace;
use crate::room::{Room, Seated};
use crate::wire::{Reader, Wire, Writer};
use crate::Relay;

/// How many messages go to a phone before its computer is told, which leaves it
/// half its window to go on with.
const TELL_EVERY: u32 = CONNECTION_WINDOW as u32 / 2;

/// A phone whose pass was found, for the computer that holds its room.
#[derive(Clone, Copy, Serialize, Deserialize)]
pub(crate) struct Visitor {
    pub(crate) who: Who,
    pub(crate) pass: PassHash,
    pub(crate) version: u8,
}

/// Connects a phone to the computer in `room`, until either is done with it.
/// `wire` is the phone's own socket, or that of the copy it came to.
pub(crate) async fn attach(
    relay: &Relay,
    room: Arc<Room>,
    visitor: Visitor,
    mut wire: Wire<WebSocket>,
) {
    let reason = match admit(relay, room, visitor).await {
        Ok(seated) => carry(relay, seated, visitor, &mut wire).await,
        Err(reason) => reason,
    };
    wire.farewell(reason).await;
}

/// The place is taken before the pass is looked at, so that a pass removed
/// meanwhile either isn't found or closes this place too.
async fn admit(relay: &Relay, room: Arc<Room>, visitor: Visitor) -> Result<Seated, Reason> {
    let seated = room.seat(visitor.who, relay.settings.limits.phones)?;
    relay
        .store
        .admit(room.holding, visitor.who, visitor.pass)
        .await?;
    room.close_before(visitor.who, seated.connection);
    if matches!(visitor.who, Who::Phone(_)) {
        room.a_phone_came();
    }
    Ok(seated)
}

async fn carry(
    relay: &Relay,
    mut seated: Seated,
    visitor: Visitor,
    wire: &mut Wire<WebSocket>,
) -> Reason {
    let (room, connection) = (Arc::clone(&seated.room), seated.connection);
    let opened = ToComputer::Opened {
        connection,
        who: visitor.who,
        version: visitor.version,
    };
    if let Err(reason) = room.tell(opened).await {
        return why_ended(&mut seated.closed, reason).await;
    }
    let pace = Pace::new(relay.settings.limits.bytes_per_second);
    let mut to_phone =
        pin!(to_phone(&mut wire.writer, &mut seated.queue, &room, connection, pace).fuse());
    let reason = tokio::select! {
        closed = &mut seated.closed => closed.unwrap_or(Reason::Away),
        Err(reason) = to_computer(&mut wire.reader, &room, connection) => reason,
        sent = &mut to_phone => match sent {
            Ok(()) => (&mut seated.closed).await.unwrap_or(Reason::Away),
            Err(reason) => reason,
        },
    };
    let reason = why_ended(&mut seated.closed, reason).await;
    room.close(connection, reason);
    if !to_phone.is_terminated() {
        let _ = tokio::time::timeout(relay.settings.timing.write_within, &mut to_phone).await;
    }
    let _ = room.tell(ToComputer::Closed { connection, reason }).await;
    reason
}

/// Why a connection ended when `reason` is what was noticed first: the room's
/// own reason, when it has closed the connection or is about to. It stops
/// taking messages a moment before it says why.
async fn why_ended(closed: &mut oneshot::Receiver<Reason>, reason: Reason) -> Reason {
    match reason {
        Reason::Away if !closed.is_terminated() => closed.await.unwrap_or(reason),
        _ => closed.try_recv().unwrap_or(reason),
    }
}

/// Sends the phone what waits for it, and tells the computer as it goes. Ends
/// once the connection is closed and all of it is sent.
async fn to_phone(
    writer: &mut Writer<WebSocket>,
    queue: &mut mpsc::Receiver<Bytes>,
    room: &Room,
    connection: ConnectionNo,
    mut pace: Pace,
) -> Result<(), Reason> {
    let mut untold = 0;
    while let Some(message) = writer.until(queue.recv()).await? {
        pace.take(message.len()).await;
        writer.write(Message::Binary(message)).await?;
        untold += 1;
        if untold == TELL_EVERY {
            untold = 0;
            let messages = TELL_EVERY;
            room.tell(ToComputer::Sent {
                connection,
                messages,
            })
            .await?;
        }
    }
    Ok(())
}

/// Passes on what the phone sends, until something ends it. `Away` is only
/// ever this room's own reason: a copy that says so has lost the way here.
async fn to_computer(
    reader: &mut Reader<WebSocket>,
    room: &Room,
    connection: ConnectionNo,
) -> Result<Infallible, Reason> {
    loop {
        let message = reader.binary().await.map_err(|reason| match reason {
            Reason::Away => Reason::Lost,
            reason => reason,
        })?;
        if message.len() > MAX_MESSAGE {
            return Err(Reason::Broke);
        }
        room.send(Message::Binary(connection.wrap(&message)))
            .await?;
    }
}
