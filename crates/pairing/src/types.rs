use std::collections::HashMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// Pairing policy for a channel platform.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PairingPolicy {
    /// Unknown senders get a pairing code; owner must approve.
    Pairing,
    /// Only pre-approved senders can interact.
    Allowlist,
    /// Anyone can interact (no pairing needed).
    #[default]
    Open,
    /// No interactions accepted.
    Disabled,
}

/// Status of a pairing request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PairingStatus {
    Pending,
    Approved,
    Rejected,
    Expired,
}

impl PairingStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Approved => "approved",
            Self::Rejected => "rejected",
            Self::Expired => "expired",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "pending" => Some(Self::Pending),
            "approved" => Some(Self::Approved),
            "rejected" => Some(Self::Rejected),
            "expired" => Some(Self::Expired),
            _ => None,
        }
    }
}

/// A channel pairing request from an unknown sender.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChannelPairingRequest {
    pub id: String,
    /// 8-character pairing code.
    pub code: String,
    /// Platform name (e.g. "slack", "discord", "telegram", "ws").
    pub platform: String,
    /// Platform-specific channel/conversation ID.
    pub channel_id: String,
    /// Platform-specific sender ID.
    pub sender_id: String,
    /// Human-readable sender name.
    pub sender_name: String,
    pub status: PairingStatus,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    pub approved_by: Option<String>,
    pub approved_at: Option<DateTime<Utc>>,
}

/// An approved sender on a channel's allowlist.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChannelAllowlistEntry {
    pub id: String,
    pub platform: String,
    pub channel_id: String,
    pub sender_id: String,
    pub sender_name: String,
    pub added_at: DateTime<Utc>,
    /// How the entry was added: "pairing:<code>" or "manual".
    pub added_by: String,
}

/// A device/API pairing request from an external service.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DevicePairingRequest {
    pub id: String,
    /// 8-character pairing code.
    pub code: String,
    /// Human-readable device/service name.
    pub device_name: String,
    /// Stable client-generated UUID for device identity across re-pairs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    /// Optional Ed25519 public key (base64).
    pub public_key: Option<String>,
    /// Requested API scopes.
    pub scopes: Vec<String>,
    pub status: PairingStatus,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    pub approved_by: Option<String>,
    pub approved_at: Option<DateTime<Utc>>,
    /// The token stored after admin approval so the device can collect it
    /// once, in plaintext (the device's own record keeps only its hash). It
    /// is collectable for [`PENDING_TOKEN_TTL_SECS`] after approval, then
    /// gone: see [`DevicePairingRequest::collectable_token`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending_token: Option<String>,
    /// Caller-supplied hint for which existing identity owns this device,
    /// either as a UUID (`identities.id`) or an email address. Used by the
    /// gateway on approval to auto-link the device, removing the need for a
    /// separate JWT login step on the client. Mirrors the identity-by-email
    /// auto-match used by Slack and Keycloak/OIDC provisioning. `None` means
    /// the device is paired anonymously and can be linked later.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity_hint: Option<String>,
    /// Which kind of device this is, e.g. `ios_device`, `voice_device` or
    /// `desktop_device`.
    ///
    /// Becomes the key under which the device is recorded in
    /// `Identity.linked_ids`, which is a map of *platform* to one id. Pairing
    /// used to hardcode `ios_device` for everything, so pairing any second
    /// device silently overwrote the first — unlinking a device still in use.
    /// `None` means `ios_device`, preserving the behaviour of clients that
    /// predate this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_kind: Option<String>,
}

/// How long after approval a device may collect its token from the status
/// endpoint. The plaintext copy is cleared after this, collected or not (the
/// device then pairs again), so a token never sits in the database for good.
pub const PENDING_TOKEN_TTL_SECS: i64 = 600;

impl DevicePairingRequest {
    /// The token this request still holds for its device to collect at `now`:
    /// `None` when none was kept, or when it is past
    /// [`PENDING_TOKEN_TTL_SECS`] since approval (or of no known approval).
    pub fn collectable_token(&self, now: DateTime<Utc>) -> Option<&str> {
        let token = self.pending_token.as_deref()?;
        let approved_at = self.approved_at?;
        (now < approved_at + chrono::Duration::seconds(PENDING_TOKEN_TTL_SECS)).then_some(token)
    }
}

/// The `linked_ids` key used when a pairing request names no kind. Every
/// client that predates `device_kind` was an iOS device, so this keeps their
/// links exactly where they already are.
pub const DEFAULT_DEVICE_KIND: &str = "ios_device";

/// Every `linked_ids` key a paired device may be recorded under, most common
/// first. Lookup walks this list, so a new surface must be added here or it
/// pairs successfully and then never resolves to its owner.
pub const DEVICE_KINDS: &[&str] = &[DEFAULT_DEVICE_KIND, "voice_device", "desktop_device"];

/// Names a client has sent for a kind in [`DEVICE_KINDS`]. Desk first paired
/// as `desk`, which nothing looked up, so its devices never resolved to their
/// person; a request naming an alias is recorded under the real kind, and
/// lookup still reads links already saved under the alias.
pub const DEVICE_KIND_ALIASES: &[(&str, &str)] = &[("desk", "desktop_device")];

/// Normalise a caller-supplied device kind into something safe to use as a
/// `linked_ids` key and a database value: lowercase, ASCII alphanumeric and
/// underscores only, length-bounded. Anything else is rejected rather than
/// coerced, so a typo surfaces at pairing instead of silently creating a
/// second namespace that never matches on lookup.
pub fn normalise_device_kind(raw: &str) -> Option<String> {
    let kind = raw.trim().to_ascii_lowercase().replace(['-', ' '], "_");
    if let Some((_, canonical)) = DEVICE_KIND_ALIASES.iter().find(|(alias, _)| *alias == kind) {
        return Some((*canonical).to_string());
    }
    let valid = !kind.is_empty()
        && kind.len() <= 32
        && kind.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        && kind.starts_with(|c: char| c.is_ascii_alphabetic());
    valid.then_some(kind)
}

/// Which token-hash column a presented token matched against during validation.
///
/// `Current` means the active `token_hash` matched — the steady-state path.
/// `Previous` means the historic `prev_token_hash` matched — the recovery path
/// taken when a client never received the response from a successful rotation.
/// Callers in the rotation code path must refuse to rotate when `Previous`
/// matched so the single-entry recovery slot is never overwritten before the
/// client has caught up.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TokenMatch {
    Current,
    Previous,
}

/// An approved device with its token hash.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApprovedDevice {
    pub id: String,
    pub device_name: String,
    /// Stable client-generated UUID for device identity across re-pairs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    pub scopes: Vec<String>,
    /// blake3 hash of the issued bearer token.
    pub token_hash: String,
    pub created_at: DateTime<Utc>,
    pub last_used: Option<DateTime<Utc>>,
    pub revoked: bool,
    /// Token expiry. `None` means never expires (backward compat).
    pub expires_at: Option<DateTime<Utc>>,
    /// Set when another device of the same person's let this one in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub let_in: Option<LetIn>,
}

/// How a device was let in by another: it works only while that one is
/// approved, whichever way that one is revoked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LetIn {
    /// The device that let it in.
    pub by: String,
    /// An opaque key for what was let in, the same each time it is.
    #[serde(default, skip_serializing)]
    pub key: String,
}

impl LetIn {
    /// From its two columns, which are set together.
    pub(crate) fn of(by: Option<String>, key: Option<String>) -> Option<Self> {
        by.zip(key).map(|(by, key)| Self { by, key })
    }
}

/// What a store reads of a device, from [`DEVICES`].
pub(crate) const DEVICE_COLUMNS: &str = "id, device_name, scopes, token_hash, created_at, \
     last_used, revoked, expires_at, client_id, let_in_by, let_in_for";

/// The approved devices as every read sees them: one let in by another
/// counts as revoked once that other is, or is gone.
pub(crate) const DEVICES: &str = "(SELECT d.id, d.device_name, d.scopes, d.token_hash, \
     d.prev_token_hash, d.created_at, d.last_used, d.expires_at, d.client_id, d.let_in_by, \
     d.let_in_for, \
     (d.revoked OR (d.let_in_by IS NOT NULL AND NOT EXISTS ( \
         SELECT 1 FROM approved_devices AS by_device \
         WHERE by_device.id = d.let_in_by AND NOT by_device.revoked))) AS revoked \
     FROM approved_devices AS d) AS devices";

/// A node pairing request from a compute node wanting to join.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodePairingRequest {
    pub id: String,
    /// 8-character pairing code.
    pub code: String,
    pub node_id: String,
    pub node_name: String,
    /// Node type (e.g. "local", "remote").
    pub node_type: String,
    pub capabilities: Vec<String>,
    pub status: PairingStatus,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    pub approved_by: Option<String>,
    pub approved_at: Option<DateTime<Utc>>,
}

/// Configuration for the pairing subsystem.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PairingConfig {
    /// Default channel pairing policy.
    #[serde(default)]
    pub channel_policy: PairingPolicy,
    /// Per-platform policy overrides (e.g. "slack" -> Pairing).
    #[serde(default)]
    pub platform_policies: HashMap<String, PairingPolicy>,
    /// Pairing code TTL in seconds (default: 900 = 15 minutes).
    #[serde(default = "default_code_ttl")]
    pub code_ttl_secs: u64,
    /// Maximum live pending pairing requests across all types (default: 500).
    /// Reaching it refuses new requests and never touches waiting ones.
    #[serde(default = "default_max_pending")]
    pub max_pending: usize,
    /// Maximum live pending device requests one client address may hold
    /// (default: 5). An IPv6 client is counted by its /64.
    #[serde(default = "default_max_pending_per_address")]
    pub max_pending_per_address: usize,
    /// Whether device/API pairing is enabled.
    #[serde(default)]
    pub device_pairing_enabled: bool,
    /// Whether node pairing is required (false = auto-accept).
    #[serde(default)]
    pub node_pairing_enabled: bool,
    /// Device token TTL in seconds (default: 30 days). 0 = never expires.
    #[serde(default = "default_device_token_ttl")]
    pub device_token_ttl_secs: u64,
    /// Who may connect a device to an account: every member, each into their
    /// own account (the default), or only admins.
    #[serde(default)]
    pub who_can_connect: WhoCanConnect,
    /// Whether Desk on a person's computer may connect their phone, once they
    /// say yes there, without a sign-in on the phone (the default). A
    /// workspace that asks each device for its own company sign-in turns this
    /// off: a phone connected this way isn't asked for one.
    #[serde(default = "default_true")]
    pub desk_connects_phones: bool,
}

/// `[pairing] who_can_connect` — who may approve a device pairing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WhoCanConnect {
    /// Any signed-in person may connect a device to their own account; only
    /// admins may connect one to someone else's.
    #[default]
    Members,
    /// Only admins may approve a device pairing.
    Admins,
}

impl Default for PairingConfig {
    fn default() -> Self {
        Self {
            channel_policy: PairingPolicy::Open,
            platform_policies: HashMap::new(),
            code_ttl_secs: default_code_ttl(),
            max_pending: default_max_pending(),
            max_pending_per_address: default_max_pending_per_address(),
            device_pairing_enabled: false,
            node_pairing_enabled: false,
            device_token_ttl_secs: default_device_token_ttl(),
            who_can_connect: WhoCanConnect::default(),
            desk_connects_phones: true,
        }
    }
}

fn default_true() -> bool {
    true
}

fn default_code_ttl() -> u64 {
    900
}

fn default_max_pending() -> usize {
    500
}

fn default_max_pending_per_address() -> usize {
    5
}

fn default_device_token_ttl() -> u64 {
    2_592_000 // 30 days
}

/// What a device sends to ask for a pairing code, and who asked. `requester`
/// is an opaque key the caller derives from the client's address (never the
/// address itself), and `None` where no per-address cap applies: an admin, the
/// hub itself, or a client on loopback. `by_admin` asks are never turned away
/// by the hub-wide cap, so an admin can still pair a device while it is full.
#[derive(Debug, Clone, Default)]
pub struct DeviceAsk {
    pub device_name: String,
    pub scopes: Vec<String>,
    pub public_key: Option<String>,
    pub client_id: Option<String>,
    pub identity_hint: Option<String>,
    pub device_kind: Option<String>,
    pub requester: Option<String>,
    pub by_admin: bool,
}

/// The caps a new device request is admitted under, counted over live
/// pending requests only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PendingCaps {
    /// Device requests one requester may have waiting.
    pub per_requester: usize,
    /// Requests of every kind the hub may have waiting.
    pub total: usize,
}

impl PendingCaps {
    /// The caps `config` sets for `ask`.
    pub fn for_ask(config: &PairingConfig, ask: &DeviceAsk) -> Self {
        Self {
            per_requester: config.max_pending_per_address,
            total: if ask.by_admin {
                usize::MAX
            } else {
                config.max_pending
            },
        }
    }
}

/// Which cap refused a device a pairing code. Carried in the `eyre::Report`
/// from [`crate::DevicePairingService::initiate_async`], so a caller can
/// answer each with its own status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PairingRefused {
    /// This client address already has as many codes waiting as it may.
    RequesterFull,
    /// The hub already has as many codes waiting as it may.
    HubFull,
}

impl std::fmt::Display for PairingRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::RequesterFull => "Too many pending pairing requests from this address",
            Self::HubFull => "Too many pending pairing requests",
        })
    }
}

impl std::error::Error for PairingRefused {}
