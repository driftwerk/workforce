//! One phone's connection: its handshake, whether it is let in, and then
//! what it asks until it goes or is let in no longer.

use std::convert::Infallible;
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use tokio::sync::mpsc::{self, error::TrySendError};
use tokio::time::{interval, timeout, MissedTickBehavior};
use tokio_tungstenite::tungstenite::Message;
use uuid::Uuid;
use workforce_desk::phone::{Allowed, Phone, PhoneRefused};
use workforce_desk::phone_store::{Claimed, Known, OfferState, Waiting};
use workforce_phone_link::envelope::{ConnectionNo, Reason, CONNECTION_WINDOW};
use workforce_phone_link::{
    Admission, Connection, Event, Hello, LinkError, Paired, Secret, Welcome, Who,
};

use super::in_time;
use super::room::Shared;
use super::streams::Streams;

/// The version of what a phone may ask over the link: the hub's routes and
/// what they answer.
const PROTOCOL: u32 = 1;
/// How long a phone has to say who it is.
const GREETED_WITHIN: Duration = Duration::from_secs(15);
/// How long a removed phone has to say it erased itself.
const TOLD_WITHIN: Duration = Duration::from_secs(10);
/// How long the relay has to take a new phone's pass.
const REGISTERED_WITHIN: Duration = Duration::from_secs(30);
/// How often it is kept that a connected phone is still there.
const SEEN_EVERY: Duration = Duration::from_secs(5 * 60);
/// Messages waiting for one connection. It reads as they come: one that
/// doesn't is closed.
const INBOX: usize = 256;
/// As many until its phone is welcomed, which says less before it is.
const INBOX_AT_FIRST: usize = 8;

/// What the relay says of one connection.
#[derive(Debug)]
pub(super) enum FromRelay {
    Message(Bytes),
    /// This many more messages went to the phone.
    Sent(u32),
    Closed(Reason),
}

/// Where what the relay says of one connection is left for it.
pub(super) struct Inbox {
    pub to: mpsc::Sender<FromRelay>,
    welcomed: Arc<AtomicBool>,
}

impl Inbox {
    /// Leaves `came`: whether there was room.
    pub(super) fn leave(&self, came: FromRelay) -> bool {
        let waiting = self.to.max_capacity() - self.to.capacity();
        let room = waiting < INBOX_AT_FIRST || self.welcomed.load(Ordering::Relaxed);
        room && !matches!(self.to.try_send(came), Err(TrySendError::Full(_)))
    }
}

/// A connection's way through the relay. A message is made only once it may
/// be sent: after that, nothing more urgent can overtake it.
pub(super) struct Line {
    connection: ConnectionNo,
    comes: mpsc::Receiver<FromRelay>,
    goes: mpsc::Sender<Message>,
    /// How many more messages may be on their way to the phone.
    credit: usize,
    next: Option<Message>,
    welcomed: Arc<AtomicBool>,
    /// Whether its phone claimed the offer it came by, or may have.
    pub claimed: bool,
    /// Whether a phone paired on it may have been sent its pass.
    pub sent: bool,
}

impl Line {
    pub(super) fn new(connection: ConnectionNo, goes: mpsc::Sender<Message>) -> (Inbox, Self) {
        let (to, comes) = mpsc::channel(INBOX);
        let welcomed = Arc::new(AtomicBool::new(false));
        let inbox = Inbox {
            to,
            welcomed: Arc::clone(&welcomed),
        };
        let line = Self {
            connection,
            comes,
            goes,
            credit: CONNECTION_WINDOW,
            next: None,
            welcomed,
            claimed: false,
            sent: false,
        };
        (inbox, line)
    }

    /// Makes the next message of `link`'s, if it has one and it may be sent.
    fn load(&mut self, link: &mut Connection) -> Result<(), Reason> {
        if self.next.is_none() && self.credit > 0 {
            self.next = link
                .outgoing(Instant::now())
                .map_err(broke)?
                .map(|message| Message::Binary(self.connection.wrap(&message)));
        }
        Ok(())
    }

    /// Takes one step: sends a message of `link`'s, or takes one that came.
    /// Dropped before it is done, it has lost nothing.
    pub(super) async fn step(&mut self, link: &mut Connection) -> Result<Option<Event>, Reason> {
        self.load(link)?;
        tokio::select! {
            Ok(place) = self.goes.reserve(), if self.next.is_some() => {
                if let Some(message) = self.next.take() {
                    place.send(message);
                    self.credit -= 1;
                }
                Ok(None)
            }
            came = self.comes.recv() => match came {
                Some(FromRelay::Message(message)) => {
                    link.receive(&message, Instant::now()).map_err(broke)
                }
                Some(FromRelay::Sent(messages)) => {
                    let sent = usize::try_from(messages).unwrap_or(usize::MAX);
                    self.credit = self.credit.saturating_add(sent).min(CONNECTION_WINDOW);
                    Ok(None)
                }
                Some(FromRelay::Closed(reason)) => Err(reason),
                None => Err(Reason::Lost),
            },
        }
    }

    pub(super) async fn event(&mut self, link: &mut Connection) -> Result<Event, Reason> {
        loop {
            if let Some(event) = self.step(link).await? {
                return Ok(event);
            }
        }
    }

    /// What `answer` comes to, while the phone does nothing but wait.
    async fn meanwhile<T>(
        &mut self,
        link: &mut Connection,
        answer: impl Future<Output = T>,
    ) -> Result<T, Reason> {
        tokio::select! {
            answer = answer => Ok(answer),
            event = self.event(link) => Err(event.err().unwrap_or(Reason::Broke)),
        }
    }

    /// Says `welcome`, the last thing `link` does.
    async fn turn_away(&mut self, link: &mut Connection, welcome: &Welcome) -> Result<(), Reason> {
        link.welcome(welcome).map_err(broke)?;
        self.flush(link).await
    }

    /// Sends all that `link` has to say now.
    pub(super) async fn flush(&mut self, link: &mut Connection) -> Result<(), Reason> {
        loop {
            self.load(link)?;
            if self.next.is_none() && self.credit > 0 {
                return Ok(());
            }
            self.step(link).await?;
        }
    }
}

fn broke(why: LinkError) -> Reason {
    tracing::debug!(error = %why, "a phone's link failed");
    Reason::Broke
}

fn unread(id: Uuid, why: &eyre::Report) -> Reason {
    tracing::warn!(%id, error = %format!("{why:#}"), "a phone that came couldn't be looked up");
    Reason::Unavailable
}

/// Serves `who` until its connection ends: why it did.
pub(super) async fn serve(shared: &Arc<Shared>, who: Who, line: &mut Line) -> Reason {
    let answered = match who {
        Who::Phone(id) => come_back(shared, id, line).await,
        Who::Offer(id) => pair(shared, id, line).await,
    };
    match answered {
        Ok(never) => match never {},
        Err(reason) => reason,
    }
}

/// The link to a phone that is who `admission` says, and what it says first.
async fn greet(
    shared: &Shared,
    admission: &Admission,
    line: &mut Line,
) -> Result<(Connection, Event), Reason> {
    let mut link = Connection::answer(&shared.room, &shared.keys.link, admission).map_err(broke)?;
    let greeting = timeout(GREETED_WITHIN, line.event(&mut link))
        .await
        .map_err(|_| Reason::Quiet)??;
    Ok((link, greeting))
}

async fn come_back(shared: &Arc<Shared>, id: Uuid, line: &mut Line) -> Result<Infallible, Reason> {
    let store = shared.phones.desk.store();
    let key = match in_time(store.phone(id))
        .await
        .map_err(|why| unread(id, &why))?
    {
        Some(Known::Paired(phone)) => phone.link_key,
        Some(Known::Removed { link_key, .. }) => link_key,
        None => return Err(Reason::Refused),
    };
    let (mut link, greeting) = greet(shared, &Admission::Paired { phone: id, key }, line).await?;
    let Event::Greeted(hello) = greeting else {
        return Err(Reason::Broke);
    };
    let phone = match shared.phones.connect(id).await {
        Ok(phone) => phone,
        Err(PhoneRefused::Removed) => return tell_removed(shared, id, line, &mut link).await,
        Err(why) => return Err(refused(why)),
    };
    if let Some(update) = outdated(&hello) {
        line.turn_away(&mut link, &update).await?;
        return Err(Reason::Ended);
    }
    let Allowed { person, may_run } = phone.standing().await.map_err(refused)?;
    let welcome = ready(shared, may_run, None);
    let _place = shared.place(person, id).ok_or(Reason::Full)?;
    link.welcome(&welcome).map_err(broke)?;
    line.welcomed.store(true, Ordering::Relaxed);
    tracing::info!(phone = %id, "a phone connected");
    let Err(reason) = carry(shared, &phone, line, &mut link).await;
    tracing::info!(phone = %id, ?reason, "a phone's connection ended");
    Err(reason)
}

/// Pairs the phone that comes by offer `id`, once its person allows it, and
/// then serves it. The phone is sent its pass only when the relay has it, and
/// it is kept that it was sent just before: a phone without that mark surely
/// never had it.
async fn pair(shared: &Arc<Shared>, id: Uuid, line: &mut Line) -> Result<Infallible, Reason> {
    let store = shared.phones.desk.store();
    let unread = |why: eyre::Report| unread(id, &why);
    let offer = in_time(store.phone_offer(id)).await.map_err(unread)?;
    let key = offer.ok_or(Reason::Refused)?.key;
    let (mut link, greeting) = greet(shared, &Admission::Offer { offer: id, key }, line).await?;
    let Event::Introduced {
        key,
        introduction,
        words,
        hello,
    } = greeting
    else {
        return Err(Reason::Broke);
    };
    if let Some(update) = outdated(&hello) {
        line.turn_away(&mut link, &update).await?;
        return Err(match update {
            Welcome::UpdatePhone => Reason::UpdatePhone,
            _ => Reason::UpdateComputer,
        });
    }
    let waiting = Waiting {
        name: introduction.name,
        link_key: key,
        approval_key: introduction.approval_key,
        words: words.to_string(),
    };
    line.claimed = true;
    let claim = in_time(store.phone_offer_claim(shared.copy, id, &waiting)).await;
    line.claimed = matches!(claim.map_err(unread)?, Claimed::Taken { .. });
    let paired = match line.claimed {
        true => line.meanwhile(&mut link, allowed(shared, id)).await??,
        false => None,
    };
    let Some((phone, pass)) = paired else {
        line.turn_away(&mut link, &Welcome::Declined).await?;
        return Err(Reason::Ended);
    };
    line.meanwhile(&mut link, registered(shared, phone))
        .await??;
    let connected = shared.phones.connect(phone).await.map_err(refused)?;
    let Allowed { person, may_run } = connected.standing().await.map_err(refused)?;
    if !in_time(store.phone_given(phone)).await.map_err(unread)? {
        return Err(Reason::Refused);
    }
    let welcome = ready(shared, may_run, Some(Paired { phone, pass }));
    line.sent = true;
    let Some(_place) = shared.place(person, phone) else {
        line.turn_away(&mut link, &welcome).await?;
        return Err(Reason::Full);
    };
    link.welcome(&welcome).map_err(broke)?;
    line.welcomed.store(true, Ordering::Relaxed);
    tracing::info!(%phone, "a phone was paired");
    let Err(reason) = carry(shared, &connected, line, &mut link).await;
    tracing::info!(%phone, ?reason, "a phone's connection ended");
    Err(reason)
}

/// Waits for the person's answer to the phone waiting on offer `id`: the
/// phone it is now and its pass, or none when it isn't allowed.
async fn allowed(shared: &Shared, id: Uuid) -> Result<Option<(Uuid, Secret)>, Reason> {
    let store = shared.phones.desk.store();
    let mut moved = store.phones_moved();
    loop {
        moved.mark_unchanged();
        let offer = in_time(store.phone_offer_state(id)).await;
        match offer.map(|offer| offer.map(|offer| offer.state)) {
            Ok(Some(OfferState::Waiting { .. })) => {}
            Ok(Some(OfferState::Allowed { .. })) => {
                let pass = Secret::generate();
                let paired = in_time(store.phone_pair(shared.copy, id, &pass)).await;
                return paired
                    .map(|phone| phone.map(|phone| (phone.id, pass)))
                    .map_err(|why| unread(id, &why));
            }
            Ok(_) => return Ok(None),
            Err(why) => {
                tracing::warn!(error = %format!("{why:#}"), "whether a phone is allowed couldn't be read");
            }
        }
        tokio::select! {
            () = tokio::time::sleep(shared.look_every) => {}
            _ = moved.changed() => {}
            () = shared.stopping.cancelled() => return Err(Reason::Unavailable),
        }
    }
}

/// Waits until the relay lets `phone` in by its pass.
async fn registered(shared: &Shared, phone: Uuid) -> Result<(), Reason> {
    let mut held = shared.held.subscribe();
    let held = held.wait_for(|held| held.contains(&Who::Phone(phone)));
    let registered = timeout(REGISTERED_WITHIN, held)
        .await
        .map(|held| held.is_ok());
    match registered {
        Ok(true) => Ok(()),
        Ok(false) | Err(_) => Err(Reason::Unavailable),
    }
}

fn ready(shared: &Shared, may_run: bool, paired: Option<Paired>) -> Welcome {
    Welcome::Ready {
        protocol: PROTOCOL,
        features: Vec::new(),
        computer: shared.phones.computer.clone(),
        may_run,
        paired,
    }
}

/// What a phone whose requests this hub doesn't know is told.
fn outdated(hello: &Hello) -> Option<Welcome> {
    match hello.protocol.cmp(&PROTOCOL) {
        std::cmp::Ordering::Less => Some(Welcome::UpdatePhone),
        std::cmp::Ordering::Equal => None,
        std::cmp::Ordering::Greater => Some(Welcome::UpdateComputer),
    }
}

fn refused(why: PhoneRefused) -> Reason {
    match why {
        // It is told when it comes again.
        PhoneRefused::Removed => Reason::Ended,
        PhoneRefused::Unavailable => Reason::Unavailable,
        PhoneRefused::NotAllowed
        | PhoneRefused::MayNotRun
        | PhoneRefused::BossesOnly
        | PhoneRefused::NeedsFaceId
        | PhoneRefused::NotShown
        | PhoneRefused::AskedAnew => Reason::Refused,
    }
}

/// Tells phone `id` it was removed. It counts as told once the phone itself
/// says so: nothing the relay says does.
async fn tell_removed(
    shared: &Shared,
    id: Uuid,
    line: &mut Line,
    link: &mut Connection,
) -> Result<Infallible, Reason> {
    link.welcome(&Welcome::Removed).map_err(broke)?;
    let said = timeout(TOLD_WITHIN, line.event(link))
        .await
        .map_err(|_| Reason::Quiet)??;
    let Event::Erased = said else {
        return Err(Reason::Broke);
    };
    in_time(shared.phones.desk.store().phone_told(id))
        .await
        .map_err(|why| {
            tracing::warn!(phone = %id, error = %format!("{why:#}"), "that a removed phone was told wasn't kept");
            Reason::Unavailable
        })?;
    tracing::info!(phone = %id, "a removed phone was told");
    Err(Reason::Ended)
}

/// Carries what `phone` asks and what it is answered.
async fn carry(
    shared: &Shared,
    phone: &Phone,
    line: &mut Line,
    link: &mut Connection,
) -> Result<Infallible, Reason> {
    let mut streams = Streams::new(shared.phones.router(phone), shared.stopping.clone());
    let mut seen = interval(SEEN_EVERY);
    seen.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            turned = streams.turn(line, link) => turned?,
            () = phone.gone() => {
                return Err(phone.standing().await.err().map_or(Reason::Unavailable, refused));
            }
            _ = seen.tick() => {
                let (desk, id) = (shared.phones.desk.clone(), phone.id());
                tokio::spawn(async move {
                    if let Err(why) = in_time(desk.store().phone_seen(id)).await {
                        tracing::debug!(phone = %id, error = %format!("{why:#}"), "when a phone was last seen wasn't kept");
                    }
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn little_waits_for_a_connection_until_its_phone_is_welcomed() {
        let (goes, _queue) = mpsc::channel(1);
        let (inbox, line) = Line::new(ConnectionNo(1), goes);
        let left = || {
            (0..2 * INBOX)
                .filter(|_| inbox.leave(FromRelay::Sent(1)))
                .count()
        };
        assert_eq!(left(), INBOX_AT_FIRST);
        line.welcomed.store(true, Ordering::Relaxed);
        assert_eq!(left(), INBOX - INBOX_AT_FIRST);
        drop(line);
        assert!(inbox.leave(FromRelay::Sent(1)), "one that ended isn't full");
    }
}
