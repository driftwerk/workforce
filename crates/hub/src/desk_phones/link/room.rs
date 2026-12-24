//! The hub's room on the relay while it is connected: every phone's
//! connection on the one socket, and the passes that let them in.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use parking_lot::Mutex;
use tokio::sync::{mpsc, watch};
use tokio::task::{JoinError, JoinSet};
use tokio::time::{interval, Instant, MissedTickBehavior};
use tokio_tungstenite::tungstenite::Message;
use uuid::Uuid;
use workforce_desk::phone_store::Passes;
use workforce_phone_link::envelope::{ConnectionNo, FromComputer, Reason, ToComputer};
use workforce_phone_link::{RoomId, Who, LINK_VERSION};

use super::awake::Awake;
use super::line::{self, FromRelay, Line};
use super::passes::Held;
use super::wire::{closing, text, Heard, Reader, Wire};
use super::{Link, Over};
use crate::desk_phones::keys::HubKeys;
use crate::desk_phones::DeskPhones;

/// How many connections there are at once, as many as the relay lets in:
/// kept here too, so that what they take doesn't depend on it.
const CONNECTIONS: usize = 16;
/// How many phones of one person are connected at once: the relay's few
/// places are everyone's on the hub.
const PHONES_EACH: usize = 4;
/// Messages waiting for the socket, of all connections together.
const QUEUE: usize = 64;
/// Messages waiting for one connection. It reads as they come: one that
/// doesn't is closed.
const INBOX: usize = 256;

/// What every connection of the room is answered with.
pub(super) struct Shared {
    pub phones: Arc<DeskPhones>,
    pub keys: Arc<HubKeys>,
    pub room: RoomId,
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
    inboxes: HashMap<ConnectionNo, mpsc::Sender<FromRelay>>,
    lines: JoinSet<(ConnectionNo, Reason)>,
    clearing: JoinSet<()>,
}

enum Turn {
    Heard(Result<Heard, Reason>),
    Ended(Result<(ConnectionNo, Reason), JoinError>),
    Look,
}

/// Serves the phones that come until `stop`, or until the socket ends.
pub(super) async fn serve(
    link: &Link,
    keys: Arc<HubKeys>,
    wire: Wire,
    held: Vec<Who>,
    passes: watch::Receiver<Passes>,
    stop: Pin<&mut impl Future<Output = Over>>,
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
            connected: Mutex::default(),
        }),
        out,
        held: Held::new(held),
        inboxes: HashMap::new(),
        lines: JoinSet::new(),
        clearing: JoinSet::new(),
    };
    let over = tokio::select! {
        over = stop => over,
        reason = writer.write_all(queue) => Over::Closed(reason),
        over = room.listen(link, &mut reader, passes) => over,
    };
    drop(room);
    if matches!(over, Over::Elsewhere | Over::Stopping) {
        writer.farewell().await;
    }
    over
}

impl Room {
    async fn listen(
        &mut self,
        link: &Link,
        reader: &mut Reader,
        mut passes: watch::Receiver<Passes>,
    ) -> Over {
        let mut awake = Awake::new(link.wall);
        let mut look = interval(link.timing.look_every);
        look.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            let turn = tokio::select! {
                heard = reader.next() => Turn::Heard(heard),
                Some(ended) = self.lines.join_next() => Turn::Ended(ended),
                Ok(()) = passes.changed() => Turn::Look,
                _ = look.tick() => Turn::Look,
            };
            if awake.slept() {
                return Over::Slept;
            }
            let taken = match turn {
                Turn::Heard(Ok(heard)) => self.take(heard, &passes).await,
                Turn::Heard(Err(reason)) => Err(reason),
                Turn::Ended(ended) => self.ended(ended).await,
                Turn::Look => self.look(&passes).await,
            };
            if let Err(reason) = taken {
                return Over::Closed(reason);
            }
        }
    }

    async fn take(&mut self, heard: Heard, passes: &watch::Receiver<Passes>) -> Result<(), Reason> {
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
                    let _ = inbox.try_send(FromRelay::Closed(reason));
                }
                Ok(())
            }
            Heard::Told(ToComputer::Opened {
                connection,
                who,
                version,
            }) => match self.open(connection, who, version) {
                Ok(()) => Ok(()),
                Err(reason) => self.say(&closing(connection, reason)).await,
            },
            Heard::Told(ToComputer::Done { who }) => {
                self.held.answered(who, Ok(()), Instant::now());
                self.look(passes).await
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
        let full = self.inboxes.get(&connection).is_some_and(|inbox| {
            matches!(
                inbox.try_send(came),
                Err(mpsc::error::TrySendError::Full(_))
            )
        });
        if !full {
            return Ok(());
        }
        self.inboxes.remove(&connection);
        self.say(&closing(connection, Reason::TooSlow)).await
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
        if self.lines.len() >= CONNECTIONS {
            return Err(Reason::Full);
        }
        let (inbox, comes) = mpsc::channel(INBOX);
        if self.inboxes.insert(connection, inbox).is_some() {
            return Err(Reason::Broke);
        }
        let line = Line::new(connection, comes, self.out.clone());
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
                tracing::info!(
                    connection = connection.0,
                    ?reason,
                    "a phone's connection ended"
                );
                match self.inboxes.remove(&connection) {
                    Some(_) => self.say(&closing(connection, reason)).await,
                    None => Ok(()),
                }
            }
            Err(why) => {
                tracing::error!(error = %why, "a phone's connection failed");
                let failed: Vec<_> = self
                    .inboxes
                    .extract_if(|_, inbox| inbox.is_closed())
                    .map(|(connection, _)| connection)
                    .collect();
                for connection in failed {
                    self.say(&closing(connection, Reason::Unavailable)).await?;
                }
                Ok(())
            }
        }
    }

    /// Asks the relay for what its passes should be, and lets go of those it
    /// has forgotten.
    async fn look(&mut self, passes: &watch::Receiver<Passes>) -> Result<(), Reason> {
        let should = passes.borrow().clone();
        for ask in self.held.asks(&should, Instant::now()) {
            self.say(&ask).await?;
        }
        while self.clearing.try_join_next().is_some() {}
        let forgotten = self.held.forgotten(&should);
        if !forgotten.is_empty() && self.clearing.is_empty() {
            let phones = Arc::clone(&self.shared.phones);
            self.clearing.spawn(async move {
                for phone in forgotten {
                    if let Err(why) = phones.desk.store().phone_pass_forgotten(phone).await {
                        tracing::warn!(%phone, error = %format!("{why:#}"), "a pass the relay forgot is still kept here");
                    }
                }
            });
        }
        Ok(())
    }

    async fn say(&self, message: &FromComputer) -> Result<(), Reason> {
        self.out
            .send(text(message)?)
            .await
            .map_err(|_| Reason::Lost)
    }
}
