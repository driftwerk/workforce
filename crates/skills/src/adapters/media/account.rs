//! One account at a provider: its key and settings, read from the vault as
//! the caller on every call, and the requests made on it.
//!
//! A request that makes something costs money, so it is sent once. When the
//! answer doesn't say whether it was made (a timeout, a dropped connection,
//! a server error, a body that can't be read) that is what is reported
//! ([`Trouble::Unclear`]); nothing here sends it again.

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use eyre::{eyre, Result};
use futures::future::BoxFuture;
use reqwest::{Method, RequestBuilder, Response};
use serde_json::Value;
use workforce_agent::tools::RateLimitedError;
use workforce_agent::turn_journal::ToolCall;
use workforce_common::settings::SecretStore;

use super::download::Downloader;
use super::models::{told, Catalogue, Listed, Read};
use super::stage::Media;
use super::{scrub, Kind};
use crate::adapters::auth::{companion_for, field_paths, resolve_credential};
use crate::adapters::utils::{retry_after_secs, InstancePaths};

const READ_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_ERROR_CHARS: usize = 400;
const MAX_JSON_BYTES: usize = 32 * 1024 * 1024;
/// An answer that carries the files themselves, in base64.
const MAX_FILES_JSON_BYTES: usize = 192 * 1024 * 1024;

/// What tells one provider's connector from another's.
pub struct Service {
    /// Its tools' prefix and its place in the vault: `elevenlabs`.
    pub id: &'static str,
    pub name: &'static str,
    /// Where it is reached, by the word its `region` setting takes; the
    /// first when none is set. Never an address someone typed.
    pub hosts: &'static [(&'static str, &'static str)],
    /// What it makes, and the setting that holds the default model for it.
    pub makes: &'static [(&'static str, &'static str)],
    /// It serves (and bills) a model id it doesn't know as another one, so
    /// only an id on its list is ever sent.
    pub only_listed: bool,
    pub sign: fn(RequestBuilder, &str) -> RequestBuilder,
    /// Its models, read live.
    pub list: for<'a> fn(&'a Access) -> BoxFuture<'a, Result<Read>>,
    /// Whether the key works, with a call that costs nothing: whose or what
    /// kind of account it is.
    pub check: for<'a> fn(&'a Access) -> BoxFuture<'a, Result<String, Trouble>>,
}

impl Service {
    pub fn instance_paths(&self) -> InstancePaths {
        InstancePaths::new(
            &format!("skills/{}/workspaces/", self.id),
            "api_key",
            &format!("skills/{}/api_key", self.id),
        )
    }

    /// The setting that holds the default model for what `makes` names.
    pub fn model_field(&self, makes: &str) -> Option<&'static str> {
        self.makes
            .iter()
            .find(|(m, _)| *m == makes)
            .map(|(_, f)| *f)
    }

    /// The region of that name, and where it is reached.
    fn host(&self, region: Option<&str>) -> Result<(&'static str, &'static str)> {
        let Some(region) = region.map(str::trim).filter(|r| !r.is_empty()) else {
            return Ok(self.hosts[0]);
        };
        self.hosts
            .iter()
            .find(|(word, _)| word.eq_ignore_ascii_case(region))
            .copied()
            .ok_or_else(|| {
                let words: Vec<&str> = self.hosts.iter().map(|(w, _)| *w).collect();
                eyre!(
                    "{} has no region of that name: use {}",
                    self.name,
                    words.join(", ")
                )
            })
    }
}

/// How providers are reached: for real, or a test's fake one.
#[derive(Clone)]
pub struct Net {
    http: reqwest::Client,
    pub files: Downloader,
    lists: Arc<Catalogue>,
    fake: Option<String>,
}

impl Net {
    fn build(files: Downloader, lists: Arc<Catalogue>, fake: Option<String>) -> Result<Self> {
        // No redirects: a key sent in a header of its own would follow one
        // to another host.
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .user_agent("workforce")
            .build()
            .map_err(|e| eyre!("building the HTTP client: {e}"))?;
        Ok(Self {
            http,
            files,
            lists,
            fake,
        })
    }

    pub fn live() -> Result<Self> {
        static LIVE: OnceLock<Net> = OnceLock::new();
        if let Some(net) = LIVE.get() {
            return Ok(net.clone());
        }
        let net = Self::build(Downloader::public()?, Catalogue::shared(), None)?;
        Ok(LIVE.get_or_init(|| net).clone())
    }

    /// Every provider at `base`, a fake one on this computer.
    pub fn fake(base: &str) -> Result<Self> {
        let host = reqwest::Url::parse(base)?
            .host_str()
            .unwrap_or_default()
            .to_string();
        Self::build(
            Downloader::trusting(vec![host])?,
            Arc::default(),
            Some(base.trim_end_matches('/').to_string()),
        )
    }
}

/// Why a request came to nothing.
#[derive(Debug)]
pub enum Trouble {
    /// The provider refused it: nothing was made.
    Refused {
        status: u16,
        /// The provider's own word for it.
        code: Option<String>,
        message: String,
    },
    Limited(RateLimitedError),
    /// It never reached the provider.
    Unreached(String),
    /// Whether it was made, and charged for, isn't known.
    Unclear(String),
}

impl Trouble {
    /// What happened, in words for the person: with nothing an agent is to
    /// do about it.
    pub fn said(&self) -> String {
        match self {
            Trouble::Refused { message, .. } | Trouble::Unreached(message) => message.clone(),
            Trouble::Limited(e) => e.to_string(),
            Trouble::Unclear(why) => why.clone(),
        }
    }
}

impl std::fmt::Display for Trouble {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Trouble::Refused { message, .. } | Trouble::Unreached(message) => f.write_str(message),
            // Its source says the rest.
            Trouble::Limited(_) => f.write_str("Nothing was made"),
            Trouble::Unclear(why) => write!(
                f,
                "{why}. It may have been made and charged for, and the same request is refused \
                 for a day. Tell the person, and ask them before making it in other words"
            ),
        }
    }
}

impl std::error::Error for Trouble {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Trouble::Limited(e) => Some(e),
            _ => None,
        }
    }
}

/// What the one account is called that is a key kept under no name
/// ([`InstancePaths::names`]).
const UNNAMED: &str = "default";

/// A connected account, by name. It holds no key: [`Account::access`] reads
/// it as whoever is calling.
pub struct Account {
    pub service: &'static Service,
    pub name: String,
    store: Arc<dyn SecretStore>,
    net: Net,
}

impl Account {
    pub fn new(
        service: &'static Service,
        name: &str,
        store: Arc<dyn SecretStore>,
        net: Net,
    ) -> Self {
        Self {
            service,
            name: name.to_string(),
            store,
            net,
        }
    }

    /// The caller's key for this account and the settings kept beside it.
    ///
    /// Other connectors let a person's own unnamed key stand in for a shared
    /// account's. Here the account is what is charged, so a named one is
    /// only ever its own key and settings, and the unnamed key only
    /// [`UNNAMED`].
    pub fn access(&self) -> Result<Access> {
        let service = self.service;
        let paths = |field: &str| field_paths(service.id, "workspaces", &self.name, field);
        let store = self.store.as_ref();
        let (own, _) = paths("api_key");
        let unnamed = self.name == UNNAMED && store.get(&own).is_none();
        let at = |field: &str| {
            let (own, flat) = paths(field);
            if unnamed {
                flat
            } else {
                own
            }
        };
        let kept = at("api_key");
        let key = resolve_credential(store, &kept, &kept).ok_or_else(|| {
            eyre!(
                "{} account '{}' has no key. Add it in Settings, or set {own}.",
                service.name,
                self.name
            )
        })?;
        let beside = |field: &str| {
            let kept = at(field);
            companion_for(store, &key, &kept, &kept)
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        let defaults = service
            .makes
            .iter()
            .filter_map(|(makes, field)| Some((*makes, beside(field)?)))
            .collect();
        let region = beside("region");
        let mut access = Access::given(service, &key.value, region.as_deref(), self.net.clone())?;
        access.defaults = defaults;
        access.account = self.name.clone();
        Ok(access)
    }
}

/// A key in hand, for one call.
pub struct Access {
    pub service: &'static Service,
    pub account: String,
    pub net: Net,
    key: String,
    region: &'static str,
    base: String,
    defaults: BTreeMap<&'static str, String>,
}

impl Access {
    /// A key someone is connecting now, before it is kept.
    pub fn given(
        service: &'static Service,
        key: &str,
        region: Option<&str>,
        net: Net,
    ) -> Result<Self> {
        let key = key.trim();
        if key.is_empty() || key.chars().any(|c| c.is_control() || c.is_whitespace()) {
            return Err(eyre!("That isn't a {} API key", service.name));
        }
        let (region, host) = service.host(region)?;
        Ok(Self {
            service,
            account: String::new(),
            key: key.to_string(),
            region,
            base: net.fake.clone().unwrap_or_else(|| host.to_string()),
            net,
            defaults: BTreeMap::new(),
        })
    }

    /// Reached in `region` instead of the account's own, for a job started
    /// there before the account's setting changed.
    pub fn in_region(mut self, region: &str) -> Result<Self> {
        let (region, host) = self.service.host(Some(region))?;
        self.region = region;
        if self.net.fake.is_none() {
            self.base = host.to_string();
        }
        Ok(self)
    }

    /// `text` without the key, should the provider quote it back.
    pub fn hidden(&self, text: &str) -> String {
        scrub(text, &[&self.key])
    }

    /// The word for where the account is reached.
    pub fn region(&self) -> &'static str {
        self.region
    }

    /// A digest of the key, which tells whether it changed and nothing else.
    pub fn key_print(&self) -> String {
        super::ledger::print_of(&[self.service.id, &self.key], &Value::Null)
    }

    /// With the default models `kept` holds, by the setting's name.
    pub fn with_defaults(mut self, kept: impl Fn(&str) -> Option<String>) -> Self {
        self.defaults = self
            .service
            .makes
            .iter()
            .filter_map(|(makes, field)| Some((*makes, kept(field)?)))
            .collect();
        self
    }

    /// The model kept as this account's default for what `makes` names.
    pub fn default_model(&self, makes: &str) -> Option<&str> {
        self.defaults.get(makes).map(String::as_str)
    }

    /// This provider's models as the account sees them now.
    pub async fn models(&self, refresh: bool) -> Result<Listed> {
        self.net
            .lists
            .read((self.service.id, &self.base, &self.key), refresh, || {
                (self.service.list)(self)
            })
            .await
    }

    /// Something the provider publishes for anyone, kept like a list.
    pub async fn published<F>(&self, what: &str, refresh: bool, read: F) -> Result<Listed>
    where
        F: std::future::Future<Output = Result<Read>>,
    {
        self.net
            .lists
            .read((self.service.id, &self.base, what), refresh, || read)
            .await
    }

    /// The model a call that makes `makes` uses: the one `asked` for, else
    /// the account's default. With neither, the call is refused with the
    /// ones there are, before anything is paid for.
    pub async fn choose(&self, makes: &str, asked: Option<&str>) -> Result<String> {
        let name = self.service.name;
        let asked = asked.map(str::trim).filter(|m| !m.is_empty());
        let Some(id) = asked.or_else(|| self.default_model(makes)) else {
            let listed = self.models(false).await?;
            return Err(eyre!(
                "No default {makes} model is chosen for {name} account '{}', so nothing was \
                 made. Pass `model`: {} The person can keep a default in the account's settings.",
                self.account,
                self.ids(&listed, makes)
            ));
        };
        if !self.service.only_listed {
            return Ok(id.to_string());
        }
        // Read now, and never from an earlier list: one retired since would
        // be billed as another.
        match self.models(true).await {
            Ok(l) if l.stale.is_some() => Err(eyre!(
                "{name}'s list of models couldn't be read just now to check '{id}', and it bills \
                 an unknown one as another, so nothing was sent. Try again in a while."
            )),
            Ok(l) if l.models.iter().any(|m| m.id == id && m.makes(makes)) => Ok(id.to_string()),
            Ok(l) => Err(eyre!(
                "{name} has no {makes} model '{id}' now, and would bill it as another one, so \
                 nothing was sent. Its models: {}",
                self.ids(&l, makes)
            )),
            Err(e) => Err(e.wrap_err(format!(
                "{name}'s list of models couldn't be read to check '{id}', and it bills an \
                 unknown one as another, so nothing was sent"
            ))),
        }
    }

    /// The models `listed` that make `makes`, as an agent is told them.
    fn ids(&self, listed: &Listed, makes: &str) -> String {
        let ids: Vec<String> = listed
            .models
            .iter()
            .filter(|m| m.makes(makes))
            .map(|m| told(&m.id, self.service.id))
            .collect();
        match ids.is_empty() {
            true => format!("none listed ({}).", listed.notes.join(" ")),
            false => format!("{}.", ids.join(", ")),
        }
    }

    /// A request to `path` at the provider, signed.
    pub fn request(&self, method: Method, path: &str) -> RequestBuilder {
        let request = self
            .net
            .http
            .request(method, format!("{}{path}", self.base));
        (self.service.sign)(request, &self.key)
    }

    /// A request to `path` with no key, for what the provider publishes.
    pub fn unsigned(&self, path: &str) -> RequestBuilder {
        self.net.http.get(format!("{}{path}", self.base))
    }

    /// Sends a request that only reads, and takes its JSON.
    pub async fn read(&self, request: RequestBuilder) -> Result<Value, Trouble> {
        let unread = |why: String| Trouble::Unreached(format!("{}: {why}", self.service.name));
        let response = request
            .timeout(READ_TIMEOUT)
            .send()
            .await
            .map_err(|e| unread(format!("couldn't be reached ({})", reach(&e))))?;
        let bytes = body(self.settled(response, false).await?, MAX_JSON_BYTES)
            .await
            .map_err(unread)?;
        serde_json::from_slice(&bytes).map_err(|_| unread("its answer couldn't be read".into()))
    }

    /// Refuses when whoever made the call would stop waiting before `needed`
    /// is up, as what is made then may reach no one. Asked before anything
    /// is sent.
    pub fn waits(&self, needed: Duration) -> Result<(), Trouble> {
        let left = ToolCall::current().and_then(|call| call.time_left());
        match left {
            Some(left) if left < needed => Err(Trouble::Unreached(format!(
                "{} can take up to {} minutes over this, and this call would be given up on \
                 before then, so nothing was sent or charged for. Ask for it in an ordinary \
                 conversation with the agent.",
                self.service.name,
                needed.as_secs() / 60
            ))),
            _ => Ok(()),
        }
    }

    /// Sends a request that costs money, once; and not at all when the
    /// caller doesn't wait `patience` ([`Self::waits`]).
    pub async fn make(
        &self,
        request: RequestBuilder,
        patience: Duration,
    ) -> Result<Response, Trouble> {
        let name = self.service.name;
        self.waits(patience)?;
        let response = request.timeout(patience).send().await.map_err(|e| {
            match e.is_connect() || e.is_builder() {
                true => Trouble::Unreached(format!(
                    "{name} couldn't be reached ({}), so nothing was made",
                    reach(&e)
                )),
                false => Trouble::Unclear(format!("{name} didn't answer ({})", reach(&e))),
            }
        })?;
        self.settled(response, true).await
    }

    /// [`Self::make`] where the answer is the file itself: it, and the
    /// answer's headers.
    pub async fn make_file(
        &self,
        request: RequestBuilder,
        patience: Duration,
        kind: Kind,
    ) -> Result<(Media, reqwest::header::HeaderMap), Trouble> {
        let name = self.service.name;
        let response = self.make(request, patience).await?;
        let headers = response.headers().clone();
        let bytes = body(response, kind.max_bytes())
            .await
            .map_err(|why| Trouble::Unclear(format!("{name}: {why}")))?;
        let mime = kind
            .check(&bytes)
            .map_err(|e| Trouble::Unclear(format!("{name}: {e}")))?;
        Ok((Media { bytes, mime }, headers))
    }

    /// [`Self::make`] where the answer is JSON.
    pub async fn make_json(
        &self,
        request: RequestBuilder,
        patience: Duration,
    ) -> Result<Value, Trouble> {
        let name = self.service.name;
        let response = self.make(request, patience).await?;
        let bytes = body(response, MAX_FILES_JSON_BYTES)
            .await
            .map_err(|why| Trouble::Unclear(format!("{name}: {why}")))?;
        serde_json::from_slice(&bytes)
            .map_err(|_| Trouble::Unclear(format!("{name}: its answer couldn't be read")))
    }

    /// `response` when it is a success; `paid` says a server error leaves
    /// open whether something was made.
    async fn settled(&self, response: Response, paid: bool) -> Result<Response, Trouble> {
        let status = response.status();
        if status.is_success() {
            return Ok(response);
        }
        let name = self.service.name;
        let retry = retry_after_secs(response.headers());
        let text = body(response, 256 * 1024).await.unwrap_or_default();
        let (code, said) = said(&text);
        let said: String = self.hidden(&said).chars().take(MAX_ERROR_CHARS).collect();
        let message = match status.as_u16() {
            // A key being connected has no account yet.
            401 if self.account.is_empty() => format!("{name} refused the key: {said}"),
            401 => format!(
                "{name} refused the key of account '{}': {said}",
                self.account
            ),
            402 => format!("{name} says the account has no credit left: {said}"),
            _ => format!("{name} refused this ({}): {said}", status.as_u16()),
        };
        Err(match status.as_u16() {
            // A limit the person set there, which waiting doesn't lift.
            429 if code.as_deref() == Some("SetLimitExceeded") => Trouble::Refused {
                status: 429,
                code,
                message,
            },
            429 => Trouble::Limited(RateLimitedError::new(
                format!("{name} is limiting this account: {said}"),
                retry,
            )),
            408 | 500.. if paid => Trouble::Unclear(format!(
                "{name} answered with an error ({})",
                status.as_u16()
            )),
            // A redirect, which is never followed with a key.
            300..=399 if paid => {
                Trouble::Unclear(format!("{name} answered with a redirect, not a result"))
            }
            status => Trouble::Refused {
                status,
                code,
                message,
            },
        })
    }
}

/// A response's body, up to `max` bytes, counted as they arrive.
async fn body(mut response: Response, max: usize) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) if bytes.len() + chunk.len() > max => {
                return Err(format!("its answer is over {} MB", max / (1024 * 1024)))
            }
            Ok(Some(chunk)) => bytes.extend_from_slice(&chunk),
            Ok(None) => return Ok(bytes),
            Err(e) => return Err(format!("its answer broke off ({})", reach(&e))),
        }
    }
}

/// Why a request failed, without its address.
fn reach(e: &reqwest::Error) -> &'static str {
    match () {
        _ if e.is_timeout() => "it took too long",
        _ if e.is_connect() => "no connection",
        _ => "the connection failed",
    }
}

/// A provider's own code and words for an error: `{message}`,
/// `{error: {code, message}}`, `{detail: {code, message}}` or
/// `{detail: [{msg}]}`.
fn said(body: &[u8]) -> (Option<String>, String) {
    let Ok(v) = serde_json::from_slice::<Value>(body) else {
        return (None, "no reason given".into());
    };
    let at = [&v["detail"], &v["error"], &v]
        .into_iter()
        .find(|v| !v.is_null())
        .cloned()
        .unwrap_or_default();
    let at = match &at {
        Value::Array(all) => all.first().cloned().unwrap_or_default(),
        _ => at,
    };
    let word = |key: &str| at[key].as_str().filter(|s| !s.is_empty());
    let mut message = word("message")
        .or_else(|| word("msg"))
        .or_else(|| at.as_str())
        .unwrap_or("no reason given")
        .to_string();
    if let Some(better) = at["data"]["prompt_suggestion"].as_str() {
        message.push_str(&format!(" It suggests this prompt instead: {better}"));
    }
    let code = word("code").or_else(|| word("status"));
    (code.map(str::to_string), message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_providers_words_are_found_in_each_shape_they_come_in() {
        for (body, code, message) in [
            (
                r#"{"status":402,"message":"no balance"}"#,
                None,
                "no balance",
            ),
            (
                r#"{"error":{"code":"ModelNotOpen","message":"open it"}}"#,
                Some("ModelNotOpen"),
                "open it",
            ),
            (
                r#"{"detail":{"code":"invalid_api_key","message":"bad key"}}"#,
                Some("invalid_api_key"),
                "bad key",
            ),
            (
                r#"{"detail":[{"loc":["body"],"msg":"field required"}]}"#,
                None,
                "field required",
            ),
            (r#"{"detail":"nope"}"#, None, "nope"),
            ("<html>", None, "no reason given"),
        ] {
            let (c, m) = said(body.as_bytes());
            assert_eq!((c.as_deref(), m.as_str()), (code, message), "{body}");
        }
    }
}
