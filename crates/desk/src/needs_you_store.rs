//! What the person's Needs you list keeps in Postgres beyond its items
//! (DW-972 §4.1): when each item reminds them next, taken by one replica at
//! a time; each boss's morning roundup, taken once a day; where the list
//! looks; and when each source is read next, by one replica at a time.
//! Every write is guarded so a late or second replica changes nothing.

use chrono::{DateTime, NaiveDate, SubsecRound, Utc};
use eyre::Result;
use uuid::Uuid;
use workforce_common::oversight::Route;

use crate::needs_you::{default_setting, NeedsFrom, Scope, SourceSetting, EVERY_SOURCE};
use crate::open_item::OpenItem;
use crate::open_item_store::{item, COLUMNS};
use crate::store::DeskStore;

/// A source's read, taken by one replica: what it read on from, its
/// failures in a row, and the lease its marks are guarded by.
#[derive(Debug, Clone, PartialEq)]
pub struct Poll {
    pub cursor: serde_json::Value,
    pub failures: i32,
    pub lease: DateTime<Utc>,
}

/// Who changed where the list looks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangedBy {
    /// The person, in Desk's settings.
    Desk,
    /// Their boss, on their word in its chat.
    Chat,
}

impl ChangedBy {
    fn as_str(self) -> &'static str {
        match self {
            Self::Desk => "desk",
            Self::Chat => "chat",
        }
    }
}

impl DeskStore {
    /// Takes up to `limit` items of the person's list whose reminder is due
    /// at `now`, held from every other replica until `lease`.
    pub async fn items_nudge_due(
        &self,
        now: DateTime<Utc>,
        lease: DateTime<Utc>,
        limit: i64,
    ) -> Result<Vec<OpenItem>> {
        let client = self.pool().get().await?;
        client
            .query(
                &format!(
                    "UPDATE boss_open_items SET nudge_lease = $2 \
                     WHERE id IN (SELECT id FROM boss_open_items \
                           WHERE needs IS NOT NULL AND state <> 'closed' \
                             AND next_nudge_at <= $1 AND (nudge_lease IS NULL OR nudge_lease < $1) \
                           ORDER BY next_nudge_at FOR UPDATE SKIP LOCKED LIMIT $3) \
                     RETURNING {COLUMNS}"
                ),
                &[&now, &lease, &limit],
            )
            .await?
            .iter()
            .map(item)
            .collect()
    }

    /// Item `id`, taken with `n` reminders sent, was looked at, at `now`:
    /// one more counted when `counted`, looked at next at `next`, its lease
    /// let go, and a snooze that is past cleared unless its wake still
    /// waits for `next`. False when another look moved it first, or it
    /// closed.
    pub async fn item_nudged(
        &self,
        id: Uuid,
        n: i32,
        counted: bool,
        next: Option<DateTime<Utc>>,
        now: DateTime<Utc>,
    ) -> Result<bool> {
        let client = self.pool().get().await?;
        let moved = client
            .execute(
                "UPDATE boss_open_items SET nudges = nudges + $3::INT, next_nudge_at = $4, \
                 nudge_lease = NULL, \
                 snoozed_until = CASE WHEN snoozed_until <= $5 AND ($3 = 1 OR $4::TIMESTAMPTZ IS NULL) \
                 THEN NULL ELSE snoozed_until END \
                 WHERE id = $1 AND nudges = $2 AND state <> 'closed'",
                &[&id, &n, &i32::from(counted), &next, &now],
            )
            .await?;
        Ok(moved == 1)
    }

    /// Plans item `id`'s first look at `next`, while it has `n` reminders
    /// sent and none planned. False when it has one, or closed.
    pub async fn item_nudge_planned(&self, id: Uuid, n: i32, next: DateTime<Utc>) -> Result<bool> {
        let client = self.pool().get().await?;
        let planned = client
            .execute(
                "UPDATE boss_open_items SET next_nudge_at = $3 \
                 WHERE id = $1 AND nudges = $2 AND next_nudge_at IS NULL AND state <> 'closed'",
                &[&id, &n, &next],
            )
            .await?;
        Ok(planned == 1)
    }

    /// Takes `boss`'s morning roundup of `day`, at `at`: true for the one
    /// replica that took it.
    pub async fn roundup_take(
        &self,
        boss: &str,
        day: NaiveDate,
        at: DateTime<Utc>,
    ) -> Result<bool> {
        let client = self.pool().get().await?;
        Ok(client
            .query_opt(
                "INSERT INTO needs_you_roundups (boss, day, at) VALUES ($1, $2, $3) \
                 ON CONFLICT DO NOTHING RETURNING boss",
                &[&boss, &day, &at],
            )
            .await?
            .is_some())
    }

    /// Lets `boss`'s morning roundup of `day` be taken again: it wasn't
    /// posted.
    pub async fn roundup_release(&self, boss: &str, day: NaiveDate) -> Result<()> {
        let client = self.pool().get().await?;
        client
            .execute(
                "DELETE FROM needs_you_roundups WHERE boss = $1 AND day = $2",
                &[&boss, &day],
            )
            .await?;
        Ok(())
    }

    /// When `boss`'s last morning roundup before `day` came.
    pub async fn roundup_before(
        &self,
        boss: &str,
        day: NaiveDate,
    ) -> Result<Option<DateTime<Utc>>> {
        let client = self.pool().get().await?;
        Ok(client
            .query_opt(
                "SELECT at FROM needs_you_roundups WHERE boss = $1 AND day < $2 \
                 ORDER BY day DESC LIMIT 1",
                &[&boss, &day],
            )
            .await?
            .map(|r| r.get(0)))
    }

    /// `boss`'s items of the person's list closed since `since`.
    pub async fn needs_closed_since(
        &self,
        boss: &str,
        since: DateTime<Utc>,
    ) -> Result<Vec<OpenItem>> {
        let client = self.pool().get().await?;
        client
            .query(
                &format!(
                    "SELECT {COLUMNS} FROM boss_open_items WHERE boss = $1 AND needs IS NOT NULL \
                     AND state = 'closed' AND closed_at >= $2 ORDER BY closed_at"
                ),
                &[&boss, &since],
            )
            .await?
            .iter()
            .map(item)
            .collect()
    }

    /// Where the person's list looks: every source, as they set it or at
    /// its default.
    pub async fn needs_sources(&self) -> Result<Vec<SourceSetting>> {
        let client = self.pool().get().await?;
        let rows = client
            .query(
                "SELECT kind, enabled, loudness, scope FROM needs_you_sources",
                &[],
            )
            .await?;
        let kept: Vec<SourceSetting> = rows
            .iter()
            .filter_map(|r| {
                let from = NeedsFrom::parse(r.get(0)).ok()?;
                Some(SourceSetting {
                    from,
                    enabled: r.get(1),
                    loudness: Route::parse(r.get(2)).unwrap_or(default_setting(from).loudness),
                    scope: serde_json::from_value::<Scope>(r.get(3)).unwrap_or_default(),
                    live: from.live(),
                })
            })
            .collect();
        Ok(EVERY_SOURCE
            .into_iter()
            .map(|from| {
                kept.iter()
                    .find(|s| s.from == from)
                    .cloned()
                    .unwrap_or_else(|| default_setting(from))
            })
            .collect())
    }

    /// Keeps `settings`, as `by` changed them: all of them or none.
    pub async fn needs_sources_set(&self, settings: &[SourceSetting], by: ChangedBy) -> Result<()> {
        let mut client = self.pool().get().await?;
        let tx = client.transaction().await?;
        for setting in settings {
            let scope = serde_json::to_value(&setting.scope)?;
            tx.execute(
                "INSERT INTO needs_you_sources (kind, enabled, loudness, scope, changed_at, changed_by) \
                 VALUES ($1, $2, $3, $4, now(), $5) \
                 ON CONFLICT (kind) DO UPDATE SET enabled = $2, loudness = $3, scope = $4, \
                 changed_at = now(), changed_by = $5",
                &[
                    &setting.from.as_str(),
                    &setting.enabled,
                    &setting.loudness.as_str(),
                    &scope,
                    &by.as_str(),
                ],
            )
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Takes the read of `source` that is due at `now`, held from every
    /// other replica until `lease` (kept to the microsecond, as Postgres
    /// keeps it, so the marks find it): none when it isn't due, or another
    /// replica holds it.
    pub async fn poll_take(
        &self,
        source: &str,
        now: DateTime<Utc>,
        lease: DateTime<Utc>,
    ) -> Result<Option<Poll>> {
        let lease = lease.trunc_subsecs(6);
        let client = self.pool().get().await?;
        client
            .execute(
                "INSERT INTO needs_you_polls (source, next_at) VALUES ($1, $2) \
                 ON CONFLICT DO NOTHING",
                &[&source, &now],
            )
            .await?;
        Ok(client
            .query_opt(
                "UPDATE needs_you_polls SET lease_until = $3 \
                 WHERE source = $1 AND next_at <= $2 AND (lease_until IS NULL OR lease_until < $2) \
                 RETURNING cursor, failures",
                &[&source, &now, &lease],
            )
            .await?
            .map(|r| Poll {
                cursor: r.get(0),
                failures: r.get(1),
                lease,
            }))
    }

    /// The read of `source` taken as `poll` was done at `now`: it reads on
    /// from `cursor` at `next`, its failures cleared. False when its lease
    /// lapsed and another replica took it.
    pub async fn poll_done(
        &self,
        source: &str,
        poll: &Poll,
        cursor: &serde_json::Value,
        next: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Result<bool> {
        let client = self.pool().get().await?;
        let kept = client
            .execute(
                "UPDATE needs_you_polls SET cursor = $3, next_at = $4, looked_at = $5, \
                 failures = 0, lease_until = NULL WHERE source = $1 AND lease_until = $2",
                &[&source, &poll.lease, cursor, &next, &now],
            )
            .await?;
        Ok(kept == 1)
    }

    /// The read of `source` taken as `poll` failed: it is tried again at
    /// `next`, from the cursor it had, one more failure counted. False
    /// when its lease lapsed and another replica took it.
    pub async fn poll_failed(
        &self,
        source: &str,
        poll: &Poll,
        next: DateTime<Utc>,
    ) -> Result<bool> {
        let client = self.pool().get().await?;
        let kept = client
            .execute(
                "UPDATE needs_you_polls SET next_at = $3, failures = failures + 1, \
                 lease_until = NULL WHERE source = $1 AND lease_until = $2",
                &[&source, &poll.lease, &next],
            )
            .await?;
        Ok(kept == 1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;
    use serde_json::json;
    use workforce_postgres::test_support::with_test_pool;

    #[tokio::test]
    async fn a_source_is_read_by_one_replica_and_a_lapsed_lease_marks_nothing() {
        with_test_pool(crate::store::build_pool, |pool| async move {
            let one = DeskStore::with_pool(pool.clone()).await.unwrap();
            let two = DeskStore::with_pool(pool).await.unwrap();
            let now = Utc::now();
            let lease = now + Duration::minutes(10);
            let (a, b) = tokio::join!(
                one.poll_take("email", now, lease),
                two.poll_take("email", now, lease)
            );
            let taken: Vec<Poll> = [a.unwrap(), b.unwrap()].into_iter().flatten().collect();
            assert_eq!(taken.len(), 1, "one replica takes it");
            let poll = &taken[0];
            assert_eq!((poll.cursor.clone(), poll.failures), (json!({}), 0));
            assert!(one.poll_take("email", now, lease).await.unwrap().is_none());

            let soon = now + Duration::minutes(1);
            assert!(one.poll_failed("email", poll, soon).await.unwrap());
            assert!(
                one.poll_take("email", now, lease).await.unwrap().is_none(),
                "not due before its next look"
            );
            let retried = one
                .poll_take("email", soon, soon + Duration::minutes(10))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(retried.failures, 1);

            let later = soon + Duration::minutes(30);
            let retaken = two
                .poll_take("email", later, later + Duration::minutes(10))
                .await
                .unwrap()
                .expect("a lapsed lease is taken again");
            let cursor = json!({"work": {"validity": 7, "uid": 42}});
            assert!(
                !one.poll_done("email", &retried, &cursor, later, later)
                    .await
                    .unwrap(),
                "a replica whose lease lapsed marks nothing"
            );
            let next = later + Duration::minutes(5);
            assert!(two
                .poll_done("email", &retaken, &cursor, next, later)
                .await
                .unwrap());
            let read = two
                .poll_take("email", next, next + Duration::minutes(10))
                .await
                .unwrap()
                .unwrap();
            assert_eq!((read.cursor, read.failures), (cursor, 0));
            assert!(
                two.poll_take("slack", now, lease).await.unwrap().is_some(),
                "each source is its own"
            );
        })
        .await;
    }
}
