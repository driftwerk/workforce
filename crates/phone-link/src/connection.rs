use std::collections::VecDeque;
use std::time::Instant;

use bytes::Bytes;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::frame::{Frame, Priority, ResetReason, StreamId};
use crate::handshake::{Access, Admission, Handshake, Introduction, Shaken};
use crate::keys::{LinkKeys, PublicKey, RoomId, Secret};
use crate::session::Session;
use crate::streams::Streams;
use crate::words::Words;
use crate::LinkError;

/// The first thing a phone says once the handshake is done.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Hello {
    /// The version of the requests it makes.
    pub protocol: u32,
    #[serde(default)]
    pub features: Vec<String>,
}

/// A computer's answer to [`Hello`].
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum Welcome {
    /// The phone may open streams.
    Ready {
        protocol: u32,
        #[serde(default)]
        features: Vec<String>,
        /// What the phone keeps, when this connection paired it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        paired: Option<Paired>,
    },
    /// The person didn't allow this phone.
    Declined,
    /// The person removed this phone: it deletes what it saved.
    Removed,
    /// Too old for this computer.
    UpdatePhone,
    /// Too new for this computer.
    UpdateComputer,
}

/// What a newly paired phone comes back with.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Paired {
    pub phone: Uuid,
    /// Its pass to the computer's room on the relay.
    pub pass: Secret,
}

/// Something that happened on a connection.
#[derive(Debug, Clone)]
#[cfg_attr(test, derive(PartialEq))]
pub enum Event {
    /// On a phone being paired: the words for the person to compare.
    Words(Words),
    /// On the computer: a phone holding the offer's secret asks to be paired.
    Introduced {
        key: PublicKey,
        introduction: Introduction,
        words: Words,
    },
    /// On the computer: the phone is who it says, and waits for a
    /// [`Connection::welcome`]. Until this, a repeated old message could be
    /// all that arrived.
    Greeted(Hello),
    /// On the phone: the computer's answer.
    Welcomed(Welcome),
    Opened {
        stream: StreamId,
        priority: Priority,
        head: Bytes,
    },
    Data(StreamId, Bytes),
    /// More may be sent: see [`Connection::capacity`].
    Writable(StreamId),
    /// The other end has sent all it will on this stream.
    Ended(StreamId),
    Reset(StreamId, ResetReason),
}

#[cfg(test)]
impl PartialEq for Welcome {
    fn eq(&self, other: &Self) -> bool {
        serde_json::to_value(self).unwrap() == serde_json::to_value(other).unwrap()
    }
}

struct Live {
    session: Session,
    streams: Streams,
    /// The hello or welcome this end has yet to send.
    greeting: Option<Frame>,
    progress: Progress,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Progress {
    /// For the other end's greeting.
    Waiting,
    /// The computer has the phone's hello, and hasn't answered it.
    Greeted,
    /// Streams may open.
    Ready,
    /// The computer answered anything but ready.
    TurnedAway,
}

impl From<&Welcome> for Progress {
    fn from(welcome: &Welcome) -> Self {
        match welcome {
            Welcome::Ready { .. } => Self::Ready,
            Welcome::Declined
            | Welcome::Removed
            | Welcome::UpdatePhone
            | Welcome::UpdateComputer => Self::TurnedAway,
        }
    }
}

enum Stage {
    Shaking(Handshake),
    Live(Box<Live>),
    Over,
}

/// One end of a connection, from the first handshake message on.
///
/// The caller passes in every message that arrives ([`Self::receive`]), and
/// after each call sends what [`Self::outgoing`] gives until it gives none.
pub struct Connection {
    stage: Stage,
    /// Handshake messages to send.
    shaking: VecDeque<Vec<u8>>,
    /// The phone's; none on the computer.
    hello: Option<Hello>,
}

impl Connection {
    /// A phone's end, to the computer whose key it has.
    pub fn dial(
        room: &RoomId,
        keys: &LinkKeys,
        computer: &PublicKey,
        access: &Access,
        hello: Hello,
    ) -> Result<Self, LinkError> {
        let (handshake, first) = Handshake::dial(room, keys, computer, access)?;
        Ok(Self {
            stage: Stage::Shaking(handshake),
            shaking: VecDeque::from([first]),
            hello: Some(hello),
        })
    }

    /// A computer's end, for the phone or offer the relay named.
    pub fn answer(
        room: &RoomId,
        keys: &LinkKeys,
        admission: &Admission,
    ) -> Result<Self, LinkError> {
        Ok(Self {
            stage: Stage::Shaking(Handshake::answer(room, keys, admission)?),
            shaking: VecDeque::new(),
            hello: None,
        })
    }

    /// Takes the next message from the other end. An error ends the
    /// connection.
    pub fn receive(&mut self, message: &[u8]) -> Result<Option<Event>, LinkError> {
        match std::mem::replace(&mut self.stage, Stage::Over) {
            Stage::Shaking(handshake) => {
                let (answer, next) = handshake.take(message)?;
                self.shaking.extend(answer);
                match next {
                    Err(handshake) => {
                        self.stage = Stage::Shaking(handshake);
                        Ok(None)
                    }
                    Ok(shaken) => self.begin(shaken),
                }
            }
            Stage::Live(mut live) => {
                let event = live.receive(message, self.hello.is_some())?;
                self.stage = Stage::Live(live);
                Ok(event)
            }
            Stage::Over => Err(LinkError::Over),
        }
    }

    fn begin(&mut self, shaken: Shaken) -> Result<Option<Event>, LinkError> {
        self.stage = Stage::Live(Box::new(Live {
            session: Session::new(shaken.transport),
            streams: Streams::new(self.hello.is_some()),
            greeting: self
                .hello
                .as_ref()
                .map(|hello| json(hello).map(Frame::Hello))
                .transpose()?,
            progress: Progress::Waiting,
        }));
        Ok(shaken.words.map(|words| match shaken.introduced {
            Some((key, introduction)) => Event::Introduced {
                key,
                introduction,
                words,
            },
            None => Event::Words(words),
        }))
    }

    /// The next message to send, if there is one now.
    pub fn outgoing(&mut self, now: Instant) -> Result<Option<Vec<u8>>, LinkError> {
        if let Some(message) = self.shaking.pop_front() {
            return Ok(Some(message));
        }
        let sent = match &mut self.stage {
            Stage::Live(live) => live.outgoing(now),
            Stage::Shaking(_) | Stage::Over => Ok(None),
        };
        if sent.is_err() {
            self.stage = Stage::Over;
        }
        sent
    }

    /// Answers the phone's hello, once. Anything but [`Welcome::Ready`] is
    /// the last thing to send before closing.
    pub fn welcome(&mut self, welcome: &Welcome) -> Result<(), LinkError> {
        match &mut self.stage {
            Stage::Live(live) if live.progress == Progress::Greeted => {
                live.greeting = Some(Frame::Welcome(json(welcome)?));
                live.progress = welcome.into();
                Ok(())
            }
            Stage::Over => Err(LinkError::Over),
            _ => Err(LinkError::NotReady),
        }
    }

    /// Opens a stream, from the phone. `head` says what it is for.
    pub fn open(&mut self, priority: Priority, head: Bytes) -> Result<StreamId, LinkError> {
        self.streams()?.open(priority, head)
    }

    /// How much [`Self::send`] takes now: none for a stream that isn't open
    /// for sending.
    pub fn capacity(&mut self, stream: StreamId) -> usize {
        self.streams().map_or(0, |streams| streams.capacity(stream))
    }

    pub fn send(&mut self, stream: StreamId, data: Bytes) -> Result<(), LinkError> {
        self.streams()?.send(stream, data)
    }

    /// Says nothing follows what was sent on `stream`.
    pub fn end(&mut self, stream: StreamId) -> Result<(), LinkError> {
        self.streams()?.end(stream)
    }

    pub fn reset(&mut self, stream: StreamId, reason: ResetReason) {
        if let Ok(streams) = self.streams() {
            streams.reset(stream, reason);
        }
    }

    /// Says `bytes` of what [`Event::Data`] gave have been dealt with. The
    /// other end stops once a [`WINDOW`](crate::WINDOW) of it hasn't been.
    pub fn took(&mut self, stream: StreamId, bytes: usize) {
        if let Ok(streams) = self.streams() {
            streams.took(stream, bytes);
        }
    }

    fn streams(&mut self) -> Result<&mut Streams, LinkError> {
        match &mut self.stage {
            Stage::Live(live) if live.progress == Progress::Ready => Ok(&mut live.streams),
            Stage::Over => Err(LinkError::Over),
            _ => Err(LinkError::NotReady),
        }
    }
}

impl Live {
    fn receive(&mut self, message: &[u8], phone: bool) -> Result<Option<Event>, LinkError> {
        match (self.session.open(message)?, self.progress) {
            (Frame::Rekey, _) => Ok(None),
            (Frame::Hello(body), Progress::Waiting) if !phone => {
                self.progress = Progress::Greeted;
                read(&body).map(Event::Greeted).map(Some)
            }
            (Frame::Welcome(body), Progress::Waiting) if phone => {
                let welcome = read(&body)?;
                self.progress = Progress::from(&welcome);
                Ok(Some(Event::Welcomed(welcome)))
            }
            (frame, Progress::Ready) => self.streams.receive(frame),
            _ => Err(LinkError::Protocol("a frame out of place")),
        }
    }

    fn outgoing(&mut self, now: Instant) -> Result<Option<Vec<u8>>, LinkError> {
        if self.greeting.is_none() && !self.streams.has_next() {
            return Ok(None);
        }
        let frame = if self.session.rekey_due(now) {
            Some(Frame::Rekey)
        } else {
            self.greeting.take().or_else(|| self.streams.next())
        };
        frame
            .map(|frame| self.session.seal(&frame, now))
            .transpose()
    }
}

fn json(value: &impl Serialize) -> Result<Bytes, LinkError> {
    serde_json::to_vec(value)
        .ok()
        .filter(|json| json.len() < crate::frame::MAX_FRAME)
        .map(Bytes::from)
        .ok_or(LinkError::TooLarge)
}

fn read<T: DeserializeOwned>(body: &[u8]) -> Result<T, LinkError> {
    serde_json::from_slice(body).map_err(|_| LinkError::Protocol("an unreadable greeting"))
}
