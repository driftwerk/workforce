//! The socket to the relay.

use std::time::Duration;

use bytes::Bytes;
use futures::stream::{SplitSink, SplitStream};
use futures::{SinkExt as _, StreamExt as _};
use serde::Serialize;
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::time::{timeout, timeout_at, Instant};
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, WebSocketConfig};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{connect_async_with_config, MaybeTlsStream, WebSocketStream};
use workforce_phone_link::envelope::{
    ConnectionNo, FromComputer, Reason, RelayAddress, ToComputer,
};
use workforce_phone_link::Who;

use crate::desk_phones::keys::HubKeys;

const CONNECT_WITHIN: Duration = Duration::from_secs(15);
const ANSWER_WITHIN: Duration = Duration::from_secs(10);
const WRITE_WITHIN: Duration = Duration::from_secs(10);
/// How long the relay may say nothing: three of its pings.
const QUIET_WITHIN: Duration = Duration::from_secs(60);
const FAREWELL_WITHIN: Duration = Duration::from_secs(2);
/// The largest message taken: a list of every pass a relay might hold for
/// one hub, with room to spare.
const MAX_SOCKET_MESSAGE: usize = 256 * 1024;

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

pub(super) struct Wire {
    pub reader: Reader,
    pub writer: Writer,
}

pub(super) struct Reader {
    stream: SplitStream<Socket>,
    heard_at: Instant,
}

pub(super) struct Writer(SplitSink<Socket, Message>);

#[derive(Debug)]
pub(super) enum Heard {
    Told(ToComputer),
    From(ConnectionNo, Bytes),
}

/// Dials the relay and proves the room is this hub's: the socket, and whose
/// passes the relay holds.
pub(super) async fn enter(
    dialed_at: &str,
    relay: &RelayAddress,
    keys: &HubKeys,
) -> Result<(Wire, Vec<Who>), Reason> {
    let mut wire = dial(dialed_at).await?;
    let nonce = match wire.answer().await? {
        ToComputer::Challenge { nonce } => nonce,
        _ => return Err(Reason::Broke),
    };
    let proof = keys.prove(&nonce, relay).map_err(|why| {
        tracing::error!(error = %format!("{why:#}"), "this hub couldn't prove itself to the relay");
        Reason::Refused
    })?;
    wire.writer.write(text(&proof)?).await?;
    match wire.answer().await? {
        ToComputer::Ready { passes } => Ok((wire, passes)),
        _ => Err(Reason::Broke),
    }
}

async fn dial(url: &str) -> Result<Wire, Reason> {
    let config = WebSocketConfig::default()
        .max_message_size(Some(MAX_SOCKET_MESSAGE))
        .max_frame_size(Some(MAX_SOCKET_MESSAGE));
    let (socket, _) = timeout(
        CONNECT_WITHIN,
        connect_async_with_config(url, Some(config), true),
    )
    .await
    .map_err(|_| Reason::Quiet)?
    .map_err(|why| {
        tracing::info!(error = %why, "the phones' relay couldn't be reached");
        Reason::Lost
    })?;
    let (sink, stream) = socket.split();
    Ok(Wire {
        reader: Reader {
            stream,
            heard_at: Instant::now(),
        },
        writer: Writer(sink),
    })
}

impl Wire {
    async fn answer(&mut self) -> Result<ToComputer, Reason> {
        match timeout(ANSWER_WITHIN, self.reader.next()).await {
            Ok(Ok(Heard::Told(told))) => Ok(told),
            Ok(Ok(Heard::From(..))) => Err(Reason::Broke),
            Ok(Err(reason)) => Err(reason),
            Err(_) => Err(Reason::Quiet),
        }
    }
}

impl Reader {
    /// What the relay says next. Dropped before it answers, it has taken
    /// nothing.
    pub(super) async fn next(&mut self) -> Result<Heard, Reason> {
        loop {
            let message = timeout_at(self.heard_at + QUIET_WITHIN, self.stream.next())
                .await
                .map_err(|_| Reason::Quiet)?
                .and_then(Result::ok)
                .ok_or(Reason::Lost)?;
            self.heard_at = Instant::now();
            match message {
                Message::Text(said) => {
                    return serde_json::from_str(&said)
                        .map(Heard::Told)
                        .map_err(|_| Reason::Broke)
                }
                Message::Binary(message) => {
                    return ConnectionNo::unwrap(&message)
                        .map(|(connection, message)| Heard::From(connection, message))
                        .ok_or(Reason::Broke)
                }
                Message::Close(frame) => {
                    return Err(
                        frame.map_or(Reason::Ended, |frame| Reason::from_code(frame.code.into()))
                    )
                }
                Message::Ping(_) | Message::Pong(_) | Message::Frame(_) => {}
            }
        }
    }
}

impl Writer {
    /// Writes what `queue` gives, until that fails.
    pub(super) async fn write_all(&mut self, mut queue: mpsc::Receiver<Message>) -> Reason {
        while let Some(message) = queue.recv().await {
            if let Err(reason) = self.write(message).await {
                return reason;
            }
        }
        Reason::Ended
    }

    async fn write(&mut self, message: Message) -> Result<(), Reason> {
        timeout(WRITE_WITHIN, self.0.send(message))
            .await
            .map_err(|_| Reason::TooSlow)?
            .map_err(|_| Reason::Lost)
    }

    /// Closes the socket, so the relay needn't find out that it went.
    pub(super) async fn farewell(&mut self) {
        let close = Message::Close(Some(CloseFrame {
            code: Reason::Ended.code().into(),
            reason: "".into(),
        }));
        let _ = timeout(FAREWELL_WITHIN, self.0.send(close)).await;
    }
}

pub(super) fn text(message: &impl Serialize) -> Result<Message, Reason> {
    serde_json::to_string(message)
        .map(|json| Message::Text(json.into()))
        .map_err(|_| Reason::Broke)
}

pub(super) fn closing(connection: ConnectionNo, reason: Reason) -> FromComputer {
    FromComputer::Close { connection, reason }
}
