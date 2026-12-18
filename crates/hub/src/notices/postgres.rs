//! Notifications in Postgres, under the `notices` schema. A notification is
//! taken under a transaction lock on its person and agent, so its key and
//! the hourly limit hold across every replica.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use eyre::{Context, Result};
use uuid::Uuid;
use workforce_core::desk::{Importance, NoticeOpen};
use workforce_postgres::{
    MigrationRun, MigrationRunner, MigrationSet, PostgresConfig, PostgresError, PostgresPool,
};

use super::{
    Action, Admitted, Filter, Held, Limits, NewNotice, Notice, NoticePrefs, NoticeStore,
    QuietHours, Show, State, LIMIT_WINDOW,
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

const COLUMNS: &str = "id, owner, agent_id, title, body, open, importance, held, state, \
     acted_at, acted_on, session_id, message_id, created_at";

pub struct PostgresNotices {
    pool: PostgresPool,
}

fn notice(row: &tokio_postgres::Row) -> Result<Notice> {
    let importance: String = row.get("importance");
    let state: String = row.get("state");
    let held: Option<String> = row.get("held");
    let open: Option<serde_json::Value> = row.get("open");
    Ok(Notice {
        id: row.get("id"),
        owner: row.get("owner"),
        agent_id: row.get("agent_id"),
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
    })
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
const UNSEEN: &str = "state = 'unseen' AND (held IS NULL OR held = 'quiet')";

impl PostgresNotices {
    pub const SCHEMA: &'static str = "notices";

    pub fn build_pool(config: &PostgresConfig) -> Result<PostgresPool, PostgresError> {
        PostgresPool::from_config_with_session_init(&config.small(), &[SEARCH_PATH])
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
        tx.execute(
            "SELECT pg_advisory_xact_lock(hashtextextended($1 || E'\\n' || $2, 0))",
            &[&new.owner, &new.agent_id],
        )
        .await?;
        let id = Uuid::new_v4();
        let until = new.at + new.holds;
        let taken = tx
            .query_opt(
                "INSERT INTO notice_keys (owner, agent_id, key, notice_id, until) \
                 VALUES ($1, $2, $3, $4, $5) \
                 ON CONFLICT (owner, agent_id, key) DO UPDATE \
                   SET notice_id = EXCLUDED.notice_id, until = EXCLUDED.until \
                   WHERE notice_keys.until <= $6 \
                 RETURNING notice_id",
                &[&new.owner, &new.agent_id, &new.key, &id, &until, &new.at],
            )
            .await?;
        if taken.is_none() {
            let earlier: Uuid = tx
                .query_one(
                    "SELECT notice_id FROM notice_keys WHERE owner = $1 AND agent_id = $2 AND key = $3",
                    &[&new.owner, &new.agent_id, &new.key],
                )
                .await?
                .get(0);
            tx.commit().await?;
            return Ok(Admitted::Duplicate(earlier));
        }
        let since = new.at - LIMIT_WINDOW;
        let counted = tx
            .query_one(
                "SELECT count(*), count(*) FILTER (WHERE importance = 'important') FROM notices \
                 WHERE owner = $1 AND agent_id = $2 AND created_at > $3 \
                   AND (held IS NULL OR held = 'quiet')",
                &[&new.owner, &new.agent_id, &since],
            )
            .await?;
        let (sent, important): (i64, i64) = (counted.get(0), counted.get(1));
        let held = new.held.or_else(|| {
            limits
                .exceeded(
                    new.importance,
                    u64::try_from(sent).unwrap_or_default(),
                    u64::try_from(important).unwrap_or_default(),
                )
                .then_some(Held::Limited)
        });
        let open = new.open.as_ref().map(serde_json::to_value).transpose()?;
        let row = tx
            .query_one(
                &format!(
                    "INSERT INTO notices (id, owner, agent_id, title, body, open, importance, held, \
                       state, created_at) \
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, 'unseen', $9) RETURNING {COLUMNS}"
                ),
                &[
                    &id,
                    &new.owner,
                    &new.agent_id,
                    &new.title,
                    &new.body,
                    &open,
                    &new.importance.as_str(),
                    &held.map(Held::as_str),
                    &new.at,
                ],
            )
            .await?;
        tx.commit().await?;
        Ok(Admitted::Taken(Box::new(notice(&row)?)))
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

    async fn states(&self, owner: &str, ids: &[Uuid]) -> Result<Vec<Notice>> {
        self.pool
            .get()
            .await?
            .query(
                &format!("SELECT {COLUMNS} FROM notices WHERE owner = $1 AND id = ANY($2)"),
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
        let limit = i64::try_from(filter.limit).unwrap_or(i64::MAX);
        self.pool
            .get()
            .await?
            .query(
                &format!(
                    "SELECT {COLUMNS} FROM notices WHERE owner = $1 \
                       AND ($2::TEXT IS NULL OR agent_id = $2) \
                       AND ($3::TIMESTAMPTZ IS NULL OR (created_at, id) < ($3, $4::UUID)) \
                       AND {} \
                     ORDER BY created_at DESC, id DESC LIMIT $5",
                    shown(filter.show)
                ),
                &[&owner, &filter.agent, &before_at, &before_id, &limit],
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
                &format!("SELECT {COLUMNS} FROM notices WHERE owner = $1 AND id = $2 FOR UPDATE"),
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
                "UPDATE notices SET state = 'seen', acted_at = $3 \
                 WHERE owner = $1 AND ($2::TEXT IS NULL OR agent_id = $2) AND state = 'unseen'",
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

    async fn prune(&self, before: DateTime<Utc>) -> Result<u64> {
        let mut conn = self.pool.get().await?;
        let tx = conn.transaction().await?;
        tx.execute("DELETE FROM notice_keys WHERE until <= $1", &[&before])
            .await?;
        let gone = tx
            .execute("DELETE FROM notices WHERE created_at < $1", &[&before])
            .await?;
        tx.commit().await?;
        Ok(gone)
    }

    async fn people(&self) -> Result<Vec<(String, u64)>> {
        self.pool
            .get()
            .await?
            .query(
                "SELECT owner, count(*) FROM (SELECT owner FROM notices \
                   UNION ALL SELECT owner FROM notice_prefs) held GROUP BY owner",
                &[],
            )
            .await?
            .iter()
            .map(|row| {
                let held: i64 = row.get(1);
                Ok((row.get(0), u64::try_from(held).unwrap_or_default()))
            })
            .collect()
    }

    async fn held(&self, owner: &str) -> Result<u64> {
        let held: i64 = self
            .pool
            .get()
            .await?
            .query_one(
                "SELECT (SELECT count(*) FROM notices WHERE owner = $1) \
                   + (SELECT count(*) FROM notice_prefs WHERE owner = $1)",
                &[&owner],
            )
            .await?
            .get(0);
        Ok(u64::try_from(held).unwrap_or_default())
    }

    async fn reassign(&self, from: &str, into: &str) -> Result<()> {
        let mut conn = self.pool.get().await?;
        let tx = conn.transaction().await?;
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
        tx.commit().await?;
        Ok(())
    }

    async fn forget(&self, owner: &str) -> Result<()> {
        let mut conn = self.pool.get().await?;
        let tx = conn.transaction().await?;
        for table in ["notices", "notice_keys", "notice_prefs"] {
            tx.execute(&format!("DELETE FROM {table} WHERE owner = $1"), &[&owner])
                .await?;
        }
        tx.commit().await?;
        Ok(())
    }
}
