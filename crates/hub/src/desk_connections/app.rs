//! Signing in to a service on the person's own app: Google's, FreeAgent's
//! and Slack's sign-in pages, PKCE where the service takes it, and a
//! loopback redirect to this hub's callback. Slack takes only an `https`
//! redirect: its page sends the person to Desk's forwarding page
//! ([`crate::slack_sign_in`]), which sends them on to this hub's loopback.
//!
//! Desk ships no app of its own (FreeAgent's terms forbid one in public
//! code; Google's restricted scopes would need a paid assessment for a
//! shared one). The person's app is kept hub-wide where the adapters read
//! it, `skills/<service>/oauth_client/`; Slack's is one a workspace, kept
//! with that workspace's connection ([`App::per_connection`]). Its secret
//! is an installed app's, which is not confidential by its nature: it is
//! still kept only in the vault and never shown, logged or handed to the
//! model.
//!
//! A sign-in's `state` is Connections' own: both hub callbacks hand one to
//! [`callback`] first, and every other flow goes on as it did.

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::http::StatusCode;
use axum::response::{Html, IntoResponse, Response};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tracing::{error, warn};
use workforce_common::secret::Secret;
use workforce_common::settings::{SecretStore, VaultActor, VaultSource};
use workforce_desk::connections::Level;
use workforce_oauth_client::{
    ClientAuth, OAuthClient, OAuthClientCreds, OAuthProvider, PathLayout,
    TokenStore as GenericTokenStore,
};

use super::catalog::{self, Connector};
use super::check::{Found, Services};
use super::{
    key_at, scrub, Conn, Connections, FlowState, Refusal, Started, CANT_TELL, DEFAULT_INSTANCE,
};
use crate::vault::{Vault, VaultOp};

/// How long the vaults of the agents that aren't loaded are waited for, and
/// then the loaded ones: each all together.
const VAULTS_WITHIN: std::time::Duration = std::time::Duration::from_secs(10);

/// How long Slack is waited for, for what it now calls the workspaces
/// connected, before a setup goes by the names kept.
const TEAMS_WITHIN: std::time::Duration = std::time::Duration::from_secs(5);

/// What Slack called a connection's workspace before it was renamed there.
const TEAM_BEFORE: &str = "team_before";

/// Reads each of `loaded` again with `sync`, for `within` in all: those that
/// failed, or weren't read by then. One that fails holds up none after it.
pub(super) async fn read_again(
    loaded: Vec<(String, Arc<Vault>)>,
    within: std::time::Duration,
    sync: impl Fn(&Vault) -> eyre::Result<()> + Clone + Send + 'static,
) -> Vec<(String, Arc<Vault>)> {
    let until = tokio::time::Instant::now() + within;
    let mut unread = Vec::new();
    for (whose, vault) in loaded {
        let failed = if tokio::time::Instant::now() >= until {
            Some("not tried: out of time".to_string())
        } else {
            // It blocks: on its own thread, it can be left behind.
            let (sync, vault) = (sync.clone(), Arc::clone(&vault));
            let read = tokio::task::spawn_blocking(move || sync(&vault));
            match tokio::time::timeout_at(until, read).await {
                Ok(Ok(Ok(()))) => None,
                Ok(Ok(Err(e))) => Some(format!("{e:#}")),
                Ok(Err(e)) => Some(e.to_string()),
                Err(_) => Some("out of time".to_string()),
            }
        };
        if let Some(why) = failed {
            error!(%whose, error = %why, "a vault couldn't be read again before keeping a sign-in");
            unread.push((whose, vault));
        }
    }
    unread
}

/// Which service an app signs in to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Google,
    FreeAgent,
    Slack,
}

/// A service signed in to on the person's own app.
#[derive(Debug)]
pub struct App {
    pub connector: &'static str,
    kind: Kind,
    /// The hub route the service redirects to.
    callback: &'static str,
    /// The loopback host the redirect names: FreeAgent's is registered
    /// with the app as `localhost`.
    host: &'static str,
    /// What it asks for: Slack asks for none of its app's own, only the
    /// person's, in [`App::extra`].
    scopes: &'static [&'static str],
    pkce: bool,
    auth: ClientAuth,
    extra: &'static [(&'static str, &'static str)],
    /// The sub that tells one account from another.
    identity: &'static str,
    /// The sub a sign-in kept before `identity` was: matched once, then
    /// `identity` is kept beside it.
    legacy: Option<&'static str>,
    /// What an app's id and secret look like, whole.
    id_shape: &'static str,
    secret_shape: &'static str,
}

const GOOGLE_SCOPES: &[(&str, &str)] = &[
    ("Calendar", "https://www.googleapis.com/auth/calendar"),
    ("Drive", "https://www.googleapis.com/auth/drive"),
    ("Gmail", "https://mail.google.com/"),
];

/// What a Slack sign-in asks for as the person, by the names they know:
/// [`SLACK_USER`], each by name.
const SLACK_USER_SCOPES: &[(&str, &str)] = &[
    ("direct messages", "im:history"),
    ("direct messages", "im:read"),
    ("group messages", "mpim:history"),
    ("group messages", "mpim:read"),
    ("public channels", "channels:history"),
    ("public channels", "channels:read"),
    ("private channels", "groups:history"),
    ("private channels", "groups:read"),
    ("search", "search:read"),
    ("people's names", "users:read"),
    ("sending messages", "chat:write"),
    ("starting direct messages", "im:write"),
];

/// What a Slack sign-in asks for as the person, comma-joined.
pub const SLACK_USER: &str = "im:history,im:read,mpim:history,mpim:read,channels:history,channels:read,groups:history,groups:read,search:read,users:read,chat:write,im:write";

/// What a Slack sign-in needs for Desk to post as the person.
pub const SLACK_SENDING: [&str; 2] = ["chat:write", "im:write"];

/// Whether a Slack sign-in that granted `scopes` lets Desk post as the
/// person.
pub fn sends(scopes: &str) -> bool {
    SLACK_SENDING
        .iter()
        .all(|wanted| scopes.split([' ', ',']).any(|g| g == *wanted))
}

/// Where Desk's Slack app sends a sign-in: the forwarding page, which
/// passes `code` and `state` on to the loopback port after it.
pub const SLACK_FORWARD: &str = "https://workforce.driftwerk.xyz/api/auth/slack/forward";

pub const APPS: [App; 3] = [
    App {
        connector: "google",
        kind: Kind::Google,
        callback: "/api/auth/google/callback",
        host: "127.0.0.1",
        scopes: workforce_skills::adapters::google::oauth::APP_SCOPES,
        pkce: true,
        auth: ClientAuth::RequestBody,
        extra: &[("access_type", "offline"), ("prompt", "consent")],
        identity: "account_id",
        legacy: Some("email"),
        id_shape: r"^[0-9]{6,20}-[0-9a-z]{32}\.apps\.googleusercontent\.com$",
        secret_shape: r"^GOCSPX-[A-Za-z0-9_-]{20,40}$",
    },
    App {
        connector: "freeagent",
        kind: Kind::FreeAgent,
        callback: "/api/auth/freeagent/callback",
        host: "localhost",
        scopes: &[],
        pkce: false,
        auth: ClientAuth::Basic,
        extra: &[],
        identity: "company_id",
        legacy: None,
        id_shape: r"^[A-Za-z0-9_-]{16,64}$",
        secret_shape: r"^[A-Za-z0-9_-]{16,64}$",
    },
    App {
        connector: "slack",
        kind: Kind::Slack,
        callback: crate::slack_sign_in::CALLBACK,
        host: "127.0.0.1",
        scopes: &[],
        pkce: false,
        auth: ClientAuth::RequestBody,
        extra: &[("user_scope", SLACK_USER)],
        identity: "team_id",
        legacy: None,
        id_shape: r"^[0-9]{6,20}\.[0-9]{6,20}$",
        secret_shape: r"^[0-9a-f]{32}$",
    },
];

/// The app `connector` signs in on, if it signs in that way.
pub fn of(connector: &str) -> Option<&'static App> {
    APPS.iter().find(|a| a.connector == connector)
}

/// Where the person's app is, for a sign-in to start.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AppState {
    Ready,
    /// No app is kept yet.
    Missing,
    /// FreeAgent's app names an older address of this hub.
    Moved,
}

/// An app's id and secret as the person or their agent gave them, for the
/// one connection that signs in on it.
#[derive(Clone)]
pub struct AppKeys {
    pub client_id: Secret<String>,
    pub client_secret: Secret<String>,
}

/// The person's app, as kept.
#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Creds {
    id: String,
    secret: String,
    redirect: Option<String>,
}

impl Creds {
    fn oauth(&self, redirect: &str) -> OAuthClientCreds {
        OAuthClientCreds {
            client_id: self.id.clone(),
            client_secret: Some(self.secret.clone()),
            redirect_uri: Some(redirect.to_string()),
        }
    }
}

/// A sign-in sent to the service's page, waiting for its redirect.
#[derive(Serialize, Deserialize)]
pub struct Pending {
    flow: String,
    connector: String,
    verifier: String,
    redirect: String,
    /// The app it started on: the one its code is exchanged with.
    creds: Creds,
    /// Which workspace it is for, where each has an app of its own.
    #[serde(default)]
    meant: Meant,
}

/// Which workspace a sign-in is for, as settled before it started.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Meant {
    /// What the person typed in Settings says, if anything.
    #[default]
    Typed,
    /// The one of the connection being approved again, by the id that keeps
    /// (none for one that kept none): never another, whatever its name.
    Connected(Option<String>),
    /// One an agent sets up that isn't connected where it can be used, by
    /// the whole name it was asked for.
    New(String),
}

/// What a sign-in's code was exchanged for: what is kept of its tokens,
/// what they may do, and whose they are.
struct Grant {
    tokens: Vec<(&'static str, String)>,
    scopes: String,
    account: Account,
}

/// A connection of a workspace, as a name may mean it.
#[derive(Debug, Clone)]
pub(super) struct Called {
    pub conn: Conn,
    /// What it is called in Desk.
    label: Option<String>,
    /// What the service calls its workspace, whatever it is called in Desk.
    pub team: Option<String>,
    /// What the service called it before.
    before: Option<String>,
    /// Whose it is: its workspace's id.
    pub identity: Option<String>,
}

impl Called {
    fn fit(&self, name: &str) -> Option<Fit> {
        fit(
            name,
            self.label.as_deref(),
            self.team.as_deref(),
            self.before.as_deref(),
        )
    }

    /// Whether both are one workspace, which may be connected for all the
    /// person's agents and for one.
    pub fn same(&self, other: &Self) -> bool {
        match (&self.identity, &other.identity) {
            (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
            _ => self.conn == other.conn,
        }
    }

    /// What it is called in Desk, or else by the service.
    pub fn name(&self) -> &str {
        self.label
            .as_deref()
            .or(self.team.as_deref())
            .unwrap_or(&self.conn.key)
    }

    /// It as an agent is asked about it: the service's name for it, the
    /// person's own beside it, and its instance.
    pub fn described(&self) -> String {
        let own = own_label(
            self.label.as_deref(),
            self.team.as_deref(),
            self.before.as_deref(),
        );
        let called = match (&self.team, own) {
            (Some(_), Some(own)) => format!("called {} in Desk, ", quoted(own)),
            _ => String::new(),
        };
        format!(
            "{} ({called}instance {})",
            quoted(self.team.as_deref().unwrap_or(self.name())),
            quoted(&self.conn.key)
        )
    }
}

/// Which connected workspaces a name means.
pub(super) enum Naming {
    /// It is this one's name.
    One(Called),
    /// It is several's, or only like these ones': none, where it is like
    /// no workspace's.
    Perhaps(Vec<Called>),
}

/// Who signed in.
struct Account {
    name: String,
    identity: String,
    /// What an older sign-in kept as its identity, in [`App::legacy`].
    legacy: Option<String>,
    subs: Vec<(&'static str, String)>,
}

/// A connection that signs in on an app of its own, as its vault keeps it.
struct AppUser {
    /// None for one of an agent that isn't loaded, or no longer.
    conn: Option<Conn>,
    vault: Arc<Vault>,
    /// Where it is kept there: `users/sarah/skills/slack/workspaces/acme/`.
    dir: String,
}

impl AppUser {
    fn kept(&self, sub: &str) -> Option<String> {
        self.vault.get(&format!("{}{sub}", self.dir))
    }

    /// Whether the person knows it as `name`: its own name or its account's.
    fn called(&self, name: &str) -> bool {
        [catalog::LABEL, "team"]
            .into_iter()
            .filter_map(|sub| self.kept(sub))
            .any(|n| same_name(&n, name))
    }

    /// Whether it is the workspace a sign-in named `name` is for. An agent
    /// that sets a new one up is held to the whole name: a label that is
    /// only Slack's name in plain characters may be another's name.
    fn is_meant(&self, meant: &Meant, name: Option<&str>) -> bool {
        match meant {
            Meant::New(asked) => self.fit(asked).is_some_and(|fit| fit != Fit::Alike),
            _ => name.is_some_and(|name| self.called(name)),
        }
    }

    fn fit(&self, name: &str) -> Option<Fit> {
        fit(
            name,
            self.kept(catalog::LABEL).as_deref(),
            self.kept("team").as_deref(),
            self.kept(TEAM_BEFORE).as_deref(),
        )
    }

    /// Whether it is one a setup at `level` finds: not another agent's own.
    fn reached_at(&self, level: &Level) -> bool {
        self.conn
            .as_ref()
            .is_some_and(|conn| conn.level == Level::All || conn.level == *level)
    }

    fn name(&self) -> String {
        let (label, team) = (self.kept(catalog::LABEL), self.kept("team"));
        own_label(label.as_deref(), team.as_deref(), None)
            .map(str::to_string)
            .or(team)
            .or(label)
            .unwrap_or_else(|| {
                let dir = self.dir.trim_end_matches('/');
                dir.rsplit('/').next().unwrap_or(dir).to_string()
            })
    }
}

/// Why the service didn't say whose a token is: it turned the token down,
/// or something else (unreachable, a limit, its own trouble).
enum NotAccount {
    Rejected(String),
    Other(String),
}

/// What Slack's `oauth.v2.access` gave: the person's token as kept, what
/// it may do, and the token whose owner is asked.
struct SlackGiven {
    tokens: Vec<(&'static str, String)>,
    scopes: String,
    access: String,
}

/// Exchanges sign-in `p`'s `code` at Slack (`oauth.v2.access`, on the
/// redirect it started with) for the person's user token, which lasts
/// until it is revoked; or what the person reads of why not.
async fn slack_exchange(s: &Services, p: &Pending, code: &str) -> Result<SlackGiven, String> {
    let answer = s
        .http
        .post(format!("{}/oauth.v2.access", s.slack_api))
        .form(&[
            ("code", code),
            ("redirect_uri", p.redirect.as_str()),
            ("client_id", p.creds.id.as_str()),
            ("client_secret", p.creds.secret.as_str()),
        ])
        .send()
        .await
        .map_err(|_| "Slack couldn't be reached.".to_string())?;
    let v: Value = answer.json().await.unwrap_or_default();
    if v["ok"].as_bool() != Some(true) {
        warn!(
            error = v["error"].as_str().unwrap_or("none"),
            "Slack didn't finish a sign-in"
        );
        return Err(match v["error"].as_str() {
            Some("invalid_code" | "code_already_used") => {
                "Slack's sign-in code had been used or expired. Sign in again.".to_string()
            }
            Some("bad_redirect_uri") => format!(
                "Your Slack app doesn't name Desk's sign-in page. Ask your agent to add {SLACK_FORWARD} to its redirect URLs."
            ),
            _ => "Slack didn't finish the sign-in.".to_string(),
        });
    }
    if v["is_enterprise_install"].as_bool() == Some(true) {
        return Err(
            "Desk signs in to one Slack workspace at a time: choose a workspace, not the whole organisation."
                .into(),
        );
    }
    let user = &v["authed_user"];
    let access = user["access_token"]
        .as_str()
        .filter(|t| !t.is_empty())
        .ok_or("Slack sent no token to read as you.")?
        .to_string();
    if user["refresh_token"].is_string() || user["expires_in"].is_number() {
        return Err(
            "Your Slack app turns token rotation on, so its sign-in would stop working within a day. Ask your agent to turn rotation off on the app's OAuth & Permissions page, then sign in again."
                .into(),
        );
    }
    let scopes = user["scope"].as_str().unwrap_or_default().to_string();
    Ok(SlackGiven {
        tokens: vec![("user_token", access.clone()), ("scopes", scopes.clone())],
        scopes,
        access,
    })
}

impl NotAccount {
    fn said(self) -> String {
        match self {
            Self::Rejected(said) | Self::Other(said) => said,
        }
    }
}

impl From<String> for NotAccount {
    fn from(said: String) -> Self {
        Self::Other(said)
    }
}

impl From<&str> for NotAccount {
    fn from(said: &str) -> Self {
        Self::Other(said.to_string())
    }
}

/// A service's endpoints, as [`Services`] reaches them.
struct Provider {
    name: &'static str,
    authorize: String,
    token: String,
    pkce: bool,
    auth: ClientAuth,
    extra: &'static [(&'static str, &'static str)],
}

impl OAuthProvider for Provider {
    fn name(&self) -> &str {
        self.name
    }
    fn authorization_endpoint(&self) -> &str {
        &self.authorize
    }
    fn token_endpoint(&self) -> &str {
        &self.token
    }
    fn default_scopes(&self) -> &[&str] {
        &[]
    }
    fn extra_authorize_params(&self) -> Vec<(&str, &str)> {
        self.extra.to_vec()
    }
    fn uses_pkce(&self) -> bool {
        self.pkce
    }
    fn client_auth(&self) -> ClientAuth {
        self.auth
    }
}

/// Where a connection's tokens are, at its tier: what the adapter's token
/// store reads and writes, so a check refreshes as a call would.
#[derive(Debug)]
struct Layout {
    c: &'static Connector,
    tier: VaultSource,
    person: String,
}

impl PathLayout for Layout {
    fn path(&self, target: &str, suffix: &str) -> String {
        key_at(self.tier, &self.person, &self.c.at(target, suffix))
    }
}

impl App {
    fn service(&self) -> &'static Connector {
        catalog::find(self.connector).expect("an app's service is in the catalog")
    }

    /// Whether each connection signs in on an app of its own, kept with it.
    /// Slack's: an app that isn't publicly distributed installs only in the
    /// workspace it was made in. Google's and FreeAgent's one app signs in
    /// to every account.
    pub fn per_connection(&self) -> bool {
        self.kind == Kind::Slack
    }

    /// `client_id` and `client_secret` as this app's, trimmed; refused when
    /// they don't look like one.
    fn given(&self, client_id: &str, client_secret: &str) -> Result<Creds, Refusal> {
        let name = self.service().name;
        let (id, secret) = (client_id.trim(), client_secret.trim());
        if id.is_empty() || secret.is_empty() {
            return Err(Refusal::Invalid(format!(
                "Your {name} app's id and secret are both needed"
            )));
        }
        if !self.shaped(id, secret) {
            return Err(Refusal::Invalid(format!(
                "That doesn't look like a {name} app's id and secret"
            )));
        }
        Ok(Creds {
            id: id.to_string(),
            secret: secret.to_string(),
            redirect: None,
        })
    }

    fn client_path(&self, field: &str) -> String {
        format!("skills/{}/oauth_client/{field}", self.connector)
    }

    /// Where the service sends the person back to: this hub's callback, from
    /// the gateway's listen address, or for Slack the forwarding page with
    /// that port after it.
    pub fn redirect(&self, gateway: &str, s: &Services) -> String {
        let port = gateway.rsplit_once(':').map_or("8080", |(_, port)| port);
        match self.kind {
            Kind::Slack => format!("{}/{port}", s.slack_forward),
            Kind::Google | Kind::FreeAgent => {
                format!("http://{}:{port}{}", self.host, self.callback)
            }
        }
    }

    fn provider(&self, s: &Services) -> Provider {
        let (authorize, token) = match self.kind {
            Kind::Google => (s.google_auth.clone(), s.google_token.clone()),
            Kind::FreeAgent => (
                format!("{}/approve_app", s.freeagent_api),
                format!("{}/token_endpoint", s.freeagent_api),
            ),
            Kind::Slack => (
                s.slack_auth.clone(),
                format!("{}/oauth.v2.access", s.slack_api),
            ),
        };
        Provider {
            name: self.connector,
            authorize,
            token,
            pkce: self.pkce,
            auth: self.auth,
            extra: self.extra,
        }
    }

    fn client(&self, s: &Services, creds: &Creds, redirect: &str) -> OAuthClient {
        OAuthClient::new(
            Arc::new(self.provider(s)),
            creds.oauth(redirect),
            s.http.clone(),
        )
    }

    /// Whether `v` looks like this app's `field`: `client_id` or
    /// `client_secret`.
    pub fn field_shaped(&self, field: &str, v: &str) -> bool {
        let shape = match field {
            "client_id" => self.id_shape,
            "client_secret" => self.secret_shape,
            _ => return false,
        };
        regex::Regex::new(shape)
            .expect("an app's shape compiles")
            .is_match(v)
    }

    /// What the page is searched for to find `field` alone: its shape,
    /// unanchored. `None` where the id and secret look alike (FreeAgent's),
    /// so only a selector tells them apart.
    pub fn find_shape(&self, field: &str) -> Option<&'static str> {
        let shape = match field {
            "client_id" => self.id_shape,
            "client_secret" => self.secret_shape,
            _ => return None,
        };
        (self.id_shape != self.secret_shape)
            .then(|| shape.trim_start_matches('^').trim_end_matches('$'))
    }

    /// Whether `id` and `secret` look like this app's.
    pub fn shaped(&self, id: &str, secret: &str) -> bool {
        // FreeAgent's id and secret are shaped alike: one read twice is
        // neither.
        id != secret
            && self.field_shaped("client_id", id)
            && self.field_shaped("client_secret", secret)
    }

    /// Who an access token signs in as.
    async fn account(&self, s: &Services, token: &str) -> Result<Account, NotAccount> {
        let name = self.service().name;
        let url = match self.kind {
            Kind::Google => s.google_userinfo.clone(),
            Kind::FreeAgent => format!("{}/company", s.freeagent_api),
            Kind::Slack => format!("{}/auth.test", s.slack_api),
        };
        let answer = s
            .http
            .get(&url)
            .bearer_auth(token)
            .header("Accept", "application/json")
            .send()
            .await
            .map_err(|_| NotAccount::Other(format!("{name} couldn't be reached")))?;
        let status = answer.status();
        if !status.is_success() {
            let said = format!("{name} didn't say whose account this is");
            // Only a token it turned down is one to refresh; a limit or
            // its own trouble isn't.
            return Err(match status.as_u16() {
                401 | 403 => NotAccount::Rejected(said),
                _ => NotAccount::Other(said),
            });
        }
        let v: Value = answer.json().await.unwrap_or_default();
        let text = |v: &Value| {
            v.as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        };
        match self.kind {
            Kind::Google => {
                // Its openid `sub` names the account for good; an email can
                // change hands or be renamed.
                let email = text(&v["email"]).ok_or_else(|| format!("{name} gave no email"))?;
                let sub = text(&v["sub"]).ok_or_else(|| format!("{name} gave no account id"))?;
                Ok(Account {
                    name: email.clone(),
                    identity: sub.clone(),
                    legacy: Some(email.to_lowercase()),
                    subs: vec![("email", email), ("account_id", sub)],
                })
            }
            Kind::FreeAgent => {
                let company = &v["company"];
                // Its `url` is the same for every business: its `id` isn't
                // (`/v2/company` documents it), and its subdomain is the
                // business's too.
                let id = text(&company["id"])
                    .or_else(|| company["id"].as_u64().map(|n| n.to_string()))
                    .or_else(|| text(&company["subdomain"]));
                let (Some(name), Some(id)) = (text(&company["name"]), id) else {
                    return Err("FreeAgent didn't say which business this is".into());
                };
                Ok(Account {
                    identity: id.clone(),
                    legacy: None,
                    subs: vec![("company", name.clone()), ("company_id", id)],
                    name,
                })
            }
            Kind::Slack => {
                if v["ok"].as_bool() != Some(true) {
                    let said = format!("{name} didn't say whose account this is");
                    return Err(match v["error"].as_str() {
                        Some(
                            "invalid_auth" | "not_authed" | "token_revoked" | "token_expired"
                            | "account_inactive",
                        ) => NotAccount::Rejected(said),
                        _ => NotAccount::Other(said),
                    });
                }
                let (Some(team), Some(team_id), Some(user_id)) =
                    (text(&v["team"]), text(&v["team_id"]), text(&v["user_id"]))
                else {
                    return Err("Slack didn't say which workspace this is".into());
                };
                let user = text(&v["user"]).unwrap_or_else(|| user_id.clone());
                Ok(Account {
                    identity: team_id.clone(),
                    legacy: None,
                    subs: [
                        ("team", Some(team.clone())),
                        ("team_id", Some(team_id)),
                        ("user", Some(user)),
                        ("user_id", Some(user_id)),
                        ("url", text(&v["url"])),
                    ]
                    .into_iter()
                    .filter_map(|(sub, v)| Some((sub, v?)))
                    .collect(),
                    name: team,
                })
            }
        }
    }

    /// Exchanges sign-in `p`'s `code` on the app and redirect it started
    /// on, and asks whose the tokens are; or what the person reads of why
    /// not.
    async fn grant(&self, s: &Services, p: &Pending, code: &str) -> Result<Grant, String> {
        let c = self.service();
        let failed = |said: &str| {
            let secrets = BTreeMap::from([("secret".to_string(), p.creds.secret.clone())]);
            error!(connector = c.id, error = %scrub(said, &secrets), "a sign-in failed at the exchange");
        };
        let (tokens, scopes, access) = match self.kind {
            Kind::Slack => {
                let given = slack_exchange(s, p, code).await?;
                (given.tokens, given.scopes, given.access)
            }
            Kind::Google | Kind::FreeAgent => {
                let tokens = self
                    .client(s, &p.creds, &p.redirect)
                    .exchange_web_code(code, &p.verifier, &p.redirect)
                    .await
                    .map_err(|e| {
                        let said = e.to_string();
                        failed(&said);
                        match (self.kind, said.contains("refresh_token")) {
                            // Google kept an earlier approval and sent no
                            // lasting sign-in: it sends one once Desk's
                            // access is removed.
                            (Kind::Google, true) => "Google sent no lasting sign-in, because it remembers an earlier approval of this app. Remove Desk's access at https://myaccount.google.com/permissions, then sign in again.".to_string(),
                            _ => format!("{} didn't finish the sign-in.", c.name),
                        }
                    })?;
                (
                    vec![
                        ("refresh_token", tokens.refresh_token),
                        ("access_token", tokens.access_token.clone()),
                        ("expires_at", tokens.expires_at.to_string()),
                        ("scopes", tokens.scopes.clone()),
                    ],
                    tokens.scopes,
                    tokens.access_token,
                )
            }
        };
        let account = self
            .account(s, &access)
            .await
            .map_err(|said| format!("{}.", said.said()))?;
        Ok(Grant {
            tokens,
            scopes,
            account,
        })
    }

    /// What a granted scope list lacks, by the names the person knows.
    fn missing(&self, granted: &str) -> Vec<&'static str> {
        let lacks = |scopes: &'static [(&'static str, &'static str)]| {
            let mut names: Vec<&'static str> = scopes
                .iter()
                .filter(|(_, scope)| !granted.split([' ', ',']).any(|g| g == *scope))
                .map(|(name, _)| *name)
                .collect();
            names.dedup();
            names
        };
        match self.kind {
            Kind::Google => lacks(GOOGLE_SCOPES),
            Kind::Slack => lacks(SLACK_USER_SCOPES),
            Kind::FreeAgent => Vec::new(),
        }
    }

    /// What a connection lacks, said; none when it lacks nothing.
    fn lacking(&self, account: &str, granted: &str) -> Option<String> {
        let missing = self.missing(granted);
        (!missing.is_empty()).then(|| {
            let names = missing.join(" or ");
            let them = if missing.len() == 1 { "it" } else { "them" };
            match self.kind {
                Kind::Slack => format!(
                    "Connected to {account} without {names}. Approve it again and allow everything Desk asks, to add {them}."
                ),
                Kind::Google | Kind::FreeAgent => format!(
                    "Connected as {account} without {names}. Approve it again and tick {names} to add {them}."
                ),
            }
        })
    }

    /// The words for approving connection `name` again as an account that
    /// is connection `other` already.
    fn elsewhere(&self, account: &str, other: &str, name: &str) -> String {
        match self.kind {
            Kind::Google | Kind::FreeAgent => format!(
                "That's {account}, which is connected already as '{other}', not '{name}'. Sign in as the account '{name}' was, then approve."
            ),
            Kind::Slack => {
                let (account, other, name) = (quoted(account), quoted(other), quoted(name));
                format!(
                    "That's {account}, which is connected already as {other}, not {name}. Sign in as the account {name} was, then approve."
                )
            }
        }
    }

    /// The words for a new connection's app that opened a workspace
    /// connected already as `name`, on it or on `other_app`. The person may
    /// have meant that one, in Settings.
    fn connected_already(
        &self,
        account: &str,
        name: &str,
        other_app: bool,
        settings: bool,
    ) -> String {
        let (account, name) = (quoted(account), quoted(name));
        let on = match other_app {
            true => format!(" on another {} app", self.service().name),
            false => String::new(),
        };
        let or = match settings {
            true => format!(" To give {name} a new app, disconnect it, then add it again."),
            false => String::new(),
        };
        format!(
            "That's {account}, which is connected already as {name}{on}. Make the app in the workspace you're adding, and sign in to that one.{or}"
        )
    }

    /// The words for an app that connection `other` signs in on, given for
    /// another workspace.
    fn anothers_app(&self, other: &str) -> String {
        format!(
            "That's the {} app {} signs in on. Each workspace needs an app of its own, made in that workspace.",
            self.service().name,
            quoted(other)
        )
    }

    /// The words for an app given for connection `name` that signed in to
    /// another workspace: an app opens the one it was made in.
    fn made_elsewhere(&self, account: &str, name: &str, team: Option<&str>) -> String {
        format!(
            "That's {}, but this connection is {}. Make the app in the {} workspace, and sign in to that one.",
            quoted(account),
            quoted(name),
            quoted(team.unwrap_or(name))
        )
    }

    /// The words for approving a connection again once it was removed.
    fn removed(&self) -> String {
        let what = match self.kind {
            Kind::Google => "account",
            Kind::FreeAgent => "business",
            Kind::Slack => "workspace",
        };
        format!(
            "That {} connection isn't there any more. Add the {what} again.",
            self.service().name
        )
    }

    /// The words for approving connection `name` again as another account.
    /// Slack's page shows its own name for the workspace, `team`.
    fn not_this(&self, account: &str, name: &str, team: Option<&str>) -> String {
        match self.kind {
            Kind::Google => format!(
                "That's {account}, but this connection is '{name}'. Sign in with that Google account, then allow."
            ),
            Kind::FreeAgent => format!(
                "That's {account}, but this connection is '{name}'. On FreeAgent's page, sign in as {name}, then approve."
            ),
            Kind::Slack => format!(
                "That's {}, but this connection is {}. On Slack's page, choose the {} workspace, then allow.",
                quoted(account),
                quoted(name),
                quoted(team.unwrap_or(name))
            ),
        }
    }
}

/// The words for a sign-in a service no longer honours.
fn lapsed(c: &Connector) -> String {
    format!(
        "{} signed this connection out: its access was removed or has lapsed. Approve it again.",
        c.name
    )
}

/// The words for a connection approved on an app no longer kept.
fn other_app(c: &Connector) -> String {
    format!(
        "This connection was approved on an earlier {} app. Approve it again.",
        c.name
    )
}

/// The words for a FreeAgent app made on an older address of this hub.
fn moved(c: &Connector, redirect: &str) -> String {
    format!(
        "Desk's address changed since your {} app was made. Ask your agent to update it, or add {redirect} to the app's redirect URIs.",
        c.name
    )
}

impl Connections {
    fn app_creds(&self, app: &App) -> Option<Creds> {
        let global = self.global.as_ref()?;
        Some(Creds {
            id: global.get(&app.client_path("client_id"))?,
            secret: global.get(&app.client_path("client_secret"))?,
            redirect: global.get(&app.client_path("redirect_uri")),
        })
    }

    /// Where `c`'s app is, for a new sign-in to a service that signs in on
    /// one. Where each connection has its own, a new one's is never kept
    /// yet: it comes with the sign-in.
    pub fn app_state(&self, c: &Connector) -> Option<AppState> {
        let app = of(c.id)?;
        if app.per_connection() {
            return Some(AppState::Missing);
        }
        Some(match self.app_creds(app) {
            None => AppState::Missing,
            Some(creds)
                if app.kind == Kind::FreeAgent
                    && creds.redirect.as_deref()
                        != Some(app.redirect(&self.gateway, &self.services).as_str()) =>
            {
                AppState::Moved
            }
            Some(_) => AppState::Ready,
        })
    }

    /// Where the app connection `conn` of `c` signs in on is, for approving
    /// it again.
    pub(super) fn conn_app_state(
        &self,
        c: &Connector,
        conn: &Conn,
        person: &str,
    ) -> Option<AppState> {
        match of(c.id)?.per_connection() {
            true => Some(match self.own_app(c, conn, person) {
                Some(_) => AppState::Ready,
                None => AppState::Missing,
            }),
            false => self.app_state(c),
        }
    }

    /// The id of the app connection `conn` was signed in on.
    fn app_id(&self, c: &Connector, conn: &Conn, person: &str) -> Option<String> {
        let tier = self.held_at(c, &conn.level, &conn.key, person)?;
        let vault = self.vault_at(tier, &conn.level).ok()?;
        vault.get(&key_at(tier, person, &c.at(&conn.key, "client_id")))
    }

    /// The app connection `conn` keeps as its own.
    fn own_app(&self, c: &Connector, conn: &Conn, person: &str) -> Option<Creds> {
        let tier = self.held_at(c, &conn.level, &conn.key, person)?;
        let vault = self.vault_at(tier, &conn.level).ok()?;
        let kept = |sub: &str| vault.get(&key_at(tier, person, &c.at(&conn.key, sub)));
        Some(Creds {
            id: kept("client_id")?,
            secret: kept("client_secret")?,
            redirect: None,
        })
    }

    /// The connections of `c`, a service with an app a connection, that one
    /// at `level` is used beside: every agent's, and `level`'s own.
    fn reached(&self, c: &Connector, level: &Level, person: &str) -> Vec<(VaultSource, Called)> {
        let Some(app) = of(c.id).filter(|app| app.per_connection()) else {
            return Vec::new();
        };
        let mut levels = vec![Level::All];
        if *level != Level::All {
            levels.push(level.clone());
        }
        let mut reached = Vec::new();
        for level in levels {
            for (key, tier) in self.instances(c, &level, person) {
                let Ok(vault) = self.vault_at(tier, &level) else {
                    continue;
                };
                let kept = |sub: &str| vault.get(&key_at(tier, person, &c.at(&key, sub)));
                let called = Called {
                    label: kept(catalog::LABEL),
                    team: kept("team"),
                    before: kept(TEAM_BEFORE),
                    identity: kept(app.identity),
                    conn: Conn {
                        level: level.clone(),
                        key: key.clone(),
                    },
                };
                reached.push((tier, called));
            }
        }
        reached
    }

    /// Which of the connections of `c` reached at `level` the name `name`
    /// means: the closest fit ([`fit`]), each workspace once.
    pub(super) fn naming(&self, c: &Connector, level: &Level, name: &str, person: &str) -> Naming {
        let fits: Vec<(Fit, Called)> = self
            .reached(c, level, person)
            .into_iter()
            .filter_map(|(_, called)| Some((called.fit(name)?, called)))
            .collect();
        let Some(closest) = fits.iter().map(|(fit, _)| *fit).min() else {
            return Naming::Perhaps(Vec::new());
        };
        let mut found: Vec<Called> = Vec::new();
        for (fit, called) in fits {
            if fit == closest && !found.iter().any(|other| other.same(&called)) {
                found.push(called);
            }
        }
        match closest != Fit::Alike && found.len() == 1 {
            true => Naming::One(found.remove(0)),
            false => Naming::Perhaps(found),
        }
    }

    /// The connection of `c` reached at `level` whose instance is `key`.
    pub(super) fn conn_keyed(
        &self,
        c: &Connector,
        level: &Level,
        key: &str,
        person: &str,
    ) -> Option<Called> {
        self.reached(c, level, person)
            .into_iter()
            .map(|(_, called)| called)
            .find(|called| called.conn.key.eq_ignore_ascii_case(key.trim()))
    }

    /// Takes in what Slack now calls each workspace reached at `level`, so
    /// one renamed there is found by its new name, and its card shows that.
    /// One it doesn't say, in time or any more, goes by the name kept.
    pub(super) async fn refresh_teams(&self, c: &Connector, level: &Level, person: &str) {
        let Some(app) = of(c.id) else { return };
        let each = self
            .reached(c, level, person)
            .into_iter()
            .map(|(tier, called)| async move {
                let conn = &called.conn;
                let at = key_at(tier, person, &c.at(&conn.key, c.primary_sub));
                let token = self.vault_at(tier, &conn.level).ok()?.get(&at)?;
                let asked = app.account(&self.services, &token);
                let answer = tokio::time::timeout(TEAMS_WITHIN, asked).await;
                let Account { name, identity, .. } = answer.ok()?.ok()?;
                self.keep_team(c, conn, tier, person, &token, &name, &identity)
                    .await;
                Some(())
            });
        futures::future::join_all(each).await;
    }

    /// Keeps that the service now calls connection `conn`'s workspace, whose
    /// id is `id`, `name`, with what it was called before: only while the
    /// connection still keeps `token` and is that workspace's.
    #[allow(clippy::too_many_arguments)]
    async fn keep_team(
        &self,
        c: &Connector,
        conn: &Conn,
        tier: VaultSource,
        person: &str,
        token: &str,
        name: &str,
        id: &str,
    ) {
        let Some((vault, app)) = self.vault_at(tier, &conn.level).ok().zip(of(c.id)) else {
            return;
        };
        let at = |sub: &str| key_at(tier, person, &c.at(&conn.key, sub));
        // What it was called, where that is to change.
        let renamed = || {
            let its = vault.get(&at(c.primary_sub)).as_deref() == Some(token)
                && vault
                    .get(&at(app.identity))
                    .is_some_and(|kept| kept.eq_ignore_ascii_case(id));
            let team = vault.get(&at("team"));
            (its && team.as_deref() != Some(name)).then_some(team)
        };
        if renamed().is_none() {
            return;
        }
        // Again once no sign-in is being kept, over what another hub on the
        // vault changed.
        let _one = self.migrating.lock().await;
        if let Err(e) = vault.sync() {
            warn!(connector = c.id, error = %format!("{e:#}"), "a workspace's new name wasn't kept");
            return;
        }
        let Some(before) = renamed() else { return };
        let (team_at, before_at) = (at("team"), at(TEAM_BEFORE));
        let mut ops = vec![VaultOp::Set {
            path: &team_at,
            value: name,
        }];
        if let Some(before) = &before {
            ops.push(VaultOp::Set {
                path: &before_at,
                value: before,
            });
        }
        let kept = vault
            .apply(&ops, VaultActor::User(person))
            .and_then(|_| vault.sync());
        if let Err(e) = kept {
            warn!(connector = c.id, error = %format!("{e:#}"), "a workspace's new name wasn't kept");
        }
    }

    /// The app connection `conn` of `c` keeps as its own, for setting that
    /// same connection up again.
    pub(super) fn own_keys(&self, c: &Connector, conn: &Conn, person: &str) -> Option<AppKeys> {
        let Creds { id, secret, .. } = self.own_app(c, conn, person)?;
        Some(AppKeys {
            client_id: Secret::new(id),
            client_secret: Secret::new(secret),
        })
    }

    /// `person`'s connections of `c` that sign in on app `client_id`, at any
    /// level, and those in the vaults `beside` the loaded ones. One an
    /// earlier Desk signed in may say no app: it is on the hub's.
    fn app_users(
        &self,
        c: &Connector,
        client_id: &str,
        person: &str,
        beside: &[Arc<Vault>],
    ) -> Vec<AppUser> {
        let mut users = Vec::new();
        for level in self.levels() {
            for (key, tier) in self.instances(c, &level, person) {
                let Ok(vault) = self.vault_at(tier, &level) else {
                    continue;
                };
                let dir = key_at(tier, person, &c.at(&key, ""));
                let conn = Conn {
                    level: level.clone(),
                    key,
                };
                users.push(AppUser {
                    conn: Some(conn),
                    vault,
                    dir,
                });
            }
        }
        let loaded = self.loaded_vaults();
        let theirs = format!("users/{person}/");
        for vault in beside {
            if loaded.iter().any(|(_, l)| Arc::ptr_eq(l, vault)) {
                continue;
            }
            for dir in super::slack::slack_connections(vault) {
                if dir.starts_with("users/") && !dir.starts_with(&theirs) {
                    continue;
                }
                users.push(AppUser {
                    conn: None,
                    vault: Arc::clone(vault),
                    dir,
                });
            }
        }
        let hubs = self
            .global
            .as_ref()
            .and_then(|global| global.get(super::slack::HUB_APP[0]));
        users.retain(|user| {
            let app = user.kept("client_id").or_else(|| hubs.clone());
            app.as_deref() == Some(client_id)
        });
        users
    }

    /// A connection of `c` that signs in on app `client_id`, unless one that
    /// does `is` the workspace meant: an app is one workspace's, at however
    /// many levels that one is connected.
    fn app_of_another(
        &self,
        c: &Connector,
        client_id: &str,
        person: &str,
        beside: &[Arc<Vault>],
        is: impl Fn(&AppUser) -> bool,
    ) -> Option<AppUser> {
        let users = self.app_users(c, client_id, person, beside);
        let meant = users.iter().any(is);
        users.into_iter().next().filter(|_| !meant)
    }

    /// The hub's own vault, then each loaded agent's, with whose
    /// connections it keeps.
    pub(super) fn loaded_vaults(&self) -> Vec<(String, Arc<Vault>)> {
        let agents = self.agents.all().into_iter().filter_map(|a| {
            let whose = format!("{}'s connections", a.name);
            a.vault.map(|vault| (whose, vault))
        });
        self.global
            .iter()
            .map(|global| ("your connections".to_string(), Arc::clone(global)))
            .chain(agents)
            .collect()
    }

    /// The vaults to check an app against beside those loaded by then: each
    /// loaded now, as its agent may stop meanwhile, and those of the agents
    /// that aren't. In words, why they couldn't be read.
    pub(super) async fn vaults_beside(&self) -> Result<Vec<Arc<Vault>>, String> {
        let mut vaults: Vec<Arc<Vault>> =
            self.loaded_vaults().into_iter().map(|(_, v)| v).collect();
        let unloaded = tokio::time::timeout(VAULTS_WITHIN, self.agents.unloaded_vaults())
            .await
            .map_err(|_| {
                warn!("the vaults of the agents that aren't loaded weren't read in time");
                format!("Desk couldn't read its agents' connections in time, {CANT_TELL}. Try again in a moment.")
            })??;
        vaults.extend(unloaded);
        Ok(vaults)
    }

    /// Sees what other hubs on the loaded vaults changed: those that
    /// couldn't be read again, with whose connections each keeps.
    async fn sync_vaults(&self) -> Vec<(String, Arc<Vault>)> {
        read_again(self.loaded_vaults(), VAULTS_WITHIN, Vault::sync).await
    }

    #[cfg(test)]
    async fn hold_before_save(&self) {
        let gate = self.before_save.lock().unwrap().take();
        if let Some(gate) = gate {
            gate.pass().await;
        }
    }

    /// Keeps the person's own app for `id`, hub-wide where the adapter
    /// reads it, and loads the service again on every agent, so no client
    /// built on an earlier app is kept.
    pub async fn keep_app(
        &self,
        person: &str,
        id: &str,
        client_id: &str,
        client_secret: &str,
    ) -> Result<(), Refusal> {
        let c = Self::connector(id)?;
        let app = of(c.id).ok_or_else(|| {
            Refusal::NotFound(format!("{} doesn't sign in on an app of yours", c.name))
        })?;
        if app.per_connection() {
            return Err(Refusal::Invalid(format!(
                "Each {} workspace has an app of its own, kept with its connection. Give the app's id and secret as you add or approve that workspace.",
                c.name
            )));
        }
        let given = app.given(client_id, client_secret)?;
        let (client_id, client_secret) = (given.id.as_str(), given.secret.as_str());
        let vault = self.vault_at(VaultSource::Global, &Level::All)?;
        let redirect = app.redirect(&self.gateway, &self.services);
        let (id_path, secret_path, redirect_path) = (
            app.client_path("client_id"),
            app.client_path("client_secret"),
            app.client_path("redirect_uri"),
        );
        let mut ops = vec![
            VaultOp::Set {
                path: &id_path,
                value: client_id,
            },
            VaultOp::Set {
                path: &secret_path,
                value: client_secret,
            },
        ];
        // A new app is made with this address; the same app saved again
        // keeps the address it was made with until the person adds this
        // one (`keep_app_address`) or a sign-in through it works.
        let same_app = self.app_creds(app).is_some_and(|kept| kept.id == client_id);
        if app.kind == Kind::FreeAgent && !same_app {
            ops.push(VaultOp::Set {
                path: &redirect_path,
                value: &redirect,
            });
        }
        vault
            .apply(&ops, VaultActor::User(person))
            .map_err(Refusal::Internal)?;
        self.reload(c, &Level::All, person).await;
        Ok(())
    }

    /// Keeps that the person's FreeAgent app now names this hub's address
    /// too, once they or their agent added it there.
    pub(super) fn keep_app_address(&self, person: &str, c: &Connector) -> Result<(), Refusal> {
        let app = of(c.id)
            .filter(|a| a.kind == Kind::FreeAgent)
            .ok_or_else(|| Refusal::Invalid(format!("{} keeps no address of Desk's", c.name)))?;
        let vault = self.vault_at(VaultSource::Global, &Level::All)?;
        let (path, redirect) = (
            app.client_path("redirect_uri"),
            app.redirect(&self.gateway, &self.services),
        );
        vault
            .apply(
                &[VaultOp::Set {
                    path: &path,
                    value: &redirect,
                }],
                VaultActor::User(person),
            )
            .map(drop)
            .map_err(Refusal::Internal)
    }

    /// Sends the person to `c`'s sign-in page on their app, for instance
    /// `key` (`None`: named after its account once signed in) at `level`.
    /// `again` signs connection `key` in again, keeping its name. `given`
    /// is the app of a connection that has its own; approving one again
    /// needs none while it keeps it. `meant` is which workspace it is for,
    /// where each has an app of its own.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn begin_app(
        &self,
        person: &str,
        c: &'static Connector,
        level: Level,
        key: Option<String>,
        name: Option<String>,
        meant: Meant,
        again: bool,
        given: Option<AppKeys>,
    ) -> Result<Started, Refusal> {
        let app = of(c.id).ok_or_else(|| {
            Refusal::Invalid(format!("{} doesn't sign in on an app of yours", c.name))
        })?;
        let redirect = app.redirect(&self.gateway, &self.services);
        let creds = match app.per_connection() {
            true => {
                let own = again.then_some(key.as_ref()).flatten().map(|key| Conn {
                    level: level.clone(),
                    key: key.clone(),
                });
                let name = name.as_deref();
                self.app_for(person, c, app, &level, own.as_ref(), name, &meant, given)
                    .await?
            }
            false => match self.app_state(c) {
                Some(AppState::Moved) => return Err(Refusal::Invalid(moved(c, &redirect))),
                _ => self.app_creds(app).ok_or_else(|| {
                    Refusal::Invalid(format!(
                        "Your {} app isn't set up yet. Ask your agent to set it up.",
                        c.name
                    ))
                })?,
            },
        };
        self.vault_at(Self::tiers(c, &level)[0], &level)?;
        let web = app
            .client(&self.services, &creds, &redirect)
            .start_web_flow(&redirect, app.scopes);
        let flow = self
            .insert_flow(person, c.id, level, key, name, again)
            .await?;
        let pending = Pending {
            flow: flow.clone(),
            connector: c.id.to_string(),
            verifier: web.verifier,
            redirect,
            creds,
            meant,
        };
        if let Err(e) = self.pending.put(&web.state, &pending).await {
            self.settle(
                &flow,
                None,
                FlowState::Failed {
                    error: "Desk couldn't start the sign-in".into(),
                },
            )
            .await;
            return Err(Refusal::Internal(e.wrap_err("keeping a sign-in")));
        }
        Ok(Started {
            flow,
            url: Some(web.authorization_url),
            user_code: None,
            verification_uri: None,
            expires_in: self.pending.ttl().as_secs(),
        })
    }

    /// The app a sign-in of a service with one a connection starts on: the
    /// one `given` for it, or, approving connection `own` again, the one it
    /// keeps. A given app another workspace signs in on is refused, for
    /// `own` as for a new one (called `name`, if it has a name yet): `own` is
    /// told apart by its workspace's id, never by a name.
    ///
    /// An agent setting one up at `level` was never asked about another
    /// agent's own connection. One on this app may be the same workspace,
    /// whatever it is called: [`Self::complete`] checks that once Slack says
    /// which workspace it is.
    #[allow(clippy::too_many_arguments)]
    async fn app_for(
        &self,
        person: &str,
        c: &Connector,
        app: &App,
        level: &Level,
        own: Option<&Conn>,
        name: Option<&str>,
        meant: &Meant,
        given: Option<AppKeys>,
    ) -> Result<Creds, Refusal> {
        if own.is_some_and(|own| self.held_at(c, &own.level, &own.key, person).is_none()) {
            return Err(Refusal::NotFound(format!(
                "That {} connection isn't there any more",
                c.name
            )));
        }
        let Some(given) = given else {
            return match own {
                Some(conn) => self.own_app(c, conn, person).ok_or_else(|| {
                    Refusal::Invalid(format!(
                        "Desk doesn't keep the {} app this connection was approved on. Ask your agent to set this workspace up again.",
                        c.name
                    ))
                }),
                None => Err(Refusal::Invalid(format!(
                    "Each {} workspace has an app of its own, and this one's isn't set up yet. Ask your agent to set it up.",
                    c.name
                ))),
            };
        };
        let creds = app.given(
            given.client_id.expose_secret(),
            given.client_secret.expose_secret(),
        )?;
        let beside = self.vaults_beside().await.map_err(Refusal::Unavailable)?;
        let account = match meant {
            Meant::Connected(Some(id)) => Some(id.clone()),
            _ => own.and_then(|own| {
                let tier = self.held_at(c, &own.level, &own.key, person)?;
                let vault = self.vault_at(tier, &own.level).ok()?;
                vault.get(&key_at(tier, person, &c.at(&own.key, app.identity)))
            }),
        };
        let mut users = self.app_users(c, &creds.id, person, &beside);
        let its = users.iter().any(|user| match own {
            Some(own) => {
                user.conn.as_ref() == Some(own)
                    || (account.is_some() && user.kept(app.identity) == account)
            }
            None => user.is_meant(meant, name),
        });
        if matches!(meant, Meant::New(_)) {
            users.retain(|user| user.reached_at(level));
        }
        let other = users.into_iter().next().filter(|_| !its);
        match other {
            Some(other) => Err(Refusal::Invalid(app.anothers_app(&other.name()))),
            None => Ok(creds),
        }
    }

    /// [`Self::approve_again_on`], on the app it keeps.
    pub async fn approve_again(
        &self,
        person: &str,
        id: &str,
        conn: &str,
    ) -> Result<Started, Refusal> {
        self.approve_again_on(person, id, conn, None).await
    }

    /// Signs connection `conn` of `id` in again on the person's app (`app`,
    /// where the connection has its own and it is given anew): its name,
    /// its agents' choice of it and its default stay as they are.
    pub async fn approve_again_on(
        &self,
        person: &str,
        id: &str,
        conn: &str,
        app: Option<AppKeys>,
    ) -> Result<Started, Refusal> {
        let c = Self::connector(id)?;
        let conn = self.conn(conn)?;
        self.adopt_slack_app(person).await;
        self.held_at(c, &conn.level, &conn.key, person)
            .ok_or_else(|| {
                Refusal::NotFound(format!("That {} connection isn't there any more", c.name))
            })?;
        let (level, key) = (conn.level, Some(conn.key));
        self.begin_app(person, c, level, key, None, Meant::Typed, true, app)
            .await
    }

    /// The sign-in waiting on `state`, taken: once, on whichever hub
    /// instance the service sent the person back to.
    pub async fn take_pending(&self, state: &str) -> eyre::Result<Option<Pending>> {
        self.pending.take(state).await
    }

    /// The person's connection of `c` that is `account`'s, within `reach`
    /// (every agent's, and `reach`'s own when it is one agent's): where it
    /// is and its name. Another agent's own connection is never matched.
    fn same_account(
        &self,
        c: &Connector,
        app: &App,
        person: &str,
        account: &Account,
        reach: &Level,
    ) -> Option<(Conn, String)> {
        let levels = std::iter::once(Level::All)
            .chain(matches!(reach, Level::Agent(_)).then(|| reach.clone()));
        levels.into_iter().find_map(|level| {
            self.instances(c, &level, person)
                .into_iter()
                .find_map(|(key, tier)| {
                    self.is_account(c, app, &level, &key, tier, person, account)
                        .filter(|is| *is)?;
                    let (name, _) = self.named_at(c, &level, &key, tier, person);
                    Some((
                        Conn {
                            level: level.clone(),
                            key: key.clone(),
                        },
                        name.unwrap_or(key),
                    ))
                })
        })
    }

    /// Whether connection `key` at `level` was signed in as `account`: by
    /// the identity it keeps, or else the one an older sign-in kept. None
    /// when it keeps neither.
    #[allow(clippy::too_many_arguments)]
    fn is_account(
        &self,
        c: &Connector,
        app: &App,
        level: &Level,
        key: &str,
        tier: VaultSource,
        person: &str,
        account: &Account,
    ) -> Option<bool> {
        let vault = self.vault_at(tier, level).ok()?;
        let kept = |sub: &str| vault.get(&key_at(tier, person, &c.at(key, sub)));
        if let Some(kept) = kept(app.identity) {
            return Some(kept.eq_ignore_ascii_case(&account.identity));
        }
        let (sub, legacy) = (app.legacy?, account.legacy.as_deref()?);
        kept(sub).map(|kept| kept.eq_ignore_ascii_case(legacy))
    }

    /// Completes sign-in `p` with the service's `code`: the exchange on the
    /// app and redirect it started on, then its tokens and account kept as
    /// its instance at its level's tier. An account connected already is
    /// signed in again where it is kept, under its name; approving a
    /// connection again takes only the account it is. Nothing is kept once
    /// it was cancelled, or, approving a connection again, once that one was
    /// removed.
    pub async fn complete(&self, p: Pending, code: &str) -> Result<String, String> {
        let Some((c, app)) = catalog::find(&p.connector).zip(of(&p.connector)) else {
            return self
                .sign_in_failed(&p.flow, "Desk doesn't sign in to this service.".into())
                .await;
        };
        let gone = || "This sign-in was cancelled or has expired. Nothing was saved.".to_string();
        let Some(f) = self.waiting_flow(&p.flow).await else {
            return Err(gone());
        };
        let Grant {
            tokens,
            scopes,
            account,
        } = match app.grant(&self.services, &p, code).await {
            Ok(grant) => grant,
            Err(said) => return self.sign_in_failed(&p.flow, said).await,
        };
        // Read before the lock, as it may take a while.
        let beside = match app.per_connection() {
            true => self.vaults_beside().await,
            false => Ok(Vec::new()),
        };
        // Until this one is kept, no other sign-in is checked: each sees the
        // app the one before it kept.
        let one = match app.per_connection() {
            true => Some(self.migrating.lock().await),
            false => None,
        };
        // Approving again, one another hub removed is seen to be gone.
        let unsynced = match app.per_connection() || f.again {
            true => self.sync_vaults().await,
            false => Vec::new(),
        };
        // Asked last: nothing is waited on from here until it is kept, so
        // one cancelled never is.
        if self.waiting_flow(&p.flow).await.is_none() {
            return Err(gone());
        }
        // The person named a workspace that is on this app, then picked
        // another on the service's page: said so, whatever that other is.
        if app.per_connection() && !f.again {
            let others = beside.as_deref().unwrap_or_default();
            let named: Vec<(AppUser, bool)> = self
                .app_users(c, &p.creds.id, &f.person, others)
                .into_iter()
                .filter(|user| user.is_meant(&p.meant, f.name.as_deref()))
                .filter_map(|user| {
                    let is = user
                        .kept(app.identity)?
                        .eq_ignore_ascii_case(&account.identity);
                    Some((user, is))
                })
                .collect();
            if let Some((meant, _)) = named.first().filter(|_| !named.iter().any(|(_, is)| *is)) {
                let said =
                    app.not_this(&account.name, &meant.name(), meant.kept("team").as_deref());
                return self.sign_in_failed(&p.flow, said).await;
            }
        }
        let (conn, again) = match (f.again, f.key.clone()) {
            (true, Some(key)) => {
                let held = self.held_at(c, &f.level, &key, &f.person);
                let name = || {
                    held.and_then(|tier| self.named_at(c, &f.level, &key, tier, &f.person).0)
                        .unwrap_or_else(|| key.clone())
                };
                let team = held.filter(|_| app.per_connection()).and_then(|tier| {
                    let vault = self.vault_at(tier, &f.level).ok()?;
                    vault.get(&key_at(tier, &f.person, &c.at(&key, "team")))
                });
                if held.is_none() {
                    return self.sign_in_failed(&p.flow, app.removed()).await;
                }
                let is = held.and_then(|tier| {
                    self.is_account(c, app, &f.level, &key, tier, &f.person, &account)
                });
                let is = match (&p.meant, is) {
                    // Another took its place since the setup found it.
                    (Meant::Connected(Some(id)), _)
                        if !id.eq_ignore_ascii_case(&account.identity) =>
                    {
                        Some(false)
                    }
                    // It kept no id: its workspace's name is all there is.
                    (_, None)
                        if team
                            .as_deref()
                            .is_some_and(|team| !same_name(team, &account.name)) =>
                    {
                        Some(false)
                    }
                    (_, is) => is,
                };
                match is {
                    Some(false) => {
                        let conn = Conn {
                            level: f.level.clone(),
                            key: key.clone(),
                        };
                        // On the app it keeps, the person chose another on
                        // Slack's page; one given for it was made elsewhere.
                        let new_app = app.per_connection()
                            && self.app_id(c, &conn, &f.person).as_deref()
                                != Some(p.creds.id.as_str());
                        let said = match new_app {
                            true => app.made_elsewhere(&account.name, &name(), team.as_deref()),
                            false => app.not_this(&account.name, &name(), team.as_deref()),
                        };
                        return self.sign_in_failed(&p.flow, said).await;
                    }
                    // It kept no account: it takes this one only when no
                    // other connection is this account.
                    None => {
                        if let Some((other, other_name)) =
                            self.same_account(c, app, &f.person, &account, &f.level)
                        {
                            if other.level != f.level || other.key != key {
                                return self
                                    .sign_in_failed(
                                        &p.flow,
                                        app.elsewhere(&account.name, &other_name, &name()),
                                    )
                                    .await;
                            }
                        }
                    }
                    Some(true) => {}
                }
                (
                    Conn {
                        level: f.level.clone(),
                        key,
                    },
                    true,
                )
            }
            (_, key) => match self.same_account(c, app, &f.person, &account, &f.level) {
                Some((conn, kept)) => {
                    // A new app that opened a workspace connected already
                    // takes that connection's app's place only when the
                    // person named that workspace.
                    let other_app = app.per_connection()
                        && self
                            .app_id(c, &conn, &f.person)
                            .is_some_and(|own| own != p.creds.id);
                    let (new, called) = match &p.meant {
                        Meant::New(asked) => (true, Some(asked.as_str())),
                        _ => (false, f.name.as_deref()),
                    };
                    let meant = called.is_some_and(|name| {
                        match self.naming(c, &f.level, name, &f.person) {
                            Naming::One(named) => named
                                .identity
                                .is_some_and(|id| id.eq_ignore_ascii_case(&account.identity)),
                            Naming::Perhaps(likely) => {
                                likely.is_empty() && same_name(name, &account.name)
                            }
                        }
                    });
                    // What an agent sets up as new is never one connected
                    // already, whichever app opened it.
                    if (other_app || new) && !meant {
                        return self
                            .sign_in_failed(
                                &p.flow,
                                app.connected_already(
                                    &account.name,
                                    &kept,
                                    other_app,
                                    p.meant == Meant::Typed,
                                ),
                            )
                            .await;
                    }
                    (conn, true)
                }
                None => {
                    // An agent's setup may be on the app of another agent's
                    // own connection ([`Self::app_for`]): only for the
                    // workspace it was asked for.
                    if let Meant::New(asked) = &p.meant {
                        let others = beside.as_deref().unwrap_or_default();
                        let its: Vec<AppUser> = self
                            .app_users(c, &p.creds.id, &f.person, others)
                            .into_iter()
                            .filter(|user| {
                                !user.reached_at(&f.level)
                                    && user.kept(app.identity).is_some_and(|id| {
                                        id.eq_ignore_ascii_case(&account.identity)
                                    })
                            })
                            .collect();
                        let named = fit(asked, None, Some(&account.name), None).is_some()
                            || its.iter().any(|user| user.fit(asked).is_some());
                        if !its.is_empty() && !named {
                            let said = app.made_elsewhere(&account.name, asked, None);
                            return self.sign_in_failed(&p.flow, said).await;
                        }
                    }
                    // Another sign-in may have kept its key meanwhile: this
                    // one is then a connection of its own, never over it.
                    let kept: std::collections::BTreeSet<String> = self
                        .levels()
                        .iter()
                        .flat_map(|level| self.instances(c, level, &f.person))
                        .map(|(key, _)| key)
                        .collect();
                    let key = match key {
                        Some(key) if !kept.contains(&key) => key,
                        None if self.keys_in_use(c, &f.person).is_empty() => {
                            DEFAULT_INSTANCE.to_string()
                        }
                        _ => self.new_key(c, &f.person, &account.name),
                    };
                    (
                        Conn {
                            level: f.level.clone(),
                            key,
                        },
                        false,
                    )
                }
            },
        };
        // An app may open more than its own workspace (one that was
        // distributed does): another's is never kept with this one. One this
        // workspace keeps already is its own.
        let its_own =
            again && self.app_id(c, &conn, &f.person).as_deref() == Some(p.creds.id.as_str());
        if app.per_connection() && !its_own {
            let others = match (unsynced.first(), &beside) {
                (Some((whose, _)), _) => {
                    let said =
                        format!("Desk couldn't read {whose}, {CANT_TELL}. Try again in a moment.");
                    return self.sign_in_failed(&p.flow, said).await;
                }
                (None, Err(said)) => return self.sign_in_failed(&p.flow, said.clone()).await,
                (None, Ok(others)) => others,
            };
            let other = self.app_of_another(c, &p.creds.id, &f.person, others, |user| {
                match user.kept(app.identity) {
                    Some(kept) => kept.eq_ignore_ascii_case(&account.identity),
                    None => {
                        f.again
                            && user.conn.as_ref().is_some_and(|own| {
                                own.level == f.level && Some(&own.key) == f.key.as_ref()
                            })
                    }
                }
            });
            if let Some(other) = other {
                return self
                    .sign_in_failed(&p.flow, app.anothers_app(&other.name()))
                    .await;
            }
        }
        let refreshed = again && !f.again;
        let key = conn.key.clone();
        let tier = match again {
            true => self
                .held_at(c, &conn.level, &key, &f.person)
                .unwrap_or_else(|| Self::tiers(c, &conn.level)[0]),
            false => Self::tiers(c, &conn.level)[0],
        };
        let Ok(vault) = self.vault_at(tier, &conn.level) else {
            return self
                .sign_in_failed(&p.flow, "Desk couldn't keep the sign-in.".into())
                .await;
        };
        if let Some((whose, _)) = unsynced.iter().find(|(_, v)| Arc::ptr_eq(v, &vault)) {
            let said = format!(
                "Desk couldn't read {whose}, so it couldn't keep the sign-in. Try again in a moment."
            );
            return self.sign_in_failed(&p.flow, said).await;
        }
        let at = |sub: &str| key_at(tier, &f.person, &c.at(&key, sub));
        // Renamed there since it was last signed in: the earlier name still
        // finds it.
        let before = vault
            .get(&at("team"))
            .filter(|team| again && app.per_connection() && *team != account.name);
        let label = (!again).then(|| f.name.clone().unwrap_or_else(|| account.name.clone()));
        let values: Vec<(String, &str)> = tokens
            .iter()
            .chain(account.subs.iter())
            .map(|(sub, v)| (*sub, v.as_str()))
            .chain([("client_id", p.creds.id.as_str())])
            .chain(
                app.per_connection()
                    .then_some(("client_secret", p.creds.secret.as_str())),
            )
            .chain(before.as_deref().map(|team| (TEAM_BEFORE, team)))
            .chain(label.as_deref().map(|l| (catalog::LABEL, l)))
            .map(|(sub, v)| (at(sub), v))
            .collect();
        // A connection removed by a Desk that didn't keep an earlier name
        // left its own at this key: it is no name of this one's.
        let left = at(TEAM_BEFORE);
        let ops: Vec<VaultOp<'_>> = values
            .iter()
            .map(|(path, value)| VaultOp::Set { path, value })
            .chain((!again && app.per_connection()).then_some(VaultOp::Delete { path: &left }))
            .collect();
        #[cfg(test)]
        self.hold_before_save().await;
        if let Err(e) = vault.apply(&ops, VaultActor::User(&f.person)) {
            error!(connector = c.id, error = %format!("{e:#}"), "keeping a sign-in failed");
            return self
                .sign_in_failed(&p.flow, "Desk couldn't keep the sign-in.".into())
                .await;
        }
        drop(one);
        // A sign-in through this address worked: the app has it.
        if app.kind == Kind::FreeAgent {
            let path = app.client_path("redirect_uri");
            let kept = self
                .vault_at(VaultSource::Global, &Level::All)
                .and_then(|v| {
                    v.apply(
                        &[VaultOp::Set {
                            path: &path,
                            value: &p.redirect,
                        }],
                        VaultActor::User(&f.person),
                    )
                    .map(drop)
                    .map_err(Refusal::Internal)
                });
            if let Err(e) = kept {
                warn!(connector = c.id, error = ?e, "the app's address couldn't be kept after a sign-in");
            }
        }
        let note = app.lacking(&account.name, &scopes);
        let found = Found::Works {
            account: account.name.clone(),
        };
        self.record_noted(c, &conn, &f.person, &found, true, note.clone())
            .await;
        self.reload(c, &conn.level, &f.person).await;
        let said = match refreshed {
            true => {
                let tier = self.held_at(c, &conn.level, &key, &f.person);
                let name = tier
                    .and_then(|tier| self.named_at(c, &conn.level, &key, tier, &f.person).0)
                    .unwrap_or_else(|| key.clone());
                format!(
                    "{} was connected already as '{name}': it's signed in again as {}.",
                    c.name, account.name
                )
            }
            false => format!("{} is connected as {}.", c.name, account.name),
        };
        self.settle(
            &p.flow,
            Some(conn),
            FlowState::Connected {
                account: account.name.clone(),
            },
        )
        .await;
        Ok(note.unwrap_or(said))
    }

    /// Ends sign-in `flow` as failed, as `said`: what the person reads.
    async fn sign_in_failed(&self, flow: &str, said: String) -> Result<String, String> {
        self.settle(
            flow,
            None,
            FlowState::Failed {
                error: said.clone(),
            },
        )
        .await;
        Err(format!("{said} Nothing was saved."))
    }

    /// Checks connection `conn` of `c`, whose token lasts until it is
    /// revoked (Slack's): asked whose it is, never refreshed. The app it
    /// signs in on isn't needed for that.
    async fn test_lasting(
        &self,
        app: &App,
        c: &Connector,
        conn: &Conn,
        tier: VaultSource,
        person: &str,
    ) -> (Found, Option<String>) {
        let Ok(vault) = self.vault_at(tier, &conn.level) else {
            return (
                Found::Failed("Desk couldn't read this connection".into()),
                None,
            );
        };
        let kept = |sub: &str| vault.get(&key_at(tier, person, &c.at(&conn.key, sub)));
        let Some(token) = kept(c.primary_sub) else {
            return (Found::Refused(lapsed(c)), None);
        };
        match app.account(&self.services, &token).await {
            Ok(account) => {
                let (name, id) = (&account.name, &account.identity);
                self.keep_team(c, conn, tier, person, &token, name, id)
                    .await;
                let note = app.lacking(&account.name, &kept("scopes").unwrap_or_default());
                (
                    Found::Works {
                        account: account.name,
                    },
                    note,
                )
            }
            Err(NotAccount::Rejected(_)) => (Found::Refused(lapsed(c)), None),
            Err(NotAccount::Other(said)) => (Found::Failed(said), None),
        }
    }

    /// Checks connection `conn` of `c` through the adapter's own token
    /// store, which refreshes only when due and keeps a rotated refresh
    /// token, then asks whose it is. What it lacks is said beside it.
    pub(super) async fn test_app(
        &self,
        c: &Connector,
        conn: &Conn,
        tier: VaultSource,
        person: &str,
    ) -> (Found, Option<String>) {
        let Some(app) = of(c.id) else {
            return (Found::Failed(format!("{} has no app", c.name)), None);
        };
        let c = app.service();
        if app.per_connection() {
            return self.test_lasting(app, c, conn, tier, person).await;
        }
        let Some(creds) = self.app_creds(app) else {
            return (
                Found::Refused(format!("Your {} app isn't kept in Desk any more", c.name)),
                None,
            );
        };
        let Ok(vault) = self.vault_at(tier, &conn.level) else {
            return (
                Found::Failed("Desk couldn't read this connection".into()),
                None,
            );
        };
        let at = |sub: &str| key_at(tier, person, &c.at(&conn.key, sub));
        if vault
            .get(&at("client_id"))
            .is_some_and(|minted| minted != creds.id)
        {
            return (Found::Refused(other_app(c)), None);
        }
        let noted = |account: Account| {
            let granted = vault.get(&at("scopes")).unwrap_or_default();
            let note = app.lacking(&account.name, &granted);
            (
                Found::Works {
                    account: account.name,
                },
                note,
            )
        };
        let layout: Arc<dyn PathLayout> = Arc::new(Layout {
            c,
            tier,
            person: person.to_string(),
        });
        let client = Arc::new(app.client(
            &self.services,
            &creds,
            &app.redirect(&self.gateway, &self.services),
        ));
        let store = Arc::clone(&vault) as Arc<dyn SecretStore>;
        let tokens = GenericTokenStore::new(store, conn.key.clone(), layout, client);
        let refused = |e: eyre::Report| {
            let said = format!("{e:#}");
            match said.contains("invalid_grant") {
                true => Found::Refused(lapsed(c)),
                false => {
                    let secrets = BTreeMap::from([("secret".to_string(), creds.secret.clone())]);
                    warn!(connector = c.id, error = %scrub(&said, &secrets), "a connection's check couldn't refresh");
                    Found::Failed(format!("{} couldn't be reached", c.name))
                }
            }
        };
        let token = match tokens.access_token().await {
            Ok(token) => token,
            Err(e) => return (refused(e), None),
        };
        // A token kept fresh may still have been revoked: signed in again
        // once before it is said to fail.
        let account = match app.account(&self.services, &token).await {
            Err(NotAccount::Rejected(_)) => match tokens.force_refresh().await {
                Ok(token) => app.account(&self.services, &token).await,
                Err(e) => return (refused(e), None),
            },
            answered => answered,
        };
        match account {
            Ok(account) => noted(account),
            Err(said) => (Found::Failed(said.said()), None),
        }
    }
}

/// `name` with its words one space apart.
fn spaced(name: &str) -> String {
    name.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Whether two names the person reads are the same one.
pub(super) fn same_name(a: &str, b: &str) -> bool {
    spaced(a).to_lowercase() == spaced(b).to_lowercase()
}

/// `name` in plain characters only. One an agent chose reaches other
/// agents' words about their connections.
pub(super) fn plain(name: &str) -> String {
    let plain: String = name
        .chars()
        .filter(|ch| ch.is_alphanumeric() || " .-_'&()@".contains(*ch))
        .collect();
    spaced(&plain)
}

/// A name a service gave, as it goes into an agent's instructions: quoted,
/// on one line and not long, with nothing that ends the quote or hides.
pub(super) fn quoted(name: &str) -> String {
    const MOST: usize = 60;
    let line: String = spaced(name)
        .chars()
        .filter(|ch| {
            !ch.is_control()
                && !matches!(*ch, '\u{200b}' | '\u{200e}' | '\u{200f}' | '\u{feff}')
                && !matches!(*ch, '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2069}')
        })
        .map(|ch| match ch {
            '"' | '\u{201c}' | '\u{201d}' => '\'',
            ch => ch,
        })
        .collect();
    match line.chars().count() > MOST {
        true => format!("\"{}…\"", line.chars().take(MOST).collect::<String>()),
        false => format!("\"{line}\""),
    }
}

/// Whether two names are one as an agent is shown them ([`quoted`]): it may
/// give back the one it was shown.
pub(super) fn same_shown(a: &str, b: &str) -> bool {
    same_name(&quoted(a), &quoted(b))
}

/// `name`'s letters and numbers alone, for names that may be one another's.
pub(super) fn letters(name: &str) -> String {
    let letters: String = name.chars().filter(|ch| ch.is_alphanumeric()).collect();
    letters.to_lowercase()
}

/// How a name fits a workspace, the closest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Fit {
    /// It is the service's name for it, or the person's own in Desk.
    Exact,
    /// It is what the service called it before.
    Before,
    /// Only its letters and numbers are the same: it may be another's.
    Alike,
}

/// `label` where it is the person's own name for the workspace. One that is
/// only the service's, or that in plain characters, says no more than it.
fn own_label<'a>(
    label: Option<&'a str>,
    team: Option<&str>,
    before: Option<&str>,
) -> Option<&'a str> {
    label.filter(|label| {
        ![team, before]
            .into_iter()
            .flatten()
            .any(|kept| same_name(label, kept) || same_name(label, &plain(kept)))
    })
}

/// How `name` fits a connection labelled `label` of the workspace the
/// service calls `team`, and called `before`.
fn fit(name: &str, label: Option<&str>, team: Option<&str>, before: Option<&str>) -> Option<Fit> {
    let is = |kept: Option<&str>| kept.is_some_and(|kept| same_name(kept, name));
    if is(team) || is(own_label(label, team, before)) {
        return Some(Fit::Exact);
    }
    if is(before) {
        return Some(Fit::Before);
    }
    let bare = letters(name);
    let alike = |kept: &str| !bare.is_empty() && letters(kept) == bare;
    [label, team, before]
        .into_iter()
        .flatten()
        .any(alike)
        .then_some(Fit::Alike)
}

/// Completes a sign-in Connections started, when `state` is one of its:
/// the page the person's browser ends on. `None` for any other flow, which
/// its callback completes as before.
pub async fn callback(state: Option<&str>, code: Option<&str>) -> Option<Response> {
    super::installed()?.returned(state, code).await
}

impl Connections {
    /// [`callback`], over these connections.
    pub(super) async fn returned(
        &self,
        state: Option<&str>,
        code: Option<&str>,
    ) -> Option<Response> {
        let pending = match self.take_pending(state?).await {
            Ok(pending) => pending?,
            Err(e) => {
                error!(error = %format!("{e:#}"), "a sign-in's state couldn't be read");
                return Some(page(
                    false,
                    "Desk couldn't read this sign-in. Start it again. Nothing was saved.",
                ));
            }
        };
        Some(match code {
            None => {
                self.settle(&pending.flow, None, FlowState::Cancelled).await;
                page(false, "The sign-in was turned down. Nothing was saved.")
            }
            Some(code) => match self.complete(pending, code).await {
                Ok(said) => page(true, &said),
                Err(said) => page(false, &said),
            },
        })
    }
}

/// The page a sign-in ends on: `said`.
pub(crate) fn page(done: bool, said: &str) -> Response {
    let (title, status) = match done {
        true => ("Connected", StatusCode::OK),
        false => ("Not connected", StatusCode::BAD_REQUEST),
    };
    let body = format!(
        "<!doctype html><html><head><meta charset=utf-8><title>{title}</title>\
<style>body{{font-family:system-ui,sans-serif;max-width:480px;margin:4rem auto;text-align:center}}</style>\
</head><body><h1>{title}</h1><p>{}</p><p>You can close this tab and go back to Desk.</p></body></html>",
        crate::formatting::html_escape(said)
    );
    (status, Html(body)).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_app_is_a_catalog_service_that_signs_in_on_one() {
        for app in &APPS {
            let c = catalog::find(app.connector).expect("in the catalog");
            assert_eq!(c.sign_in, catalog::SignIn::App, "{}", c.id);
            assert!(
                c.subs.contains(&app.identity),
                "{} keeps its identity",
                c.id
            );
            assert!(c.subs.contains(&"client_id"), "{} keeps its app", c.id);
        }
        for c in catalog::CATALOG
            .iter()
            .filter(|c| c.sign_in == catalog::SignIn::App)
        {
            assert!(of(c.id).is_some(), "{} has an app", c.id);
        }
    }

    #[test]
    fn the_redirect_is_this_hubs_loopback_callback_or_slacks_forwarding_page() {
        let s = Services::live();
        let redirect = |id: &str| of(id).unwrap().redirect("127.0.0.1:50111", &s);
        assert_eq!(
            redirect("google"),
            "http://127.0.0.1:50111/api/auth/google/callback"
        );
        assert_eq!(
            redirect("freeagent"),
            "http://localhost:50111/api/auth/freeagent/callback"
        );
        assert_eq!(redirect("slack"), format!("{SLACK_FORWARD}/50111"));
    }

    #[test]
    fn slacks_user_scopes_are_each_named() {
        let named: Vec<&str> = SLACK_USER_SCOPES.iter().map(|(_, scope)| *scope).collect();
        assert_eq!(named.join(","), SLACK_USER);
        assert!(sends(SLACK_USER));
        assert!(sends("chat:write im:write"));
        assert!(!sends("im:history,chat:write"));
        assert!(!sends(""));
        let slack = of("slack").unwrap();
        assert!(slack.missing(SLACK_USER).is_empty());
        assert_eq!(
            slack.missing("im:history,im:read,search:read,users:read"),
            [
                "group messages",
                "public channels",
                "private channels",
                "sending messages",
                "starting direct messages"
            ]
        );
        assert!(slack.shaped("1234567890.9876543210", &"a1".repeat(16)));
        assert!(!slack.shaped("1234567890", &"a1".repeat(16)));
    }

    #[test]
    fn an_apps_id_and_secret_are_checked_by_their_shape() {
        let google = of("google").unwrap();
        let id = format!(
            "123456789012-{}.apps.googleusercontent.com",
            "a1".repeat(16)
        );
        let secret = format!("GOCSPX-{}", "x".repeat(28));
        assert!(google.shaped(&id, &secret));
        assert!(!google.shaped("123", &secret));
        assert!(!google.shaped(&id, "not-a-secret"));
        let freeagent = of("freeagent").unwrap();
        assert!(freeagent.shaped("p0sIUgWBrTC8BOy5B-6bmA", "Zx9_kq2LmN4pR7sT1vW3yA"));
        assert!(!freeagent.shaped("short", "Zx9_kq2LmN4pR7sT1vW3yA"));
        assert!(!freeagent.shaped("p0sIUgWBrTC8BOy5B-6bmA", "has spaces in it, sixteen+"));
    }

    #[test]
    fn missing_google_scopes_are_named() {
        let google = of("google").unwrap();
        let all = "https://www.googleapis.com/auth/calendar https://www.googleapis.com/auth/drive https://mail.google.com/";
        assert!(google.missing(all).is_empty());
        assert_eq!(
            google.missing("https://www.googleapis.com/auth/calendar"),
            ["Drive", "Gmail"]
        );
        assert_eq!(
            google.lacking("sarah@example.com", "https://www.googleapis.com/auth/calendar https://www.googleapis.com/auth/drive").as_deref(),
            Some("Connected as sarah@example.com without Gmail. Approve it again and tick Gmail to add it.")
        );
        assert!(of("freeagent").unwrap().missing("").is_empty());
    }
}
