//! What this engine owes the bosses on other hubs it is linked to (DW-868,
//! H11), in Postgres (`boss_outbox`): each notice for a link's boss, written
//! with the change it reports, its words already put together under the
//! grant's Sees and its secrets hidden. It is sent up the link's uplink, and
//! sent again, until the boss's hub acks it; and kept no longer than
//! [`ACKED_KEPT`] once acked, or [`OWED_KEPT`] (at most [`OWED_MOST`] a
//! link) while it isn't.
//!
//! A notice's id is its frame's: made from its link and its dedupe key, so
//! the same notice recorded again, by a retry or by another replica, is the
//! same row and the same frame, and the boss's hub keeps it once.

use chrono::{DateTime, Duration, Utc};
use eyre::Result;
use tokio_postgres::{GenericClient, Row};
use uuid::Uuid;

use crate::grant::Sees;
use crate::store::DeskStore;

/// How long an acked notice is kept: a record of what left this engine.
pub const ACKED_KEPT: Duration = Duration::days(1);
/// How long a notice no hub acked is kept to send again.
pub const OWED_KEPT: Duration = Duration::days(7);
/// The most notices one link is owed: past it, its oldest go.
pub const OWED_MOST: i64 = 1_000;
/// The wait before a notice sent and not acked goes again, doubling with
/// each try up to [`RESEND_MOST`].
pub const RESEND_FIRST: Duration = Duration::seconds(30);
pub const RESEND_MOST: Duration = Duration::minutes(30);

/// The kind of what is kept for a link's boss that is no notice for it: a
/// card it made for the person, which its hub puts before them. It is
/// about `card:<the card's id here>`.
pub const CARD: &str = "card";

/// A notice for the boss of `link`, as it is recorded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outgoing {
    pub link: Uuid,
    pub kind: String,
    pub about: Option<String>,
    /// What makes it one notice however often it is recorded.
    pub dedupe: String,
    pub text: String,
    /// The grant's Sees its text was put together under.
    pub sees: Sees,
    pub at: DateTime<Utc>,
}

impl Outgoing {
    /// Its frame's id.
    pub fn id(&self) -> Uuid {
        Uuid::new_v5(&self.link, self.dedupe.as_bytes())
    }
}

/// A notice not yet acked, as kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Owed {
    pub seq: i64,
    pub id: Uuid,
    pub link: Uuid,
    pub kind: String,
    pub about: Option<String>,
    pub text: String,
    pub sees: Sees,
    pub at: DateTime<Utc>,
    pub tries: i32,
}

impl Owed {
    /// The id here of the card it is, when it is one.
    pub fn card(&self) -> Option<&str> {
        (self.kind == CARD)
            .then(|| self.about.as_deref()?.strip_prefix("card:"))
            .flatten()
    }
}

/// What a prune let go: acked notices, and ones no hub acked.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Pruned {
    pub acked: u64,
    pub unacked: u64,
}

/// Records `n` on `client`, in the transaction of the change it reports
/// when there is one: whether it is new.
pub async fn put(client: &(impl GenericClient + Sync), n: &Outgoing) -> Result<bool> {
    Ok(client
        .execute(
            "INSERT INTO boss_outbox (id, link, kind, about, text, sees, at) \
             VALUES ($1, $2, $3, $4, $5, $6, $7) ON CONFLICT (id) DO NOTHING",
            &[
                &n.id(),
                &n.link,
                &n.kind,
                &n.about,
                &workforce_common::financial::masked_text(&n.text),
                &n.sees.as_str(),
                &n.at,
            ],
        )
        .await?
        == 1)
}

/// Whether `n` is recorded, as `client` reads it, acked or not.
pub async fn has(client: &(impl GenericClient + Sync), n: &Outgoing) -> Result<bool> {
    Ok(client
        .query_opt("SELECT 1 FROM boss_outbox WHERE id = $1", &[&n.id()])
        .await?
        .is_some())
}

fn owed(r: &Row) -> Result<Owed> {
    Ok(Owed {
        seq: r.try_get("seq")?,
        id: r.try_get("id")?,
        link: r.try_get("link")?,
        kind: r.try_get("kind")?,
        about: r.try_get("about")?,
        text: r.try_get("text")?,
        // A Sees this engine can't read is taken at its widest: it goes
        // only where everything is shown.
        sees: Sees::parse(r.try_get("sees")?).unwrap_or(Sees::Everything),
        at: r.try_get("at")?,
        tries: r.try_get("tries")?,
    })
}

impl DeskStore {
    /// [`put`], on its own.
    pub async fn outbox_put(&self, n: &Outgoing) -> Result<bool> {
        put(&**self.pool().get().await?, n).await
    }

    /// The notices `link` is owed that are due by `now`, oldest first, at
    /// most `most`.
    pub async fn outbox_due(&self, link: Uuid, now: DateTime<Utc>, most: i64) -> Result<Vec<Owed>> {
        let client = self.pool().get().await?;
        client
            .query(
                "SELECT seq, id, link, kind, about, text, sees, at, tries FROM boss_outbox \
                 WHERE acked_at IS NULL AND link = $1 AND next_at <= $2 \
                 ORDER BY seq LIMIT $3",
                &[&link, &now, &most],
            )
            .await?
            .iter()
            .map(owed)
            .collect()
    }

    /// Notes `ids` sent at `now`: each is due again past its next wait,
    /// unless it is acked first.
    pub async fn outbox_sent(&self, ids: &[Uuid], now: DateTime<Utc>) -> Result<()> {
        let client = self.pool().get().await?;
        client
            .execute(
                "UPDATE boss_outbox SET tries = tries + 1, \
                 next_at = $2::timestamptz + make_interval(secs => LEAST($3 * power(2, LEAST(tries, 20)), $4)) \
                 WHERE id = ANY($1) AND acked_at IS NULL",
                &[
                    &ids,
                    &now,
                    &(RESEND_FIRST.num_seconds() as f64),
                    &(RESEND_MOST.num_seconds() as f64),
                ],
            )
            .await?;
        Ok(())
    }

    /// Makes everything `links` are owed due at `now`, its waits begun
    /// again: a new socket carries them.
    pub async fn outbox_again(&self, links: &[Uuid], now: DateTime<Utc>) -> Result<()> {
        let client = self.pool().get().await?;
        client
            .execute(
                "UPDATE boss_outbox SET next_at = $2, tries = 0 \
                 WHERE acked_at IS NULL AND link = ANY($1)",
                &[&links, &now],
            )
            .await?;
        Ok(())
    }

    /// Marks `ids` of `link` acked at `now`: how many were owed.
    pub async fn outbox_acked(&self, link: Uuid, ids: &[Uuid], now: DateTime<Utc>) -> Result<u64> {
        let client = self.pool().get().await?;
        Ok(client
            .execute(
                "UPDATE boss_outbox SET acked_at = $3 \
                 WHERE link = $1 AND id = ANY($2) AND acked_at IS NULL",
                &[&link, &ids, &now],
            )
            .await?)
    }

    /// Lets go of `ids` of `link`, never to be sent: those that were owed.
    pub async fn outbox_drop(&self, link: Uuid, ids: &[Uuid]) -> Result<Vec<Owed>> {
        let client = self.pool().get().await?;
        client
            .query(
                "DELETE FROM boss_outbox WHERE link = $1 AND id = ANY($2) AND acked_at IS NULL \
                 RETURNING seq, id, link, kind, about, text, sees, at, tries",
                &[&link, &ids],
            )
            .await?
            .iter()
            .map(owed)
            .collect()
    }

    /// Lets go, at `now`, of what is past its keeping: every notice of a
    /// link not in `kept`, acked ones past [`ACKED_KEPT`], and owed ones
    /// past [`OWED_KEPT`] or beyond a link's newest [`OWED_MOST`].
    pub async fn outbox_prune(&self, kept: &[Uuid], now: DateTime<Utc>) -> Result<Pruned> {
        let client = self.pool().get().await?;
        let gone = client
            .query(
                "DELETE FROM boss_outbox WHERE link <> ALL($1) \
                 OR (acked_at IS NOT NULL AND acked_at < $2) \
                 OR (acked_at IS NULL AND made_at < $3) \
                 OR seq IN (SELECT seq FROM (SELECT seq, row_number() OVER \
                    (PARTITION BY link ORDER BY seq DESC) AS n FROM boss_outbox \
                    WHERE acked_at IS NULL) owed WHERE n > $4) \
                 RETURNING acked_at IS NULL",
                &[&kept, &(now - ACKED_KEPT), &(now - OWED_KEPT), &OWED_MOST],
            )
            .await?;
        gone.iter().try_fold(Pruned::default(), |p, r| {
            Ok(match r.try_get::<_, bool>(0)? {
                true => Pruned {
                    unacked: p.unacked + 1,
                    ..p
                },
                false => Pruned {
                    acked: p.acked + 1,
                    ..p
                },
            })
        })
    }
}

#[cfg(test)]
mod tests;
