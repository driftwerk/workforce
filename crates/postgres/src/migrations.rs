//! Refinery-backed migration runner.
//!
//! Each store that gains a Postgres backend owns its own embedded
//! migration set, isolated under its own Postgres schema (so a future
//! roll-back of one store can't affect another). Stores construct a
//! [`MigrationSet`] from a refinery `Runner` and pass it to
//! [`MigrationRunner::run`] at startup. Refinery's `embed_migrations!`
//! macro reads the actual SQL files at compile time inside each store
//! crate, so this module never touches disk at runtime.

use async_trait::async_trait;
use deadpool_postgres::Object;

use super::{PostgresError, PostgresPool};

/// Trait that each store implements to run its own embedded refinery
/// migrations against an existing Postgres client.
#[async_trait]
pub trait MigrationRun: Send + Sync {
    async fn run(&self, client: &mut tokio_postgres::Client) -> Result<(), PostgresError>;
}

/// Runs a store's embedded refinery migrations so an older image can still
/// boot on a database a newer one has migrated.
///
/// Refinery's default (`abort_missing`) refuses to run when the database has
/// applied migrations this binary does not carry, which is exactly what a
/// rollback (an automatic Swarm/ECS one, or an old node restarting in a
/// rolling deploy) meets. Those are logged and skipped here instead:
/// migrations are additive, so an older image runs on the newer schema.
///
/// The same setting also quietly skips a migration numbered *below* the newest
/// applied one that was never applied (two branches taking the same next
/// number, merged out of order), which refinery by default refuses. That stays
/// an error here: it is checked first, and is the only thing that is.
pub async fn run_embedded(
    runner: refinery::Runner,
    client: &mut tokio_postgres::Client,
) -> Result<(), PostgresError> {
    // The history table is made by the first run, so a new schema has none.
    let has_history: bool = client
        .query_one(
            "SELECT to_regclass('refinery_schema_history') IS NOT NULL",
            &[],
        )
        .await?
        .get(0);
    if has_history {
        let applied = runner.get_applied_migrations_async(client).await?;
        let applied: std::collections::BTreeSet<u32> =
            applied.iter().map(refinery::Migration::version).collect();
        let carried: std::collections::BTreeSet<u32> = runner
            .get_migrations()
            .iter()
            .map(refinery::Migration::version)
            .collect();
        if let Some(newest) = applied.iter().next_back() {
            if let Some(gap) = carried.iter().find(|v| *v < newest && !applied.contains(v)) {
                return Err(PostgresError::Migration(format!(
                    "migration V{gap} was never applied but a newer one (V{newest}) was: \
                     a version number was reused or merged out of order"
                )));
            }
        }
        let ahead: Vec<u32> = applied.difference(&carried).copied().collect();
        if !ahead.is_empty() {
            tracing::warn!(
                versions = ?ahead,
                "the database has migrations this build does not carry (a newer build ran here); \
                 running on its schema"
            );
        }
    }
    runner.set_abort_missing(false).run_async(client).await?;
    Ok(())
}

/// A namespaced bundle of migrations for a single store.
///
/// Each store owns its own `embed_migrations!` expansion in-crate;
/// only the resulting [`MigrationRun`] handle and target schema name
/// cross the module boundary.
pub struct MigrationSet {
    schema: String,
    runner: Box<dyn MigrationRun>,
}

impl MigrationSet {
    pub fn new(schema: impl Into<String>, runner: Box<dyn MigrationRun>) -> Self {
        Self {
            schema: schema.into(),
            runner,
        }
    }

    pub fn schema(&self) -> &str {
        &self.schema
    }
}

/// Global advisory-lock key guarding every migration run. Held for the
/// duration of [`MigrationRunner::run`] so concurrent instance boots can't
/// race `CREATE TABLE` / refinery's history table. Transaction-scoped
/// (`pg_advisory_xact_lock`), so it releases on commit, rollback, or a dropped
/// connection (e.g. a crashed instance) — no stuck lock and no manual guard.
/// The value is ASCII `wkmgrate`; it must stay stable across versions so older
/// and newer instances serialise on the same key during a rolling deploy.
const MIGRATION_ADVISORY_LOCK_KEY: i64 = 0x776B_6D67_7261_7465;

/// A pooled connection whose session a migration changes: closed when it is
/// dropped, as when the migration is given up, unless it was put back as it
/// was and [`Self::give_back`] lends it again.
struct Changed(Option<Object>);

impl Changed {
    fn client(&mut self) -> &mut tokio_postgres::Client {
        self.0.as_mut().expect("held until it is given back")
    }

    fn give_back(mut self) {
        drop(self.0.take());
    }
}

impl Drop for Changed {
    fn drop(&mut self) {
        if let Some(conn) = self.0.take() {
            drop(Object::take(conn));
        }
    }
}

/// Applies one or more [`MigrationSet`]s against a shared pool.
///
/// For each set: ensures the target schema exists, sets `search_path`
/// for the connection, and invokes the embedded refinery runner, held to
/// no `statement_timeout` the pool's connections have: a migration takes as
/// long as its tables are big.
/// Schemas are independent — a failure in one set does not roll back
/// migrations applied to another.
pub struct MigrationRunner;

impl MigrationRunner {
    pub async fn run(pool: &PostgresPool, sets: &[MigrationSet]) -> Result<(), PostgresError> {
        let mut lock_conn = pool.get().await?;
        let lock_tx = lock_conn.transaction().await?;
        // Bound the wait for the advisory lock so a holder that is alive but
        // wedged mid-migration surfaces as a loud error instead of an
        // indefinite silent boot hang. Scoped to this transaction — which only
        // acquires the lock — so it never bounds the migrations themselves
        // (they run on separate connections). A crashed holder releases the
        // lock automatically when its session ends.
        lock_tx
            .batch_execute("SET LOCAL statement_timeout = '120s'")
            .await?;
        lock_tx
            .execute(
                "SELECT pg_advisory_xact_lock($1)",
                &[&MIGRATION_ADVISORY_LOCK_KEY],
            )
            .await?;

        match Self::apply_sets(pool, sets).await {
            Ok(()) => {
                lock_tx.commit().await?;
                Ok(())
            }
            Err(e) => {
                let _ = lock_tx.rollback().await;
                Err(e)
            }
        }
    }

    async fn apply_sets(pool: &PostgresPool, sets: &[MigrationSet]) -> Result<(), PostgresError> {
        for set in sets {
            let mut conn = Changed(Some(pool.get().await?));
            let client = conn.client();
            // Capture the connection's `search_path` so the `SET search_path TO
            // <schema>` this migration issues does not leak back into the pool.
            // Pool connections are reused, so a connection left on the migration's
            // schema would resolve a *later* caller's unqualified query in the
            // wrong schema — a boot-time "relation does not exist". `SHOW`'s output
            // is a valid `SET` argument, and its value is the server's own (never
            // caller input), so re-applying it is injection-safe.
            let prior_search_path: String = client.query_one("SHOW search_path", &[]).await?.get(0);
            let prior_limit: String = client
                .query_one("SHOW statement_timeout", &[])
                .await?
                .get(0);
            client
                .simple_query(&format!(
                    "SET statement_timeout TO 0; \
                     CREATE SCHEMA IF NOT EXISTS {schema}; SET search_path TO {schema}",
                    schema = quote_ident(set.schema())
                ))
                .await?;
            let run = set.runner.run(client).await;
            // Restore before the connection returns to the pool, even if the
            // migration failed (a poisoned connection must never re-enter the pool:
            // one that can't be restored, or is given up before it is, is closed).
            let restore = client
                .simple_query(&format!(
                    "SET search_path TO {prior_search_path}; \
                     SET statement_timeout TO '{prior_limit}'"
                ))
                .await;
            if restore.is_ok() {
                conn.give_back();
            }
            run?;
            restore?;
            tracing::info!(schema = %set.schema(), "Postgres migrations applied");
        }
        Ok(())
    }
}

/// Quote a Postgres identifier defensively. Schema names come from
/// config files, so we wrap unconditionally and double any embedded `"`
/// to keep schema names from breaking out of the quoting.
fn quote_ident(name: &str) -> String {
    let escaped = name.replace('"', "\"\"");
    format!("\"{escaped}\"")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quote_ident_wraps_simple_names() {
        assert_eq!(quote_ident("telemetry"), "\"telemetry\"");
    }

    #[test]
    fn quote_ident_escapes_embedded_quotes() {
        assert_eq!(quote_ident("evil\"name"), "\"evil\"\"name\"");
    }

    #[test]
    fn quote_ident_handles_dots() {
        assert_eq!(quote_ident("foo.bar"), "\"foo.bar\"");
    }

    #[test]
    fn migration_advisory_lock_key_is_stable() {
        assert_eq!(MIGRATION_ADVISORY_LOCK_KEY, 0x776B_6D67_7261_7465);
    }
}

#[cfg(all(test, feature = "test-support"))]
mod pg_tests {
    use super::*;
    use crate::test_support::with_test_pool;
    use crate::PostgresPool;

    struct MarkerMigration;

    #[async_trait]
    impl MigrationRun for MarkerMigration {
        async fn run(&self, client: &mut tokio_postgres::Client) -> Result<(), PostgresError> {
            client
                .batch_execute(
                    "CREATE TABLE IF NOT EXISTS boot_marker (id int PRIMARY KEY); \
                     INSERT INTO boot_marker (id) VALUES (1) ON CONFLICT DO NOTHING;",
                )
                .await?;
            Ok(())
        }
    }

    fn runner_of(versions: &[u32]) -> refinery::Runner {
        let migrations: Vec<refinery::Migration> = versions
            .iter()
            .map(|v| {
                refinery::Migration::unapplied(
                    &format!("V{v}__t{v}"),
                    &format!("CREATE TABLE rb_t{v} (id int)"),
                )
                .unwrap()
            })
            .collect();
        refinery::Runner::new(&migrations)
    }

    /// An older build boots on a database a newer one migrated; a version
    /// that was skipped under a newer one still stops a boot.
    #[tokio::test]
    async fn an_older_build_runs_on_a_newer_schema_but_a_skipped_version_stops() {
        with_test_pool(PostgresPool::from_config, |pool| async move {
            let mut conn = pool.get().await.expect("pool connection");
            let client: &mut tokio_postgres::Client = &mut conn;
            run_embedded(runner_of(&[1, 2, 3]), client).await.unwrap();
            // The older image carries V1 and V2 only: refinery's default
            // refuses this database, this runs.
            assert!(runner_of(&[1, 2]).run_async(client).await.is_err());
            run_embedded(runner_of(&[1, 2]), client).await.unwrap();
            // A version whose SQL differs from what was applied still stops it.
            let edited = refinery::Runner::new(&[
                refinery::Migration::unapplied("V1__t1", "CREATE TABLE rb_t1 (id int)").unwrap(),
                refinery::Migration::unapplied("V2__t2", "CREATE TABLE rb_t2 (id bigint)").unwrap(),
            ]);
            assert!(run_embedded(edited, client).await.is_err());
            // Nothing was undone, and nothing new ran.
            let tables: i64 = client
                .query_one(
                    "SELECT count(*) FROM information_schema.tables \
                     WHERE table_schema = current_schema() AND table_name LIKE 'rb_t%'",
                    &[],
                )
                .await
                .unwrap()
                .get(0);
            assert_eq!(tables, 3);
            // A V2 that was never applied under an applied V3 is refused.
            let mut fresh = pool.get().await.expect("pool connection");
            let fresh: &mut tokio_postgres::Client = &mut fresh;
            fresh
                .batch_execute("CREATE SCHEMA gapped; SET search_path TO gapped")
                .await
                .unwrap();
            run_embedded(runner_of(&[1, 3]), fresh).await.unwrap();
            let refused = run_embedded(runner_of(&[1, 2, 3]), fresh)
                .await
                .expect_err("V2 is below the newest applied");
            assert!(refused.to_string().contains("V2"), "{refused}");
        })
        .await;
    }

    /// A statement that gives up on a lock someone else holds is reported
    /// as that by its state, not its words, so a caller (a migration's
    /// retry) can tell it apart.
    #[tokio::test]
    async fn a_statement_locked_out_reports_the_lock() {
        with_test_pool(PostgresPool::from_config, |pool| async move {
            let mut holder = pool.get().await.expect("pool connection");
            holder
                .batch_execute("CREATE TABLE IF NOT EXISTS public.lock_probe (id int)")
                .await
                .unwrap();
            let held = holder.transaction().await.unwrap();
            held.batch_execute("LOCK TABLE public.lock_probe IN ACCESS EXCLUSIVE MODE")
                .await
                .unwrap();
            let waiter = pool.get().await.expect("pool connection");
            let failed = waiter
                .batch_execute(
                    "SET lock_timeout = '100ms'; \
                     ALTER TABLE public.lock_probe ADD COLUMN IF NOT EXISTS x int",
                )
                .await
                .expect_err("the table is locked");
            let failed = PostgresError::from(failed);
            assert!(failed.is_lock_not_available(), "{failed}");
            waiter.batch_execute("RESET lock_timeout").await.unwrap();
            held.rollback().await.unwrap();
            let other = PostgresError::from(
                waiter
                    .batch_execute("SELECT * FROM public.no_such_table")
                    .await
                    .expect_err("no such table"),
            );
            assert!(!other.is_lock_not_available(), "{other}");
        })
        .await;
    }

    /// Two instances booting at once must not race `CREATE TABLE` / refinery
    /// history: the advisory lock serialises them, so both succeed and the
    /// migration applies exactly once.
    #[tokio::test]
    async fn concurrent_runs_are_serialised() {
        with_test_pool(PostgresPool::from_config, |pool| async move {
            let run_once = || async {
                MigrationRunner::run(
                    &pool,
                    &[MigrationSet::new("hscale_boot", Box::new(MarkerMigration))],
                )
                .await
            };

            let (first, second) = tokio::join!(run_once(), run_once());
            first.expect("first concurrent migration run");
            second.expect("second concurrent migration run");

            let conn = pool.get().await.expect("pool connection");
            let row = conn
                .query_one("SELECT count(*)::int FROM hscale_boot.boot_marker", &[])
                .await
                .expect("count marker rows");
            assert_eq!(
                row.get::<_, i32>(0),
                1,
                "migration applied exactly once under concurrency"
            );
        })
        .await;
    }

    /// Deterministic proof of exclusivity on the real lock key: while one
    /// session holds the lock a second cannot take it, and it becomes
    /// available again once the holder's transaction ends.
    #[tokio::test]
    async fn advisory_lock_is_exclusive() {
        with_test_pool(PostgresPool::from_config, |pool| async move {
            let mut holder = pool.get().await.expect("holder connection");
            let holder_tx = holder.transaction().await.expect("holder transaction");
            let acquired: bool = holder_tx
                .query_one(
                    "SELECT pg_try_advisory_xact_lock($1)",
                    &[&MIGRATION_ADVISORY_LOCK_KEY],
                )
                .await
                .expect("holder acquire")
                .get(0);
            assert!(acquired, "holder acquires the lock");

            let contender = pool.get().await.expect("contender connection");
            let blocked: bool = contender
                .query_one(
                    "SELECT pg_try_advisory_xact_lock($1)",
                    &[&MIGRATION_ADVISORY_LOCK_KEY],
                )
                .await
                .expect("contender attempt")
                .get(0);
            assert!(!blocked, "a second session cannot acquire while held");

            holder_tx.commit().await.expect("release lock");

            let reacquired: bool = contender
                .query_one(
                    "SELECT pg_try_advisory_xact_lock($1)",
                    &[&MIGRATION_ADVISORY_LOCK_KEY],
                )
                .await
                .expect("contender retry")
                .get(0);
            assert!(reacquired, "lock is acquirable once the holder releases");
        })
        .await;
    }

    /// A blocked acquire is time-bounded (the `statement_timeout` guard in
    /// `run`), so a wedged holder can never hang another instance's boot
    /// indefinitely.
    #[tokio::test]
    async fn advisory_lock_wait_is_bounded() {
        with_test_pool(PostgresPool::from_config, |pool| async move {
            let mut holder = pool.get().await.expect("holder connection");
            let holder_tx = holder.transaction().await.expect("holder transaction");
            holder_tx
                .execute(
                    "SELECT pg_advisory_xact_lock($1)",
                    &[&MIGRATION_ADVISORY_LOCK_KEY],
                )
                .await
                .expect("holder acquire");

            let contender = pool.get().await.expect("contender connection");
            contender
                .batch_execute("SET statement_timeout = '300ms'")
                .await
                .expect("set timeout");
            let result = contender
                .execute(
                    "SELECT pg_advisory_xact_lock($1)",
                    &[&MIGRATION_ADVISORY_LOCK_KEY],
                )
                .await;
            assert!(
                result.is_err(),
                "a blocked acquire is bounded, not an indefinite hang"
            );

            holder_tx.commit().await.expect("release lock");
        })
        .await;
    }

    /// A migration set targeting a non-default schema must RESTORE the pooled
    /// connection's `search_path`. Otherwise the connection re-enters the pool on
    /// the migration's schema and a later caller's UNQUALIFIED query resolves in
    /// the wrong place — the exact edge boot crash (`edge_analytics` search_path
    /// left on a shared-pool connection broke the config store's unqualified
    /// `edge_playbooks` query). `pool_size = 2` covers the runner's own lock
    /// connection plus the apply connection; both must come back clean.
    #[tokio::test]
    async fn migration_restores_search_path_on_pooled_connections() {
        with_test_pool(
            |cfg| {
                let mut cfg = cfg.clone();
                cfg.pool_size = 2;
                PostgresPool::from_config_with_session_init(
                    &cfg,
                    &["SET search_path TO probe_home, public"],
                )
            },
            |pool| async move {
                {
                    let conn = pool.get().await.expect("setup connection");
                    conn.batch_execute(
                        "CREATE SCHEMA IF NOT EXISTS probe_home; \
                         CREATE TABLE IF NOT EXISTS probe_home.probe (id int);",
                    )
                    .await
                    .expect("create probe table in the pool's default schema");
                }
                MigrationRunner::run(
                    &pool,
                    &[MigrationSet::new(
                        "probe_migration",
                        Box::new(MarkerMigration),
                    )],
                )
                .await
                .expect("migration under a non-default schema");
                // Hold BOTH pooled connections and confirm each still resolves
                // `probe` unqualified — i.e. the migration's connection was
                // restored, not left on `probe_migration`. Without the restore,
                // whichever connection ran the migration fails this query.
                let c1 = pool.get().await.expect("connection 1");
                let c2 = pool.get().await.expect("connection 2");
                for c in [&c1, &c2] {
                    c.query("SELECT count(*) FROM probe", &[]).await.expect(
                        "unqualified probe must resolve on every pooled connection \
                         after the migration (search_path restored)",
                    );
                }
            },
        )
        .await;
    }

    /// A migration that takes longer than the pool lets a statement.
    struct SlowMigration;

    #[async_trait]
    impl MigrationRun for SlowMigration {
        async fn run(&self, client: &mut tokio_postgres::Client) -> Result<(), PostgresError> {
            client.batch_execute("SELECT pg_sleep(1)").await?;
            Ok(())
        }
    }

    /// DW-1311: a migration isn't held to its pool's statement limit, and
    /// every connection is again once it has run.
    #[tokio::test]
    async fn a_migration_outlasts_its_pools_statement_limit_which_holds_again_after() {
        with_test_pool(
            |cfg| {
                let mut cfg = cfg.clone();
                cfg.pool_size = 2;
                let limit = crate::statement_limit(std::time::Duration::from_millis(500));
                PostgresPool::from_config_with_session_init(&cfg, &[&limit])
            },
            |pool| async move {
                let slow = MigrationSet::new("slow", Box::new(SlowMigration));
                MigrationRunner::run(&pool, &[slow])
                    .await
                    .expect("it takes as long as it takes");
                let (c1, c2) = (pool.get().await.unwrap(), pool.get().await.unwrap());
                for c in [&c1, &c2] {
                    let row = c.query_one("SHOW statement_timeout", &[]).await.unwrap();
                    assert_eq!(row.get::<_, &str>(0), "500ms");
                }
                let error = c1.batch_execute("SELECT pg_sleep(5)").await.unwrap_err();
                assert!(PostgresError::from(error).is_transient());
            },
        )
        .await;
    }

    /// A migration that never ends, telling when it began.
    struct EndlessMigration(std::sync::Arc<tokio::sync::Notify>);

    #[async_trait]
    impl MigrationRun for EndlessMigration {
        async fn run(&self, _: &mut tokio_postgres::Client) -> Result<(), PostgresError> {
            self.0.notify_one();
            std::future::pending().await
        }
    }

    /// A migration that leaves its connection where nothing more is taken:
    /// in a transaction that failed.
    struct SpoilingMigration;

    #[async_trait]
    impl MigrationRun for SpoilingMigration {
        async fn run(&self, client: &mut tokio_postgres::Client) -> Result<(), PostgresError> {
            client.batch_execute("BEGIN").await?;
            let failed = client.batch_execute("SELECT 1 / 0").await;
            assert!(failed.is_err());
            Ok(())
        }
    }

    /// DW-1311: the connection of a migration given up, or that couldn't be
    /// put back as it was, is never lent again without its limit.
    #[tokio::test]
    async fn a_migrations_connection_not_put_back_is_not_lent_again() {
        with_test_pool(
            |cfg| {
                let mut cfg = cfg.clone();
                cfg.pool_size = 2;
                let limit = crate::statement_limit(std::time::Duration::from_millis(500));
                PostgresPool::from_config_with_session_init(&cfg, &[&limit])
            },
            |pool| async move {
                let limited = async |when: &str| {
                    let (c1, c2) = (pool.get().await.unwrap(), pool.get().await.unwrap());
                    for c in [&c1, &c2] {
                        let row = c.query_one("SHOW statement_timeout", &[]).await;
                        assert_eq!(row.expect(when).get::<_, &str>(0), "500ms", "{when}");
                    }
                };

                let began = std::sync::Arc::new(tokio::sync::Notify::new());
                let endless = EndlessMigration(std::sync::Arc::clone(&began));
                let endless = [MigrationSet::new("endless", Box::new(endless))];
                tokio::select! {
                    ended = MigrationRunner::run(&pool, &endless) => panic!("it ended: {ended:?}"),
                    () = began.notified() => {}
                }
                limited("given up").await;

                let spoiling = [MigrationSet::new("spoiling", Box::new(SpoilingMigration))];
                MigrationRunner::run(&pool, &spoiling)
                    .await
                    .expect_err("its connection can't be put back");
                limited("not put back").await;
            },
        )
        .await;
    }
}
