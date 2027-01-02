//! Postgres backend for [`crate::session::SessionStore`].
//!
//! Part of active-active horizontal scaling (inc1b). `JsonlSessionStore`
//! keeps an authoritative in-memory cache per agent workspace, so two hubs
//! diverge and the full-rewrite `save` loses updates. This backend moves the
//! session store to the shared Postgres so any instance serves any session,
//! and it is read-through (no authoritative cache).
//!
//! ## Async-to-sync bridge
//!
//! [`crate::session::SessionStore`] is synchronous (matching the historical
//! file API). `tokio_postgres` is async. We bridge with the same shim every
//! other store uses, hardened so it never panics when a store method is
//! called from inside `spawn_blocking` (the redaction sweep does this): on a
//! multi-threaded runtime [`tokio::task::block_in_place`] offloads the
//! blocking await; otherwise the current (blocking-pool) thread drives the
//! future directly via `Handle::block_on`.
//!
//! ## Concurrency model
//!
//! - `get_or_create` → `INSERT … ON CONFLICT DO NOTHING` then select-active,
//!   so two concurrent creators converge on one active session (the partial
//!   unique index `(tenant_id, agent_id, channel, owner) WHERE NOT sealed`,
//!   and on a hub the single-tenant one it keeps beside it; see V011).
//!
//! ## Tenants
//!
//! Every row carries a `tenant_id`; a store built with
//! [`PostgresSessionStore::with_shared_pool_in_tenant`] binds its tenant into
//! every query and runs each method in a transaction that publishes it as
//! `app.tenant_id`, for row-level security to enforce the same boundary. A
//! store without a tenant (the hub) reads and writes the `'default'` tenant
//! outside any such transaction, as it always has.
//! - `save` → optimistic `revision` with append-preserving conflict
//!   resolution inside one `SELECT … FOR UPDATE` transaction: if the row's
//!   `revision` still equals the caller's `loaded_revision`, apply the
//!   incoming `messages` exactly; otherwise append only the incoming
//!   messages whose `id` isn't already stored. This never loses an appended
//!   turn while still letting compaction/edits (which reduce messages) apply
//!   when uncontended.
//! - Mutations (`reset`/`truncate`/`delete_message`/redaction/model/label)
//!   run under `SELECT … FOR UPDATE`, honouring the trait's "mutate under the
//!   store lock" contract.

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use deadpool_postgres::{Object, Transaction};
use eyre::{Context, Result};
use tokio_postgres::types::ToSql;
use uuid::Uuid;
use workforce_core::origin::{App, MessageOrigin, Mode};

use crate::postgres::{
    MigrationRun, MigrationRunner, MigrationSet, PostgresConfig, PostgresError, PostgresPool,
};
use crate::session::{
    any_user_row_after, appended, assert_store_owned, compute_stats, context_usage_for,
    coordination_score, delete_live_message, discarded_metadata_keys, format_excerpt_rows,
    is_searched, matches_every_term, message_to_transcript_entry, owning, paginate_entries,
    rank_search_results, reassigned_channel, replies_to, scrub_message, scrub_messages,
    search_terms, store_owned, tool_calls_for, ArchivePage, DeletedMessage, InterruptedTurn,
    JournalEntry, MessageFind, MessageRole, Reassigned, RedactionStats, RowTest, Session,
    SessionAttachment, SessionContextType, SessionContextUsage, SessionExport, SessionKind,
    SessionMessage, SessionSearchResult, SessionStats, SessionStore, SetAside, SetAsideRows,
    SetAsideStale, ThreadHit, ThreadHitCursor, ThreadSearch, ToolCallRecord, TranscriptEntry,
    TurnPrincipal, UnknownCursor, CARRYING_KEY, THREAD_HITS_MAX,
};

mod embedded {
    refinery::embed_migrations!("migrations/sessions");
}

/// How stale a heartbeat marks its owner dead. Six missed beats at the hub's
/// 15s cadence — long enough to ride out a GC pause or a saturated pool,
/// short enough that a crashed instance's sessions free in under two minutes.
pub const HEARTBEAT_STALE_SECS: u64 = 90;

/// The tenant every row belongs to when the store is not scoped to one: the
/// hub has no tenants, so all of its rows carry this value.
const DEFAULT_TENANT: &str = "default";

/// How long a turn's end waits for a connection while the pool is busy,
/// where the pool's own borrow wait would give it up: its save given up
/// fails the turn after its answer went out, and the turn is answered
/// again. Any other save is held to the pool's own waits.
const TURN_END_WAIT: Duration = Duration::from_secs(2 * 60);

/// How long one statement of a serving hub's may take, a wait for a lock
/// included ([`PostgresSessionStore::build_serving_pool`]): longer than
/// anyone waits on a read, a search or a save, as a turn whose save fails is
/// answered again, yet never for ever, as whatever asked holds its thread and
/// its turn meanwhile. What takes all of an agent's or a person's sessions
/// at once has no limit ([`workforce_postgres::UNLIMITED`]).
const STATEMENT_WITHIN: Duration = Duration::from_secs(2 * 60);

/// Postgres backend for the conversation session store. Shared across all
/// agents on one pool; every query is scoped by `tenant_id` and `agent_id`.
pub struct PostgresSessionStore {
    pool: PostgresPool,
    /// The tenant whose rows this store reads and writes. `None` is the hub,
    /// which has no tenants: its rows live under [`DEFAULT_TENANT`] and its
    /// queries run outside any tenant transaction.
    tenant: Option<String>,
    agent_id: String,
    /// Identifies this process in `turn_claims.owner_instance` and
    /// `instance_heartbeats` — the process-wide id, fresh-nonced per boot, so
    /// a restarted process never matches its predecessor's claims.
    instance_id: String,
}

/// The connection a store method runs on. Scoped to a tenant it is a
/// transaction carrying `app.tenant_id` so a row-level security policy can
/// read it; the setting is transaction-local, so it ends with the
/// transaction instead of riding the pooled connection to its next borrower
/// (the same leak `workforce_postgres::migrations` guards `search_path`
/// against). Unscoped — the hub — it is the bare connection as before.
enum Scoped<'a> {
    Plain(&'a Object),
    Tenant(Transaction<'a>),
}

impl Scoped<'_> {
    async fn execute(
        &self,
        statement: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<u64, tokio_postgres::Error> {
        match self {
            Self::Plain(conn) => conn.execute(statement, params).await,
            Self::Tenant(tx) => tx.execute(statement, params).await,
        }
    }

    async fn query(
        &self,
        statement: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Vec<tokio_postgres::Row>, tokio_postgres::Error> {
        match self {
            Self::Plain(conn) => conn.query(statement, params).await,
            Self::Tenant(tx) => tx.query(statement, params).await,
        }
    }

    async fn query_one(
        &self,
        statement: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<tokio_postgres::Row, tokio_postgres::Error> {
        match self {
            Self::Plain(conn) => conn.query_one(statement, params).await,
            Self::Tenant(tx) => tx.query_one(statement, params).await,
        }
    }

    async fn query_opt(
        &self,
        statement: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Option<tokio_postgres::Row>, tokio_postgres::Error> {
        match self {
            Self::Plain(conn) => conn.query_opt(statement, params).await,
            Self::Tenant(tx) => tx.query_opt(statement, params).await,
        }
    }

    /// Commit the tenant transaction, if there is one.
    async fn finish(self) -> Result<()> {
        if let Self::Tenant(tx) = self {
            tx.commit().await?;
        }
        Ok(())
    }
}

impl PostgresSessionStore {
    /// Schema this store owns. All session tables live under it.
    pub const SCHEMA: &'static str = "sessions";

    /// Build a [`PostgresPool`] with `search_path` pinned to the sessions
    /// schema, so unqualified table names always resolve. Used by
    /// [`Self::new`] / [`Self::with_pool`] and reusable by the migration tool.
    pub fn build_pool(config: &PostgresConfig) -> Result<PostgresPool, PostgresError> {
        PostgresPool::from_config_with_session_init(
            config,
            &["SET search_path TO sessions, public"],
        )
    }

    /// [`Self::build_pool`] for a hub that serves from it: Postgres gives up
    /// on any one statement after [`STATEMENT_WITHIN`].
    pub fn build_serving_pool(config: &PostgresConfig) -> Result<PostgresPool, PostgresError> {
        Self::build_pool_within(config, STATEMENT_WITHIN)
    }

    /// [`Self::build_pool`], each statement held to `within`.
    pub fn build_pool_within(
        config: &PostgresConfig,
        within: Duration,
    ) -> Result<PostgresPool, PostgresError> {
        PostgresPool::from_config_with_session_init(
            config,
            &[
                "SET search_path TO sessions, public",
                &workforce_postgres::statement_limit(within),
            ],
        )
    }

    /// Build a schema-pinned pool, run pending migrations once, and return a
    /// store handle scoped to `agent_id`.
    pub async fn new(config: &PostgresConfig, agent_id: impl Into<String>) -> Result<Arc<Self>> {
        let pool = Self::build_pool(config).context("building sessions pool")?;
        Self::with_pool(pool, agent_id).await
    }

    /// Variant taking an already-built (schema-pinned) pool. Runs migrations;
    /// idempotent under the shared advisory lock. Used by tests and by the
    /// hub, which builds one shared pool and constructs per-agent stores from
    /// it via [`Self::with_shared_pool`].
    pub async fn with_pool(pool: PostgresPool, agent_id: impl Into<String>) -> Result<Arc<Self>> {
        run_session_migrations(&pool).await?;
        Ok(Self::with_shared_pool(pool, agent_id))
    }

    /// Construct a per-agent store from an already-migrated shared pool,
    /// without re-running migrations. The hub builds the pool + runs
    /// migrations once at startup, then mints one of these per agent.
    pub fn with_shared_pool(pool: PostgresPool, agent_id: impl Into<String>) -> Arc<Self> {
        Arc::new(Self {
            pool,
            tenant: None,
            agent_id: agent_id.into(),
            instance_id: crate::instance::process_instance_id().to_string(),
        })
    }

    /// A per-agent store confined to one tenant's rows. Every method runs in
    /// a transaction that publishes the tenant as `app.tenant_id`, so a
    /// row-level security policy on the session tables can enforce the same
    /// boundary the queries draw.
    pub fn with_shared_pool_in_tenant(
        pool: PostgresPool,
        tenant: impl Into<String>,
        agent_id: impl Into<String>,
    ) -> Arc<Self> {
        Arc::new(Self {
            pool,
            tenant: Some(tenant.into()),
            agent_id: agent_id.into(),
            instance_id: crate::instance::process_instance_id().to_string(),
        })
    }

    /// Forget agent `agent`'s sessions in the hub's rows (the untenanted
    /// ones): their transcripts and archives, turn claims and journals, and
    /// the Desk read points kept on them. Nobody else's: no other agent's
    /// row, and no person's read floor (which names no agent). For an agent
    /// a hub no longer serves, a machine's old Desk agent. Every table is
    /// named in this store's schema ([`Self::SCHEMA`]), so Desk's own
    /// records (its `desk` schema's sessions, terminals, rooms, lines) are
    /// never reached whatever the connection's search path. In one
    /// transaction, however long an agent's whole archive takes; the
    /// sessions forgotten.
    pub async fn forget_agent(pool: &PostgresPool, agent: &str) -> Result<u64> {
        if agent.is_empty() {
            eyre::bail!("no agent named to forget");
        }
        let mut conn = pool.get().await?;
        let tx = conn.transaction().await?;
        tx.batch_execute(workforce_postgres::UNLIMITED).await?;
        let tenant = DEFAULT_TENANT;
        tx.execute(
            "DELETE FROM sessions.session_archive
              WHERE tenant_id = $1
                AND session_id IN
                    (SELECT id FROM sessions.sessions WHERE tenant_id = $1 AND agent_id = $2)",
            &[&tenant, &agent],
        )
        .await?;
        for table in ["turn_claims", "turn_journal", "desk_reads"] {
            tx.execute(
                &format!("DELETE FROM sessions.{table} WHERE tenant_id = $1 AND agent_id = $2"),
                &[&tenant, &agent],
            )
            .await?;
        }
        let forgotten = tx
            .execute(
                "DELETE FROM sessions.sessions WHERE tenant_id = $1 AND agent_id = $2",
                &[&tenant, &agent],
            )
            .await?;
        tx.commit().await?;
        Ok(forgotten)
    }

    /// Same store shape with an explicit owner identity — tests use this to
    /// model a second hub process on the shared pool.
    #[cfg(any(test, feature = "test-support"))]
    pub fn with_shared_pool_as(
        pool: PostgresPool,
        agent_id: impl Into<String>,
        instance_id: impl Into<String>,
    ) -> Arc<Self> {
        Arc::new(Self {
            pool,
            tenant: None,
            agent_id: agent_id.into(),
            instance_id: instance_id.into(),
        })
    }

    /// The tenant bound into every query: the scoped tenant, or the default
    /// every unscoped row belongs to.
    fn tenant_id(&self) -> &str {
        self.tenant.as_deref().unwrap_or(DEFAULT_TENANT)
    }

    /// The connection a method runs its queries on: a tenant transaction
    /// when scoped, the bare connection otherwise. Pair with
    /// [`Scoped::finish`].
    async fn scope<'a>(&self, conn: &'a mut Object) -> Result<Scoped<'a>> {
        if self.tenant.is_none() {
            return Ok(Scoped::Plain(conn));
        }
        let tx = conn.transaction().await?;
        self.bind_tenant(&tx).await?;
        Ok(Scoped::Tenant(tx))
    }

    /// [`Self::scope`] for merging or deleting a person: always one
    /// transaction, and however long it takes.
    async fn scope_whole<'a>(&self, conn: &'a mut Object) -> Result<Scoped<'a>> {
        let tx = conn.transaction().await?;
        tx.batch_execute(workforce_postgres::UNLIMITED).await?;
        self.bind_tenant(&tx).await?;
        Ok(Scoped::Tenant(tx))
    }

    /// Publish the scoped tenant to a transaction this method opened itself.
    /// `set_config(…, true)` is transaction-local: the setting cannot
    /// outlive the transaction, so it never reaches the pool's next borrower.
    async fn bind_tenant(&self, tx: &Transaction<'_>) -> Result<()> {
        if let Some(tenant) = &self.tenant {
            tx.execute("SELECT set_config('app.tenant_id', $1, true)", &[tenant])
                .await?;
        }
        Ok(())
    }

    /// What a scoped query sees as `app.tenant_id`, read the way a row-level
    /// security policy would.
    #[cfg(test)]
    async fn tenant_setting_as_seen_by_a_query(&self) -> Result<Option<String>> {
        let mut conn = self.pool.get().await?;
        let scoped = self.scope(&mut conn).await?;
        let row = scoped
            .query_one("SELECT current_setting('app.tenant_id', true)", &[])
            .await?;
        scoped.finish().await?;
        Ok(row.get(0))
    }

    /// Run a `Result`-returning future to completion, blocking the calling
    /// thread. Safe from a runtime worker (`block_in_place`) and from a
    /// blocking-pool thread (`Handle::block_on`) — see the module note.
    fn block_on<F, T>(&self, fut: F) -> Result<T>
    where
        F: std::future::Future<Output = Result<T>>,
    {
        let handle = tokio::runtime::Handle::current();
        match handle.runtime_flavor() {
            tokio::runtime::RuntimeFlavor::MultiThread => {
                tokio::task::block_in_place(|| handle.block_on(fut))
            }
            _ => handle.block_on(fut),
        }
    }
}

/// Apply the embedded sessions migration set (V001..) against a pool.
/// Idempotent — refinery records applied versions and skips them.
///
/// A migration that gives up waiting for its table's lock (V014 bounds its
/// wait to 5s, so it never queues behind long reads) is tried again with
/// backoff for [`LOCK_RETRY_FOR`] before the boot fails: two replicas
/// booting together, or a long read, only delay it.
pub async fn run_session_migrations(pool: &PostgresPool) -> Result<()> {
    retry_lock_timeouts(LOCK_RETRY_FOR, LOCK_RETRY_FIRST, || async {
        let set = MigrationSet::new(
            PostgresSessionStore::SCHEMA,
            Box::new(EmbeddedSessionMigrations) as Box<dyn MigrationRun>,
        );
        MigrationRunner::run(pool, &[set])
            .await
            .context("running session migrations")
    })
    .await
}

/// How long session migrations are retried while they time out on a lock.
pub const LOCK_RETRY_FOR: std::time::Duration = std::time::Duration::from_secs(120);
/// The first wait between them; each later one doubles, up to 15s.
const LOCK_RETRY_FIRST: std::time::Duration = std::time::Duration::from_secs(1);

/// Runs `attempt` until it succeeds, fails other than by a lock timeout, or
/// `budget` is spent waiting `first` and then twice as long each time.
pub(crate) async fn retry_lock_timeouts<F, Fut>(
    budget: std::time::Duration,
    first: std::time::Duration,
    mut attempt: F,
) -> Result<()>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<()>>,
{
    let started = tokio::time::Instant::now();
    let mut wait = first;
    loop {
        match attempt().await {
            Err(e) if lock_timed_out(&e) && started.elapsed() + wait <= budget => {
                tracing::warn!(error = %format!("{e:#}"), wait_secs = wait.as_secs_f32(), "a session migration waited too long for a lock; trying again");
                tokio::time::sleep(wait).await;
                wait = (wait * 2).min(std::time::Duration::from_secs(15));
            }
            done => return done,
        }
    }
}

/// Whether `error` is Postgres giving up on a lock (`lock_timeout`,
/// `55P03`), as the shared runner reports it.
fn lock_timed_out(error: &eyre::Report) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<workforce_postgres::PostgresError>()
            .is_some_and(workforce_postgres::PostgresError::is_lock_not_available)
    })
}

struct EmbeddedSessionMigrations;

#[async_trait::async_trait]
impl MigrationRun for EmbeddedSessionMigrations {
    async fn run(&self, client: &mut tokio_postgres::Client) -> Result<(), PostgresError> {
        workforce_postgres::run_embedded(embedded::migrations::runner(), client).await?;
        Ok(())
    }
}

// ─── Row helpers ─────────────────────────────────────────────────────────

/// Ceiling on one agent's interrupted-turn scan. Reached only on the first
/// sweep after an upgrade, when every pre-migration marker in the table
/// becomes visible at once; the sweep repeats every 15 minutes, so a bounded
/// pass still drains the backlog.
const RESUME_SCAN_LIMIT: i64 = 1_000;

fn parse_uuid(id: &str) -> Result<Uuid> {
    Uuid::parse_str(id).with_context(|| format!("invalid session UUID: {id}"))
}

/// Metadata keys where a stale-baseline save's intent is discarded: the
/// caller's value differs from the stored one, whether that is an addition, a
/// change, or a removal the merge declines to apply. Pure; drives the warning
/// that makes a dropped write visible instead of leaving it to be
/// reconstructed from behaviour weeks later.
/// Name what a save's metadata intent lost, on the two branches that keep the
/// stored blob instead of the caller's. Silence here is what made a dropped
/// marker take a forensic dig to find.
fn warn_discarded_metadata(
    session: &Session,
    incoming: &serde_json::Value,
    kept: &serde_json::Value,
    stored_row: &tokio_postgres::Row,
    branch: &'static str,
) {
    let discarded = discarded_metadata_keys(incoming, kept);
    if !discarded.is_empty() {
        tracing::warn!(
            session_id = %session.id,
            branch,
            baseline = ?session.loaded_revision,
            current = stored_row.get::<_, i64>(0),
            discarded_metadata_keys = ?discarded,
            "Session save: metadata not applied"
        );
    }
}

fn kind_to_str(kind: &SessionKind) -> &'static str {
    match kind {
        SessionKind::Main => "main",
        SessionKind::Isolated => "isolated",
        SessionKind::SubAgent => "sub_agent",
    }
}

fn kind_from_str(s: &str) -> SessionKind {
    match s {
        "isolated" => SessionKind::Isolated,
        "sub_agent" => SessionKind::SubAgent,
        _ => SessionKind::Main,
    }
}

fn context_type_to_str(ct: &SessionContextType) -> &'static str {
    match ct {
        SessionContextType::Dm => "dm",
        SessionContextType::Group => "group",
        SessionContextType::Thread => "thread",
    }
}

fn context_type_from_str(s: &str) -> Option<SessionContextType> {
    match s {
        "dm" => Some(SessionContextType::Dm),
        "group" => Some(SessionContextType::Group),
        "thread" => Some(SessionContextType::Thread),
        _ => None,
    }
}

fn role_to_str(role: &MessageRole) -> &'static str {
    match role {
        MessageRole::User => "user",
        MessageRole::Assistant => "assistant",
        MessageRole::System => "system",
        MessageRole::Tool => "tool",
    }
}

/// Columns selected by every full-session read, in `row_to_session` order.
const SESSION_COLUMNS: &str = "id, label, channel, owner, agent_id, kind, context_type, \
     created_at, updated_at, metadata, total_tokens, compaction_history, model_override, \
     message_count, messages, revision";

/// Build a hydrated [`Session`] from a full row. `messages` comes from the
/// JSONB blob; `loaded_revision` is stamped from the row for the
/// append-preserving `save`.
fn row_to_session(r: &tokio_postgres::Row) -> Result<Session> {
    let id: Uuid = r.get(0);
    let context_type: Option<String> = r.get(6);
    let compaction_json: serde_json::Value = r.get(11);
    let messages_json: serde_json::Value = r.get(14);
    let mut session = Session {
        id: id.to_string(),
        label: r.get(1),
        channel: r.get(2),
        owner: r.get(3),
        agent_id: r.get(4),
        kind: kind_from_str(r.get::<_, &str>(5)),
        context_type: context_type.as_deref().and_then(context_type_from_str),
        messages: serde_json::from_value(messages_json).context("decode session messages")?,
        created_at: r.get(7),
        updated_at: r.get(8),
        metadata: r.get(9),
        total_tokens: r.get::<_, i64>(10) as u64,
        compaction_history: serde_json::from_value(compaction_json)
            .context("decode compaction history")?,
        model_override: r.get(12),
        cached_message_count: None,
        loaded_revision: Some(r.get::<_, i64>(15)),
        read_message_ids: Default::default(),
        read_as: None,
    };
    session.mark_read();
    Ok(session)
}

/// Build a session shell (empty `messages`, populated `message_count`,
/// `loaded_revision` set) from a row that does NOT select `messages`. Used by
/// `list`/`list_since`/`find` so the lifecycle sweep's no-hydration
/// assumption holds. Column order matches [`SHELL_COLUMNS`].
fn row_to_shell(r: &tokio_postgres::Row) -> Result<Session> {
    let id: Uuid = r.get(0);
    let context_type: Option<String> = r.get(6);
    let compaction_json: serde_json::Value = r.get(11);
    let message_count: i32 = r.get(13);
    let mut shell = Session {
        id: id.to_string(),
        label: r.get(1),
        channel: r.get(2),
        owner: r.get(3),
        agent_id: r.get(4),
        kind: kind_from_str(r.get::<_, &str>(5)),
        context_type: context_type.as_deref().and_then(context_type_from_str),
        messages: Vec::new(),
        created_at: r.get(7),
        updated_at: r.get(8),
        metadata: r.get(9),
        total_tokens: r.get::<_, i64>(10) as u64,
        compaction_history: serde_json::from_value(compaction_json)
            .context("decode compaction history")?,
        model_override: r.get(12),
        // Mirrors SessionMeta::into_session: only mark a shell when there is
        // something to hydrate, so message_count() answers correctly.
        cached_message_count: (message_count > 0).then_some(message_count as usize),
        loaded_revision: Some(r.get::<_, i64>(14)),
        read_message_ids: Default::default(),
        read_as: None,
    };
    shell.mark_read();
    Ok(shell)
}

/// Projection for shells — same as full, minus the heavy `messages` blob.
/// Column order matches [`row_to_shell`].
const SHELL_COLUMNS: &str = "id, label, channel, owner, agent_id, kind, context_type, \
     created_at, updated_at, metadata, total_tokens, compaction_history, model_override, \
     message_count, revision";

/// Serialise the parts of a session the `sessions` row stores. Returns the
/// owned values bound into INSERT/UPDATE; promoted columns mirror the
/// metadata accessors so reads round-trip faithfully.
struct SessionRow {
    id: Uuid,
    messages: serde_json::Value,
    metadata: serde_json::Value,
    compaction_history: serde_json::Value,
    sealed: bool,
    seq: i64,
    prev_session_id: Option<Uuid>,
    message_count: i32,
    total_tokens: i64,
}

impl SessionRow {
    fn from_session(s: &Session) -> Result<Self> {
        // Postgres rejects NUL in text/jsonb; binary tool output can smuggle
        // NULs into message content, and a save must never fail on that.
        let mut messages = serde_json::to_value(&s.messages).context("encode session messages")?;
        crate::pg_text::strip_nuls_json(&mut messages);
        let mut metadata = s.metadata.clone();
        crate::pg_text::strip_nuls_json(&mut metadata);
        let mut compaction_history =
            serde_json::to_value(&s.compaction_history).context("encode compaction history")?;
        crate::pg_text::strip_nuls_json(&mut compaction_history);
        Ok(Self {
            id: parse_uuid(&s.id)?,
            messages,
            metadata,
            compaction_history,
            sealed: s.is_sealed(),
            seq: s.seq() as i64,
            prev_session_id: s.prev_session_id().map(parse_uuid).transpose()?,
            message_count: s.message_count() as i32,
            total_tokens: s.total_tokens as i64,
        })
    }
}

impl SessionStore for PostgresSessionStore {
    fn find(&self, channel: &str, owner: &str) -> Result<Option<Session>> {
        let channel = channel.to_string();
        let owner = owner.to_string();
        self.block_on(async move {
            let mut conn = self.pool.get().await?;
            let scoped = self.scope(&mut conn).await?;
            // The active session is the newest unsealed member sharing
            // (tenant_id, agent_id, channel, owner); the partial-unique index
            // makes this at most one row, but ORDER BY seq DESC matches the
            // file store.
            let row = scoped
                .query_opt(
                    &format!(
                        "SELECT {SHELL_COLUMNS} FROM sessions
                         WHERE agent_id = $1 AND channel = $2 AND owner = $3 AND NOT sealed
                           AND tenant_id = $4
                         ORDER BY seq DESC LIMIT 1"
                    ),
                    &[&self.agent_id, &channel, &owner, &self.tenant_id()],
                )
                .await?;
            scoped.finish().await?;
            row.as_ref().map(row_to_shell).transpose()
        })
    }

    fn get_or_create(&self, channel: &str, owner: &str, agent_id: &str) -> Result<Session> {
        let channel = channel.to_string();
        let owner = owner.to_string();
        let agent_id = agent_id.to_string();
        self.block_on(async move {
            let mut conn = self.pool.get().await?;
            let scoped = self.scope(&mut conn).await?;
            // Insert a fresh active session; a concurrent creator that won the
            // partial-unique race makes this a no-op. Either way the active
            // row is then selected, so both callers converge on one session.
            let mut fresh = Session::new(&channel, &owner, &agent_id);
            fresh.label = Some(format!("{channel}:{owner}"));
            let row = SessionRow::from_session(&fresh)?;
            // Insert a fresh active session; a concurrent creator that won the
            // partial-unique race makes this a no-op. A concurrent *seal* can
            // remove the active row between the insert and the select, so retry
            // rather than failing the turn when the select finds none.
            //
            // No ON CONFLICT target: a hub carries the single-tenant active
            // index beside the tenant-first one (V011 keeps it for a rolling
            // deploy), and a race that lands on an index the clause did not
            // name is a unique violation, not a no-op. Named by none, every
            // unique index arbitrates; the only other one is the fresh UUID.
            for _ in 0..5 {
                scoped
                    .execute(
                        "INSERT INTO sessions
                         (id, tenant_id, agent_id, channel, owner, label, kind, context_type,
                          created_at, updated_at, total_tokens, message_count, model_override,
                          compaction_history, metadata, messages, sealed, seq, prev_session_id,
                          revision)
                         VALUES ($1, $10, $2, $3, $4, $5, $6, NULL, $7, $8, 0, 0, NULL, '[]'::jsonb,
                                 $9, '[]'::jsonb, FALSE, 0, NULL, 0)
                         ON CONFLICT DO NOTHING",
                        &[
                            &row.id,
                            &self.agent_id,
                            &channel,
                            &owner,
                            &fresh.label,
                            &kind_to_str(&fresh.kind),
                            &fresh.created_at,
                            &fresh.updated_at,
                            &row.metadata,
                            &self.tenant_id(),
                        ],
                    )
                    .await?;
                if let Some(found) = scoped
                    .query_opt(
                        &format!(
                            "SELECT {SESSION_COLUMNS} FROM sessions
                             WHERE agent_id = $1 AND channel = $2 AND owner = $3 AND NOT sealed
                               AND tenant_id = $4
                             ORDER BY seq DESC LIMIT 1"
                        ),
                        &[&self.agent_id, &channel, &owner, &self.tenant_id()],
                    )
                    .await?
                {
                    scoped.finish().await?;
                    return row_to_session(&found);
                }
            }
            eyre::bail!("get_or_create: active session repeatedly vanished under concurrent seals")
        })
    }

    fn save(&self, session: &Session) -> Result<()> {
        self.save_returning_revision(session, &[], Duration::ZERO)
            .map(drop)
    }

    fn save_refreshing(&self, session: &mut Session) -> Result<()> {
        self.save_refreshing_owning(session, &[])
    }

    fn save_refreshing_owning(&self, session: &mut Session, owned: &[&str]) -> Result<()> {
        self.saved_refreshing(session, owned, Duration::ZERO)
    }

    fn save_turn_end(&self, session: &mut Session, owned: &[&str]) -> Result<()> {
        self.saved_refreshing(session, owned, TURN_END_WAIT)
    }

    fn save_if_current(&self, session: &Session, owned: &[&str]) -> Result<bool> {
        let (Some(revision), None) = (session.loaded_revision, session.cached_message_count) else {
            return Ok(false);
        };
        let row = SessionRow::from_session(session)?;
        self.block_on(async move {
            let mut conn = self.pool.get().await?;
            let tx = conn.transaction().await?;
            self.bind_tenant(&tx).await?;
            let Some(stored) = tx
                .query_opt(
                    "SELECT metadata FROM sessions
                     WHERE id = $1 AND agent_id = $2 AND tenant_id = $3 AND revision = $4
                     FOR UPDATE",
                    &[&row.id, &self.agent_id, &self.tenant_id(), &revision],
                )
                .await?
            else {
                return Ok(false);
            };
            let metadata = owning(stored.get(0), &row.metadata, owned);
            let n = tx
                .execute(
                    "UPDATE sessions SET label = $1, kind = $2, context_type = $3, updated_at = $4,
                         total_tokens = $5, message_count = $6, model_override = $7,
                         compaction_history = $8, metadata = $9, messages = $10, sealed = $11,
                         seq = $12, prev_session_id = $13, revision = revision + 1
                     WHERE id = $14 AND agent_id = $15 AND tenant_id = $16 AND revision = $17",
                    &[
                        &session.label,
                        &kind_to_str(&session.kind),
                        &session.context_type.as_ref().map(context_type_to_str),
                        &session.updated_at,
                        &row.total_tokens,
                        &row.message_count,
                        &session.model_override,
                        &row.compaction_history,
                        &metadata,
                        &row.messages,
                        &row.sealed,
                        &row.seq,
                        &row.prev_session_id,
                        &row.id,
                        &self.agent_id,
                        &self.tenant_id(),
                        &revision,
                    ],
                )
                .await?;
            tx.commit().await?;
            Ok(n == 1)
        })
    }

    /// Writes the promoted columns only, and deliberately does not bump
    /// `revision`: nothing else reads or writes them, so they sit outside the
    /// versioned set and bumping would manufacture CAS misses for the very
    /// turn this record belongs to.
    fn begin_turn(
        &self,
        session_id: &str,
        message_id: Option<&str>,
        principal: &TurnPrincipal,
    ) -> Result<String> {
        let id = parse_uuid(session_id)?;
        let token = Uuid::new_v4().to_string();
        let issued = token.clone();
        self.block_on(async move {
            let mut conn = self.pool.get().await?;
            let scoped = self.scope(&mut conn).await?;
            let updated = scoped
                .execute(
                    "UPDATE sessions
                        SET turn_instance = $1, turn_started_at = $2, turn_message_id = $3,
                            turn_token = $4, turn_run_as = $5, turn_bill_to = $6,
                            turn_principal_token = $4
                      WHERE id = $7 AND agent_id = $8 AND tenant_id = $9",
                    &[
                        &self.instance_id,
                        &Utc::now(),
                        &message_id,
                        &issued,
                        &principal.run_as,
                        &principal.bill_to,
                        &id,
                        &self.agent_id,
                        &self.tenant_id(),
                    ],
                )
                .await?;
            scoped.finish().await?;
            if updated == 0 {
                eyre::bail!("Session not found: {session_id}");
            }
            Ok(())
        })?;
        Ok(token)
    }

    fn end_turn(&self, session_id: &str, token: &str) -> Result<bool> {
        let id = parse_uuid(session_id)?;
        self.block_on(async move {
            let mut conn = self.pool.get().await?;
            let scoped = self.scope(&mut conn).await?;
            let ended = scoped
                .execute(
                    "UPDATE sessions
                        SET turn_instance = NULL, turn_started_at = NULL, turn_message_id = NULL,
                            turn_token = NULL, turn_run_as = NULL, turn_bill_to = NULL,
                            turn_principal_token = NULL
                      WHERE id = $1 AND agent_id = $2 AND turn_token = $3 AND tenant_id = $4",
                    &[&id, &self.agent_id, &token, &self.tenant_id()],
                )
                .await?;
            scoped.finish().await?;
            Ok(ended > 0)
        })
    }

    fn journal_append(&self, session_id: &str, entry: &JournalEntry) -> Result<()> {
        let body = serde_json::to_value(entry)?;
        self.block_on(async move {
            let mut conn = self.pool.get().await?;
            let scoped = self.scope(&mut conn).await?;
            scoped
                .execute(
                    "INSERT INTO turn_journal
                     (tenant_id, agent_id, session_id, call_id, entry_key, entry)
                     VALUES ($6, $1, $2, $3, $4, $5)
                     ON CONFLICT DO NOTHING",
                    &[
                        &self.agent_id,
                        &session_id,
                        &entry.call,
                        &entry.key(),
                        &body,
                        &self.tenant_id(),
                    ],
                )
                .await?;
            scoped.finish().await
        })
    }

    fn journal(&self, session_id: &str) -> Result<Vec<JournalEntry>> {
        self.block_on(async move {
            let mut conn = self.pool.get().await?;
            let scoped = self.scope(&mut conn).await?;
            let rows = scoped
                .query(
                    "SELECT entry FROM turn_journal
                      WHERE agent_id = $1 AND session_id = $2 AND tenant_id = $3
                      ORDER BY seq",
                    &[&self.agent_id, &session_id, &self.tenant_id()],
                )
                .await?;
            scoped.finish().await?;
            Ok(rows
                .iter()
                .filter_map(|row| {
                    serde_json::from_value(row.get(0))
                        .map_err(|e| {
                            tracing::warn!(session_id, error = %e, "Skipping an unreadable journal entry")
                        })
                        .ok()
                })
                .collect())
        })
    }

    fn journal_clear(&self, session_id: &str) -> Result<()> {
        self.block_on(async move {
            let mut conn = self.pool.get().await?;
            let scoped = self.scope(&mut conn).await?;
            scoped
                .execute(
                    "DELETE FROM turn_journal
                      WHERE agent_id = $1 AND session_id = $2 AND tenant_id = $3",
                    &[&self.agent_id, &session_id, &self.tenant_id()],
                )
                .await?;
            scoped.finish().await
        })
    }

    fn journals(&self, prefix: &str) -> Result<Vec<String>> {
        self.block_on(async move {
            let mut conn = self.pool.get().await?;
            let scoped = self.scope(&mut conn).await?;
            let rows = scoped
                .query(
                    "SELECT DISTINCT session_id FROM turn_journal
                      WHERE agent_id = $1 AND starts_with(session_id, $2) AND tenant_id = $3",
                    &[&self.agent_id, &prefix, &self.tenant_id()],
                )
                .await?;
            scoped.finish().await?;
            Ok(rows.iter().map(|row| row.get(0)).collect())
        })
    }

    /// Served by the `sessions_turn_active` partial index. `RESUME_SCAN_LIMIT`
    /// bounds a sweep that finds an unexpected backlog; oldest first, so a
    /// bounded pass still drains it.
    /// One statement, no `revision` bump — see the trait doc for the
    /// end-of-turn precondition that makes both sound.
    fn merge_metadata(
        &self,
        session_id: &str,
        patch: serde_json::Map<String, serde_json::Value>,
        remove: &[&str],
    ) -> Result<()> {
        if patch.is_empty() && remove.is_empty() {
            return Ok(());
        }
        let id = parse_uuid(session_id)?;
        let patch = serde_json::Value::Object(patch);
        let remove: Vec<&str> = remove.to_vec();
        self.block_on(async move {
            let mut conn = self.pool.get().await?;
            let scoped = self.scope(&mut conn).await?;
            scoped
                .execute(
                    "UPDATE sessions
                    SET metadata = (CASE WHEN jsonb_typeof(metadata) = 'object'
                                         THEN metadata ELSE '{}'::jsonb END - $1::text[])
                                   || $2::jsonb
                  WHERE id = $3 AND agent_id = $4 AND tenant_id = $5",
                    &[&remove, &patch, &id, &self.agent_id, &self.tenant_id()],
                )
                .await?;
            scoped.finish().await
        })
    }

    /// One conditional statement, so two replicas' takers never both win. A
    /// taker is live by the rule a turn claim is stolen by: a fresh
    /// heartbeat.
    fn take_pass(&self, session_id: &str, passes: u32) -> Result<bool> {
        let id = parse_uuid(session_id)?;
        let passes = i64::from(passes);
        self.block_on(async move {
            let mut conn = self.pool.get().await?;
            let scoped = self.scope(&mut conn).await?;
            let taken = scoped
                .execute(
                    "UPDATE sessions
                        SET metadata = jsonb_set(metadata, ARRAY[$1, 'taker'], to_jsonb($2::text))
                      WHERE id = $3 AND agent_id = $4 AND tenant_id = $5
                        AND metadata->$1->'due' = 'true'::jsonb
                        AND metadata->$1->'passes' = to_jsonb($6::bigint)
                        AND (metadata->$1->>'taker' IS NULL
                             OR (metadata->$1->>'taker' <> $2
                                 AND NOT EXISTS (
                                     SELECT 1 FROM instance_heartbeats h
                                      WHERE h.instance_id = metadata->$1->>'taker'
                                        AND h.last_seen >= now() - make_interval(secs => $7::double precision))))",
                    &[
                        &CARRYING_KEY,
                        &self.instance_id,
                        &id,
                        &self.agent_id,
                        &self.tenant_id(),
                        &passes,
                        &(HEARTBEAT_STALE_SECS as f64),
                    ],
                )
                .await?;
            scoped.finish().await?;
            Ok(taken == 1)
        })
    }

    fn claim_store_owned(&self, session_id: &str, key: &str) -> Result<Option<serde_json::Value>> {
        assert_store_owned(key);
        let id = parse_uuid(session_id)?;
        let key = key.to_string();
        self.block_on(async move {
            let mut conn = self.pool.get().await?;
            let scoped = self.scope(&mut conn).await?;
            let claimed = scoped
                .query_opt(
                    "UPDATE sessions
                        SET metadata = jsonb_set(
                                CASE WHEN jsonb_typeof(metadata) = 'object'
                                     THEN metadata ELSE '{}'::jsonb END,
                                ARRAY[$1::text],
                                CASE WHEN jsonb_typeof(metadata->($1::text)) = 'object'
                                     THEN metadata->($1::text) ELSE '{}'::jsonb END
                                    || jsonb_build_object('taker', $2::text))
                      WHERE id = $3 AND agent_id = $4 AND tenant_id = $5
                        AND (jsonb_typeof(metadata->($1::text)) IS DISTINCT FROM 'object'
                             OR metadata->($1::text)->>'taker' = $2::text
                             OR (metadata->($1::text)->>'taker' IS NOT NULL
                                 AND NOT EXISTS (
                                     SELECT 1 FROM instance_heartbeats h
                                      WHERE h.instance_id = metadata->($1::text)->>'taker'
                                        AND h.last_seen >= now() - make_interval(secs => $6::double precision)))
                             OR (metadata->($1::text)->>'taker' IS NULL
                                 AND (metadata->($1::text)->>'retry_after')::timestamptz <= now()))
                  RETURNING metadata->($1::text)",
                    &[
                        &key,
                        &self.instance_id,
                        &id,
                        &self.agent_id,
                        &self.tenant_id(),
                        &(HEARTBEAT_STALE_SECS as f64),
                    ],
                )
                .await?;
            scoped.finish().await?;
            Ok(claimed.map(|row| row.get(0)))
        })
    }

    fn settle_store_owned(
        &self,
        session_id: &str,
        key: &str,
        value: Option<serde_json::Value>,
    ) -> Result<bool> {
        assert_store_owned(key);
        let id = parse_uuid(session_id)?;
        let key = key.to_string();
        self.block_on(async move {
            let mut conn = self.pool.get().await?;
            let scoped = self.scope(&mut conn).await?;
            let settled = scoped
                .execute(
                    "UPDATE sessions
                        SET metadata = CASE WHEN $3::jsonb IS NULL THEN metadata - $1::text
                                            ELSE jsonb_set(metadata, ARRAY[$1::text], $3::jsonb) END
                      WHERE id = $4 AND agent_id = $5 AND tenant_id = $6
                        AND jsonb_typeof(metadata) = 'object'
                        AND metadata->($1::text)->>'taker' = $2::text",
                    &[
                        &key,
                        &self.instance_id,
                        &value,
                        &id,
                        &self.agent_id,
                        &self.tenant_id(),
                    ],
                )
                .await?;
            scoped.finish().await?;
            Ok(settled == 1)
        })
    }

    fn live_turns(
        &self,
        session_ids: &[String],
    ) -> Result<std::collections::HashMap<String, String>> {
        let ids: Vec<Uuid> = session_ids
            .iter()
            .filter_map(|id| Uuid::parse_str(id).ok())
            .collect();
        if ids.is_empty() {
            return Ok(Default::default());
        }
        self.block_on(async move {
            let mut conn = self.pool.get().await?;
            let scoped = self.scope(&mut conn).await?;
            // Live by the rule a turn claim is stolen by: a stale heartbeat is
            // a crashed holder, a missing one is not.
            let rows = scoped
                .query(
                    "SELECT s.id, s.turn_token FROM sessions s
                       LEFT JOIN instance_heartbeats h ON h.instance_id = s.turn_instance
                      WHERE s.agent_id = $1 AND s.tenant_id = $2 AND s.id = ANY($3)
                        AND s.turn_token IS NOT NULL
                        AND (s.turn_instance = $4 OR h.instance_id IS NULL
                             OR h.last_seen >= now() - make_interval(secs => $5::double precision))",
                    &[
                        &self.agent_id,
                        &self.tenant_id(),
                        &ids,
                        &self.instance_id,
                        &(HEARTBEAT_STALE_SECS as f64),
                    ],
                )
                .await?;
            scoped.finish().await?;
            Ok(rows
                .iter()
                .map(|r| (r.get::<_, Uuid>(0).to_string(), r.get::<_, String>(1)))
                .collect())
        })
    }

    fn interrupted_turns(&self) -> Result<Vec<InterruptedTurn>> {
        self.block_on(async move {
            let mut conn = self.pool.get().await?;
            let scoped = self.scope(&mut conn).await?;
            let rows = scoped
                .query(
                    "SELECT id, turn_started_at, turn_message_id, coalesce(turn_token, ''),
                            CASE WHEN turn_principal_token = turn_token THEN turn_run_as END,
                            CASE WHEN turn_principal_token = turn_token THEN turn_bill_to END
                       FROM sessions
                      WHERE agent_id = $1
                        AND turn_instance IS NOT NULL
                        AND turn_instance <> $2
                        AND tenant_id = $4
                      ORDER BY turn_started_at ASC NULLS LAST
                      LIMIT $3",
                    &[
                        &self.agent_id,
                        &self.instance_id,
                        &RESUME_SCAN_LIMIT,
                        &self.tenant_id(),
                    ],
                )
                .await?;
            scoped.finish().await?;
            Ok(rows
                .iter()
                .map(|r| InterruptedTurn {
                    session_id: r.get::<_, Uuid>(0).to_string(),
                    started_at: r.get(1),
                    message_id: r.get(2),
                    token: r.get(3),
                    principal: TurnPrincipal {
                        run_as: r.get(4),
                        bill_to: r.get(5),
                    },
                })
                .collect())
        })
    }

    fn try_claim_turn(&self, session_id: &str, claim_id: &str, ttl_secs: u64) -> Result<bool> {
        self.block_on(async move {
            let mut conn = self.pool.get().await?;
            let scoped = self.scope(&mut conn).await?;
            // Steal conditions, in order: the holder is us (renewal or a newer
            // local turn), the claim TTL lapsed, or the holder's heartbeat has
            // gone stale (crashed process — its row outlives it by design). A
            // holder with NO heartbeat row is only stealable via TTL, which
            // keeps mixed-version fleets safe during a rolling deploy.
            //
            // The arbiter is the primary key by name: (agent_id, session_id)
            // on a hub, (tenant_id, agent_id, session_id) once a tenanted
            // deployment's own set has rebuilt it. DO UPDATE needs one
            // arbiter, and it must be the table's only unique index, or a
            // race landing on the other is a unique violation.
            let updated = scoped
                .execute(
                    "INSERT INTO turn_claims
                     (tenant_id, agent_id, session_id, owner_instance, claim_id, expires_at)
                     VALUES ($7, $1, $2, $3, $4, now() + make_interval(secs => $5::double precision))
                     ON CONFLICT ON CONSTRAINT turn_claims_pkey DO UPDATE SET
                         owner_instance = EXCLUDED.owner_instance,
                         claim_id = EXCLUDED.claim_id,
                         expires_at = EXCLUDED.expires_at
                     WHERE turn_claims.owner_instance = EXCLUDED.owner_instance
                        OR turn_claims.expires_at < now()
                        OR EXISTS (
                             SELECT 1 FROM instance_heartbeats h
                             WHERE h.instance_id = turn_claims.owner_instance
                               AND h.last_seen < now() - make_interval(secs => $6::double precision)
                           )",
                    &[
                        &self.agent_id,
                        &session_id,
                        &self.instance_id,
                        &claim_id,
                        &(ttl_secs as f64),
                        &(HEARTBEAT_STALE_SECS as f64),
                        &self.tenant_id(),
                    ],
                )
                .await?;
            scoped.finish().await?;
            Ok(updated == 1)
        })
    }

    fn renew_turn_claim(&self, session_id: &str, claim_id: &str, ttl_secs: u64) -> Result<bool> {
        self.block_on(async move {
            let mut conn = self.pool.get().await?;
            let scoped = self.scope(&mut conn).await?;
            let updated = scoped
                .execute(
                    "UPDATE turn_claims
                     SET expires_at = now() + make_interval(secs => $5::double precision)
                     WHERE agent_id = $1 AND session_id = $2
                       AND claim_id = $3 AND owner_instance = $4 AND tenant_id = $6",
                    &[
                        &self.agent_id,
                        &session_id,
                        &claim_id,
                        &self.instance_id,
                        &(ttl_secs as f64),
                        &self.tenant_id(),
                    ],
                )
                .await?;
            scoped.finish().await?;
            Ok(updated == 1)
        })
    }

    fn release_turn_claim(&self, session_id: &str, claim_id: &str) -> Result<()> {
        self.block_on(async move {
            let mut conn = self.pool.get().await?;
            let scoped = self.scope(&mut conn).await?;
            scoped
                .execute(
                    "DELETE FROM turn_claims
                     WHERE agent_id = $1 AND session_id = $2 AND claim_id = $3 AND tenant_id = $4",
                    &[&self.agent_id, &session_id, &claim_id, &self.tenant_id()],
                )
                .await?;
            scoped.finish().await
        })
    }

    fn turn_claim_holder(&self, session_id: &str) -> Result<Option<(String, u64)>> {
        self.block_on(async move {
            let mut conn = self.pool.get().await?;
            let scoped = self.scope(&mut conn).await?;
            let row = scoped
                .query_opt(
                    "SELECT owner_instance,
                            GREATEST(0, EXTRACT(EPOCH FROM (expires_at - now())))::double precision
                     FROM turn_claims
                     WHERE agent_id = $1 AND session_id = $2 AND expires_at > now()
                       AND tenant_id = $3",
                    &[&self.agent_id, &session_id, &self.tenant_id()],
                )
                .await?;
            scoped.finish().await?;
            Ok(row.map(|r| (r.get::<_, String>(0), r.get::<_, f64>(1) as u64)))
        })
    }

    fn release_owned_turn_claims(&self) -> Result<u64> {
        self.block_on(async move {
            let mut conn = self.pool.get().await?;
            let scoped = self.scope(&mut conn).await?;
            let deleted = scoped
                .execute(
                    "DELETE FROM turn_claims WHERE owner_instance = $1 AND tenant_id = $2",
                    &[&self.instance_id, &self.tenant_id()],
                )
                .await?;
            scoped.finish().await?;
            Ok(deleted)
        })
    }

    fn heartbeat_instance(&self) -> Result<()> {
        self.block_on(async move {
            let conn = self.pool.get().await?;
            conn.execute(
                "INSERT INTO instance_heartbeats (instance_id, last_seen)
                 VALUES ($1, now())
                 ON CONFLICT (instance_id) DO UPDATE SET last_seen = now()",
                &[&self.instance_id],
            )
            .await?;
            conn.execute(
                "DELETE FROM instance_heartbeats WHERE last_seen < now() - interval '1 day'",
                &[],
            )
            .await?;
            Ok(())
        })
    }

    fn seal_and_insert_successor(&self, sealed: &Session, successor: &Session) -> Result<()> {
        let sealed = sealed.clone();
        let successor = successor.clone();
        self.block_on(async move {
            let mut conn = self.pool.get().await?;
            let tx = conn.transaction().await?;
            self.bind_tenant(&tx).await?;
            let sealed_row = SessionRow::from_session(&sealed)?;
            let stored: serde_json::Value = tx
                .query_opt(
                    "SELECT metadata FROM sessions WHERE id = $1 AND tenant_id = $2 FOR UPDATE",
                    &[&sealed_row.id, &self.tenant_id()],
                )
                .await?
                .map_or(serde_json::Value::Null, |row| row.get(0));
            let sealed_metadata = store_owned(sealed_row.metadata.clone(), &stored);
            // Seal the predecessor first so the partial-unique index sees no
            // unsealed clash when the successor is inserted in the same tx.
            tx.execute(
                "UPDATE sessions SET sealed = TRUE, metadata = $1, updated_at = $2,
                     revision = revision + 1
                 WHERE id = $3 AND tenant_id = $4",
                &[
                    &sealed_metadata,
                    &sealed.updated_at,
                    &sealed_row.id,
                    &self.tenant_id(),
                ],
            )
            .await?;
            let row = SessionRow::from_session(&successor)?;
            let successor_metadata = store_owned(row.metadata.clone(), &serde_json::Value::Null);
            tx.execute(
                "INSERT INTO sessions
                 (id, tenant_id, agent_id, channel, owner, label, kind, context_type, created_at,
                  updated_at, total_tokens, message_count, model_override, compaction_history,
                  metadata, messages, sealed, seq, prev_session_id, revision)
                 VALUES ($1, $19, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15,
                         $16, $17, $18, 0)",
                &[
                    &row.id,
                    &self.agent_id,
                    &successor.channel,
                    &successor.owner,
                    &successor.label,
                    &kind_to_str(&successor.kind),
                    &successor.context_type.as_ref().map(context_type_to_str),
                    &successor.created_at,
                    &successor.updated_at,
                    &row.total_tokens,
                    &row.message_count,
                    &successor.model_override,
                    &row.compaction_history,
                    &successor_metadata,
                    &row.messages,
                    &row.sealed,
                    &row.seq,
                    &row.prev_session_id,
                    &self.tenant_id(),
                ],
            )
            .await?;
            tx.commit().await?;
            Ok(())
        })
    }

    fn get(&self, session_id: &str) -> Result<Option<Session>> {
        let id = match parse_uuid(session_id) {
            Ok(id) => id,
            Err(_) => return Ok(None),
        };
        self.block_on(async move {
            let mut conn = self.pool.get().await?;
            let scoped = self.scope(&mut conn).await?;
            let row = scoped
                .query_opt(
                    &format!(
                        "SELECT {SESSION_COLUMNS} FROM sessions
                         WHERE id = $1 AND agent_id = $2 AND tenant_id = $3"
                    ),
                    &[&id, &self.agent_id, &self.tenant_id()],
                )
                .await?;
            scoped.finish().await?;
            row.as_ref().map(row_to_session).transpose()
        })
    }

    fn list(&self, channel: Option<&str>, limit: usize) -> Result<Vec<Session>> {
        let channel = channel.map(str::to_string);
        let limit = limit as i64;
        self.block_on(async move {
            let mut conn = self.pool.get().await?;
            let scoped = self.scope(&mut conn).await?;
            let rows = match channel {
                Some(ref ch) => {
                    scoped
                        .query(
                            &format!(
                                "SELECT {SHELL_COLUMNS} FROM sessions
                                 WHERE agent_id = $1 AND channel = $2 AND tenant_id = $4
                                 ORDER BY updated_at DESC LIMIT $3"
                            ),
                            &[&self.agent_id, ch, &limit, &self.tenant_id()],
                        )
                        .await?
                }
                None => {
                    scoped
                        .query(
                            &format!(
                                "SELECT {SHELL_COLUMNS} FROM sessions
                                 WHERE agent_id = $1 AND tenant_id = $3
                                 ORDER BY updated_at DESC LIMIT $2"
                            ),
                            &[&self.agent_id, &limit, &self.tenant_id()],
                        )
                        .await?
                }
            };
            scoped.finish().await?;
            rows.iter().map(row_to_shell).collect()
        })
    }

    fn list_for_owner(&self, owner: &str, limit: usize) -> Result<Vec<Session>> {
        self.owned(owner, None, limit)
    }

    fn all_for_owner(&self, owner: &str, limit: usize) -> Result<Vec<Session>> {
        self.block_on(async move {
            let mut conn = self.pool.get().await?;
            let scoped = self.scope_whole(&mut conn).await?;
            self.owned_in(scoped, owner, None, limit).await
        })
    }

    fn list_for_owner_on(&self, owner: &str, channel: &str, limit: usize) -> Result<Vec<Session>> {
        self.owned(owner, Some(channel), limit)
    }

    fn desk_read(
        &self,
        owner: &str,
        channel: &str,
    ) -> Result<Option<crate::channels::desk::ReadPoint>> {
        self.block_on(async move {
            let mut conn = self.pool.get().await?;
            let scoped = self.scope(&mut conn).await?;
            let row = scoped
                .query_opt(
                    "SELECT at, message_id FROM desk_reads
                     WHERE tenant_id = $1 AND owner = $2 AND agent_id = $3 AND channel = $4",
                    &[&self.tenant_id(), &owner, &self.agent_id, &channel],
                )
                .await?;
            scoped.finish().await?;
            Ok(row.map(|r| crate::channels::desk::ReadPoint {
                at: r.get(0),
                message: r.get(1),
            }))
        })
    }

    fn put_desk_read(
        &self,
        owner: &str,
        channel: &str,
        point: &crate::channels::desk::ReadPoint,
        mark: crate::channels::desk::Mark,
    ) -> Result<Option<crate::channels::desk::ReadPoint>> {
        if channel.is_empty() {
            eyre::bail!("a read point is of a conversation's channel");
        }
        let only_forward = match mark {
            crate::channels::desk::Mark::Advance => " WHERE excluded.at > desk_reads.at",
            crate::channels::desk::Mark::Set => "",
        };
        self.block_on(async move {
            let mut conn = self.pool.get().await?;
            let scoped = self.scope(&mut conn).await?;
            let row = scoped
                .query_opt(
                    &format!(
                        "INSERT INTO desk_reads
                           (tenant_id, owner, agent_id, channel, at, message_id, updated_at)
                         VALUES ($1, $2, $3, $4, $5, $6, now())
                         ON CONFLICT (tenant_id, owner, agent_id, channel) DO UPDATE
                         SET at = excluded.at, message_id = excluded.message_id,
                             updated_at = now(){only_forward}
                         RETURNING at, message_id"
                    ),
                    &[
                        &self.tenant_id(),
                        &owner,
                        &self.agent_id,
                        &channel,
                        &point.at,
                        &point.message,
                    ],
                )
                .await?;
            scoped.finish().await?;
            Ok(row.map(|r| crate::channels::desk::ReadPoint {
                at: r.get(0),
                message: r.get(1),
            }))
        })
    }

    fn desk_read_floor(&self, owner: &str) -> Result<Option<DateTime<Utc>>> {
        self.block_on(async move {
            let mut conn = self.pool.get().await?;
            let scoped = self.scope(&mut conn).await?;
            scoped
                .execute(
                    "INSERT INTO desk_reads
                       (tenant_id, owner, agent_id, channel, at, updated_at)
                     VALUES ($1, $2, '', '', now(), now()) ON CONFLICT DO NOTHING",
                    &[&self.tenant_id(), &owner],
                )
                .await?;
            let row = scoped
                .query_one(
                    "SELECT at FROM desk_reads
                     WHERE tenant_id = $1 AND owner = $2 AND agent_id = '' AND channel = ''",
                    &[&self.tenant_id(), &owner],
                )
                .await?;
            scoped.finish().await?;
            Ok(Some(row.get(0)))
        })
    }

    fn forget_desk_reads(&self, owner: &str) -> Result<u64> {
        self.block_on(async move {
            let mut conn = self.pool.get().await?;
            let scoped = self.scope_whole(&mut conn).await?;
            let n = scoped
                .execute(
                    "DELETE FROM desk_reads
                     WHERE tenant_id = $1 AND owner = $2 AND agent_id IN ($3, '')",
                    &[&self.tenant_id(), &owner, &self.agent_id],
                )
                .await?;
            scoped.finish().await?;
            Ok(n)
        })
    }

    fn move_desk_reads(&self, from: &str, into: &str) -> Result<u64> {
        self.block_on(async move {
            let mut conn = self.pool.get().await?;
            let scoped = self.scope_whole(&mut conn).await?;
            let n = scoped
                .execute(
                    "WITH moved AS (DELETE FROM desk_reads
                       WHERE tenant_id = $1 AND owner = $2 AND agent_id IN ($4, '')
                       RETURNING agent_id, channel, at, message_id)
                     INSERT INTO desk_reads
                       (tenant_id, owner, agent_id, channel, at, message_id, updated_at)
                     SELECT $1, $3, agent_id, channel, at, message_id, now() FROM moved
                     ON CONFLICT (tenant_id, owner, agent_id, channel) DO UPDATE
                     SET at = excluded.at, message_id = excluded.message_id, updated_at = now()
                     WHERE excluded.at > desk_reads.at",
                    &[&self.tenant_id(), &from, &into, &self.agent_id],
                )
                .await?;
            scoped.finish().await?;
            Ok(n)
        })
    }

    fn owners(&self) -> Result<std::collections::BTreeMap<String, usize>> {
        self.block_on(async move {
            let mut conn = self.pool.get().await?;
            let scoped = self.scope_whole(&mut conn).await?;
            let rows = scoped
                .query(
                    "SELECT owner, COUNT(*) FROM sessions
                     WHERE agent_id = $1 AND tenant_id = $2 GROUP BY owner",
                    &[&self.agent_id, &self.tenant_id()],
                )
                .await?;
            scoped.finish().await?;
            Ok(rows
                .iter()
                .map(|row| {
                    (
                        row.get::<_, String>(0),
                        usize::try_from(row.get::<_, i64>(1)).unwrap_or_default(),
                    )
                })
                .collect())
        })
    }

    fn list_since(
        &self,
        agent_id: &str,
        cutoff: DateTime<Utc>,
        limit: usize,
    ) -> Result<Vec<Session>> {
        let agent_id = agent_id.to_string();
        let limit = limit as i64;
        self.block_on(async move {
            let mut conn = self.pool.get().await?;
            let scoped = self.scope(&mut conn).await?;
            let rows = scoped
                .query(
                    &format!(
                        "SELECT {SHELL_COLUMNS} FROM sessions
                         WHERE agent_id = $1 AND updated_at >= $2 AND tenant_id = $4
                         ORDER BY updated_at DESC LIMIT $3"
                    ),
                    &[&agent_id, &cutoff, &limit, &self.tenant_id()],
                )
                .await?;
            scoped.finish().await?;
            rows.iter().map(row_to_shell).collect()
        })
    }

    /// One transaction, so the one-open-session-per-channel index never sees
    /// both owners on a channel. `revision` moves, so a replica saving from an
    /// older copy appends rather than overwriting, and its save never writes
    /// `owner` or `channel` back.
    fn reassign_owner(&self, from: &str, to: &str, tag: &str) -> Result<Vec<Reassigned>> {
        let (from, to) = (from.to_string(), to.to_string());
        let suffix = reassigned_channel("", tag);
        self.block_on(async move {
            let mut conn = self.pool.get().await?;
            let tx = conn.transaction().await?;
            tx.batch_execute(workforce_postgres::UNLIMITED).await?;
            self.bind_tenant(&tx).await?;
            let renamed: std::collections::HashSet<uuid::Uuid> = tx
                .query(
                    "UPDATE sessions a SET channel = a.channel || $4, revision = a.revision + 1
                     WHERE a.agent_id = $1 AND a.owner = $2 AND NOT a.sealed AND a.tenant_id = $5
                       AND EXISTS (SELECT 1 FROM sessions b
                                   WHERE b.agent_id = $1 AND b.owner = $3 AND b.tenant_id = $5
                                     AND b.channel = a.channel AND NOT b.sealed)
                     RETURNING a.id",
                    &[&self.agent_id, &from, &to, &suffix, &self.tenant_id()],
                )
                .await?
                .iter()
                .map(|row| row.get(0))
                .collect();
            let moved = tx
                .query(
                    "UPDATE sessions SET owner = $3, revision = revision + 1
                     WHERE agent_id = $1 AND owner = $2 AND tenant_id = $4
                     RETURNING id, channel",
                    &[&self.agent_id, &from, &to, &self.tenant_id()],
                )
                .await?;
            tx.commit().await?;
            Ok(moved
                .iter()
                .map(|row| {
                    let id: uuid::Uuid = row.get(0);
                    Reassigned {
                        session_id: id.to_string(),
                        channel: row.get(1),
                        renamed: renamed.contains(&id),
                    }
                })
                .collect())
        })
    }

    /// One transaction: a delete cut part-way leaves the session to be found
    /// and deleted again, never its archive with no session to name it.
    fn delete(&self, session_id: &str) -> Result<()> {
        let id = parse_uuid(session_id)?;
        self.block_on(async move {
            let mut conn = self.pool.get().await?;
            let scoped = self.scope_whole(&mut conn).await?;
            scoped
                .execute(
                    "DELETE FROM sessions WHERE id = $1 AND agent_id = $2 AND tenant_id = $3",
                    &[&id, &self.agent_id, &self.tenant_id()],
                )
                .await?;
            scoped
                .execute(
                    "DELETE FROM session_archive WHERE session_id = $1 AND tenant_id = $2",
                    &[&id, &self.tenant_id()],
                )
                .await?;
            scoped
                .execute(
                    "DELETE FROM turn_journal
                     WHERE agent_id = $1 AND session_id = $2 AND tenant_id = $3",
                    &[&self.agent_id, &session_id, &self.tenant_id()],
                )
                .await?;
            scoped.finish().await
        })
    }

    fn read_transcript(&self, session_id: &str) -> Result<Vec<TranscriptEntry>> {
        let session = self
            .get(session_id)?
            .ok_or_else(|| eyre::eyre!("Session not found: {session_id}"))?;
        Ok(session
            .messages
            .iter()
            .map(|msg| message_to_transcript_entry(session_id, msg))
            .collect())
    }

    fn export_session(&self, session_id: &str) -> Result<SessionExport> {
        let session = self
            .get(session_id)?
            .ok_or_else(|| eyre::eyre!("Session not found: {session_id}"))?;
        let transcript: Vec<TranscriptEntry> = session
            .messages
            .iter()
            .map(|msg| message_to_transcript_entry(session_id, msg))
            .collect();
        let stats = compute_stats(&transcript, &session);
        Ok(SessionExport {
            id: session.id,
            label: session.label,
            channel: session.channel,
            owner: session.owner,
            agent_id: session.agent_id,
            kind: session.kind,
            created_at: session.created_at,
            updated_at: session.updated_at,
            total_tokens: session.total_tokens,
            model_override: session.model_override,
            transcript,
            stats,
        })
    }

    fn session_stats(&self, session_id: &str) -> Result<SessionStats> {
        let session = self
            .get(session_id)?
            .ok_or_else(|| eyre::eyre!("Session not found: {session_id}"))?;
        let transcript: Vec<TranscriptEntry> = session
            .messages
            .iter()
            .map(|msg| message_to_transcript_entry(session_id, msg))
            .collect();
        Ok(compute_stats(&transcript, &session))
    }

    fn reset_session(&self, session_id: &str) -> Result<()> {
        let id = parse_uuid(session_id)?;
        self.block_on(async move {
            let mut conn = self.pool.get().await?;
            let scoped = self.scope(&mut conn).await?;
            let n = scoped
                .execute(
                    "UPDATE sessions SET messages = '[]'::jsonb, message_count = 0,
                         total_tokens = 0, updated_at = $1, revision = revision + 1
                     WHERE id = $2 AND agent_id = $3 AND tenant_id = $4",
                    &[&Utc::now(), &id, &self.agent_id, &self.tenant_id()],
                )
                .await?;
            scoped.finish().await?;
            if n == 0 {
                eyre::bail!("Session not found: {session_id}");
            }
            Ok(())
        })
    }

    fn set_session_model(&self, session_id: &str, model: Option<String>) -> Result<()> {
        let id = parse_uuid(session_id)?;
        self.block_on(async move {
            let mut conn = self.pool.get().await?;
            let scoped = self.scope(&mut conn).await?;
            let n = scoped
                .execute(
                    "UPDATE sessions SET model_override = $1, updated_at = $2,
                         revision = revision + 1
                     WHERE id = $3 AND agent_id = $4 AND tenant_id = $5",
                    &[&model, &Utc::now(), &id, &self.agent_id, &self.tenant_id()],
                )
                .await?;
            scoped.finish().await?;
            if n == 0 {
                eyre::bail!("Session not found: {session_id}");
            }
            Ok(())
        })
    }

    fn set_session_owner(
        &self,
        session_id: &str,
        owner: &str,
        label: Option<String>,
    ) -> Result<()> {
        let id = parse_uuid(session_id)?;
        let owner = owner.to_string();
        self.block_on(async move {
            let mut conn = self.pool.get().await?;
            let scoped = self.scope(&mut conn).await?;
            let n = scoped
                .execute(
                    "UPDATE sessions SET owner = $1, label = $2, updated_at = $3,
                         revision = revision + 1
                     WHERE id = $4 AND agent_id = $5 AND tenant_id = $6",
                    &[
                        &owner,
                        &label,
                        &Utc::now(),
                        &id,
                        &self.agent_id,
                        &self.tenant_id(),
                    ],
                )
                .await?;
            scoped.finish().await?;
            if n == 0 {
                eyre::bail!("Session not found: {session_id}");
            }
            Ok(())
        })
    }

    fn set_session_label(&self, session_id: &str, label: Option<String>) -> Result<()> {
        let id = parse_uuid(session_id)?;
        self.block_on(async move {
            let mut conn = self.pool.get().await?;
            let scoped = self.scope(&mut conn).await?;
            let n = scoped
                .execute(
                    "UPDATE sessions SET label = $1, updated_at = $2, revision = revision + 1
                     WHERE id = $3 AND agent_id = $4 AND tenant_id = $5",
                    &[&label, &Utc::now(), &id, &self.agent_id, &self.tenant_id()],
                )
                .await?;
            scoped.finish().await?;
            if n == 0 {
                eyre::bail!("Session not found: {session_id}");
            }
            Ok(())
        })
    }

    fn get_context_usage(&self, session_id: &str) -> Result<SessionContextUsage> {
        let session = self
            .get(session_id)?
            .ok_or_else(|| eyre::eyre!("Session not found: {session_id}"))?;
        Ok(context_usage_for(&session))
    }

    fn get_session_tool_calls(&self, session_id: &str) -> Result<Vec<ToolCallRecord>> {
        let session = self
            .get(session_id)?
            .ok_or_else(|| eyre::eyre!("Session not found: {session_id}"))?;
        Ok(tool_calls_for(&session))
    }

    fn scrub_session(&self, session_id: &str, dry_run: bool) -> Result<RedactionStats> {
        let id = match parse_uuid(session_id) {
            Ok(id) => id,
            Err(_) => return Ok(RedactionStats::default()),
        };
        let session_id_owned = session_id.to_string();
        self.block_on(async move {
            let mut conn = self.pool.get().await?;
            let tx = conn.transaction().await?;
            self.bind_tenant(&tx).await?;
            let Some(cur) = tx
                .query_opt(
                    "SELECT messages, message_count FROM sessions
                     WHERE id = $1 AND agent_id = $2 AND tenant_id = $3
                     FOR UPDATE",
                    &[&id, &self.agent_id, &self.tenant_id()],
                )
                .await?
            else {
                // A missing session yields empty stats so a sweep can race a
                // concurrent deletion harmlessly.
                tx.commit().await?;
                return self
                    .redact_archive_into(&session_id_owned, dry_run, RedactionStats::default())
                    .await;
            };
            let messages_json: serde_json::Value = cur.get(0);
            let mut messages: Vec<SessionMessage> =
                serde_json::from_value(messages_json).context("decode messages for redaction")?;
            let stats = scrub_messages(&mut messages);
            if !dry_run && stats.messages_redacted > 0 {
                let json = serde_json::to_value(&messages).context("encode redacted messages")?;
                tx.execute(
                    "UPDATE sessions SET messages = $1, revision = revision + 1
                     WHERE id = $2 AND tenant_id = $3",
                    &[&json, &id, &self.tenant_id()],
                )
                .await?;
            }
            tx.commit().await?;
            self.redact_archive_into(&session_id_owned, dry_run, stats)
                .await
        })
    }

    fn remark_archived(
        &self,
        session_id: &str,
        message_id: &str,
        remark: &dyn Fn(&mut crate::channels::desk::DeskMark),
    ) -> Result<()> {
        let id = parse_uuid(session_id)?;
        self.block_on(async move {
            let mut conn = self.pool.get().await?;
            let tx = conn.transaction().await?;
            self.bind_tenant(&tx).await?;
            let Some(row) = tx
                .query_opt(
                    "SELECT seq, desk FROM session_archive
                     WHERE session_id = $1 AND tenant_id = $2 AND message_id = $3
                     ORDER BY seq ASC LIMIT 1 FOR UPDATE",
                    &[&id, &self.tenant_id(), &message_id],
                )
                .await?
            else {
                return Ok(());
            };
            let seq: i64 = row.get(0);
            let mut mark: crate::channels::desk::DeskMark = row
                .get::<_, Option<serde_json::Value>>(1)
                .map(serde_json::from_value)
                .transpose()
                .context("decode an archived message's Desk mark")?
                .unwrap_or_default();
            remark(&mut mark);
            tx.execute(
                "UPDATE session_archive SET desk = $1
                 WHERE session_id = $2 AND seq = $3 AND tenant_id = $4",
                &[
                    &serde_json::to_value(&mark).context("encode a Desk mark")?,
                    &id,
                    &seq,
                    &self.tenant_id(),
                ],
            )
            .await?;
            tx.commit().await?;
            Ok(())
        })
    }

    fn scrub_archive(&self, session_id: &str, dry_run: bool) -> Result<usize> {
        let id = parse_uuid(session_id)?;
        self.block_on(async move {
            let mut conn = self.pool.get().await?;
            let tx = conn.transaction().await?;
            self.bind_tenant(&tx).await?;
            let rows = tx
                .query(
                    "SELECT seq, content, tool_data FROM session_archive
                     WHERE session_id = $1 AND tenant_id = $2 ORDER BY seq ASC FOR UPDATE",
                    &[&id, &self.tenant_id()],
                )
                .await?;
            let mut redacted = 0usize;
            for row in &rows {
                let seq: i64 = row.get(0);
                let content: String = row.get(1);
                let tool_data: Option<serde_json::Value> = row.get(2);
                let mut msg = SessionMessage {
                    id: String::new(),
                    role: MessageRole::User,
                    content,
                    tool_data,
                    timestamp: Utc::now(),
                    tokens: 0,
                    external_id: None,
                    attachments: None,
                    trust_level: None,
                    actor: None,
                    desk: None,
                    origin: None,
                };
                if scrub_message(&mut msg).changed() {
                    redacted += 1;
                    if !dry_run {
                        tx.execute(
                            "UPDATE session_archive SET content = $1, tool_data = $2
                             WHERE session_id = $3 AND seq = $4 AND tenant_id = $5",
                            &[&msg.content, &msg.tool_data, &id, &seq, &self.tenant_id()],
                        )
                        .await?;
                    }
                }
            }
            tx.commit().await?;
            Ok(redacted)
        })
    }

    fn delete_message(&self, session_id: &str, message_id: &str) -> Result<()> {
        let id = parse_uuid(session_id)?;
        let message_id = message_id.to_string();
        self.block_on(async move {
            let mut conn = self.pool.get().await?;
            let tx = conn.transaction().await?;
            self.bind_tenant(&tx).await?;
            let Some(cur) = tx
                .query_opt(
                    "SELECT messages, total_tokens FROM sessions
                     WHERE id = $1 AND agent_id = $2 AND tenant_id = $3
                     FOR UPDATE",
                    &[&id, &self.agent_id, &self.tenant_id()],
                )
                .await?
            else {
                eyre::bail!("Session not found: {session_id}");
            };
            let messages_json: serde_json::Value = cur.get(0);
            let mut messages: Vec<SessionMessage> =
                serde_json::from_value(messages_json).context("decode messages for delete")?;
            let before = messages.len();
            let removed_tokens: u64 = messages
                .iter()
                .filter(|m| m.id == message_id)
                .map(|m| m.tokens as u64)
                .sum();
            messages.retain(|m| m.id != message_id);
            if messages.len() == before {
                eyre::bail!("Message not found: {message_id}");
            }
            let total_tokens: i64 = cur.get(1);
            let new_total = (total_tokens as u64).saturating_sub(removed_tokens) as i64;
            let count = messages.len() as i32;
            let json = serde_json::to_value(&messages).context("encode messages after delete")?;
            tx.execute(
                "UPDATE sessions SET messages = $1, message_count = $2, total_tokens = $3,
                     updated_at = $4, revision = revision + 1
                 WHERE id = $5 AND tenant_id = $6",
                &[
                    &json,
                    &count,
                    &new_total,
                    &Utc::now(),
                    &id,
                    &self.tenant_id(),
                ],
            )
            .await?;
            tx.commit().await?;
            Ok(())
        })
    }

    /// One transaction: the live row locked first, so a turn's save can't
    /// slip between the archive's change and the live context's.
    fn delete_person_message(&self, session_id: &str, message_id: &str) -> Result<DeletedMessage> {
        /// The most later archive rows read for the message's replies.
        const REPLIES_SCANNED: i64 = 500;
        let id = parse_uuid(session_id)?;
        let message_id = message_id.to_string();
        let session_id_owned = session_id.to_string();
        self.block_on(async move {
            let mut conn = self.pool.get().await?;
            let tx = conn.transaction().await?;
            self.bind_tenant(&tx).await?;
            let Some(cur) = tx
                .query_opt(
                    "SELECT messages, total_tokens FROM sessions
                     WHERE id = $1 AND agent_id = $2 AND tenant_id = $3
                     FOR UPDATE",
                    &[&id, &self.agent_id, &self.tenant_id()],
                )
                .await?
            else {
                eyre::bail!("Session not found: {session_id_owned}");
            };
            let mut session = Session {
                messages: serde_json::from_value(cur.get(0))
                    .context("decode messages for a person's delete")?,
                total_tokens: cur.get::<_, i64>(1).max(0) as u64,
                ..Session::new("", "", "")
            };
            let asked = tx
                .query_opt(
                    "SELECT seq, message_id, role, content, tool_data, ts, tokens, desk,
                            external_id, origin
                     FROM session_archive
                     WHERE session_id = $1 AND tenant_id = $2 AND message_id = $3
                     ORDER BY seq ASC LIMIT 1",
                    &[&id, &self.tenant_id(), &message_id],
                )
                .await?;
            // A session from before archive seeding reads its live messages
            // (as `read_archive_page` does), so those alone change.
            let mut archived = None;
            if let Some(asked) = asked {
                let seq: i64 = asked.get(0);
                let later: Vec<SessionMessage> = tx
                    .query(
                        "SELECT seq, message_id, role, content, tool_data, ts, tokens, desk,
                                external_id, origin
                         FROM session_archive
                         WHERE session_id = $1 AND tenant_id = $2 AND seq > $3
                         ORDER BY seq ASC LIMIT $4",
                        &[&id, &self.tenant_id(), &seq, &REPLIES_SCANNED],
                    )
                    .await?
                    .iter()
                    .map(archive_row_to_message)
                    .collect();
                let replies = replies_to(&archive_row_to_message(&asked), &later);
                tx.execute(
                    "DELETE FROM session_archive
                     WHERE session_id = $1 AND tenant_id = $2 AND message_id = $3",
                    &[&id, &self.tenant_id(), &message_id],
                )
                .await?;
                if !replies.is_empty() {
                    tx.execute(
                        "UPDATE session_archive
                         SET desk = jsonb_set(COALESCE(desk, '{}'::jsonb),
                                              '{answered_deleted}', 'true'::jsonb)
                         WHERE session_id = $1 AND tenant_id = $2 AND message_id = ANY($3)",
                        &[&id, &self.tenant_id(), &replies],
                    )
                    .await?;
                }
                archived = Some(replies);
            }
            let was_archived = archived.is_some();
            let mut deleted = delete_live_message(&mut session, &message_id, archived);
            deleted.archived = was_archived;
            if deleted.live || !deleted.replies.is_empty() {
                let count = session.messages.len() as i32;
                let total = session.total_tokens as i64;
                let json = serde_json::to_value(&session.messages)
                    .context("encode messages after a person's delete")?;
                tx.execute(
                    "UPDATE sessions SET messages = $1, message_count = $2, total_tokens = $3,
                         updated_at = $4, revision = revision + 1
                     WHERE id = $5 AND tenant_id = $6",
                    &[&json, &count, &total, &Utc::now(), &id, &self.tenant_id()],
                )
                .await?;
            }
            tx.commit().await?;
            Ok(deleted)
        })
    }

    fn truncate_from_message(&self, session_id: &str, message_id: &str) -> Result<()> {
        let id = parse_uuid(session_id)?;
        let message_id = message_id.to_string();
        self.block_on(async move {
            let mut conn = self.pool.get().await?;
            let tx = conn.transaction().await?;
            self.bind_tenant(&tx).await?;
            let Some(cur) = tx
                .query_opt(
                    "SELECT messages, total_tokens FROM sessions
                     WHERE id = $1 AND agent_id = $2 AND tenant_id = $3
                     FOR UPDATE",
                    &[&id, &self.agent_id, &self.tenant_id()],
                )
                .await?
            else {
                eyre::bail!("Session not found: {session_id}");
            };
            let messages_json: serde_json::Value = cur.get(0);
            let mut messages: Vec<SessionMessage> =
                serde_json::from_value(messages_json).context("decode messages for truncate")?;
            let start_idx = messages
                .iter()
                .position(|m| m.id == message_id)
                .ok_or_else(|| eyre::eyre!("Message not found: {message_id}"))?;
            let removed_tokens: u64 = messages[start_idx..].iter().map(|m| m.tokens as u64).sum();
            messages.truncate(start_idx);
            let total_tokens: i64 = cur.get(1);
            let new_total = (total_tokens as u64).saturating_sub(removed_tokens) as i64;
            let count = messages.len() as i32;
            let json = serde_json::to_value(&messages).context("encode messages after truncate")?;
            tx.execute(
                "UPDATE sessions SET messages = $1, message_count = $2, total_tokens = $3,
                     updated_at = $4, revision = revision + 1
                 WHERE id = $5 AND tenant_id = $6",
                &[
                    &json,
                    &count,
                    &new_total,
                    &Utc::now(),
                    &id,
                    &self.tenant_id(),
                ],
            )
            .await?;
            tx.commit().await?;
            Ok(())
        })
    }

    fn set_aside_from(&self, session_id: &str, aside: &SetAside<'_>) -> Result<SetAsideRows> {
        let id = parse_uuid(session_id)?;
        let from_id = aside.from.to_string();
        let newest_id = aside.newest.to_string();
        let replacement = aside.replacement.cloned();
        let session_id_owned = session_id.to_string();
        self.block_on(async move {
            let mut conn = self.pool.get().await?;
            let tx = conn.transaction().await?;
            self.bind_tenant(&tx).await?;
            let Some(cur) = tx
                .query_opt(
                    "SELECT messages, total_tokens FROM sessions
                     WHERE id = $1 AND agent_id = $2 AND tenant_id = $3
                     FOR UPDATE",
                    &[&id, &self.agent_id, &self.tenant_id()],
                )
                .await?
            else {
                eyre::bail!("Session not found: {session_id_owned}");
            };
            let messages_json: serde_json::Value = cur.get(0);
            let mut messages: Vec<SessionMessage> =
                serde_json::from_value(messages_json).context("decode messages for set-aside")?;
            let newest = tx
                .query_opt(
                    "SELECT seq, message_id FROM session_archive
                     WHERE session_id = $1 AND tenant_id = $2
                     ORDER BY seq DESC LIMIT 1",
                    &[&id, &self.tenant_id()],
                )
                .await?;
            let set_aside: Vec<TranscriptEntry> = match newest {
                // A session from before archive seeding reads its live
                // messages (as `read_archive_page` does), so those are what
                // is set aside.
                None => {
                    if messages.last().map(|m| m.id.as_str()) != Some(newest_id.as_str()) {
                        return Err(SetAsideStale.into());
                    }
                    let from = messages
                        .iter()
                        .position(|m| m.id == from_id)
                        .ok_or_else(|| eyre::eyre!("Message not found: {from_id}"))?;
                    messages[from..]
                        .iter()
                        .map(|m| message_to_transcript_entry(&session_id_owned, m))
                        .collect()
                }
                Some(row) => {
                    if row.get::<_, &str>(1) != newest_id {
                        return Err(SetAsideStale.into());
                    }
                    let newest_seq: i64 = row.get(0);
                    // `seq` runs across the thread's sessions; this session's
                    // rows from the message on are the ones at or past its
                    // seq, and none past the newest the caller saw: one
                    // archived since stays.
                    let rows = tx
                        .query(
                            "DELETE FROM session_archive
                             WHERE session_id = $1 AND tenant_id = $2 AND seq <= $4
                               AND seq >= (SELECT MIN(seq) FROM session_archive
                                           WHERE session_id = $1 AND tenant_id = $2
                                             AND message_id = $3)
                             RETURNING seq, message_id, role, content, tool_data, ts, tokens, desk,
                                       external_id, origin",
                            &[&id, &self.tenant_id(), &from_id, &newest_seq],
                        )
                        .await?;
                    if rows.is_empty() {
                        eyre::bail!("Message not found: {from_id}");
                    }
                    let mut entries: Vec<TranscriptEntry> = rows
                        .iter()
                        .map(|r| archive_row_to_entry(&session_id_owned, r))
                        .collect();
                    entries.sort_by_key(|e| e.seq);
                    entries
                }
            };
            if let Some(replacement) = &replacement {
                let (content, tool_data, desk) = archive_values(replacement)?;
                tx.execute(
                    ARCHIVE_INSERT,
                    &[
                        &id,
                        &replacement.id,
                        &role_to_str(&replacement.role),
                        &content,
                        &tool_data,
                        &replacement.timestamp,
                        &(replacement.tokens as i32),
                        &self.tenant_id(),
                        &desk,
                        &replacement.external_id,
                        &replacement.origin.map(|from| from.to_string()),
                    ],
                )
                .await?;
            }
            // The live context loses what it still holds of them, from the
            // first to the last; compaction may have folded the first away.
            let ids: Vec<&str> = set_aside.iter().map(|e| e.id.as_str()).collect();
            let compacted = !messages.iter().any(|m| m.id == from_id);
            let held = |m: &SessionMessage| ids.contains(&m.id.as_str());
            let mut removed_tokens: u64 = 0;
            if let (Some(first), Some(last)) = (
                messages.iter().position(held),
                messages.iter().rposition(held),
            ) {
                removed_tokens = messages
                    .drain(first..=last)
                    .map(|m| u64::from(m.tokens))
                    .sum();
            }
            let added = replacement.as_ref().map_or(0, |m| u64::from(m.tokens));
            if let Some(replacement) = replacement {
                messages.push(replacement);
            }
            let total_tokens: i64 = cur.get(1);
            let new_total = ((total_tokens as u64).saturating_sub(removed_tokens) + added) as i64;
            let count = messages.len() as i32;
            let json =
                serde_json::to_value(&messages).context("encode messages after set-aside")?;
            tx.execute(
                "UPDATE sessions SET messages = $1, message_count = $2, total_tokens = $3,
                     updated_at = $4, revision = revision + 1
                 WHERE id = $5 AND tenant_id = $6",
                &[
                    &json,
                    &count,
                    &new_total,
                    &Utc::now(),
                    &id,
                    &self.tenant_id(),
                ],
            )
            .await?;
            tx.commit().await?;
            Ok(SetAsideRows {
                entries: set_aside,
                compacted,
            })
        })
    }

    fn search_sessions(&self, query: &str, limit: usize) -> Result<Vec<SessionSearchResult>> {
        let terms = search_terms(query);
        if terms.is_empty() {
            return Ok(Vec::new());
        }
        let query = query.to_string();
        let fetch = (limit as i64) * 4 + 16;
        self.block_on(async move {
            let mut conn = self.pool.get().await?;
            let scoped = self.scope(&mut conn).await?;
            // FTS over the archive content. `plainto_tsquery` ANDs terms; rank
            // by ts_rank then recency, mirroring the file store's coverage +
            // recency ordering. Over-fetch then re-rank/cap in Rust so the
            // per-result excerpt (surrounding turns) can be built.
            let rows = scoped
                .query(
                    &format!("SELECT a.session_id, a.seq, a.message_id, a.role, a.content, a.ts, s.label,
                            ts_rank(a.content_tsv, plainto_tsquery('english', $2)) AS rank,
                            {RECORDED_ORIGIN} AS origin
                     FROM session_archive a
                     JOIN sessions s ON s.id = a.session_id AND s.tenant_id = a.tenant_id
                     WHERE s.agent_id = $1 AND s.tenant_id = $4
                       AND a.content_tsv @@ plainto_tsquery('english', $2)
                       AND NOT COALESCE((a.desk->>'failed')::boolean, false)
                     ORDER BY rank DESC, a.ts DESC
                     LIMIT $3"),
                    &[&self.agent_id, &query, &fetch, &self.tenant_id()],
                )
                .await?;

            let mut scored: Vec<(usize, SessionSearchResult)> = Vec::new();
            for row in &rows {
                let session_uuid: Uuid = row.get(0);
                let session_id = session_uuid.to_string();
                let content: String = row.get(4);
                let score = coordination_score(&content.to_lowercase(), &terms);
                let role = role_from_str(row.get::<_, &str>(3));
                let excerpt = self
                    .build_excerpt(&scoped, session_uuid, row.get::<_, i64>(1))
                    .await?;
                scored.push((
                    score.max(1),
                    SessionSearchResult {
                        session_id,
                        label: row.get(6),
                        message_id: row.get(2),
                        role,
                        excerpt,
                        timestamp: row.get(5),
                        origin: origin_of(row),
                    },
                ));
            }
            scoped.finish().await?;
            Ok(rank_search_results(scored, limit))
        })
    }

    fn find_messages(&self, find: &MessageFind) -> Result<Vec<SessionSearchResult>> {
        let words = match find.words.as_deref() {
            Some(_) => "a.content_tsv @@ plainto_tsquery('english', $4)".to_string(),
            None => format!("$4::text IS NULL AND ({PERSONS} OR ($6 AND {UNLABELLED}))"),
        };
        let read_origin = read_origin();
        let sql = format!(
            "SELECT a.session_id, a.seq, a.message_id, a.role, a.ts, s.label,
                    {RECORDED_ORIGIN} AS origin
             FROM sessions s
             JOIN session_archive a ON a.session_id = s.id AND a.tenant_id = s.tenant_id
             WHERE s.agent_id = $1 AND s.tenant_id = $2 AND s.owner = $3
               AND {words}
               AND NOT COALESCE((a.desk->>'failed')::boolean, false)
               AND ((cardinality($5::text[]) = 0 AND NOT $6)
                    OR {read_origin} = ANY($5)
                    OR ($6 AND {UNLABELLED}
                        AND (cardinality($5::text[]) > 0 OR ({PERSONS}) IS NOT TRUE)))
               AND ($7::timestamptz IS NULL OR a.ts >= $7)
               AND ($8::timestamptz IS NULL OR a.ts <= $8)
               AND NOT (a.session_id = ANY($9::uuid[]))
             ORDER BY a.ts DESC, a.seq DESC
             LIMIT $10"
        );
        let origins: Vec<String> = find.origins.iter().map(ToString::to_string).collect();
        let left_out: Vec<Uuid> = find
            .left_out
            .iter()
            .filter_map(|id| Uuid::parse_str(id).ok())
            .collect();
        let find = find.clone();
        self.block_on(async move {
            let mut conn = self.pool.get().await?;
            let scoped = self.scope(&mut conn).await?;
            let rows = scoped
                .query(
                    &sql,
                    &[
                        &self.agent_id,
                        &self.tenant_id(),
                        &find.owner,
                        &find.words,
                        &origins,
                        &find.unrecorded,
                        &find.from,
                        &find.to,
                        &left_out,
                        &i64::try_from(find.limit).unwrap_or(i64::MAX),
                    ],
                )
                .await?;
            scoped.finish().await?;
            let found = rows.iter().map(|row| SessionSearchResult {
                session_id: row.get::<_, Uuid>(0).to_string(),
                label: row.get(5),
                message_id: row.get(2),
                role: role_from_str(row.get::<_, &str>(3)),
                excerpt: String::new(),
                timestamp: row.get(4),
                origin: origin_of(row),
            });
            Ok(found.collect())
        })
    }

    fn excerpt(&self, session_id: &str, message_id: &str) -> Result<String> {
        let Ok(session) = Uuid::parse_str(session_id) else {
            return Ok(String::new());
        };
        self.block_on(async move {
            let mut conn = self.pool.get().await?;
            let scoped = self.scope(&mut conn).await?;
            let hit = scoped
                .query_opt(
                    "SELECT a.seq FROM session_archive a
                     JOIN sessions s ON s.id = a.session_id AND s.tenant_id = a.tenant_id
                     WHERE a.session_id = $1 AND a.message_id = $2
                       AND s.agent_id = $3 AND s.tenant_id = $4",
                    &[&session, &message_id, &self.agent_id, &self.tenant_id()],
                )
                .await?;
            let excerpt = match hit {
                Some(row) => self.build_excerpt(&scoped, session, row.get(0)).await?,
                None => String::new(),
            };
            scoped.finish().await?;
            Ok(excerpt)
        })
    }

    fn session_origins(&self, session_id: &str) -> Result<Vec<MessageOrigin>> {
        let Ok(session) = Uuid::parse_str(session_id) else {
            return Ok(Vec::new());
        };
        let sql = format!(
            "SELECT DISTINCT {RECORDED_ORIGIN} AS origin
             FROM session_archive a
             JOIN sessions s ON s.id = a.session_id AND s.tenant_id = a.tenant_id
             WHERE a.session_id = $1 AND s.agent_id = $2 AND s.tenant_id = $3"
        );
        self.block_on(async move {
            let mut conn = self.pool.get().await?;
            let scoped = self.scope(&mut conn).await?;
            let rows = scoped
                .query(&sql, &[&session, &self.agent_id, &self.tenant_id()])
                .await?;
            scoped.finish().await?;
            let origins: std::collections::BTreeSet<_> =
                rows.iter().filter_map(origin_of).collect();
            Ok(origins.into_iter().collect())
        })
    }

    /// One query over the DM's sessions, scoped to this agent, `owner` and
    /// the store's tenant.
    fn desk_answers(&self, owner: &str) -> Result<Vec<TranscriptEntry>> {
        let owner = owner.to_string();
        self.block_on(async move {
            let mut conn = self.pool.get().await?;
            let scoped = self.scope(&mut conn).await?;
            let rows = scoped
                .query(
                    "SELECT a.seq, a.message_id, a.role, a.content, a.tool_data, a.ts,
                            a.tokens, a.desk, a.external_id, a.session_id,
                            a.origin
                     FROM sessions s
                     JOIN session_archive a ON a.session_id = s.id
                          AND a.tenant_id = s.tenant_id
                     WHERE s.agent_id = $1 AND s.owner = $2 AND s.tenant_id = $3
                       AND s.channel = $4 AND a.role = 'assistant'
                       AND a.tool_data IS NULL
                       AND COALESCE((a.desk->>'told')::boolean, false)
                       AND a.desk->>'in_reply_to' IS NOT NULL
                     ORDER BY a.ts, a.seq",
                    &[
                        &self.agent_id,
                        &owner,
                        &self.tenant_id(),
                        &crate::channels::desk::DESK_CHANNEL,
                    ],
                )
                .await?;
            scoped.finish().await?;
            let mut seen = std::collections::HashSet::new();
            Ok(rows
                .iter()
                .map(|r| archive_row_to_entry(&r.get::<_, Uuid>(9).to_string(), r))
                .filter(|e| seen.insert(e.id.clone()))
                .collect())
        })
    }

    /// One query through the archive's full-text index, scoped to this
    /// agent, `owner` and the store's tenant. A thread's first row, which
    /// repeats the DM message it is on, is found as that message alone.
    fn search_desk_threads(&self, owner: &str, search: &ThreadSearch) -> Result<Vec<ThreadHit>> {
        let owner = owner.to_string();
        let search = search.clone();
        self.block_on(async move {
            let mut conn = self.pool.get().await?;
            let scoped = self.scope(&mut conn).await?;
            let thread = search
                .thread
                .as_deref()
                .map(crate::channels::desk::dm_thread_channel);
            let left_out: Vec<String> = search
                .left_out
                .iter()
                .map(String::as_str)
                .map(crate::channels::desk::dm_thread_channel)
                .collect();
            let by = search.by.map(|by| role_to_str(&by.role()));
            let from = search.from;
            let rows = scoped
                .query(
                    &thread_search_sql(),
                    &[
                        &self.agent_id,
                        &owner,
                        &self.tenant_id(),
                        &search.query,
                        &by,
                        &thread,
                        &search.before,
                        &search.after,
                        &left_out,
                        &search.notes,
                        &from.map(|c| c.rank),
                        &from.map(|c| c.at),
                        &from.map(|c| c.seq),
                        &(search.threads as i64 + 1),
                        &(THREAD_HITS_MAX as i64),
                    ],
                )
                .await?;
            scoped.finish().await?;
            Ok(rows
                .iter()
                .map(|r| ThreadHit {
                    parent: r.get(10),
                    anchor: r.get(11),
                    answer: r.get(15),
                    entry: archive_row_to_entry(&r.get::<_, Uuid>(9).to_string(), r),
                    best: ThreadHitCursor {
                        rank: r.get(12),
                        at: r.get(13),
                        seq: r.get(14),
                    },
                })
                .collect())
        })
    }

    fn full_text_marked(
        &self,
        query: &str,
        texts: &[String],
        (start, stop): (char, char),
    ) -> Result<Vec<Option<String>>> {
        let query = query.to_string();
        let texts: Vec<String> = texts
            .iter()
            .map(|t| t.replace(&[start, stop][..], ""))
            .collect();
        let options = format!("HighlightAll=true, StartSel={start}, StopSel={stop}");
        self.block_on(async move {
            let conn = self.pool.get().await?;
            let rows = conn
                .query(FULL_TEXT_MARKED, &[&query, &texts, &options])
                .await?;
            Ok(rows.iter().map(|r| r.get(0)).collect())
        })
    }

    /// Each word of `query` matches as the default matches it, a substring
    /// whatever case, or through the archive's full-text index, which also
    /// finds a word by its start or its stem: only among the chain's own rows
    /// either way. A session of the chain whose archive is empty is read from
    /// its live transcript, as `read_archive_page` reads it; a turn a
    /// rollover carried there verbatim is matched where it was first said.
    /// Only this agent's sessions are read, whatever ids are asked for.
    fn search_archive(
        &self,
        session_ids: &[String],
        query: &str,
        limit: usize,
        before: Option<&str>,
    ) -> Result<Vec<TranscriptEntry>> {
        let asked: Vec<Uuid> = session_ids
            .iter()
            .filter_map(|id| Uuid::parse_str(id).ok())
            .collect();
        let tsquery = prefix_tsquery(query);
        let terms = search_terms(query);
        let patterns: Vec<String> = terms
            .iter()
            .map(|t| format!("%{}%", escape_like(t)))
            .collect();
        let before = before.map(str::to_string);
        self.block_on(async move {
            let mut conn = self.pool.get().await?;
            let scoped = self.scope(&mut conn).await?;
            // The asked sessions this agent holds, and whether each has an
            // archive; one with none reads from its live transcript.
            let held = scoped
                .query(
                    "SELECT s.id, EXISTS (
                         SELECT 1 FROM session_archive a
                         WHERE a.session_id = s.id AND a.tenant_id = s.tenant_id)
                     FROM sessions s
                     WHERE s.id = ANY($1) AND s.agent_id = $2 AND s.tenant_id = $3",
                    &[&asked, &self.agent_id, &self.tenant_id()],
                )
                .await?;
            let archived: std::collections::HashMap<Uuid, bool> =
                held.iter().map(|r| (r.get(0), r.get(1))).collect();
            let chain: Vec<Uuid> = asked
                .iter()
                .filter(|id| archived.contains_key(*id))
                .copied()
                .collect();
            let unarchived: Vec<Uuid> = chain.iter().filter(|id| !archived[*id]).copied().collect();
            let live: std::collections::HashMap<Uuid, Vec<TranscriptEntry>> =
                if unarchived.is_empty() {
                    Default::default()
                } else {
                    let rows = scoped
                        .query(
                            &format!(
                                "SELECT {SESSION_COLUMNS} FROM sessions
                             WHERE id = ANY($1) AND agent_id = $2 AND tenant_id = $3"
                            ),
                            &[&unarchived, &self.agent_id, &self.tenant_id()],
                        )
                        .await?;
                    rows.iter()
                        .map(|r| {
                            let session = row_to_session(r)?;
                            let id = parse_uuid(&session.id)?;
                            let entries = session
                                .messages
                                .iter()
                                .map(|m| message_to_transcript_entry(&session.id, m))
                                .collect();
                            Ok((id, entries))
                        })
                        .collect::<Result<_>>()?
                };
            // The live messages, and `before`, are each where they were first
            // said: the oldest session of the chain holding them. A rollover
            // carries turns into a successor under their own ids, and only
            // the live transcript keeps those copies.
            let mut wanted: Vec<String> = live.values().flatten().map(|e| e.id.clone()).collect();
            wanted.extend(before.iter().cloned());
            let in_archive = if wanted.is_empty() {
                Vec::new()
            } else {
                scoped
                    .query(
                        "SELECT session_id, message_id, seq FROM session_archive
                         WHERE session_id = ANY($1) AND message_id = ANY($2) AND tenant_id = $3",
                        &[&chain, &wanted, &self.tenant_id()],
                    )
                    .await?
            };
            let place: std::collections::HashMap<Uuid, usize> = chain
                .iter()
                .enumerate()
                .map(|(pos, id)| (*id, pos))
                .collect();
            // (chain place, place in that session) where each id was first said.
            let mut first: std::collections::HashMap<String, (usize, i64)> = Default::default();
            let mut note = |id: &str, at: (usize, i64)| {
                let held = first.entry(id.to_string()).or_insert(at);
                if at.0 > held.0 {
                    *held = at;
                }
            };
            for r in &in_archive {
                if let Some(pos) = place.get(&r.get::<_, Uuid>(0)) {
                    note(r.get(1), (*pos, r.get(2)));
                }
            }
            for (id, entries) in &live {
                for (i, entry) in entries.iter().enumerate() {
                    note(&entry.id, (place[id], i as i64));
                }
            }
            let cursor: Option<(usize, i64)> = match before.as_deref() {
                None => None,
                Some(mid) => match first.get(mid) {
                    Some(at) => Some(*at),
                    None => return Err(UnknownCursor(mid.to_string()).into()),
                },
            };
            let after_cursor = |pos: usize, key: i64| {
                cursor.is_none_or(|(cp, ck)| pos > cp || (pos == cp && key < ck))
            };
            // (chain place, place in session, entry), each session newest first.
            let mut found: Vec<(usize, i64, TranscriptEntry)> = Vec::new();
            if !terms.is_empty() && chain.iter().any(|id| archived[id]) {
                let (cursor_pos, cursor_seq) = match cursor {
                    // array_position counts from 1.
                    Some((pos, key)) => (Some(pos as i32 + 1), Some(key)),
                    None => (None, None),
                };
                let rows = scoped
                    .query(
                        "SELECT a.seq, a.message_id, a.role, a.content, a.tool_data, a.ts, a.tokens,
                                a.desk, a.external_id, a.session_id,
                                array_position($1::uuid[], a.session_id) AS pos,
                                a.origin
                         FROM session_archive a
                         JOIN sessions s ON s.id = a.session_id AND s.tenant_id = a.tenant_id
                         WHERE a.session_id = ANY($1) AND s.agent_id = $2 AND a.tenant_id = $3
                           AND (a.content ILIKE ALL($8::text[])
                                OR ($4 <> '' AND a.content_tsv @@ to_tsquery('english', $4)))
                           AND a.role IN ('user', 'assistant') AND a.tool_data IS NULL
                           AND NOT COALESCE((a.desk->>'failed')::boolean, false)
                           AND ($5::int4 IS NULL
                                OR array_position($1::uuid[], a.session_id) > $5
                                OR (array_position($1::uuid[], a.session_id) = $5
                                    AND a.seq < $6::int8))
                         ORDER BY pos ASC, a.seq DESC
                         LIMIT $7",
                        &[
                            &chain,
                            &self.agent_id,
                            &self.tenant_id(),
                            &tsquery,
                            &cursor_pos,
                            &cursor_seq,
                            &(limit as i64),
                            &patterns,
                        ],
                    )
                    .await?;
                for r in &rows {
                    let session: Uuid = r.get(9);
                    let pos: i32 = r.get(10);
                    let entry = archive_row_to_entry(&session.to_string(), r);
                    found.push(((pos - 1) as usize, entry.seq.unwrap_or_default(), entry));
                }
            }
            scoped.finish().await?;
            for (pos, id) in chain.iter().enumerate() {
                let Some(entries) = live.get(id) else {
                    continue;
                };
                for (i, entry) in entries.iter().enumerate().rev() {
                    let key = (pos, i as i64);
                    if first.get(entry.id.as_str()) == Some(&key)
                        && after_cursor(pos, i as i64)
                        && is_searched(entry)
                        && matches_every_term(&entry.content, &terms)
                    {
                        found.push((pos, i as i64, entry.clone()));
                    }
                }
            }
            found.sort_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)));
            Ok(found
                .into_iter()
                .take(limit)
                .map(|(_, _, entry)| entry)
                .collect())
        })
    }

    fn append_to_archive(&self, session_id: &str, message: &SessionMessage) -> Result<()> {
        let id = parse_uuid(session_id)?;
        let message = message.clone();
        self.block_on(async move {
            let mut conn = self.pool.get().await?;
            let scoped = self.scope(&mut conn).await?;
            let (content, tool_data, desk) = archive_values(&message)?;
            scoped
                .execute(
                    ARCHIVE_INSERT,
                    &[
                        &id,
                        &message.id,
                        &role_to_str(&message.role),
                        &content,
                        &tool_data,
                        &message.timestamp,
                        &(message.tokens as i32),
                        &self.tenant_id(),
                        &desk,
                        &message.external_id,
                        &message.origin.map(|from| from.to_string()),
                    ],
                )
                .await?;
            scoped.finish().await
        })
    }

    fn read_archive_page(
        &self,
        session_id: &str,
        before_id: Option<&str>,
        limit: usize,
    ) -> Result<ArchivePage> {
        let id = parse_uuid(session_id)?;
        let before_id = before_id.map(str::to_string);
        let session_id_owned = session_id.to_string();
        self.block_on(async move {
            let mut conn = self.pool.get().await?;
            let scoped = self.scope(&mut conn).await?;
            // Has the archive been seeded for this session? Empty archive but a
            // populated live transcript means a session that predates archive
            // seeding — fall back to the live messages (mirrors the file store).
            let archived: i64 = scoped
                .query_one(
                    "SELECT COUNT(*)::BIGINT FROM session_archive
                     WHERE session_id = $1 AND tenant_id = $2",
                    &[&id, &self.tenant_id()],
                )
                .await?
                .get(0);
            if archived == 0 {
                let row = scoped
                    .query_opt(
                        &format!(
                            "SELECT {SESSION_COLUMNS} FROM sessions
                             WHERE id = $1 AND agent_id = $2 AND tenant_id = $3"
                        ),
                        &[&id, &self.agent_id, &self.tenant_id()],
                    )
                    .await?;
                scoped.finish().await?;
                let entries: Vec<TranscriptEntry> = match row {
                    Some(ref r) => row_to_session(r)?
                        .messages
                        .iter()
                        .map(|m| message_to_transcript_entry(&session_id_owned, m))
                        .collect(),
                    None => Vec::new(),
                };
                return paginate_entries(entries, before_id.as_deref(), limit);
            }

            // Resolve the cursor's archive seq (entries are returned in
            // chronological order, so "before_id" means strictly-lower seq).
            let cursor_seq: Option<i64> = match before_id.as_deref() {
                Some(mid) => scoped
                    .query_opt(
                        "SELECT seq FROM session_archive
                         WHERE session_id = $1 AND message_id = $2 AND tenant_id = $3
                         ORDER BY seq ASC LIMIT 1",
                        &[&id, &mid, &self.tenant_id()],
                    )
                    .await?
                    .map(|r| r.get::<_, i64>(0)),
                None => None,
            };

            // One more than it is asked of the query: no limit is too large.
            let limit_i = i64::try_from(limit).unwrap_or(i64::MAX).min(i64::MAX - 1);
            // Fetch the newest `limit` rows below the cursor, then reverse to
            // chronological. `has_more` is whether an older row remains.
            let rows =
                match cursor_seq {
                    Some(seq) => scoped
                        .query(
                            "SELECT seq, message_id, role, content, tool_data, ts, tokens, desk,
                                    external_id, origin
                             FROM session_archive
                             WHERE session_id = $1 AND seq < $2 AND tenant_id = $4
                             ORDER BY seq DESC LIMIT $3",
                            &[&id, &seq, &(limit_i + 1), &self.tenant_id()],
                        )
                        .await?,
                    None => scoped
                        .query(
                            "SELECT seq, message_id, role, content, tool_data, ts, tokens, desk,
                                    external_id, origin
                             FROM session_archive
                             WHERE session_id = $1 AND tenant_id = $3
                             ORDER BY seq DESC LIMIT $2",
                            &[&id, &(limit_i + 1), &self.tenant_id()],
                        )
                        .await?,
                };
            scoped.finish().await?;
            let has_more = rows.len() as i64 > limit_i;
            let take = rows.len().min(limit);
            let mut entries: Vec<TranscriptEntry> = rows
                .iter()
                .take(take)
                .map(|r| archive_row_to_entry(&session_id_owned, r))
                .collect();
            entries.reverse();
            Ok(ArchivePage {
                messages: entries,
                has_more,
            })
        })
    }

    /// Only the chain's user rows after `since` are read and decoded.
    fn has_user_row_since(
        &self,
        start_session_id: &str,
        since: DateTime<Utc>,
        test: RowTest,
    ) -> Result<bool> {
        let head = parse_uuid(start_session_id)?;
        let (rows, unarchived) = self.block_on(async move {
            let mut conn = self.pool.get().await?;
            let scoped = self.scope(&mut conn).await?;
            let chain = scoped
                .query(CHAIN, &[&head, &self.agent_id, &self.tenant_id()])
                .await?;
            let (mut archived, mut unarchived) = (Vec::new(), Vec::new());
            for row in &chain {
                let id: Uuid = row.get(0);
                match row.get::<_, bool>(1) {
                    true => archived.push(id),
                    false => unarchived.push(id.to_string()),
                }
            }
            let found = scoped
                .query(
                    "SELECT seq, message_id, role, content, tool_data, ts, tokens, desk,
                            external_id, session_id, origin
                     FROM session_archive
                     WHERE session_id = ANY($1) AND tenant_id = $2 AND ts > $3
                       AND role NOT IN ('assistant', 'system', 'tool')",
                    &[&archived, &self.tenant_id(), &since],
                )
                .await?;
            scoped.finish().await?;
            let rows: Vec<TranscriptEntry> = found
                .iter()
                .map(|r| archive_row_to_entry(&r.get::<_, Uuid>(9).to_string(), r))
                .collect();
            Ok((rows, unarchived))
        })?;
        if any_user_row_after(&rows, since, test) {
            return Ok(true);
        }
        // One with no archive yet reads its live messages, as a page of it
        // does.
        for id in unarchived {
            let page = self.read_archive_page(&id, None, usize::MAX)?;
            if any_user_row_after(&page.messages, since, test) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// From the live blob, as the archive holds no attachments. Selected
    /// field by field in the database: what a message holds inline stays
    /// there.
    fn message_files(
        &self,
        session_id: &str,
    ) -> Result<std::collections::HashMap<String, Vec<SessionAttachment>>> {
        let id = parse_uuid(session_id)?;
        self.block_on(async move {
            let mut conn = self.pool.get().await?;
            let scoped = self.scope(&mut conn).await?;
            let rows = scoped
                .query(
                    "SELECT m->>'id', f->>'filename', f->>'mime_type', f->>'artifact_id'
                     FROM sessions s,
                          jsonb_array_elements(s.messages) WITH ORDINALITY AS ms(m, at_message),
                          jsonb_array_elements(
                              CASE WHEN jsonb_typeof(m->'attachments') = 'array'
                                   THEN m->'attachments' ELSE '[]'::jsonb END
                          ) WITH ORDINALITY AS fs(f, at_file)
                     WHERE s.id = $1 AND s.agent_id = $2 AND s.tenant_id = $3
                       AND f->>'artifact_id' IS NOT NULL
                     ORDER BY at_message, at_file",
                    &[&id, &self.agent_id, &self.tenant_id()],
                )
                .await?;
            scoped.finish().await?;
            let mut files = std::collections::HashMap::<String, Vec<SessionAttachment>>::new();
            for row in &rows {
                let (message, filename, mime_type, artifact_id): (
                    Option<String>,
                    Option<String>,
                    Option<String>,
                    String,
                ) = (row.get(0), row.get(1), row.get(2), row.get(3));
                if let Some(message) = message {
                    files
                        .entry(message)
                        .or_default()
                        .push(SessionAttachment::from_artifact(
                            filename.unwrap_or_default(),
                            mime_type.unwrap_or_default(),
                            artifact_id,
                        ));
                }
            }
            Ok(files)
        })
    }

    fn archived_as(&self, session_id: &str, external_id: &str) -> Result<bool> {
        let Ok(id) = parse_uuid(session_id) else {
            return Ok(false);
        };
        let external_id = external_id.to_string();
        self.block_on(async move {
            let mut conn = self.pool.get().await?;
            let scoped = self.scope(&mut conn).await?;
            let row = scoped
                .query_one(
                    "SELECT EXISTS (
                         SELECT 1
                         FROM session_archive a
                         JOIN sessions s ON s.id = a.session_id AND s.tenant_id = a.tenant_id
                         WHERE a.session_id = $1 AND a.external_id = $2
                           AND s.agent_id = $3 AND a.tenant_id = $4)",
                    &[&id, &external_id, &self.agent_id, &self.tenant_id()],
                )
                .await?;
            scoped.finish().await?;
            Ok(row.get(0))
        })
    }

    /// One query, which reads no session's messages: it goes through the
    /// archives of that conversation's sessions, each by its own index.
    fn archive_asks(
        &self,
        agent_id: &str,
        owner: &str,
        channel: &str,
        id: &str,
    ) -> Result<Option<bool>> {
        if agent_id != self.agent_id {
            return Ok(None);
        }
        let (owner, channel, id) = (owner.to_string(), channel.to_string(), id.to_string());
        let own = id.rsplit(':').next().unwrap_or(&id).to_string();
        self.block_on(async move {
            let mut conn = self.pool.get().await?;
            let scoped = self.scope(&mut conn).await?;
            let row = scoped
                .query_opt(
                    ARCHIVE_ASKS,
                    &[
                        &self.tenant_id(),
                        &self.agent_id,
                        &owner,
                        &channel,
                        &id,
                        &own,
                    ],
                )
                .await?;
            scoped.finish().await?;
            Ok(row.map(|r| r.get(0)))
        })
    }

    fn read_archive_message(
        &self,
        session_id: &str,
        message_id: &str,
    ) -> Result<Option<TranscriptEntry>> {
        let Ok(id) = parse_uuid(session_id) else {
            return Ok(None);
        };
        let message_id = message_id.to_string();
        self.block_on(async move {
            let mut conn = self.pool.get().await?;
            let scoped = self.scope(&mut conn).await?;
            let row = scoped
                .query_opt(
                    "SELECT a.seq, a.message_id, a.role, a.content, a.tool_data, a.ts, a.tokens, a.desk,
                            a.external_id, a.origin
                     FROM session_archive a
                     JOIN sessions s ON s.id = a.session_id AND s.tenant_id = a.tenant_id
                     WHERE a.session_id = $1 AND a.message_id = $2
                       AND s.agent_id = $3 AND a.tenant_id = $4",
                    &[&id, &message_id, &self.agent_id, &self.tenant_id()],
                )
                .await?;
            scoped.finish().await?;
            Ok(row.map(|r| archive_row_to_entry(&id.to_string(), &r)))
        })
    }
}

impl PostgresSessionStore {
    /// `owner`'s sessions, newest-updated first, at most `limit`: those on
    /// `channel` or a channel under it alone, when it is named.
    fn owned(&self, owner: &str, channel: Option<&str>, limit: usize) -> Result<Vec<Session>> {
        self.block_on(async move {
            let mut conn = self.pool.get().await?;
            let scoped = self.scope(&mut conn).await?;
            self.owned_in(scoped, owner, channel, limit).await
        })
    }

    /// [`Self::owned`], read in `scoped`.
    async fn owned_in(
        &self,
        scoped: Scoped<'_>,
        owner: &str,
        channel: Option<&str>,
        limit: usize,
    ) -> Result<Vec<Session>> {
        let limit = limit as i64;
        let rows = scoped
            .query(
                &format!(
                    "SELECT {SHELL_COLUMNS} FROM sessions
                     WHERE agent_id = $1 AND owner = $2 AND tenant_id = $4
                       AND ($5::text IS NULL OR channel = $5
                            OR starts_with(channel, $5 || ':'))
                     ORDER BY updated_at DESC LIMIT $3"
                ),
                &[&self.agent_id, &owner, &limit, &self.tenant_id(), &channel],
            )
            .await?;
        scoped.finish().await?;
        rows.iter().map(row_to_shell).collect()
    }

    /// `session` saved, keeping its metadata keys `owned`, waiting `within`
    /// for a connection, and refreshed from what is stored.
    fn saved_refreshing(
        &self,
        session: &mut Session,
        owned: &[&str],
        within: Duration,
    ) -> Result<()> {
        let (revision, merged) = self.save_returning_revision(session, owned, within)?;
        session.refreshed(revision, merged);
        Ok(())
    }

    /// The shared body of `save`/`save_refreshing`: persist the session,
    /// waiting `within` for a connection, and return the row's post-write
    /// revision so callers can refresh their CAS baseline without a
    /// follow-up read.
    fn save_returning_revision(
        &self,
        session: &Session,
        owned: &[&str],
        within: Duration,
    ) -> Result<(i64, Option<Session>)> {
        let session = session.clone();
        self.block_on(async move {
            let mut conn = self.pool.get_within(within).await?;
            let tx = conn.transaction().await?;
            self.bind_tenant(&tx).await?;
            let row = SessionRow::from_session(&session)?;

            // Lock the existing row (if any) and read the columns the merge
            // needs, so the append-preserving resolution is atomic.
            let existing = tx
                .query_opt(
                    "SELECT revision, messages, message_count, total_tokens, sealed, seq, \
                     prev_session_id, metadata, compaction_history, label, model_override \
                     FROM sessions WHERE id = $1 AND tenant_id = $2 FOR UPDATE",
                    &[&row.id, &self.tenant_id()],
                )
                .await?;

            // A shell (from list/find: empty messages but a non-None
            // cached_message_count) must never overwrite the stored transcript
            // — mirrors JsonlSessionStore::write_to_disk's shell guard.
            let is_shell = session.cached_message_count.is_some();
            let (label, model_override) = match existing.as_ref() {
                Some(cur) if is_shell || session.loaded_revision != Some(cur.get::<_, i64>(0)) => {
                    session.named_over(cur.get(9), cur.get(10))
                }
                _ => (session.label.clone(), session.model_override.clone()),
            };

            // Resolve the contested columns. Uncontended (revision matches)
            // applies the incoming row exactly so compaction (which reduces
            // messages) and edits land. A shell or a CAS-miss preserves the
            // stored structural columns (sealed/seq/prev_session_id/metadata/
            // compaction_history) and recomputes count/tokens from the
            // effective message set. The name and model are the caller's
            // where it changed them since it read them, else the stored ones.
            let incoming = || {
                (
                    row.messages.clone(),
                    row.message_count,
                    row.total_tokens,
                    row.sealed,
                    row.seq,
                    row.prev_session_id,
                    row.metadata.clone(),
                    row.compaction_history.clone(),
                )
            };
            // What is stored, but for the caller's own keys.
            let stored_metadata =
                |cur: &tokio_postgres::Row| owning(cur.get(7), &row.metadata, owned);
            let mut kept = None;
            let (
                messages,
                count,
                total_tokens,
                sealed,
                seq,
                prev_session_id,
                metadata,
                compaction_history,
            ) = match existing.as_ref() {
                None => incoming(),
                Some(cur) if is_shell => {
                    let metadata = stored_metadata(cur);
                    warn_discarded_metadata(&session, &row.metadata, &metadata, cur, "shell save");
                    (
                        cur.get(1),
                        cur.get(2),
                        cur.get(3),
                        cur.get(4),
                        cur.get(5),
                        cur.get(6),
                        metadata,
                        cur.get(8),
                    )
                }
                Some(cur) if session.loaded_revision == Some(cur.get::<_, i64>(0)) => incoming(),
                Some(cur) => {
                    let metadata = stored_metadata(cur);
                    warn_discarded_metadata(
                        &session,
                        &row.metadata,
                        &metadata,
                        cur,
                        "stale-baseline save",
                    );
                    let stored: Vec<SessionMessage> =
                        serde_json::from_value(cur.get(1)).context("decode stored messages")?;
                    // New ids land at the end, so a summary from a
                    // CAS-losing compaction trails recent turns until the
                    // next uncontended compaction; no message is ever lost.
                    let merged = appended(stored, &session.messages, &session.read_message_ids);
                    let total: i64 = merged.iter().map(|m| i64::from(m.tokens)).sum();
                    let count = merged.len() as i32;
                    let json = serde_json::to_value(&merged).context("encode merged messages")?;
                    kept = Some(Session {
                        label: label.clone(),
                        model_override: model_override.clone(),
                        messages: merged,
                        metadata: metadata.clone(),
                        compaction_history: serde_json::from_value(cur.get(8))
                            .context("decode stored compaction history")?,
                        total_tokens: total as u64,
                        ..session.clone()
                    });
                    (
                        json,
                        count,
                        total,
                        cur.get(4),
                        cur.get(5),
                        cur.get(6),
                        metadata,
                        cur.get(8),
                    )
                }
            };
            let metadata = store_owned(
                metadata,
                &existing
                    .as_ref()
                    .map_or(serde_json::Value::Null, |cur| cur.get(7)),
            );

            let saved = tx
                .query_one(
                    "INSERT INTO sessions
                 (id, tenant_id, agent_id, channel, owner, label, kind, context_type, created_at,
                  updated_at, total_tokens, message_count, model_override, compaction_history,
                  metadata, messages, sealed, seq, prev_session_id, revision)
                 VALUES ($1, $19, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15,
                         $16, $17, $18, 0)
                 ON CONFLICT (id) DO UPDATE SET
                     label = EXCLUDED.label,
                     kind = EXCLUDED.kind,
                     context_type = EXCLUDED.context_type,
                     updated_at = EXCLUDED.updated_at,
                     total_tokens = EXCLUDED.total_tokens,
                     message_count = EXCLUDED.message_count,
                     model_override = EXCLUDED.model_override,
                     compaction_history = EXCLUDED.compaction_history,
                     metadata = EXCLUDED.metadata,
                     messages = EXCLUDED.messages,
                     sealed = EXCLUDED.sealed,
                     seq = EXCLUDED.seq,
                     prev_session_id = EXCLUDED.prev_session_id,
                     revision = sessions.revision + 1
                 RETURNING revision",
                    &[
                        &row.id,
                        &self.agent_id,
                        &session.channel,
                        &session.owner,
                        &label,
                        &kind_to_str(&session.kind),
                        &session.context_type.as_ref().map(context_type_to_str),
                        &session.created_at,
                        &session.updated_at,
                        &total_tokens,
                        &count,
                        &model_override,
                        &compaction_history,
                        &metadata,
                        &messages,
                        &sealed,
                        &seq,
                        &prev_session_id,
                        &self.tenant_id(),
                    ],
                )
                .await?;
            let revision: i64 = saved.get(0);
            tx.commit().await?;
            Ok((revision, kept))
        })
    }

    /// Redact the archive and fold its count into the live-message stats.
    /// Split out so `scrub_session` (already inside `block_on`)
    /// can chain it without nesting another runtime call.
    async fn redact_archive_into(
        &self,
        session_id: &str,
        dry_run: bool,
        mut stats: RedactionStats,
    ) -> Result<RedactionStats> {
        let id = parse_uuid(session_id)?;
        let mut conn = self.pool.get().await?;
        let tx = conn.transaction().await?;
        self.bind_tenant(&tx).await?;
        let rows = tx
            .query(
                "SELECT seq, content, tool_data FROM session_archive
                 WHERE session_id = $1 AND tenant_id = $2 ORDER BY seq ASC FOR UPDATE",
                &[&id, &self.tenant_id()],
            )
            .await?;
        let mut redacted = 0usize;
        for row in &rows {
            let seq: i64 = row.get(0);
            let content: String = row.get(1);
            let tool_data: Option<serde_json::Value> = row.get(2);
            let mut msg = SessionMessage {
                id: String::new(),
                role: MessageRole::User,
                content,
                tool_data,
                timestamp: Utc::now(),
                tokens: 0,
                external_id: None,
                attachments: None,
                trust_level: None,
                actor: None,
                desk: None,
                origin: None,
            };
            if scrub_message(&mut msg).changed() {
                redacted += 1;
                if !dry_run {
                    tx.execute(
                        "UPDATE session_archive SET content = $1, tool_data = $2
                         WHERE session_id = $3 AND seq = $4 AND tenant_id = $5",
                        &[&msg.content, &msg.tool_data, &id, &seq, &self.tenant_id()],
                    )
                    .await?;
                }
            }
        }
        tx.commit().await?;
        stats.archive_messages_redacted = redacted;
        Ok(stats)
    }

    /// Build a search excerpt: the matched archive row plus the ±2 turns
    /// around it *within the session*, mirroring the file store's
    /// surrounding-context excerpt. `seq` is a global `BIGSERIAL`, so a
    /// session's rows are monotonic but NOT contiguous once sessions
    /// interleave; window by per-session position (`row_number`), not by raw
    /// `seq` arithmetic, or the excerpt collapses to just the hit line.
    async fn build_excerpt(
        &self,
        scoped: &Scoped<'_>,
        session_id: Uuid,
        hit_seq: i64,
    ) -> Result<String> {
        const RADIUS: i64 = 2;
        let rows = scoped
            .query(
                "WITH ordered AS (
                     SELECT seq, role, content,
                            row_number() OVER (ORDER BY seq) AS rn
                     FROM session_archive WHERE session_id = $1 AND tenant_id = $4
                       AND NOT COALESCE((desk->>'failed')::boolean, false)
                 ),
                 hit AS (SELECT rn FROM ordered WHERE seq = $2)
                 SELECT o.seq, o.role, o.content
                 FROM ordered o, hit
                 WHERE o.rn BETWEEN hit.rn - $3 AND hit.rn + $3
                 ORDER BY o.seq ASC",
                &[&session_id, &hit_seq, &RADIUS, &self.tenant_id()],
            )
            .await?;
        Ok(format_excerpt_rows(rows.iter().map(|r| {
            (
                r.get::<_, i64>(0) == hit_seq,
                r.get::<_, String>(1),
                r.get::<_, String>(2),
            )
        })))
    }
}

fn role_from_str(s: &str) -> MessageRole {
    match s {
        "assistant" => MessageRole::Assistant,
        "system" => MessageRole::System,
        "tool" => MessageRole::Tool,
        _ => MessageRole::User,
    }
}

/// `term` as a LIKE pattern's literal text: its wildcards and the escape
/// itself escaped.
fn escape_like(term: &str) -> String {
    term.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

/// `query` as a tsquery in which each of its words matches any word it
/// starts: its letters and digits alone, so nothing a person types is read as
/// tsquery syntax. Empty when it has none.
fn prefix_tsquery(query: &str) -> String {
    query
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(|word| format!("{}:*", word.to_lowercase()))
        .collect::<Vec<_>>()
        .join(" & ")
}

/// One message into the archive. Its parameters: session, message id,
/// role, content, tool data, time, tokens, tenant, Desk mark, client id, origin.
///
/// DO NOTHING: a CAS-losing post-turn save can replay an archive append for
/// a message another writer already archived. No target, for the same
/// reason as `get_or_create`: a hub keeps the single-tenant message index
/// beside the tenant-first one, and the primary key's `seq` never conflicts.
const ARCHIVE_INSERT: &str = "INSERT INTO session_archive
     (tenant_id, session_id, message_id, role, content, tool_data, ts, tokens, desk, external_id,
      origin)
     VALUES ($8, $1, $2, $3, $4, $5, $6, $7, $9, $10, $11)
     ON CONFLICT DO NOTHING";

/// A message's content, tool data and Desk mark as the archive keeps them:
/// without the NULs Postgres refuses.
fn archive_values(
    message: &SessionMessage,
) -> Result<(String, Option<serde_json::Value>, Option<serde_json::Value>)> {
    let content = crate::pg_text::strip_nuls_str(&message.content).into_owned();
    let tool_data = message.tool_data.clone().map(|mut v| {
        crate::pg_text::strip_nuls_json(&mut v);
        v
    });
    let desk = message
        .desk
        .as_ref()
        .map(serde_json::to_value)
        .transpose()?;
    Ok((content, tool_data, desk))
}

/// The sessions of the thread whose newest is `$1`, agent `$2`, tenant
/// `$3`: back through each predecessor until one is gone, as the metadata
/// names it, and whether each has an archive. `UNION` ends a chain that
/// comes back on itself.
const CHAIN: &str = "WITH RECURSIVE chain(id, prev) AS (
        SELECT id, metadata->>'prev_session_id' FROM sessions
        WHERE id = $1 AND agent_id = $2 AND tenant_id = $3
      UNION
        SELECT s.id, s.metadata->>'prev_session_id' FROM chain c
        JOIN sessions s ON s.id = CASE
            WHEN c.prev ~ '^[0-9a-fA-F]{8}(-[0-9a-fA-F]{4}){3}-[0-9a-fA-F]{12}$'
            THEN c.prev::uuid END
        WHERE s.agent_id = $2 AND s.tenant_id = $3
    )
    SELECT c.id, EXISTS (
        SELECT 1 FROM session_archive a WHERE a.session_id = c.id AND a.tenant_id = $3
    ) FROM chain c";

/// The query [`PostgresSessionStore::search_desk_threads`] runs: `$1` the
/// agent, `$2` the owner, `$3` the tenant, `$4` the words, `$5` the role
/// said by, `$6` the one thread's channel, `$7`/`$8` before and after, `$9`
/// the channels left out, `$10` asides too, `$11`-`$13` the cursor, `$14`
/// the threads and `$15` the matches of each. A thread's messages are its
/// own, the DM message it is on and the DM's answers to that
/// ([`DeskMark::answers`](crate::channels::desk::DeskMark::answers)).
fn thread_search_sql() -> String {
    format!(
        "WITH threads AS (
             SELECT DISTINCT channel,
                    substr(channel, length('{THREAD}') + 1) AS parent
             FROM sessions
             WHERE agent_id = $1 AND owner = $2 AND tenant_id = $3
               AND starts_with(channel, '{THREAD}')
               AND ($6::text IS NULL OR channel = $6)
               AND NOT channel = ANY($9::text[])
         ),
         said AS (
             SELECT {HIT_COLUMNS}, t.parent, false AS anchor, false AS answer
             FROM threads t
             JOIN sessions s ON s.channel = t.channel AND s.agent_id = $1
                  AND s.owner = $2 AND s.tenant_id = $3
             JOIN session_archive a ON a.session_id = s.id
                  AND a.tenant_id = s.tenant_id
             WHERE a.content_tsv @@ websearch_to_tsquery('english', $4)
               AND (a.role <> 'user' OR a.external_id IS DISTINCT FROM t.parent)
             UNION ALL
             SELECT {HIT_COLUMNS}, t.parent, true AS anchor, false AS answer
             FROM threads t
             JOIN sessions s ON s.channel = '{DM}' AND s.agent_id = $1
                  AND s.owner = $2 AND s.tenant_id = $3
             JOIN session_archive a ON a.session_id = s.id
                  AND a.tenant_id = s.tenant_id
                  AND a.message_id = t.parent
             WHERE a.content_tsv @@ websearch_to_tsquery('english', $4)
             UNION ALL
             SELECT {HIT_COLUMNS}, t.parent, false AS anchor, true AS answer
             FROM threads t
             JOIN sessions s ON s.channel = '{DM}' AND s.agent_id = $1
                  AND s.owner = $2 AND s.tenant_id = $3
             JOIN session_archive a ON a.session_id = s.id
                  AND a.tenant_id = s.tenant_id
                  AND a.desk->>'in_reply_to' = t.parent
             WHERE a.content_tsv @@ websearch_to_tsquery('english', $4)
               AND a.role = 'assistant'
               AND COALESCE((a.desk->>'told')::boolean, false)
         ),
         kept AS (
             SELECT DISTINCT ON (parent, message_id) * FROM said
             WHERE role IN ('user', 'assistant') AND tool_data IS NULL
               AND NOT COALESCE((desk->>'failed')::boolean, false)
               AND NOT {WORKING_NOTE}
               AND ($10 OR NOT {ASIDE})
               AND ($5::text IS NULL OR role = $5)
               AND ($7::timestamptz IS NULL OR ts < $7)
               AND ($8::timestamptz IS NULL OR ts > $8)
             ORDER BY parent, message_id, seq
         ),
         ranked AS (
             SELECT *, row_number() OVER (
                 PARTITION BY parent ORDER BY rank DESC, ts DESC, seq DESC
             ) AS nth
             FROM kept
         ),
         best AS (
             SELECT parent, rank AS best_rank, ts AS best_ts, seq AS best_seq
             FROM ranked r
             WHERE nth = 1
               AND ($11::real IS NULL
                    OR (rank, ts, seq) < ($11::real, $12::timestamptz, $13::int8))
               AND EXISTS (
                   SELECT 1 FROM sessions d
                   JOIN session_archive p ON p.session_id = d.id
                        AND p.tenant_id = d.tenant_id AND p.message_id = r.parent
                   WHERE d.channel = '{DM}' AND d.agent_id = $1 AND d.owner = $2
                     AND d.tenant_id = $3)
             ORDER BY rank DESC, ts DESC, seq DESC
             LIMIT $14
         )
         SELECT r.seq, r.message_id, r.role, r.content, r.tool_data, r.ts,
                r.tokens, r.desk, r.external_id, r.session_id, r.parent,
                r.anchor, b.best_rank, b.best_ts, b.best_seq, r.answer, r.origin
         FROM ranked r JOIN best b ON b.parent = r.parent
         WHERE r.nth <= $15
         ORDER BY b.best_rank DESC, b.best_ts DESC, b.best_seq DESC, r.nth",
        THREAD = crate::channels::desk::DESK_THREAD_PREFIX,
        DM = crate::channels::desk::DESK_CHANNEL,
    )
}

/// A boss's working note, as [`DeskMark::is_working_note`](crate::channels::desk::DeskMark::is_working_note)
/// reads an archive row's `desk`: no search finds one, asides asked for or
/// not.
const WORKING_NOTE: &str = "(COALESCE((desk->>'note')::boolean, false) \
     AND NOT COALESCE((desk->>'told')::boolean, false) \
     AND desk->>'card' IS NULL AND desk->>'request_id' IS NULL)";

/// What [`PostgresSessionStore::full_text_marked`] runs: `$1` the words,
/// `$2` the texts and `$3` how `ts_headline` marks a match.
const FULL_TEXT_MARKED: &str = "SELECT CASE WHEN to_tsvector('english', x.t) @@ q.q \
         THEN ts_headline('english', x.t, q.q, $3) END \
     FROM websearch_to_tsquery('english', $1) AS q(q), \
          unnest($2::text[]) WITH ORDINALITY AS x(t, n) \
     ORDER BY x.n";

/// What a search of Desk threads reads of an archive row `a`, in the order
/// [`archive_row_to_entry`] reads it, then its session and its rank.
const HIT_COLUMNS: &str = "a.seq, a.message_id, a.role, a.content, a.tool_data, a.ts, a.tokens, \
     a.desk, a.external_id, a.session_id, a.origin, \
     ts_rank(a.content_tsv, websearch_to_tsquery('english', $4)) AS rank";

/// Whether the message sent as `$5` in the conversation of tenant `$1`,
/// agent `$2`, owner `$3` and channel `$4` was answered, by the rule of
/// [`asked_and_answered`](crate::session::asked_and_answered); no row when
/// no archive of it holds that message for a turn. `$6` is `$5` without a
/// phone's mark.
const ARCHIVE_ASKS: &str = "SELECT EXISTS (
         SELECT 1 FROM session_archive r
         WHERE r.tenant_id = $1 AND r.session_id = q.session_id AND r.seq > q.seq
           AND r.role = 'assistant'
           AND NOT COALESCE((r.desk->>'noticed')::boolean, false)
           AND r.desk->>'reacts_to' IS NULL
           AND NOT COALESCE((r.desk->>'failed')::boolean, false)
           AND NOT COALESCE((r.desk->>'note')::boolean, false)
           AND COALESCE(r.desk->>'delivery', 'resumed') = 'resumed'
           AND CASE WHEN r.desk->>'in_reply_to' IS NULL
                    THEN q.next_seq IS NULL OR r.seq < q.next_seq
                    ELSE r.desk->>'in_reply_to' = $6 END)
     FROM (
         SELECT a.session_id, a.seq, (
             SELECT min(b.seq) FROM session_archive b
             WHERE b.tenant_id = $1 AND b.session_id = a.session_id AND b.seq > a.seq
               AND b.role = 'user'
               AND NOT COALESCE((b.desk->>'noticed')::boolean, false)
               AND b.desk->>'reacts_to' IS NULL) AS next_seq
         FROM sessions s
         JOIN session_archive a ON a.session_id = s.id AND a.tenant_id = s.tenant_id
         WHERE s.tenant_id = $1 AND s.agent_id = $2 AND s.owner = $3 AND s.channel = $4
           AND a.role = 'user' AND a.external_id = $5
           AND NOT COALESCE((a.desk->>'noticed')::boolean, false)
           AND a.desk->>'reacts_to' IS NULL
         ORDER BY a.seq DESC LIMIT 1) q";

/// Whether an archive row's Desk mark makes it an aside, as
/// [`DeskMark::is_aside`](crate::channels::desk::DeskMark::is_aside) says
/// (a note, a notice, a reaction), the agent's copy of what a boss was
/// given ([`DeskMark::is_shown_only`](crate::channels::desk::DeskMark::is_shown_only)),
/// or a notice delivered to the conversation: no message of the
/// conversation between the person and the agent.
const ASIDE: &str = "(COALESCE((desk->>'note')::boolean, false) \
     OR desk->>'notice' IS NOT NULL OR desk->>'reacts_to' IS NOT NULL \
     OR (role <> 'user' AND COALESCE((desk->>'noticed')::boolean, false)) \
     OR desk->>'delivery' IS NOT DISTINCT FROM 'notice')";

fn archive_row_to_entry(session_id: &str, r: &tokio_postgres::Row) -> TranscriptEntry {
    TranscriptEntry {
        seq: Some(r.get(0)),
        ..message_to_transcript_entry(session_id, &archive_row_to_message(r))
    }
}

/// An archive row (`seq, message_id, role, content, tool_data, ts, tokens,
/// desk, external_id`, and its `origin` wherever it is read) as the message
/// it keeps.
fn archive_row_to_message(r: &tokio_postgres::Row) -> SessionMessage {
    SessionMessage {
        id: r.get(1),
        role: role_from_str(r.get::<_, &str>(2)),
        content: r.get(3),
        tool_data: r.get(4),
        timestamp: r.get(5),
        tokens: r.get::<_, i32>(6) as u32,
        external_id: r.get(8),
        attachments: None,
        trust_level: None,
        actor: None,
        desk: r
            .get::<_, Option<serde_json::Value>>(7)
            .and_then(|mark| serde_json::from_value(mark).ok()),
        origin: origin_of(r),
    }
}

/// Where the archive row `a` came from, as
/// [`recorded_origin`](crate::session::recorded_origin) has it.
const RECORDED_ORIGIN: &str = "COALESCE(a.origin, CASE
    WHEN a.role <> 'user' THEN NULL
    WHEN a.external_id ~ '^desk-relay:phone:[0-9a-f-]{36}:' THEN 'iphone:unknown'
    WHEN a.external_id ~ '^[0-9]{10}[.][0-9]{6}$' THEN 'slack:unknown'
    END)";

/// Whether the archive row `a` is a person's message, as
/// [`persons`](crate::session) has it: with an origin, or the id their app
/// gave it and no mark that it is a notice or another agent's.
const PERSONS: &str = "(a.role = 'user' AND (a.origin IS NOT NULL
    OR a.external_id ~ '^desk-relay:phone:[0-9a-f-]{36}:'
    OR a.external_id ~ '^[0-9]{10}[.][0-9]{6}$'
    OR (a.external_id ~ '^[0-9a-fA-F]{8}(-[0-9a-fA-F]{4}){3}-[0-9a-fA-F]{12}$'
        AND COALESCE(a.desk->'speaker'->>'kind', 'person') = 'person'
        AND a.desk->'notice' IS NULL)))";

/// Whether nothing says where the archive row `a` came from and nothing
/// marks it as no person's.
const UNLABELLED: &str = "(a.role = 'user' AND a.origin IS NULL
    AND (a.external_id ~ '^desk-relay:phone:[0-9a-f-]{36}:') IS NOT TRUE
    AND (a.external_id ~ '^[0-9]{10}[.][0-9]{6}$') IS NOT TRUE
    AND COALESCE(a.desk->'speaker'->>'kind', 'person') = 'person'
    AND a.desk->'notice' IS NULL)";

/// [`RECORDED_ORIGIN`] as this build reads it: an app or mode it doesn't
/// know (a newer hub's) is unknown.
fn read_origin() -> String {
    let part = |n: u8, known: Vec<&str>| {
        let part = format!("split_part({RECORDED_ORIGIN}, ':', {n})");
        let known = known.join("', '");
        format!("CASE WHEN {part} IN ('{known}') THEN {part} ELSE 'unknown' END")
    };
    let app = part(1, App::ALL.map(App::as_str).to_vec());
    let mode = part(2, Mode::ALL.map(Mode::as_str).to_vec());
    format!("CASE WHEN {RECORDED_ORIGIN} IS NOT NULL THEN ({app}) || ':' || ({mode}) END")
}

/// A row's `origin`.
fn origin_of(r: &tokio_postgres::Row) -> Option<MessageOrigin> {
    r.get::<_, Option<&str>>("origin")
        .and_then(|from| from.parse().ok())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A migration that times out on a lock is tried again until it runs;
    /// anything else fails at once, and so does one still locked out once
    /// the budget is spent.
    #[tokio::test]
    async fn migrations_locked_out_are_tried_again_within_the_budget() {
        use std::sync::atomic::{AtomicU32, Ordering};
        const BUDGET: std::time::Duration = std::time::Duration::from_millis(400);
        const FIRST: std::time::Duration = std::time::Duration::from_millis(10);
        let tries = AtomicU32::new(0);
        retry_lock_timeouts(BUDGET, FIRST, || async {
            match tries.fetch_add(1, Ordering::SeqCst) {
                0 | 1 => Err(workforce_postgres::PostgresError::LockNotAvailable(
                    "canceling statement due to lock timeout".into(),
                )
                .into()),
                _ => Ok(()),
            }
        })
        .await
        .expect("runs once the lock is free");
        assert_eq!(tries.load(Ordering::SeqCst), 3);

        let other = AtomicU32::new(0);
        let failed = retry_lock_timeouts(BUDGET, FIRST, || async {
            other.fetch_add(1, Ordering::SeqCst);
            Err(eyre::eyre!("lock timeout, said in words only"))
        })
        .await;
        assert!(failed.is_err());
        assert_eq!(other.load(Ordering::SeqCst), 1, "not a lock: no retry");

        let started = tokio::time::Instant::now();
        let stuck = retry_lock_timeouts(BUDGET, FIRST, || async {
            Err(workforce_postgres::PostgresError::LockNotAvailable("locked".into()).into())
        })
        .await;
        assert!(stuck.is_err());
        assert!(started.elapsed() <= BUDGET, "{:?}", started.elapsed());
        assert!(
            started.elapsed() >= std::time::Duration::from_millis(150),
            "{:?}",
            started.elapsed()
        );
    }
    use std::collections::{BTreeMap, BTreeSet};

    use workforce_postgres::test_support::{now_micros, with_test_pool};

    use crate::channels::desk::{dm_thread_channel, DESK_CHANNEL};
    use crate::session::SaidBy;

    pub(crate) async fn with_embedded_pg_pool<F, Fut>(test: F)
    where
        F: FnOnce(workforce_postgres::PostgresPool) -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        with_test_pool(PostgresSessionStore::build_pool, test).await;
    }

    async fn with_store<F, Fut>(test: F)
    where
        F: FnOnce(Arc<PostgresSessionStore>) -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        with_embedded_pg_pool(|pool| async move {
            let store = PostgresSessionStore::with_pool(pool, "agent-a")
                .await
                .expect("construct store (runs migrations)");
            test(store).await;
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_rewrite_is_saved_only_over_what_it_read() {
        with_store(|store| async move {
            crate::session::assert_save_if_current_contract(store.as_ref());
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_compaction_carried_onto_what_was_appended_is_kept() {
        with_store(|store| async move {
            crate::session::assert_compaction_carries_contract(store.as_ref());
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_stale_save_keeps_the_name_and_model_changed_since() {
        with_store(|store| async move {
            crate::session::assert_stale_save_keeps_name_and_model_contract(store.as_ref());
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_session_given_to_another_owner_stays_theirs() {
        with_store(|store| async move {
            crate::session::assert_set_session_owner_contract(store.as_ref());
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn reassigning_owners_keeps_both_on_a_shared_channel_in_one_transaction() {
        with_store(|store| async move {
            crate::session::assert_reassign_owner_contract(store.as_ref());
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn deleting_a_person_s_message_takes_its_archive_row_in_one_transaction() {
        with_store(|store| async move {
            crate::session::assert_delete_person_message_contract(store.as_ref(), true);
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_message_keeps_where_it_came_from() {
        with_store(|store| async move {
            crate::session::assert_origin_contract(store.as_ref());
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn messages_are_found_by_where_they_came_from() {
        with_store(|store| async move {
            crate::session::assert_find_messages_contract(store.as_ref());
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn setting_aside_from_a_message_takes_its_archive_rows_and_live_context() {
        with_store(|store| async move {
            crate::session::assert_set_aside_contract(store.as_ref(), true);
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn sessions_are_counted_per_owner() {
        with_store(|store| async move {
            crate::session::assert_owners_contract(store.as_ref());
        })
        .await;
    }

    fn user_msg(content: &str) -> SessionMessage {
        SessionMessage {
            id: Uuid::new_v4().to_string(),
            role: MessageRole::User,
            content: content.to_string(),
            tool_data: None,
            timestamp: now_micros(),
            tokens: crate::session::estimate_tokens(content),
            external_id: None,
            attachments: None,
            trust_level: None,
            actor: None,
            desk: None,
            origin: None,
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn create_find_get_round_trip() {
        with_store(|store| async move {
            let s: Arc<dyn SessionStore> = store;
            assert!(s.find("slack:C1", "u1").unwrap().is_none());

            let created = s.get_or_create("slack:C1", "u1", "agent-a").unwrap();
            assert_eq!(created.channel, "slack:C1");
            assert_eq!(created.owner, "u1");
            assert_eq!(created.label.as_deref(), Some("slack:C1:u1"));
            assert!(created.loaded_revision.is_some());

            let found = s.find("slack:C1", "u1").unwrap().expect("active session");
            assert_eq!(found.id, created.id);
            // find returns a shell: empty messages, loaded_revision set.
            assert!(found.messages.is_empty());
            assert!(found.loaded_revision.is_some());

            let got = s.get(&created.id).unwrap().expect("get by id");
            assert_eq!(got.id, created.id);
        })
        .await;
    }

    /// Forgetting an agent a hub no longer serves takes its sessions, their
    /// archives and read points, and nobody else's: another agent's and a
    /// person's read floor stay; Desk's own records, in its `desk` schema
    /// beside (a `sessions` table there too, with an agent column), are
    /// never touched, whatever the search path; a second time there is
    /// nothing left to forget.
    #[tokio::test(flavor = "multi_thread")]
    async fn forgetting_an_agent_takes_only_its_own_sessions() {
        with_embedded_pg_pool(|pool| async move {
            let gone: Arc<dyn SessionStore> = PostgresSessionStore::with_pool(pool.clone(), "desk")
                .await
                .expect("store");
            let kept: Arc<dyn SessionStore> =
                PostgresSessionStore::with_shared_pool(pool.clone(), "default");
            let mut old = gone.get_or_create("desk", "u", "desk").unwrap();
            old.messages.push(user_msg("what is running?"));
            gone.save(&old).unwrap();
            gone.append_to_archive(&old.id, &old.messages[0]).unwrap();
            let mut own = kept.get_or_create("cli", "u", "default").unwrap();
            own.messages.push(user_msg("the plumbing's own"));
            kept.save(&own).unwrap();
            kept.append_to_archive(&own.id, &own.messages[0]).unwrap();
            let conn = pool.get().await.unwrap();
            for agent in ["desk", ""] {
                conn.execute(
                    "INSERT INTO desk_reads (owner, agent_id, channel, at, updated_at)
                     VALUES ('u', $1, $2, now(), now())",
                    &[&agent, &if agent.is_empty() { "" } else { "desk" }],
                )
                .await
                .unwrap();
            }
            async fn archived(conn: &Object, id: Uuid) -> i64 {
                conn.query_one(
                    "SELECT count(*) FROM session_archive WHERE session_id = $1",
                    &[&id],
                )
                .await
                .unwrap()
                .get(0)
            }
            // Desk's own records, as its store keeps them: a terminal session
            // and a terminal, in a schema of its own, found first on the path.
            conn.batch_execute(
                "CREATE SCHEMA desk;
                 CREATE TABLE desk.sessions (id UUID PRIMARY KEY, agent_id TEXT, tenant_id TEXT);
                 CREATE TABLE desk.terminals (id UUID PRIMARY KEY, agent_id TEXT, tenant_id TEXT);
                 INSERT INTO desk.sessions VALUES (gen_random_uuid(), 'desk', 'default');
                 INSERT INTO desk.terminals VALUES (gen_random_uuid(), 'desk', 'default');
                 SET search_path TO desk, sessions, public;",
            )
            .await
            .unwrap();
            let old_id: Uuid = old.id.parse().unwrap();
            let own_id: Uuid = own.id.parse().unwrap();
            assert!(archived(&conn, old_id).await > 0, "saved with its archive");

            let forgotten = PostgresSessionStore::forget_agent(&pool, "desk")
                .await
                .unwrap();
            assert_eq!(forgotten, 1);
            assert!(gone.get(&old.id).unwrap().is_none());
            assert_eq!(archived(&conn, old_id).await, 0);
            assert_eq!(kept.get(&own.id).unwrap().unwrap().messages.len(), 1);
            assert!(archived(&conn, own_id).await > 0);
            let reads: Vec<String> = conn
                .query("SELECT agent_id FROM sessions.desk_reads", &[])
                .await
                .unwrap()
                .iter()
                .map(|r| r.get(0))
                .collect();
            assert_eq!(reads, vec![String::new()], "the person's floor stays");
            for table in ["desk.sessions", "desk.terminals"] {
                let left: i64 = conn
                    .query_one(&format!("SELECT count(*) FROM {table}"), &[])
                    .await
                    .unwrap()
                    .get(0);
                assert_eq!(left, 1, "Desk's own {table} is untouched");
            }

            let again = PostgresSessionStore::forget_agent(&pool, "desk")
                .await
                .unwrap();
            assert_eq!(again, 0);
            assert!(PostgresSessionStore::forget_agent(&pool, "").await.is_err());
        })
        .await;
    }

    /// DW-1311: finding whose sessions there are, and all of one person's to
    /// merge or delete, outlasts a serving pool's statement limit, which any
    /// other listing is still held to.
    #[tokio::test(flavor = "multi_thread")]
    async fn finding_a_persons_sessions_outlasts_the_statement_limit() {
        let limit = Duration::from_millis(500);
        with_test_pool(
            |config| {
                let mut config = config.clone();
                config.pool_size = 2;
                PostgresSessionStore::build_pool_within(&config, limit)
            },
            |pool| async move {
                let store = PostgresSessionStore::with_pool(pool.clone(), "desk")
                    .await
                    .unwrap();
                let session = store.get_or_create("cli", "ada", "desk").unwrap();
                let slow = "ALTER TABLE sessions.sessions RENAME TO kept; \
                     CREATE VIEW sessions.sessions AS \
                     WITH slow AS MATERIALIZED (SELECT pg_sleep(1)) \
                     SELECT k.* FROM sessions.kept k, slow";
                pool.get().await.unwrap().batch_execute(slow).await.unwrap();

                let cut = store
                    .list_for_owner("ada", 10)
                    .expect_err("a listing a turn makes is held to the limit");
                assert!(workforce_postgres::passes(&cut), "{cut:#}");
                let all = store.all_for_owner("ada", 10).unwrap();
                assert_eq!(all.len(), 1);
                assert_eq!(all[0].id, session.id);
                assert_eq!(store.owners().unwrap().get("ada"), Some(&1));

                let (c1, c2) = (pool.get().await.unwrap(), pool.get().await.unwrap());
                for c in [&c1, &c2] {
                    let row = c.query_one("SHOW statement_timeout", &[]).await.unwrap();
                    assert_eq!(row.get::<_, &str>(0), "500ms");
                }
            },
        )
        .await;
    }

    /// DW-1311: a session whose delete fails part-way is all still there, so
    /// deleting its person again finds it, and its archive goes with it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_delete_that_fails_part_way_leaves_the_session_whole() {
        with_test_pool(PostgresSessionStore::build_pool, |pool| async move {
            let store = PostgresSessionStore::with_pool(pool.clone(), "desk")
                .await
                .unwrap();
            let mut session = store.get_or_create("cli", "ada", "desk").unwrap();
            session.messages.push(user_msg("hello"));
            store.save(&session).unwrap();
            store
                .append_to_archive(&session.id, &session.messages[0])
                .unwrap();
            let id: Uuid = session.id.parse().unwrap();
            let conn = pool.get().await.unwrap();
            conn.batch_execute(
                "CREATE FUNCTION refuse() RETURNS trigger LANGUAGE plpgsql AS \
                 $$ BEGIN RAISE EXCEPTION 'refused'; END $$; \
                 CREATE TRIGGER refuse BEFORE DELETE ON sessions.session_archive \
                 FOR EACH ROW EXECUTE FUNCTION refuse()",
            )
            .await
            .unwrap();

            let refused = store.delete(&session.id).expect_err("its archive stays");
            assert!(format!("{refused:#}").contains("refused"), "{refused:#}");
            assert_eq!(store.list_for_owner("ada", 10).unwrap().len(), 1);

            conn.batch_execute("DROP TRIGGER refuse ON sessions.session_archive")
                .await
                .unwrap();
            store.delete(&session.id).unwrap();
            assert!(store.list_for_owner("ada", 10).unwrap().is_empty());
            let archived: i64 = conn
                .query_one(
                    "SELECT count(*) FROM sessions.session_archive WHERE session_id = $1",
                    &[&id],
                )
                .await
                .unwrap()
                .get(0);
            assert_eq!(archived, 0);
        })
        .await;
    }

    /// DW-1311: what takes all of a person's or an agent's sessions at once
    /// outlasts a serving pool's statement limit, which holds again after.
    #[tokio::test(flavor = "multi_thread")]
    async fn whole_owner_and_agent_work_outlasts_the_statement_limit() {
        let limit = Duration::from_millis(500);
        with_test_pool(
            |config| {
                let mut config = config.clone();
                config.pool_size = 2;
                PostgresSessionStore::build_pool_within(&config, limit)
            },
            |pool| async move {
                let store = PostgresSessionStore::with_pool(pool.clone(), "desk")
                    .await
                    .unwrap();
                let session = store.get_or_create("cli", "ada", "desk").unwrap();
                let gone = store.get_or_create("cli", "cyd", "desk").unwrap();
                let slow = "CREATE FUNCTION slow() RETURNS trigger LANGUAGE plpgsql AS \
                     $$ BEGIN PERFORM pg_sleep(1); RETURN NULL; END $$; \
                     CREATE TRIGGER slow AFTER UPDATE OR DELETE ON sessions.sessions \
                     FOR EACH STATEMENT EXECUTE FUNCTION slow(); \
                     CREATE TRIGGER slow AFTER DELETE ON sessions.desk_reads \
                     FOR EACH STATEMENT EXECUTE FUNCTION slow()";
                pool.get().await.unwrap().batch_execute(slow).await.unwrap();

                let cut = store
                    .set_session_label(&session.id, Some("Sums".into()))
                    .expect_err("a statement on one session is held to the limit");
                assert!(workforce_postgres::passes(&cut), "{cut:#}");
                assert_eq!(store.reassign_owner("ada", "bob", "t").unwrap().len(), 1);
                assert_eq!(store.move_desk_reads("ada", "bob").unwrap(), 0);
                assert_eq!(store.forget_desk_reads("bob").unwrap(), 0);
                store.delete(&gone.id).unwrap();
                assert!(store.get(&gone.id).unwrap().is_none());
                let forgotten = PostgresSessionStore::forget_agent(&pool, "desk").await;
                assert_eq!(forgotten.unwrap(), 1);

                let (c1, c2) = (pool.get().await.unwrap(), pool.get().await.unwrap());
                for c in [&c1, &c2] {
                    let row = c.query_one("SHOW statement_timeout", &[]).await.unwrap();
                    assert_eq!(row.get::<_, &str>(0), "500ms");
                }
            },
        )
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn save_and_read_transcript() {
        with_store(|store| async move {
            let s: Arc<dyn SessionStore> = store;
            let mut sess = s.get_or_create("cli", "u", "agent-a").unwrap();
            sess.messages.push(user_msg("hello there"));
            sess.messages.push(user_msg("second turn"));
            sess.total_tokens = sess.estimated_total_tokens() as u64;
            s.save(&sess).unwrap();

            let got = s.get(&sess.id).unwrap().expect("session");
            assert_eq!(got.messages.len(), 2);
            assert_eq!(got.messages[0].content, "hello there");

            let transcript = s.read_transcript(&sess.id).unwrap();
            assert_eq!(transcript.len(), 2);

            let stats = s.session_stats(&sess.id).unwrap();
            assert_eq!(stats.message_count, 2);

            let export = s.export_session(&sess.id).unwrap();
            assert_eq!(export.id, sess.id);
            assert_eq!(export.channel, "cli");
            assert_eq!(export.transcript.len(), 2);
            assert_eq!(export.stats.message_count, 2);
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn list_returns_shells_with_counts() {
        with_store(|store| async move {
            let s: Arc<dyn SessionStore> = store;
            let mut a = s.get_or_create("slack:A", "u", "agent-a").unwrap();
            a.messages.push(user_msg("one"));
            a.messages.push(user_msg("two"));
            s.save(&a).unwrap();

            let listed = s.list(None, 10).unwrap();
            assert_eq!(listed.len(), 1);
            assert!(listed[0].messages.is_empty(), "list returns shells");
            assert_eq!(listed[0].message_count(), 2);
            assert!(listed[0].loaded_revision.is_some());

            let by_channel = s.list(Some("slack:A"), 10).unwrap();
            assert_eq!(by_channel.len(), 1);
            assert!(s.list(Some("nope"), 10).unwrap().is_empty());
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn list_since_filters_by_cutoff() {
        with_store(|store| async move {
            let s: Arc<dyn SessionStore> = store;
            let old = s.get_or_create("slack:A", "u", "agent-a").unwrap();
            // Force an old updated_at by saving with a backdated timestamp.
            let mut old = old;
            old.updated_at = now_micros() - chrono::Duration::days(30);
            s.save(&old).unwrap();

            let cutoff = now_micros() - chrono::Duration::days(1);
            assert!(s.list_since("agent-a", cutoff, 10).unwrap().is_empty());

            let mut fresh = s.get_or_create("slack:B", "u", "agent-a").unwrap();
            fresh.updated_at = now_micros();
            s.save(&fresh).unwrap();
            let recent = s.list_since("agent-a", cutoff, 10).unwrap();
            assert_eq!(recent.len(), 1);
            assert_eq!(recent[0].channel, "slack:B");
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn model_and_label_overrides() {
        with_store(|store| async move {
            let s: Arc<dyn SessionStore> = store;
            let sess = s.get_or_create("cli", "u", "agent-a").unwrap();
            s.set_session_model(&sess.id, Some("claude-opus-4-8".into()))
                .unwrap();
            s.set_session_label(&sess.id, Some("renamed".into()))
                .unwrap();
            let got = s.get(&sess.id).unwrap().unwrap();
            assert_eq!(got.model_override.as_deref(), Some("claude-opus-4-8"));
            assert_eq!(got.label.as_deref(), Some("renamed"));

            s.set_session_model(&sess.id, None).unwrap();
            assert!(s.get(&sess.id).unwrap().unwrap().model_override.is_none());
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn reset_clears_messages_keeps_session() {
        with_store(|store| async move {
            let s: Arc<dyn SessionStore> = store;
            let mut sess = s.get_or_create("cli", "u", "agent-a").unwrap();
            sess.messages.push(user_msg("hi"));
            sess.total_tokens = 5;
            s.save(&sess).unwrap();
            s.reset_session(&sess.id).unwrap();
            let got = s.get(&sess.id).unwrap().unwrap();
            assert!(got.messages.is_empty());
            assert_eq!(got.total_tokens, 0);
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn delete_message_and_truncate() {
        with_store(|store| async move {
            let s: Arc<dyn SessionStore> = store;
            let mut sess = s.get_or_create("cli", "u", "agent-a").unwrap();
            let m0 = user_msg("a");
            let m1 = user_msg("b");
            let m2 = user_msg("c");
            let (id0, id1, id2) = (m0.id.clone(), m1.id.clone(), m2.id.clone());
            sess.messages = vec![m0, m1, m2];
            sess.total_tokens = sess.estimated_total_tokens() as u64;
            s.save(&sess).unwrap();

            s.delete_message(&sess.id, &id1).unwrap();
            let after = s.get(&sess.id).unwrap().unwrap();
            assert_eq!(after.messages.len(), 2);
            assert!(after.messages.iter().all(|m| m.id != id1));
            assert!(s.delete_message(&sess.id, "missing").is_err());

            s.truncate_from_message(&sess.id, &id2).unwrap();
            let after = s.get(&sess.id).unwrap().unwrap();
            assert_eq!(after.messages.len(), 1);
            assert_eq!(after.messages[0].id, id0);
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn archive_paging_orders_chronologically() {
        with_store(|store| async move {
            let s: Arc<dyn SessionStore> = store;
            let sess = s.get_or_create("cli", "u", "agent-a").unwrap();
            let mut ids = Vec::new();
            for i in 0..5 {
                let m = user_msg(&format!("turn {i}"));
                ids.push(m.id.clone());
                s.append_to_archive(&sess.id, &m).unwrap();
            }
            let page = s.read_archive_page(&sess.id, None, 2).unwrap();
            assert_eq!(page.messages.len(), 2);
            assert!(page.has_more);
            // Newest page, chronological within the page.
            assert_eq!(page.messages[0].content, "turn 3");
            assert_eq!(page.messages[1].content, "turn 4");

            let older = s.read_archive_page(&sess.id, Some(&ids[3]), 2).unwrap();
            assert_eq!(older.messages.len(), 2);
            assert_eq!(older.messages[0].content, "turn 1");
            assert_eq!(older.messages[1].content, "turn 2");
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_message_s_files_are_read_by_reference_and_never_their_inline_bytes() {
        with_store(|store| async move {
            let s: Arc<dyn SessionStore> = store;
            let mut sess = s.get_or_create("desk", "u", "agent-a").unwrap();
            let both = SessionMessage {
                attachments: Some(vec![
                    SessionAttachment::from_artifact("a.png", "image/png", "art_a"),
                    SessionAttachment {
                        data: "aW5saW5l".into(),
                        ..SessionAttachment::from_artifact("b.png", "image/png", "art_b")
                    },
                    SessionAttachment {
                        filename: "inline.png".into(),
                        mime_type: "image/png".into(),
                        data: "aW5saW5l".into(),
                        artifact_id: None,
                    },
                ]),
                ..user_msg("look")
            };
            let inline_only = SessionMessage {
                attachments: Some(vec![SessionAttachment {
                    filename: "inline.png".into(),
                    mime_type: "image/png".into(),
                    data: "aW5saW5l".into(),
                    artifact_id: None,
                }]),
                ..user_msg("inline")
            };
            sess.messages
                .extend([user_msg("plain"), both.clone(), inline_only]);
            s.save(&sess).unwrap();

            let files = s.message_files(&sess.id).unwrap();
            assert_eq!(files.len(), 1, "only a message with a referenced file");
            let on_both: Vec<_> = files[&both.id]
                .iter()
                .map(|f| {
                    (
                        f.filename.as_str(),
                        f.mime_type.as_str(),
                        f.data.as_str(),
                        f.artifact_id.as_deref(),
                    )
                })
                .collect();
            assert_eq!(
                on_both,
                [
                    ("a.png", "image/png", "", Some("art_a")),
                    ("b.png", "image/png", "", Some("art_b")),
                ],
                "in order, with no bytes"
            );
            assert!(s
                .message_files(&Uuid::new_v4().to_string())
                .unwrap()
                .is_empty());
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_desk_mark_round_trips_through_the_archive() {
        use crate::channels::desk::{DeliveryKind, DeskMark, DeskSpeaker};
        with_store(|store| async move {
            let s: Arc<dyn SessionStore> = store;
            let sess = s.get_or_create("desk", "u", "agent-a").unwrap();
            let mark = DeskMark {
                room: Some(Uuid::new_v4()),
                speaker: Some(DeskSpeaker::Agent {
                    name: "helper".into(),
                }),
                delivery: Some(DeliveryKind::Job),
                ..DeskMark::default()
            };
            let marked = SessionMessage {
                desk: Some(mark.clone()),
                ..user_msg("marked")
            };
            s.append_to_archive(&sess.id, &user_msg("plain")).unwrap();
            s.append_to_archive(&sess.id, &marked).unwrap();

            let page = s.read_archive_page(&sess.id, None, 10).unwrap();
            let marks: Vec<_> = page.messages.iter().map(|m| m.desk.clone()).collect();
            assert_eq!(marks, vec![None, Some(mark.clone())]);
            let one = s
                .read_archive_message(&sess.id, &marked.id)
                .unwrap()
                .unwrap();
            assert_eq!(one.desk, Some(mark));
        })
        .await;
    }

    /// An archived message's Desk mark changes in place: its files and steps
    /// stay, and a message the archive lacks changes nothing.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_archived_message_s_mark_is_changed_in_place() {
        use crate::channels::desk::{DeskMark, DeskStep, Weight};
        with_store(|store| async move {
            let s: Arc<dyn SessionStore> = store;
            let sess = s.get_or_create("desk", "u", "agent-a").unwrap();
            let steps = vec![DeskStep::of("linear.issue_list", true, 5)];
            let note = SessionMessage {
                desk: Some(DeskMark {
                    note: true,
                    steps: steps.clone(),
                    ..DeskMark::default()
                }),
                ..user_msg("Billing and auth.")
            };
            let plain = user_msg("plain");
            s.append_to_archive(&sess.id, &plain).unwrap();
            s.append_to_archive(&sess.id, &note).unwrap();

            s.remark_archived(&sess.id, &note.id, &|mark| {
                mark.retold = true;
                mark.weight = Some(Weight::Routine);
            })
            .unwrap();
            s.remark_archived(&sess.id, &plain.id, &|mark| mark.retold = true)
                .unwrap();
            s.remark_archived(&sess.id, "never-archived", &|mark| mark.retold = true)
                .unwrap();

            let page = s.read_archive_page(&sess.id, None, 10).unwrap();
            let marks: Vec<_> = page.messages.iter().map(|m| m.desk.clone()).collect();
            assert_eq!(
                marks,
                vec![
                    Some(DeskMark {
                        retold: true,
                        ..DeskMark::default()
                    }),
                    Some(DeskMark {
                        note: true,
                        steps,
                        retold: true,
                        weight: Some(Weight::Routine),
                        ..DeskMark::default()
                    }),
                ]
            );
            assert_eq!(page.messages[1].content, "Billing and auth.");
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn thread_paging_walks_prev_session() {
        with_store(|store| async move {
            let s: Arc<dyn SessionStore> = store;
            let first = s.get_or_create("cli", "u", "agent-a").unwrap();
            for i in 0..3 {
                s.append_to_archive(&first.id, &user_msg(&format!("old {i}")))
                    .unwrap();
            }
            // Mint a successor linked via prev_session_id.
            let mut succ = Session::new("cli", "u", "agent-a");
            succ.set_seq(1);
            succ.set_prev_session_id(&first.id);
            s.seal_and_insert_successor(
                &{
                    let mut sealed = s.get(&first.id).unwrap().unwrap();
                    sealed.seal();
                    sealed
                },
                &succ,
            )
            .unwrap();
            for i in 0..3 {
                s.append_to_archive(&succ.id, &user_msg(&format!("new {i}")))
                    .unwrap();
            }

            let page = s.read_thread_page(&succ.id, None, None, 10).unwrap();
            let contents: Vec<&str> = page.messages.iter().map(|m| m.content.as_str()).collect();
            assert_eq!(
                contents,
                vec!["old 0", "old 1", "old 2", "new 0", "new 1", "new 2"]
            );
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn search_finds_archived_content() {
        with_store(|store| async move {
            let s: Arc<dyn SessionStore> = store;
            let sess = s.get_or_create("cli", "u", "agent-a").unwrap();
            s.append_to_archive(&sess.id, &user_msg("the quick brown fox"))
                .unwrap();
            s.append_to_archive(&sess.id, &user_msg("unrelated chatter"))
                .unwrap();

            let hits = s.search_sessions("brown fox", 10).unwrap();
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].session_id, sess.id);
            assert!(hits[0].excerpt.contains("quick brown fox"));

            assert!(s.search_sessions("nonexistentterm", 10).unwrap().is_empty());
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn search_finds_a_sent_message_through_the_generated_tsvector_and_reads_it_back() {
        with_store(|store| async move {
            let s: Arc<dyn SessionStore> = store;
            let sess = s.get_or_create("slack:D1", "u", "agent-a").unwrap();
            let lyrics = format!("{} marmalade skies", "verse ".repeat(2000));
            let sent = SessionMessage::tool(
                "messaging.send",
                &serde_json::json!({ "channel": "D1", "text": lyrics }),
                &serde_json::json!({ "ok": true }),
                true,
                12,
                None,
            );
            s.append_to_archive(&sess.id, &user_msg("send Sam the song"))
                .unwrap();
            s.append_to_archive(&sess.id, &sent).unwrap();

            let hits = s.search_sessions("marmalade", 10).unwrap();
            assert_eq!(hits.len(), 1, "{hits:?}");
            assert_eq!(hits[0].message_id, sent.id);
            assert_eq!(hits[0].role, MessageRole::Tool);
            assert!(hits[0]
                .excerpt
                .contains("» [tool] Tool 'messaging.send' completed in 12ms"));

            let read = s
                .read_archive_message(&hits[0].session_id, &hits[0].message_id)
                .unwrap()
                .expect("a hit reads back");
            assert_eq!(read.content, sent.content);
            assert!(read.content.ends_with("marmalade skies"));
            assert_eq!(read.session_id, sess.id);
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn read_archive_message_is_scoped_to_the_agent_and_known_ids() {
        with_embedded_pg_pool(|pool| async move {
            let a = PostgresSessionStore::with_pool(pool.clone(), "agent-a")
                .await
                .unwrap();
            let b = PostgresSessionStore::with_shared_pool(pool, "agent-b");
            let sa: Arc<dyn SessionStore> = a;
            let sb: Arc<dyn SessionStore> = b;
            let sess = sa.get_or_create("cli", "u", "agent-a").unwrap();
            let msg = SessionMessage::user("archived words", Some("c-1"), None, None);
            sa.append_to_archive(&sess.id, &msg).unwrap();

            assert!(sa.archived_as(&sess.id, "c-1").unwrap());
            assert!(!sa.archived_as(&sess.id, "c-2").unwrap());
            assert!(!sa.archived_as("not-a-uuid", "c-1").unwrap());
            assert!(!sb.archived_as(&sess.id, "c-1").unwrap(), "another agent's");

            assert!(sa
                .read_archive_message(&sess.id, &msg.id)
                .unwrap()
                .is_some());
            assert!(sb
                .read_archive_message(&sess.id, &msg.id)
                .unwrap()
                .is_none());
            assert!(sa.read_archive_message(&sess.id, "nope").unwrap().is_none());
            assert!(sa
                .read_archive_message("not-a-uuid", &msg.id)
                .unwrap()
                .is_none());
            assert!(sa
                .read_archive_message(&Uuid::new_v4().to_string(), &msg.id)
                .unwrap()
                .is_none());
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn search_excerpt_spans_neighbours_across_interleaved_sessions() {
        // `seq` is a global BIGSERIAL: appending to two sessions alternately
        // makes each session's rows monotonic but non-contiguous. The excerpt
        // must still include the ±neighbour turns within the session, not just
        // the hit line — windowing by raw seq would collapse it.
        with_store(|store| async move {
            let s: Arc<dyn SessionStore> = store;
            let a = s.get_or_create("cli", "ua", "agent-a").unwrap();
            let b = s.get_or_create("cli", "ub", "agent-a").unwrap();
            // Pad each gap with several b-rows so a's three turns land at raw
            // seqs far more than RADIUS (2) apart — e.g. 1, 6, 11. A
            // `seq BETWEEN hit-2 AND hit+2` window would then return only the
            // hit, so this guards the per-session-position windowing.
            s.append_to_archive(&a.id, &user_msg("alpha before"))
                .unwrap();
            for i in 0..4 {
                s.append_to_archive(&b.id, &user_msg(&format!("noise {i}")))
                    .unwrap();
            }
            s.append_to_archive(&a.id, &user_msg("alpha needle here"))
                .unwrap();
            for i in 4..8 {
                s.append_to_archive(&b.id, &user_msg(&format!("noise {i}")))
                    .unwrap();
            }
            s.append_to_archive(&a.id, &user_msg("alpha after"))
                .unwrap();

            let hits = s.search_sessions("needle", 10).unwrap();
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].session_id, a.id);
            // The neighbour turns from the SAME session must appear.
            assert!(
                hits[0].excerpt.contains("alpha before"),
                "preceding turn missing: {}",
                hits[0].excerpt
            );
            assert!(
                hits[0].excerpt.contains("alpha after"),
                "following turn missing: {}",
                hits[0].excerpt
            );
            // ...and the interleaved other session's turns must NOT leak in.
            assert!(!hits[0].excerpt.contains("noise"));
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn redaction_scrubs_live_and_archive() {
        with_store(|store| async move {
            let s: Arc<dyn SessionStore> = store;
            let mut sess = s.get_or_create("cli", "u", "agent-a").unwrap();
            let secret = "AKIAIOSFODNN7EXAMPLE";
            sess.messages.push(user_msg(&format!("token is {secret}")));
            s.save(&sess).unwrap();
            s.append_to_archive(&sess.id, &user_msg(&format!("archived {secret}")))
                .unwrap();

            let dry = s.scrub_session(&sess.id, true).unwrap();
            assert!(dry.changed());
            // Dry run leaves the secret in place.
            assert!(s.get(&sess.id).unwrap().unwrap().messages[0]
                .content
                .contains(secret));

            let stats = s.scrub_session(&sess.id, false).unwrap();
            assert!(stats.messages_redacted >= 1);
            assert!(stats.archive_messages_redacted >= 1);
            assert!(!s.get(&sess.id).unwrap().unwrap().messages[0]
                .content
                .contains(secret));
            let page = s.read_archive_page(&sess.id, None, 10).unwrap();
            assert!(page.messages.iter().all(|m| !m.content.contains(secret)));
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn tool_calls_and_context_usage() {
        with_store(|store| async move {
            let s: Arc<dyn SessionStore> = store;
            let mut sess = s.get_or_create("cli", "u", "agent-a").unwrap();
            let mut tool = user_msg("");
            tool.role = MessageRole::Tool;
            tool.tool_data = Some(serde_json::json!({
                "name": "Read", "input": {"path": "x"}, "output": "ok",
                "success": true, "duration_ms": 12
            }));
            sess.messages.push(tool);
            s.save(&sess).unwrap();

            let calls = s.get_session_tool_calls(&sess.id).unwrap();
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0].tool_name, "Read");

            let usage = s.get_context_usage(&sess.id).unwrap();
            assert_eq!(usage.message_count, 1);
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn cache_stats_are_zero() {
        with_store(|store| async move {
            let s: Arc<dyn SessionStore> = store;
            let stats = s.cache_stats();
            assert_eq!(stats.sessions, 0);
            assert_eq!(stats.messages, 0);
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn concurrent_get_or_create_yields_one_active() {
        with_store(|store| async move {
            let s: Arc<dyn SessionStore> = store;
            let s1 = Arc::clone(&s);
            let s2 = Arc::clone(&s);
            let h1 = tokio::task::spawn_blocking(move || {
                s1.get_or_create("slack:race", "u", "agent-a").unwrap().id
            });
            let h2 = tokio::task::spawn_blocking(move || {
                s2.get_or_create("slack:race", "u", "agent-a").unwrap().id
            });
            let (id1, id2) = (h1.await.unwrap(), h2.await.unwrap());
            assert_eq!(id1, id2, "both creators converge on one active session");
            let listed = s.list(Some("slack:race"), 10).unwrap();
            assert_eq!(listed.len(), 1, "exactly one row exists");
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn concurrent_saves_preserve_both_turns() {
        with_store(|store| async move {
            let s: Arc<dyn SessionStore> = store;
            let base = s.get_or_create("cli", "u", "agent-a").unwrap();

            // Two writers each load the same revision, append a distinct turn,
            // and save. The append-preserving merge must keep both.
            let mut w1 = s.get(&base.id).unwrap().unwrap();
            let mut w2 = s.get(&base.id).unwrap().unwrap();
            let m1 = user_msg("from writer one");
            let m2 = user_msg("from writer two");
            let (id1, id2) = (m1.id.clone(), m2.id.clone());
            w1.messages.push(m1);
            w2.messages.push(m2);

            s.save(&w1).unwrap();
            // w2 still holds the pre-w1 revision → CAS miss → append-merge.
            s.save(&w2).unwrap();

            let got = s.get(&base.id).unwrap().unwrap();
            let ids: Vec<&str> = got.messages.iter().map(|m| m.id.as_str()).collect();
            assert!(ids.contains(&id1.as_str()), "writer one's turn survived");
            assert!(ids.contains(&id2.as_str()), "writer two's turn survived");
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn nul_in_content_survives_save_and_archive() {
        with_store(|store| async move {
            let s: Arc<dyn SessionStore> = store;
            let mut sess = s.get_or_create("cli", "u", "agent-a").unwrap();
            sess.messages.push(user_msg("tool spat a \0 nul"));
            s.save(&sess).unwrap();
            s.append_to_archive(&sess.id, &sess.messages[0]).unwrap();

            let got = s.get(&sess.id).unwrap().unwrap();
            assert_eq!(got.messages[0].content, "tool spat a  nul");

            // Replaying the same archive append (a CAS-miss retry) is a no-op.
            s.append_to_archive(&sess.id, &sess.messages[0]).unwrap();
            let page = s.read_archive_page(&sess.id, None, 10).unwrap();
            assert_eq!(page.messages.len(), 1, "double append inserted once");
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn turn_claim_is_exclusive_reentrant_and_stealable() {
        with_embedded_pg_pool(|pool| async move {
            PostgresSessionStore::with_pool(pool.clone(), "agent-a")
                .await
                .expect("run migrations");
            // Distinct owner identities model two hub processes serving the
            // same agent on the shared pool.
            let mine = PostgresSessionStore::with_shared_pool_as(pool.clone(), "agent-a", "hub-1");
            let theirs = PostgresSessionStore::with_shared_pool_as(pool, "agent-a", "hub-2");

            assert!(
                mine.try_claim_turn("s1", "t1", 60).unwrap(),
                "first claim wins"
            );
            assert!(
                !theirs.try_claim_turn("s1", "t2", 60).unwrap(),
                "another instance is refused while the claim is live"
            );
            assert!(
                mine.try_claim_turn("s1", "t1", 60).unwrap(),
                "the holder renews with the same claim id"
            );
            assert!(
                mine.try_claim_turn("s1", "t3", 60).unwrap(),
                "the holding instance supersedes its own claim for a new turn"
            );

            // The superseded turn's release must not drop the live claim.
            mine.release_turn_claim("s1", "t1").unwrap();
            assert!(
                !theirs.try_claim_turn("s1", "t4", 60).unwrap(),
                "stale release left the successor's claim intact"
            );

            mine.release_turn_claim("s1", "t3").unwrap();
            assert!(
                theirs.try_claim_turn("s1", "t5", 0).unwrap(),
                "released claim is free for another instance"
            );
            assert!(
                mine.try_claim_turn("s1", "t6", 60).unwrap(),
                "an expired claim is stolen"
            );

            assert!(
                theirs.try_claim_turn("s2", "u1", 60).unwrap(),
                "claims are per-session"
            );
        })
        .await;
    }

    /// A thread's summary is claimed by one replica of two at once, again by
    /// its taker alone, settled only by it, claimed by neither while it
    /// waits to be tried again and by one once it has waited, kept by every
    /// save of the session however stale, sealing included, and claimed by
    /// the other once its taker dies.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_store_owned_key_has_one_claimer_across_replicas_and_survives_saves() {
        use crate::session::THREAD_SUMMARY_KEY as KEY;
        with_embedded_pg_pool(|pool| async move {
            PostgresSessionStore::with_pool(pool.clone(), "agent-a")
                .await
                .expect("run migrations");
            let one = PostgresSessionStore::with_shared_pool_as(pool.clone(), "agent-a", "hub-1");
            let two = PostgresSessionStore::with_shared_pool_as(pool.clone(), "agent-a", "hub-2");
            one.heartbeat_instance().unwrap();
            two.heartbeat_instance().unwrap();
            let mut stale = one.get_or_create("desk:thread:p", "u1", "agent-a").unwrap();
            one.save_refreshing(&mut stale).unwrap();

            let (a, b) = tokio::join!(
                tokio::task::spawn_blocking({
                    let one = Arc::clone(&one);
                    let id = stale.id.clone();
                    move || one.claim_store_owned(&id, KEY).unwrap().is_some()
                }),
                tokio::task::spawn_blocking({
                    let two = Arc::clone(&two);
                    let id = stale.id.clone();
                    move || two.claim_store_owned(&id, KEY).unwrap().is_some()
                }),
            );
            let (a, b) = (a.unwrap(), b.unwrap());
            assert!(a ^ b, "exactly one replica claims it: {a} {b}");
            let (taker, other, taker_id) = if a {
                (&one, &two, "hub-1")
            } else {
                (&two, &one, "hub-2")
            };
            assert!(
                taker.claim_store_owned(&stale.id, KEY).unwrap().is_some(),
                "its own claim, retaken"
            );
            assert!(
                other.claim_store_owned(&stale.id, KEY).unwrap().is_none(),
                "a live taker keeps it"
            );
            assert!(
                !other.settle_store_owned(&stale.id, KEY, None).unwrap(),
                "not its claim"
            );
            let after = |minutes: i64| {
                (chrono::Utc::now() + chrono::Duration::minutes(minutes)).to_rfc3339()
            };
            assert!(taker
                .settle_store_owned(
                    &stale.id,
                    KEY,
                    Some(serde_json::json!({ "retry_after": after(5), "tries": 1 }))
                )
                .unwrap());
            for store in [&one, &two] {
                assert!(
                    store.claim_store_owned(&stale.id, KEY).unwrap().is_none(),
                    "waiting"
                );
            }
            one.merge_metadata(
                &stale.id,
                serde_json::Map::from_iter([(
                    KEY.to_string(),
                    serde_json::json!({ "retry_after": after(-1), "tries": 1 }),
                )]),
                &[],
            )
            .unwrap();
            assert!(
                taker.claim_store_owned(&stale.id, KEY).unwrap().is_some(),
                "waited"
            );
            assert!(other.claim_store_owned(&stale.id, KEY).unwrap().is_none());
            let claimed = &one.get(&stale.id).unwrap().unwrap().metadata[KEY];
            assert_eq!(
                (claimed["tries"].clone(), claimed["taker"].clone()),
                (serde_json::json!(1), serde_json::json!(taker_id)),
                "a claim keeps its tries"
            );

            let mut later = taker.get(&stale.id).unwrap().unwrap();
            stale.add_user_message("said meanwhile", None);
            stale.metadata = serde_json::json!({ "desk_thread_summary": { "taker": "someone" } });
            one.save(&stale).unwrap();
            assert_eq!(
                one.get(&stale.id).unwrap().unwrap().metadata[KEY]["taker"],
                taker_id,
                "a stale save keeps the claim"
            );
            let written = serde_json::json!({ "text": "A few words" });
            assert!(taker
                .settle_store_owned(&stale.id, KEY, Some(written.clone()))
                .unwrap());
            assert!(
                other.claim_store_owned(&stale.id, KEY).unwrap().is_none(),
                "settled"
            );

            later.metadata = serde_json::json!({ "kept": true });
            later.add_user_message("and a save read before both", None);
            taker.save(&later).unwrap();
            let mut fresh = taker.get(&stale.id).unwrap().unwrap();
            fresh.metadata = serde_json::json!({ "kept": true });
            fresh.add_user_message("and an uncontended save", None);
            taker.save(&fresh).unwrap();
            let saved = one.get(&stale.id).unwrap().unwrap();
            assert_eq!(saved.metadata[KEY], written, "every save keeps it");

            let mut sealed = saved.clone();
            sealed.metadata = serde_json::json!({});
            let mut successor = sealed.successor();
            successor.metadata = serde_json::json!({ "desk_thread_summary": { "text": "copied" } });
            sealed.seal();
            one.seal_and_insert_successor(&sealed, &successor).unwrap();
            assert_eq!(
                one.get(&sealed.id).unwrap().unwrap().metadata[KEY],
                written,
                "sealing keeps it"
            );
            assert!(one
                .get(&successor.id)
                .unwrap()
                .unwrap()
                .metadata
                .get(KEY)
                .is_none());

            assert!(taker
                .claim_store_owned(&successor.id, KEY)
                .unwrap()
                .is_some());
            assert!(
                other
                    .claim_store_owned(&successor.id, KEY)
                    .unwrap()
                    .is_none(),
                "a live taker keeps it"
            );
            pool.get()
                .await
                .unwrap()
                .execute(
                    "UPDATE instance_heartbeats
                     SET last_seen = now() - make_interval(secs => $1::double precision)
                     WHERE instance_id = $2",
                    &[&((HEARTBEAT_STALE_SECS + 5) as f64), &taker_id],
                )
                .await
                .unwrap();
            assert!(
                other
                    .claim_store_owned(&successor.id, KEY)
                    .unwrap()
                    .is_some(),
                "a dead taker gives it up"
            );
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_due_pass_has_one_taker_across_replicas_until_it_dies() {
        with_embedded_pg_pool(|pool| async move {
            PostgresSessionStore::with_pool(pool.clone(), "agent-a")
                .await
                .expect("run migrations");
            let one = PostgresSessionStore::with_shared_pool_as(pool.clone(), "agent-a", "hub-1");
            let two = PostgresSessionStore::with_shared_pool_as(pool.clone(), "agent-a", "hub-2");
            let session = one.get_or_create("desk", "u1", "agent-a").unwrap();
            let carrying = |due: bool| {
                serde_json::Map::from_iter([(
                    CARRYING_KEY.to_string(),
                    serde_json::json!({ "since": "2026-12-19T00:00:00Z", "passes": 2, "due": due }),
                )])
            };
            one.merge_metadata(&session.id, carrying(false), &[])
                .unwrap();
            assert!(!one.take_pass(&session.id, 2).unwrap(), "nothing is due");

            one.merge_metadata(&session.id, carrying(true), &[])
                .unwrap();
            one.heartbeat_instance().unwrap();
            two.heartbeat_instance().unwrap();
            assert!(
                !two.take_pass(&session.id, 1).unwrap(),
                "a pass already run"
            );
            let (a, b) = tokio::join!(
                tokio::task::spawn_blocking({
                    let one = Arc::clone(&one);
                    let id = session.id.clone();
                    move || one.take_pass(&id, 2).unwrap()
                }),
                tokio::task::spawn_blocking({
                    let two = Arc::clone(&two);
                    let id = session.id.clone();
                    move || two.take_pass(&id, 2).unwrap()
                }),
            );
            let (a, b) = (a.unwrap(), b.unwrap());
            assert!(a ^ b, "exactly one replica takes it: {a} {b}");
            let (taker, other) = if a { (&one, &two) } else { (&two, &one) };
            assert!(!taker.take_pass(&session.id, 2).unwrap(), "nor twice");
            assert!(
                !other.take_pass(&session.id, 2).unwrap(),
                "a live taker keeps it"
            );

            let taker_id = if a { "hub-1" } else { "hub-2" };
            pool.get()
                .await
                .unwrap()
                .execute(
                    "UPDATE instance_heartbeats
                     SET last_seen = now() - make_interval(secs => $1::double precision)
                     WHERE instance_id = $2",
                    &[&((HEARTBEAT_STALE_SECS + 5) as f64), &taker_id],
                )
                .await
                .unwrap();
            assert!(
                other.take_pass(&session.id, 2).unwrap(),
                "a dead taker gives it up"
            );
            let kept = other.get(&session.id).unwrap().unwrap();
            assert_eq!(
                kept.metadata[CARRYING_KEY]["taker"],
                if a { "hub-2" } else { "hub-1" }
            );
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn dead_holders_claims_are_stolen_via_stale_heartbeat() {
        with_embedded_pg_pool(|pool| async move {
            PostgresSessionStore::with_pool(pool.clone(), "agent-a")
                .await
                .expect("run migrations");
            let dead =
                PostgresSessionStore::with_shared_pool_as(pool.clone(), "agent-a", "hub-dead");
            let live =
                PostgresSessionStore::with_shared_pool_as(pool.clone(), "agent-a", "hub-live");

            assert!(dead.try_claim_turn("s1", "t1", 900).unwrap());

            // No heartbeat row for the holder: only TTL frees the claim, so a
            // mixed-fleet older binary can never be insta-stolen.
            assert!(
                !live.try_claim_turn("s1", "t2", 900).unwrap(),
                "absent heartbeat row falls back to TTL"
            );

            // A fresh heartbeat protects the claim.
            dead.heartbeat_instance().unwrap();
            assert!(
                !live.try_claim_turn("s1", "t2", 900).unwrap(),
                "fresh heartbeat keeps the claim"
            );

            // Age the heartbeat past the staleness window: the owner is dead.
            {
                let conn = pool.get().await.unwrap();
                conn.execute(
                    "UPDATE instance_heartbeats
                     SET last_seen = now() - make_interval(secs => $1::double precision)
                     WHERE instance_id = 'hub-dead'",
                    &[&((HEARTBEAT_STALE_SECS + 5) as f64)],
                )
                .await
                .unwrap();
            }
            assert!(
                live.try_claim_turn("s1", "t2", 900).unwrap(),
                "stale heartbeat marks the owner dead and frees its claim"
            );
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn heartbeat_upserts_and_prunes_ancient_rows() {
        with_embedded_pg_pool(|pool| async move {
            PostgresSessionStore::with_pool(pool.clone(), "agent-a")
                .await
                .expect("run migrations");
            let store = PostgresSessionStore::with_shared_pool_as(pool.clone(), "agent-a", "hub-1");

            store.heartbeat_instance().unwrap();
            store.heartbeat_instance().unwrap();

            {
                let conn = pool.get().await.unwrap();
                conn.execute(
                    "INSERT INTO instance_heartbeats (instance_id, last_seen)
                     VALUES ('hub-ancient', now() - interval '2 days')",
                    &[],
                )
                .await
                .unwrap();
            }
            store.heartbeat_instance().unwrap();

            let conn = pool.get().await.unwrap();
            let rows = conn
                .query("SELECT instance_id FROM instance_heartbeats", &[])
                .await
                .unwrap();
            let ids: Vec<String> = rows.iter().map(|r| r.get(0)).collect();
            assert_eq!(
                ids,
                vec!["hub-1".to_string()],
                "ancient row pruned, own row upserted once"
            );
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn turn_claim_holder_reports_owner_and_expiry() {
        with_embedded_pg_pool(|pool| async move {
            PostgresSessionStore::with_pool(pool.clone(), "agent-a")
                .await
                .expect("run migrations");
            let mine = PostgresSessionStore::with_shared_pool_as(pool.clone(), "agent-a", "hub-1");
            let theirs = PostgresSessionStore::with_shared_pool_as(pool, "agent-a", "hub-2");

            assert_eq!(theirs.turn_claim_holder("s1").unwrap(), None);
            assert!(mine.try_claim_turn("s1", "t1", 900).unwrap());

            let (owner, remaining) = theirs.turn_claim_holder("s1").unwrap().expect("held");
            assert_eq!(owner, "hub-1");
            assert!(remaining > 0 && remaining <= 900, "remaining={remaining}");

            mine.release_turn_claim("s1", "t1").unwrap();
            assert_eq!(theirs.turn_claim_holder("s1").unwrap(), None);
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn renew_turn_claim_extends_only_the_live_claim() {
        with_embedded_pg_pool(|pool| async move {
            PostgresSessionStore::with_pool(pool.clone(), "agent-a")
                .await
                .expect("run migrations");
            let mine = PostgresSessionStore::with_shared_pool_as(pool.clone(), "agent-a", "hub-1");
            let theirs = PostgresSessionStore::with_shared_pool_as(pool, "agent-a", "hub-2");

            assert!(mine.try_claim_turn("s1", "t1", 60).unwrap());
            assert!(mine.renew_turn_claim("s1", "t1", 900).unwrap());
            let (_, remaining) = theirs.turn_claim_holder("s1").unwrap().expect("held");
            assert!(remaining > 60, "renewal extended the claim: {remaining}");
            assert!(
                !theirs.renew_turn_claim("s1", "t1", 900).unwrap(),
                "another instance cannot renew a claim it does not own"
            );

            assert!(mine.try_claim_turn("s1", "t2", 900).unwrap());
            assert!(
                !mine.renew_turn_claim("s1", "t1", 900).unwrap(),
                "a superseded claim id no longer renews"
            );
            mine.release_turn_claim("s1", "t1").unwrap();
            assert!(
                theirs.turn_claim_holder("s1").unwrap().is_some(),
                "the successor's claim survives the stale renewal and release"
            );

            mine.release_turn_claim("s1", "t2").unwrap();
            assert!(!mine.renew_turn_claim("s1", "t2", 900).unwrap());
            assert_eq!(
                theirs.turn_claim_holder("s1").unwrap(),
                None,
                "renewing a released claim does not resurrect it"
            );
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn release_owned_turn_claims_releases_only_own() {
        with_embedded_pg_pool(|pool| async move {
            PostgresSessionStore::with_pool(pool.clone(), "agent-a")
                .await
                .expect("run migrations");
            let mine = PostgresSessionStore::with_shared_pool_as(pool.clone(), "agent-a", "hub-1");
            let theirs = PostgresSessionStore::with_shared_pool_as(pool, "agent-b", "hub-2");

            assert!(mine.try_claim_turn("s1", "t1", 900).unwrap());
            assert!(mine.try_claim_turn("s2", "t2", 900).unwrap());
            assert!(theirs.try_claim_turn("s3", "t3", 900).unwrap());

            assert_eq!(mine.release_owned_turn_claims().unwrap(), 2);
            assert_eq!(
                theirs.turn_claim_holder("s3").unwrap().map(|(o, _)| o),
                Some("hub-2".to_string()),
                "another instance's claim survives the bulk release"
            );
            assert_eq!(mine.release_owned_turn_claims().unwrap(), 0, "idempotent");
        })
        .await;
    }

    /// An owner's sessions on one surface are listed by its channel, however
    /// many of theirs on others are newer.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_owners_sessions_on_a_channel_are_listed_past_newer_ones_elsewhere() {
        with_store(|store| async move {
            let s: Arc<dyn SessionStore> = store;
            for channel in [
                "desk",
                "desk:planning",
                "deskmate",
                "slack:T1:C1",
                "slack:T1:C2",
            ] {
                let mut session = s.get_or_create(channel, "u", "agent-a").unwrap();
                session.messages.push(user_msg(channel));
                s.save(&session).unwrap();
            }
            let mut on: Vec<String> = s
                .list_for_owner_on("u", "desk", 10)
                .unwrap()
                .into_iter()
                .map(|session| session.channel)
                .collect();
            on.sort();
            assert_eq!(on, ["desk", "desk:planning"]);
            assert_eq!(s.list_for_owner_on("u", "desk", 1).unwrap().len(), 1);
            assert_eq!(s.list_for_owner("u", 10).unwrap().len(), 5);
        })
        .await;
    }

    /// A person's DM threads with one agent are listed for that agent alone,
    /// though another agent of theirs on the same hub has a thread on a
    /// message of the same id.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_persons_threads_are_listed_only_for_their_own_agent() {
        with_embedded_pg_pool(|pool| async move {
            let scout = PostgresSessionStore::with_pool(pool.clone(), "scout")
                .await
                .expect("run migrations");
            let lead = PostgresSessionStore::with_shared_pool(pool, "lead");
            let thread = |store: &PostgresSessionStore, agent: &str, channel: &str| -> String {
                let mut session = store.get_or_create(channel, "u", agent).unwrap();
                session.messages.push(user_msg(agent));
                store.save(&session).unwrap();
                session.id
            };
            let scouts = thread(&scout, "scout", "desk:thread:p1");
            let mut leads = [
                thread(&lead, "lead", "desk:thread:p1"),
                thread(&lead, "lead", "desk:thread:p2"),
            ];
            leads.sort();
            let listed = |store: &PostgresSessionStore| -> Vec<String> {
                let mut ids: Vec<String> = store
                    .list_for_owner_on("u", "desk:thread", 10)
                    .unwrap()
                    .into_iter()
                    .map(|session| session.id)
                    .collect();
                ids.sort();
                ids
            };
            assert_eq!(listed(&scout), [scouts]);
            assert_eq!(listed(&lead), leads);
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn save_refreshing_keeps_later_saves_uncontended() {
        with_store(|store| async move {
            let s: Arc<dyn SessionStore> = store;
            let mut sess = s.get_or_create("cli", "u", "agent-a").unwrap();
            sess.messages.push(user_msg("turn one"));
            sess.messages.push(user_msg("turn two"));
            s.save_refreshing(&mut sess).unwrap();

            // With the refreshed baseline the next save is uncontended, so a
            // message-reducing rewrite (compaction) lands instead of being
            // append-merged back together.
            sess.messages = vec![user_msg("summary of both turns")];
            s.save(&sess).unwrap();

            let got = s.get(&sess.id).unwrap().unwrap();
            assert_eq!(got.messages.len(), 1, "compaction landed exactly");
            assert_eq!(got.messages[0].content, "summary of both turns");

            // A plain save leaves the baseline stale: the same rewrite now
            // CAS-misses and append-merges instead of replacing.
            let mut stale = sess.clone();
            stale.messages.push(user_msg("post-summary turn"));
            s.save(&stale).unwrap();
            let got = s.get(&sess.id).unwrap().unwrap();
            assert_eq!(
                got.messages.len(),
                2,
                "stale-baseline save append-merged rather than replaced"
            );
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_truncate_or_a_redaction_while_a_save_was_read_stays_in_place() {
        with_store(|store| async move {
            let s: Arc<dyn SessionStore> = store;
            let mut session = s.get_or_create("cli", "u", "agent-a").unwrap();
            let kept = session.add_user_message("keep this", None);
            let secret = concat!("ghp_AB", "CDEFGHIJKLMNOPQRSTUVWXYZabcdefghij1234");
            session.add_user_message(&format!("my token is {secret}"), None);
            let cut = session.add_user_message("retry from here", None);
            s.save_refreshing(&mut session).unwrap();

            s.truncate_from_message(&session.id, &cut).unwrap();
            assert_eq!(
                s.scrub_session(&session.id, false)
                    .unwrap()
                    .messages_redacted,
                1
            );
            let reply = session.add_assistant_message("an answer to what was cut", 2);
            s.save(&session).unwrap();

            let got = s.get(&session.id).unwrap().unwrap();
            let got_ids: Vec<&str> = got.messages.iter().map(|m| m.id.as_str()).collect();
            assert_eq!(got_ids[0], kept);
            assert_eq!(got_ids.len(), 3, "{got_ids:?}");
            assert_eq!(got_ids[2], reply);
            assert!(!serde_json::to_string(&got.messages)
                .unwrap()
                .contains(secret));
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_merged_refreshing_save_keeps_what_it_merged_and_what_was_cut_through_the_next_save()
    {
        with_store(|store| async move {
            let s: Arc<dyn SessionStore> = store;
            let ids = |id: &str| -> Vec<String> {
                s.get(id)
                    .unwrap()
                    .unwrap()
                    .messages
                    .into_iter()
                    .map(|m| m.id)
                    .collect()
            };
            let mut turn = s.get_or_create("cli", "u", "agent-a").unwrap();
            let asked = turn.add_user_message("asked", None);
            let cut = turn.add_user_message("retry from here", None);
            s.save_refreshing(&mut turn).unwrap();

            let mut other = s.get(&turn.id).unwrap().unwrap();
            let notice = other.add_assistant_message("the session closed", 2);
            s.save(&other).unwrap();
            let first = turn.add_assistant_message("first", 2);
            s.save_refreshing(&mut turn).unwrap();
            let second = turn.add_assistant_message("second", 2);
            s.save(&turn).unwrap();
            assert_eq!(
                ids(&turn.id),
                [asked.as_str(), &cut, &notice, &first, &second]
            );

            let mut turn = s.get_or_create("cli", "v", "agent-a").unwrap();
            let kept = turn.add_user_message("keep this", None);
            let cut = turn.add_user_message("retry from here", None);
            s.save_refreshing(&mut turn).unwrap();
            s.truncate_from_message(&turn.id, &cut).unwrap();
            let first = turn.add_assistant_message("first", 2);
            s.save_refreshing(&mut turn).unwrap();
            let second = turn.add_assistant_message("second", 2);
            s.save(&turn).unwrap();
            assert_eq!(ids(&turn.id), [kept.as_str(), &first, &second]);
        })
        .await;
    }

    const SHORT: Duration = Duration::from_millis(200);

    /// A store on a pool of one connection, given up on within [`SHORT`],
    /// its tables made on a pool of its own.
    async fn with_a_busy_store<F, Fut>(test: F)
    where
        F: FnOnce(Arc<dyn SessionStore>, PostgresPool) -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        workforce_postgres::test_support::with_test_database(|config| async move {
            let migrated = PostgresSessionStore::build_pool(&config).expect("build pool");
            run_session_migrations(&migrated).await.expect("migrate");
            let pool = PostgresSessionStore::build_pool(&PostgresConfig {
                pool_size: 1,
                waits: workforce_postgres::PoolWaits {
                    borrow: SHORT,
                    ..workforce_postgres::PoolWaits::default()
                },
                ..config
            })
            .expect("build the busy pool");
            let store = PostgresSessionStore::with_shared_pool(pool.clone(), "agent-a");
            Box::pin(test(store, pool)).await;
        })
        .await;
    }

    /// DW-1302: a turn's end outwaits a pool held busy past its borrow wait,
    /// and so keeps the turn's answer; any other save is given up within it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_turns_end_outwaits_a_busy_pool_where_another_save_gives_up() {
        with_a_busy_store(|s, pool| async move {
            let mut turn = s.get_or_create("cli", "u", "agent-a").unwrap();
            let held = pool.get().await.unwrap();
            turn.add_user_message("asked", None);
            assert!(s.save(&turn).is_err(), "given up within the borrow wait");

            let answered = turn.add_assistant_message("answered", 2);
            let saving = tokio::task::spawn_blocking({
                let s = Arc::clone(&s);
                move || s.save_turn_end(&mut turn, &[]).map(|()| turn)
            });
            tokio::time::sleep(SHORT * 3).await;
            drop(held);
            let turn = saving.await.unwrap().expect("the turn's end landed");
            let stored = s.get(&turn.id).unwrap().unwrap();
            assert!(stored.messages.iter().any(|m| m.id == answered));
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_merged_save_keeps_the_callers_own_keys_beside_what_was_stored() {
        with_store(|store| async move {
            let s: Arc<dyn SessionStore> = store;
            let mut turn = s.get_or_create("cli", "u", "agent-a").unwrap();
            turn.add_user_message("asked", None);
            s.save_refreshing(&mut turn).unwrap();

            let mut other = s.get(&turn.id).unwrap().unwrap();
            other
                .metadata_object_mut()
                .insert("channel_name".into(), serde_json::json!("DM"));
            other
                .metadata_object_mut()
                .insert("cut".into(), serde_json::json!(1));
            s.save(&other).unwrap();
            turn.metadata_object_mut()
                .insert("observed".into(), serde_json::json!(42));
            s.save_refreshing_owning(&mut turn, &["observed", "cut"])
                .unwrap();

            for held in [turn.clone(), s.get(&turn.id).unwrap().unwrap()] {
                assert_eq!(held.metadata.get("observed"), Some(&serde_json::json!(42)));
                assert_eq!(
                    held.metadata.get("channel_name"),
                    Some(&serde_json::json!("DM"))
                );
                assert_eq!(
                    held.metadata.get("cut"),
                    None,
                    "the turn's own, which it lacks"
                );
            }
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_user_row_after_a_time_is_found_across_a_chain() {
        with_store(|store| async move {
            let s: Arc<dyn SessionStore> = store;
            let since = Utc::now() - chrono::Duration::seconds(1);
            let mut older = s.get_or_create("cli", "u", "agent-a").unwrap();
            let mut head = Session::new(&older.channel, &older.owner, &older.agent_id);
            head.set_seq(older.seq().saturating_add(1));
            head.set_prev_session_id(&older.id);
            older.seal();
            s.seal_and_insert_successor(&older, &head).unwrap();

            let early = SessionMessage {
                timestamp: since - chrono::Duration::seconds(1),
                ..user_msg("said early")
            };
            s.append_to_archive(&older.id, &early).unwrap();
            s.append_to_archive(&older.id, &user_msg("said in the older one"))
                .unwrap();
            s.append_to_archive(&head.id, &assistant_msg("said in reply"))
                .unwrap();
            // Another chain's rows are none of this one's.
            let other = s.get_or_create("cli", "v", "agent-a").unwrap();
            s.append_to_archive(&other.id, &user_msg("another chain's"))
                .unwrap();

            let wrote = |head: &str, text: &'static str| {
                let test = RowTest {
                    name: text,
                    is: |e| e.content.starts_with("said"),
                };
                s.has_user_row_since(head, since, test).unwrap()
            };
            assert!(wrote(&head.id, "a"), "in the older session");
            assert!(!wrote(&other.id, "a"), "nothing said there");

            // No archive yet: its live messages are read.
            let mut live = s.get_or_create("cli", "w", "agent-a").unwrap();
            live.add_user_message("said, only live", None);
            s.save(&live).unwrap();
            assert!(wrote(&live.id, "a"));
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stale_save_cannot_unseal_a_rolled_over_session() {
        with_store(|store| async move {
            let s: Arc<dyn SessionStore> = store;
            let mut active = s.get_or_create("cli", "u", "agent-a").unwrap();
            // A second writer holds the session at its pre-rollover revision.
            let mut stale = s.get(&active.id).unwrap().unwrap();

            // Roll over: seal the predecessor and insert a successor atomically.
            let mut successor = Session::new(&active.channel, &active.owner, &active.agent_id);
            successor.set_seq(active.seq().saturating_add(1));
            successor.set_prev_session_id(&active.id);
            active.seal();
            s.seal_and_insert_successor(&active, &successor).unwrap();

            // The stale writer appends a turn and saves against the now-sealed
            // predecessor: it must not error on the partial-unique index and
            // must not resurrect the predecessor as active.
            stale
                .messages
                .push(user_msg("late turn on a sealed session"));
            s.save(&stale).unwrap();

            let live = s.find("cli", "u").unwrap().unwrap();
            assert_eq!(
                live.id, successor.id,
                "successor stays the sole active session"
            );
            assert_eq!(
                s.list(Some("cli"), 10).unwrap().len(),
                2,
                "predecessor stays sealed alongside the successor"
            );
            let pred = s.get(&active.id).unwrap().unwrap();
            assert!(
                pred.messages
                    .iter()
                    .any(|m| m.content == "late turn on a sealed session"),
                "the stale append still landed on the predecessor — no data loss"
            );
        })
        .await;
    }

    /// `messages` in `session`, live and archived, as a turn keeps them.
    fn keep(store: &dyn SessionStore, session: &str, messages: &[SessionMessage]) {
        let mut session = store.get(session).unwrap().unwrap();
        session.messages.extend(messages.iter().cloned());
        store.save(&session).unwrap();
        for message in messages {
            store.append_to_archive(&session.id, message).unwrap();
        }
    }

    /// What `store` says of messages in the archives of a DM started afresh
    /// more often than any list of its sessions goes back.
    fn archives_say_what_was_asked(store: &dyn SessionStore) {
        use crate::channels::desk::{DeliveryKind, DeskMark};
        let said = |id: &str| SessionMessage::user("Do it.", Some(id), None, None);
        let reply = |desk: Option<DeskMark>| SessionMessage {
            role: MessageRole::Assistant,
            desk,
            ..SessionMessage::user("Done.", None, None, None)
        };
        let to = |id: &str| {
            reply(Some(DeskMark {
                in_reply_to: Some(id.parse().unwrap()),
                ..DeskMark::default()
            }))
        };
        let delivered = |kind| {
            reply(Some(DeskMark {
                delivery: Some(kind),
                ..DeskMark::default()
            }))
        };
        let ids: Vec<String> = (0..9).map(|_| Uuid::new_v4().to_string()).collect();
        let phones = format!("phone:{}", ids[6]);
        let asks =
            |channel: &str, id: &str| store.archive_asks("agent-a", "u", channel, id).unwrap();

        let first = store.get_or_create("desk", "u", "agent-a").unwrap().id;
        keep(store, &first, &[said(&ids[0]), reply(None)]);
        for _ in 0..205 {
            store.start_fresh("desk", "u", "agent-a").unwrap();
        }
        let dm = store.start_fresh("desk", "u", "agent-a").unwrap().id;
        let failed = reply(Some(DeskMark {
            in_reply_to: Some(ids[3].parse().unwrap()),
            failed: true,
            ..DeskMark::default()
        }));
        let mut shown = said(&ids[4]);
        shown.desk = Some(DeskMark {
            noticed: true,
            ..DeskMark::default()
        });
        let note = reply(Some(DeskMark {
            note: true,
            ..DeskMark::default()
        }));
        let messages = [
            said(&ids[1]),
            said(&ids[2]),
            to(&ids[2]),
            said(&ids[3]),
            failed,
            shown,
            note,
            said(&phones),
            reply(None),
            said(&ids[7]),
            delivered(DeliveryKind::QuickReply),
            said(&ids[8]),
            delivered(DeliveryKind::Resumed),
        ];
        keep(store, &dm, &messages);

        assert_eq!(asks("desk", &ids[0]), Some(true), "in the oldest");
        assert_eq!(asks("desk", &ids[1]), Some(false), "the reply is another's");
        assert_eq!(asks("desk", &ids[2]), Some(true));
        assert_eq!(asks("desk", &ids[3]), Some(false), "a failure is no answer");
        assert_eq!(asks("desk", &ids[4]), None, "only shown");
        assert_eq!(asks("desk", &ids[5]), None, "never sent");
        assert_eq!(asks("desk", &phones), Some(true), "a phone's");
        assert_eq!(asks("desk", &ids[6]), None, "under its mark alone");
        assert_eq!(asks("desk", &ids[7]), Some(false), "a quick reply is none");
        assert_eq!(asks("desk", &ids[8]), Some(true), "a resumed turn's");
        assert_eq!(asks("desk:thread", &ids[0]), None, "another channel");
        let others = store.archive_asks("agent-b", "u", "desk", &ids[0]);
        assert_eq!(others.unwrap(), None, "another agent");
        let others = store.archive_asks("agent-a", "v", "desk", &ids[0]);
        assert_eq!(others.unwrap(), None, "another person");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn every_store_says_alike_what_its_archives_ask() {
        with_store(|store| async move {
            archives_say_what_was_asked(store.as_ref());
        })
        .await;
        archives_say_what_was_asked(&crate::session::InMemorySessionStore::new());
        let dir = tempfile::tempdir().unwrap();
        let files = crate::session::JsonlSessionStore::new(dir.path()).unwrap();
        archives_say_what_was_asked(&files);
        let (asks, id) = (
            |id: &str| files.archive_asks("agent-a", "v", "desk", id),
            "m1",
        );
        let dm = files.get_or_create("desk", "v", "agent-a").unwrap().id;
        assert_eq!(asks(id).unwrap(), None);
        let archive = dir.path().join(format!("sessions/{dm}.archive.jsonl"));
        std::fs::write(archive, [0xff_u8]).unwrap();
        assert!(asks(id).is_err(), "one that can't be read");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_archive_is_read_whole_with_no_limit() {
        with_store(|store| async move {
            let s: Arc<dyn SessionStore> = store;
            let session = s.get_or_create("cli", "u", "agent-a").unwrap();
            for text in ["one", "two"] {
                s.append_to_archive(&session.id, &user_msg(text)).unwrap();
            }
            let page = s.read_archive_page(&session.id, None, usize::MAX).unwrap();
            assert_eq!((page.messages.len(), page.has_more), (2, false));
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn start_fresh_keeps_one_active_session_under_the_partial_unique_index() {
        with_store(|store| async move {
            let s: Arc<dyn SessionStore> = store;
            let mut first = s.get_or_create("mcp:u", "u", "agent-a").unwrap();
            first.messages.push(user_msg("before the reset"));
            first.set_seq(5);
            s.save(&first).unwrap();

            let second = s.start_fresh("mcp:u", "u", "agent-a").unwrap();
            let third = s.start_fresh("mcp:u", "u", "agent-a").unwrap();
            assert_eq!((second.seq(), third.seq()), (6, 7));
            assert!(second.prev_session_id().is_none());

            let live = s.find("mcp:u", "u").unwrap().unwrap();
            assert_eq!(
                live.id, third.id,
                "the newest successor is the sole active row"
            );
            assert_eq!(live.message_count(), 0);

            let sealed = s.get(&first.id).unwrap().unwrap();
            assert!(sealed.is_sealed());
            assert_eq!(
                sealed.seq(),
                5,
                "sealing through a shell keeps its stored metadata"
            );
            assert_eq!(sealed.messages.len(), 1);
            assert!(s.get(&second.id).unwrap().unwrap().is_sealed());
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn save_from_spawn_blocking_does_not_panic() {
        // The redaction sweep drives store methods inside spawn_blocking; the
        // block_on shim must tolerate a blocking-pool caller.
        with_store(|store| async move {
            let s: Arc<dyn SessionStore> = store;
            let sess = s.get_or_create("cli", "u", "agent-a").unwrap();
            let s2 = Arc::clone(&s);
            let id = sess.id.clone();
            let report = tokio::task::spawn_blocking(move || {
                let mut sess = s2.get(&id).unwrap().unwrap();
                sess.messages
                    .push(user_msg("written from a blocking thread"));
                s2.save(&sess).unwrap();
                s2.scrub_session(&id, false).unwrap();
                s2.get(&id).unwrap().unwrap().messages.len()
            })
            .await
            .expect("spawn_blocking task completes without panic");
            assert_eq!(report, 1);
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn saving_a_shell_does_not_clobber_messages() {
        with_store(|store| async move {
            let s: Arc<dyn SessionStore> = store;
            let mut sess = s.get_or_create("cli", "u", "agent-a").unwrap();
            sess.messages.push(user_msg("real content"));
            s.save(&sess).unwrap();

            // A shell from list() has empty messages + cached_message_count.
            let mut shell = s.list(None, 10).unwrap().into_iter().next().unwrap();
            assert!(shell.messages.is_empty());
            assert!(shell.cached_message_count.is_some());
            shell.label = Some("renamed via shell".into());
            s.save(&shell).unwrap();

            let got = s.get(&sess.id).unwrap().unwrap();
            assert_eq!(got.messages.len(), 1, "shell save preserved the transcript");
            assert_eq!(got.messages[0].content, "real content");
            assert_eq!(got.label.as_deref(), Some("renamed via shell"));
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn migrations_apply_owner_updated_index() {
        with_embedded_pg_pool(|pool| async move {
            // Store construction runs migrations; V002 must land its index.
            let _store = PostgresSessionStore::with_pool(pool.clone(), "agent-a")
                .await
                .expect("migrations apply");
            let conn = pool.get().await.expect("conn");
            let row = conn
                .query_one(
                    "SELECT COUNT(*) FROM pg_indexes
                     WHERE schemaname = 'sessions' AND indexname = 'sessions_owner_updated'",
                    &[],
                )
                .await
                .expect("catalog query");
            assert_eq!(row.get::<_, i64>(0), 1, "V002 owner+updated index exists");
        })
        .await;
    }

    /// V011 is additive: the tenant-first unique indexes stand beside the
    /// ones a hub replica on the previous binary names in its `ON CONFLICT`
    /// clauses, so a rolling deploy never fails a replica with 42P10. Only a
    /// tenanted deployment's own set may retire the old ones. `turn_claims`
    /// is the exception: its upsert names the primary key, which must be
    /// the table's one unique index for DO UPDATE to arbitrate every race.
    #[tokio::test(flavor = "multi_thread")]
    async fn migrations_keep_the_old_unique_targets_beside_the_tenant_ones() {
        with_embedded_pg_pool(|pool| async move {
            run_session_migrations(&pool).await.expect("run migrations");
            let conn = pool.get().await.expect("conn");
            async fn unique_indexes(conn: &Object, table: &str) -> Vec<String> {
                conn.query(
                    "SELECT i.relname FROM pg_index x
                     JOIN pg_class i ON i.oid = x.indexrelid
                     JOIN pg_class t ON t.oid = x.indrelid
                     JOIN pg_namespace n ON n.oid = t.relnamespace
                     WHERE n.nspname = 'sessions' AND t.relname = $1 AND x.indisunique
                     ORDER BY i.relname",
                    &[&table],
                )
                .await
                .expect("catalog query")
                .iter()
                .map(|r| r.get(0))
                .collect()
            }
            assert_eq!(
                unique_indexes(&conn, "sessions").await,
                [
                    "sessions_active_uniq",
                    "sessions_pkey",
                    "sessions_tenant_active_uniq"
                ]
            );
            assert_eq!(
                unique_indexes(&conn, "session_archive").await,
                [
                    "session_archive_message_uniq",
                    "session_archive_pkey",
                    "session_archive_tenant_message_uniq"
                ]
            );
            assert_eq!(
                unique_indexes(&conn, "turn_claims").await,
                ["turn_claims_pkey"],
                "the upsert's one arbiter"
            );
        })
        .await;
    }

    /// The archive's index answers the same as the default scan, and a
    /// session with no archive yet is read from its live transcript; another
    /// agent's store finds nothing in this one's sessions.
    #[tokio::test(flavor = "multi_thread")]
    async fn search_archive_searches_a_chain_newest_first() {
        for archive in [true, false] {
            with_embedded_pg_pool(|pool| async move {
                let store = PostgresSessionStore::with_pool(pool.clone(), "scout")
                    .await
                    .unwrap();
                let chain = crate::session::assert_search_archive_contract(store.as_ref(), archive);
                let other = PostgresSessionStore::with_shared_pool(pool, "other");
                assert!(other
                    .search_archive(&chain, "deploy", 10, None)
                    .unwrap()
                    .is_empty());
            })
            .await;
        }
    }

    #[test]
    fn a_prefix_tsquery_is_words_alone() {
        assert_eq!(prefix_tsquery("Deploy DW-546"), "deploy:* & dw:* & 546:*");
        assert_eq!(prefix_tsquery("a:b & !c' | (d)"), "a:* & b:* & c:* & d:*");
        assert_eq!(prefix_tsquery(" &|!():* "), "");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn scoped_by_agent_id() {
        with_embedded_pg_pool(|pool| async move {
            let a = PostgresSessionStore::with_pool(pool.clone(), "agent-a")
                .await
                .unwrap();
            let b = PostgresSessionStore::with_shared_pool(pool, "agent-b");
            let sa: Arc<dyn SessionStore> = a;
            let sb: Arc<dyn SessionStore> = b;
            let created = sa.get_or_create("cli", "u", "agent-a").unwrap();
            // agent-b cannot see agent-a's session by id or in listings.
            assert!(sb.get(&created.id).unwrap().is_none());
            assert!(sb.list(None, 10).unwrap().is_empty());
            assert!(sa.get(&created.id).unwrap().is_some());
        })
        .await;
    }

    /// Two tenants sharing one conversation key is what a tenanted
    /// deployment holds once its own set (the edge's V002) has retired the
    /// single-tenant unique targets V011 keeps for the hub's rolling
    /// deploy. The shared set alone cannot allow it, so the test retires
    /// them the way that set does before asking the store to.
    #[tokio::test(flavor = "multi_thread")]
    async fn tenants_sharing_an_agent_channel_and_owner_each_get_their_own_session() {
        with_embedded_pg_pool(|pool| async move {
            PostgresSessionStore::with_pool(pool.clone(), "agent-a")
                .await
                .expect("run migrations");
            pool.get()
                .await
                .expect("conn")
                .batch_execute(
                    "DROP INDEX sessions_active_uniq;
                     DROP INDEX session_archive_message_uniq;
                     ALTER TABLE turn_claims
                         DROP CONSTRAINT turn_claims_pkey,
                         ADD CONSTRAINT turn_claims_pkey
                             PRIMARY KEY (tenant_id, agent_id, session_id)",
                )
                .await
                .expect("retire the single-tenant targets as a tenanted set does");
            let a: Arc<dyn SessionStore> =
                PostgresSessionStore::with_shared_pool_in_tenant(pool.clone(), "a", "agent-a");
            let b: Arc<dyn SessionStore> =
                PostgresSessionStore::with_shared_pool_in_tenant(pool, "b", "agent-a");

            let in_a = a.get_or_create("slack:C1", "u1", "agent-a").unwrap();
            let in_b = b.get_or_create("slack:C1", "u1", "agent-a").unwrap();
            assert_ne!(
                in_a.id, in_b.id,
                "the active-session invariant is per tenant"
            );

            assert_eq!(a.find("slack:C1", "u1").unwrap().unwrap().id, in_a.id);
            assert_eq!(b.find("slack:C1", "u1").unwrap().unwrap().id, in_b.id);
            assert!(a.get(&in_b.id).unwrap().is_none());
            assert!(b.get(&in_a.id).unwrap().is_none());

            let listed: Vec<String> = a
                .list(None, 10)
                .unwrap()
                .into_iter()
                .map(|s| s.id)
                .collect();
            assert_eq!(listed, vec![in_a.id.clone()]);
            let listed: Vec<String> = b
                .list(None, 10)
                .unwrap()
                .into_iter()
                .map(|s| s.id)
                .collect();
            assert_eq!(listed, vec![in_b.id.clone()]);

            a.append_to_archive(&in_a.id, &user_msg("only tenant a knows"))
                .unwrap();
            assert_eq!(a.search_sessions("knows", 10).unwrap().len(), 1);
            assert!(b.search_sessions("knows", 10).unwrap().is_empty());
            assert!(b
                .read_archive_page(&in_a.id, None, 10)
                .unwrap()
                .messages
                .is_empty());

            assert!(a.try_claim_turn(&in_a.id, "t1", 60).unwrap());
            assert!(
                b.try_claim_turn(&in_a.id, "t2", 60).unwrap(),
                "claims on the same session id do not collide across tenants"
            );
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_unscoped_store_lives_in_the_default_tenant() {
        with_embedded_pg_pool(|pool| async move {
            let store = PostgresSessionStore::with_pool(pool.clone(), "agent-a")
                .await
                .expect("run migrations");
            let sess = store.get_or_create("cli", "u", "agent-a").unwrap();
            store
                .append_to_archive(&sess.id, &user_msg("hello"))
                .unwrap();
            assert!(store.try_claim_turn(&sess.id, "t1", 60).unwrap());
            store
                .journal_append(
                    &sess.id,
                    &JournalEntry {
                        call: "c1".into(),
                        at: Utc::now(),
                        step: crate::session::JournalStep::Pending {
                            tool: "t".into(),
                            input: serde_json::json!({}),
                            plan: serde_json::json!({}),
                            actor: None,
                        },
                    },
                )
                .unwrap();

            let conn = pool.get().await.unwrap();
            for table in ["sessions", "session_archive", "turn_claims", "turn_journal"] {
                let tenants = conn
                    .query(&format!("SELECT DISTINCT tenant_id FROM {table}"), &[])
                    .await
                    .unwrap();
                let tenants: Vec<String> = tenants.iter().map(|r| r.get(0)).collect();
                assert_eq!(tenants, vec!["default".to_string()], "{table}");
            }

            assert_eq!(store.get(&sess.id).unwrap().unwrap().id, sess.id);
            assert_eq!(
                store
                    .read_archive_page(&sess.id, None, 10)
                    .unwrap()
                    .messages
                    .len(),
                1
            );
            assert!(store.turn_claim_holder(&sess.id).unwrap().is_some());
            assert_eq!(store.journal(&sess.id).unwrap().len(), 1);
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_tenant_setting_is_visible_inside_a_scoped_method_and_gone_after_it() {
        // The smallest pool the migration runner can run on (its lock
        // connection plus the apply connection), so that borrowing every
        // connection afterwards is cheap and is certain to include the one
        // the scoped method ran on — the one a leaked setting would ride.
        const POOL_SIZE: usize = 2;
        with_test_pool(
            |cfg| {
                let mut cfg = cfg.clone();
                cfg.pool_size = POOL_SIZE;
                PostgresSessionStore::build_pool(&cfg)
            },
            |pool| async move {
                run_session_migrations(&pool).await.expect("run migrations");
                let scoped = PostgresSessionStore::with_shared_pool_in_tenant(
                    pool.clone(),
                    "acme",
                    "agent-a",
                );
                let unscoped = PostgresSessionStore::with_shared_pool(pool.clone(), "agent-a");

                assert_eq!(
                    scoped.tenant_setting_as_seen_by_a_query().await.unwrap(),
                    Some("acme".to_string())
                );

                let mut held = Vec::with_capacity(POOL_SIZE);
                for _ in 0..POOL_SIZE {
                    held.push(pool.get().await.unwrap());
                }
                for conn in &held {
                    // Once a session has seen the placeholder Postgres keeps
                    // it defined and reports its reset value, the empty
                    // string, rather than NULL; either way no tenant remains.
                    let after: Option<String> = conn
                        .query_one("SELECT current_setting('app.tenant_id', true)", &[])
                        .await
                        .unwrap()
                        .get(0);
                    assert_eq!(
                        after.unwrap_or_default(),
                        "",
                        "the setting ended with the transaction"
                    );
                }
                drop(held);

                assert_eq!(
                    unscoped.tenant_setting_as_seen_by_a_query().await.unwrap(),
                    None,
                    "an unscoped store publishes nothing"
                );
            },
        )
        .await;
    }

    fn assistant_msg(content: &str) -> SessionMessage {
        SessionMessage {
            role: MessageRole::Assistant,
            ..user_msg(content)
        }
    }

    #[test]
    fn discarded_metadata_keys_names_additions_changes_and_removals() {
        let incoming = serde_json::json!({
            "kept": 1, "changed": "new", "added": true,
            "desk_thread_summary": { "taker": "a-copy" },
        });
        let stored = serde_json::json!({
            "kept": 1, "changed": "old", "removed": true,
            "desk_thread_summary": { "text": "A few words" },
        });
        assert_eq!(
            discarded_metadata_keys(&incoming, &stored),
            vec!["added", "changed", "removed"]
        );
        assert!(discarded_metadata_keys(&incoming, &incoming).is_empty());
        assert!(
            discarded_metadata_keys(
                &serde_json::json!({}),
                &serde_json::json!({ "desk_thread_summary": { "text": "A few words" } })
            )
            .is_empty(),
            "the store's own keys are no save's to lose"
        );
        assert!(
            discarded_metadata_keys(&serde_json::Value::Null, &serde_json::Value::Null).is_empty()
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_postgres_turn_journal_keeps_its_contract_per_agent() {
        with_embedded_pg_pool(|pool| async move {
            let store = PostgresSessionStore::with_pool(pool.clone(), "agent-a")
                .await
                .expect("run migrations");
            let other = PostgresSessionStore::with_shared_pool_as(pool, "agent-b", "hub-1");
            let sess = store.get_or_create("slack:t:c:1", "u", "agent-a").unwrap();
            crate::session::assert_turn_journal_contract(store.as_ref(), &sess.id);

            store
                .journal_append(
                    &sess.id,
                    &JournalEntry {
                        call: "c1".into(),
                        at: Utc::now(),
                        step: crate::session::JournalStep::Pending {
                            tool: "t".into(),
                            input: serde_json::json!({}),
                            plan: serde_json::json!({}),
                            actor: None,
                        },
                    },
                )
                .unwrap();
            assert!(
                other.journal(&sess.id).unwrap().is_empty(),
                "journals are per agent"
            );
            store
                .pool
                .get()
                .await
                .unwrap()
                .execute(
                    "INSERT INTO turn_journal (agent_id, session_id, call_id, entry_key, entry)
                     VALUES ('agent-a', $1, 'c0', 'later', '{\"kind\": \"from_a_later_hub\"}')",
                    &[&sess.id],
                )
                .await
                .unwrap();
            assert_eq!(
                store.journal(&sess.id).unwrap().len(),
                1,
                "an entry this hub cannot read costs only itself"
            );
            store.delete(&sess.id).unwrap();
            assert!(store.journal(&sess.id).unwrap().is_empty());
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_finished_turn_is_never_resumable_even_when_its_save_lost_cas() {
        with_embedded_pg_pool(|pool| async move {
            PostgresSessionStore::with_pool(pool.clone(), "agent-a")
                .await
                .expect("run migrations");
            let mine = PostgresSessionStore::with_shared_pool_as(pool.clone(), "agent-a", "hub-1");
            let successor = PostgresSessionStore::with_shared_pool_as(pool, "agent-a", "hub-2");

            let mut sess = mine.get_or_create("slack:t:c:1", "u", "agent-a").unwrap();
            sess.messages.push(user_msg("what plugs do I need?"));
            mine.save_refreshing(&mut sess).unwrap();
            let message_id = sess.messages[0].id.clone();
            let token = mine
                .begin_turn(&sess.id, Some(&message_id), &TurnPrincipal::default())
                .unwrap();

            // The incident: another writer touches the row mid-turn, so the
            // turn's own post-run save is stale-baselined and its metadata is
            // discarded by the append-preserving merge.
            let mut concurrent = mine.get(&sess.id).unwrap().unwrap();
            concurrent.metadata = serde_json::json!({"channel_name": "DM with Kings"});
            mine.save(&concurrent).unwrap();

            sess.messages.push(assistant_msg("here are the plugs"));
            mine.save(&sess).unwrap();
            mine.end_turn(&sess.id, &token).unwrap();

            let got = mine.get(&sess.id).unwrap().unwrap();
            assert_eq!(
                got.metadata.get("channel_name").and_then(|v| v.as_str()),
                Some("DM with Kings"),
                "control: the turn's save really did lose CAS, so anything it carried in metadata was discarded"
            );
            assert_eq!(got.messages.len(), 2, "the answer still landed");
            assert!(
                successor.interrupted_turns().unwrap().is_empty(),
                "the turn finished; a successor must not re-run it"
            );
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_turn_record_is_outside_the_concurrency_baseline() {
        with_store(|store| async move {
            let s: Arc<dyn SessionStore> = store;
            let mut sess = s.get_or_create("slack:t:c:1", "u", "agent-a").unwrap();
            sess.messages.push(user_msg("first"));
            sess.messages.push(user_msg("second"));
            s.save_refreshing(&mut sess).unwrap();

            let message_id = sess.messages[0].id.clone();
            s.begin_turn(&sess.id, Some(&message_id), &TurnPrincipal::default())
                .unwrap();

            // Opening the record must not invalidate the turn's baseline: a
            // message-reducing rewrite still lands exactly, and the turn's own
            // metadata still applies.
            sess.messages = vec![user_msg("summary of both")];
            sess.metadata = serde_json::json!({"injected_lessons": ["l1"]});
            s.save(&sess).unwrap();

            let got = s.get(&sess.id).unwrap().unwrap();
            assert_eq!(got.messages.len(), 1, "the save was uncontended");
            assert!(got.metadata.get("injected_lessons").is_some());
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn turn_owned_metadata_survives_a_save_that_lost_cas() {
        with_store(|store| async move {
            let s: Arc<dyn SessionStore> = store;
            let mut sess = s.get_or_create("slack:t:c:1", "u", "agent-a").unwrap();
            sess.messages.push(user_msg("q"));
            s.save_refreshing(&mut sess).unwrap();

            // Someone else touches the row, so the turn's own save is about to
            // lose CAS and drop the metadata it carries.
            let mut concurrent = s.get(&sess.id).unwrap().unwrap();
            concurrent.metadata = serde_json::json!({"channel_name": "DM"});
            s.save(&concurrent).unwrap();

            sess.metadata = serde_json::json!({
                "observed_input_tokens": 4242,
                "round_cap_continuation": {"rounds": 12},
            });
            s.save(&sess).unwrap();
            assert!(
                s.get(&sess.id)
                    .unwrap()
                    .unwrap()
                    .metadata
                    .get("observed_input_tokens")
                    .is_none(),
                "control: the save really did lose its metadata"
            );

            // The narrow write is what makes the turn's own keys durable.
            let mut patch = serde_json::Map::new();
            patch.insert("observed_input_tokens".into(), serde_json::json!(4242));
            s.merge_metadata(&sess.id, patch, &["round_cap_continuation"])
                .unwrap();

            let got = s.get(&sess.id).unwrap().unwrap();
            assert_eq!(
                got.metadata.get("observed_input_tokens"),
                Some(&serde_json::json!(4242))
            );
            assert!(
                got.metadata.get("round_cap_continuation").is_none(),
                "a key absent from the finished turn is removed, not left stale"
            );
            assert_eq!(
                got.metadata.get("channel_name"),
                Some(&serde_json::json!("DM")),
                "keys the turn does not own are untouched"
            );
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn merging_metadata_leaves_a_live_turns_baseline_alone() {
        with_store(|store| async move {
            let s: Arc<dyn SessionStore> = store;
            let mut sess = s.get_or_create("slack:t:c:1", "u", "agent-a").unwrap();
            sess.messages.push(user_msg("one"));
            sess.messages.push(user_msg("two"));
            s.save_refreshing(&mut sess).unwrap();

            let mut patch = serde_json::Map::new();
            patch.insert("observed_input_tokens".into(), serde_json::json!(7));
            s.merge_metadata(&sess.id, patch, &[]).unwrap();

            // No revision bump, so a turn holding the pre-merge baseline still
            // applies exactly — the merge cannot cause the loss it prevents.
            sess.messages = vec![user_msg("compacted")];
            s.save(&sess).unwrap();
            assert_eq!(s.get(&sess.id).unwrap().unwrap().messages.len(), 1);
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_stale_token_never_clears_the_record_that_replaced_it() {
        with_embedded_pg_pool(|pool| async move {
            PostgresSessionStore::with_pool(pool.clone(), "agent-a")
                .await
                .expect("run migrations");
            let mine = PostgresSessionStore::with_shared_pool_as(pool.clone(), "agent-a", "hub-1");
            let successor = PostgresSessionStore::with_shared_pool_as(pool, "agent-a", "hub-2");

            let sess = mine.get_or_create("slack:t:c:1", "u", "agent-a").unwrap();
            let first = mine
                .begin_turn(&sess.id, Some("msg-a"), &TurnPrincipal::default())
                .unwrap();
            let second = mine
                .begin_turn(&sess.id, Some("msg-b"), &TurnPrincipal::default())
                .unwrap();
            assert_ne!(first, second);

            // The superseded turn's teardown lands after its successor opened
            // a record: it must clear nothing.
            mine.end_turn(&sess.id, &first).unwrap();
            let interrupted = successor.interrupted_turns().unwrap();
            assert_eq!(interrupted.len(), 1);
            assert_eq!(interrupted[0].message_id.as_deref(), Some("msg-b"));
            assert_eq!(interrupted[0].token, second);

            mine.end_turn(&sess.id, &second).unwrap();
            assert!(successor.interrupted_turns().unwrap().is_empty());
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn pg_end_turn_clears_turn_principal() {
        with_embedded_pg_pool(|pool| async move {
            let mine = PostgresSessionStore::with_pool(pool.clone(), "agent-a")
                .await
                .expect("run migrations");
            let successor =
                PostgresSessionStore::with_shared_pool_as(pool.clone(), "agent-a", "hub-2");
            let sess = mine.get_or_create("slack:t:c:1", "u", "agent-a").unwrap();
            let principal = TurnPrincipal {
                run_as: Some("6f1c1c3e-2a51-4a8e-9a57-0d6b1c9f2b11".into()),
                bill_to: Some("system:reports".into()),
            };

            let token = mine
                .begin_turn(&sess.id, Some("msg-a"), &principal)
                .unwrap();
            let interrupted = successor.interrupted_turns().unwrap();
            assert_eq!(interrupted[0].principal, principal);

            mine.end_turn(&sess.id, &token).unwrap();
            let conn = pool.get().await.unwrap();
            let row = conn
                .query_one(
                    "SELECT turn_run_as, turn_bill_to FROM sessions WHERE id = $1",
                    &[&Uuid::parse_str(&sess.id).unwrap()],
                )
                .await
                .unwrap();
            assert_eq!(row.get::<_, Option<String>>(0), None);
            assert_eq!(row.get::<_, Option<String>>(1), None);

            mine.begin_turn(&sess.id, None, &TurnPrincipal::default())
                .unwrap();
            assert_eq!(
                successor.interrupted_turns().unwrap()[0].principal,
                TurnPrincipal::default(),
                "a turn without a principal never inherits the last one's"
            );
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_principal_left_by_another_turn_is_never_resumed_as() {
        with_embedded_pg_pool(|pool| async move {
            let mine = PostgresSessionStore::with_pool(pool.clone(), "agent-a")
                .await
                .expect("run migrations");
            let successor =
                PostgresSessionStore::with_shared_pool_as(pool.clone(), "agent-a", "hub-2");
            let sess = mine.get_or_create("slack:t:c:1", "u", "agent-a").unwrap();
            let alice = TurnPrincipal {
                run_as: Some("6f1c1c3e-2a51-4a8e-9a57-0d6b1c9f2b11".into()),
                bill_to: None,
            };
            mine.begin_turn(&sess.id, Some("msg-a"), &alice).unwrap();

            // A replica that predates the principal opens the next turn: it
            // replaces the token and leaves alice's principal behind.
            pool.get()
                .await
                .unwrap()
                .execute(
                    "UPDATE sessions
                        SET turn_instance = 'hub-old', turn_started_at = now(),
                            turn_message_id = 'msg-b', turn_token = 'old-token'
                      WHERE id = $1",
                    &[&Uuid::parse_str(&sess.id).unwrap()],
                )
                .await
                .unwrap();

            let interrupted = successor.interrupted_turns().unwrap();
            assert_eq!(interrupted[0].token, "old-token");
            assert_eq!(
                interrupted[0].principal,
                TurnPrincipal::default(),
                "the old replica's turn resumes as the owner, never as alice"
            );
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_turn_is_live_until_its_instance_goes_stale_or_it_ends() {
        with_embedded_pg_pool(|pool| async move {
            let mine = PostgresSessionStore::with_pool(pool.clone(), "agent-a")
                .await
                .expect("run migrations");
            let other = PostgresSessionStore::with_shared_pool_as(pool.clone(), "agent-a", "hub-2");
            let sess = mine.get_or_create("slack:t:c:1", "u", "agent-a").unwrap();
            let ids = [
                sess.id.clone(),
                Uuid::new_v4().to_string(),
                "not-a-uuid".into(),
            ];
            assert!(other.live_turns(&ids).unwrap().is_empty());
            let token = mine
                .begin_turn(&sess.id, Some("msg-a"), &TurnPrincipal::default())
                .unwrap();
            let live = |store: &PostgresSessionStore| store.live_turns(&ids).unwrap();
            assert_eq!(live(&mine).get(&sess.id), Some(&token));
            assert_eq!(
                live(&other).get(&sess.id),
                Some(&token),
                "no heartbeat is not a crash"
            );

            let conn = pool.get().await.unwrap();
            let instance = mine.instance_id.clone();
            let beat = |ago: &'static str| {
                let (conn, instance) = (&conn, &instance);
                async move {
                    conn.execute(
                        &format!(
                            "INSERT INTO instance_heartbeats (instance_id, last_seen) \
                             VALUES ($1, now() - interval '{ago}') \
                             ON CONFLICT (instance_id) DO UPDATE SET last_seen = EXCLUDED.last_seen"
                        ),
                        &[instance],
                    )
                    .await
                    .unwrap();
                }
            };
            beat("1 hour").await;
            assert!(
                live(&other).is_empty(),
                "a crashed instance's turn is not live"
            );
            assert_eq!(
                live(&mine).get(&sess.id),
                Some(&token),
                "its own turn always is"
            );
            beat("1 second").await;
            assert_eq!(live(&other).get(&sess.id), Some(&token));
            mine.end_turn(&sess.id, &token).unwrap();
            assert!(live(&other).is_empty());
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_record_predating_the_token_column_is_only_ever_replaced() {
        with_embedded_pg_pool(|pool| async move {
            let store = PostgresSessionStore::with_pool(pool.clone(), "agent-a")
                .await
                .expect("run migrations");
            let sess = store.get_or_create("slack:t:c:1", "u", "agent-a").unwrap();

            // A record written before V008: instance set, token NULL.
            let conn = pool.get().await.unwrap();
            conn.execute(
                "UPDATE sessions SET turn_instance = 'hub-old', turn_started_at = now(),
                                     turn_token = NULL WHERE id = $1",
                &[&Uuid::parse_str(&sess.id).unwrap()],
            )
            .await
            .unwrap();

            let successor = PostgresSessionStore::with_shared_pool_as(pool, "agent-a", "hub-2");
            let interrupted = successor.interrupted_turns().unwrap();
            assert_eq!(interrupted.len(), 1);
            assert_eq!(interrupted[0].token, "", "a NULL token reads as empty");
            successor.end_turn(&sess.id, "").unwrap();
            assert_eq!(
                successor.interrupted_turns().unwrap().len(),
                1,
                "an empty token matches no record, so the sweep cannot clear it"
            );

            // The next turn on the session replaces it outright.
            let token = store
                .begin_turn(&sess.id, Some("msg-a"), &TurnPrincipal::default())
                .unwrap();
            store.end_turn(&sess.id, &token).unwrap();
            assert!(successor.interrupted_turns().unwrap().is_empty());
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_unfinished_turn_is_reported_to_a_successor_with_what_it_answered() {
        with_embedded_pg_pool(|pool| async move {
            PostgresSessionStore::with_pool(pool.clone(), "agent-a")
                .await
                .expect("run migrations");
            let dead = PostgresSessionStore::with_shared_pool_as(pool.clone(), "agent-a", "hub-1");
            let successor = PostgresSessionStore::with_shared_pool_as(pool, "agent-a", "hub-2");

            let mut sess = dead.get_or_create("slack:t:c:1", "u", "agent-a").unwrap();
            sess.messages.push(user_msg("what plugs do I need?"));
            dead.save_refreshing(&mut sess).unwrap();
            let message_id = sess.messages[0].id.clone();
            dead.begin_turn(&sess.id, Some(&message_id), &TurnPrincipal::default())
                .unwrap();

            assert!(
                dead.interrupted_turns().unwrap().is_empty(),
                "the instance running the turn never sweeps it"
            );
            let interrupted = successor.interrupted_turns().unwrap();
            assert_eq!(interrupted.len(), 1);
            assert_eq!(interrupted[0].session_id, sess.id);
            assert_eq!(
                interrupted[0].message_id.as_deref(),
                Some(message_id.as_str())
            );
            assert!(interrupted[0].started_at.is_some());

            successor.end_turn(&sess.id, &interrupted[0].token).unwrap();
            assert!(successor.interrupted_turns().unwrap().is_empty());
        })
        .await;
    }

    /// A person's Desk read points: an advance never back, a set exactly
    /// there, each person's and tenant's their own, the floor set once, and
    /// what a merge or a delete does with them.
    #[tokio::test(flavor = "multi_thread")]
    async fn desk_read_points_advance_set_and_belong_to_their_person_and_tenant() {
        use crate::channels::desk::{Mark, ReadPoint};
        with_embedded_pg_pool(|pool| async move {
            let allan = PostgresSessionStore::with_pool(pool.clone(), "allan")
                .await
                .expect("run migrations");
            let other =
                PostgresSessionStore::with_shared_pool_in_tenant(pool.clone(), "acme", "allan");
            let at = |s: i64| {
                chrono::DateTime::parse_from_rfc3339("2026-10-30T10:00:00Z")
                    .unwrap()
                    .to_utc()
                    + chrono::Duration::seconds(s)
            };
            let point = |s: i64| ReadPoint {
                at: at(s),
                message: Some(format!("m-{s}")),
            };
            assert!(allan.desk_read("sarah", "desk").unwrap().is_none());
            assert!(allan
                .put_desk_read("sarah", "desk", &point(10), Mark::Advance)
                .unwrap()
                .is_some());
            assert!(allan
                .put_desk_read("sarah", "desk", &point(5), Mark::Advance)
                .unwrap()
                .is_none());
            assert_eq!(allan.desk_read("sarah", "desk").unwrap(), Some(point(10)));
            assert_eq!(
                allan
                    .put_desk_read("sarah", "desk", &point(5), Mark::Set)
                    .unwrap(),
                Some(point(5))
            );
            assert!(
                allan.desk_read("allan-owner", "desk").unwrap().is_none(),
                "another person's"
            );
            assert!(
                other.desk_read("sarah", "desk").unwrap().is_none(),
                "another tenant's"
            );
            let floor = allan.desk_read_floor("sarah").unwrap().unwrap();
            assert_eq!(allan.desk_read_floor("sarah").unwrap(), Some(floor));
            assert_eq!(allan.move_desk_reads("sarah", "sarah-2").unwrap(), 2);
            assert_eq!(allan.desk_read("sarah-2", "desk").unwrap(), Some(point(5)));
            assert!(allan.forget_desk_reads("sarah-2").unwrap() >= 1);
            assert!(allan.desk_read("sarah-2", "desk").unwrap().is_none());
        })
        .await;
    }

    fn search_for(query: &str) -> ThreadSearch {
        ThreadSearch {
            query: query.into(),
            by: None,
            thread: None,
            before: None,
            after: None,
            left_out: Vec::new(),
            notes: false,
            threads: 50,
            from: None,
        }
    }

    fn said_as(
        role: MessageRole,
        text: &str,
        mark: Option<crate::channels::desk::DeskMark>,
    ) -> SessionMessage {
        SessionMessage {
            role,
            desk: mark,
            ..user_msg(text)
        }
    }

    fn marked(text: &str, mark: crate::channels::desk::DeskMark) -> SessionMessage {
        said_as(MessageRole::Assistant, text, Some(mark))
    }

    /// A message kept in `owner`'s DM with the store's agent, its id.
    fn in_dm(s: &dyn SessionStore, owner: &str, text: &str) -> String {
        let dm = s.get_or_create(DESK_CHANNEL, owner, "agent-a").unwrap();
        let said = user_msg(text);
        s.append_to_archive(&dm.id, &said).unwrap();
        said.id
    }

    /// Keeps `messages` in the thread on `parent`, in its live session.
    fn in_thread(
        s: &dyn SessionStore,
        owner: &str,
        parent: &str,
        messages: &[SessionMessage],
    ) -> String {
        let thread = s
            .get_or_create(&dm_thread_channel(parent), owner, "agent-a")
            .unwrap();
        for m in messages {
            s.append_to_archive(&thread.id, m).unwrap();
        }
        thread.id
    }

    /// The hits' parents in the order they come, each once, and per parent
    /// what each of its hits says and whether it is the parent.
    fn grouped(hits: &[ThreadHit]) -> Vec<(String, BTreeSet<(String, bool)>)> {
        let mut groups: Vec<(String, BTreeSet<(String, bool)>)> = Vec::new();
        for hit in hits {
            match groups.last_mut() {
                Some((parent, said)) if *parent == hit.parent => {
                    said.insert((hit.entry.content.clone(), hit.anchor));
                }
                _ => {
                    assert!(
                        groups.iter().all(|(p, _)| *p != hit.parent),
                        "a thread's hits come together"
                    );
                    groups.push((
                        hit.parent.clone(),
                        BTreeSet::from([(hit.entry.content.clone(), hit.anchor)]),
                    ));
                }
            }
        }
        groups
    }

    fn holding(
        groups: &[(String, BTreeSet<(String, bool)>)],
    ) -> BTreeMap<String, BTreeSet<(String, bool)>> {
        groups.iter().cloned().collect()
    }

    fn set(said: &[(&str, bool)]) -> BTreeSet<(String, bool)> {
        said.iter().map(|(t, a)| (t.to_string(), *a)).collect()
    }

    /// A search of a person's threads finds the words in any reply and in
    /// the messages the threads are on, a sealed session's too, the person's
    /// own words a boss was given among them; never an aside or a copy the
    /// agent shows of what it was given unless asked, a tool row, a failure
    /// or the question a thread's first turn holds; never another person's
    /// or another agent's.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_thread_search_finds_replies_and_parents_and_nothing_else() {
        use crate::channels::desk::{DeliveryKind, DeskMark};
        with_embedded_pg_pool(|pool| async move {
            let s: Arc<dyn SessionStore> = PostgresSessionStore::with_pool(pool.clone(), "agent-a")
                .await
                .expect("store");
            let other_agent: Arc<dyn SessionStore> =
                PostgresSessionStore::with_shared_pool(pool, "agent-b");
            let s = s.as_ref();

            let p1 = in_dm(s, "u1", "check the quarry deploy");
            in_thread(
                s,
                "u1",
                &p1,
                &[
                    said_as(MessageRole::Assistant, "the quarry deploy is green", None),
                    said_as(MessageRole::User, "is quarry fine", None),
                    marked(
                        "quarry note",
                        DeskMark {
                            note: true,
                            told: true,
                            ..DeskMark::default()
                        },
                    ),
                    marked(
                        "quarry workings",
                        DeskMark {
                            note: true,
                            ..DeskMark::default()
                        },
                    ),
                    marked(
                        "quarry notice",
                        DeskMark {
                            notice: Some("turn_end".into()),
                            ..DeskMark::default()
                        },
                    ),
                    marked(
                        "quarry delivery",
                        DeskMark {
                            delivery: Some(DeliveryKind::Notice),
                            ..DeskMark::default()
                        },
                    ),
                    marked(
                        "quarry failed",
                        DeskMark {
                            failed: true,
                            ..DeskMark::default()
                        },
                    ),
                    SessionMessage {
                        tool_data: Some(serde_json::json!({ "ok": true })),
                        ..said_as(MessageRole::Assistant, "quarry tool output", None)
                    },
                ],
            );

            let p2 = in_dm(s, "u1", "an unrelated question");
            let sealed = in_thread(
                s,
                "u1",
                &p2,
                &[said_as(
                    MessageRole::Assistant,
                    "quarry rolled back cleanly",
                    None,
                )],
            );
            let mut rolled = s.get(&sealed).unwrap().unwrap();
            rolled.seal();
            s.save(&rolled).unwrap();
            let successor = in_thread(
                s,
                "u1",
                &p2,
                &[said_as(MessageRole::Assistant, "nothing to see", None)],
            );
            assert_ne!(successor, sealed);

            let p3 = in_dm(s, "u1", "quarry question started");
            in_thread(
                s,
                "u1",
                &p3,
                &[
                    SessionMessage {
                        external_id: Some(p3.clone()),
                        ..user_msg("quarry question started")
                    },
                    said_as(MessageRole::Assistant, "answered", None),
                ],
            );

            let p4 = in_dm(s, "u1", "a gravel question");
            in_thread(
                s,
                "u1",
                &p4,
                &[
                    marked(
                        "quarry copy",
                        DeskMark {
                            noticed: true,
                            ..DeskMark::default()
                        },
                    ),
                    said_as(
                        MessageRole::User,
                        "quarry from them",
                        Some(DeskMark {
                            noticed: true,
                            ..DeskMark::default()
                        }),
                    ),
                ],
            );

            let theirs = in_dm(s, "u2", "their quarry");
            in_thread(s, "u2", &theirs, &[user_msg("their quarry reply")]);
            let elsewhere = other_agent
                .get_or_create(&dm_thread_channel(&p1), "u1", "agent-b")
                .unwrap();
            other_agent
                .append_to_archive(&elsewhere.id, &user_msg("quarry on another agent"))
                .unwrap();
            in_dm(s, "u1", "quarry in the DM on no thread");
            in_thread(
                s,
                "u1",
                &Uuid::new_v4().to_string(),
                &[said_as(
                    MessageRole::Assistant,
                    "quarry under a parent the DM no longer holds",
                    None,
                )],
            );

            let hits = s.search_desk_threads("u1", &search_for("quarry")).unwrap();
            let groups = grouped(&hits);
            assert_eq!(
                holding(&groups),
                BTreeMap::from([
                    (
                        p1.clone(),
                        set(&[
                            ("check the quarry deploy", true),
                            ("the quarry deploy is green", false),
                            ("is quarry fine", false),
                        ])
                    ),
                    (p2.clone(), set(&[("quarry rolled back cleanly", false)])),
                    (p3.clone(), set(&[("quarry question started", true)])),
                    (p4.clone(), set(&[("quarry from them", false)])),
                ])
            );
            for hit in &hits {
                let first = hits.iter().find(|h| h.parent == hit.parent).unwrap();
                assert_eq!(hit.best, first.best, "a thread is placed by its best match");
            }

            let with_notes = s
                .search_desk_threads(
                    "u1",
                    &ThreadSearch {
                        notes: true,
                        ..search_for("quarry")
                    },
                )
                .unwrap();
            let noted = holding(&grouped(&with_notes));
            assert!(
                ["quarry note", "quarry notice", "quarry delivery"]
                    .iter()
                    .all(|t| noted[&p1].contains(&(t.to_string(), false))),
                "{noted:?}"
            );
            assert!(
                !noted[&p1].iter().any(|(t, _)| t == "quarry failed"
                    || t == "quarry tool output"
                    || t == "quarry workings"),
                "a boss's working note is never found: {noted:?}"
            );
            assert_eq!(
                noted[&p4],
                set(&[("quarry copy", false), ("quarry from them", false)]),
                "the agent's copy of what it was given, found only with asides"
            );

            let by_person = s
                .search_desk_threads(
                    "u1",
                    &ThreadSearch {
                        by: Some(SaidBy::Person),
                        ..search_for("quarry")
                    },
                )
                .unwrap();
            assert_eq!(
                holding(&grouped(&by_person)),
                BTreeMap::from([
                    (
                        p1.clone(),
                        set(&[("check the quarry deploy", true), ("is quarry fine", false)])
                    ),
                    (p3.clone(), set(&[("quarry question started", true)])),
                    (p4.clone(), set(&[("quarry from them", false)])),
                ])
            );
            let one = s
                .search_desk_threads(
                    "u1",
                    &ThreadSearch {
                        thread: Some(p2.clone()),
                        ..search_for("quarry")
                    },
                )
                .unwrap();
            assert_eq!(
                grouped(&one)
                    .into_iter()
                    .map(|(p, _)| p)
                    .collect::<Vec<_>>(),
                std::slice::from_ref(&p2)
            );
            let without = s
                .search_desk_threads(
                    "u1",
                    &ThreadSearch {
                        left_out: vec![p1.clone()],
                        ..search_for("quarry")
                    },
                )
                .unwrap();
            assert!(without.iter().all(|h| h.parent != p1));
            let later = s
                .search_desk_threads(
                    "u1",
                    &ThreadSearch {
                        after: Some(chrono::Utc::now() + chrono::Duration::hours(1)),
                        ..search_for("quarry")
                    },
                )
                .unwrap();
            assert!(later.is_empty());
            let earlier = s
                .search_desk_threads(
                    "u1",
                    &ThreadSearch {
                        before: Some(chrono::Utc::now() - chrono::Duration::hours(1)),
                        ..search_for("quarry")
                    },
                )
                .unwrap();
            assert!(earlier.is_empty());
            assert!(s
                .search_desk_threads("u1", &search_for("\"quarry deploy\" -green"))
                .unwrap()
                .iter()
                .all(|h| h.entry.content == "check the quarry deploy"));
            assert_eq!(
                grouped(&s.search_desk_threads("u2", &search_for("quarry")).unwrap())
                    .into_iter()
                    .map(|(p, _)| p)
                    .collect::<Vec<_>>(),
                [theirs]
            );
        })
        .await;
    }

    /// What a DM may hold that names its message `parent`, said by the
    /// agent or the person: first the agent's one answer to it, then what
    /// is none.
    fn naming(parent: &str) -> [SessionMessage; 8] {
        use crate::channels::desk::{DeliveryKind, DeskMark};
        let told = |mark: DeskMark| DeskMark {
            told: true,
            in_reply_to: Some(parent.parse().unwrap()),
            ..mark
        };
        [
            marked("the quarry is open", told(DeskMark::default())),
            marked(
                "quarry aside",
                told(DeskMark {
                    note: true,
                    ..DeskMark::default()
                }),
            ),
            marked(
                "quarry notice",
                told(DeskMark {
                    delivery: Some(DeliveryKind::Notice),
                    ..DeskMark::default()
                }),
            ),
            marked(
                "quarry failed",
                told(DeskMark {
                    failed: true,
                    ..DeskMark::default()
                }),
            ),
            marked(
                "quarry reply",
                DeskMark {
                    told: false,
                    ..told(DeskMark::default())
                },
            ),
            said_as(
                MessageRole::User,
                "quarry from them",
                Some(told(DeskMark::default())),
            ),
            SessionMessage {
                tool_data: Some(serde_json::json!({ "ok": true })),
                ..marked("quarry tool output", told(DeskMark::default()))
            },
            marked(
                "quarry on no row",
                DeskMark {
                    in_reply_to: None,
                    ..told(DeskMark::default())
                },
            ),
        ]
    }

    /// What the agent told the person in the DM in answer to the message a
    /// thread is on is found as a reply of that thread; nothing else there
    /// that names the message is: an aside, a notice, a failure, a tool row,
    /// a plain reply, the person's own words, or another person's or agent's
    /// answers.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_thread_search_finds_the_dms_answer_to_its_parent_alone() {
        with_embedded_pg_pool(|pool| async move {
            let s: Arc<dyn SessionStore> = PostgresSessionStore::with_pool(pool.clone(), "agent-a")
                .await
                .expect("store");
            let other_agent: Arc<dyn SessionStore> =
                PostgresSessionStore::with_shared_pool(pool, "agent-b");
            let s = s.as_ref();
            let parent = in_dm(s, "u1", "an unrelated question");
            in_thread(s, "u1", &parent, &[]);
            let dm = s.get_or_create(DESK_CHANNEL, "u1", "agent-a").unwrap();
            for m in &naming(&parent) {
                s.append_to_archive(&dm.id, m).unwrap();
            }
            for (store, owner, agent) in [
                (s, "u2", "agent-a"),
                (other_agent.as_ref(), "u1", "agent-b"),
            ] {
                let theirs = store.get_or_create(DESK_CHANNEL, owner, agent).unwrap();
                let [answer, ..] = naming(&parent);
                store.append_to_archive(&theirs.id, &answer).unwrap();
            }

            let hits = s.search_desk_threads("u1", &search_for("quarry")).unwrap();
            assert_eq!(
                grouped(&hits),
                [(parent, set(&[("the quarry is open", false)]))]
            );
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].entry.session_id, dm.id);
        })
        .await;
    }

    /// The DM's answers are what its agent told the person in reply to a
    /// message there, in whichever of its sessions, oldest first: never a
    /// tool row, a plain reply, the person's own words, or another person's
    /// or agent's.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_dms_answers_are_what_its_agent_told_in_reply() {
        with_embedded_pg_pool(|pool| async move {
            let s: Arc<dyn SessionStore> = PostgresSessionStore::with_pool(pool.clone(), "agent-a")
                .await
                .expect("store");
            let other_agent: Arc<dyn SessionStore> =
                PostgresSessionStore::with_shared_pool(pool, "agent-b");
            let s = s.as_ref();
            let parent = in_dm(s, "u1", "a question");
            let mut first = s.get_or_create(DESK_CHANNEL, "u1", "agent-a").unwrap();
            for m in &naming(&parent) {
                s.append_to_archive(&first.id, m).unwrap();
            }
            first.seal();
            s.save(&first).unwrap();
            let next = s.get_or_create(DESK_CHANNEL, "u1", "agent-a").unwrap();
            assert_ne!(next.id, first.id);
            let [later, ..] = naming(&parent);
            s.append_to_archive(&next.id, &later).unwrap();

            let answers = s.desk_answers("u1").unwrap();
            assert_eq!(
                answers
                    .iter()
                    .map(|e| (e.content.as_str(), e.session_id.as_str()))
                    .collect::<Vec<_>>(),
                [
                    ("the quarry is open", first.id.as_str()),
                    ("quarry aside", first.id.as_str()),
                    ("quarry notice", first.id.as_str()),
                    ("quarry failed", first.id.as_str()),
                    ("the quarry is open", next.id.as_str()),
                ],
                "with those told that are no conversation, which the list leaves out"
            );
            assert!(s.desk_answers("u2").unwrap().is_empty());
            assert!(other_agent.desk_answers("u1").unwrap().is_empty());
        })
        .await;
    }

    /// Texts are marked as the archive's index matches them: by stem, the
    /// stop words and what is excluded never marked, a text it misses none.
    #[tokio::test(flavor = "multi_thread")]
    async fn full_text_marks_are_what_the_index_matches() {
        with_store(|store| async move {
            let marks = ('\u{E000}', '\u{E001}');
            let texts = [
                "the deploys are slow".to_string(),
                "nothing here".to_string(),
                "a forged \u{E000}mark\u{E001} and the deploy".to_string(),
            ];
            assert_eq!(
                store
                    .full_text_marked("what is the deploying", &texts, marks)
                    .unwrap(),
                [
                    Some("the \u{E000}deploys\u{E001} are slow".to_string()),
                    None,
                    Some("a forged mark and the \u{E000}deploy\u{E001}".to_string()),
                ]
            );
            assert_eq!(
                store
                    .full_text_marked("deploy -slow", &texts[..1], marks)
                    .unwrap(),
                [None]
            );
            assert!(store
                .full_text_marked("deploy", &[], marks)
                .unwrap()
                .is_empty());
        })
        .await;
    }

    /// Pages of threads, each from where the last ended, hold every thread
    /// once.
    #[tokio::test(flavor = "multi_thread")]
    async fn pages_of_a_thread_search_hold_each_thread_once() {
        with_store(|store| async move {
            let s: &dyn SessionStore = store.as_ref();
            let mut parents = BTreeSet::new();
            for n in 0..12 {
                let parent = in_dm(s, "u1", &format!("question {n}"));
                let harbor = "harbor ".repeat(n % 3 + 1);
                in_thread(
                    s,
                    "u1",
                    &parent,
                    &[said_as(
                        MessageRole::Assistant,
                        &format!("{harbor}answer {n}"),
                        None,
                    )],
                );
                parents.insert(parent);
            }
            let mut seen = Vec::new();
            let mut from = None;
            loop {
                let hits = s
                    .search_desk_threads(
                        "u1",
                        &ThreadSearch {
                            threads: 5,
                            from,
                            ..search_for("harbor")
                        },
                    )
                    .unwrap();
                let groups = grouped(&hits);
                assert!(groups.len() <= 6);
                let page: Vec<&String> = groups.iter().take(5).map(|(p, _)| p).collect();
                seen.extend(page.iter().map(|p| p.to_string()));
                if groups.len() <= 5 {
                    break;
                }
                let last = page.last().unwrap();
                from = hits.iter().find(|h| &&h.parent == last).map(|h| h.best);
                let cursor = from.unwrap();
                assert_eq!(
                    cursor.to_string().parse::<ThreadHitCursor>().unwrap(),
                    cursor
                );
            }
            assert_eq!(seen.len(), 12, "{seen:?}");
            assert_eq!(seen.into_iter().collect::<BTreeSet<_>>(), parents);
        })
        .await;
    }

    /// A boss's working notes are never matches, asides asked for too: notes
    /// that outrank a real answer neither take its thread's place among its
    /// best nor a thread's place on a page.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_thread_search_finds_answers_beneath_working_notes() {
        use crate::channels::desk::DeskMark;
        with_embedded_pg_pool(|pool| async move {
            let s: Arc<dyn SessionStore> = PostgresSessionStore::with_pool(pool, "agent-a")
                .await
                .expect("store");
            let s = s.as_ref();
            let workings = |n: usize| -> Vec<SessionMessage> {
                (0..n)
                    .map(|i| {
                        marked(
                            &format!("quarry quarry quarry workings {i}"),
                            DeskMark {
                                note: true,
                                ..DeskMark::default()
                            },
                        )
                    })
                    .collect()
            };
            let noted = in_dm(s, "u1", "first question");
            in_thread(s, "u1", &noted, &workings(THREAD_HITS_MAX + 1));
            let answered = in_dm(s, "u1", "second question");
            let mut beneath = workings(THREAD_HITS_MAX);
            beneath.push(said_as(MessageRole::Assistant, "the quarry is open", None));
            in_thread(s, "u1", &answered, &beneath);
            let other = in_dm(s, "u1", "third question");
            in_thread(
                s,
                "u1",
                &other,
                &[said_as(MessageRole::Assistant, "a quarry answer", None)],
            );

            let hits = s
                .search_desk_threads(
                    "u1",
                    &ThreadSearch {
                        notes: true,
                        threads: 1,
                        ..search_for("quarry")
                    },
                )
                .unwrap();
            let found = holding(&grouped(&hits));
            assert_eq!(
                found,
                BTreeMap::from([
                    (answered, set(&[("the quarry is open", false)])),
                    (other, set(&[("a quarry answer", false)])),
                ]),
                "a page and the one past it, notes on neither"
            );
        })
        .await;
    }

    /// A tenant's thread search never reads another tenant's rows, however
    /// alike their agent, owner and words.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_thread_search_reads_its_own_tenant_alone() {
        with_embedded_pg_pool(|pool| async move {
            PostgresSessionStore::with_pool(pool.clone(), "agent-a")
                .await
                .expect("run migrations");
            pool.get()
                .await
                .expect("conn")
                .batch_execute(
                    "DROP INDEX sessions_active_uniq;
                     DROP INDEX session_archive_message_uniq;
                     ALTER TABLE turn_claims
                         DROP CONSTRAINT turn_claims_pkey,
                         ADD CONSTRAINT turn_claims_pkey
                             PRIMARY KEY (tenant_id, agent_id, session_id)",
                )
                .await
                .expect("retire the single-tenant targets as a tenanted set does");
            let a: Arc<dyn SessionStore> =
                PostgresSessionStore::with_shared_pool_in_tenant(pool.clone(), "a", "agent-a");
            let b: Arc<dyn SessionStore> =
                PostgresSessionStore::with_shared_pool_in_tenant(pool, "b", "agent-a");
            let parent = in_dm(a.as_ref(), "u1", "the lagoon question");
            in_thread(a.as_ref(), "u1", &parent, &[user_msg("lagoon reply")]);
            in_dm(b.as_ref(), "u1", "something else");
            assert_eq!(
                a.search_desk_threads("u1", &search_for("lagoon"))
                    .unwrap()
                    .len(),
                2
            );
            assert!(b
                .search_desk_threads("u1", &search_for("lagoon"))
                .unwrap()
                .is_empty());
        })
        .await;
    }

    /// The search filters through the archive's full-text index, however
    /// many rows the person's threads hold.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_thread_search_reads_through_the_full_text_index() {
        with_embedded_pg_pool(|pool| async move {
            let s = PostgresSessionStore::with_pool(pool.clone(), "agent-a")
                .await
                .expect("store");
            for n in 0..50 {
                let parent = in_dm(s.as_ref(), "u1", &format!("question {n}"));
                in_thread(s.as_ref(), "u1", &parent, &[user_msg("a first reply")]);
            }
            let client = pool.get().await.expect("conn");
            client
                .batch_execute(
                    "INSERT INTO session_archive (session_id, message_id, role, content, ts)
                     SELECT s.id, md5(s.id::text || g::text), 'assistant',
                            'routine words for row ' || g, now()
                     FROM sessions s, generate_series(1, 400) g
                     WHERE s.owner = 'u1';
                     SELECT gin_clean_pending_list('session_archive_tsv');
                     ANALYZE session_archive;
                     ANALYZE sessions;",
                )
                .await
                .expect("seed");
            let parent = in_dm(s.as_ref(), "u1", "the zanzibar question");
            in_thread(s.as_ref(), "u1", &parent, &[user_msg("zanzibar reply")]);
            let search = search_for("zanzibar");
            let none: Option<String> = None;
            let no_time: Option<chrono::DateTime<chrono::Utc>> = None;
            let no_rank: Option<f32> = None;
            let no_seq: Option<i64> = None;
            let left_out: Vec<String> = Vec::new();
            let plan: Vec<String> = client
                .query(
                    &format!("EXPLAIN {}", thread_search_sql()),
                    &[
                        &"agent-a",
                        &"u1",
                        &DEFAULT_TENANT,
                        &search.query,
                        &none,
                        &none,
                        &no_time,
                        &no_time,
                        &left_out,
                        &false,
                        &no_rank,
                        &no_time,
                        &no_seq,
                        &51_i64,
                        &(THREAD_HITS_MAX as i64),
                    ],
                )
                .await
                .expect("explain")
                .iter()
                .map(|r| r.get(0))
                .collect();
            let plan = plan.join("\n");
            assert!(plan.contains("session_archive_tsv"), "{plan}");
            assert_eq!(s.search_desk_threads("u1", &search).unwrap().len(), 2);
        })
        .await;
    }
}
