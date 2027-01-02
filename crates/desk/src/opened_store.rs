//! The pull requests each session opened, in Postgres
//! (`session_opened_pulls`, VEL-215): every one of them, kept past a removal
//! as `session_pulls` is, so an Undo brings the session back with them.

use eyre::Result;
use uuid::Uuid;

use crate::plan::PrRef;
use crate::store::DeskStore;

impl DeskStore {
    /// Keeps that `session` opened `pr`.
    pub async fn opened_pull_put(&self, session: Uuid, pr: &PrRef) -> Result<()> {
        let client = self.pool().get().await?;
        client
            .execute(
                "INSERT INTO session_opened_pulls (session_id, owner, repo, number) \
                 VALUES ($1, $2, $3, $4) ON CONFLICT DO NOTHING",
                &[&session, &pr.owner, &pr.repo, &pr.number],
            )
            .await?;
        Ok(())
    }

    /// Every pull request `session` is kept as having opened.
    pub async fn opened_pulls(&self, session: Uuid) -> Result<Vec<PrRef>> {
        let client = self.pool().get().await?;
        client
            .query(
                "SELECT owner, repo, number FROM session_opened_pulls \
                 WHERE session_id = $1 ORDER BY owner, repo, number",
                &[&session],
            )
            .await?
            .iter()
            .map(|r| {
                Ok(PrRef {
                    owner: r.try_get(0)?,
                    repo: r.try_get(1)?,
                    number: r.try_get(2)?,
                })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use workforce_postgres::test_support::with_test_pool;

    use super::*;

    #[tokio::test]
    async fn every_pull_request_a_session_opened_is_kept_once() {
        with_test_pool(crate::store::build_pool, |pool| async move {
            let store = DeskStore::with_pool(pool).await.unwrap();
            let s = Uuid::new_v4();
            for n in 1..=8 {
                let pr = PrRef::new("acme", "web", n);
                store.opened_pull_put(s, &pr).await.unwrap();
                store.opened_pull_put(s, &pr).await.unwrap();
            }
            assert_eq!(store.opened_pulls(s).await.unwrap().len(), 8);
            assert!(store.opened_pulls(Uuid::new_v4()).await.unwrap().is_empty());
        })
        .await;
    }
}
