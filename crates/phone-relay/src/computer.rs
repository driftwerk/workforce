use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::ws::{Message, WebSocket};
use rand::RngCore;
use ring::signature::{UnparsedPublicKey, ED25519};
use tokio::sync::mpsc;
use tokio::time::Instant;
use workforce_phone_link::envelope::{
    challenge_message, ConnectionNo, FromComputer, Nonce, PassHash, Reason, ToComputer,
};
use workforce_phone_link::{RoomId, Who, MAX_MESSAGE};

use crate::limits::Subject;
use crate::room::Room;
use crate::store::Holding;
use crate::wire::{read, text, Reader, Wire, Writer};
use crate::{tag, Relay};

/// Passes a computer may register or remove before it waits for the answers.
const REQUESTS: usize = 16;

/// Serves a computer's socket: its proof, and then its room.
pub(crate) async fn serve(relay: Arc<Relay>, socket: WebSocket) {
    let limits = &relay.settings.limits;
    let phones = u32::try_from(limits.phones).unwrap_or(u32::MAX);
    let pace = limits
        .bytes_per_second
        .saturating_mul(phones.saturating_add(1));
    let mut wire = relay.wire(socket, pace);
    let reason = match relay.unless_stopping(claim(&relay, &mut wire)).await {
        Ok((room, queue)) => hold(&relay, &mut wire, room, queue).await,
        Err(reason) => reason,
    };
    wire.farewell(reason).await;
}

async fn claim(
    relay: &Relay,
    wire: &mut Wire<WebSocket>,
) -> Result<(Arc<Room>, mpsc::Receiver<Message>), Reason> {
    let (limits, timing) = (&relay.settings.limits, &relay.settings.timing);
    let id = prove(relay, wire).await?;
    relay
        .attempt(Subject::Computer(id), limits.attempts_per_room)
        .await?;
    let asked = Instant::now();
    let epoch = relay.store.claim(id, &relay.name, timing.lease).await?;
    let (room, queue) = Room::new(Holding { room: id, epoch }, asked);
    let passes = relay.store.passes(id).await?;
    room.tell(ToComputer::Ready { passes }).await?;
    Ok((room, queue))
}

/// Which room the computer proves is its own.
async fn prove(relay: &Relay, wire: &mut Wire<WebSocket>) -> Result<RoomId, Reason> {
    let nonce = Nonce(nonce());
    wire.writer
        .write(text(&ToComputer::Challenge { nonce })?)
        .await?;
    let proof = relay.in_time(wire.reader.json()).await?;
    let FromComputer::Prove { key, signature } = proof else {
        return Err(Reason::Broke);
    };
    let room = RoomId::of(&key.0);
    UnparsedPublicKey::new(&ED25519, key.0)
        .verify(
            &challenge_message(&nonce, &room, &relay.settings.address),
            &signature.0,
        )
        .map(|()| room)
        .map_err(|_| {
            tracing::warn!(room = %tag(&room), "a computer didn't prove its room, or dials this relay by another address");
            Reason::Refused
        })
}

pub(crate) fn nonce() -> [u8; 32] {
    let mut nonce = [0; 32];
    rand::rngs::OsRng.fill_bytes(&mut nonce);
    nonce
}

async fn hold(
    relay: &Relay,
    wire: &mut Wire<WebSocket>,
    room: Arc<Room>,
    queue: mpsc::Receiver<Message>,
) -> Reason {
    let log =
        tracing::info_span!("room", room = %tag(&room.holding.room), epoch = room.holding.epoch);
    relay.rooms.enter(&room);
    tracing::info!(parent: &log, "a computer connected");
    let (ask, asked) = mpsc::channel(REQUESTS);
    let reason = tokio::select! {
        Err(reason) = send(&mut wire.writer, queue) => reason,
        Err(reason) = listen(&mut wire.reader, &room, ask) => reason,
        Err(reason) = keep_passes(relay, &room, asked) => reason,
        reason = room.over() => reason,
        () = relay.stopping.cancelled() => Reason::Restarting,
    };
    relay.rooms.leave(&room);
    room.empty(match reason {
        Reason::Restarting => Reason::Restarting,
        _ => Reason::Away,
    });
    let _ = relay.store.lease(&[room.holding], Duration::ZERO).await;
    tracing::info!(parent: &log, ?reason, "a computer's connection ended");
    reason
}

async fn send(
    writer: &mut Writer<WebSocket>,
    mut queue: mpsc::Receiver<Message>,
) -> Result<Infallible, Reason> {
    loop {
        let message = writer.until(queue.recv()).await?.ok_or(Reason::Ended)?;
        writer.write(message).await?;
    }
}

async fn listen(
    reader: &mut Reader<WebSocket>,
    room: &Room,
    ask: mpsc::Sender<(Who, Option<PassHash>)>,
) -> Result<Infallible, Reason> {
    loop {
        let said = match reader.next().await? {
            Message::Binary(message) => {
                let (connection, message) = ConnectionNo::unwrap(&message)
                    .filter(|(_, message)| !message.is_empty() && message.len() <= MAX_MESSAGE)
                    .ok_or(Reason::Broke)?;
                room.deliver(connection, message);
                continue;
            }
            Message::Text(text) => read(&text)?,
            _ => continue,
        };
        let asked = match said {
            FromComputer::Register { who, pass } => (who, Some(pass)),
            FromComputer::Remove { who } => (who, None),
            FromComputer::Close { connection, reason } => {
                room.close(connection, reason);
                continue;
            }
            FromComputer::Prove { .. } => return Err(Reason::Broke),
            FromComputer::Unknown => continue,
        };
        ask.send(asked).await.map_err(|_| Reason::Ended)?;
    }
}

/// Registers and removes passes, one after another and beside the computer's
/// messages: Postgres being slow holds up no phone.
async fn keep_passes(
    relay: &Relay,
    room: &Room,
    mut asked: mpsc::Receiver<(Who, Option<PassHash>)>,
) -> Result<Infallible, Reason> {
    while let Some((who, pass)) = asked.recv().await {
        let done = match pass {
            Some(pass) => {
                let limits = relay.settings.pass_limits();
                relay.store.register(room.holding, who, pass, limits).await
            }
            None => {
                let removed = relay.store.remove(room.holding, who).await;
                room.close_all_of(who, Reason::Refused);
                removed
            }
        };
        let answer = match done {
            Ok(()) => ToComputer::Done { who },
            Err(reason) => ToComputer::NotDone { who, reason },
        };
        room.tell(answer).await?;
    }
    Err(Reason::Ended)
}
