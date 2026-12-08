//! Pull request reviews in Postgres: which pull request each review
//! session was started to review, by which boss, at which head and for
//! which session's work (`pr_review_sessions`), what each said of it,
//! once per boss and head (`pr_reviews`), and which pull request each
//! session a boss started to fix or merge one works on (`session_pulls`).

use chrono::{DateTime, Utc};
use eyre::Result;
use tokio_postgres::Row;
use uuid::Uuid;

use crate::plan::{PrRef, PrReview, ReviewLink, ReviewOf};
use crate::store::DeskStore;

fn review(r: &Row) -> Result<PrReview> {
    Ok(PrReview {
        boss: r.try_get(0)?,
        pr: PrRef {
            owner: r.try_get(1)?,
            repo: r.try_get(2)?,
            number: r.try_get(3)?,
        },
        head_sha: r.try_get(4)?,
        clean: r.try_get(5)?,
        by_session: r.try_get(6)?,
        at: r.try_get(7)?,
        cleared: r.try_get(8)?,
    })
}

const REVIEW: &str = "SELECT boss, owner, repo, number, head_sha, clean, by_session, at, \
                      cleared_at IS NOT NULL FROM";

const LINK: &str = "SELECT session_id, boss, owner, repo, number, head_sha, for_session, \
                    settled_at IS NOT NULL, recorded_at IS NOT NULL FROM pr_review_sessions";

fn link(r: &Row) -> Result<ReviewLink> {
    Ok(ReviewLink {
        session: r.try_get(0)?,
        boss: r.try_get(1)?,
        pr: PrRef {
            owner: r.try_get(2)?,
            repo: r.try_get(3)?,
            number: r.try_get(4)?,
        },
        head_sha: r.try_get(5)?,
        for_session: r.try_get(6)?,
        settled: r.try_get(7)?,
        recorded: r.try_get(8)?,
    })
}

impl DeskStore {
    /// Keeps that `boss` started `session` to review `of`.
    pub async fn pr_review_link(&self, session: Uuid, boss: &str, of: &ReviewOf) -> Result<()> {
        let client = self.pool().get().await?;
        client
            .execute(
                "INSERT INTO pr_review_sessions \
                 (session_id, boss, owner, repo, number, head_sha, for_session) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7) \
                 ON CONFLICT (session_id) DO UPDATE \
                 SET boss = EXCLUDED.boss, owner = EXCLUDED.owner, repo = EXCLUDED.repo, \
                 number = EXCLUDED.number, head_sha = EXCLUDED.head_sha, \
                 for_session = EXCLUDED.for_session, settled_at = NULL, recorded_at = NULL",
                &[
                    &session,
                    &boss,
                    &of.pr.owner,
                    &of.pr.repo,
                    &of.pr.number,
                    &of.head_sha,
                    &of.for_session,
                ],
            )
            .await?;
        Ok(())
    }

    /// Forgets `session`'s link, for a review that never started.
    pub async fn pr_review_unlink(&self, session: Uuid) -> Result<()> {
        let client = self.pool().get().await?;
        client
            .execute(
                "DELETE FROM pr_review_sessions WHERE session_id = $1",
                &[&session],
            )
            .await?;
        Ok(())
    }

    /// Keeps that Desk is done with `session`'s review: its verdict
    /// recorded, or nothing left to record. A link settled stays.
    pub async fn pr_review_settle(&self, session: Uuid) -> Result<()> {
        let client = self.pool().get().await?;
        client
            .execute(
                "UPDATE pr_review_sessions SET settled_at = now() \
                 WHERE session_id = $1 AND settled_at IS NULL",
                &[&session],
            )
            .await?;
        Ok(())
    }

    /// Keeps that `session`'s verdict was recorded and its plan told: true
    /// for the one call that keeps it.
    pub async fn pr_review_recorded(&self, session: Uuid) -> Result<bool> {
        let client = self.pool().get().await?;
        let kept = client
            .execute(
                "UPDATE pr_review_sessions SET recorded_at = now() \
                 WHERE session_id = $1 AND recorded_at IS NULL",
                &[&session],
            )
            .await?;
        Ok(kept == 1)
    }

    /// Takes back that Desk is done with `session`'s review: what kept it
    /// from closing it is to pass, so it is looked at again.
    pub async fn pr_review_unsettle(&self, session: Uuid) -> Result<()> {
        let client = self.pool().get().await?;
        client
            .execute(
                "UPDATE pr_review_sessions SET settled_at = NULL WHERE session_id = $1",
                &[&session],
            )
            .await?;
        Ok(())
    }

    /// The review sessions `boss` started at a head that Desk isn't done
    /// with yet.
    pub async fn pr_reviews_unsettled(&self, boss: &str) -> Result<Vec<ReviewLink>> {
        let client = self.pool().get().await?;
        client
            .query(
                &format!("{LINK} WHERE boss = $1 AND head_sha IS NOT NULL AND settled_at IS NULL"),
                &[&boss],
            )
            .await?
            .iter()
            .map(link)
            .collect()
    }

    /// The review sessions started for `session`'s work.
    pub async fn pr_reviews_for(&self, session: Uuid) -> Result<Vec<ReviewLink>> {
        let client = self.pool().get().await?;
        client
            .query(&format!("{LINK} WHERE for_session = $1"), &[&session])
            .await?
            .iter()
            .map(link)
            .collect()
    }

    /// The review sessions `boss` started on `pr` at `head`.
    pub async fn pr_reviews_at(&self, boss: &str, pr: &PrRef, head: &str) -> Result<Vec<Uuid>> {
        let client = self.pool().get().await?;
        client
            .query(
                "SELECT session_id FROM pr_review_sessions \
                 WHERE boss = $1 AND owner = $2 AND repo = $3 AND number = $4 AND head_sha = $5",
                &[&boss, &pr.owner, &pr.repo, &pr.number, &head],
            )
            .await?
            .iter()
            .map(|r| Ok(r.try_get(0)?))
            .collect()
    }

    /// How `session` was linked to the pull request it reviews, if it
    /// was started to review one.
    pub async fn pr_review_of(&self, session: Uuid) -> Result<Option<ReviewLink>> {
        let client = self.pool().get().await?;
        client
            .query_opt(&format!("{LINK} WHERE session_id = $1"), &[&session])
            .await?
            .as_ref()
            .map(link)
            .transpose()
    }

    /// Keeps that `boss` started `session` to fix or merge `pr`.
    pub async fn session_pull_link(&self, session: Uuid, boss: &str, pr: &PrRef) -> Result<()> {
        let client = self.pool().get().await?;
        client
            .execute(
                "INSERT INTO session_pulls (session_id, boss, owner, repo, number) \
                 VALUES ($1, $2, $3, $4, $5) \
                 ON CONFLICT (session_id) DO UPDATE \
                 SET boss = EXCLUDED.boss, owner = EXCLUDED.owner, repo = EXCLUDED.repo, \
                 number = EXCLUDED.number",
                &[&session, &boss, &pr.owner, &pr.repo, &pr.number],
            )
            .await?;
        Ok(())
    }

    /// The pull request `session` was started to fix or merge, if it was.
    pub async fn session_pull_of(&self, session: Uuid) -> Result<Option<PrRef>> {
        let client = self.pool().get().await?;
        client
            .query_opt(
                "SELECT owner, repo, number FROM session_pulls WHERE session_id = $1",
                &[&session],
            )
            .await?
            .map(|r| {
                Ok(PrRef {
                    owner: r.try_get(0)?,
                    repo: r.try_get(1)?,
                    number: r.try_get(2)?,
                })
            })
            .transpose()
    }

    /// Keeps `r`: at a head its boss already reviewed, its verdict replaces
    /// the one kept, and one that isn't clean takes back that head's
    /// passing checks and its merge's handing. Whether that head's checks
    /// are kept passing.
    pub async fn pr_review_put(&self, r: &PrReview) -> Result<bool> {
        let client = self.pool().get().await?;
        let kept = client
            .query_one(
                "INSERT INTO pr_reviews \
                 (boss, owner, repo, number, head_sha, clean, by_session, at, cleared_at) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, CASE WHEN $6 AND $9 THEN now() END) \
                 ON CONFLICT (boss, owner, repo, number, head_sha) DO UPDATE \
                 SET clean = EXCLUDED.clean, by_session = EXCLUDED.by_session, at = EXCLUDED.at, \
                 cleared_at = CASE WHEN EXCLUDED.clean \
                 THEN COALESCE(pr_reviews.cleared_at, EXCLUDED.cleared_at) END, \
                 handed_at = CASE WHEN EXCLUDED.clean THEN pr_reviews.handed_at END \
                 RETURNING cleared_at IS NOT NULL",
                &[
                    &r.boss,
                    &r.pr.owner,
                    &r.pr.repo,
                    &r.pr.number,
                    &r.head_sha,
                    &r.clean,
                    &r.by_session,
                    &r.at,
                    &r.cleared,
                ],
            )
            .await?;
        Ok(kept.try_get(0)?)
    }

    /// The newest review `boss` kept of `pr`, at whichever head.
    pub async fn pr_review_newest(&self, boss: &str, pr: &PrRef) -> Result<Option<PrReview>> {
        let client = self.pool().get().await?;
        client
            .query_opt(
                &format!(
                    "{REVIEW} pr_reviews \
                     WHERE boss = $1 AND owner = $2 AND repo = $3 AND number = $4 \
                     ORDER BY at DESC LIMIT 1"
                ),
                &[&boss, &pr.owner, &pr.repo, &pr.number],
            )
            .await?
            .as_ref()
            .map(review)
            .transpose()
    }

    /// Each pull request whose newest review `boss` kept since `since` is
    /// clean and its merge not yet handed: what Desk looks for green on
    /// GitHub, cleared or not.
    pub async fn pr_reviews_unhanded(
        &self,
        boss: &str,
        since: DateTime<Utc>,
    ) -> Result<Vec<PrReview>> {
        let client = self.pool().get().await?;
        client
            .query(
                &format!(
                    "{REVIEW} (SELECT DISTINCT ON (owner, repo, number) * FROM pr_reviews \
                     WHERE boss = $1 ORDER BY owner, repo, number, at DESC) newest \
                     WHERE clean AND handed_at IS NULL AND at >= $2"
                ),
                &[&boss, &since],
            )
            .await?
            .iter()
            .map(review)
            .collect()
    }

    /// Keeps that every check passed on `pr`'s `head`, where `boss`'s
    /// review of it is clean: true for the one call that keeps it.
    pub async fn pr_review_clear(&self, boss: &str, pr: &PrRef, head: &str) -> Result<bool> {
        let client = self.pool().get().await?;
        let kept = client
            .execute(
                "UPDATE pr_reviews SET cleared_at = now() \
                 WHERE boss = $1 AND owner = $2 AND repo = $3 AND number = $4 \
                 AND head_sha = $5 AND clean AND cleared_at IS NULL",
                &[&boss, &pr.owner, &pr.repo, &pr.number, &head],
            )
            .await?;
        Ok(kept == 1)
    }

    /// Keeps that the merge of `pr`, cleared at `head` by `boss`, was handed
    /// to whoever merges it: true for the one call that keeps it.
    pub async fn pr_review_handed(&self, boss: &str, pr: &PrRef, head: &str) -> Result<bool> {
        let client = self.pool().get().await?;
        let kept = client
            .execute(
                "UPDATE pr_reviews SET handed_at = now() \
                 WHERE boss = $1 AND owner = $2 AND repo = $3 AND number = $4 \
                 AND head_sha = $5 AND clean AND cleared_at IS NOT NULL AND handed_at IS NULL",
                &[&boss, &pr.owner, &pr.repo, &pr.number, &head],
            )
            .await?;
        Ok(kept == 1)
    }
}

#[cfg(test)]
mod tests {
    use chrono::{Duration, DurationRound, Utc};
    use workforce_postgres::test_support::with_test_pool;

    use super::*;

    const MIGRATION: &str = include_str!("../migrations/V094__act_fully_ships.sql");
    const HEADS: &str = include_str!("../migrations/V096__pr_review_heads.sql");
    const RECORDED: &str = include_str!("../migrations/V101__pr_review_recorded.sql");
    const CLEARED: &str = include_str!("../migrations/V102__pr_review_cleared.sql");
    const HANDED: &str = include_str!("../migrations/V103__pr_review_handed.sql");
    const PULLS: &str = include_str!("../migrations/V104__session_pulls.sql");

    fn pr(number: i64) -> PrRef {
        PrRef {
            owner: "acme".into(),
            repo: "web".into(),
            number,
        }
    }

    fn at_head(head: char, clean: bool, ago: i64) -> PrReview {
        PrReview {
            boss: "sarah".into(),
            pr: pr(42),
            head_sha: head.to_string().repeat(40),
            clean,
            by_session: Uuid::new_v4(),
            at: (Utc::now() - Duration::minutes(ago))
                .duration_trunc(Duration::microseconds(1))
                .unwrap(),
            cleared: false,
        }
    }

    #[tokio::test]
    async fn the_migration_applies_twice_and_keeps_one_review_per_boss_and_head() {
        with_test_pool(crate::store::build_pool, |pool| async move {
            DeskStore::with_pool(pool.clone()).await.unwrap();
            let client = pool.get().await.unwrap();
            client.batch_execute(MIGRATION).await.unwrap();
            let insert = |boss: &str| {
                format!(
                    "INSERT INTO pr_reviews \
                     (boss, owner, repo, number, head_sha, clean, by_session, at) \
                     VALUES ('{boss}', 'acme', 'web', 7, 'abc', true, \
                     '00000000-0000-0000-0000-000000000001', now())"
                )
            };
            client.batch_execute(&insert("sarah")).await.unwrap();
            assert!(
                client.batch_execute(&insert("sarah")).await.is_err(),
                "a second row of one boss at the same head is refused"
            );
            client.batch_execute(&insert("mia")).await.unwrap();
        })
        .await;
    }

    #[tokio::test]
    async fn the_heads_migration_applies_twice_and_a_review_cleared_before_counts_as_handed() {
        with_test_pool(crate::store::build_pool, |pool| async move {
            let store = DeskStore::with_pool(pool.clone()).await.unwrap();
            store
                .pr_review_put(&PrReview {
                    cleared: true,
                    ..at_head('a', true, 10)
                })
                .await
                .unwrap();
            let client = pool.get().await.unwrap();
            client.batch_execute(HEADS).await.unwrap();
            client.batch_execute(RECORDED).await.unwrap();
            client.batch_execute(CLEARED).await.unwrap();
            client.batch_execute(HANDED).await.unwrap();
            assert!(store
                .pr_reviews_unhanded("sarah", Utc::now() - Duration::days(1))
                .await
                .unwrap()
                .is_empty());
        })
        .await;
    }

    fn of(number: i64, head: char, for_session: Option<Uuid>) -> ReviewOf {
        ReviewOf {
            pr: pr(number),
            head_sha: head.to_string().repeat(40),
            for_session,
        }
    }

    #[tokio::test]
    async fn a_session_is_linked_to_the_pull_request_it_reviews_at_its_head_for_its_work() {
        with_test_pool(crate::store::build_pool, |pool| async move {
            let store = DeskStore::with_pool(pool).await.unwrap();
            let (session, work) = (Uuid::new_v4(), Uuid::new_v4());
            assert_eq!(store.pr_review_of(session).await.unwrap(), None);
            store
                .pr_review_link(session, "sarah", &of(42, 'a', Some(work)))
                .await
                .unwrap();
            let linked = ReviewLink {
                session,
                boss: "sarah".into(),
                pr: pr(42),
                head_sha: Some("a".repeat(40)),
                for_session: Some(work),
                settled: false,
                recorded: false,
            };
            assert_eq!(
                store.pr_review_of(session).await.unwrap(),
                Some(linked.clone())
            );
            assert_eq!(
                store.pr_reviews_for(work).await.unwrap(),
                vec![linked.clone()]
            );
            assert_eq!(
                store
                    .pr_reviews_at("sarah", &pr(42), &"a".repeat(40))
                    .await
                    .unwrap(),
                vec![session]
            );
            assert!(store
                .pr_reviews_at("mia", &pr(42), &"a".repeat(40))
                .await
                .unwrap()
                .is_empty());
            assert!(store
                .pr_reviews_at("sarah", &pr(42), &"b".repeat(40))
                .await
                .unwrap()
                .is_empty());
            assert_eq!(
                store.pr_reviews_unsettled("sarah").await.unwrap(),
                vec![linked.clone()]
            );
            assert!(store.pr_reviews_unsettled("mia").await.unwrap().is_empty());

            store.pr_review_settle(session).await.unwrap();
            assert!(store
                .pr_reviews_unsettled("sarah")
                .await
                .unwrap()
                .is_empty());
            assert_eq!(
                store.pr_review_of(session).await.unwrap(),
                Some(ReviewLink {
                    settled: true,
                    ..linked
                }),
                "settled, and still linked"
            );
            assert!(store.pr_review_recorded(session).await.unwrap());
            assert!(
                !store.pr_review_recorded(session).await.unwrap(),
                "recorded once"
            );
            assert!(store.pr_review_of(session).await.unwrap().unwrap().recorded);

            store
                .pr_review_link(session, "sarah", &of(43, 'b', None))
                .await
                .unwrap();
            let again = store.pr_review_of(session).await.unwrap().unwrap();
            assert_eq!(
                (again.pr, again.for_session, again.settled, again.recorded),
                (pr(43), None, false, false),
                "linked again, a review to record and settle again"
            );
            assert!(store.pr_reviews_for(work).await.unwrap().is_empty());

            store.pr_review_unlink(session).await.unwrap();
            assert_eq!(store.pr_review_of(session).await.unwrap(), None);
        })
        .await;
    }

    #[tokio::test]
    async fn a_session_started_for_a_pull_request_is_linked_to_it_and_linked_again_to_another() {
        with_test_pool(crate::store::build_pool, |pool| async move {
            let store = DeskStore::with_pool(pool.clone()).await.unwrap();
            pool.get()
                .await
                .unwrap()
                .batch_execute(PULLS)
                .await
                .unwrap();
            let (fix, other) = (Uuid::new_v4(), Uuid::new_v4());
            assert_eq!(store.session_pull_of(fix).await.unwrap(), None);
            store
                .session_pull_link(fix, "sarah", &pr(42))
                .await
                .unwrap();
            assert_eq!(store.session_pull_of(fix).await.unwrap(), Some(pr(42)));
            assert_eq!(store.session_pull_of(other).await.unwrap(), None);
            store
                .session_pull_link(fix, "sarah", &pr(43))
                .await
                .unwrap();
            assert_eq!(store.session_pull_of(fix).await.unwrap(), Some(pr(43)));
            assert_eq!(
                store.pr_review_of(fix).await.unwrap(),
                None,
                "a fix is never taken for a review"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn the_newest_review_of_its_own_boss_is_read_and_a_head_reviewed_again_is_updated() {
        with_test_pool(crate::store::build_pool, |pool| async move {
            let store = DeskStore::with_pool(pool).await.unwrap();
            assert_eq!(
                store.pr_review_newest("sarah", &pr(42)).await.unwrap(),
                None
            );
            let older = at_head('a', false, 10);
            let newer = at_head('b', false, 5);
            store.pr_review_put(&older).await.unwrap();
            store.pr_review_put(&newer).await.unwrap();
            assert_eq!(
                store.pr_review_newest("sarah", &pr(42)).await.unwrap(),
                Some(newer)
            );
            let again = at_head('b', true, 1);
            store.pr_review_put(&again).await.unwrap();
            assert_eq!(
                store.pr_review_newest("sarah", &pr(42)).await.unwrap(),
                Some(again),
                "the same head again: its verdict is the new one"
            );
            assert_eq!(store.pr_review_newest("sarah", &pr(7)).await.unwrap(), None);
            assert_eq!(
                store.pr_review_newest("mia", &pr(42)).await.unwrap(),
                None,
                "another boss's review is never read as its own"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_clean_review_is_cleared_once_at_its_head_and_a_verdict_of_changes_there_takes_it_back(
    ) {
        with_test_pool(crate::store::build_pool, |pool| async move {
            let store = DeskStore::with_pool(pool).await.unwrap();
            let (a, b) = ("a".repeat(40), "b".repeat(40));
            let long_ago = Utc::now() - Duration::days(1);
            store.pr_review_put(&at_head('a', true, 10)).await.unwrap();
            assert!(
                !store.pr_review_clear("sarah", &pr(42), &b).await.unwrap(),
                "no review at that head"
            );
            assert!(!store.pr_review_clear("mia", &pr(42), &a).await.unwrap());
            assert_eq!(
                store
                    .pr_reviews_unhanded("sarah", long_ago)
                    .await
                    .unwrap()
                    .iter()
                    .map(|r| r.head_sha.as_str())
                    .collect::<Vec<_>>(),
                vec![a.as_str()]
            );
            assert!(store
                .pr_reviews_unhanded("sarah", Utc::now())
                .await
                .unwrap()
                .is_empty());

            assert!(store.pr_review_clear("sarah", &pr(42), &a).await.unwrap());
            assert!(
                !store.pr_review_clear("sarah", &pr(42), &a).await.unwrap(),
                "cleared once"
            );
            assert!(
                store
                    .pr_review_newest("sarah", &pr(42))
                    .await
                    .unwrap()
                    .unwrap()
                    .cleared
            );
            let unhanded = async || {
                store
                    .pr_reviews_unhanded("sarah", long_ago)
                    .await
                    .unwrap()
                    .iter()
                    .map(|r| (r.head_sha.clone(), r.cleared))
                    .collect::<Vec<_>>()
            };
            assert_eq!(
                unhanded().await,
                vec![(a.clone(), true)],
                "cleared, its merge is looked at until it is handed"
            );
            assert!(!store.pr_review_handed("mia", &pr(42), &a).await.unwrap());
            assert!(store.pr_review_handed("sarah", &pr(42), &a).await.unwrap());
            assert!(
                !store.pr_review_handed("sarah", &pr(42), &a).await.unwrap(),
                "handed once"
            );
            assert!(unhanded().await.is_empty());

            assert!(
                store.pr_review_put(&at_head('a', true, 7)).await.unwrap(),
                "recorded clean again there, it stays cleared"
            );
            assert!(unhanded().await.is_empty(), "and handed");
            store.pr_review_put(&at_head('a', false, 5)).await.unwrap();
            store.pr_review_put(&at_head('a', true, 4)).await.unwrap();
            assert!(store.pr_review_clear("sarah", &pr(42), &a).await.unwrap());
            assert_eq!(
                unhanded().await,
                vec![(a.clone(), true)],
                "changes asked there took its handing back too"
            );
            store.pr_review_put(&at_head('a', false, 3)).await.unwrap();
            assert!(
                !store
                    .pr_review_newest("sarah", &pr(42))
                    .await
                    .unwrap()
                    .unwrap()
                    .cleared,
                "changes asked at that head take it back"
            );
            assert!(
                !store.pr_review_clear("sarah", &pr(42), &a).await.unwrap(),
                "a review asking for changes is never cleared"
            );

            store
                .pr_review_put(&PrReview {
                    pr: pr(43),
                    cleared: true,
                    ..at_head('d', true, 30)
                })
                .await
                .unwrap();
            assert!(
                store
                    .pr_review_newest("sarah", &pr(43))
                    .await
                    .unwrap()
                    .unwrap()
                    .cleared,
                "kept cleared as it was put"
            );
            store.pr_review_put(&at_head('b', true, 1)).await.unwrap();
            store.pr_review_put(&at_head('c', true, 20)).await.unwrap();
            assert_eq!(
                store
                    .pr_reviews_unhanded("sarah", long_ago)
                    .await
                    .unwrap()
                    .iter()
                    .map(|r| r.head_sha.as_str())
                    .collect::<Vec<_>>(),
                vec![b.as_str(), "d".repeat(40).as_str()],
                "only its newest review is looked at, and one put cleared until it is handed"
            );
        })
        .await;
    }
}
