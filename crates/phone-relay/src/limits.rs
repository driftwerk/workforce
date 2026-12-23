use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use tokio::time::Instant;
use workforce_phone_link::envelope::Reason;
use workforce_phone_link::RoomId;

use crate::store::Store;

/// What every message costs beside its bytes, so that a flood of tiny ones is
/// slowed too.
const MESSAGE_COST: usize = 64;
/// How many subjects over their limit a copy remembers.
const MOST_SPENT: usize = 10_000;

/// Slows a flow of messages to so many bytes a second, letting through a
/// second's worth at once.
pub(crate) struct Pace {
    bytes_per_second: u32,
    /// When all that has passed would have, at that speed.
    paid_until: Instant,
}

impl Pace {
    pub(crate) fn new(bytes_per_second: u32) -> Self {
        Self {
            bytes_per_second,
            paid_until: Instant::now(),
        }
    }

    pub(crate) async fn take(&mut self, bytes: usize) {
        let now = Instant::now();
        let cost = (bytes + MESSAGE_COST) as f64 / f64::from(self.bytes_per_second);
        self.paid_until = self.paid_until.max(now) + Duration::from_secs_f64(cost);
        let ahead = self.paid_until - now;
        tokio::time::sleep(ahead.saturating_sub(Duration::from_secs(1))).await;
    }
}

/// The sockets this copy has open, in all and from each address: each costs
/// it memory, whoever they are for.
pub(crate) struct Doors {
    most: usize,
    most_per_address: usize,
    open: Mutex<HashMap<IpAddr, usize>>,
}

/// One open socket, given back when dropped.
pub(crate) struct Entered {
    doors: Arc<Doors>,
    address: IpAddr,
}

impl Doors {
    pub(crate) fn new(most: usize, most_per_address: usize) -> Self {
        Self {
            most,
            most_per_address,
            open: Mutex::default(),
        }
    }

    pub(crate) fn enter(self: &Arc<Self>, address: IpAddr) -> Option<Entered> {
        let mut open = self.open.lock();
        let here = open.get(&address).copied().unwrap_or(0);
        let fits = here < self.most_per_address && open.values().sum::<usize>() < self.most;
        fits.then(|| {
            open.insert(address, here + 1);
            Entered {
                doors: Arc::clone(self),
                address,
            }
        })
    }
}

impl Drop for Entered {
    fn drop(&mut self) {
        let mut open = self.doors.open.lock();
        if let Some(here) = open.get_mut(&self.address) {
            *here -= 1;
            if *here == 0 {
                open.remove(&self.address);
            }
        }
    }
}

/// Whose connection attempts are counted together.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Subject {
    Address(IpAddr),
    /// A computer that proved this room is its own.
    Computer(RoomId),
    /// Phones with a pass to this room. Strangers aren't counted, or they
    /// could use up its attempts and keep its phones out.
    Phones(RoomId),
}

/// Counts connection attempts across every copy, under a keyed hash: neither
/// addresses nor rooms are written down for it.
pub(crate) struct Attempts {
    key: [u8; 32],
    /// Who is over the limit, and until when, so that a flood isn't also one
    /// of writes to Postgres.
    spent: Mutex<HashMap<[u8; 32], Instant>>,
}

impl Attempts {
    /// `key` is the same on every copy.
    pub(crate) fn new(key: [u8; 32]) -> Self {
        Self {
            key,
            spent: Mutex::default(),
        }
    }

    /// Counts an attempt of `subject`, which may make `most` a minute.
    pub(crate) async fn count(
        &self,
        store: &Store,
        subject: Subject,
        most: u32,
    ) -> Result<(), Reason> {
        let subject = self.name(subject);
        if self.is_spent(&subject) {
            return Err(Reason::TooMany);
        }
        let (attempts, left) = store.attempt(&subject).await?;
        if i64::from(attempts) <= i64::from(most) {
            return Ok(());
        }
        self.spend(subject, left);
        Err(Reason::TooMany)
    }

    fn name(&self, subject: Subject) -> [u8; 32] {
        let mut hasher = blake3::Hasher::new_keyed(&self.key);
        match subject {
            Subject::Address(IpAddr::V4(address)) => hasher.update(b"4").update(&address.octets()),
            Subject::Address(IpAddr::V6(address)) => hasher.update(b"6").update(&address.octets()),
            Subject::Computer(room) => hasher.update(b"c").update(&room.0),
            Subject::Phones(room) => hasher.update(b"p").update(&room.0),
        };
        hasher.finalize().into()
    }

    fn is_spent(&self, subject: &[u8; 32]) -> bool {
        self.spent
            .lock()
            .get(subject)
            .is_some_and(|until| Instant::now() < *until)
    }

    fn spend(&self, subject: [u8; 32], left: Duration) {
        let now = Instant::now();
        let mut spent = self.spent.lock();
        if spent.len() >= MOST_SPENT {
            spent.retain(|_, until| now < *until);
        }
        if spent.len() < MOST_SPENT {
            spent.insert(subject, now + left);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_flow_keeps_to_its_pace_after_a_second_at_once() {
        let mut pace = Pace::new(1000);
        let started = Instant::now();
        let message = 100 - MESSAGE_COST;
        for _ in 0..10 {
            pace.take(message).await;
        }
        assert_eq!(started.elapsed(), Duration::ZERO, "a second's worth");
        for _ in 0..30 {
            pace.take(message).await;
        }
        let took = started.elapsed().as_secs_f64();
        assert!((2.9..3.1).contains(&took), "{took}");
        tokio::time::sleep(Duration::from_secs(60)).await;
        let rested = Instant::now();
        for _ in 0..20 {
            pace.take(message).await;
        }
        let took = rested.elapsed().as_secs_f64();
        assert!((0.9..1.1).contains(&took), "rest isn't saved up: {took}");
    }

    #[test]
    fn sockets_are_held_to_a_number_in_all_and_from_each_address() {
        let doors = Arc::new(Doors::new(3, 2));
        let address = |last| IpAddr::from([192, 0, 2, last]);
        let first = doors.enter(address(1));
        let second = doors.enter(address(1));
        assert!(first.is_some() && second.is_some());
        assert!(doors.enter(address(1)).is_none(), "its own limit");
        let third = doors.enter(address(2));
        assert!(third.is_some());
        assert!(doors.enter(address(3)).is_none(), "the copy's limit");
        drop(first);
        assert!(doors.enter(address(3)).is_some());
        drop((second, third));
        assert!(doors.open.lock().is_empty());
    }
}
