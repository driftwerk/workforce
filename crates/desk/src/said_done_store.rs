//! A boss's word that a session it runs finished its work, in Postgres
//! (`session_said_done`, DW-860): the closer reads it again after the hub
//! starts, so what was judged done just before a restart still closes.

use chrono::{DateTime, Utc};
use eyre::Result;
use uuid::Uuid;

use crate::store::DeskStore;

/// What a boss said of a session's finished turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SaidDone {
    pub boss: String,
    /// Why its work is done, in the boss's words.
    pub why: String,
    /// When the turn it was said of ended: the session's `updated_at` then.
    pub turn_at: DateTime<Utc>,
}

impl SaidDone {
    /// Whether it still holds for a session last changed at `updated_at`:
    /// nothing has happened in it since that turn ended (the stored time is
    /// at Postgres's microsecond, so a hair later is the same moment).
    pub fn holds_at(&self, updated_at: DateTime<Utc>) -> bool {
        updated_at - self.turn_at < chrono::Duration::milliseconds(1)
    }
}

impl DeskStore {
    /// Keeps that `boss` judged `session`'s turn that ended at `turn_at`
    /// done, for `why`: the newest word replaces the one kept.
    pub async fn said_done_put(
        &self,
        session: Uuid,
        boss: &str,
        why: &str,
        turn_at: DateTime<Utc>,
    ) -> Result<()> {
        let client = self.pool().get().await?;
        client
            .execute(
                "INSERT INTO session_said_done (session_id, boss, why, turn_at) \
                 VALUES ($1, $2, $3, $4) \
                 ON CONFLICT (session_id) DO UPDATE \
                 SET boss = EXCLUDED.boss, why = EXCLUDED.why, \
                 turn_at = EXCLUDED.turn_at, said_at = now()",
                &[
                    &session,
                    &boss,
                    &workforce_common::financial::masked_text(why),
                    &turn_at,
                ],
            )
            .await?;
        Ok(())
    }

    /// What was said of `session`'s work being done, if anything was.
    pub async fn said_done_of(&self, session: Uuid) -> Result<Option<SaidDone>> {
        let client = self.pool().get().await?;
        client
            .query_opt(
                "SELECT boss, why, turn_at FROM session_said_done WHERE session_id = $1",
                &[&session],
            )
            .await?
            .map(|r| {
                Ok(SaidDone {
                    boss: r.try_get(0)?,
                    why: r.try_get(1)?,
                    turn_at: r.try_get(2)?,
                })
            })
            .transpose()
    }

    /// Forgets what was said of `session`: it closed, or moved on.
    pub async fn said_done_forget(&self, session: Uuid) -> Result<()> {
        let client = self.pool().get().await?;
        client
            .execute(
                "DELETE FROM session_said_done WHERE session_id = $1",
                &[&session],
            )
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use chrono::{Duration, DurationRound};
    use workforce_postgres::test_support::with_test_pool;

    use super::*;

    #[tokio::test]
    async fn a_word_that_a_session_is_done_is_kept_replaced_and_forgotten() {
        with_test_pool(crate::store::build_pool, |pool| async move {
            let store = DeskStore::with_pool(pool).await.unwrap();
            let s = Uuid::new_v4();
            assert_eq!(store.said_done_of(s).await.unwrap(), None);
            let turn = Utc::now();
            store
                .said_done_put(s, "desk", "the fix shipped", turn)
                .await
                .unwrap();
            let kept = store.said_done_of(s).await.unwrap().unwrap();
            assert_eq!(kept.why, "the fix shipped");
            assert_eq!(
                kept.turn_at,
                turn.duration_trunc(Duration::microseconds(1)).unwrap()
            );
            assert!(kept.holds_at(turn), "the turn it was said of");
            assert!(
                !kept.holds_at(turn + Duration::seconds(1)),
                "it moved since"
            );
            store
                .said_done_put(s, "desk", "merged", turn)
                .await
                .unwrap();
            assert_eq!(store.said_done_of(s).await.unwrap().unwrap().why, "merged");
            store.said_done_forget(s).await.unwrap();
            assert_eq!(store.said_done_of(s).await.unwrap(), None);
        })
        .await;
    }
}
