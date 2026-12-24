//! The hub's connection to the relay its phones come through: whether this
//! copy of the hub has it, and dialing again when it ends.
//!
//! Every copy of a hub has the same room, and the relay gives it to whoever
//! came last. So one copy at a time dials, by a lease in Postgres
//! ([`lease`]). It dials only while there is a reason: a phone paired, one
//! removed that can still be told, a pass the relay has yet to forget, or an
//! offer to pair one. Which relay it is the person chooses in Settings, on
//! any copy of the hub, and every copy follows ([`follow`]).

mod awake;
mod bucket;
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

use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use tokio::sync::watch;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use workforce_common::settings::DeskPhonesConfig;
use workforce_desk::phone_store::{Passes, RelayChoice};
use workforce_desk::DeskStore;
use workforce_phone_link::envelope::{Reason, RelayAddress};
use workforce_phone_link::Who;

use self::awake::Awake;
use self::lease::Lease;
use self::wire::Wire;
use super::keys::{HubKeys, Kept};
use super::DeskPhones;
use crate::shutdown::Settling;

/// How long a connection lasts before the one after it is dialed as if none
/// had failed.
const STEADY: Duration = Duration::from_secs(60);
/// How long Postgres has to answer.
const READ_WITHIN: Duration = Duration::from_secs(5);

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

pub(super) struct Link {
    pub phones: Arc<DeskPhones>,
    pub relay: RelayAddress,
    pub configured: Configured,
    pub timing: Timing,
    /// The computer's clock, which goes on while it sleeps.
    pub wall: fn() -> SystemTime,
    /// Where its socket is dialed.
    pub url: String,
}

/// Why this copy no longer has the connection, or never did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Over {
    /// Another copy of the hub has it.
    Elsewhere,
    /// The person chose another relay, or none.
    NotChosen,
    /// The keys are missing, or what is there isn't keys.
    NoKeys,
    /// They couldn't be read just then.
    KeysUnread,
    Slept,
    Stopping,
    /// No phone may come any more.
    Unwanted,
    Closed(Reason),
}

/// How it is kept that the hub's keys are lost, and that they couldn't be
/// read just then, beside the relay's own reasons.
pub(super) const NO_KEYS: &str = "keysLost";
pub(super) const KEYS_UNREAD: &str = "keysUnavailable";

impl Over {
    /// What a person is told is wrong with the connection, if anything is.
    fn wrong(self) -> Option<String> {
        match self {
            Self::NoKeys => Some(NO_KEYS.into()),
            Self::KeysUnread => Some(KEYS_UNREAD.into()),
            Self::Closed(reason) => Some(named(reason)),
            Self::Elsewhere | Self::NotChosen | Self::Slept | Self::Stopping | Self::Unwanted => {
                None
            }
        }
    }
}

/// `reason` as the relay writes it.
pub(super) fn named(reason: Reason) -> String {
    serde_json::to_value(reason)
        .ok()
        .and_then(|name| name.as_str().map(str::to_string))
        .unwrap_or_default()
}

/// Why this hub has no relay.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NoRelay {
    Unset,
    /// What is set can't be one.
    Malformed,
}

/// What the hub's own settings name as its relay.
pub(crate) type Configured = Result<RelayAddress, NoRelay>;

pub(crate) fn relay_of(config: &DeskPhonesConfig) -> Configured {
    let relay = config.relay.as_deref().ok_or(NoRelay::Unset)?;
    relay.parse().map_err(|why| {
        tracing::error!("[desk.phones] relay can't be used, so no phone reaches this hub unless Settings names another: {why}");
        NoRelay::Malformed
    })
}

/// The relay `choice` comes to on a hub whose own settings are `configured`.
pub(super) fn in_force(choice: &RelayChoice, configured: &Configured) -> Configured {
    match choice {
        RelayChoice::Default => configured.clone(),
        chosen => chosen.relay(None).cloned().ok_or(NoRelay::Unset),
    }
}

/// Holds the connection to whichever relay is in force, for as long as there
/// is a phone to come through it.
pub(crate) fn start(phones: Arc<DeskPhones>, configured: Configured, cancel: CancellationToken) {
    tokio::spawn(async move {
        let link = |relay: RelayAddress| Link {
            phones: Arc::clone(&phones),
            url: relay.computer_url(),
            relay,
            configured: configured.clone(),
            timing: Timing::default(),
            wall: SystemTime::now,
        };
        let look_every = Timing::default().look_every;
        follow(phones.desk.store(), &configured, look_every, link, cancel).await;
    });
}

/// Runs the `link` of the relay in force, and when that changes says goodbye
/// to the one that was and runs the next.
pub(super) async fn follow(
    store: &DeskStore,
    configured: &Configured,
    look_every: Duration,
    link: impl Fn(RelayAddress) -> Link,
    cancel: CancellationToken,
) {
    let (read, mut relay) = watch::channel(None);
    let ask = move || async move {
        let choice = store.phone_relay().await?;
        Ok::<_, eyre::Report>(in_force(&choice, configured).ok())
    };
    let following = async {
        while !cancel.is_cancelled() {
            let now = relay.borrow_and_update().clone();
            let stop = cancel.child_token();
            let running = async {
                match now {
                    Some(relay) => link(relay).run(stop.clone()).await,
                    None => stop.cancelled().await,
                }
            };
            let changed = async {
                let _ = relay.changed().await;
                stop.cancel();
                std::future::pending::<()>().await;
            };
            tokio::select! {
                () = running => {}
                () = changed => {}
            }
        }
    };
    tokio::select! {
        () = keep_reading(store, look_every, "which relay phones come through", ask, read) => {}
        () = following => {}
    }
}

impl Link {
    pub(super) async fn run(self, cancel: CancellationToken) {
        let (read, passes) = watch::channel(Passes::default());
        tokio::select! {
            () = keep_reading(
                self.store(),
                self.timing.look_every,
                "the phones' passes",
                || self.store().phone_passes(),
                read,
            ) => {}
            () = self.keep_up(passes, cancel) => {}
        }
    }

    async fn keep_up(&self, mut passes: watch::Receiver<Passes>, cancel: CancellationToken) {
        let copy = Uuid::new_v4();
        let mut failed = 0;
        let mut tried_for = None;
        loop {
            tokio::select! {
                _ = passes.wait_for(wanted) => {}
                () = cancel.cancelled() => return,
            }
            let mut tried = passes.borrow_and_update().clone();
            let sooner = tried_for.is_some_and(|was| more(&was, &tried));
            let began = Instant::now();
            let held = self.hold(copy, sooner, passes.clone(), &mut tried, &cancel);
            let over = held.await;
            match over {
                Over::Stopping => return,
                Over::Elsewhere | Over::NotChosen | Over::Unwanted => {}
                over => {
                    tracing::info!(relay = %self.relay, ?over, "the connection phones come through ended")
                }
            }
            failed = in_a_row(failed, over, began.elapsed());
            let mut awake = Awake::new(self.wall);
            tokio::select! {
                () = tokio::time::sleep(wait(&self.timing, over, failed)) => {}
                _ = passes.wait_for(|passes| more(&tried, passes)) => {}
                () = awake.woken() => {}
                () = cancel.cancelled() => return,
            }
            tried_for = Some(tried);
        }
    }

    /// Has the connection, if no other copy does, until it ends. What the
    /// relay took on it is added to `tried`.
    async fn hold(
        &self,
        copy: Uuid,
        sooner: bool,
        passes: watch::Receiver<Passes>,
        tried: &mut Passes,
        cancel: &CancellationToken,
    ) -> Over {
        let _settling = Settling::begin();
        let Some(lease) = Lease::take(self.store(), copy, &self.timing, sooner).await else {
            return Over::Elsewhere;
        };
        let over = tokio::select! {
            () = lease.lost() => Over::Elsewhere,
            over = self.connect(copy, passes, tried, cancel) => over,
        };
        let wait = every_copy_waits(over).unwrap_or_default();
        lease.give_up(wait, over.wrong().as_deref()).await;
        over
    }

    async fn connect(
        &self,
        copy: Uuid,
        passes: watch::Receiver<Passes>,
        tried: &mut Passes,
        cancel: &CancellationToken,
    ) -> Over {
        let entered = tokio::select! {
            () = cancel.cancelled() => return Over::Stopping,
            entered = self.enter(copy) => entered,
        };
        match entered {
            Ok((keys, wire, held)) => {
                tracing::info!(relay = %self.relay, "phones can reach this hub");
                if let Err(why) = in_time(self.store().phone_link_connected(copy)).await {
                    tracing::warn!(error = %format!("{why:#}"), "Settings doesn't say that the phones' relay is connected");
                }
                room::serve(
                    self,
                    copy,
                    Arc::new(keys),
                    wire,
                    held,
                    passes,
                    tried,
                    cancel,
                )
                .await
            }
            Err(over) => over,
        }
    }

    async fn enter(&self, copy: Uuid) -> Result<(HubKeys, Wire, Vec<Who>), Over> {
        // Read only once this copy has the connection: a choice made since
        // would have taken it back.
        let choice = in_time(self.store().phone_relay()).await.map_err(|why| {
            tracing::warn!(error = %format!("{why:#}"), "which relay phones come through couldn't be read");
            Over::Closed(Reason::Unavailable)
        })?;
        if in_force(&choice, &self.configured).as_ref() != Ok(&self.relay) {
            return Err(Over::NotChosen);
        }
        let keys = self.keys().await?;
        in_time(self.store().phone_pairings_left(copy, None))
            .await
            .map_err(|why| {
                tracing::warn!(error = %format!("{why:#}"), "what an earlier connection left couldn't be ended");
                Over::Closed(Reason::Unavailable)
            })?;
        let (wire, held) = wire::enter(&self.url, &self.relay, &keys)
            .await
            .map_err(Over::Closed)?;
        Ok((keys, wire, held))
    }

    async fn keys(&self) -> Result<HubKeys, Over> {
        let kept = match self.phones.state.vault.as_ref() {
            Some(vault) => HubKeys::kept(vault).await,
            None => Ok(Kept::Nothing),
        };
        match kept {
            Ok(Kept::Keys(keys)) => return Ok(keys),
            Ok(Kept::Nothing) => {
                tracing::error!("phones are paired, but this hub's keys for them are gone from its vault: put the vault back, or pair them again");
            }
            Ok(Kept::Unreadable) => {
                tracing::error!("what this hub's vault holds as its keys for its phones isn't readable, so none can reach it: put the vault back, or pair them again");
            }
            Err(why) => {
                tracing::error!(error = %format!("{why:#}"), "this hub's keys for its phones couldn't be read, so none can reach it");
                return Err(Over::KeysUnread);
            }
        }
        Err(Over::NoKeys)
    }

    fn store(&self) -> &DeskStore {
        self.phones.desk.store()
    }
}

/// How long every copy of the hub waits after the relay ended it so.
fn every_copy_waits(over: Over) -> Option<Duration> {
    let minutes = match over {
        Over::Closed(Reason::TooMany | Reason::Replaced) => 1,
        Over::Closed(Reason::Refused | Reason::Unused) => 5,
        Over::Closed(Reason::TooManyNew) => 30,
        _ => return None,
    };
    Some(Duration::from_secs(minutes * 60))
}

/// How long after `over`, the last of `failed` in a row, this copy tries
/// again, unless something changes first.
fn wait(timing: &Timing, over: Over, failed: u32) -> Duration {
    every_copy_waits(over).unwrap_or_else(|| match over {
        Over::Slept | Over::Stopping | Over::Unwanted => Duration::ZERO,
        Over::Elsewhere | Over::NotChosen => timing.look_every,
        Over::NoKeys | Over::KeysUnread => Duration::from_secs(60),
        Over::Closed(_) => crate::desk_uplink::backoff(failed.saturating_sub(1)),
    })
}

/// How many connections in a row have failed, after `failed` and then one
/// that lasted `lasted` and ended as `over`.
fn in_a_row(failed: u32, over: Over, lasted: Duration) -> u32 {
    match over {
        Over::Closed(_) if lasted < STEADY => failed.saturating_add(1),
        Over::Closed(_) => 1,
        Over::Elsewhere => 0,
        _ => failed,
    }
}

/// What Postgres answers, if it does in time.
async fn in_time<T>(answer: impl Future<Output = eyre::Result<T>>) -> eyre::Result<T> {
    tokio::time::timeout(READ_WITHIN, answer)
        .await
        .unwrap_or_else(|_| Err(eyre::eyre!("no answer in {READ_WITHIN:?}")))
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

/// Whether `now` has a reason to be connected that `was` didn't: nothing less
/// ends a wait, not an offer's time running down.
fn more(was: &Passes, now: &Passes) -> bool {
    let offered = |id| was.offers.iter().any(|offer| offer.id == id);
    now.wanted.iter().any(|pass| !was.wanted.contains(pass))
        || now.over.iter().any(|id| !was.over.contains(id))
        || now.offers.iter().any(|offer| !offered(offer.id))
}

/// Keeps `read` as what `ask` finds in the store: at once after a change to
/// the phones on this copy of the hub, and every `look_every` for the others.
async fn keep_reading<T: PartialEq, A: Future<Output = eyre::Result<T>>>(
    store: &DeskStore,
    look_every: Duration,
    what: &str,
    ask: impl Fn() -> A,
    read: watch::Sender<T>,
) {
    let mut moved = store.phones_moved();
    let mut unread = false;
    loop {
        moved.mark_unchanged();
        match in_time(ask()).await {
            Ok(now) => {
                unread = false;
                read.send_if_modified(|was| {
                    let changed = *was != now;
                    *was = now;
                    changed
                });
            }
            Err(why) if !unread => {
                unread = true;
                tracing::warn!(error = %format!("{why:#}"), "{what} couldn't be read");
            }
            Err(_) => {}
        }
        tokio::select! {
            () = tokio::time::sleep(look_every) => {}
            _ = moved.changed() => {}
        }
    }
}
