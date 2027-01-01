//! Test calls: one cheap read per service that says whether a key works and
//! whose account it is. They run on the keys in hand, before anything is
//! saved, so a failed Test keeps nothing.

use std::collections::BTreeMap;
use std::time::Duration;

use serde_json::Value;
use workforce_skills::adapters::access::access_headers;

/// What a Test found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Found {
    /// The key works; whose account it is.
    Works { account: String },
    /// The service refused the key, in its own words.
    Refused(String),
    /// The service couldn't be reached or answered with an error.
    Failed(String),
}

/// Where each service is reached: the real ones, or a test's.
#[derive(Clone)]
pub struct Services {
    pub http: reqwest::Client,
    pub github_api: String,
    pub github_web: String,
    pub linear_api: String,
    /// Slack's Web API, whose `oauth.v2.access` and `auth.test` its sign-in
    /// uses.
    pub slack_api: String,
    pub slack_auth: String,
    /// Desk's page that passes a Slack sign-in on to this hub's loopback.
    pub slack_forward: String,
    /// `None`: `https://api.{site}`.
    pub datadog_api: Option<String>,
    pub cloudflare_api: String,
    pub bank_api: String,
    /// How the media providers are reached.
    pub media: Result<workforce_skills::adapters::media::account::Net, String>,
    /// BankSync's per-person limit, which a check spends: the process's one
    /// outside tests.
    pub bank_limiter: std::sync::Arc<workforce_skills::adapters::bank::banksync::Limiter>,
    pub google_auth: String,
    pub google_token: String,
    pub google_userinfo: String,
    /// FreeAgent's API, whose `approve_app` and `token_endpoint` its
    /// sign-in uses too.
    pub freeagent_api: String,
    /// The shortest wait between two polls of a device sign-in.
    pub poll_floor: Duration,
    /// The GitHub CLI's sign-in on this computer, a GitHub setup offers.
    pub gh: super::gh::GhCli,
}

impl Services {
    pub fn live() -> Self {
        Self {
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(20))
                .user_agent("workforce-desk")
                // A redirect would carry the key's header to another host:
                // a Test follows none, and an answer that redirects fails.
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap_or_default(),
            github_api: "https://api.github.com".into(),
            github_web: "https://github.com".into(),
            linear_api: "https://api.linear.app".into(),
            slack_api: "https://slack.com/api".into(),
            slack_auth: "https://slack.com/oauth/v2/authorize".into(),
            slack_forward: super::app::SLACK_FORWARD.into(),
            datadog_api: None,
            cloudflare_api: workforce_skills::adapters::cloudflare::client::API.into(),
            bank_api: workforce_skills::adapters::bank::banksync::API.into(),
            media: workforce_skills::adapters::media::account::Net::live()
                .map_err(|e| e.to_string()),
            bank_limiter: workforce_skills::adapters::bank::banksync::Limiter::shared(),
            google_auth: workforce_skills::adapters::google::oauth::AUTH_URL.into(),
            google_token: workforce_skills::adapters::google::oauth::TOKEN_URL.into(),
            google_userinfo: workforce_skills::adapters::google::oauth::USERINFO_URL.into(),
            freeagent_api: "https://api.freeagent.com/v2".into(),
            poll_floor: Duration::from_secs(5),
            gh: super::gh::GhCli::live(),
        }
    }
}

type Fields = BTreeMap<String, String>;

fn field<'a>(fields: &'a Fields, name: &str) -> &'a str {
    fields.get(name).map(String::as_str).unwrap_or_default()
}

fn opt<'a>(fields: &'a Fields, name: &str) -> Option<&'a str> {
    fields.get(name).map(|v| v.trim()).filter(|v| !v.is_empty())
}

/// `site` as an address: `acme.atlassian.net` is `https://acme.atlassian.net`;
/// one given with its scheme keeps it.
pub fn address(site: &str) -> String {
    let site = site.trim().trim_end_matches('/');
    match site.starts_with("https://") || site.starts_with("http://") {
        true => site.to_string(),
        false => format!("https://{site}"),
    }
}

/// Whether `url` is on this computer: `127.0.0.1`, `::1` or `localhost`.
pub fn is_loopback_url(url: &str) -> bool {
    url::Url::parse(url).ok().is_some_and(|u| match u.host() {
        Some(url::Host::Domain(d)) => d.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    })
}

/// [`address`], refusing plain http anywhere but this computer: a key is
/// never sent unencrypted across a network.
fn secure_address(name: &str, site: &str) -> Result<String, Found> {
    let address = address(site);
    if address.starts_with("http://") && !is_loopback_url(&address) {
        return Err(Found::Refused(format!(
            "{name}'s address must start with https://"
        )));
    }
    Ok(address)
}

/// What a service's answer said, in its own words, short.
fn said(body: &str) -> String {
    let words = serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| {
            ["message", "error_description", "error", "errors"]
                .iter()
                .find_map(|k| match v.get(k)? {
                    Value::String(s) => Some(s.clone()),
                    Value::Array(a) => a
                        .first()
                        .and_then(|e| e.get("message").or(Some(e)))
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    _ => None,
                })
        })
        .unwrap_or_else(|| body.trim().to_string());
    words.chars().take(200).collect()
}

async fn answer(
    name: &str,
    request: reqwest::RequestBuilder,
) -> Result<(reqwest::StatusCode, String), Found> {
    let response = request
        .send()
        .await
        .map_err(|e| Found::Failed(format!("{name} couldn't be reached: {}", reach(&e))))?;
    let status = response.status();
    if status.is_redirection() {
        return Err(Found::Failed(format!(
            "{name} answered with a redirect to another address; check the address"
        )));
    }
    let body = response.text().await.unwrap_or_default();
    Ok((status, body))
}

/// Why a request didn't reach a service, without its address's query.
fn reach(e: &reqwest::Error) -> &'static str {
    match () {
        _ if e.is_timeout() => "it took too long to answer",
        _ if e.is_connect() => "the connection was refused or the address is wrong",
        _ if e.is_builder() => "that address isn't one Desk can use",
        _ => "the request failed",
    }
}

fn refused_or_failed(name: &str, status: reqwest::StatusCode, body: &str, key: &str) -> Found {
    match status.as_u16() {
        401 | 403 => Found::Refused(format!("{name} says this {key} is invalid")),
        _ => Found::Failed(format!(
            "{name} answered {}: {}",
            status.as_u16(),
            said(body)
        )),
    }
}

fn cloudflare_account(
    account_id: Option<&str>,
    accounts: Option<workforce_skills::adapters::cloudflare::client::Page>,
) -> String {
    let named = |a: &Value| {
        a["name"]
            .as_str()
            .filter(|n| !n.is_empty())
            .map(str::to_string)
    };
    accounts
        .and_then(|page| match (account_id, page.result.as_slice()) {
            (Some(id), all) => all
                .iter()
                .find(|a| a["id"].as_str() == Some(id))
                .and_then(named),
            (None, [one]) => named(one),
            (None, []) => None,
            (None, _) => Some(format!("{} Cloudflare accounts", page.total_count)),
        })
        .unwrap_or_else(|| "Cloudflare".to_string())
}

/// What a bank whose approval BankSync says lapsed is told: renewed there,
/// then tried again, first connect or Reconnect alike.
fn lapsed(bank: &str) -> String {
    format!("BankSync says {bank}'s approval has lapsed: the person reconnects it in BankSync, approving it again at the bank, then tries again here")
}

fn account(value: &Value, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|k| {
        k.split('.')
            .try_fold(value, |v, part| v.get(part))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    })
}

impl Services {
    /// Tests `fields` against `connector`'s service.
    pub async fn check(&self, connector: &str, person: &str, fields: &Fields) -> Found {
        match self.check_inner(connector, person, fields).await {
            Ok(found) | Err(found) => found,
        }
    }

    async fn check_inner(&self, connector: &str, person: &str, f: &Fields) -> Result<Found, Found> {
        let http = &self.http;
        Ok(match connector {
            "github" => self.github_user(field(f, "token")).await?,
            "linear" => {
                let (status, body) = answer(
                    "Linear",
                    http.post(format!("{}/graphql", self.linear_api))
                        .header("Authorization", field(f, "api_key"))
                        .json(&serde_json::json!({ "query": "{ viewer { email name } }" })),
                )
                .await?;
                let v: Value = serde_json::from_str(&body).unwrap_or_default();
                match account(&v, &["data.viewer.email", "data.viewer.name"]) {
                    Some(account) if status.is_success() => Found::Works { account },
                    _ if status.is_success() || status.as_u16() == 400 => {
                        Found::Refused("Linear says this key is invalid".into())
                    }
                    _ => refused_or_failed("Linear", status, &body, "key"),
                }
            }
            "jira" => {
                let (status, body) = answer(
                    "Jira",
                    http.get(format!(
                        "{}/rest/api/3/myself",
                        secure_address("Jira", field(f, "site"))?
                    ))
                    .basic_auth(field(f, "email"), Some(field(f, "api_token"))),
                )
                .await?;
                match status.is_success() {
                    true => Found::Works {
                        account: account(
                            &serde_json::from_str(&body).unwrap_or_default(),
                            &["emailAddress", "displayName"],
                        )
                        .unwrap_or_else(|| field(f, "email").to_string()),
                    },
                    false => refused_or_failed("Jira", status, &body, "token"),
                }
            }
            "datadog" => {
                let site = match field(f, "site").trim() {
                    "" => "us1",
                    site => site,
                };
                let api = match &self.datadog_api {
                    Some(api) => api.clone(),
                    None => workforce_skills::adapters::datadog::client::site_to_base_url(site)
                        .map_err(Found::Refused)?,
                };
                let (status, body) = answer(
                    "Datadog",
                    http.get(format!("{api}/api/v1/validate"))
                        .header("DD-API-KEY", field(f, "api_key"))
                        .header("DD-APPLICATION-KEY", field(f, "app_key")),
                )
                .await?;
                match status.is_success() {
                    true => Found::Works {
                        account: site.to_string(),
                    },
                    false => refused_or_failed("Datadog", status, &body, "key"),
                }
            }
            "metabase" => {
                let (status, body) = answer(
                    "Metabase",
                    http.get(format!(
                        "{}/api/user/current",
                        secure_address("Metabase", field(f, "site_url"))?
                    ))
                    .header("x-api-key", field(f, "api_key"))
                    .headers(
                        access_headers(
                            f.get("access_client_id").map(String::as_str),
                            f.get("access_client_secret").map(String::as_str),
                        )
                        .map_err(|e| Found::Refused(e.to_string()))?,
                    ),
                )
                .await?;
                match status.is_success() {
                    true => Found::Works {
                        account: account(
                            &serde_json::from_str(&body).unwrap_or_default(),
                            &["email", "common_name"],
                        )
                        .unwrap_or_else(|| address(field(f, "site_url"))),
                    },
                    false => refused_or_failed("Metabase", status, &body, "key"),
                }
            }
            "email" => check_mailbox(f).await,
            "cloudflare" => self.cloudflare(f).await,
            "grafana" => self.grafana(f).await?,
            "bank" => self.bank(person, f).await,
            other => match workforce_skills::adapters::media_connector(other) {
                Some(media) => self.media(media.service, f).await,
                None => Found::Failed(format!("{other} can't be tested")),
            },
        })
    }

    /// A media provider's key, with the call it offers that costs nothing.
    async fn media(
        &self,
        service: &'static workforce_skills::adapters::media::account::Service,
        f: &Fields,
    ) -> Found {
        use workforce_skills::adapters::media::account::{Access, Trouble};
        let access = match &self.media {
            Ok(net) => Access::given(service, field(f, "api_key"), opt(f, "region"), net.clone()),
            Err(e) => return Found::Failed(e.clone()),
        };
        let access = match access {
            Ok(access) => access,
            Err(e) => return Found::Refused(e.to_string()),
        };
        match (service.check)(&access).await {
            Ok(account) => Found::Works { account },
            Err(Trouble::Refused {
                status: 401 | 403,
                message,
                ..
            }) => Found::Refused(message),
            // With the reason beneath it, as for a rate limit.
            Err(e) => Found::Failed(format!("{:#}", eyre::Report::new(e))),
        }
    }

    async fn cloudflare(&self, f: &Fields) -> Found {
        use workforce_skills::adapters::cloudflare::client::{
            CloudflareError, Session, MAX_PER_PAGE,
        };
        let checked = async {
            let session = Session::new(
                self.http.clone(),
                &self.cloudflare_api,
                field(f, "api_token"),
                opt(f, "account_id"),
            )?;
            session.verify().await?;
            let accounts = session
                .list("/accounts", &[("per_page", MAX_PER_PAGE.to_string())])
                .await;
            Ok::<_, CloudflareError>(cloudflare_account(session.account_id(), accounts.ok()))
        };
        match checked.await {
            Ok(account) => Found::Works { account },
            Err(CloudflareError::Refused(m)) => Found::Refused(format!("Cloudflare says {m}")),
            Err(CloudflareError::Invalid(m)) => Found::Refused(m),
            Err(e) => Found::Failed(e.to_string()),
        }
    }

    /// The organisation a Grafana token belongs to, and how many datasources
    /// it can query.
    async fn grafana(&self, f: &Fields) -> Result<Found, Found> {
        use workforce_skills::adapters::access::access_pair;
        use workforce_skills::adapters::grafana::client::{GrafanaError, Session};
        let site = secure_address("Grafana", field(f, "site_url"))?;
        let checked = async {
            let access = access_pair(opt(f, "access_client_id"), opt(f, "access_client_secret"))
                .map_err(|e| GrafanaError::Invalid(e.to_string()))?;
            let session = Session::new(self.http.clone(), &site, field(f, "api_token"), access)?;
            let org = session.get("/api/org", &[], "orgs:read").await?;
            let count = session.datasources().await?.all.len();
            let name = org["name"]
                .as_str()
                .filter(|n| !n.is_empty())
                .unwrap_or("Grafana");
            Ok::<_, GrafanaError>(match count {
                1 => format!("{name}, 1 datasource"),
                n => format!("{name}, {n} datasources"),
            })
        };
        Ok(match checked.await {
            Ok(account) => Found::Works { account },
            Err(GrafanaError::Refused(m)) => Found::Refused(format!("Grafana says {m}")),
            Err(GrafanaError::Invalid(m)) => Found::Refused(m),
            Err(e) => Found::Failed(e.to_string()),
        })
    }

    /// Whether a BankSync key only reads, and the bank it names is connected
    /// with its approval standing: the bank's name. It spends `person`'s limit
    /// at BankSync, never another's.
    async fn bank(&self, person: &str, f: &Fields) -> Found {
        use workforce_skills::adapters::bank::model::BankError;
        match workforce_skills::adapters::bank::banksync::check(
            field(f, "api_key"),
            field(f, "bank"),
            &self.bank_api,
            person,
            std::sync::Arc::clone(&self.bank_limiter),
        )
        .await
        {
            Ok(c) if c.connected => Found::Works { account: c.bank },
            Ok(c) => Found::Refused(lapsed(&c.bank)),
            Err(BankError::NeedsReconnect) => Found::Refused(lapsed(field(f, "bank"))),
            Err(
                e @ (BankError::Revoked
                | BankError::ScopeMissing
                | BankError::NotReadOnly
                | BankError::Invalid(_)
                | BankError::NotConfigured(_)),
            ) => Found::Refused(e.to_string()),
            Err(e) => Found::Failed(e.to_string()),
        }
    }

    /// GitHub's `GET /user` with `token`.
    pub async fn github_user(&self, token: &str) -> Result<Found, Found> {
        let (status, body) = answer(
            "GitHub",
            self.http
                .get(format!("{}/user", self.github_api))
                .bearer_auth(token)
                .header("Accept", "application/vnd.github+json"),
        )
        .await?;
        Ok(match status.is_success() {
            true => Found::Works {
                account: account(&serde_json::from_str(&body).unwrap_or_default(), &["login"])
                    .unwrap_or_else(|| "GitHub".into()),
            },
            false => refused_or_failed("GitHub", status, &body, "token"),
        })
    }
}

/// Signs in to the mailbox over IMAP and leaves.
async fn check_mailbox(f: &Fields) -> Found {
    use workforce_skills::adapters::email::client::ImapClient;
    use workforce_skills::adapters::email::error::EmailError;
    let imap = field(f, "imap_host").trim();
    let config = serde_json::json!({
        "imap_host": imap,
        "smtp_host": match field(f, "smtp_host").trim() { "" => imap, smtp => smtp },
        "username": field(f, "username").trim(),
        "password": field(f, "password"),
        "connect_timeout_secs": 15,
        "command_timeout_secs": 20,
    });
    let config = match serde_json::from_value(config) {
        Ok(config) => config,
        Err(_) => return Found::Failed("Those mail settings aren't complete".into()),
    };
    match ImapClient::connect(config).await {
        Ok(_) => Found::Works {
            account: field(f, "username").trim().to_string(),
        },
        Err(EmailError::AuthFailed { .. }) => {
            Found::Refused("The mail server says this address or password is wrong".into())
        }
        Err(EmailError::ConnectionRefused { host, .. }) => {
            Found::Failed(format!("{host} couldn't be reached"))
        }
        Err(EmailError::Timeout { .. }) => Found::Failed(format!("{imap} took too long to answer")),
        Err(EmailError::TlsHandshake { host, .. }) => {
            Found::Failed(format!("{host} didn't accept a secure connection"))
        }
        Err(_) => Found::Failed(format!("{imap} couldn't be signed in to")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_site_is_an_address() {
        assert_eq!(address("acme.atlassian.net"), "https://acme.atlassian.net");
        assert_eq!(
            address(" https://acme.atlassian.net/ "),
            "https://acme.atlassian.net"
        );
        assert_eq!(address("http://127.0.0.1:9"), "http://127.0.0.1:9");
    }

    #[test]
    fn only_this_computer_is_loopback_and_plain_http_goes_nowhere_else() {
        assert!(is_loopback_url(
            "http://127.0.0.1:50111/api/auth/google/callback"
        ));
        assert!(is_loopback_url("http://localhost:8080/cb"));
        assert!(is_loopback_url("http://[::1]:8080/cb"));
        assert!(!is_loopback_url(
            "https://hub.acme.example/api/auth/google/callback"
        ));
        assert!(!is_loopback_url("http://127.0.0.1.acme.example/cb"));
        assert!(secure_address("Jira", "acme.atlassian.net").is_ok());
        assert!(secure_address("Jira", "http://127.0.0.1:9").is_ok());
        assert!(matches!(
            secure_address("Jira", "http://jira.acme.example"),
            Err(Found::Refused(_))
        ));
    }

    #[test]
    fn a_services_words_are_short_and_its_own() {
        assert_eq!(said(r#"{"message":"Bad credentials"}"#), "Bad credentials");
        assert_eq!(
            said(r#"{"errors":[{"message":"Authentication required"}]}"#),
            "Authentication required"
        );
        assert_eq!(said(&"x".repeat(500)).len(), 200);
    }
}
