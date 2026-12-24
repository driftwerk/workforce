//! The hub's room on the relay while it is connected: every phone's
//! connection on the one socket, and the passes that let them in.

use std::collections::{HashMap, HashSet};
use std::pin::pin;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use tokio::sync::{mpsc, watch};
use tokio::task::{JoinError, JoinSet};
use tokio::time::{interval, timeout, Instant, MissedTickBehavior};
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use workforce_desk::phone_store::Passes;
use workforce_phone_link::envelope::{text, ConnectionNo, FromComputer, Reason, ToComputer};
use workforce_phone_link::{RoomId, Who, LINK_VERSION};

use super::awake::Awake;
use super::bucket::Bucket;
use super::line::{self, FromRelay, Inbox, Line};
use super::passes::Held;
use super::wire::{Heard, Reader, Wire};
use super::{in_time, wanted, Link, Over};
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
    pub phones: Arc<DeskPhones>,
    pub keys: Arc<HubKeys>,
    pub room: RoomId,
    pub stopping: CancellationToken,
    connected: Mutex<Vec<(String, Uuid)>>,
}

/// A phone's place among its person's, until dropped.
pub(super) struct Place {
    shared: Arc<Shared>,
    of: (String, Uuid),
}

impl Shared {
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
    inboxes: HashMap<ConnectionNo, Inbox>,
    lines: JoinSet<(ConnectionNo, Reason)>,
    clearing: JoinSet<()>,
}

enum Turn {
    Heard(Result<Heard, Reason>),
    Ended(Result<(ConnectionNo, Reason), JoinError>),
    Look,
}

/// Serves the phones that come until `cancel`, or until the socket ends or
/// there is nothing left to have it for.
pub(super) async fn serve(
    link: &Link,
    keys: Arc<HubKeys>,
    wire: Wire,
    held: Vec<Who>,
    passes: watch::Receiver<Passes>,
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
    let mut room = Room {
        shared: Arc::new(Shared {
            phones: Arc::clone(&link.phones),
            keys,
            room: id,
            stopping: CancellationToken::new(),
            connected: Mutex::default(),
        }),
        out,
        held: Held::new(held),
        passes,
        opened: Bucket::new(OPENED.0, OPENED.1, Instant::now()),
        unknown: Bucket::new(UNKNOWN.0, UNKNOWN.1, Instant::now()),
        inboxes: HashMap::new(),
        lines: JoinSet::new(),
        clearing: JoinSet::new(),
    };
    let left = |over| matches!(over, Over::Stopping | Over::Unwanted);
    let over = {
        let mut writes = pin!(writer.write_all(queue));
        let over = tokio::select! {
            reason = &mut writes => Over::Closed(reason),
            over = room.listen(link, &mut reader, cancel) => over,
        };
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
                Some(ended) = self.lines.join_next() => Turn::Ended(ended),
                Ok(()) = self.passes.changed() => Turn::Look,
                _ = look.tick() => Turn::Look,
            };
            if awake.slept() {
                return Over::Slept;
            }
            let taken = match turn {
                Turn::Heard(Ok(heard)) => self.take(heard).await,
                Turn::Heard(Err(reason)) => Err(reason),
                Turn::Ended(ended) => self.ended(ended).await,
                Turn::Look => self.look().await,
            };
            if let Err(reason) = taken {
                return Over::Closed(reason);
            }
            if !wanted(&self.passes.borrow()) && self.held.none() {
                return Over::Unwanted;
            }
        }
    }

    /// Goes on until every connection has ended.
    async fn finish(&mut self, reader: &mut Reader) -> Result<(), Reason> {
        while !self.lines.is_empty() {
            tokio::select! {
                heard = reader.next() => self.take(heard?).await?,
                Some(ended) = self.lines.join_next() => self.ended(ended).await?,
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
                if let Some(inbox) = self.inboxes.remove(&connection) {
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
                Err(reason) => self.close(connection, reason).await,
            },
            Heard::Told(ToComputer::Done { who }) => {
                self.held.answered(who, Ok(()), Instant::now());
                self.look().await
            }
            Heard::Told(ToComputer::NotDone { who, reason }) => {
                self.held.answered(who, Err(reason), Instant::now());
                Ok(())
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
            .is_none_or(|inbox| inbox.leave(came));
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
        let Who::Phone(phone) = who else {
            return Err(Reason::Refused);
        };
        if self.shared.stopping.is_cancelled() {
            return Err(Reason::Unavailable);
        }
        let known = self
            .passes
            .borrow()
            .wanted
            .iter()
            .any(|(id, _)| *id == phone);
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
        let (inbox, line) = Line::new(connection, self.out.clone());
        if self.inboxes.insert(connection, inbox).is_some() {
            return Err(Reason::Broke);
        }
        let answered = line::serve(Arc::clone(&self.shared), phone, line);
        self.lines
            .spawn(async move { (connection, answered.await) });
        Ok(())
    }

    /// Closes a connection this end is done with, unless it is closed.
    async fn ended(
        &mut self,
        ended: Result<(ConnectionNo, Reason), JoinError>,
    ) -> Result<(), Reason> {
        match ended {
            Ok((connection, reason)) => {
                tracing::debug!(
                    connection = connection.0,
                    ?reason,
                    "a phone's connection ended"
                );
                match self.inboxes.remove(&connection) {
                    Some(_) => self.close(connection, reason).await,
                    None => Ok(()),
                }
            }
            Err(why) => {
                tracing::error!(error = %why, "a phone's connection failed");
                let failed: Vec<_> = self
                    .inboxes
                    .extract_if(|_, inbox| inbox.to.is_closed())
                    .map(|(connection, _)| connection)
                    .collect();
                for connection in failed {
                    self.close(connection, Reason::Unavailable).await?;
                }
                Ok(())
            }
        }
    }

    /// Asks the relay for what its passes should be, and lets go of those it
    /// has forgotten.
    async fn look(&mut self) -> Result<(), Reason> {
        let should = self.passes.borrow().clone();
        for ask in self.held.asks(&should, Instant::now()) {
            self.say(&ask).await?;
        }
        while self.clearing.try_join_next().is_some() {}
        let forgotten = self.held.forgotten(&should);
        if !forgotten.is_empty() && self.clearing.is_empty() {
            let phones = Arc::clone(&self.shared.phones);
            self.clearing.spawn(async move {
                for phone in forgotten {
                    if let Err(why) = in_time(phones.desk.store().phone_pass_forgotten(phone)).await {
                        tracing::warn!(%phone, error = %format!("{why:#}"), "a pass the relay forgot is still kept here");
                    }
                }
            });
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
