use std::time::{Duration, Instant};

use bytes::{Bytes, BytesMut};
use snow::TransportState;

use crate::frame::{Frame, MAX_FRAME};
use crate::LinkError;

const TAG: usize = 16;
/// The largest message one end sends the other, as the relay sees it.
pub const MAX_MESSAGE: usize = MAX_FRAME + TAG;
/// How long, and for how many bytes, one direction uses one key.
const KEY_AGE: Duration = Duration::from_secs(60 * 60);
const KEY_BYTES: u64 = 1 << 30;
/// How far past either the other end may go before it is cut off. It changes
/// its key only when it next sends, and that may take a while to arrive.
const SLACK: u32 = 2;

/// The encrypted channel a handshake ended in. Messages are read strictly in
/// order: one lost, repeated or moved fails, and so does every one after it.
pub(crate) struct Session {
    transport: TransportState,
    /// When the sending key was first used, and what it has sent.
    first_used: Option<Instant>,
    sent: u64,
    /// The same for the key it receives with.
    first_heard: Option<Instant>,
    received: u64,
}

impl Session {
    pub(crate) fn new(transport: TransportState) -> Self {
        Self {
            transport,
            first_used: None,
            sent: 0,
            first_heard: None,
            received: 0,
        }
    }

    /// Whether the sending key has been used for as long or as much as one
    /// may be.
    pub(crate) fn rekey_due(&self, now: Instant) -> bool {
        self.sent >= KEY_BYTES
            || self
                .first_used
                .is_some_and(|at| now.saturating_duration_since(at) >= KEY_AGE)
    }

    pub(crate) fn seal(&mut self, frame: &Frame, now: Instant) -> Result<Vec<u8>, LinkError> {
        let plain = frame.encode();
        if plain.len() > MAX_FRAME {
            return Err(LinkError::TooLarge);
        }
        let mut message = vec![0; plain.len() + TAG];
        let length = self.transport.write_message(&plain, &mut message)?;
        message.truncate(length);
        if matches!(frame, Frame::Rekey) {
            self.transport.rekey_outgoing();
            self.first_used = None;
            self.sent = 0;
        } else {
            self.first_used.get_or_insert(now);
            self.sent += length as u64;
        }
        Ok(message)
    }

    pub(crate) fn open(&mut self, message: &[u8], now: Instant) -> Result<Frame, LinkError> {
        if message.len() > MAX_MESSAGE {
            return Err(LinkError::Protocol("an oversized message"));
        }
        let mut plain = BytesMut::zeroed(message.len());
        let length = self.transport.read_message(message, &mut plain)?;
        plain.truncate(length);
        let frame = Frame::decode(Bytes::from(plain))?;
        if matches!(frame, Frame::Rekey) {
            self.transport.rekey_incoming();
            self.first_heard = None;
            self.received = 0;
            return Ok(frame);
        }
        let first_heard = *self.first_heard.get_or_insert(now);
        self.received += message.len() as u64;
        if self.received > KEY_BYTES * u64::from(SLACK)
            || now.saturating_duration_since(first_heard) > KEY_AGE * SLACK
        {
            return Err(LinkError::Protocol("a key used for too long"));
        }
        Ok(frame)
    }
}

#[cfg(test)]
mod tests {
    use uuid::Uuid;

    use super::*;
    use crate::handshake::{Access, Admission, Handshake, Step};
    use crate::keys::{LinkKeys, RoomId};

    fn pair() -> (Session, Session) {
        let (phone, computer) = (LinkKeys::generate().unwrap(), LinkKeys::generate().unwrap());
        let (room, id) = (RoomId([0; 32]), Uuid::new_v4());
        let (dialer, first) = Handshake::dial(
            &room,
            &phone,
            &computer.public(),
            &Access::Paired { phone: id },
        )
        .unwrap();
        let answerer = Handshake::answer(
            &room,
            &computer,
            &Admission::Paired {
                phone: id,
                key: phone.public(),
            },
        )
        .unwrap();
        let (second, answered) = answerer.take(&first).unwrap();
        let (_, dialed) = dialer.take(&second.unwrap()).unwrap();
        let session = |step| match step {
            Step::Shaken(shaken) => Session::new(shaken.transport),
            Step::Shaking(_) => panic!("both ends finish"),
        };
        (session(dialed), session(answered))
    }

    fn hello(body: &'static str) -> Frame {
        Frame::Hello(Bytes::from_static(body.as_bytes()))
    }

    #[test]
    fn both_ends_change_keys_at_the_same_message() {
        let (mut phone, mut computer) = pair();
        let now = Instant::now();
        let before = phone.seal(&hello("before"), now).unwrap();
        let rekey = phone.seal(&Frame::Rekey, now).unwrap();
        let after = phone.seal(&hello("after"), now).unwrap();
        assert_eq!(computer.open(&before, now), Ok(hello("before")));
        assert_eq!(computer.open(&rekey, now), Ok(Frame::Rekey));
        assert_eq!(computer.open(&after, now), Ok(hello("after")));
        let back = computer.seal(&hello("back"), now).unwrap();
        assert_eq!(
            phone.open(&back, now),
            Ok(hello("back")),
            "only one way changed"
        );
    }

    #[test]
    fn the_new_key_is_not_the_old_one() {
        let (mut phone, mut computer) = pair();
        let now = Instant::now();
        phone.seal(&Frame::Rekey, now).unwrap();
        computer.transport.set_receiving_nonce(1);
        let after = phone.seal(&hello("after"), now).unwrap();
        assert!(computer.open(&after, now).is_err());
    }

    #[test]
    fn a_key_is_changed_after_an_hour_or_a_gibibyte() {
        let (mut phone, _) = pair();
        let now = Instant::now();
        assert!(!phone.rekey_due(now + KEY_AGE), "nothing was sent with it");
        phone.seal(&hello(""), now).unwrap();
        assert!(!phone.rekey_due(now + KEY_AGE - Duration::from_secs(1)));
        assert!(phone.rekey_due(now + KEY_AGE));
        phone.sent = KEY_BYTES;
        assert!(phone.rekey_due(now));
        phone.seal(&Frame::Rekey, now).unwrap();
        assert!(!phone.rekey_due(now + KEY_AGE));
    }

    #[test]
    fn a_key_the_other_end_keeps_too_long_ends_it() {
        let now = Instant::now();
        let over = |received, waited| {
            let (mut phone, mut computer) = pair();
            let first = phone.seal(&hello(""), now).unwrap();
            computer.open(&first, now).unwrap();
            computer.received = received;
            let message = phone.seal(&hello(""), now).unwrap();
            computer.open(&message, now + waited).is_err()
        };
        assert!(!over(0, KEY_AGE * SLACK));
        assert!(over(0, KEY_AGE * SLACK + Duration::from_secs(1)));
        assert!(!over(KEY_BYTES, Duration::ZERO));
        assert!(over(KEY_BYTES * u64::from(SLACK), Duration::ZERO));
    }

    #[test]
    fn a_new_key_starts_from_nothing() {
        let (mut phone, mut computer) = pair();
        let now = Instant::now();
        let first = phone.seal(&hello(""), now).unwrap();
        computer.open(&first, now).unwrap();
        computer.received = KEY_BYTES * u64::from(SLACK) - 100;
        let rekey = phone.seal(&Frame::Rekey, now).unwrap();
        computer.open(&rekey, now).unwrap();
        let later = now + KEY_AGE * 3;
        let after = phone
            .seal(&Frame::Hello(vec![1; 200].into()), later)
            .unwrap();
        assert!(computer.open(&after, later).is_ok());
    }

    #[test]
    fn a_repeated_moved_or_changed_message_fails() {
        let now = Instant::now();
        let (mut phone, mut computer) = pair();
        let first = phone.seal(&hello("1"), now).unwrap();
        computer.open(&first, now).unwrap();
        assert!(computer.open(&first, now).is_err(), "repeated");

        let (mut phone, mut computer) = pair();
        let _lost = phone.seal(&hello("1"), now).unwrap();
        let second = phone.seal(&hello("2"), now).unwrap();
        assert!(computer.open(&second, now).is_err(), "moved");

        let (mut phone, mut computer) = pair();
        let mut message = phone.seal(&hello("1"), now).unwrap();
        message[0] ^= 1;
        assert!(computer.open(&message, now).is_err(), "changed");
    }

    #[test]
    fn the_largest_frame_fits_and_a_larger_one_is_refused() {
        let (mut phone, mut computer) = pair();
        let now = Instant::now();
        let largest = Frame::Hello(Bytes::from(vec![1; MAX_FRAME - 1]));
        let message = phone.seal(&largest, now).unwrap();
        assert_eq!(computer.open(&message, now), Ok(largest));
        let larger = Frame::Hello(Bytes::from(vec![1; MAX_FRAME]));
        assert_eq!(phone.seal(&larger, now), Err(LinkError::TooLarge));
        assert_eq!(
            computer.open(&[1; MAX_MESSAGE + 1], now),
            Err(LinkError::Protocol("an oversized message"))
        );
    }
}
