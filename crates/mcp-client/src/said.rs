//! What a server said, made fit for an error or a log line.

use std::fmt;

use reqwest::header::{HeaderMap, AUTHORIZATION};
use serde_json::Value;
use workforce_common::redact::redact_secrets;

use crate::error::McpError;
use crate::jsonrpc::ErrorEnvelope;
use crate::types::InitializeResult;

/// The most characters of a server's own words an error keeps.
const SAID_MAX: usize = 2000;
const REDACTED: &str = "[REDACTED CREDENTIAL]";

/// Cleans the text of one answer: the credential its request carried goes
/// whatever its shape, then every known secret format, then the text is cut
/// to [`SAID_MAX`].
pub(crate) struct Said {
    credential: Option<String>,
}

/// Never shows the credential.
impl fmt::Debug for Said {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Said")
    }
}

impl Said {
    /// For the answer to a request sent with `headers`.
    pub fn to(headers: &HeaderMap) -> Self {
        let credential = headers.get(AUTHORIZATION).and_then(|value| {
            let value = String::from_utf8_lossy(value.as_bytes());
            // Without its scheme: a server may repeat the token alone.
            let token = value
                .split_once(' ')
                .map_or(&*value, |(_, token)| token)
                .trim();
            (!token.is_empty()).then(|| token.to_string())
        });
        Self { credential }
    }

    pub fn clean(&self, text: &str) -> String {
        // Cut last: half a secret isn't known for one.
        self.redact(text).chars().take(SAID_MAX).collect()
    }

    fn redact(&self, text: &str) -> String {
        match &self.credential {
            Some(credential) => redact_secrets(&text.replace(credential.as_str(), REDACTED)),
            None => redact_secrets(text),
        }
    }

    /// The JSON-RPC error a server answered with.
    pub fn server_error(&self, error: ErrorEnvelope) -> McpError {
        McpError::ServerError {
            code: error.code,
            message: self.clean(&error.message),
            data: error.data.map(|data| self.clean_json(data)),
        }
    }

    /// How the server described itself, as callers log and show it.
    pub fn introduction(&self, mut result: InitializeResult) -> InitializeResult {
        result.protocol_version = self.clean(&result.protocol_version);
        if let Some(info) = &mut result.server_info {
            info.name = self.clean(&info.name);
            info.version = info.version.as_deref().map(|v| self.clean(v));
        }
        result
    }

    /// `value` with its keys and strings cleaned, or the start of its JSON
    /// text when it is too long to keep.
    fn clean_json(&self, value: Value) -> Value {
        let value = self.redact_json(value);
        let text = value.to_string();
        if text.chars().count() <= SAID_MAX {
            value
        } else {
            Value::String(text.chars().take(SAID_MAX).collect())
        }
    }

    /// Each string on its own, as JSON's escapes can hide a secret's edges.
    fn redact_json(&self, value: Value) -> Value {
        match value {
            Value::String(text) => Value::String(self.redact(&text)),
            Value::Array(items) => items.into_iter().map(|v| self.redact_json(v)).collect(),
            Value::Object(fields) => fields
                .into_iter()
                .map(|(key, v)| (self.redact(&key), self.redact_json(v)))
                .collect(),
            other => other,
        }
    }

    /// A limit's violation, which quotes the tool's name.
    pub fn violation(&self, error: McpError) -> McpError {
        match error {
            McpError::SchemaViolation(message) => McpError::SchemaViolation(self.clean(&message)),
            other => other,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::header::HeaderValue;
    use serde_json::json;

    const TOKEN: &str = "made-up~opaque~0001";

    fn said(authorization: &'static str) -> Said {
        let mut headers = HeaderMap::new();
        headers.insert(AUTHORIZATION, HeaderValue::from_static(authorization));
        Said::to(&headers)
    }

    #[test]
    fn the_credential_goes_with_or_without_its_scheme() {
        for authorization in ["Bearer made-up~opaque~0001", "made-up~opaque~0001"] {
            let said = said(authorization);
            for text in [
                format!("no access for {TOKEN}."),
                format!("no access for Bearer {TOKEN}."),
            ] {
                let cleaned = said.clean(&text);
                assert!(!cleaned.contains(TOKEN), "{cleaned}");
                assert!(cleaned.starts_with("no access for "), "{cleaned}");
            }
            assert!(!format!("{said:?}").contains(TOKEN));
        }
    }

    #[test]
    fn an_empty_credential_cleans_nothing() {
        let text = "send a Bearer token";
        assert_eq!(said("Bearer ").clean(text), text);
    }

    #[test]
    fn ordinary_words_stay_as_they_are() {
        let text = "project `web` was not found (404)";
        assert_eq!(said("Bearer made-up~opaque~0001").clean(text), text);
        assert_eq!(Said::to(&HeaderMap::new()).clean(text), text);
    }

    #[test]
    fn a_cut_leaves_no_part_of_the_credential() {
        let text = format!("{}{TOKEN}", "x".repeat(SAID_MAX - 5));
        let cleaned = said("Bearer made-up~opaque~0001").clean(&text);
        assert_eq!(cleaned.chars().count(), SAID_MAX);
        assert!(!cleaned.contains("made"), "{cleaned}");
    }

    #[test]
    fn json_is_cleaned_in_keys_and_at_any_depth_and_cut() {
        let said = said("Bearer made-up~opaque~0001");
        let plain = json!({"field": "name", "allowed": [1, 2]});
        assert_eq!(said.clean_json(plain.clone()), plain);

        const OTHER: &str = "made0up0made0up0made0up0";
        let beside = said.clean_json(json!({"log": format!("failed\ntoken={OTHER}")}));
        assert!(!beside.to_string().contains(OTHER), "{beside}");
        assert!(beside["log"].as_str().unwrap().starts_with("failed\n"));

        let mut deep = json!({ TOKEN: TOKEN });
        for _ in 0..40 {
            deep = json!([deep]);
        }
        assert!(!said.clean_json(deep).to_string().contains(TOKEN));

        let long = said.clean_json(json!("é".repeat(SAID_MAX * 2)));
        assert_eq!(long.as_str().unwrap().chars().count(), SAID_MAX);
    }
}
