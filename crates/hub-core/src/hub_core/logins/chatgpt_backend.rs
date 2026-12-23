//! The ChatGPT backend as this hub reaches it.

use url::Url;
use workforce_agent::llm::responses::{
    ChatGptAccess, LimitSnapshot, ResponsesClient, ResponsesError, CHATGPT_CODEX_BASE,
};
use workforce_common::settings::SubscriptionConfig;

use super::chatgpt_auth::{AuthJson, RefreshError, TokenRefresher, REFRESH_HORIZON};
use super::resolve::Login;

/// The ChatGPT backend as this hub reaches it: the wire client, the token
/// refresher and the install-wide kill switch.
#[derive(Clone)]
pub struct ChatGptBackend {
    client: ResponsesClient,
    refresher: TokenRefresher,
    enabled: bool,
}

/// Why a login's plan couldn't be read.
#[derive(Debug, thiserror::Error)]
pub enum UsageError {
    #[error(transparent)]
    Refresh(#[from] RefreshError),
    #[error(transparent)]
    Backend(#[from] ResponsesError),
    /// The login holds nothing the plan can be read with.
    #[error("{0}")]
    Unusable(&'static str),
}

impl ChatGptBackend {
    pub fn new(config: &SubscriptionConfig) -> Self {
        let http = reqwest::Client::new();
        Self {
            client: ResponsesClient::new(
                http.clone(),
                Url::parse(CHATGPT_CODEX_BASE).expect("the ChatGPT backend URL parses"),
            ),
            refresher: TokenRefresher::new(http),
            enabled: config.chatgpt_direct,
        }
    }

    /// The wire client the backend's calls stream through.
    pub fn client(&self) -> &ResponsesClient {
        &self.client
    }

    pub fn refresher(&self) -> &TokenRefresher {
        &self.refresher
    }

    /// Whether the install lets agents call the ChatGPT backend directly.
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// How full `login`'s plan is, as the backend reports it. The sign-in
    /// is refreshed first when it is about to expire, and once more when the
    /// backend refuses it as unauthorized, as calls do; one refused for good
    /// is marked so.
    pub async fn usage(&self, login: &Login) -> Result<LimitSnapshot, UsageError> {
        let seen = login
            .auth()
            .ok_or(UsageError::Unusable("not a ChatGPT sign-in"))?;
        let auth = settled(
            login,
            seen,
            self.refresher
                .fresh(&login.slot, seen, REFRESH_HORIZON)
                .await,
        )?;
        match self.read(&auth).await {
            Err(UsageError::Backend(ResponsesError::Unauthorized(_))) => {
                let renewed =
                    settled(login, &auth, self.refresher.renew(&login.slot, &auth).await)?;
                self.read(&renewed).await.inspect_err(|e| {
                    if matches!(e, UsageError::Backend(ResponsesError::Unauthorized(_))) {
                        login.refreshed(renewed.clone()).mark_refused();
                    }
                })
            }
            read => read,
        }
    }

    async fn read(&self, auth: &AuthJson) -> Result<LimitSnapshot, UsageError> {
        let (Some(access_token), Some(account_id)) = (auth.access_token(), auth.account_id())
        else {
            return Err(UsageError::Unusable(
                "the sign-in carries no access token or account",
            ));
        };
        Ok(self
            .client
            .usage(&ChatGptAccess {
                access_token,
                account_id: &account_id,
            })
            .await?)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn at(base: &str, token_url: String, enabled: bool) -> Self {
        let http = reqwest::Client::new();
        Self {
            client: ResponsesClient::new(http.clone(), Url::parse(base).unwrap()),
            refresher: TokenRefresher::at(http, token_url),
            enabled,
        }
    }
}

/// A refresh of `login`, which held `auth`: one refused for good marks the
/// login so, as calls do.
fn settled(
    login: &Login,
    auth: &AuthJson,
    refreshed: Result<AuthJson, RefreshError>,
) -> Result<AuthJson, UsageError> {
    refreshed.map_err(|e| {
        if !matches!(e, RefreshError::Transient(_)) {
            login.refreshed(auth.clone()).mark_refused();
        }
        e.into()
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use chrono::{TimeDelta, Utc};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    use workforce_common::subscription::{CredentialTier, LoginOwner, SubscriptionKind};

    use super::*;
    use crate::hub_core::logins::cooldown::CooldownStore;
    use crate::hub_core::logins::resolve::{read, VaultSlot};
    use crate::hub_core::logins::test_support::{jwt, login};
    use crate::vault::Vault;

    const USAGE: &str = r#"{"plan_type":"pro","rate_limit":{
        "primary_window":{"used_percent":12,"limit_window_seconds":18000,"reset_at":4102444800}}}"#;

    struct Fixture {
        server: MockServer,
        backend: ChatGptBackend,
        slot: VaultSlot,
        _dir: tempfile::TempDir,
    }

    impl Fixture {
        async fn new() -> Self {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/oauth/token"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "access_token": jwt(serde_json::json!({
                        "exp": (Utc::now() + TimeDelta::hours(1)).timestamp(),
                        "tag": "renewed"
                    })),
                    "refresh_token": "rt-1",
                })))
                .mount(&server)
                .await;
            let dir = tempfile::tempdir().unwrap();
            let vault = Arc::new(Vault::open(&dir.path().join("global.enc"), "test-key").unwrap());
            let key = SubscriptionKind::ChatGpt.vault_key();
            let account = format!("acct-{}", uuid::Uuid::new_v4());
            vault.set(key, &login(&account, "a0", "rt-0")).unwrap();
            let backend =
                ChatGptBackend::at(&server.uri(), format!("{}/oauth/token", server.uri()), true);
            Self {
                server,
                backend,
                slot: VaultSlot {
                    vault,
                    key: key.to_string(),
                },
                _dir: dir,
            }
        }

        fn login(&self) -> Login {
            read(
                SubscriptionKind::ChatGpt,
                CredentialTier::SystemShared,
                self.slot.clone(),
                LoginOwner::Install,
            )
            .unwrap()
        }

        fn refused(&self) -> bool {
            let stored = self.login();
            CooldownStore::global()
                .dead_at(&stored.slot, &stored.credential.fingerprint(), Utc::now())
                .is_some()
        }
    }

    #[tokio::test]
    async fn an_unauthorized_read_refreshes_the_sign_in_once_and_keeps_the_refresh() {
        let fx = Fixture::new().await;
        Mock::given(method("GET"))
            .and(path("/wham/usage"))
            .respond_with(ResponseTemplate::new(401).set_body_string(r#"{"detail":"expired"}"#))
            .up_to_n_times(1)
            .mount(&fx.server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wham/usage"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(USAGE, "application/json"))
            .mount(&fx.server)
            .await;
        let usage = fx.backend.usage(&fx.login()).await.expect("read");
        assert_eq!(usage.plan.as_deref(), Some("pro"));
        assert_eq!(
            usage.primary.map(|w| (w.used_percent, w.window_minutes)),
            Some((12.0, Some(300)))
        );
        assert_eq!(usage.secondary, None, "a window not said is none");
        assert_eq!(
            fx.login().auth().unwrap().refresh_token(),
            Some("rt-1"),
            "the refresh is stored where calls store it"
        );
        assert!(!fx.refused());
    }

    #[tokio::test]
    async fn a_sign_in_still_unauthorized_after_its_refresh_is_refused_for_good() {
        let fx = Fixture::new().await;
        Mock::given(method("GET"))
            .and(path("/wham/usage"))
            .respond_with(ResponseTemplate::new(401).set_body_string(r#"{"detail":"revoked"}"#))
            .expect(2)
            .mount(&fx.server)
            .await;
        let err = fx.backend.usage(&fx.login()).await.unwrap_err();
        assert!(
            matches!(err, UsageError::Backend(ResponsesError::Unauthorized(_))),
            "{err}"
        );
        assert!(fx.refused(), "skipped until it is signed in again");
    }

    #[tokio::test]
    async fn an_unreadable_answer_is_an_error_and_refuses_nothing() {
        let fx = Fixture::new().await;
        Mock::given(method("GET"))
            .and(path("/wham/usage"))
            .respond_with(ResponseTemplate::new(200).set_body_string("not json"))
            .mount(&fx.server)
            .await;
        let err = fx.backend.usage(&fx.login()).await.unwrap_err();
        assert!(
            matches!(err, UsageError::Backend(ResponsesError::Stream(_))),
            "{err}"
        );
        assert!(!fx.refused());
    }
}
