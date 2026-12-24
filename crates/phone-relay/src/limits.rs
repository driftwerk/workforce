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
/// Of those, a network gets one in this many of what it may otherwise open.
const KEPT_SHARE: u32 = 4;
const MINUTE: Duration = Duration::from_secs(60);
const HOUR: Duration = Duration::from_secs(60 * 60);
const DAY: Duration = Duration::from_secs(24 * 60 * 60);
/// How many times an hour's new computers an address may bring in a day.
const HOURS_WORTH_A_DAY: u32 = 5;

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

/// The sockets open on one of this copy's listeners, in all and from each
/// network: each costs it memory, whoever they are for.
pub(crate) struct Doors {
    most: usize,
    most_per_address: u32,
    open: Mutex<Open>,
}

#[derive(Default)]
struct Open {
    all: usize,
    from: HashMap<IpNetwork, u32>,
}

/// One open socket, counted until this is dropped.
pub(crate) struct Entered {
    doors: Arc<Doors>,
    client: Client,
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
            }
        })
    }
}

impl Entered {
    pub(crate) fn client(&self) -> &Client {
        &self.client
    }

    /// Whether the socket may stay, now that it said whose it is: of a computer
    /// that a phone has come to, or of a stranger. When only the kept ones are
    /// left, no stranger's may, and only a few from one network.
    pub(crate) fn may_stay(&self, known: bool) -> Result<(), Reason> {
        let Doors {
            most,
            most_per_address,
            open,
        } = &*self.doors;
        let open = open.lock();
        let roomy = open.all <= most - most / KEPT;
        let few = || {
            self.client
                .limits((most_per_address / KEPT_SHARE).max(1))
                .all(|(network, most)| open.from.get(&network).is_none_or(|here| *here <= most))
        };
        (roomy || (known && few()))
            .then_some(())
            .ok_or(Reason::Unavailable)
    }
}

impl Drop for Entered {
    fn drop(&mut self) {
        let mut open = self.doors.open.lock();
        open.all -= 1;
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
    /// Computers never seen before, an hour.
    NewRooms(IpNetwork),
    /// Computers never seen before, a day.
    NewRoomsToday(IpNetwork),
    /// A computer that proved this room is its own.
    Computer(RoomId),
    /// One phone that has a pass to this room. Those that name it without its
    /// pass aren't counted, or they could keep it out.
    Phone(RoomId, Who),
    /// All the phones with a pass to this room.
    Phones(RoomId),
}

impl Subject {
    /// Of a computer never seen before, when `most` such are let in an hour.
    pub(crate) fn new_room(network: IpNetwork, most: u32) -> [(Self, u32); 2] {
        [
            (Self::NewRooms(network), most),
            (
                Self::NewRoomsToday(network),
                most.saturating_mul(HOURS_WORTH_A_DAY),
            ),
        ]
    }

    fn window(&self) -> Duration {
        match self {
            Self::NewRooms(_) => HOUR,
            Self::NewRoomsToday(_) => DAY,
            _ => MINUTE,
        }
    }

    fn hash(&self, key: &[u8; 32]) -> [u8; 32] {
        let mut hasher = blake3::Hasher::new_keyed(key);
        match self {
            Self::Network(network) => hasher.update(b"n").update(network.to_string().as_bytes()),
            Self::NewRooms(network) => hasher.update(b"r").update(network.to_string().as_bytes()),
            Self::NewRoomsToday(network) => {
                hasher.update(b"d").update(network.to_string().as_bytes())
            }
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
        let started = Instant::now();
        for _ in 0..100 {
            pace.take(0).await;
        }
        assert!(started.elapsed() > Duration::from_secs(5), "none is free");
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
        assert_eq!(entered.len() + site.len(), 16, "a /48 has eight times");
        assert!(doors.enter(client("2001:db8:1::1")).is_some());
    }

    #[test]
    fn strangers_leave_sockets_for_the_computers_that_phones_come_to() {
        let doors = Arc::new(Doors::new(10, 100));
        let enter = || doors.enter(client("192.0.2.1")).unwrap();
        let mut entered: Vec<_> = (0..8).map(|_| enter()).collect();
        assert!(entered
            .iter()
            .all(|entered| entered.may_stay(false).is_ok()));
        entered.push(enter());
        assert_eq!(entered[8].may_stay(false), Err(Reason::Unavailable));
        assert_eq!(entered[8].may_stay(true), Ok(()));
        entered.pop();
        assert_eq!(entered[0].may_stay(false), Ok(()));
    }

    #[test]
    fn new_computers_are_counted_by_the_hour_and_by_the_day() {
        let network = "192.0.2.1/32".parse().unwrap();
        let [(hour, an_hour), (day, a_day)] = Subject::new_room(network, 100);
        assert_eq!((an_hour, a_day), (100, 500));
        assert_eq!(hour.window(), Duration::from_secs(3600));
        assert_eq!(day.window(), Duration::from_secs(86400));
        assert_ne!(
            hour.hash(&[1; 32]),
            day.hash(&[1; 32]),
            "the day's last hour ends when the day does"
        );
    }

    #[test]
    fn one_network_gets_few_of_the_sockets_that_are_kept() {
        let doors = Arc::new(Doors::new(100, 16));
        let enter = |last: u8| doors.enter(client(&format!("192.0.2.{last}"))).unwrap();
        let _busy: Vec<_> = (0..80).map(|n| enter(100 + n)).collect();
        let hoards: Vec<_> = (0..5).map(|_| enter(1)).collect();
        assert_eq!(hoards[0].may_stay(true), Err(Reason::Unavailable));
        assert_eq!(enter(2).may_stay(true), Ok(()));
        drop(hoards);
        let few: Vec<_> = (0..4).map(|_| enter(1)).collect();
        assert!(few.iter().all(|entered| entered.may_stay(true).is_ok()));
    }

    #[tokio::test(start_paused = true)]
    async fn only_so_many_are_kept_as_over_the_limit() {
        let attempts = Attempts::new([1; 32]);
        let flood = |of: u8| {
            let subject = move |n: usize| [[of; 24].as_slice(), &n.to_be_bytes()].concat();
            let subjects = (0..=MOST_SPENT).map(subject);
            attempts.spend(subjects.map(|n| (n.try_into().unwrap(), MINUTE)).collect());
        };
        flood(1);
        assert_eq!(attempts.spent.lock().len(), MOST_SPENT);
        tokio::time::advance(MINUTE).await;
        flood(2);
        let spent = attempts.spent.lock();
        assert_eq!(spent.len(), MOST_SPENT);
        assert!(spent.keys().all(|subject| subject[0] == 2));
    }

    #[tokio::test(start_paused = true)]
    async fn something_repeated_is_said_once_a_minute() {
        let seldom = Seldom::default();
        assert!(seldom.now() && !seldom.now());
        tokio::time::advance(MINUTE).await;
        assert!(seldom.now() && !seldom.now());
    }
}
