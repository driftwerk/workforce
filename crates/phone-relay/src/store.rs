//! What the copies of the relay agree on, in Postgres: which one each
//! computer is connected to, whose passes open its room, and how much was
//! tried lately. Every time is the database's, so the copies' own clocks
//! never matter.
//!
//! A pass is only ever compared as its hash, inside Postgres. How long that
//! takes says nothing about the pass: it is 32 random bytes, and nobody can
//! choose what they hash to.

use std::collections::HashMap;
use std::time::Duration;

use async_trait::async_trait;
use tokio::time::{timeout_at, Instant};
use tokio_postgres::types::ToSql;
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
/// How long one question may take. Postgres is to give up on it a little
/// sooner, so that only a connection that went without a word is given up.
const ANSWER_WITHIN: Duration = Duration::from_secs(5);
const STATEMENT_TIMEOUT: &str = "SET statement_timeout TO '4s'";
const UNACKNOWLEDGED_WITHIN: Duration = Duration::from_secs(10);
/// How many rows one statement of a sweep deletes.
const SWEPT_AT_ONCE: usize = 500;
/// How many offers of one room are kept, those that are over included.
const OFFERS_KEPT: i64 = 512;

/// Whether a stored pass still opens its room.
const OPENS: &str = "(p.expires_at IS NULL OR (NOT p.used AND p.expires_at > now()))";

/// The room, held at this epoch until the statement ends: nothing is done for
/// a computer that has since connected again.
fn held(lock: &str) -> String {
    format!("held AS (SELECT room FROM relay_rooms WHERE room = $1 AND epoch = $2 FOR {lock})")
}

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
    /// Whether a phone has ever come to it.
    pub admitted: bool,
}

#[derive(Clone)]
pub struct Store {
    pool: PostgresPool,
    /// One connection that only renews leases, which nothing asked for
    /// elsewhere can then hold up.
    leases: PostgresPool,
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
        let pool = |pool_size| {
            let config = PostgresConfig {
                pool_size,
                unacknowledged_within: Some(UNACKNOWLEDGED_WITHIN),
                ..config.clone()
            };
            PostgresPool::from_config_with_session_init(&config, &[SEARCH_PATH, STATEMENT_TIMEOUT])
        };
        Ok(Self {
            pool: pool(config.pool_size)?,
            leases: pool(1)?,
        })
    }

    /// Whether a phone has ever come to `room`, when there is such a room.
    pub async fn admitted(&self, room: RoomId) -> Result<Option<bool>, Reason> {
        self.row(
            "look for a room",
            "SELECT admitted FROM relay_rooms WHERE room = $1",
            &[&room.0.as_slice()],
        )
        .await
        .map(|row| row.map(|row| row.get(0)))
    }

    /// Gives `room` to `copy`, whoever had it: the computer has just proved it
    /// is its own. Fails when an even newer connection has it already.
    pub async fn claim(
        &self,
        room: RoomId,
        copy: &str,
        lease: Duration,
    ) -> Result<Holding, Reason> {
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
        .map(|row| Holding {
            room,
            epoch: row.get(0),
        })
        .ok_or(Reason::Replaced)
    }

    /// Leases the rooms for this much longer from now. Those still held as
    /// given are in the answer, with whether a phone could come to each.
    pub async fn renew(
        &self,
        held: &[Holding],
        lease: Duration,
    ) -> Result<HashMap<RoomId, bool>, Reason> {
        let rooms: Vec<&[u8]> = held.iter().map(|held| held.room.0.as_slice()).collect();
        let epochs: Vec<i64> = held.iter().map(|held| held.epoch).collect();
        let rows = ask(
            &self.leases,
            "renew the leases",
            &format!(
                "UPDATE relay_rooms r SET lease_until = now() + make_interval(secs => $3) \
                 FROM unnest($1::bytea[], $2::bigint[]) AS held (room, epoch) \
                 WHERE r.room = held.room AND r.epoch = held.epoch \
                 RETURNING r.room, \
                     EXISTS (SELECT FROM relay_passes p WHERE p.room = r.room AND {OPENS})"
            ),
            &[&rooms, &epochs, &lease.as_secs_f64()],
        )
        .await?;
        Ok(rows
            .iter()
            .filter_map(|row| {
                let room = row.get::<_, &[u8]>(0).try_into().ok().map(RoomId)?;
                Some((room, row.get(1)))
            })
            .collect())
    }

    /// Ends the lease of a room, unless a newer connection has it.
    pub async fn give_up(&self, held: Holding) -> Result<(), Reason> {
        self.rows(
            "give up a room",
            "UPDATE relay_rooms SET lease_until = now() WHERE room = $1 AND epoch = $2",
            &[&held.room.0.as_slice(), &held.epoch],
        )
        .await
        .map(|_| ())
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

    /// Lets `who` into the room with `pass`, as one of `most` of its kind, and
    /// an offer for as long as it `lasts`. An offer registered before is left
    /// as it was: neither its time nor its one use comes back.
    pub async fn register(
        &self,
        holding: Holding,
        who: Who,
        pass: PassHash,
        most: u32,
        lasts: Option<Duration>,
    ) -> Result<(), Reason> {
        let (kind, id) = parts(who);
        let lasts = lasts.map(|lasts| lasts.as_secs_f64());
        let row = self
            .one(
                "register a pass",
                &format!(
                    "WITH {}, \
                     others AS (SELECT count(*) FILTER (WHERE {OPENS}) < $7 \
                             AND count(p.expires_at) < {OFFERS_KEPT} AS fits \
                         FROM relay_passes p WHERE room = $1 AND kind = $3 AND id <> $4), \
                     kept AS (INSERT INTO relay_passes AS p (room, kind, id, pass, expires_at) \
                         SELECT room, $3, $4, $5, now() + make_interval(secs => $6) \
                         FROM held, others WHERE fits \
                         ON CONFLICT (room, kind, id) DO UPDATE SET pass = EXCLUDED.pass \
                         WHERE p.expires_at IS NULL OR (p.pass = EXCLUDED.pass AND {OPENS}) \
                         RETURNING 1) \
                     SELECT EXISTS (SELECT FROM held), fits, EXISTS (SELECT FROM kept) \
                     FROM others",
                    held("SHARE")
                ),
                &[
                    &holding.room.0.as_slice(),
                    &holding.epoch,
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

    /// Refuses `who` from now on. An offer is kept as a used one, even one
    /// never registered, so that it can't be registered later.
    pub async fn remove(&self, holding: Holding, who: Who) -> Result<(), Reason> {
        let (kind, id) = parts(who);
        let gone = match who {
            Who::Phone(_) => "DELETE FROM relay_passes p USING held \
                 WHERE p.room = held.room AND p.kind = $3 AND p.id = $4"
                .to_owned(),
            Who::Offer(_) => format!(
                "INSERT INTO relay_passes AS p (room, kind, id, pass, expires_at, used) \
                 SELECT room, $3::text, $4::uuid, sha256(''), now(), TRUE FROM held \
                 WHERE (SELECT count(*) FROM relay_passes o \
                     WHERE o.room = $1 AND o.kind = $3 AND o.id <> $4) < {OFFERS_KEPT} \
                 ON CONFLICT (room, kind, id) DO UPDATE SET used = TRUE"
            ),
        };
        let row = self
            .one(
                "remove a pass",
                &format!(
                    "WITH {}, gone AS ({gone}) SELECT EXISTS (SELECT FROM held)",
                    held("SHARE")
                ),
                &[&holding.room.0.as_slice(), &holding.epoch, &kind, &id],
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
                    "SELECT r.copy, r.epoch, r.admitted, r.lease_until > now() \
                     FROM relay_passes p JOIN relay_rooms r USING (room) \
                     WHERE p.room = $1 AND p.kind = $2 AND p.id = $3 AND p.pass = $4 AND {OPENS}"
                ),
                &[&room.0.as_slice(), &kind, &id, &pass.as_bytes().as_slice()],
            )
            .await?
            .ok_or(Reason::Refused)?;
        row.get::<_, bool>(3)
            .then(|| Location {
                copy: row.get(0),
                epoch: row.get(1),
                admitted: row.get(2),
            })
            .ok_or(Reason::Away)
    }

    /// Lets `who` in with `pass`, once for an offer, to the computer that
    /// holds the room as given. The room is one that a phone has come to from
    /// then on.
    pub async fn admit(&self, holding: Holding, who: Who, pass: PassHash) -> Result<(), Reason> {
        let (kind, id) = parts(who);
        let row = self
            .one(
                "admit a phone",
                &format!(
                    "WITH {}, \
                     admitted AS (UPDATE relay_passes p SET used = p.expires_at IS NOT NULL \
                         FROM held WHERE p.room = held.room AND p.kind = $3 AND p.id = $4 \
                         AND p.pass = $5 AND {OPENS} RETURNING p.room, p.kind), \
                     known AS (UPDATE relay_rooms r SET admitted = TRUE FROM admitted \
                         WHERE r.room = admitted.room AND admitted.kind = 'phone' \
                         AND NOT r.admitted) \
                     SELECT EXISTS (SELECT FROM held), EXISTS (SELECT FROM admitted)",
                    held("NO KEY UPDATE")
                ),
                &[
                    &holding.room.0.as_slice(),
                    &holding.epoch,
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

    /// Counts one more attempt of each subject: how many there were in its
    /// window, which is a minute, an hour or a day, and how long that still lasts.
    pub async fn attempt(
        &self,
        subjects: &[([u8; 32], Duration)],
    ) -> Result<HashMap<[u8; 32], (i32, Duration)>, Reason> {
        let names: Vec<&[u8]> = subjects.iter().map(|(name, _)| name.as_slice()).collect();
        let windows: Vec<f64> = subjects
            .iter()
            .map(|(_, window)| window.as_secs_f64())
            .collect();
        let rows = self
            .rows(
                "count an attempt",
                "INSERT INTO relay_attempts AS a (subject, until, attempts) \
                 SELECT name, to_timestamp( \
                     (floor(extract(epoch FROM now())::float8 / secs) + 1) * secs), 1 \
                 FROM unnest($1::bytea[], $2::float8[]) AS tried (name, secs) ORDER BY name \
                 ON CONFLICT (subject, until) DO UPDATE SET attempts = a.attempts + 1 \
                 RETURNING subject, attempts, extract(epoch FROM until - now())::float8",
                &[&names, &windows],
            )
            .await?;
        Ok(rows
            .iter()
            .filter_map(|row| {
                let name = row.get::<_, &[u8]>(0).try_into().ok()?;
                let left = Duration::try_from_secs_f64(row.get(2)).unwrap_or_default();
                Some((name, (row.get(1), left)))
            })
            .collect())
    }

    /// Deletes what is of no more use: counts of the past, offers long over,
    /// and the rooms of computers that no phone ever came to and that have been
    /// away for a day, or for 90 days when one did. Those register their phones
    /// again if they come back.
    pub async fn sweep(&self) {
        for (table, past) in [
            ("relay_attempts", "until < now()"),
            ("relay_passes", "expires_at < now() - interval '1 hour'"),
            (
                "relay_rooms",
                "NOT admitted AND lease_until < now() - interval '1 day'",
            ),
            (
                "relay_rooms",
                "admitted AND lease_until < now() - interval '90 days'",
            ),
        ] {
            let statement = format!(
                "DELETE FROM {table} WHERE ctid = ANY (ARRAY( \
                     SELECT ctid FROM {table} WHERE {past} \
                     LIMIT {SWEPT_AT_ONCE} FOR UPDATE SKIP LOCKED)) \
                 RETURNING 1"
            );
            while self
                .rows("sweep", &statement, &[])
                .await
                .is_ok_and(|swept| swept.len() == SWEPT_AT_ONCE)
            {}
        }
    }

    async fn rows(
        &self,
        what: &str,
        statement: &str,
        values: &[&(dyn ToSql + Sync)],
    ) -> Result<Vec<Row>, Reason> {
        ask(&self.pool, what, statement, values).await
    }

    async fn row(
        &self,
        what: &str,
        statement: &str,
        values: &[&(dyn ToSql + Sync)],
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
        values: &[&(dyn ToSql + Sync)],
    ) -> Result<Row, Reason> {
        self.row(what, statement, values)
            .await?
            .ok_or(Reason::Unavailable)
    }
}

async fn ask(
    pool: &PostgresPool,
    what: &str,
    statement: &str,
    values: &[&(dyn ToSql + Sync)],
) -> Result<Vec<Row>, Reason> {
    let until = Instant::now() + ANSWER_WITHIN;
    let late = || PostgresError::Pool("no answer in time".into());
    let answer = async {
        let connection = timeout_at(until, pool.get()).await.map_err(|_| late())??;
        match timeout_at(until, connection.query(statement, values)).await {
            Ok(rows) => Ok(rows?),
            Err(_) => {
                pool.abandon(connection);
                Err(late())
            }
        }
    };
    answer.await.map_err(|error: PostgresError| {
        tracing::warn!(%error, "the relay couldn't {what}");
        Reason::Unavailable
    })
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
    use std::future::Future;

    use workforce_phone_link::Secret;
    use workforce_postgres::test_support::with_test_database;

    use super::*;

    const LEASE: Duration = Duration::from_secs(30);
    const LASTS: Option<Duration> = Some(Duration::from_secs(120));
    const ROOM: RoomId = RoomId([1; 32]);

    async fn with_store<F, Fut>(test: F)
    where
        F: FnOnce(Store) -> Fut,
        Fut: Future<Output = ()>,
    {
        with_test_database(|config| async move { test(Store::open(&config).await.unwrap()).await })
            .await;
    }

    async fn claimed(store: &Store, copy: &str) -> Holding {
        store.claim(ROOM, copy, LEASE).await.unwrap()
    }

    /// As one of 2 phones, or as the one offer.
    async fn register(
        store: &Store,
        holding: Holding,
        who: Who,
        pass: PassHash,
    ) -> Result<(), Reason> {
        let (most, lasts) = match who {
            Who::Phone(_) => (2, None),
            Who::Offer(_) => (1, LASTS),
        };
        store.register(holding, who, pass, most, lasts).await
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
            register(&store, old, who, pass).await.unwrap();
            let new = claimed(&store, "b").await;
            assert!(new.epoch > old.epoch);
            assert!(store.renew(&[old], LEASE).await.unwrap().is_empty());
            assert_eq!(
                store.renew(&[new], LEASE).await.unwrap(),
                HashMap::from([(ROOM, true)])
            );
            let at = Location {
                copy: "b".into(),
                epoch: new.epoch,
                admitted: false,
            };
            assert_eq!(store.find(ROOM, who, pass).await, Ok(at));

            store.give_up(old).await.unwrap();
            assert!(
                store.find(ROOM, who, pass).await.is_ok(),
                "an old connection's end gives up nothing"
            );
            store.give_up(new).await.unwrap();
            assert_eq!(store.find(ROOM, who, pass).await, Err(Reason::Away));

            let newer = "UPDATE relay_rooms SET epoch = epoch + 100";
            store.rows("overtake a claim", newer, &[]).await.unwrap();
            let late = store.claim(ROOM, "a", LEASE).await;
            assert_eq!(late, Err(Reason::Replaced));
        })
        .await;
    }

    #[tokio::test]
    async fn a_replaced_connection_changes_no_pass() {
        with_store(|store| async move {
            let old = claimed(&store, "a").await;
            let (who, pass) = phone();
            register(&store, old, who, pass).await.unwrap();
            let new = claimed(&store, "a").await;
            let (stranger, strange) = phone();
            let late = register(&store, old, stranger, strange).await;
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
            register(&store, held, who, pass).await.unwrap();
            assert_eq!(register(&store, held, who, pass).await, Ok(()));
            let (_, other) = offer();
            assert_eq!(
                register(&store, held, who, other).await,
                Err(Reason::Refused),
                "its pass can't be changed"
            );
            let (first, second) =
                tokio::join!(store.admit(held, who, pass), store.admit(held, who, pass));
            assert!(first.is_ok() != second.is_ok(), "{first:?} {second:?}");
            assert_eq!(
                register(&store, held, who, pass).await,
                Err(Reason::Refused)
            );

            let (late, pass) = offer();
            let over = Some(Duration::ZERO);
            store.register(held, late, pass, 1, over).await.unwrap();
            assert_eq!(store.admit(held, late, pass).await, Err(Reason::Refused));
            assert_eq!(store.find(ROOM, late, pass).await, Err(Reason::Refused));
            assert_eq!(
                register(&store, held, late, pass).await,
                Err(Reason::Refused)
            );

            let (removed, pass) = offer();
            register(&store, held, removed, pass).await.unwrap();
            store.remove(held, removed).await.unwrap();
            assert_eq!(store.passes(ROOM).await, Ok(Vec::new()));
            assert_eq!(
                register(&store, held, removed, pass).await,
                Err(Reason::Refused),
                "nor does removing it"
            );

            let (unknown, pass) = offer();
            store.remove(held, unknown).await.unwrap();
            assert_eq!(
                register(&store, held, unknown, pass).await,
                Err(Reason::Refused),
                "it was removed before it came"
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
                register(&store, held, who, pass).await.unwrap();
            }
            let full = register(&store, held, third, pass).await;
            assert_eq!(full, Err(Reason::Full));
            let (_, changed) = phone();
            register(&store, held, first, changed).await.unwrap();
            assert_eq!(store.admit(held, first, pass).await, Err(Reason::Refused));
            assert_eq!(store.admit(held, first, changed).await, Ok(()));
            let (code, pass) = offer();
            register(&store, held, code, pass).await.unwrap();
            store.admit(held, code, pass).await.unwrap();
            let (code, pass) = offer();
            assert_eq!(
                register(&store, held, code, pass).await,
                Ok(()),
                "a used offer takes no place"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_room_keeps_so_many_offers_those_that_are_over_included() {
        with_store(|store| async move {
            let held = claimed(&store, "a").await;
            let (last, pass) = offer();
            for n in 0..OFFERS_KEPT {
                let (who, pass) = offer();
                match n % 2 {
                    0 => store.remove(held, who).await.unwrap(),
                    _ => {
                        let over = Some(Duration::ZERO);
                        store.register(held, who, pass, 1, over).await.unwrap();
                    }
                }
            }
            assert_eq!(register(&store, held, last, pass).await, Err(Reason::Full));
            store.remove(held, last).await.unwrap();
            let kept = store
                .one("count", "SELECT count(*) FROM relay_passes", &[])
                .await
                .unwrap();
            assert_eq!(kept.get::<_, i64>(0), OFFERS_KEPT);
            let (who, pass) = phone();
            assert_eq!(register(&store, held, who, pass).await, Ok(()));
        })
        .await;
    }

    #[tokio::test]
    async fn only_what_is_of_no_use_is_swept() {
        with_store(|store| async move {
            let held = claimed(&store, "a").await;
            let ((who, pass), (code, secret)) = (phone(), offer());
            register(&store, held, who, pass).await.unwrap();
            register(&store, held, code, secret).await.unwrap();
            let day = Duration::from_secs(24 * 60 * 60);
            let tried = || async { store.attempt(&[([7; 32], day)]).await.unwrap()[&[7; 32]] };
            assert_eq!(tried().await.0, 1);
            store.sweep().await;
            assert_eq!(store.passes(ROOM).await.unwrap().len(), 2);
            let (twice, left) = tried().await;
            assert!(twice == 2 && left <= day, "{twice} {left:?}");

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
                    store.sweep().await;
                }
            };
            age("relay_attempts", "until", "1 day").await;
            age("relay_passes", "expires_at", "30 minutes").await;
            let why = "one that is over can't be registered again";
            assert_eq!(counted().await, (1, 2, 0), "{why}");
            age("relay_passes", "expires_at", "2 hours").await;
            assert_eq!(counted().await, (1, 1, 0));
            store.admit(held, who, pass).await.unwrap();
            let stranger = store.claim(RoomId([2; 32]), "a", LEASE).await.unwrap();
            register(&store, stranger, who, pass).await.unwrap();
            assert_eq!(counted().await, (2, 2, 0));
            age("relay_rooms", "lease_until", "2 days").await;
            assert_eq!(counted().await, (1, 1, 0), "no phone ever came to it");
            assert_eq!(store.admitted(ROOM).await, Ok(Some(true)));
            claimed(&store, "a").await;
            age("relay_rooms", "lease_until", "91 days").await;
            assert_eq!(counted().await, (0, 0, 0));
            assert!(claimed(&store, "a").await.epoch > held.epoch);
        })
        .await;
    }

    #[tokio::test]
    async fn postgres_gives_up_on_a_question_by_itself() {
        with_store(|store| async move {
            for pool in [&store.pool, &store.leases] {
                let given = ask(pool, "ask", "SHOW statement_timeout", &[]).await;
                assert_eq!(given.unwrap()[0].get::<_, &str>(0), "4s");
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_lease_is_renewed_while_every_other_connection_is_taken() {
        with_test_database(|config| async move {
            let one = PostgresConfig {
                pool_size: 1,
                ..config
            };
            let store = Store::open(&one).await.unwrap();
            let held = claimed(&store, "a").await;
            let _taken = store.pool.get().await.unwrap();
            let renewed = store.renew(&[held], LEASE).await;
            assert_eq!(renewed, Ok(HashMap::from([(ROOM, false)])));
        })
        .await;
    }

    #[tokio::test]
    async fn a_sweep_deletes_all_there_is_a_part_at_a_time() {
        with_store(|store| async move {
            let many = 2 * SWEPT_AT_ONCE + 1;
            let fill = format!(
                "INSERT INTO relay_attempts SELECT sha256(int4send(n)), now() - interval '1 hour', 1 \
                 FROM generate_series(1, {many}) n"
            );
            store.rows("fill", &fill, &[]).await.unwrap();
            store.sweep().await;
            let left = store
                .one("count", "SELECT count(*) FROM relay_attempts", &[])
                .await
                .unwrap();
            assert_eq!(left.get::<_, i64>(0), 0);
        })
        .await;
    }
}
