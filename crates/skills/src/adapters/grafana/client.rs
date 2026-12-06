use std::sync::Arc;
use std::time::{Duration, Instant};

use reqwest::header::{HeaderMap, HeaderValue, ACCEPT, AUTHORIZATION, CONTENT_TYPE};
use reqwest::{Method, RequestBuilder, Url};
use serde_json::Value;
use sha2::{Digest, Sha256};
use workforce_common::secret::Secret;
use workforce_common::settings::SecretStore;

use crate::adapters::access::{access_pair, vault_pair, AccessPair, AccessToken};
use crate::adapters::auth::{field_paths, host_for, resolve_credential};
use crate::adapters::pacer::Pacer;
use crate::adapters::utils::retry_after_secs;
use GrafanaError::{Failed, Invalid, NotFound, RateLimited, Refused, TooLarge};

pub const TIMEOUT: Duration = Duration::from_secs(60);
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
pub const MAX_BODY_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_URL_BYTES: usize = 8 * 1024;
pub const MAX_QUERY_CHARS: usize = 6 * 1024;
const MAX_MESSAGE_CHARS: usize = 1000;
const DATASOURCES_TTL: Duration = Duration::from_secs(300);
const QUERIES_PER_WINDOW: usize = 10;
const QUERY_WINDOW: Duration = Duration::from_secs(10);
const ACCESS_MARKS: [&str; 2] = ["cloudflareaccess.com", "/cdn-cgi/access/"];
const MARK_SCAN_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GrafanaError {
    Invalid(String),
    Refused(String),
    NotFound(String),
    RateLimited {
        message: String,
        retry_after: Option<u64>,
    },
    TooLarge(String),
    Failed(String),
}

impl std::fmt::Display for GrafanaError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(m)
            | Self::Refused(m)
            | Self::NotFound(m)
            | Self::TooLarge(m)
            | Self::Failed(m) => f.write_str(m),
            Self::RateLimited { message, .. } => f.write_str(message),
        }
    }
}

impl std::error::Error for GrafanaError {}

/// One Grafana instance's settings, as a static config holds them.
#[derive(Debug, Clone)]
pub struct GrafanaInstanceConfig {
    pub api_token: Secret<String>,
    pub site_url: String,
    pub access_client_id: Option<String>,
    pub access_client_secret: Option<Secret<String>>,
}

/// The kinds of datasource the skill queries, by Grafana's plugin type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Loki,
    Prometheus,
    Tempo,
}

impl Kind {
    pub fn plugin(self) -> &'static str {
        match self {
            Kind::Loki => "loki",
            Kind::Prometheus => "prometheus",
            Kind::Tempo => "tempo",
        }
    }

    fn display(self) -> &'static str {
        match self {
            Kind::Loki => "Loki",
            Kind::Prometheus => "Prometheus",
            Kind::Tempo => "Tempo",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Datasource {
    pub name: String,
    pub uid: String,
    pub kind: String,
    pub is_default: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Datasources {
    pub version: Option<String>,
    pub all: Vec<Datasource>,
}

impl Datasources {
    /// The datasources in Grafana's frontend settings: every one the caller
    /// can query, without the built-in pseudo datasources (no positive id).
    pub fn from_settings(settings: &Value) -> Self {
        let default = settings["defaultDatasource"].as_str();
        let mut all: Vec<Datasource> = settings["datasources"]
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(_, ds)| ds["id"].as_i64().is_some_and(|id| id > 0))
            .filter_map(|(key, ds)| {
                let name = ds["name"].as_str().filter(|n| !n.is_empty()).unwrap_or(key);
                Some(Datasource {
                    name: name.to_string(),
                    uid: ds["uid"].as_str().filter(|u| !u.is_empty())?.to_string(),
                    kind: ds["type"].as_str().unwrap_or_default().to_string(),
                    is_default: ds["isDefault"].as_bool().unwrap_or(false) || default == Some(name),
                })
            })
            .collect();
        all.sort_by(|a, b| a.name.cmp(&b.name));
        Self {
            version: settings["buildInfo"]["version"]
                .as_str()
                .map(str::to_string),
            all,
        }
    }

    /// The datasource of `kind` a call means: the one named or with that
    /// uid, else the only one of the kind, else the default of the kind.
    pub fn pick(&self, wanted: Option<&str>, kind: Kind) -> Result<&Datasource, GrafanaError> {
        let of_kind: Vec<&Datasource> = self
            .all
            .iter()
            .filter(|ds| ds.kind == kind.plugin())
            .collect();
        let names = || {
            of_kind
                .iter()
                .map(|ds| format!("{} ({})", ds.name, ds.uid))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let found = match wanted.map(str::trim).filter(|w| !w.is_empty()) {
            Some(wanted) => self
                .all
                .iter()
                .find(|ds| ds.uid == wanted)
                .or_else(|| {
                    self.all
                        .iter()
                        .find(|ds| ds.name.eq_ignore_ascii_case(wanted))
                })
                .ok_or_else(|| {
                    NotFound(match of_kind.is_empty() {
                        true => format!("No datasource {wanted} that this token can query"),
                        false => format!(
                            "No datasource {wanted} that this token can query. {} datasources: {}",
                            kind.display(),
                            names()
                        ),
                    })
                })?,
            None => match of_kind.as_slice() {
                [] => {
                    return Err(NotFound(format!(
                        "No {} datasource this token can query",
                        kind.display()
                    )))
                }
                [only] => only,
                several => several
                    .iter()
                    .find(|ds| ds.is_default)
                    .copied()
                    .ok_or_else(|| {
                        Invalid(format!(
                            "Several {} datasources: pass `datasource` as one of {}",
                            kind.display(),
                            names()
                        ))
                    })?,
            },
        };
        match found.kind == kind.plugin() {
            true => Ok(found),
            false => Err(Invalid(format!(
                "{} is a {} datasource, not {}",
                found.name,
                found.kind,
                kind.display()
            ))),
        }
    }
}

struct Cached {
    key: String,
    at: Instant,
    datasources: Arc<Datasources>,
}

type DatasourceCache = Arc<parking_lot::Mutex<Option<Cached>>>;

enum Credentials {
    Vault {
        store: Arc<dyn SecretStore>,
        name: String,
    },
    Fixed(GrafanaInstanceConfig),
}

/// One Grafana instance: its credentials, read per call from the vault or
/// held from a static config, and what calls to it share.
pub struct Connection {
    http: reqwest::Client,
    credentials: Credentials,
    pacer: Arc<Pacer>,
    cache: DatasourceCache,
}

/// The HTTP client every Grafana call goes through: explicit timeouts, and
/// no redirect followed, since reqwest keeps the token and the Cloudflare
/// Access headers on a same-origin hop, which could leave Grafana's `/api/`
/// for another app on its site. Grafana's API answers without one, so a
/// redirect is what's in front of it, named by [`Front`].
pub fn http() -> eyre::Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(TIMEOUT)
        .user_agent("workforce")
        .build()?)
}

impl Connection {
    pub fn vault(store: Arc<dyn SecretStore>, name: &str) -> eyre::Result<Self> {
        Self::new(Credentials::Vault {
            store,
            name: name.to_string(),
        })
    }

    pub fn fixed(config: GrafanaInstanceConfig) -> eyre::Result<Self> {
        Self::new(Credentials::Fixed(config))
    }

    fn new(credentials: Credentials) -> eyre::Result<Self> {
        Ok(Self {
            http: http()?,
            credentials,
            pacer: Arc::new(Pacer::new(QUERIES_PER_WINDOW, QUERY_WINDOW)),
            cache: Arc::default(),
        })
    }

    pub fn session(&self) -> Result<Session, GrafanaError> {
        let (token, site, access) = match &self.credentials {
            Credentials::Vault { store, name } => vault_settings(store.as_ref(), name)?,
            Credentials::Fixed(config) => (
                config.api_token.expose_secret().clone(),
                site_address(&config.site_url)?,
                access_pair(
                    config.access_client_id.as_deref(),
                    config
                        .access_client_secret
                        .as_ref()
                        .map(|s| s.expose_secret().as_str()),
                )
                .map_err(|e| Invalid(e.to_string()))?,
            ),
        };
        Session::new(self.http.clone(), &site, &token, access)
            .map(|session| session.sharing(Arc::clone(&self.pacer), Arc::clone(&self.cache)))
    }
}

fn vault_settings(
    store: &dyn SecretStore,
    name: &str,
) -> Result<(String, String, AccessPair), GrafanaError> {
    let paths = |field: &str| field_paths("grafana", "instances", name, field);
    let (token_at, token_flat) = paths("api_token");
    let token = resolve_credential(store, &token_at, &token_flat).ok_or_else(|| {
        Invalid(format!(
            "No Grafana token for instance `{name}`: set {token_at}"
        ))
    })?;
    let (site_at, site_flat) = paths("site_url");
    let site = host_for(store, &token, &site_at, &site_flat)
        .ok_or_else(|| {
            Invalid(format!(
                "No Grafana site for instance `{name}`: set {site_at} (e.g. https://grafana.example.com)"
            ))
        })
        .and_then(|raw| site_address(&raw))?;
    let access = vault_pair(store, paths, &site, None, |raw| {
        site_address(raw).unwrap_or_default()
    })
    .map_err(|e| Invalid(e.to_string()))?;
    Ok((token.value, site, access))
}

/// Grafana's address as `scheme://host[:port][/path]`, with no trailing
/// slash, query or fragment.
pub fn site_address(raw: &str) -> Result<String, GrafanaError> {
    let refuse = || {
        Invalid(format!(
            "site_url must be Grafana's http(s) address, like https://grafana.example.com (got {})",
            raw.trim()
        ))
    };
    let url = Url::parse(raw.trim()).map_err(|_| refuse())?;
    let plain = matches!(url.scheme(), "http" | "https")
        && url.host_str().is_some()
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none();
    match plain {
        true => Ok(format!(
            "{}{}",
            url.origin().ascii_serialization(),
            url.path().trim_end_matches('/')
        )),
        false => Err(refuse()),
    }
}

/// One call's view of an instance: where to send, with which headers.
#[derive(Clone)]
pub struct Session {
    http: reqwest::Client,
    site: String,
    api_root: String,
    headers: HeaderMap,
    pacer: Arc<Pacer>,
    cache: DatasourceCache,
    cache_key: String,
}

/// What Grafana answered with, once it answered with success.
#[derive(Debug, Clone, PartialEq)]
pub enum Body {
    Json(Value),
    Text(String),
    Empty,
}

impl Session {
    pub fn new(
        http: reqwest::Client,
        site_url: &str,
        token: &str,
        access: AccessPair,
    ) -> Result<Self, GrafanaError> {
        let site = site_address(site_url)?;
        let token = token.trim();
        if token.is_empty() {
            return Err(Invalid("The Grafana token is empty".into()));
        }
        let mut auth = HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|_| Invalid("The Grafana token isn't a valid header value".into()))?;
        auth.set_sensitive(true);
        let headers = [
            (AUTHORIZATION, auth),
            (ACCEPT, HeaderValue::from_static("application/json")),
        ]
        .into_iter()
        .chain(
            usable_access(access)?
                .into_iter()
                .flat_map(AccessToken::headers),
        )
        .collect();
        let api_root = Url::parse(&site)
            .map(|url| format!("{}/api/", url.path().trim_end_matches('/')))
            .map_err(|_| Invalid(format!("{site} isn't an address")))?;
        Ok(Self {
            http,
            cache_key: format!("{site}\n{}", hex(&Sha256::digest(token.as_bytes()))),
            site,
            api_root,
            headers,
            pacer: Arc::new(Pacer::new(QUERIES_PER_WINDOW, QUERY_WINDOW)),
            cache: Arc::default(),
        })
    }

    fn sharing(self, pacer: Arc<Pacer>, cache: DatasourceCache) -> Self {
        Self {
            pacer,
            cache,
            ..self
        }
    }

    pub fn site(&self) -> &str {
        &self.site
    }

    /// A JSON answer from Grafana's own API at `path` (`/api/...`); `need`
    /// is the permission a refusal names.
    pub async fn get(
        &self,
        path: &str,
        query: &[(&str, String)],
        need: &str,
    ) -> Result<Value, GrafanaError> {
        let request = self.http.get(self.target(path, query)?);
        self.send(request, need).await.and_then(json)
    }

    /// A JSON answer from a datasource through Grafana's proxy, paced.
    pub async fn proxy(
        &self,
        uid: &str,
        path: &str,
        query: &[(&str, String)],
    ) -> Result<Value, GrafanaError> {
        let path = format!("/api/datasources/proxy/uid/{}/{path}", checked_uid(uid)?);
        let request = self.http.get(self.target(&path, query)?);
        self.pacer.admit().await;
        self.send(request, "datasources:query on this datasource")
            .await
            .and_then(json)
    }

    /// Any call to Grafana's API, for the escape hatch.
    pub async fn call(
        &self,
        method: Method,
        path: &str,
        query: &[(String, String)],
        body: Option<&Value>,
    ) -> Result<Body, GrafanaError> {
        let request = self.http.request(method, self.target(path, query)?);
        let request = match body {
            Some(body) => request.json(body),
            None => request,
        };
        self.send(request, "the permission this call needs").await
    }

    /// The datasources this token can query, from frontend settings, kept
    /// for a few minutes per site and token.
    pub async fn datasources(&self) -> Result<Arc<Datasources>, GrafanaError> {
        let fresh = |c: &Cached| c.key == self.cache_key && c.at.elapsed() < DATASOURCES_TTL;
        if let Some(cached) = self.cache.lock().as_ref().filter(|c| fresh(c)) {
            return Ok(Arc::clone(&cached.datasources));
        }
        let settings = self.get("/api/frontend/settings", &[], "signed in").await?;
        let datasources = Arc::new(Datasources::from_settings(&settings));
        *self.cache.lock() = Some(Cached {
            key: self.cache_key.clone(),
            at: Instant::now(),
            datasources: Arc::clone(&datasources),
        });
        Ok(datasources)
    }

    /// The uid of the datasource of `kind` a call means ([`Datasources::pick`]).
    pub async fn datasource(
        &self,
        wanted: Option<&str>,
        kind: Kind,
    ) -> Result<String, GrafanaError> {
        let datasources = self.datasources().await?;
        datasources.pick(wanted, kind).map(|ds| ds.uid.clone())
    }

    /// Where a call to `path` with `query` goes: refused when the address,
    /// once resolved, leaves Grafana's `/api/` or is longer than a proxy
    /// in front of Grafana takes.
    pub fn target<K: AsRef<str>, V: AsRef<str>>(
        &self,
        path: &str,
        query: &[(K, V)],
    ) -> Result<Url, GrafanaError> {
        let mut url = Url::parse(&format!("{}{path}", self.site))
            .map_err(|_| Invalid(format!("{path:?} isn't a path Grafana serves")))?;
        if !url.path().starts_with(&self.api_root) {
            return Err(Invalid(format!(
                "{path:?} resolves outside Grafana's /api/"
            )));
        }
        if !query.is_empty() {
            url.query_pairs_mut().extend_pairs(query);
        }
        match url.as_str().len() > MAX_URL_BYTES {
            true => Err(Invalid(format!(
                "The request is {} bytes once encoded, more than the {} KiB a proxy in front of Grafana takes: shorten the query or pass fewer selectors",
                url.as_str().len(),
                MAX_URL_BYTES / 1024
            ))),
            false => Ok(url),
        }
    }

    async fn send(&self, request: RequestBuilder, need: &str) -> Result<Body, GrafanaError> {
        let response = request
            .headers(self.headers.clone())
            .send()
            .await
            .map_err(unreachable)?;
        let status = response.status().as_u16();
        let headers = response.headers().clone();
        let html = headers
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.contains("text/html"));
        let body = read_capped(response).await?;
        outcome(
            Answer {
                status,
                retry_after: retry_after_secs(&headers),
                html,
                front: Front::of(&headers, &body),
                body: &body,
            },
            &self.site,
            need,
        )
    }
}

fn usable_access(pair: AccessPair) -> Result<Option<AccessToken>, GrafanaError> {
    match pair {
        AccessPair::Unset => Ok(None),
        AccessPair::Token(token) => Ok(Some(token)),
        AccessPair::Missing(field) => Err(Invalid(format!(
            "Set {field} too: a Cloudflare Access token is sent only as a pair"
        ))),
        AccessPair::Unpaired => Err(Invalid(
            "The Cloudflare Access token isn't kept with this instance's site_url: set access_client_id and access_client_secret beside it".into(),
        )),
    }
}

async fn read_capped(mut response: reqwest::Response) -> Result<Vec<u8>, GrafanaError> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(unreachable)? {
        if body.len() + chunk.len() > MAX_BODY_BYTES {
            return Err(TooLarge(format!(
                "Grafana's answer is larger than {} MiB: narrow the query or the time range",
                MAX_BODY_BYTES / (1024 * 1024)
            )));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

fn unreachable(e: reqwest::Error) -> GrafanaError {
    let kind = match (e.is_timeout(), e.is_connect()) {
        (true, _) => "it took longer than 60 s",
        (_, true) => "no connection",
        _ => "the request failed",
    };
    Failed(format!("Grafana couldn't be reached: {kind}"))
}

/// What answered in Grafana's stead when a web page or a redirect came
/// back: Cloudflare Access's sign-in, Cloudflare itself, or another proxy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Front {
    Access,
    Cloudflare,
    Other,
}

impl Front {
    fn of(headers: &HeaderMap, body: &[u8]) -> Self {
        let header = |name: &str| {
            headers
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::to_ascii_lowercase)
        };
        let start =
            String::from_utf8_lossy(&body[..body.len().min(MARK_SCAN_BYTES)]).to_ascii_lowercase();
        let marked = |text: &str| ACCESS_MARKS.iter().any(|mark| text.contains(mark));
        let cloudflare =
            headers.contains_key("cf-ray") || header("server").is_some_and(|s| s == "cloudflare");
        match (
            header("location").is_some_and(|l| marked(&l)) || marked(&start),
            cloudflare,
        ) {
            (true, _) => Self::Access,
            (false, true) => Self::Cloudflare,
            (false, false) => Self::Other,
        }
    }
}

struct Answer<'a> {
    status: u16,
    retry_after: Option<u64>,
    html: bool,
    front: Front,
    body: &'a [u8],
}

fn outcome(answer: Answer<'_>, site: &str, need: &str) -> Result<Body, GrafanaError> {
    let text = String::from_utf8_lossy(answer.body);
    let page = answer.html || looks_like_html(&text);
    let status = answer.status;
    let not_grafana = || {
        Refused(match answer.front {
            Front::Access => format!(
                "Grafana at {site} answered with Cloudflare Access's sign-in ({status}), not its API: set access_client_id and access_client_secret"
            ),
            Front::Cloudflare => format!(
                "Cloudflare in front of Grafana at {site} refused the call ({status}) with a web page, not Grafana's API"
            ),
            Front::Other => format!(
                "A proxy in front of Grafana at {site} refused the call ({status}) with a web page or a redirect, not Grafana's API: check site_url"
            ),
        })
    };
    let words = || said(&text, page);
    match status {
        200..=299 if page => Err(not_grafana()),
        200..=299 => Ok(match serde_json::from_str::<Value>(&text) {
            Ok(value) => Body::Json(value),
            Err(_) if text.trim().is_empty() => Body::Empty,
            Err(_) => Body::Text(text.into_owned()),
        }),
        300..=399 => Err(not_grafana()),
        401 | 403 if page => Err(not_grafana()),
        401 => Err(Refused(format!(
            "Grafana rejected the token ({}): check api_token, a service account token (glsa_…)",
            words()
        ))),
        403 => Err(Refused(format!(
            "Grafana refused ({}): the service account needs {need}",
            words()
        ))),
        404 => Err(NotFound(format!("Not found: {}", words()))),
        429 => Err(RateLimited {
            message: format!("Grafana rate limit: {}", words()),
            retry_after: answer.retry_after,
        }),
        400 | 422 => Err(Invalid(words())),
        502..=504 => Err(Failed(format!(
            "The datasource behind Grafana didn't answer ({}): {}",
            answer.status,
            words()
        ))),
        _ => Err(Failed(format!("Grafana answered {status}: {}", words()))),
    }
}

fn looks_like_html(text: &str) -> bool {
    let start: String = text.trim_start().chars().take(15).collect();
    let start = start.to_ascii_lowercase();
    start.starts_with("<!doctype html") || start.starts_with("<html")
}

/// What an error body says: Grafana's `message`, a backend's `error`, or
/// the text itself (Loki answers in plain text), cut short.
fn said(text: &str, page: bool) -> String {
    let words = match serde_json::from_str::<Value>(text) {
        _ if page => "a web page".to_string(),
        Ok(value) => ["message", "error", "status"]
            .iter()
            .find_map(|key| value[*key].as_str().filter(|s| !s.trim().is_empty()))
            .map_or_else(|| value.to_string(), str::to_string),
        Err(_) => text.to_string(),
    };
    let words = words.trim();
    match words.is_empty() {
        true => "no reason given".to_string(),
        false => words.chars().take(MAX_MESSAGE_CHARS).collect(),
    }
}

fn json(body: Body) -> Result<Value, GrafanaError> {
    match body {
        Body::Json(value) => Ok(value),
        Body::Empty => Err(Failed("Grafana answered with nothing".into())),
        Body::Text(text) => Err(Failed(format!(
            "Grafana answered with text, not JSON: {}",
            text.chars().take(200).collect::<String>()
        ))),
    }
}

pub(super) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// A datasource or dashboard uid as Grafana makes them.
pub fn checked_uid(uid: &str) -> Result<&str, GrafanaError> {
    let uid = uid.trim();
    let plain = (1..=40).contains(&uid.len())
        && uid
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'));
    match plain {
        true => Ok(uid),
        false => Err(Invalid(format!("{uid:?} isn't a Grafana uid"))),
    }
}

/// A Loki or Prometheus label name, `[A-Za-z_][A-Za-z0-9_]*`.
pub fn checked_label(name: &str) -> Result<&str, GrafanaError> {
    let name = name.trim();
    let mut chars = name.chars();
    let plain = chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_');
    match plain {
        true => Ok(name),
        false => Err(Invalid(format!("{name:?} isn't a label name"))),
    }
}

/// A trace id as 32 lowercase hex digits.
pub fn checked_trace_id(id: &str) -> Result<String, GrafanaError> {
    let id = id.trim().to_ascii_lowercase();
    match (1..=32).contains(&id.len()) && id.chars().all(|c| c.is_ascii_hexdigit()) {
        true => Ok(format!("{id:0>32}")),
        false => Err(Invalid(format!(
            "{id:?} isn't a trace id (up to 32 hex digits)"
        ))),
    }
}

/// A query's text, refused when it is too long for a URL.
pub fn checked_query(query: &str) -> Result<&str, GrafanaError> {
    let query = query.trim();
    match (query.is_empty(), query.len() > MAX_QUERY_CHARS) {
        (true, _) => Err(Invalid("`query` is required".into())),
        (_, true) => Err(Invalid(format!(
            "The query is longer than {MAX_QUERY_CHARS} characters"
        ))),
        _ => Ok(query),
    }
}

#[cfg(test)]
mod tests;
