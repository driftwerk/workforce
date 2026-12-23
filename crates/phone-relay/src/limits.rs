use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use ipnetwork::IpNetwork;
use parking_lot::Mutex;
use tokio::time::Instant;
use workforce_phone_link::envelope::Reason;
use workforce_phone_link::{RoomId, Who};

use crate::address::Client;
use crate::store::Store;

/// What every message costs beside its bytes, so that a flood of tiny ones is
/// slowed too.
const MESSAGE_COST: usize = 64;
/// How many subjects over their limit a copy remembers.
const MOST_SPENT: usize = 10_000;
/// One in this many sockets is kept for computers that phones have come to,
/// and those phones.
const KEPT: usize = 5;
const MINUTE: Duration = Duration::from_secs(60);
const DAY: Duration = Duration::from_secs(24 * 60 * 60);

/// Adds `cost` to what is paid for until `paid`, and says how long to wait
/// first when `at_once` of it may run ahead.
fn pay(paid: &mut Instant, cost: Duration, at_once: Duration) -> Duration {
    let now = Instant::now();
    *paid = (*paid).max(now) + cost;
    (*paid - now).saturating_sub(at_once)
}

/// Slows a flow of messages to so many bytes a second, letting through a
/// second's worth at once.
pub(crate) struct Pace {
    bytes_per_second: u32,
    paid: Instant,
}

impl Pace {
    pub(crate) fn new(bytes_per_second: u32) -> Self {
        Self {
            bytes_per_second,
            paid: Instant::now(),
        }
    }

    pub(crate) async fn take(&mut self, bytes: usize) {
        let cost = (bytes + MESSAGE_COST) as f64 / f64::from(self.bytes_per_second);
        let cost = Duration::from_secs_f64(cost);
        tokio::time::sleep(pay(&mut self.paid, cost, Duration::from_secs(1))).await;
    }
}

/// Slows what each computer asks of Postgres to one thing a second, after
/// `at_once` of them. It outlasts the computer's connection, or connecting
/// again would be the way around it.
pub(crate) struct Asks {
    at_once: Duration,
    paid: Mutex<HashMap<RoomId, Instant>>,
}

impl Asks {
    pub(crate) fn new(at_once: u32) -> Self {
        Self {
            at_once: Duration::from_secs(at_once.into()),
            paid: Mutex::default(),
        }
    }

    pub(crate) async fn take(&self, room: RoomId) {
        let wait = pay(
            self.paid.lock().entry(room).or_insert_with(Instant::now),
            Duration::from_secs(1),
            self.at_once,
        );
        tokio::time::sleep(wait).await;
    }

    pub(crate) fn forget_the_rested(&self) {
        let now = Instant::now();
        self.paid.lock().retain(|_, paid| now < *paid);
    }
}

/// Lets something be said once a minute at most.
#[derive(Default)]
pub(crate) struct Seldom(Mutex<Option<Instant>>);

impl Seldom {
    pub(crate) fn now(&self) -> bool {
        let mut last = self.0.lock();
        let due = last.is_none_or(|last| last.elapsed() >= MINUTE);
        if due {
            *last = Some(Instant::now());
        }
        due
    }
}

/// The sockets this copy has open, in all and from each network: each costs
/// it memory, whoever they are for.
pub(crate) struct Doors {
    most: usize,
    most_per_address: u32,
    open: Mutex<Open>,
}

#[derive(Default)]
struct Open {
    all: usize,
    strangers: usize,
    from: HashMap<IpNetwork, u32>,
}

pub(crate) struct Entered {
    doors: Arc<Doors>,
    client: Client,
    standing: Mutex<Standing>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Standing {
    /// It hasn't said whose it is, and has little time to.
    Arriving,
    /// Of a computer that no phone has come to.
    Stranger,
    Known,
}

impl Doors {
    pub(crate) fn new(most: usize, most_per_address: u32) -> Self {
        Self {
            most,
            most_per_address,
            open: Mutex::default(),
        }
    }

    pub(crate) fn enter(self: &Arc<Self>, client: Client) -> Option<Entered> {
        let mut open = self.open.lock();
        let fits = open.all < self.most
            && client
                .limits(self.most_per_address)
                .all(|(network, most)| open.from.get(&network).is_none_or(|here| *here < most));
        fits.then(|| {
            open.all += 1;
            for (network, _) in client.limits(0) {
                *open.from.entry(network).or_default() += 1;
            }
            Entered {
                doors: Arc::clone(self),
                client,
                standing: Mutex::new(Standing::Arriving),
            }
        })
    }
}

impl Entered {
    pub(crate) fn client(&self) -> &Client {
        &self.client
    }

    /// Says whose socket it is, now or once that changes. A stranger's is
    /// refused when only the kept ones are left.
    pub(crate) fn settle(&self, known: bool) -> Result<(), Reason> {
        let mut standing = self.standing.lock();
        let mut open = self.doors.open.lock();
        match (*standing, known) {
            (Standing::Known, _) | (Standing::Stranger, false) => {}
            (Standing::Arriving, false) => {
                if open.strangers >= self.doors.most - self.doors.most / KEPT {
                    return Err(Reason::Unavailable);
                }
                open.strangers += 1;
                *standing = Standing::Stranger;
            }
            (Standing::Arriving, true) => *standing = Standing::Known,
            (Standing::Stranger, true) => {
                open.strangers -= 1;
                *standing = Standing::Known;
            }
        }
        Ok(())
    }
}

impl Drop for Entered {
    fn drop(&mut self) {
        let mut open = self.doors.open.lock();
        open.all -= 1;
        if *self.standing.get_mut() == Standing::Stranger {
            open.strangers -= 1;
        }
        for (network, _) in self.client.limits(0) {
            if let Some(here) = open.from.get_mut(&network) {
                *here -= 1;
                if *here == 0 {
                    open.from.remove(&network);
                }
            }
        }
    }
}

/// What is counted together, and until the end of what.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Subject {
    Network(IpNetwork),
    /// Computers never seen before, a day.
    NewRooms(IpNetwork),
    /// A computer that proved this room is its own.
    Computer(RoomId),
    /// One phone that has a pass to this room. Those that name it without its
    /// pass aren't counted, or they could keep it out.
    Phone(RoomId, Who),
    /// All the phones with a pass to this room.
    Phones(RoomId),
}

impl Subject {
    fn window(&self) -> Duration {
        match self {
            Self::NewRooms(_) => DAY,
            _ => MINUTE,
        }
    }

    fn hash(&self, key: &[u8; 32]) -> [u8; 32] {
        let mut hasher = blake3::Hasher::new_keyed(key);
        match self {
            Self::Network(network) => hasher.update(b"n").update(network.to_string().as_bytes()),
            Self::NewRooms(network) => hasher.update(b"r").update(network.to_string().as_bytes()),
            Self::Computer(room) => hasher.update(b"c").update(&room.0),
            Self::Phones(room) => hasher.update(b"p").update(&room.0),
            Self::Phone(room, Who::Phone(id)) => {
                hasher.update(b"i").update(&room.0).update(id.as_bytes())
            }
            Self::Phone(room, Who::Offer(id)) => {
                hasher.update(b"o").update(&room.0).update(id.as_bytes())
            }
        };
        hasher.finalize().into()
    }
}

/// Counts attempts across every copy, under a keyed hash: neither addresses
/// nor rooms are written down for it.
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

    /// Counts one attempt of each subject, against the most it may make.
    pub(crate) async fn count(
        &self,
        store: &Store,
        subjects: impl IntoIterator<Item = (Subject, u32)>,
    ) -> Result<(), Reason> {
        let counted: Vec<_> = subjects
            .into_iter()
            .map(|(subject, most)| (subject.hash(&self.key), subject.window(), most))
            .collect();
        if counted.iter().any(|(subject, ..)| self.is_spent(subject)) {
            return Err(Reason::TooMany);
        }
        let windows: Vec<_> = counted
            .iter()
            .map(|(subject, window, _)| (*subject, *window))
            .collect();
        let tried = store.attempt(&windows).await?;
        let over: Vec<_> = counted
            .iter()
            .filter_map(|(subject, _, most)| {
                let (attempts, left) = tried.get(subject)?;
                (i64::from(*attempts) > i64::from(*most)).then_some((*subject, *left))
            })
            .collect();
        if over.is_empty() {
            return Ok(());
        }
        self.spend(over);
        Err(Reason::TooMany)
    }

    fn is_spent(&self, subject: &[u8; 32]) -> bool {
        self.spent
            .lock()
            .get(subject)
            .is_some_and(|until| Instant::now() < *until)
    }

    fn spend(&self, over: Vec<([u8; 32], Duration)>) {
        let now = Instant::now();
        let mut spent = self.spent.lock();
        for (subject, left) in over {
            if spent.len() >= MOST_SPENT {
                spent.retain(|_, until| now < *until);
            }
            if spent.len() < MOST_SPENT {
                spent.insert(subject, now + left);
            }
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

    #[tokio::test(start_paused = true)]
    async fn a_computer_asks_eighty_things_at_once_and_then_one_a_second() {
        let asks = Asks::new(80);
        let (room, other) = (RoomId([1; 32]), RoomId([2; 32]));
        let started = Instant::now();
        for _ in 0..80 {
            asks.take(room).await;
        }
        assert_eq!(started.elapsed(), Duration::ZERO);
        for _ in 0..5 {
            asks.take(room).await;
        }
        assert_eq!(started.elapsed().as_secs_f64().round(), 5.0);
        asks.take(other).await;
        assert_eq!(started.elapsed().as_secs_f64().round(), 5.0, "its own");
        asks.forget_the_rested();
        assert_eq!(asks.paid.lock().len(), 2, "both still owe");
        tokio::time::sleep(Duration::from_secs(90)).await;
        asks.forget_the_rested();
        assert!(asks.paid.lock().is_empty());
    }

    fn client(address: &str) -> Client {
        Client::at(address.parse().unwrap())
    }

    #[test]
    fn sockets_are_held_to_a_number_in_all_and_from_each_address() {
        let doors = Arc::new(Doors::new(3, 2));
        let enter = |last| doors.enter(client(&format!("192.0.2.{last}")));
        let (first, second) = (enter(1), enter(1));
        assert!(first.is_some() && second.is_some());
        assert!(enter(1).is_none(), "its own limit");
        let third = enter(2);
        assert!(third.is_some());
        assert!(enter(3).is_none(), "the copy's limit");
        drop(first);
        assert!(enter(3).is_some());
        drop((second, third));
        assert!(doors.open.lock().from.is_empty());
        assert_eq!(doors.open.lock().all, 0);
    }

    #[test]
    fn one_home_cant_use_every_socket_through_its_many_networks() {
        let doors = Arc::new(Doors::new(1000, 2));
        let entered: Vec<_> = (0..40)
            .filter_map(|n| doors.enter(client(&format!("2001:db8:0:{n:x}::1"))))
            .collect();
        assert_eq!(entered.len(), 8, "a /56 has four times a /64's");
        let site: Vec<_> = (1..40)
            .filter_map(|n| doors.enter(client(&format!("2001:db8:0:{n:x}00::1"))))
            .collect();
        assert_eq!(entered.len() + site.len(), 32, "a /48 has sixteen times");
        assert!(doors.enter(client("2001:db8:1::1")).is_some());
    }

    #[test]
    fn strangers_leave_sockets_for_the_computers_that_phones_come_to() {
        let doors = Arc::new(Doors::new(10, 100));
        let enter = || doors.enter(client("192.0.2.1")).unwrap();
        let mut strangers: Vec<_> = (0..8).map(|_| enter()).collect();
        assert!(strangers
            .iter()
            .all(|stranger| stranger.settle(false).is_ok()));
        assert_eq!(enter().settle(false), Err(Reason::Unavailable));
        let known = enter();
        assert_eq!(known.settle(true), Ok(()));
        assert_eq!(strangers[0].settle(true), Ok(()), "a phone came to it");
        let late = enter();
        assert_eq!(late.settle(false), Ok(()));
        strangers.clear();
        drop((known, late));
        assert_eq!(doors.open.lock().strangers, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn something_repeated_is_said_once_a_minute() {
        let seldom = Seldom::default();
        assert!(seldom.now() && !seldom.now());
        tokio::time::advance(MINUTE).await;
        assert!(seldom.now() && !seldom.now());
    }
}
