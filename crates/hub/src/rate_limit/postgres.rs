//! [`SharedBuckets`] in the `rate_limits` schema: a decision holds its row's
//! lock, so instances racing over one key take turns, and time is the
//! database's, so they agree on when a lockout ends.

use async_trait::async_trait;
use eyre::{Context, Result};
use tokio_postgres::Row;
use workforce_postgres::{
    MigrationRun, MigrationRunner, MigrationSet, PostgresConfig, PostgresError, PostgresPool,
};

use super::buckets::{Bucket, BucketId, Decide, Decision, Moment, SharedBuckets, Verdict};

// Own directory, never a subdir of another embed root — refinery's
// embed_migrations is recursive.
mod embedded {
    refinery::embed_migrations!("migrations_rate_limits");
}

struct Migrations;

#[async_trait]
impl MigrationRun for Migrations {
    async fn run(&self, client: &mut tokio_postgres::Client) -> Result<(), PostgresError> {
        workforce_postgres::run_embedded(embedded::migrations::runner(), client).await?;
        Ok(())
    }
}

const SEARCH_PATH: &str = "SET search_path TO rate_limits, public";

pub struct PostgresBuckets {
    pool: PostgresPool,
}

impl PostgresBuckets {
    pub const SCHEMA: &'static str = "rate_limits";

    pub fn build_pool(config: &PostgresConfig) -> Result<PostgresPool, PostgresError> {
        PostgresPool::from_config_with_session_init(&config.small(), &[SEARCH_PATH])
    }

    /// The pool requests use. The database gives up on a statement before the
    /// request that sent it does, so none is left running on a connection the
    /// next request takes. A commit doesn't wait for the disk: a crash of the
    /// database may forget the last moment's attempts, never corrupt them.
    fn build_request_pool(config: &PostgresConfig) -> Result<PostgresPool, PostgresError> {
        PostgresPool::from_config_with_session_init(
            &config.small(),
            &[
                SEARCH_PATH,
                "SET synchronous_commit TO off",
                "SET lock_timeout TO '400ms'",
                "SET statement_timeout TO '400ms'",
                "SET idle_in_transaction_session_timeout TO '2s'",
            ],
        )
    }

    pub async fn new(config: &PostgresConfig) -> Result<Self> {
        Self::with_pool(Self::build_pool(config).context("building rate limits pool")?).await?;
        Ok(Self {
            pool: Self::build_request_pool(config).context("building rate limits request pool")?,
        })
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
        .context("running rate limit migrations")?;
        Ok(Self { pool })
    }
}

fn bucket(row: &Row) -> Result<Bucket> {
    Ok(Bucket {
        times: row
            .try_get::<_, Vec<i64>>("times")?
            .into_iter()
            .map(Moment)
            .collect(),
        strikes: u32::try_from(row.try_get::<_, i64>("strikes")?)?,
        locked_until: row.try_get::<_, Option<i64>>("locked_until")?.map(Moment),
    })
}

#[async_trait]
impl SharedBuckets for PostgresBuckets {
    async fn read(&self, id: &BucketId) -> Result<(Option<Bucket>, Moment)> {
        let row = self
            .pool
            .get()
            .await?
            .query_one(
                "SELECT b.key IS NOT NULL AS held, b.times, b.strikes, b.locked_until, \
                        (extract(epoch FROM clock_timestamp()) * 1000000)::bigint AS now \
                 FROM (SELECT) AS one \
                 LEFT JOIN buckets b ON b.kind = $1 AND b.key = $2",
                &[&id.kind, &id.key.as_slice()],
            )
            .await?;
        let held = row
            .try_get::<_, bool>("held")?
            .then(|| bucket(&row))
            .transpose()?;
        Ok((held, Moment(row.try_get("now")?)))
    }

    async fn update(&self, id: &BucketId, decide: &Decide<'_>) -> Result<Verdict> {
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await?;
        // Writing the row, new or not, is what takes its lock.
        let row = tx
            .query_one(
                "INSERT INTO buckets (kind, key, expires_at) VALUES ($1, $2, 0) \
                 ON CONFLICT (kind, key) DO UPDATE SET expires_at = buckets.expires_at \
                 RETURNING times, strikes, locked_until, \
                           (extract(epoch FROM clock_timestamp()) * 1000000)::bigint AS now",
                &[&id.kind, &id.key.as_slice()],
            )
            .await?;
        let Decision { keep, verdict } = decide(bucket(&row)?, Moment(row.try_get("now")?));
        match keep {
            Some((bucket, Moment(expires_at))) => {
                let times: Vec<i64> = bucket.times.iter().map(|Moment(at)| *at).collect();
                tx.execute(
                    "UPDATE buckets SET times = $3, strikes = $4, locked_until = $5, \
                                        expires_at = $6 \
                     WHERE kind = $1 AND key = $2",
                    &[
                        &id.kind,
                        &id.key.as_slice(),
                        &times,
                        &i64::from(bucket.strikes),
                        &bucket.locked_until.map(|Moment(at)| at),
                        &expires_at,
                    ],
                )
                .await?;
                tx.commit().await?;
            }
            None => tx.rollback().await?,
        }
        Ok(verdict)
    }

    async fn forget(&self, id: &BucketId) -> Result<()> {
        self.pool
            .get()
            .await?
            .execute(
                "DELETE FROM buckets WHERE kind = $1 AND key = $2",
                &[&id.kind, &id.key.as_slice()],
            )
            .await?;
        Ok(())
    }

    async fn sweep(&self) -> Result<()> {
        let mut client = self.pool.get().await?;
        let tx = client.transaction().await?;
        tx.batch_execute("SET LOCAL statement_timeout TO '20s'")
            .await?;
        tx.execute(
            "DELETE FROM buckets \
             WHERE expires_at <= (extract(epoch FROM clock_timestamp()) * 1000000)::bigint",
            &[],
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }
}
