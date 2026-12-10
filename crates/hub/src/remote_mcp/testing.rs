//! Fixtures shared by the remote MCP unit tests: a gateway state with real
//! identity and token stores and nothing else, plus token minting helpers.

use std::collections::HashMap;
use std::sync::Arc;

use chrono::{DateTime, Duration, Utc};

use workforce_common::settings::RemoteMcpConfig;
use workforce_identity::remote_mcp_token::{self, RemoteMcpToken, RemoteMcpTokenStore};
use workforce_identity::sqlite::SqliteIdentityStore;
use workforce_identity::store::IdentityAndTeamStore;
use workforce_identity::types::Identity;

use crate::agent_registry::AgentRegistry;
use crate::gateway::GatewayState;

pub(crate) struct Fixture {
    pub state: Arc<GatewayState>,
    pub identities: Arc<SqliteIdentityStore>,
    pub tokens: Arc<dyn RemoteMcpTokenStore>,
}

pub(crate) fn fixture(enabled: bool) -> Fixture {
    fixture_with(enabled, true)
}

/// `bind_tokens = false` leaves the gateway without a token store while the
/// fixture still holds one, for the fail-closed path.
pub(crate) fn fixture_with(enabled: bool, bind_tokens: bool) -> Fixture {
    let identities = Arc::new(SqliteIdentityStore::in_memory().expect("in-memory identity store"));
    let tokens = Arc::clone(&identities).as_remote_mcp_token_store();
    // The hub's own size: a turn's frames all fit, as they do served.
    let (broadcast_tx, _rx) = tokio::sync::broadcast::channel(256);
    let skills_dir = std::path::PathBuf::from("/tmp/remote-mcp-test-skills");
    let external_skills = crate::external_skills::ExternalSkills::shared(&skills_dir);
    let state = Arc::new(GatewayState {
        registry: Arc::new(AgentRegistry::from_parts(
            HashMap::new(),
            "default".to_string(),
        )),
        nats: None,
        auth_token: "gateway-token".to_string(),
        broadcast_tx,
        progress_forwarders: Default::default(),
        channel_pairing: None,
        device_pairing: None,
        sentinel: Default::default(),
        access_gate: crate::access_gate::AccessGate::new(HashMap::new()),
        drain_token: tokio_util::sync::CancellationToken::new(),
        node_invoke_pending: Arc::default(),
        orchestrator: None,
        local_agents: crate::local_agent_registry::LocalAgentRegistry::new(),
        voice_listeners: Arc::new(crate::voice_announce::VoiceListeners::default()),
        vault: None,
        artifact_store: None,
        def_store: None,
        overlay_kick: None,
        workflow_runtime: None,
        playbook_runtime: None,
        consolidation_runtime: None,
        monitor_engine: None,
        engagement_overrides: Arc::new(workforce_common::engagement::EngagementOverrides::new()),
        config_path: None,
        identity_store: Some(
            Arc::clone(&identities) as Arc<dyn workforce_identity::store::IdentityStore>
        ),
        team_store: None,
        remote_mcp_tokens: bind_tokens.then(|| Arc::clone(&tokens)),
        remote_mcp: RemoteMcpConfig {
            enabled,
            ..Default::default()
        },
        desk_boss: Default::default(),
        desk_key_export: Default::default(),
        uplinks: Default::default(),
        permission_evaluator: None,
        destructive_baseline_active: false,
        telemetry_store: None,
        jwt_config: None,
        rate_limiter: None,
        pairing_limits: None,
        login_limits: None,
        password_checks: Default::default(),
        action_limiter: None,
        trusted_proxies: Arc::new(crate::trusted_proxy::TrustedProxyConfig::default()),
        sockets: Default::default(),
        skills_dir,
        slack: Default::default(),
        skill_catalog: Arc::new(crate::skill_catalog::SkillCatalog::live(
            &Default::default(),
            None,
            Arc::clone(&external_skills),
        )),
        external_skills,
        #[cfg(feature = "oidc")]
        oidc_provider: None,
        pictures: None,
        boss: None,
    });
    Fixture {
        state,
        identities,
        tokens,
    }
}

/// Register one plain agent under each of `ids` on the fixture's registry,
/// whose default agent is `default`.
pub(crate) async fn with_agents(fixture: &Fixture, data_dir: &std::path::Path, ids: &[&str]) {
    let service = crate::serve::testing::plain_service(data_dir).await;
    for id in ids {
        fixture.state.registry.insert(id, Arc::clone(&service));
    }
}

pub(crate) struct TokenShape {
    pub expires_at: DateTime<Utc>,
    pub last_used_at: Option<DateTime<Utc>>,
    pub revoked_at: Option<DateTime<Utc>>,
    pub scopes: Vec<String>,
}

impl Default for TokenShape {
    fn default() -> Self {
        Self {
            expires_at: Utc::now() + Duration::days(90),
            last_used_at: None,
            revoked_at: None,
            scopes: vec![super::tokens::TOKEN_SCOPE.to_string()],
        }
    }
}

/// Mint and persist a token for `identity`, returning the plaintext.
pub(crate) fn issue(fixture: &Fixture, identity: &Identity, shape: TokenShape) -> String {
    let minted = remote_mcp_token::mint();
    fixture
        .tokens
        .create_token(&RemoteMcpToken {
            id: uuid::Uuid::new_v4(),
            identity_id: identity.id,
            label: "test".to_string(),
            token_hash: minted.hash,
            scopes: shape.scopes,
            created_at: Utc::now(),
            expires_at: shape.expires_at,
            last_used_at: shape.last_used_at,
            revoked_at: shape.revoked_at,
            desk_link: None,
        })
        .expect("token persists");
    minted.plaintext
}

pub(crate) fn bearer(token: &str) -> axum::http::HeaderMap {
    let mut headers = axum::http::HeaderMap::new();
    headers.insert(
        axum::http::header::AUTHORIZATION,
        format!("Bearer {token}").parse().expect("header value"),
    );
    headers
}

/// `fixture` with a pairing service, and remote MCP's device minting
/// switched as `allow_device_tokens` says.
pub(crate) fn fixture_with_devices(
    allow_device_tokens: bool,
) -> (Fixture, Arc<workforce_pairing::SqlitePairingStore>) {
    let fx = fixture(true);
    let devices = Arc::new(
        workforce_pairing::SqlitePairingStore::in_memory().expect("in-memory pairing store"),
    );
    let pairing = Arc::new(workforce_pairing::DevicePairingService::new(
        Arc::clone(&devices) as Arc<dyn workforce_pairing::PairingStore>,
        workforce_pairing::types::PairingConfig::default(),
    ));
    let state = Arc::try_unwrap(fx.state)
        .ok()
        .expect("the fixture's only handle");
    let state = Arc::new(GatewayState {
        device_pairing: Some(Arc::clone(&pairing)),
        remote_mcp: RemoteMcpConfig {
            allow_device_tokens,
            ..state.remote_mcp.clone()
        },
        ..state
    });
    (
        Fixture {
            state,
            identities: fx.identities,
            tokens: fx.tokens,
        },
        devices,
    )
}

/// Pairs a desktop (Desk) device named `name` to `person` and returns it
/// with its bearer.
pub(crate) fn pair_device(
    fixture: &Fixture,
    devices: &workforce_pairing::SqlitePairingStore,
    person: &mut Identity,
    name: &str,
) -> (workforce_pairing::ApprovedDevice, String) {
    pair_device_as(fixture, devices, person, name, "desktop_device")
}

/// [`pair_device`] as a device of `kind`.
pub(crate) fn pair_device_as(
    fixture: &Fixture,
    devices: &workforce_pairing::SqlitePairingStore,
    person: &mut Identity,
    name: &str,
    kind: &str,
) -> (workforce_pairing::ApprovedDevice, String) {
    use workforce_identity::store::IdentityStore;
    let bearer = format!("wfp_{}", uuid::Uuid::new_v4().simple());
    let device = workforce_pairing::ApprovedDevice {
        id: uuid::Uuid::new_v4().to_string(),
        device_name: name.to_string(),
        client_id: None,
        scopes: vec![],
        token_hash: blake3::hash(bearer.as_bytes()).to_hex().to_string(),
        created_at: Utc::now(),
        last_used: None,
        revoked: false,
        expires_at: None,
    };
    workforce_pairing::PairingStore::register_device(devices, &device).expect("device persists");
    person.link_id(
        crate::device_link::device_link_key(kind, &device.id),
        &device.id,
    );
    fixture
        .identities
        .update(person)
        .expect("identity links the device");
    (device, bearer)
}
