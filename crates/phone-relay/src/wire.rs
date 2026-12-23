use std::future::Future;
use std::pin::pin;
use std::time::Duration;

use axum::extract::ws::{CloseFrame, Message};
use bytes::Bytes;
use futures::stream::{SplitSink, SplitStream};
use futures::{Sink, SinkExt, Stream, StreamExt};
use serde::de::DeserializeOwned;
use serde::Serialize;
use tokio::time::{interval, timeout, Interval, MissedTickBehavior};
use workforce_phone_link::envelope::Reason;

use crate::limits::Pace;
use crate::Timing;

/// A socket's two halves, each with its own limits. What goes wrong with
/// either is a [`Reason`], after which only [`Self::farewell`] is of use.
pub(crate) struct Wire<S> {
    pub(crate) reader: Reader<S>,
    pub(crate) writer: Writer<S>,
    linger: Duration,
}

pub(crate) struct Reader<S> {
    stream: SplitStream<S>,
    pace: Pace,
    quiet_within: Duration,
    /// Whether the other end is the relay itself, so why it closed is so.
    vouched: bool,
}

pub(crate) struct Writer<S> {
    sink: SplitSink<S, Message>,
    ping: Interval,
    write_within: Duration,
}

impl<S, E> Wire<S>
where
    S: Stream<Item = Result<Message, E>> + Sink<Message, Error = E> + Unpin,
{
    /// Reads at most `bytes_per_second`; the rest waits at the other end.
    pub(crate) fn new(socket: S, bytes_per_second: u32, timing: &Timing) -> Self {
        let (sink, stream) = socket.split();
        let mut ping = interval(timing.ping_every);
        ping.set_missed_tick_behavior(MissedTickBehavior::Delay);
        Self {
            reader: Reader {
                stream,
                pace: Pace::new(bytes_per_second),
                quiet_within: timing.quiet_within,
                vouched: false,
            },
            writer: Writer {
                sink,
                ping,
                write_within: timing.write_within,
            },
            linger: timing.linger,
        }
    }

    /// For a socket to another copy.
    pub(crate) fn vouched(mut self) -> Self {
        self.reader.vouched = true;
        self
    }

    /// Closes the socket saying why, and waits a moment for the other end to
    /// have read it: a socket dropped with something unread loses what was
    /// last sent. One that was closed by the other end is answered so.
    pub(crate) async fn farewell(mut self, reason: Reason) {
        let close = Message::Close(Some(CloseFrame {
            code: reason.code(),
            reason: "".into(),
        }));
        let _ = timeout(self.linger, async {
            let _ = self.writer.write(close).await;
            while self.reader.next().await.is_ok() {}
        })
        .await;
    }
}

impl<S, E> Reader<S>
where
    S: Stream<Item = Result<Message, E>> + Unpin,
{
    /// The next text or binary message.
    pub(crate) async fn next(&mut self) -> Result<Message, Reason> {
        loop {
            let message = timeout(self.quiet_within, self.stream.next())
                .await
                .map_err(|_| Reason::Quiet)?
                .and_then(Result::ok)
                .ok_or(Reason::Lost)?;
            self.pace.take(size(&message)).await;
            match message {
                Message::Text(_) | Message::Binary(_) => return Ok(message),
                Message::Ping(_) | Message::Pong(_) => {}
                Message::Close(frame) => {
                    return Err(frame
                        .filter(|_| self.vouched)
                        .map_or(Reason::Ended, |frame| Reason::from_code(frame.code)))
                }
            }
        }
    }

    pub(crate) async fn binary(&mut self) -> Result<Bytes, Reason> {
        match self.next().await? {
            Message::Binary(message) => Ok(message),
            _ => Err(Reason::Broke),
        }
    }

    pub(crate) async fn json<T: DeserializeOwned>(&mut self) -> Result<T, Reason> {
        match self.next().await? {
            Message::Text(text) => read(&text),
            _ => Err(Reason::Broke),
        }
    }
}

impl<S, E> Writer<S>
where
    S: Sink<Message, Error = E> + Unpin,
{
    pub(crate) async fn write(&mut self, message: Message) -> Result<(), Reason> {
        timeout(self.write_within, self.sink.send(message))
            .await
            .map_err(|_| Reason::TooSlow)?
            .map_err(|_| Reason::Lost)
    }

    /// Waits for `next`, pinging the other end meanwhile.
    pub(crate) async fn until<F: Future>(&mut self, next: F) -> Result<F::Output, Reason> {
        let mut next = pin!(next);
        loop {
            tokio::select! {
                next = &mut next => return Ok(next),
                _ = self.ping.tick() => self.write(Message::Ping(Bytes::new())).await?,
            }
        }
    }
}

pub(crate) fn read<T: DeserializeOwned>(text: &str) -> Result<T, Reason> {
    serde_json::from_str(text).map_err(|_| Reason::Broke)
}

pub(crate) fn text(message: &impl Serialize) -> Result<Message, Reason> {
    serde_json::to_string(message)
        .map(|json| Message::Text(json.into()))
        .map_err(|_| Reason::Unavailable)
}

fn size(message: &Message) -> usize {
    match message {
        Message::Text(text) => text.len(),
        Message::Binary(bytes) | Message::Ping(bytes) | Message::Pong(bytes) => bytes.len(),
        Message::Close(_) => 0,
    }
}
