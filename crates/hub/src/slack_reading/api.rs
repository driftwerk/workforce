//! Slack's Web API, reached as the person with their own token: one call
//! of a method, a read or a post, and what came of it. Tests use a fake in
//! its place.

use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;

/// How long Slack is left alone after it limited a call that said no wait.
pub const DEFAULT_WAIT: Duration = Duration::from_secs(30);

/// Why a call of Slack's gave nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failed {
    /// Slack limited the call: none is made again before this has passed.
    Limited(Duration),
    /// Slack answered with an error of its own (`not_in_channel`).
    Said(String),
    /// Slack couldn't be reached, or answered in a way that doesn't read.
    Unreachable,
}

impl Failed {
    /// The words the person reads.
    pub fn words(&self, workspace: &str) -> String {
        match self {
            Self::Limited(wait) => format!(
                "Slack asked Desk to slow down in {workspace}: it reads there again in {} seconds.",
                wait.as_secs().max(1)
            ),
            Self::Said(error) => match error.as_str() {
                "invalid_auth" | "not_authed" | "token_revoked" | "token_expired"
                | "account_inactive" => format!(
                    "{workspace} signed Desk out. Approve it again in Settings → Connections → Slack."
                ),
                "missing_scope" => format!(
                    "Desk's sign-in to {workspace} doesn't allow that read. Approve it again in Settings → Connections → Slack."
                ),
                "channel_not_found" | "not_in_channel" => {
                    format!("You aren't in that conversation in {workspace}.")
                }
                "thread_not_found" | "message_not_found" => {
                    format!("That message isn't in {workspace} any more.")
                }
                "paid_only" | "paid_teams_only" => {
                    format!("Slack searches {workspace} only on a paid plan.")
                }
                other => format!("Slack refused the read in {workspace} ({other})."),
            },
            Self::Unreachable => format!("Slack couldn't be reached for {workspace}."),
        }
    }
}

/// Slack's Web API.
#[async_trait]
pub trait SlackApi: Send + Sync {
    /// Method `method` with `query`, as the owner of `token`: Slack's answer
    /// when it is `ok`.
    async fn call(
        &self,
        token: &str,
        method: &str,
        query: &[(&str, String)],
    ) -> Result<Value, Failed>;

    /// Method `method` with the JSON `body`, as the owner of `token`: a
    /// write, whose text is too long for a query.
    async fn post(&self, token: &str, method: &str, body: &Value) -> Result<Value, Failed>;
}

/// Slack itself, over HTTP.
pub struct HttpSlack {
    http: reqwest::Client,
    base: String,
}

impl HttpSlack {
    pub fn new(base: impl Into<String>) -> Self {
        Self {
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(20))
                .user_agent("workforce-desk")
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap_or_default(),
            base: base.into(),
        }
    }

    pub fn live() -> Self {
        Self::new("https://slack.com/api")
    }
}

#[async_trait]
impl SlackApi for HttpSlack {
    async fn call(
        &self,
        token: &str,
        method: &str,
        query: &[(&str, String)],
    ) -> Result<Value, Failed> {
        answered(
            self.http
                .get(format!("{}/{method}", self.base))
                .bearer_auth(token)
                .query(query)
                .send()
                .await,
        )
        .await
    }

    async fn post(&self, token: &str, method: &str, body: &Value) -> Result<Value, Failed> {
        answered(
            self.http
                .post(format!("{}/{method}", self.base))
                .bearer_auth(token)
                .json(body)
                .send()
                .await,
        )
        .await
    }
}

/// What Slack's answer `sent` says: its body when `ok`, else why not.
async fn answered(sent: reqwest::Result<reqwest::Response>) -> Result<Value, Failed> {
    let answer = sent.map_err(|_| Failed::Unreachable)?;
    if answer.status() == reqwest::StatusCode::TOO_MANY_REQUESTS {
        let wait = workforce_skills::adapters::utils::retry_after_secs(answer.headers())
            .map_or(DEFAULT_WAIT, Duration::from_secs);
        return Err(Failed::Limited(wait));
    }
    let v: Value = answer.json().await.map_err(|_| Failed::Unreachable)?;
    match (v["ok"].as_bool(), v["error"].as_str()) {
        (Some(true), _) => Ok(v),
        (_, Some("ratelimited")) => Err(Failed::Limited(DEFAULT_WAIT)),
        (_, Some(error)) => Err(Failed::Said(error.to_string())),
        _ => Err(Failed::Unreachable),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{header, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn a_call_is_made_as_the_token_and_reads_slacks_answer() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/auth.test"))
            .and(header("authorization", "Bearer xoxp-1"))
            .and(query_param("a", "b"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"ok": true, "user_id": "U1"})),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/conversations.history"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"ok": false, "error": "not_in_channel"})),
            )
            .mount(&server)
            .await;
        let slack = HttpSlack::new(server.uri());
        let v = slack
            .call("xoxp-1", "auth.test", &[("a", "b".into())])
            .await
            .unwrap();
        assert_eq!(v["user_id"], "U1");
        assert_eq!(
            slack.call("xoxp-1", "conversations.history", &[]).await,
            Err(Failed::Said("not_in_channel".into()))
        );
    }

    #[tokio::test]
    async fn a_post_sends_its_body_as_json_as_the_token() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat.postMessage"))
            .and(header("authorization", "Bearer xoxp-1"))
            .and(wiremock::matchers::body_json(
                serde_json::json!({"channel": "C1", "text": "hi"}),
            ))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"ok": true, "ts": "1.2"})),
            )
            .mount(&server)
            .await;
        let slack = HttpSlack::new(server.uri());
        let v = slack
            .post(
                "xoxp-1",
                "chat.postMessage",
                &serde_json::json!({"channel": "C1", "text": "hi"}),
            )
            .await
            .unwrap();
        assert_eq!(v["ts"], "1.2");
        assert_eq!(
            slack
                .post("xoxp-1", "conversations.open", &serde_json::json!({}))
                .await,
            Err(Failed::Unreachable),
            "an unmatched call reads as no answer"
        );
    }

    #[tokio::test]
    async fn a_limited_call_says_how_long_slack_asked_to_wait() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/search.messages"))
            .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "17"))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/users.info"))
            .respond_with(ResponseTemplate::new(429))
            .mount(&server)
            .await;
        let slack = HttpSlack::new(server.uri());
        assert_eq!(
            slack.call("t", "search.messages", &[]).await,
            Err(Failed::Limited(Duration::from_secs(17)))
        );
        assert_eq!(
            slack.call("t", "users.info", &[]).await,
            Err(Failed::Limited(DEFAULT_WAIT))
        );
    }

    #[test]
    fn a_failure_is_said_in_words() {
        assert!(Failed::Said("token_revoked".into())
            .words("Acme")
            .contains("Approve it again"));
        assert!(Failed::Limited(Duration::from_secs(9))
            .words("Acme")
            .contains("9 seconds"));
    }
}
