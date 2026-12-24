use bytes::{BufMut, Bytes, BytesMut};

use crate::LinkError;

/// The most one encrypted message carries, its frame's header with it.
pub(crate) const MAX_FRAME: usize = 16 * 1024;
const STREAM_HEADER: usize = 5;
/// The most data one frame of a stream carries.
pub const MAX_CHUNK: usize = MAX_FRAME - STREAM_HEADER;

/// A stream, numbered by the phone in the order it opened them, from 1.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct StreamId(pub(crate) u32);

/// Whose data goes first when several streams have some to send.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Priority {
    /// Answers the person is waiting on: approvals, messages.
    Urgent,
    Normal,
    /// Terminal output and downloads.
    Bulk,
}

/// Why a stream was cut off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResetReason {
    /// The phone no longer wants it.
    Cancelled,
    /// A phone may not ask this.
    Refused,
    /// It failed before it finished.
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Frame {
    Hello(Bytes),
    Welcome(Bytes),
    /// What the computer adds to the words, while pairing.
    Compare([u8; 32]),
    /// The last message under the sender's old key.
    Rekey,
    Open {
        stream: StreamId,
        priority: Priority,
        head: Bytes,
    },
    Data(StreamId, Bytes),
    /// The receiver has taken this many more bytes: as many may be sent.
    Credit(StreamId, u32),
    End(StreamId),
    Reset(StreamId, ResetReason),
    /// The phone deleted what it saved, having been told it was removed.
    Erased,
}

const HELLO: u8 = 1;
const WELCOME: u8 = 2;
const REKEY: u8 = 3;
const OPEN: u8 = 4;
const DATA: u8 = 5;
const CREDIT: u8 = 6;
const END: u8 = 7;
const RESET: u8 = 8;
const COMPARE: u8 = 9;
const ERASED: u8 = 10;

impl Frame {
    pub(crate) fn encode(&self) -> BytesMut {
        let mut out = BytesMut::new();
        match self {
            Self::Hello(body) => {
                out.put_u8(HELLO);
                out.put_slice(body);
            }
            Self::Welcome(body) => {
                out.put_u8(WELCOME);
                out.put_slice(body);
            }
            Self::Compare(added) => {
                out.put_u8(COMPARE);
                out.put_slice(added);
            }
            Self::Rekey => out.put_u8(REKEY),
            Self::Erased => out.put_u8(ERASED),
            Self::Open {
                stream,
                priority,
                head,
            } => {
                out.put_u8(OPEN);
                out.put_u32(stream.0);
                out.put_u8(match priority {
                    Priority::Urgent => 0,
                    Priority::Normal => 1,
                    Priority::Bulk => 2,
                });
                out.put_slice(head);
            }
            Self::Data(stream, data) => {
                out.put_u8(DATA);
                out.put_u32(stream.0);
                out.put_slice(data);
            }
            Self::Credit(stream, bytes) => {
                out.put_u8(CREDIT);
                out.put_u32(stream.0);
                out.put_u32(*bytes);
            }
            Self::End(stream) => {
                out.put_u8(END);
                out.put_u32(stream.0);
            }
            Self::Reset(stream, reason) => {
                out.put_u8(RESET);
                out.put_u32(stream.0);
                out.put_u8(match reason {
                    ResetReason::Cancelled => 0,
                    ResetReason::Refused => 1,
                    ResetReason::Failed => 2,
                });
            }
        }
        out
    }

    pub(crate) fn decode(message: Bytes) -> Result<Self, LinkError> {
        if message.len() > MAX_FRAME {
            return Err(LinkError::Protocol("an oversized frame"));
        }
        let (kind, rest) = message
            .split_first()
            .map(|(kind, _)| (*kind, message.slice(1..)))
            .ok_or(LinkError::Protocol("an empty frame"))?;
        match kind {
            HELLO => Ok(Self::Hello(rest)),
            WELCOME => Ok(Self::Welcome(rest)),
            COMPARE => rest
                .as_ref()
                .try_into()
                .map(Self::Compare)
                .map_err(|_| LinkError::Protocol("a malformed frame")),
            REKEY if rest.is_empty() => Ok(Self::Rekey),
            ERASED if rest.is_empty() => Ok(Self::Erased),
            OPEN | DATA | CREDIT | END | RESET => {
                let (stream, body) = split_stream(&rest)?;
                Self::of_stream(kind, stream, body)
            }
            _ => Err(LinkError::Protocol("an unknown frame")),
        }
    }

    fn of_stream(kind: u8, stream: StreamId, body: Bytes) -> Result<Self, LinkError> {
        match (kind, body.as_ref()) {
            (OPEN, [priority, ..]) => {
                let priority = match priority {
                    0 => Priority::Urgent,
                    1 => Priority::Normal,
                    2 => Priority::Bulk,
                    _ => return Err(LinkError::Protocol("an unknown priority")),
                };
                Ok(Self::Open {
                    stream,
                    priority,
                    head: body.slice(1..),
                })
            }
            (DATA, [_, ..]) => Ok(Self::Data(stream, body)),
            (CREDIT, &[a, b, c, d]) => Ok(Self::Credit(stream, u32::from_be_bytes([a, b, c, d]))),
            (END, []) => Ok(Self::End(stream)),
            (RESET, [0]) => Ok(Self::Reset(stream, ResetReason::Cancelled)),
            (RESET, [1]) => Ok(Self::Reset(stream, ResetReason::Refused)),
            (RESET, [2]) => Ok(Self::Reset(stream, ResetReason::Failed)),
            _ => Err(LinkError::Protocol("a malformed frame")),
        }
    }
}

fn split_stream(rest: &Bytes) -> Result<(StreamId, Bytes), LinkError> {
    let id = rest
        .first_chunk::<4>()
        .map(|id| u32::from_be_bytes(*id))
        .filter(|id| *id != 0)
        .ok_or(LinkError::Protocol("a frame for no stream"))?;
    Ok((StreamId(id), rest.slice(4..)))
}

#[cfg(test)]
pub(crate) mod tests {
    use proptest::collection::vec;
    use proptest::prelude::*;

    use super::*;

    pub(crate) fn any_frame() -> impl Strategy<Value = Frame> {
        let body = || vec(any::<u8>(), 0..64).prop_map(Bytes::from);
        let stream = || (1_u32..6).prop_map(StreamId);
        prop_oneof![
            body().prop_map(Frame::Hello),
            body().prop_map(Frame::Welcome),
            any::<[u8; 32]>().prop_map(Frame::Compare),
            Just(Frame::Rekey),
            Just(Frame::Erased),
            (
                stream(),
                prop_oneof![
                    Just(Priority::Urgent),
                    Just(Priority::Normal),
                    Just(Priority::Bulk)
                ],
                body()
            )
                .prop_map(|(stream, priority, head)| Frame::Open {
                    stream,
                    priority,
                    head
                }),
            (stream(), vec(any::<u8>(), 1..64))
                .prop_map(|(stream, data)| Frame::Data(stream, data.into())),
            (stream(), any::<u32>()).prop_map(|(stream, bytes)| Frame::Credit(stream, bytes)),
            stream().prop_map(Frame::End),
            (
                stream(),
                prop_oneof![
                    Just(ResetReason::Cancelled),
                    Just(ResetReason::Refused),
                    Just(ResetReason::Failed)
                ]
            )
                .prop_map(|(stream, reason)| Frame::Reset(stream, reason)),
        ]
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(2_000))]

        #[test]
        fn a_frame_reads_back_as_written(frame in any_frame()) {
            prop_assert_eq!(Frame::decode(frame.encode().freeze()), Ok(frame));
        }

        #[test]
        fn what_reads_as_a_frame_is_written_the_same(message in vec(any::<u8>(), 0..64)) {
            let message = Bytes::from(message);
            if let Ok(frame) = Frame::decode(message.clone()) {
                prop_assert_eq!(frame.encode().freeze(), message);
            }
        }
    }

    #[test]
    fn malformed_frames_are_refused() {
        let refused = |bytes: &[u8]| Frame::decode(Bytes::copy_from_slice(bytes)).is_err();
        assert!(refused(&[]), "empty");
        assert!(refused(&[0]) && refused(&[11]), "unknown kinds");
        assert!(refused(&[REKEY, 0]), "a rekey with a body");
        assert!(refused(&[ERASED, 0]), "an erasure with a body");
        assert!(refused(&[COMPARE, 1]), "a short addition");
        assert!(refused(&[DATA, 0, 0, 0]), "a short stream id");
        assert!(refused(&[END, 0, 0, 0, 0]), "stream 0");
        assert!(refused(&[DATA, 0, 0, 0, 1]), "no data");
        assert!(refused(&[OPEN, 0, 0, 0, 1, 3]), "an unknown priority");
        assert!(refused(&[CREDIT, 0, 0, 0, 1, 1]), "a short credit");
        assert!(refused(&[RESET, 0, 0, 0, 1, 7]), "an unknown reason");
        assert!(refused(&vec![HELLO; MAX_FRAME + 1]), "oversized");
        assert!(!refused(&vec![HELLO; MAX_FRAME]), "the largest");
    }
}
