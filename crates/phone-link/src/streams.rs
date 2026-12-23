use std::collections::{BTreeMap, VecDeque};

use bytes::Bytes;

use crate::connection::Event;
use crate::frame::{Frame, Priority, ResetReason, StreamId, MAX_CHUNK, MAX_FRAME};
use crate::LinkError;

/// How many streams one connection has open at once.
pub const MAX_STREAMS: usize = 64;
/// How much a stream may send that the other end hasn't taken yet.
pub const WINDOW: usize = 256 * 1024;
const OPEN_HEADER: usize = 6;

struct Stream {
    priority: Priority,
    /// Taken from the caller and not yet sent.
    queued: VecDeque<Bytes>,
    queued_bytes: usize,
    /// What may be queued beyond that.
    credit: usize,
    /// Whether it waits in [`Streams::ready`].
    waiting: bool,
    /// Nothing follows what is queued, and whether that has been said.
    ending: bool,
    ended: bool,
    /// What the other end may still send, what the caller has taken since it
    /// was last told, and whether it has said it is done.
    window: usize,
    taken: usize,
    theirs_ended: bool,
}

impl Stream {
    fn new(priority: Priority) -> Self {
        Self {
            priority,
            queued: VecDeque::new(),
            queued_bytes: 0,
            credit: WINDOW,
            waiting: false,
            ending: false,
            ended: false,
            window: WINDOW,
            taken: 0,
            theirs_ended: false,
        }
    }

    fn next_chunk(&mut self) -> Option<Bytes> {
        let front = self.queued.front_mut()?;
        let chunk = front.split_to(front.len().min(MAX_CHUNK));
        if front.is_empty() {
            self.queued.pop_front();
        }
        self.queued_bytes -= chunk.len();
        Some(chunk)
    }
}

/// The streams of one connection. The phone alone opens them.
pub(crate) struct Streams {
    opens: bool,
    last: u32,
    open: BTreeMap<StreamId, Stream>,
    /// Openings, credit and resets, which go before any data.
    control: VecDeque<Frame>,
    /// Streams with something to send, by priority, each taking its turn. One
    /// since cut off may still be listed.
    ready: [VecDeque<StreamId>; 3],
}

impl Streams {
    /// `opens` on the phone's side.
    pub(crate) fn new(opens: bool) -> Self {
        Self {
            opens,
            last: 0,
            open: BTreeMap::new(),
            control: VecDeque::new(),
            ready: Default::default(),
        }
    }

    pub(crate) fn open(&mut self, priority: Priority, head: Bytes) -> Result<StreamId, LinkError> {
        if !self.opens {
            return Err(LinkError::NotReady);
        }
        if self.open.len() >= MAX_STREAMS {
            return Err(LinkError::TooManyStreams);
        }
        if head.len() > MAX_FRAME - OPEN_HEADER {
            return Err(LinkError::TooLarge);
        }
        self.last = self.last.checked_add(1).ok_or(LinkError::Over)?;
        let stream = StreamId(self.last);
        self.open.insert(stream, Stream::new(priority));
        self.control.push_back(Frame::Open {
            stream,
            priority,
            head,
        });
        Ok(stream)
    }

    pub(crate) fn capacity(&self, id: StreamId) -> usize {
        self.open
            .get(&id)
            .filter(|stream| !stream.ending)
            .map_or(0, |stream| stream.credit)
    }

    pub(crate) fn send(&mut self, id: StreamId, data: Bytes) -> Result<(), LinkError> {
        let stream = self.sending(id)?;
        if data.len() > stream.credit {
            return Err(LinkError::NoCapacity);
        }
        if data.is_empty() {
            return Ok(());
        }
        stream.credit -= data.len();
        stream.queued_bytes += data.len();
        stream.queued.push_back(data);
        self.wait(id);
        Ok(())
    }

    pub(crate) fn end(&mut self, id: StreamId) -> Result<(), LinkError> {
        self.sending(id)?.ending = true;
        self.wait(id);
        Ok(())
    }

    /// Cuts a stream off, dropping what it had queued. One already over is
    /// left as it is.
    pub(crate) fn reset(&mut self, id: StreamId, reason: ResetReason) {
        if self.open.remove(&id).is_some() {
            self.control.push_back(Frame::Reset(id, reason));
        }
    }

    /// The caller has dealt with `bytes` more of what the stream received, so
    /// the other end may send as many again.
    pub(crate) fn took(&mut self, id: StreamId, bytes: usize) {
        let Some(stream) = self.open.get_mut(&id).filter(|s| !s.theirs_ended) else {
            return;
        };
        stream.taken = (stream.taken + bytes).min(WINDOW - stream.window);
        if stream.taken >= WINDOW / 2 {
            stream.window += stream.taken;
            let credit = u32::try_from(stream.taken).unwrap_or(u32::MAX);
            stream.taken = 0;
            self.control.push_back(Frame::Credit(id, credit));
        }
    }

    pub(crate) fn has_next(&self) -> bool {
        !self.control.is_empty()
            || self
                .ready
                .iter()
                .flatten()
                .any(|id| self.open.contains_key(id))
    }

    pub(crate) fn next(&mut self) -> Option<Frame> {
        self.control.pop_front().or_else(|| {
            (0..self.ready.len()).find_map(|priority| {
                std::iter::from_fn(|| self.ready[priority].pop_front())
                    .find(|id| self.open.contains_key(id))
                    .and_then(|id| self.next_of(id))
            })
        })
    }

    fn next_of(&mut self, id: StreamId) -> Option<Frame> {
        let stream = self.open.get_mut(&id)?;
        stream.waiting = false;
        if let Some(chunk) = stream.next_chunk() {
            if stream.ending || !stream.queued.is_empty() {
                self.wait(id);
            }
            return Some(Frame::Data(id, chunk));
        }
        stream.ended = true;
        if stream.theirs_ended {
            self.open.remove(&id);
        }
        Some(Frame::End(id))
    }

    pub(crate) fn receive(&mut self, frame: Frame) -> Result<Option<Event>, LinkError> {
        match frame {
            Frame::Open {
                stream,
                priority,
                head,
            } => {
                if self.opens || self.last.checked_add(1) != Some(stream.0) {
                    return Err(LinkError::Protocol("a stream opened out of turn"));
                }
                if self.open.len() >= MAX_STREAMS {
                    return Err(LinkError::Protocol("too many streams"));
                }
                self.last = stream.0;
                self.open.insert(stream, Stream::new(priority));
                Ok(Some(Event::Opened {
                    stream,
                    priority,
                    head,
                }))
            }
            Frame::Data(id, data) => self
                .receiving(id)?
                .map(|stream| {
                    stream.window = stream
                        .window
                        .checked_sub(data.len())
                        .ok_or(LinkError::Protocol("more data than it may send"))?;
                    Ok(Event::Data(id, data))
                })
                .transpose(),
            Frame::Credit(id, bytes) => self
                .known(id)?
                .map(|stream| {
                    let credit = stream.credit.saturating_add(bytes as usize);
                    if bytes == 0 || credit.saturating_add(stream.queued_bytes) > WINDOW {
                        return Err(LinkError::Protocol("credit for nothing sent"));
                    }
                    stream.credit = credit;
                    Ok(Event::Writable(id))
                })
                .transpose(),
            Frame::End(id) => {
                let Some(stream) = self.receiving(id)? else {
                    return Ok(None);
                };
                stream.theirs_ended = true;
                if stream.ended {
                    self.open.remove(&id);
                }
                Ok(Some(Event::Ended(id)))
            }
            Frame::Reset(id, reason) => {
                self.known(id)?;
                Ok(self.open.remove(&id).map(|_| Event::Reset(id, reason)))
            }
            Frame::Hello(_) | Frame::Welcome(_) | Frame::Rekey => {
                Err(LinkError::Protocol("a frame out of place"))
            }
        }
    }

    fn sending(&mut self, id: StreamId) -> Result<&mut Stream, LinkError> {
        self.open
            .get_mut(&id)
            .filter(|stream| !stream.ending)
            .ok_or(LinkError::NotOpen)
    }

    /// The stream, or none for one this end has cut off, whose last frames
    /// may still be on their way.
    fn known(&mut self, id: StreamId) -> Result<Option<&mut Stream>, LinkError> {
        if id.0 > self.last {
            return Err(LinkError::Protocol("a stream never opened"));
        }
        Ok(self.open.get_mut(&id))
    }

    fn receiving(&mut self, id: StreamId) -> Result<Option<&mut Stream>, LinkError> {
        match self.known(id)? {
            Some(stream) if stream.theirs_ended => {
                Err(LinkError::Protocol("a stream going on after its end"))
            }
            stream => Ok(stream),
        }
    }

    fn wait(&mut self, id: StreamId) {
        if let Some(stream) = self.open.get_mut(&id).filter(|stream| !stream.waiting) {
            stream.waiting = true;
            self.ready[stream.priority as usize].push_back(id);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use proptest::collection::vec;
    use proptest::prelude::*;

    use super::*;
    use crate::frame::tests::any_frame;

    fn bytes(length: usize) -> Bytes {
        Bytes::from(vec![7; length])
    }

    fn both() -> (Streams, Streams) {
        (Streams::new(true), Streams::new(false))
    }

    /// Everything `from` has to send, taken by `to`.
    fn pass(from: &mut Streams, to: &mut Streams) -> Vec<Event> {
        std::iter::from_fn(|| from.next())
            .filter_map(|frame| to.receive(frame).unwrap())
            .collect()
    }

    fn opened(phone: &mut Streams, computer: &mut Streams, priority: Priority) -> StreamId {
        let id = phone.open(priority, Bytes::new()).unwrap();
        pass(phone, computer);
        id
    }

    #[test]
    fn a_request_and_its_answer_leave_nothing_open() {
        let (mut phone, mut computer) = both();
        let id = phone.open(Priority::Normal, "GET /".into()).unwrap();
        phone.send(id, "body".into()).unwrap();
        phone.end(id).unwrap();
        assert_eq!(
            pass(&mut phone, &mut computer),
            [
                Event::Opened {
                    stream: id,
                    priority: Priority::Normal,
                    head: "GET /".into()
                },
                Event::Data(id, "body".into()),
                Event::Ended(id)
            ]
        );
        computer.send(id, "answer".into()).unwrap();
        computer.end(id).unwrap();
        assert_eq!(
            pass(&mut computer, &mut phone),
            [Event::Data(id, "answer".into()), Event::Ended(id)]
        );
        assert!(phone.open.is_empty() && computer.open.is_empty());
        assert_eq!(phone.send(id, "more".into()), Err(LinkError::NotOpen));
    }

    #[test]
    fn urgent_data_passes_a_full_terminal() {
        let (mut phone, mut computer) = both();
        let terminal = opened(&mut phone, &mut computer, Priority::Bulk);
        let approval = opened(&mut phone, &mut computer, Priority::Urgent);
        computer.send(terminal, bytes(WINDOW)).unwrap();
        assert!(matches!(computer.next(), Some(Frame::Data(id, _)) if id == terminal));
        computer.send(approval, "yes".into()).unwrap();
        assert_eq!(computer.next(), Some(Frame::Data(approval, "yes".into())));
    }

    #[test]
    fn streams_of_one_priority_take_turns() {
        let (mut phone, mut computer) = both();
        let ids = [(); 2].map(|()| opened(&mut phone, &mut computer, Priority::Bulk));
        for id in ids {
            computer.send(id, bytes(2 * MAX_CHUNK)).unwrap();
        }
        let order: Vec<_> = std::iter::from_fn(|| computer.next())
            .map(|frame| match frame {
                Frame::Data(id, data) if data.len() == MAX_CHUNK => id,
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(order, [ids[0], ids[1], ids[0], ids[1]]);
    }

    #[test]
    fn a_stream_sends_no_more_than_the_other_end_takes() {
        let (mut phone, mut computer) = both();
        let id = opened(&mut phone, &mut computer, Priority::Bulk);
        computer.send(id, bytes(WINDOW)).unwrap();
        assert_eq!(computer.capacity(id), 0);
        assert_eq!(computer.send(id, bytes(1)), Err(LinkError::NoCapacity));
        pass(&mut computer, &mut phone);
        phone.took(id, WINDOW / 2 - 1);
        assert!(!phone.has_next(), "credit isn't sent for every little read");
        phone.took(id, 1);
        assert_eq!(pass(&mut phone, &mut computer), [Event::Writable(id)]);
        assert_eq!(computer.capacity(id), WINDOW / 2);
    }

    #[test]
    fn taking_more_than_came_gives_no_extra_credit() {
        let (mut phone, mut computer) = both();
        let id = opened(&mut phone, &mut computer, Priority::Bulk);
        computer.send(id, bytes(WINDOW / 2)).unwrap();
        pass(&mut computer, &mut phone);
        phone.took(id, usize::MAX / 2);
        pass(&mut phone, &mut computer);
        assert_eq!(computer.capacity(id), WINDOW);
    }

    #[test]
    fn a_stream_cut_off_drops_what_it_had_and_forgives_what_was_on_its_way() {
        let (mut phone, mut computer) = both();
        let id = opened(&mut phone, &mut computer, Priority::Bulk);
        computer.send(id, bytes(WINDOW)).unwrap();
        let on_its_way = computer.next().unwrap();
        phone.reset(id, ResetReason::Cancelled);
        phone.reset(id, ResetReason::Cancelled);
        assert_eq!(phone.receive(on_its_way), Ok(None));
        assert_eq!(
            pass(&mut phone, &mut computer),
            [Event::Reset(id, ResetReason::Cancelled)]
        );
        assert!(!computer.has_next());
        assert_eq!(computer.next(), None);
    }

    #[test]
    fn the_sixty_fifth_stream_waits_for_one_to_close() {
        let (mut phone, mut computer) = both();
        let ids: Vec<_> = (0..MAX_STREAMS)
            .map(|_| opened(&mut phone, &mut computer, Priority::Normal))
            .collect();
        let open = |phone: &mut Streams| phone.open(Priority::Normal, Bytes::new());
        assert_eq!(open(&mut phone), Err(LinkError::TooManyStreams));
        computer.end(ids[0]).unwrap();
        pass(&mut computer, &mut phone);
        phone.end(ids[0]).unwrap();
        assert_eq!(
            open(&mut phone),
            Err(LinkError::TooManyStreams),
            "its end hasn't been sent"
        );
        pass(&mut phone, &mut computer);
        assert!(open(&mut phone).is_ok());
        pass(&mut phone, &mut computer);
        assert_eq!(computer.open.len(), MAX_STREAMS);
    }

    #[test]
    fn a_rule_broken_ends_the_connection() {
        let open = |stream| Frame::Open {
            stream: StreamId(stream),
            priority: Priority::Normal,
            head: Bytes::new(),
        };
        let id = StreamId(1);
        let broken = |frames: Vec<Frame>| {
            let mut computer = Streams::new(false);
            frames
                .into_iter()
                .try_for_each(|frame| computer.receive(frame).map(drop))
                .is_err()
        };
        assert!(!broken(vec![open(1), open(2)]));
        assert!(broken(vec![open(2)]), "a number skipped");
        assert!(broken(vec![open(1), open(1)]), "a number used again");
        assert!(broken(vec![Frame::Data(id, bytes(1))]), "never opened");
        assert!(
            broken(vec![open(1), Frame::Data(id, bytes(WINDOW + 1))]),
            "past its window"
        );
        assert!(broken(vec![open(1), Frame::Credit(id, 1)]), "free credit");
        assert!(broken(vec![open(1), Frame::End(id), Frame::End(id)]));
        assert!(broken((1..=65).map(open).collect()), "too many");
        assert!(broken(vec![Frame::Rekey]));
        assert!(
            Streams::new(true).receive(open(1)).is_err(),
            "only a phone opens"
        );
    }

    proptest! {
        #[test]
        fn any_frames_at_all_leave_it_within_its_limits(frames in vec(any_frame(), 0..200)) {
            let mut computer = Streams::new(false);
            for frame in frames {
                if computer.receive(frame).is_err() {
                    break;
                }
                prop_assert!(computer.open.len() <= MAX_STREAMS);
                prop_assert!(computer.open.values().all(|s| s.window <= WINDOW && s.credit + s.queued_bytes <= WINDOW));
            }
        }

        #[test]
        fn every_byte_arrives_once_and_in_order(
            writes in vec((0_usize..4, 1_usize..60_000, any::<bool>()), 1..60)
        ) {
            let (mut phone, mut computer) = both();
            let priorities = [Priority::Urgent, Priority::Normal, Priority::Bulk, Priority::Bulk];
            let ids = priorities.map(|priority| opened(&mut phone, &mut computer, priority));
            let mut sent: HashMap<StreamId, Vec<u8>> = HashMap::new();
            let mut arrived: HashMap<StreamId, Vec<u8>> = HashMap::new();
            let mut counter = 0_u8;
            let mut deliver = |computer: &mut Streams, phone: &mut Streams, frames: usize| {
                for frame in std::iter::from_fn(|| computer.next()).take(frames).collect::<Vec<_>>() {
                    if let Some(Event::Data(id, data)) = phone.receive(frame).unwrap() {
                        phone.took(id, data.len());
                        arrived.entry(id).or_default().extend_from_slice(&data);
                    }
                }
                pass(phone, computer);
            };
            for (at, length, flush) in writes {
                let id = ids[at];
                let data: Vec<u8> = std::iter::repeat_with(|| { counter = counter.wrapping_add(1); counter })
                    .take(length.min(computer.capacity(id)))
                    .collect();
                sent.entry(id).or_default().extend_from_slice(&data);
                computer.send(id, data.into()).unwrap();
                deliver(&mut computer, &mut phone, if flush { usize::MAX } else { 1 });
            }
            deliver(&mut computer, &mut phone, usize::MAX);
            sent.retain(|_, data| !data.is_empty());
            prop_assert_eq!(sent, arrived);
        }
    }
}
