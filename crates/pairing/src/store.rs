use std::path::Path;
use std::sync::Mutex;

use chrono::{DateTime, Utc};
use eyre::Result;
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};

use crate::invite::{self, DeviceInvite, InvitedJoin, JoinRefused, Standing, INVITE_KEPT_SECS};
use crate::types::*;

/// Trait for pairing state persistence.
pub trait PairingStore: Send + Sync {
    // -- Channel pairing --

    fn create_channel_request(&self, req: &ChannelPairingRequest) -> Result<()>;
    fn get_channel_request_by_code(&self, code: &str) -> Result<Option<ChannelPairingRequest>>;
    fn list_pending_channel_requests(&self) -> Result<Vec<ChannelPairingRequest>>;
    fn update_channel_request_status(
        &self,
        id: &str,
        status: PairingStatus,
        approved_by: Option<&str>,
    ) -> Result<()>;
    fn is_sender_allowed(&self, platform: &str, sender_id: &str) -> Result<bool>;
    fn add_to_allowlist(&self, entry: &ChannelAllowlistEntry) -> Result<()>;
    fn remove_from_allowlist(&self, platform: &str, sender_id: &str) -> Result<bool>;
    fn list_allowlist(&self, platform: Option<&str>) -> Result<Vec<ChannelAllowlistEntry>>;
    fn expire_stale_requests(&self, cutoff: DateTime<Utc>) -> Result<usize>;
    /// Requests of every kind still pending and not yet expired at `now`.
    fn count_pending(&self, now: DateTime<Utc>) -> Result<usize>;

    // -- Device pairing --

    fn create_device_request(&self, req: &DevicePairingRequest) -> Result<()>;
    /// Store `req`, asked for by `requester` (an opaque key for who asked), in
    /// one atomic step unless that requester already holds
    /// `caps.per_requester` live pending device requests or the hub holds
    /// `caps.total` live pending requests of any kind. Device requests are
    /// admitted one at a time; channel and node requests are counted but not
    /// held back. A refusal changes nothing already stored. The requester is
    /// kept only while the request waits: every write that settles it clears
    /// it.
    fn admit_device_request(
        &self,
        req: &DevicePairingRequest,
        requester: Option<&str>,
        caps: PendingCaps,
    ) -> Result<Result<(), PairingRefused>>;
    fn get_device_request_by_code(&self, code: &str) -> Result<Option<DevicePairingRequest>>;
    fn list_pending_device_requests(&self) -> Result<Vec<DevicePairingRequest>>;
    fn update_device_request_status(
        &self,
        id: &str,
        status: PairingStatus,
        approved_by: Option<&str>,
    ) -> Result<()>;
    /// Move a still-pending device request to approved, in one conditional
    /// write. `Ok(false)` means it was no longer pending — another approval or
    /// a rejection got there first — so a code is approved at most once even
    /// when two approvers race.
    fn claim_device_request(&self, id: &str, approved_by: &str) -> Result<bool>;
    fn register_device(&self, device: &ApprovedDevice) -> Result<()>;
    /// Approve the device already holding `device.id` again, in one write, so
    /// what it let in never finds it revoked in between. `Ok(false)` when it
    /// was revoked meanwhile: nothing changed.
    fn repair_device(&self, device: &ApprovedDevice) -> Result<bool>;
    fn get_device_by_id(&self, id: &str) -> Result<Option<ApprovedDevice>>;
    /// Look up a device by hashed bearer token. Returns the device plus
    /// [`TokenMatch`] indicating which column matched — `Current` for the
    /// active `token_hash`, `Previous` for the historic `prev_token_hash`
    /// recovery slot. Callers that perform mutations conditioned on the
    /// match kind (rotation, in particular) rely on this distinction.
    fn validate_device_token_hash(
        &self,
        token_hash: &str,
    ) -> Result<Option<(ApprovedDevice, TokenMatch)>>;
    /// Revoke device `id`. No invitation from before lets it in again.
    fn revoke_device(&self, id: &str) -> Result<()>;
    /// Revoke for good what device `id` let in, returning how many, and close
    /// the invitations it gave.
    fn revoke_let_in_by(&self, id: &str) -> Result<usize>;
    /// Revoke what any of the devices `by` let in as `key`, returning how
    /// many, and close the invitations they gave as it.
    fn revoke_let_in_as(&self, by: &[String], key: &str) -> Result<usize>;

    /// Know device `id`, approved without a `client_id`, by `client_id` from
    /// now on, so that it is the same device when it pairs again: whether it
    /// is. Not where it has one, or another approved device has that one.
    fn name_client(&self, id: &str, client_id: &str) -> Result<bool>;

    // -- One device letting another in --

    /// Keep `invite`, and return when it runs out. The same one given again
    /// while open is answered with the time it has; `None` when its hash was
    /// given for something else, was used or ran out. What finished more
    /// than a day ago goes.
    fn keep_invite(
        &self,
        invite: &DeviceInvite,
        now: DateTime<Utc>,
    ) -> Result<Option<DateTime<Utc>>>;
    /// The invitation for `secret_hash`, open or not.
    fn get_invite(&self, secret_hash: &str) -> Result<Option<DeviceInvite>>;
    /// Approve the device joining with an invitation, as
    /// [`invite::decide`] says, in one transaction, one at a time for each
    /// person whichever hub they ask. A refusal changes nothing.
    fn join_invited(&self, join: &InvitedJoin) -> Result<Result<ApprovedDevice, JoinRefused>>;
    fn list_devices(&self) -> Result<Vec<ApprovedDevice>>;
    fn update_device_last_used(&self, id: &str) -> Result<()>;
    fn rotate_device_token(
        &self,
        id: &str,
        new_token_hash: &str,
        new_expires_at: Option<DateTime<Utc>>,
    ) -> Result<()>;
    fn set_device_pending_token(&self, id: &str, token: &str) -> Result<()>;
    fn clear_device_pending_token(&self, id: &str) -> Result<()>;
    /// Request `id`'s pending token, cleared in the same statement that
    /// reads it: of callers racing, one alone gets it.
    fn take_device_pending_token(&self, id: &str) -> Result<Option<String>>;
    fn find_device_by_client_id(&self, client_id: &str) -> Result<Option<ApprovedDevice>>;
    /// Re-scope every non-revoked device and every pending pairing request
    /// whose scopes differ from `canonical` to exactly `canonical`, returning
    /// the number of rows changed. Device tokens are server-authoritative, so
    /// this heals legacy wildcard grants down and pre-enforcement partial
    /// grants up — including requests not yet approved — without a re-pair.
    fn normalize_device_scopes(&self, canonical: &[String]) -> Result<usize>;

    // -- Node pairing --

    fn create_node_request(&self, req: &NodePairingRequest) -> Result<()>;
    fn get_node_request_by_code(&self, code: &str) -> Result<Option<NodePairingRequest>>;
    fn list_pending_node_requests(&self) -> Result<Vec<NodePairingRequest>>;
    fn update_node_request_status(
        &self,
        id: &str,
        status: PairingStatus,
        approved_by: Option<&str>,
    ) -> Result<()>;
    fn is_node_approved(&self, node_id: &str) -> Result<bool>;

    // -- Generic (code lookup across all types) --

    fn get_any_request_by_code(&self, code: &str) -> Result<Option<PairingRequestKind>>;
}

/// Which kind of request a code resolves to.
#[derive(Debug)]
pub enum PairingRequestKind {
    Channel(ChannelPairingRequest),
    Device(DevicePairingRequest),
    Node(NodePairingRequest),
}

/// A pending device request `code`, made at `now` and good for `minutes`.
#[cfg(test)]
fn pending_device_request(code: &str, now: DateTime<Utc>, minutes: i64) -> DevicePairingRequest {
    DevicePairingRequest {
        id: uuid::Uuid::new_v4().to_string(),
        code: code.to_string(),
        device_name: code.to_string(),
        client_id: None,
        public_key: None,
        scopes: vec!["chat".to_string()],
        status: PairingStatus::Pending,
        created_at: now,
        expires_at: now + chrono::Duration::minutes(minutes),
        approved_by: None,
        approved_at: None,
        pending_token: None,
        identity_hint: None,
        device_kind: None,
    }
}

/// How every backend admits a device request: capped per requester and
/// hub-wide over live pending requests only, and a refusal stores nothing.
#[cfg(test)]
pub(crate) fn device_admission_contract(store: &dyn PairingStore) {
    let now = workforce_postgres::test_support::now_micros();
    let request = |code: &str, minutes: i64| pending_device_request(code, now, minutes);
    let caps = PendingCaps {
        per_requester: 2,
        total: 4,
    };
    let admit = |code: &str, minutes: i64, requester: Option<&str>| {
        store
            .admit_device_request(&request(code, minutes), requester, caps)
            .unwrap()
    };
    let status = |code: &str| {
        store
            .get_device_request_by_code(code)
            .unwrap()
            .map(|r| r.status)
    };

    store
        .create_device_request(&request("STALE001", -1))
        .unwrap();
    assert_eq!(admit("STALE002", -1, Some("a")), Ok(()));
    assert_eq!(admit("A0000001", 5, Some("a")), Ok(()));
    assert_eq!(admit("A0000002", 5, Some("a")), Ok(()));
    assert_eq!(
        admit("A0000003", 5, Some("a")),
        Err(PairingRefused::RequesterFull)
    );
    assert_eq!(status("A0000003"), None, "a refusal stores nothing");
    assert_eq!(admit("B0000001", 5, Some("b")), Ok(()));

    let first = store
        .get_device_request_by_code("A0000001")
        .unwrap()
        .unwrap();
    store
        .update_device_request_status(&first.id, PairingStatus::Rejected, None)
        .unwrap();
    assert_eq!(
        admit("A0000004", 5, Some("a")),
        Ok(()),
        "a settled request frees its slot"
    );

    assert_eq!(admit("C0000001", 5, None), Ok(()));
    assert_eq!(
        store.count_pending(now).unwrap(),
        4,
        "stale requests aren't counted"
    );
    assert_eq!(
        admit("D0000001", 5, Some("d")),
        Err(PairingRefused::HubFull)
    );
    assert_eq!(admit("E0000001", 5, None), Err(PairingRefused::HubFull));
    for code in ["A0000002", "A0000004", "B0000001", "C0000001"] {
        assert_eq!(
            status(code),
            Some(PairingStatus::Pending),
            "{code} still waits"
        );
    }
}

/// Requests asked for at once never overshoot either cap: one requester gets
/// exactly its share, and many requesters exactly what the hub has left.
#[cfg(test)]
pub(crate) async fn concurrent_admission_contract(store: std::sync::Arc<dyn PairingStore>) {
    let caps = PendingCaps {
        per_requester: 3,
        total: 8,
    };
    let race = |requester: fn(usize) -> String| {
        let now = workforce_postgres::test_support::now_micros();
        let asks: Vec<_> = (0..16)
            .map(|i| {
                let store = std::sync::Arc::clone(&store);
                tokio::spawn(async move {
                    let req = pending_device_request(&uuid::Uuid::new_v4().to_string(), now, 5);
                    store
                        .admit_device_request(&req, Some(&requester(i)), caps)
                        .unwrap()
                })
            })
            .collect();
        async move {
            let mut admitted = 0;
            for ask in asks {
                admitted += usize::from(ask.await.unwrap().is_ok());
            }
            admitted
        }
    };

    assert_eq!(race(|_| "one".to_string()).await, 3);
    assert_eq!(race(|i| format!("many-{i}")).await, 5);
}

/// A request keeps its requester only while it waits: approving, turning
/// down or expiring it clears it. `kept` counts the rows still holding one.
#[cfg(test)]
pub(crate) fn settled_requests_forget_their_requester(
    store: &dyn PairingStore,
    kept: impl Fn() -> i64,
) {
    let now = workforce_postgres::test_support::now_micros();
    let caps = PendingCaps {
        per_requester: 10,
        total: 10,
    };
    let admit = |code: &str, minutes: i64| {
        let req = pending_device_request(code, now, minutes);
        store
            .admit_device_request(&req, Some("someone"), caps)
            .unwrap()
            .unwrap();
        req.id
    };
    let approved = admit("SETTLE01", 5);
    let rejected = admit("SETTLE02", 5);
    admit("SETTLE03", -1);
    admit("SETTLE04", 5);
    assert_eq!(kept(), 4);

    assert!(store.claim_device_request(&approved, "admin").unwrap());
    store
        .update_device_request_status(&rejected, PairingStatus::Rejected, None)
        .unwrap();
    store.expire_stale_requests(now).unwrap();
    assert_eq!(kept(), 1, "only the request still waiting keeps it");
}

/// What every backend must keep of a device request: the hint and kind the
/// approval links the device by, through every read and a status change.
#[cfg(test)]
pub(crate) fn device_request_contract(store: &dyn PairingStore) {
    let now = workforce_postgres::test_support::now_micros();
    let request =
        |code: &str, identity_hint: Option<&str>, device_kind: Option<&str>| DevicePairingRequest {
            id: uuid::Uuid::new_v4().to_string(),
            code: code.to_string(),
            device_name: code.to_string(),
            client_id: None,
            public_key: None,
            scopes: vec!["chat".to_string()],
            status: PairingStatus::Pending,
            created_at: now,
            expires_at: now + chrono::Duration::minutes(5),
            approved_by: None,
            approved_at: None,
            pending_token: None,
            identity_hint: identity_hint.map(str::to_string),
            device_kind: device_kind.map(str::to_string),
        };
    let voice = request("VOICE001", Some("alice@example.com"), Some("voice_device"));
    let legacy = request("LEGACY01", None, None);
    store.create_device_request(&voice).unwrap();
    store.create_device_request(&legacy).unwrap();

    let kept = |r: &DevicePairingRequest| (r.identity_hint.clone(), r.device_kind.clone());
    let expected = (
        Some("alice@example.com".to_string()),
        Some("voice_device".to_string()),
    );
    let found = store
        .get_device_request_by_code("VOICE001")
        .unwrap()
        .unwrap();
    assert_eq!(kept(&found), expected);
    let pending = store.list_pending_device_requests().unwrap();
    let listed = pending.iter().find(|r| r.code == "VOICE001").unwrap();
    assert_eq!(kept(listed), expected);
    match store.get_any_request_by_code("VOICE001").unwrap() {
        Some(PairingRequestKind::Device(r)) => assert_eq!(kept(&r), expected),
        other => panic!("expected a device request, got {other:?}"),
    }
    let found = store
        .get_device_request_by_code("LEGACY01")
        .unwrap()
        .unwrap();
    assert_eq!(kept(&found), (None, None), "nothing is invented");

    store
        .update_device_request_status(&voice.id, PairingStatus::Approved, Some("admin"))
        .unwrap();
    let approved = store
        .get_device_request_by_code("VOICE001")
        .unwrap()
        .unwrap();
    assert_eq!(approved.status, PairingStatus::Approved);
    assert_eq!(kept(&approved), expected);

    assert!(
        store.claim_device_request(&legacy.id, "first").unwrap(),
        "a pending request is claimed"
    );
    assert!(
        !store.claim_device_request(&legacy.id, "second").unwrap(),
        "a request is claimed once"
    );
    let claimed = store
        .get_device_request_by_code("LEGACY01")
        .unwrap()
        .unwrap();
    assert_eq!(claimed.status, PairingStatus::Approved);
    assert_eq!(claimed.approved_by.as_deref(), Some("first"));
}

/// SQLite-backed pairing store.
pub struct SqlitePairingStore {
    conn: Mutex<Connection>,
}

impl SqlitePairingStore {
    /// Open (or create) a pairing database at the given path.
    pub fn open(path: &Path) -> Result<Self> {
        let conn = Connection::open(path)?;
        let store = Self {
            conn: Mutex::new(conn),
        };
        store.migrate()?;
        Ok(store)
    }

    /// Create an in-memory database (for testing).
    pub fn in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        let store = Self {
            conn: Mutex::new(conn),
        };
        store.migrate()?;
        Ok(store)
    }

    fn migrate(&self) -> Result<()> {
        let conn = self
            .conn
            .lock()
            .map_err(|e| eyre::eyre!("Lock poisoned: {e}"))?;
        conn.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS channel_pairing_requests (
                id TEXT PRIMARY KEY,
                code TEXT NOT NULL UNIQUE,
                platform TEXT NOT NULL,
                channel_id TEXT NOT NULL,
                sender_id TEXT NOT NULL,
                sender_name TEXT NOT NULL,
                status TEXT NOT NULL DEFAULT 'pending',
                created_at TEXT NOT NULL,
                expires_at TEXT NOT NULL,
                approved_by TEXT,
                approved_at TEXT
            );

            CREATE TABLE IF NOT EXISTS channel_allowlist (
                id TEXT PRIMARY KEY,
                platform TEXT NOT NULL,
                channel_id TEXT NOT NULL,
                sender_id TEXT NOT NULL,
                sender_name TEXT NOT NULL,
                added_at TEXT NOT NULL,
                added_by TEXT NOT NULL,
                UNIQUE(platform, sender_id)
            );

            CREATE TABLE IF NOT EXISTS device_pairing_requests (
                id TEXT PRIMARY KEY,
                code TEXT NOT NULL UNIQUE,
                device_name TEXT NOT NULL,
                public_key TEXT,
                scopes TEXT NOT NULL,
                status TEXT NOT NULL DEFAULT 'pending',
                created_at TEXT NOT NULL,
                expires_at TEXT NOT NULL,
                approved_by TEXT,
                approved_at TEXT
            );

            CREATE TABLE IF NOT EXISTS approved_devices (
                id TEXT PRIMARY KEY,
                device_name TEXT NOT NULL,
                scopes TEXT NOT NULL,
                token_hash TEXT NOT NULL UNIQUE,
                created_at TEXT NOT NULL,
                last_used TEXT,
                revoked INTEGER NOT NULL DEFAULT 0
            );

            CREATE TABLE IF NOT EXISTS node_pairing_requests (
                id TEXT PRIMARY KEY,
                code TEXT NOT NULL UNIQUE,
                node_id TEXT NOT NULL,
                node_name TEXT NOT NULL,
                node_type TEXT NOT NULL,
                capabilities TEXT NOT NULL,
                status TEXT NOT NULL DEFAULT 'pending',
                created_at TEXT NOT NULL,
                expires_at TEXT NOT NULL,
                approved_by TEXT,
                approved_at TEXT
            );

            CREATE INDEX IF NOT EXISTS idx_channel_allowlist_lookup
                ON channel_allowlist(platform, sender_id);
            CREATE INDEX IF NOT EXISTS idx_device_token_hash
                ON approved_devices(token_hash);
            CREATE INDEX IF NOT EXISTS idx_channel_requests_status
                ON channel_pairing_requests(status);
            CREATE INDEX IF NOT EXISTS idx_node_requests_node_id
                ON node_pairing_requests(node_id, status);
            ",
        )?;

        // Idempotent migration: add expires_at to approved_devices (DW-181).
        let _ = conn.execute_batch("ALTER TABLE approved_devices ADD COLUMN expires_at TEXT;");

        // Idempotent migration: add pending_token to device_pairing_requests (self-service pairing).
        let _ = conn
            .execute_batch("ALTER TABLE device_pairing_requests ADD COLUMN pending_token TEXT;");

        // Idempotent migration: add client_id to device_pairing_requests and approved_devices.
        let _ =
            conn.execute_batch("ALTER TABLE device_pairing_requests ADD COLUMN client_id TEXT;");
        let _ = conn.execute_batch("ALTER TABLE approved_devices ADD COLUMN client_id TEXT;");

        // Idempotent migration: add prev_token_hash for rotation grace period.
        // When a token is rotated, the old hash is kept here so the client can still
        // authenticate if it never received the rotation response.
        let _ = conn.execute_batch("ALTER TABLE approved_devices ADD COLUMN prev_token_hash TEXT;");

        // Idempotent migration: add identity_hint to device_pairing_requests.
        // The hint (email or identity UUID) is captured at pairing-initiation
        // time so the gateway can auto-link the device to the right identity
        // on approval — removing the separate JWT login step.
        let _ = conn
            .execute_batch("ALTER TABLE device_pairing_requests ADD COLUMN identity_hint TEXT;");
        // Idempotent migration: add device_kind to device_pairing_requests.
        let _ =
            conn.execute_batch("ALTER TABLE device_pairing_requests ADD COLUMN device_kind TEXT;");
        // Idempotent migration: the opaque key for who asked for a device
        // request, which the per-address pending cap counts by.
        let _ =
            conn.execute_batch("ALTER TABLE device_pairing_requests ADD COLUMN requester TEXT;");
        // Idempotent migration: which device let another in, and as what.
        let _ = conn.execute_batch("ALTER TABLE approved_devices ADD COLUMN let_in_by TEXT;");
        let _ = conn.execute_batch("ALTER TABLE approved_devices ADD COLUMN let_in_for TEXT;");
        let _ = conn.execute_batch("ALTER TABLE approved_devices ADD COLUMN revoked_at TEXT;");
        conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_device_requests_requester
                ON device_pairing_requests(requester, status);
             CREATE TABLE IF NOT EXISTS device_invites (
                secret_hash TEXT PRIMARY KEY,
                let_in_by TEXT NOT NULL,
                let_in_for TEXT NOT NULL,
                person_id TEXT NOT NULL,
                invited_at TEXT NOT NULL,
                expires_at TEXT NOT NULL,
                client_id TEXT,
                device_id TEXT
             );",
        )?;

        // Idempotent backfill: rows that pre-date device-token scope
        // enforcement have `scopes = '[]'` and would be denied access by
        // every scope-gated REST route after the `has_scope` semantic flip.
        // Replace empty arrays with `["*"]` so existing devices keep their
        // pre-enforcement surface; new pairings must declare scopes
        // explicitly. Mirrors `V003__backfill_device_scopes.sql` for the
        // Postgres path.
        let _ = conn.execute_batch(
            "UPDATE approved_devices SET scopes = '[\"*\"]' WHERE scopes = '[]';
             UPDATE device_pairing_requests SET scopes = '[\"*\"]' WHERE scopes = '[]';",
        );

        Ok(())
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, Connection>> {
        self.conn
            .lock()
            .map_err(|e| eyre::eyre!("Lock poisoned: {e}"))
    }
}

/// Now, as text that sorts by time.
fn sorted_now() -> String {
    Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Nanos, true)
}

// Helper to parse a chrono DateTime from a SQLite TEXT column.
fn parse_dt(s: &str) -> DateTime<Utc> {
    s.parse::<DateTime<Utc>>().unwrap_or_default()
}

fn parse_optional_dt(s: Option<String>) -> Option<DateTime<Utc>> {
    s.and_then(|v| v.parse::<DateTime<Utc>>().ok())
}

/// A device read as [`DEVICE_COLUMNS`].
fn device_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ApprovedDevice> {
    let scopes_json: String = row.get(2)?;
    Ok(ApprovedDevice {
        id: row.get(0)?,
        device_name: row.get(1)?,
        client_id: row.get(8)?,
        scopes: serde_json::from_str(&scopes_json).unwrap_or_default(),
        token_hash: row.get(3)?,
        created_at: parse_dt(&row.get::<_, String>(4)?),
        last_used: parse_optional_dt(row.get(5)?),
        revoked: row.get(6)?,
        expires_at: parse_optional_dt(row.get(7)?),
        let_in: LetIn::of(row.get(9)?, row.get(10)?),
    })
}

fn put_device(conn: &Connection, device: &ApprovedDevice) -> Result<()> {
    conn.execute(
        "INSERT OR REPLACE INTO approved_devices
            (id, device_name, scopes, token_hash, created_at, revoked, expires_at, client_id,
             let_in_by, let_in_for)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        params![
            device.id,
            device.device_name,
            serde_json::to_string(&device.scopes)?,
            device.token_hash,
            device.created_at.to_rfc3339(),
            device.revoked as i32,
            device.expires_at.map(|dt| dt.to_rfc3339()),
            device.client_id,
            device.let_in.as_ref().map(|l| &l.by),
            device.let_in.as_ref().map(|l| &l.key),
        ],
    )?;
    Ok(())
}

/// An invitation read as `secret_hash, let_in_by, let_in_for, expires_at,
/// client_id, device_id, person_id`.
fn invite_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<DeviceInvite> {
    Ok(DeviceInvite {
        secret_hash: row.get(0)?,
        let_in: LetIn {
            by: row.get(1)?,
            key: row.get(2)?,
        },
        expires_at: parse_dt(&row.get::<_, String>(3)?),
        joined: row
            .get::<_, Option<String>>(4)?
            .zip(row.get::<_, Option<String>>(5)?),
        person: row.get(6)?,
    })
}

fn read_invite(conn: &Connection, secret_hash: &str) -> Result<Option<DeviceInvite>> {
    conn.query_row(
        "SELECT secret_hash, let_in_by, let_in_for, expires_at, client_id, device_id,
                person_id
         FROM device_invites WHERE secret_hash = ?1",
        params![secret_hash],
        invite_from_row,
    )
    .optional()
    .map_err(Into::into)
}

/// The approved devices `filter` picks by its one parameter.
fn devices_where(conn: &Connection, filter: &str, by: &str) -> Result<Vec<ApprovedDevice>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {DEVICE_COLUMNS} FROM {DEVICES}
         WHERE NOT revoked AND {filter} ORDER BY created_at DESC"
    ))?;
    let rows = stmt.query_map(params![by], device_from_row)?;
    rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
}

fn count_live_pending(conn: &Connection, now: &str) -> Result<usize> {
    let count: i64 = conn.query_row(
        "SELECT
            (SELECT COUNT(*) FROM channel_pairing_requests WHERE status = 'pending' AND expires_at > ?1) +
            (SELECT COUNT(*) FROM device_pairing_requests WHERE status = 'pending' AND expires_at > ?1) +
            (SELECT COUNT(*) FROM node_pairing_requests WHERE status = 'pending' AND expires_at > ?1)",
        params![now],
        |row| row.get(0),
    )?;
    Ok(count as usize)
}

fn insert_device_request(
    conn: &Connection,
    req: &DevicePairingRequest,
    requester: Option<&str>,
) -> Result<()> {
    conn.execute(
        "INSERT INTO device_pairing_requests
            (id, code, device_name, public_key, scopes, status, created_at, expires_at, pending_token, client_id, identity_hint, device_kind, requester)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
        params![
            req.id,
            req.code,
            req.device_name,
            req.public_key,
            serde_json::to_string(&req.scopes)?,
            req.status.as_str(),
            req.created_at.to_rfc3339(),
            req.expires_at.to_rfc3339(),
            req.pending_token,
            req.client_id,
            req.identity_hint,
            req.device_kind,
            requester,
        ],
    )?;
    Ok(())
}

impl PairingStore for SqlitePairingStore {
    // ---- Channel pairing ----

    fn create_channel_request(&self, req: &ChannelPairingRequest) -> Result<()> {
        let conn = self.lock()?;
        conn.execute(
            "INSERT INTO channel_pairing_requests
                (id, code, platform, channel_id, sender_id, sender_name, status, created_at, expires_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                req.id,
                req.code,
                req.platform,
                req.channel_id,
                req.sender_id,
                req.sender_name,
                req.status.as_str(),
                req.created_at.to_rfc3339(),
                req.expires_at.to_rfc3339(),
            ],
        )?;
        Ok(())
    }

    fn get_channel_request_by_code(&self, code: &str) -> Result<Option<ChannelPairingRequest>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT id, code, platform, channel_id, sender_id, sender_name,
                    status, created_at, expires_at, approved_by, approved_at
             FROM channel_pairing_requests WHERE code = ?1",
        )?;
        let mut rows = stmt.query_map(params![code], |row| {
            Ok(ChannelPairingRequest {
                id: row.get(0)?,
                code: row.get(1)?,
                platform: row.get(2)?,
                channel_id: row.get(3)?,
                sender_id: row.get(4)?,
                sender_name: row.get(5)?,
                status: PairingStatus::parse(&row.get::<_, String>(6)?)
                    .unwrap_or(PairingStatus::Pending),
                created_at: parse_dt(&row.get::<_, String>(7)?),
                expires_at: parse_dt(&row.get::<_, String>(8)?),
                approved_by: row.get(9)?,
                approved_at: parse_optional_dt(row.get(10)?),
            })
        })?;
        match rows.next() {
            Some(Ok(r)) => Ok(Some(r)),
            Some(Err(e)) => Err(e.into()),
            None => Ok(None),
        }
    }

    fn list_pending_channel_requests(&self) -> Result<Vec<ChannelPairingRequest>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT id, code, platform, channel_id, sender_id, sender_name,
                    status, created_at, expires_at, approved_by, approved_at
             FROM channel_pairing_requests WHERE status = 'pending'
             ORDER BY created_at DESC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(ChannelPairingRequest {
                id: row.get(0)?,
                code: row.get(1)?,
                platform: row.get(2)?,
                channel_id: row.get(3)?,
                sender_id: row.get(4)?,
                sender_name: row.get(5)?,
                status: PairingStatus::Pending,
                created_at: parse_dt(&row.get::<_, String>(7)?),
                expires_at: parse_dt(&row.get::<_, String>(8)?),
                approved_by: row.get(9)?,
                approved_at: parse_optional_dt(row.get(10)?),
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    fn update_channel_request_status(
        &self,
        id: &str,
        status: PairingStatus,
        approved_by: Option<&str>,
    ) -> Result<()> {
        let conn = self.lock()?;
        let approved_at = if status == PairingStatus::Approved {
            Some(Utc::now().to_rfc3339())
        } else {
            None
        };
        conn.execute(
            "UPDATE channel_pairing_requests
             SET status = ?1, approved_by = ?2, approved_at = ?3
             WHERE id = ?4",
            params![status.as_str(), approved_by, approved_at, id],
        )?;
        Ok(())
    }

    fn is_sender_allowed(&self, platform: &str, sender_id: &str) -> Result<bool> {
        let conn = self.lock()?;
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM channel_allowlist
             WHERE platform = ?1 AND sender_id = ?2",
            params![platform, sender_id],
            |row| row.get(0),
        )?;
        Ok(count > 0)
    }

    fn add_to_allowlist(&self, entry: &ChannelAllowlistEntry) -> Result<()> {
        let conn = self.lock()?;
        conn.execute(
            "INSERT OR REPLACE INTO channel_allowlist
                (id, platform, channel_id, sender_id, sender_name, added_at, added_by)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                entry.id,
                entry.platform,
                entry.channel_id,
                entry.sender_id,
                entry.sender_name,
                entry.added_at.to_rfc3339(),
                entry.added_by,
            ],
        )?;
        Ok(())
    }

    fn remove_from_allowlist(&self, platform: &str, sender_id: &str) -> Result<bool> {
        let conn = self.lock()?;
        let changed = conn.execute(
            "DELETE FROM channel_allowlist WHERE platform = ?1 AND sender_id = ?2",
            params![platform, sender_id],
        )?;
        Ok(changed > 0)
    }

    fn list_allowlist(&self, platform: Option<&str>) -> Result<Vec<ChannelAllowlistEntry>> {
        let conn = self.lock()?;
        let (sql, param_values): (&str, Vec<Box<dyn rusqlite::types::ToSql>>) = match platform {
            Some(p) => (
                "SELECT id, platform, channel_id, sender_id, sender_name, added_at, added_by
                 FROM channel_allowlist WHERE platform = ?1 ORDER BY added_at DESC",
                vec![Box::new(p.to_string())],
            ),
            None => (
                "SELECT id, platform, channel_id, sender_id, sender_name, added_at, added_by
                 FROM channel_allowlist ORDER BY added_at DESC",
                vec![],
            ),
        };
        let mut stmt = conn.prepare(sql)?;
        let params: Vec<&dyn rusqlite::types::ToSql> =
            param_values.iter().map(|p| p.as_ref()).collect();
        let rows = stmt.query_map(params.as_slice(), |row| {
            Ok(ChannelAllowlistEntry {
                id: row.get(0)?,
                platform: row.get(1)?,
                channel_id: row.get(2)?,
                sender_id: row.get(3)?,
                sender_name: row.get(4)?,
                added_at: parse_dt(&row.get::<_, String>(5)?),
                added_by: row.get(6)?,
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    fn expire_stale_requests(&self, cutoff: DateTime<Utc>) -> Result<usize> {
        let conn = self.lock()?;
        let cutoff_str = cutoff.to_rfc3339();
        let changed = conn.execute(
            "UPDATE channel_pairing_requests SET status = 'expired'
             WHERE status = 'pending' AND expires_at < ?1",
            params![cutoff_str],
        )?;
        // Also expire device and node requests
        let d = conn.execute(
            "UPDATE device_pairing_requests SET status = 'expired', requester = NULL
             WHERE status = 'pending' AND expires_at < ?1",
            params![cutoff_str],
        )?;
        let n = conn.execute(
            "UPDATE node_pairing_requests SET status = 'expired'
             WHERE status = 'pending' AND expires_at < ?1",
            params![cutoff_str],
        )?;
        // A token nobody collected in time goes too.
        let collect_by = (cutoff - chrono::Duration::seconds(PENDING_TOKEN_TTL_SECS)).to_rfc3339();
        conn.execute(
            "UPDATE device_pairing_requests SET pending_token = NULL
             WHERE pending_token IS NOT NULL AND (approved_at IS NULL OR approved_at < ?1)",
            params![collect_by],
        )?;
        Ok(changed + d + n)
    }

    fn count_pending(&self, now: DateTime<Utc>) -> Result<usize> {
        count_live_pending(&*self.lock()?, &now.to_rfc3339())
    }

    // ---- Device pairing ----

    fn create_device_request(&self, req: &DevicePairingRequest) -> Result<()> {
        insert_device_request(&*self.lock()?, req, None)
    }

    fn admit_device_request(
        &self,
        req: &DevicePairingRequest,
        requester: Option<&str>,
        caps: PendingCaps,
    ) -> Result<Result<(), PairingRefused>> {
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let now = req.created_at.to_rfc3339();
        if let Some(requester) = requester {
            let held: i64 = tx.query_row(
                "SELECT COUNT(*) FROM device_pairing_requests
                 WHERE requester = ?1 AND status = 'pending' AND expires_at > ?2",
                params![requester, now],
                |row| row.get(0),
            )?;
            if held as usize >= caps.per_requester {
                return Ok(Err(PairingRefused::RequesterFull));
            }
        }
        if count_live_pending(&tx, &now)? >= caps.total {
            return Ok(Err(PairingRefused::HubFull));
        }
        insert_device_request(&tx, req, requester)?;
        tx.commit()?;
        Ok(Ok(()))
    }

    fn get_device_request_by_code(&self, code: &str) -> Result<Option<DevicePairingRequest>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT id, code, device_name, public_key, scopes,
                    status, created_at, expires_at, approved_by, approved_at, pending_token, client_id, identity_hint,
                    device_kind
             FROM device_pairing_requests WHERE code = ?1",
        )?;
        let mut rows = stmt.query_map(params![code], |row| {
            let scopes_json: String = row.get(4)?;
            Ok(DevicePairingRequest {
                id: row.get(0)?,
                code: row.get(1)?,
                device_name: row.get(2)?,
                client_id: row.get(11)?,
                public_key: row.get(3)?,
                scopes: serde_json::from_str(&scopes_json).unwrap_or_default(),
                status: PairingStatus::parse(&row.get::<_, String>(5)?)
                    .unwrap_or(PairingStatus::Pending),
                created_at: parse_dt(&row.get::<_, String>(6)?),
                expires_at: parse_dt(&row.get::<_, String>(7)?),
                approved_by: row.get(8)?,
                approved_at: parse_optional_dt(row.get(9)?),
                pending_token: row.get(10)?,
                identity_hint: row.get(12)?,
                device_kind: row.get(13)?,
            })
        })?;
        match rows.next() {
            Some(Ok(r)) => Ok(Some(r)),
            Some(Err(e)) => Err(e.into()),
            None => Ok(None),
        }
    }

    fn list_pending_device_requests(&self) -> Result<Vec<DevicePairingRequest>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT id, code, device_name, public_key, scopes,
                    status, created_at, expires_at, approved_by, approved_at, pending_token, client_id, identity_hint,
                    device_kind
             FROM device_pairing_requests WHERE status = 'pending'
             ORDER BY created_at DESC",
        )?;
        let rows = stmt.query_map([], |row| {
            let scopes_json: String = row.get(4)?;
            Ok(DevicePairingRequest {
                id: row.get(0)?,
                code: row.get(1)?,
                device_name: row.get(2)?,
                client_id: row.get(11)?,
                public_key: row.get(3)?,
                scopes: serde_json::from_str(&scopes_json).unwrap_or_default(),
                status: PairingStatus::Pending,
                created_at: parse_dt(&row.get::<_, String>(6)?),
                expires_at: parse_dt(&row.get::<_, String>(7)?),
                approved_by: row.get(8)?,
                approved_at: parse_optional_dt(row.get(9)?),
                pending_token: row.get(10)?,
                identity_hint: row.get(12)?,
                device_kind: row.get(13)?,
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    fn update_device_request_status(
        &self,
        id: &str,
        status: PairingStatus,
        approved_by: Option<&str>,
    ) -> Result<()> {
        let conn = self.lock()?;
        let approved_at = if status == PairingStatus::Approved {
            Some(Utc::now().to_rfc3339())
        } else {
            None
        };
        conn.execute(
            "UPDATE device_pairing_requests
             SET status = ?1, approved_by = ?2, approved_at = ?3, requester = NULL
             WHERE id = ?4",
            params![status.as_str(), approved_by, approved_at, id],
        )?;
        Ok(())
    }

    fn claim_device_request(&self, id: &str, approved_by: &str) -> Result<bool> {
        let conn = self.lock()?;
        let changed = conn.execute(
            "UPDATE device_pairing_requests
             SET status = 'approved', approved_by = ?1, approved_at = ?2, requester = NULL
             WHERE id = ?3 AND status = 'pending'",
            params![approved_by, Utc::now().to_rfc3339(), id],
        )?;
        Ok(changed == 1)
    }

    fn register_device(&self, device: &ApprovedDevice) -> Result<()> {
        put_device(&*self.lock()?, device)
    }

    fn repair_device(&self, device: &ApprovedDevice) -> Result<bool> {
        let conn = self.lock()?;
        let changed = conn.execute(
            "UPDATE approved_devices
             SET device_name = ?2, scopes = ?3, token_hash = ?4, prev_token_hash = NULL,
                 created_at = ?5, last_used = NULL, expires_at = ?6, client_id = ?7,
                 let_in_by = ?8, let_in_for = ?9
             WHERE id = ?1 AND revoked = 0",
            params![
                device.id,
                device.device_name,
                serde_json::to_string(&device.scopes)?,
                device.token_hash,
                device.created_at.to_rfc3339(),
                device.expires_at.map(|dt| dt.to_rfc3339()),
                device.client_id,
                device.let_in.as_ref().map(|l| &l.by),
                device.let_in.as_ref().map(|l| &l.key),
            ],
        )?;
        Ok(changed == 1)
    }

    fn get_device_by_id(&self, id: &str) -> Result<Option<ApprovedDevice>> {
        self.lock()?
            .query_row(
                &format!("SELECT {DEVICE_COLUMNS} FROM {DEVICES} WHERE id = ?1"),
                params![id],
                device_from_row,
            )
            .optional()
            .map_err(Into::into)
    }

    fn validate_device_token_hash(
        &self,
        token_hash: &str,
    ) -> Result<Option<(ApprovedDevice, TokenMatch)>> {
        let device = self
            .lock()?
            .query_row(
                &format!(
                    "SELECT {DEVICE_COLUMNS} FROM {DEVICES}
                     WHERE (token_hash = ?1 OR prev_token_hash = ?1) AND NOT revoked"
                ),
                params![token_hash],
                device_from_row,
            )
            .optional()?;
        Ok(device.map(|device| {
            let kind = if device.token_hash == token_hash {
                TokenMatch::Current
            } else {
                TokenMatch::Previous
            };
            (device, kind)
        }))
    }

    fn revoke_device(&self, id: &str) -> Result<()> {
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE device_invites SET expires_at = ?2
             WHERE expires_at > ?2 AND let_in_for =
               (SELECT let_in_for FROM approved_devices WHERE id = ?1)",
            params![id, invite::closed_at().to_rfc3339()],
        )?;
        tx.execute(
            "UPDATE approved_devices SET revoked = 1, revoked_at = ?2 WHERE id = ?1",
            params![id, sorted_now()],
        )?;
        tx.commit()?;
        Ok(())
    }

    fn revoke_let_in_by(&self, id: &str) -> Result<usize> {
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE device_invites SET expires_at = ?2 WHERE let_in_by = ?1 AND expires_at > ?2",
            params![id, invite::closed_at().to_rfc3339()],
        )?;
        let revoked = tx.execute(
            "UPDATE approved_devices SET revoked = 1 WHERE let_in_by = ?1 AND revoked = 0",
            params![id],
        )?;
        tx.commit()?;
        Ok(revoked)
    }

    fn revoke_let_in_as(&self, by: &[String], key: &str) -> Result<usize> {
        let by = serde_json::to_string(by)?;
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE device_invites SET expires_at = ?3
             WHERE let_in_by IN (SELECT value FROM json_each(?1)) AND let_in_for = ?2
               AND expires_at > ?3",
            params![by, key, invite::closed_at().to_rfc3339()],
        )?;
        let revoked = tx.execute(
            "UPDATE approved_devices SET revoked = 1
             WHERE let_in_by IN (SELECT value FROM json_each(?1)) AND let_in_for = ?2
               AND revoked = 0",
            params![by, key],
        )?;
        tx.commit()?;
        Ok(revoked)
    }

    fn name_client(&self, id: &str, client_id: &str) -> Result<bool> {
        let named = self.lock()?.execute(
            "UPDATE approved_devices SET client_id = ?2
             WHERE id = ?1 AND client_id IS NULL AND NOT EXISTS
               (SELECT 1 FROM approved_devices WHERE client_id = ?2 AND revoked = 0)",
            params![id, client_id],
        )?;
        Ok(named == 1)
    }

    fn keep_invite(
        &self,
        invite: &DeviceInvite,
        now: DateTime<Utc>,
    ) -> Result<Option<DateTime<Utc>>> {
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "DELETE FROM device_invites WHERE expires_at < ?1",
            params![(now - chrono::Duration::seconds(INVITE_KEPT_SECS)).to_rfc3339()],
        )?;
        let kept = match read_invite(&tx, &invite.secret_hash)? {
            Some(held) => held.still(invite, now).then_some(held.expires_at),
            None => {
                tx.execute(
                    "INSERT INTO device_invites
                        (secret_hash, let_in_by, let_in_for, expires_at, person_id, invited_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![
                        invite.secret_hash,
                        invite.let_in.by,
                        invite.let_in.key,
                        invite.expires_at.to_rfc3339(),
                        invite.person,
                        sorted_now(),
                    ],
                )?;
                Some(invite.expires_at)
            }
        };
        tx.commit()?;
        Ok(kept)
    }

    fn get_invite(&self, secret_hash: &str) -> Result<Option<DeviceInvite>> {
        read_invite(&*self.lock()?, secret_hash)
    }

    fn join_invited(&self, join: &InvitedJoin) -> Result<Result<ApprovedDevice, JoinRefused>> {
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let invite = read_invite(&tx, &join.secret_hash)?;
        let inviter = invite
            .as_ref()
            .map(|invite| devices_where(&tx, "id = ?1", &invite.let_in.by))
            .transpose()?;
        let was_revoked = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM approved_devices, device_invites
             WHERE secret_hash = ?1 AND approved_devices.client_id = ?2
               AND revoked_at >= invited_at)",
            params![join.secret_hash, join.client_id],
            |row| row.get(0),
        )?;
        let standing = Standing {
            invite,
            was_revoked,
            inviter: inviter.and_then(|found| found.into_iter().next()),
            same_client: devices_where(&tx, "client_id = ?1", &join.client_id)?
                .into_iter()
                .next(),
            let_in: devices_where(
                &tx,
                "let_in_by IN (SELECT value FROM json_each(?1))",
                &serde_json::to_string(&join.person.devices)?,
            )?,
        };
        let joining = match invite::decide(join, standing) {
            Ok(joining) => joining,
            Err(refused) => return Ok(Err(refused)),
        };
        tx.execute(
            "UPDATE approved_devices SET revoked = 1
             WHERE id IN (SELECT value FROM json_each(?1))",
            params![serde_json::to_string(&joining.replaces)?],
        )?;
        put_device(&tx, &joining.device)?;
        tx.execute(
            "UPDATE device_invites SET client_id = ?2, device_id = ?3 WHERE secret_hash = ?1",
            params![join.secret_hash, join.client_id, joining.device.id],
        )?;
        tx.commit()?;
        Ok(Ok(joining.device))
    }

    fn normalize_device_scopes(&self, canonical: &[String]) -> Result<usize> {
        let json = serde_json::to_string(canonical)?;
        let conn = self.lock()?;
        let devices = conn.execute(
            "UPDATE approved_devices SET scopes = ?1 WHERE revoked = 0 AND scopes != ?1",
            params![json],
        )?;
        // Pending requests are healed too: approval mints a device from the
        // request's stored scopes, so a request that pre-dates this rule must
        // not grant a stale surface when an operator approves it post-restart.
        let pending = conn.execute(
            "UPDATE device_pairing_requests SET scopes = ?1 WHERE status = 'pending' AND scopes != ?1",
            params![json],
        )?;
        Ok(devices + pending)
    }

    fn list_devices(&self) -> Result<Vec<ApprovedDevice>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(&format!(
            "SELECT {DEVICE_COLUMNS} FROM {DEVICES}
             WHERE (expires_at IS NULL OR expires_at > datetime('now'))
             ORDER BY created_at DESC"
        ))?;
        let rows = stmt.query_map([], device_from_row)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    fn update_device_last_used(&self, id: &str) -> Result<()> {
        let conn = self.lock()?;
        let now = Utc::now().to_rfc3339();
        conn.execute(
            "UPDATE approved_devices SET last_used = ?1 WHERE id = ?2",
            params![now, id],
        )?;
        Ok(())
    }

    fn rotate_device_token(
        &self,
        id: &str,
        new_token_hash: &str,
        new_expires_at: Option<DateTime<Utc>>,
    ) -> Result<()> {
        let conn = self.lock()?;
        let changed = conn.execute(
            "UPDATE approved_devices SET prev_token_hash = token_hash, token_hash = ?1, expires_at = ?2
             WHERE id = ?3 AND revoked = 0",
            params![new_token_hash, new_expires_at.map(|dt| dt.to_rfc3339()), id,],
        )?;
        if changed == 0 {
            return Err(eyre::eyre!("Device not found or already revoked: {id}"));
        }
        Ok(())
    }

    fn set_device_pending_token(&self, id: &str, token: &str) -> Result<()> {
        let conn = self.lock()?;
        conn.execute(
            "UPDATE device_pairing_requests SET pending_token = ?1 WHERE id = ?2",
            params![token, id],
        )?;
        Ok(())
    }

    fn clear_device_pending_token(&self, id: &str) -> Result<()> {
        let conn = self.lock()?;
        conn.execute(
            "UPDATE device_pairing_requests SET pending_token = NULL WHERE id = ?1",
            params![id],
        )?;
        Ok(())
    }

    fn take_device_pending_token(&self, id: &str) -> Result<Option<String>> {
        // RETURNING gives the row as updated (NULL), so the token is read
        // first; the connection's lock keeps the read and clear as one.
        let conn = self.lock()?;
        let token = conn
            .query_row(
                "SELECT pending_token FROM device_pairing_requests
                 WHERE id = ?1 AND pending_token IS NOT NULL",
                params![id],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        if token.is_none() {
            return Ok(None);
        }
        // Cleared only if still there: one taker alone sees a row change,
        // even were another connection to share the file.
        let cleared = conn.execute(
            "UPDATE device_pairing_requests SET pending_token = NULL
             WHERE id = ?1 AND pending_token IS NOT NULL",
            params![id],
        )?;
        Ok(token.filter(|_| cleared == 1))
    }

    fn find_device_by_client_id(&self, client_id: &str) -> Result<Option<ApprovedDevice>> {
        self.lock()?
            .query_row(
                &format!(
                    "SELECT {DEVICE_COLUMNS} FROM {DEVICES}
                     WHERE client_id = ?1 AND NOT revoked
                     ORDER BY created_at DESC LIMIT 1"
                ),
                params![client_id],
                device_from_row,
            )
            .optional()
            .map_err(Into::into)
    }

    // ---- Node pairing ----

    fn create_node_request(&self, req: &NodePairingRequest) -> Result<()> {
        let conn = self.lock()?;
        conn.execute(
            "INSERT INTO node_pairing_requests
                (id, code, node_id, node_name, node_type, capabilities, status, created_at, expires_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                req.id,
                req.code,
                req.node_id,
                req.node_name,
                req.node_type,
                serde_json::to_string(&req.capabilities)?,
                req.status.as_str(),
                req.created_at.to_rfc3339(),
                req.expires_at.to_rfc3339(),
            ],
        )?;
        Ok(())
    }

    fn get_node_request_by_code(&self, code: &str) -> Result<Option<NodePairingRequest>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT id, code, node_id, node_name, node_type, capabilities,
                    status, created_at, expires_at, approved_by, approved_at
             FROM node_pairing_requests WHERE code = ?1",
        )?;
        let mut rows = stmt.query_map(params![code], |row| {
            let caps_json: String = row.get(5)?;
            Ok(NodePairingRequest {
                id: row.get(0)?,
                code: row.get(1)?,
                node_id: row.get(2)?,
                node_name: row.get(3)?,
                node_type: row.get(4)?,
                capabilities: serde_json::from_str(&caps_json).unwrap_or_default(),
                status: PairingStatus::parse(&row.get::<_, String>(6)?)
                    .unwrap_or(PairingStatus::Pending),
                created_at: parse_dt(&row.get::<_, String>(7)?),
                expires_at: parse_dt(&row.get::<_, String>(8)?),
                approved_by: row.get(9)?,
                approved_at: parse_optional_dt(row.get(10)?),
            })
        })?;
        match rows.next() {
            Some(Ok(r)) => Ok(Some(r)),
            Some(Err(e)) => Err(e.into()),
            None => Ok(None),
        }
    }

    fn list_pending_node_requests(&self) -> Result<Vec<NodePairingRequest>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT id, code, node_id, node_name, node_type, capabilities,
                    status, created_at, expires_at, approved_by, approved_at
             FROM node_pairing_requests WHERE status = 'pending'
             ORDER BY created_at DESC",
        )?;
        let rows = stmt.query_map([], |row| {
            let caps_json: String = row.get(5)?;
            Ok(NodePairingRequest {
                id: row.get(0)?,
                code: row.get(1)?,
                node_id: row.get(2)?,
                node_name: row.get(3)?,
                node_type: row.get(4)?,
                capabilities: serde_json::from_str(&caps_json).unwrap_or_default(),
                status: PairingStatus::Pending,
                created_at: parse_dt(&row.get::<_, String>(7)?),
                expires_at: parse_dt(&row.get::<_, String>(8)?),
                approved_by: row.get(9)?,
                approved_at: parse_optional_dt(row.get(10)?),
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    fn update_node_request_status(
        &self,
        id: &str,
        status: PairingStatus,
        approved_by: Option<&str>,
    ) -> Result<()> {
        let conn = self.lock()?;
        let approved_at = if status == PairingStatus::Approved {
            Some(Utc::now().to_rfc3339())
        } else {
            None
        };
        conn.execute(
            "UPDATE node_pairing_requests
             SET status = ?1, approved_by = ?2, approved_at = ?3
             WHERE id = ?4",
            params![status.as_str(), approved_by, approved_at, id],
        )?;
        Ok(())
    }

    fn is_node_approved(&self, node_id: &str) -> Result<bool> {
        let conn = self.lock()?;
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM node_pairing_requests
             WHERE node_id = ?1 AND status = 'approved'",
            params![node_id],
            |row| row.get(0),
        )?;
        Ok(count > 0)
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

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;

    #[test]
    fn device_requests_keep_their_identity_hint_and_kind() {
        device_request_contract(&SqlitePairingStore::in_memory().unwrap());
    }

    #[test]
    fn device_requests_are_admitted_under_their_caps() {
        device_admission_contract(&SqlitePairingStore::in_memory().unwrap());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn device_requests_asked_for_at_once_stay_under_their_caps() {
        concurrent_admission_contract(std::sync::Arc::new(
            SqlitePairingStore::in_memory().unwrap(),
        ))
        .await;
    }

    #[test]
    fn settled_device_requests_forget_their_requester() {
        let store = SqlitePairingStore::in_memory().unwrap();
        settled_requests_forget_their_requester(&store, || {
            store
                .lock()
                .unwrap()
                .query_row(
                    "SELECT COUNT(*) FROM device_pairing_requests WHERE requester IS NOT NULL",
                    [],
                    |row| row.get(0),
                )
                .unwrap()
        });
    }

    fn make_channel_request(code: &str, sender_id: &str) -> ChannelPairingRequest {
        let now = Utc::now();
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

    #[test]
    fn channel_pairing_roundtrip() {
        let store = SqlitePairingStore::in_memory().unwrap();
        let req = make_channel_request("ABCD1234", "U001");
        store.create_channel_request(&req).unwrap();

        let found = store
            .get_channel_request_by_code("ABCD1234")
            .unwrap()
            .expect("should find request");
        assert_eq!(found.sender_id, "U001");
        assert_eq!(found.status, PairingStatus::Pending);

        let pending = store.list_pending_channel_requests().unwrap();
        assert_eq!(pending.len(), 1);
    }

    #[test]
    fn allowlist_operations() {
        let store = SqlitePairingStore::in_memory().unwrap();

        assert!(!store.is_sender_allowed("slack", "U001").unwrap());

        let entry = ChannelAllowlistEntry {
            id: uuid::Uuid::new_v4().to_string(),
            platform: "slack".to_string(),
            channel_id: "C123".to_string(),
            sender_id: "U001".to_string(),
            sender_name: "Test".to_string(),
            added_at: Utc::now(),
            added_by: "pairing:ABCD1234".to_string(),
        };
        store.add_to_allowlist(&entry).unwrap();
        assert!(store.is_sender_allowed("slack", "U001").unwrap());

        let list = store.list_allowlist(Some("slack")).unwrap();
        assert_eq!(list.len(), 1);

        assert!(store.remove_from_allowlist("slack", "U001").unwrap());
        assert!(!store.is_sender_allowed("slack", "U001").unwrap());
    }

    #[test]
    fn device_pairing_roundtrip() {
        let store = SqlitePairingStore::in_memory().unwrap();
        let now = Utc::now();
        let req = DevicePairingRequest {
            id: uuid::Uuid::new_v4().to_string(),
            code: "DEVX5678".to_string(),
            device_name: "my-app".to_string(),
            client_id: None,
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
        store.create_device_request(&req).unwrap();

        let found = store
            .get_device_request_by_code("DEVX5678")
            .unwrap()
            .expect("should find");
        assert_eq!(found.scopes, vec!["chat", "sessions"]);

        // Approve and register device
        store
            .update_device_request_status(&req.id, PairingStatus::Approved, Some("admin"))
            .unwrap();

        let device = ApprovedDevice {
            id: req.id.clone(),
            device_name: "my-app".to_string(),
            client_id: None,
            scopes: req.scopes.clone(),
            token_hash: "abc123hash".to_string(),
            created_at: Utc::now(),
            last_used: None,
            revoked: false,
            expires_at: None,
            let_in: None,
        };
        store.register_device(&device).unwrap();

        let (found, kind) = store
            .validate_device_token_hash("abc123hash")
            .unwrap()
            .expect("should find");
        assert_eq!(found.device_name, "my-app");
        assert_eq!(kind, TokenMatch::Current);

        // Revoke
        store.revoke_device(&device.id).unwrap();
        assert!(store
            .validate_device_token_hash("abc123hash")
            .unwrap()
            .is_none());
    }

    /// validate_device_token_hash must report which slot matched so the
    /// rotation endpoint can refuse to advance the chain when the client
    /// is on the recovery slot. Misreporting `Current` for a prev match
    /// burns the safety net.
    #[test]
    fn validate_returns_correct_token_match_slot() {
        let store = SqlitePairingStore::in_memory().unwrap();
        let device = ApprovedDevice {
            id: uuid::Uuid::new_v4().to_string(),
            device_name: "phone".to_string(),
            client_id: Some("client-1".to_string()),
            scopes: vec!["chat".to_string()],
            token_hash: "tok_a".to_string(),
            created_at: Utc::now(),
            last_used: None,
            revoked: false,
            expires_at: None,
            let_in: None,
        };
        store.register_device(&device).unwrap();

        let (_, kind) = store
            .validate_device_token_hash("tok_a")
            .unwrap()
            .expect("matched");
        assert_eq!(kind, TokenMatch::Current);

        store
            .rotate_device_token(&device.id, "tok_b", None)
            .unwrap();

        let (_, kind_new) = store
            .validate_device_token_hash("tok_b")
            .unwrap()
            .expect("matched new");
        assert_eq!(kind_new, TokenMatch::Current);

        let (_, kind_old) = store
            .validate_device_token_hash("tok_a")
            .unwrap()
            .expect("matched old");
        assert_eq!(kind_old, TokenMatch::Previous);

        // Only the next rotation retires the oldest hash — the newest two
        // generations stay valid, everything older is gone.
        store
            .rotate_device_token(&device.id, "tok_c", None)
            .unwrap();
        assert!(store.validate_device_token_hash("tok_c").unwrap().is_some());
        assert!(store.validate_device_token_hash("tok_b").unwrap().is_some());
        assert!(store.validate_device_token_hash("tok_a").unwrap().is_none());
    }

    /// Re-registering a device id (the re-pair path) must clear any stale
    /// `prev_token_hash`, otherwise a long-defunct token could resurrect via
    /// the grace-window match.
    #[test]
    fn register_device_clears_prev_token_hash_on_repair() {
        let store = SqlitePairingStore::in_memory().unwrap();
        let device = ApprovedDevice {
            id: uuid::Uuid::new_v4().to_string(),
            device_name: "phone".to_string(),
            client_id: Some("client-1".to_string()),
            scopes: vec!["chat".to_string()],
            token_hash: "tok_a".to_string(),
            created_at: Utc::now(),
            last_used: None,
            revoked: false,
            expires_at: None,
            let_in: None,
        };
        store.register_device(&device).unwrap();
        store
            .rotate_device_token(&device.id, "tok_b", None)
            .unwrap();
        assert!(store.validate_device_token_hash("tok_a").unwrap().is_some());

        let repaired = ApprovedDevice {
            token_hash: "tok_c".to_string(),
            created_at: Utc::now(),
            ..device.clone()
        };
        store.register_device(&repaired).unwrap();

        assert!(
            store.validate_device_token_hash("tok_a").unwrap().is_none(),
            "stale prev_token_hash must not validate after re-pair"
        );
        assert!(
            store.validate_device_token_hash("tok_b").unwrap().is_none(),
            "pre-rotation token_hash must not validate after re-pair"
        );
        assert!(store.validate_device_token_hash("tok_c").unwrap().is_some());
    }

    #[test]
    fn normalize_device_scopes_heals_non_revoked_devices_only() {
        let store = SqlitePairingStore::in_memory().unwrap();
        let canonical: Vec<String> = ["chat", "sessions", "agents", "pair", "heartbeat", "models"]
            .map(String::from)
            .to_vec();
        let device = |name: &str, scopes: Vec<String>, revoked: bool| ApprovedDevice {
            id: format!("id-{name}"),
            device_name: name.to_string(),
            client_id: None,
            scopes,
            token_hash: format!("tok-{name}"),
            created_at: Utc::now(),
            last_used: None,
            revoked,
            expires_at: None,
            let_in: None,
        };
        store
            .register_device(&device("wild", vec!["*".to_string()], false))
            .unwrap();
        store
            .register_device(&device(
                "partial",
                vec![
                    "chat".into(),
                    "sessions".into(),
                    "agents".into(),
                    "pair".into(),
                ],
                false,
            ))
            .unwrap();
        store
            .register_device(&device("ok", canonical.clone(), false))
            .unwrap();
        store
            .register_device(&device("revoked", vec!["*".to_string()], true))
            .unwrap();

        // A pending request is healed (approval would otherwise mint a stale
        // device); a terminal one is left as the historical record.
        let request = |code: &str, status: PairingStatus| DevicePairingRequest {
            id: format!("req-{code}"),
            code: code.to_string(),
            device_name: code.to_string(),
            public_key: None,
            scopes: vec!["*".to_string()],
            status,
            created_at: Utc::now(),
            expires_at: Utc::now() + chrono::Duration::minutes(5),
            approved_by: None,
            approved_at: None,
            pending_token: None,
            client_id: None,
            identity_hint: None,
            device_kind: None,
        };
        store
            .create_device_request(&request("pend", PairingStatus::Pending))
            .unwrap();
        store
            .create_device_request(&request("done", PairingStatus::Approved))
            .unwrap();

        let changed = store.normalize_device_scopes(&canonical).unwrap();

        // The wildcard + partial devices and the pending request change; the
        // already-canonical device, the revoked device, and the terminal
        // request are left untouched.
        assert_eq!(changed, 3);
        let scopes_of = |id: &str| store.get_device_by_id(id).unwrap().unwrap().scopes;
        assert_eq!(scopes_of("id-wild"), canonical);
        assert_eq!(scopes_of("id-partial"), canonical);
        assert_eq!(scopes_of("id-ok"), canonical);
        assert_eq!(scopes_of("id-revoked"), vec!["*".to_string()]);
        let req_scopes = |code: &str| {
            store
                .get_device_request_by_code(code)
                .unwrap()
                .unwrap()
                .scopes
        };
        assert_eq!(req_scopes("pend"), canonical);
        assert_eq!(req_scopes("done"), vec!["*".to_string()]);

        // Idempotent: a second pass changes nothing.
        assert_eq!(store.normalize_device_scopes(&canonical).unwrap(), 0);
    }

    #[test]
    fn expire_stale() {
        let store = SqlitePairingStore::in_memory().unwrap();
        let now = Utc::now();
        // Create an already-expired request
        let req = ChannelPairingRequest {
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
        store.create_channel_request(&req).unwrap();

        let expired = store.expire_stale_requests(now).unwrap();
        assert_eq!(expired, 1);

        // Should no longer be in pending list
        let pending = store.list_pending_channel_requests().unwrap();
        assert!(pending.is_empty());
    }

    #[test]
    fn generic_code_lookup() {
        let store = SqlitePairingStore::in_memory().unwrap();
        let req = make_channel_request("FIND0001", "U003");
        store.create_channel_request(&req).unwrap();

        match store.get_any_request_by_code("FIND0001").unwrap() {
            Some(PairingRequestKind::Channel(r)) => assert_eq!(r.sender_id, "U003"),
            other => panic!("Expected Channel, got {:?}", other.is_some()),
        }

        assert!(store.get_any_request_by_code("NOTEXIST").unwrap().is_none());
    }
}
