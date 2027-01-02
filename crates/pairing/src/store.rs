use std::path::Path;
use std::sync::Mutex;

use chrono::{DateTime, Utc};
use eyre::Result;
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};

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
    /// when two approvers race. Its device's token is then still to be kept
    /// ([`DevicePairingRequest::awaits_token`]).
    fn claim_device_request(&self, id: &str, approved_by: &str) -> Result<bool>;
    /// Register `device`, whatever is registered under its id.
    fn register_device(&self, device: &ApprovedDevice) -> Result<()>;
    /// Register `device` where the token hashed to `earlier` is the current
    /// one of the device of its id; or, with none given, where no device has
    /// its id, nor a live one its `client_id`. `Ok(false)` means it isn't so,
    /// and changes nothing.
    fn register_device_after(&self, device: &ApprovedDevice, earlier: Option<&str>)
        -> Result<bool>;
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
    fn revoke_device(&self, id: &str) -> Result<()>;
    /// Revoke device `id` while the token hashed to `token_hash` signs it in.
    /// `Ok(false)` means it doesn't, and changes nothing.
    fn revoke_device_with_token(&self, id: &str, token_hash: &str) -> Result<bool>;
    fn list_devices(&self) -> Result<Vec<ApprovedDevice>>;
    fn update_device_last_used(&self, id: &str) -> Result<()>;
    fn rotate_device_token(
        &self,
        id: &str,
        new_token_hash: &str,
        new_expires_at: Option<DateTime<Utc>>,
    ) -> Result<()>;
    /// [`Self::rotate_device_token`] while `token_hash` is device `id`'s
    /// current one. `Ok(false)` means it isn't, and changes nothing.
    fn renew_device_token(
        &self,
        id: &str,
        token_hash: &str,
        new_token_hash: &str,
        new_expires_at: Option<DateTime<Utc>>,
    ) -> Result<bool>;
    fn set_device_pending_token(&self, id: &str, token: &str) -> Result<()>;
    /// Clear request `id`'s pending token and its time of approval: none is to
    /// come, and one set later can't be collected.
    fn clear_device_pending_token(&self, id: &str) -> Result<()>;
    /// Request `id`'s pending token, cleared in the same statement that
    /// reads it, as by [`Self::clear_device_pending_token`]: of callers
    /// racing, one alone gets it.
    fn take_device_pending_token(&self, id: &str) -> Result<Option<String>>;
    fn find_device_by_client_id(&self, client_id: &str) -> Result<Option<ApprovedDevice>>;
    /// The kind device `id` said it was when it last paired, as it said it.
    /// None when it named none: what it is then recorded as is a default,
    /// and proves nothing.
    fn stated_device_kind(&self, id: &str) -> Result<Option<String>>;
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

/// What every backend must tell of the kind a device said it was: what it
/// said when it last paired, and nothing when it said nothing, though it is
/// recorded as a default kind elsewhere.
#[cfg(test)]
pub(crate) fn stated_kind_contract(store: &dyn PairingStore) {
    let now = workforce_postgres::test_support::now_micros();
    let paired = |code: &str, client: &str, kind: Option<&str>, minute: i64, approved: bool| {
        let request = DevicePairingRequest {
            id: uuid::Uuid::new_v4().to_string(),
            code: code.to_string(),
            device_name: code.to_string(),
            client_id: Some(client.to_string()),
            public_key: None,
            scopes: vec!["chat".to_string()],
            status: PairingStatus::Pending,
            created_at: now + chrono::Duration::minutes(minute),
            expires_at: now + chrono::Duration::minutes(minute + 5),
            approved_by: None,
            approved_at: None,
            pending_token: None,
            identity_hint: None,
            device_kind: kind.map(str::to_string),
        };
        store.create_device_request(&request).unwrap();
        if approved {
            assert!(store.claim_device_request(&request.id, "admin").unwrap());
        }
        request.id
    };
    let device = |id: &str, client: &str| {
        store
            .register_device(&ApprovedDevice {
                id: id.to_string(),
                device_name: client.to_string(),
                client_id: Some(client.to_string()),
                scopes: vec!["chat".to_string()],
                token_hash: format!("hash-{client}"),
                created_at: now,
                last_used: None,
                revoked: false,
                expires_at: None,
            })
            .unwrap();
    };
    let phone = paired("PHONE001", "phone", Some("ios_device"), 0, true);
    device(&phone, "phone");
    let silent = paired("SILENT01", "silent", None, 0, true);
    device(&silent, "silent");
    let kind = |id: &str| store.stated_device_kind(id).unwrap();
    assert_eq!(kind(&phone).as_deref(), Some("ios_device"));
    assert_eq!(kind(&silent), None, "a default is not what it said");
    assert_eq!(kind("no-such-device"), None);

    // Paired again it keeps its id, and what it says then counts once it is
    // let in.
    paired("SILENT02", "silent", Some("desktop_device"), 1, false);
    assert_eq!(kind(&silent), None);
    paired("SILENT03", "silent", Some("desktop_device"), 2, true);
    assert_eq!(kind(&silent).as_deref(), Some("desktop_device"));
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
        conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_device_requests_requester
                ON device_pairing_requests(requester, status);",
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

    fn put_device(conn: &Connection, device: &ApprovedDevice) -> Result<()> {
        conn.execute(
            "INSERT OR REPLACE INTO approved_devices
                (id, device_name, scopes, token_hash, created_at, revoked, expires_at, client_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                device.id,
                device.device_name,
                serde_json::to_string(&device.scopes)?,
                device.token_hash,
                device.created_at.to_rfc3339(),
                device.revoked as i32,
                device.expires_at.map(|dt| dt.to_rfc3339()),
                device.client_id,
            ],
        )?;
        Ok(())
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, Connection>> {
        self.conn
            .lock()
            .map_err(|e| eyre::eyre!("Lock poisoned: {e}"))
    }
}

// Helper to parse a chrono DateTime from a SQLite TEXT column.
fn parse_dt(s: &str) -> DateTime<Utc> {
    s.parse::<DateTime<Utc>>().unwrap_or_default()
}

fn parse_optional_dt(s: Option<String>) -> Option<DateTime<Utc>> {
    s.and_then(|v| v.parse::<DateTime<Utc>>().ok())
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
        let conn = self.lock()?;
        Self::put_device(&conn, device)
    }

    fn register_device_after(
        &self,
        device: &ApprovedDevice,
        earlier: Option<&str>,
    ) -> Result<bool> {
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let is_so: bool = match earlier {
            Some(token_hash) => tx.query_row(
                "SELECT EXISTS (SELECT 1 FROM approved_devices
                 WHERE id = ?1 AND token_hash = ?2 AND revoked = 0)",
                params![device.id, token_hash],
                |row| row.get(0),
            )?,
            None => tx.query_row(
                "SELECT NOT EXISTS (SELECT 1 FROM approved_devices
                 WHERE id = ?1 OR (client_id = ?2 AND revoked = 0))",
                params![device.id, device.client_id],
                |row| row.get(0),
            )?,
        };
        if is_so {
            Self::put_device(&tx, device)?;
            tx.commit()?;
        }
        Ok(is_so)
    }

    fn get_device_by_id(&self, id: &str) -> Result<Option<ApprovedDevice>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT id, device_name, scopes, token_hash, created_at, last_used, revoked, expires_at, client_id
             FROM approved_devices WHERE id = ?1",
        )?;
        let mut rows = stmt.query_map(params![id], |row| {
            let scopes_json: String = row.get(2)?;
            Ok(ApprovedDevice {
                id: row.get(0)?,
                device_name: row.get(1)?,
                client_id: row.get(8)?,
                scopes: serde_json::from_str(&scopes_json).unwrap_or_default(),
                token_hash: row.get(3)?,
                created_at: parse_dt(&row.get::<_, String>(4)?),
                last_used: parse_optional_dt(row.get(5)?),
                revoked: row.get::<_, i32>(6)? != 0,
                expires_at: parse_optional_dt(row.get(7)?),
            })
        })?;
        match rows.next() {
            Some(Ok(r)) => Ok(Some(r)),
            Some(Err(e)) => Err(e.into()),
            None => Ok(None),
        }
    }

    fn validate_device_token_hash(
        &self,
        token_hash: &str,
    ) -> Result<Option<(ApprovedDevice, TokenMatch)>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT id, device_name, scopes, token_hash, created_at, last_used, revoked, expires_at, client_id
             FROM approved_devices WHERE (token_hash = ?1 OR prev_token_hash = ?1) AND revoked = 0",
        )?;
        let mut rows = stmt.query_map(params![token_hash], |row| {
            let scopes_json: String = row.get(2)?;
            Ok(ApprovedDevice {
                id: row.get(0)?,
                device_name: row.get(1)?,
                client_id: row.get(8)?,
                scopes: serde_json::from_str(&scopes_json).unwrap_or_default(),
                token_hash: row.get(3)?,
                created_at: parse_dt(&row.get::<_, String>(4)?),
                last_used: parse_optional_dt(row.get(5)?),
                revoked: false,
                expires_at: parse_optional_dt(row.get(7)?),
            })
        })?;
        match rows.next() {
            Some(Ok(device)) => {
                let kind = if device.token_hash == token_hash {
                    TokenMatch::Current
                } else {
                    TokenMatch::Previous
                };
                Ok(Some((device, kind)))
            }
            Some(Err(e)) => Err(e.into()),
            None => Ok(None),
        }
    }

    fn revoke_device(&self, id: &str) -> Result<()> {
        let conn = self.lock()?;
        conn.execute(
            "UPDATE approved_devices SET revoked = 1 WHERE id = ?1",
            params![id],
        )?;
        Ok(())
    }

    fn revoke_device_with_token(&self, id: &str, token_hash: &str) -> Result<bool> {
        let conn = self.lock()?;
        let changed = conn.execute(
            "UPDATE approved_devices SET revoked = 1
             WHERE id = ?1 AND (token_hash = ?2 OR prev_token_hash = ?2) AND revoked = 0",
            params![id, token_hash],
        )?;
        Ok(changed == 1)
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
        let mut stmt = conn.prepare(
            "SELECT id, device_name, scopes, token_hash, created_at, last_used, revoked, expires_at, client_id
             FROM approved_devices
             WHERE (expires_at IS NULL OR expires_at > datetime('now'))
             ORDER BY created_at DESC",
        )?;
        let rows = stmt.query_map([], |row| {
            let scopes_json: String = row.get(2)?;
            Ok(ApprovedDevice {
                id: row.get(0)?,
                device_name: row.get(1)?,
                client_id: row.get(8)?,
                scopes: serde_json::from_str(&scopes_json).unwrap_or_default(),
                token_hash: row.get(3)?,
                created_at: parse_dt(&row.get::<_, String>(4)?),
                last_used: parse_optional_dt(row.get(5)?),
                revoked: row.get::<_, i32>(6)? != 0,
                expires_at: parse_optional_dt(row.get(7)?),
            })
        })?;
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

    fn renew_device_token(
        &self,
        id: &str,
        token_hash: &str,
        new_token_hash: &str,
        new_expires_at: Option<DateTime<Utc>>,
    ) -> Result<bool> {
        let conn = self.lock()?;
        let changed = conn.execute(
            "UPDATE approved_devices SET prev_token_hash = token_hash, token_hash = ?1, expires_at = ?2
             WHERE id = ?3 AND token_hash = ?4 AND revoked = 0",
            params![
                new_token_hash,
                new_expires_at.map(|dt| dt.to_rfc3339()),
                id,
                token_hash
            ],
        )?;
        Ok(changed == 1)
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
            "UPDATE device_pairing_requests SET pending_token = NULL, approved_at = NULL WHERE id = ?1",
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
            "UPDATE device_pairing_requests SET pending_token = NULL, approved_at = NULL
             WHERE id = ?1 AND pending_token IS NOT NULL",
            params![id],
        )?;
        Ok(token.filter(|_| cleared == 1))
    }

    fn stated_device_kind(&self, id: &str) -> Result<Option<String>> {
        let conn = self.lock()?;
        let kind = conn
            .query_row(
                "SELECT device_kind FROM device_pairing_requests
                 WHERE status = 'approved'
                   AND (id = ?1 OR client_id = (SELECT client_id FROM approved_devices
                                                WHERE id = ?1))
                 ORDER BY created_at DESC LIMIT 1",
                params![id],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()?;
        Ok(kind.flatten())
    }

    fn find_device_by_client_id(&self, client_id: &str) -> Result<Option<ApprovedDevice>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT id, device_name, scopes, token_hash, created_at, last_used, revoked, expires_at, client_id
             FROM approved_devices WHERE client_id = ?1 AND revoked = 0
             ORDER BY created_at DESC LIMIT 1",
        )?;
        let mut rows = stmt.query_map(params![client_id], |row| {
            let scopes_json: String = row.get(2)?;
            Ok(ApprovedDevice {
                id: row.get(0)?,
                device_name: row.get(1)?,
                client_id: row.get(8)?,
                scopes: serde_json::from_str(&scopes_json).unwrap_or_default(),
                token_hash: row.get(3)?,
                created_at: parse_dt(&row.get::<_, String>(4)?),
                last_used: parse_optional_dt(row.get(5)?),
                revoked: false,
                expires_at: parse_optional_dt(row.get(7)?),
            })
        })?;
        match rows.next() {
            Some(Ok(r)) => Ok(Some(r)),
            Some(Err(e)) => Err(e.into()),
            None => Ok(None),
        }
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

/// What every [`PairingStore`] does alike.
#[cfg(test)]
pub(crate) mod contract {
    use super::*;
    use crate::DevicePairingService;
    use std::sync::Arc;

    pub(crate) fn changes_to_a_device_by_its_token(store: &dyn PairingStore) {
        let registered = |token: &str| {
            let device = ApprovedDevice {
                id: "phone".to_string(),
                device_name: "phone".to_string(),
                client_id: None,
                scopes: vec!["chat".to_string()],
                token_hash: token.to_string(),
                created_at: Utc::now(),
                last_used: None,
                revoked: false,
                expires_at: None,
            };
            store.register_device(&device).unwrap();
        };
        let signs_in = |token| store.validate_device_token_hash(token).unwrap().is_some();
        let renew = |from, to| store.renew_device_token("phone", from, to, None).unwrap();
        let revoke = |token| store.revoke_device_with_token("phone", token).unwrap();

        registered("a");
        assert!(renew("a", "b"));
        assert!(!renew("a", "c"), "only from the current token");
        assert!(signs_in("a") && signs_in("b") && !signs_in("c"));

        registered("d");
        assert!(!renew("b", "e") && !revoke("a") && !revoke("b"));
        assert!(signs_in("d") && !signs_in("e"));

        assert!(renew("d", "e"));
        assert!(revoke("d"), "the previous token signs it in too");
        assert!(!signs_in("d") && !signs_in("e"));
        assert!(!renew("e", "f") && !revoke("e"));
    }

    fn pairing_in(store: Arc<dyn PairingStore>) -> DevicePairingService {
        let config = crate::PairingConfig {
            device_pairing_enabled: true,
            ..crate::PairingConfig::default()
        };
        DevicePairingService::new(store, config)
    }

    /// One device's request for a code.
    fn ask(pairing: &DevicePairingService) -> DevicePairingRequest {
        let client_id = Some("client-1".to_string());
        pairing
            .initiate("phone", vec!["chat".into()], None, client_id, None, None)
            .unwrap()
    }

    /// `store` gives a known device `another` token whenever a code is
    /// claimed.
    pub(crate) fn a_code_approved_as_the_token_changes(store: Arc<dyn PairingStore>) {
        let pairing = pairing_in(store);
        let (device, _) = pairing.approve(&ask(&pairing).code, "cli").unwrap();
        assert!(pairing.approve(&ask(&pairing).code, "cli").is_err());
        let now = pairing.device(&device.id).unwrap().unwrap();
        assert!(!now.revoked);
        assert_eq!(now.token_hash, "another");
    }

    /// No token is to come once one was collected, or cleared.
    pub(crate) fn a_token_not_to_come(store: Arc<dyn PairingStore>) {
        let pairing = pairing_in(Arc::clone(&store));
        for is_collected in [true, false] {
            let DevicePairingRequest { id, code, .. } = ask(&pairing);
            let request = || store.get_device_request_by_code(&code).unwrap().unwrap();
            store.claim_device_request(&id, "admin").unwrap();
            assert!(request().awaits_token(Utc::now()));
            store.set_device_pending_token(&id, "a").unwrap();
            assert_eq!(request().collectable_token(Utc::now()), Some("a"));
            if is_collected {
                let token = store.take_device_pending_token(&id).unwrap();
                assert_eq!(token.as_deref(), Some("a"));
            } else {
                store.clear_device_pending_token(&id).unwrap();
            }
            assert!(!request().awaits_token(Utc::now()));

            store.set_device_pending_token(&id, "late").unwrap();
            assert_eq!(request().collectable_token(Utc::now()), None);
            store.expire_stale_requests(Utc::now()).unwrap();
            assert_eq!(request().pending_token, None);
        }
    }

    /// A device's token changes between its slot being read and it being
    /// registered there.
    pub(crate) fn a_device_whose_token_changed(store: Arc<dyn PairingStore>) {
        let pairing = pairing_in(store);
        let ask = || ask(&pairing);
        let signs_in = |token: &str| pairing.validate_token(token).unwrap().is_some();
        let (device, _) = pairing.approve(&ask().code, "admin").unwrap();

        let req = ask();
        let slot = pairing.slot_for(&req).unwrap();
        let renewed = pairing.rotate_token(&device.id).unwrap();
        let looks = std::cell::Cell::new(0);
        let is_wanted = || looks.replace(looks.get() + 1) < 2;
        assert!(pairing
            .register(&req, &slot, "admin", is_wanted, true)
            .is_err());
        assert!(signs_in(&renewed), "given up before it was tried again");

        let req = ask();
        let registered = pairing
            .register(&req, &slot, "admin", || true, true)
            .unwrap();
        let registered = registered.unwrap();
        assert_eq!(registered.device.id, device.id);
        assert!(signs_in(&registered.token) && !signs_in(&renewed));

        let req = ask();
        let slot = pairing.slot_for(&req).unwrap();
        pairing.revoke(&device.id).unwrap();
        assert!(pairing
            .register(&req, &slot, "admin", || true, true)
            .is_err());
        assert!(!signs_in(&registered.token), "it is another device by now");
        assert_eq!(pairing.list_devices().unwrap().len(), 1);
    }

    pub(crate) fn a_device_registered_after_another(store: &dyn PairingStore) {
        let device = |id: &str, token: &str| ApprovedDevice {
            id: id.to_string(),
            device_name: "phone".to_string(),
            client_id: Some("client-1".to_string()),
            scopes: vec!["chat".to_string()],
            token_hash: token.to_string(),
            created_at: Utc::now(),
            last_used: None,
            revoked: false,
            expires_at: None,
        };
        let register = |id: &str, token: &str, earlier: Option<&str>| {
            let device = device(id, token);
            store.register_device_after(&device, earlier).unwrap()
        };
        let signs_in = |token| store.validate_device_token_hash(token).unwrap().is_some();

        assert!(!register("phone", "a", Some("0")), "there is none");
        assert!(register("phone", "a", None));
        assert!(!register("phone", "b", None), "there is one");
        assert!(!register("other", "b", None), "another has its client id");
        assert!(signs_in("a") && !signs_in("b"));

        assert!(register("phone", "b", Some("a")));
        assert!(!register("phone", "c", Some("a")), "it is another by now");
        assert!(signs_in("b") && !signs_in("a") && !signs_in("c"));

        store.revoke_device("phone").unwrap();
        assert!(!register("phone", "c", Some("b")), "it is revoked");
        assert!(register("other", "c", None));
        assert!(signs_in("c") && !signs_in("b"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;
    use std::sync::Arc;

    #[test]
    fn device_requests_keep_their_identity_hint_and_kind() {
        device_request_contract(&SqlitePairingStore::in_memory().unwrap());
    }

    #[test]
    fn a_device_is_the_kind_it_said_it_was() {
        stated_kind_contract(&SqlitePairingStore::in_memory().unwrap());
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
    fn a_device_whose_token_changed() {
        let store = SqlitePairingStore::in_memory().unwrap();
        contract::a_device_whose_token_changed(Arc::new(store));
    }

    #[test]
    fn a_code_approved_as_the_token_changes() {
        let store = SqlitePairingStore::in_memory().unwrap();
        let sql = "CREATE TRIGGER another AFTER UPDATE OF status ON device_pairing_requests
                   BEGIN UPDATE approved_devices SET token_hash = 'another'; END";
        store.lock().unwrap().execute_batch(sql).unwrap();
        contract::a_code_approved_as_the_token_changes(Arc::new(store));
    }

    #[test]
    fn a_token_not_to_come() {
        contract::a_token_not_to_come(Arc::new(SqlitePairingStore::in_memory().unwrap()));
    }

    #[test]
    fn a_device_registered_after_another() {
        super::contract::a_device_registered_after_another(
            &SqlitePairingStore::in_memory().unwrap(),
        );
    }

    #[test]
    fn changes_to_a_device_by_its_token() {
        super::contract::changes_to_a_device_by_its_token(
            &SqlitePairingStore::in_memory().unwrap(),
        );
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
