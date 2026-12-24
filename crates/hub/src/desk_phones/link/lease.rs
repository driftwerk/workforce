use std::time::Duration;

use tokio::time::{sleep, timeout, Instant};
use uuid::Uuid;
use workforce_desk::DeskStore;

use super::Timing;

/// How soon a renewal that failed is tried again.
const AGAIN: Duration = Duration::from_secs(1);

/// This copy's hold on the connection to the relay.
pub(super) struct Lease<'a> {
    store: &'a DeskStore,
    copy: Uuid,
    timing: &'a Timing,
    /// Counted from before it was asked for, so it is over here first.
    since: Instant,
}

impl<'a> Lease<'a> {
    /// None while another copy has it, or Postgres can't be asked.
    pub(super) async fn take(store: &'a DeskStore, copy: Uuid, timing: &'a Timing) -> Option<Self> {
        let since = Instant::now();
        let taken = timeout(
            timing.renew_every,
            store.phone_link_take(copy, timing.lease),
        )
        .await;
        matches!(taken, Ok(Ok(true))).then_some(Self {
            store,
            copy,
            timing,
            since,
        })
    }

    /// Renews it, until another copy has it or it is about to be over.
    pub(super) async fn lost(&self) {
        let lasts = self.timing.lease.saturating_sub(self.timing.lease_margin);
        let mut since = self.since;
        let mut wait = self.timing.renew_every;
        loop {
            sleep(wait).await;
            let asked = Instant::now();
            let left = (since + lasts).saturating_duration_since(asked);
            match timeout(
                left,
                self.store.phone_link_renew(self.copy, self.timing.lease),
            )
            .await
            {
                Ok(Ok(true)) => {
                    since = asked;
                    wait = self.timing.renew_every;
                }
                Ok(Ok(false)) => return,
                Ok(Err(why)) => {
                    tracing::warn!(error = %format!("{why:#}"), "the hold on the phones' relay couldn't be renewed");
                    wait = AGAIN.min((since + lasts).saturating_duration_since(Instant::now()));
                }
                Err(_) => return,
            }
        }
    }

    /// Lets another copy have it, and says what was `wrong` for the person.
    pub(super) async fn give_up(self, wrong: Option<&str>) {
        let given = timeout(
            self.timing.lease_margin,
            self.store.phone_link_give_up(self.copy, wrong),
        )
        .await;
        if !matches!(given, Ok(Ok(()))) {
            tracing::debug!("the hold on the phones' relay is left to run out");
        }
    }
}
