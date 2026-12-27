//! A boss's update state in Postgres (`boss_update_state`): what it is
//! gathering, when it last told the person, and what each session's
//! account said then; an update written is kept before it goes out, so a
//! restart neither loses it nor posts it twice.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use eyre::Result;
use uuid::Uuid;

use crate::crew::Extras;
use crate::store::DeskStore;
use crate::update::{Pending, Told, UpdateState};

impl DeskStore {
    /// `boss`'s update state, begun at `now` when it has none.
    pub async fn update_state(&self, boss: &str, now: DateTime<Utc>) -> Result<UpdateState> {
        let client = self.pool().get().await?;
        client
            .execute(
                "INSERT INTO boss_update_state (boss, since, roundup_at) VALUES ($1, $2, $2) \
                 ON CONFLICT (boss) DO NOTHING",
                &[&boss, &now],
            )
            .await?;
        let r = client
            .query_one(
                "SELECT boss, since, gather_since, result, last_update_at, unread, told, pending, \
                   away_since, routed_at, roundup_at \
                 FROM boss_update_state WHERE boss = $1",
                &[&boss],
            )
            .await?;
        let told: HashMap<Uuid, Told> = serde_json::from_value(r.try_get(6)?).unwrap_or_default();
        let pending: Option<serde_json::Value> = r.try_get(7)?;
        Ok(UpdateState {
            boss: r.try_get(0)?,
            since: r.try_get(1)?,
            gather_since: r.try_get(2)?,
            result: r.try_get(3)?,
            last_update_at: r.try_get(4)?,
            unread: u32::try_from(r.try_get::<_, i32>(5)?).unwrap_or(0),
            told,
            pending: pending.and_then(|p| match serde_json::from_value(p) {
                Ok(p) => Some(p),
                Err(e) => {
                    tracing::warn!(error = %e, "a pending update couldn't be read; gathered again");
                    None
                }
            }),
            away_since: r.try_get(8)?,
            routed_at: r.try_get(9)?,
            roundup_at: r.try_get(10)?,
        })
    }

    /// Starts gathering `boss`'s update at `at` unless it already is; a
    /// `result` in it makes it go sooner.
    pub async fn update_gather(&self, boss: &str, at: DateTime<Utc>, result: bool) -> Result<()> {
        let client = self.pool().get().await?;
        client
            .execute(
                "UPDATE boss_update_state SET gather_since = COALESCE(gather_since, $2), \
                   result = result OR $3 WHERE boss = $1",
                &[&boss, &at, &result],
            )
            .await?;
        Ok(())
    }

    /// Keeps `p` as `boss`'s update about to go out: a claim on another
    /// update goes with it, one on `p` stays.
    pub async fn update_pend(&self, boss: &str, p: &Pending) -> Result<()> {
        let client = self.pool().get().await?;
        let v = serde_json::to_value(p)?;
        client
            .execute(
                "UPDATE boss_update_state SET pending_id = $2, pending = $3, \
                   pending_claim = CASE WHEN pending_id = $2 THEN pending_claim END, \
                   pending_claimed_until = CASE WHEN pending_id = $2 THEN pending_claimed_until END \
                 WHERE boss = $1",
                &[&boss, &p.id, &v],
            )
            .await?;
        Ok(())
    }

    /// Claims `boss`'s pending update `pending` for `claim` to post, until
    /// `until`: whether this call took it. A sent update, another pending
    /// one, or one another claim holds isn't taken; a claim past its
    /// `until` holds nothing.
    pub async fn update_claim(
        &self,
        boss: &str,
        pending: Uuid,
        claim: Uuid,
        until: DateTime<Utc>,
    ) -> Result<bool> {
        let client = self.pool().get().await?;
        let n = client
            .execute(
                "UPDATE boss_update_state SET pending_claim = $3, pending_claimed_until = $4 \
                 WHERE boss = $1 AND pending_id = $2 AND pending->>'sent' IS NULL \
                   AND (pending_claimed_until IS NULL OR pending_claimed_until < now())",
                &[&boss, &pending, &claim, &until],
            )
            .await?;
        Ok(n == 1)
    }

    /// Lets go of `claim` on `boss`'s pending update `pending`, which it
    /// couldn't post: the next look takes it up.
    pub async fn update_unclaim(&self, boss: &str, pending: Uuid, claim: Uuid) -> Result<()> {
        let client = self.pool().get().await?;
        client
            .execute(
                "UPDATE boss_update_state SET pending_claim = NULL, pending_claimed_until = NULL \
                 WHERE boss = $1 AND pending_id = $2 AND pending_claim = $3",
                &[&boss, &pending, &claim],
            )
            .await?;
        Ok(())
    }

    /// `boss` told the person at `at`, with `told` what each session's
    /// account said then and `unread` its updates unread in a row: the
    /// gather starts again and nothing is pending.
    pub async fn update_sent(
        &self,
        boss: &str,
        at: DateTime<Utc>,
        told: &HashMap<Uuid, Told>,
        unread: u32,
    ) -> Result<()> {
        let client = self.pool().get().await?;
        let told = serde_json::to_value(told)?;
        let unread = i32::try_from(unread).unwrap_or(i32::MAX);
        client
            .execute(
                "UPDATE boss_update_state SET last_update_at = $2, told = $3, unread = $4, \
                   gather_since = NULL, result = false, pending_id = NULL, pending = NULL \
                 WHERE boss = $1",
                &[&boss, &at, &told, &unread],
            )
            .await?;
        Ok(())
    }

    /// What happened up to `at` was routed by `boss`'s cadence with no
    /// update going (it waits for the roundup, or for the person's asking):
    /// `told` what each session's account said then.
    pub async fn update_routed(
        &self,
        boss: &str,
        at: DateTime<Utc>,
        told: &HashMap<Uuid, Told>,
    ) -> Result<()> {
        let client = self.pool().get().await?;
        let told = serde_json::to_value(told)?;
        client
            .execute(
                "UPDATE boss_update_state SET routed_at = GREATEST(routed_at, $2), told = $3 \
                 WHERE boss = $1",
                &[&boss, &at, &told],
            )
            .await?;
        Ok(())
    }

    /// `boss`'s roundup of what happened up to `at` went, or was skipped
    /// as empty: the next says what happens after.
    pub async fn update_rounded(&self, boss: &str, at: DateTime<Utc>) -> Result<()> {
        let client = self.pool().get().await?;
        client
            .execute(
                "UPDATE boss_update_state SET roundup_at = GREATEST(roundup_at, $2) WHERE boss = $1",
                &[&boss, &at],
            )
            .await?;
        Ok(())
    }

    /// Drops `boss`'s pending update, which didn't go: it is gathered
    /// again.
    pub async fn update_unpend(&self, boss: &str) -> Result<()> {
        let client = self.pool().get().await?;
        client
            .execute(
                "UPDATE boss_update_state SET pending_id = NULL, pending = NULL WHERE boss = $1",
                &[&boss],
            )
            .await?;
        Ok(())
    }

    /// Stops gathering `boss`'s update: what it gathered says nothing now.
    /// When it last told the person stays as it was.
    pub async fn update_regather(&self, boss: &str, told: &HashMap<Uuid, Told>) -> Result<()> {
        let client = self.pool().get().await?;
        let told = serde_json::to_value(told)?;
        client
            .execute(
                "UPDATE boss_update_state SET gather_since = NULL, result = false, told = $2 \
                 WHERE boss = $1",
                &[&boss, &told],
            )
            .await?;
        Ok(())
    }

    /// The person is away from `boss`'s DM since `since`, unless they
    /// already were: the first time it is noticed is kept.
    pub async fn update_away(&self, boss: &str, since: DateTime<Utc>) -> Result<()> {
        let client = self.pool().get().await?;
        client
            .execute(
                "UPDATE boss_update_state SET away_since = COALESCE(away_since, $2) \
                 WHERE boss = $1",
                &[&boss, &since],
            )
            .await?;
        Ok(())
    }

    /// The person is back from the absence that began at `since`: whether
    /// this call ended it (a second caller, or one after a restart, finds
    /// it ended).
    pub async fn update_back(&self, boss: &str, since: DateTime<Utc>) -> Result<bool> {
        let client = self.pool().get().await?;
        let n = client
            .execute(
                "UPDATE boss_update_state SET away_since = NULL \
                 WHERE boss = $1 AND away_since = $2",
                &[&boss, &since],
            )
            .await?;
        Ok(n == 1)
    }

    /// Keeps a needs-you card held while the person types to `card.boss`,
    /// to go out by `card.post_by` at the latest, a restart or not.
    pub async fn card_hold(&self, card: &HeldCard) -> Result<()> {
        let client = self.pool().get().await?;
        client
            .execute(
                "INSERT INTO boss_held_cards (id, boss, item_id, text, extras, post_by) \
                 VALUES ($1, $2, $3, $4, $5, $6) ON CONFLICT (id) DO NOTHING",
                &[
                    &card.id,
                    &card.boss,
                    &card.item_id,
                    &card.text,
                    &serde_json::to_value(&card.extras)?,
                    &card.post_by,
                ],
            )
            .await?;
        Ok(())
    }

    /// Takes held card `id` to post it, for a minute: whether this call
    /// took it (another caller holds it, or it went). A post that fails
    /// or dies with the hub leaves it to be taken again once the minute
    /// is past.
    pub async fn card_take(&self, id: Uuid) -> Result<bool> {
        let client = self.pool().get().await?;
        let n = client
            .execute(
                "UPDATE boss_held_cards SET claimed_until = now() + interval '1 minute' \
                 WHERE id = $1 AND (claimed_until IS NULL OR claimed_until < now())",
                &[&id],
            )
            .await?;
        Ok(n == 1)
    }

    /// The open items `boss`'s held cards put to the person: a roundup
    /// leaves them to their cards, which come with its buttons.
    pub async fn cards_held_items(&self, boss: &str) -> Result<Vec<Uuid>> {
        let client = self.pool().get().await?;
        let rows = client
            .query(
                "SELECT item_id FROM boss_held_cards WHERE boss = $1 AND item_id IS NOT NULL",
                &[&boss],
            )
            .await?;
        Ok(rows.iter().filter_map(|r| r.get(0)).collect())
    }

    /// Held card `id` went out, or never will: forgotten.
    pub async fn card_done(&self, id: Uuid) -> Result<()> {
        let client = self.pool().get().await?;
        client
            .execute("DELETE FROM boss_held_cards WHERE id = $1", &[&id])
            .await?;
        Ok(())
    }

    /// The held cards due by `now`: those whose hold no live wait is left
    /// to end, as after a restart.
    pub async fn cards_due(&self, now: DateTime<Utc>) -> Result<Vec<HeldCard>> {
        let client = self.pool().get().await?;
        // A card a day past its time is no longer news: forgotten.
        let swept = client
            .execute(
                "DELETE FROM boss_held_cards WHERE post_by < $1::timestamptz - interval '1 day'",
                &[&now],
            )
            .await?;
        if swept > 0 {
            tracing::warn!(
                swept,
                "held needs-you a day past their time were forgotten unposted"
            );
        }
        let rows = client
            .query(
                "SELECT id, boss, item_id, text, extras, post_by FROM boss_held_cards \
                 WHERE post_by <= $1 AND (claimed_until IS NULL OR claimed_until < now()) \
                 ORDER BY post_by LIMIT 100",
                &[&now],
            )
            .await?;
        rows.iter().map(held_card).collect()
    }

    /// Every card held for `boss`, oldest first.
    pub async fn cards_held(&self, boss: &str) -> Result<Vec<HeldCard>> {
        let client = self.pool().get().await?;
        let rows = client
            .query(
                "SELECT id, boss, item_id, text, extras, post_by FROM boss_held_cards \
                 WHERE boss = $1 ORDER BY post_by",
                &[&boss],
            )
            .await?;
        rows.iter().map(held_card).collect()
    }
}

/// The held card `r` is, selected as `id, boss, item_id, text, extras,
/// post_by`.
fn held_card(r: &tokio_postgres::Row) -> Result<HeldCard> {
    Ok(HeldCard {
        id: r.try_get(0)?,
        boss: r.try_get(1)?,
        item_id: r.try_get(2)?,
        text: r.try_get(3)?,
        extras: serde_json::from_value(r.try_get(4)?).unwrap_or_else(|e| {
            tracing::warn!(error = %e, "a held needs-you's buttons couldn't be read: it goes without them");
            Extras::default()
        }),
        post_by: r.try_get(5)?,
    })
}

/// A needs-you card held while the person types in its boss's DM.
#[derive(Debug, Clone, PartialEq)]
pub struct HeldCard {
    pub id: Uuid,
    pub boss: String,
    /// The open item it puts to the person, while it has one.
    pub item_id: Option<Uuid>,
    pub text: String,
    pub extras: Extras,
    /// When it goes out at the latest.
    pub post_by: DateTime<Utc>,
}
