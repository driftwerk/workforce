//! One-shot SQLite → Postgres migration for the pending-approval store.
//!
//! Reads the `pending_approvals`, `pending_approval_targets`,
//! `pending_approval_reminders`, `approval_cards` and `approval_trust` tables from a SQLite approvals DB
//! file and writes them into a Postgres backend (after running the
//! refinery migrations against the destination).
//!
//! Idempotent — every insert uses `ON CONFLICT (<pk>) DO NOTHING`, so
//! re-running on a partially-migrated destination is safe.

use std::path::Path;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use eyre::{Context, Result};
use rusqlite::{Connection, OpenFlags};
use uuid::Uuid;
use workforce_postgres::{PostgresConfig, PostgresPool};

use crate::approvals::store::postgres::PostgresPendingApprovalStore;

#[derive(Debug, Default, Clone)]
pub struct PendingApprovalMigrationReport {
    pub approvals: usize,
    pub targets: usize,
    pub reminders: usize,
    pub cards: usize,
    pub trusts: usize,
}

impl PendingApprovalMigrationReport {
    pub fn total(&self) -> usize {
        self.approvals + self.targets + self.reminders + self.cards + self.trusts
    }
}

/// Migrate a SQLite pending-approval database into a Postgres backend.
pub async fn migrate_sqlite_to_postgres(
    sqlite_path: &Path,
    pg_config: &PostgresConfig,
) -> Result<PendingApprovalMigrationReport> {
    let pool = PostgresPendingApprovalStore::build_pool(pg_config)
        .context("building approvals pool for migration destination")?;
    migrate_sqlite_to_postgres_with_pool(sqlite_path, pool).await
}

/// Variant taking a pre-built pool. Pool MUST have its `search_path`
/// pinned to the approvals schema (use
/// [`PostgresPendingApprovalStore::build_pool`]). Runs the destination
/// migrations first.
pub async fn migrate_sqlite_to_postgres_with_pool(
    sqlite_path: &Path,
    pool: PostgresPool,
) -> Result<PendingApprovalMigrationReport> {
    let _store: Arc<PostgresPendingApprovalStore> =
        PostgresPendingApprovalStore::with_pool(pool.clone())
            .await
            .context("preparing Postgres approvals destination")?;

    let sqlite = Connection::open_with_flags(sqlite_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| format!("opening SQLite source at {}", sqlite_path.display()))?;

    let approvals = read_approvals(&sqlite)?;
    let targets = read_targets(&sqlite)?;
    let reminders = read_reminders(&sqlite)?;
    let cards = read_cards(&sqlite)?;
    let trusts = read_trusts(&sqlite)?;
    drop(sqlite);

    // Parents before children — `pending_approval_targets.request_id`
    // references `pending_approvals(request_id)`.
    let approval_count = write_approvals(&pool, approvals).await?;
    let target_count = write_targets(&pool, targets).await?;
    let reminder_count = write_reminders(&pool, reminders).await?;
    let card_count = write_cards(&pool, cards).await?;
    let trust_count = write_trusts(&pool, trusts).await?;

    Ok(PendingApprovalMigrationReport {
        approvals: approval_count,
        targets: target_count,
        reminders: reminder_count,
        cards: card_count,
        trusts: trust_count,
    })
}

fn parse_ts(s: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(s)
        .map(|d| d.with_timezone(&Utc))
        .unwrap_or_else(|_| Utc::now())
}

struct ApprovalMigRow {
    request_id: Uuid,
    agent_id: String,
    session_key: String,
    workspace_id: Option<String>,
    channel_id: Option<String>,
    thread_ts: Option<String>,
    requester_id: String,
    tool_name: String,
    tool_input: String,
    reason: String,
    allow_self_approval: bool,
    status: String,
    resolved_by: Option<String>,
    resolved_at: Option<DateTime<Utc>>,
    channel_notice: Option<String>,
    channel_notice_ts: Option<String>,
    created_at: DateTime<Utc>,
    expires_at: DateTime<Utc>,
    chat: bool,
    origin: Option<String>,
    content_scope: Option<String>,
    source: Option<String>,
    batch: Option<String>,
    card: Option<String>,
}

fn read_approvals(sqlite: &Connection) -> Result<Vec<ApprovalMigRow>> {
    let mut stmt = sqlite.prepare(
        "SELECT request_id, agent_id, session_key, workspace_id, channel_id, thread_ts,
                requester_id, tool_name, tool_input, reason, allow_self_approval, status,
                resolved_by, resolved_at, channel_notice, channel_notice_ts,
                created_at, expires_at, chat, origin, content_scope, source, batch, card
         FROM pending_approvals",
    )?;
    let rows = stmt
        .query_map([], |r| {
            let id_str: String = r.get(0)?;
            let allow_self_approval: i64 = r.get(10)?;
            let resolved_at: Option<String> = r.get(13)?;
            let created_at_str: String = r.get(16)?;
            let expires_at_str: String = r.get(17)?;
            let chat: i64 = r.get(18)?;
            Ok(ApprovalMigRow {
                request_id: Uuid::parse_str(&id_str).unwrap_or_else(|_| Uuid::new_v4()),
                agent_id: r.get(1)?,
                session_key: r.get(2)?,
                workspace_id: r.get(3)?,
                channel_id: r.get(4)?,
                thread_ts: r.get(5)?,
                requester_id: r.get(6)?,
                tool_name: r.get(7)?,
                tool_input: r.get(8)?,
                reason: r.get(9)?,
                allow_self_approval: allow_self_approval != 0,
                status: r.get(11)?,
                resolved_by: r.get(12)?,
                resolved_at: resolved_at.as_deref().map(parse_ts),
                channel_notice: r.get(14)?,
                channel_notice_ts: r.get(15)?,
                created_at: parse_ts(&created_at_str),
                expires_at: parse_ts(&expires_at_str),
                chat: chat != 0,
                origin: r.get(19)?,
                content_scope: r.get(20)?,
                source: r.get(21)?,
                batch: r.get(22)?,
                card: r.get(23)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

async fn write_approvals(pool: &PostgresPool, rows: Vec<ApprovalMigRow>) -> Result<usize> {
    if rows.is_empty() {
        return Ok(0);
    }
    let conn = pool.get().await?;
    for r in &rows {
        conn.execute(
            "INSERT INTO pending_approvals (
                request_id, agent_id, session_key, workspace_id, channel_id, thread_ts,
                requester_id, tool_name, tool_input, reason, allow_self_approval, status,
                resolved_by, resolved_at, channel_notice, channel_notice_ts,
                created_at, expires_at, chat, origin, content_scope, source, batch, card
             ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12,
                       $13, $14, $15, $16, $17, $18, $19, $20, $21, $22, $23, $24)
             ON CONFLICT (request_id) DO NOTHING",
            &[
                &r.request_id,
                &r.agent_id,
                &r.session_key,
                &r.workspace_id,
                &r.channel_id,
                &r.thread_ts,
                &r.requester_id,
                &r.tool_name,
                &r.tool_input,
                &r.reason,
                &r.allow_self_approval,
                &r.status,
                &r.resolved_by,
                &r.resolved_at,
                &r.channel_notice,
                &r.channel_notice_ts,
                &r.created_at,
                &r.expires_at,
                &r.chat,
                &r.origin,
                &r.content_scope,
                &r.source,
                &r.batch,
                &r.card,
            ],
        )
        .await
        .context("insert pending_approvals row")?;
    }
    Ok(rows.len())
}

struct TargetMigRow {
    request_id: Uuid,
    approver_id: String,
    slack_user_id: String,
    dm_channel: Option<String>,
    message_ts: Option<String>,
}

fn read_targets(sqlite: &Connection) -> Result<Vec<TargetMigRow>> {
    let mut stmt = sqlite.prepare(
        "SELECT request_id, approver_id, slack_user_id, dm_channel, message_ts
         FROM pending_approval_targets",
    )?;
    let rows = stmt
        .query_map([], |r| {
            let id_str: String = r.get(0)?;
            Ok(TargetMigRow {
                request_id: Uuid::parse_str(&id_str).unwrap_or_else(|_| Uuid::new_v4()),
                approver_id: r.get(1)?,
                slack_user_id: r.get(2)?,
                dm_channel: r.get(3)?,
                message_ts: r.get(4)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

async fn write_targets(pool: &PostgresPool, rows: Vec<TargetMigRow>) -> Result<usize> {
    if rows.is_empty() {
        return Ok(0);
    }
    let conn = pool.get().await?;
    for r in &rows {
        conn.execute(
            "INSERT INTO pending_approval_targets
             (request_id, approver_id, slack_user_id, dm_channel, message_ts)
             VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT (request_id, approver_id) DO NOTHING",
            &[
                &r.request_id,
                &r.approver_id,
                &r.slack_user_id,
                &r.dm_channel,
                &r.message_ts,
            ],
        )
        .await
        .context("insert pending_approval_targets row")?;
    }
    Ok(rows.len())
}

struct ReminderMigRow {
    request_id: Uuid,
    redo: bool,
    reminded: i32,
}

fn read_reminders(sqlite: &Connection) -> Result<Vec<ReminderMigRow>> {
    let mut stmt =
        sqlite.prepare("SELECT request_id, redo, reminded FROM pending_approval_reminders")?;
    let rows = stmt
        .query_map([], |r| {
            let id: String = r.get(0)?;
            let redo: i64 = r.get(1)?;
            Ok((id, redo != 0, r.get::<_, i32>(2)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows
        .into_iter()
        .filter_map(|(id, redo, reminded)| {
            Uuid::parse_str(&id).ok().map(|request_id| ReminderMigRow {
                request_id,
                redo,
                reminded,
            })
        })
        .collect())
}

async fn write_reminders(pool: &PostgresPool, rows: Vec<ReminderMigRow>) -> Result<usize> {
    if rows.is_empty() {
        return Ok(0);
    }
    let conn = pool.get().await?;
    for r in &rows {
        conn.execute(
            "INSERT INTO pending_approval_reminders (request_id, redo, reminded)
             VALUES ($1, $2, $3)
             ON CONFLICT (request_id) DO NOTHING",
            &[&r.request_id, &r.redo, &r.reminded],
        )
        .await
        .context("insert pending_approval_reminders row")?;
    }
    Ok(rows.len())
}

struct CardMigRow {
    batch: String,
    card: String,
    since: DateTime<Utc>,
    posted: bool,
    tried: DateTime<Utc>,
}

fn read_cards(sqlite: &Connection) -> Result<Vec<CardMigRow>> {
    let mut stmt =
        sqlite.prepare("SELECT batch, card, since, posted, tried FROM approval_cards")?;
    let rows = stmt
        .query_map([], |r| {
            let since: String = r.get(2)?;
            let posted: i64 = r.get(3)?;
            let tried: String = r.get(4)?;
            Ok(CardMigRow {
                batch: r.get(0)?,
                card: r.get(1)?,
                since: parse_ts(&since),
                posted: posted != 0,
                tried: parse_ts(&tried),
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

async fn write_cards(pool: &PostgresPool, rows: Vec<CardMigRow>) -> Result<usize> {
    if rows.is_empty() {
        return Ok(0);
    }
    let conn = pool.get().await?;
    for r in &rows {
        conn.execute(
            "INSERT INTO approval_cards (batch, card, since, posted, tried)
             VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT (batch) DO NOTHING",
            &[&r.batch, &r.card, &r.since, &r.posted, &r.tried],
        )
        .await
        .context("insert approval_cards row")?;
    }
    Ok(rows.len())
}

struct TrustMigRow {
    person: String,
    agent: String,
    tool: String,
    connection: String,
    until: DateTime<Utc>,
    created_at: DateTime<Utc>,
}

fn read_trusts(sqlite: &Connection) -> Result<Vec<TrustMigRow>> {
    let mut stmt = sqlite
        .prepare("SELECT person, agent, tool, connection, until, created_at FROM approval_trust")?;
    let rows = stmt
        .query_map([], |r| {
            let until: String = r.get(4)?;
            let created_at: String = r.get(5)?;
            Ok(TrustMigRow {
                person: r.get(0)?,
                agent: r.get(1)?,
                tool: r.get(2)?,
                connection: r.get(3)?,
                until: parse_ts(&until),
                created_at: parse_ts(&created_at),
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

async fn write_trusts(pool: &PostgresPool, rows: Vec<TrustMigRow>) -> Result<usize> {
    if rows.is_empty() {
        return Ok(0);
    }
    let conn = pool.get().await?;
    for r in &rows {
        conn.execute(
            "INSERT INTO approval_trust (person, agent, tool, connection, until, created_at)
             VALUES ($1, $2, $3, $4, $5, $6)
             ON CONFLICT (person, agent, tool, connection) DO NOTHING",
            &[
                &r.person,
                &r.agent,
                &r.tool,
                &r.connection,
                &r.until,
                &r.created_at,
            ],
        )
        .await
        .context("insert approval_trust row")?;
    }
    Ok(rows.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::approvals::store::sqlite::SqlitePendingApprovalStore;
    use crate::approvals::store::{card_for, ApprovalOutcome, PendingApprovalStore, Trust};
    use workforce_agent::run_source::{RunKind, RunSource};
    use workforce_agent::runner::PendingApprovalCore;
    use workforce_postgres::test_support::{now_micros, with_test_pool};

    fn core(request_id: &str) -> PendingApprovalCore {
        PendingApprovalCore {
            request_id: request_id.to_string(),
            agent_id: "atlas".to_string(),
            session_key: "slack:ws:C1:T1".to_string(),
            channel_id: "C1".to_string(),
            requester_user_id: "alice".to_string(),
            tool_name: "vault.delete".to_string(),
            tool_input: serde_json::json!({"id": 7}),
            reason: "sensitive".to_string(),
            allow_self_approval: false,
            approver_user_ids: vec!["bob".to_string()],
            ttl: std::time::Duration::from_secs(3600),
            chat: false,
            origin: None,
            content_scope: None,
            source: None,
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn migrates_pending_approvals_round_trip() {
        with_test_pool(
            PostgresPendingApprovalStore::build_pool,
            |pool| async move {
                let pending_id = Uuid::new_v4().to_string();
                let resolved_id = Uuid::new_v4().to_string();
                let expires = now_micros() + chrono::Duration::hours(1);

                let tmp = tempfile::NamedTempFile::new().unwrap();
                let sqlite = SqlitePendingApprovalStore::open(tmp.path()).unwrap();

                // A still-pending row: resolved_at must stay NULL.
                let source = RunSource {
                    kind: RunKind::Job,
                    id: "j1".into(),
                    name: "Nightly books".into(),
                };
                sqlite
                    .insert_core(
                        &PendingApprovalCore {
                            source: Some(source.clone()),
                            chat: true,
                            origin: Some("monitor".into()),
                            content_scope: Some(serde_json::json!({"read": ["web"]})),
                            ..core(&pending_id)
                        },
                        Some("ws"),
                        Some("T1"),
                        expires,
                    )
                    .unwrap();
                let card = sqlite
                    .claim_card(&pending_id, "b1", &card_for(&sqlite, &pending_id))
                    .unwrap();
                let trust = Trust {
                    person: "alice".into(),
                    agent: "atlas".into(),
                    tool: "books.explanation_create".into(),
                    connection: Some("Books Ltd".into()),
                };
                sqlite.grant_trust(&trust, expires).unwrap();
                sqlite
                    .keep(&pending_id, crate::approvals::store::Kept::Reminded)
                    .unwrap();
                sqlite.add_target(&pending_id, "bob", "U_BOB").unwrap();
                sqlite
                    .set_target_message(&pending_id, "bob", "D_BOB", "111.1")
                    .unwrap();
                sqlite
                    .set_channel_notice(&pending_id, "C1", "999.9")
                    .unwrap();

                // A resolved row: resolved_at must be preserved non-null.
                sqlite
                    .insert_core(&core(&resolved_id), None, None, expires)
                    .unwrap();
                sqlite
                    .claim(&resolved_id, ApprovalOutcome::Approved, "bob")
                    .unwrap();
                drop(sqlite);

                let report = migrate_sqlite_to_postgres_with_pool(tmp.path(), pool.clone())
                    .await
                    .expect("migration succeeds");
                assert_eq!(report.approvals, 2);
                assert_eq!(report.targets, 1);
                assert_eq!(report.reminders, 1);
                assert_eq!(report.cards, 1);
                assert_eq!(report.trusts, 1);

                let dest = PostgresPendingApprovalStore::with_pool(pool.clone())
                    .await
                    .unwrap();
                let store: Arc<dyn PendingApprovalStore> = dest;

                let pending = store.get(&pending_id).unwrap().expect("pending present");
                assert_eq!(pending.tool_name, "vault.delete");
                assert_eq!(pending.tool_input, serde_json::json!({"id": 7}));
                assert_eq!(pending.requester_id, "alice");
                assert_eq!(pending.workspace_id.as_deref(), Some("ws"));
                assert_eq!(pending.thread_ts.as_deref(), Some("T1"));
                assert!(!pending.allow_self_approval);
                assert!(pending.is_pending());
                assert_eq!(pending.channel_notice.as_deref(), Some("C1"));
                assert_eq!(pending.channel_notice_ts.as_deref(), Some("999.9"));
                assert_eq!(pending.source, Some(source));
                assert!(pending.chat);
                assert_eq!(pending.origin.as_deref(), Some("monitor"));
                assert_eq!(
                    pending.content_scope,
                    Some(serde_json::json!({"read": ["web"]}))
                );
                assert_eq!(
                    store.kept(&pending_id).unwrap(),
                    Some(crate::approvals::store::Kept::Reminded)
                );
                assert_eq!(pending.batch.as_deref(), Some("b1"));
                assert_eq!(pending.card.as_ref(), Some(&card));
                assert_eq!(
                    store
                        .claim_card(&pending_id, "b1", &card_for(store.as_ref(), &resolved_id))
                        .unwrap(),
                    card,
                    "the card that stands came along"
                );
                assert_eq!(
                    store.trusted_until(&trust, now_micros()).unwrap(),
                    Some(expires)
                );

                let targets = store.targets(&pending_id).unwrap();
                assert_eq!(targets.len(), 1);
                assert_eq!(targets[0].slack_user_id, "U_BOB");
                assert_eq!(targets[0].dm_channel.as_deref(), Some("D_BOB"));
                assert_eq!(targets[0].message_ts.as_deref(), Some("111.1"));

                let resolved = store.get(&resolved_id).unwrap().expect("resolved present");
                assert_eq!(resolved.status, "approved");
                assert_eq!(resolved.resolved_by.as_deref(), Some("bob"));

                // The store cannot surface resolved_at — assert the nullable
                // timestamp migrated correctly with a raw read.
                let conn = pool.get().await.unwrap();
                let pending_uuid = Uuid::parse_str(&pending_id).unwrap();
                let resolved_uuid = Uuid::parse_str(&resolved_id).unwrap();
                let pending_resolved_at: Option<DateTime<Utc>> = conn
                    .query_one(
                        "SELECT resolved_at FROM pending_approvals WHERE request_id = $1",
                        &[&pending_uuid],
                    )
                    .await
                    .unwrap()
                    .get(0);
                assert!(
                    pending_resolved_at.is_none(),
                    "pending row keeps NULL resolved_at"
                );
                let resolved_resolved_at: Option<DateTime<Utc>> = conn
                    .query_one(
                        "SELECT resolved_at FROM pending_approvals WHERE request_id = $1",
                        &[&resolved_uuid],
                    )
                    .await
                    .unwrap()
                    .get(0);
                assert!(
                    resolved_resolved_at.is_some(),
                    "resolved row keeps non-null resolved_at"
                );
                drop(conn);

                // Idempotency: re-running is a no-op, not a duplicate-key error.
                let report2 = migrate_sqlite_to_postgres_with_pool(tmp.path(), pool)
                    .await
                    .expect("idempotent");
                assert_eq!(report2.approvals, 2);
                assert_eq!(report2.targets, 1);
                assert_eq!(report2.cards, 1);
                assert_eq!(report2.trusts, 1);
            },
        )
        .await;
    }
}
