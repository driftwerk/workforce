use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::ws::{Message, WebSocket};
use rand::RngCore;
use ring::signature::{UnparsedPublicKey, ED25519};
use tokio::sync::mpsc;
use tokio::time::Instant;
use uuid::Uuid;
use workforce_phone_link::envelope::{
    challenge_message, ConnectionNo, FromComputer, Nonce, PassHash, Reason, ToComputer,
};
use workforce_phone_link::{RoomId, Who, MAX_MESSAGE};

use crate::limits::{Entered, Subject};
use crate::room::Room;
use crate::store::Holding;
use crate::wire::{read, text, Reader, Wire, Writer};
use crate::{tag, Relay};

/// Passes a computer may register or remove before it waits for the answers.
const REQUESTS: usize = 16;
/// How many times an hour's new computers an address may bring in a day.
const HOURS_WORTH_A_DAY: u32 = 5;

/// Serves a computer's socket: its proof, and then its room.
pub(crate) async fn serve(relay: Arc<Relay>, socket: WebSocket, entered: Entered) {
    let limits = &relay.settings.limits;
    let phones = u32::try_from(limits.phones).unwrap_or(u32::MAX);
    let pace = limits
        .bytes_per_second
        .saturating_mul(phones.saturating_add(1));
    let mut wire = relay.wire(socket, pace);
    // Whether refused or done, a computer keeps its place until its socket is
    // closed.
    match relay
        .unless_stopping(claim(&relay, &mut wire, &entered))
        .await
    {
        Ok((holding, leased, passes)) => {
            let (room, queue) = Room::new(holding, entered, leased);
            let reason = match room.tell(ToComputer::Ready { passes }).await {
                Ok(()) => hold(&relay, &mut wire, &room, queue).await,
                Err(reason) => reason,
            };
            let _ = tokio::join!(wire.farewell(reason), relay.store.give_up(holding));
        }
        Err(reason) => wire.farewell(reason).await,
    }
}

/// The room as the computer holds it now, since when, and whose passes open it.
async fn claim(
    relay: &Relay,
    wire: &mut Wire<WebSocket>,
    entered: &Entered,
) -> Result<(Holding, Instant, Vec<Who>), Reason> {
    let (limits, timing) = (&relay.settings.limits, &relay.settings.timing);
    let id = prove(relay, wire).await?;
    relay
        .attempt([(Subject::Computer(id), limits.attempts_per_computer)])
        .await?;
    let admitted = relay.store.admitted(id).await?;
    entered.may_stay(admitted == Some(true))?;
    if admitted.is_none() {
        let networks = entered.client().limits(limits.rooms_per_address);
        relay
            .attempt(networks.flat_map(|(network, most)| {
                [
                    (Subject::NewRooms(network), most),
                    (
                        Subject::NewRoomsToday(network),
                        most.saturating_mul(HOURS_WORTH_A_DAY),
                    ),
                ]
            }))
            .await
            .map_err(|reason| match reason {
                Reason::TooMany => Reason::TooManyNew,
                reason => reason,
            })?;
    }
    let asked = Instant::now();
    let holding = relay.store.claim(id, &relay.name, timing.lease).await?;
    let passes = relay.store.passes(id).await?;
    Ok((holding, asked, passes))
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
    room: &Arc<Room>,
    queue: mpsc::Receiver<Message>,
) -> Reason {
    let timing = &relay.settings.timing;
    let log =
        tracing::info_span!("room", room = %tag(&room.holding.room), epoch = room.holding.epoch);
    relay.rooms.enter(room);
    tracing::info!(parent: &log, "a computer connected");
    let (ask, asked) = mpsc::channel(REQUESTS);
    let reason = tokio::select! {
        Err(reason) = send(&mut wire.writer, queue) => reason,
        Err(reason) = listen(&mut wire.reader, room, ask, timing.offer_lasts) => reason,
        Err(reason) = keep_passes(relay, room, asked) => reason,
        reason = room.over() => reason,
        () = room.lease_runs_out(timing.lease.saturating_sub(timing.lease_margin)) => Reason::Unavailable,
        () = relay.stopping.cancelled() => Reason::Restarting,
    };
    relay.rooms.leave(room);
    room.empty(match reason {
        Reason::Restarting => Reason::Restarting,
        _ => Reason::Away,
    });
    tracing::info!(parent: &log, ?reason, "a computer's connection ended");
    reason
}

/// What a computer asks of its passes.
enum Asked {
    Register {
        phone: Uuid,
        pass: PassHash,
    },
    Offer {
        offer: Uuid,
        pass: PassHash,
        until: Instant,
    },
    Remove(Who),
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
    ask: mpsc::Sender<Asked>,
    offer_lasts: Duration,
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
            FromComputer::Register { phone, pass } => Asked::Register { phone, pass },
            FromComputer::Offer {
                offer,
                pass,
                seconds,
            } => Asked::Offer {
                offer,
                pass,
                until: Instant::now() + offer_lasts.min(Duration::from_secs(seconds.into())),
            },
            FromComputer::Remove { who } => {
                room.close_all_of(who, Reason::Refused);
                Asked::Remove(who)
            }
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
    mut asked: mpsc::Receiver<Asked>,
) -> Result<Infallible, Reason> {
    let (store, limits, held) = (&relay.store, &relay.settings.limits, room.holding);
    while let Some(asked) = asked.recv().await {
        relay.asks.take(held.room).await;
        let (who, done) = match asked {
            Asked::Register { phone, pass } => {
                let who = Who::Phone(phone);
                let kept = store.register(held, who, pass, limits.phone_passes, None);
                (who, kept.await)
            }
            Asked::Offer { offer, pass, until } => {
                let who = Who::Offer(offer);
                let lasts = until.saturating_duration_since(Instant::now());
                let kept = match lasts.is_zero() {
                    true => Err(Reason::Refused),
                    false => {
                        let most = limits.offer_passes;
                        store.register(held, who, pass, most, Some(lasts)).await
                    }
                };
                (who, kept)
            }
            Asked::Remove(who) => {
                let removed = store.remove(held, who).await;
                // It may have come again while its pass still opened the room.
                room.close_all_of(who, Reason::Refused);
                (who, removed)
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
