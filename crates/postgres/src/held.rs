use std::ops::Deref;

use deadpool_postgres::Object;
use tokio_postgres::Error;

/// A transaction opened by hand on a pooled connection, which it owns until
/// the transaction has ended. Dropped before then, whether a call is given
/// up while `BEGIN` is unanswered or anywhere after, it closes the
/// connection, and Postgres rolls the transaction back.
///
/// A pool takes back whatever connection is dropped, and doesn't look
/// whether it is inside a transaction. What the next borrower wrote on one
/// that is would be answered as done, and be undone with the connection.
/// So never send `BEGIN` on a pooled connection itself: use
/// `Client::transaction`, which rolls back when it is dropped, or this where
/// the transaction must own its connection or be opened with more than
/// `BEGIN`.
pub struct HeldTransaction {
    /// `Some` until Postgres has answered that the transaction ended.
    conn: Option<Object>,
}

impl HeldTransaction {
    /// Runs `opening` on `conn`: `BEGIN`, with any statements to follow it.
    pub async fn begin(conn: Object, opening: &str) -> Result<Self, Error> {
        // Held before anything is sent.
        let held = Self { conn: Some(conn) };
        held.batch_execute(opening).await?;
        Ok(held)
    }

    /// Commits, and gives the connection back to its pool. On an error, or
    /// given up unanswered, the connection is closed; if it failed or was
    /// given up on its way, whether the work was saved is not known.
    ///
    /// `Ok` says that Postgres ended the transaction. One in which a
    /// statement failed ends rolled back, and Postgres answers its `COMMIT`
    /// without an error: don't commit after a failed statement.
    pub async fn commit(self) -> Result<(), Error> {
        self.end("COMMIT").await
    }

    /// Commits as [`Self::commit`] does, then closes the connection rather
    /// than give it back: for work that may have changed its session (a
    /// setting, a temporary table, a lock held by the session), which the
    /// pool's next borrower would otherwise inherit.
    pub async fn commit_and_close(mut self) -> Result<(), Error> {
        self.batch_execute("COMMIT").await?;
        if let Some(conn) = self.conn.take() {
            drop(Object::take(conn));
        }
        Ok(())
    }

    /// Rolls back, and gives the connection back to its pool; closes it as
    /// [`Self::commit`] does. Dropping this rolls back too, at the cost of
    /// the connection.
    pub async fn rollback(self) -> Result<(), Error> {
        self.end("ROLLBACK").await
    }

    async fn end(mut self, how: &str) -> Result<(), Error> {
        self.batch_execute(how).await?;
        drop(self.conn.take());
        Ok(())
    }
}

impl Deref for HeldTransaction {
    type Target = Object;

    fn deref(&self) -> &Object {
        self.conn.as_ref().expect("held until it has ended")
    }
}

impl Drop for HeldTransaction {
    fn drop(&mut self) {
        if let Some(conn) = self.conn.take() {
            drop(Object::take(conn));
        }
    }
}

#[cfg(all(test, feature = "test-support"))]
mod tests {
    use std::future::Future;
    use std::time::Duration;

    use super::*;
    use crate::test_support::with_test_pool;
    use crate::PostgresPool;

    /// A pool of one connection, so whoever borrows next has the one the
    /// last borrower let go of, unless that was closed.
    async fn with_one_connection<F, Fut>(test: F)
    where
        F: FnOnce(PostgresPool, PostgresPool) -> Fut,
        Fut: Future<Output = ()>,
    {
        let config = std::sync::Arc::new(std::sync::OnceLock::new());
        let set = config.clone();
        with_test_pool(
            move |c| {
                set.set(c.clone()).unwrap();
                PostgresPool::from_config(c)
            },
            |other| async move {
                let mut config = config.get().unwrap().clone();
                config.pool_size = 1;
                let one = PostgresPool::from_config(&config).unwrap();
                let conn = other.get().await.unwrap();
                conn.batch_execute("CREATE TABLE t (v text)").await.unwrap();
                drop(conn);
                test(one, other).await;
            },
        )
        .await;
    }

    /// Writes on `one`, and counts what `other` then sees.
    async fn seen_after_a_write(one: &PostgresPool, other: &PostgresPool) -> i64 {
        let conn = one.get().await.unwrap();
        let wrote = conn.execute("INSERT INTO t VALUES ('b')", &[]).await;
        assert_eq!(wrote.unwrap(), 1);
        let seen = other.get().await.unwrap();
        let seen = seen.query_one("SELECT count(*) FROM t", &[]).await;
        seen.unwrap().get(0)
    }

    /// The Postgres process that serves `conn`.
    async fn pid(conn: &Object) -> i32 {
        let row = conn.query_one("SELECT pg_backend_pid()", &[]).await;
        row.unwrap().get(0)
    }

    #[tokio::test]
    async fn given_up_as_it_begins_it_leaves_no_transaction_in_the_pool() {
        with_one_connection(|one, other| async move {
            let conn = one.get().await.unwrap();
            let beginning = HeldTransaction::begin(conn, "BEGIN; SELECT pg_sleep(5)");
            tokio::time::timeout(Duration::from_millis(200), beginning)
                .await
                .err()
                .expect("given up while it begins");
            assert_eq!(seen_after_a_write(&one, &other).await, 1);
        })
        .await;
    }

    #[tokio::test]
    async fn dropped_it_is_rolled_back_and_committed_it_is_saved() {
        with_one_connection(|one, other| async move {
            let tx = HeldTransaction::begin(one.get().await.unwrap(), "BEGIN");
            let tx = tx.await.unwrap();
            tx.execute("INSERT INTO t VALUES ('a')", &[]).await.unwrap();
            drop(tx);
            assert_eq!(seen_after_a_write(&one, &other).await, 1);

            let tx = HeldTransaction::begin(one.get().await.unwrap(), "BEGIN");
            let tx = tx.await.unwrap();
            tx.execute("INSERT INTO t VALUES ('a')", &[]).await.unwrap();
            tx.commit().await.unwrap();
            assert_eq!(seen_after_a_write(&one, &other).await, 3);
        })
        .await;
    }

    #[tokio::test]
    async fn given_up_as_it_commits_it_leaves_no_transaction_in_the_pool() {
        with_one_connection(|one, other| async move {
            let conn = other.get().await.unwrap();
            conn.batch_execute(
                "CREATE TABLE slow (v text); \
                 CREATE FUNCTION wait() RETURNS trigger LANGUAGE plpgsql AS \
                 $$ BEGIN PERFORM pg_sleep(5); RETURN NULL; END $$; \
                 CREATE CONSTRAINT TRIGGER slow AFTER INSERT ON slow \
                 DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION wait()",
            )
            .await
            .unwrap();
            drop(conn);
            let tx = HeldTransaction::begin(one.get().await.unwrap(), "BEGIN");
            let tx = tx.await.unwrap();
            tx.execute("INSERT INTO slow VALUES ('a')", &[])
                .await
                .unwrap();
            let before = pid(&tx).await;
            tokio::time::timeout(Duration::from_millis(200), tx.commit())
                .await
                .expect_err("given up while it commits");
            let next = one.get().await.unwrap();
            assert_ne!(pid(&next).await, before, "its connection is closed");
            drop(next);
            assert_eq!(seen_after_a_write(&one, &other).await, 1);
        })
        .await;
    }

    /// The end of a transaction Postgres answered costs no connection.
    #[tokio::test]
    async fn rolled_back_it_gives_its_connection_back() {
        with_one_connection(|one, other| async move {
            let before = pid(&one.get().await.unwrap()).await;
            let tx = HeldTransaction::begin(one.get().await.unwrap(), "BEGIN");
            let tx = tx.await.unwrap();
            tx.execute("INSERT INTO t VALUES ('a')", &[]).await.unwrap();
            tx.rollback().await.unwrap();
            assert_eq!(pid(&one.get().await.unwrap()).await, before);
            assert_eq!(seen_after_a_write(&one, &other).await, 1);
        })
        .await;
    }

    /// The driver's own transaction, given up at the same point: it rolls
    /// back by itself, which every `transaction()` in the hub counts on.
    #[tokio::test]
    async fn the_drivers_transaction_given_up_as_it_begins_leaves_none_either() {
        with_one_connection(|one, other| async move {
            let mut conn = one.get().await.unwrap();
            {
                let mut beginning = std::pin::pin!(conn.transaction());
                // Polled once: `BEGIN` is sent, and its answer never read.
                std::future::poll_fn(|cx| {
                    assert!(beginning.as_mut().poll(cx).is_pending());
                    std::task::Poll::Ready(())
                })
                .await;
            }
            drop(conn);
            assert_eq!(seen_after_a_write(&one, &other).await, 1);
        })
        .await;
    }
}
