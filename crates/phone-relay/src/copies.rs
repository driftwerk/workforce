//! How copies of the relay reach each other: a phone that comes to one copy
//! while its computer is connected to another is carried over a socket
//! between the two, on a listener of its own.
//!
//! The copy that is dialed sends a nonce. The other answers with a ticket,
//! which says who the phone is and for which connection of the computer, and
//! its keyed hash under the key the copies share. The hash also covers the
//! nonce and the address that was dialed, so it is of no use again or
//! elsewhere. From then on the socket carries what the phone's would.

use std::convert::Infallible;
use std::sync::Arc;

use axum::extract::ws::{CloseFrame, Message, WebSocket};
use bytes::Bytes;
use futures::{Sink, SinkExt, Stream, TryStreamExt};
use serde::{Deserialize, Serialize};
use tokio_tungstenite::tungstenite;
use workforce_phone_link::envelope::Reason;
use workforce_phone_link::RoomId;

use crate::computer::nonce;
use crate::connection::{attach, Visitor};
use crate::store::Holding;
use crate::wire::{Reader, Wire, Writer};
use crate::{socket_config, Relay};

pub(crate) const COPY_PATH: &str = "/v1/copy";

/// How this copy is reached by the others.
#[derive(Clone)]
pub struct Copy {
    /// The host and port the others dial.
    pub address: String,
    key: [u8; 32],
}

impl Copy {
    /// `secret` is the same for every copy.
    pub fn new(address: String, secret: &str) -> eyre::Result<Self> {
        eyre::ensure!(
            secret.len() >= 32,
            "the key the copies share must have at least 32 characters"
        );
        Ok(Self {
            address,
            key: blake3::derive_key("desk phone relay 2026-12 copies", secret.as_bytes()),
        })
    }

    /// What attempts are counted under on every copy.
    pub(crate) fn attempts_key(&self) -> [u8; 32] {
        blake3::derive_key("desk phone relay 2026-12 attempts", &self.key)
    }

    fn proof(&self, nonce: &[u8], dialed: &str, ticket: &[u8]) -> blake3::Hash {
        let dialed = blake3::hash(dialed.as_bytes());
        blake3::keyed_hash(&self.key, &[nonce, dialed.as_bytes(), ticket].concat())
    }
}

#[derive(Serialize, Deserialize)]
struct Ticket {
    room: RoomId,
    epoch: i64,
    visitor: Visitor,
}

/// Serves another copy's socket, for one of its phones.
pub(crate) async fn serve(relay: Arc<Relay>, socket: WebSocket) {
    let mut wire = relay.wire(socket, relay.settings.limits.bytes_per_second);
    let ticket = relay.unless_stopping(accept(&relay, &mut wire)).await;
    let here = ticket.and_then(|(holding, visitor)| {
        let room = relay.rooms.at(holding).ok_or(Reason::Away)?;
        Ok((room, visitor))
    });
    match here {
        Ok((room, visitor)) => attach(&relay, room, visitor, wire).await,
        Err(reason) => wire.farewell(reason).await,
    }
}

async fn accept(relay: &Relay, wire: &mut Wire<WebSocket>) -> Result<(Holding, Visitor), Reason> {
    let copy = relay.settings.copy.as_ref().ok_or(Reason::Unavailable)?;
    let nonce = nonce();
    wire.writer
        .write(Message::Binary(Bytes::copy_from_slice(&nonce)))
        .await?;
    let message = relay.in_time(wire.reader.binary()).await?;
    let (proof, ticket) = message.split_first_chunk::<32>().ok_or(Reason::Broke)?;
    if copy.proof(&nonce, &copy.address, ticket) != *proof {
        tracing::error!("another copy's proof failed: do all copies have the same key, and dial this one by its own address?");
        return Err(Reason::Unavailable);
    }
    let ticket: Ticket = serde_json::from_slice(ticket).map_err(|_| Reason::Broke)?;
    let holding = Holding {
        room: ticket.room,
        epoch: ticket.epoch,
    };
    Ok((holding, ticket.visitor))
}

/// Carries a phone to the copy its computer is connected to.
pub(crate) async fn bridge(
    relay: &Relay,
    address: &str,
    holding: Holding,
    visitor: Visitor,
    mut phone: Wire<WebSocket>,
) {
    let mut there = match relay
        .unless_stopping(dial(relay, address, holding, visitor))
        .await
    {
        Ok(there) => there,
        Err(reason) => return phone.farewell(reason).await,
    };
    let reason = tokio::select! {
        ended = pass(&mut phone.reader, &mut there.writer) => match ended {
            Ended::From(reason) => reason,
            Ended::To(_) => Reason::Away,
        },
        ended = pass(&mut there.reader, &mut phone.writer) => match ended {
            Ended::From(Reason::Lost | Reason::Quiet) => Reason::Away,
            Ended::From(reason) | Ended::To(reason) => reason,
        },
        () = relay.stopping.cancelled() => Reason::Restarting,
    };
    tokio::join!(phone.farewell(reason), there.farewell(reason));
}

/// Which socket ended the passing on.
enum Ended {
    From(Reason),
    To(Reason),
}

async fn pass<R, W, E, F>(from: &mut Reader<R>, to: &mut Writer<W>) -> Ended
where
    R: Stream<Item = Result<Message, E>> + Unpin,
    W: Sink<Message, Error = F> + Unpin,
{
    let passing = async {
        loop {
            let message = to
                .until(from.next())
                .await
                .map_err(Ended::To)?
                .map_err(Ended::From)?;
            to.write(message).await.map_err(Ended::To)?;
        }
    };
    let ended: Result<Infallible, Ended> = passing.await;
    match ended {
        Err(ended) => ended,
    }
}

async fn dial(
    relay: &Relay,
    address: &str,
    holding: Holding,
    visitor: Visitor,
) -> Result<
    Wire<
        impl Stream<Item = Result<Message, tungstenite::Error>>
            + Sink<Message, Error = tungstenite::Error>
            + Unpin,
    >,
    Reason,
> {
    let copy = relay.settings.copy.as_ref().ok_or_else(|| {
        tracing::warn!("a computer was last connected to another copy of the relay, or to this one before it restarted. If there is another, each needs the settings that copies reach each other by");
        Reason::Away
    })?;
    let ticket = serde_json::to_vec(&Ticket {
        room: holding.room,
        epoch: holding.epoch,
        visitor,
    })
    .map_err(|_| Reason::Unavailable)?;
    let dialing = tokio_tungstenite::connect_async_with_config(
        format!("ws://{address}{COPY_PATH}"),
        Some(socket_config()),
        true,
    );
    let (socket, _) = relay
        .in_time(async { dialing.await.map_err(|_| Reason::Away) })
        .await
        .map_err(|_| {
            tracing::warn!(address, "another copy of the relay didn't answer");
            Reason::Away
        })?;
    let socket = socket
        .map_ok(from_copy)
        .with(|message| std::future::ready(Ok::<_, tungstenite::Error>(to_copy(message))));
    let mut wire = relay.wire(socket, relay.settings.limits.bytes_per_second);
    let nonce = relay
        .in_time(wire.reader.binary())
        .await
        .map_err(|_| Reason::Away)?;
    let proof = copy.proof(&nonce, address, &ticket);
    let message = [proof.as_bytes().as_slice(), &ticket].concat();
    wire.writer
        .write(Message::Binary(message.into()))
        .await
        .map_err(|_| Reason::Away)?;
    Ok(wire)
}

fn from_copy(message: tungstenite::Message) -> Message {
    match message {
        tungstenite::Message::Text(text) => Message::Text(text.as_str().into()),
        tungstenite::Message::Binary(bytes) => Message::Binary(bytes),
        tungstenite::Message::Ping(bytes) => Message::Ping(bytes),
        tungstenite::Message::Pong(bytes) => Message::Pong(bytes),
        tungstenite::Message::Close(frame) => Message::Close(frame.map(|frame| CloseFrame {
            code: frame.code.into(),
            reason: frame.reason.as_str().into(),
        })),
        tungstenite::Message::Frame(_) => Message::Pong(Bytes::new()),
    }
}

fn to_copy(message: Message) -> tungstenite::Message {
    match message {
        Message::Text(text) => tungstenite::Message::Text(text.as_str().into()),
        Message::Binary(bytes) => tungstenite::Message::Binary(bytes),
        Message::Ping(bytes) => tungstenite::Message::Ping(bytes),
        Message::Pong(bytes) => tungstenite::Message::Pong(bytes),
        Message::Close(frame) => {
            tungstenite::Message::Close(frame.map(|frame| tungstenite::protocol::CloseFrame {
                code: frame.code.into(),
                reason: frame.reason.as_str().into(),
            }))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_proof_holds_only_for_its_own_nonce_address_ticket_and_key() {
        let copy = |secret: &str| Copy::new("10.0.0.5:8081".into(), &secret.repeat(32)).unwrap();
        let good = copy("a").proof(&[1; 32], "10.0.0.5:8081", b"ticket");
        assert_eq!(good, copy("a").proof(&[1; 32], "10.0.0.5:8081", b"ticket"));
        for other in [
            copy("b").proof(&[1; 32], "10.0.0.5:8081", b"ticket"),
            copy("a").proof(&[2; 32], "10.0.0.5:8081", b"ticket"),
            copy("a").proof(&[1; 32], "10.0.0.5:808", b"1ticket"),
            copy("a").proof(&[1; 32], "10.0.0.5:8081", b"tickets"),
        ] {
            assert_ne!(good, other);
        }
        assert!(Copy::new("10.0.0.5:8081".into(), "short").is_err());
    }
}
