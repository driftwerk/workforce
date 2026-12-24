//! The hub's connection to the relay its phones come through: whether this
//! copy of the hub has it, and dialing again when it ends.
//!
//! Every copy of a hub has the same room, and the relay gives it to whoever
//! came last. So one copy at a time dials, by a lease in Postgres
//! ([`lease`]). It dials only while there is a reason: a phone paired, one
//! removed that can still be told, a pass the relay has yet to forget, or an
//! offer to pair one. With no relay in the settings nothing here runs.

mod awake;
mod lease;
mod line;
mod passes;
mod room;
mod streams;
#[cfg(test)]
mod testing;
#[cfg(test)]
mod tests;
mod wire;

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use tokio::sync::watch;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use workforce_common::settings::DeskPhonesConfig;
use workforce_desk::phone_store::Passes;
use workforce_desk::DeskStore;
use workforce_phone_link::envelope::{Reason, RelayAddress};

use self::lease::Lease;
use super::keys::{HubKeys, Kept};
use super::DeskPhones;

/// How long a connection lasts before the one after it is dialed as if none
/// had failed.
const STEADY: Duration = Duration::from_secs(60);

pub(super) struct Timing {
    pub lease: Duration,
    pub renew_every: Duration,
    /// How long before its lease ends a copy that can't renew it stops.
    pub lease_margin: Duration,
    /// How often what other copies of the hub changed is read.
    pub look_every: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            lease: Duration::from_secs(30),
            renew_every: Duration::from_secs(10),
            lease_margin: Duration::from_secs(5),
            look_every: Duration::from_secs(2),
        }
    }
}

/// What a copy of the hub needs to hold the connection.
pub(super) struct Link {
    pub phones: Arc<DeskPhones>,
    pub relay: RelayAddress,
    pub timing: Timing,
    /// The computer's clock, which goes on while it sleeps.
    pub wall: fn() -> SystemTime,
    /// Where the relay really is, when that isn't at its address.
    #[cfg(test)]
    pub dialed_at: Option<String>,
}

/// Why this copy no longer has the connection, or never did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Over {
    /// Another copy of the hub has it.
    Elsewhere,
    /// The keys are missing, or can't be read.
    NoKeys,
    Slept,
    Stopping,
    Closed(Reason),
}

impl Over {
    /// What a person is told is wrong with the connection, if anything is.
    fn wrong(self) -> Option<String> {
        match self {
            Self::NoKeys => Some("noKeys".into()),
            Self::Closed(reason) => Some(named(reason)),
            Self::Elsewhere | Self::Slept | Self::Stopping => None,
        }
    }
}

/// `reason` as the relay writes it.
fn named(reason: Reason) -> String {
    serde_json::to_value(reason)
        .ok()
        .and_then(|name| name.as_str().map(str::to_string))
        .unwrap_or_default()
}

/// The relay `config` names, if it does and it can be one.
pub(crate) fn relay_of(config: &DeskPhonesConfig) -> Option<RelayAddress> {
    match config.relay.as_deref()?.parse() {
        Ok(relay) => Some(relay),
        Err(why) => {
            tracing::error!(
                "[desk.phones] relay can't be used, so no phone reaches this hub: {why}"
            );
            None
        }
    }
}

/// Holds the connection to `relay` for as long as there is a phone to come
/// through it.
pub(crate) fn start(phones: Arc<DeskPhones>, relay: RelayAddress, cancel: CancellationToken) {
    let link = Link {
        phones,
        relay,
        timing: Timing::default(),
        wall: SystemTime::now,
        #[cfg(test)]
        dialed_at: None,
    };
    tokio::spawn(link.run(cancel));
}

impl Link {
    pub(super) async fn run(self, cancel: CancellationToken) {
        let (read, passes) = watch::channel(Passes::default());
        tokio::select! {
            () = keep_reading(self.store(), self.timing.look_every, read) => {}
            () = self.keep_up(passes, cancel) => {}
        }
    }

    async fn keep_up(&self, mut passes: watch::Receiver<Passes>, cancel: CancellationToken) {
        let mut moved = self.store().phones_moved();
        let mut tries = 0;
        loop {
            tokio::select! {
                _ = passes.wait_for(wanted) => {}
                () = cancel.cancelled() => return,
            }
            let began = Instant::now();
            let over = self.hold(passes.clone(), &cancel).await;
            match over {
                Over::Stopping => return,
                Over::Elsewhere => {}
                over => {
                    tracing::info!(relay = %self.relay, ?over, "the connection phones come through ended")
                }
            }
            if began.elapsed() >= STEADY {
                tries = 0;
            }
            moved.mark_unchanged();
            tokio::select! {
                () = tokio::time::sleep(wait(&self.timing, over, tries)) => {}
                _ = moved.changed() => {}
                () = cancel.cancelled() => return,
            }
            tries = tries.saturating_add(1);
        }
    }

    /// Has the connection, if no other copy does, until it ends.
    async fn hold(&self, passes: watch::Receiver<Passes>, cancel: &CancellationToken) -> Over {
        let copy = Uuid::new_v4();
        let Some(lease) = Lease::take(self.store(), copy, &self.timing).await else {
            return Over::Elsewhere;
        };
        let stop = async {
            tokio::select! {
                () = lease.lost() => Over::Elsewhere,
                () = cancel.cancelled() => Over::Stopping,
            }
        };
        let over = match self.store().phone_pairings_left(copy, None).await {
            Ok(()) => self.connect(copy, passes, stop).await,
            Err(why) => {
                tracing::warn!(error = %format!("{why:#}"), "what an earlier connection left couldn't be ended");
                Over::Closed(Reason::Unavailable)
            }
        };
        lease.give_up(over.wrong().as_deref()).await;
        over
    }

    async fn connect(
        &self,
        copy: Uuid,
        passes: watch::Receiver<Passes>,
        stop: impl std::future::Future<Output = Over>,
    ) -> Over {
        let keys = match self.phones.state.vault.as_deref().map(HubKeys::kept) {
            Some(Ok(Kept::Keys(keys))) => keys,
            Some(Ok(Kept::Nothing | Kept::Unreadable)) | None => {
                tracing::error!("phones are paired, but this hub's keys for them are gone from its vault, or can't be read: put the vault back, or pair them again");
                return Over::NoKeys;
            }
            Some(Err(why)) => {
                tracing::error!(error = %format!("{why:#}"), "no phone can reach this hub");
                return Over::NoKeys;
            }
        };
        let mut stop = std::pin::pin!(stop);
        let entered = tokio::select! {
            over = &mut stop => return over,
            entered = wire::enter(&self.dialed_at(), &self.relay, &keys) => entered,
        };
        match entered {
            Ok((wire, held)) => {
                tracing::info!(relay = %self.relay, "phones can reach this hub");
                if let Err(why) = self.store().phone_link_connected(copy).await {
                    tracing::warn!(error = %format!("{why:#}"), "Settings doesn't say that the phones' relay is connected");
                }
                room::serve(self, copy, Arc::new(keys), wire, held, passes, stop).await
            }
            Err(reason) => Over::Closed(reason),
        }
    }

    fn store(&self) -> &DeskStore {
        self.phones.desk.store()
    }

    #[cfg(not(test))]
    fn dialed_at(&self) -> String {
        self.relay.computer_url()
    }

    #[cfg(test)]
    fn dialed_at(&self) -> String {
        self.dialed_at
            .clone()
            .unwrap_or_else(|| self.relay.computer_url())
    }
}

/// How long after `over` the connection is tried again, unless something
/// changes here first.
fn wait(timing: &Timing, over: Over, tries: u32) -> Duration {
    match over {
        Over::Slept | Over::Stopping => Duration::ZERO,
        Over::Elsewhere => timing.look_every,
        Over::NoKeys | Over::Closed(Reason::TooMany | Reason::Replaced) => Duration::from_secs(60),
        Over::Closed(Reason::Refused | Reason::Unused) => Duration::from_secs(5 * 60),
        Over::Closed(Reason::TooManyNew) => Duration::from_secs(30 * 60),
        Over::Closed(_) => crate::desk_uplink::backoff(tries),
    }
}

/// Whether there is anything to be connected to the relay for.
fn wanted(passes: &Passes) -> bool {
    let Passes {
        wanted,
        over,
        offers,
        withdrawn: _,
        waiting,
    } = passes;
    *waiting || !(wanted.is_empty() && over.is_empty() && offers.is_empty())
}

/// Keeps `read` as what the store says of the phones' passes: at once after
/// a change on this copy of the hub, and every `look_every` for the others.
async fn keep_reading(store: &DeskStore, look_every: Duration, read: watch::Sender<Passes>) {
    let mut moved = store.phones_moved();
    let mut unread = false;
    loop {
        moved.mark_unchanged();
        match store.phone_passes().await {
            Ok(passes) => {
                unread = false;
                read.send_if_modified(|was| {
                    let changed = *was != passes;
                    *was = passes;
                    changed
                });
            }
            Err(why) if !unread => {
                unread = true;
                tracing::warn!(error = %format!("{why:#}"), "the phones' passes couldn't be read");
            }
            Err(_) => {}
        }
        tokio::select! {
            () = tokio::time::sleep(look_every) => {}
            _ = moved.changed() => {}
        }
    }
}
