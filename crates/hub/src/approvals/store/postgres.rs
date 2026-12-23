//! Postgres backend for [`PendingApprovalStore`].
//!
//! Mirrors `workforce_permissions::postgres::PostgresPermissionStore`:
//! a `block_on` shim over an async pool, a `post_create` session-init
//! hook setting `search_path`, and an embedded refinery migration set.
//! Tables live in the `approvals` schema.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use eyre::{Context, Result};
use tokio_postgres::Row;
use workforce_postgres::{
    MigrationRun, MigrationRunner, MigrationSet, PostgresConfig, PostgresError, PostgresPool,
};

use super::{
    ApprovalCard, ApprovalOutcome, Kept, PendingApproval, PendingApprovalStore, Target, Trust,
    PRUNABLE,
};
use workforce_agent::runner::PendingApprovalCore;
use workforce_common::telemetry::{prune_in_batches, PRUNE_BATCH};

mod embedded {
    refinery::embed_migrations!("migrations");
}

pub struct PostgresPendingApprovalStore {
    pool: PostgresPool,
}

impl PostgresPendingApprovalStore {
    pub const SCHEMA: &'static str = "approvals";

    pub fn build_pool(config: &PostgresConfig) -> Result<PostgresPool, PostgresError> {
        PostgresPool::from_config_with_session_init(
            &config.small(),
            &["SET search_path TO approvals, public"],
        )
    }

    pub async fn new(config: &PostgresConfig) -> Result<Arc<Self>> {
        let pool = Self::build_pool(config).context("building approvals pool")?;
        Self::with_pool(pool).await
    }

    pub async fn with_pool(pool: PostgresPool) -> Result<Arc<Self>> {
        let set = MigrationSet::new(
            Self::SCHEMA,
            Box::new(EmbeddedApprovalMigrations) as Box<dyn MigrationRun>,
        );
        MigrationRunner::run(&pool, &[set])
            .await
            .context("running approval migrations")?;
        Ok(Arc::new(Self { pool }))
    }

    fn block_on<F, T>(&self, fut: F) -> Result<T>
    where
        F: std::future::Future<Output = Result<T>>,
    {
        tokio::task::block_in_place(|| tokio::runtime::Handle::current().block_on(fut))
    }
}

struct EmbeddedApprovalMigrations;

#[async_trait::async_trait]
impl MigrationRun for EmbeddedApprovalMigrations {
    async fn run(&self, client: &mut tokio_postgres::Client) -> Result<(), PostgresError> {
        workforce_postgres::run_embedded(embedded::migrations::runner(), client).await?;
        Ok(())
    }
}

fn row_to_approval(row: &Row) -> Result<PendingApproval> {
    let tool_input: String = row.try_get("tool_input")?;
    Ok(PendingApproval {
        request_id: row.try_get::<_, uuid::Uuid>("request_id")?.to_string(),
        agent_id: row.try_get("agent_id")?,
        session_key: row.try_get("session_key")?,
        workspace_id: row.try_get("workspace_id")?,
        channel_id: row.try_get("channel_id")?,
        thread_ts: row.try_get("thread_ts")?,
        requester_id: row.try_get("requester_id")?,
        tool_name: row.try_get("tool_name")?,
        tool_input: serde_json::from_str(&tool_input).unwrap_or(serde_json::Value::Null),
        reason: row.try_get("reason")?,
        allow_self_approval: row.try_get("allow_self_approval")?,
        status: row.try_get("status")?,
        resolved_by: row.try_get("resolved_by")?,
        channel_notice: row.try_get("channel_notice")?,
        channel_notice_ts: row.try_get("channel_notice_ts")?,
        created_at: row.try_get("created_at")?,
        expires_at: row.try_get("expires_at")?,
        chat: row.try_get("chat")?,
        origin: row.try_get("origin")?,
        content_scope: row
            .try_get::<_, Option<String>>("content_scope")?
            .and_then(|kept| serde_json::from_str(&kept).ok()),
        source: row
            .try_get::<_, Option<String>>("source")?
            .and_then(|kept| serde_json::from_str(&kept).ok()),
        batch: row.try_get("batch")?,
        card: row
            .try_get::<_, Option<String>>("card")?
            .and_then(|kept| serde_json::from_str(&kept).ok()),
        resolved_at: row.try_get("resolved_at")?,
    })
}

fn row_to_target(row: &Row) -> Result<Target> {
    Ok(Target {
        request_id: row.try_get::<_, uuid::Uuid>("request_id")?.to_string(),
        approver_id: row.try_get("approver_id")?,
        slack_user_id: row.try_get("slack_user_id")?,
        dm_channel: row.try_get("dm_channel")?,
        message_ts: row.try_get("message_ts")?,
    })
}

fn parse_uuid(s: &str) -> Result<uuid::Uuid> {
    uuid::Uuid::parse_str(s).with_context(|| format!("request_id is not a UUID: {s}"))
}

const SELECT_COLS: &str = "request_id, agent_id, session_key, workspace_id, channel_id, thread_ts,
     requester_id, tool_name, tool_input, reason, allow_self_approval, status,
     resolved_by, channel_notice, channel_notice_ts, created_at, expires_at, chat, origin, content_scope,
     source, batch, card, resolved_at";

impl PendingApprovalStore for PostgresPendingApprovalStore {
    fn insert_core(
        &self,
        core: &PendingApprovalCore,
        workspace_id: Option<&str>,
        thread_ts: Option<&str>,
        expires_at: DateTime<Utc>,
    ) -> Result<()> {
        let request_id = parse_uuid(&core.request_id)?;
        let tool_input = serde_json::to_string(&core.tool_input)?;
        let workspace_id = workspace_id.map(str::to_string);
        let thread_ts = thread_ts.map(str::to_string);
        let content_scope = core.content_scope.as_ref().map(|kept| kept.to_string());
        let source = core
            .source
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;
        let core = core.clone();
        self.block_on(async move {
            let conn = self.pool.get().await?;
            conn.execute(
                "INSERT INTO pending_approvals (
                    request_id, agent_id, session_key, workspace_id, channel_id, thread_ts,
                    requester_id, tool_name, tool_input, reason, allow_self_approval, status,
                    created_at, expires_at, chat, origin, content_scope, source
                 ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, 'pending', $12, $13, $14, $15, $16, $17)
                 ON CONFLICT (request_id) DO NOTHING",
                &[
                    &request_id,
                    &core.agent_id,
                    &core.session_key,
                    &workspace_id,
                    &core.channel_id,
                    &thread_ts,
                    &core.requester_user_id,
                    &core.tool_name,
                    &tool_input,
                    &core.reason,
                    &core.allow_self_approval,
                    &Utc::now(),
                    &expires_at,
                    &core.chat,
                    &core.origin,
                    &content_scope,
                    &source,
                ],
            )
            .await
            .context("insert_core failed")?;
            Ok(())
        })
    }

    fn add_target(&self, request_id: &str, approver_id: &str, slack_user_id: &str) -> Result<()> {
        let request_id = parse_uuid(request_id)?;
        let approver_id = approver_id.to_string();
        let slack_user_id = slack_user_id.to_string();
        self.block_on(async move {
            let conn = self.pool.get().await?;
            conn.execute(
                "INSERT INTO pending_approval_targets (request_id, approver_id, slack_user_id)
                 VALUES ($1, $2, $3)
                 ON CONFLICT (request_id, approver_id)
                 DO UPDATE SET slack_user_id = COALESCE(
                     NULLIF(EXCLUDED.slack_user_id, ''),
                     pending_approval_targets.slack_user_id)",
                &[&request_id, &approver_id, &slack_user_id],
            )
            .await
            .context("add_target failed")?;
            Ok(())
        })
    }

    fn set_target_message(
        &self,
        request_id: &str,
        approver_id: &str,
        dm_channel: &str,
        message_ts: &str,
    ) -> Result<()> {
        let request_id = parse_uuid(request_id)?;
        let approver_id = approver_id.to_string();
        let dm_channel = dm_channel.to_string();
        let message_ts = message_ts.to_string();
        self.block_on(async move {
            let conn = self.pool.get().await?;
            conn.execute(
                "UPDATE pending_approval_targets SET dm_channel = $3, message_ts = $4
                 WHERE request_id = $1 AND approver_id = $2",
                &[&request_id, &approver_id, &dm_channel, &message_ts],
            )
            .await
            .context("set_target_message failed")?;
            Ok(())
        })
    }

    fn set_channel_notice(&self, request_id: &str, channel: &str, ts: &str) -> Result<()> {
        let request_id = parse_uuid(request_id)?;
        let channel = channel.to_string();
        let ts = ts.to_string();
        self.block_on(async move {
            let conn = self.pool.get().await?;
            conn.execute(
                "UPDATE pending_approvals SET channel_notice = $2, channel_notice_ts = $3
                 WHERE request_id = $1",
                &[&request_id, &channel, &ts],
            )
            .await
            .context("set_channel_notice failed")?;
            Ok(())
        })
    }

    fn get(&self, request_id: &str) -> Result<Option<PendingApproval>> {
        let request_id = parse_uuid(request_id)?;
        self.block_on(async move {
            let conn = self.pool.get().await?;
            let sql = format!("SELECT {SELECT_COLS} FROM pending_approvals WHERE request_id = $1");
            let row = conn.query_opt(&sql, &[&request_id]).await?;
            row.as_ref().map(row_to_approval).transpose()
        })
    }

    fn targets(&self, request_id: &str) -> Result<Vec<Target>> {
        let request_id = parse_uuid(request_id)?;
        self.block_on(async move {
            let conn = self.pool.get().await?;
            let rows = conn
                .query(
                    "SELECT request_id, approver_id, slack_user_id, dm_channel, message_ts
                     FROM pending_approval_targets WHERE request_id = $1 ORDER BY approver_id",
                    &[&request_id],
                )
                .await?;
            rows.iter().map(row_to_target).collect()
        })
    }

    fn claim(&self, request_id: &str, outcome: ApprovalOutcome, resolver_id: &str) -> Result<bool> {
        let request_id = parse_uuid(request_id)?;
        let status = outcome.as_str();
        let resolver_id = resolver_id.to_string();
        self.block_on(async move {
            let conn = self.pool.get().await?;
            let n = conn
                .execute(
                    "UPDATE pending_approvals
                     SET status = $2, resolved_by = $3, resolved_at = $4
                     WHERE request_id = $1 AND status = 'pending'
                       AND ($2 = 'expired' OR expires_at > $4)",
                    &[&request_id, &status, &resolver_id, &Utc::now()],
                )
                .await?;
            Ok(n == 1)
        })
    }

    fn keep(&self, request_id: &str, kept: Kept) -> Result<()> {
        let request_id = parse_uuid(request_id)?;
        self.block_on(async move {
            let conn = self.pool.get().await?;
            conn.execute(
                "INSERT INTO pending_approval_reminders (request_id, redo) VALUES ($1, $2)
                 ON CONFLICT (request_id) DO NOTHING",
                &[&request_id, &kept.redo()],
            )
            .await
            .context("keep failed")?;
            Ok(())
        })
    }

    fn kept(&self, request_id: &str) -> Result<Option<Kept>> {
        let request_id = parse_uuid(request_id)?;
        self.block_on(async move {
            let conn = self.pool.get().await?;
            let row = conn
                .query_opt(
                    "SELECT redo FROM pending_approval_reminders WHERE request_id = $1",
                    &[&request_id],
                )
                .await?;
            row.map(|row| row.try_get::<_, bool>("redo").map(super::kept_as))
                .transpose()
                .context("kept failed")
        })
    }

    fn reminded_pending(&self, now: DateTime<Utc>) -> Result<Vec<(PendingApproval, u32)>> {
        self.block_on(async move {
            let conn = self.pool.get().await?;
            let sql = format!(
                "SELECT {SELECT_COLS}, reminded FROM pending_approvals
                 JOIN pending_approval_reminders USING (request_id)
                 WHERE status = 'pending' AND NOT redo AND expires_at > $1
                 ORDER BY created_at"
            );
            let rows = conn.query(&sql, &[&now]).await?;
            rows.iter()
                .map(|row| {
                    Ok((
                        row_to_approval(row)?,
                        row.try_get::<_, i32>("reminded")?.max(0) as u32,
                    ))
                })
                .collect()
        })
    }

    fn claim_reminder(&self, request_id: &str, had: u32, to: u32) -> Result<bool> {
        let request_id = parse_uuid(request_id)?;
        let [had, to] = [had, to].map(|n| i32::try_from(n).unwrap_or(i32::MAX));
        self.block_on(async move {
            let conn = self.pool.get().await?;
            let n = conn
                .execute(
                    "UPDATE pending_approval_reminders r SET reminded = $3
                     FROM pending_approvals p
                     WHERE r.request_id = $1 AND NOT r.redo AND r.reminded = $2
                       AND p.request_id = r.request_id AND p.status = 'pending'",
                    &[&request_id, &had, &to],
                )
                .await?;
            Ok(n == 1)
        })
    }

    fn due_for_expiry(&self, now: DateTime<Utc>) -> Result<Vec<PendingApproval>> {
        self.block_on(async move {
            let conn = self.pool.get().await?;
            let sql = format!(
                "SELECT {SELECT_COLS} FROM pending_approvals
                 WHERE status = 'pending' AND expires_at <= $1
                 ORDER BY expires_at"
            );
            let rows = conn.query(&sql, &[&now]).await?;
            rows.iter().map(row_to_approval).collect()
        })
    }

    fn recently_resolved(&self, limit: usize) -> Result<Vec<PendingApproval>> {
        let limit = limit as i64;
        self.block_on(async move {
            let conn = self.pool.get().await?;
            let sql = format!(
                "SELECT {SELECT_COLS} FROM pending_approvals
                 WHERE status <> 'pending'
                 ORDER BY resolved_at DESC LIMIT $1"
            );
            let rows = conn.query(&sql, &[&limit]).await?;
            rows.iter().map(row_to_approval).collect()
        })
    }

    fn pending_for(&self, approver: &str, now: DateTime<Utc>) -> Result<Vec<PendingApproval>> {
        let approver = approver.to_string();
        self.block_on(async move {
            let conn = self.pool.get().await?;
            let sql = format!(
                "SELECT {SELECT_COLS} FROM pending_approvals
                 WHERE status = 'pending' AND expires_at > $2
                   AND request_id IN (SELECT request_id FROM pending_approval_targets
                                      WHERE approver_id = $1)
                 ORDER BY created_at"
            );
            let rows = conn.query(&sql, &[&approver, &now]).await?;
            rows.iter().map(row_to_approval).collect()
        })
    }

    fn requested_by(&self, requester: &str) -> Result<Vec<PendingApproval>> {
        let requester = requester.to_string();
        self.block_on(async move {
            let conn = self.pool.get().await?;
            let sql = format!(
                "SELECT {SELECT_COLS} FROM pending_approvals
                 WHERE requester_id = $1 ORDER BY created_at DESC"
            );
            let rows = conn.query(&sql, &[&requester]).await?;
            rows.iter().map(row_to_approval).collect()
        })
    }

    fn approver_targets(&self, approver: &str) -> Result<usize> {
        let approver = approver.to_string();
        self.block_on(async move {
            let conn = self.pool.get().await?;
            let row = conn
                .query_one(
                    "SELECT COUNT(*) FROM pending_approval_targets WHERE approver_id = $1",
                    &[&approver],
                )
                .await?;
            Ok(usize::try_from(row.get::<_, i64>(0)).unwrap_or_default())
        })
    }

    fn identity_holders(&self) -> Result<std::collections::BTreeMap<String, usize>> {
        self.block_on(async move {
            let conn = self.pool.get().await?;
            let rows = conn.query(super::HOLDER_ROWS, &[]).await?;
            Ok(super::sum_holders(rows.iter().map(|row| {
                (row.get::<_, String>(0), row.get::<_, i64>(1))
            })))
        })
    }

    fn reassign_requester(&self, from: &str, to: &str) -> Result<usize> {
        self.execute(
            "UPDATE pending_approvals SET requester_id = $2
             WHERE requester_id = $1 AND status = 'pending'",
            &[from, to],
        )
    }

    fn forget_requester(&self, requester: &str) -> Result<usize> {
        self.execute(
            "DELETE FROM pending_approvals WHERE requester_id = $1",
            &[requester],
        )
    }

    fn drop_approver(&self, approver: &str) -> Result<usize> {
        let targets = self.execute(
            "DELETE FROM pending_approval_targets WHERE approver_id = $1",
            &[approver],
        )?;
        let trusts = self.execute("DELETE FROM approval_trust WHERE person = $1", &[approver])?;
        Ok(targets + trusts)
    }

    fn prune_resolved(&self, before: DateTime<Utc>) -> Result<usize> {
        let delete = format!(
            "DELETE FROM pending_approvals WHERE request_id IN (
                 SELECT request_id FROM pending_approvals WHERE {PRUNABLE}$1
                 LIMIT $2 FOR UPDATE SKIP LOCKED)"
        );
        let batch = PRUNE_BATCH as i64;
        let pruned = prune_in_batches(|| {
            self.block_on(async {
                let conn = self.pool.get().await?;
                Ok(conn.execute(&delete, &[&before, &batch]).await? as usize)
            })
        })?;
        self.block_on(async {
            let conn = self.pool.get().await?;
            conn.execute(super::UNHELD_CARDS, &[]).await?;
            conn.execute("DELETE FROM approval_trust WHERE until < now()", &[])
                .await?;
            Ok(pruned)
        })
    }

    fn set_batch(&self, request_id: &str, batch: &str) -> Result<()> {
        let request_id = parse_uuid(request_id)?;
        let batch = batch.to_string();
        self.block_on(async move {
            let conn = self.pool.get().await?;
            conn.execute(
                "UPDATE pending_approvals SET batch = $2 WHERE request_id = $1 AND card IS NULL",
                &[&request_id, &batch],
            )
            .await
            .context("set_batch failed")?;
            Ok(())
        })
    }

    fn claim_card(
        &self,
        request_id: &str,
        batch: &str,
        proposed: &ApprovalCard,
    ) -> Result<ApprovalCard> {
        let request_id = parse_uuid(request_id)?;
        let batch = batch.to_string();
        let proposed_text = serde_json::to_string(proposed)?;
        let now = Utc::now();
        self.block_on(async move {
            let mut conn = self.pool.get().await?;
            let tx = conn.transaction().await?;
            tx.execute(
                "INSERT INTO approval_cards (batch, card, since, tried) VALUES ($1, $2, $3, $4)
                 ON CONFLICT (batch) DO NOTHING",
                &[&batch, &proposed_text, &proposed.since, &now],
            )
            .await?;
            let held: String = tx
                .query_one(
                    "SELECT card FROM approval_cards WHERE batch = $1 FOR UPDATE",
                    &[&batch],
                )
                .await?
                .try_get("card")?;
            let live = tx
                .query_opt(
                    "SELECT 1 FROM pending_approvals
                     WHERE batch = $1 AND status = 'pending' AND card IS NOT NULL LIMIT 1",
                    &[&batch],
                )
                .await?
                .is_some();
            let standing = match serde_json::from_str::<ApprovalCard>(&held) {
                Ok(standing) if live => standing,
                _ => {
                    tx.execute(
                        "UPDATE approval_cards SET card = $2, since = $3, posted = FALSE, tried = $4
                         WHERE batch = $1",
                        &[&batch, &proposed_text, &proposed.since, &now],
                    )
                    .await?;
                    proposed.clone()
                }
            };
            tx.execute(
                "UPDATE pending_approvals SET batch = $2, card = $3 WHERE request_id = $1",
                &[&request_id, &batch, &serde_json::to_string(&standing)?],
            )
            .await?;
            tx.commit().await.context("claim_card failed")?;
            Ok(standing)
        })
    }

    fn card_posted(&self, batch: &str, since: DateTime<Utc>) -> Result<()> {
        let batch = batch.to_string();
        self.block_on(async move {
            let conn = self.pool.get().await?;
            conn.execute(
                "UPDATE approval_cards SET posted = TRUE WHERE batch = $1 AND since = $2",
                &[&batch, &since],
            )
            .await
            .context("card_posted failed")?;
            Ok(())
        })
    }

    fn unposted_cards(
        &self,
        stale: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Result<Vec<(String, ApprovalCard)>> {
        self.block_on(async move {
            let conn = self.pool.get().await?;
            let rows = conn
                .query(
                    "UPDATE approval_cards c SET tried = $2
                     WHERE NOT c.posted AND c.tried < $1
                       AND EXISTS (SELECT 1 FROM pending_approvals p
                                   WHERE p.batch = c.batch AND p.status = 'pending'
                                     AND p.card IS NOT NULL)
                     RETURNING c.batch, c.card",
                    &[&stale, &now],
                )
                .await
                .context("unposted_cards failed")?;
            Ok(rows
                .iter()
                .filter_map(|row| {
                    let card: String = row.get("card");
                    serde_json::from_str(&card)
                        .ok()
                        .map(|card| (row.get("batch"), card))
                })
                .collect())
        })
    }

    fn in_batch(&self, batch: &str, approver: &str) -> Result<Vec<PendingApproval>> {
        let batch = batch.to_string();
        let approver = approver.to_string();
        self.block_on(async move {
            let conn = self.pool.get().await?;
            let sql = format!(
                "SELECT {SELECT_COLS} FROM pending_approvals
                 WHERE batch = $1
                   AND request_id IN (SELECT request_id FROM pending_approval_targets
                                      WHERE approver_id = $2)
                 ORDER BY created_at"
            );
            conn.query(&sql, &[&batch, &approver])
                .await?
                .iter()
                .map(row_to_approval)
                .collect()
        })
    }

    fn grant_trust(&self, trust: &Trust, until: DateTime<Utc>) -> Result<()> {
        let trust = trust.clone();
        self.block_on(async move {
            let conn = self.pool.get().await?;
            conn.execute(
                super::GRANT_TRUST,
                &[
                    &trust.person,
                    &trust.agent,
                    &trust.tool,
                    &trust.kept_connection(),
                    &until,
                    &Utc::now(),
                ],
            )
            .await
            .context("grant_trust failed")?;
            Ok(())
        })
    }

    fn trusted_until(&self, trust: &Trust, now: DateTime<Utc>) -> Result<Option<DateTime<Utc>>> {
        let trust = trust.clone();
        self.block_on(async move {
            let conn = self.pool.get().await?;
            let row = conn
                .query_opt(
                    "SELECT until FROM approval_trust
                     WHERE person = $1 AND agent = $2 AND tool = $3 AND connection = $4
                       AND until > $5",
                    &[
                        &trust.person,
                        &trust.agent,
                        &trust.tool,
                        &trust.kept_connection(),
                        &now,
                    ],
                )
                .await
                .context("trusted_until failed")?;
            Ok(row.map(|row| row.try_get("until")).transpose()?)
        })
    }
}

impl PostgresPendingApprovalStore {
    fn execute(&self, sql: &'static str, params: &[&str]) -> Result<usize> {
        let params: Vec<String> = params.iter().map(|p| p.to_string()).collect();
        self.block_on(async move {
            let conn = self.pool.get().await?;
            let bound: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = params
                .iter()
                .map(|p| p as &(dyn tokio_postgres::types::ToSql + Sync))
                .collect();
            Ok(usize::try_from(conn.execute(sql, &bound).await?).unwrap_or_default())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use workforce_postgres::test_support::with_test_pool;

    #[tokio::test(flavor = "multi_thread")]
    async fn resolved_requests_are_pruned_past_their_window() {
        with_test_pool(
            PostgresPendingApprovalStore::build_pool,
            |pool| async move {
                let store = PostgresPendingApprovalStore::with_pool(pool).await.unwrap();
                crate::approvals::store::prune_contract(store.as_ref());
            },
        )
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn what_waits_on_an_approver_is_their_pending_unexpired_requests() {
        with_test_pool(
            PostgresPendingApprovalStore::build_pool,
            |pool| async move {
                let store = PostgresPendingApprovalStore::with_pool(pool).await.unwrap();
                crate::approvals::store::pending_for_contract(store.as_ref());
            },
        )
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_ask_kept_reminded_is_reminded_once_per_reminder() {
        with_test_pool(
            PostgresPendingApprovalStore::build_pool,
            |pool| async move {
                let store = PostgresPendingApprovalStore::with_pool(pool).await.unwrap();
                crate::approvals::store::reminders_contract(store.as_ref());
            },
        )
        .await;
    }

    /// Two replicas share the rows: an answer on either settles the ask for
    /// both, and a reminder one sends the other doesn't.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_ask_is_settled_and_reminded_once_across_replicas() {
        with_test_pool(
            PostgresPendingApprovalStore::build_pool,
            |pool| async move {
                let one = PostgresPendingApprovalStore::with_pool(pool.clone())
                    .await
                    .unwrap();
                let other = PostgresPendingApprovalStore::with_pool(pool).await.unwrap();
                let asked = crate::approvals::store::asked_on_its_own;
                let (reminded, answered) = (asked(), asked());
                let expires = Utc::now() + chrono::Duration::hours(4);
                for asked in [&reminded, &answered] {
                    one.insert_core(asked, None, None, expires).unwrap();
                    one.keep(&asked.request_id, Kept::Reminded).unwrap();
                }
                assert!(one.claim_reminder(&reminded.request_id, 0, 1).unwrap());
                assert!(!other.claim_reminder(&reminded.request_id, 0, 1).unwrap());
                assert!(other
                    .claim(&answered.request_id, ApprovalOutcome::Approved, "alice")
                    .unwrap());
                assert!(!one
                    .claim(&answered.request_id, ApprovalOutcome::Denied, "bob")
                    .unwrap());
                assert_eq!(
                    one.get(&answered.request_id).unwrap().unwrap().status,
                    "approved"
                );
                let pending: Vec<String> = one
                    .reminded_pending(Utc::now())
                    .unwrap()
                    .into_iter()
                    .map(|(row, _)| row.request_id)
                    .collect();
                assert_eq!(pending, std::slice::from_ref(&reminded.request_id));
            },
        )
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_trust_stands_for_its_own_scope_until_it_lapses() {
        with_test_pool(
            PostgresPendingApprovalStore::build_pool,
            |pool| async move {
                let store = PostgresPendingApprovalStore::with_pool(pool).await.unwrap();
                crate::approvals::store::trust_contract(store.as_ref());
            },
        )
        .await;
    }

    /// A trust given on one replica is read on the other.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_trust_given_on_one_replica_stands_on_another() {
        with_test_pool(
            PostgresPendingApprovalStore::build_pool,
            |pool| async move {
                let one = PostgresPendingApprovalStore::with_pool(pool.clone())
                    .await
                    .unwrap();
                let other = PostgresPendingApprovalStore::with_pool(pool).await.unwrap();
                let trust = Trust {
                    person: "alice".into(),
                    agent: "robin".into(),
                    tool: "freeagent.bank_transaction_explanation_create".into(),
                    connection: None,
                };
                let now = Utc::now();
                let until = chrono::SubsecRound::trunc_subsecs(now, 0) + chrono::Duration::hours(3);
                one.grant_trust(&trust, until).unwrap();
                assert_eq!(other.trusted_until(&trust, now).unwrap(), Some(until));
            },
        )
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_batch_is_asked_on_one_card_at_a_time() {
        with_test_pool(
            PostgresPendingApprovalStore::build_pool,
            |pool| async move {
                let store = PostgresPendingApprovalStore::with_pool(pool).await.unwrap();
                crate::approvals::store::batches_contract(store.as_ref());
            },
        )
        .await;
    }

    /// Two replicas delivering the first requests of a batch at once open
    /// one card: the other joins it.
    #[tokio::test(flavor = "multi_thread")]
    async fn two_replicas_claiming_a_batch_at_once_open_one_card() {
        with_test_pool(
            PostgresPendingApprovalStore::build_pool,
            |pool| async move {
                let one = PostgresPendingApprovalStore::with_pool(pool.clone())
                    .await
                    .unwrap();
                let other = PostgresPendingApprovalStore::with_pool(pool).await.unwrap();
                let expires = Utc::now() + chrono::Duration::hours(1);
                for _ in 0..10 {
                    let [a, b] = [(); 2].map(|_| crate::approvals::store::asked_on_its_own());
                    for core in [&a, &b] {
                        one.insert_core(core, None, None, expires).unwrap();
                    }
                    let batch = uuid::Uuid::new_v4().to_string();
                    let claim = |store: Arc<PostgresPendingApprovalStore>, id: String| {
                        let batch = batch.clone();
                        tokio::spawn(async move {
                            let card = crate::approvals::store::card_for(store.as_ref(), &id);
                            store.claim_card(&id, &batch, &card).unwrap()
                        })
                    };
                    let (x, y) = tokio::join!(
                        claim(Arc::clone(&one), a.request_id.clone()),
                        claim(Arc::clone(&other), b.request_id.clone())
                    );
                    assert_eq!(x.unwrap(), y.unwrap(), "one card stands for the batch");
                }
                let later = Utc::now() + chrono::Duration::hours(1);
                let take = |store: Arc<PostgresPendingApprovalStore>| {
                    tokio::spawn(async move { store.unposted_cards(later, later).unwrap() })
                };
                let (x, y) = tokio::join!(take(Arc::clone(&one)), take(Arc::clone(&other)));
                let (x, y) = (x.unwrap(), y.unwrap());
                assert_eq!(x.len() + y.len(), 10, "each unposted card is taken once");
                assert!(x.iter().all(|card| !y.contains(card)));
            },
        )
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_asking_turns_guard_is_kept_on_its_row() {
        with_test_pool(
            PostgresPendingApprovalStore::build_pool,
            |pool| async move {
                let store = PostgresPendingApprovalStore::with_pool(pool).await.unwrap();
                crate::approvals::store::kept_scope_contract(store.as_ref());
            },
        )
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn identity_operations_reach_requests_and_approver_targets() {
        with_test_pool(
            PostgresPendingApprovalStore::build_pool,
            |pool| async move {
                let store = PostgresPendingApprovalStore::with_pool(pool).await.unwrap();
                crate::approvals::store::identity_operations_contract(store.as_ref());
            },
        )
        .await;
    }
}
