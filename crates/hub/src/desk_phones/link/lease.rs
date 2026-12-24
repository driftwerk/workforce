use std::time::Duration;

use tokio::time::{sleep_until, timeout, Instant};
use uuid::Uuid;
use workforce_desk::DeskStore;

use super::Timing;

const AGAIN: Duration = Duration::from_secs(1);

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

#[cfg(test)]
mod tests {
    use workforce_desk::store::build_pool;
    use workforce_postgres::test_support::with_test_pool;

    use super::*;

    #[tokio::test]
    async fn a_try_whose_answer_never_came_keeps_no_copy_out() {
        with_test_pool(build_pool, |pool| async move {
            let store = DeskStore::with_pool(pool).await.unwrap();
            let brief = Duration::from_millis(300);
            let timing = Timing {
                lease: Duration::from_secs(600),
                renew_every: brief,
                lease_margin: Duration::from_secs(20),
                look_every: brief,
            };
            let mut slow = store.pool().get().await.unwrap();
            let slow = slow.transaction().await.unwrap();
            slow.execute("SELECT 1 FROM desk_phone_link FOR UPDATE", &[])
                .await
                .unwrap();
            let answers_again = async {
                tokio::time::sleep(4 * brief).await;
                slow.rollback().await.unwrap();
            };
            let (unknown, ()) = tokio::join!(
                Lease::take(&store, Uuid::new_v4(), &timing, false),
                answers_again
            );
            assert!(unknown.is_none());

            let other = Uuid::new_v4();
            timeout(Duration::from_secs(30), async {
                while Lease::take(&store, other, &timing, false).await.is_none() {
                    tokio::time::sleep(brief).await;
                }
            })
            .await
            .expect("another copy has it");
        })
        .await;
    }
}
