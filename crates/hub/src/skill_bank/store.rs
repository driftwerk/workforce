//! Where skills' bank grants are kept: per person and skill, with the
//! accounts ticked, and each read's metadata.

use std::collections::BTreeMap;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use eyre::Result;
use serde::{Deserialize, Serialize};
use workforce_skills::adapters::bank::scope::AccountRef;

/// One account a person ticked, with how their card named it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TickedAccount {
    pub connection: String,
    pub account: String,
    pub label: String,
}

/// A person's grant letting a skill read the accounts they ticked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Grant {
    pub skill: String,
    #[serde(skip)]
    pub contract: String,
    pub accounts: Vec<TickedAccount>,
    pub granted_at: DateTime<Utc>,
    pub last_read_at: Option<DateTime<Utc>>,
}

#[async_trait]
pub trait BankGrants: Send + Sync {
    /// `person` lets `skill`, as its contract `contract` says, read
    /// `accounts`, in place of what they let it read before.
    async fn grant(
        &self,
        person: &str,
        skill: &str,
        contract: &str,
        accounts: &[TickedAccount],
    ) -> Result<()>;
    /// `person`'s grant for `skill`, if they hold one.
    async fn held(&self, person: &str, skill: &str) -> Result<Option<Grant>>;
    /// Every grant `person` holds, by skill.
    async fn of(&self, person: &str) -> Result<Vec<Grant>>;
    /// Withdraws `person`'s grant for `skill`; whether there was one.
    async fn revoke(&self, person: &str, skill: &str) -> Result<bool>;
    /// Who holds a grant for `skill`.
    async fn holders(&self, skill: &str) -> Result<Vec<String>>;
    /// Withdraws everyone's grant for `skill`; how many went.
    async fn forget_skill(&self, skill: &str) -> Result<u64>;
    /// Notes that `skill`'s call of `tool` read `account` for `person`.
    async fn note_read(
        &self,
        person: &str,
        skill: &str,
        account: &AccountRef,
        tool: &str,
    ) -> Result<()>;
    /// Everyone holding a grant or a noted read, with how many they hold.
    async fn people(&self) -> Result<BTreeMap<String, usize>>;
    /// Deletes `person`'s grants and the reads noted for them; how many went.
    async fn forget_person(&self, person: &str) -> Result<u64>;
}

/// Grants kept in memory, for tests and a hub without Postgres's tests.
#[derive(Default)]
pub struct MemoryBankGrants {
    grants: parking_lot::Mutex<BTreeMap<(String, String), Grant>>,
}

#[async_trait]
impl BankGrants for MemoryBankGrants {
    async fn grant(
        &self,
        person: &str,
        skill: &str,
        contract: &str,
        accounts: &[TickedAccount],
    ) -> Result<()> {
        self.grants.lock().insert(
            (person.to_string(), skill.to_string()),
            Grant {
                skill: skill.to_string(),
                contract: contract.to_string(),
                accounts: accounts.to_vec(),
                granted_at: Utc::now(),
                last_read_at: None,
            },
        );
        Ok(())
    }

    async fn held(&self, person: &str, skill: &str) -> Result<Option<Grant>> {
        Ok(self
            .grants
            .lock()
            .get(&(person.to_string(), skill.to_string()))
            .cloned())
    }

    async fn of(&self, person: &str) -> Result<Vec<Grant>> {
        Ok(self
            .grants
            .lock()
            .iter()
            .filter(|((holder, _), _)| holder == person)
            .map(|(_, grant)| grant.clone())
            .collect())
    }

    async fn revoke(&self, person: &str, skill: &str) -> Result<bool> {
        Ok(self
            .grants
            .lock()
            .remove(&(person.to_string(), skill.to_string()))
            .is_some())
    }

    async fn holders(&self, skill: &str) -> Result<Vec<String>> {
        Ok(self
            .grants
            .lock()
            .keys()
            .filter(|(_, held)| held == skill)
            .map(|(person, _)| person.clone())
            .collect())
    }

    async fn forget_skill(&self, skill: &str) -> Result<u64> {
        let mut grants = self.grants.lock();
        let before = grants.len();
        grants.retain(|(_, held), _| held != skill);
        Ok((before - grants.len()) as u64)
    }

    async fn note_read(
        &self,
        person: &str,
        skill: &str,
        _account: &AccountRef,
        _tool: &str,
    ) -> Result<()> {
        if let Some(grant) = self
            .grants
            .lock()
            .get_mut(&(person.to_string(), skill.to_string()))
        {
            grant.last_read_at = Some(Utc::now());
        }
        Ok(())
    }

    async fn people(&self) -> Result<BTreeMap<String, usize>> {
        Ok(self
            .grants
            .lock()
            .keys()
            .fold(BTreeMap::new(), |mut people, (person, _)| {
                *people.entry(person.clone()).or_insert(0) += 1;
                people
            }))
    }

    async fn forget_person(&self, person: &str) -> Result<u64> {
        let mut grants = self.grants.lock();
        let before = grants.len();
        grants.retain(|(holder, _), _| holder != person);
        Ok((before - grants.len()) as u64)
    }
}

#[cfg(feature = "postgres")]
pub use pg::PgBankGrants;

#[cfg(feature = "postgres")]
mod pg {
    use async_trait::async_trait;
    use eyre::{Context, Result};
    use tokio_postgres::Row;
    use workforce_postgres::{
        MigrationRun, MigrationRunner, MigrationSet, PostgresConfig, PostgresError, PostgresPool,
    };
    use workforce_skills::adapters::bank::scope::AccountRef;

    use std::collections::BTreeMap;

    use super::{BankGrants, Grant, TickedAccount};

    // Own directory, never a subdir of another embed root: refinery's
    // embed_migrations is recursive.
    mod embedded {
        refinery::embed_migrations!("migrations_skill_bank");
    }

    struct Migrations;

    #[async_trait]
    impl MigrationRun for Migrations {
        async fn run(&self, client: &mut tokio_postgres::Client) -> Result<(), PostgresError> {
            workforce_postgres::run_embedded(embedded::migrations::runner(), client).await?;
            Ok(())
        }
    }

    pub struct PgBankGrants {
        pool: PostgresPool,
    }

    impl PgBankGrants {
        pub const SCHEMA: &'static str = "skill_bank";

        pub fn build_pool(config: &PostgresConfig) -> Result<PostgresPool, PostgresError> {
            PostgresPool::from_config_with_session_init(
                &config.small(),
                &["SET search_path TO skill_bank, public"],
            )
        }

        pub async fn new(config: &PostgresConfig) -> Result<Self> {
            let pool = Self::build_pool(config).context("building the skill bank grants pool")?;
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
            .context("running the skill bank grants migrations")?;
            Ok(Self { pool })
        }
    }

    const GRANTS: &str = "SELECT g.skill, g.contract, g.accounts, g.granted_at, \
         (SELECT max(r.read_at) FROM reads r WHERE r.person = g.person AND r.skill = g.skill) \
           AS last_read_at \
         FROM grants g WHERE g.person = $1";

    fn grant_of(row: &Row) -> Result<Grant> {
        let accounts: serde_json::Value = row.try_get("accounts")?;
        Ok(Grant {
            skill: row.try_get("skill")?,
            contract: row.try_get("contract")?,
            accounts: serde_json::from_value(accounts).context("a grant's accounts")?,
            granted_at: row.try_get("granted_at")?,
            last_read_at: row.try_get("last_read_at")?,
        })
    }

    #[async_trait]
    impl BankGrants for PgBankGrants {
        async fn grant(
            &self,
            person: &str,
            skill: &str,
            contract: &str,
            accounts: &[TickedAccount],
        ) -> Result<()> {
            let accounts = serde_json::to_value(accounts)?;
            self.pool
                .get()
                .await?
                .execute(
                    "INSERT INTO grants (person, skill, contract, accounts, granted_at) \
                     VALUES ($1, $2, $3, $4, now()) \
                     ON CONFLICT (person, skill) DO UPDATE SET \
                       contract = EXCLUDED.contract, accounts = EXCLUDED.accounts, \
                       granted_at = EXCLUDED.granted_at",
                    &[&person, &skill, &contract, &accounts],
                )
                .await?;
            Ok(())
        }

        async fn held(&self, person: &str, skill: &str) -> Result<Option<Grant>> {
            self.pool
                .get()
                .await?
                .query_opt(&format!("{GRANTS} AND g.skill = $2"), &[&person, &skill])
                .await?
                .as_ref()
                .map(grant_of)
                .transpose()
        }

        async fn of(&self, person: &str) -> Result<Vec<Grant>> {
            self.pool
                .get()
                .await?
                .query(&format!("{GRANTS} ORDER BY g.skill"), &[&person])
                .await?
                .iter()
                .map(grant_of)
                .collect()
        }

        async fn revoke(&self, person: &str, skill: &str) -> Result<bool> {
            let removed = self
                .pool
                .get()
                .await?
                .execute(
                    "DELETE FROM grants WHERE person = $1 AND skill = $2",
                    &[&person, &skill],
                )
                .await?;
            Ok(removed == 1)
        }

        async fn holders(&self, skill: &str) -> Result<Vec<String>> {
            Ok(self
                .pool
                .get()
                .await?
                .query("SELECT person FROM grants WHERE skill = $1", &[&skill])
                .await?
                .iter()
                .map(|row| row.get(0))
                .collect())
        }

        async fn forget_skill(&self, skill: &str) -> Result<u64> {
            Ok(self
                .pool
                .get()
                .await?
                .execute("DELETE FROM grants WHERE skill = $1", &[&skill])
                .await?)
        }

        async fn note_read(
            &self,
            person: &str,
            skill: &str,
            account: &AccountRef,
            tool: &str,
        ) -> Result<()> {
            self.pool
                .get()
                .await?
                .execute(
                    "INSERT INTO reads (person, skill, connection, account, tool, read_at) \
                     VALUES ($1, $2, $3, $4, $5, now())",
                    &[
                        &person,
                        &skill,
                        &account.connection,
                        &account.account,
                        &tool,
                    ],
                )
                .await?;
            Ok(())
        }

        async fn people(&self) -> Result<BTreeMap<String, usize>> {
            self.pool
                .get()
                .await?
                .query(
                    "SELECT person, count(*) FROM (SELECT person FROM grants \
                         UNION ALL SELECT person FROM reads) held GROUP BY person",
                    &[],
                )
                .await?
                .iter()
                .map(|row| -> Result<(String, usize)> {
                    let held: i64 = row.try_get(1)?;
                    Ok((row.try_get(0)?, usize::try_from(held).unwrap_or(usize::MAX)))
                })
                .collect()
        }

        async fn forget_person(&self, person: &str) -> Result<u64> {
            let mut client = self.pool.get().await?;
            let tx = client.transaction().await?;
            let grants = tx
                .execute("DELETE FROM grants WHERE person = $1", &[&person])
                .await?;
            let reads = tx
                .execute("DELETE FROM reads WHERE person = $1", &[&person])
                .await?;
            tx.commit().await?;
            Ok(grants + reads)
        }
    }

    #[cfg(test)]
    mod tests {
        use workforce_postgres::test_support::with_test_pool;

        use super::*;

        fn ticked(account: &str) -> TickedAccount {
            TickedAccount {
                connection: "natwest".into(),
                account: account.into(),
                label: format!("Current •••• {account}"),
            }
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn a_grant_is_one_persons_for_one_skill_until_revoked() {
            with_test_pool(PgBankGrants::build_pool, |pool| async move {
                let store = PgBankGrants::with_pool(pool).await.unwrap();
                assert_eq!(store.held("alice", "expenses").await.unwrap(), None);
                store
                    .grant("alice", "expenses", "c1", &[ticked("1")])
                    .await
                    .unwrap();
                store
                    .grant("alice", "expenses", "c2", &[ticked("1"), ticked("2")])
                    .await
                    .unwrap();
                store
                    .grant("bob", "expenses", "c2", &[ticked("9")])
                    .await
                    .unwrap();
                let held = store.held("alice", "expenses").await.unwrap().unwrap();
                assert_eq!(held.contract, "c2", "a new grant replaces the old");
                assert_eq!(held.accounts, [ticked("1"), ticked("2")]);
                assert_eq!(held.last_read_at, None);
                store
                    .note_read(
                        "alice",
                        "expenses",
                        &AccountRef::new("natwest", "1"),
                        "bank.transactions",
                    )
                    .await
                    .unwrap();
                let listed = store.of("alice").await.unwrap();
                assert_eq!(listed.len(), 1);
                assert!(listed[0].last_read_at.is_some());
                let mut holders = store.holders("expenses").await.unwrap();
                holders.sort();
                assert_eq!(holders, ["alice", "bob"]);
                assert!(!store.revoke("carol", "expenses").await.unwrap());
                assert!(store.revoke("alice", "expenses").await.unwrap());
                assert_eq!(store.held("alice", "expenses").await.unwrap(), None);
                assert_eq!(store.forget_skill("expenses").await.unwrap(), 1);
                assert!(store.holders("expenses").await.unwrap().is_empty());
            })
            .await;
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn a_person_who_goes_takes_their_grants_and_reads_with_them() {
            with_test_pool(PgBankGrants::build_pool, |pool| async move {
                let store = PgBankGrants::with_pool(pool).await.unwrap();
                for (person, skill) in [
                    ("alice", "expenses"),
                    ("alice", "budget"),
                    ("bob", "expenses"),
                ] {
                    store
                        .grant(person, skill, "c1", &[ticked("1")])
                        .await
                        .unwrap();
                }
                store
                    .note_read(
                        "alice",
                        "expenses",
                        &AccountRef::new("natwest", "1"),
                        "bank.transactions",
                    )
                    .await
                    .unwrap();
                assert_eq!(
                    store.people().await.unwrap(),
                    BTreeMap::from([("alice".to_string(), 3), ("bob".to_string(), 1)])
                );
                assert_eq!(store.forget_person("alice").await.unwrap(), 3);
                assert!(store.of("alice").await.unwrap().is_empty());
                assert_eq!(
                    store.people().await.unwrap(),
                    BTreeMap::from([("bob".to_string(), 1)])
                );
            })
            .await;
        }
    }
}
