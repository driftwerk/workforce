//! What the relay says to a computer and a phone, and they to it, around the
//! encrypted messages it moves between them.
//!
//! Text messages are JSON, for the relay itself. Binary messages are the
//! encrypted bytes of a [`Connection`](crate::Connection): alone on a phone's
//! socket, and after a [`ConnectionNo`] on a computer's, which carries every
//! phone. A socket the relay closes says why in its close code
//! ([`Reason::code`]).
//!
//! **A computer** opens [`RelayAddress::computer_url`]. The relay sends
//! [`ToComputer::Challenge`], and the computer answers [`FromComputer::Prove`]
//! with its relay key's Ed25519 signature of [`challenge_message`], naming the
//! relay it dialed. The relay answers [`ToComputer::Ready`]. From then on:
//!
//! - the computer registers its phones' passes and its offers', and removes
//!   them. Each is answered by [`ToComputer::Done`] or
//!   [`ToComputer::NotDone`], in order.
//!   It reads while it writes: with many unanswered, the relay reads no more
//!   from it, phones' messages included, until it has taken the answers. It
//!   may ask 80 things at once, and then one a second, however often it
//!   connects again: so it registers only what [`ToComputer::Ready`] lacks;
//! - [`ToComputer::Opened`] begins a connection and one
//!   [`ToComputer::Closed`] ends it, whichever end closed it. A number is
//!   never used again on the same socket, and a message for a connection that
//!   has closed is ignored;
//! - the computer has at most [`CONNECTION_WINDOW`] messages of one connection
//!   on their way. Each [`ToComputer::Sent`] says that many more may follow. A
//!   connection sent more than that is closed. This is how a slow phone holds
//!   up only its own messages, and how what the person is waiting on can still
//!   overtake the rest before it leaves the computer.
//!
//! A computer connects while it has a phone, or a code on its screen. One that
//! has had no pass and no phone here for 5 minutes is closed, with
//! [`Reason::Unused`].
//!
//! **A phone that was removed** is told so by the computer, inside the
//! encrypted link, with [`Welcome::Removed`](crate::Welcome), and says there
//! that it erased itself. So the computer keeps its pass registered until
//! then, and sends [`FromComputer::Remove`] once the phone said so, or after
//! 30 days. [`Reason::Refused`] never means
//! that anything is to be deleted.
//!
//! **A phone** opens [`RelayAddress::phone_url`], sends its [`Opening`] and,
//! without waiting, its first encrypted message.
//!
//! An offer's pass opens one connection, and a connection lost doesn't bring it
//! back. That is a second barrier: the computer itself claims the offer, once,
//! at [`Event::Introduced`](crate::Event::Introduced). It keeps when each offer
//! expires by its own wall clock, and sends what is left of that as `seconds`.
//! It never registers an offer that is over, whether claimed, removed or late:
//! the relay forgets one an hour after its time.
//!
//! An end that has slept connects again rather than going on: the relay closes
//! a socket that is quiet for a minute.

use std::fmt;
use std::str::FromStr;

use bytes::Bytes;
use serde::{Deserialize, Serialize};
use url::Url;
use uuid::Uuid;

pub use crate::keys::{Nonce, PassHash, RelayKey, RelaySignature};
use crate::keys::{RoomId, Secret, Who};
use crate::{LINK_VERSION, MAX_MESSAGE};

/// The path of a computer's socket.
pub const COMPUTER_PATH: &str = "/v1/computer";
/// The path of a phone's socket.
pub const PHONE_PATH: &str = "/v1/phone";
/// How many messages of one connection a computer may send before the relay
/// says the phone was sent them.
pub const CONNECTION_WINDOW: usize = 32;

const CHALLENGE_CONTEXT: &[u8] = b"desk phone relay room challenge v1\0";
const MAX_ADDRESS: usize = 255;

/// From the relay to a computer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum ToComputer {
    Challenge {
        nonce: Nonce,
    },
    /// The room is this computer's, and phones may come.
    Ready {
        /// Whose passes the relay still holds: the computer removes those it
        /// no longer knows, and registers those of its own that are missing.
        passes: Vec<Who>,
    },
    /// The pass was registered or removed.
    Done {
        who: Who,
    },
    /// The pass wasn't registered or removed: [`Reason::Full`] for too many,
    /// which for an offer can also mean too many that were over within the hour,
    /// [`Reason::Refused`] for an offer already used, removed or late, anything
    /// else to try again.
    NotDone {
        who: Who,
        reason: Reason,
    },
    Opened {
        connection: ConnectionNo,
        who: Who,
        /// The phone's [`LINK_VERSION`]. A computer that doesn't speak it closes
        /// with [`Reason::UpdatePhone`] or [`Reason::UpdateComputer`].
        version: u8,
    },
    /// This many more messages of the connection went to the phone.
    Sent {
        connection: ConnectionNo,
        messages: u32,
    },
    Closed {
        connection: ConnectionNo,
        reason: Reason,
    },
    /// From a newer relay: ignored.
    #[serde(other)]
    Unknown,
}

/// From a computer to the relay.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum FromComputer {
    /// The room of `key` is this computer's.
    Prove {
        key: RelayKey,
        signature: RelaySignature,
    },
    /// Lets a paired phone in with the pass of this hash.
    Register { phone: Uuid, pass: PassHash },
    /// Lets one connection in with the pass of this hash, for as many seconds
    /// as the computer still takes the offer: 2 minutes at most, and none for
    /// one it no longer takes. It is sent as what is left, since the two ends'
    /// clocks may differ, and counts from when the relay reads it. Said again,
    /// it changes nothing.
    Offer {
        offer: Uuid,
        pass: PassHash,
        seconds: u32,
    },
    /// Closes the connection of `who` at once, and refuses it from
    /// [`ToComputer::Done`] on. An offer removed can't be registered again.
    Remove { who: Who },
    /// Closes a connection once the phone was sent what came before this.
    Close {
        connection: ConnectionNo,
        reason: Reason,
    },
    /// From a newer computer: ignored.
    #[serde(other)]
    Unknown,
}

/// The first message of a phone.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Opening {
    room: RoomId,
    who: Who,
    pass: Secret,
    version: u8,
}

impl Opening {
    /// Of a paired phone, with the pass it was given.
    pub fn paired(room: RoomId, phone: Uuid, pass: Secret) -> Self {
        Self::new(room, Who::Phone(phone), pass)
    }

    /// Of a phone being paired, with the QR code's one-time secret, which
    /// isn't itself sent.
    pub fn offer(room: RoomId, offer: Uuid, secret: &Secret) -> Self {
        Self::new(room, Who::Offer(offer), secret.offer_pass())
    }

    fn new(room: RoomId, who: Who, pass: Secret) -> Self {
        Self {
            room,
            who,
            pass,
            version: LINK_VERSION,
        }
    }

    pub fn room(&self) -> RoomId {
        self.room
    }

    pub fn who(&self) -> Who {
        self.who
    }

    pub fn pass(&self) -> PassHash {
        PassHash::of_phone(&self.pass)
    }

    pub fn version(&self) -> u8 {
        self.version
    }
}

/// A connection, numbered by the relay for one computer's socket.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ConnectionNo(pub u32);

impl ConnectionNo {
    /// The binary message that carries `message` on a computer's socket.
    pub fn wrap(self, message: &[u8]) -> Bytes {
        [&self.0.to_be_bytes(), message].concat().into()
    }

    /// What a binary message on a computer's socket carries, and for which
    /// connection. None for one that no [`Connection`](crate::Connection)
    /// makes: empty, or over [`MAX_MESSAGE`].
    pub fn unwrap(message: &Bytes) -> Option<(Self, Bytes)> {
        message
            .first_chunk()
            .map(|number| (Self(u32::from_be_bytes(*number)), message.slice(4..)))
            .filter(|(_, message)| (1..=MAX_MESSAGE).contains(&message.len()))
    }
}

/// What a text message on a socket of the relay's says of `message`.
pub fn text(message: &impl Serialize) -> Result<String, Reason> {
    serde_json::to_string(message).map_err(|_| Reason::Unavailable)
}

/// Why a socket or a connection was closed, or the relay didn't do as asked.
///
/// This is the relay's word, and nothing vouches for it: a phone learns that
/// it was removed from [`Welcome::Removed`](crate::Welcome) alone, and never
/// deletes anything for one of these. What a computer is told of a connection
/// is what the relay saw: a phone that closes its socket has
/// [`Self::Ended`], whatever code it closed it with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[repr(u16)]
pub enum Reason {
    /// That end was done with it.
    Ended = 4000,
    /// To a phone: the relay doesn't know this room and pass, or the offer was
    /// used or is late. To a computer: it didn't prove the room is its own.
    Refused = 4001,
    /// The computer isn't connected to the relay.
    Away = 4002,
    /// As many phones or passes as a room may have.
    Full = 4003,
    /// Too many attempts: wait a minute.
    TooMany = 4004,
    /// The same phone or computer connected again.
    Replaced = 4005,
    /// The phone's link is too old for the computer.
    UpdatePhone = 4006,
    /// The phone's link is too new for the computer.
    UpdateComputer = 4007,
    /// This copy of the relay is stopping: connect again.
    Restarting = 4008,
    /// Nothing was heard for too long.
    Quiet = 4009,
    /// That end stopped reading.
    TooSlow = 4010,
    /// That end broke the protocol.
    Broke = 4011,
    /// The relay can't do it now: try again.
    Unavailable = 4012,
    /// The socket went without a word.
    Lost = 4013,
    /// To a computer: it has no phone and no code to show, and may connect when
    /// it does.
    Unused = 4014,
    /// To a computer the relay has never seen: too many others like it came
    /// from its network. Try again later: it may take until the hour is over,
    /// or the day.
    TooManyNew = 4015,
    /// One this end doesn't know.
    #[serde(other)]
    Other = 4999,
}

impl Reason {
    const ALL: [Self; 17] = [
        Self::Ended,
        Self::Refused,
        Self::Away,
        Self::Full,
        Self::TooMany,
        Self::Replaced,
        Self::UpdatePhone,
        Self::UpdateComputer,
        Self::Restarting,
        Self::Quiet,
        Self::TooSlow,
        Self::Broke,
        Self::Unavailable,
        Self::Lost,
        Self::Unused,
        Self::TooManyNew,
        Self::Other,
    ];

    /// The WebSocket close code that says this.
    pub fn code(self) -> u16 {
        self as u16
    }

    /// What a WebSocket's close code says. The standard ones for a socket that
    /// is done with are [`Self::Ended`].
    pub fn from_code(code: u16) -> Self {
        match code {
            1000 | 1001 => Self::Ended,
            _ => Self::ALL
                .into_iter()
                .find(|reason| reason.code() == code)
                .unwrap_or(Self::Other),
        }
    }
}

/// Where a relay is: its `https` origin, the host in lower case and the port
/// only when it isn't 443. This is the name a computer signs for, so a proof
/// one relay asked for is useless to any other.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct RelayAddress(String);

impl RelayAddress {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn computer_url(&self) -> String {
        self.socket_url(COMPUTER_PATH)
    }

    pub fn phone_url(&self) -> String {
        self.socket_url(PHONE_PATH)
    }

    fn socket_url(&self, path: &str) -> String {
        format!("{}{path}", self.0.replacen("https", "wss", 1))
    }
}

impl FromStr for RelayAddress {
    type Err = &'static str;

    fn from_str(address: &str) -> Result<Self, Self::Err> {
        Url::parse(address.trim())
            .ok()
            .filter(|url| {
                url.scheme() == "https"
                    && url.username().is_empty()
                    && url.password().is_none()
                    && url.query().is_none()
                    && url.fragment().is_none()
                    && url.path() == "/"
            })
            .map(|url| url.origin().ascii_serialization())
            .filter(|origin| origin.len() <= MAX_ADDRESS)
            .map(Self)
            .ok_or("a relay's address is https:// and a host, with nothing after it")
    }
}

impl TryFrom<String> for RelayAddress {
    type Error = &'static str;

    fn try_from(address: String) -> Result<Self, Self::Error> {
        address.parse()
    }
}

impl From<RelayAddress> for String {
    fn from(address: RelayAddress) -> Self {
        address.0
    }
}

impl fmt::Display for RelayAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The bytes a computer signs to prove `room` is its own to the relay it
/// dialed at `relay`: a context, the relay's nonce and the room, each of a
/// fixed length, and then the relay's address.
pub fn challenge_message(nonce: &Nonce, room: &RoomId, relay: &RelayAddress) -> Vec<u8> {
    [CHALLENGE_CONTEXT, &nonce.0, &room.0, relay.0.as_bytes()].concat()
}

#[cfg(test)]
mod tests {
    use serde_json::{json, to_value};

    use super::*;

    const ID: Uuid = Uuid::from_u128(0x0102_0304_0506_0708_090a_0b0c_0d0e_0f10);

    fn read<T: serde::de::DeserializeOwned>(json: serde_json::Value) -> T {
        serde_json::from_value(json).unwrap()
    }

    #[test]
    fn what_each_end_says_is_fixed() {
        let connection = ConnectionNo(7);
        let zeros = "A".repeat(43);
        for (message, json) in [
            (
                ToComputer::Challenge {
                    nonce: Nonce([0; 32]),
                },
                json!({"kind": "challenge", "nonce": zeros}),
            ),
            (
                ToComputer::Ready {
                    passes: vec![Who::Phone(ID), Who::Offer(ID)],
                },
                json!({"kind": "ready", "passes": [{"phone": ID}, {"offer": ID}]}),
            ),
            (
                ToComputer::Done {
                    who: Who::Phone(ID),
                },
                json!({"kind": "done", "who": {"phone": ID}}),
            ),
            (
                ToComputer::NotDone {
                    who: Who::Offer(ID),
                    reason: Reason::Full,
                },
                json!({"kind": "notDone", "who": {"offer": ID}, "reason": "full"}),
            ),
            (
                ToComputer::Opened {
                    connection,
                    who: Who::Phone(ID),
                    version: 1,
                },
                json!({"kind": "opened", "connection": 7, "who": {"phone": ID}, "version": 1}),
            ),
            (
                ToComputer::Sent {
                    connection,
                    messages: 16,
                },
                json!({"kind": "sent", "connection": 7, "messages": 16}),
            ),
            (
                ToComputer::Closed {
                    connection,
                    reason: Reason::TooSlow,
                },
                json!({"kind": "closed", "connection": 7, "reason": "tooSlow"}),
            ),
        ] {
            assert_eq!(to_value(&message).unwrap(), json);
            assert_eq!(read::<ToComputer>(json), message);
        }
        for (message, json) in [
            (
                FromComputer::Prove {
                    key: RelayKey([0; 32]),
                    signature: RelaySignature([0; 64]),
                },
                json!({"kind": "prove", "key": zeros, "signature": "A".repeat(86)}),
            ),
            (
                FromComputer::Register {
                    phone: ID,
                    pass: PassHash::from([0; 32]),
                },
                json!({"kind": "register", "phone": ID, "pass": zeros}),
            ),
            (
                FromComputer::Offer {
                    offer: ID,
                    pass: PassHash::from([0; 32]),
                    seconds: 90,
                },
                json!({"kind": "offer", "offer": ID, "pass": zeros, "seconds": 90}),
            ),
            (
                FromComputer::Remove {
                    who: Who::Phone(ID),
                },
                json!({"kind": "remove", "who": {"phone": ID}}),
            ),
            (
                FromComputer::Close {
                    connection,
                    reason: Reason::Ended,
                },
                json!({"kind": "close", "connection": 7, "reason": "ended"}),
            ),
        ] {
            assert_eq!(to_value(&message).unwrap(), json);
            assert_eq!(read::<FromComputer>(json), message);
        }
        assert_eq!(
            to_value(Opening::paired(RoomId([0; 32]), ID, Secret::from([0; 32]))).unwrap(),
            json!({"room": zeros, "who": {"phone": ID}, "pass": zeros, "version": LINK_VERSION})
        );
    }

    #[test]
    fn what_a_newer_end_says_is_set_aside() {
        assert_eq!(
            read::<ToComputer>(json!({"kind": "later", "more": 1})),
            ToComputer::Unknown
        );
        assert_eq!(
            read::<FromComputer>(json!({"kind": "later"})),
            FromComputer::Unknown
        );
        assert_eq!(
            read::<ToComputer>(json!({"kind": "closed", "connection": 1, "reason": "later"})),
            ToComputer::Closed {
                connection: ConnectionNo(1),
                reason: Reason::Other
            }
        );
    }

    #[test]
    fn an_offers_secret_never_leaves_the_phone() {
        let secret = Secret::from([3; 32]);
        let opening = Opening::offer(RoomId([1; 32]), ID, &secret);
        assert_eq!(opening.pass(), PassHash::of_offer(&secret));
        assert_ne!(opening.pass(), PassHash::of_phone(&secret));
        let said = to_value(&opening).unwrap();
        assert_ne!(said["pass"], to_value(&secret).unwrap());
        let pass: Secret = read(said["pass"].clone());
        assert_ne!(pass.offer_key().as_bytes(), secret.offer_key().as_bytes());
    }

    #[test]
    fn a_pass_is_never_printed() {
        let opening = Opening::paired(RoomId([1; 32]), ID, Secret::from([0xab; 32]));
        assert!(!format!("{opening:?} {:?}", opening.pass()).contains("171"));
    }

    #[test]
    fn a_connections_number_goes_before_its_message() {
        let message = ConnectionNo(0x0102_0304).wrap(b"sealed");
        assert_eq!(message.as_ref(), b"\x01\x02\x03\x04sealed");
        assert_eq!(
            ConnectionNo::unwrap(&message),
            Some((ConnectionNo(0x0102_0304), Bytes::from_static(b"sealed")))
        );
        for (size, taken) in [
            (0, false),
            (1, true),
            (MAX_MESSAGE, true),
            (MAX_MESSAGE + 1, false),
        ] {
            let wrapped = ConnectionNo(1).wrap(&vec![7; size]);
            assert_eq!(ConnectionNo::unwrap(&wrapped).is_some(), taken, "{size}");
        }
        assert_eq!(ConnectionNo::unwrap(&Bytes::from_static(b"\0\0\x01")), None);
    }

    #[test]
    fn a_close_code_reads_back_as_its_reason() {
        for reason in Reason::ALL {
            assert_eq!(Reason::from_code(reason.code()), reason);
            assert_eq!(read::<Reason>(to_value(reason).unwrap()), reason);
        }
        assert_eq!(Reason::from_code(1000), Reason::Ended);
        assert_eq!(Reason::from_code(4500), Reason::Other);
    }

    #[test]
    fn a_relay_is_named_by_its_https_origin_alone() {
        for (address, name) in [
            ("https://relay.example.com", "https://relay.example.com"),
            ("https://Relay.Example.com/", "https://relay.example.com"),
            ("https://relay.example.com:443", "https://relay.example.com"),
            (
                "https://relay.example.com:8443",
                "https://relay.example.com:8443",
            ),
        ] {
            assert_eq!(address.parse::<RelayAddress>().unwrap().as_str(), name);
        }
        for refused in [
            "http://relay.example.com",
            "wss://relay.example.com",
            "https://user@relay.example.com",
            "https://relay.example.com/relay",
            "https://relay.example.com/?a=1",
            "https://relay.example.com/#x",
            "relay.example.com",
            "",
        ] {
            assert!(refused.parse::<RelayAddress>().is_err(), "{refused}");
        }
        assert!(format!("https://{}.example.com", "a.".repeat(125))
            .parse::<RelayAddress>()
            .is_err());
        let relay: RelayAddress = read(json!("https://Relay.example.com:8443"));
        assert_eq!(
            relay.computer_url(),
            "wss://relay.example.com:8443/v1/computer"
        );
        assert_eq!(relay.phone_url(), "wss://relay.example.com:8443/v1/phone");
    }

    #[test]
    fn the_challenge_is_fixed() {
        let relay = "https://relay.example.com".parse().unwrap();
        assert_eq!(
            challenge_message(&Nonce([0xa5; 32]), &RoomId([0x11; 32]), &relay),
            [
                b"desk phone relay room challenge v1\0".as_slice(),
                &[0xa5; 32],
                &[0x11; 32],
                b"https://relay.example.com",
            ]
            .concat()
        );
    }
}
