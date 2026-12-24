//! The encrypted link between a phone and the person's own computer.
//!
//! The two meet at a relay that moves their messages and can't read them.
//! This crate is what both ends run: the Noise handshakes ([`Access`]), the
//! frames inside each encrypted message, and the streams they carry, one to
//! a request or socket. It does no I/O and reads no clock: [`Connection`] is
//! handed each message as it arrives and the time, and is asked for the
//! messages to send.
//!
//! A phone the computer knows opens `KK`, between two known keys. One being
//! paired opens `XKpsk3`: it has the computer's key and a one-time secret
//! from the QR code, and both screens show the same [`Words`]. Neither
//! handshake carries early data. The relay says which phone or offer is
//! connecting, and the prologue holds the same, so a wrong name fails the
//! handshake.
//!
//! What each end and the relay say to each other around those messages is in
//! [`envelope`].

mod connection;
pub mod envelope;
mod frame;
mod handshake;
mod keys;
mod session;
mod streams;
mod words;

pub use connection::{Connection, Event, Hello, Paired, Welcome};
pub use frame::{Priority, ResetReason, StreamId, MAX_CHUNK};
pub use handshake::{shown_name, unseen, Access, Admission, Introduction};
pub use keys::{ApprovalKey, LinkKeys, OfferKey, PublicKey, RoomId, Secret, Who};
pub use session::MAX_MESSAGE;
pub use streams::{MAX_STREAMS, WINDOW};
pub use words::Words;

/// The version of the handshakes and frames, bound into every handshake.
pub const LINK_VERSION: u8 = 1;

/// Why a connection failed or a call was refused. A connection that fails
/// while receiving is over: nothing more is read or sent on it.
#[derive(Debug, PartialEq, thiserror::Error)]
pub enum LinkError {
    #[error("the encryption failed: {0}")]
    Noise(#[from] snow::Error),
    #[error("the other end broke the protocol: {0}")]
    Protocol(&'static str),
    #[error("the connection is over")]
    Over,
    #[error("the connection isn't ready for streams")]
    NotReady,
    #[error("{MAX_STREAMS} streams are already open")]
    TooManyStreams,
    #[error("that stream isn't open for sending")]
    NotOpen,
    #[error("more than the stream may send now")]
    NoCapacity,
    #[error("too large for one message")]
    TooLarge,
    #[error("a name needs 1 to 64 characters that can be seen")]
    Name,
    #[error("a key that shares no secret")]
    WeakKey,
    #[error("a phone is given what it keeps when it is being paired, and only then")]
    WrongWelcome,
}
