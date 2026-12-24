//! Where Slack reading is kept (schema `slackrules`): what each person lets
//! agents read in each workspace, when Slack asked Desk to leave a
//! workspace alone until, and the messages agents showed the person in
//! their chat, so Desk draws each from what was read, never from what a
//! model wrote. Their drafts and sending rules are kept beside them
//! ([`super::drafts`]). Every replica reads and writes the same rows.

use std::collections::BTreeMap;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use eyre::{Context, Result};
use tokio_postgres::types::Json;
use tokio_postgres::Row;
use uuid::Uuid;
use workforce_postgres::{
    MigrationRun, MigrationRunner, MigrationSet, PostgresConfig, PostgresError, PostgresPool,
};

use super::rules::{Channel, Reading};

/// The tables a person's own rows are in, by `person` and `team`.
const PERSONS_TABLES: [&str; 4] = ["reading", "quotes", "sending", "drafts"];

/// How many days a message shown in chat is kept after it was last read:
/// its card says it isn't kept any more after that.
pub const QUOTES_LAST_DAYS: i32 = 90;

// Own directory, never a subdir of another embed root: refinery's
// embed_migrations is recursive.
mod embedded {
    refinery::embed_migrations!("migrations_slack_rules");
}

struct Migrations;

#[async_trait]
impl MigrationRun for Migrations {
    async fn run(&self, client: &mut tokio_postgres::Client) -> Result<(), PostgresError> {
        workforce_postgres::run_embedded(embedded::migrations::runner(), client).await?;
        Ok(())
    }
}

/// A message an agent read and showed the person, as Desk draws it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Quote {
    pub id: Uuid,
    pub team: String,
    pub channel: String,
    pub ts: String,
    pub channel_name: Option<String>,
    pub author: String,
    pub body: String,
    pub permalink: String,
    pub direct: bool,
    pub mentions_me: bool,
    pub replies: i32,
}

impl Quote {
    /// The one id a person's message has, however often it is read.
    pub fn id_of(person: &str, team: &str, channel: &str, ts: &str) -> Uuid {
        Uuid::new_v5(
            &Uuid::NAMESPACE_OID,
            format!("slack\0{person}\0{team}\0{channel}\0{ts}").as_bytes(),
        )
    }
}

fn quote_of(row: &Row) -> Result<Quote> {
    Ok(Quote {
        id: row.try_get("id")?,
        team: row.try_get("team")?,
        channel: row.try_get("channel")?,
        ts: row.try_get("ts")?,
        channel_name: row.try_get("channel_name")?,
        author: row.try_get("author")?,
        body: row.try_get("body")?,
        permalink: row.try_get("permalink")?,
        direct: row.try_get("direct")?,
        mentions_me: row.try_get("mentions_me")?,
        replies: row.try_get("replies")?,
    })
}

pub struct PgSlackRules {
    pub(super) pool: PostgresPool,
}

impl PgSlackRules {
    pub const SCHEMA: &'static str = "slackrules";

    pub fn build_pool(config: &PostgresConfig) -> Result<PostgresPool, PostgresError> {
        PostgresPool::from_config_with_session_init(
            &config.small(),
            &["SET search_path TO slackrules, public"],
        )
    }

    pub async fn new(config: &PostgresConfig) -> Result<Self> {
        let pool = Self::build_pool(config).context("building the Slack reading pool")?;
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
        .context("running the Slack reading migrations")?;
        Ok(Self { pool })
    }

    /// What `person` lets agents read in `team`: nothing until they said.
    pub async fn reading(&self, person: &str, team: &str) -> Result<Reading> {
        let conn = self.pool.get().await?;
        let row = conn
            .query_opt(
                "SELECT dms, mentions, channels FROM reading WHERE person = $1 AND team = $2",
                &[&person, &team],
            )
            .await?;
        row.map_or(Ok(Reading::default()), |row| {
            Ok(Reading {
                dms: row.try_get("dms")?,
                mentions: row.try_get("mentions")?,
                channels: row.try_get::<_, Json<Vec<Channel>>>("channels")?.0,
            })
        })
    }

    /// Keeps what `person` lets agents read in `team` from now on.
    pub async fn keep_reading(&self, person: &str, team: &str, reading: &Reading) -> Result<()> {
        let conn = self.pool.get().await?;
        conn.execute(
            "INSERT INTO reading (person, team, dms, mentions, channels, updated_at) \
             VALUES ($1, $2, $3, $4, $5, now()) \
             ON CONFLICT (person, team) DO UPDATE SET dms = EXCLUDED.dms, \
                 mentions = EXCLUDED.mentions, channels = EXCLUDED.channels, \
                 updated_at = EXCLUDED.updated_at",
            &[
                &person,
                &team,
                &reading.dms,
                &reading.mentions,
                &Json(&reading.channels),
            ],
        )
        .await?;
        Ok(())
    }

    /// Until when Slack asked Desk not to call `method` in `team`, if it
    /// still does at `now`.
    pub async fn resting(
        &self,
        team: &str,
        method: &str,
        now: DateTime<Utc>,
    ) -> Result<Option<DateTime<Utc>>> {
        let conn = self.pool.get().await?;
        let row = conn
            .query_opt(
                "SELECT until FROM rests WHERE team = $1 AND method = $2 AND until > $3",
                &[&team, &method, &now],
            )
            .await?;
        Ok(row.map(|row| row.try_get("until")).transpose()?)
    }

    /// Slack asked Desk not to call `method` in `team` until `until`: no
    /// replica does, the latest such ask holding.
    pub async fn rest(&self, team: &str, method: &str, until: DateTime<Utc>) -> Result<()> {
        let conn = self.pool.get().await?;
        conn.execute(
            "INSERT INTO rests (team, method, until) VALUES ($1, $2, $3) \
             ON CONFLICT (team, method) DO UPDATE \
                 SET until = GREATEST(rests.until, EXCLUDED.until)",
            &[&team, &method, &until],
        )
        .await?;
        Ok(())
    }

    /// Keeps `quotes`, read for `person`: one row each message, the newest
    /// read of it. Those not read again in [`QUOTES_LAST_DAYS`] days go.
    pub async fn keep_quotes(&self, person: &str, quotes: &[Quote]) -> Result<()> {
        if quotes.is_empty() {
            return Ok(());
        }
        let mut conn = self.pool.get().await?;
        let tx = conn.transaction().await?;
        tx.execute(
            "DELETE FROM quotes WHERE person = $1 AND kept_at < now() - make_interval(days => $2)",
            &[&person, &QUOTES_LAST_DAYS],
        )
        .await?;
        let statement = tx
            .prepare(
                "INSERT INTO quotes (id, person, team, channel, ts, channel_name, author, body, \
                     permalink, direct, mentions_me, replies, kept_at) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, now()) \
                 ON CONFLICT (id) DO UPDATE SET channel_name = EXCLUDED.channel_name, \
                     author = EXCLUDED.author, body = EXCLUDED.body, \
                     permalink = EXCLUDED.permalink, direct = EXCLUDED.direct, \
                     mentions_me = EXCLUDED.mentions_me, replies = EXCLUDED.replies, \
                     kept_at = EXCLUDED.kept_at",
            )
            .await?;
        for q in quotes {
            tx.execute(
                &statement,
                &[
                    &q.id,
                    &person,
                    &q.team,
                    &q.channel,
                    &q.ts,
                    &q.channel_name,
                    &q.author,
                    &q.body,
                    &q.permalink,
                    &q.direct,
                    &q.mentions_me,
                    &q.replies,
                ],
            )
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// `person`'s message `id`, as it was last read.
    pub async fn quote(&self, person: &str, id: Uuid) -> Result<Option<Quote>> {
        let conn = self.pool.get().await?;
        conn.query_opt(
            "SELECT * FROM quotes WHERE id = $1 AND person = $2",
            &[&id, &person],
        )
        .await?
        .as_ref()
        .map(quote_of)
        .transpose()
    }

    /// Removes what `person` let agents read in `team` and the messages
    /// kept for them there: they signed out of it.
    pub async fn forget_team(&self, person: &str, team: &str) -> Result<u64> {
        let mut conn = self.pool.get().await?;
        let tx = conn.transaction().await?;
        let mut gone = 0;
        for table in PERSONS_TABLES {
            gone += tx
                .execute(
                    &format!("DELETE FROM {table} WHERE person = $1 AND team = $2"),
                    &[&person, &team],
                )
                .await?;
        }
        tx.commit().await?;
        Ok(gone)
    }

    /// What of `person`'s is kept, as their holdings say it.
    pub async fn held(&self, person: &str) -> Result<Vec<String>> {
        let conn = self.pool.get().await?;
        let teams: Vec<String> = conn
            .query(
                "SELECT team FROM reading WHERE person = $1 ORDER BY team",
                &[&person],
            )
            .await?
            .iter()
            .map(|row| row.try_get(0))
            .collect::<Result<_, _>>()?;
        let count = |table: &'static str| {
            let conn = &conn;
            async move {
                let n: i64 = conn
                    .query_one(
                        &format!("SELECT count(*) FROM {table} WHERE person = $1"),
                        &[&person],
                    )
                    .await?
                    .try_get(0)?;
                eyre::Ok(n)
            }
        };
        let quotes = count("quotes").await?;
        let rules = count("sending").await?;
        let drafts = count("drafts").await?;
        Ok(teams
            .into_iter()
            .map(|team| format!("what agents may read in Slack workspace {team}"))
            .chain((quotes > 0).then(|| format!("{quotes} Slack messages shown in chat")))
            .chain((rules > 0).then(|| format!("{rules} rules for posting to Slack")))
            .chain((drafts > 0).then(|| format!("{drafts} Slack drafts")))
            .collect())
    }

    /// For everyone with anything kept, how much.
    pub async fn holders(&self) -> Result<BTreeMap<String, usize>> {
        let conn = self.pool.get().await?;
        conn.query(
            "SELECT person, count(*) FROM (SELECT person FROM reading \
                 UNION ALL SELECT person FROM quotes \
                 UNION ALL SELECT person FROM sending \
                 UNION ALL SELECT person FROM drafts) held GROUP BY person",
            &[],
        )
        .await?
        .iter()
        .map(|row| -> Result<(String, usize)> {
            let held: i64 = row.try_get(1)?;
            Ok((row.try_get(0)?, usize::try_from(held).unwrap_or_default()))
        })
        .collect()
    }

    /// Removes everything of `person`'s.
    pub async fn forget(&self, person: &str) -> Result<u64> {
        let mut conn = self.pool.get().await?;
        let tx = conn.transaction().await?;
        let mut gone = 0;
        for table in PERSONS_TABLES {
            gone += tx
                .execute(
                    &format!("DELETE FROM {table} WHERE person = $1"),
                    &[&person],
                )
                .await?;
        }
        tx.commit().await?;
        Ok(gone)
    }
}

#[cfg(test)]
mod tests {
    use chrono::Duration;
    use workforce_postgres::test_support::with_test_pool;

    use super::*;

    fn quote(person: &str, team: &str, ts: &str, body: &str) -> Quote {
        Quote {
            id: Quote::id_of(person, team, "C011", ts),
            team: team.into(),
            channel: "C011".into(),
            ts: ts.into(),
            channel_name: Some("ops".into()),
            author: "Sam".into(),
            body: body.into(),
            permalink: format!("https://acme.slack.com/archives/C011/p{ts}"),
            direct: false,
            mentions_me: false,
            replies: 0,
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn reading_rules_rests_and_quotes_are_each_persons_until_forgotten() {
        with_test_pool(PgSlackRules::build_pool, |pool| async move {
            let store = PgSlackRules::with_pool(pool).await.unwrap();
            assert_eq!(
                store.reading("ann", "T1").await.unwrap(),
                Reading::default()
            );
            let rules = Reading {
                dms: true,
                mentions: false,
                channels: vec![Channel {
                    id: "C011".into(),
                    name: "ops".into(),
                }],
            };
            store.keep_reading("ann", "T1", &rules).await.unwrap();
            store.keep_reading("ann", "T1", &rules).await.unwrap();
            assert_eq!(store.reading("ann", "T1").await.unwrap(), rules);
            assert_eq!(
                store.reading("bo", "T1").await.unwrap(),
                Reading::default(),
                "another person's"
            );

            let now = Utc::now();
            let search = "search.messages";
            assert_eq!(store.resting("T1", search, now).await.unwrap(), None);
            store
                .rest("T1", search, now + Duration::seconds(30))
                .await
                .unwrap();
            store
                .rest("T1", search, now + Duration::seconds(5))
                .await
                .unwrap();
            let until = store.resting("T1", search, now).await.unwrap().unwrap();
            assert!(until > now + Duration::seconds(25), "the latest ask holds");
            assert_eq!(
                store
                    .resting("T1", search, now + Duration::seconds(31))
                    .await
                    .unwrap(),
                None
            );
            assert_eq!(
                store.resting("T1", "users.info", now).await.unwrap(),
                None,
                "another method"
            );
            assert_eq!(
                store.resting("T2", search, now).await.unwrap(),
                None,
                "another workspace"
            );

            let first = quote("ann", "T1", "1700.000100", "first");
            store
                .keep_quotes("ann", std::slice::from_ref(&first))
                .await
                .unwrap();
            let again = Quote {
                body: "edited".into(),
                ..first.clone()
            };
            store
                .keep_quotes("ann", std::slice::from_ref(&again))
                .await
                .unwrap();
            assert_eq!(store.quote("ann", first.id).await.unwrap(), Some(again));
            assert_eq!(store.quote("bo", first.id).await.unwrap(), None);
            store
                .keep_quotes("ann", &[quote("ann", "T2", "1700.000200", "other")])
                .await
                .unwrap();
            store
                .keep_quotes("bo", &[quote("bo", "T1", "1700.000100", "bo's")])
                .await
                .unwrap();

            assert_eq!(
                store.holders().await.unwrap(),
                BTreeMap::from([("ann".to_string(), 3), ("bo".to_string(), 1)])
            );
            assert_eq!(store.held("ann").await.unwrap().len(), 2);
            assert_eq!(store.forget_team("ann", "T1").await.unwrap(), 2);
            assert_eq!(
                store.reading("ann", "T1").await.unwrap(),
                Reading::default()
            );
            assert_eq!(store.quote("ann", first.id).await.unwrap(), None);
            assert_eq!(store.forget("ann").await.unwrap(), 1);
            assert_eq!(store.holders().await.unwrap().len(), 1, "bo's stay");
        })
        .await;
    }
}
