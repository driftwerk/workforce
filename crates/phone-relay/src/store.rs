//! What the copies of the relay agree on, in Postgres: which one each
//! computer is connected to, whose passes open its room, and how many
//! connections were tried this minute. Every time is the database's, so the
//! copies' own clocks never matter.
//!
//! A pass is only ever compared as its hash, inside Postgres. How long that
//! takes says nothing about the pass: it is 32 random bytes, and nobody can
//! choose what they hash to.

use std::collections::HashSet;
use std::future::Future;
use std::time::Duration;

use async_trait::async_trait;
use tokio_postgres::Row;
use uuid::Uuid;
use workforce_phone_link::envelope::{PassHash, Reason};
use workforce_phone_link::{RoomId, Who};
use workforce_postgres::{
    MigrationRun, MigrationRunner, MigrationSet, PostgresConfig, PostgresError, PostgresPool,
};

mod embedded {
    refinery::embed_migrations!("migrations");
}

const SCHEMA: &str = "phone_relay";
const SEARCH_PATH: &str = "SET search_path TO phone_relay, public";
/// How long one question may take, on both ends of its connection.
const ANSWER_WITHIN: Duration = Duration::from_secs(5);
const STATEMENT_TIMEOUT: &str = "SET statement_timeout TO '5s'";

/// Whether a stored pass still opens its room.
const OPENS: &str = "(p.expires_at IS NULL OR (NOT p.used AND p.expires_at > now()))";
/// The room, held at this epoch until the statement ends: nothing is done for
/// a computer that has since connected again.
const HELD: &str =
    "held AS (SELECT room FROM relay_rooms WHERE room = $1 AND epoch = $2 FOR SHARE)";

struct Migrations;

#[async_trait]
impl MigrationRun for Migrations {
    async fn run(&self, client: &mut tokio_postgres::Client) -> Result<(), PostgresError> {
        workforce_postgres::run_embedded(embedded::migrations::runner(), client).await
    }
}

/// A room as one computer's connection holds it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Holding {
    pub room: RoomId,
    pub epoch: i64,
}

/// Where a computer is connected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Location {
    pub copy: String,
    pub epoch: i64,
}

/// How many passes one room may have.
#[derive(Debug, Clone, Copy)]
pub struct PassLimits {
    pub phones: u32,
    pub offers: u32,
    pub offer_lasts: Duration,
}

#[derive(Clone)]
pub struct Store {
    pool: PostgresPool,
}

impl Store {
    /// Opens the database, bringing its tables up to date first.
    pub async fn open(config: &PostgresConfig) -> Result<Self, PostgresError> {
        let migrating =
            PostgresPool::from_config_with_session_init(&config.small(), &[SEARCH_PATH])?;
        MigrationRunner::run(
            &migrating,
            &[MigrationSet::new(SCHEMA, Box::new(Migrations))],
        )
        .await?;
        PostgresPool::from_config_with_session_init(config, &[SEARCH_PATH, STATEMENT_TIMEOUT])
            .map(|pool| Self { pool })
    }

    /// Gives `room` to `copy`, whoever had it: the computer has just proved it
    /// is its own. Its epoch, unless an even newer connection has it already.
    pub async fn claim(&self, room: RoomId, copy: &str, lease: Duration) -> Result<i64, Reason> {
        self.row(
            "claim a room",
            "INSERT INTO relay_rooms (room, copy, epoch, lease_until) \
             VALUES ($1, $2, nextval('relay_epochs'), now() + make_interval(secs => $3)) \
             ON CONFLICT (room) DO UPDATE SET copy = EXCLUDED.copy, epoch = EXCLUDED.epoch, \
                 lease_until = EXCLUDED.lease_until \
             WHERE relay_rooms.epoch < EXCLUDED.epoch \
             RETURNING epoch",
            &[&room.0.as_slice(), &copy, &lease.as_secs_f64()],
        )
        .await?
        .map(|row| row.get(0))
        .ok_or(Reason::Replaced)
    }

    /// Leases the rooms for this much longer from now, or gives them up with
    /// no time at all. The rooms still held as given.
    pub async fn lease(
        &self,
        held: &[Holding],
        lease: Duration,
    ) -> Result<HashSet<RoomId>, Reason> {
        let rooms: Vec<&[u8]> = held.iter().map(|held| held.room.0.as_slice()).collect();
        let epochs: Vec<i64> = held.iter().map(|held| held.epoch).collect();
        let rows = self
            .rows(
                "renew the leases",
                "UPDATE relay_rooms r SET lease_until = now() + make_interval(secs => $3) \
                 FROM unnest($1::bytea[], $2::bigint[]) AS held (room, epoch) \
                 WHERE r.room = held.room AND r.epoch = held.epoch \
                 RETURNING r.room",
                &[&rooms, &epochs, &lease.as_secs_f64()],
            )
            .await?;
        Ok(rows
            .iter()
            .filter_map(|row| row.get::<_, &[u8]>(0).try_into().ok().map(RoomId))
            .collect())
    }

    /// Whose passes open `room`.
    pub async fn passes(&self, room: RoomId) -> Result<Vec<Who>, Reason> {
        let rows = self
            .rows(
                "list a room's passes",
                &format!("SELECT kind, id FROM relay_passes p WHERE room = $1 AND {OPENS}"),
                &[&room.0.as_slice()],
            )
            .await?;
        Ok(rows
            .iter()
            .map(|row| match row.get::<_, &str>(0) {
                OFFER => Who::Offer(row.get(1)),
                _ => Who::Phone(row.get(1)),
            })
            .collect())
    }

    /// Lets `who` into the room with `pass`. An offer registered before is
    /// left as it was: neither its time nor its one use comes back.
    pub async fn register(
        &self,
        held: Holding,
        who: Who,
        pass: PassHash,
        limits: PassLimits,
    ) -> Result<(), Reason> {
        let (kind, id) = parts(who);
        let (most, lasts) = match who {
            Who::Phone(_) => (limits.phones, None),
            Who::Offer(_) => (limits.offers, Some(limits.offer_lasts.as_secs_f64())),
        };
        let row = self
            .one(
                "register a pass",
                &format!(
                    "WITH {HELD}, \
                     others AS (SELECT count(*) < $7 AS fits FROM relay_passes p \
                         WHERE room = $1 AND kind = $3 AND id <> $4 AND {OPENS}), \
                     kept AS (INSERT INTO relay_passes AS p (room, kind, id, pass, expires_at) \
                         SELECT room, $3, $4, $5, now() + make_interval(secs => $6) \
                         FROM held, others WHERE fits \
                         ON CONFLICT (room, kind, id) DO UPDATE SET pass = EXCLUDED.pass \
                         WHERE p.expires_at IS NULL OR (p.pass = EXCLUDED.pass AND {OPENS}) \
                         RETURNING 1) \
                     SELECT EXISTS (SELECT FROM held), fits, EXISTS (SELECT FROM kept) \
                     FROM others"
                ),
                &[
                    &held.room.0.as_slice(),
                    &held.epoch,
                    &kind,
                    &id,
                    &pass.as_bytes().as_slice(),
                    &lasts,
                    &i64::from(most),
                ],
            )
            .await?;
        match (row.get(0), row.get(1), row.get(2)) {
            (_, _, true) => Ok(()),
            (false, _, _) => Err(Reason::Replaced),
            (_, false, _) => Err(Reason::Full),
            _ => Err(Reason::Refused),
        }
    }

    /// Refuses `who` from now on.
    pub async fn remove(&self, held: Holding, who: Who) -> Result<(), Reason> {
        let (kind, id) = parts(who);
        let row = self
            .one(
                "remove a pass",
                &format!(
                    "WITH {HELD}, \
                     gone AS (DELETE FROM relay_passes p USING held \
                         WHERE p.room = held.room AND p.kind = $3 AND p.id = $4) \
                     SELECT EXISTS (SELECT FROM held)"
                ),
                &[&held.room.0.as_slice(), &held.epoch, &kind, &id],
            )
            .await?;
        row.get::<_, bool>(0).then_some(()).ok_or(Reason::Replaced)
    }

    /// Where the computer is that lets `who` in with `pass`. An offer is not
    /// used up by this.
    pub async fn find(&self, room: RoomId, who: Who, pass: PassHash) -> Result<Location, Reason> {
        let (kind, id) = parts(who);
        let row = self
            .row(
                "look for a pass",
                &format!(
                    "SELECT r.copy, r.epoch, r.lease_until > now() \
                     FROM relay_passes p JOIN relay_rooms r USING (room) \
                     WHERE p.room = $1 AND p.kind = $2 AND p.id = $3 AND p.pass = $4 AND {OPENS}"
                ),
                &[&room.0.as_slice(), &kind, &id, &pass.as_bytes().as_slice()],
            )
            .await?
            .ok_or(Reason::Refused)?;
        row.get::<_, bool>(2)
            .then(|| Location {
                copy: row.get(0),
                epoch: row.get(1),
            })
            .ok_or(Reason::Away)
    }

    /// Lets `who` in with `pass`, once for an offer, to the computer that
    /// holds the room as given.
    pub async fn admit(&self, held: Holding, who: Who, pass: PassHash) -> Result<(), Reason> {
        let (kind, id) = parts(who);
        let row = self
            .one(
                "admit a phone",
                &format!(
                    "WITH {HELD}, \
                     admitted AS (UPDATE relay_passes p SET used = p.expires_at IS NOT NULL \
                         FROM held WHERE p.room = held.room AND p.kind = $3 AND p.id = $4 \
                         AND p.pass = $5 AND {OPENS} RETURNING 1) \
                     SELECT EXISTS (SELECT FROM held), EXISTS (SELECT FROM admitted)"
                ),
                &[
                    &held.room.0.as_slice(),
                    &held.epoch,
                    &kind,
                    &id,
                    &pass.as_bytes().as_slice(),
                ],
            )
            .await?;
        match (row.get(0), row.get(1)) {
            (_, true) => Ok(()),
            (false, _) => Err(Reason::Away),
            _ => Err(Reason::Refused),
        }
    }

    /// Counts one more attempt of `subject`: how many there were this minute,
    /// and how long the minute still lasts.
    pub async fn attempt(&self, subject: &[u8; 32]) -> Result<(i32, Duration), Reason> {
        let row = self
            .one(
                "count an attempt",
                "INSERT INTO relay_attempts AS a (subject, minute, attempts) \
                 VALUES ($1, date_trunc('minute', now()), 1) \
                 ON CONFLICT (subject, minute) DO UPDATE SET attempts = a.attempts + 1 \
                 RETURNING attempts, \
                     extract(epoch FROM minute + interval '1 minute' - now())::float8",
                &[&subject.as_slice()],
            )
            .await?;
        Ok((
            row.get(0),
            Duration::try_from_secs_f64(row.get(1)).unwrap_or_default(),
        ))
    }

    /// Deletes what is of no more use: past minutes, offers long expired, and
    /// the rooms of computers that have been away for a day with no phone, or
    /// for 90 with one. Those register their phones again if they come back.
    pub async fn sweep(&self) -> Result<(), Reason> {
        self.ask("sweep", async {
            self.pool
                .get()
                .await?
                .batch_execute(
                    "DELETE FROM relay_attempts WHERE minute < now() - interval '2 minutes'; \
                     DELETE FROM relay_passes WHERE expires_at < now() - interval '1 hour'; \
                     DELETE FROM relay_rooms r WHERE lease_until < now() - interval '1 day' \
                         AND (lease_until < now() - interval '90 days' \
                             OR NOT EXISTS (SELECT FROM relay_passes p WHERE p.room = r.room));",
                )
                .await
                .map_err(PostgresError::from)
        })
        .await
    }

    async fn rows(
        &self,
        what: &str,
        statement: &str,
        values: &[&(dyn tokio_postgres::types::ToSql + Sync)],
    ) -> Result<Vec<Row>, Reason> {
        self.ask(what, async {
            let connection = self.pool.get().await?;
            Ok(connection.query(statement, values).await?)
        })
        .await
    }

    async fn row(
        &self,
        what: &str,
        statement: &str,
        values: &[&(dyn tokio_postgres::types::ToSql + Sync)],
    ) -> Result<Option<Row>, Reason> {
        self.rows(what, statement, values)
            .await
            .map(|rows| rows.into_iter().next())
    }

    /// Of a statement that always answers one row.
    async fn one(
        &self,
        what: &str,
        statement: &str,
        values: &[&(dyn tokio_postgres::types::ToSql + Sync)],
    ) -> Result<Row, Reason> {
        self.row(what, statement, values)
            .await?
            .ok_or(Reason::Unavailable)
    }

    async fn ask<T>(
        &self,
        what: &str,
        answer: impl Future<Output = Result<T, PostgresError>>,
    ) -> Result<T, Reason> {
        let answer = tokio::time::timeout(ANSWER_WITHIN, answer)
            .await
            .unwrap_or_else(|_| Err(PostgresError::Pool("no answer in time".into())));
        answer.map_err(|error| {
            tracing::warn!(%error, "the relay couldn't {what}");
            Reason::Unavailable
        })
    }
}

const PHONE: &str = "phone";
const OFFER: &str = "offer";

fn parts(who: Who) -> (&'static str, Uuid) {
    match who {
        Who::Phone(id) => (PHONE, id),
        Who::Offer(id) => (OFFER, id),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, OnceLock};

    use workforce_phone_link::Secret;
    use workforce_postgres::test_support::with_test_pool;

    use super::*;

    const LEASE: Duration = Duration::from_secs(30);
    const ROOM: RoomId = RoomId([1; 32]);
    const LIMITS: PassLimits = PassLimits {
        phones: 2,
        offers: 1,
        offer_lasts: Duration::from_secs(120),
    };

    async fn with_store<F, Fut>(test: F)
    where
        F: FnOnce(Store) -> Fut,
        Fut: Future<Output = ()>,
    {
        let config = Arc::new(OnceLock::new());
        let given = Arc::clone(&config);
        with_test_pool(
            move |config| {
                given.set(config.clone()).unwrap();
                PostgresPool::from_config(config)
            },
            |_| async move { test(Store::open(config.get().unwrap()).await.unwrap()).await },
        )
        .await;
    }

    async fn claimed(store: &Store, copy: &str) -> Holding {
        Holding {
            room: ROOM,
            epoch: store.claim(ROOM, copy, LEASE).await.unwrap(),
        }
    }

    fn phone() -> (Who, PassHash) {
        let pass = PassHash::of_phone(&Secret::generate());
        (Who::Phone(Uuid::new_v4()), pass)
    }

    fn offer() -> (Who, PassHash) {
        let pass = PassHash::of_offer(&Secret::generate());
        (Who::Offer(Uuid::new_v4()), pass)
    }

    #[tokio::test]
    async fn the_newest_claim_holds_the_room_and_only_it_is_renewed() {
        with_store(|store| async move {
            let old = claimed(&store, "a").await;
            let (who, pass) = phone();
            store.register(old, who, pass, LIMITS).await.unwrap();
            let new = claimed(&store, "b").await;
            assert!(new.epoch > old.epoch);
            assert!(store.lease(&[old], LEASE).await.unwrap().is_empty());
            assert_eq!(
                store.lease(&[new], LEASE).await.unwrap(),
                HashSet::from([ROOM])
            );
            let at = Location {
                copy: "b".into(),
                epoch: new.epoch,
            };
            assert_eq!(store.find(ROOM, who, pass).await, Ok(at));

            store.lease(&[old], Duration::ZERO).await.unwrap();
            assert!(
                store.find(ROOM, who, pass).await.is_ok(),
                "an old connection's end gives up nothing"
            );
            store.lease(&[new], Duration::ZERO).await.unwrap();
            assert_eq!(store.find(ROOM, who, pass).await, Err(Reason::Away));
        })
        .await;
    }

    #[tokio::test]
    async fn a_replaced_connection_changes_no_pass() {
        with_store(|store| async move {
            let old = claimed(&store, "a").await;
            let (who, pass) = phone();
            store.register(old, who, pass, LIMITS).await.unwrap();
            let new = claimed(&store, "a").await;
            let (stranger, strange) = phone();
            let late = store.register(old, stranger, strange, LIMITS).await;
            assert_eq!(late, Err(Reason::Replaced));
            assert_eq!(store.remove(old, who).await, Err(Reason::Replaced));
            assert_eq!(store.admit(old, who, pass).await, Err(Reason::Away));
            assert_eq!(store.passes(ROOM).await, Ok(vec![who]));
            assert_eq!(store.admit(new, who, pass).await, Ok(()));
            assert_eq!(store.remove(new, who).await, Ok(()));
            assert_eq!(store.admit(new, who, pass).await, Err(Reason::Refused));
        })
        .await;
    }

    #[tokio::test]
    async fn an_offer_opens_once_and_registering_it_again_renews_nothing() {
        with_store(|store| async move {
            let held = claimed(&store, "a").await;
            let (who, pass) = offer();
            store.register(held, who, pass, LIMITS).await.unwrap();
            assert_eq!(store.register(held, who, pass, LIMITS).await, Ok(()));
            let (_, other) = offer();
            assert_eq!(
                store.register(held, who, other, LIMITS).await,
                Err(Reason::Refused),
                "its pass can't be changed"
            );
            let (first, second) =
                tokio::join!(store.admit(held, who, pass), store.admit(held, who, pass));
            assert!(first.is_ok() != second.is_ok(), "{first:?} {second:?}");
            assert_eq!(
                store.register(held, who, pass, LIMITS).await,
                Err(Reason::Refused)
            );

            let (late, pass) = offer();
            let gone = PassLimits {
                offer_lasts: Duration::ZERO,
                ..LIMITS
            };
            store.register(held, late, pass, gone).await.unwrap();
            assert_eq!(store.admit(held, late, pass).await, Err(Reason::Refused));
            assert_eq!(store.find(ROOM, late, pass).await, Err(Reason::Refused));
            assert_eq!(
                store.register(held, late, pass, LIMITS).await,
                Err(Reason::Refused)
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_room_has_so_many_passes_and_a_phone_may_change_its_own() {
        with_store(|store| async move {
            let held = claimed(&store, "a").await;
            let ((first, pass), (second, _), (third, _)) = (phone(), phone(), phone());
            for who in [first, second] {
                store.register(held, who, pass, LIMITS).await.unwrap();
            }
            let full = store.register(held, third, pass, LIMITS).await;
            assert_eq!(full, Err(Reason::Full));
            let (_, changed) = phone();
            store.register(held, first, changed, LIMITS).await.unwrap();
            assert_eq!(store.admit(held, first, pass).await, Err(Reason::Refused));
            assert_eq!(store.admit(held, first, changed).await, Ok(()));
            let (code, pass) = offer();
            store.register(held, code, pass, LIMITS).await.unwrap();
            store.admit(held, code, pass).await.unwrap();
            let (code, pass) = offer();
            assert_eq!(
                store.register(held, code, pass, LIMITS).await,
                Ok(()),
                "a used offer takes no place"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn only_what_is_of_no_use_is_swept() {
        with_store(|store| async move {
            let held = claimed(&store, "a").await;
            let ((who, pass), (code, secret)) = (phone(), offer());
            store.register(held, who, pass, LIMITS).await.unwrap();
            store.register(held, code, secret, LIMITS).await.unwrap();
            assert_eq!(store.attempt(&[7; 32]).await.unwrap().0, 1);
            store.sweep().await.unwrap();
            assert_eq!(store.passes(ROOM).await.unwrap().len(), 2);
            assert_eq!(store.attempt(&[7; 32]).await.unwrap().0, 2);

            let counted = || async {
                let of = "SELECT (SELECT count(*) FROM relay_rooms), \
                          (SELECT count(*) FROM relay_passes), \
                          (SELECT count(*) FROM relay_attempts)";
                let row = store.one("count", of, &[]).await.unwrap();
                (row.get(0), row.get(1), row.get(2))
            };
            assert_eq!(counted().await, (1_i64, 2_i64, 1_i64));
            let age = |table: &str, column: &str, by: &str| {
                let store = store.clone();
                let statement = format!("UPDATE {table} SET {column} = {column} - interval '{by}'");
                async move {
                    store.rows("age", &statement, &[]).await.unwrap();
                    store.sweep().await.unwrap();
                }
            };
            age("relay_attempts", "minute", "5 minutes").await;
            age("relay_passes", "expires_at", "2 hours").await;
            assert_eq!(counted().await, (1, 1, 0));
            age("relay_rooms", "lease_until", "2 days").await;
            assert_eq!(counted().await, (1, 1, 0), "it has a phone");
            let stranger = store.claim(RoomId([2; 32]), "a", LEASE).await;
            assert!(stranger.is_ok());
            assert_eq!(counted().await, (2, 1, 0));
            age("relay_rooms", "lease_until", "2 days").await;
            assert_eq!(counted().await, (1, 1, 0), "it had none");
            age("relay_rooms", "lease_until", "91 days").await;
            assert_eq!(counted().await, (0, 0, 0));
            assert!(claimed(&store, "a").await.epoch > held.epoch);
        })
        .await;
    }
}
