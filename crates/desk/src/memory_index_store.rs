//! What session memory's index worker keeps in Postgres: the outbox (closed
//! exchanges not yet in the index), the deletions still to run, and what
//! reconcile and a rebuild compare and reset. Postgres is the record; the
//! index is made again from it whenever it must be.

use std::collections::{HashMap, HashSet};

use eyre::{Context, Result};
use uuid::Uuid;

use crate::memory::passage::{IndexRow, PassageKind, Purge};
use crate::memory::reach::Bound;
use crate::memory_derive_store::ITEMS_LOCKED;
use crate::memory_store::queue_purge_of;
use crate::store::DeskStore;

/// Session memory's tables, as their data is measured.
const MEMORY_TABLES: [&str; 8] = [
    "memory_exchanges",
    "memory_items",
    "memory_derive",
    "memory_derive_reads",
    "memory_reads",
    "memory_forgotten",
    "memory_purges",
    "memory_sessions",
];

/// `$1`'s exchanges, locked in id order. Every write of many exchanges
/// locks them so (forget, the sweep, the worker), so none waits on another
/// that waits on it.
pub(crate) const LOCKED_IDS: &str =
    "SELECT id FROM memory_exchanges WHERE id = ANY($1) ORDER BY id FOR UPDATE";

/// An exchange the index should hold: closed, and not past its session's
/// cap. The outbox, reconcile and the cap all read this one predicate.
const BELONGS: &str = "ended IS NOT NULL AND NOT past_cap";

/// An exchange's text's version: what tells a row written to the index
/// from one changed since. Its parts are kept apart, so no two texts read
/// as one.
const VERSION: &str = "md5(ask || chr(31) || answer || chr(31) || steps::text)";

/// [`VERSION`] of the row `prefix` names (`m.`).
fn version_of(prefix: &str) -> String {
    format!("md5({prefix}ask || chr(31) || {prefix}answer || chr(31) || {prefix}steps::text)")
}

/// How often an exchange that fails on its own is tried before it is set
/// aside.
pub const INDEX_TRIES: i32 = 5;

/// The columns an [`IndexRow`] is read from, then its text's version.
fn row_columns() -> String {
    format!("id, session, group_id, project, at, ask, answer, steps, compaction, {VERSION}")
}

/// A note's passage's version: its kind, its text and whether it still
/// holds, kept apart. Only notes still held are in the index: one replaced
/// is purged from it, and stays in Postgres for the panel.
const ITEM_VERSION: &str = "md5(kind || chr(31) || text || chr(31) || (valid_to IS NULL)::text)";

/// [`ITEM_VERSION`] of the row `prefix` names (`m.`).
fn item_version_of(prefix: &str) -> String {
    format!(
        "md5({prefix}kind || chr(31) || {prefix}text || chr(31) || ({prefix}valid_to IS NULL)::text)"
    )
}

/// The columns a note's [`IndexRow`] is read from, then its version.
fn item_columns() -> String {
    format!(
        "id, session, group_id, project, valid_from, kind, text, valid_to IS NULL, {ITEM_VERSION}"
    )
}

fn item_pending_of(r: &tokio_postgres::Row) -> Result<Option<Pending>> {
    let Some(kind) = crate::memory::derive::ItemKind::parse(r.try_get(5)?) else {
        return Ok(None);
    };
    Ok(Some(Pending {
        row: IndexRow {
            id: r.try_get(0)?,
            session: r.try_get(1)?,
            group: r.try_get(2)?,
            project: r.try_get(3)?,
            at: r.try_get(4)?,
            ask: String::new(),
            answer: String::new(),
            steps: Vec::new(),
            compaction: false,
            item: Some(crate::memory::passage::IndexItem {
                kind,
                text: r.try_get(6)?,
                valid: r.try_get(7)?,
            }),
        },
        version: r.try_get(8)?,
    }))
}

fn items_of(rows: &[tokio_postgres::Row]) -> Result<Vec<Pending>> {
    Ok(rows
        .iter()
        .map(item_pending_of)
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .flatten()
        .collect())
}

/// `group_id` is `group`, as SQL the indexes serve: `$n` when it is a group.
fn group_is(group: Option<&str>, n: usize) -> String {
    match group {
        Some(_) => format!("group_id = ${n}"),
        None => "group_id IS NULL".into(),
    }
}

/// An outbox row as claimed: what to write, and the version of its text
/// it was read at, so a row whose text changed meanwhile isn't marked
/// written.
#[derive(Debug, Clone, PartialEq)]
pub struct Pending {
    pub row: IndexRow,
    pub version: String,
}

/// How often a deletion that fails while the index answers otherwise is
/// tried before it is set aside.
pub const PURGE_TRIES: i32 = 8;

/// An index deletion still to run.
#[derive(Debug, Clone, PartialEq)]
pub struct QueuedPurge {
    pub id: Uuid,
    pub collection: String,
    /// None when what was kept can't be read: it is set aside.
    pub purge: Option<Purge>,
    pub tries: i32,
}

fn pending_of(r: &tokio_postgres::Row) -> Result<Pending> {
    Ok(Pending {
        row: IndexRow {
            id: r.try_get(0)?,
            session: r.try_get(1)?,
            group: r.try_get(2)?,
            project: r.try_get(3)?,
            at: r.try_get(4)?,
            ask: r.try_get(5)?,
            answer: r.try_get(6)?,
            steps: serde_json::from_value(r.try_get(7)?).unwrap_or_default(),
            compaction: r.try_get(8)?,
            item: None,
        },
        version: r.try_get(9)?,
    })
}

impl DeskStore {
    /// The oldest `limit` notes and closed exchanges not yet in the index:
    /// notes first, as they are few and stand for many exchanges.
    pub async fn index_pending(&self, limit: i64) -> Result<Vec<Pending>> {
        let client = self.pool().get().await?;
        let mut pending = items_of(
            &client
                .query(
                    &format!(
                        "SELECT {} FROM memory_items \
                         WHERE indexed_at IS NULL AND valid_to IS NULL AND index_tries < $2 \
                         ORDER BY written_at, id LIMIT $1",
                        item_columns()
                    ),
                    &[&limit, &INDEX_TRIES],
                )
                .await
                .context("reading the index's outbox of notes")?,
        )?;
        let left = limit - i64::try_from(pending.len()).unwrap_or(limit);
        if left > 0 {
            for r in client
                .query(
                    &format!(
                        "SELECT {} FROM memory_exchanges \
                         WHERE indexed_at IS NULL AND {BELONGS} AND index_tries < $2 \
                         ORDER BY at, id LIMIT $1",
                        row_columns()
                    ),
                    &[&left, &INDEX_TRIES],
                )
                .await
                .context("reading the index's outbox")?
                .iter()
            {
                pending.push(pending_of(r)?);
            }
        }
        Ok(pending)
    }

    /// How many closed exchanges aren't in the index yet, of `groups` when
    /// set (`None` in it: ungrouped); not those set aside.
    pub async fn index_backlog(&self, groups: Option<&[Option<String>]>) -> Result<i64> {
        let client = self.pool().get().await?;
        let (any, named, ungrouped) = match groups {
            None => (true, Vec::new(), false),
            Some(g) => (
                false,
                g.iter().flatten().cloned().collect::<Vec<String>>(),
                g.iter().any(Option::is_none),
            ),
        };
        Ok(client
            .query_one(
                &format!(
                    "SELECT (SELECT COUNT(*) FROM memory_exchanges WHERE indexed_at IS NULL \
                       AND {BELONGS} AND index_tries < $4 \
                       AND ($1 OR group_id = ANY($2) OR ($3 AND group_id IS NULL))) \
                     + (SELECT COUNT(*) FROM memory_items WHERE indexed_at IS NULL \
                       AND valid_to IS NULL AND index_tries < $4 \
                       AND ($1 OR group_id = ANY($2) OR ($3 AND group_id IS NULL)))"
                ),
                &[&any, &named, &ungrouped, &INDEX_TRIES],
            )
            .await?
            .try_get(0)?)
    }

    /// How many of `group`'s exchanges aren't in the index yet.
    pub async fn index_unwritten(&self, group: Option<&str>) -> Result<i64> {
        let client = self.pool().get().await?;
        let sql = format!(
            "SELECT (SELECT COUNT(*) FROM memory_exchanges WHERE {g} AND indexed_at IS NULL \
               AND {BELONGS}) \
             + (SELECT COUNT(*) FROM memory_items WHERE {g} AND indexed_at IS NULL \
               AND valid_to IS NULL)",
            g = group_is(group, 1)
        );
        let row = match group {
            Some(g) => client.query_one(&sql, &[&g]).await?,
            None => client.query_one(&sql, &[]).await?,
        };
        Ok(row.try_get(0)?)
    }

    /// Whether the index should hold any of `group`'s exchanges by now.
    pub async fn index_holds_any(&self, group: Option<&str>) -> Result<bool> {
        let client = self.pool().get().await?;
        let sql = format!(
            "SELECT EXISTS (SELECT 1 FROM memory_exchanges WHERE {g} AND indexed_at IS NOT NULL \
               AND {BELONGS}) \
             OR EXISTS (SELECT 1 FROM memory_items WHERE {g} AND indexed_at IS NOT NULL \
               AND valid_to IS NULL)",
            g = group_is(group, 1)
        );
        let row = match group {
            Some(g) => client.query_one(&sql, &[&g]).await?,
            None => client.query_one(&sql, &[]).await?,
        };
        Ok(row.try_get(0)?)
    }

    /// Marks `written` as in the index, each only if its text is still the
    /// version that was written and it still belongs there. How many were.
    pub async fn index_written(&self, written: &[(Uuid, String)]) -> Result<u64> {
        let client = self.pool().get().await?;
        let (ids, versions): (Vec<Uuid>, Vec<String>) = written.iter().cloned().unzip();
        let notes = client
            .execute(
                &format!(
                    "WITH l AS ({ITEMS_LOCKED}) \
                     UPDATE memory_items m SET indexed_at = now(), index_tries = 0 \
                     FROM l JOIN unnest($1::uuid[], $2::text[]) AS v(id, version) ON v.id = l.id \
                     WHERE m.id = l.id AND m.valid_to IS NULL AND {} = v.version",
                    item_version_of("m.")
                ),
                &[&ids, &versions],
            )
            .await?;
        Ok(notes
            + client
                .execute(
                    &format!(
                        "WITH l AS ({LOCKED_IDS}) \
                     UPDATE memory_exchanges m SET indexed_at = now(), index_tries = 0 \
                     FROM l JOIN unnest($1::uuid[], $2::text[]) AS v(id, version) ON v.id = l.id \
                     WHERE m.id = l.id AND m.{BELONGS} \
                       AND {} = v.version",
                        version_of("m.")
                    ),
                    &[&ids, &versions],
                )
                .await?)
    }

    /// Queues every exchange of `group` (`None`: ungrouped) to be written
    /// to the index again: its collection was made afresh. How many.
    pub async fn index_requeue_group(&self, group: Option<&str>) -> Result<u64> {
        let mut client = self.pool().get().await?;
        let tx = client.transaction().await?;
        tx.batch_execute(workforce_postgres::UNLIMITED).await?;
        let sql = format!(
            "UPDATE memory_exchanges SET indexed_at = NULL WHERE id IN ( \
               SELECT id FROM memory_exchanges WHERE {} AND indexed_at IS NOT NULL \
               ORDER BY id FOR UPDATE)",
            group_is(group, 1)
        );
        let notes = format!(
            "UPDATE memory_items SET indexed_at = NULL WHERE id IN ( \
               SELECT id FROM memory_items WHERE {} AND indexed_at IS NOT NULL \
               AND valid_to IS NULL ORDER BY id FOR UPDATE)",
            group_is(group, 1)
        );
        let queued = match group {
            Some(g) => tx.execute(&sql, &[&g]).await? + tx.execute(&notes, &[&g]).await?,
            None => tx.execute(&sql, &[]).await? + tx.execute(&notes, &[]).await?,
        };
        tx.commit().await?;
        Ok(queued)
    }

    /// Notes another failed try of each of `ids`, written on its own: one
    /// tried [`INDEX_TRIES`] times is set aside until its text changes or
    /// the index is rebuilt. Which were set aside now.
    pub async fn index_tried(&self, ids: &[Uuid]) -> Result<Vec<Uuid>> {
        let client = self.pool().get().await?;
        let mut rows = client
            .query(
                &format!(
                    "UPDATE memory_exchanges SET index_tries = index_tries + 1 \
                     WHERE id IN ({LOCKED_IDS}) RETURNING id, index_tries"
                ),
                &[&ids],
            )
            .await?;
        rows.extend(
            client
                .query(
                    &format!(
                        "UPDATE memory_items SET index_tries = index_tries + 1 \
                         WHERE id IN ({ITEMS_LOCKED}) RETURNING id, index_tries"
                    ),
                    &[&ids],
                )
                .await?,
        );
        rows.iter()
            .filter(|r| r.get::<_, i32>(1) >= INDEX_TRIES)
            .map(|r| Ok(r.try_get(0)?))
            .collect()
    }

    /// Gives every exchange set aside its tries again. How many.
    pub async fn index_retry_set_aside(&self) -> Result<u64> {
        let mut client = self.pool().get().await?;
        let tx = client.transaction().await?;
        tx.batch_execute(workforce_postgres::UNLIMITED).await?;
        // Exchanges before notes, as a rebuild locks them.
        let exchanges = tx
            .execute(
                &format!(
                    "UPDATE memory_exchanges SET index_tries = 0 WHERE id IN ( \
                       SELECT id FROM memory_exchanges WHERE indexed_at IS NULL AND {BELONGS} \
                       AND index_tries >= $1 ORDER BY id FOR UPDATE)"
                ),
                &[&INDEX_TRIES],
            )
            .await?;
        let notes = tx
            .execute(
                "UPDATE memory_items SET index_tries = 0 WHERE id IN ( \
                   SELECT id FROM memory_items \
                   WHERE indexed_at IS NULL AND valid_to IS NULL AND index_tries >= $1 \
                   ORDER BY id FOR UPDATE)",
                &[&INDEX_TRIES],
            )
            .await?;
        tx.commit().await?;
        Ok(exchanges + notes)
    }

    /// How many exchanges are set aside, failing on their own.
    pub async fn index_set_aside(&self) -> Result<i64> {
        let client = self.pool().get().await?;
        Ok(client
            .query_one(
                &format!(
                    "SELECT (SELECT COUNT(*) FROM memory_exchanges \
                       WHERE indexed_at IS NULL AND {BELONGS} AND index_tries >= $1) \
                     + (SELECT COUNT(*) FROM memory_items \
                       WHERE indexed_at IS NULL AND valid_to IS NULL AND index_tries >= $1)"
                ),
                &[&INDEX_TRIES],
            )
            .await?
            .try_get(0)?)
    }

    /// Queues `ids` to be written to the index again.
    pub async fn index_requeue(&self, ids: &[Uuid]) -> Result<u64> {
        let client = self.pool().get().await?;
        let notes = client
            .execute(
                &format!(
                    "UPDATE memory_items SET indexed_at = NULL \
                     WHERE id IN ({ITEMS_LOCKED}) AND valid_to IS NULL"
                ),
                &[&ids],
            )
            .await?;
        Ok(notes
            + client
                .execute(
                    &format!(
                        "UPDATE memory_exchanges SET indexed_at = NULL WHERE id IN ({LOCKED_IDS})"
                    ),
                    &[&ids],
                )
                .await?)
    }

    /// A page of `group`'s exchanges Postgres says the index holds, by id
    /// after `after`.
    pub async fn index_held_page(
        &self,
        group: Option<&str>,
        after: Option<Uuid>,
        limit: i64,
    ) -> Result<Vec<Pending>> {
        let client = self.pool().get().await?;
        let sql = format!(
            "SELECT {} FROM memory_exchanges \
             WHERE {} AND indexed_at IS NOT NULL AND {BELONGS} \
               AND ($1::uuid IS NULL OR id > $1) ORDER BY id LIMIT $2",
            row_columns(),
            group_is(group, 3)
        );
        let rows = match group {
            Some(g) => client.query(&sql, &[&after, &limit, &g]).await?,
            None => client.query(&sql, &[&after, &limit]).await?,
        };
        rows.iter().map(pending_of).collect()
    }

    /// A page of `group`'s notes Postgres says the index holds, by id
    /// after `after`.
    pub async fn index_held_items_page(
        &self,
        group: Option<&str>,
        after: Option<Uuid>,
        limit: i64,
    ) -> Result<Vec<Pending>> {
        let client = self.pool().get().await?;
        let sql = format!(
            "SELECT {} FROM memory_items \
             WHERE {} AND indexed_at IS NOT NULL AND valid_to IS NULL \
               AND ($1::uuid IS NULL OR id > $1) ORDER BY id LIMIT $2",
            item_columns(),
            group_is(group, 3)
        );
        let rows = match group {
            Some(g) => client.query(&sql, &[&after, &limit, &g]).await?,
            None => client.query(&sql, &[&after, &limit]).await?,
        };
        items_of(&rows)
    }

    /// Which of `ids` are exchanges or notes the index should hold, in
    /// `group`.
    pub async fn index_belonging(
        &self,
        group: Option<&str>,
        ids: &[Uuid],
    ) -> Result<HashSet<Uuid>> {
        let client = self.pool().get().await?;
        let sql = format!(
            "SELECT id FROM memory_exchanges WHERE id = ANY($1) AND {g} AND {BELONGS} \
             UNION SELECT id FROM memory_items WHERE id = ANY($1) AND {g} AND valid_to IS NULL",
            g = group_is(group, 2)
        );
        let rows = match group {
            Some(g) => client.query(&sql, &[&ids, &g]).await?,
            None => client.query(&sql, &[&ids]).await?,
        };
        rows.iter().map(|r| Ok(r.try_get(0)?)).collect()
    }

    /// Every group session memory holds exchanges of (`None`: ungrouped).
    pub async fn memory_groups(&self) -> Result<Vec<Option<String>>> {
        let client = self.pool().get().await?;
        // A walk of the scope index, one step per group, rather than a scan
        // of every exchange: this is asked on every search.
        client
            .query(
                "WITH RECURSIVE g(id) AS ( \
                   SELECT min(group_id) FROM memory_exchanges \
                   UNION ALL SELECT (SELECT min(group_id) FROM memory_exchanges WHERE group_id > g.id) \
                   FROM g WHERE g.id IS NOT NULL) \
                 SELECT id FROM g WHERE id IS NOT NULL \
                 UNION SELECT NULL WHERE EXISTS (SELECT 1 FROM memory_exchanges WHERE group_id IS NULL) \
                 UNION SELECT DISTINCT group_id FROM memory_items",
                &[],
            )
            .await?
            .iter()
            .map(|r| Ok(r.try_get(0)?))
            .collect()
    }

    /// The oldest `limit` index deletions not yet done.
    pub async fn purges_pending(&self, limit: i64) -> Result<Vec<QueuedPurge>> {
        let client = self.pool().get().await?;
        client
            .query(
                "SELECT id, collection, filter, tries FROM memory_purges \
                 WHERE done_at IS NULL AND set_aside_at IS NULL ORDER BY created_at, id LIMIT $1",
                &[&limit],
            )
            .await?
            .iter()
            .map(|r| {
                Ok(QueuedPurge {
                    id: r.try_get(0)?,
                    collection: r.try_get(1)?,
                    purge: serde_json::from_value(r.try_get(2)?).ok(),
                    tries: r.try_get(3)?,
                })
            })
            .collect()
    }

    /// How many index deletions are still to run.
    pub async fn purges_backlog(&self) -> Result<i64> {
        let client = self.pool().get().await?;
        Ok(client
            .query_one(
                "SELECT COUNT(*) FROM memory_purges WHERE done_at IS NULL AND set_aside_at IS NULL",
                &[],
            )
            .await?
            .try_get(0)?)
    }

    pub async fn purge_done(&self, id: Uuid) -> Result<()> {
        let client = self.pool().get().await?;
        client
            .execute(
                "UPDATE memory_purges SET done_at = now() WHERE id = $1",
                &[&id],
            )
            .await?;
        Ok(())
    }

    /// Notes another failed try of a deletion while the index otherwise
    /// answered; one tried [`PURGE_TRIES`] times is set aside. Whether it
    /// was now.
    pub async fn purge_tried(&self, id: Uuid) -> Result<bool> {
        let client = self.pool().get().await?;
        Ok(client
            .query_opt(
                "UPDATE memory_purges SET tries = tries + 1, \
                   set_aside_at = CASE WHEN tries + 1 >= $2 THEN now() END \
                 WHERE id = $1 RETURNING set_aside_at IS NOT NULL",
                &[&id, &PURGE_TRIES],
            )
            .await?
            .map(|r| r.get(0))
            .unwrap_or(false))
    }

    /// How many deletions are set aside, and since when the first was.
    pub async fn purges_set_aside(&self) -> Result<(i64, Option<chrono::DateTime<chrono::Utc>>)> {
        let client = self.pool().get().await?;
        let r = client
            .query_one(
                "SELECT COUNT(*), MIN(set_aside_at) FROM memory_purges \
                 WHERE done_at IS NULL AND set_aside_at IS NOT NULL",
                &[],
            )
            .await?;
        Ok((r.try_get(0)?, r.try_get(1)?))
    }

    /// Queues deletions outside a forget or a sweep: reconcile's orphans.
    pub async fn queue_purges(&self, collection: &str, purges: &[Purge]) -> Result<()> {
        let mut client = self.pool().get().await?;
        let tx = client.transaction().await?;
        for p in purges {
            queue_purge_of(&tx, collection, p).await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Starts the index again from Postgres, in one transaction: each of
    /// `collections` is queued to be dropped, and every exchange to be
    /// written again after.
    pub async fn rebuild_index(&self, collections: &[String]) -> Result<u64> {
        let mut client = self.pool().get().await?;
        let tx = client.transaction().await?;
        tx.batch_execute(workforce_postgres::UNLIMITED).await?;
        // A deletion queued before is overtaken by the drop.
        tx.execute(
            "UPDATE memory_purges SET done_at = now() \
             WHERE done_at IS NULL AND collection = ANY($1)",
            &[&collections],
        )
        .await?;
        for c in collections {
            queue_purge_of(&tx, c, &Purge::All).await?;
        }
        // What was set aside goes with the collections it was of.
        tx.execute(
            "UPDATE memory_purges SET done_at = now() \
             WHERE done_at IS NULL AND set_aside_at IS NOT NULL",
            &[],
        )
        .await?;
        let queued = tx
            .execute(
                "UPDATE memory_exchanges SET indexed_at = NULL, index_tries = 0 WHERE id IN ( \
                   SELECT id FROM memory_exchanges WHERE indexed_at IS NOT NULL OR index_tries > 0 \
                   ORDER BY id FOR UPDATE)",
                &[],
            )
            .await?
            + tx.execute(
                "UPDATE memory_items SET indexed_at = NULL, index_tries = 0 WHERE id IN ( \
                       SELECT id FROM memory_items WHERE indexed_at IS NOT NULL OR index_tries > 0 \
                       ORDER BY id FOR UPDATE)",
                &[],
            )
            .await?;
        tx.commit().await?;
        Ok(queued)
    }

    /// How much live data session memory holds in Postgres, in bytes:
    /// each table's rows counted, times their average size over a sample.
    /// Not the tables' size on disk, which a delete never shrinks: what is
    /// forgotten frees room at once, as the hold on the harvest needs.
    pub async fn memory_disk_bytes(&self) -> Result<u64> {
        let client = self.pool().get().await?;
        let mut bytes = 0u64;
        for table in MEMORY_TABLES {
            let r = client
                .query_one(
                    &format!(
                        "SELECT (SELECT COUNT(*) FROM {table}), \
                           (SELECT COALESCE(AVG(pg_column_size(t.*)), 0)::float8 \
                            FROM (SELECT * FROM {table} LIMIT 1000) t)"
                    ),
                    &[],
                )
                .await?;
            let (rows, avg): (i64, f64) = (r.try_get(0)?, r.try_get(1)?);
            bytes = bytes.saturating_add((rows.max(0) as f64 * avg) as u64);
        }
        Ok(bytes)
    }
}

/// An exchange a recall found, read back from Postgres by its ref.
#[derive(Debug, Clone, PartialEq)]
pub struct RecallRow {
    pub id: Uuid,
    pub session: Uuid,
    pub group: Option<String>,
    pub project: String,
    pub at: chrono::DateTime<chrono::Utc>,
    pub asker: crate::memory::record::Asker,
    pub ask: String,
    pub answer: String,
    pub compaction: bool,
    /// It has tool steps.
    pub stepped: bool,
    pub flagged: bool,
    /// A note, not an exchange: `answer` holds its text, and `at` since
    /// when it is so.
    pub item: Option<RecallItem>,
}

/// What a recalled note is.
#[derive(Debug, Clone, PartialEq)]
pub struct RecallItem {
    pub kind: crate::memory::derive::ItemKind,
    pub state: crate::memory::derive::ItemState,
    /// The person confirmed or wrote it.
    pub confirmed: bool,
    /// Desk's model wrote it.
    pub noted: bool,
    /// Another note replaced it.
    pub superseded: bool,
}

/// One exchange in full, as `recall_read` gives it, with the facts its
/// last check needs.
#[derive(Debug, Clone, PartialEq)]
pub struct FullExchange {
    pub id: Uuid,
    pub session: Uuid,
    pub group: Option<String>,
    pub project: String,
    pub flagged: bool,
    pub exchange: crate::memory_store::KeptExchange,
}

/// [`Bound`]'s parts as SQL parameters: the groups named, whether
/// ungrouped is among them, and the sessions and projects it keeps to.
fn bound_params(b: &Bound) -> (Vec<String>, bool, Option<Vec<Uuid>>, Option<Vec<String>>) {
    (
        b.groups.iter().flatten().cloned().collect(),
        b.groups.iter().any(Option::is_none),
        b.sessions.clone(),
        b.projects.clone(),
    )
}

/// The SQL of [`Bound`] over `memory_exchanges`, parameters `$first` on.
fn bound_sql(first: usize) -> String {
    let (g, u, s, p) = (first, first + 1, first + 2, first + 3);
    format!(
        "(group_id = ANY(${g}) OR (${u} AND group_id IS NULL)) \
         AND (${s}::uuid[] IS NULL OR session = ANY(${s})) \
         AND (${p}::text[] IS NULL OR project = ANY(${p}))"
    )
}

impl DeskStore {
    /// The exchanges and notes `ids` names that still exist.
    /// The words of each exchange of `ids`: what was asked and answered and
    /// what its steps were given, without the labels and the tools' names
    /// its passages have, which nearly every exchange would hold.
    pub async fn exchange_words(&self, ids: &[Uuid]) -> Result<HashMap<Uuid, String>> {
        self.pool()
            .get()
            .await?
            .query(
                "SELECT id, ask, answer, steps FROM memory_exchanges WHERE id = ANY($1)",
                &[&ids],
            )
            .await
            .context("reading exchanges' words")?
            .iter()
            .map(|r| {
                let steps: Vec<crate::memory::record::Step> =
                    serde_json::from_value(r.try_get(3)?).unwrap_or_default();
                let mut text = vec![r.try_get::<_, String>(1)?, r.try_get(2)?];
                text.extend(steps.into_iter().map(|s| s.input));
                Ok((r.try_get(0)?, text.join("\n")))
            })
            .collect()
    }

    pub async fn recall_rows(&self, ids: &[Uuid]) -> Result<Vec<RecallRow>> {
        let client = self.pool().get().await?;
        let mut rows = client
            .query(
                "SELECT id, session, group_id, project, at, asker, ask, answer, compaction, \
                   jsonb_array_length(steps) > 0, cardinality(flagged) > 0 \
                 FROM memory_exchanges WHERE id = ANY($1)",
                &[&ids],
            )
            .await
            .context("reading recalled exchanges")?
            .iter()
            .map(|r| {
                Ok(RecallRow {
                    id: r.try_get(0)?,
                    session: r.try_get(1)?,
                    group: r.try_get(2)?,
                    project: r.try_get(3)?,
                    at: r.try_get(4)?,
                    asker: crate::memory::record::Asker::parse(r.try_get(5)?)?,
                    ask: r.try_get(6)?,
                    answer: r.try_get(7)?,
                    compaction: r.try_get(8)?,
                    stepped: r.try_get(9)?,
                    flagged: r.try_get(10)?,
                    item: None,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        for r in client
            .query(
                "SELECT id, session, group_id, project, valid_from, text, kind, state, \
                   confirmed OR by = 'person', by <> 'person', valid_to IS NOT NULL \
                 FROM memory_items WHERE id = ANY($1)",
                &[&ids],
            )
            .await
            .context("reading recalled notes")?
        {
            let Some(kind) = crate::memory::derive::ItemKind::parse(r.try_get(6)?) else {
                continue;
            };
            rows.push(RecallRow {
                id: r.try_get(0)?,
                session: r.try_get(1)?,
                group: r.try_get(2)?,
                project: r.try_get(3)?,
                at: r.try_get(4)?,
                asker: crate::memory::record::Asker::Desk,
                ask: String::new(),
                answer: r.try_get(5)?,
                compaction: false,
                stepped: false,
                flagged: false,
                item: Some(RecallItem {
                    kind,
                    state: crate::memory::derive::ItemState::parse(r.try_get(7)?)
                        .unwrap_or(crate::memory::derive::ItemState::Held),
                    confirmed: r.try_get(8)?,
                    noted: r.try_get(9)?,
                    superseded: r.try_get(10)?,
                }),
            });
        }
        Ok(rows)
    }

    /// The exchange `id` in full, as kept.
    pub async fn memory_exchange(&self, id: Uuid) -> Result<Option<FullExchange>> {
        let client = self.pool().get().await?;
        let Some(r) = client
            .query_opt(
                "SELECT id, session, group_id, project, cardinality(flagged) > 0, seq, at, ended, \
                   asker, ask, answer, steps, files, commands, errors, compaction, redacted \
                 FROM memory_exchanges WHERE id = $1",
                &[&id],
            )
            .await
            .context("reading a recalled exchange")?
        else {
            return Ok(None);
        };
        Ok(Some(FullExchange {
            id: r.try_get(0)?,
            session: r.try_get(1)?,
            group: r.try_get(2)?,
            project: r.try_get(3)?,
            flagged: r.try_get(4)?,
            exchange: crate::memory_store::KeptExchange {
                seq: r.try_get(5)?,
                at: r.try_get(6)?,
                ended: r.try_get(7)?,
                asker: crate::memory::record::Asker::parse(r.try_get(8)?)?,
                ask: r.try_get(9)?,
                answer: r.try_get(10)?,
                steps: serde_json::from_value(r.try_get(11)?).unwrap_or_default(),
                files: r.try_get(12)?,
                commands: r.try_get(13)?,
                errors: r.try_get(14)?,
                compaction: r.try_get(15)?,
                redacted: r.try_get(16)?,
            },
        }))
    }

    /// The exchanges and notes within `bound` whose words match `q`, of
    /// `kinds` (all when none), best first, each with its rank from 0 to 1:
    /// every one, or (`unindexed`) only those the search index doesn't hold
    /// yet, or ever will (past the cap). With `starts` (a `to_tsquery` of
    /// them), the starts of words match too.
    pub async fn memory_keyword(
        &self,
        q: &str,
        starts: Option<&str>,
        bound: &Bound,
        kinds: Option<&[PassageKind]>,
        unindexed: bool,
        limit: i64,
    ) -> Result<Vec<(Uuid, f32)>> {
        let client = self.pool().get().await?;
        let (named, ungrouped, sessions, projects) = bound_params(bound);
        let exchanges = kinds.is_none_or(|k| PassageKind::EXCHANGES.iter().any(|e| k.contains(e)));
        let notes: Vec<&str> = [PassageKind::Decision, PassageKind::Fact, PassageKind::Todo]
            .into_iter()
            .filter(|n| kinds.is_none_or(|k| k.contains(n)))
            .map(PassageKind::as_str)
            .collect();
        let mut found: Vec<(Uuid, f32, chrono::DateTime<chrono::Utc>)> = Vec::new();
        // No starts are null, which leaves the words alone.
        let query = "(SELECT COALESCE(websearch_to_tsquery('simple', $1) || \
                       to_tsquery('simple', $8::text), websearch_to_tsquery('simple', $1)) AS query)";
        if exchanges {
            for r in client
                .query(
                    &format!(
                        "SELECT id, ts_rank_cd(tsv, query, 32), at FROM memory_exchanges, \
                           {query} asked \
                         WHERE tsv @@ query AND (NOT $2 OR indexed_at IS NULL OR past_cap) AND {} \
                         ORDER BY ts_rank_cd(tsv, query, 32) DESC, at DESC LIMIT $3",
                        bound_sql(4)
                    ),
                    &[
                        &q, &unindexed, &limit, &named, &ungrouped, &sessions, &projects, &starts,
                    ],
                )
                .await
                .context("searching session memory by keyword")?
            {
                found.push((r.try_get(0)?, r.try_get(1)?, r.try_get(2)?));
            }
        }
        if !notes.is_empty() {
            for r in client
                .query(
                    &format!(
                        "SELECT id, ts_rank_cd(to_tsvector('simple', text), query, 32), valid_from \
                         FROM memory_items, {query} asked \
                         WHERE to_tsvector('simple', text) @@ query AND kind = ANY($9) \
                           AND valid_to IS NULL AND (NOT $2 OR indexed_at IS NULL) AND {} \
                         ORDER BY 2 DESC, valid_from DESC LIMIT $3",
                        bound_sql(4)
                    ),
                    &[
                        &q, &unindexed, &limit, &named, &ungrouped, &sessions, &projects, &starts,
                        &notes,
                    ],
                )
                .await
                .context("searching session memory's notes by keyword")?
            {
                found.push((r.try_get(0)?, r.try_get(1)?, r.try_get(2)?));
            }
        }
        found.sort_by(|a, b| b.1.total_cmp(&a.1).then(b.2.cmp(&a.2)));
        found.truncate(usize::try_from(limit).unwrap_or(0));
        Ok(found.into_iter().map(|(id, rank, _)| (id, rank)).collect())
    }

    /// Keeps who read what: `hits` found by `reader` with `tool`.
    pub async fn memory_read(
        &self,
        reader: &str,
        tool: &str,
        query: Option<&str>,
        hits: &[Uuid],
        group: Option<&str>,
    ) -> Result<()> {
        let client = self.pool().get().await?;
        client
            .execute(
                "INSERT INTO memory_reads (id, at, reader, tool, query, hits, group_id) \
                 VALUES (gen_random_uuid(), now(), $1, $2, $3, $4, $5)",
                &[&reader, &tool, &query, &hits, &group],
            )
            .await
            .context("noting a read of session memory")?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::Engine;
    use crate::ledger_store::Cursor;
    use crate::memory::record::{Asker, Exchange};
    use crate::memory_store::{RecordWrite, SESSION_CAP};
    use crate::store::build_pool;
    use crate::store::tests::{brief_pool, record_fixture, slowed, still_brief};
    use chrono::Utc;
    use workforce_postgres::test_support::with_test_pool;

    fn exchange(key: &str, answer: &str) -> Exchange {
        Exchange {
            key: key.into(),
            at: Utc::now(),
            ended: Some(Utc::now()),
            asker: Asker::Person,
            ask: "fix the cookie flag".into(),
            answer: answer.into(),
            steps: Vec::new(),
            files: Default::default(),
            commands: Vec::new(),
            errors: Vec::new(),
            compaction: false,
            redacted: 0,
            flagged: Default::default(),
        }
    }

    async fn write(store: &DeskStore, session: Uuid, x: &Exchange) {
        store
            .record_write(&RecordWrite {
                session,
                engine: Engine::Claude,
                source: "/records/t.jsonl",
                cursor: &Cursor::default(),
                rows: &[],
                closed: std::slice::from_ref(x),
                open: None,
                project: "/dev/acme-web",
                folder: "/dev/acme-web",
                name: "acme-web",
                cli_session_id: None,
            })
            .await
            .unwrap();
    }

    /// DW-1311: starting the index again, all of it or a group's, outlasts
    /// the statement limit its pool sets, which holds again after.
    #[tokio::test]
    async fn starting_the_index_again_outlasts_the_statement_limit() {
        with_test_pool(brief_pool, |pool| async move {
            DeskStore::migrate(&pool).await.unwrap();
            let store = DeskStore::from_pool(pool.clone());
            let s = record_fixture("acme-web");
            store.put(&s).await.unwrap();
            write(&store, s.id, &exchange("x-1", "done")).await;
            let read = store.index_pending(50).await.unwrap();
            let marked = [(read[0].row.id, read[0].version.clone())];
            assert_eq!(store.index_written(&marked).await.unwrap(), 1);
            slowed(&pool, "UPDATE", &["memory_exchanges", "memory_items"]).await;

            let all = ["DeskWork_u".to_string()];
            assert_eq!(store.rebuild_index(&all).await.unwrap(), 1);
            assert_eq!(store.index_requeue_group(None).await.unwrap(), 0);
            assert_eq!(store.index_requeue_group(Some("g-acme")).await.unwrap(), 0);
            assert_eq!(store.index_retry_set_aside().await.unwrap(), 0);
            still_brief(&pool).await;
        })
        .await;
    }

    #[tokio::test]
    async fn an_exchange_whose_text_changed_is_written_again_and_one_read_before_isnt_marked() {
        with_test_pool(build_pool, |pool| async move {
            DeskStore::migrate(&pool).await.unwrap();
            let store = DeskStore::from_pool(pool);
            let s = record_fixture("acme-web");
            store.put(&s).await.unwrap();
            write(&store, s.id, &exchange("x-1", "done")).await;
            let read = store.index_pending(50).await.unwrap();
            assert_eq!(read.len(), 1);
            let marked = |p: &Pending| (p.row.id, p.version.clone());
            assert_eq!(store.index_written(&[marked(&read[0])]).await.unwrap(), 1);
            assert!(store.index_pending(50).await.unwrap().is_empty());

            // Read again unchanged: still written.
            write(&store, s.id, &exchange("x-1", "done")).await;
            assert!(store.index_pending(50).await.unwrap().is_empty());
            // Its text changed: written again; what was read before it
            // changed is never marked written.
            write(&store, s.id, &exchange("x-1", "done, and the test passes")).await;
            let again = store.index_pending(50).await.unwrap();
            assert_eq!(again.len(), 1);
            assert_eq!(store.index_written(&[marked(&read[0])]).await.unwrap(), 0);
            assert_eq!(store.index_written(&[marked(&again[0])]).await.unwrap(), 1);
        })
        .await;
    }

    #[tokio::test]
    async fn a_session_past_its_cap_keeps_its_oldest_exchanges_out_of_the_index() {
        with_test_pool(build_pool, |pool| async move {
            DeskStore::migrate(&pool).await.unwrap();
            let store = DeskStore::from_pool(pool);
            let (big, small) = (record_fixture("acme-big"), record_fixture("acme-small"));
            for s in [&big, &small] {
                store.put(s).await.unwrap();
            }
            let over = 3;
            {
                let client = store.pool().get().await.unwrap();
                let n = i32::try_from(SESSION_CAP).unwrap() + over;
                client
                    .execute(
                        "INSERT INTO memory_exchanges (id, engine, key, session, project, folder, \
                           seq, at, ended, asker, ask, answer, steps, indexed_at) \
                         SELECT gen_random_uuid(), 'claude', 'k-' || i, $1, '/dev/acme', '/dev/acme', \
                           i, now(), now(), 'person', 'ask ' || i, 'answer', '[]', \
                           CASE WHEN i <= 2 THEN now() END \
                         FROM generate_series(1, $2) i",
                        &[&big.id, &n],
                    )
                    .await
                    .unwrap();
            }
            write(&store, small.id, &exchange("x-small", "done")).await;
            let swept = store.sweep_memory(180).await.unwrap();
            assert_eq!((swept.gone, swept.capped, swept.purges), (0, 3, 1));
            let client = store.pool().get().await.unwrap();
            let capped: Vec<i32> = client
                .query(
                    "SELECT seq FROM memory_exchanges WHERE past_cap ORDER BY seq",
                    &[],
                )
                .await
                .unwrap()
                .iter()
                .map(|r| r.get(0))
                .collect();
            assert_eq!(capped, [1, 2, 3], "the oldest go first");
            let purge: serde_json::Value = client
                .query_one("SELECT filter FROM memory_purges", &[])
                .await
                .unwrap()
                .get(0);
            assert_eq!(purge["of"], "refs");
            assert_eq!(purge["refs"].as_array().unwrap().len(), 3);
            // Never written, never marked, and never searched for by meaning.
            let pending = store.index_pending(100_000).await.unwrap();
            assert!(pending.iter().all(|p| !["ask 1", "ask 2", "ask 3"].contains(&p.row.ask.as_str())));
            assert_eq!(
                store.index_backlog(None).await.unwrap(),
                i64::try_from(SESSION_CAP).unwrap() + 1,
                "the big session's newest, and the small one's"
            );
            let (_, counts) = store.session_memory(big.id, 1).await.unwrap();
            assert_eq!(counts.past_cap, 3);
            assert_eq!(store.sweep_memory(180).await.unwrap().capped, 0, "once");
        })
        .await;
    }

    #[tokio::test]
    async fn a_rebuild_queues_every_collection_dropped_and_every_exchange_again() {
        with_test_pool(build_pool, |pool| async move {
            DeskStore::migrate(&pool).await.unwrap();
            let store = DeskStore::from_pool(pool);
            let s = record_fixture("acme-web");
            store.put(&s).await.unwrap();
            write(&store, s.id, &exchange("x-1", "done")).await;
            let read = store.index_pending(50).await.unwrap();
            store
                .index_written(&[(read[0].row.id, read[0].version.clone())])
                .await
                .unwrap();
            store
                .queue_purges("DeskWork_u", &[Purge::Session { session: s.id }])
                .await
                .unwrap();
            let queued = store
                .rebuild_index(&["DeskWork_u".to_string()])
                .await
                .unwrap();
            assert_eq!(queued, 1);
            let left = store.purges_pending(10).await.unwrap();
            assert_eq!(
                left.len(),
                1,
                "the earlier deletion is overtaken by the drop"
            );
            assert_eq!(left[0].purge, Some(Purge::All));
            assert_eq!(store.index_backlog(None).await.unwrap(), 1);
            assert_eq!(store.memory_groups().await.unwrap(), [None]);
            assert!(store.memory_disk_bytes().await.unwrap() > 0);
        })
        .await;
    }

    #[tokio::test]
    async fn versions_keep_ask_and_answer_apart_and_groups_are_walked_not_scanned() {
        with_test_pool(build_pool, |pool| async move {
            DeskStore::migrate(&pool).await.unwrap();
            let store = DeskStore::from_pool(pool);
            let s = record_fixture("acme-web");
            store.put(&s).await.unwrap();
            let mut one = exchange("x-1", "c");
            one.ask = "ab".into();
            let mut two = exchange("x-2", "bc");
            two.ask = "a".into();
            write(&store, s.id, &one).await;
            write(&store, s.id, &two).await;
            let read = store.index_pending(50).await.unwrap();
            assert_ne!(
                read[0].version, read[1].version,
                "\"ab\"+\"c\" isn't \"a\"+\"bc\""
            );

            let client = store.pool().get().await.unwrap();
            for g in ["g-acme", "g-globex"] {
                client
                    .execute(
                        "UPDATE memory_exchanges SET group_id = $1 WHERE id = (SELECT id FROM \
                           memory_exchanges WHERE group_id IS NULL LIMIT 1)",
                        &[&g],
                    )
                    .await
                    .unwrap();
            }
            let mut groups = store.memory_groups().await.unwrap();
            groups.sort();
            assert_eq!(
                groups,
                [Some("g-acme".to_string()), Some("g-globex".to_string())]
            );
            write(&store, s.id, &exchange("x-3", "ungrouped")).await;
            let mut groups = store.memory_groups().await.unwrap();
            groups.sort();
            assert_eq!(
                groups,
                [
                    None,
                    Some("g-acme".to_string()),
                    Some("g-globex".to_string())
                ]
            );
            assert_eq!(store.index_unwritten(Some("g-acme")).await.unwrap(), 1);
            assert_eq!(store.index_unwritten(None).await.unwrap(), 1);
            assert!(!store.index_holds_any(Some("g-acme")).await.unwrap());

            let redundant: i64 = client
                .query_one(
                    "SELECT COUNT(*) FROM pg_indexes WHERE indexname = 'memory_exchanges_outbox'",
                    &[],
                )
                .await
                .unwrap()
                .get(0);
            assert_eq!(redundant, 0, "V038 dropped V035's outbox index");
        })
        .await;
    }

    #[tokio::test]
    async fn the_sweep_locks_only_the_rows_it_takes() {
        with_test_pool(build_pool, |pool| async move {
            DeskStore::migrate(&pool).await.unwrap();
            let store = DeskStore::from_pool(pool);
            let s = record_fixture("acme-web");
            store.put(&s).await.unwrap();
            let mut old = exchange("x-old", "long ago");
            old.at = chrono::Utc::now() - chrono::Duration::days(400);
            old.ended = Some(old.at);
            write(&store, s.id, &old).await;
            write(&store, s.id, &exchange("x-new", "today")).await;
            // Another writer holds today's exchange.
            let mut other = store.pool().get().await.unwrap();
            let held = other.transaction().await.unwrap();
            held.execute(
                "SELECT 1 FROM memory_exchanges WHERE key = 'x-new' FOR UPDATE",
                &[],
            )
            .await
            .unwrap();
            let swept =
                tokio::time::timeout(std::time::Duration::from_secs(5), store.sweep_memory(180))
                    .await
                    .expect("the sweep doesn't wait on a row it doesn't take")
                    .unwrap();
            assert_eq!(swept.gone, 1);
            held.rollback().await.unwrap();
        })
        .await;
    }
}
