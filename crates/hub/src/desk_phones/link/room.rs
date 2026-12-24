//! The hub's room on the relay while it is connected: every phone's
//! connection on the one socket, and the passes that let them in.

use std::collections::{HashMap, HashSet};
use std::panic::AssertUnwindSafe;
use std::pin::pin;
use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt as _;
use parking_lot::Mutex;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;
use tokio::time::{interval, timeout, Instant, MissedTickBehavior};
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use workforce_desk::phone_store::{Left, Passes};
use workforce_phone_link::envelope::{text, ConnectionNo, FromComputer, Reason, ToComputer};
use workforce_phone_link::{RoomId, Who, LINK_VERSION};

use super::awake::Awake;
use super::bucket::Bucket;
use super::line::{self, FromRelay, Inbox, Line};
use super::passes::{Held, Keep};
use super::wire::{Heard, Reader, Wire};
use super::{in_time, named, wanted, Link, Over};
use crate::desk_phones::keys::HubKeys;
use crate::desk_phones::DeskPhones;

/// How many connections there are at once, as many as the relay lets in:
/// kept here too, so that what they take doesn't depend on it.
const CONNECTIONS: usize = 16;
/// How many phones of one person are connected at once: the relay's few
/// places are everyone's on the hub.
const PHONES_EACH: usize = 4;
const QUEUE: usize = 64;
/// Connections of the hub's phones that may begin at once, and then a second,
/// and those of ids it doesn't know: each takes a look in Postgres.
const OPENED: (u32, u32) = (64, 4);
const UNKNOWN: (u32, u32) = (8, 1);
/// How long what was asked may take to be answered once the hub stops.
const FINISH_WITHIN: Duration = Duration::from_secs(4);
const FLUSH_WITHIN: Duration = Duration::from_secs(2);

/// What every connection of the room is answered with.
pub(super) struct Shared {
    /// This copy of the hub, as it holds the connection.
    pub copy: Uuid,
    pub phones: Arc<DeskPhones>,
    pub keys: Arc<HubKeys>,
    pub room: RoomId,
    /// How often what other copies of the hub changed is read.
    pub look_every: Duration,
    /// Whose passes the relay has.
    pub held: watch::Sender<HashSet<Who>>,
    pub stopping: CancellationToken,
    connected: Mutex<Vec<(String, Uuid)>>,
}

/// A phone's place among its person's, until dropped.
pub(super) struct Place {
    shared: Arc<Shared>,
    of: (String, Uuid),
}

impl Shared {
    /// Keeps what the relay answered, and ends what the connections of `left`
    /// left under way: of those, the ones that are done with. What fails is
    /// tried again at the next look.
    async fn keep(&self, answers: Vec<Keep>, left: Vec<Left>) -> Vec<Left> {
        let store = self.phones.desk.store();
        for answer in answers {
            let kept = match answer {
                Keep::Forgotten(phone) => in_time(store.phone_pass_forgotten(phone)).await,
                Keep::Ready(offer) => {
                    in_time(store.phone_offer_relayed(self.copy, offer, None)).await
                }
                Keep::Refused(offer, reason) => {
                    let reason = named(reason);
                    in_time(store.phone_offer_relayed(self.copy, offer, Some(&reason))).await
                }
            };
            if let Err(why) = kept {
                tracing::warn!(error = %format!("{why:#}"), "what the relay answered isn't kept yet");
            }
        }
        let mut done = Vec::new();
        for left in left {
            match in_time(store.phone_pairings_left(self.copy, Some(&left))).await {
                Ok(()) => done.push(left),
                Err(why) => {
                    tracing::warn!(error = %format!("{why:#}"), "what a phone being paired left isn't ended yet");
                }
            }
        }
        done
    }

    /// None when as many of `person`'s other phones are connected as may be.
    pub(super) fn place(self: &Arc<Self>, person: String, phone: Uuid) -> Option<Place> {
        let mut connected = self.connected.lock();
        let others: HashSet<Uuid> = connected
            .iter()
            .filter(|(whose, id)| *whose == person && *id != phone)
            .map(|(_, id)| *id)
            .collect();
        (others.len() < PHONES_EACH).then(|| {
            let of = (person, phone);
            connected.push(of.clone());
            Place {
                shared: Arc::clone(self),
                of,
            }
        })
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let mut connected = self.shared.connected.lock();
        if let Some(at) = connected.iter().position(|of| *of == self.of) {
            connected.swap_remove(at);
        }
    }
}

struct Room {
    shared: Arc<Shared>,
    out: mpsc::Sender<Message>,
    held: Held,
    passes: watch::Receiver<Passes>,
    opened: Bucket,
    unknown: Bucket,
    inboxes: HashMap<ConnectionNo, (Who, Inbox)>,
    lines: JoinSet<Done>,
    /// What connections that ended left of offers, until that is ended too.
    left: Vec<Left>,
    keeping: JoinSet<Vec<Left>>,
}

/// A connection this end is done with.
struct Done {
    connection: ConnectionNo,
    who: Who,
    /// As [`Line::claimed`] and [`Line::sent`].
    claimed: bool,
    sent: bool,
    reason: Reason,
}

enum Turn {
    Heard(Result<Heard, Reason>),
    Ended(Done),
    Look,
}

/// Serves the phones that come until `cancel`, or until the socket ends or
/// there is nothing left to have it for. What the relay took meanwhile is
/// added to `tried`.
#[allow(clippy::too_many_arguments)]
pub(super) async fn serve(
    link: &Link,
    copy: Uuid,
    keys: Arc<HubKeys>,
    wire: Wire,
    held: Vec<Who>,
    passes: watch::Receiver<Passes>,
    tried: &mut Passes,
    cancel: &CancellationToken,
) -> Over {
    let Ok(id) = keys.room() else {
        return Over::NoKeys;
    };
    let Wire {
        mut reader,
        mut writer,
    } = wire;
    let (out, queue) = mpsc::channel(QUEUE);
    let held = Held::new(held);
    let mut room = Room {
        shared: Arc::new(Shared {
            copy,
            phones: Arc::clone(&link.phones),
            keys,
            room: id,
            look_every: link.timing.look_every,
            held: watch::Sender::new(held.passes()),
            stopping: CancellationToken::new(),
            connected: Mutex::default(),
        }),
        out,
        held,
        passes,
        opened: Bucket::new(OPENED.0, OPENED.1, Instant::now()),
        unknown: Bucket::new(UNKNOWN.0, UNKNOWN.1, Instant::now()),
        inboxes: HashMap::new(),
        lines: JoinSet::new(),
        left: Vec::new(),
        keeping: JoinSet::new(),
    };
    let left = |over| matches!(over, Over::Stopping | Over::Unwanted);
    let over = {
        let mut writes = pin!(writer.write_all(queue));
        let over = tokio::select! {
            reason = &mut writes => Over::Closed(reason),
            over = room.listen(link, &mut reader, cancel) => over,
        };
        room.held.settled(&room.passes.borrow(), tried);
        drop(room);
        if left(over) {
            let _ = timeout(FLUSH_WITHIN, writes).await;
        }
        over
    };
    if left(over) {
        writer.farewell().await;
    }
    over
}

impl Room {
    async fn listen(
        &mut self,
        link: &Link,
        reader: &mut Reader,
        cancel: &CancellationToken,
    ) -> Over {
        tokio::select! {
            over = self.go_on(link, reader) => return over,
            () = cancel.cancelled() => {}
        }
        self.shared.stopping.cancel();
        let _ = timeout(FINISH_WITHIN, self.finish(reader)).await;
        Over::Stopping
    }

    async fn go_on(&mut self, link: &Link, reader: &mut Reader) -> Over {
        let mut awake = Awake::new(link.wall);
        let mut look = interval(link.timing.look_every);
        look.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            let turn = tokio::select! {
                heard = reader.next() => Turn::Heard(heard),
                Some(Ok(done)) = self.lines.join_next() => Turn::Ended(done),
                Ok(()) = self.passes.changed() => Turn::Look,
                _ = look.tick() => Turn::Look,
            };
            if awake.slept() {
                return Over::Slept;
            }
            let taken = match turn {
                Turn::Heard(Ok(heard)) => self.take(heard).await,
                Turn::Heard(Err(reason)) => Err(reason),
                Turn::Ended(done) => self.ended(done).await,
                Turn::Look => self.look().await,
            };
            if let Err(reason) = taken {
                return Over::Closed(reason);
            }
            if !wanted(&self.passes.borrow()) && self.held.none() && self.done() {
                return Over::Unwanted;
            }
        }
    }

    /// Whether nothing is under way for a phone.
    fn done(&self) -> bool {
        self.lines.is_empty() && self.left.is_empty()
    }

    /// Goes on until every connection has ended.
    async fn finish(&mut self, reader: &mut Reader) -> Result<(), Reason> {
        while !self.lines.is_empty() {
            tokio::select! {
                heard = reader.next() => self.take(heard?).await?,
                Some(Ok(done)) = self.lines.join_next() => self.ended(done).await?,
            }
        }
        Ok(())
    }

    async fn take(&mut self, heard: Heard) -> Result<(), Reason> {
        match heard {
            Heard::From(connection, message) => {
                self.pass(connection, FromRelay::Message(message)).await
            }
            Heard::Told(ToComputer::Sent {
                connection,
                messages,
            }) => self.pass(connection, FromRelay::Sent(messages)).await,
            Heard::Told(ToComputer::Closed { connection, reason }) => {
                if let Some((_, inbox)) = self.inboxes.remove(&connection) {
                    inbox.leave(FromRelay::Closed(reason));
                }
                Ok(())
            }
            Heard::Told(ToComputer::Opened {
                connection,
                who,
                version,
            }) => match self.open(connection, who, version) {
                Ok(()) => Ok(()),
                Err(reason) => {
                    self.leave(who, reason, false, false);
                    self.close(connection, reason).await?;
                    self.look().await
                }
            },
            Heard::Told(ToComputer::Done { who }) => {
                self.held.answered(who, Ok(()), Instant::now());
                self.shared.held.send_replace(self.held.passes());
                self.look().await
            }
            Heard::Told(ToComputer::NotDone { who, reason }) => {
                self.held.answered(who, Err(reason), Instant::now());
                self.look().await
            }
            Heard::Told(ToComputer::Unknown) => Ok(()),
            Heard::Told(ToComputer::Challenge { .. } | ToComputer::Ready { .. }) => {
                Err(Reason::Broke)
            }
        }
    }

    /// Hands a connection what came for it. One closed already is ignored.
    async fn pass(&mut self, connection: ConnectionNo, came: FromRelay) -> Result<(), Reason> {
        let taken = self
            .inboxes
            .get(&connection)
            .is_none_or(|(_, inbox)| inbox.leave(came));
        if taken {
            return Ok(());
        }
        self.inboxes.remove(&connection);
        self.close(connection, Reason::TooSlow).await
    }

    fn open(&mut self, connection: ConnectionNo, who: Who, version: u8) -> Result<(), Reason> {
        match version.cmp(&LINK_VERSION) {
            std::cmp::Ordering::Less => return Err(Reason::UpdatePhone),
            std::cmp::Ordering::Greater => return Err(Reason::UpdateComputer),
            std::cmp::Ordering::Equal => {}
        }
        if self.shared.stopping.is_cancelled() {
            return Err(Reason::Unavailable);
        }
        let known = {
            let passes = self.passes.borrow();
            match who {
                Who::Phone(phone) => passes.wanted.iter().any(|(id, _)| *id == phone),
                Who::Offer(offer) => passes.offers.iter().any(|open| open.id == offer),
            }
        };
        let bucket = match known {
            true => &mut self.opened,
            false => &mut self.unknown,
        };
        if !bucket.one_more(Instant::now()) {
            return Err(Reason::TooMany);
        }
        if self.lines.len() >= CONNECTIONS {
            return Err(Reason::Full);
        }
        let (inbox, mut line) = Line::new(connection, self.out.clone());
        if self.inboxes.insert(connection, (who, inbox)).is_some() {
            return Err(Reason::Broke);
        }
        let shared = Arc::clone(&self.shared);
        self.lines.spawn(async move {
            let served = AssertUnwindSafe(line::serve(&shared, who, &mut line));
            let reason = served.catch_unwind().await.unwrap_or_else(|_| {
                tracing::error!("a phone's connection failed");
                Reason::Unavailable
            });
            Done {
                connection,
                who,
                claimed: line.claimed,
                sent: line.sent,
                reason,
            }
        });
        Ok(())
    }

    /// Closes a connection this end is done with, unless it is closed.
    async fn ended(&mut self, done: Done) -> Result<(), Reason> {
        let Done {
            connection,
            who,
            claimed,
            sent,
            reason,
        } = done;
        tracing::debug!(
            connection = connection.0,
            ?reason,
            "a phone's connection ended"
        );
        if self.inboxes.remove(&connection).is_some() {
            self.close(connection, reason).await?;
        }
        self.leave(who, reason, claimed, sent);
        self.look().await
    }

    /// Notes what a connection of `who` that ended for `reason` leaves: its
    /// pairing if it `claimed` its offer, and else an offer no phone can come
    /// by any more, as the relay lets one in by it once.
    fn leave(&mut self, who: Who, reason: Reason, claimed: bool, sent: bool) {
        let Who::Offer(offer) = who else {
            return;
        };
        let open = || {
            let passes = self.passes.borrow();
            passes.offers.iter().any(|open| open.id == offer)
        };
        if claimed || open() {
            let reason = named(reason);
            let left = Left {
                offer,
                claimed,
                sent,
                reason,
            };
            if !self.left.contains(&left) {
                self.left.push(left);
            }
        }
    }

    /// Asks the relay for what its passes should be, and keeps what it
    /// answered and what connections that ended have left.
    async fn look(&mut self) -> Result<(), Reason> {
        let should = self.passes.borrow().clone();
        for ask in self.held.asks(&should, Instant::now()) {
            self.say(&ask).await?;
        }
        while let Some(done) = self.keeping.try_join_next() {
            let ended = done.unwrap_or_default();
            self.left.retain(|left| !ended.contains(left));
        }
        let keep = self.held.to_keep(&should);
        if self.keeping.is_empty() && !(keep.is_empty() && self.left.is_empty()) {
            let (shared, left) = (Arc::clone(&self.shared), self.left.clone());
            self.keeping
                .spawn(async move { shared.keep(keep, left).await });
        }
        Ok(())
    }

    async fn close(&self, connection: ConnectionNo, reason: Reason) -> Result<(), Reason> {
        self.say(&FromComputer::Close { connection, reason }).await
    }

    async fn say(&self, message: &FromComputer) -> Result<(), Reason> {
        self.out
            .send(Message::text(text(message)?))
            .await
            .map_err(|_| Reason::Lost)
    }
}
