//! Notifications in Postgres, under the `notices` schema. A notification is
//! taken under a transaction lock on its person and agent, so its key and
//! the hourly limit hold across every replica.

use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, TimeDelta, Utc};
use eyre::{Context, Result};
use uuid::Uuid;
use workforce_core::desk::{Importance, NoticeOpen};
use workforce_postgres::{
    MigrationRun, MigrationRunner, MigrationSet, PostgresConfig, PostgresError, PostgresPool,
};

use super::{
    Action, Admitted, Filter, Held, Kind, Limits, Made, NewNotice, NewPromise, Notice, NoticePrefs,
    NoticeStore, Promise, PromiseState, QuietHours, Show, State, KEPT, LIMIT_WINDOW,
};

// Own directory, never a subdir of another embed root — refinery's
// embed_migrations is recursive.
mod embedded {
    refinery::embed_migrations!("migrations_notices");
}

struct Migrations;

#[async_trait]
impl MigrationRun for Migrations {
    async fn run(&self, client: &mut tokio_postgres::Client) -> Result<(), PostgresError> {
        workforce_postgres::run_embedded(embedded::migrations::runner(), client).await?;
        Ok(())
    }
}

const SEARCH_PATH: &str = "SET search_path TO notices, public";

/// How long one statement of the store's may take, a wait for a lock
/// included: a boss's every turn reads its open promises, its conversation
/// held meanwhile. What works on all there is at once has no limit
/// ([`workforce_postgres::UNLIMITED`]).
const STATEMENT_WITHIN: Duration = Duration::from_secs(30);

const COLUMNS: &str = "id, owner, agent_id, kind, title, body, open, importance, held, state, \
     acted_at, acted_on, session_id, message_id, created_at, removed_at, item";

pub struct PostgresNotices {
    pool: PostgresPool,
}

fn notice(row: &tokio_postgres::Row) -> Result<Notice> {
    let kind: String = row.get("kind");
    let importance: String = row.get("importance");
    let state: String = row.get("state");
    let held: Option<String> = row.get("held");
    let open: Option<serde_json::Value> = row.get("open");
    Ok(Notice {
        id: row.get("id"),
        owner: row.get("owner"),
        agent_id: row.get("agent_id"),
        kind: Kind::parse(&kind).ok_or_else(|| eyre::eyre!("unknown kind {kind:?}"))?,
        title: row.get("title"),
        body: row.get("body"),
        open: open
            .map(serde_json::from_value::<NoticeOpen>)
            .transpose()
            .context("reading where a notification opens")?,
        importance: Importance::parse(&importance)
            .ok_or_else(|| eyre::eyre!("unknown importance {importance:?}"))?,
        held: held
            .map(|h| Held::parse(&h).ok_or_else(|| eyre::eyre!("unknown hold {h:?}")))
            .transpose()?,
        state: State::parse(&state).ok_or_else(|| eyre::eyre!("unknown state {state:?}"))?,
        acted_at: row.get("acted_at"),
        acted_on: row.get("acted_on"),
        session_id: row.get("session_id"),
        message_id: row.get("message_id"),
        created_at: row.get("created_at"),
        removed_at: row.get("removed_at"),
        item: row.get("item"),
    })
}

fn promise(row: &tokio_postgres::Row) -> Result<Promise> {
    let importance: String = row.get("importance");
    let state: String = row.get("state");
    let json = |column: &str| row.get::<_, Option<serde_json::Value>>(column);
    Ok(Promise {
        id: row.get("id"),
        owner: row.get("owner"),
        agent_id: row.get("agent_id"),
        title: row.get("title"),
        body: row.get("body"),
        open: json("open")
            .map(serde_json::from_value)
            .transpose()
            .context("reading where a promise's notification opens")?,
        importance: Importance::parse(&importance)
            .ok_or_else(|| eyre::eyre!("unknown importance {importance:?}"))?,
        condition: serde_json::from_value(row.get("condition"))
            .context("reading what a promise waits for")?,
        target: json("target")
            .map(serde_json::from_value)
            .transpose()
            .context("reading where a promise is told")?,
        state: PromiseState::parse(&state)
            .ok_or_else(|| eyre::eyre!("unknown promise state {state:?}"))?,
        outcome: row.get("outcome"),
        created_at: row.get("created_at"),
        expires_at: row.get("expires_at"),
        next_at: row.get("next_at"),
        lease_until: row.get("lease_until"),
        failures: row.get("failures"),
        notice_id: row.get("notice_id"),
        job_id: row.get("job_id"),
        ended_at: row.get("ended_at"),
    })
}

/// Takes the one taker of `owner`'s notifications and promises from
/// `agent_id`, on every replica, until `tx` ends.
async fn taker(tx: &tokio_postgres::Transaction<'_>, owner: &str, agent_id: &str) -> Result<()> {
    tx.execute(
        "SELECT pg_advisory_xact_lock(hashtextextended($1 || E'\\n' || $2, 0))",
        &[&owner, &agent_id],
    )
    .await?;
    Ok(())
}

/// How many notifications, and of them important ones, `agent_id` sent
/// `owner` in the hour to `at`: every promise it made them, and those the
/// ledger counts but a promise's ending, which its making counted.
async fn sent(
    tx: &tokio_postgres::Transaction<'_>,
    owner: &str,
    agent_id: &str,
    at: DateTime<Utc>,
) -> Result<(u64, u64)> {
    let row = tx
        .query_one(
            "SELECT count(*), count(*) FILTER (WHERE importance = 'important') FROM ( \
               SELECT importance FROM notices \
                 WHERE owner = $1 AND agent_id = $2 AND created_at > $3 \
                   AND kind = 'notification' AND (held IS NULL OR held = 'quiet') \
                   AND NOT EXISTS (SELECT 1 FROM promises p \
                     WHERE p.owner = $1 AND p.agent_id = $2 AND p.notice_id = notices.id) \
               UNION ALL \
               SELECT importance FROM promises \
                 WHERE owner = $1 AND agent_id = $2 AND created_at > $3 \
             ) AS sent",
            &[&owner, &agent_id, &(at - LIMIT_WINDOW)],
        )
        .await?;
    let count = |i: usize| u64::try_from(row.get::<_, i64>(i)).unwrap_or_default();
    Ok((count(0), count(1)))
}

/// The SQL a [`Show`] keeps a page to.
const fn shown(show: Show) -> &'static str {
    match show {
        Show::All => "true",
        Show::Unseen => UNSEEN,
        Show::Important => "importance = 'important'",
        Show::Held => "held IS NOT NULL",
    }
}

/// A notification that waits for the person ([`Notice::unseen`]).
const UNSEEN: &str = "removed_at IS NULL AND state = 'unseen' AND (held IS NULL OR held = 'quiet')";

/// A notification the person's History shows ([`Notice::listed`]).
const LISTED: &str = "removed_at IS NULL";

impl PostgresNotices {
    pub const SCHEMA: &'static str = "notices";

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
        let pool = Self::build_pool(config).context("building notification store pool")?;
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
        .context("running notification migrations")?;
        Ok(Self { pool })
    }
}

#[async_trait]
impl NoticeStore for PostgresNotices {
    async fn admit(&self, new: &NewNotice, limits: Limits) -> Result<Admitted> {
        let mut conn = self.pool.get().await?;
        let tx = conn.transaction().await?;
        taker(&tx, &new.owner, &new.agent_id).await?;
        let earlier = tx
            .query_opt(
                "SELECT notice_id FROM notice_keys \
                 WHERE owner = $1 AND agent_id = $2 AND key = $3 AND until > $4",
                &[&new.owner, &new.agent_id, &new.key, &new.at],
            )
            .await?;
        if let Some(earlier) = earlier {
            tx.commit().await?;
            return Ok(Admitted::Duplicate(earlier.get(0)));
        }
        let (sent, important) = sent(&tx, &new.owner, &new.agent_id, new.at).await?;
        let held = new.held_after(limits, sent, important);
        let kept = new.kept(held);
        let open = kept.open.as_ref().map(serde_json::to_value).transpose()?;
        let row = tx
            .query_one(
                &format!(
                    "INSERT INTO notices (id, owner, agent_id, kind, title, body, open, importance, \
                       held, state, created_at, item) \
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, 'unseen', $10, $11) \
                     RETURNING {COLUMNS}"
                ),
                &[
                    &kept.id,
                    &kept.owner,
                    &kept.agent_id,
                    &kept.kind.as_str(),
                    &kept.title,
                    &kept.body,
                    &open,
                    &kept.importance.as_str(),
                    &held.map(Held::as_str),
                    &kept.created_at,
                    &kept.item,
                ],
            )
            .await?;
        if held.is_none_or(Held::keyed) {
            tx.execute(
                "INSERT INTO notice_keys (owner, agent_id, key, notice_id, until) \
                 VALUES ($1, $2, $3, $4, $5) \
                 ON CONFLICT (owner, agent_id, key) DO UPDATE \
                   SET notice_id = EXCLUDED.notice_id, until = EXCLUDED.until",
                &[
                    &new.owner,
                    &new.agent_id,
                    &new.key,
                    &kept.id,
                    &(new.at + new.holds),
                ],
            )
            .await?;
        }
        tx.commit().await?;
        Ok(Admitted::Taken(Box::new(notice(&row)?)))
    }

    async fn record(&self, notice: &Notice) -> Result<()> {
        let open = notice.open.as_ref().map(serde_json::to_value).transpose()?;
        self.pool
            .get()
            .await?
            .execute(
                "INSERT INTO notices (id, owner, agent_id, kind, title, body, open, importance, \
                   held, state, acted_at, acted_on, session_id, message_id, created_at, removed_at, \
                   item) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, \
                   $17) \
                 ON CONFLICT (id) DO NOTHING",
                &[
                    &notice.id,
                    &notice.owner,
                    &notice.agent_id,
                    &notice.kind.as_str(),
                    &notice.title,
                    &notice.body,
                    &open,
                    &notice.importance.as_str(),
                    &notice.held.map(Held::as_str),
                    &notice.state.as_str(),
                    &notice.acted_at,
                    &notice.acted_on,
                    &notice.session_id,
                    &notice.message_id,
                    &notice.created_at,
                    &notice.removed_at,
                    &notice.item,
                ],
            )
            .await?;
        Ok(())
    }

    async fn placed(&self, id: Uuid, session_id: &str, message_id: &str) -> Result<()> {
        self.pool
            .get()
            .await?
            .execute(
                "UPDATE notices SET session_id = $2, message_id = $3 WHERE id = $1",
                &[&id, &session_id, &message_id],
            )
            .await?;
        Ok(())
    }

    async fn withdraw(&self, owner: &str, id: Uuid) -> Result<()> {
        let mut conn = self.pool.get().await?;
        let tx = conn.transaction().await?;
        tx.execute(
            "DELETE FROM notice_keys WHERE owner = $1 AND notice_id = $2",
            &[&owner, &id],
        )
        .await?;
        tx.execute(
            "DELETE FROM notices WHERE owner = $1 AND id = $2",
            &[&owner, &id],
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn open_items(&self, owner: &str) -> Result<Vec<(Uuid, Uuid)>> {
        Ok(self
            .pool
            .get()
            .await?
            .query(
                "SELECT id, item FROM notices WHERE owner = $1 AND item IS NOT NULL \
                 AND state IN ('unseen', 'seen')",
                &[&owner],
            )
            .await?
            .iter()
            .map(|r| (r.get(0), r.get(1)))
            .collect())
    }

    async fn states(&self, owner: &str, ids: &[Uuid]) -> Result<Vec<Notice>> {
        self.pool
            .get()
            .await?
            .query(
                &format!(
                    "SELECT {COLUMNS} FROM notices WHERE owner = $1 AND id = ANY($2) AND {LISTED}"
                ),
                &[&owner, &ids],
            )
            .await?
            .iter()
            .map(notice)
            .collect()
    }

    async fn list(&self, owner: &str, filter: &Filter) -> Result<Vec<Notice>> {
        let before_at = filter.before.map(|b| b.at);
        let before_id = filter.before.map(|b| b.id);
        let kind = filter.kind.map(Kind::as_str);
        let limit = i64::try_from(filter.limit).unwrap_or(i64::MAX);
        self.pool
            .get()
            .await?
            .query(
                &format!(
                    "SELECT {COLUMNS} FROM notices WHERE owner = $1 \
                       AND ($2::TEXT IS NULL OR agent_id = $2) \
                       AND ($3::TIMESTAMPTZ IS NULL OR (created_at, id) < ($3, $4::UUID)) \
                       AND ($6::TEXT IS NULL OR kind = $6) \
                       AND ($7 OR {LISTED}) \
                       AND ($8::TEXT[] IS NULL OR agent_id = ANY($8)) \
                       AND {} \
                     ORDER BY created_at DESC, id DESC LIMIT $5",
                    shown(filter.show)
                ),
                &[
                    &owner,
                    &filter.agent,
                    &before_at,
                    &before_id,
                    &limit,
                    &kind,
                    &filter.removed,
                    &filter.among,
                ],
            )
            .await?
            .iter()
            .map(notice)
            .collect()
    }

    async fn unseen(&self, owner: &str, agent: Option<&str>) -> Result<u64> {
        let count: i64 = self
            .pool
            .get()
            .await?
            .query_one(
                &format!(
                    "SELECT count(*) FROM notices \
                     WHERE owner = $1 AND ($2::TEXT IS NULL OR agent_id = $2) AND {UNSEEN}"
                ),
                &[&owner, &agent],
            )
            .await?
            .get(0);
        Ok(u64::try_from(count).unwrap_or_default())
    }

    async fn act(
        &self,
        owner: &str,
        id: Uuid,
        action: Action,
        on: Option<&str>,
        at: DateTime<Utc>,
    ) -> Result<Option<(Notice, bool)>> {
        let mut conn = self.pool.get().await?;
        let tx = conn.transaction().await?;
        let Some(row) = tx
            .query_opt(
                &format!(
                    "SELECT {COLUMNS} FROM notices WHERE owner = $1 AND id = $2 AND {LISTED} \
                     FOR UPDATE"
                ),
                &[&owner, &id],
            )
            .await?
        else {
            return Ok(None);
        };
        let now = notice(&row)?;
        let Some(state) = now.state.after(action) else {
            return Ok(Some((now, false)));
        };
        let row = tx
            .query_one(
                &format!(
                    "UPDATE notices SET state = $2, acted_at = $3, acted_on = $4 WHERE id = $1 \
                     RETURNING {COLUMNS}"
                ),
                &[&id, &state.as_str(), &at, &on],
            )
            .await?;
        tx.commit().await?;
        Ok(Some((notice(&row)?, true)))
    }

    async fn seen_all(&self, owner: &str, agent: Option<&str>, at: DateTime<Utc>) -> Result<u64> {
        Ok(self
            .pool
            .get()
            .await?
            .execute(
                &format!(
                    "UPDATE notices SET state = 'seen', acted_at = $3 \
                     WHERE owner = $1 AND ($2::TEXT IS NULL OR agent_id = $2) \
                       AND state = 'unseen' AND {LISTED}"
                ),
                &[&owner, &agent, &at],
            )
            .await?)
    }

    async fn remove(&self, owner: &str, id: Uuid, at: DateTime<Utc>) -> Result<bool> {
        Ok(self
            .pool
            .get()
            .await?
            .execute(
                &format!(
                    "UPDATE notices SET removed_at = $3 WHERE owner = $1 AND id = $2 AND {LISTED}"
                ),
                &[&owner, &id, &at],
            )
            .await?
            > 0)
    }

    async fn remove_all(&self, owner: &str, agent: Option<&str>, at: DateTime<Utc>) -> Result<u64> {
        Ok(self
            .pool
            .get()
            .await?
            .execute(
                &format!(
                    "UPDATE notices SET removed_at = $3 \
                     WHERE owner = $1 AND ($2::TEXT IS NULL OR agent_id = $2) AND {LISTED}"
                ),
                &[&owner, &agent, &at],
            )
            .await?)
    }

    async fn prefs(&self, owner: &str, agent_id: &str) -> Result<NoticePrefs> {
        let row = self
            .pool
            .get()
            .await?
            .query_opt(
                "SELECT muted, slack_copy, voice_copy, quiet_from, quiet_until, \
                   quiet_important_through, per_hour, important_per_hour, time_zone \
                 FROM notice_prefs WHERE owner = $1 AND agent_id = $2",
                &[&owner, &agent_id],
            )
            .await?;
        Ok(row.map_or_else(NoticePrefs::default, |row| {
            let per_hour: i32 = row.get("per_hour");
            let important_per_hour: i32 = row.get("important_per_hour");
            NoticePrefs {
                muted: row.get("muted"),
                slack_copy: row.get("slack_copy"),
                voice_copy: row.get("voice_copy"),
                quiet: row
                    .get::<_, Option<chrono::NaiveTime>>("quiet_from")
                    .zip(row.get::<_, Option<chrono::NaiveTime>>("quiet_until"))
                    .map(|(from, until)| QuietHours { from, until }),
                quiet_important_through: row.get("quiet_important_through"),
                per_hour: u32::try_from(per_hour).unwrap_or_default(),
                important_per_hour: u32::try_from(important_per_hour).unwrap_or_default(),
                time_zone: row.get("time_zone"),
            }
            .clamped()
        }))
    }

    async fn set_prefs(&self, owner: &str, agent_id: &str, prefs: &NoticePrefs) -> Result<()> {
        let prefs = prefs.clone().clamped();
        let per_hour = i32::try_from(prefs.per_hour).unwrap_or(i32::MAX);
        let important_per_hour = i32::try_from(prefs.important_per_hour).unwrap_or(i32::MAX);
        self.pool
            .get()
            .await?
            .execute(
                "INSERT INTO notice_prefs (owner, agent_id, muted, slack_copy, voice_copy, \
                   quiet_from, quiet_until, quiet_important_through, per_hour, \
                   important_per_hour, time_zone, updated_at) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, now()) \
                 ON CONFLICT (owner, agent_id) DO UPDATE SET muted = EXCLUDED.muted, \
                   slack_copy = EXCLUDED.slack_copy, voice_copy = EXCLUDED.voice_copy, \
                   quiet_from = EXCLUDED.quiet_from, quiet_until = EXCLUDED.quiet_until, \
                   quiet_important_through = EXCLUDED.quiet_important_through, \
                   per_hour = EXCLUDED.per_hour, important_per_hour = EXCLUDED.important_per_hour, \
                   time_zone = EXCLUDED.time_zone, updated_at = EXCLUDED.updated_at",
                &[
                    &owner,
                    &agent_id,
                    &prefs.muted,
                    &prefs.slack_copy,
                    &prefs.voice_copy,
                    &prefs.quiet.map(|q| q.from),
                    &prefs.quiet.map(|q| q.until),
                    &prefs.quiet_important_through,
                    &per_hour,
                    &important_per_hour,
                    &prefs.time_zone,
                ],
            )
            .await?;
        Ok(())
    }

    async fn prune(&self, now: DateTime<Utc>) -> Result<u64> {
        let mut conn = self.pool.get().await?;
        let tx = conn.transaction().await?;
        tx.batch_execute(workforce_postgres::UNLIMITED).await?;
        tx.execute("DELETE FROM notice_keys WHERE until <= $1", &[&now])
            .await?;
        let gone = tx
            .execute(
                "DELETE FROM notices WHERE created_at < $1",
                &[&(now - KEPT)],
            )
            .await?;
        tx.execute(
            "DELETE FROM promises WHERE state <> 'waiting' AND ended_at < $1",
            &[&(now - KEPT)],
        )
        .await?;
        tx.commit().await?;
        Ok(gone)
    }

    async fn people(&self) -> Result<Vec<(String, u64)>> {
        let mut conn = self.pool.get().await?;
        let tx = conn.transaction().await?;
        tx.batch_execute(workforce_postgres::UNLIMITED).await?;
        let rows = tx
            .query(
                "SELECT owner, count(*) FROM (SELECT owner FROM notices \
                   UNION ALL SELECT owner FROM notice_prefs \
                   UNION ALL SELECT owner FROM promises) held GROUP BY owner",
                &[],
            )
            .await?;
        rows.iter()
            .map(|row| {
                let held: i64 = row.get(1);
                Ok((row.get(0), u64::try_from(held).unwrap_or_default()))
            })
            .collect()
    }

    async fn held(&self, owner: &str) -> Result<u64> {
        let mut conn = self.pool.get().await?;
        let tx = conn.transaction().await?;
        tx.batch_execute(workforce_postgres::UNLIMITED).await?;
        let held: i64 = tx
            .query_one(
                "SELECT (SELECT count(*) FROM notices WHERE owner = $1) \
                   + (SELECT count(*) FROM notice_prefs WHERE owner = $1) \
                   + (SELECT count(*) FROM promises WHERE owner = $1)",
                &[&owner],
            )
            .await?
            .get(0);
        Ok(u64::try_from(held).unwrap_or_default())
    }

    async fn reassign(&self, from: &str, into: &str) -> Result<Vec<String>> {
        let mut conn = self.pool.get().await?;
        let tx = conn.transaction().await?;
        tx.batch_execute(workforce_postgres::UNLIMITED).await?;
        tx.execute(
            "UPDATE notices SET owner = $2 WHERE owner = $1",
            &[&from, &into],
        )
        .await?;
        tx.execute(
            "UPDATE notice_prefs p SET owner = $2 WHERE owner = $1 AND NOT EXISTS \
               (SELECT 1 FROM notice_prefs q WHERE q.owner = $2 AND q.agent_id = p.agent_id)",
            &[&from, &into],
        )
        .await?;
        tx.execute("DELETE FROM notice_prefs WHERE owner = $1", &[&from])
            .await?;
        tx.execute("DELETE FROM notice_keys WHERE owner = $1", &[&from])
            .await?;
        let owners = [into, from];
        let (theirs, moving): (Vec<Promise>, Vec<Promise>) = tx
            .query(
                "SELECT * FROM promises WHERE owner = ANY($1) AND state = 'waiting' \
                 ORDER BY created_at, id FOR UPDATE",
                &[&owners.as_slice()],
            )
            .await?
            .iter()
            .map(promise)
            .collect::<Result<Vec<_>>>()?
            .into_iter()
            .partition(|p| p.owner == into);
        let (doubled, jobs): (Vec<Uuid>, Vec<Option<String>>) = moving
            .into_iter()
            .filter(|p| theirs.iter().any(|t| t.waits_alike(p)))
            .map(|p| (p.id, p.job_id))
            .unzip();
        tx.execute("DELETE FROM promises WHERE id = ANY($1)", &[&doubled])
            .await?;
        tx.execute(
            "UPDATE promises SET owner = $2 WHERE owner = $1",
            &[&from, &into],
        )
        .await?;
        tx.commit().await?;
        Ok(jobs.into_iter().flatten().collect())
    }

    async fn forget(&self, owner: &str) -> Result<()> {
        let mut conn = self.pool.get().await?;
        let tx = conn.transaction().await?;
        tx.batch_execute(workforce_postgres::UNLIMITED).await?;
        for table in ["notices", "notice_keys", "notice_prefs", "promises"] {
            tx.execute(&format!("DELETE FROM {table} WHERE owner = $1"), &[&owner])
                .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    async fn make(&self, new: &NewPromise, most: usize, limits: Limits) -> Result<Made> {
        let condition = serde_json::to_value(&new.condition)?;
        let mut conn = self.pool.get().await?;
        let tx = conn.transaction().await?;
        taker(&tx, &new.owner, &new.agent_id).await?;
        let waiting = tx
            .query(
                "SELECT * FROM promises WHERE owner = $1 AND agent_id = $2 AND state = 'waiting' \
                 ORDER BY created_at, id",
                &[&new.owner, &new.agent_id],
            )
            .await?
            .iter()
            .map(promise)
            .collect::<Result<Vec<_>>>()?;
        if let Some(same) = waiting.iter().find(|p| p.same(new)) {
            tx.commit().await?;
            return Ok(Made::Exists(Box::new(same.clone())));
        }
        if waiting.len() >= most {
            tx.commit().await?;
            return Ok(Made::Full);
        }
        let (sent, important) = sent(&tx, &new.owner, &new.agent_id, new.at).await?;
        if limits.exceeded(new.importance, sent, important) {
            tx.commit().await?;
            return Ok(Made::Limited);
        }
        let made = new.promise();
        let open = made.open.as_ref().map(serde_json::to_value).transpose()?;
        let target = made.target.as_ref().map(serde_json::to_value).transpose()?;
        let row = tx
            .query_one(
                "INSERT INTO promises (id, owner, agent_id, title, body, open, importance, \
                   condition, target, state, created_at, expires_at, next_at) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, 'waiting', $10, $11, $12) \
                 RETURNING *",
                &[
                    &made.id,
                    &made.owner,
                    &made.agent_id,
                    &made.title,
                    &made.body,
                    &open,
                    &made.importance.as_str(),
                    &condition,
                    &target,
                    &made.created_at,
                    &made.expires_at,
                    &made.next_at,
                ],
            )
            .await?;
        tx.commit().await?;
        Ok(Made::New(Box::new(promise(&row)?)))
    }

    async fn promise(&self, owner: &str, id: Uuid) -> Result<Option<Promise>> {
        self.pool
            .get()
            .await?
            .query_opt(
                "SELECT * FROM promises WHERE owner = $1 AND id = $2",
                &[&owner, &id],
            )
            .await?
            .as_ref()
            .map(promise)
            .transpose()
    }

    async fn promises(
        &self,
        owner: &str,
        agent: Option<&str>,
        limit: usize,
    ) -> Result<Vec<Promise>> {
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        self.pool
            .get()
            .await?
            .query(
                "SELECT * FROM promises WHERE owner = $1 AND ($2::TEXT IS NULL OR agent_id = $2) \
                 ORDER BY state <> 'waiting', COALESCE(ended_at, created_at) DESC, id \
                 LIMIT $3",
                &[&owner, &agent, &limit],
            )
            .await?
            .iter()
            .map(promise)
            .collect()
    }

    async fn checked_by(&self, id: Uuid, job_id: &str) -> Result<()> {
        self.pool
            .get()
            .await?
            .execute(
                "UPDATE promises SET job_id = $2 WHERE id = $1",
                &[&id, &job_id],
            )
            .await?;
        Ok(())
    }

    async fn take_due(
        &self,
        at: DateTime<Utc>,
        lease: TimeDelta,
        limit: usize,
    ) -> Result<Vec<Promise>> {
        let until = at + lease;
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        self.pool
            .get()
            .await?
            .query(
                "UPDATE promises p SET lease_until = $2 \
                 FROM (SELECT id FROM promises WHERE state = 'waiting' AND next_at <= $1 \
                         AND (lease_until IS NULL OR lease_until <= $1) \
                       ORDER BY next_at LIMIT $3 FOR UPDATE SKIP LOCKED) due \
                 WHERE p.id = due.id RETURNING p.*",
                &[&at, &until, &limit],
            )
            .await?
            .iter()
            .map(promise)
            .collect()
    }

    async fn again(&self, id: Uuid, failures: i32, next_at: DateTime<Utc>) -> Result<()> {
        self.pool
            .get()
            .await?
            .execute(
                "UPDATE promises SET failures = $2, next_at = $3, lease_until = NULL \
                 WHERE id = $1 AND state = 'waiting'",
                &[&id, &failures, &next_at],
            )
            .await?;
        Ok(())
    }

    async fn end_promise(
        &self,
        id: Uuid,
        state: PromiseState,
        outcome: &str,
        notice_id: Option<Uuid>,
        at: DateTime<Utc>,
    ) -> Result<Option<Promise>> {
        self.pool
            .get()
            .await?
            .query_opt(
                "UPDATE promises SET state = $2, outcome = $3, notice_id = $4, ended_at = $5, \
                   lease_until = NULL \
                 WHERE id = $1 AND state = 'waiting' RETURNING *",
                &[&id, &state.as_str(), &outcome, &notice_id, &at],
            )
            .await?
            .as_ref()
            .map(promise)
            .transpose()
    }

    async fn cancel_promise(
        &self,
        owner: &str,
        agent: Option<&str>,
        id: Uuid,
        outcome: &str,
        at: DateTime<Utc>,
    ) -> Result<Option<Promise>> {
        self.pool
            .get()
            .await?
            .query_opt(
                "UPDATE promises SET state = 'cancelled', outcome = $4, ended_at = $5, \
                   lease_until = NULL \
                 WHERE id = $1 AND owner = $2 AND ($3::TEXT IS NULL OR agent_id = $3) \
                   AND state = 'waiting' RETURNING *",
                &[&id, &owner, &agent, &outcome, &at],
            )
            .await?
            .as_ref()
            .map(promise)
            .transpose()
    }
}
