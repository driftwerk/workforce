use std::collections::VecDeque;
use std::fmt;
use std::time::Instant;

use bytes::Bytes;
use rand::RngCore;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::frame::{Frame, Priority, ResetReason, StreamId};
use crate::handshake::{Access, Admission, Handshake, Introduction, Shaken, Step};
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
        /// What the computer is called, to show the person.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        computer: Option<String>,
        /// Whether the phone may run things, as it connects. It is for what
        /// the phone says: the computer decides each request when it comes. A
        /// welcome that doesn't say is read as no.
        #[serde(default)]
        may_run: bool,
        /// What the phone keeps, when this connection paired it and only then.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        paired: Option<Paired>,
    },
    /// The person didn't allow this phone.
    Declined,
    /// The person removed this phone: it deletes what it saved, says so with
    /// [`Connection::erased`], and closes its socket. Until it has, the
    /// computer tells it again each time it comes.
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
#[derive(Clone)]
#[cfg_attr(test, derive(PartialEq))]
pub enum Event {
    /// On a phone being paired: the words for the person to compare.
    Words(Words),
    /// On the computer: a phone holding the offer's secret asks to be paired,
    /// and waits for a [`Connection::welcome`]. It is a stranger until the
    /// person has compared the words and allowed it. The offer is claimed now,
    /// before the words are sent: a second phone introduced by it is declined,
    /// and never takes the first one's place on the screen.
    Introduced {
        key: PublicKey,
        introduction: Introduction,
        words: Words,
        hello: Hello,
    },
    /// On the computer: a paired phone is who it says, and waits for a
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
    /// Copy it into the stream's own buffer: kept as it is, a window of tiny
    /// pieces takes far more memory than it holds.
    Data(StreamId, Bytes),
    /// More may be sent: see [`Connection::capacity`].
    Writable(StreamId),
    /// The other end has sent all it will on this stream.
    Ended(StreamId),
    Reset(StreamId, ResetReason),
    /// On the computer: a phone told [`Welcome::Removed`] deleted what it
    /// saved. Nothing the relay says stands for this.
    Erased,
}

/// Says what happened, never what was said.
impl fmt::Debug for Event {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let on = |f: &mut fmt::Formatter<'_>, name, stream: &StreamId, detail: &dyn fmt::Debug| {
            f.debug_tuple(name).field(&stream.0).field(detail).finish()
        };
        match self {
            Self::Words(_) => f.write_str("Words"),
            Self::Introduced { key, .. } => f.debug_tuple("Introduced").field(key).finish(),
            Self::Greeted(hello) => f.debug_tuple("Greeted").field(hello).finish(),
            Self::Welcomed(welcome) => f.debug_tuple("Welcomed").field(welcome).finish(),
            Self::Opened {
                stream, priority, ..
            } => on(f, "Opened", stream, priority),
            Self::Data(stream, data) => on(f, "Data", stream, &data.len()),
            Self::Writable(stream) => f.debug_tuple("Writable").field(&stream.0).finish(),
            Self::Ended(stream) => f.debug_tuple("Ended").field(&stream.0).finish(),
            Self::Reset(stream, reason) => on(f, "Reset", stream, reason),
            Self::Erased => f.write_str("Erased"),
        }
    }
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
    /// What this end has yet to say before any stream.
    greeting: VecDeque<Frame>,
    progress: Progress,
    /// Whether the phone is being paired here.
    pairing: bool,
    /// What that waits on: the computer's addition to the words on the phone,
    /// the phone's hello on the computer.
    pending: Option<Pending>,
}

enum Pending {
    Words([u8; 32]),
    Hello([u8; 32], PublicKey, Introduction),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Progress {
    /// For the other end's greeting.
    Waiting,
    /// The computer has the phone's hello, and hasn't answered it.
    Greeted,
    /// Streams may open.
    Ready,
    /// The phone was told it is removed, and hasn't said it erased itself.
    Removed,
    /// The computer answered anything but ready, and nothing more is said.
    TurnedAway,
}

impl Welcome {
    fn fits(&self, pairing: bool) -> bool {
        match self {
            Self::Ready { paired, .. } => paired.is_some() == pairing,
            _ => true,
        }
    }
}

impl From<&Welcome> for Progress {
    fn from(welcome: &Welcome) -> Self {
        match welcome {
            Welcome::Ready { .. } => Self::Ready,
            Welcome::Removed => Self::Removed,
            Welcome::Declined | Welcome::UpdatePhone | Welcome::UpdateComputer => Self::TurnedAway,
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
/// The other end may stop at any point and say nothing: how long to wait for
/// it, up to the welcome above all, is the caller's to decide.
pub struct Connection {
    stage: Stage,
    /// Handshake messages to send.
    shaking: VecDeque<Vec<u8>>,
    /// The phone's hello, which waits for the handshake; none on the computer.
    hello: Option<Frame>,
    phone: bool,
}

impl Connection {
    /// A phone's end, to the computer whose key it has.
    pub fn dial(
        room: &RoomId,
        keys: &LinkKeys,
        computer: &PublicKey,
        access: &Access,
        hello: &Hello,
    ) -> Result<Self, LinkError> {
        let hello = json(hello).map(Frame::Hello)?;
        let (handshake, first) = Handshake::dial(room, keys, computer, access)?;
        Ok(Self {
            stage: Stage::Shaking(handshake),
            shaking: VecDeque::from([first]),
            hello: Some(hello),
            phone: true,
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
            phone: false,
        })
    }

    /// Takes the next message from the other end. An error ends the
    /// connection. `now` stops on many devices while they sleep, so one that
    /// has slept should connect again rather than go on.
    pub fn receive(&mut self, message: &[u8], now: Instant) -> Result<Option<Event>, LinkError> {
        let taken = match std::mem::replace(&mut self.stage, Stage::Over) {
            Stage::Shaking(handshake) => self.shake(handshake, message).map(|stage| (stage, None)),
            Stage::Live(mut live) => live
                .receive(message, self.phone, now)
                .map(|event| (Stage::Live(live), event)),
            Stage::Over => Err(LinkError::Over),
        };
        match taken {
            Ok((stage, event)) => {
                self.stage = stage;
                Ok(event)
            }
            Err(error) => {
                self.shaking.clear();
                Err(error)
            }
        }
    }

    fn shake(&mut self, handshake: Handshake, message: &[u8]) -> Result<Stage, LinkError> {
        let (answer, step) = handshake.take(message)?;
        self.shaking.extend(answer);
        Ok(match step {
            Step::Shaking(handshake) => Stage::Shaking(handshake),
            Step::Shaken(shaken) => {
                Stage::Live(Box::new(Live::new(*shaken, self.hello.take(), self.phone)))
            }
        })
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

    /// Answers the phone, once. [`Welcome::Ready`] says what it keeps to a
    /// phone being paired, and to no other. Anything else is the last thing to
    /// send before closing, but after [`Welcome::Removed`] a computer first
    /// waits for [`Event::Erased`].
    pub fn welcome(&mut self, welcome: &Welcome) -> Result<(), LinkError> {
        match &mut self.stage {
            Stage::Live(live) if live.progress == Progress::Greeted => {
                if !welcome.fits(live.pairing) {
                    return Err(LinkError::WrongWelcome);
                }
                live.greeting.push_back(Frame::Welcome(json(welcome)?));
                live.progress = welcome.into();
                Ok(())
            }
            Stage::Over => Err(LinkError::Over),
            _ => Err(LinkError::NotReady),
        }
    }

    /// Says that this phone, told [`Welcome::Removed`], deleted what it saved:
    /// the last thing it sends before closing.
    pub fn erased(&mut self) -> Result<(), LinkError> {
        match &mut self.stage {
            Stage::Live(live) if self.phone && live.progress == Progress::Removed => {
                live.greeting.push_back(Frame::Erased);
                live.progress = Progress::TurnedAway;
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
    pub fn capacity(&self, stream: StreamId) -> usize {
        match &self.stage {
            Stage::Live(live) if live.progress == Progress::Ready => live.streams.capacity(stream),
            _ => 0,
        }
    }

    /// How much of what [`Self::send`] took hasn't been given out by
    /// [`Self::outgoing`]. A caller that keeps this small lets what is more
    /// urgent overtake it.
    pub fn queued(&self, stream: StreamId) -> usize {
        match &self.stage {
            Stage::Live(live) => live.streams.queued(stream),
            _ => 0,
        }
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
    fn new(shaken: Shaken, hello: Option<Frame>, phone: bool) -> Self {
        let pairing = shaken.pairing.is_some();
        let pending = shaken.pairing.map(|pairing| match pairing.introduced {
            Some((key, introduction)) => Pending::Hello(pairing.hash, key, introduction),
            None => Pending::Words(pairing.hash),
        });
        Self {
            session: Session::new(shaken.transport),
            streams: Streams::new(phone),
            greeting: hello.into_iter().collect(),
            progress: Progress::Waiting,
            pairing,
            pending,
        }
    }

    fn receive(
        &mut self,
        message: &[u8],
        phone: bool,
        now: Instant,
    ) -> Result<Option<Event>, LinkError> {
        match (self.session.open(message, now)?, self.progress) {
            (Frame::Rekey, _) => Ok(None),
            (Frame::Hello(body), Progress::Waiting) if !phone => {
                self.progress = Progress::Greeted;
                let hello = read(&body)?;
                Ok(Some(match self.pending.take() {
                    Some(Pending::Hello(hash, key, introduction)) => {
                        let mut added = [0; 32];
                        rand::rngs::OsRng.fill_bytes(&mut added);
                        self.greeting.push_back(Frame::Compare(added));
                        Event::Introduced {
                            key,
                            introduction,
                            words: Words::of(&hash, &added),
                            hello,
                        }
                    }
                    _ => Event::Greeted(hello),
                }))
            }
            (Frame::Compare(added), Progress::Waiting) if phone => match self.pending.take() {
                Some(Pending::Words(hash)) => Ok(Some(Event::Words(Words::of(&hash, &added)))),
                _ => Err(LinkError::Protocol("words out of place")),
            },
            (Frame::Welcome(body), Progress::Waiting) if phone && self.pending.is_none() => {
                let welcome: Welcome = read(&body)?;
                if !welcome.fits(self.pairing) {
                    return Err(LinkError::Protocol("a welcome for another phone"));
                }
                self.progress = Progress::from(&welcome);
                Ok(Some(Event::Welcomed(welcome)))
            }
            (Frame::Erased, Progress::Removed) if !phone => {
                self.progress = Progress::TurnedAway;
                Ok(Some(Event::Erased))
            }
            (frame, Progress::Ready) => self.streams.receive(frame),
            _ => Err(LinkError::Protocol("a frame out of place")),
        }
    }

    fn outgoing(&mut self, now: Instant) -> Result<Option<Vec<u8>>, LinkError> {
        if self.greeting.is_empty() && !self.streams.has_next() {
            return Ok(None);
        }
        let frame = if self.session.rekey_due(now) {
            Some(Frame::Rekey)
        } else {
            self.greeting.pop_front().or_else(|| self.streams.next())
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

#[cfg(test)]
mod tests {
    use super::*;

    const ROOM: RoomId = RoomId([1; 32]);

    /// Both ends with the handshake done and nothing said since.
    fn shaken(pairing: bool) -> (Connection, Connection) {
        let [phone, computer] = [(); 2].map(|()| LinkKeys::generate().unwrap());
        let id = Uuid::new_v4();
        let secret = Secret::generate();
        let (access, admission) = if pairing {
            let access = Access::Offer {
                offer: id,
                secret: secret.clone(),
                introduction: Introduction {
                    name: "A phone".into(),
                    approval_key: None,
                },
            };
            let key = secret.offer_key();
            (access, Admission::Offer { offer: id, key })
        } else {
            let key = phone.public();
            (
                Access::Paired { phone: id },
                Admission::Paired { phone: id, key },
            )
        };
        let hello = Hello {
            protocol: 1,
            features: Vec::new(),
        };
        let mut dialer =
            Connection::dial(&ROOM, &phone, &computer.public(), &access, &hello).unwrap();
        let mut answerer = Connection::answer(&ROOM, &computer, &admission).unwrap();
        while let Some(message) = dialer.shaking.pop_front() {
            answerer.receive(&message, Instant::now()).unwrap();
            if let Some(message) = answerer.shaking.pop_front() {
                dialer.receive(&message, Instant::now()).unwrap();
            }
        }
        (dialer, answerer)
    }

    /// `frame` from an end that keeps to no order, taken by the other.
    fn said(
        from: &mut Connection,
        to: &mut Connection,
        frame: Frame,
    ) -> Result<Option<Event>, LinkError> {
        let Stage::Live(live) = &mut from.stage else {
            panic!("the handshake is done");
        };
        let now = Instant::now();
        to.receive(&live.session.seal(&frame, now).unwrap(), now)
    }

    fn hello() -> Frame {
        Frame::Hello(r#"{"protocol":1}"#.into())
    }

    fn ready() -> Frame {
        Frame::Welcome(r#"{"kind":"ready","protocol":1}"#.into())
    }

    fn opening() -> Frame {
        Frame::Open {
            stream: StreamId(1),
            priority: Priority::Normal,
            head: Bytes::new(),
        }
    }

    #[test]
    fn a_phone_not_let_in_opens_nothing() {
        for pairing in [false, true] {
            let (mut phone, mut computer) = shaken(pairing);
            assert!(said(&mut phone, &mut computer, opening()).is_err());

            let (mut phone, mut computer) = shaken(pairing);
            said(&mut phone, &mut computer, hello()).unwrap();
            assert!(said(&mut phone, &mut computer, opening()).is_err());
        }
    }

    #[test]
    fn each_end_says_only_its_own_part_and_once() {
        let (mut phone, mut computer) = shaken(false);
        assert!(said(&mut computer, &mut phone, hello()).is_err());

        let (mut phone, mut computer) = shaken(false);
        assert!(said(&mut phone, &mut computer, ready()).is_err());

        let (mut phone, mut computer) = shaken(false);
        said(&mut phone, &mut computer, hello()).unwrap();
        assert!(said(&mut phone, &mut computer, hello()).is_err());

        let (mut phone, mut computer) = shaken(false);
        said(&mut computer, &mut phone, ready()).unwrap();
        assert!(said(&mut computer, &mut phone, ready()).is_err());
    }

    #[test]
    fn a_phone_erases_itself_only_once_told_to() {
        let (mut phone, mut computer) = shaken(false);
        said(&mut phone, &mut computer, hello()).unwrap();
        assert!(said(&mut phone, &mut computer, Frame::Erased).is_err());

        let (mut phone, mut computer) = shaken(false);
        said(&mut phone, &mut computer, hello()).unwrap();
        computer.welcome(&Welcome::Removed).unwrap();
        assert_eq!(
            said(&mut phone, &mut computer, Frame::Erased),
            Ok(Some(Event::Erased))
        );
        assert!(said(&mut phone, &mut computer, Frame::Erased).is_err());
    }

    #[test]
    fn a_pairing_phone_is_welcomed_only_after_its_words() {
        let (mut phone, mut computer) = shaken(true);
        let kept = || {
            let paired = Paired {
                phone: Uuid::nil(),
                pass: Secret::generate(),
            };
            let ready = Welcome::Ready {
                protocol: 1,
                features: Vec::new(),
                computer: None,
                may_run: false,
                paired: Some(paired),
            };
            Frame::Welcome(json(&ready).unwrap())
        };
        assert!(said(&mut computer, &mut phone, kept()).is_err(), "no words");

        let (mut phone, mut computer) = shaken(true);
        said(&mut computer, &mut phone, Frame::Compare([1; 32])).unwrap();
        assert!(said(&mut computer, &mut phone, kept()).is_ok());

        let (mut phone, mut computer) = shaken(true);
        let compare = || Frame::Compare([1; 32]);
        said(&mut computer, &mut phone, compare()).unwrap();
        assert!(said(&mut computer, &mut phone, compare()).is_err(), "twice");

        let (mut phone, mut computer) = shaken(true);
        said(&mut computer, &mut phone, compare()).unwrap();
        assert!(
            said(&mut computer, &mut phone, ready()).is_err(),
            "nothing to keep"
        );

        let (mut phone, mut computer) = shaken(false);
        assert!(said(&mut computer, &mut phone, compare()).is_err());
    }

    #[test]
    fn the_computer_adds_something_new_to_the_words_and_only_once_greeted() {
        let added = || {
            let (mut phone, mut computer) = shaken(true);
            assert_eq!(computer.outgoing(Instant::now()), Ok(None));
            let introduced = said(&mut phone, &mut computer, hello()).unwrap();
            assert!(matches!(introduced, Some(Event::Introduced { .. })));
            let Stage::Live(live) = &computer.stage else {
                panic!("still connected");
            };
            match live.greeting.front() {
                Some(Frame::Compare(added)) => *added,
                other => panic!("{other:?}"),
            }
        };
        let (first, second) = (added(), added());
        assert_ne!(first, second);
        assert!(![first, second].contains(&[0; 32]));
    }

    #[test]
    fn a_connection_that_failed_says_nothing_more() {
        let (_, mut computer) = shaken(false);
        computer.shaking.push_back(vec![1]);
        assert!(computer.receive(&[0; 32], Instant::now()).is_err());
        assert_eq!(computer.outgoing(Instant::now()), Ok(None));
    }

    #[test]
    fn a_hello_too_large_to_send_is_refused_at_once() {
        let keys = LinkKeys::generate().unwrap();
        let hello = Hello {
            protocol: 1,
            features: vec!["x".repeat(crate::frame::MAX_FRAME)],
        };
        let access = Access::Paired {
            phone: Uuid::new_v4(),
        };
        let dialed = Connection::dial(&ROOM, &keys, &keys.public(), &access, &hello);
        assert_eq!(dialed.err(), Some(LinkError::TooLarge));
    }

    #[test]
    fn an_event_never_prints_what_was_said() {
        let printed = format!(
            "{:?} {:?}",
            Event::Data(StreamId(1), "hunter2".into()),
            Event::Opened {
                stream: StreamId(1),
                priority: Priority::Normal,
                head: "hunter2".into()
            }
        );
        assert_eq!(printed, "Data(1, 7) Opened(1, Normal)");
    }
}
