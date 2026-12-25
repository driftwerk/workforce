//! The Library in Postgres, under the `library` schema. Saves take a
//! transaction lock on their owner, so names and versions hold across every
//! replica; refreshes take feeds with `FOR UPDATE SKIP LOCKED`, so one
//! replica fetches each.

use async_trait::async_trait;
use chrono::{DateTime, TimeDelta, Utc};
use eyre::{Context, Result};
use uuid::Uuid;
use workforce_postgres::{
    MigrationRun, MigrationRunner, MigrationSet, PostgresConfig, PostgresError, PostgresPool,
};

use super::builtin::EDITION;
use super::dashboard::{Area, Follow, Placement, HERE};
use super::frame::fingerprint;
use super::{
    free_name, ActionLog, Call, Clash, Dashboard, Draft, Due, Entry, Filter, Frame, Kind,
    LibraryStore, Placed, Plan, Refused, Renew, Settled, Snapshot, Status, Version,
};
use crate::identity_lifecycle::OwnedRows;

mod embedded {
    refinery::embed_migrations!("migrations_library");
}

struct Migrations(refinery::Target);

#[async_trait]
impl MigrationRun for Migrations {
    async fn run(&self, client: &mut tokio_postgres::Client) -> Result<(), PostgresError> {
        workforce_postgres::run_embedded(embedded::migrations::runner().set_target(self.0), client)
            .await?;
        Ok(())
    }
}

const SEARCH_PATH: &str = "SET search_path TO library, public";

const ENTRY: &str = "e.id, e.owner, e.kind, e.name, e.description, e.shared, e.agent, e.head, \
     e.published, e.created_at, e.updated_at";

const SNAPSHOT: &str =
    "feed, version, frame, fingerprint, error, needs_grant, failures, sealed_scopes, fetched_at, \
     next_at";

const ACTION: &str = "id, owner, app, version, action, agent, call, undo, done_at";

fn action(row: &tokio_postgres::Row) -> Result<ActionLog> {
    let calls = |column: &str| -> Result<Vec<Call>> {
        serde_json::from_value(row.get(column)).context("reading a click's calls")
    };
    Ok(ActionLog {
        id: row.get("id"),
        owner: row.get("owner"),
        app: row.get("app"),
        version: row.get("version"),
        action: row.get("action"),
        agent: row.get("agent"),
        calls: calls("call")?,
        undo: calls("undo")?,
        done_at: row.get("done_at"),
    })
}

const DASHBOARD: &str =
    "d.id, d.owner, d.name, d.layout, d.theme, d.revision, d.created_at, d.updated_at";

const UUID_TEXT: &str = "'^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$'";

pub struct PostgresLibrary {
    pool: PostgresPool,
}

fn entry(row: &tokio_postgres::Row) -> Result<Entry> {
    let kind: String = row.get("kind");
    Ok(Entry {
        id: row.get("id"),
        owner: row.get("owner"),
        kind: Kind::parse(&kind).ok_or_else(|| eyre::eyre!("unknown kind {kind:?}"))?,
        name: row.get("name"),
        description: row.get("description"),
        shared: row.get("shared"),
        agent: row.get("agent"),
        head: row.get("head"),
        published: row.get("published"),
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
    })
}

fn snapshot(row: &tokio_postgres::Row) -> Result<Snapshot> {
    let frame: Option<serde_json::Value> = row.get("frame");
    Ok(Snapshot {
        feed: row.get("feed"),
        version: row.get("version"),
        frame: frame
            .map(serde_json::from_value::<Frame>)
            .transpose()
            .context("reading a feed's kept data")?,
        fingerprint: row.get("fingerprint"),
        error: row.get("error"),
        needs_grant: row.get("needs_grant"),
        failures: row.get("failures"),
        sealed_scopes: row.get("sealed_scopes"),
        fetched_at: row.get("fetched_at"),
        next_at: row.get("next_at"),
    })
}

fn placement(row: &tokio_postgres::Row) -> Result<(Uuid, Placement)> {
    let follow: String = row.get("follow");
    Ok((
        row.get("dashboard"),
        Placement {
            area: row.get("area"),
            hub: row.get("hub"),
            item: row.get("item"),
            follow: Follow::parse(&follow)
                .ok_or_else(|| eyre::eyre!("a placement follows {follow:?}"))?,
        },
    ))
}

/// The dashboards of `rows`, each with its placements.
async fn dashboards_of<C: tokio_postgres::GenericClient + Sync>(
    client: &C,
    rows: &[tokio_postgres::Row],
) -> Result<Vec<Dashboard>> {
    let ids: Vec<Uuid> = rows.iter().map(|row| row.get("id")).collect();
    let placed: Vec<(Uuid, Placement)> = client
        .query(
            "SELECT dashboard, area, hub, item, follow FROM placements \
             WHERE dashboard = ANY($1) ORDER BY dashboard, area",
            &[&ids],
        )
        .await?
        .iter()
        .map(placement)
        .collect::<Result<_>>()?;
    rows.iter()
        .map(|row| {
            let id: Uuid = row.get("id");
            let layout: serde_json::Value = row.get("layout");
            Ok(Dashboard {
                id,
                owner: row.get("owner"),
                name: row.get("name"),
                areas: serde_json::from_value::<Vec<Area>>(layout)
                    .context("reading a dashboard's layout")?,
                placements: placed
                    .iter()
                    .filter(|(on, _)| *on == id)
                    .map(|(_, p)| p.clone())
                    .collect(),
                theme: row.get("theme"),
                revision: row.get("revision"),
                created_at: row.get("created_at"),
                updated_at: row.get("updated_at"),
            })
        })
        .collect()
}

/// One saver at a time per owner, on every replica: `owners` are locked in
/// one order, so two who each wait for the other never deadlock.
async fn saver(tx: &tokio_postgres::Transaction<'_>, owners: &[&str]) -> Result<()> {
    let mut owners = owners.to_vec();
    owners.sort_unstable();
    owners.dedup();
    for owner in owners {
        tx.execute(
            "SELECT pg_advisory_xact_lock(hashtextextended('library:' || $1, 0))",
            &[&owner],
        )
        .await?;
    }
    Ok(())
}

/// Keeps `plan` at `at` inside the owner's saving `tx`, as `save_dashboard`
/// says; a new dashboard marks its owner started.
async fn keep_dashboard(
    tx: &tokio_postgres::Transaction<'_>,
    owner: &str,
    at_revision: Option<(Uuid, i32)>,
    plan: &Plan,
    at: DateTime<Utc>,
) -> Result<Result<Dashboard, Clash>> {
    let layout = serde_json::to_value(&plan.areas)?;
    let row = match at_revision {
        None => {
            tx.query_opt(
                &format!(
                    "INSERT INTO dashboards AS d (id, owner, name, layout, theme, revision, \
                       created_at, updated_at) \
                     SELECT $1::uuid, $2::text, $3::text, $4::jsonb, $5::text, 1, $6::timestamptz, $6::timestamptz \
                     WHERE NOT EXISTS (SELECT 1 FROM dashboards \
                                       WHERE owner = $2 AND lower(name) = lower($3)) \
                     RETURNING {DASHBOARD}"
                ),
                &[&Uuid::new_v4(), &owner, &plan.name, &layout, &plan.theme, &at],
            )
            .await?
        }
        Some((id, revision)) => {
            let Some(now) = tx
                .query_opt(
                    "SELECT revision FROM dashboards WHERE id = $1 AND owner = $2 FOR UPDATE",
                    &[&id, &owner],
                )
                .await?
            else {
                return Ok(Err(Clash::Missing));
            };
            if now.get::<_, i32>("revision") != revision {
                let rows = tx
                    .query(
                        &format!("SELECT {DASHBOARD} FROM dashboards d WHERE d.id = $1"),
                        &[&id],
                    )
                    .await?;
                let current = dashboards_of(tx, &rows)
                    .await?
                    .into_iter()
                    .next()
                    .ok_or_else(|| eyre::eyre!("a dashboard went while it was locked"))?;
                return Ok(Err(Clash::Stale(Box::new(current))));
            }
            tx.query_opt(
                &format!(
                    "UPDATE dashboards AS d SET name = $3, layout = $4, theme = $5, \
                       revision = d.revision + 1, updated_at = $6 \
                     WHERE d.id = $1 AND d.owner = $2 AND NOT EXISTS ( \
                       SELECT 1 FROM dashboards o WHERE o.owner = $2 AND o.id <> $1 \
                         AND lower(o.name) = lower($3)) \
                     RETURNING {DASHBOARD}"
                ),
                &[&id, &owner, &plan.name, &layout, &plan.theme, &at],
            )
            .await?
        }
    };
    let Some(row) = row else {
        return Ok(Err(Clash::NameTaken(plan.name.clone())));
    };
    let id: Uuid = row.get("id");
    tx.execute("DELETE FROM placements WHERE dashboard = $1", &[&id])
        .await?;
    for p in &plan.placements {
        tx.execute(
            "INSERT INTO placements (dashboard, area, hub, item, follow) VALUES ($1, $2, $3, $4, $5)",
            &[&id, &p.area, &p.hub, &p.item, &p.follow.to_string()],
        )
        .await?;
    }
    let saved = dashboards_of(tx, std::slice::from_ref(&row))
        .await?
        .into_iter()
        .next()
        .ok_or_else(|| eyre::eyre!("a dashboard just saved wasn't there"))?;
    if at_revision.is_none() {
        tx.execute(
            "INSERT INTO dashboards_started (owner, at, overview) VALUES ($1, $2, $3) \
             ON CONFLICT DO NOTHING",
            &[&owner, &at, &EDITION],
        )
        .await?;
    }
    Ok(Ok(saved))
}

async fn taken(
    tx: &tokio_postgres::Transaction<'_>,
    owner: &str,
    kind: Kind,
    name: &str,
    other_than: Option<Uuid>,
) -> Result<bool> {
    Ok(tx
        .query_opt(
            "SELECT 1 FROM entries WHERE owner = $1 AND kind = $2 AND lower(name) = lower($3) \
             AND deleted_at IS NULL AND ($4::uuid IS NULL OR id <> $4)",
            &[&owner, &kind.as_str(), &name, &other_than],
        )
        .await?
        .is_some())
}

/// A feed's data due again at `at` when the version it runs moved, or it
/// never had data: kept, so it shows until the new one lands.
async fn due_again(
    tx: &tokio_postgres::Transaction<'_>,
    entry: &Entry,
    at: DateTime<Utc>,
) -> Result<()> {
    if entry.kind != Kind::Feed {
        return Ok(());
    }
    tx.execute(
        "INSERT INTO feed_snapshots (feed, version, next_at) VALUES ($1, $2, $3) \
         ON CONFLICT (feed) DO UPDATE SET version = EXCLUDED.version, next_at = EXCLUDED.next_at, \
           failures = 0, \
           lease_until = CASE WHEN feed_snapshots.version <> EXCLUDED.version THEN NULL \
                              ELSE feed_snapshots.lease_until END \
         WHERE feed_snapshots.version <> EXCLUDED.version OR feed_snapshots.fetched_at IS NULL",
        &[&entry.id, &entry.live(), &at],
    )
    .await?;
    Ok(())
}

impl PostgresLibrary {
    pub const SCHEMA: &'static str = "library";

    pub fn build_pool(config: &PostgresConfig) -> Result<PostgresPool, PostgresError> {
        PostgresPool::from_config_with_session_init(&config.small(), &[SEARCH_PATH])
    }

    pub async fn new(config: &PostgresConfig) -> Result<Self> {
        let pool = Self::build_pool(config).context("building the Library's pool")?;
        Self::with_pool(pool).await
    }

    pub async fn with_pool(pool: PostgresPool) -> Result<Self> {
        Self::migrate(&pool, refinery::Target::Latest).await?;
        Ok(Self { pool })
    }

    pub(super) async fn migrate(pool: &PostgresPool, to: refinery::Target) -> Result<()> {
        MigrationRunner::run(
            pool,
            &[MigrationSet::new(
                Self::SCHEMA,
                Box::new(Migrations(to)) as Box<dyn MigrationRun>,
            )],
        )
        .await
        .context("running the Library's migrations")
    }
}

#[async_trait]
impl LibraryStore for PostgresLibrary {
    async fn save(&self, draft: &Draft, at: DateTime<Utc>) -> Result<Result<Entry, Refused>> {
        let mut conn = self.pool.get().await?;
        let tx = conn.transaction().await?;
        saver(&tx, &[draft.owner.as_str()]).await?;
        if taken(&tx, &draft.owner, draft.kind, &draft.name, draft.id).await? {
            return Ok(Err(Refused::NameTaken(draft.name.clone())));
        }
        let row = match draft.id {
            None => {
                tx.query_one(
                    &format!(
                        "INSERT INTO entries AS e (id, owner, kind, name, description, shared, agent, \
                           head, created_at, updated_at) \
                         VALUES ($1, $2, $3, $4, $5, $6, $7, 1, $8, $8) RETURNING {ENTRY}"
                    ),
                    &[
                        &Uuid::new_v4(),
                        &draft.owner,
                        &draft.kind.as_str(),
                        &draft.name,
                        &draft.description,
                        &draft.shared,
                        &draft.agent,
                        &at,
                    ],
                )
                .await?
            }
            Some(id) => {
                let Some(row) = tx
                    .query_opt(
                        &format!(
                            "UPDATE entries AS e SET name = $4, description = $5, shared = $6, \
                               agent = $7, head = head + 1, updated_at = $8 \
                             WHERE id = $1 AND owner = $2 AND kind = $3 AND deleted_at IS NULL \
                             RETURNING {ENTRY}"
                        ),
                        &[
                            &id,
                            &draft.owner,
                            &draft.kind.as_str(),
                            &draft.name,
                            &draft.description,
                            &draft.shared,
                            &draft.agent,
                            &at,
                        ],
                    )
                    .await?
                else {
                    return Ok(Err(Refused::Missing));
                };
                row
            }
        };
        let saved = entry(&row)?;
        tx.execute(
            "INSERT INTO versions (entry, version, spec, note, agent, made_at) \
             VALUES ($1, $2, $3, $4, $5, $6)",
            &[
                &saved.id,
                &saved.head,
                &draft.spec,
                &draft.note,
                &draft.agent,
                &at,
            ],
        )
        .await?;
        due_again(&tx, &saved, at).await?;
        tx.commit().await?;
        Ok(Ok(saved))
    }

    async fn entry(&self, id: Uuid) -> Result<Option<Entry>> {
        self.pool
            .get()
            .await?
            .query_opt(
                &format!("SELECT {ENTRY} FROM entries e WHERE id = $1 AND deleted_at IS NULL"),
                &[&id],
            )
            .await?
            .as_ref()
            .map(entry)
            .transpose()
    }

    async fn live(&self, ids: &[Uuid]) -> Result<Vec<(Entry, serde_json::Value)>> {
        self.pool
            .get()
            .await?
            .query(
                &format!(
                    "SELECT {ENTRY}, v.spec FROM entries e \
                     JOIN versions v ON v.entry = e.id AND v.version = COALESCE(e.published, e.head) \
                     WHERE e.id = ANY($1) AND e.deleted_at IS NULL"
                ),
                &[&ids],
            )
            .await?
            .iter()
            .map(|row| Ok((entry(row)?, row.get("spec"))))
            .collect()
    }

    async fn version(&self, id: Uuid, version: i32) -> Result<Option<Version>> {
        Ok(self
            .pool
            .get()
            .await?
            .query_opt(
                "SELECT v.entry, v.version, v.spec, v.note, v.agent, v.made_at FROM versions v \
                 JOIN entries e ON e.id = v.entry \
                 WHERE v.entry = $1 AND v.version = $2 AND e.deleted_at IS NULL",
                &[&id, &version],
            )
            .await?
            .map(|row| Version {
                entry: row.get("entry"),
                version: row.get("version"),
                spec: row.get("spec"),
                note: row.get("note"),
                agent: row.get("agent"),
                made_at: row.get("made_at"),
            }))
    }

    async fn list(&self, reader: &str, filter: &Filter, limit: usize) -> Result<Vec<Entry>> {
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let kind = filter.kind.map(Kind::as_str);
        let published = filter.status.map(|s| s == Status::Published);
        let search = filter.search.as_deref().map(|q| {
            format!(
                "%{}%",
                q.replace('\\', "\\\\")
                    .replace('%', "\\%")
                    .replace('_', "\\_")
            )
        });
        self.pool
            .get()
            .await?
            .query(
                &format!(
                    "SELECT {ENTRY} FROM entries e \
                     JOIN versions v ON v.entry = e.id AND v.version = COALESCE(e.published, e.head) \
                     WHERE e.deleted_at IS NULL AND (e.owner = $1 OR e.shared) \
                       AND ($2::text IS NULL OR e.kind = $2) \
                       AND ($3::bool IS NULL OR (e.published IS NOT NULL) = $3) \
                       AND ($4::text IS NULL OR e.name ILIKE $4 OR e.description ILIKE $4 \
                            OR v.spec::text ILIKE $4) \
                     ORDER BY e.updated_at DESC, e.id LIMIT $5"
                ),
                &[&reader, &kind, &published, &search, &limit],
            )
            .await?
            .iter()
            .map(entry)
            .collect()
    }

    async fn publish(
        &self,
        owner: &str,
        id: Uuid,
        version: Option<i32>,
        at: DateTime<Utc>,
    ) -> Result<Option<Entry>> {
        let mut conn = self.pool.get().await?;
        let tx = conn.transaction().await?;
        saver(&tx, &[owner]).await?;
        let Some(row) = tx
            .query_opt(
                &format!(
                    "UPDATE entries AS e SET published = $3, updated_at = $4 \
                     WHERE id = $1 AND owner = $2 AND deleted_at IS NULL \
                       AND ($3::int IS NULL OR ($3 >= 1 AND $3 <= head)) \
                     RETURNING {ENTRY}"
                ),
                &[&id, &owner, &version, &at],
            )
            .await?
        else {
            return Ok(None);
        };
        let published = entry(&row)?;
        due_again(&tx, &published, at).await?;
        tx.commit().await?;
        Ok(Some(published))
    }

    async fn delete(&self, owner: &str, id: Uuid, at: DateTime<Utc>) -> Result<bool> {
        let mut conn = self.pool.get().await?;
        let tx = conn.transaction().await?;
        let gone = tx
            .execute(
                "UPDATE entries SET deleted_at = $3 WHERE id = $1 AND owner = $2 AND deleted_at IS NULL",
                &[&id, &owner, &at],
            )
            .await?
            > 0;
        if gone {
            tx.execute("DELETE FROM feed_snapshots WHERE feed = $1", &[&id])
                .await?;
            tx.execute("DELETE FROM feed_watches WHERE feed = $1", &[&id])
                .await?;
        }
        tx.commit().await?;
        Ok(gone)
    }

    async fn snapshots(&self, feeds: &[Uuid]) -> Result<Vec<Snapshot>> {
        self.pool
            .get()
            .await?
            .query(
                &format!("SELECT {SNAPSHOT} FROM feed_snapshots WHERE feed = ANY($1)"),
                &[&feeds],
            )
            .await?
            .iter()
            .map(snapshot)
            .collect()
    }

    async fn watch(&self, feeds: &[Uuid], person: &str, until: DateTime<Utc>) -> Result<()> {
        self.pool
            .get()
            .await?
            .execute(
                "INSERT INTO feed_watches (feed, person, until) \
                 SELECT id, $2, $3 FROM entries WHERE id = ANY($1) AND deleted_at IS NULL \
                 ON CONFLICT (feed, person) DO UPDATE \
                   SET until = GREATEST(feed_watches.until, EXCLUDED.until)",
                &[&feeds, &person, &until],
            )
            .await?;
        Ok(())
    }

    async fn watchers(&self, feed: Uuid, at: DateTime<Utc>) -> Result<Vec<String>> {
        Ok(self
            .pool
            .get()
            .await?
            .query(
                "SELECT person FROM feed_watches WHERE feed = $1 AND until > $2 ORDER BY person",
                &[&feed, &at],
            )
            .await?
            .iter()
            .map(|row| row.get("person"))
            .collect())
    }

    async fn take_due(
        &self,
        at: DateTime<Utc>,
        lease: TimeDelta,
        limit: usize,
    ) -> Result<Vec<Due>> {
        let until = at + lease;
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let depth = i32::try_from(super::feed::MAX_DEPTH).unwrap_or(i32::MAX);
        self.pool
            .get()
            .await?
            .query(
                &format!(
                    "WITH RECURSIVE placed (feed, depth) AS ( \
                       SELECT DISTINCT (part->>'feed')::uuid, 0 FROM placements p \
                       JOIN dashboards d ON d.id = p.dashboard \
                       JOIN entries e ON e.id = p.item AND e.deleted_at IS NULL \
                         AND e.kind <> 'feed' AND (e.owner = d.owner OR e.shared) \
                       JOIN versions v ON v.entry = e.id AND v.version = CASE p.follow \
                         WHEN 'published' THEN COALESCE(e.published, e.head) ELSE p.follow::int END \
                       CROSS JOIN LATERAL jsonb_array_elements(CASE jsonb_typeof(v.spec->'parts') \
                         WHEN 'array' THEN v.spec->'parts' ELSE '[]'::jsonb END) part \
                       WHERE p.hub = $4 AND part->>'feed' ~ {UUID_TEXT} \
                       UNION \
                       SELECT (input.value #>> '{{}}')::uuid, placed.depth + 1 FROM placed \
                       JOIN entries e ON e.id = placed.feed AND e.deleted_at IS NULL \
                       JOIN versions v ON v.entry = e.id AND v.version = COALESCE(e.published, e.head) \
                       CROSS JOIN LATERAL jsonb_each(CASE jsonb_typeof(v.spec->'source'->'inputs') \
                         WHEN 'object' THEN v.spec->'source'->'inputs' ELSE '{{}}'::jsonb END) input \
                       WHERE placed.depth < $5 AND input.value #>> '{{}}' ~ {UUID_TEXT}), \
                     scheduled AS ( \
                       SELECT DISTINCT placed.feed FROM placed \
                       JOIN entries e ON e.id = placed.feed AND e.deleted_at IS NULL \
                       JOIN versions v ON v.entry = e.id AND v.version = COALESCE(e.published, e.head) \
                       WHERE COALESCE(v.spec->'refresh'->>'mode', 'every') = 'every'), \
                     due AS ( \
                       UPDATE feed_snapshots s SET lease_until = $2 \
                       FROM (SELECT feed FROM feed_snapshots \
                             WHERE next_at <= $1 AND (lease_until IS NULL OR lease_until <= $1) \
                               AND (EXISTS (SELECT 1 FROM feed_watches w \
                                            WHERE w.feed = feed_snapshots.feed AND w.until > $1) \
                                    OR feed IN (SELECT feed FROM scheduled)) \
                               AND NOT EXISTS (SELECT 1 FROM entries le \
                                               JOIN versions lv ON lv.entry = le.id \
                                                AND lv.version = COALESCE(le.published, le.head) \
                                               WHERE le.id = feed_snapshots.feed \
                                                 AND lv.spec #> '{{source,linked}}' IS NOT NULL) \
                             ORDER BY next_at LIMIT $3 FOR UPDATE SKIP LOCKED) picked \
                       WHERE s.feed = picked.feed RETURNING s.feed, s.failures) \
                     SELECT {ENTRY}, v.spec, due.failures FROM due \
                     JOIN entries e ON e.id = due.feed AND e.deleted_at IS NULL \
                     JOIN versions v ON v.entry = e.id AND v.version = COALESCE(e.published, e.head)"
                ),
                &[&at, &until, &limit, &HERE, &depth],
            )
            .await?
            .iter()
            .map(|row| {
                Ok(Due {
                    entry: entry(row)?,
                    spec: row.get("spec"),
                    failures: row.get("failures"),
                })
            })
            .collect()
    }

    async fn settle(&self, feed: Uuid, version: i32, settled: &Settled) -> Result<bool> {
        let conn = self.pool.get().await?;
        let row = match settled {
            Settled::Fetched {
                frame,
                sealed_scopes,
                fetched_at,
                next_at,
            } => {
                let print = fingerprint(frame);
                conn.query_opt(
                    "WITH was AS (SELECT fingerprint, error FROM feed_snapshots \
                                  WHERE feed = $1 AND version = $2 FOR UPDATE) \
                     UPDATE feed_snapshots s SET frame = $3, fingerprint = $4, error = NULL, \
                       needs_grant = NULL, failures = 0, sealed_scopes = $5, fetched_at = $6, \
                       next_at = $7, lease_until = NULL \
                     FROM was WHERE s.feed = $1 AND s.version = $2 \
                     RETURNING (was.fingerprint IS DISTINCT FROM $4 OR was.error IS NOT NULL) AS changed",
                    &[
                        &feed,
                        &version,
                        &serde_json::to_value(frame)?,
                        &print,
                        sealed_scopes,
                        fetched_at,
                        next_at,
                    ],
                )
                .await?
            }
            Settled::Failed { error, next_at, .. } | Settled::Waiting { error, next_at } => {
                let failed = i32::from(matches!(settled, Settled::Failed { .. }));
                let needs_grant = settled.needs_grant();
                conn.query_opt(
                    "WITH was AS (SELECT error, needs_grant FROM feed_snapshots \
                                  WHERE feed = $1 AND version = $2 FOR UPDATE) \
                     UPDATE feed_snapshots s SET error = $3, needs_grant = $6, \
                       failures = s.failures + $5, next_at = $4, lease_until = NULL \
                     FROM was WHERE s.feed = $1 AND s.version = $2 \
                     RETURNING (was.error IS DISTINCT FROM $3 \
                                OR was.needs_grant IS DISTINCT FROM $6) AS changed",
                    &[&feed, &version, error, next_at, &failed, &needs_grant],
                )
                .await?
            }
        };
        Ok(row.is_some_and(|row| row.get("changed")))
    }

    async fn due_now(&self, feeds: &[Uuid], at: DateTime<Utc>) -> Result<()> {
        self.pool
            .get()
            .await?
            .execute(
                "UPDATE feed_snapshots SET next_at = $2 WHERE feed = ANY($1) AND next_at > $2",
                &[&feeds, &at],
            )
            .await?;
        Ok(())
    }

    async fn log_action(&self, log: &ActionLog) -> Result<()> {
        self.pool
            .get()
            .await?
            .execute(
                &format!(
                    "INSERT INTO action_log ({ACTION}) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)"
                ),
                &[
                    &log.id,
                    &log.owner,
                    &log.app,
                    &log.version,
                    &log.action,
                    &log.agent,
                    &serde_json::to_value(&log.calls)?,
                    &serde_json::to_value(&log.undo)?,
                    &log.done_at,
                ],
            )
            .await?;
        Ok(())
    }

    async fn claim_undo(
        &self,
        owner: &str,
        id: Uuid,
        since: DateTime<Utc>,
        at: DateTime<Utc>,
    ) -> Result<Option<ActionLog>> {
        self.pool
            .get()
            .await?
            .query_opt(
                &format!(
                    "UPDATE action_log SET undone_at = $4 \
                     WHERE id = $1 AND owner = $2 AND undone_at IS NULL AND done_at > $3 \
                       AND undo <> '[]'::jsonb \
                     RETURNING {ACTION}"
                ),
                &[&id, &owner, &since, &at],
            )
            .await?
            .as_ref()
            .map(action)
            .transpose()
    }

    async fn undo_left(&self, id: Uuid, left: &[Call]) -> Result<()> {
        if left.is_empty() {
            return Ok(());
        }
        self.pool
            .get()
            .await?
            .execute(
                "UPDATE action_log SET undo = $2, undone_at = NULL WHERE id = $1",
                &[&id, &serde_json::to_value(left)?],
            )
            .await?;
        Ok(())
    }

    async fn prune(&self, before: DateTime<Utc>) -> Result<u64> {
        let conn = self.pool.get().await?;
        let watches = conn
            .execute("DELETE FROM feed_watches WHERE until < $1", &[&before])
            .await?;
        let clicks = conn
            .execute("DELETE FROM action_log WHERE done_at < $1", &[&before])
            .await?;
        Ok(watches + clicks)
    }

    async fn dashboards(&self, owner: &str) -> Result<Vec<Dashboard>> {
        let conn = self.pool.get().await?;
        let rows = conn
            .query(
                &format!(
                    "SELECT {DASHBOARD} FROM dashboards d WHERE d.owner = $1 \
                     ORDER BY lower(d.name), d.id"
                ),
                &[&owner],
            )
            .await?;
        dashboards_of(&**conn, &rows).await
    }

    async fn dashboard(&self, owner: &str, id: Uuid) -> Result<Option<Dashboard>> {
        let conn = self.pool.get().await?;
        let rows = conn
            .query(
                &format!("SELECT {DASHBOARD} FROM dashboards d WHERE d.id = $1 AND d.owner = $2"),
                &[&id, &owner],
            )
            .await?;
        Ok(dashboards_of(&**conn, &rows).await?.into_iter().next())
    }

    async fn save_dashboard(
        &self,
        owner: &str,
        at_revision: Option<(Uuid, i32)>,
        plan: &Plan,
        at: DateTime<Utc>,
    ) -> Result<Result<Dashboard, Clash>> {
        let mut conn = self.pool.get().await?;
        let tx = conn.transaction().await?;
        saver(&tx, &[owner]).await?;
        let kept = keep_dashboard(&tx, owner, at_revision, plan, at).await?;
        if kept.is_ok() {
            tx.commit().await?;
        }
        Ok(kept)
    }

    async fn start_dashboards(
        &self,
        owner: &str,
        plan: &Plan,
        at: DateTime<Utc>,
    ) -> Result<Option<Dashboard>> {
        const GIVEN: &str = "SELECT 1 FROM dashboards_started WHERE owner = $1 AND given";
        let mut conn = self.pool.get().await?;
        if conn.query_opt(GIVEN, &[&owner]).await?.is_some() {
            return Ok(None);
        }
        let tx = conn.transaction().await?;
        saver(&tx, &[owner]).await?;
        if tx.query_opt(GIVEN, &[&owner]).await?.is_some() {
            return Ok(None);
        }
        let kept = keep_dashboard(&tx, owner, None, plan, at).await?.ok();
        if let Some(given) = &kept {
            tx.execute(
                "UPDATE dashboards SET given = true WHERE id = $1",
                &[&given.id],
            )
            .await?;
        }
        tx.execute(
            "INSERT INTO dashboards_started (owner, at, overview, given) VALUES ($1, $2, $3, true) \
             ON CONFLICT (owner) DO UPDATE \
               SET given = true, overview = GREATEST(dashboards_started.overview, EXCLUDED.overview)",
            &[&owner, &at, &EDITION],
        )
        .await?;
        tx.commit().await?;
        Ok(kept)
    }

    async fn renew_dashboards(
        &self,
        owner: &str,
        edition: i32,
        renew: Renew,
        at: DateTime<Utc>,
    ) -> Result<Option<Dashboard>> {
        const BEHIND: &str =
            "SELECT overview FROM dashboards_started WHERE owner = $1 AND overview < $2";
        let mut conn = self.pool.get().await?;
        if conn.query_opt(BEHIND, &[&owner, &edition]).await?.is_none() {
            return Ok(None);
        }
        let tx = conn.transaction().await?;
        saver(&tx, &[owner]).await?;
        let Some(had) = tx.query_opt(BEHIND, &[&owner, &edition]).await? else {
            return Ok(None);
        };
        let rows = tx
            .query(
                &format!("SELECT {DASHBOARD} FROM dashboards d WHERE d.owner = $1 AND d.given"),
                &[&owner],
            )
            .await?;
        let theirs = dashboards_of(&*tx, &rows).await?;
        let renewed = match renew(&theirs, had.get::<_, i32>("overview")) {
            Some(r) => keep_dashboard(&tx, owner, Some((r.id, r.revision)), &r.plan, at)
                .await?
                .ok(),
            None => None,
        };
        tx.execute(
            "UPDATE dashboards_started SET overview = $2 WHERE owner = $1",
            &[&owner, &edition],
        )
        .await?;
        tx.commit().await?;
        Ok(renewed)
    }

    async fn delete_dashboard(&self, owner: &str, id: Uuid) -> Result<bool> {
        Ok(self
            .pool
            .get()
            .await?
            .execute(
                "DELETE FROM dashboards WHERE id = $1 AND owner = $2",
                &[&id, &owner],
            )
            .await?
            > 0)
    }

    async fn placing(&self, items: &[Uuid]) -> Result<Vec<Placed>> {
        Ok(self
            .pool
            .get()
            .await?
            .query(
                "SELECT p.item, d.id, d.owner, d.name FROM placements p \
                 JOIN dashboards d ON d.id = p.dashboard \
                 WHERE p.hub = $1 AND p.item = ANY($2) ORDER BY lower(d.name), d.id",
                &[&HERE, &items],
            )
            .await?
            .iter()
            .map(|row| Placed {
                item: row.get("item"),
                dashboard: row.get("id"),
                owner: row.get("owner"),
                name: row.get("name"),
            })
            .collect())
    }

    async fn granted(&self, skill: &str, owner: Option<&str>, at: DateTime<Utc>) -> Result<u64> {
        Ok(self
            .pool
            .get()
            .await?
            .execute(
                "UPDATE feed_snapshots s SET next_at = $3, failures = 0 FROM entries e \
                 WHERE e.id = s.feed AND s.needs_grant = $1 AND ($2::text IS NULL OR e.owner = $2)",
                &[&skill, &owner, &at],
            )
            .await?)
    }
}

#[async_trait]
impl OwnedRows for PostgresLibrary {
    async fn people(&self) -> Result<Vec<(String, u64)>> {
        Ok(self
            .pool
            .get()
            .await?
            .query(
                "SELECT person, count(*)::bigint AS held FROM ( \
                   SELECT owner AS person FROM entries \
                   UNION ALL SELECT person FROM feed_watches \
                   UNION ALL SELECT owner FROM action_log \
                   UNION ALL SELECT owner FROM dashboards) rows \
                 GROUP BY person ORDER BY person",
                &[],
            )
            .await?
            .iter()
            .map(|row| {
                let held: i64 = row.get("held");
                (row.get("person"), u64::try_from(held).unwrap_or_default())
            })
            .collect())
    }

    async fn held(&self, owner: &str) -> Result<u64> {
        let held: i64 = self
            .pool
            .get()
            .await?
            .query_one(
                "SELECT (SELECT count(*) FROM entries WHERE owner = $1) \
                      + (SELECT count(*) FROM feed_watches WHERE person = $1) \
                      + (SELECT count(*) FROM action_log WHERE owner = $1) \
                      + (SELECT count(*) FROM dashboards WHERE owner = $1) AS held",
                &[&owner],
            )
            .await?
            .get("held");
        Ok(u64::try_from(held).unwrap_or_default())
    }

    async fn reassign(&self, from: &str, into: &str) -> Result<()> {
        let mut conn = self.pool.get().await?;
        let tx = conn.transaction().await?;
        saver(&tx, &[from, into]).await?;
        let moving = tx
            .query(
                "SELECT id, kind, name FROM entries WHERE owner = $1 AND deleted_at IS NULL ORDER BY created_at",
                &[&from],
            )
            .await?;
        for row in &moving {
            let id: Uuid = row.get("id");
            let kind: String = row.get("kind");
            let name: String = row.get("name");
            let names: Vec<String> = tx
                .query(
                    "SELECT name FROM entries WHERE owner = $1 AND kind = $2 AND deleted_at IS NULL",
                    &[&into, &kind],
                )
                .await?
                .iter()
                .map(|r| r.get("name"))
                .collect();
            tx.execute(
                "UPDATE entries SET owner = $2, name = $3 WHERE id = $1",
                &[&id, &into, &free_name(&name, &names)],
            )
            .await?;
        }
        tx.execute(
            "UPDATE entries SET owner = $2 WHERE owner = $1",
            &[&from, &into],
        )
        .await?;
        tx.execute(
            "INSERT INTO feed_watches (feed, person, until) \
             SELECT feed, $2, until FROM feed_watches WHERE person = $1 \
             ON CONFLICT (feed, person) DO UPDATE \
               SET until = GREATEST(feed_watches.until, EXCLUDED.until)",
            &[&from, &into],
        )
        .await?;
        tx.execute("DELETE FROM feed_watches WHERE person = $1", &[&from])
            .await?;
        tx.execute(
            "UPDATE action_log SET owner = $2 WHERE owner = $1",
            &[&from, &into],
        )
        .await?;
        let boards = tx
            .query(
                "SELECT id, name FROM dashboards WHERE owner = $1 ORDER BY created_at, id",
                &[&from],
            )
            .await?;
        for row in &boards {
            let id: Uuid = row.get("id");
            let name: String = row.get("name");
            let names: Vec<String> = tx
                .query("SELECT name FROM dashboards WHERE owner = $1", &[&into])
                .await?
                .iter()
                .map(|r| r.get("name"))
                .collect();
            tx.execute(
                "UPDATE dashboards SET owner = $2, name = $3 WHERE id = $1",
                &[&id, &into, &free_name(&name, &names)],
            )
            .await?;
        }
        tx.execute(
            "INSERT INTO dashboards_started (owner, at, overview, given) \
             SELECT $2, at, overview, given FROM dashboards_started WHERE owner = $1 \
             ON CONFLICT (owner) DO UPDATE \
               SET overview = GREATEST(dashboards_started.overview, EXCLUDED.overview), \
                   given = dashboards_started.given OR EXCLUDED.given",
            &[&from, &into],
        )
        .await?;
        tx.execute("DELETE FROM dashboards_started WHERE owner = $1", &[&from])
            .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn forget(&self, owner: &str) -> Result<()> {
        let mut conn = self.pool.get().await?;
        let tx = conn.transaction().await?;
        tx.execute("DELETE FROM entries WHERE owner = $1", &[&owner])
            .await?;
        tx.execute("DELETE FROM feed_watches WHERE person = $1", &[&owner])
            .await?;
        tx.execute("DELETE FROM action_log WHERE owner = $1", &[&owner])
            .await?;
        tx.execute("DELETE FROM dashboards WHERE owner = $1", &[&owner])
            .await?;
        tx.execute("DELETE FROM dashboards_started WHERE owner = $1", &[&owner])
            .await?;
        tx.commit().await?;
        Ok(())
    }
}
