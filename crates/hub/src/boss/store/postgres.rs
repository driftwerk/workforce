use std::collections::{BTreeSet, HashSet};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use eyre::{eyre, Context, Result};
use tokio_postgres::types::ToSql;
use tokio_postgres::{GenericClient, Row, Transaction};
use uuid::Uuid;
use workforce_common::session::{reassigned_channel, SessionAttachment};
use workforce_postgres::{
    MigrationRun, MigrationRunner, MigrationSet, PostgresConfig, PostgresError, PostgresPool,
};

use super::{
    owned_by, BossStore, ChannelState, Charge, Child, Conversation, Digest, DigestState, Held,
    HeldKind, Holder, ItemKind, ItemState, Keeping, LineWaits, NewDigest, NewNotice, NewSlackLine,
    Notice, NoticeKind, NoticeState, Opened, Outcome, Pause, PauseWhy, Pausing, RoundupSlot,
    RoundupState, SameEvent, SetBy, SlackDone, SlackLine, SlackThread, Tally, Transcript,
    TurnDigest, UpdateSettings, Watch, WatchKind, WorkItem, WorkWait, CLOSING_LINE,
    DIGEST_ATTEMPTS, STOPPED_WAITS_ON,
};
use crate::boss::channels::MAX_OPEN;
use crate::boss::helpers::is_ended;
use crate::boss::work::asks;
use crate::boss::work::waits::WORK_WAIT;
use crate::boss::BossKey;
use crate::hub_core::subscriptions::CliKind;

// Own directory, never a subdir of another embed root — refinery's
// embed_migrations is recursive.
mod embedded {
    refinery::embed_migrations!("migrations_boss");
}

struct Migrations;

#[async_trait]
impl MigrationRun for Migrations {
    async fn run(&self, client: &mut tokio_postgres::Client) -> Result<(), PostgresError> {
        workforce_postgres::run_embedded(embedded::migrations::runner(), client).await?;
        Ok(())
    }
}

const SEARCH_PATH: &str = "SET search_path TO boss, public";

/// How long one statement of the store's may take, a wait for a lock
/// included. A conversation is held while its turns' statements run, so one
/// that hangs fails here, and the conversation is let go for its next turn.
/// The longest it has to let through are a batch of a prune
/// ([`PRUNE_BATCH`]) and a transcript of [`crate::boss::transcript::MOST`]
/// bytes.
const STATEMENT_WITHIN: Duration = Duration::from_secs(30);

/// Rows one prune statement removes, so no delete holds its locks for long.
const PRUNE_BATCH: i64 = 5_000;

const OPEN_ITEM: &str = "state NOT IN ('done', 'dropped')";

/// The items `$1`, locked by id: replies on several of the same requests at
/// once take them in one order, so none waits on another that waits on it.
const ITEMS_LOCKED: &str =
    "SELECT id FROM work_items WHERE id = ANY($1) ORDER BY id FOR NO KEY UPDATE";

/// What a conversation's `role` says of its family's Watch.
const WATCH_ROLE: &str = "watch";
/// What a conversation's `role` says of a helper.
const HELPER_ROLE: &str = "helper";

const BY_KEY: &str = "SELECT * FROM conversations WHERE agent = $1 AND person = $2 AND scope = $3";

pub struct PostgresBossStore {
    pool: PostgresPool,
}

impl PostgresBossStore {
    pub const SCHEMA: &'static str = "boss";

    /// Hands `item` to `to` as [`BossStore::hand`] does, while `from`
    /// acts on it when given.
    async fn handed(&self, item: Uuid, from: Option<Option<Uuid>>, to: Uuid) -> Result<bool> {
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await?;
        let handed = handed_in(&tx, item, from, to).await?;
        tx.commit().await?;
        Ok(handed)
    }

    pub fn build_pool(config: &PostgresConfig) -> Result<PostgresPool, PostgresError> {
        Self::build_pool_within(config, STATEMENT_WITHIN)
    }

    /// [`Self::build_pool`], each statement held to `within`.
    pub(crate) fn build_pool_within(
        config: &PostgresConfig,
        within: Duration,
    ) -> Result<PostgresPool, PostgresError> {
        let limit = workforce_postgres::statement_limit(within);
        PostgresPool::from_config_with_session_init(&config.small(), &[SEARCH_PATH, &limit])
    }

    pub async fn new(config: &PostgresConfig) -> Result<Self> {
        let pool = Self::build_pool(config).context("building boss store pool")?;
        Self::with_pool(pool).await
    }

    /// The store when its schema is there, as the identity lifecycle opens
    /// it: no migration is run, so nothing is made. Its statements have no
    /// limit: they take all a person has at once, and hold up no turn.
    pub async fn existing(config: &PostgresConfig) -> Result<Option<Self>> {
        let pool = PostgresPool::from_config_with_session_init(&config.small(), &[SEARCH_PATH])
            .context("building boss store pool")?;
        let there: bool = pool
            .get()
            .await?
            .query_one("SELECT to_regclass('boss.conversations') IS NOT NULL", &[])
            .await?
            .try_get(0)?;
        Ok(there.then_some(Self { pool }))
    }

    /// The pool it asks, for a test to look at.
    #[cfg(test)]
    pub(crate) fn pool(&self) -> &PostgresPool {
        &self.pool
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
        .context("running boss store migrations")?;
        Ok(Self { pool })
    }

    /// The row `sql` returns for conversation `id`, which must be there.
    async fn one(&self, id: Uuid, sql: &str, params: &[&(dyn ToSql + Sync)]) -> Result<Row> {
        self.pool
            .get()
            .await?
            .query_opt(sql, params)
            .await?
            .ok_or_else(|| missing(id))
    }

    async fn first<T>(
        &self,
        sql: &str,
        params: &[&(dyn ToSql + Sync)],
        map: fn(&Row) -> Result<T>,
    ) -> Result<Option<T>> {
        self.pool
            .get()
            .await?
            .query_opt(sql, params)
            .await?
            .as_ref()
            .map(map)
            .transpose()
    }

    async fn many<T>(
        &self,
        sql: &str,
        params: &[&(dyn ToSql + Sync)],
        map: fn(&Row) -> Result<T>,
    ) -> Result<Vec<T>> {
        self.pool
            .get()
            .await?
            .query(sql, params)
            .await?
            .iter()
            .map(map)
            .collect()
    }

    async fn changed(&self, sql: &str, params: &[&(dyn ToSql + Sync)]) -> Result<u64> {
        Ok(self.pool.get().await?.execute(sql, params).await?)
    }

    /// [`BossStore::hand_to_watch`] once: it fails when a notice it moves
    /// is recorded for Watch meanwhile, which once more settles.
    async fn handed_to_watch(&self, main: Uuid, watch: Uuid) -> Result<u64> {
        let handed: Vec<bool> = self
            .many(
                &format!(
                    "UPDATE inbox i SET \
                     conversation = CASE WHEN h.there THEN i.conversation ELSE $4 END, \
                     state = CASE WHEN h.there THEN 'done' ELSE i.state END, \
                     done_at = CASE WHEN h.there THEN now() ELSE i.done_at END \
                     FROM (SELECT m.seq, COALESCE(m.about = $5, false) OR EXISTS (SELECT 1 \
                             FROM inbox w WHERE w.conversation = $4 AND w.dedupe = m.dedupe) AS there \
                         FROM inbox m WHERE {WATCH_LANE_PENDING} \
                         ORDER BY m.seq FOR UPDATE) h \
                     WHERE i.seq = h.seq RETURNING NOT h.there"
                ),
                &[
                    &main,
                    &crate::boss::inbox::Heard::Front.kinds(),
                    &crate::boss::inbox::Heard::Front.events(),
                    &watch,
                    &crate::boss::channels::about(watch),
                ],
                |row| Ok(row.try_get(0)?),
            )
            .await?;
        Ok(u64::try_from(handed.into_iter().filter(|h| *h).count())?)
    }

    /// Whether `main` has a notice of Watch's lane pending: read alone, as
    /// most rounds and sweeps have none to hand.
    async fn watch_lane_pending(&self, main: Uuid) -> Result<bool> {
        Ok(self
            .first(
                &format!("SELECT 1 FROM inbox m WHERE {WATCH_LANE_PENDING} LIMIT 1"),
                &[
                    &main,
                    &crate::boss::inbox::Heard::Front.kinds(),
                    &crate::boss::inbox::Heard::Front.events(),
                ],
                |_| Ok(()),
            )
            .await?
            .is_some())
    }
}

/// The notices `m` pending for the main conversation `$1` of Watch's lane:
/// none of the kinds `$2` of main's own, nor a channel's words of the events
/// `$3`.
const WATCH_LANE_PENDING: &str = "m.conversation = $1 AND m.state = 'pending' \
     AND m.kind <> ALL($2) \
     AND NOT (m.kind = 'channel' AND starts_with(m.dedupe, 'channel:') \
         AND split_part(m.dedupe, ':', 3) = ANY($3))";

/// Whether `e` is a row a unique index already had.
fn unique_violation(e: &eyre::Report) -> bool {
    e.downcast_ref::<tokio_postgres::Error>()
        .and_then(tokio_postgres::Error::code)
        == Some(&tokio_postgres::error::SqlState::UNIQUE_VIOLATION)
}

/// The hands in `family`, main's work, locked for the rest of `tx`: one at
/// a time, so hands of nested items never deadlock, and what each reads
/// after it is what the hand before it left.
async fn hands_locked(tx: &Transaction<'_>, family: Uuid) -> Result<()> {
    tx.execute(
        "SELECT pg_advisory_xact_lock(hashtextextended('boss.hands:' || $1::uuid::text, 0))",
        &[&family],
    )
    .await?;
    Ok(())
}

/// `item` as it is added in `tx`: its conversation's own when the helper it
/// is for has ended. What a child acts on is added under its family's
/// [`hands_locked`], as the end of a helper hands back what it holds: added
/// before that, it is handed back too; after it, the helper has ended.
async fn added_as(tx: &Transaction<'_>, item: &WorkItem) -> Result<WorkItem> {
    if item.parent.is_none() && item.held_by.is_none() {
        return Ok(item.clone());
    }
    hands_locked(tx, item.conversation).await?;
    let ended = match item.held_by {
        Some(by) => tx
            .query_opt("SELECT * FROM conversations WHERE id = $1", &[&by])
            .await?
            .as_ref()
            .map(conversation_of)
            .transpose()?
            .is_some_and(|c| is_ended(&c)),
        None => false,
    };
    Ok(WorkItem {
        held_by: item.held_by.filter(|_| !ended),
        ..item.clone()
    })
}

/// [`BossStore::save_item`], by `client`.
async fn saved_in(
    client: &(impl GenericClient + Sync),
    item: &WorkItem,
) -> Result<Option<WorkItem>> {
    let kept = "($13::text = $19 OR (waits_on = $19 AND $13::text IS NULL))";
    client
        .query_opt(
            &format!(
                "UPDATE work_items SET parent = $3, position = $4, kind = $5, title = $6, \
                     detail = $7, state = $8, holder = $9, ticket = $10, pr = $11, watch = $12, \
                     waits_on = CASE WHEN {kept} THEN waits_on ELSE $13 END, \
                     due_at = CASE WHEN {kept} THEN due_at ELSE $14 END, \
                     evidence = $15, done_at = $16, name = $18, updated_at = now() \
                 WHERE id = $1 AND conversation = $2 AND held_by IS NOT DISTINCT FROM $17 \
                 RETURNING *"
            ),
            &[
                &item.id,
                &item.conversation,
                &item.parent,
                &item.position,
                &item.kind.as_str(),
                &item.title,
                &item.detail,
                &item.state.as_str(),
                &item.holder.to_string(),
                &item.ticket,
                &item.pr,
                &item.watch,
                &item.waits_on,
                &item.due_at,
                &item.evidence,
                &item.done_at,
                &item.held_by,
                &item.name,
                &WORK_WAIT,
            ],
        )
        .await?
        .as_ref()
        .map(item_of)
        .transpose()
}

/// [`PostgresBossStore::handed`], inside the caller's transaction `tx`,
/// under its family's [`hands_locked`].
async fn handed_in(
    tx: &Transaction<'_>,
    item: Uuid,
    from: Option<Option<Uuid>>,
    to: Uuid,
) -> Result<bool> {
    let Some(family) = tx
        .query_opt(
            "SELECT conversation FROM work_items WHERE id = $1",
            &[&item],
        )
        .await?
        .map(|row| row.try_get::<_, Uuid>(0))
        .transpose()?
    else {
        return Ok(false);
    };
    hands_locked(tx, family).await?;
    let Some((root, by)) = tx
        .query_opt(
            "SELECT w.conversation, w.held_by FROM work_items w JOIN conversations c \
                 ON c.id = $2 AND (c.id = w.conversation \
                     OR (c.parent = w.conversation AND c.channel_state = 'open')) \
             WHERE w.id = $1 AND (NOT $3 OR w.held_by IS NOT DISTINCT FROM $4) \
             FOR NO KEY UPDATE OF w",
            &[&item, &to, &from.is_some(), &from.flatten()],
        )
        .await?
        .map(|row| -> Result<(Uuid, Option<Uuid>)> { Ok((row.try_get(0)?, row.try_get(1)?)) })
        .transpose()?
    else {
        return Ok(false);
    };
    let held_by = (to != root).then_some(to);
    let sessions: Vec<String> = tx
        .query(
            "WITH RECURSIVE under AS ( \
                 SELECT id FROM work_items WHERE id = $1 \
                 UNION SELECT w.id FROM work_items w JOIN under ON w.parent = under.id \
                     AND w.conversation = $2) \
             UPDATE work_items SET held_by = $3 WHERE id IN (SELECT id FROM under) \
                 AND (NOT $4 OR held_by IS NOT DISTINCT FROM $5) \
             RETURNING CASE WHEN holder LIKE 'session:%' THEN substr(holder, 9) END",
            &[&item, &root, &held_by, &from.is_some(), &from.flatten()],
        )
        .await?
        .iter()
        .filter_map(|row| row.get::<_, Option<String>>(0))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let kept_by = by.filter(|_| to == root);
    tx.execute(
        "INSERT INTO charges (session, conversation, root) \
         SELECT s.id, $2::uuid, $3::uuid FROM unnest($1::text[]) AS s(id) \
         WHERE NOT EXISTS (SELECT 1 FROM work_items w \
             WHERE w.conversation = $3::uuid AND w.held_by = $4::uuid \
                 AND w.state NOT IN ('done', 'dropped') AND w.holder = 'session:' || s.id) \
         ON CONFLICT (session) DO UPDATE SET conversation = EXCLUDED.conversation, \
             since = now() \
         WHERE charges.root = EXCLUDED.root",
        &[&sessions, &to, &root, &kept_by],
    )
    .await?;
    Ok(true)
}

/// Puts the ask of the person's words `left`, told to their main `root`,
/// on its list, main's, unless they have one: what is told alone is owed
/// by nobody.
async fn asked_in(tx: &Transaction<'_>, left: &Notice, root: Uuid) -> Result<()> {
    let at = left.done_at.unwrap_or(left.recorded_at);
    let Some(ask) = asks::asked(left.notice.conversation, root, &left.notice, at) else {
        return Ok(());
    };
    ask_in(tx, &ask).await
}

/// Puts `ask`, of the person's words, on its list unless it is there. One
/// that another transaction is adding is waited for.
async fn ask_in(tx: &Transaction<'_>, ask: &WorkItem) -> Result<()> {
    tx.execute(
        "INSERT INTO work_items (id, conversation, kind, title, detail, state, holder, source, \
             created_at, updated_at, evidence) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11) ON CONFLICT DO NOTHING",
        &[
            &ask.id,
            &ask.conversation,
            &ask.kind.as_str(),
            &ask.title,
            &ask.detail,
            &ask.state.as_str(),
            &ask.holder.to_string(),
            &ask.source,
            &ask.created_at,
            &ask.updated_at,
            &ask.evidence,
        ],
    )
    .await?;
    Ok(())
}

/// The asks of the person's words among `left`, notices of the child `id`
/// told to its main, that are no longer owed ([`asks::no_longer_owed`]).
/// One `id` marked done and never answered whole is opened again,
/// unreplied, for main to answer. What `id` holds is locked with them, by
/// id, so none is closed as it ends and a reply on several never deadlocks.
async fn settled_in(
    tx: &Transaction<'_>,
    id: Uuid,
    left: &[(NewNotice, &Notice)],
) -> Result<HashSet<Uuid>> {
    let words: Vec<Uuid> = left
        .iter()
        .filter(|(_, n)| n.notice.kind == NoticeKind::Person)
        .map(|(_, n)| asks::ask_id(id, &n.notice.dedupe))
        .collect();
    if words.is_empty() {
        return Ok(HashSet::new());
    }
    let (settled, owed): (Vec<WorkItem>, Vec<WorkItem>) = tx
        .query(
            "SELECT * FROM work_items WHERE id = ANY($1) OR held_by = $2 \
             ORDER BY id FOR NO KEY UPDATE",
            &[&words, &id],
        )
        .await?
        .iter()
        .map(item_of)
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .filter(|i| words.contains(&i.id))
        .partition(|ask| asks::no_longer_owed(ask, id));
    let unanswered: Vec<Uuid> = owed
        .iter()
        .filter(|ask| !ask.state.is_open())
        .map(|ask| ask.id)
        .collect();
    tx.execute(
        "UPDATE work_items SET state = 'open', evidence = NULL, done_at = NULL, \
             replied_at = NULL, work_rev = work_rev + 1, updated_at = now() WHERE id = ANY($1)",
        &[&unanswered],
    )
    .await?;
    Ok(settled.into_iter().map(|ask| ask.id).collect())
}

/// Leaves every notice of `id`'s not done and not
/// [`LEFT`](super::LEFT) done with `note`, recording first, oldest first,
/// each one `told` words for its main, from the phone it came from, the
/// person's words an ask of main's ([`asked_in`]), but for those no longer
/// owed ([`settled_in`]): whether any was. Under the family's
/// [`hands_locked`] the caller holds, as a turn there puts the same asks on
/// the list under it.
async fn left_in(
    tx: &Transaction<'_>,
    id: Uuid,
    note: &str,
    told: impl Fn(&Notice) -> Option<NewNotice>,
) -> Result<bool> {
    let mut left = tx
        .query(
            "UPDATE inbox SET state = 'done', done_at = now(), note = $2 \
             WHERE seq IN (SELECT seq FROM inbox WHERE conversation = $1 \
                 AND state <> 'done' AND note IS DISTINCT FROM 'left' \
                 ORDER BY seq FOR NO KEY UPDATE) \
             RETURNING *",
            &[&id, &note],
        )
        .await?
        .iter()
        .map(notice_of)
        .collect::<Result<Vec<_>>>()?;
    left.sort_by_key(|n| n.seq);
    let left: Vec<(NewNotice, &Notice)> = left
        .iter()
        .filter_map(|n| told(n).map(|notice| (notice, n)))
        .collect();
    let settled = settled_in(tx, id, &left).await?;
    let mut said = false;
    for (notice, n) in left {
        if n.notice.kind == NoticeKind::Person
            && settled.contains(&asks::ask_id(id, &n.notice.dedupe))
        {
            continue;
        }
        let recorded = record_ended_in(tx, &notice, n.ended_well);
        said |= workforce_desk::phone::speaking(n.phone, recorded)
            .await?
            .is_some();
        asked_in(tx, n, notice.conversation).await?;
    }
    Ok(said)
}

/// Hands what the child `id` acts on back to its main `root`, with the
/// sessions on it, under the family's [`hands_locked`] the caller holds:
/// every item it acted on.
async fn given_back_in(tx: &Transaction<'_>, id: Uuid, root: Uuid) -> Result<Vec<Uuid>> {
    let held = tx
        .query(
            "SELECT id, parent FROM work_items WHERE held_by = $1 AND conversation = $2 \
             ORDER BY id",
            &[&id, &root],
        )
        .await?
        .iter()
        .map(|row| {
            Ok((
                row.try_get::<_, Uuid>(0)?,
                row.try_get::<_, Option<Uuid>>(1)?,
            ))
        })
        .collect::<Result<Vec<_>>>()?;
    let ids: Vec<Uuid> = held.iter().map(|(item, _)| *item).collect();
    for (item, _) in held
        .iter()
        .filter(|(_, parent)| parent.is_none_or(|p| !ids.contains(&p)))
    {
        handed_in(tx, *item, Some(Some(id)), root).await?;
    }
    Ok(ids)
}

/// Which rows of `inbox` are the person's own words, as
/// [`persons_words`](crate::boss::channels::persons_words) says.
const PERSONS_WORDS: &str = "(kind = 'person' \
    OR (kind = 'channel' AND dedupe LIKE 'channel:%' AND split_part(dedupe, ':', 3) = 'wrote' \
        AND (split_part(dedupe, ':', 4) <> 'item' \
            OR starts_with(split_part(dedupe, ':', 6), 'answered'))) \
    OR (kind = 'handed' AND starts_with(dedupe, 'moved:')) \
    OR (kind = 'person_elsewhere' AND starts_with(dedupe, 'item:') \
        AND starts_with(split_part(dedupe, ':', 3), 'answered')))";

/// Which of a main `$1`'s children [`BossStore::retire`] retires: those
/// neither a helper nor the Watch not retired, or opened, handed work, sent
/// a notice not [`LEFT`] or left a question open since
/// ([`Notice::asked_open`], claims lapsed before `$2`).
const RETIRING: &str = "c.parent = $1 AND c.role IS NULL AND (c.retired_at IS NULL \
     OR c.channel_state <> 'archived' \
     OR EXISTS (SELECT 1 FROM inbox i WHERE i.conversation = c.id AND (\
         (i.state IN ('pending', 'given') AND i.note IS DISTINCT FROM 'left') \
         OR (i.kind = 'asked' AND i.waited_at IS NULL \
             AND (i.wait_claimed_at IS NULL OR i.wait_claimed_at < $2)))) \
     OR EXISTS (SELECT 1 FROM work_items w WHERE w.held_by = c.id AND w.conversation = c.parent))";

/// Looks past each question its child `id` left ([`Notice::asked_left`],
/// claims lapsed before `lapsed_before`) and asks `root` each but for those
/// `settled` names, in one statement, so what is asked of `id` meanwhile
/// stays for its close: as it was asked, from the phone it came from, once
/// however often. Whether `root` was asked any.
async fn asks_moved_in(
    tx: &Transaction<'_>,
    id: Uuid,
    root: Uuid,
    settled: &[i64],
    lapsed_before: DateTime<Utc>,
) -> Result<bool> {
    let moved = tx
        .execute(
            "WITH asked AS (UPDATE inbox SET waited_at = now() \
                 WHERE seq IN (SELECT seq FROM inbox WHERE conversation = $1 \
                     AND kind = 'asked' \
                     AND ((wait_claimed_at IS NULL AND (waited_at IS NULL OR state <> 'done')) \
                         OR (waited_at IS NULL AND wait_claimed_at < $4)) \
                     ORDER BY seq FOR NO KEY UPDATE) \
                 RETURNING *) \
             INSERT INTO inbox (conversation, kind, source, about, dedupe, text, at, phone, \
                 digest) \
             SELECT $2::uuid, kind, source, about, dedupe, text, at, phone, digest FROM asked \
             WHERE NOT seq = ANY($3) \
             ORDER BY seq ON CONFLICT (conversation, dedupe) DO NOTHING",
            &[&id, &root, &settled, &lapsed_before],
        )
        .await?;
    Ok(moved > 0)
}

/// Records `notice` in `tx` as [`record_in`] does, the watch it tells of
/// having ended `well` when said.
async fn record_ended_in(
    tx: &Transaction<'_>,
    notice: &NewNotice,
    well: Option<bool>,
) -> Result<Option<i64>> {
    let seq = record_in(tx, notice).await?;
    if let (Some(seq), Some(well)) = (seq, well) {
        tx.execute(
            "UPDATE inbox SET ended_well = $2 WHERE seq = $1",
            &[&seq, &well],
        )
        .await?;
    }
    Ok(seq)
}

/// Records `notice` on `client`, inside the caller's transaction when it is
/// one, so a notice commits with the change it reports. It is from the phone
/// speaking ([`workforce_desk::phone::speaker`]), when one is.
pub async fn record_in(
    client: &(impl GenericClient + Sync),
    notice: &NewNotice,
) -> Result<Option<i64>> {
    Ok(client
        .query_opt(
            "INSERT INTO boss.inbox (conversation, kind, source, about, dedupe, text, at, phone, \
                 digest) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9) \
             ON CONFLICT (conversation, dedupe) DO NOTHING RETURNING seq",
            &[
                &notice.conversation,
                &notice.kind.as_str(),
                &notice.source,
                &notice.about,
                &notice.dedupe,
                &workforce_common::financial::masked_text(&notice.text),
                &notice.at,
                &workforce_desk::phone::speaker(),
                &notice.digest,
            ],
        )
        .await?
        .map(|row| row.get(0)))
}

/// Whether `notice` is recorded, as `client` reads it, taken or not.
pub async fn recorded_in(client: &(impl GenericClient + Sync), notice: &NewNotice) -> Result<bool> {
    Ok(client
        .query_opt(
            "SELECT 1 FROM boss.inbox WHERE conversation = $1 AND dedupe = $2",
            &[&notice.conversation, &notice.dedupe],
        )
        .await?
        .is_some())
}

/// Keeps `digest` on `client`, inside the caller's transaction when it is
/// one, before the notices that tell of it: whether it wasn't kept already.
pub async fn digest_in(client: &(impl GenericClient + Sync), digest: &NewDigest) -> Result<bool> {
    Ok(client
        .execute(
            "INSERT INTO boss.turn_digests (id, session, ended_at, outcome, reply, reply_chars, \
                 facts) \
             VALUES ($1, $2, $3, $4, $5, $6, $7) ON CONFLICT DO NOTHING",
            &[
                &digest.id,
                &digest.session,
                &digest.ended_at,
                &digest.outcome.as_str(),
                &digest.reply,
                &i32::try_from(digest.reply.chars().count()).unwrap_or(i32::MAX),
                &serde_json::to_value(&digest.facts)?,
            ],
        )
        .await?
        > 0)
}

fn digest_of(row: &Row) -> Result<TurnDigest> {
    Ok(TurnDigest {
        turn: NewDigest {
            id: row.try_get("id")?,
            session: row.try_get("session")?,
            ended_at: row.try_get("ended_at")?,
            outcome: Outcome::parse(row.try_get("outcome")?)?,
            reply: row.try_get("reply")?,
            facts: serde_json::from_value(row.try_get("facts")?)?,
        },
        reply_chars: row.try_get("reply_chars")?,
        digest: row
            .try_get::<_, Option<serde_json::Value>>("digest")?
            .map(serde_json::from_value)
            .transpose()?,
        state: DigestState::parse(row.try_get("state")?)?,
        claimed_at: row.try_get("claimed_at")?,
        attempts: row.try_get("attempts")?,
        recorded_at: row.try_get("recorded_at")?,
    })
}

fn missing(id: Uuid) -> eyre::Report {
    eyre!("no boss conversation {id}")
}

fn limit(n: usize) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

fn engine_name(engine: CliKind) -> &'static str {
    match engine {
        CliKind::ClaudeCode => "claude_code",
        CliKind::Codex => "codex",
    }
}

fn engine_of(name: &str) -> Result<CliKind> {
    match name {
        "claude_code" => Ok(CliKind::ClaudeCode),
        "codex" => Ok(CliKind::Codex),
        other => Err(eyre!("unknown transcript engine {other:?}")),
    }
}

/// The pause in `row`'s columns named from `column`: `paused`, or
/// `beneath`.
fn pause_of(row: &Row, column: &str) -> Result<Option<Pause>> {
    row.try_get::<_, Option<String>>(format!("{column}_why").as_str())?
        .map(|why| {
            Ok(Pause {
                why: PauseWhy::parse(&why)?,
                at: row.try_get(format!("{column}_at").as_str())?,
                until: row.try_get(format!("{column}_until").as_str())?,
            })
        })
        .transpose()
}

fn conversation_of(row: &Row) -> Result<Conversation> {
    Ok(Conversation {
        id: row.try_get("id")?,
        key: BossKey {
            agent: row.try_get("agent")?,
            person: row.try_get("person")?,
            scope: row.try_get("scope")?,
        },
        created_at: row.try_get("created_at")?,
        turns: row.try_get("turns")?,
        pause: pause_of(row, "paused")?,
        beneath: pause_of(row, "beneath")?,
        go_on_until: row.try_get("go_on_until")?,
        failures: row.try_get("failures")?,
        last_failure: row.try_get("last_failure")?,
        reseed: row.try_get("reseed")?,
        imported_at: row.try_get("imported_at")?,
        child: child_of(row)?,
    })
}

fn child_of(row: &Row) -> Result<Option<Child>> {
    row.try_get::<_, Option<Uuid>>("parent")?
        .map(|parent| {
            Ok(Child {
                parent,
                item: row.try_get("item")?,
                anchor: row.try_get("anchor")?,
                state: ChannelState::parse(row.try_get("channel_state")?)?,
                done_at: row.try_get("done_at")?,
                archived_at: row.try_get("archived_at")?,
                watch: row.try_get::<_, Option<String>>("role")?.as_deref() == Some(WATCH_ROLE),
                helper: row.try_get::<_, Option<String>>("role")?.as_deref() == Some(HELPER_ROLE),
                starts: row.try_get("starts")?,
                retired_at: row.try_get("retired_at")?,
                retired_item: row.try_get("retired_item")?,
            })
        })
        .transpose()
}

fn charge_of(row: &Row) -> Result<Charge> {
    Ok(Charge {
        session: row.try_get("session")?,
        conversation: row.try_get("conversation")?,
        root: row.try_get("root")?,
        since: row.try_get("since")?,
    })
}

/// A roundup late as `$1` (due before) and `$2` (a claim lapsed before)
/// say.
const LATE: &str = "(state = 'due' AND due_at < $1) OR (state = 'posting' AND claimed_at < $2)";

/// `of` as the inbox keeps them.
fn kinds(of: &[NoticeKind]) -> Vec<&'static str> {
    of.iter().map(|k| k.as_str()).collect()
}

fn notice_of(row: &Row) -> Result<Notice> {
    Ok(Notice {
        seq: row.try_get("seq")?,
        notice: NewNotice {
            conversation: row.try_get("conversation")?,
            kind: NoticeKind::parse(row.try_get("kind")?)?,
            source: row.try_get("source")?,
            about: row.try_get("about")?,
            dedupe: row.try_get("dedupe")?,
            text: row.try_get("text")?,
            at: row.try_get("at")?,
            digest: row.try_get("digest")?,
        },
        recorded_at: row.try_get("recorded_at")?,
        state: NoticeState::parse(row.try_get("state")?)?,
        given_turn: row.try_get("given_turn")?,
        given_at: row.try_get("given_at")?,
        gives: row.try_get("gives")?,
        done_at: row.try_get("done_at")?,
        note: row.try_get("note")?,
        waited_at: row.try_get("waited_at")?,
        wait_claimed_at: row.try_get("wait_claimed_at")?,
        ended_well: row.try_get("ended_well")?,
        phone: row.try_get("phone")?,
    })
}

fn watch_of(row: &Row) -> Result<Watch> {
    Ok(Watch {
        id: row.try_get("id")?,
        conversation: row.try_get("conversation")?,
        kind: WatchKind::parse(row.try_get("kind")?)?,
        repo: row.try_get("repo")?,
        number: row.try_get("number")?,
        run_id: row.try_get("run_id")?,
        branch: row.try_get("branch")?,
        until_merged: row.try_get("until_merged")?,
        note: row.try_get("note")?,
        session: row.try_get("session")?,
        item: row.try_get("item")?,
        created_at: row.try_get("created_at")?,
        due_at: row.try_get("due_at")?,
        expires_at: row.try_get("expires_at")?,
        next_poll_at: row.try_get("next_poll_at")?,
        polled_at: row.try_get("polled_at")?,
        failures: row.try_get("failures")?,
        ended_at: row.try_get("ended_at")?,
        outcome: row.try_get("outcome")?,
    })
}

fn item_of(row: &Row) -> Result<WorkItem> {
    Ok(WorkItem {
        id: row.try_get("id")?,
        conversation: row.try_get("conversation")?,
        parent: row.try_get("parent")?,
        position: row.try_get("position")?,
        kind: ItemKind::parse(row.try_get("kind")?)?,
        title: row.try_get("title")?,
        name: row.try_get("name")?,
        detail: row.try_get("detail")?,
        state: ItemState::parse(row.try_get("state")?)?,
        holder: Holder::parse(row.try_get("holder")?)?,
        ticket: row.try_get("ticket")?,
        pr: row.try_get("pr")?,
        watch: row.try_get("watch")?,
        waits_on: row.try_get("waits_on")?,
        due_at: row.try_get("due_at")?,
        due_told_at: row.try_get("due_told_at")?,
        evidence: row.try_get("evidence")?,
        source: row.try_get("source")?,
        carries: row.try_get("carries")?,
        carry_at: row.try_get("carry_at")?,
        replied_at: row.try_get("replied_at")?,
        work: serde_json::from_value(row.try_get("work_sessions")?)?,
        work_rev: row.try_get("work_rev")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
        done_at: row.try_get("done_at")?,
        held_by: row.try_get("held_by")?,
    })
}

fn transcript_of(row: &Row) -> Result<Transcript> {
    Ok(Transcript {
        conversation: row.try_get("conversation")?,
        engine: engine_of(row.try_get("engine")?)?,
        thread: row.try_get("thread")?,
        body: row.try_get("body")?,
        sha256: row.try_get("sha256")?,
        size: row.try_get("size")?,
        turn: row.try_get("turn")?,
        kept_at: row.try_get("kept_at")?,
    })
}

fn slack_thread_of(row: &Row) -> Result<SlackThread> {
    Ok(SlackThread {
        conversation: row.try_get("conversation")?,
        workspace: row.try_get("workspace")?,
        channel: row.try_get("channel")?,
        ts: row.try_get("ts")?,
        claimed_at: row.try_get("claimed_at")?,
    })
}

fn slack_line_of(row: &Row) -> Result<SlackLine> {
    Ok(SlackLine {
        id: row.try_get("id")?,
        line: NewSlackLine {
            conversation: row.try_get("conversation")?,
            key: row.try_get("key")?,
            said_at: row.try_get("said_at")?,
            workspace: row.try_get("workspace")?,
            channel: row.try_get("channel")?,
            thread: row.try_get("thread")?,
            done: serde_json::from_value(row.try_get("done")?)?,
        },
        missed: row
            .try_get::<_, Option<serde_json::Value>>("missed")?
            .map(serde_json::from_value)
            .transpose()?,
        fetched: row
            .try_get::<_, Option<serde_json::Value>>("fetched")?
            .map(serde_json::from_value)
            .transpose()?,
        tries: row.try_get("tries")?,
        taken_in_at: row.try_get("taken_in_at")?,
        unfetched_since: row.try_get("unfetched_since")?,
        holder: row.try_get("holder")?,
    })
}

/// `done` as it is kept: the person's words with their identifiers masked,
/// as the inbox keeps them ([`record_in`]).
fn kept_done(done: &SlackDone) -> Result<serde_json::Value> {
    let mut done = done.clone();
    if let SlackDone::Wrote { text, .. } | SlackDone::Edited { text, .. } = &mut done {
        *text = workforce_common::financial::masked_text(text);
    }
    Ok(serde_json::to_value(done)?)
}

/// Has every other writer of `conversation`'s Slack line wait for `tx`;
/// whether there is such a conversation.
async fn line_locked(tx: &Transaction<'_>, conversation: Uuid) -> Result<bool> {
    Ok(tx
        .query_opt(
            "SELECT id FROM conversations WHERE id = $1 FOR NO KEY UPDATE",
            &[&conversation],
        )
        .await?
        .is_some())
}

fn update_settings_of(row: &Row) -> Result<UpdateSettings> {
    let settings = match row.try_get::<_, serde_json::Value>("settings")? {
        serde_json::Value::Object(map) => map,
        other => return Err(eyre!("update settings must be an object, not {other}")),
    };
    Ok(UpdateSettings {
        conversation: row.try_get("conversation")?,
        settings,
        updated_at: row.try_get("updated_at")?,
        updated_by: SetBy::parse(row.try_get("updated_by")?)?,
    })
}

fn held_of(row: &Row) -> Result<Held> {
    Ok(Held {
        id: row.try_get("id")?,
        conversation: row.try_get("conversation")?,
        kind: HeldKind::parse(row.try_get("kind")?)?,
        keeping: Keeping::parse(row.try_get("keeping")?)?,
        about: row.try_get("about")?,
        text: row.try_get("text")?,
        card: row.try_get("card")?,
        at: row.try_get("at")?,
        roundup: row.try_get("roundup")?,
        settled_at: row.try_get("settled_at")?,
    })
}

fn roundup_of(row: &Row) -> Result<RoundupSlot> {
    Ok(RoundupSlot {
        id: row.try_get("id")?,
        conversation: row.try_get("conversation")?,
        slot: row.try_get("slot")?,
        state: RoundupState::parse(row.try_get("state")?)?,
        due_at: row.try_get("due_at")?,
        claimed_at: row.try_get("claimed_at")?,
        told_at: row.try_get("told_at")?,
        row_id: row.try_get("row_id")?,
        by_boss: row.try_get("by_boss")?,
    })
}

/// `person`'s stop of all their conversations, locked for the rest of `tx`,
/// there or not: a conversation made while it is set is made paused.
async fn stops_locked(tx: &Transaction<'_>, person: &str) -> Result<()> {
    tx.execute(
        "SELECT pg_advisory_xact_lock(hashtextextended('boss.stops:' || $1, 0))",
        &[&person],
    )
    .await?;
    Ok(())
}

/// The keys of the person's words among `given`, each locked on `tx` first
/// of all, in their order, so that one replica recording them for a
/// helper at work and another starting a helper with them take turns.
async fn words_locked<'n>(tx: &Transaction<'_>, given: &'n [NewNotice]) -> Result<Vec<&'n str>> {
    let mut words: Vec<&str> = given
        .iter()
        .filter(|n| n.kind == NoticeKind::Person)
        .map(|n| n.dedupe.as_str())
        .collect();
    words.sort_unstable();
    words.dedup();
    for dedupe in &words {
        tx.execute(
            "SELECT pg_advisory_xact_lock(hashtextextended('boss.words:' || $1, 0))",
            &[dedupe],
        )
        .await?;
    }
    Ok(words)
}

/// Brings `person`'s conversations in line with their stop of all of them,
/// held by [`stops_locked`]: while it lasts each other pause is kept
/// beneath it, and once it lifts each is back. Those it changed.
async fn stop_kept(tx: &Transaction<'_>, person: &str) -> Result<Vec<Conversation>> {
    let stop: Option<DateTime<Utc>> = tx
        .query_opt("SELECT at FROM stops WHERE person = $1", &[&person])
        .await?
        .map(|row| row.try_get(0))
        .transpose()?;
    let changed = match stop {
        Some(at) => {
            tx.query(
                "UPDATE conversations SET beneath_why = paused_why, beneath_at = paused_at, \
                     beneath_until = paused_until, paused_why = 'global_stop', paused_at = $2, \
                     paused_until = NULL \
                 WHERE person = $1 AND paused_why IS DISTINCT FROM 'global_stop' RETURNING *",
                &[&person, &at],
            )
            .await?
        }
        None => {
            tx.query(
                "UPDATE conversations SET paused_why = beneath_why, paused_at = beneath_at, \
                     paused_until = beneath_until, beneath_why = NULL, beneath_at = NULL, \
                     beneath_until = NULL \
                 WHERE person = $1 AND paused_why = 'global_stop' RETURNING *",
                &[&person],
            )
            .await?
        }
    };
    changed.iter().map(conversation_of).collect()
}

/// The conversation's pause and the one beneath it, its row locked for the
/// rest of `tx`.
async fn locked_pauses(tx: &Transaction<'_>, id: Uuid) -> Result<(Option<Pause>, Option<Pause>)> {
    let row = tx
        .query_opt(
            "SELECT paused_why, paused_at, paused_until, beneath_why, beneath_at, beneath_until \
             FROM conversations WHERE id = $1 FOR NO KEY UPDATE",
            &[&id],
        )
        .await?
        .ok_or_else(|| missing(id))?;
    Ok((pause_of(&row, "paused")?, pause_of(&row, "beneath")?))
}

/// The main conversation `main` as it stands, its row locked for the rest
/// of `tx`, after its person's stop ([`stops_locked`]), as what stops them
/// all takes it first too: the two never wait on each other.
async fn main_locked(tx: &Transaction<'_>, main: &Conversation) -> Result<Conversation> {
    stops_locked(tx, &main.key.person).await?;
    tx.query_opt(
        "SELECT * FROM conversations WHERE id = $1 FOR NO KEY UPDATE",
        &[&main.id],
    )
    .await?
    .ok_or_else(|| missing(main.id))
    .and_then(|row| conversation_of(&row))
}

/// [`BossStore::rescope`], inside the caller's transaction `tx`.
async fn rescoped_in(tx: &Transaction<'_>, id: Uuid, scope: &str) -> Result<()> {
    let was: String = tx
        .query_opt(
            "SELECT scope FROM conversations WHERE id = $1 FOR NO KEY UPDATE",
            &[&id],
        )
        .await?
        .ok_or_else(|| missing(id))?
        .try_get(0)?;
    tx.execute(
        "UPDATE conversations SET scope = $2 WHERE id = $1",
        &[&id, &scope],
    )
    .await?;
    tx.execute(
        "UPDATE conversations SET scope = $2 || substr(scope, length($3) + 1) \
         WHERE parent = $1 AND starts_with(scope, $3)",
        &[&id, &scope, &was],
    )
    .await?;
    Ok(())
}

/// [`BossStore::resume`], inside the caller's transaction `tx`.
async fn resumed_in(tx: &Transaction<'_>, id: Uuid, whys: &[PauseWhy]) -> Result<Option<Pause>> {
    let (pause, beneath) = locked_pauses(tx, id).await?;
    let held = |p: &Option<Pause>| p.as_ref().is_some_and(|p| whys.contains(&p.why));
    let (cleared, lifted) = match pause.as_ref().map(|p| p.why) {
        Some(PauseWhy::GlobalStop) => (
            held(&beneath).then_some(
                "UPDATE conversations SET beneath_why = NULL, beneath_at = NULL, \
                 beneath_until = NULL WHERE id = $1",
            ),
            None,
        ),
        Some(_) if held(&pause) => (
            Some(
                "UPDATE conversations SET paused_why = NULL, paused_at = NULL, \
                 paused_until = NULL WHERE id = $1",
            ),
            pause,
        ),
        _ => (None, None),
    };
    if let Some(sql) = cleared {
        tx.execute(sql, &[&id]).await?;
    }
    Ok(lifted)
}

/// Pauses conversation `id` for `why` until then ([`BossStore::pause`]).
async fn pause_in(
    tx: &Transaction<'_>,
    id: Uuid,
    why: PauseWhy,
    until: Option<DateTime<Utc>>,
) -> Result<Pausing> {
    let (pause, beneath) = locked_pauses(tx, id).await?;
    let under = why.goes_beneath(pause.as_ref().map(|p| p.why));
    let (held, column) = match under {
        true => (beneath, "beneath"),
        false => (pause, "paused"),
    };
    let pausing = why.over(held.map(|p| p.why));
    match pausing {
        Pausing::Paused => {
            tx.execute(
                &format!(
                    "UPDATE conversations SET {column}_why = $2, {column}_at = now(), \
                     {column}_until = $3 WHERE id = $1"
                ),
                &[&id, &why.as_str(), &until],
            )
            .await?;
        }
        Pausing::Renewed => {
            tx.execute(
                &format!("UPDATE conversations SET {column}_until = $2 WHERE id = $1"),
                &[&id, &until],
            )
            .await?;
        }
        Pausing::Outranked => {}
    }
    Ok(match under {
        true => Pausing::Outranked,
        false => pausing,
    })
}

#[async_trait]
impl BossStore for PostgresBossStore {
    async fn now(&self) -> Result<DateTime<Utc>> {
        Ok(self
            .pool
            .get()
            .await?
            .query_one("SELECT now()", &[])
            .await?
            .try_get(0)?)
    }

    async fn ensure(&self, id: Uuid, key: &BossKey) -> Result<Conversation> {
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await?;
        stops_locked(&tx, &key.person).await?;
        tx.execute(
            "INSERT INTO conversations (id, agent, person, scope) VALUES ($1, $2, $3, $4) \
             ON CONFLICT DO NOTHING",
            &[&id, &key.agent, &key.person, &key.scope],
        )
        .await?;
        stop_kept(&tx, &key.person).await?;
        let made = tx
            .query_opt(BY_KEY, &[&key.agent, &key.person, &key.scope])
            .await?
            .ok_or_else(|| eyre!("boss conversation {id} is another key's"))
            .and_then(|row| conversation_of(&row))?;
        tx.commit().await?;
        Ok(made)
    }

    #[cfg(test)]
    async fn ensure_child(
        &self,
        id: Uuid,
        parent: &Conversation,
        item: Option<Uuid>,
        anchor: &str,
    ) -> Result<Conversation> {
        if parent.child.is_some() {
            return Err(eyre!("boss conversation {} is a child itself", parent.id));
        }
        let key = parent.key.child(item, anchor);
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await?;
        stops_locked(&tx, &key.person).await?;
        tx.execute(
            "INSERT INTO conversations (id, agent, person, scope, parent, item, anchor, \
                 channel_state) \
             SELECT $1, $2, $3, $4, $5, $6, $7, 'open' \
             WHERE EXISTS (SELECT 1 FROM conversations WHERE id = $5 AND parent IS NULL) \
               AND (SELECT count(*) FROM conversations \
                   WHERE parent = $5 AND channel_state = 'open' \
                     AND role IS DISTINCT FROM 'watch') < $8 \
             ON CONFLICT DO NOTHING",
            &[
                &id,
                &key.agent,
                &key.person,
                &key.scope,
                &parent.id,
                &item,
                &anchor,
                &i64::try_from(MAX_OPEN)?,
            ],
        )
        .await?;
        stop_kept(&tx, &key.person).await?;
        let made = tx
            .query_opt(
                "SELECT * FROM conversations WHERE (agent = $1 AND person = $2 AND scope = $3) \
                     OR (parent = $4 AND item = $5) \
                 ORDER BY scope = $3 DESC LIMIT 1",
                &[&key.agent, &key.person, &key.scope, &parent.id, &item],
            )
            .await?
            .ok_or_else(|| {
                eyre!(
                    "boss conversation {} is no main one or has {MAX_OPEN} children open, or {id} is another key's",
                    parent.id
                )
            })
            .and_then(|row| conversation_of(&row))?;
        tx.commit().await?;
        match made.child.as_ref().map(|c| c.parent) == Some(parent.id) {
            true => Ok(made),
            false => Err(eyre!("boss conversation {} is another's child", made.id)),
        }
    }

    async fn ensure_helper(
        &self,
        id: Uuid,
        parent: &Conversation,
        ask: Uuid,
        anchor: &str,
    ) -> Result<Conversation> {
        if parent.child.is_some() {
            return Err(eyre!("boss conversation {} is a child itself", parent.id));
        }
        let key = parent.key.helper(ask);
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await?;
        stops_locked(&tx, &key.person).await?;
        tx.execute(
            "SELECT 1 FROM conversations WHERE id = $1 AND parent IS NULL FOR NO KEY UPDATE",
            &[&parent.id],
        )
        .await?;
        tx.execute(
            "UPDATE conversations SET item = $3, role = $4, scope = $5, channel_state = 'open', \
                 done_at = NULL, archived_at = NULL, retired_at = NULL \
             WHERE id = $1 AND parent = $2 AND item IS NULL AND role IS NULL \
               AND (channel_state = 'open' OR (retired_at IS NOT NULL \
                   AND (SELECT count(*) FROM conversations \
                       WHERE parent = $2 AND channel_state = 'open' \
                         AND role IS DISTINCT FROM 'watch') < $6)) \
               AND NOT EXISTS (SELECT 1 FROM conversations o WHERE o.parent = $2 AND o.item = $3)",
            &[
                &id,
                &parent.id,
                &ask,
                &HELPER_ROLE,
                &key.scope,
                &i64::try_from(MAX_OPEN)?,
            ],
        )
        .await?;
        tx.execute(
            "INSERT INTO conversations (id, agent, person, scope, parent, item, anchor, \
                 channel_state, role) \
             SELECT $1, $2, $3, $4, $5, $6, $7, 'open', $8 \
             WHERE EXISTS (SELECT 1 FROM conversations WHERE id = $5 AND parent IS NULL) \
               AND (SELECT count(*) FROM conversations \
                   WHERE parent = $5 AND channel_state = 'open' \
                     AND role IS DISTINCT FROM 'watch') < $9 \
             ON CONFLICT DO NOTHING",
            &[
                &id,
                &key.agent,
                &key.person,
                &key.scope,
                &parent.id,
                &ask,
                &anchor,
                &HELPER_ROLE,
                &i64::try_from(MAX_OPEN)?,
            ],
        )
        .await?;
        stop_kept(&tx, &key.person).await?;
        let made = tx
            .query_opt(
                "SELECT * FROM conversations WHERE parent = $1 \
                     AND (item = $2 OR (id = $3 AND role = $4)) \
                 ORDER BY item = $2 DESC LIMIT 1",
                &[&parent.id, &ask, &id, &HELPER_ROLE],
            )
            .await?
            .ok_or_else(|| {
                eyre!(
                    "boss conversation {} is no main one or has {MAX_OPEN} children open, or {id} is another's",
                    parent.id
                )
            })
            .and_then(|row| conversation_of(&row))?;
        tx.commit().await?;
        match made.child.as_ref().is_some_and(|c| c.helper) {
            true => Ok(made),
            false => Err(eyre!("ask {ask} has a channel of its own, {}", made.id)),
        }
    }

    async fn start_helper(
        &self,
        id: Uuid,
        starts: i64,
        ask: Uuid,
        given: &[NewNotice],
    ) -> Result<Option<Conversation>> {
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await?;
        let words = words_locked(&tx, given).await?;
        let Some(there) = tx
            .query_opt("SELECT * FROM conversations WHERE id = $1", &[&id])
            .await?
            .as_ref()
            .map(conversation_of)
            .transpose()?
        else {
            return Ok(None);
        };
        let parent = there.child.as_ref().map(|k| k.parent);
        let heard_beside = tx
            .query_opt(
                "SELECT 1 FROM inbox i JOIN conversations c ON c.id = i.conversation \
                 WHERE c.parent = $1 AND c.id <> $2 AND i.dedupe = ANY($3) LIMIT 1",
                &[&parent, &id, &words],
            )
            .await?;
        if heard_beside.is_some() {
            tx.execute(
                "UPDATE conversations SET channel_state = 'archived', item = NULL, \
                     done_at = COALESCE(done_at, now()), archived_at = COALESCE(archived_at, now()) \
                 WHERE id = $1 AND role = $2 AND starts = 0 AND channel_state = 'open'",
                &[&id, &HELPER_ROLE],
            )
            .await?;
            tx.commit().await?;
            return Ok(None);
        }
        let scope = there.key.helper_for(ask).scope;
        if tx
            .query_opt(
                "UPDATE conversations c SET channel_state = 'open', done_at = NULL, \
                     archived_at = NULL, starts = starts + 1, \
                     item = CASE WHEN c.channel_state = 'open' THEN c.item ELSE $4 END, \
                     scope = CASE WHEN c.channel_state = 'open' THEN c.scope ELSE $5 END \
                 WHERE c.id = $1 AND c.role = $2 AND c.starts = $3 \
                   AND NOT (c.channel_state = 'open' \
                     AND EXISTS (SELECT 1 FROM work_items w WHERE w.id = $4 AND w.held_by = c.id) \
                     AND EXISTS (SELECT 1 FROM inbox i \
                         WHERE i.conversation = c.id AND i.state <> 'done' \
                             AND i.note IS DISTINCT FROM 'left')) \
                 RETURNING id",
                &[&id, &HELPER_ROLE, &starts, &ask, &scope],
            )
            .await?
            .is_none()
        {
            return Ok(None);
        }
        if !handed_in(&tx, ask, None, id).await? {
            return Err(eyre!("ask {ask} can't be handed to the helper {id}"));
        }
        for notice in given {
            record_in(&*tx, notice).await?;
        }
        resumed_in(&tx, id, &PauseWhy::STARTED).await?;
        let started = conversation_of(
            &tx.query_one("SELECT * FROM conversations WHERE id = $1", &[&id])
                .await?,
        )?;
        tx.commit().await?;
        Ok(Some(started))
    }

    async fn end_helper(
        &self,
        id: Uuid,
        starts: i64,
        note: &str,
        settled: &[i64],
        lapsed_before: DateTime<Utc>,
        told: &(dyn for<'n> Fn(&'n Notice) -> Option<NewNotice> + Send + Sync),
    ) -> Result<Option<(Conversation, bool)>> {
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await?;
        let Some(ended) = tx
            .query_opt(
                "UPDATE conversations SET channel_state = 'archived', \
                     done_at = COALESCE(done_at, now()), archived_at = COALESCE(archived_at, now()) \
                 WHERE id = $1 AND role = $2 AND starts = $3 RETURNING *",
                &[&id, &HELPER_ROLE, &starts],
            )
            .await?
            .as_ref()
            .map(conversation_of)
            .transpose()?
        else {
            return Ok(None);
        };
        hands_locked(&tx, ended.root()).await?;
        let asked = asks_moved_in(&tx, id, ended.root(), settled, lapsed_before).await?;
        let said = left_in(&tx, id, note, told).await?;
        given_back_in(&tx, id, ended.root()).await?;
        tx.commit().await?;
        Ok(Some((ended, asked || said)))
    }

    async fn ensure_watch(
        &self,
        id: Uuid,
        parent: &Conversation,
        anchor: &str,
    ) -> Result<Conversation> {
        if parent.child.is_some() {
            return Err(eyre!("boss conversation {} is a child itself", parent.id));
        }
        let key = parent.key.child(None, anchor);
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await?;
        stops_locked(&tx, &key.person).await?;
        tx.execute(
            "INSERT INTO conversations (id, agent, person, scope, parent, anchor, channel_state, \
                 role) \
             SELECT $1, $2, $3, $4, $5, $6, 'open', $7 \
             WHERE EXISTS (SELECT 1 FROM conversations WHERE id = $5 AND parent IS NULL) \
             ON CONFLICT DO NOTHING",
            &[
                &id,
                &key.agent,
                &key.person,
                &key.scope,
                &parent.id,
                &anchor,
                &WATCH_ROLE,
            ],
        )
        .await?;
        tx.execute(
            "UPDATE conversations SET channel_state = 'open', done_at = NULL, archived_at = NULL \
             WHERE parent = $1 AND role = $2 AND channel_state <> 'open'",
            &[&parent.id, &WATCH_ROLE],
        )
        .await?;
        stop_kept(&tx, &key.person).await?;
        let made = tx
            .query_opt(
                "SELECT * FROM conversations WHERE parent = $1 AND role = $2",
                &[&parent.id, &WATCH_ROLE],
            )
            .await?
            .ok_or_else(|| {
                eyre!(
                    "boss conversation {} is no main one, or {id} is another key's",
                    parent.id
                )
            })
            .and_then(|row| conversation_of(&row))?;
        tx.commit().await?;
        Ok(made)
    }

    async fn children(&self, parent: Uuid, archived: bool) -> Result<Vec<Conversation>> {
        self.many(
            "SELECT * FROM conversations \
             WHERE parent = $1 AND ($2 OR channel_state <> 'archived') \
             ORDER BY created_at, id",
            &[&parent, &archived],
            conversation_of,
        )
        .await
    }

    async fn retire_due(&self, main: Uuid, lapsed_before: DateTime<Utc>) -> Result<bool> {
        Ok(self
            .pool
            .get()
            .await?
            .query_one(
                &format!("SELECT EXISTS (SELECT 1 FROM conversations c WHERE {RETIRING})"),
                &[&main, &lapsed_before],
            )
            .await?
            .try_get(0)?)
    }

    async fn helpers_left(
        &self,
        main: Uuid,
        lapsed_before: DateTime<Utc>,
    ) -> Result<Vec<Conversation>> {
        self.many(
            "SELECT * FROM conversations h \
             WHERE parent = $1 AND role = $2 AND channel_state = 'archived' \
             AND EXISTS (SELECT 1 FROM inbox i WHERE i.conversation = h.id \
                 AND i.kind = 'asked' AND i.waited_at IS NULL \
                 AND (i.wait_claimed_at IS NULL OR i.wait_claimed_at < $3)) \
             ORDER BY created_at, id",
            &[&main, &HELPER_ROLE, &lapsed_before],
            conversation_of,
        )
        .await
    }

    async fn retire(
        &self,
        main: Uuid,
        note: &str,
        settled: &[i64],
        lapsed_before: DateTime<Utc>,
        told: &(dyn for<'n> Fn(&'n Conversation, &'n Notice) -> Option<NewNotice> + Send + Sync),
        back: &(dyn for<'w> Fn(&'w [WorkItem], &'w [WorkItem]) -> Option<NewNotice> + Send + Sync),
    ) -> Result<Vec<Conversation>> {
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await?;
        hands_locked(&tx, main).await?;
        let rows = tx
            .query(
                &format!(
                    "WITH due AS (SELECT c.id, c.retired_at IS NULL AND c.channel_state <> 'archived' AS closes FROM conversations c \
                         WHERE {RETIRING} ORDER BY c.id FOR NO KEY UPDATE) \
                     UPDATE conversations c SET channel_state = 'archived', \
                         done_at = COALESCE(c.done_at, now()), \
                         archived_at = COALESCE(c.archived_at, now()), \
                         retired_at = COALESCE(c.retired_at, now()), \
                         retired_item = COALESCE(c.retired_item, c.item), item = NULL \
                     FROM due WHERE c.id = due.id RETURNING c.*, due.closes"
                ),
                &[&main, &lapsed_before],
            )
            .await?;
        let mut retired = rows
            .iter()
            .map(|row| Ok((conversation_of(row)?, row.try_get::<_, bool>("closes")?)))
            .collect::<Result<Vec<_>>>()?;
        retired.sort_by_key(|(c, _)| (c.created_at, c.id));
        let (mut back_items, mut stopped) = (Vec::new(), Vec::new());
        for (child, _) in &retired {
            asks_moved_in(&tx, child.id, main, settled, lapsed_before).await?;
            left_in(&tx, child.id, note, |n| told(child, n)).await?;
            let given = given_back_in(&tx, child.id, main).await?;
            if child.stopped_by_person() {
                stopped.extend(given.iter().copied());
            }
            back_items.extend(given);
        }
        tx.execute(
            "UPDATE work_items SET state = 'waiting', waits_on = $2, updated_at = now() \
             WHERE id = ANY($1) AND state IN ('open', 'doing')",
            &[&stopped, &STOPPED_WAITS_ON],
        )
        .await?;
        let ids: Vec<Uuid> = retired.iter().map(|(c, _)| c.id).collect();
        let closes: Vec<Uuid> = retired
            .iter()
            .filter(|(_, closes)| *closes)
            .map(|(c, _)| c.id)
            .collect();
        tx.execute(
            "UPDATE charges SET conversation = root, since = now() \
             WHERE conversation = ANY($1) AND root = $2",
            &[&ids, &main],
        )
        .await?;
        tx.execute(
            "INSERT INTO owed (conversation, what) \
             SELECT conversation, $2::text FROM slack_threads \
             WHERE conversation = ANY($1) AND ts IS NOT NULL ON CONFLICT DO NOTHING",
            &[&closes, &CLOSING_LINE],
        )
        .await?;
        let open: Vec<WorkItem> = tx
            .query(
                &format!(
                    "SELECT * FROM work_items w WHERE w.id = ANY($1) AND {OPEN_ITEM} \
                         AND NOT EXISTS (SELECT 1 FROM work_items p WHERE p.id = w.parent \
                             AND p.id = ANY($1) AND {OPEN_ITEM}) \
                     ORDER BY w.created_at, w.id"
                ),
                &[&back_items],
            )
            .await?
            .iter()
            .map(item_of)
            .collect::<Result<_>>()?;
        let (held, carried): (Vec<WorkItem>, Vec<WorkItem>) =
            open.into_iter().partition(|i| stopped.contains(&i.id));
        if let Some(notice) = back(&carried, &held) {
            record_in(&*tx, &notice).await?;
        }
        tx.commit().await?;
        Ok(retired.into_iter().map(|(c, _)| c).collect())
    }

    async fn set_channel_state(
        &self,
        id: Uuid,
        state: ChannelState,
    ) -> Result<Option<Conversation>> {
        self.first(
            "UPDATE conversations SET channel_state = $2, \
                 done_at = CASE WHEN $2 = 'open' THEN NULL ELSE COALESCE(done_at, now()) END, \
                 archived_at = CASE WHEN $2 = 'archived' THEN COALESCE(archived_at, now()) END \
             WHERE id = $1 AND parent IS NOT NULL AND retired_at IS NULL RETURNING *",
            &[&id, &state.as_str()],
            conversation_of,
        )
        .await
    }

    async fn archive_due(&self, done_before: DateTime<Utc>) -> Result<u64> {
        self.changed(
            "UPDATE conversations c SET channel_state = 'archived', archived_at = now() \
             WHERE c.parent IS NOT NULL AND c.channel_state = 'done' \
               AND c.role IS DISTINCT FROM 'helper' \
               AND 'channels' NOT IN (COALESCE(c.paused_why, ''), COALESCE(c.beneath_why, '')) \
               AND (c.done_at < $1 OR EXISTS (SELECT 1 FROM work_items w \
                   WHERE w.id = c.item AND w.ticket IS NOT NULL \
                     AND w.state IN ('done', 'dropped')))",
            &[&done_before],
        )
        .await
    }

    async fn hand(&self, item: Uuid, to: Uuid) -> Result<bool> {
        self.handed(item, None, to).await
    }

    async fn hand_from(&self, item: Uuid, from: Option<Uuid>, to: Uuid) -> Result<bool> {
        self.handed(item, Some(from), to).await
    }

    async fn charge(&self, session: &str, conversation: Uuid, root: Uuid) -> Result<Charge> {
        let client = self.pool.get().await?;
        client
            .execute(
                "INSERT INTO charges (session, conversation, root) VALUES ($1, $2, $3) \
                 ON CONFLICT (session) DO NOTHING",
                &[&session, &conversation, &root],
            )
            .await?;
        client
            .query_one("SELECT * FROM charges WHERE session = $1", &[&session])
            .await
            .map_err(eyre::Report::from)
            .and_then(|row| charge_of(&row))
    }

    async fn charged_to(&self, session: &str) -> Result<Option<Charge>> {
        self.first(
            "SELECT * FROM charges WHERE session = $1",
            &[&session],
            charge_of,
        )
        .await
    }

    async fn charges_of(&self, conversation: Uuid) -> Result<Vec<Charge>> {
        self.many(
            "SELECT * FROM charges WHERE conversation = $1 ORDER BY since, session",
            &[&conversation],
            charge_of,
        )
        .await
    }

    async fn conversation(&self, id: Uuid) -> Result<Option<Conversation>> {
        self.first(
            "SELECT * FROM conversations WHERE id = $1",
            &[&id],
            conversation_of,
        )
        .await
    }

    async fn find(&self, key: &BossKey) -> Result<Option<Conversation>> {
        self.first(
            BY_KEY,
            &[&key.agent, &key.person, &key.scope],
            conversation_of,
        )
        .await
    }

    async fn of_person(&self, person: &str) -> Result<Vec<Conversation>> {
        self.many(
            "SELECT * FROM conversations WHERE person = $1 AND parent IS NULL \
             ORDER BY created_at, id",
            &[&person],
            conversation_of,
        )
        .await
    }

    async fn begin_turn(&self, id: Uuid) -> Result<i64> {
        Ok(self
            .one(
                id,
                "UPDATE conversations SET turns = turns + 1 WHERE id = $1 RETURNING turns",
                &[&id],
            )
            .await?
            .try_get(0)?)
    }

    async fn pause(
        &self,
        id: Uuid,
        why: PauseWhy,
        until: Option<DateTime<Utc>>,
    ) -> Result<Pausing> {
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await?;
        let pausing = pause_in(&tx, id, why, until).await?;
        tx.commit().await?;
        Ok(pausing)
    }

    async fn stop_unless_said_since(&self, id: Uuid, seq: i64) -> Result<bool> {
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await?;
        let (pause, _) = locked_pauses(&tx, id).await?;
        let said: bool = tx
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM inbox WHERE conversation = $1 AND seq > $2 \
                 AND state = 'pending' AND note IS DISTINCT FROM 'left' AND kind = $3)",
                &[&id, &seq, &NoticeKind::Person.as_str()],
            )
            .await?
            .try_get(0)?;
        if said && pause.is_none_or(|p| p.why != PauseWhy::Stop) {
            return Ok(false);
        }
        pause_in(&tx, id, PauseWhy::Stop, None).await?;
        tx.commit().await?;
        Ok(true)
    }

    async fn stop_helper(&self, id: Uuid, starts: i64) -> Result<bool> {
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await?;
        let at_work = tx
            .query_opt(
                "SELECT 1 FROM conversations WHERE id = $1 AND role = $2 AND starts = $3 \
                 AND channel_state = 'open' FOR NO KEY UPDATE",
                &[&id, &HELPER_ROLE, &starts],
            )
            .await?
            .is_some();
        if at_work {
            pause_in(&tx, id, PauseWhy::Stop, None).await?;
            tx.commit().await?;
        }
        Ok(at_work)
    }

    async fn resume(&self, id: Uuid, whys: &[PauseWhy]) -> Result<Option<Pause>> {
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await?;
        let lifted = resumed_in(&tx, id, whys).await?;
        tx.commit().await?;
        Ok(lifted)
    }

    async fn lapsed(&self) -> Result<Vec<Conversation>> {
        self.many(
            "SELECT * FROM conversations WHERE paused_until <= now() ORDER BY paused_until, id",
            &[],
            conversation_of,
        )
        .await
    }

    async fn go_on(&self, id: Uuid, until: Option<DateTime<Utc>>) -> Result<()> {
        self.one(
            id,
            "UPDATE conversations SET go_on_until = $2 WHERE id = $1 RETURNING id",
            &[&id, &until],
        )
        .await
        .map(|_| ())
    }

    async fn set_reseed(&self, id: Uuid, owed: bool) -> Result<()> {
        self.one(
            id,
            "UPDATE conversations SET reseed = $2 WHERE id = $1 RETURNING id",
            &[&id, &owed],
        )
        .await
        .map(|_| ())
    }

    async fn mark_imported(&self, id: Uuid) -> Result<bool> {
        Ok(self
            .one(
                id,
                "WITH marked AS (UPDATE conversations SET imported_at = now() \
                     WHERE id = $1 AND imported_at IS NULL RETURNING id) \
                 SELECT EXISTS (SELECT 1 FROM marked) FROM conversations WHERE id = $1",
                &[&id],
            )
            .await?
            .try_get(0)?)
    }

    async fn switch_on(&self, main: &Conversation) -> Result<Option<Vec<Uuid>>> {
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await?;
        if main.handed_back_since(&main_locked(&tx, main).await?) {
            return Ok(None);
        }
        let lifted = tx
            .query(
                "UPDATE conversations SET paused_why = NULL, paused_at = NULL, \
                     paused_until = NULL \
                 WHERE id IN (SELECT id FROM conversations \
                     WHERE (id = $1 OR (parent = $1 AND channel_state <> 'archived')) \
                       AND paused_why = $2 ORDER BY id FOR NO KEY UPDATE) \
                 RETURNING id",
                &[&main.id, &PauseWhy::Config.as_str()],
            )
            .await?
            .iter()
            .map(|row| Ok(row.try_get(0)?))
            .collect::<Result<Vec<Uuid>>>()?;
        tx.commit().await?;
        Ok(Some(lifted))
    }

    async fn switch_off(&self, main: &Conversation, aside: Option<&str>) -> Result<()> {
        const OFF: PauseWhy = PauseWhy::Config;
        let pauses =
            |c: &Conversation| OFF.over(c.pause.as_ref().map(|p| p.why)) == Pausing::Paused;
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await?;
        let now = main_locked(&tx, main).await?;
        if now.imported_at.is_some() || pauses(&now) {
            pause_in(&tx, main.id, OFF, None).await?;
            tx.execute(
                "UPDATE conversations SET imported_at = NULL WHERE id = $1",
                &[&main.id],
            )
            .await?;
        }
        let children = tx
            .query(
                "SELECT * FROM conversations \
                 WHERE parent = $1 AND channel_state <> 'archived' \
                 ORDER BY id FOR NO KEY UPDATE",
                &[&main.id],
            )
            .await?;
        for row in &children {
            let child = conversation_of(row)?;
            if pauses(&child) {
                pause_in(&tx, child.id, OFF, None).await?;
            }
        }
        if let Some(scope) = aside.filter(|_| now.key == main.key) {
            rescoped_in(&tx, main.id, scope).await?;
        }
        tx.commit().await?;
        Ok(())
    }

    #[cfg(test)]
    async fn owe_import(&self, id: Uuid) -> Result<()> {
        self.one(
            id,
            "UPDATE conversations SET imported_at = NULL WHERE id = $1 RETURNING id",
            &[&id],
        )
        .await
        .map(|_| ())
    }

    #[cfg(test)]
    async fn rescope(&self, id: Uuid, scope: &str) -> Result<()> {
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await?;
        rescoped_in(&tx, id, scope).await?;
        tx.commit().await?;
        Ok(())
    }

    async fn failed(&self, id: Uuid, error: &str) -> Result<i32> {
        Ok(self
            .one(
                id,
                "UPDATE conversations SET failures = failures + 1, last_failure = $2 \
                 WHERE id = $1 RETURNING failures",
                &[&id, &error],
            )
            .await?
            .try_get(0)?)
    }

    async fn succeeded(&self, id: Uuid) -> Result<i32> {
        Ok(self
            .one(
                id,
                "UPDATE conversations c SET failures = 0, last_failure = NULL \
                 FROM (SELECT id, failures FROM conversations WHERE id = $1 FOR NO KEY UPDATE) old \
                 WHERE c.id = old.id RETURNING old.failures",
                &[&id],
            )
            .await?
            .try_get(0)?)
    }

    async fn stop_person(&self, person: &str, stopped: bool) -> Result<Vec<Conversation>> {
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await?;
        stops_locked(&tx, person).await?;
        let stop = match stopped {
            true => "INSERT INTO stops (person) VALUES ($1) ON CONFLICT DO NOTHING",
            false => "DELETE FROM stops WHERE person = $1",
        };
        tx.execute(stop, &[&person]).await?;
        let changed = stop_kept(&tx, person).await?;
        tx.commit().await?;
        Ok(changed)
    }

    async fn person_stopped(&self, person: &str) -> Result<Option<DateTime<Utc>>> {
        self.first(
            "SELECT at FROM stops WHERE person = $1",
            &[&person],
            |row| Ok(row.try_get(0)?),
        )
        .await
    }

    async fn people(&self) -> Result<Vec<(String, u64)>> {
        self.many(
            "SELECT person, COUNT(*) FROM conversations WHERE parent IS NULL \
             GROUP BY person ORDER BY person COLLATE \"C\"",
            &[],
            |row| Ok((row.try_get(0)?, u64::try_from(row.try_get::<_, i64>(1)?)?)),
        )
        .await
    }

    async fn forget_person(&self, person: &str) -> Result<u64> {
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await?;
        stops_locked(&tx, person).await?;
        tx.execute("DELETE FROM stops WHERE person = $1", &[&person])
            .await?;
        let removed = tx
            .execute("DELETE FROM conversations WHERE person = $1", &[&person])
            .await?;
        tx.commit().await?;
        Ok(removed)
    }

    async fn reassign_person(&self, from: &str, to: &str, tag: &str) -> Result<u64> {
        if from == to {
            return Ok(0);
        }
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await?;
        let mut people = [from, to];
        people.sort_unstable();
        for person in people {
            stops_locked(&tx, person).await?;
        }
        tx.execute(
            "UPDATE conversations a \
             SET scope = m.scope || $3 || substr(a.scope, length(m.scope) + 1) \
             FROM conversations m \
             WHERE a.person = $1 AND m.id = COALESCE(a.parent, a.id) \
               AND EXISTS (SELECT 1 FROM conversations b \
                 WHERE b.person = $2 AND b.agent = m.agent AND b.scope = m.scope)",
            &[&from, &to, &reassigned_channel("", tag)],
        )
        .await?;
        let moved = tx
            .execute(
                "UPDATE conversations SET person = $2 WHERE person = $1",
                &[&from, &to],
            )
            .await?;
        tx.execute("DELETE FROM stops WHERE person = $1", &[&from])
            .await?;
        stop_kept(&tx, to).await?;
        tx.commit().await?;
        Ok(moved)
    }

    async fn record(&self, notice: &NewNotice) -> Result<Option<i64>> {
        record_in(&**self.pool.get().await?, notice).await
    }

    async fn record_unless(
        &self,
        notice: &NewNotice,
        prefix: &str,
        same: &SameEvent<'_>,
    ) -> Result<Option<i64>> {
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await?;
        tx.execute(
            "SELECT pg_advisory_xact_lock(hashtextextended('boss.inbox:' || $1::uuid::text, 0))",
            &[&notice.conversation],
        )
        .await?;
        // Read once the lock is held, so what another replica recorded under
        // it is seen.
        let kept = tx
            .query(
                "SELECT dedupe FROM inbox WHERE conversation = $1 AND starts_with(dedupe, $2)",
                &[&notice.conversation, &prefix],
            )
            .await?;
        for row in &kept {
            if same(row.try_get("dedupe")?) {
                return Ok(None);
            }
        }
        let seq = record_in(&*tx, notice).await?;
        tx.commit().await?;
        Ok(seq)
    }

    async fn noticed(&self, conversation: Uuid, dedupe: &str) -> Result<Option<Notice>> {
        self.first(
            "SELECT * FROM inbox WHERE conversation = $1 AND dedupe = $2",
            &[&conversation, &dedupe],
            notice_of,
        )
        .await
    }

    async fn words_known(&self, agent: &str, person: &str, id: &str) -> Result<Vec<Notice>> {
        self.many(
            &format!(
                "SELECT * FROM inbox WHERE \
                 (dedupe = $3 OR right(dedupe, length($3) + 1) = ':' || $3) AND {PERSONS_WORDS} \
                 AND conversation IN (SELECT id FROM conversations \
                     WHERE agent = $1 AND person = $2) \
                 ORDER BY seq"
            ),
            &[&agent, &person, &id],
            notice_of,
        )
        .await
    }

    async fn noticed_beside(&self, main: Uuid, dedupe: &str) -> Result<Option<Uuid>> {
        self.first(
            "SELECT conversation FROM inbox \
             WHERE conversation IN (SELECT id FROM conversations WHERE parent = $1) \
             AND dedupe = $2 ORDER BY seq LIMIT 1",
            &[&main, &dedupe],
            |row| Ok(row.try_get(0)?),
        )
        .await
    }

    async fn record_open(&self, notice: &NewNotice) -> Result<Option<bool>> {
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await?;
        words_locked(&tx, std::slice::from_ref(notice)).await?;
        let open = tx
            .query_opt(
                "SELECT 1 FROM conversations c \
                 WHERE c.id = $1 AND role = $2 AND c.channel_state = 'open' \
                   AND NOT EXISTS (SELECT 1 FROM inbox i \
                       JOIN conversations o ON o.id = i.conversation \
                       WHERE o.parent = c.parent AND o.id <> c.id AND i.dedupe = $3) \
                 FOR SHARE OF c",
                &[&notice.conversation, &HELPER_ROLE, &notice.dedupe],
            )
            .await?;
        if open.is_none() {
            return Ok(None);
        }
        let seq = record_in(&*tx, notice).await?;
        tx.commit().await?;
        Ok(Some(seq.is_some()))
    }

    async fn pending_of(
        &self,
        conversation: Uuid,
        kinds: Option<&[NoticeKind]>,
        limit: usize,
    ) -> Result<Vec<Notice>> {
        let kinds = kinds.map_or_else(
            || NoticeKind::TEXTS.to_vec(),
            |kinds| kinds.iter().map(|kind| kind.as_str()).collect(),
        );
        self.many(
            "SELECT * FROM inbox WHERE conversation = $1 AND state = 'pending' \
             AND note IS DISTINCT FROM 'left' AND kind = ANY($3) ORDER BY seq LIMIT $2",
            &[&conversation, &self::limit(limit), &kinds],
            notice_of,
        )
        .await
    }

    async fn pending_heard(
        &self,
        conversation: Uuid,
        heard: crate::boss::inbox::Heard,
        limit: usize,
    ) -> Result<Vec<Notice>> {
        self.many(
            "SELECT * FROM inbox WHERE conversation = $1 AND state = 'pending' \
             AND note IS DISTINCT FROM 'left' AND (kind = ANY($3) OR (kind = 'channel' AND starts_with(dedupe, 'channel:') \
                 AND split_part(dedupe, ':', 3) = ANY($4))) \
             ORDER BY seq LIMIT $2",
            &[
                &conversation,
                &self::limit(limit),
                &heard.kinds(),
                &heard.events(),
            ],
            notice_of,
        )
        .await
    }

    async fn hand_to_watch(&self, main: Uuid, watch: Uuid) -> Result<u64> {
        if !self.watch_lane_pending(main).await? {
            return Ok(0);
        }
        match self.handed_to_watch(main, watch).await {
            Err(e) if unique_violation(&e) => self.handed_to_watch(main, watch).await,
            handed => handed,
        }
    }

    async fn give(&self, conversation: Uuid, seqs: &[i64], turn: &str) -> Result<Vec<i64>> {
        let mut given = self
            .many(
                "UPDATE inbox SET state = 'given', given_turn = $3, given_at = now(), \
                 gives = gives + 1 \
                 WHERE seq IN (SELECT seq FROM inbox WHERE conversation = $1 \
                     AND seq = ANY($2) AND state = 'pending' \
                     AND note IS DISTINCT FROM 'left' ORDER BY seq FOR NO KEY UPDATE) \
                 RETURNING seq",
                &[&conversation, &seqs, &turn],
                |row| Ok(row.try_get(0)?),
            )
            .await?;
        given.sort_unstable();
        Ok(given)
    }

    async fn given(&self, conversation: Uuid, turn: &str) -> Result<Vec<Notice>> {
        self.many(
            "SELECT * FROM inbox WHERE conversation = $1 \
             AND (given_turn = $2 OR starts_with(given_turn, $2 || ':')) ORDER BY seq",
            &[&conversation, &turn],
            notice_of,
        )
        .await
    }

    async fn take_back(&self, conversation: Uuid, dedupe: &str, note: &str) -> Result<bool> {
        let taken = self
            .changed(
                "UPDATE inbox SET state = 'done', done_at = now(), note = $3 \
                 WHERE conversation = $1 AND dedupe = $2 AND state = 'pending'",
                &[&conversation, &dedupe, &note],
            )
            .await?;
        Ok(taken == 1)
    }

    async fn phones_in(&self, conversation: Uuid) -> Result<Vec<Uuid>> {
        self.many(
            "SELECT DISTINCT phone FROM inbox \
             WHERE conversation = $1 AND phone IS NOT NULL AND given_turn IN \
             (SELECT given_turn FROM inbox WHERE conversation = $1 AND state = 'given')",
            &[&conversation],
            |row| Ok(row.try_get(0)?),
        )
        .await
    }

    async fn settle(&self, conversation: Uuid, turn: &str) -> Result<u64> {
        self.changed(
            "UPDATE inbox SET state = 'done', done_at = now() \
             WHERE seq IN (SELECT seq FROM inbox WHERE conversation = $1 \
                 AND state = 'given' AND given_turn = $2 ORDER BY seq FOR NO KEY UPDATE)",
            &[&conversation, &turn],
        )
        .await
    }

    async fn regive(&self, conversation: Uuid, from: &str, to: &str) -> Result<u64> {
        let words: Vec<bool> = self
            .many(
                "UPDATE inbox SET given_turn = $3, \
                 state = CASE kind WHEN 'person' THEN 'given' ELSE state END, \
                 done_at = CASE kind WHEN 'person' THEN NULL ELSE done_at END \
                 WHERE seq IN (SELECT seq FROM inbox WHERE conversation = $1 \
                     AND state = 'done' AND (given_turn = $2 OR starts_with(given_turn, $2 || ':')) \
                     ORDER BY seq FOR NO KEY UPDATE) \
                 RETURNING kind = 'person'",
                &[&conversation, &from, &to],
                |row| Ok(row.try_get(0)?),
            )
            .await?;
        Ok(u64::try_from(words.into_iter().filter(|w| *w).count())?)
    }

    async fn release(&self, conversation: Uuid, turn: Option<&str>) -> Result<u64> {
        self.changed(
            "UPDATE inbox SET state = 'pending', given_turn = NULL, given_at = NULL, \
             done_at = NULL \
             WHERE seq IN (SELECT seq FROM inbox WHERE conversation = $1 \
                 AND (state = 'given' OR right(given_turn, length($3::text)) = $3::text) \
                 AND given_turn IN (SELECT given_turn FROM inbox \
                     WHERE conversation = $1 AND state = 'given' AND ($2::text IS NULL OR given_turn = $2)) \
                 ORDER BY seq FOR NO KEY UPDATE)",
            &[&conversation, &turn, &crate::boss::newer_word::ANSWERING],
        )
        .await
    }

    async fn withdraw(&self, conversation: Uuid, turn: &str) -> Result<u64> {
        self.changed(
            "UPDATE inbox SET state = 'pending', given_turn = NULL, given_at = NULL, \
             gives = GREATEST(gives - 1, 0) \
             WHERE seq IN (SELECT seq FROM inbox WHERE conversation = $1 \
                 AND state = 'given' AND given_turn = $2 ORDER BY seq FOR NO KEY UPDATE)",
            &[&conversation, &turn],
        )
        .await
    }

    async fn person_words(&self, conversation: Uuid, since: DateTime<Utc>) -> Result<Vec<Notice>> {
        self.many(
            "SELECT * FROM inbox WHERE conversation = $1 \
             AND kind IN ('person', 'person_elsewhere') \
             AND ((state = 'pending' AND note IS DISTINCT FROM 'left') OR given_at > $2) \
             ORDER BY seq",
            &[&conversation, &since],
            notice_of,
        )
        .await
    }

    async fn heard(&self, conversation: Uuid, turn: &str) -> Result<bool> {
        Ok(self
            .pool
            .get()
            .await?
            .query_one(
                "SELECT COALESCE(bool_and(w.kind = 'person' AND (w.gives <= 1 OR NOT EXISTS \
                 (SELECT 1 FROM inbox n WHERE n.conversation = $1 AND n.kind <> 'person' \
                 AND ((n.state = 'pending' AND n.gives > 0) \
                 OR (n.gives > 1 AND n.given_at >= w.recorded_at) \
                 OR (n.gives > 0 AND n.given_at IS NULL AND n.done_at >= w.recorded_at))))), false) \
                 FROM inbox w WHERE w.conversation = $1 \
                 AND (w.given_turn = $2 OR starts_with(w.given_turn, $2 || ':'))",
                &[&conversation, &turn],
            )
            .await?
            .try_get(0)?)
    }

    async fn waiting(&self, age: Duration) -> Result<Vec<Conversation>> {
        self.many(
            "SELECT * FROM conversations c WHERE c.paused_why IS NULL AND EXISTS (SELECT 1 \
                 FROM inbox i WHERE i.conversation = c.id \
                 AND CASE i.state WHEN 'pending' THEN i.recorded_at WHEN 'given' THEN i.given_at END \
                     < now() - make_interval(secs => $1::double precision) \
                 AND NOT (i.state = 'pending' AND (i.note IS NOT DISTINCT FROM 'left' \
                     OR (i.kind = 'channel' AND i.dedupe LIKE ANY($2))))) \
             ORDER BY c.created_at, c.id",
            &[&age.as_secs_f64(), &crate::boss::channels::unwoken()],
            conversation_of,
        )
        .await
    }

    async fn open_asks(&self, conversation: Uuid, limit: usize) -> Result<Vec<Notice>> {
        self.many(
            "SELECT * FROM inbox WHERE conversation = $1 AND kind = 'asked' \
             AND waited_at IS NULL ORDER BY seq LIMIT $2",
            &[&conversation, &self::limit(limit)],
            notice_of,
        )
        .await
    }

    async fn unfinished_asks(&self, conversation: Uuid) -> Result<Vec<Notice>> {
        self.many(
            "SELECT * FROM inbox WHERE conversation = $1 AND kind = 'asked' \
             AND (waited_at IS NULL OR state <> 'done') ORDER BY seq",
            &[&conversation],
            notice_of,
        )
        .await
    }

    async fn claim_ask(
        &self,
        conversation: Uuid,
        seq: i64,
        lapsed_before: DateTime<Utc>,
    ) -> Result<bool> {
        Ok(self
            .changed(
                "UPDATE inbox SET wait_claimed_at = now() \
                 WHERE conversation = $1 AND seq = $2 AND kind = 'asked' \
                 AND waited_at IS NULL \
                 AND (wait_claimed_at IS NULL OR wait_claimed_at < $3)",
                &[&conversation, &seq, &lapsed_before],
            )
            .await?
            == 1)
    }

    async fn mark_waited(&self, conversation: Uuid, seq: i64) -> Result<bool> {
        Ok(self
            .changed(
                "UPDATE inbox SET waited_at = now() \
                 WHERE conversation = $1 AND seq = $2 AND kind = 'asked' \
                 AND waited_at IS NULL",
                &[&conversation, &seq],
            )
            .await?
            == 1)
    }

    async fn tally(&self, conversation: Uuid) -> Result<Tally> {
        let row = self
            .pool
            .get()
            .await?
            .query_one(
                "SELECT \
                 (SELECT count(*) FROM inbox WHERE conversation = $1 AND state = 'pending' \
                     AND note IS DISTINCT FROM 'left' \
                     AND NOT (kind = 'channel' AND dedupe LIKE ANY($2))), \
                 (SELECT count(*) FROM inbox WHERE conversation = $1 AND state = 'given'), \
                 (SELECT count(*) FROM work_items WHERE conversation = $1 \
                     AND state NOT IN ('done', 'dropped')), \
                 (SELECT count(*) FROM watches WHERE conversation = $1 AND ended_at IS NULL)",
                &[&conversation, &crate::boss::channels::unwoken()],
            )
            .await?;
        let n = |i: usize| -> Result<u64> { Ok(u64::try_from(row.try_get::<_, i64>(i)?)?) };
        Ok(Tally {
            pending: n(0)?,
            given: n(1)?,
            open_work: n(2)?,
            open_watches: n(3)?,
        })
    }

    async fn hand_back(&self, conversation: Uuid, note: &str) -> Result<u64> {
        self.changed(
            "UPDATE inbox SET state = 'done', done_at = now(), note = $2 \
             WHERE seq IN (SELECT seq FROM inbox WHERE conversation = $1 \
                 AND state <> 'done' ORDER BY seq FOR NO KEY UPDATE)",
            &[&conversation, &note],
        )
        .await
    }

    async fn leave(&self, conversation: Uuid, note: &str) -> Result<()> {
        self.changed(
            &format!(
                "UPDATE inbox SET note = CASE WHEN {PERSONS_WORDS} THEN 'left' ELSE $2 END, \
                 state = CASE WHEN {PERSONS_WORDS} THEN state ELSE 'done' END, \
                 done_at = CASE WHEN {PERSONS_WORDS} THEN done_at ELSE now() END \
                 WHERE seq IN (SELECT seq FROM inbox WHERE conversation = $1 \
                     AND state <> 'done' AND note IS DISTINCT FROM 'left' \
                     ORDER BY seq FOR NO KEY UPDATE)"
            ),
            &[&conversation, &note],
        )
        .await
        .map(drop)
    }

    async fn mark_left(&self, seq: i64) -> Result<bool> {
        Ok(self
            .changed(
                "UPDATE inbox SET note = 'left' \
                 WHERE seq = $1 AND state = 'pending' AND gives = 0",
                &[&seq],
            )
            .await?
            == 1)
    }

    async fn words_left(&self, main: Uuid) -> Result<Vec<Notice>> {
        self.many(
            "SELECT * FROM inbox WHERE state <> 'done' AND note = 'left' \
             AND conversation IN (SELECT id FROM conversations WHERE id = $1 OR parent = $1) \
             ORDER BY seq",
            &[&main],
            notice_of,
        )
        .await
    }

    async fn close_words(&self, seq: i64, note: &str) -> Result<bool> {
        Ok(self
            .changed(
                "UPDATE inbox SET state = 'done', done_at = now(), note = $2, given_turn = NULL \
                 WHERE seq = $1 AND state <> 'done'",
                &[&seq, &note],
            )
            .await?
            == 1)
    }

    async fn close_unheard(&self, main: Uuid, seqs: &[i64], note: &str) -> Result<()> {
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await?;
        hands_locked(&tx, main).await?;
        let closed = tx
            .query(
                "UPDATE inbox SET state = 'done', done_at = now(), note = $2, given_turn = NULL \
                 WHERE seq IN (SELECT seq FROM inbox WHERE seq = ANY($1) AND state <> 'done' \
                     ORDER BY seq FOR NO KEY UPDATE) \
                 RETURNING *",
                &[&seqs, &note],
            )
            .await?
            .iter()
            .map(notice_of)
            .collect::<Result<Vec<_>>>()?;
        // First, so one a round is adding is there for the update.
        for n in closed.iter().filter(|n| n.gives == 0) {
            let at = n.done_at.unwrap_or(n.recorded_at);
            if let Some(ask) = asks::dropped(main, &n.notice, note, at) {
                ask_in(&tx, &ask).await?;
            }
        }
        let unheard: Vec<asks::AskOfWords> = closed
            .iter()
            .filter(|n| n.gives == 0)
            .filter_map(|n| asks::ask_of_words(&n.notice))
            .collect();
        let ids: Vec<Uuid> = unheard.iter().map(|of| of.id).collect();
        tx.query(ITEMS_LOCKED, &[&ids]).await?;
        for of in unheard {
            // As `AskOfWords::untouched` says.
            tx.execute(
                "UPDATE work_items w SET state = 'dropped', evidence = $2, carry_at = NULL, \
                     updated_at = now() \
                 WHERE w.id = $1 AND w.state = 'open' AND w.holder = 'boss' \
                   AND w.replied_at IS NULL AND w.carries = 0 \
                   AND w.work_sessions = '[]'::jsonb \
                   AND (w.held_by IS NULL OR w.held_by = $3) \
                   AND NOT EXISTS (SELECT 1 FROM work_items u \
                       WHERE u.conversation = w.conversation AND u.parent = w.id)",
                &[&of.id, &note, &of.waits_for],
            )
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    async fn prune(&self, before: DateTime<Utc>) -> Result<u64> {
        let mut removed = 0;
        for sql in [
            "DELETE FROM inbox WHERE seq IN (SELECT seq FROM inbox \
                 WHERE state = 'done' AND done_at < $1 ORDER BY done_at LIMIT $2)",
            "DELETE FROM watches WHERE id IN (SELECT id FROM watches \
                 WHERE ended_at < $1 ORDER BY ended_at LIMIT $2)",
            "DELETE FROM held WHERE id IN (SELECT held.id FROM held \
                 JOIN roundups ON roundups.id = held.roundup \
                 WHERE roundups.state = 'told' AND roundups.due_at < $1 LIMIT $2)",
            "DELETE FROM roundups WHERE id IN (SELECT id FROM roundups \
                 WHERE state IN ('told', 'skipped') AND due_at < $1 ORDER BY due_at LIMIT $2)",
            "DELETE FROM held WHERE id IN (SELECT id FROM held \
                 WHERE settled_at < $1 ORDER BY settled_at LIMIT $2)",
            "DELETE FROM turn_digests WHERE id IN (SELECT id FROM turn_digests \
                 WHERE recorded_at < $1 AND state IN ('ready', 'plain') \
                 ORDER BY recorded_at LIMIT $2)",
            "DELETE FROM asks_checked WHERE matter IN (SELECT matter FROM asks_checked \
                 WHERE checked_at < $1 ORDER BY checked_at LIMIT $2)",
            "DELETE FROM charges WHERE session IN (SELECT c.session FROM charges c \
                 WHERE c.since < $1 AND NOT EXISTS (SELECT 1 FROM work_items w \
                     WHERE w.conversation = c.root AND w.holder = 'session:' || c.session \
                       AND w.state NOT IN ('done', 'dropped')) \
                   AND NOT EXISTS (SELECT 1 FROM sessions_seen s \
                     WHERE s.session::text = c.session AND s.holds_until >= now()) \
                 ORDER BY c.since LIMIT $2)",
        ] {
            loop {
                let batch = self.changed(sql, &[&before, &PRUNE_BATCH]).await?;
                removed += batch;
                if batch < PRUNE_BATCH as u64 {
                    break;
                }
            }
        }
        // The person's words, and nobody's to give in all that time.
        let lost: Vec<Uuid> = self
            .many(
                "DELETE FROM slack_line WHERE taken_in_at < $1 RETURNING conversation",
                &[&before],
                |row| Ok(row.try_get(0)?),
            )
            .await?;
        for conversation in &lost {
            tracing::error!(%conversation, "something the person did in a boss's Slack thread was dropped: its boss was never back to be given it");
        }
        Ok(removed + lost.len() as u64)
    }

    async fn record_digest(&self, digest: &NewDigest) -> Result<bool> {
        digest_in(&**self.pool.get().await?, digest).await
    }

    async fn digests(&self, ids: &[Uuid]) -> Result<Vec<TurnDigest>> {
        self.many(
            "SELECT * FROM turn_digests WHERE id = ANY($1)",
            &[&ids],
            digest_of,
        )
        .await
    }

    async fn digests_of(&self, session: Uuid, limit: usize) -> Result<Vec<TurnDigest>> {
        self.many(
            "SELECT * FROM turn_digests WHERE session = $1 ORDER BY ended_at DESC LIMIT $2",
            &[&session, &self::limit(limit)],
            digest_of,
        )
        .await
    }

    async fn latest_digests(&self, sessions: &[Uuid]) -> Result<Vec<TurnDigest>> {
        self.many(
            "SELECT DISTINCT ON (session) * FROM turn_digests WHERE session = ANY($1) \
             ORDER BY session, ended_at DESC",
            &[&sessions],
            digest_of,
        )
        .await
    }

    async fn heard_digests(
        &self,
        conversation: Uuid,
        since: DateTime<Utc>,
    ) -> Result<Vec<TurnDigest>> {
        self.many(
            "SELECT DISTINCT ON (d.session) d.* FROM turn_digests d \
             JOIN inbox i ON i.digest = d.id \
             WHERE i.conversation = $1 AND i.recorded_at > $2 AND d.ended_at > $2 \
             ORDER BY d.session, d.ended_at DESC",
            &[&conversation, &since],
            digest_of,
        )
        .await
    }

    async fn claim_digests(&self, limit: usize, stale: Duration) -> Result<Vec<TurnDigest>> {
        self.many(
            "UPDATE turn_digests SET state = 'digesting', claimed_at = clock_timestamp(), \
                 attempts = attempts + 1 \
             WHERE id IN (SELECT id FROM turn_digests \
                 WHERE state = 'pending' OR (state = 'digesting' \
                     AND claimed_at < now() - make_interval(secs => $2::double precision)) \
                 ORDER BY recorded_at LIMIT $1 FOR UPDATE SKIP LOCKED) \
             RETURNING *",
            &[&self::limit(limit), &stale.as_secs_f64()],
            digest_of,
        )
        .await
    }

    async fn finish_digest(
        &self,
        id: Uuid,
        claimed_at: DateTime<Utc>,
        card: Option<&Digest>,
    ) -> Result<Option<DigestState>> {
        let card = card.map(serde_json::to_value).transpose()?;
        self.first(
            "UPDATE turn_digests SET digest = $3, claimed_at = NULL, \
                 state = CASE WHEN $3::jsonb IS NOT NULL THEN 'ready' \
                     WHEN attempts >= $4 THEN 'plain' ELSE 'pending' END \
             WHERE id = $1 AND state = 'digesting' AND claimed_at = $2 RETURNING state",
            &[&id, &claimed_at, &card, &DIGEST_ATTEMPTS],
            |row| DigestState::parse(row.try_get(0)?),
        )
        .await
    }

    async fn digest_notices(&self, id: Uuid) -> Result<Vec<Notice>> {
        self.many(
            "SELECT * FROM inbox WHERE digest = $1 ORDER BY seq",
            &[&id],
            notice_of,
        )
        .await
    }

    async fn seen_running(&self, sessions: &[Uuid], holder: &str, holds: Duration) -> Result<()> {
        let holds = holds.as_secs_f64();
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await?;
        tx.execute(
            "DELETE FROM sessions_seen \
             WHERE holds_until < now() OR (holder = $2 AND session <> ALL($1::uuid[]))",
            &[&sessions, &holder],
        )
        .await?;
        tx.execute(
            "INSERT INTO sessions_seen (session, holder, holds_until) \
             SELECT unnest($1::uuid[]), $2, now() + make_interval(secs => $3::double precision) \
             ON CONFLICT (session, holder) DO UPDATE SET holds_until = EXCLUDED.holds_until",
            &[&sessions, &holder, &holds],
        )
        .await?;
        Ok(tx.commit().await?)
    }

    async fn running(&self) -> Result<HashSet<Uuid>> {
        Ok(self
            .many(
                "SELECT DISTINCT session FROM sessions_seen WHERE holds_until >= now()",
                &[],
                |row| Ok(row.try_get::<_, Uuid>(0)?),
            )
            .await?
            .into_iter()
            .collect())
    }

    async fn open_watch(&self, watch: &Watch, max_open: usize) -> Result<Opened> {
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await?;
        tx.query_opt(
            "SELECT id FROM conversations WHERE id = $1 FOR NO KEY UPDATE",
            &[&watch.conversation],
        )
        .await?
        .ok_or_else(|| missing(watch.conversation))?;
        if let Some(there) = tx
            .query_opt("SELECT * FROM watches WHERE id = $1", &[&watch.id])
            .await?
        {
            return owned_by(watch_of(&there)?, watch.conversation, |w| w.conversation)
                .map(Opened::Exists);
        }
        let open = tx
            .query(
                "SELECT * FROM watches WHERE conversation = $1 AND ended_at IS NULL \
                 ORDER BY created_at, id",
                &[&watch.conversation],
            )
            .await?
            .iter()
            .map(watch_of)
            .collect::<Result<Vec<_>>>()?;
        if let Some(same) = open.iter().find(|o| o.same_wait(watch)) {
            return Ok(Opened::Exists(same.clone()));
        }
        if open.len() >= max_open {
            return Ok(Opened::Full(open));
        }
        let row = tx
            .query_one(
                "INSERT INTO watches (id, conversation, kind, repo, number, run_id, branch, \
                     until_merged, note, session, item, created_at, due_at, expires_at, \
                     next_poll_at, polled_at, failures, ended_at, outcome) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, \
                     $16, $17, $18, $19) RETURNING *",
                &[
                    &watch.id,
                    &watch.conversation,
                    &watch.kind.as_str(),
                    &watch.repo,
                    &watch.number,
                    &watch.run_id,
                    &watch.branch,
                    &watch.until_merged,
                    &watch.note,
                    &watch.session,
                    &watch.item,
                    &watch.created_at,
                    &watch.due_at,
                    &watch.expires_at,
                    &watch.next_poll_at,
                    &watch.polled_at,
                    &watch.failures,
                    &watch.ended_at,
                    &watch.outcome,
                ],
            )
            .await?;
        tx.commit().await?;
        Ok(Opened::New(watch_of(&row)?))
    }

    async fn watches(&self, conversation: Uuid) -> Result<Vec<Watch>> {
        self.many(
            "SELECT * FROM watches WHERE conversation = $1 AND ended_at IS NULL \
             ORDER BY created_at, id",
            &[&conversation],
            watch_of,
        )
        .await
    }

    async fn take_due_watches(&self, lease: Duration, limit: usize) -> Result<Vec<Watch>> {
        let mut taken = self
            .many(
                "UPDATE watches w \
                 SET next_poll_at = now() + make_interval(secs => $1::double precision) \
                 FROM (SELECT id FROM watches WHERE ended_at IS NULL AND next_poll_at <= now() \
                       ORDER BY next_poll_at LIMIT $2 FOR UPDATE SKIP LOCKED) due \
                 WHERE w.id = due.id RETURNING w.*",
                &[&lease.as_secs_f64(), &self::limit(limit)],
                watch_of,
            )
            .await?;
        taken.sort_by_key(|w| (w.created_at, w.id));
        Ok(taken)
    }

    async fn polled(&self, id: Uuid, failures: i32, after: Duration) -> Result<()> {
        self.changed(
            "UPDATE watches SET polled_at = now(), failures = $2, \
                 next_poll_at = now() + make_interval(secs => $3::double precision) \
             WHERE id = $1 AND ended_at IS NULL",
            &[&id, &failures, &after.as_secs_f64()],
        )
        .await
        .map(|_| ())
    }

    async fn end_watch(
        &self,
        id: Uuid,
        outcome: &str,
        well: bool,
        notice: &NewNotice,
    ) -> Result<Option<i64>> {
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await?;
        let Some(ended) = tx
            .query_opt(
                "UPDATE watches SET ended_at = now(), outcome = $2 \
                 WHERE id = $1 AND ended_at IS NULL RETURNING conversation",
                &[&id, &outcome],
            )
            .await?
        else {
            return Ok(None);
        };
        if ended.try_get::<_, Uuid>(0)? != notice.conversation {
            return Err(eyre!("watch {id}'s notice is for another conversation"));
        }
        let seq = record_ended_in(&tx, notice, Some(well)).await?;
        tx.commit().await?;
        Ok(seq)
    }

    async fn cancel_watch(&self, conversation: Uuid, id: Uuid, outcome: &str) -> Result<bool> {
        self.changed(
            "UPDATE watches SET ended_at = now(), outcome = $3 \
             WHERE id = $1 AND conversation = $2 AND ended_at IS NULL",
            &[&id, &conversation, &outcome],
        )
        .await
        .map(|n| n > 0)
    }

    async fn add_item(&self, item: &WorkItem) -> Result<WorkItem> {
        let mut pooled = self.pool.get().await?;
        let client = pooled.transaction().await?;
        let item = &added_as(&client, item).await?;
        let added = client
            .query_opt(
                "INSERT INTO work_items (id, conversation, parent, position, kind, title, \
                     detail, state, holder, ticket, pr, watch, waits_on, due_at, due_told_at, \
                     evidence, source, created_at, updated_at, done_at, held_by, name) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, \
                     $16, $17, $18, $19, $20, CASE WHEN $3::uuid IS NULL THEN $21 ELSE \
                         (SELECT held_by FROM work_items WHERE id = $3 AND conversation = $2) \
                     END, $22) \
                 ON CONFLICT DO NOTHING RETURNING *",
                &[
                    &item.id,
                    &item.conversation,
                    &item.parent,
                    &item.position,
                    &item.kind.as_str(),
                    &item.title,
                    &item.detail,
                    &item.state.as_str(),
                    &item.holder.to_string(),
                    &item.ticket,
                    &item.pr,
                    &item.watch,
                    &item.waits_on,
                    &item.due_at,
                    &item.due_told_at,
                    &item.evidence,
                    &item.source,
                    &item.created_at,
                    &item.updated_at,
                    &item.done_at,
                    &item.held_by,
                    &item.name,
                ],
            )
            .await?;
        let row = match added {
            Some(row) => row,
            None => match client
                .query_opt("SELECT * FROM work_items WHERE id = $1", &[&item.id])
                .await?
            {
                Some(row) => row,
                None => {
                    client
                        .query_one(
                            "SELECT * FROM work_items WHERE conversation = $1 AND source = $2",
                            &[&item.conversation, &item.source],
                        )
                        .await?
                }
            },
        };
        client.commit().await?;
        owned_by(item_of(&row)?, item.conversation, |i| i.conversation)
    }

    async fn save_item(&self, item: &WorkItem) -> Result<Option<WorkItem>> {
        let client = self.pool.get().await?;
        saved_in(&**client, item).await
    }

    async fn save_taken(&self, item: &WorkItem) -> Result<Option<WorkItem>> {
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await?;
        // Before the item is locked, as every hand of the family locks it.
        hands_locked(&tx, item.conversation).await?;
        let Some(saved) = saved_in(&*tx, item).await? else {
            return Ok(None);
        };
        handed_in(&tx, item.id, Some(item.held_by), item.conversation).await?;
        tx.commit().await?;
        Ok(Some(WorkItem {
            held_by: None,
            ..saved
        }))
    }

    async fn name_item(
        &self,
        id: Uuid,
        conversation: Uuid,
        name: &str,
    ) -> Result<Option<WorkItem>> {
        self.first(
            "UPDATE work_items SET name = $3, updated_at = now() \
             WHERE id = $1 AND conversation = $2 RETURNING *",
            &[&id, &conversation, &name],
            item_of,
        )
        .await
    }

    async fn forget_unheld(&self, id: Uuid) -> Result<bool> {
        Ok(self
            .changed(
                "DELETE FROM work_items w WHERE w.id = $1 AND w.held_by IS NULL \
                   AND NOT EXISTS (SELECT 1 FROM work_items u \
                       WHERE u.conversation = w.conversation AND u.parent = w.id) \
                   AND NOT EXISTS (SELECT 1 FROM conversations c \
                       WHERE c.parent = w.conversation AND c.item = w.id)",
                &[&id],
            )
            .await?
            == 1)
    }

    async fn items(&self, conversation: Uuid, open_only: bool) -> Result<Vec<WorkItem>> {
        self.many(
            &format!(
                "SELECT * FROM work_items WHERE conversation = $1 AND (NOT $2 OR {OPEN_ITEM}) \
                 ORDER BY position, created_at, id"
            ),
            &[&conversation, &open_only],
            item_of,
        )
        .await
    }

    async fn item(&self, id: Uuid) -> Result<Option<WorkItem>> {
        self.first("SELECT * FROM work_items WHERE id = $1", &[&id], item_of)
            .await
    }

    async fn due_items(&self, limit: usize) -> Result<Vec<WorkItem>> {
        self.many(
            &format!(
                "SELECT * FROM work_items WHERE due_at IS NOT NULL AND {OPEN_ITEM} \
                 AND due_at <= now() AND (due_told_at IS NULL OR due_told_at < due_at) \
                 ORDER BY due_at, id LIMIT $1"
            ),
            &[&self::limit(limit)],
            item_of,
        )
        .await
    }

    async fn fire_due(
        &self,
        id: Uuid,
        due_at: DateTime<Utc>,
        notice: &NewNotice,
    ) -> Result<Option<i64>> {
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await?;
        let Some(told) = tx
            .query_opt(
                &format!(
                    "UPDATE work_items SET due_told_at = GREATEST(now(), due_at) \
                     WHERE id = $1 AND due_at = $2 AND {OPEN_ITEM} \
                       AND (due_told_at IS NULL OR due_told_at < due_at) \
                     RETURNING COALESCE(held_by, conversation)"
                ),
                &[&id, &due_at],
            )
            .await?
        else {
            return Ok(None);
        };
        if told.try_get::<_, Uuid>(0)? != notice.conversation {
            return Err(eyre!("work item {id}'s notice is for another conversation"));
        }
        let seq = record_in(&*tx, notice).await?;
        tx.commit().await?;
        Ok(seq)
    }

    async fn carry(&self, id: Uuid, was: Option<DateTime<Utc>>, at: DateTime<Utc>) -> Result<bool> {
        self.changed(
            &format!(
                "UPDATE work_items SET carry_at = $3 \
                 WHERE id = $1 AND carry_at IS NOT DISTINCT FROM $2::timestamptz AND {OPEN_ITEM}"
            ),
            &[&id, &was, &at],
        )
        .await
        .map(|n| n > 0)
    }

    async fn rewait(&self, was: &WorkItem, to: &WorkWait) -> Result<bool> {
        let to_work = serde_json::to_value(&to.work)?;
        self.changed(
            &format!(
                "UPDATE work_items SET waits_on = $8, due_at = $9, due_told_at = $10, \
                     carry_at = $11, work_sessions = $12, work_rev = work_rev + 1, \
                     updated_at = now() \
                 WHERE id = $1 AND state = $2 AND holder = $3 AND {OPEN_ITEM} \
                     AND watch IS NOT DISTINCT FROM $4 \
                     AND waits_on IS NOT DISTINCT FROM $5 AND due_at IS NOT DISTINCT FROM $6 \
                     AND due_told_at IS NOT DISTINCT FROM $7 \
                     AND carry_at IS NOT DISTINCT FROM $13 AND work_rev = $14"
            ),
            &[
                &was.id,
                &was.state.as_str(),
                &was.holder.to_string(),
                &was.watch,
                &was.waits_on,
                &was.due_at,
                &was.due_told_at,
                &to.waits_on,
                &to.due_at,
                &to.due_told_at,
                &to.carry_at,
                &to_work,
                &was.carry_at,
                &was.work_rev,
            ],
        )
        .await
        .map(|n| n > 0)
    }

    async fn close_item(&self, was: &WorkItem, evidence: &str, at: DateTime<Utc>) -> Result<bool> {
        self.changed(
            &format!(
                "UPDATE work_items SET state = $5, evidence = $6, done_at = $7, updated_at = now() \
                 WHERE id = $1 AND conversation = $2 AND held_by IS NOT DISTINCT FROM $3 \
                     AND {OPEN_ITEM} AND waits_on IS NOT DISTINCT FROM $4 AND work_rev = $8"
            ),
            &[
                &was.id,
                &was.conversation,
                &was.held_by,
                &was.waits_on,
                &ItemState::Done.as_str(),
                &evidence,
                &at,
                &was.work_rev,
            ],
        )
        .await
        .map(|n| n > 0)
    }

    async fn leave_to_person(
        &self,
        id: Uuid,
        carry_at: DateTime<Utc>,
        waits_on: &str,
    ) -> Result<bool> {
        self.changed(
            &format!(
                "UPDATE work_items SET state = $3, holder = $4, waits_on = $5, carries = 0, \
                     carry_at = NULL, updated_at = now() \
                 WHERE id = $1 AND carry_at = $2 AND holder = $6 AND {OPEN_ITEM}"
            ),
            &[
                &id,
                &carry_at,
                &ItemState::Waiting.as_str(),
                &Holder::Person.to_string(),
                &waits_on,
                &Holder::Boss.to_string(),
            ],
        )
        .await
        .map(|n| n > 0)
    }

    async fn replied(&self, ids: &[Uuid], at: DateTime<Utc>) -> Result<()> {
        self.changed(
            &format!(
                "UPDATE work_items SET replied_at = GREATEST(replied_at, $2) \
                 WHERE id IN ({ITEMS_LOCKED})"
            ),
            &[&ids, &at],
        )
        .await
        .map(drop)
    }

    async fn unreplied(&self, ids: &[Uuid]) -> Result<()> {
        self.changed(
            &format!("UPDATE work_items SET replied_at = NULL WHERE id IN ({ITEMS_LOCKED})"),
            &[&ids],
        )
        .await
        .map(drop)
    }

    async fn carried_items(&self, limit: usize) -> Result<Vec<WorkItem>> {
        self.many(
            "SELECT w.* FROM work_items w JOIN conversations c ON c.id = w.conversation \
             WHERE w.carry_at <= now() AND c.paused_why IS NULL \
             ORDER BY w.carry_at, w.id LIMIT $1",
            &[&self::limit(limit)],
            item_of,
        )
        .await
    }

    async fn fire_carry(
        &self,
        id: Uuid,
        carry_at: DateTime<Utc>,
        notice: Option<&NewNotice>,
    ) -> Result<Option<i64>> {
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await?;
        let Some(taken) = tx
            .query_opt(
                &format!(
                    "UPDATE work_items SET carry_at = NULL, \
                         carries = carries + CASE WHEN {OPEN_ITEM} THEN $3 ELSE 0 END, \
                         work_sessions = CASE WHEN $3 = 1 AND {OPEN_ITEM} THEN '[]'::jsonb \
                             ELSE work_sessions END, \
                         work_rev = work_rev + CASE WHEN {OPEN_ITEM} THEN $3 ELSE 0 END \
                     WHERE id = $1 AND carry_at = $2 \
                     RETURNING COALESCE(held_by, conversation), {OPEN_ITEM}"
                ),
                &[&id, &carry_at, &i32::from(notice.is_some())],
            )
            .await?
        else {
            return Ok(None);
        };
        let open: bool = taken.try_get(1)?;
        let notice = notice.filter(|_| open);
        let seq = match notice {
            Some(notice) if taken.try_get::<_, Uuid>(0)? != notice.conversation => {
                return Err(eyre!("work item {id}'s notice is for another conversation"))
            }
            Some(notice) => record_in(&*tx, notice).await?,
            None => None,
        };
        tx.commit().await?;
        Ok(seq)
    }

    async fn keep_transcript(&self, transcript: &Transcript) -> Result<bool> {
        Ok(self
            .changed(
                "INSERT INTO transcripts (conversation, engine, thread, body, sha256, size, turn) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7) \
                 ON CONFLICT (conversation, engine) DO UPDATE SET thread = EXCLUDED.thread, \
                     body = EXCLUDED.body, sha256 = EXCLUDED.sha256, size = EXCLUDED.size, \
                     turn = EXCLUDED.turn, kept_at = now() \
                 WHERE transcripts.turn <= EXCLUDED.turn",
                &[
                    &transcript.conversation,
                    &engine_name(transcript.engine),
                    &transcript.thread,
                    &transcript.body,
                    &transcript.sha256,
                    &transcript.size,
                    &transcript.turn,
                ],
            )
            .await?
            == 1)
    }

    async fn transcript(&self, conversation: Uuid, engine: CliKind) -> Result<Option<Transcript>> {
        self.first(
            "SELECT * FROM transcripts WHERE conversation = $1 AND engine = $2",
            &[&conversation, &engine_name(engine)],
            transcript_of,
        )
        .await
    }

    async fn update_settings(&self, conversation: Uuid) -> Result<Option<UpdateSettings>> {
        self.first(
            "SELECT * FROM update_settings WHERE conversation = $1",
            &[&conversation],
            update_settings_of,
        )
        .await
    }

    async fn set_update_settings(
        &self,
        conversation: Uuid,
        was: Option<&serde_json::Map<String, serde_json::Value>>,
        settings: &serde_json::Map<String, serde_json::Value>,
        by: SetBy,
    ) -> Result<Option<UpdateSettings>> {
        let settings = serde_json::Value::Object(settings.clone());
        let set = match was {
            None => {
                self.first(
                    "INSERT INTO update_settings (conversation, settings, updated_by) \
                     SELECT id, $2, $3 FROM conversations WHERE id = $1 \
                     ON CONFLICT (conversation) DO NOTHING RETURNING *",
                    &[&conversation, &settings, &by.as_str()],
                    update_settings_of,
                )
                .await?
            }
            Some(was) => {
                self.first(
                    "UPDATE update_settings SET settings = $2, updated_by = $3, updated_at = now() \
                     WHERE conversation = $1 AND settings = $4 RETURNING *",
                    &[
                        &conversation,
                        &settings,
                        &by.as_str(),
                        &serde_json::Value::Object(was.clone()),
                    ],
                    update_settings_of,
                )
                .await?
            }
        };
        match set {
            None if self.conversation(conversation).await?.is_none() => Err(missing(conversation)),
            set => Ok(set),
        }
    }

    async fn owed(
        &self,
        what: &str,
        after: Option<Uuid>,
        limit: usize,
    ) -> Result<Vec<Conversation>> {
        self.many(
            "SELECT c.* FROM conversations c JOIN owed o ON o.conversation = c.id \
             WHERE o.what = $1 AND ($2::uuid IS NULL OR c.id > $2) ORDER BY c.id LIMIT $3",
            &[&what, &after, &self::limit(limit)],
            conversation_of,
        )
        .await
    }

    async fn pay(&self, what: &str, notice: &NewNotice) -> Result<bool> {
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await?;
        let paid = tx
            .execute(
                "DELETE FROM owed WHERE conversation = $1 AND what = $2",
                &[&notice.conversation, &what],
            )
            .await?
            == 1;
        if paid {
            record_in(&*tx, notice).await?;
        }
        tx.commit().await?;
        Ok(paid)
    }

    async fn claim_owed(&self, conversation: Uuid, what: &str) -> Result<bool> {
        Ok(self
            .changed(
                "DELETE FROM owed WHERE conversation = $1 AND what = $2",
                &[&conversation, &what],
            )
            .await?
            == 1)
    }

    async fn owe_again(&self, conversation: Uuid, what: &str) -> Result<()> {
        self.changed(
            "INSERT INTO owed (conversation, what) VALUES ($1, $2) ON CONFLICT DO NOTHING",
            &[&conversation, &what],
        )
        .await
        .map(drop)
    }

    async fn check_ask(&self, matter: &str, within: Duration) -> Result<bool> {
        let within = within.as_secs_f64();
        let recent = self
            .changed(
                "UPDATE asks_checked SET checked_at = now() WHERE matter = $1 \
                 AND checked_at >= now() - make_interval(secs => $2::double precision)",
                &[&matter, &within],
            )
            .await?;
        if recent == 1 {
            return Ok(false);
        }
        Ok(self
            .changed(
                "INSERT INTO asks_checked (matter) VALUES ($1) \
                 ON CONFLICT (matter) DO UPDATE SET checked_at = now() \
                 WHERE asks_checked.checked_at < now() - make_interval(secs => $2::double precision)",
                &[&matter, &within],
            )
            .await?
            == 1)
    }

    async fn drop_update_settings(&self, conversation: Uuid) -> Result<bool> {
        Ok(self
            .changed(
                "DELETE FROM update_settings WHERE conversation = $1",
                &[&conversation],
            )
            .await?
            == 1)
    }

    async fn hold(&self, held: &Held) -> Result<bool> {
        let client = self.pool.get().await?;
        let kept = client
            .execute(
                "INSERT INTO held (id, conversation, kind, keeping, about, text, card, at) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8) ON CONFLICT DO NOTHING",
                &[
                    &held.id,
                    &held.conversation,
                    &held.kind.as_str(),
                    &held.keeping.as_str(),
                    &held.about,
                    &held.text,
                    &held.card,
                    &held.at,
                ],
            )
            .await?
            == 1;
        if !kept {
            if let Some(there) = client
                .query_opt("SELECT conversation FROM held WHERE id = $1", &[&held.id])
                .await?
            {
                owned_by(there.try_get::<_, Uuid>(0)?, held.conversation, |c| *c)?;
            }
        }
        Ok(kept)
    }

    async fn was_held(&self, id: Uuid) -> Result<bool> {
        Ok(self
            .first("SELECT * FROM held WHERE id = $1", &[&id], held_of)
            .await?
            .is_some())
    }

    async fn held(&self, conversation: Uuid) -> Result<Vec<Held>> {
        self.many(
            "SELECT * FROM held \
             WHERE conversation = $1 AND roundup IS NULL AND settled_at IS NULL \
             ORDER BY at, id",
            &[&conversation],
            held_of,
        )
        .await
    }

    async fn settle_held(&self, conversation: Uuid, about: &str) -> Result<u64> {
        self.changed(
            "UPDATE held SET settled_at = now() \
             WHERE conversation = COALESCE((SELECT parent FROM conversations WHERE id = $1), $1) \
             AND about = $2 AND roundup IS NULL AND settled_at IS NULL",
            &[&conversation, &about],
        )
        .await
    }

    async fn open_roundup(
        &self,
        conversation: Uuid,
        slot: &str,
        due_at: DateTime<Utc>,
        notice: Option<&NewNotice>,
    ) -> Result<bool> {
        let state = match notice {
            Some(_) => RoundupState::Due,
            None => RoundupState::Skipped,
        };
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await?;
        if let Some(n) = notice.filter(|n| n.conversation != conversation) {
            tx.query_opt(
                "SELECT 1 FROM conversations WHERE id = $1 AND parent = $2",
                &[&n.conversation, &conversation],
            )
            .await?
            .ok_or_else(|| eyre!("roundup {slot}'s notice is for another conversation"))?;
        }
        tx.execute(
            "SELECT pg_advisory_xact_lock(hashtextextended('boss.roundups:' || $1::uuid::text, 0))",
            &[&conversation],
        )
        .await?;
        let made = tx
            .execute(
                "INSERT INTO roundups (id, conversation, slot, state, due_at) \
                 SELECT $1::uuid, $2::uuid, $3::text, $4::text, $5::timestamptz \
                 WHERE NOT EXISTS (SELECT 1 FROM roundups \
                 WHERE conversation = $2 AND state IN ('due', 'posting')) \
                 ON CONFLICT (conversation, slot) DO NOTHING",
                &[
                    &Uuid::new_v4(),
                    &conversation,
                    &slot,
                    &state.as_str(),
                    &due_at,
                ],
            )
            .await?
            == 1;
        if made {
            if let Some(notice) = notice {
                record_in(&*tx, notice).await?;
            }
        }
        tx.commit().await?;
        Ok(made)
    }

    async fn roundup_at(&self, conversation: Uuid, slot: &str) -> Result<Option<RoundupSlot>> {
        self.first(
            "SELECT * FROM roundups WHERE conversation = $1 AND slot = $2",
            &[&conversation, &slot],
            roundup_of,
        )
        .await
    }

    async fn roundups(&self, conversation: Uuid, limit: usize) -> Result<Vec<RoundupSlot>> {
        self.many(
            "SELECT * FROM roundups WHERE conversation = $1 ORDER BY due_at DESC, id LIMIT $2",
            &[&conversation, &self::limit(limit)],
            roundup_of,
        )
        .await
    }

    async fn owing_roundups(&self) -> Result<Vec<Conversation>> {
        self.many(
            "SELECT * FROM conversations c WHERE c.parent IS NULL \
             AND (EXISTS (SELECT 1 FROM held h WHERE h.conversation = c.id \
                 AND h.roundup IS NULL AND h.settled_at IS NULL) \
             OR EXISTS (SELECT 1 FROM inbox i JOIN conversations f ON f.id = i.conversation \
                 WHERE (f.id = c.id OR f.parent = c.id) AND i.kind = ANY($1) \
                 AND i.recorded_at > COALESCE((SELECT max(r.due_at) FROM roundups r \
                     WHERE r.conversation = c.id), '-infinity'))) \
             ORDER BY c.created_at, c.id",
            &[&kinds(&NoticeKind::ACTIVITY)],
            conversation_of,
        )
        .await
    }

    async fn activity(
        &self,
        conversation: Uuid,
        since: DateTime<Utc>,
        until: DateTime<Utc>,
    ) -> Result<Vec<Notice>> {
        self.many(
            "SELECT i.* FROM inbox i JOIN conversations f ON f.id = i.conversation \
             WHERE (f.id = $1 OR f.parent = $1) AND i.kind = ANY($2) \
             AND i.recorded_at > $3 AND i.recorded_at <= $4 ORDER BY i.seq",
            &[&conversation, &kinds(&NoticeKind::ACTIVITY), &since, &until],
            notice_of,
        )
        .await
    }

    async fn late_roundups(
        &self,
        due_before: DateTime<Utc>,
        lapsed_before: DateTime<Utc>,
    ) -> Result<Vec<Conversation>> {
        self.many(
            &format!(
                "SELECT * FROM conversations c WHERE EXISTS (SELECT 1 FROM roundups \
                     WHERE conversation = c.id AND ({LATE})) \
                 ORDER BY c.created_at, c.id"
            ),
            &[&due_before, &lapsed_before],
            conversation_of,
        )
        .await
    }

    async fn claim_roundups(
        &self,
        conversations: &[Uuid],
        due_before: DateTime<Utc>,
        lapsed_before: DateTime<Utc>,
        limit: usize,
    ) -> Result<Vec<RoundupSlot>> {
        self.many(
            &format!(
                "UPDATE roundups SET state = 'posting', claimed_at = now(), by_boss = false \
                 WHERE id IN (SELECT id FROM roundups \
                     WHERE conversation = ANY($4) AND ({LATE}) \
                     ORDER BY due_at, id LIMIT $3 FOR UPDATE SKIP LOCKED) \
                 RETURNING *"
            ),
            &[
                &due_before,
                &lapsed_before,
                &self::limit(limit),
                &conversations,
            ],
            roundup_of,
        )
        .await
    }

    async fn claim_roundup(&self, id: Uuid) -> Result<Option<DateTime<Utc>>> {
        self.first(
            "UPDATE roundups SET state = 'posting', claimed_at = now(), by_boss = true \
             WHERE id = $1 AND state = 'due' RETURNING claimed_at",
            &[&id],
            |row| Ok(row.try_get(0)?),
        )
        .await
    }

    async fn release_roundup(&self, id: Uuid, claim: DateTime<Utc>) -> Result<bool> {
        Ok(self
            .changed(
                "UPDATE roundups SET state = 'due', claimed_at = NULL, by_boss = false \
                 WHERE id = $1 AND state = 'posting' AND claimed_at = $2",
                &[&id, &claim],
            )
            .await?
            == 1)
    }

    async fn tell_roundup(
        &self,
        id: Uuid,
        claim: DateTime<Utc>,
        row_id: &str,
        folded: &[Uuid],
    ) -> Result<bool> {
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await?;
        let Some(told) = tx
            .query_opt(
                "UPDATE roundups SET state = 'told', told_at = now(), row_id = $3 \
                 WHERE id = $1 AND state = 'posting' AND claimed_at = $2 \
                 RETURNING conversation, slot",
                &[&id, &claim, &row_id],
            )
            .await?
        else {
            return Ok(false);
        };
        let conversation: Uuid = told.try_get("conversation")?;
        let slot: String = told.try_get("slot")?;
        tx.execute(
            "UPDATE held SET roundup = $1 \
             WHERE conversation = $2 AND id = ANY($3) AND roundup IS NULL AND settled_at IS NULL",
            &[&id, &conversation, &folded],
        )
        .await?;
        tx.execute(
            "UPDATE inbox SET state = 'done', done_at = now() \
             WHERE dedupe = $2 AND state = 'pending' AND (conversation = $1 OR conversation = \
             (SELECT id FROM conversations WHERE parent = $1 AND role = $3))",
            &[&conversation, &RoundupSlot::dedupe(&slot), &WATCH_ROLE],
        )
        .await?;
        tx.commit().await?;
        Ok(true)
    }

    async fn slack_thread(&self, conversation: Uuid) -> Result<Option<SlackThread>> {
        self.first(
            "SELECT * FROM slack_threads WHERE conversation = $1",
            &[&conversation],
            slack_thread_of,
        )
        .await
    }

    async fn slack_thread_at(
        &self,
        workspace: &str,
        channel: &str,
        ts: &str,
    ) -> Result<Option<SlackThread>> {
        self.first(
            "SELECT * FROM slack_threads WHERE workspace = $1 AND channel = $2 AND ts = $3",
            &[&workspace, &channel, &ts],
            slack_thread_of,
        )
        .await
    }

    async fn claim_slack_thread(
        &self,
        conversation: Uuid,
        workspace: &str,
        channel: &str,
        lapsed_before: DateTime<Utc>,
    ) -> Result<Option<DateTime<Utc>>> {
        Ok(self
            .pool
            .get()
            .await?
            .query_opt(
                "INSERT INTO slack_threads (conversation, workspace, channel) VALUES ($1, $2, $3) \
                 ON CONFLICT (conversation) DO UPDATE SET workspace = EXCLUDED.workspace, \
                     channel = EXCLUDED.channel, claimed_at = now() \
                 WHERE slack_threads.ts IS NULL AND slack_threads.claimed_at < $4 \
                 RETURNING claimed_at",
                &[&conversation, &workspace, &channel, &lapsed_before],
            )
            .await?
            .map(|row| row.get(0)))
    }

    async fn open_slack_thread(
        &self,
        conversation: Uuid,
        claimed_at: DateTime<Utc>,
        ts: &str,
    ) -> Result<bool> {
        Ok(self
            .changed(
                "UPDATE slack_threads SET ts = $3, opened_at = now() \
                 WHERE conversation = $1 AND claimed_at = $2 AND ts IS NULL",
                &[&conversation, &claimed_at, &ts],
            )
            .await?
            == 1)
    }

    async fn drop_slack_thread(&self, thread: &SlackThread) -> Result<bool> {
        Ok(self
            .changed(
                "DELETE FROM slack_threads \
                 WHERE conversation = $1 AND claimed_at = $2 AND ts IS NOT DISTINCT FROM $3",
                &[&thread.conversation, &thread.claimed_at, &thread.ts],
            )
            .await?
            == 1)
    }

    async fn put_line(&self, line: &NewSlackLine) -> Result<bool> {
        let done = kept_done(&line.done)?;
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await?;
        if !line_locked(&tx, line.conversation).await? {
            return Err(missing(line.conversation));
        }
        let kept = tx
            .execute(
                "INSERT INTO slack_line \
                     (conversation, key, said_at, workspace, channel, thread, done) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7) ON CONFLICT (conversation, key) DO NOTHING",
                &[
                    &line.conversation,
                    &line.key,
                    &line.said_at,
                    &line.workspace,
                    &line.channel,
                    &line.thread,
                    &done,
                ],
            )
            .await?;
        tx.commit().await?;
        Ok(kept == 1)
    }

    async fn take_line(
        &self,
        conversation: Uuid,
        holder: Uuid,
        lease: Duration,
    ) -> Result<Option<SlackLine>> {
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await?;
        if !line_locked(&tx, conversation).await? {
            return Ok(None);
        }
        // A statement of its own, so it reads what the lock waited for.
        let taken = tx
            .query_opt(
                "UPDATE slack_line SET holder = $2, tries = tries + 1, \
                     held_until = clock_timestamp() + make_interval(secs => $3::double precision) \
                 WHERE id = (SELECT id FROM slack_line WHERE conversation = $1 \
                             ORDER BY said_at, id LIMIT 1) \
                   AND NOT EXISTS (SELECT 1 FROM slack_line WHERE conversation = $1 \
                                   AND held_until > clock_timestamp()) \
                 RETURNING *",
                &[&conversation, &holder, &lease.as_secs_f64()],
            )
            .await?;
        tx.commit().await?;
        taken.as_ref().map(slack_line_of).transpose()
    }

    async fn renew_line(&self, id: i64, holder: Uuid, lease: Duration) -> Result<bool> {
        Ok(self
            .changed(
                "UPDATE slack_line SET \
                     held_until = clock_timestamp() + make_interval(secs => $3::double precision) \
                 WHERE id = $1 AND holder = $2 AND held_until > clock_timestamp()",
                &[&id, &holder, &lease.as_secs_f64()],
            )
            .await?
            == 1)
    }

    async fn fetching_line(&self, id: i64, holder: Uuid) -> Result<Option<i32>> {
        let begun = self
            .pool
            .get()
            .await?
            .query_opt(
                "UPDATE slack_line SET fetches = fetches + 1, unfetched_since = NULL \
                 WHERE id = $1 AND holder = $2 \
                 RETURNING fetches",
                &[&id, &holder],
            )
            .await?;
        Ok(begun.map(|row| row.try_get(0)).transpose()?)
    }

    async fn note_line(
        &self,
        id: i64,
        holder: Uuid,
        missed: &[String],
        fetched: Option<&[SessionAttachment]>,
    ) -> Result<bool> {
        let missed = serde_json::to_value(missed)?;
        let fetched = fetched.map(serde_json::to_value).transpose()?;
        Ok(self
            .changed(
                "UPDATE slack_line SET missed = $3, fetched = $4 WHERE id = $1 AND holder = $2",
                &[&id, &holder, &missed, &fetched],
            )
            .await?
            == 1)
    }

    async fn leave_line(&self, id: i64, holder: Uuid, unreached: bool) -> Result<bool> {
        Ok(self
            .changed(
                "UPDATE slack_line SET holder = NULL, held_until = NULL, tries = tries - 1, \
                     fetches = CASE WHEN $3 THEN fetches ELSE GREATEST(fetches - 1, 0) END, \
                     unfetched_since = CASE WHEN $3 THEN COALESCE(unfetched_since, now()) \
                                            ELSE unfetched_since END \
                 WHERE id = $1 AND holder = $2",
                &[&id, &holder, &unreached],
            )
            .await?
            == 1)
    }

    async fn drop_line(&self, id: i64, holder: Uuid) -> Result<bool> {
        Ok(self
            .changed(
                "DELETE FROM slack_line WHERE id = $1 AND holder = $2",
                &[&id, &holder],
            )
            .await?
            == 1)
    }

    async fn line_waits(&self, conversation: Uuid) -> Result<Option<LineWaits>> {
        let row = self
            .pool
            .get()
            .await?
            .query_one(
                "SELECT COALESCE(bool_or(held_until > clock_timestamp()), FALSE), \
                        min(taken_in_at) \
                 FROM slack_line WHERE conversation = $1",
                &[&conversation],
            )
            .await?;
        let held = row.try_get(0)?;
        let since: Option<DateTime<Utc>> = row.try_get(1)?;
        Ok(since.map(|since| LineWaits { held, since }))
    }

    async fn lines_waiting(&self, before: DateTime<Utc>) -> Result<Vec<Uuid>> {
        self.many(
            "SELECT DISTINCT conversation FROM slack_line l WHERE taken_in_at < $1 \
             AND NOT EXISTS (SELECT 1 FROM slack_line h WHERE h.conversation = l.conversation \
                             AND h.held_until > clock_timestamp())",
            &[&before],
            |row| Ok(row.try_get(0)?),
        )
        .await
    }
}
