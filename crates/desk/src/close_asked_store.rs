//! A close the person asked a boss for, of a session in the middle of a
//! turn, in Postgres (`session_close_asked`, DW-868): it is taken once,
//! by whichever hub sees the turn end first, so it closes once and a
//! restart never drops it.

use chrono::{DateTime, Utc};
use eyre::Result;
use uuid::Uuid;

use crate::store::DeskStore;

/// A close waiting for its session's turn to end.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloseAsked {
    pub session: Uuid,
    pub boss: String,
    /// Why, in the boss's words: the person's ask.
    pub why: String,
    pub asked_at: DateTime<Utc>,
    /// It waits for the whole turn to end, not just its tool call: a
    /// cleanup's.
    pub whole_turn: bool,
}

impl CloseAsked {
    fn of(r: &tokio_postgres::Row) -> Result<Self> {
        Ok(Self {
            session: r.try_get(0)?,
            boss: r.try_get(1)?,
            why: r.try_get(2)?,
            asked_at: r.try_get(3)?,
            whole_turn: r.try_get(4)?,
        })
    }
}

impl DeskStore {
    /// Keeps `asked`: that its boss closes its session once its tool call
    /// ends, or its whole turn: the newest ask replaces the one kept, but a
    /// close kept for when a tool call ends never waits for the whole turn,
    /// and its `asked_at` is the newest of the two asks'. Its `asked_at` is
    /// the hub's clock, as the person's input is told by.
    pub async fn close_asked_put(&self, asked: &CloseAsked) -> Result<()> {
        let client = self.pool().get().await?;
        client
            .execute(
                "INSERT INTO session_close_asked (session_id, boss, why, asked_at, whole_turn) \
                 VALUES ($1, $2, $3, $4, $5) ON CONFLICT (session_id) DO UPDATE \
                 SET boss = EXCLUDED.boss, why = EXCLUDED.why, \
                 asked_at = GREATEST(session_close_asked.asked_at, EXCLUDED.asked_at), \
                 whole_turn = session_close_asked.whole_turn AND EXCLUDED.whole_turn",
                &[
                    &asked.session,
                    &asked.boss,
                    &asked.why,
                    &asked.asked_at,
                    &asked.whole_turn,
                ],
            )
            .await?;
        Ok(())
    }

    /// Every close waiting for its turn to end.
    pub async fn close_asked_all(&self) -> Result<Vec<CloseAsked>> {
        let client = self.pool().get().await?;
        client
            .query(
                "SELECT session_id, boss, why, asked_at, whole_turn FROM session_close_asked \
                 ORDER BY asked_at",
                &[],
            )
            .await?
            .iter()
            .map(CloseAsked::of)
            .collect()
    }

    /// Takes `session`'s waiting close, if it is still there: only one
    /// taker gets it.
    pub async fn close_asked_take(&self, session: Uuid) -> Result<Option<CloseAsked>> {
        let client = self.pool().get().await?;
        client
            .query_opt(
                "DELETE FROM session_close_asked WHERE session_id = $1 \
                 RETURNING session_id, boss, why, asked_at, whole_turn",
                &[&session],
            )
            .await?
            .as_ref()
            .map(CloseAsked::of)
            .transpose()
    }
}

#[cfg(test)]
mod tests {
    use workforce_postgres::test_support::with_test_pool;

    use super::*;

    #[tokio::test]
    async fn a_close_asked_is_kept_replaced_and_taken_once() {
        with_test_pool(crate::store::build_pool, |pool| async move {
            let store = DeskStore::with_pool(pool).await.unwrap();
            let s = Uuid::new_v4();
            assert!(store.close_asked_all().await.unwrap().is_empty());
            let asked = |why: &str, whole_turn| CloseAsked {
                session: s,
                boss: "desk".into(),
                why: why.into(),
                asked_at: Utc::now(),
                whole_turn,
            };
            store
                .close_asked_put(&asked("clean up", true))
                .await
                .unwrap();
            store
                .close_asked_put(&asked("close it", false))
                .await
                .unwrap();
            let all = store.close_asked_all().await.unwrap();
            assert_eq!(all.len(), 1);
            assert_eq!(all[0].why, "close it");
            assert!(!all[0].whole_turn);
            store
                .close_asked_put(&asked("clean up again", true))
                .await
                .unwrap();
            let all = store.close_asked_all().await.unwrap();
            assert_eq!(all[0].why, "clean up again");
            assert!(!all[0].whole_turn, "a named close never waits longer");
            let newest = all[0].asked_at;
            store
                .close_asked_put(&CloseAsked {
                    asked_at: newest - chrono::Duration::hours(1),
                    ..asked("an older ask", true)
                })
                .await
                .unwrap();
            let all = store.close_asked_all().await.unwrap();
            assert_eq!(all[0].asked_at, newest, "the newest ask is kept");
            let (a, b) = tokio::join!(store.close_asked_take(s), store.close_asked_take(s));
            assert_eq!(
                [a.unwrap(), b.unwrap()].iter().flatten().count(),
                1,
                "taken once"
            );
            assert!(store.close_asked_all().await.unwrap().is_empty());
        })
        .await;
    }
}
