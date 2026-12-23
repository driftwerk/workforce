use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::ws::Message;
use bytes::Bytes;
use parking_lot::Mutex;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::Instant;
use workforce_phone_link::envelope::{ConnectionNo, Reason, ToComputer, CONNECTION_WINDOW};
use workforce_phone_link::{RoomId, Who};

use crate::limits::Entered;
use crate::store::Holding;
use crate::wire::text;

/// Messages waiting to go to a computer, every phone's together. A phone
/// waits while this is full.
const TO_COMPUTER: usize = 64;

/// A computer connected to this copy, and the phones connected to it.
pub(crate) struct Room {
    pub(crate) holding: Holding,
    /// The computer's own socket, which is a known one once a phone came to it.
    entered: Entered,
    to_computer: mpsc::Sender<Message>,
    seats: Mutex<Seats>,
    /// When the lease was last asked for and given.
    leased: Mutex<Instant>,
    /// When a phone was last here, or could have come.
    used: Mutex<Instant>,
    over: watch::Sender<Option<Reason>>,
}

enum Seats {
    Open {
        next: u32,
        taken: HashMap<ConnectionNo, Seat>,
    },
    Closed(Reason),
}

struct Seat {
    who: Who,
    queue: mpsc::Sender<Bytes>,
    close: oneshot::Sender<Reason>,
}

impl Seat {
    /// Says why, to a connection that may be over already.
    fn close(self, reason: Reason) {
        let _ = self.close.send(reason);
    }
}

/// One phone's place in a room, given back when dropped.
pub(crate) struct Seated {
    pub(crate) room: Arc<Room>,
    pub(crate) connection: ConnectionNo,
    /// What the computer sends the phone. It has room for as much as a
    /// computer may send unasked, so a slow phone never holds up the reading
    /// of the computer's socket.
    pub(crate) queue: mpsc::Receiver<Bytes>,
    pub(crate) closed: oneshot::Receiver<Reason>,
}

impl Drop for Seated {
    fn drop(&mut self) {
        self.room.close(self.connection, Reason::Ended);
    }
}

impl Room {
    pub(crate) fn new(
        holding: Holding,
        entered: Entered,
        leased: Instant,
    ) -> (Arc<Self>, mpsc::Receiver<Message>) {
        let (to_computer, queue) = mpsc::channel(TO_COMPUTER);
        let room = Self {
            holding,
            entered,
            to_computer,
            seats: Mutex::new(Seats::Open {
                next: 1,
                taken: HashMap::new(),
            }),
            leased: Mutex::new(leased),
            used: Mutex::new(leased),
            over: watch::Sender::new(None),
        };
        (Arc::new(room), queue)
    }

    pub(crate) async fn tell(&self, message: ToComputer) -> Result<(), Reason> {
        self.send(text(&message)?).await
    }

    pub(crate) async fn send(&self, message: Message) -> Result<(), Reason> {
        self.to_computer
            .send(message)
            .await
            .map_err(|_| Reason::Away)
    }

    /// A place for `who`, among at most `most` phones. The same phone's other
    /// connections aren't counted: this one is about to replace them.
    pub(crate) fn seat(self: &Arc<Self>, who: Who, most: usize) -> Result<Seated, Reason> {
        let mut seats = self.seats.lock();
        let (next, taken) = match &mut *seats {
            Seats::Closed(reason) => return Err(*reason),
            Seats::Open { next, taken } => (next, taken),
        };
        let others = taken.values().filter(|seat| seat.who != who).count();
        if others >= most {
            return Err(Reason::Full);
        }
        let connection = ConnectionNo(*next);
        *next += 1;
        let (to_phone, queue) = mpsc::channel(CONNECTION_WINDOW);
        let (close, closed) = oneshot::channel();
        taken.insert(
            connection,
            Seat {
                who,
                queue: to_phone,
                close,
            },
        );
        Ok(Seated {
            room: Arc::clone(self),
            connection,
            queue,
            closed,
        })
    }

    /// Passes on what the computer sends `connection`, or closes it when that
    /// is more than it may. One already closed is ignored.
    pub(crate) fn deliver(&self, connection: ConnectionNo, message: Bytes) {
        let fits = match &*self.seats.lock() {
            Seats::Open { taken, .. } => taken
                .get(&connection)
                .is_none_or(|seat| seat.queue.try_send(message).is_ok()),
            Seats::Closed(_) => true,
        };
        if !fits {
            self.close(connection, Reason::Broke);
        }
    }

    pub(crate) fn close(&self, connection: ConnectionNo, reason: Reason) {
        self.close_where(reason, |at, _| at == connection);
    }

    pub(crate) fn close_all_of(&self, who: Who, reason: Reason) {
        self.close_where(reason, |_, seated| seated == who);
    }

    /// Closes the connections of `who` that `newer` replaces. Only older ones,
    /// so that of two admitted at once one stays.
    pub(crate) fn close_before(&self, who: Who, newer: ConnectionNo) {
        self.close_where(Reason::Replaced, |at, seated| {
            seated == who && at.0 < newer.0
        });
    }

    fn close_where(&self, reason: Reason, closes: impl Fn(ConnectionNo, Who) -> bool) {
        if let Seats::Open { taken, .. } = &mut *self.seats.lock() {
            taken
                .extract_if(|at, seat| closes(*at, seat.who))
                .for_each(|(_, seat)| seat.close(reason));
        }
    }

    /// Closes every connection, and lets no more in.
    pub(crate) fn empty(&self, reason: Reason) {
        let seats = std::mem::replace(&mut *self.seats.lock(), Seats::Closed(reason));
        if let Seats::Open { taken, .. } = seats {
            taken.into_values().for_each(|seat| seat.close(reason));
        }
    }

    pub(crate) fn leased(&self, at: Instant) {
        *self.leased.lock() = at;
    }

    /// Returns once the lease, renewed or not, has been held for `held`.
    pub(crate) async fn lease_runs_out(&self, held: Duration) {
        loop {
            let leased = *self.leased.lock();
            tokio::time::sleep_until(leased + held).await;
            if *self.leased.lock() == leased {
                return;
            }
        }
    }

    pub(crate) fn a_phone_came(&self) {
        // Only a stranger's socket is ever refused.
        let _ = self.entered.settle(true);
    }

    /// How long this room has been of no use, given whether a pass opens it.
    pub(crate) fn unused(&self, opens: bool) -> Duration {
        let mut used = self.used.lock();
        if opens || matches!(&*self.seats.lock(), Seats::Open { taken, .. } if !taken.is_empty()) {
            *used = Instant::now();
        }
        used.elapsed()
    }

    /// Ends the computer's connection, and the room with it.
    pub(crate) fn end(&self, reason: Reason) {
        self.over.send_if_modified(|over| {
            let first = over.is_none();
            over.get_or_insert(reason);
            first
        });
    }

    pub(crate) async fn over(&self) -> Reason {
        self.over
            .subscribe()
            .wait_for(Option::is_some)
            .await
            .ok()
            .and_then(|over| *over)
            .unwrap_or(Reason::Ended)
    }
}

#[derive(Default)]
pub(crate) struct Rooms(Mutex<HashMap<RoomId, Arc<Room>>>);

impl Rooms {
    /// Adds a room, ending whichever connection of the same computer is older.
    pub(crate) fn enter(&self, room: &Arc<Room>) {
        let mut rooms = self.0.lock();
        let other = rooms.get(&room.holding.room).map(Arc::clone);
        match other {
            Some(newer) if newer.holding.epoch > room.holding.epoch => room.end(Reason::Replaced),
            older => {
                rooms.insert(room.holding.room, Arc::clone(room));
                if let Some(older) = older {
                    older.end(Reason::Replaced);
                }
            }
        }
    }

    pub(crate) fn leave(&self, room: &Room) {
        let mut rooms = self.0.lock();
        if rooms
            .get(&room.holding.room)
            .is_some_and(|here| here.holding == room.holding)
        {
            rooms.remove(&room.holding.room);
        }
    }

    pub(crate) fn at(&self, holding: Holding) -> Option<Arc<Room>> {
        self.0
            .lock()
            .get(&holding.room)
            .filter(|room| room.holding == holding)
            .map(Arc::clone)
    }

    pub(crate) fn all(&self) -> Vec<Arc<Room>> {
        self.0.lock().values().map(Arc::clone).collect()
    }
}

#[cfg(test)]
mod tests {
    use uuid::Uuid;

    use super::*;
    use crate::address::Client;
    use crate::limits::Doors;

    fn room(epoch: i64) -> (Arc<Room>, mpsc::Receiver<Message>) {
        let holding = Holding {
            room: RoomId([1; 32]),
            epoch,
        };
        let client = Client::at([192, 0, 2, 1].into());
        let entered = Arc::new(Doors::new(1, 1)).enter(client).unwrap();
        Room::new(holding, entered, Instant::now())
    }

    fn phone(n: u128) -> Who {
        Who::Phone(Uuid::from_u128(n))
    }

    #[tokio::test]
    async fn a_phone_that_comes_again_takes_its_own_place() {
        let (room, _queue) = room(1);
        let mut first = room.seat(phone(1), 2).unwrap();
        let _second = room.seat(phone(2), 2).unwrap();
        assert_eq!(room.seat(phone(3), 2).err(), Some(Reason::Full));
        let mut again = room.seat(phone(1), 2).unwrap();
        assert_ne!(first.connection, again.connection);
        room.close_before(phone(1), again.connection);
        room.close_before(phone(1), first.connection);
        assert_eq!((&mut first.closed).await, Ok(Reason::Replaced));
        assert!(again.closed.try_recv().is_err(), "the newest stays");
        drop(again);
        assert!(room.seat(phone(3), 2).is_ok(), "its place was given back");
    }

    #[tokio::test]
    async fn only_the_connection_sent_too_much_is_closed() {
        let (room, _queue) = room(1);
        let mut slow = room.seat(phone(1), 8).unwrap();
        let mut other = room.seat(phone(2), 8).unwrap();
        for _ in 0..CONNECTION_WINDOW {
            room.deliver(slow.connection, Bytes::from_static(b"m"));
        }
        assert!(slow.closed.try_recv().is_err(), "a window fits");
        room.deliver(slow.connection, Bytes::from_static(b"m"));
        assert_eq!((&mut slow.closed).await, Ok(Reason::Broke));
        room.deliver(slow.connection, Bytes::from_static(b"m"));
        room.deliver(other.connection, Bytes::from_static(b"n"));
        assert_eq!(other.queue.recv().await.as_deref(), Some(b"n".as_slice()));
    }

    #[tokio::test]
    async fn an_emptied_room_lets_nobody_in() {
        let (room, _queue) = room(1);
        let mut seated = room.seat(phone(1), 8).unwrap();
        room.empty(Reason::Restarting);
        assert_eq!((&mut seated.closed).await, Ok(Reason::Restarting));
        assert_eq!(room.seat(phone(1), 8).err(), Some(Reason::Restarting));
    }

    #[tokio::test(start_paused = true)]
    async fn a_lease_runs_out_unless_it_is_renewed() {
        let (room, _queue) = room(1);
        let (started, held) = (Instant::now(), Duration::from_secs(27));
        let renewed = async {
            tokio::time::sleep(Duration::from_secs(20)).await;
            room.leased(Instant::now());
        };
        tokio::join!(room.lease_runs_out(held), renewed);
        assert_eq!(started.elapsed(), Duration::from_secs(47));
    }

    #[tokio::test(start_paused = true)]
    async fn a_room_is_of_use_while_a_phone_is_there_or_could_come() {
        let (room, _queue) = room(1);
        let minute = Duration::from_secs(60);
        tokio::time::advance(minute).await;
        assert_eq!(room.unused(false), minute);
        assert_eq!(room.unused(true), Duration::ZERO);
        let seated = room.seat(phone(1), 8).unwrap();
        tokio::time::advance(minute).await;
        assert_eq!(room.unused(false), Duration::ZERO);
        drop(seated);
        tokio::time::advance(minute).await;
        assert_eq!(room.unused(false), minute);
    }

    #[tokio::test]
    async fn the_newest_connection_of_a_computer_wins_in_any_order() {
        let rooms = Rooms::default();
        let ((older, _a), (newer, _b)) = (room(1), room(2));
        rooms.enter(&newer);
        rooms.enter(&older);
        assert_eq!(older.over().await, Reason::Replaced);
        rooms.leave(&older);
        assert!(rooms.at(newer.holding).is_some());
        assert!(rooms.at(older.holding).is_none());
        let (newest, _c) = room(3);
        rooms.enter(&newest);
        assert_eq!(newer.over().await, Reason::Replaced);
        assert_eq!(rooms.all().len(), 1);
    }
}
