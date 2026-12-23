//! Which private hosts an MCP server may reach, and who may allow them. A
//! server reaches public addresses only, unless an administrator installed it
//! on a private one.

use std::sync::Arc;

use eyre::{eyre, Result};
use url::Url;
use workforce_agent::security::ssrf::{locate, Location, Reach};
use workforce_common::settings::{McpAuthConfig, McpServerConfig};
use workforce_mcp_store::InstalledVia;

/// Who is installing a server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Installer {
    ConfigFile,
    Api,
    Agent { for_admin: bool },
}

impl Installer {
    pub(super) fn via(self) -> InstalledVia {
        match self {
            Self::ConfigFile => InstalledVia::Toml,
            Self::Api => InstalledVia::Api,
            Self::Agent { .. } => InstalledVia::Agent,
        }
    }

    fn may_allow_private(self) -> bool {
        !matches!(self, Self::Agent { for_admin: false })
    }
}

/// The hosts among a server's configured addresses that aren't public.
#[derive(Default)]
struct Survey {
    private: Vec<String>,
    unresolved: Vec<String>,
}

/// The addresses the hub itself connects to. The authorization endpoint is
/// opened in the person's browser, so it isn't one.
fn addresses(config: &McpServerConfig, issuer: Option<&str>) -> Vec<Url> {
    let discovery = match &config.auth {
        McpAuthConfig::Oauth2 { discovery, .. } => discovery.as_ref(),
        McpAuthConfig::Pat { .. } => None,
    };
    [Some(config.endpoint.as_str()), issuer]
        .into_iter()
        .chain(discovery.map(|d| Some(d.token_endpoint.as_str())))
        .chain(discovery.map(|d| d.registration_endpoint.as_deref()))
        .flatten()
        .filter_map(|address| Url::parse(address).ok())
        .collect()
}

async fn survey(config: &McpServerConfig, issuer: Option<&str>) -> Survey {
    let mut found = Survey::default();
    for url in addresses(config, issuer) {
        let hosts = match locate(&url).await {
            Location::Public => continue,
            Location::Private => &mut found.private,
            Location::Unresolved => &mut found.unresolved,
        };
        let host = url.host_str().unwrap_or_default();
        if !hosts.iter().any(|h| h == host) {
            hosts.push(host.to_string());
        }
    }
    found
}

/// `config` with the private hosts it may reach settled. Refused when it needs
/// one and `installer` may not allow it. Left undecided when an administrator
/// names a host that can't be resolved now; the next start decides.
pub(super) async fn decide(
    server_id: &str,
    config: McpServerConfig,
    issuer: Option<&str>,
    installer: Installer,
) -> Result<McpServerConfig> {
    if config.private_hosts.is_some() && installer == Installer::ConfigFile {
        return Ok(config);
    }
    let found = survey(&config, issuer).await;
    let private_hosts = if installer.may_allow_private() {
        found.unresolved.is_empty().then_some(found.private)
    } else if found.private.is_empty() {
        Some(Vec::new())
    } else {
        return Err(eyre!(
            "`{server_id}` is on a private address ({}), and only a System Admin can add an \
             MCP server there. Ask an admin to install it.",
            found.private.join(", ")
        ));
    };
    Ok(McpServerConfig {
        private_hosts,
        ..config
    })
}

/// The private hosts a server installed before they were recorded may reach:
/// those its stored addresses are on. The hosts that can't be resolved now
/// when it can't be told.
pub(super) async fn of_installed(config: &McpServerConfig) -> Result<Vec<String>, Vec<String>> {
    let found = survey(config, None).await;
    if found.unresolved.is_empty() {
        Ok(found.private)
    } else {
        Err(found.unresolved)
    }
}

/// The client `config`'s requests go through; `unguarded` while the private
/// hosts it may reach are undecided.
pub(super) fn client(
    config: &McpServerConfig,
    unguarded: &Arc<reqwest::Client>,
) -> Result<Arc<reqwest::Client>> {
    match &config.private_hosts {
        None => Ok(Arc::clone(unguarded)),
        Some(hosts) => Reach::with_private_hosts(hosts.iter().cloned())
            .guard(reqwest::Client::builder())
            .build()
            .map(Arc::new)
            .map_err(|e| eyre!("building the HTTP client: {e}")),
    }
}

/// Refuse sign-in addresses a server handed back that are on a private host
/// `config` may not reach. An IP address in a URL is never resolved, so the
/// guarded client alone would connect to it.
pub(super) async fn require_reachable(
    config: &McpServerConfig,
    handed_back: &[&str],
) -> Result<()> {
    let Some(allowed) = &config.private_hosts else {
        return Ok(());
    };
    for address in handed_back {
        let Ok(url) = Url::parse(address) else {
            continue;
        };
        let host = url.host_str().unwrap_or_default();
        if !allowed.iter().any(|h| h == host) && locate(&url).await == Location::Private {
            return Err(eyre!(
                "it names a sign-in address on the private host `{host}`, which it may not \
                 reach. If that is expected, an admin can install it with `issuer` set to an \
                 address on that host"
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use workforce_common::settings::DiscoveredMetadata;

    const MEMBER: Installer = Installer::Agent { for_admin: false };
    const ADMINS: [Installer; 3] = [
        Installer::ConfigFile,
        Installer::Api,
        Installer::Agent { for_admin: true },
    ];

    fn config(endpoint: &str) -> McpServerConfig {
        serde_json::from_value(serde_json::json!({
            "endpoint": endpoint,
            "auth": {"kind": "pat", "vault_path": "skills/test/token"},
        }))
        .unwrap()
    }

    fn with_token_endpoint(endpoint: &str, token_endpoint: &str) -> McpServerConfig {
        McpServerConfig {
            auth: McpAuthConfig::Oauth2 {
                binding: workforce_common::settings::McpAuthBinding::User,
                provider: "acme".into(),
                scopes: Vec::new(),
                shared_pat_fallback: None,
                discovery: Some(DiscoveredMetadata {
                    authorization_endpoint: "http://10.0.0.7/auth".into(),
                    token_endpoint: token_endpoint.into(),
                    registration_endpoint: None,
                    scopes_supported: Vec::new(),
                }),
            },
            ..config(endpoint)
        }
    }

    async fn decided(
        config: McpServerConfig,
        issuer: Option<&str>,
        installer: Installer,
    ) -> Result<Option<Vec<String>>> {
        decide("acme", config, issuer, installer)
            .await
            .map(|c| c.private_hosts)
    }

    const PUBLIC: &str = "https://93.184.216.34/mcp";
    const UNRESOLVED: &str = "https://mcp.invalid/mcp";

    #[tokio::test]
    async fn a_server_on_a_public_address_reaches_public_ones_only_whoever_installs_it() {
        for installer in ADMINS.into_iter().chain([MEMBER]) {
            assert_eq!(
                decided(config(PUBLIC), None, installer).await.unwrap(),
                Some(Vec::new()),
                "{installer:?}"
            );
        }
    }

    #[tokio::test]
    async fn only_an_admin_may_install_a_server_on_a_private_address() {
        for (config, issuer, host) in [
            (config("http://10.0.0.5:8080/mcp"), None, "10.0.0.5"),
            (config("http://127.0.0.1/mcp"), None, "127.0.0.1"),
            (config("http://[::1]/mcp"), None, "[::1]"),
            (config("http://169.254.169.254/"), None, "169.254.169.254"),
            (config(PUBLIC), Some("http://10.0.0.6/realm"), "10.0.0.6"),
            (
                with_token_endpoint(PUBLIC, "http://10.0.0.8/token"),
                None,
                "10.0.0.8",
            ),
        ] {
            let refused = decided(config.clone(), issuer, MEMBER).await.unwrap_err();
            assert!(refused.to_string().contains(host), "{refused}");
            assert!(refused.to_string().contains("Ask an admin"), "{refused}");
            for installer in ADMINS {
                assert_eq!(
                    decided(config.clone(), issuer, installer).await.unwrap(),
                    Some(vec![host.to_string()]),
                    "{installer:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn a_host_that_cannot_be_resolved_is_undecided_for_an_admin_and_public_only_otherwise() {
        assert_eq!(
            decided(config(UNRESOLVED), None, MEMBER).await.unwrap(),
            Some(Vec::new())
        );
        for installer in ADMINS {
            assert_eq!(
                decided(config(UNRESOLVED), None, installer).await.unwrap(),
                None
            );
        }
        assert_eq!(
            of_installed(&config(UNRESOLVED)).await,
            Err(vec!["mcp.invalid".to_string()])
        );
    }

    #[tokio::test]
    async fn only_the_config_file_names_private_hosts_itself() {
        let named = McpServerConfig {
            private_hosts: Some(vec!["auth.example.com".into()]),
            ..config(PUBLIC)
        };
        assert_eq!(
            decided(named.clone(), None, Installer::ConfigFile)
                .await
                .unwrap(),
            named.private_hosts
        );
        assert_eq!(
            decided(named, None, MEMBER).await.unwrap(),
            Some(Vec::new())
        );
    }

    #[tokio::test]
    async fn a_sign_in_address_handed_back_must_be_public_or_an_allowed_host() {
        let config = McpServerConfig {
            private_hosts: Some(vec!["10.0.0.5".into()]),
            ..config("http://10.0.0.5/mcp")
        };
        assert!(
            require_reachable(&config, &["http://10.0.0.5/token", PUBLIC, UNRESOLVED])
                .await
                .is_ok()
        );
        let refused = require_reachable(&config, &[PUBLIC, "http://169.254.169.254/token"])
            .await
            .unwrap_err();
        assert!(refused.to_string().contains("169.254.169.254"), "{refused}");
    }
}
