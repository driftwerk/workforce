//! Postgres backend for [`PairingStore`].
//!
//! Phase 4 of the multi-store migration roadmap (see
//! `docs/POSTGRES.md`). Mirrors every method of the SQLite backend at
//! [`crate::store::SqlitePairingStore`]. Selected at runtime via
//! `[pairing] backend = "postgres"` in `workforce.toml`.
//!
//! Tables live in the `pairing` Postgres schema. The pool is built
//! via [`PostgresPairingStore::build_pool`] which installs a
//! `post_create` hook that runs `SET search_path TO pairing, public`
//! on every new connection — so unqualified table names always
//! resolve regardless of which connection deadpool hands out.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use eyre::{Context, Result};
use tokio_postgres::Row;
use workforce_postgres::{
    MigrationRun, MigrationRunner, MigrationSet, PostgresConfig, PostgresError, PostgresPool,
};

use crate::invite::{self, DeviceInvite, InvitedJoin, JoinRefused, Standing, INVITE_KEPT_SECS};
use crate::store::{PairingRequestKind, PairingStore};
use crate::types::*;

mod embedded {
    refinery::embed_migrations!("migrations");
}

/// Postgres backend for the pairing store.
pub struct PostgresPairingStore {
    pool: PostgresPool,
}

impl PostgresPairingStore {
    /// Schema this store owns. All pairing tables live under it.
    pub const SCHEMA: &'static str = "pairing";

    /// Build a [`PostgresPool`] suitable for pairing queries: every
    /// connection it hands out has its `search_path` pinned to the
    /// pairing schema.
    pub fn build_pool(config: &PostgresConfig) -> Result<PostgresPool, PostgresError> {
        PostgresPool::from_config_with_session_init(
            &config.small(),
            &["SET search_path TO pairing, public"],
        )
    }

    /// Build a pool from config, run pending migrations, and return a
    /// ready-to-use store.
    pub async fn new(config: &PostgresConfig) -> Result<Arc<Self>> {
        let pool = Self::build_pool(config).context("building pairing pool")?;
        Self::with_pool(pool).await
    }

    /// Variant taking a pre-built pool. Caller must ensure the pool's
    /// `search_path` is pinned to the pairing schema.
    pub async fn with_pool(pool: PostgresPool) -> Result<Arc<Self>> {
        let migration_set = MigrationSet::new(
            Self::SCHEMA,
            Box::new(EmbeddedPairingMigrations) as Box<dyn MigrationRun>,
        );
        MigrationRunner::run(&pool, &[migration_set])
            .await
            .context("running pairing migrations")?;
        Ok(Arc::new(Self { pool }))
    }

    fn block_on<F, T>(&self, fut: F) -> Result<T>
    where
        F: std::future::Future<Output = Result<T>>,
    {
        tokio::task::block_in_place(|| tokio::runtime::Handle::current().block_on(fut))
    }
}

/// The advisory lock that serialises device-request admission across every
/// hub sharing the database, so concurrent requests can't overshoot a cap.
const DEVICE_ADMISSION_LOCK_KEY: i64 = 0x7061_6972_5f61_646d;

/// The seed of the advisory lock that serialises one person's joins across
/// every hub sharing the database.
const JOIN_LOCK_SEED: i64 = 0x7061_6972_5f6a_6f69;

async fn count_live_pending(
    client: &impl tokio_postgres::GenericClient,
    now: DateTime<Utc>,
) -> Result<usize> {
    let row = client
        .query_one(
            "SELECT
                (SELECT COUNT(*) FROM channel_pairing_requests WHERE status = 'pending' AND expires_at > $1) +
                (SELECT COUNT(*) FROM device_pairing_requests WHERE status = 'pending' AND expires_at > $1) +
                (SELECT COUNT(*) FROM node_pairing_requests WHERE status = 'pending' AND expires_at > $1)",
            &[&now],
        )
        .await?;
    Ok(row.get::<_, i64>(0) as usize)
}

async fn insert_device_request(
    client: &impl tokio_postgres::GenericClient,
    req: &DevicePairingRequest,
    requester: Option<&str>,
) -> Result<()> {
    let scopes = serde_json::to_value(&req.scopes)?;
    client
        .execute(
            "INSERT INTO device_pairing_requests
                (id, code, device_name, public_key, scopes, status,
                 created_at, expires_at, pending_token, client_id, identity_hint,
                 device_kind, requester)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)",
            &[
                &req.id,
                &req.code,
                &req.device_name,
                &req.public_key,
                &scopes,
                &req.status.as_str(),
                &req.created_at,
                &req.expires_at,
                &req.pending_token,
                &req.client_id,
                &req.identity_hint,
                &req.device_kind,
                &requester,
            ],
        )
        .await
        .context("insert device_pairing_requests")?;
    Ok(())
}

struct EmbeddedPairingMigrations;

#[async_trait::async_trait]
impl MigrationRun for EmbeddedPairingMigrations {
    async fn run(&self, client: &mut tokio_postgres::Client) -> Result<(), PostgresError> {
        workforce_postgres::run_embedded(embedded::migrations::runner(), client).await?;
        Ok(())
    }
}

// ─── Row mappers ───────────────────────────────────────────────────────

fn row_to_channel_request(row: &Row) -> Result<ChannelPairingRequest> {
    let status_str: String = row.try_get("status")?;
    Ok(ChannelPairingRequest {
        id: row.try_get("id")?,
        code: row.try_get("code")?,
        platform: row.try_get("platform")?,
        channel_id: row.try_get("channel_id")?,
        sender_id: row.try_get("sender_id")?,
        sender_name: row.try_get("sender_name")?,
        status: PairingStatus::parse(&status_str).unwrap_or(PairingStatus::Pending),
        created_at: row.try_get("created_at")?,
        expires_at: row.try_get("expires_at")?,
        approved_by: row.try_get("approved_by")?,
        approved_at: row.try_get("approved_at")?,
    })
}

fn row_to_allowlist(row: &Row) -> Result<ChannelAllowlistEntry> {
    Ok(ChannelAllowlistEntry {
        id: row.try_get("id")?,
        platform: row.try_get("platform")?,
        channel_id: row.try_get("channel_id")?,
        sender_id: row.try_get("sender_id")?,
        sender_name: row.try_get("sender_name")?,
        added_at: row.try_get("added_at")?,
        added_by: row.try_get("added_by")?,
    })
}

fn row_to_device_request(row: &Row) -> Result<DevicePairingRequest> {
    let status_str: String = row.try_get("status")?;
    let scopes_json: serde_json::Value = row.try_get("scopes")?;
    let scopes: Vec<String> = serde_json::from_value(scopes_json).unwrap_or_default();
    Ok(DevicePairingRequest {
        id: row.try_get("id")?,
        code: row.try_get("code")?,
        device_name: row.try_get("device_name")?,
        client_id: row.try_get("client_id")?,
        public_key: row.try_get("public_key")?,
        scopes,
        status: PairingStatus::parse(&status_str).unwrap_or(PairingStatus::Pending),
        created_at: row.try_get("created_at")?,
        expires_at: row.try_get("expires_at")?,
        approved_by: row.try_get("approved_by")?,
        approved_at: row.try_get("approved_at")?,
        pending_token: row.try_get("pending_token")?,
        identity_hint: row.try_get("identity_hint")?,
        device_kind: row.try_get("device_kind")?,
    })
}

fn row_to_approved_device(row: &Row) -> Result<ApprovedDevice> {
    let scopes_json: serde_json::Value = row.try_get("scopes")?;
    let scopes: Vec<String> = serde_json::from_value(scopes_json).unwrap_or_default();
    Ok(ApprovedDevice {
        id: row.try_get("id")?,
        device_name: row.try_get("device_name")?,
        client_id: row.try_get("client_id")?,
        scopes,
        token_hash: row.try_get("token_hash")?,
        created_at: row.try_get("created_at")?,
        last_used: row.try_get("last_used")?,
        revoked: row.try_get("revoked")?,
        expires_at: row.try_get("expires_at")?,
        let_in: LetIn::of(row.try_get("let_in_by")?, row.try_get("let_in_for")?),
    })
}

async fn put_device(
    client: &impl tokio_postgres::GenericClient,
    device: &ApprovedDevice,
) -> Result<()> {
    let scopes = serde_json::to_value(&device.scopes)?;
    client
        .execute(
            "INSERT INTO approved_devices
            (id, device_name, scopes, token_hash, created_at, revoked,
             expires_at, client_id, let_in_by, let_in_for)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
         ON CONFLICT (id) DO UPDATE SET
            device_name = EXCLUDED.device_name,
            scopes = EXCLUDED.scopes,
            token_hash = EXCLUDED.token_hash,
            prev_token_hash = NULL,
            created_at = EXCLUDED.created_at,
            revoked = EXCLUDED.revoked,
            revoked_at = NULL,
            expires_at = EXCLUDED.expires_at,
            client_id = EXCLUDED.client_id,
            let_in_by = EXCLUDED.let_in_by,
            let_in_for = EXCLUDED.let_in_for",
            &[
                &device.id,
                &device.device_name,
                &scopes,
                &device.token_hash,
                &device.created_at,
                &device.revoked,
                &device.expires_at,
                &device.client_id,
                &device.let_in.as_ref().map(|l| &l.by),
                &device.let_in.as_ref().map(|l| &l.key),
            ],
        )
        .await
        .context("upsert approved_devices")?;
    Ok(())
}

fn row_to_invite(row: &Row) -> Result<DeviceInvite> {
    let client: Option<String> = row.try_get("client_id")?;
    Ok(DeviceInvite {
        secret_hash: row.try_get("secret_hash")?,
        let_in: LetIn {
            by: row.try_get("let_in_by")?,
            key: row.try_get("let_in_for")?,
        },
        expires_at: row.try_get("expires_at")?,
        joined: client.zip(row.try_get("device_id")?),
        person: row.try_get("person_id")?,
    })
}

/// The invitation for `secret_hash`, held until the transaction `client` is
/// in ends, when it is in one.
async fn read_invite(
    client: &impl tokio_postgres::GenericClient,
    secret_hash: &str,
) -> Result<Option<DeviceInvite>> {
    let row = client
        .query_opt(
            "SELECT secret_hash, let_in_by, let_in_for, expires_at, client_id, device_id,
                    person_id
             FROM device_invites WHERE secret_hash = $1 FOR UPDATE",
            &[&secret_hash],
        )
        .await?;
    row.as_ref().map(row_to_invite).transpose()
}

/// The approved devices `filter` picks by its one parameter.
async fn devices_where(
    client: &impl tokio_postgres::GenericClient,
    filter: &str,
    by: &(dyn tokio_postgres::types::ToSql + Sync),
) -> Result<Vec<ApprovedDevice>> {
    let rows = client
        .query(
            &format!(
                "SELECT {DEVICE_COLUMNS} FROM {DEVICES}
                 WHERE NOT revoked AND {filter} ORDER BY created_at DESC"
            ),
            &[by],
        )
        .await?;
    rows.iter().map(row_to_approved_device).collect()
}

fn row_to_node_request(row: &Row) -> Result<NodePairingRequest> {
    let status_str: String = row.try_get("status")?;
    let caps_json: serde_json::Value = row.try_get("capabilities")?;
    let capabilities: Vec<String> = serde_json::from_value(caps_json).unwrap_or_default();
    Ok(NodePairingRequest {
        id: row.try_get("id")?,
        code: row.try_get("code")?,
        node_id: row.try_get("node_id")?,
        node_name: row.try_get("node_name")?,
        node_type: row.try_get("node_type")?,
        capabilities,
        status: PairingStatus::parse(&status_str).unwrap_or(PairingStatus::Pending),
        created_at: row.try_get("created_at")?,
        expires_at: row.try_get("expires_at")?,
        approved_by: row.try_get("approved_by")?,
        approved_at: row.try_get("approved_at")?,
    })
}

// ─── PairingStore impl ─────────────────────────────────────────────────

impl PairingStore for PostgresPairingStore {
    // ---- Channel pairing ----

    fn create_channel_request(&self, req: &ChannelPairingRequest) -> Result<()> {
        let req = req.clone();
        self.block_on(async move {
            let conn = self.pool.get().await?;
            conn.execute(
                "INSERT INTO channel_pairing_requests
                    (id, code, platform, channel_id, sender_id, sender_name,
                     status, created_at, expires_at)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
                &[
                    &req.id,
                    &req.code,
                    &req.platform,
                    &req.channel_id,
                    &req.sender_id,
                    &req.sender_name,
                    &req.status.as_str(),
                    &req.created_at,
                    &req.expires_at,
                ],
            )
            .await
            .context("insert channel_pairing_requests")?;
            Ok(())
        })
    }

    fn get_channel_request_by_code(&self, code: &str) -> Result<Option<ChannelPairingRequest>> {
        let code = code.to_string();
        self.block_on(async move {
            let conn = self.pool.get().await?;
            let row = conn
                .query_opt(
                    "SELECT id, code, platform, channel_id, sender_id, sender_name,
                            status, created_at, expires_at, approved_by, approved_at
                     FROM channel_pairing_requests WHERE code = $1",
                    &[&code],
                )
                .await?;
            row.as_ref().map(row_to_channel_request).transpose()
        })
    }

    fn list_pending_channel_requests(&self) -> Result<Vec<ChannelPairingRequest>> {
        self.block_on(async move {
            let conn = self.pool.get().await?;
            let rows = conn
                .query(
                    "SELECT id, code, platform, channel_id, sender_id, sender_name,
                            status, created_at, expires_at, approved_by, approved_at
                     FROM channel_pairing_requests WHERE status = 'pending'
                     ORDER BY created_at DESC",
                    &[],
                )
                .await?;
            rows.iter().map(row_to_channel_request).collect()
        })
    }

    fn update_channel_request_status(
        &self,
        id: &str,
        status: PairingStatus,
        approved_by: Option<&str>,
    ) -> Result<()> {
        let id = id.to_string();
        let approved_by = approved_by.map(|s| s.to_string());
        self.block_on(async move {
            let conn = self.pool.get().await?;
            let approved_at: Option<DateTime<Utc>> = if status == PairingStatus::Approved {
                Some(Utc::now())
            } else {
                None
            };
            conn.execute(
                "UPDATE channel_pairing_requests
                 SET status = $1, approved_by = $2, approved_at = $3
                 WHERE id = $4",
                &[&status.as_str(), &approved_by, &approved_at, &id],
            )
            .await?;
            Ok(())
        })
    }

    fn is_sender_allowed(&self, platform: &str, sender_id: &str) -> Result<bool> {
        let platform = platform.to_string();
        let sender_id = sender_id.to_string();
        self.block_on(async move {
            let conn = self.pool.get().await?;
            let row = conn
                .query_one(
                    "SELECT COUNT(*)::BIGINT FROM channel_allowlist
                     WHERE platform = $1 AND sender_id = $2",
                    &[&platform, &sender_id],
                )
                .await?;
            Ok(row.get::<_, i64>(0) > 0)
        })
    }

    fn add_to_allowlist(&self, entry: &ChannelAllowlistEntry) -> Result<()> {
        let entry = entry.clone();
        self.block_on(async move {
            let conn = self.pool.get().await?;
            conn.execute(
                "INSERT INTO channel_allowlist
                    (id, platform, channel_id, sender_id, sender_name, added_at, added_by)
                 VALUES ($1, $2, $3, $4, $5, $6, $7)
                 ON CONFLICT (platform, sender_id) DO UPDATE SET
                    id = EXCLUDED.id,
                    channel_id = EXCLUDED.channel_id,
                    sender_name = EXCLUDED.sender_name,
                    added_at = EXCLUDED.added_at,
                    added_by = EXCLUDED.added_by",
                &[
                    &entry.id,
                    &entry.platform,
                    &entry.channel_id,
                    &entry.sender_id,
                    &entry.sender_name,
                    &entry.added_at,
                    &entry.added_by,
                ],
            )
            .await
            .context("upsert channel_allowlist")?;
            Ok(())
        })
    }

    fn remove_from_allowlist(&self, platform: &str, sender_id: &str) -> Result<bool> {
        let platform = platform.to_string();
        let sender_id = sender_id.to_string();
        self.block_on(async move {
            let conn = self.pool.get().await?;
            let n = conn
                .execute(
                    "DELETE FROM channel_allowlist WHERE platform = $1 AND sender_id = $2",
                    &[&platform, &sender_id],
                )
                .await?;
            Ok(n > 0)
        })
    }

    fn list_allowlist(&self, platform: Option<&str>) -> Result<Vec<ChannelAllowlistEntry>> {
        let platform = platform.map(|s| s.to_string());
        self.block_on(async move {
            let conn = self.pool.get().await?;
            let rows = if let Some(p) = platform {
                conn.query(
                    "SELECT id, platform, channel_id, sender_id, sender_name, added_at, added_by
                     FROM channel_allowlist WHERE platform = $1
                     ORDER BY added_at DESC",
                    &[&p],
                )
                .await?
            } else {
                conn.query(
                    "SELECT id, platform, channel_id, sender_id, sender_name, added_at, added_by
                     FROM channel_allowlist
                     ORDER BY added_at DESC",
                    &[],
                )
                .await?
            };
            rows.iter().map(row_to_allowlist).collect()
        })
    }

    fn expire_stale_requests(&self, cutoff: DateTime<Utc>) -> Result<usize> {
        self.block_on(async move {
            let conn = self.pool.get().await?;
            let c = conn
                .execute(
                    "UPDATE channel_pairing_requests SET status = 'expired'
                     WHERE status = 'pending' AND expires_at < $1",
                    &[&cutoff],
                )
                .await?;
            let d = conn
                .execute(
                    "UPDATE device_pairing_requests SET status = 'expired', requester = NULL
                     WHERE status = 'pending' AND expires_at < $1",
                    &[&cutoff],
                )
                .await?;
            let n = conn
                .execute(
                    "UPDATE node_pairing_requests SET status = 'expired'
                     WHERE status = 'pending' AND expires_at < $1",
                    &[&cutoff],
                )
                .await?;
            // A token nobody collected in time goes too.
            let collect_by = cutoff - chrono::Duration::seconds(PENDING_TOKEN_TTL_SECS);
            conn.execute(
                "UPDATE device_pairing_requests SET pending_token = NULL
                 WHERE pending_token IS NOT NULL AND (approved_at IS NULL OR approved_at < $1)",
                &[&collect_by],
            )
            .await?;
            Ok((c + d + n) as usize)
        })
    }

    fn count_pending(&self, now: DateTime<Utc>) -> Result<usize> {
        self.block_on(async move { count_live_pending(&**self.pool.get().await?, now).await })
    }

    // ---- Device pairing ----

    fn create_device_request(&self, req: &DevicePairingRequest) -> Result<()> {
        let req = req.clone();
        self.block_on(
            async move { insert_device_request(&**self.pool.get().await?, &req, None).await },
        )
    }

    fn admit_device_request(
        &self,
        req: &DevicePairingRequest,
        requester: Option<&str>,
        caps: PendingCaps,
    ) -> Result<Result<(), PairingRefused>> {
        let req = req.clone();
        let requester = requester.map(str::to_string);
        self.block_on(async move {
            let mut conn = self.pool.get().await?;
            let tx = conn.transaction().await?;
            tx.execute(
                "SELECT pg_advisory_xact_lock($1)",
                &[&DEVICE_ADMISSION_LOCK_KEY],
            )
            .await?;
            if let Some(requester) = &requester {
                let held: i64 = tx
                    .query_one(
                        "SELECT COUNT(*) FROM device_pairing_requests
                         WHERE requester = $1 AND status = 'pending' AND expires_at > $2",
                        &[requester, &req.created_at],
                    )
                    .await?
                    .get(0);
                if held as usize >= caps.per_requester {
                    return Ok(Err(PairingRefused::RequesterFull));
                }
            }
            if count_live_pending(&*tx, req.created_at).await? >= caps.total {
                return Ok(Err(PairingRefused::HubFull));
            }
            insert_device_request(&*tx, &req, requester.as_deref()).await?;
            tx.commit().await?;
            Ok(Ok(()))
        })
    }

    fn get_device_request_by_code(&self, code: &str) -> Result<Option<DevicePairingRequest>> {
        let code = code.to_string();
        self.block_on(async move {
            let conn = self.pool.get().await?;
            let row = conn
                .query_opt(
                    "SELECT id, code, device_name, public_key, scopes, status,
                            created_at, expires_at, approved_by, approved_at,
                            pending_token, client_id, identity_hint, device_kind
                     FROM device_pairing_requests WHERE code = $1",
                    &[&code],
                )
                .await?;
            row.as_ref().map(row_to_device_request).transpose()
        })
    }

    fn list_pending_device_requests(&self) -> Result<Vec<DevicePairingRequest>> {
        self.block_on(async move {
            let conn = self.pool.get().await?;
            let rows = conn
                .query(
                    "SELECT id, code, device_name, public_key, scopes, status,
                            created_at, expires_at, approved_by, approved_at,
                            pending_token, client_id, identity_hint, device_kind
                     FROM device_pairing_requests WHERE status = 'pending'
                     ORDER BY created_at DESC",
                    &[],
                )
                .await?;
            rows.iter().map(row_to_device_request).collect()
        })
    }

    fn update_device_request_status(
        &self,
        id: &str,
        status: PairingStatus,
        approved_by: Option<&str>,
    ) -> Result<()> {
        let id = id.to_string();
        let approved_by = approved_by.map(|s| s.to_string());
        self.block_on(async move {
            let conn = self.pool.get().await?;
            let approved_at: Option<DateTime<Utc>> = if status == PairingStatus::Approved {
                Some(Utc::now())
            } else {
                None
            };
            conn.execute(
                "UPDATE device_pairing_requests
                 SET status = $1, approved_by = $2, approved_at = $3, requester = NULL
                 WHERE id = $4",
                &[&status.as_str(), &approved_by, &approved_at, &id],
            )
            .await?;
            Ok(())
        })
    }

    fn claim_device_request(&self, id: &str, approved_by: &str) -> Result<bool> {
        let id = id.to_string();
        let approved_by = approved_by.to_string();
        self.block_on(async move {
            let conn = self.pool.get().await?;
            let changed = conn
                .execute(
                    "UPDATE device_pairing_requests
                     SET status = 'approved', approved_by = $1, approved_at = $2, requester = NULL
                     WHERE id = $3 AND status = 'pending'",
                    &[&approved_by, &Utc::now(), &id],
                )
                .await?;
            Ok(changed == 1)
        })
    }

    fn register_device(&self, device: &ApprovedDevice) -> Result<()> {
        let device = device.clone();
        self.block_on(async move { put_device(&**self.pool.get().await?, &device).await })
    }

    fn repair_device(&self, device: &ApprovedDevice) -> Result<bool> {
        let device = device.clone();
        self.block_on(async move {
            let conn = self.pool.get().await?;
            let scopes = serde_json::to_value(&device.scopes)?;
            let changed = conn
                .execute(
                    "UPDATE approved_devices
                     SET device_name = $2, scopes = $3, token_hash = $4, prev_token_hash = NULL,
                         created_at = $5, last_used = NULL, expires_at = $6, client_id = $7,
                         let_in_by = $8, let_in_for = $9
                     WHERE id = $1 AND NOT revoked",
                    &[
                        &device.id,
                        &device.device_name,
                        &scopes,
                        &device.token_hash,
                        &device.created_at,
                        &device.expires_at,
                        &device.client_id,
                        &device.let_in.as_ref().map(|l| &l.by),
                        &device.let_in.as_ref().map(|l| &l.key),
                    ],
                )
                .await
                .context("repair approved_devices")?;
            Ok(changed == 1)
        })
    }

    fn get_device_by_id(&self, id: &str) -> Result<Option<ApprovedDevice>> {
        let id = id.to_string();
        self.block_on(async move {
            let conn = self.pool.get().await?;
            let row = conn
                .query_opt(
                    &format!(
                        "SELECT {DEVICE_COLUMNS} FROM {DEVICES}
                     WHERE id = $1"
                    ),
                    &[&id],
                )
                .await?;
            row.as_ref().map(row_to_approved_device).transpose()
        })
    }

    fn validate_device_token_hash(
        &self,
        token_hash: &str,
    ) -> Result<Option<(ApprovedDevice, TokenMatch)>> {
        let token_hash_owned = token_hash.to_string();
        let device = self.block_on(async move {
            let conn = self.pool.get().await?;
            let row = conn
                .query_opt(
                    &format!(
                        "SELECT {DEVICE_COLUMNS} FROM {DEVICES}
                     WHERE (token_hash = $1 OR prev_token_hash = $1) AND NOT revoked"
                    ),
                    &[&token_hash_owned],
                )
                .await?;
            row.as_ref().map(row_to_approved_device).transpose()
        })?;
        Ok(device.map(|d| {
            let kind = if d.token_hash == token_hash {
                TokenMatch::Current
            } else {
                TokenMatch::Previous
            };
            (d, kind)
        }))
    }

    fn revoke_device(&self, id: &str) -> Result<()> {
        let id = id.to_string();
        self.block_on(async move {
            let mut conn = self.pool.get().await?;
            let tx = conn.transaction().await?;
            tx.execute(
                "UPDATE device_invites SET expires_at = $2
                 WHERE expires_at > $2 AND let_in_for =
                   (SELECT let_in_for FROM approved_devices WHERE id = $1)",
                &[&id, &invite::closed_at()],
            )
            .await?;
            tx.execute(
                "UPDATE approved_devices SET revoked = TRUE, revoked_at = clock_timestamp()
                 WHERE id = $1",
                &[&id],
            )
            .await?;
            tx.commit().await?;
            Ok(())
        })
    }

    fn revoke_let_in_by(&self, id: &str) -> Result<usize> {
        let id = id.to_string();
        self.block_on(async move {
            let mut conn = self.pool.get().await?;
            let tx = conn.transaction().await?;
            tx.execute(
                "UPDATE device_invites SET expires_at = $2
                 WHERE let_in_by = $1 AND expires_at > $2",
                &[&id, &invite::closed_at()],
            )
            .await?;
            let revoked = tx
                .execute(
                    "UPDATE approved_devices SET revoked = TRUE
                     WHERE let_in_by = $1 AND NOT revoked",
                    &[&id],
                )
                .await?;
            tx.commit().await?;
            Ok(revoked as usize)
        })
    }

    fn revoke_let_in_as(&self, by: &[String], key: &str) -> Result<usize> {
        let (by, key) = (by.to_vec(), key.to_string());
        self.block_on(async move {
            let mut conn = self.pool.get().await?;
            let tx = conn.transaction().await?;
            tx.execute(
                "UPDATE device_invites SET expires_at = $3
                 WHERE let_in_by = ANY($1) AND let_in_for = $2 AND expires_at > $3",
                &[&by, &key, &invite::closed_at()],
            )
            .await?;
            let revoked = tx
                .execute(
                    "UPDATE approved_devices SET revoked = TRUE
                     WHERE let_in_by = ANY($1) AND let_in_for = $2 AND NOT revoked",
                    &[&by, &key],
                )
                .await?;
            tx.commit().await?;
            Ok(revoked as usize)
        })
    }

    fn name_client(&self, id: &str, client_id: &str) -> Result<bool> {
        let (id, client_id) = (id.to_string(), client_id.to_string());
        self.block_on(async move {
            let conn = self.pool.get().await?;
            let named = conn
                .execute(
                    "UPDATE approved_devices SET client_id = $2
                     WHERE id = $1 AND client_id IS NULL AND NOT EXISTS
                       (SELECT 1 FROM approved_devices WHERE client_id = $2 AND NOT revoked)",
                    &[&id, &client_id],
                )
                .await?;
            Ok(named == 1)
        })
    }

    fn keep_invite(
        &self,
        invite: &DeviceInvite,
        now: DateTime<Utc>,
    ) -> Result<Option<DateTime<Utc>>> {
        let invite = invite.clone();
        self.block_on(async move {
            let mut conn = self.pool.get().await?;
            let tx = conn.transaction().await?;
            tx.execute(
                "DELETE FROM device_invites WHERE expires_at < $1",
                &[&(now - chrono::Duration::seconds(INVITE_KEPT_SECS))],
            )
            .await?;
            let added = tx
                .execute(
                    "INSERT INTO device_invites (secret_hash, let_in_by, let_in_for, expires_at, person_id)
                     VALUES ($1, $2, $3, $4, $5) ON CONFLICT (secret_hash) DO NOTHING",
                    &[
                        &invite.secret_hash,
                        &invite.let_in.by,
                        &invite.let_in.key,
                        &invite.expires_at,
                        &invite.person,
                    ],
                )
                .await?;
            let kept = match added {
                1 => Some(invite.expires_at),
                _ => read_invite(&*tx, &invite.secret_hash)
                    .await?
                    .filter(|held| held.still(&invite, now))
                    .map(|held| held.expires_at),
            };
            tx.commit().await?;
            Ok(kept)
        })
    }

    fn get_invite(&self, secret_hash: &str) -> Result<Option<DeviceInvite>> {
        let secret_hash = secret_hash.to_string();
        self.block_on(async move { read_invite(&**self.pool.get().await?, &secret_hash).await })
    }

    fn join_invited(&self, join: &InvitedJoin) -> Result<Result<ApprovedDevice, JoinRefused>> {
        let join = join.clone();
        self.block_on(async move {
            let mut conn = self.pool.get().await?;
            let tx = conn.transaction().await?;
            tx.execute(
                "SELECT pg_advisory_xact_lock(hashtextextended($1, $2))",
                &[&join.person.id, &JOIN_LOCK_SEED],
            )
            .await?;
            let invite = read_invite(&*tx, &join.secret_hash).await?;
            let inviter = match &invite {
                Some(invite) => devices_where(&*tx, "id = $1", &invite.let_in.by).await?,
                None => Vec::new(),
            };
            // Held before it is read: it stays as read until the join is done.
            tx.execute(
                "SELECT 1 FROM approved_devices WHERE client_id = $1 FOR UPDATE",
                &[&join.client_id],
            )
            .await?;
            let same_client = devices_where(&*tx, "client_id = $1", &join.client_id).await?;
            let was_revoked = tx
                .query_one(
                    "SELECT EXISTS (SELECT 1 FROM approved_devices, device_invites
                     WHERE secret_hash = $1 AND approved_devices.client_id = $2
                       AND revoked_at >= invited_at)",
                    &[&join.secret_hash, &join.client_id],
                )
                .await?
                .try_get(0)?;
            let let_in = devices_where(&*tx, "let_in_by = ANY($1)", &join.person.devices).await?;
            let standing = Standing {
                invite,
                inviter: inviter.into_iter().next(),
                same_client: same_client.into_iter().next(),
                was_revoked,
                let_in,
            };
            let joining = match invite::decide(&join, standing) {
                Ok(joining) => joining,
                Err(refused) => return Ok(Err(refused)),
            };
            tx.execute(
                "UPDATE approved_devices SET revoked = TRUE WHERE id = ANY($1)",
                &[&joining.replaces],
            )
            .await?;
            put_device(&*tx, &joining.device).await?;
            tx.execute(
                "UPDATE device_invites SET client_id = $2, device_id = $3 WHERE secret_hash = $1",
                &[&join.secret_hash, &join.client_id, &joining.device.id],
            )
            .await?;
            tx.commit().await?;
            Ok(Ok(joining.device))
        })
    }

    fn normalize_device_scopes(&self, canonical: &[String]) -> Result<usize> {
        let canonical = canonical.to_vec();
        self.block_on(async move {
            let conn = self.pool.get().await?;
            let scopes = serde_json::to_value(&canonical)?;
            let devices = conn
                .execute(
                    "UPDATE approved_devices SET scopes = $1 WHERE revoked = FALSE AND scopes <> $1",
                    &[&scopes],
                )
                .await?;
            // Pending requests are healed too: approval mints a device from the
            // request's stored scopes, so a request that pre-dates this rule must
            // not grant a stale surface when an operator approves it post-restart.
            let pending = conn
                .execute(
                    "UPDATE device_pairing_requests SET scopes = $1 WHERE status = 'pending' AND scopes <> $1",
                    &[&scopes],
                )
                .await?;
            Ok((devices + pending) as usize)
        })
    }

    fn list_devices(&self) -> Result<Vec<ApprovedDevice>> {
        self.block_on(async move {
            let conn = self.pool.get().await?;
            let rows = conn
                .query(
                    &format!(
                        "SELECT {DEVICE_COLUMNS} FROM {DEVICES}
                     WHERE expires_at IS NULL OR expires_at > NOW()
                     ORDER BY created_at DESC"
                    ),
                    &[],
                )
                .await?;
            rows.iter().map(row_to_approved_device).collect()
        })
    }

    fn update_device_last_used(&self, id: &str) -> Result<()> {
        let id = id.to_string();
        self.block_on(async move {
            let conn = self.pool.get().await?;
            let now = Utc::now();
            conn.execute(
                "UPDATE approved_devices SET last_used = $1 WHERE id = $2",
                &[&now, &id],
            )
            .await?;
            Ok(())
        })
    }

    fn rotate_device_token(
        &self,
        id: &str,
        new_token_hash: &str,
        new_expires_at: Option<DateTime<Utc>>,
    ) -> Result<()> {
        let id = id.to_string();
        let new_token_hash = new_token_hash.to_string();
        self.block_on(async move {
            let conn = self.pool.get().await?;
            let n = conn
                .execute(
                    "UPDATE approved_devices
                     SET prev_token_hash = token_hash,
                         token_hash = $1,
                         expires_at = $2
                     WHERE id = $3 AND revoked = FALSE",
                    &[&new_token_hash, &new_expires_at, &id],
                )
                .await?;
            if n == 0 {
                return Err(eyre::eyre!("Device not found or already revoked: {id}"));
            }
            Ok(())
        })
    }

    fn set_device_pending_token(&self, id: &str, token: &str) -> Result<()> {
        let id = id.to_string();
        let token = token.to_string();
        self.block_on(async move {
            let conn = self.pool.get().await?;
            conn.execute(
                "UPDATE device_pairing_requests SET pending_token = $1 WHERE id = $2",
                &[&token, &id],
            )
            .await?;
            Ok(())
        })
    }

    fn clear_device_pending_token(&self, id: &str) -> Result<()> {
        let id = id.to_string();
        self.block_on(async move {
            let conn = self.pool.get().await?;
            conn.execute(
                "UPDATE device_pairing_requests SET pending_token = NULL WHERE id = $1",
                &[&id],
            )
            .await?;
            Ok(())
        })
    }

    fn take_device_pending_token(&self, id: &str) -> Result<Option<String>> {
        let id = id.to_string();
        self.block_on(async move {
            let conn = self.pool.get().await?;
            // The old value, from the row as this statement locked it.
            let row = conn
                .query_opt(
                    "UPDATE device_pairing_requests AS r SET pending_token = NULL
                     FROM (SELECT id, pending_token FROM device_pairing_requests
                           WHERE id = $1 AND pending_token IS NOT NULL FOR UPDATE) AS old
                     WHERE r.id = old.id AND r.pending_token IS NOT NULL
                     RETURNING old.pending_token",
                    &[&id],
                )
                .await?;
            Ok(row.map(|r| r.get::<_, String>(0)))
        })
    }

    fn find_device_by_client_id(&self, client_id: &str) -> Result<Option<ApprovedDevice>> {
        let client_id = client_id.to_string();
        self.block_on(async move {
            let conn = self.pool.get().await?;
            let row = conn
                .query_opt(
                    &format!(
                        "SELECT {DEVICE_COLUMNS} FROM {DEVICES}
                     WHERE client_id = $1 AND NOT revoked
                     ORDER BY created_at DESC LIMIT 1"
                    ),
                    &[&client_id],
                )
                .await?;
            row.as_ref().map(row_to_approved_device).transpose()
        })
    }

    // ---- Node pairing ----

    fn create_node_request(&self, req: &NodePairingRequest) -> Result<()> {
        let req = req.clone();
        self.block_on(async move {
            let conn = self.pool.get().await?;
            let caps = serde_json::to_value(&req.capabilities)?;
            conn.execute(
                "INSERT INTO node_pairing_requests
                    (id, code, node_id, node_name, node_type, capabilities,
                     status, created_at, expires_at)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
                &[
                    &req.id,
                    &req.code,
                    &req.node_id,
                    &req.node_name,
                    &req.node_type,
                    &caps,
                    &req.status.as_str(),
                    &req.created_at,
                    &req.expires_at,
                ],
            )
            .await
            .context("insert node_pairing_requests")?;
            Ok(())
        })
    }

    fn get_node_request_by_code(&self, code: &str) -> Result<Option<NodePairingRequest>> {
        let code = code.to_string();
        self.block_on(async move {
            let conn = self.pool.get().await?;
            let row = conn
                .query_opt(
                    "SELECT id, code, node_id, node_name, node_type, capabilities,
                            status, created_at, expires_at, approved_by, approved_at
                     FROM node_pairing_requests WHERE code = $1",
                    &[&code],
                )
                .await?;
            row.as_ref().map(row_to_node_request).transpose()
        })
    }

    fn list_pending_node_requests(&self) -> Result<Vec<NodePairingRequest>> {
        self.block_on(async move {
            let conn = self.pool.get().await?;
            let rows = conn
                .query(
                    "SELECT id, code, node_id, node_name, node_type, capabilities,
                            status, created_at, expires_at, approved_by, approved_at
                     FROM node_pairing_requests WHERE status = 'pending'
                     ORDER BY created_at DESC",
                    &[],
                )
                .await?;
            rows.iter().map(row_to_node_request).collect()
        })
    }

    fn update_node_request_status(
        &self,
        id: &str,
        status: PairingStatus,
        approved_by: Option<&str>,
    ) -> Result<()> {
        let id = id.to_string();
        let approved_by = approved_by.map(|s| s.to_string());
        self.block_on(async move {
            let conn = self.pool.get().await?;
            let approved_at: Option<DateTime<Utc>> = if status == PairingStatus::Approved {
                Some(Utc::now())
            } else {
                None
            };
            conn.execute(
                "UPDATE node_pairing_requests
                 SET status = $1, approved_by = $2, approved_at = $3
                 WHERE id = $4",
                &[&status.as_str(), &approved_by, &approved_at, &id],
            )
            .await?;
            Ok(())
        })
    }

    fn is_node_approved(&self, node_id: &str) -> Result<bool> {
        let node_id = node_id.to_string();
        self.block_on(async move {
            let conn = self.pool.get().await?;
            let row = conn
                .query_one(
                    "SELECT COUNT(*)::BIGINT FROM node_pairing_requests
                     WHERE node_id = $1 AND status = 'approved'",
                    &[&node_id],
                )
                .await?;
            Ok(row.get::<_, i64>(0) > 0)
        })
    }

    // ---- Generic code lookup ----

    fn get_any_request_by_code(&self, code: &str) -> Result<Option<PairingRequestKind>> {
        if let Some(r) = self.get_channel_request_by_code(code)? {
            return Ok(Some(PairingRequestKind::Channel(r)));
        }
        if let Some(r) = self.get_device_request_by_code(code)? {
            return Ok(Some(PairingRequestKind::Device(r)));
        }
        if let Some(r) = self.get_node_request_by_code(code)? {
            return Ok(Some(PairingRequestKind::Node(r)));
        }
        Ok(None)
    }
}

// ─── Parity tests against embedded Postgres ────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;
    use workforce_postgres::test_support::{now_micros, with_test_pool};

    async fn with_embedded_pg<F, Fut>(test: F)
    where
        F: FnOnce(Arc<PostgresPairingStore>) -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        with_test_pool(PostgresPairingStore::build_pool, |pool| async move {
            let store = PostgresPairingStore::with_pool(pool)
                .await
                .expect("construct store");
            test(store).await;
        })
        .await;
    }

    fn make_channel_request(code: &str, sender_id: &str) -> ChannelPairingRequest {
        let now = now_micros();
        ChannelPairingRequest {
            id: uuid::Uuid::new_v4().to_string(),
            code: code.to_string(),
            platform: "slack".to_string(),
            channel_id: "C123".to_string(),
            sender_id: sender_id.to_string(),
            sender_name: "Test User".to_string(),
            status: PairingStatus::Pending,
            created_at: now,
            expires_at: now + Duration::minutes(15),
            approved_by: None,
            approved_at: None,
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn parity_channel_pairing_roundtrip() {
        with_embedded_pg(|store| async move {
            let s: Arc<dyn PairingStore> = store;

            let req = make_channel_request("ABCD1234", "U001");
            s.create_channel_request(&req).unwrap();

            let found = s
                .get_channel_request_by_code("ABCD1234")
                .unwrap()
                .expect("found");
            assert_eq!(found.sender_id, "U001");
            assert_eq!(found.status, PairingStatus::Pending);
            assert_eq!(s.list_pending_channel_requests().unwrap().len(), 1);

            s.update_channel_request_status(&req.id, PairingStatus::Approved, Some("admin"))
                .unwrap();
            let after = s.get_channel_request_by_code("ABCD1234").unwrap().unwrap();
            assert_eq!(after.status, PairingStatus::Approved);
            assert_eq!(after.approved_by.as_deref(), Some("admin"));
            assert!(after.approved_at.is_some());
            assert_eq!(s.list_pending_channel_requests().unwrap().len(), 0);
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn parity_device_requests_keep_their_identity_hint_and_kind() {
        with_embedded_pg(|store| async move {
            crate::store::device_request_contract(store.as_ref());
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn parity_device_requests_are_admitted_under_their_caps() {
        with_embedded_pg(|store| async move {
            crate::store::device_admission_contract(store.as_ref());
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn parity_device_requests_asked_for_at_once_stay_under_their_caps() {
        with_embedded_pg(|store| async move {
            crate::store::concurrent_admission_contract(store).await;
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn parity_settled_device_requests_forget_their_requester() {
        with_embedded_pg(|store| async move {
            crate::store::settled_requests_forget_their_requester(store.as_ref(), || {
                store
                    .block_on(async {
                        let conn = store.pool.get().await?;
                        let row = conn
                            .query_one(
                                "SELECT COUNT(*) FROM device_pairing_requests
                                 WHERE requester IS NOT NULL",
                                &[],
                            )
                            .await?;
                        Ok(row.get::<_, i64>(0))
                    })
                    .unwrap()
            });
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn parity_allowlist_operations() {
        with_embedded_pg(|store| async move {
            let s: Arc<dyn PairingStore> = store;

            assert!(!s.is_sender_allowed("slack", "U001").unwrap());

            let entry = ChannelAllowlistEntry {
                id: uuid::Uuid::new_v4().to_string(),
                platform: "slack".to_string(),
                channel_id: "C123".to_string(),
                sender_id: "U001".to_string(),
                sender_name: "Test".to_string(),
                added_at: now_micros(),
                added_by: "pairing:ABCD1234".to_string(),
            };
            s.add_to_allowlist(&entry).unwrap();
            assert!(s.is_sender_allowed("slack", "U001").unwrap());

            let list = s.list_allowlist(Some("slack")).unwrap();
            assert_eq!(list.len(), 1);

            let entry2 = ChannelAllowlistEntry {
                id: uuid::Uuid::new_v4().to_string(),
                sender_name: "Renamed".to_string(),
                added_by: "manual".to_string(),
                added_at: now_micros(),
                ..entry.clone()
            };
            s.add_to_allowlist(&entry2).unwrap();
            let list = s.list_allowlist(Some("slack")).unwrap();
            assert_eq!(list.len(), 1, "upsert must not duplicate");
            assert_eq!(list[0].sender_name, "Renamed");
            assert_eq!(list[0].added_by, "manual");

            assert!(s.remove_from_allowlist("slack", "U001").unwrap());
            assert!(!s.is_sender_allowed("slack", "U001").unwrap());
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn parity_device_pairing_lifecycle() {
        with_embedded_pg(|store| async move {
            let s: Arc<dyn PairingStore> = store;
            let now = now_micros();
            let req = DevicePairingRequest {
                id: uuid::Uuid::new_v4().to_string(),
                code: "DEVX5678".to_string(),
                device_name: "my-app".to_string(),
                client_id: Some("client-uuid".to_string()),
                public_key: None,
                scopes: vec!["chat".to_string(), "sessions".to_string()],
                status: PairingStatus::Pending,
                created_at: now,
                expires_at: now + Duration::minutes(5),
                approved_by: None,
                approved_at: None,
                pending_token: None,
                identity_hint: None,
                device_kind: None,
            };
            s.create_device_request(&req).unwrap();

            let found = s
                .get_device_request_by_code("DEVX5678")
                .unwrap()
                .expect("found");
            assert_eq!(found.scopes, vec!["chat", "sessions"]);
            assert_eq!(found.client_id.as_deref(), Some("client-uuid"));

            s.set_device_pending_token(&req.id, "tok-plain").unwrap();
            let after = s.get_device_request_by_code("DEVX5678").unwrap().unwrap();
            assert_eq!(after.pending_token.as_deref(), Some("tok-plain"));
            // Taken once: the next take finds it gone.
            assert_eq!(
                s.take_device_pending_token(&req.id).unwrap().as_deref(),
                Some("tok-plain")
            );
            assert_eq!(s.take_device_pending_token(&req.id).unwrap(), None);
            s.set_device_pending_token(&req.id, "tok-plain").unwrap();

            s.update_device_request_status(&req.id, PairingStatus::Approved, Some("admin"))
                .unwrap();

            let device = ApprovedDevice {
                id: req.id.clone(),
                device_name: "my-app".to_string(),
                client_id: Some("client-uuid".to_string()),
                scopes: req.scopes.clone(),
                token_hash: "abc123hash".to_string(),
                created_at: now_micros(),
                last_used: None,
                revoked: false,
                expires_at: None,
                let_in: None,
            };
            s.register_device(&device).unwrap();

            let (validated, kind) = s
                .validate_device_token_hash("abc123hash")
                .unwrap()
                .expect("found");
            assert_eq!(validated.device_name, "my-app");
            assert_eq!(kind, TokenMatch::Current);

            // Rotation keeps the previous hash valid within the grace window.
            s.rotate_device_token(&device.id, "newhash", None).unwrap();
            assert!(s.validate_device_token_hash("newhash").unwrap().is_some());
            assert!(s
                .validate_device_token_hash("abc123hash")
                .unwrap()
                .is_some());

            // A second rotation retires the oldest hash: only the newest two
            // generations validate.
            s.rotate_device_token(&device.id, "newesthash", None)
                .unwrap();
            assert!(s
                .validate_device_token_hash("newesthash")
                .unwrap()
                .is_some());
            assert!(s.validate_device_token_hash("newhash").unwrap().is_some());
            assert!(s
                .validate_device_token_hash("abc123hash")
                .unwrap()
                .is_none());

            let by_client = s
                .find_device_by_client_id("client-uuid")
                .unwrap()
                .expect("found");
            assert_eq!(by_client.id, device.id);

            s.revoke_device(&device.id).unwrap();
            assert!(s
                .validate_device_token_hash("newesthash")
                .unwrap()
                .is_none());
        })
        .await;
    }

    macro_rules! on_postgres {
        ($($check:ident)+) => { $(
            #[tokio::test(flavor = "multi_thread")]
            async fn $check() {
                with_embedded_pg(|store| async move {
                    crate::both_stores::$check(store.as_ref());
                })
                .await;
            }
        )+ };
    }

    on_postgres! {
        a_device_works_only_while_the_one_that_let_it_in_does
        a_device_past_its_time_keeps_what_it_let_in
        a_device_paired_again_keeps_what_it_let_in_unless_revoked
        what_a_device_let_in_can_be_revoked_for_good
        an_invitation_is_one_devices_and_used_once
        a_join_needs_an_open_invitation_and_the_device_that_gave_it
        a_join_whose_answer_was_lost_is_the_same_device_with_a_new_token
        what_was_let_in_as_a_key_ends_with_its_invitations
        a_device_is_known_by_the_client_it_names_once
        a_join_takes_no_ones_device
        a_person_has_one_device_for_each_key_and_so_many_in_all
        a_secret_joined_with_at_once_lets_one_in
        a_join_and_an_end_at_once_let_no_one_in
        a_revoked_device_needs_a_new_invitation
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_join_while_the_phone_is_being_revoked() {
        use crate::both_stores::{device, join, open};

        with_embedded_pg(|store| async move {
            for id in ["mac", "phone"] {
                store.register_device(&device(id, None)).unwrap();
            }
            open(store.as_ref(), "s", "mac", "acme");
            let mut conn = store.pool.get().await.unwrap();
            let revoking = conn.transaction().await.unwrap();
            let revoke = "UPDATE approved_devices
                          SET revoked = TRUE, revoked_at = clock_timestamp() WHERE id = 'phone'";
            revoking.execute(revoke, &[]).await.unwrap();

            let joining = {
                let store = Arc::clone(&store);
                tokio::spawn(
                    async move { store.join_invited(&join("s", "client-phone", &["phone"])) },
                )
            };
            let watching = store.pool.get().await.unwrap();
            let waits = "SELECT 1 FROM pg_stat_activity
                         WHERE datname = current_database() AND wait_event_type = 'Lock'";
            while watching.query(waits, &[]).await.unwrap().is_empty() {
                assert!(!joining.is_finished(), "it waits for the revocation");
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            revoking.commit().await.unwrap();

            let joined = joining.await.unwrap().unwrap();
            assert_eq!(joined.unwrap_err(), JoinRefused::NotInvited);
            let phone = store.get_device_by_id("phone").unwrap().unwrap();
            assert!(phone.revoked);
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn parity_normalize_device_scopes_heals_devices_and_pending_requests() {
        with_embedded_pg(|store| async move {
            let s: Arc<dyn PairingStore> = store;
            let canonical: Vec<String> =
                ["chat", "sessions", "agents", "pair", "heartbeat", "models"]
                    .map(String::from)
                    .to_vec();
            let now = now_micros();
            let device = |name: &str, scopes: Vec<String>, revoked: bool| ApprovedDevice {
                id: format!("id-{name}"),
                device_name: name.to_string(),
                client_id: None,
                scopes,
                token_hash: format!("tok-{name}"),
                created_at: now,
                last_used: None,
                revoked,
                expires_at: None,
                let_in: None,
            };
            s.register_device(&device("wild", vec!["*".to_string()], false))
                .unwrap();
            s.register_device(&device("ok", canonical.clone(), false))
                .unwrap();
            s.register_device(&device("revoked", vec!["*".to_string()], true))
                .unwrap();
            let request = |code: &str, status: PairingStatus| DevicePairingRequest {
                id: format!("req-{code}"),
                code: code.to_string(),
                device_name: code.to_string(),
                public_key: None,
                scopes: vec!["*".to_string()],
                status,
                created_at: now,
                expires_at: now + Duration::minutes(5),
                approved_by: None,
                approved_at: None,
                pending_token: None,
                client_id: None,
                identity_hint: None,
                device_kind: None,
            };
            s.create_device_request(&request("pend", PairingStatus::Pending))
                .unwrap();
            s.create_device_request(&request("done", PairingStatus::Approved))
                .unwrap();

            // The JSONB `<>` path heals the wildcard device + pending request;
            // the canonical device, the revoked device, and the terminal
            // request are untouched. Pins parity with the SQLite text path.
            assert_eq!(s.normalize_device_scopes(&canonical).unwrap(), 2);
            assert_eq!(
                s.get_device_by_id("id-wild").unwrap().unwrap().scopes,
                canonical
            );
            assert_eq!(
                s.get_device_by_id("id-revoked").unwrap().unwrap().scopes,
                vec!["*".to_string()]
            );
            assert_eq!(
                s.get_device_request_by_code("pend")
                    .unwrap()
                    .unwrap()
                    .scopes,
                canonical
            );
            assert_eq!(
                s.get_device_request_by_code("done")
                    .unwrap()
                    .unwrap()
                    .scopes,
                vec!["*".to_string()]
            );
            assert_eq!(s.normalize_device_scopes(&canonical).unwrap(), 0);
        })
        .await;
    }

    /// Re-registering the same device id (re-pair path) must reset
    /// `prev_token_hash` — the SQLite store gets this for free via
    /// `INSERT OR REPLACE`, but the Postgres `ON CONFLICT DO UPDATE` clause
    /// needs an explicit assignment.
    #[tokio::test(flavor = "multi_thread")]
    async fn parity_register_device_clears_prev_token_hash_on_repair() {
        with_embedded_pg(|store| async move {
            let s: Arc<dyn PairingStore> = store;
            let device = ApprovedDevice {
                id: uuid::Uuid::new_v4().to_string(),
                device_name: "phone".to_string(),
                client_id: Some("client-1".to_string()),
                scopes: vec!["chat".to_string()],
                token_hash: "tok_a".to_string(),
                created_at: now_micros(),
                last_used: None,
                revoked: false,
                expires_at: None,
                let_in: None,
            };
            s.register_device(&device).unwrap();
            s.rotate_device_token(&device.id, "tok_b", None).unwrap();
            assert!(s.validate_device_token_hash("tok_a").unwrap().is_some());

            let repaired = ApprovedDevice {
                token_hash: "tok_c".to_string(),
                created_at: now_micros(),
                ..device.clone()
            };
            s.register_device(&repaired).unwrap();

            assert!(
                s.validate_device_token_hash("tok_a").unwrap().is_none(),
                "stale prev_token_hash must not validate after re-pair"
            );
            assert!(
                s.validate_device_token_hash("tok_b").unwrap().is_none(),
                "pre-rotation token_hash must not validate after re-pair"
            );
            assert!(s.validate_device_token_hash("tok_c").unwrap().is_some());
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn parity_validate_returns_correct_token_match_slot() {
        with_embedded_pg(|store| async move {
            let s: Arc<dyn PairingStore> = store;
            let device = ApprovedDevice {
                id: uuid::Uuid::new_v4().to_string(),
                device_name: "phone".to_string(),
                client_id: Some("client-1".to_string()),
                scopes: vec!["chat".to_string()],
                token_hash: "tok_a".to_string(),
                created_at: now_micros(),
                last_used: None,
                revoked: false,
                expires_at: None,
                let_in: None,
            };
            s.register_device(&device).unwrap();

            let (_, kind) = s
                .validate_device_token_hash("tok_a")
                .unwrap()
                .expect("matched");
            assert_eq!(kind, TokenMatch::Current);

            s.rotate_device_token(&device.id, "tok_b", None).unwrap();

            let (_, kind_new) = s
                .validate_device_token_hash("tok_b")
                .unwrap()
                .expect("matched new");
            assert_eq!(kind_new, TokenMatch::Current);

            let (_, kind_old) = s
                .validate_device_token_hash("tok_a")
                .unwrap()
                .expect("matched old");
            assert_eq!(kind_old, TokenMatch::Previous);
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn parity_node_pairing_and_expire_stale() {
        with_embedded_pg(|store| async move {
            let s: Arc<dyn PairingStore> = store;
            let now = now_micros();
            let node_req = NodePairingRequest {
                id: uuid::Uuid::new_v4().to_string(),
                code: "NODE1234".to_string(),
                node_id: "node-1".to_string(),
                node_name: "edge-1".to_string(),
                node_type: "remote".to_string(),
                capabilities: vec!["compute".to_string(), "storage".to_string()],
                status: PairingStatus::Pending,
                created_at: now,
                expires_at: now + Duration::minutes(15),
                approved_by: None,
                approved_at: None,
            };
            s.create_node_request(&node_req).unwrap();

            assert!(!s.is_node_approved("node-1").unwrap());
            s.update_node_request_status(&node_req.id, PairingStatus::Approved, Some("admin"))
                .unwrap();
            assert!(s.is_node_approved("node-1").unwrap());

            let stale = ChannelPairingRequest {
                id: uuid::Uuid::new_v4().to_string(),
                code: "EXPD0001".to_string(),
                platform: "slack".to_string(),
                channel_id: "C123".to_string(),
                sender_id: "U002".to_string(),
                sender_name: "Old User".to_string(),
                status: PairingStatus::Pending,
                created_at: now - Duration::hours(2),
                expires_at: now - Duration::hours(1),
                approved_by: None,
                approved_at: None,
            };
            s.create_channel_request(&stale).unwrap();
            let n = s.expire_stale_requests(now).unwrap();
            assert!(n >= 1);
            assert!(s.list_pending_channel_requests().unwrap().is_empty());

            match s.get_any_request_by_code("NODE1234").unwrap() {
                Some(PairingRequestKind::Node(r)) => assert_eq!(r.node_id, "node-1"),
                other => panic!("expected Node, got {}", other.is_some()),
            }
            assert!(s.get_any_request_by_code("NOTEXIST").unwrap().is_none());
        })
        .await;
    }
}
