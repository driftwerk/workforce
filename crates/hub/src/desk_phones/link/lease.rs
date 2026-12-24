use std::time::Duration;

use tokio::time::{sleep_until, timeout, Instant};
use uuid::Uuid;
use workforce_desk::DeskStore;

use super::Timing;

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
    /// None while another copy has it, or Postgres can't be asked. `sooner`
    /// ends a wait the relay asked for.
    pub(super) async fn take(
        store: &'a DeskStore,
        copy: Uuid,
        timing: &'a Timing,
        sooner: bool,
    ) -> Option<Self> {
        let lease = Self {
            store,
            copy,
            timing,
            since: Instant::now(),
        };
        let taken = timeout(
            timing.renew_every,
            store.phone_link_take(copy, timing.lease, sooner),
        )
        .await;
        match taken {
            Ok(Ok(taken)) => taken.then_some(lease),
            // It may have been taken all the same.
            Ok(Err(_)) | Err(_) => {
                lease.give_up(Duration::ZERO, None).await;
                None
            }
        }
    }

    /// Renews it, until another copy has it or it is about to be over.
    pub(super) async fn lost(&self) {
        let lasts = self.timing.lease.saturating_sub(self.timing.lease_margin);
        let mut since = self.since;
        let mut next = since + self.timing.renew_every;
        loop {
            sleep_until(next).await;
            let asked = Instant::now();
            let left = (since + lasts).saturating_duration_since(asked);
            let renewed = self.store.phone_link_renew(self.copy, self.timing.lease);
            match timeout(left, renewed).await {
                Ok(Ok(true)) => {
                    since = asked;
                    next = since + self.timing.renew_every;
                }
                Ok(Ok(false)) | Err(_) => return,
                Ok(Err(why)) => {
                    tracing::warn!(error = %format!("{why:#}"), "the hold on the phones' relay couldn't be renewed");
                    next = (Instant::now() + AGAIN).min(since + lasts);
                }
            }
        }
    }

    /// Lets any copy have it once `wait` is over, and says what was `wrong`
    /// for the person.
    pub(super) async fn give_up(self, wait: Duration, wrong: Option<&str>) {
        let given = timeout(
            self.timing.lease_margin,
            self.store.phone_link_give_up(self.copy, wait, wrong),
        )
        .await;
        if !matches!(given, Ok(Ok(()))) {
            tracing::debug!("the hold on the phones' relay is left to run out");
        }
    }
}
