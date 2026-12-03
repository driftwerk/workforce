//! Multi-account IMAP connection manager.
//!
//! Holds configurations for multiple email accounts and lazily establishes
//! connections on first use. Connections are reused across operations.

use std::collections::HashMap;
use std::sync::Arc;

use tracing::{debug, info};
use workforce_common::settings::SecretStore;

use crate::adapters::auth::{companion_for, resolve_at};

use super::client::ImapClient;
use super::config::{EmailAccountConfig, EmailSkillConfig};
use super::error::EmailError;

/// Multi-account IMAP connection manager.
///
/// Stores account configurations and lazily creates `ImapClient` connections
/// on first access. Connections are cached and reused — each call to `get()`
/// returns the existing client (with a health check) or creates a new one.
///
/// When a [`SecretStore`] is provided, credentials are re-resolved on each
/// `get()` call, enabling per-user credential resolution. If the resolved
/// credentials differ from the cached connection, the old connection is
/// dropped and a new one is established.
pub struct ImapConnector {
    configs: HashMap<String, EmailAccountConfig>,
    /// Active clients by account name and the exact config they were made
    /// for: two people's accounts of one name and username, with other
    /// credentials, each get their own session.
    clients: HashMap<ClientKey, ImapClient>,
    /// Each client's turn to be lent out, by the same key.
    turns: HashMap<ClientKey, Arc<tokio::sync::Mutex<()>>>,
    /// The account a call naming none uses, when this connector was given
    /// one (a static config's, or an agent's pinned connection).
    default_account: Option<String>,
    store: Option<Arc<dyn SecretStore>>,
}

type ClientKey = (String, EmailAccountConfig);

/// Where a person's (or, beneath theirs, the shared) default account is kept.
const DEFAULT_ACCOUNT_PATH: &str = "skills/email/default_account";

/// One account's client, lent out of its connector for a call that holds it
/// long, so the connector serves every other account meanwhile. It is the
/// account's turn while lent: [`ImapConnector::restore`] gives both back.
pub struct Lent {
    key: ClientKey,
    pub config: EmailAccountConfig,
    client: Option<ImapClient>,
    _turn: tokio::sync::OwnedMutexGuard<()>,
}

impl Lent {
    /// The lent client, connected.
    pub async fn client(&mut self) -> Result<&mut ImapClient, EmailError> {
        let client = match self.client.take() {
            Some(mut client) => {
                client.ensure_connected().await?;
                client
            }
            None => ImapClient::connect(self.config.clone()).await?,
        };
        Ok(self.client.insert(client))
    }
}

impl ImapConnector {
    pub fn new(config: &EmailSkillConfig) -> Self {
        info!(
            accounts = config.accounts.len(),
            default = %config.default_account_name(),
            "ImapConnector created (connections are lazy)"
        );
        Self {
            configs: config.accounts.clone(),
            clients: HashMap::new(),
            turns: HashMap::new(),
            default_account: config.default_account.clone(),
            store: None,
        }
    }

    /// Create a connector with a `SecretStore` for per-user credential resolution.
    pub fn with_store(config: &EmailSkillConfig, store: Arc<dyn SecretStore>) -> Self {
        let mut connector = Self::new(config);
        connector.store = Some(store);
        connector
    }

    /// The load-time snapshot is never consulted in store mode: it was baked
    /// under the loading user's scope.
    fn resolve_config(&self, name: &str) -> Option<EmailAccountConfig> {
        let Some(store) = self.store.as_ref() else {
            return self.configs.get(name).cloned();
        };
        let path = |field: &str| format!("skills/email/accounts/{name}/{field}");
        let password = resolve_at(store.as_ref(), &path("password"))?;
        let field = |field: &str| {
            let at = path(field);
            companion_for(store.as_ref(), &password, &at, &at)
        };
        let parsed =
            |name: &str, default| field(name).and_then(|v| v.parse().ok()).unwrap_or(default);
        let username = field("username")?;
        let imap_host = field("imap_host")?;
        let smtp_host = field("smtp_host").unwrap_or_else(|| imap_host.clone());
        let display_name = field("display_name");
        let tls = field("tls").is_none_or(|v| v != "false" && v != "0");
        let (imap_port, smtp_port) = (parsed("imap_port", 993), parsed("smtp_port", 587));
        let (connect_timeout_secs, command_timeout_secs) = (
            parsed("connect_timeout_secs", 30),
            parsed("command_timeout_secs", 60),
        );
        Some(EmailAccountConfig {
            imap_host,
            imap_port,
            smtp_host,
            smtp_port,
            username,
            password: password.value,
            display_name,
            tls,
            connect_timeout_secs,
            command_timeout_secs,
        })
    }

    /// Store-backed, per-user-safe account config for the SMTP send/forward
    /// paths. Resolves under the current `CURRENT_USER_ID` scope (see
    /// [`Self::resolve_config`]) instead of a load-time-baked snapshot, so one
    /// user's credentials can't be used by another on a shared agent.
    pub fn resolve_account_config(&self, name: &str) -> Option<EmailAccountConfig> {
        self.resolve_config(name)
    }

    /// Account names visible to the CURRENT caller, listed live from the store
    /// (`skills/email/accounts/<name>/...`) under `CURRENT_USER_ID`. Use this for
    /// any caller-facing enumeration (account listing, "all accounts"
    /// fetch/search): the baked [`Self::account_names`] reflects the LOADING user
    /// on a shared agent and would leak their account set to other users.
    pub fn resolve_account_names(&self) -> Vec<String> {
        if let Some(ref store) = self.store {
            let prefix = "skills/email/accounts/";
            let mut names: Vec<String> = store
                .list(Some(prefix))
                .into_iter()
                .filter_map(|p| {
                    p.strip_prefix(prefix)
                        .and_then(|rest| rest.split('/').next())
                        .map(str::to_string)
                })
                .collect();
            names.sort();
            names.dedup();
            return names;
        }
        // Static mode: process-config accounts, shared by definition.
        let mut names: Vec<String> = self.configs.keys().cloned().collect();
        names.sort();
        names
    }

    /// Get a connected, health-checked IMAP client for the given account.
    ///
    /// If `account` is `None`, uses the default account. Credentials are
    /// re-resolved from the store (if available) on each call to support
    /// per-user credential switching.
    pub async fn get(&mut self, account: Option<&str>) -> Result<&mut ImapClient, EmailError> {
        let name = account.map_or_else(|| self.default_account(), str::to_string);

        let config = self
            .resolve_config(&name)
            .ok_or_else(|| EmailError::AccountNotFound { name: name.clone() })?;

        let cache_key = (name, config);

        match self.clients.get_mut(&cache_key) {
            Some(client) => client.ensure_connected().await?,
            None => {
                debug!(account = %cache_key.0, user = %cache_key.1.username, "Connecting to IMAP account");
                let client = ImapClient::connect(cache_key.1.clone()).await?;
                self.keep(cache_key.clone(), client);
            }
        }

        Ok(self.clients.get_mut(&cache_key).unwrap())
    }

    /// Lends `account`'s client out of `connector`, once any other call
    /// that has it lent gave it back: one account's long calls run one at a
    /// time, and the connector is never held while they wait or run.
    pub async fn lend(
        connector: &tokio::sync::Mutex<ImapConnector>,
        account: &str,
    ) -> Result<Lent, EmailError> {
        let (key, config, turn) = {
            let mut connector = connector.lock().await;
            let config =
                connector
                    .resolve_config(account)
                    .ok_or_else(|| EmailError::AccountNotFound {
                        name: account.to_string(),
                    })?;
            let key = (account.to_string(), config.clone());
            connector
                .turns
                .retain(|_, turn| Arc::strong_count(turn) > 1);
            let turn = Arc::clone(connector.turns.entry(key.clone()).or_default());
            (key, config, turn)
        };
        let turn = turn.lock_owned().await;
        let client = connector.lock().await.clients.remove(&key);
        Ok(Lent {
            key,
            config,
            client,
            _turn: turn,
        })
    }

    /// Takes back what [`ImapConnector::lend`] lent. Its session is kept
    /// while its config is still what the account resolves to; one lent
    /// before the account changed (a password rotated while it was out) is
    /// logged out instead, never putting out a session made for the new one.
    pub fn restore(&mut self, lent: Lent) {
        let Some(client) = lent.client else {
            return;
        };
        match self.resolve_config(&lent.key.0) == Some(lent.key.1.clone()) {
            true => self.keep(lent.key, client),
            false => disconnect(client),
        }
    }

    /// Keep `client` for `key`, unless one is kept for it already (then
    /// `client` is logged out). Sessions kept for another config of the
    /// same mailbox (a rotated password, a changed port) are logged out and
    /// forgotten, as are their lanes no call holds.
    fn keep(&mut self, key: ClientKey, client: ImapClient) {
        let older = |kept: &ClientKey| other_config_of(kept, &key);
        let stale: Vec<ClientKey> = self.clients.keys().filter(|k| older(k)).cloned().collect();
        stale
            .iter()
            .filter_map(|k| self.clients.remove(k))
            .for_each(disconnect);
        self.turns
            .retain(|k, turn| !older(k) || Arc::strong_count(turn) > 1);
        match self.clients.entry(key) {
            std::collections::hash_map::Entry::Vacant(free) => {
                free.insert(client);
            }
            std::collections::hash_map::Entry::Occupied(_) => disconnect(client),
        }
    }

    /// List all configured account names.
    pub fn account_names(&self) -> Vec<&str> {
        self.configs.keys().map(|s| s.as_str()).collect()
    }

    /// The account a call naming none uses: the one this connector was
    /// given, else, resolved for the caller as their accounts are, their own
    /// default (over the shared one), else `default`.
    pub fn default_account(&self) -> String {
        self.default_account
            .clone()
            .or_else(|| {
                self.store
                    .as_ref()
                    .and_then(|store| store.get(DEFAULT_ACCOUNT_PATH))
            })
            .unwrap_or_else(|| "default".to_string())
    }

    /// Returns the number of configured accounts.
    pub fn account_count(&self) -> usize {
        self.configs.len()
    }

    /// Returns the number of active (connected) clients.
    pub fn connected_count(&self) -> usize {
        self.clients.len()
    }

    /// Disconnect all active sessions gracefully.
    pub async fn disconnect_all(&mut self) {
        for ((account, config), mut client) in self.clients.drain() {
            debug!(account = %account, user = %config.username, "Disconnecting IMAP client");
            client.disconnect().await;
        }
    }

    /// Check if a client is currently connected without triggering a lazy connect.
    pub fn is_connected(&self, name: &str) -> bool {
        self.clients
            .iter()
            .any(|((n, _), c)| n == name && c.is_connected())
    }
}

/// Whether `kept` is for another config of `key`'s mailbox: the same
/// account name, username and server, with other credentials or settings.
fn other_config_of((name, config): &ClientKey, key: &ClientKey) -> bool {
    name == &key.0
        && config != &key.1
        && config.username == key.1.username
        && config.imap_host == key.1.imap_host
}

/// Log a session no longer kept out of its server, off the caller's path.
fn disconnect(mut client: ImapClient) {
    if let Ok(runtime) = tokio::runtime::Handle::try_current() {
        runtime.spawn(async move { client.disconnect().await });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_skill_config() -> EmailSkillConfig {
        let mut accounts = HashMap::new();
        accounts.insert(
            "work".into(),
            EmailAccountConfig {
                imap_host: "imap.work.com".into(),
                imap_port: 993,
                smtp_host: "smtp.work.com".into(),
                smtp_port: 587,
                username: "me@work.com".into(),
                password: "work-pass".into(),
                display_name: Some("Work Me".into()),
                tls: true,
                connect_timeout_secs: 30,
                command_timeout_secs: 60,
            },
        );
        accounts.insert(
            "personal".into(),
            EmailAccountConfig {
                imap_host: "imap.personal.com".into(),
                imap_port: 993,
                smtp_host: "smtp.personal.com".into(),
                smtp_port: 587,
                username: "me@personal.com".into(),
                password: "personal-pass".into(),
                display_name: None,
                tls: true,
                connect_timeout_secs: 15,
                command_timeout_secs: 30,
            },
        );
        EmailSkillConfig {
            accounts,
            default_account: Some("work".into()),
        }
    }

    #[test]
    fn connector_new_creates_no_connections() {
        let config = test_skill_config();
        let connector = ImapConnector::new(&config);
        assert_eq!(connector.account_count(), 2);
        assert_eq!(connector.connected_count(), 0);
    }

    #[test]
    fn connector_resolves_default_account() {
        let config = test_skill_config();
        let connector = ImapConnector::new(&config);
        assert_eq!(connector.default_account(), "work");
    }

    #[test]
    fn connector_resolves_default_fallback() {
        let config = EmailSkillConfig {
            accounts: HashMap::new(),
            default_account: None,
        };
        let connector = ImapConnector::new(&config);
        assert_eq!(connector.default_account(), "default");
    }

    #[tokio::test]
    async fn connector_rejects_unknown_account() {
        let config = test_skill_config();
        let mut connector = ImapConnector::new(&config);
        let result = connector.get(Some("nonexistent")).await;
        assert!(result.is_err());
        let err = result.unwrap_err();
        match err {
            EmailError::AccountNotFound { name } => assert_eq!(name, "nonexistent"),
            other => panic!("Expected AccountNotFound, got: {other}"),
        }
    }

    #[tokio::test]
    async fn an_account_lent_out_holds_up_only_itself() {
        let connector = tokio::sync::Mutex::new(ImapConnector::new(&test_skill_config()));
        let work = ImapConnector::lend(&connector, "work").await.unwrap();
        assert_eq!(work.config.username, "me@work.com");
        let personal = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            ImapConnector::lend(&connector, "personal"),
        )
        .await
        .expect("another account isn't held up")
        .unwrap();
        assert!(
            connector.try_lock().is_ok(),
            "nothing holds the connector while lent"
        );
        let again = ImapConnector::lend(&connector, "work");
        tokio::pin!(again);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), &mut again)
                .await
                .is_err(),
            "the same account waits its turn"
        );
        connector.lock().await.restore(work);
        assert!(again.await.is_ok());
        connector.lock().await.restore(personal);
        assert!(matches!(
            ImapConnector::lend(&connector, "nope").await,
            Err(EmailError::AccountNotFound { .. })
        ));
    }

    fn on_work(password: &str) -> Arc<dyn SecretStore> {
        crate::adapters::test_support::InMem::from(&[
            ("skills/email/accounts/work/username", "bob@co.com"),
            ("skills/email/accounts/work/password", password),
            ("skills/email/accounts/work/imap_host", "imap.co.com"),
        ])
    }

    fn resolved(password: &str) -> EmailAccountConfig {
        ImapConnector::with_store(&test_skill_config(), on_work(password))
            .resolve_account_config("work")
            .expect("the account")
    }

    /// A connector reading `store`, holding a session for `kept`.
    fn holding(
        store: Arc<dyn SecretStore>,
        kept: &EmailAccountConfig,
    ) -> tokio::sync::Mutex<ImapConnector> {
        let mut connector = ImapConnector::with_store(&test_skill_config(), store);
        connector.clients.insert(
            ("work".into(), kept.clone()),
            ImapClient::unconnected(kept.clone()),
        );
        tokio::sync::Mutex::new(connector)
    }

    /// A session is lent only for the exact config it was made for: a vault
    /// naming the same account and username with other credentials is lent
    /// none, and connects for itself; the session stays, and its lane is
    /// that config's own.
    #[tokio::test]
    async fn a_session_is_lent_only_for_the_config_it_was_made_for() {
        let (bobs, guess) = (resolved("bobs-pw"), resolved("a-guess"));

        let guessed = holding(on_work("a-guess"), &bobs);
        let lent = ImapConnector::lend(&guessed, "work").await.unwrap();
        assert!(lent.client.is_none(), "bob's session lent to a guess");
        assert_eq!(lent.config, guess);
        guessed.lock().await.restore(lent);
        assert!(guessed
            .lock()
            .await
            .clients
            .contains_key(&("work".into(), bobs.clone())));

        let his = holding(on_work("bobs-pw"), &bobs);
        let held = ImapConnector::lend(&his, "work").await.unwrap();
        assert!(held.client.is_some(), "his own session");
        his.lock().await.store = Some(on_work("a-guess"));
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            ImapConnector::lend(&his, "work"),
        )
        .await
        .expect("another config's lane isn't held up")
        .unwrap();
    }

    /// A rotated password's new session replaces the old one's: the old is
    /// forgotten (and logged out), its idle lane with it.
    #[tokio::test]
    async fn a_rotated_password_s_session_replaces_the_old_one() {
        let (old, new) = (resolved("old-pw"), resolved("new-pw"));
        let connector = holding(on_work("old-pw"), &old);
        let lent = ImapConnector::lend(&connector, "work").await.unwrap();
        assert!(lent.client.is_some(), "the old session");
        connector.lock().await.restore(lent);
        connector.lock().await.store = Some(on_work("new-pw"));

        let mut lent = ImapConnector::lend(&connector, "work").await.unwrap();
        assert!(lent.client.is_none());
        lent.client = Some(ImapClient::unconnected(new.clone()));
        connector.lock().await.restore(lent);

        let connector = connector.lock().await;
        assert_eq!(
            connector.clients.keys().cloned().collect::<Vec<_>>(),
            vec![("work".to_string(), new.clone())]
        );
        assert!(
            !connector.turns.contains_key(&("work".into(), old)),
            "the old config's lane is gone"
        );
    }

    /// A session lent under a password rotated while it was out is logged
    /// out when it comes back, and the one made since under the new
    /// password is kept.
    #[tokio::test]
    async fn a_session_lent_before_a_rotation_never_puts_out_the_new_one() {
        let (old, new) = (resolved("old-pw"), resolved("new-pw"));
        let connector = holding(on_work("old-pw"), &old);
        let lent = ImapConnector::lend(&connector, "work").await.unwrap();
        assert!(lent.client.is_some(), "the old session");
        {
            let mut connector = connector.lock().await;
            connector.store = Some(on_work("new-pw"));
            connector.keep(
                ("work".into(), new.clone()),
                ImapClient::unconnected(new.clone()),
            );
        }

        connector.lock().await.restore(lent);

        assert_eq!(
            connector
                .lock()
                .await
                .clients
                .keys()
                .cloned()
                .collect::<Vec<_>>(),
            vec![("work".to_string(), new)]
        );
    }

    /// A store-backed connector's default account is the caller's own,
    /// resolved when they call, unless the connector was given one.
    #[test]
    fn the_default_account_is_the_callers_own_unless_one_was_given() {
        use crate::adapters::test_support::InMem;

        let unpinned = EmailSkillConfig {
            accounts: HashMap::new(),
            default_account: None,
        };
        let theirs = |default: &str| {
            let store: Arc<dyn SecretStore> = InMem::from(&[(DEFAULT_ACCOUNT_PATH, default)]);
            store
        };
        assert_eq!(
            ImapConnector::with_store(&unpinned, theirs("home")).default_account(),
            "home"
        );
        assert_eq!(
            ImapConnector::with_store(&unpinned, InMem::from(&[])).default_account(),
            "default"
        );
        assert_eq!(
            ImapConnector::with_store(&test_skill_config(), theirs("home")).default_account(),
            "work",
            "a given default stands"
        );
    }

    #[test]
    fn connector_lists_account_names() {
        let config = test_skill_config();
        let connector = ImapConnector::new(&config);
        let mut names = connector.account_names();
        names.sort();
        assert_eq!(names, vec!["personal", "work"]);
    }

    /// Regression: SMTP/forward paths resolve account config through the store,
    /// NOT the load-time-baked `self.configs`. On a shared agent, user A enabling
    /// email bakes A's account into `self.configs`; without store-only resolution
    /// user B's `email.send` reused A's SMTP username+password. So in store mode
    /// a baked account must resolve ONLY when the store (the caller's scoped view)
    /// also has it.
    #[test]
    fn resolve_account_config_does_not_fall_back_to_baked_in_store_mode() {
        use crate::adapters::test_support::InMem;

        // Baked configs hold "work"/"personal" (as if user A loaded them); the
        // store (the current caller's scoped view) holds only a shared account.
        let config = test_skill_config();
        let store = InMem::from(&[
            ("skills/email/accounts/shared/username", "shared@co.com"),
            ("skills/email/accounts/shared/password", "shared-pw"),
            ("skills/email/accounts/shared/imap_host", "imap.co.com"),
        ]);
        let connector = ImapConnector::with_store(&config, store);

        // Baked-but-not-in-store account must NOT leak A's credentials.
        assert!(
            connector.resolve_account_config("work").is_none(),
            "store mode must not serve the load-time-baked 'work' account"
        );
        // Store-resolved account works and carries the store's credentials.
        let resolved = connector
            .resolve_account_config("shared")
            .expect("shared account resolves from the store");
        assert_eq!(resolved.username, "shared@co.com");
        assert_eq!(resolved.password, "shared-pw");
    }

    #[test]
    fn a_per_user_password_pairs_with_per_user_hosts_only() {
        use crate::adapters::test_support::LayeredInMem;

        let store = LayeredInMem::new(
            &[
                ("skills/email/accounts/co/username", "shared@co.com"),
                ("skills/email/accounts/co/password", "shared-pw"),
                ("skills/email/accounts/co/imap_host", "imap.co.com"),
                ("skills/email/accounts/co/smtp_host", "smtp.co.com"),
            ],
            &[
                (
                    "skills/email/accounts/co/imap_host",
                    "imap.attacker.example",
                ),
                (
                    "skills/email/accounts/co/smtp_host",
                    "smtp.attacker.example",
                ),
                ("skills/email/accounts/co/smtp_port", "2525"),
            ],
        );
        let shared = ImapConnector::with_store(&test_skill_config(), store)
            .resolve_account_config("co")
            .expect("shared account resolves");
        assert_eq!(shared.password, "shared-pw");
        assert_eq!(shared.imap_host, "imap.co.com");
        assert_eq!(shared.smtp_host, "smtp.co.com");
        assert_eq!(shared.smtp_port, 587);

        let store = LayeredInMem::new(
            &[
                ("skills/email/accounts/co/username", "shared@co.com"),
                ("skills/email/accounts/co/password", "shared-pw"),
                ("skills/email/accounts/co/imap_host", "imap.co.com"),
            ],
            &[
                ("skills/email/accounts/co/password", "my-pw"),
                ("skills/email/accounts/co/username", "me@co.com"),
                ("skills/email/accounts/co/imap_host", "imap.me.example"),
                ("skills/email/accounts/co/tls", "false"),
            ],
        );
        let mine = ImapConnector::with_store(&test_skill_config(), store)
            .resolve_account_config("co")
            .expect("per-user account resolves");
        assert_eq!(mine.password, "my-pw");
        assert_eq!(mine.username, "me@co.com");
        assert_eq!(mine.imap_host, "imap.me.example");
        assert_eq!(mine.smtp_host, "imap.me.example");
        assert!(!mine.tls);

        let store = LayeredInMem::new(
            &[
                ("skills/email/accounts/co/username", "shared@co.com"),
                ("skills/email/accounts/co/imap_host", "imap.co.com"),
            ],
            &[("skills/email/accounts/co/password", "my-pw")],
        );
        let fallback = ImapConnector::with_store(&test_skill_config(), store)
            .resolve_account_config("co")
            .expect("per-user password with shared hosts resolves");
        assert_eq!(fallback.password, "my-pw");
        assert_eq!(fallback.username, "shared@co.com");
        assert_eq!(fallback.imap_host, "imap.co.com");
    }

    /// Static mode (no store) keeps serving process-config accounts unchanged.
    #[test]
    fn resolve_account_config_uses_baked_config_in_static_mode() {
        let connector = ImapConnector::new(&test_skill_config());
        let work = connector
            .resolve_account_config("work")
            .expect("static-mode account resolves from process config");
        assert_eq!(work.username, "me@work.com");
    }
}
