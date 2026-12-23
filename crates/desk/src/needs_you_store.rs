//! What the person's Needs you list keeps in Postgres beyond its items
//! (DW-972 §4.1): when each item reminds them next, taken by one replica at
//! a time; each boss's morning roundup, taken once a day; and where the
//! list looks. Every write is guarded so a late or second replica changes
//! nothing.

use chrono::{DateTime, NaiveDate, Utc};
use eyre::Result;
use uuid::Uuid;
use workforce_common::oversight::Route;

use crate::needs_you::{default_setting, NeedsFrom, Scope, SourceSetting, EVERY_SOURCE};
use crate::open_item::OpenItem;
use crate::open_item_store::{item, COLUMNS};
use crate::store::DeskStore;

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
}
