//! Calendars in Postgres, under the `calendars` schema. Changes to one
//! owner's calendars take a transaction lock on them, so order, names and
//! revisions hold across every replica; links are fetched by one replica
//! at a time, taken with `FOR UPDATE SKIP LOCKED`.

use async_trait::async_trait;
use chrono::{DateTime, Duration, TimeDelta, Utc};
use eyre::{Context, Result};
use sha2::{Digest, Sha256};
use uuid::Uuid;
use workforce_postgres::{
    MigrationRun, MigrationRunner, MigrationSet, PostgresConfig, PostgresError, PostgresPool,
};

use super::acts::{Acted, Ended, State};
use super::recur::Event;
use super::when::{When, Zone};
use super::{
    Calendar, CalendarStore, Change, Due, Item, Kept, Mirrored, NewCalendar, OwnedRows, Refused,
    SavedView, Settled, Snapshot, Source, Synced, Write,
};

mod embedded {
    refinery::embed_migrations!("migrations_calendars");
}

struct Migrations;

#[async_trait]
impl MigrationRun for Migrations {
    async fn run(&self, client: &mut tokio_postgres::Client) -> Result<(), PostgresError> {
        workforce_postgres::run_embedded(embedded::migrations::runner(), client).await?;
        Ok(())
    }
}

const SEARCH_PATH: &str = "SET search_path TO calendars, public";

const CALENDAR: &str = "c.id, c.owner, c.kind, c.account, c.remote, c.name, c.colour, c.shown, \
     c.writable, c.agent, c.every_secs, c.position, c.created_at, c.updated_at";

const EVENT: &str = "e.id, e.calendar, e.series, e.occurrence, e.title, e.notes, e.location, \
     e.starts_at, e.ends_at, e.start_date, e.end_date, e.zone, e.busy, e.rrule, e.skipped, e.revision";

const SNAPSHOT: &str = "calendar, events, error, failures, etag, modified, fetched_at, next_at";

const ACT: &str = "u.id, u.call, u.state, u.inverse, u.said, u.created_at, u.done_at";

pub struct PostgresCalendars {
    pool: PostgresPool,
}

fn calendar(row: &tokio_postgres::Row) -> Result<Calendar> {
    let kind: String = row.get("kind");
    Ok(Calendar {
        id: row.get("id"),
        owner: row.get("owner"),
        source: Source::from_parts(
            &kind,
            row.get("account"),
            row.get("remote"),
            row.get("every_secs"),
        )
        .ok_or_else(|| eyre::eyre!("unknown calendar kind {kind:?}"))?,
        name: row.get("name"),
        colour: row.get("colour"),
        shown: row.get("shown"),
        writable: row.get("writable"),
        agent: row.get("agent"),
        position: row.get("position"),
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
    })
}

fn kept(row: &tokio_postgres::Row) -> Result<Kept> {
    let zone: Option<String> = row.get("zone");
    let when = match (
        row.get::<_, Option<DateTime<Utc>>>("starts_at"),
        row.get::<_, Option<DateTime<Utc>>>("ends_at"),
        row.get("start_date"),
        row.get("end_date"),
    ) {
        (Some(start), Some(end), _, _) => When::Timed {
            start,
            end,
            zone: zone.and_then(|z| z.parse::<Zone>().ok()),
        },
        (_, _, Some(date), Some(until)) => When::AllDay { date, until },
        _ => eyre::bail!("an event with no time"),
    };
    Ok(Kept {
        id: row.get("id"),
        calendar: row.get("calendar"),
        series: row.get("series"),
        occurrence: row.get("occurrence"),
        title: row.get("title"),
        notes: row.get("notes"),
        location: row.get("location"),
        when,
        busy: row.get("busy"),
        rrule: row.get("rrule"),
        skipped: row.get("skipped"),
        revision: row.get("revision"),
    })
}

fn acted(row: &tokio_postgres::Row) -> Result<Acted> {
    let state: String = row.get("state");
    let inverse: Option<serde_json::Value> = row.get("inverse");
    Ok(Acted {
        id: row.get("id"),
        act: serde_json::from_value(row.get("call")).context("reading a change")?,
        state: State::parse(&state).ok_or_else(|| eyre::eyre!("unknown change state {state:?}"))?,
        inverse: inverse
            .map(serde_json::from_value)
            .transpose()
            .context("reading what takes a change back")?,
        said: row.get("said"),
        at: row.get("created_at"),
        done_at: row.get("done_at"),
    })
}

fn snapshot(row: &tokio_postgres::Row) -> Result<Snapshot> {
    let events: Option<serde_json::Value> = row.get("events");
    Ok(Snapshot {
        calendar: row.get("calendar"),
        events: events
            .map(serde_json::from_value::<Vec<Event>>)
            .transpose()
            .context("reading what a calendar link gave")?,
        error: row.get("error"),
        failures: row.get("failures"),
        fetched_at: row.get("fetched_at"),
        next_at: row.get("next_at"),
        etag: row.get("etag"),
        modified: row.get("modified"),
    })
}

type Times = (
    Option<DateTime<Utc>>,
    Option<DateTime<Utc>>,
    Option<chrono::NaiveDate>,
    Option<chrono::NaiveDate>,
    Option<String>,
);

fn times(when: When) -> Times {
    match when {
        When::Timed { start, end, zone } => (
            Some(start),
            Some(end),
            None,
            None,
            zone.map(|z| z.name().to_string()),
        ),
        When::AllDay { date, until } => (None, None, Some(date), Some(until), None),
    }
}

fn fingerprint<T: serde::Serialize>(events: &[T]) -> Result<String> {
    Ok(hex::encode(Sha256::digest(serde_json::to_vec(events)?)))
}

/// One changer at a time per owner, on every replica; owners are locked in
/// one order so two never wait on each other.
async fn changer(tx: &tokio_postgres::Transaction<'_>, owners: &[&str]) -> Result<()> {
    let mut owners = owners.to_vec();
    owners.sort_unstable();
    owners.dedup();
    for owner in owners {
        tx.execute(
            "SELECT pg_advisory_xact_lock(hashtextextended('calendars:' || $1, 0))",
            &[&owner],
        )
        .await?;
    }
    Ok(())
}

impl PostgresCalendars {
    pub const SCHEMA: &'static str = "calendars";

    pub fn build_pool(config: &PostgresConfig) -> Result<PostgresPool, PostgresError> {
        PostgresPool::from_config_with_session_init(&config.small(), &[SEARCH_PATH])
    }

    pub async fn new(config: &PostgresConfig) -> Result<Self> {
        let pool = Self::build_pool(config).context("building the calendars' pool")?;
        Self::with_pool(pool).await
    }

    pub async fn with_pool(pool: PostgresPool) -> Result<Self> {
        MigrationRunner::run(
            &pool,
            &[MigrationSet::new(
                Self::SCHEMA,
                Box::new(Migrations) as Box<dyn MigrationRun>,
            )],
        )
        .await
        .context("running the calendars' migrations")?;
        Ok(Self { pool })
    }
}

async fn write(
    tx: &tokio_postgres::Transaction<'_>,
    calendar: Uuid,
    w: &Write,
    at: DateTime<Utc>,
) -> Result<Result<Option<Kept>, Refused>> {
    Ok(match w {
        Write::Insert(new) => {
            let (starts_at, ends_at, start_date, end_date, zone) = times(new.when);
            let row = tx
                .query_one(
                    &format!(
                        "INSERT INTO events AS e (id, calendar, series, occurrence, title, notes, \
                           location, starts_at, ends_at, start_date, end_date, zone, busy, rrule, \
                           skipped, revision, created_at, updated_at) \
                         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, \
                           1, $16, $16) \
                         ON CONFLICT (series, occurrence) WHERE series IS NOT NULL DO UPDATE SET \
                           title = EXCLUDED.title, notes = EXCLUDED.notes, \
                           location = EXCLUDED.location, starts_at = EXCLUDED.starts_at, \
                           ends_at = EXCLUDED.ends_at, start_date = EXCLUDED.start_date, \
                           end_date = EXCLUDED.end_date, zone = EXCLUDED.zone, busy = EXCLUDED.busy, \
                           revision = e.revision + 1, updated_at = EXCLUDED.updated_at \
                         RETURNING {EVENT}"
                    ),
                    &[
                        &new.id,
                        &calendar,
                        &new.series,
                        &new.occurrence,
                        &new.title,
                        &new.notes,
                        &new.location,
                        &starts_at,
                        &ends_at,
                        &start_date,
                        &end_date,
                        &zone,
                        &new.busy,
                        &new.rrule,
                        &new.skipped,
                        &at,
                    ],
                )
                .await?;
            Ok(Some(kept(&row)?))
        }
        Write::Update(new) => {
            let (starts_at, ends_at, start_date, end_date, zone) = times(new.when);
            let row = tx
                .query_opt(
                    &format!(
                        "UPDATE events AS e SET title = $4, notes = $5, location = $6, \
                           starts_at = $7, ends_at = $8, start_date = $9, end_date = $10, \
                           zone = $11, busy = $12, rrule = $13, skipped = $14, \
                           revision = revision + 1, updated_at = $15 \
                         WHERE id = $1 AND calendar = $2 AND revision = $3 RETURNING {EVENT}"
                    ),
                    &[
                        &new.id,
                        &calendar,
                        &new.revision,
                        &new.title,
                        &new.notes,
                        &new.location,
                        &starts_at,
                        &ends_at,
                        &start_date,
                        &end_date,
                        &zone,
                        &new.busy,
                        &new.rrule,
                        &new.skipped,
                        &at,
                    ],
                )
                .await?;
            match row {
                Some(row) => Ok(Some(kept(&row)?)),
                None => Err(
                    match tx
                        .query_opt(
                            "SELECT 1 FROM events WHERE id = $1 AND calendar = $2",
                            &[&new.id, &calendar],
                        )
                        .await?
                    {
                        Some(_) => Refused::Changed,
                        None => Refused::Missing,
                    },
                ),
            }
        }
        Write::Delete(id) => {
            match tx
                .execute(
                    "DELETE FROM events WHERE id = $1 AND calendar = $2",
                    &[id, &calendar],
                )
                .await?
            {
                0 => Err(Refused::Missing),
                _ => Ok(None),
            }
        }
        Write::Check { id, revision } => {
            match tx
                .query_opt(
                    "SELECT revision FROM events WHERE id = $1 AND calendar = $2 FOR UPDATE",
                    &[id, &calendar],
                )
                .await?
            {
                None => Err(Refused::Missing),
                Some(row) if row.get::<_, i32>("revision") != *revision => Err(Refused::Changed),
                Some(_) => Ok(None),
            }
        }
        Write::Skip { series, key } => {
            let skipped = tx
                .execute(
                    "UPDATE events SET skipped = CASE WHEN $3 = ANY(skipped) THEN skipped \
                       ELSE array_append(skipped, $3) END, revision = revision + 1, updated_at = $4 \
                     WHERE id = $1 AND calendar = $2 AND series IS NULL",
                    &[series, &calendar, key, &at],
                )
                .await?;
            if skipped == 0 {
                Err(Refused::Missing)
            } else {
                tx.execute(
                    "DELETE FROM events WHERE series = $1 AND occurrence = $2",
                    &[series, key],
                )
                .await?;
                Ok(None)
            }
        }
    })
}

#[async_trait]
impl CalendarStore for PostgresCalendars {
    async fn calendars(&self, owner: &str) -> Result<Vec<Calendar>> {
        self.pool
            .get()
            .await?
            .query(
                &format!(
                    "SELECT {CALENDAR} FROM calendars c WHERE owner = $1 \
                     ORDER BY position, created_at"
                ),
                &[&owner],
            )
            .await?
            .iter()
            .map(calendar)
            .collect()
    }

    async fn add(&self, new: &NewCalendar, at: DateTime<Utc>) -> Result<Result<Calendar, Refused>> {
        let mut conn = self.pool.get().await?;
        let tx = conn.transaction().await?;
        changer(&tx, &[new.owner.as_str()]).await?;
        let (account, remote, every) = new.source.parts();
        let kind = new.source.kind();
        if new.source != Source::Desk {
            if let Some(row) = tx
                .query_opt(
                    "SELECT name FROM calendars WHERE owner = $1 AND kind = $2 AND account = $3 \
                     AND remote = $4",
                    &[&new.owner, &kind, &account, &remote],
                )
                .await?
            {
                return Ok(Err(Refused::Already(row.get("name"))));
            }
        }
        let row = tx
            .query_one(
                &format!(
                    "INSERT INTO calendars AS c (id, owner, kind, account, remote, name, colour, \
                       shown, writable, agent, every_secs, position, created_at, updated_at) \
                     VALUES ($1, $2, $3, $4, $5, $6, $7, true, $8, $9, $10, \
                       (SELECT COALESCE(max(position) + 1, 0) FROM calendars WHERE owner = $2), \
                       $11, $11) RETURNING {CALENDAR}"
                ),
                &[
                    &Uuid::new_v4(),
                    &new.owner,
                    &kind,
                    &account,
                    &remote,
                    &new.name,
                    &new.colour,
                    &new.writable,
                    &new.agent,
                    &every,
                    &at,
                ],
            )
            .await?;
        let added = calendar(&row)?;
        if added.source.fetched() {
            tx.execute(
                "INSERT INTO ics_snapshots (calendar, next_at) VALUES ($1, $2)",
                &[&added.id, &at],
            )
            .await?;
        }
        tx.commit().await?;
        Ok(Ok(added))
    }

    async fn change(
        &self,
        owner: &str,
        id: Uuid,
        change: &Change,
        at: DateTime<Utc>,
    ) -> Result<Option<Calendar>> {
        self.pool
            .get()
            .await?
            .query_opt(
                &format!(
                    "UPDATE calendars AS c SET name = COALESCE($3, name), \
                       colour = COALESCE($4, colour), shown = COALESCE($5, shown), \
                       agent = COALESCE($7, agent), updated_at = $6 \
                     WHERE id = $1 AND owner = $2 RETURNING {CALENDAR}"
                ),
                &[
                    &id,
                    &owner,
                    &change.name,
                    &change.colour,
                    &change.shown,
                    &at,
                    &change.agent,
                ],
            )
            .await?
            .as_ref()
            .map(calendar)
            .transpose()
    }

    async fn remove(&self, owner: &str, id: Uuid) -> Result<bool> {
        let mut conn = self.pool.get().await?;
        let tx = conn.transaction().await?;
        changer(&tx, &[owner]).await?;
        let gone = tx
            .execute(
                "DELETE FROM calendars WHERE id = $1 AND owner = $2",
                &[&id, &owner],
            )
            .await?
            > 0;
        if gone {
            tx.execute(
                "UPDATE views SET calendars = array_remove(calendars, $2) WHERE owner = $1",
                &[&owner, &id],
            )
            .await?;
        }
        tx.commit().await?;
        Ok(gone)
    }

    async fn events(
        &self,
        calendars: &[Uuid],
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> Result<Vec<Kept>> {
        let day = Duration::days(1);
        let (from, to) = (from - day, to + day);
        let (from_date, to_date) = (from.date_naive(), to.date_naive());
        self.pool
            .get()
            .await?
            .query(
                &format!(
                    "WITH masters AS ( \
                       SELECT * FROM events WHERE calendar = ANY($1) AND series IS NULL AND ( \
                         (starts_at IS NOT NULL AND starts_at < $3 AND (rrule IS NOT NULL OR ends_at > $2)) \
                         OR (start_date IS NOT NULL AND start_date <= $5 \
                             AND (rrule IS NOT NULL OR end_date >= $4)) \
                         OR id IN (SELECT series FROM events WHERE calendar = ANY($1) \
                           AND series IS NOT NULL AND ((starts_at < $3 AND ends_at > $2) \
                             OR (start_date <= $5 AND end_date >= $4))))) \
                     SELECT {EVENT} FROM masters e \
                     UNION ALL \
                     SELECT {EVENT} FROM events e WHERE e.series IN (SELECT id FROM masters)"
                ),
                &[&calendars, &from, &to, &from_date, &to_date],
            )
            .await?
            .iter()
            .map(kept)
            .collect()
    }

    async fn series(&self, calendar: Uuid, id: Uuid) -> Result<Vec<Kept>> {
        self.pool
            .get()
            .await?
            .query(
                &format!(
                    "SELECT {EVENT} FROM events e WHERE e.calendar = $1 \
                     AND (e.id = $2 OR e.series = $2) ORDER BY e.series NULLS FIRST, e.occurrence"
                ),
                &[&calendar, &id],
            )
            .await?
            .iter()
            .map(kept)
            .collect()
    }

    async fn apply(
        &self,
        owner: &str,
        calendar: Uuid,
        writes: &[Write],
        at: DateTime<Utc>,
    ) -> Result<Result<Vec<Kept>, Refused>> {
        let mut conn = self.pool.get().await?;
        let tx = conn.transaction().await?;
        changer(&tx, &[owner]).await?;
        if tx
            .query_opt(
                "SELECT 1 FROM calendars WHERE id = $1 AND owner = $2 AND kind = 'desk'",
                &[&calendar, &owner],
            )
            .await?
            .is_none()
        {
            return Ok(Err(Refused::Missing));
        }
        let mut done = Vec::new();
        for w in writes {
            match write(&tx, calendar, w, at).await? {
                Ok(Some(k)) => done.push(k),
                Ok(None) => {}
                Err(refused) => return Ok(Err(refused)),
            }
        }
        tx.execute(
            "UPDATE calendars SET updated_at = $2 WHERE id = $1",
            &[&calendar, &at],
        )
        .await?;
        tx.commit().await?;
        Ok(Ok(done))
    }

    async fn views(&self, owner: &str) -> Result<Vec<SavedView>> {
        Ok(self
            .pool
            .get()
            .await?
            .query(
                "SELECT id, owner, name, calendars, position FROM views WHERE owner = $1 \
                 ORDER BY position, created_at",
                &[&owner],
            )
            .await?
            .iter()
            .map(|row| SavedView {
                id: row.get("id"),
                owner: row.get("owner"),
                name: row.get("name"),
                calendars: row.get("calendars"),
                position: row.get("position"),
            })
            .collect())
    }

    async fn save_view(
        &self,
        owner: &str,
        id: Option<Uuid>,
        name: &str,
        calendars: &[Uuid],
        at: DateTime<Utc>,
    ) -> Result<Result<SavedView, Refused>> {
        let mut conn = self.pool.get().await?;
        let tx = conn.transaction().await?;
        changer(&tx, &[owner]).await?;
        if tx
            .query_opt(
                "SELECT 1 FROM views WHERE owner = $1 AND lower(name) = lower($2) \
                 AND ($3::uuid IS NULL OR id <> $3)",
                &[&owner, &name, &id],
            )
            .await?
            .is_some()
        {
            return Ok(Err(Refused::NameTaken(name.to_string())));
        }
        let calendars: Vec<Uuid> = tx
            .query(
                "SELECT u.id FROM unnest($2::uuid[]) WITH ORDINALITY AS u(id, n) \
                 JOIN calendars c ON c.id = u.id AND c.owner = $1 ORDER BY u.n",
                &[&owner, &calendars],
            )
            .await?
            .iter()
            .map(|r| r.get("id"))
            .collect();
        let row = match id {
            None => Some(
                tx.query_one(
                    "INSERT INTO views (id, owner, name, calendars, position, created_at, updated_at) \
                     VALUES ($1, $2, $3, $4, \
                       (SELECT COALESCE(max(position) + 1, 0) FROM views WHERE owner = $2), $5, $5) \
                     RETURNING id, owner, name, calendars, position",
                    &[&Uuid::new_v4(), &owner, &name, &calendars, &at],
                )
                .await?,
            ),
            Some(id) => {
                tx.query_opt(
                    "UPDATE views SET name = $3, calendars = $4, updated_at = $5 \
                     WHERE id = $1 AND owner = $2 RETURNING id, owner, name, calendars, position",
                    &[&id, &owner, &name, &calendars, &at],
                )
                .await?
            }
        };
        tx.commit().await?;
        Ok(row
            .map(|row| SavedView {
                id: row.get("id"),
                owner: row.get("owner"),
                name: row.get("name"),
                calendars: row.get("calendars"),
                position: row.get("position"),
            })
            .ok_or(Refused::Missing))
    }

    async fn remove_view(&self, owner: &str, id: Uuid) -> Result<bool> {
        Ok(self
            .pool
            .get()
            .await?
            .execute(
                "DELETE FROM views WHERE id = $1 AND owner = $2",
                &[&id, &owner],
            )
            .await?
            > 0)
    }

    async fn snapshots(&self, calendars: &[Uuid]) -> Result<Vec<Snapshot>> {
        self.pool
            .get()
            .await?
            .query(
                &format!("SELECT {SNAPSHOT} FROM ics_snapshots WHERE calendar = ANY($1)"),
                &[&calendars],
            )
            .await?
            .iter()
            .map(snapshot)
            .collect()
    }

    async fn take_due(
        &self,
        at: DateTime<Utc>,
        lease: TimeDelta,
        limit: usize,
    ) -> Result<Vec<Due>> {
        let until = at + lease;
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        self.pool
            .get()
            .await?
            .query(
                &format!(
                    "WITH due AS ( \
                       UPDATE ics_snapshots s SET lease_until = $2 \
                       FROM (SELECT calendar FROM ics_snapshots \
                             WHERE next_at <= $1 AND (lease_until IS NULL OR lease_until <= $1) \
                             ORDER BY next_at LIMIT $3 FOR UPDATE SKIP LOCKED) picked \
                       WHERE s.calendar = picked.calendar \
                       RETURNING s.calendar, s.failures, s.etag, s.modified) \
                     SELECT {CALENDAR}, due.failures, due.etag, due.modified FROM due \
                     JOIN calendars c ON c.id = due.calendar"
                ),
                &[&at, &until, &limit],
            )
            .await?
            .iter()
            .map(|row| {
                Ok(Due {
                    calendar: calendar(row)?,
                    failures: row.get("failures"),
                    etag: row.get("etag"),
                    modified: row.get("modified"),
                })
            })
            .collect()
    }

    async fn settle(&self, id: Uuid, settled: &Settled) -> Result<bool> {
        let mut conn = self.pool.get().await?;
        let conn = conn.transaction().await?;
        let row = match settled {
            Settled::Fetched {
                events,
                note,
                etag,
                modified,
                items,
                at,
                next_at,
            } => {
                let print = fingerprint(events)?;
                let row = conn
                    .query_opt(
                        "WITH was AS (SELECT fingerprint, error FROM ics_snapshots \
                                  WHERE calendar = $1 FOR UPDATE) \
                     UPDATE ics_snapshots s SET events = $2, fingerprint = $3, error = $8, \
                       failures = 0, etag = $4, modified = $5, fetched_at = $6, next_at = $7, \
                       lease_until = NULL \
                     FROM was WHERE s.calendar = $1 \
                     RETURNING (was.fingerprint IS DISTINCT FROM $3 \
                       OR was.error IS DISTINCT FROM $8) AS changed",
                        &[
                            &id,
                            &serde_json::to_value(events)?,
                            &print,
                            etag,
                            modified,
                            at,
                            next_at,
                            note,
                        ],
                    )
                    .await?;
                if let (Some(items), Some(_)) = (items, &row) {
                    keep_items(&conn, id, items).await?;
                }
                row
            }
            Settled::Unchanged { at, next_at } => {
                conn.query_opt(
                    "WITH was AS (SELECT error FROM ics_snapshots WHERE calendar = $1 FOR UPDATE) \
                     UPDATE ics_snapshots s SET error = NULL, failures = 0, fetched_at = $2, \
                       next_at = $3, lease_until = NULL \
                     FROM was WHERE s.calendar = $1 RETURNING (was.error IS NOT NULL) AS changed",
                    &[&id, at, next_at],
                )
                .await?
            }
            Settled::Failed { error, next_at } => {
                conn.query_opt(
                    "WITH was AS (SELECT error FROM ics_snapshots WHERE calendar = $1 FOR UPDATE) \
                     UPDATE ics_snapshots s SET error = $2, failures = s.failures + 1, \
                       next_at = $3, lease_until = NULL \
                     FROM was WHERE s.calendar = $1 \
                     RETURNING (was.error IS DISTINCT FROM $2) AS changed",
                    &[&id, error, next_at],
                )
                .await?
            }
        };
        conn.commit().await?;
        Ok(row.is_some_and(|row| row.get("changed")))
    }

    async fn due_now(&self, calendar: Uuid, at: DateTime<Utc>) -> Result<()> {
        self.pool
            .get()
            .await?
            .execute(
                "UPDATE ics_snapshots SET next_at = LEAST(next_at, $2) WHERE calendar = $1",
                &[&calendar, &at],
            )
            .await?;
        Ok(())
    }

    async fn items(&self, calendar: Uuid) -> Result<Vec<Item>> {
        Ok(self
            .pool
            .get()
            .await?
            .query(
                "SELECT href, etag, uid, unknown FROM caldav_items WHERE calendar = $1 \
                 ORDER BY href",
                &[&calendar],
            )
            .await?
            .iter()
            .map(|row| Item {
                href: row.get("href"),
                etag: row.get("etag"),
                uid: row.get("uid"),
                unknown: row.get("unknown"),
            })
            .collect())
    }

    async fn every(&self, kind: &str) -> Result<Vec<Calendar>> {
        self.pool
            .get()
            .await?
            .query(
                &format!(
                    "SELECT {CALENDAR} FROM calendars c WHERE kind = $1 \
                     ORDER BY owner, position, created_at"
                ),
                &[&kind],
            )
            .await?
            .iter()
            .map(calendar)
            .collect()
    }

    async fn mirror(&self, synced: &Synced, events: &[Mirrored]) -> Result<bool> {
        let mut events = events.to_vec();
        events.sort_by_key(Mirrored::key);
        events.dedup_by_key(|m| m.key());
        let print = fingerprint(&events)?;
        let mut conn = self.pool.get().await?;
        let tx = conn.transaction().await?;
        if tx
            .query_opt(
                "SELECT 1 FROM calendars WHERE id = $1 FOR SHARE",
                &[&synced.calendar],
            )
            .await?
            .is_none()
        {
            return Ok(false);
        }
        let was: Option<String> = tx
            .query_opt(
                "SELECT fingerprint FROM mirror_state WHERE calendar = $1 FOR UPDATE",
                &[&synced.calendar],
            )
            .await?
            .map(|row| row.get("fingerprint"));
        tx.execute(
            "DELETE FROM mirrored WHERE calendar = $1",
            &[&synced.calendar],
        )
        .await?;
        let spans: Vec<(DateTime<Utc>, DateTime<Utc>)> = events
            .iter()
            .map(|m| m.event.when.span(Zone::UTC))
            .collect();
        tx.execute(
            "INSERT INTO mirrored (calendar, key, uid, occurrence, event, starts_at, ends_at) \
             SELECT $1, * FROM UNNEST($2::text[], $3::text[], $4::timestamptz[], $5::jsonb[], \
               $6::timestamptz[], $7::timestamptz[])",
            &[
                &synced.calendar,
                &events.iter().map(Mirrored::key).collect::<Vec<_>>(),
                &events.iter().map(|m| m.uid.clone()).collect::<Vec<_>>(),
                &events.iter().map(|m| m.occurrence).collect::<Vec<_>>(),
                &events
                    .iter()
                    .map(|m| serde_json::to_value(&m.event))
                    .collect::<Result<Vec<_>, _>>()?,
                &spans.iter().map(|(s, _)| *s).collect::<Vec<_>>(),
                &spans.iter().map(|(_, e)| *e).collect::<Vec<_>>(),
            ],
        )
        .await?;
        tx.execute(
            "INSERT INTO mirror_state (calendar, synced_from, synced_to, synced_at, fingerprint) \
             VALUES ($1, $2, $3, $4, $5) ON CONFLICT (calendar) DO UPDATE SET \
               synced_from = EXCLUDED.synced_from, synced_to = EXCLUDED.synced_to, \
               synced_at = EXCLUDED.synced_at, fingerprint = EXCLUDED.fingerprint",
            &[
                &synced.calendar,
                &synced.from,
                &synced.to,
                &synced.at,
                &print,
            ],
        )
        .await?;
        tx.commit().await?;
        Ok(was.as_deref() != Some(print.as_str()))
    }

    async fn mirrored(
        &self,
        calendars: &[Uuid],
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> Result<Vec<(Uuid, Mirrored)>> {
        let day = Duration::days(1);
        self.pool
            .get()
            .await?
            .query(
                "SELECT calendar, uid, occurrence, event FROM mirrored \
                 WHERE calendar = ANY($1) AND starts_at < $3 AND ends_at > $2 \
                 ORDER BY starts_at, key",
                &[&calendars, &(from - day), &(to + day)],
            )
            .await?
            .iter()
            .map(|row| {
                Ok((
                    row.get("calendar"),
                    Mirrored {
                        uid: row.get("uid"),
                        occurrence: row.get("occurrence"),
                        event: serde_json::from_value(row.get("event"))
                            .context("reading a Mac calendar's event")?,
                    },
                ))
            })
            .collect()
    }

    async fn mirrored_at(&self, calendar: Uuid, key: &str) -> Result<Option<Mirrored>> {
        self.pool
            .get()
            .await?
            .query_opt(
                "SELECT uid, occurrence, event FROM mirrored WHERE calendar = $1 AND key = $2",
                &[&calendar, &key],
            )
            .await?
            .map(|row| {
                Ok(Mirrored {
                    uid: row.get("uid"),
                    occurrence: row.get("occurrence"),
                    event: serde_json::from_value(row.get("event"))
                        .context("reading a Mac calendar's event")?,
                })
            })
            .transpose()
    }

    async fn synced(&self, calendars: &[Uuid]) -> Result<Vec<Synced>> {
        Ok(self
            .pool
            .get()
            .await?
            .query(
                "SELECT calendar, synced_from, synced_to, synced_at FROM mirror_state \
                 WHERE calendar = ANY($1)",
                &[&calendars],
            )
            .await?
            .iter()
            .map(|row| Synced {
                calendar: row.get("calendar"),
                from: row.get("synced_from"),
                to: row.get("synced_to"),
                at: row.get("synced_at"),
            })
            .collect())
    }

    async fn keep_act(&self, owner: &str, acted: &Acted) -> Result<bool> {
        let inverse = acted
            .inverse
            .as_ref()
            .map(serde_json::to_value)
            .transpose()?;
        Ok(self
            .pool
            .get()
            .await?
            .execute(
                "INSERT INTO undo (id, calendar, call, state, inverse, said, created_at, done_at) \
                 SELECT $1, c.id, $3, $4, $5, $6, $7, $8 FROM calendars c \
                 WHERE c.id = $2 AND c.owner = $9",
                &[
                    &acted.id,
                    &acted.calendar(),
                    &serde_json::to_value(&acted.act)?,
                    &acted.state.as_str(),
                    &inverse,
                    &acted.said,
                    &acted.at,
                    &acted.done_at,
                    &owner,
                ],
            )
            .await?
            == 1)
    }

    async fn act(&self, owner: &str, id: Uuid) -> Result<Option<Acted>> {
        self.pool
            .get()
            .await?
            .query_opt(
                &format!(
                    "SELECT {ACT} FROM undo u JOIN calendars c ON c.id = u.calendar \
                     WHERE u.id = $1 AND c.owner = $2"
                ),
                &[&id, &owner],
            )
            .await?
            .as_ref()
            .map(acted)
            .transpose()
    }

    async fn end_act(&self, id: Uuid, ended: &Ended, at: DateTime<Utc>) -> Result<bool> {
        let inverse = ended.inverse().map(serde_json::to_value).transpose()?;
        Ok(self
            .pool
            .get()
            .await?
            .execute(
                "UPDATE undo SET state = $2, inverse = $3, said = $4, done_at = $5 \
                 WHERE id = $1 AND state = 'asking'",
                &[&id, &ended.state().as_str(), &inverse, &ended.said(), &at],
            )
            .await?
            == 1)
    }

    async fn take_undo(
        &self,
        owner: &str,
        id: Uuid,
        since: DateTime<Utc>,
        at: DateTime<Utc>,
    ) -> Result<Option<Acted>> {
        self.pool
            .get()
            .await?
            .query_opt(
                &format!(
                    "UPDATE undo u SET state = 'undone', undone_at = $4 FROM calendars c \
                     WHERE u.id = $1 AND c.id = u.calendar AND c.owner = $2 \
                       AND u.state = 'done' AND u.inverse IS NOT NULL AND u.done_at >= $3 \
                     RETURNING {ACT}"
                ),
                &[&id, &owner, &since, &at],
            )
            .await?
            .as_ref()
            .map(acted)
            .transpose()
    }

    async fn untake_undo(&self, id: Uuid) -> Result<()> {
        self.pool
            .get()
            .await?
            .execute(
                "UPDATE undo SET state = 'done', undone_at = NULL WHERE id = $1 AND state = 'undone'",
                &[&id],
            )
            .await?;
        Ok(())
    }

    async fn tidy_acts(
        &self,
        stale: DateTime<Utc>,
        said: &str,
        before: DateTime<Utc>,
    ) -> Result<Vec<String>> {
        let conn = self.pool.get().await?;
        let owners: Vec<String> = conn
            .query(
                "WITH lapsed AS (UPDATE undo SET state = 'failed', said = $2 \
                                 WHERE state = 'asking' AND created_at < $1 RETURNING calendar) \
                 SELECT DISTINCT c.owner FROM lapsed JOIN calendars c ON c.id = lapsed.calendar \
                 ORDER BY c.owner",
                &[&stale, &said],
            )
            .await?
            .iter()
            .map(|row| row.get("owner"))
            .collect();
        conn.execute("DELETE FROM undo WHERE created_at < $1", &[&before])
            .await?;
        Ok(owners)
    }
}

/// Keeps `items` as all a CalDAV calendar's resources.
async fn keep_items(
    tx: &tokio_postgres::Transaction<'_>,
    calendar: Uuid,
    items: &[Item],
) -> Result<()> {
    tx.execute("DELETE FROM caldav_items WHERE calendar = $1", &[&calendar])
        .await?;
    tx.execute(
        "INSERT INTO caldav_items (calendar, href, etag, uid, unknown) \
         SELECT $1, h, e, u, ARRAY(SELECT jsonb_array_elements_text(z)) \
         FROM UNNEST($2::text[], $3::text[], $4::text[], $5::jsonb[]) AS t(h, e, u, z) \
         ON CONFLICT (calendar, href) DO NOTHING",
        &[
            &calendar,
            &items.iter().map(|i| i.href.clone()).collect::<Vec<_>>(),
            &items.iter().map(|i| i.etag.clone()).collect::<Vec<_>>(),
            &items.iter().map(|i| i.uid.clone()).collect::<Vec<_>>(),
            &items
                .iter()
                .map(|i| serde_json::to_value(&i.unknown))
                .collect::<Result<Vec<_>, _>>()?,
        ],
    )
    .await?;
    Ok(())
}

#[async_trait]
impl OwnedRows for PostgresCalendars {
    async fn people(&self) -> Result<Vec<(String, u64)>> {
        Ok(self
            .pool
            .get()
            .await?
            .query(
                "SELECT owner, count(*)::bigint AS held FROM ( \
                   SELECT owner FROM calendars UNION ALL SELECT owner FROM views) rows \
                 GROUP BY owner ORDER BY owner",
                &[],
            )
            .await?
            .iter()
            .map(|row| {
                let held: i64 = row.get("held");
                (row.get("owner"), u64::try_from(held).unwrap_or_default())
            })
            .collect())
    }

    async fn held(&self, owner: &str) -> Result<u64> {
        let held: i64 = self
            .pool
            .get()
            .await?
            .query_one(
                "SELECT (SELECT count(*) FROM calendars WHERE owner = $1) \
                      + (SELECT count(*) FROM views WHERE owner = $1) AS held",
                &[&owner],
            )
            .await?
            .get("held");
        Ok(u64::try_from(held).unwrap_or_default())
    }

    async fn reassign(&self, from: &str, into: &str) -> Result<()> {
        let mut conn = self.pool.get().await?;
        let tx = conn.transaction().await?;
        changer(&tx, &[from, into]).await?;
        tx.execute(
            "UPDATE views v SET calendars = ARRAY( \
               SELECT COALESCE(o.id, u.id) FROM unnest(v.calendars) WITH ORDINALITY AS u(id, n) \
               LEFT JOIN calendars c ON c.id = u.id AND c.kind <> 'desk' \
               LEFT JOIN calendars o ON o.owner = $2 AND o.kind = c.kind \
                 AND o.account = c.account AND o.remote = c.remote \
               ORDER BY u.n) \
             WHERE v.owner = $1",
            &[&from, &into],
        )
        .await?;
        tx.execute(
            "DELETE FROM calendars c WHERE owner = $1 AND kind <> 'desk' AND EXISTS ( \
               SELECT 1 FROM calendars o WHERE o.owner = $2 AND o.kind = c.kind \
               AND o.account = c.account AND o.remote = c.remote)",
            &[&from, &into],
        )
        .await?;
        tx.execute(
            "UPDATE calendars SET owner = $2, \
               position = position + (SELECT COALESCE(max(position) + 1, 0) FROM calendars WHERE owner = $2) \
             WHERE owner = $1",
            &[&from, &into],
        )
        .await?;
        let mut names: Vec<String> = tx
            .query("SELECT name FROM views WHERE owner = $1", &[&into])
            .await?
            .iter()
            .map(|r| r.get("name"))
            .collect();
        for row in tx
            .query(
                "SELECT id, name FROM views WHERE owner = $1 ORDER BY position",
                &[&from],
            )
            .await?
        {
            let id: Uuid = row.get("id");
            let name = crate::library::free_name(&row.get::<_, String>("name"), &names);
            tx.execute(
                "UPDATE views SET owner = $2, name = $3, \
                   position = (SELECT COALESCE(max(position) + 1, 0) FROM views WHERE owner = $2) \
                 WHERE id = $1",
                &[&id, &into, &name],
            )
            .await?;
            names.push(name);
        }
        tx.commit().await?;
        Ok(())
    }

    async fn forget(&self, owner: &str) -> Result<()> {
        let mut conn = self.pool.get().await?;
        let tx = conn.transaction().await?;
        tx.execute("DELETE FROM calendars WHERE owner = $1", &[&owner])
            .await?;
        tx.execute("DELETE FROM views WHERE owner = $1", &[&owner])
            .await?;
        tx.commit().await?;
        Ok(())
    }
}
