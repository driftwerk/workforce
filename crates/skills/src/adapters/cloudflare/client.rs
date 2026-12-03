use std::sync::Arc;
use std::time::Duration;

use reqwest::header::{HeaderValue, AUTHORIZATION};
use reqwest::RequestBuilder;
use serde_json::{json, Value};
use workforce_common::settings::SecretStore;

use crate::adapters::auth::{
    companion_for, field_paths, resolve_credential, same_origin_redirects,
};
use crate::adapters::utils::retry_after_secs;
use CloudflareError::{Failed, Invalid, RateLimited, Refused};

pub const API: &str = "https://api.cloudflare.com/client/v4";
pub const MIN_PER_PAGE: u64 = 5;
pub const MAX_PER_PAGE: u64 = 50;
const DEFAULT_PER_PAGE: u64 = 20;
const TIMEOUT: Duration = Duration::from_secs(60);
const REFUSALS: [i64; 4] = [1000, 9106, 9109, 10000];
const MAX_MESSAGES_CHARS: usize = 1000;
const MAX_EXCERPT_CHARS: usize = 200;
const ACCOUNT_ID_SHAPE: &str = "A Cloudflare account ID is 32 hexadecimal characters (it is in the dashboard URL: dash.cloudflare.com/<account id>)";
const SET_ACCOUNT_ID: &str = "If this is an account-owned token, set the connection's account_id.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CloudflareError {
    Invalid(String),
    Refused(String),
    RateLimited {
        message: String,
        retry_after: Option<u64>,
    },
    Failed(String),
}

impl std::fmt::Display for CloudflareError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(m) | Self::Refused(m) | Self::Failed(m) => f.write_str(m),
            Self::RateLimited { message, .. } => f.write_str(message),
        }
    }
}

impl std::error::Error for CloudflareError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Owner {
    User,
    Account(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenStatus {
    pub id: String,
    pub status: String,
    pub expires_on: Option<String>,
    pub not_before: Option<String>,
    pub owner: Owner,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Page {
    pub result: Vec<Value>,
    pub page: u64,
    pub total_pages: u64,
    pub total_count: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Endpoint {
    User,
    Account(String),
    DiscoverAccount,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct VerifyOrder {
    first: Endpoint,
    fallback: Option<Endpoint>,
    ask_for_account: bool,
}

pub struct Connection {
    http: reqwest::Client,
    base: String,
    store: Arc<dyn SecretStore>,
    name: String,
}

impl Connection {
    pub fn new(store: Arc<dyn SecretStore>, name: &str, base: &str) -> eyre::Result<Self> {
        let http = reqwest::Client::builder()
            .redirect(same_origin_redirects())
            .timeout(TIMEOUT)
            .user_agent("workforce")
            .build()?;
        Ok(Self {
            http,
            base: base.to_string(),
            store,
            name: name.to_string(),
        })
    }

    pub fn session(&self) -> Result<Session, CloudflareError> {
        let store = self.store.as_ref();
        let (token_at, token_flat) = field_paths("cloudflare", "accounts", &self.name, "api_token");
        let token = resolve_credential(store, &token_at, &token_flat).ok_or_else(|| {
            Invalid(format!(
                "No Cloudflare token for connection `{}`: set {token_at}",
                self.name
            ))
        })?;
        let (id_at, id_flat) = field_paths("cloudflare", "accounts", &self.name, "account_id");
        let account_id = companion_for(store, &token, &id_at, &id_flat);
        Session::new(
            self.http.clone(),
            &self.base,
            &token.value,
            account_id.as_deref(),
        )
    }
}

#[derive(Clone)]
pub struct Session {
    http: reqwest::Client,
    base: String,
    auth: HeaderValue,
    account_id: Option<String>,
    order: VerifyOrder,
}

impl Session {
    pub fn new(
        http: reqwest::Client,
        base: &str,
        token: &str,
        account_id: Option<&str>,
    ) -> Result<Self, CloudflareError> {
        let token = token.trim();
        if token.is_empty() {
            return Err(Invalid("The Cloudflare token is empty".into()));
        }
        let mut auth = HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|_| Invalid("The Cloudflare token isn't a valid header value".into()))?;
        auth.set_sensitive(true);
        let account_id = account_id
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(account_tag)
            .transpose()?;
        Ok(Self {
            http,
            base: base.trim_end_matches('/').to_string(),
            auth,
            order: verify_order(token, account_id.as_deref()),
            account_id,
        })
    }

    pub fn account_id(&self) -> Option<&str> {
        self.account_id.as_deref()
    }

    pub async fn list(
        &self,
        path: &str,
        query: &[(&str, String)],
    ) -> Result<Page, CloudflareError> {
        self.send(self.http.get(self.url(path)).query(query))
            .await
            .and_then(page)
    }

    pub async fn graphql(&self, query: &str, variables: &Value) -> Result<Value, CloudflareError> {
        self.send(
            self.http
                .post(self.url("/graphql"))
                .json(&json!({ "query": query, "variables": variables })),
        )
        .await
    }

    pub async fn verify(&self) -> Result<TokenStatus, CloudflareError> {
        let first = self.verify_at(&self.order.first).await;
        let last = match (first, &self.order.fallback) {
            (Err(Refused(_)), Some(fallback)) => self.verify_at(fallback).await,
            (first, _) => first,
        };
        match last {
            Err(Refused(m)) if self.order.ask_for_account => Err(ask_for_account(m)),
            last => last,
        }
        .and_then(active)
    }

    async fn verify_at(&self, at: &Endpoint) -> Result<TokenStatus, CloudflareError> {
        let account = match at {
            Endpoint::User => None,
            Endpoint::Account(id) => Some(id.clone()),
            Endpoint::DiscoverAccount => Some(self.sole_account().await?),
        };
        let path = account.as_ref().map_or_else(
            || "/user/tokens/verify".to_string(),
            |id| format!("/accounts/{id}/tokens/verify"),
        );
        let body = self.send(self.http.get(self.url(&path))).await?;
        token_status(&body["result"], account)
    }

    async fn sole_account(&self) -> Result<String, CloudflareError> {
        let accounts = self
            .list("/accounts", &[("per_page", MIN_PER_PAGE.to_string())])
            .await
            .map_err(|e| match e {
                Refused(m) => ask_for_account(m),
                e => e,
            })?;
        match accounts.result.as_slice() {
            [one] => account_tag(one["id"].as_str().unwrap_or_default()),
            _ => Err(Invalid(
                "This is an account token: set account_id for the connection".into(),
            )),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    async fn send(&self, request: RequestBuilder) -> Result<Value, CloudflareError> {
        let response = request
            .header(AUTHORIZATION, self.auth.clone())
            .send()
            .await
            .map_err(unreachable)?;
        let status = response.status().as_u16();
        let retry_after = retry_after_secs(response.headers());
        let body = response.text().await.map_err(unreachable)?;
        outcome(status, retry_after, &body)
    }
}

pub fn account_tag(raw: &str) -> Result<String, CloudflareError> {
    let tag = raw.trim().to_ascii_lowercase();
    match tag.len() == 32 && tag.bytes().all(|b| b.is_ascii_hexdigit()) {
        true => Ok(tag),
        false => Err(Invalid(ACCOUNT_ID_SHAPE.into())),
    }
}

pub fn clamp_per_page(requested: Option<u64>) -> u64 {
    requested
        .filter(|n| *n > 0)
        .map_or(DEFAULT_PER_PAGE, |n| n.clamp(MIN_PER_PAGE, MAX_PER_PAGE))
}

pub(super) fn said(errors: &[Value]) -> Option<String> {
    let text = errors
        .iter()
        .filter_map(|e| {
            let message = e["message"].as_str()?.trim();
            let code = e["code"]
                .as_i64()
                .map(|c| format!("[{c}] "))
                .unwrap_or_default();
            let at = e["path"]
                .as_array()
                .filter(|path| !path.is_empty())
                .map(|path| {
                    let dotted: Vec<String> = path
                        .iter()
                        .map(|p| p.as_str().map_or_else(|| p.to_string(), str::to_string))
                        .collect();
                    format!(" (at {})", dotted.join("."))
                })
                .unwrap_or_default();
            let extension = e["extensions"]["code"]
                .as_str()
                .map(|c| format!(" [{c}]"))
                .unwrap_or_default();
            Some(format!("{code}{message}{at}{extension}"))
        })
        .collect::<Vec<_>>()
        .join("; ");
    (!text.is_empty()).then(|| text.chars().take(MAX_MESSAGES_CHARS).collect())
}

fn unreachable(e: reqwest::Error) -> CloudflareError {
    let kind = match (e.is_timeout(), e.is_connect()) {
        (true, _) => "timeout",
        (_, true) => "connect",
        _ => "other",
    };
    Failed(format!("Cloudflare couldn't be reached: {kind}"))
}

fn outcome(status: u16, retry_after: Option<u64>, body: &str) -> Result<Value, CloudflareError> {
    let parsed = serde_json::from_str::<Value>(body).ok();
    let errors = parsed
        .as_ref()
        .and_then(|b| b["errors"].as_array())
        .map(Vec::as_slice)
        .unwrap_or_default();
    let words = said(errors)
        .or_else(|| {
            let excerpt: String = body.trim().chars().take(MAX_EXCERPT_CHARS).collect();
            (!excerpt.is_empty()).then_some(excerpt)
        })
        .unwrap_or_else(|| "no reason given".to_string());
    let refused = matches!(status, 401 | 403)
        || errors
            .iter()
            .filter_map(|e| e["code"].as_i64())
            .any(|code| REFUSALS.contains(&code));
    match parsed {
        _ if status == 429 => Err(RateLimited {
            message: format!("Cloudflare rate limit: {words}"),
            retry_after,
        }),
        _ if refused => Err(Refused(words)),
        Some(body) if (200..300).contains(&status) && body["success"] != Value::Bool(false) => {
            Ok(body)
        }
        _ => Err(Failed(format!("Cloudflare answered {status}: {words}"))),
    }
}

fn page(mut body: Value) -> Result<Page, CloudflareError> {
    let Some(Value::Array(result)) = body.get_mut("result").map(Value::take) else {
        return Err(Failed("Cloudflare's answer held no list".into()));
    };
    let info = &body["result_info"];
    let count = |key: &str, otherwise: u64| info[key].as_u64().unwrap_or(otherwise);
    Ok(Page {
        page: count("page", 1),
        total_pages: count("total_pages", 1),
        total_count: count("total_count", result.len() as u64),
        result,
    })
}

fn verify_order(token: &str, account_id: Option<&str>) -> VerifyOrder {
    let account = account_id.map(|id| Endpoint::Account(id.to_string()));
    let only = |first| VerifyOrder {
        first,
        fallback: None,
        ask_for_account: false,
    };
    match (
        token.starts_with("cfut_"),
        token.starts_with("cfat_"),
        account,
    ) {
        (true, _, _) => only(Endpoint::User),
        (_, true, Some(account)) => only(account),
        (_, true, None) => only(Endpoint::DiscoverAccount),
        (_, _, Some(account)) => VerifyOrder {
            first: account,
            fallback: Some(Endpoint::User),
            ask_for_account: true,
        },
        (_, _, None) => VerifyOrder {
            ask_for_account: true,
            ..only(Endpoint::User)
        },
    }
}

fn token_status(result: &Value, account: Option<String>) -> Result<TokenStatus, CloudflareError> {
    let text = |key: &str| result[key].as_str().map(str::to_string);
    text("status")
        .map(|status| TokenStatus {
            id: text("id").unwrap_or_default(),
            status,
            expires_on: text("expires_on"),
            not_before: text("not_before"),
            owner: account.map_or(Owner::User, Owner::Account),
        })
        .ok_or_else(|| Failed("Cloudflare didn't say whether the token is active".into()))
}

fn ask_for_account(refusal: String) -> CloudflareError {
    Refused(format!(
        "{}. {SET_ACCOUNT_ID}",
        refusal.trim_end_matches('.')
    ))
}

fn active(status: TokenStatus) -> Result<TokenStatus, CloudflareError> {
    match status.status.as_str() {
        "active" => Ok(status),
        other => Err(Refused(format!("The Cloudflare token is {other}"))),
    }
}

#[cfg(test)]
mod tests;
