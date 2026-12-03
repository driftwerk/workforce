//! Password sign-in under its limits: a backoff per account from any
//! address, which an account skips where it last signed in, and the same
//! answer for an unknown email as for a wrong password.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use reqwest::StatusCode;
use serde_json::{json, Value};
use workforce_hub::agent_registry::AgentRegistry;
use workforce_hub::rate_limit::{BackoffConfig, LoginLimits, RateLimitConfig};
use workforce_identity::sqlite::SqliteIdentityStore;
use workforce_identity::store::IdentityStore;
use workforce_identity::types::{Identity, IdentityRole};

use crate::support::{agent_service, serve, GatewayParts};

const PASSWORD: &str = "a-long-enough-password";

struct Hub {
    addr: SocketAddr,
    _data: tempfile::TempDir,
}

async fn hub() -> Hub {
    let data = tempfile::tempdir().unwrap();
    let service = agent_service(data.path()).await;
    let identities = SqliteIdentityStore::in_memory().unwrap();
    identities
        .create(
            &Identity::new("Member", IdentityRole::Member)
                .with_email("member@example.com")
                .with_password_hash(workforce_identity::password::hash_password(PASSWORD).unwrap()),
        )
        .unwrap();
    let limits = LoginLimits::new(
        BackoffConfig {
            first: Duration::from_secs(60),
            max: Duration::from_secs(900),
            forgive_every: Duration::from_secs(300),
        },
        RateLimitConfig {
            max_attempts: 30,
            window: Duration::from_secs(900),
            lockout: Duration::from_secs(900),
            exempt_loopback: true,
        },
        Duration::from_secs(3600),
    );
    let state = GatewayParts {
        login_limits: Some(Arc::new(limits)),
        ..GatewayParts::new(
            AgentRegistry::from_parts(
                [("default".to_string(), service)].into_iter().collect(),
                "default".into(),
            ),
            Arc::new(identities) as Arc<dyn IdentityStore>,
            std::path::PathBuf::from("/tmp/login-routes-test-skills"),
        )
    }
    .state();
    Hub {
        addr: serve(state).await,
        _data: data,
    }
}

impl Hub {
    async fn login(&self, email: &str, password: &str) -> (StatusCode, Value) {
        let response = reqwest::Client::new()
            .post(format!("http://{}/api/auth/login", self.addr))
            .json(&json!({ "email": email, "password": password }))
            .send()
            .await
            .unwrap();
        let status = response.status();
        (status, response.json().await.unwrap_or(Value::Null))
    }
}

#[tokio::test]
async fn an_unknown_email_is_answered_and_backed_off_like_a_wrong_password() {
    let hub = hub().await;

    let unknown = hub.login("nobody@example.com", "guess").await;
    let wrong = hub.login("member@example.com", "guess").await;
    assert_eq!(unknown, wrong);
    assert_eq!(unknown.0, StatusCode::UNAUTHORIZED);

    let unknown = hub.login("nobody@example.com", "guess").await;
    let wrong = hub.login("Member@Example.com", "guess").await;
    assert_eq!(unknown.0, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(wrong.0, StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn an_account_skips_its_backoff_where_it_last_signed_in() {
    let hub = hub().await;

    assert_eq!(
        hub.login("member@example.com", PASSWORD).await.0,
        StatusCode::OK
    );
    assert_eq!(
        hub.login("member@example.com", "guess").await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        hub.login("member@example.com", PASSWORD).await.0,
        StatusCode::OK,
        "a known address isn't held off by its account's strikes"
    );
}
