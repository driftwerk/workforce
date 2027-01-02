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

// How much of an answer is cleaned is limited. What is past a limit is left
// out, never passed through uncleaned, and no string is cut first: half a
// secret isn't known for one.

/// The most bytes cleaned: of one text, and of an error's `data` altogether.
/// Well over what [`SAID_MAX`] characters can keep, as cleaning shortens.
pub(crate) const CLEAN_BYTES_MAX: usize = 64 * 1024;
/// The most values of an error's `data` cleaned. Each takes at least a
/// character of its JSON text, so about as many as could be kept.
const DATA_VALUES_MAX: usize = SAID_MAX;
/// What stands where a text was too long to clean.
pub(crate) const LEFT_OUT: &str = "[LEFT OUT: TOO LONG]";

#[cfg(test)]
thread_local! {
    /// How many texts were cleaned on this thread, and their bytes.
    static CLEANED: std::cell::Cell<(usize, usize)> = const { std::cell::Cell::new((0, 0)) };
}

/// What is left of the limits on one `data`.
struct Room {
    values: usize,
    bytes: usize,
}

/// Cleans the text of one answer: the credential its request carried goes
/// whatever its shape, then every known secret format, then the text is cut
/// to [`SAID_MAX`]. A text over [`CLEAN_BYTES_MAX`] is left out whole.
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
        if text.len() > CLEAN_BYTES_MAX {
            return LEFT_OUT.to_string();
        }
        #[cfg(test)]
        CLEANED.with(|cleaned| {
            let (texts, bytes) = cleaned.get();
            cleaned.set((texts + 1, bytes + text.len()));
        });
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
        let mut room = Room {
            values: DATA_VALUES_MAX,
            bytes: CLEAN_BYTES_MAX,
        };
        let value = self.redact_json(value, &mut room).unwrap_or_default();
        let text = value.to_string();
        if text.chars().count() <= SAID_MAX {
            value
        } else {
            Value::String(text.chars().take(SAID_MAX).collect())
        }
    }

    /// Each string on its own, as JSON's escapes can hide a secret's edges.
    /// `None` once `room` holds no more values: the caller stops there.
    fn redact_json(&self, value: Value, room: &mut Room) -> Option<Value> {
        room.values = room.values.checked_sub(1)?;
        Some(match value {
            Value::String(text) => Value::String(self.redact_within(&text, room)),
            Value::Array(items) => items
                .into_iter()
                .map_while(|v| self.redact_json(v, room))
                .collect(),
            Value::Object(fields) => Value::Object(
                fields
                    .into_iter()
                    .map_while(|(key, v)| {
                        // The key first: it spends the room before its value.
                        let key = (room.values > 0).then(|| self.redact_within(&key, room))?;
                        Some((key, self.redact_json(v, room)?))
                    })
                    .collect(),
            ),
            other => other,
        })
    }

    /// `text` cleaned, or left out when it is longer than the bytes left.
    fn redact_within(&self, text: &str, room: &mut Room) -> String {
        match room.bytes.checked_sub(text.len()) {
            Some(left) => {
                room.bytes = left;
                self.redact(text)
            }
            None => LEFT_OUT.to_string(),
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

    /// `work`'s result, and how many texts and bytes it cleaned.
    fn counted<T>(work: impl FnOnce() -> T) -> (T, usize, usize) {
        CLEANED.with(|cleaned| cleaned.set((0, 0)));
        let result = work();
        let (texts, bytes) = CLEANED.with(std::cell::Cell::get);
        (result, texts, bytes)
    }

    #[test]
    fn many_tiny_strings_are_cleaned_only_up_to_a_limit() {
        let data = Value::Array(vec![json!("a"); 20_000]);
        let start: String = data.to_string().chars().take(SAID_MAX).collect();
        let (cleaned, texts, _) = counted(|| said("Bearer made-up~opaque~0001").clean_json(data));
        assert!(texts <= DATA_VALUES_MAX, "{texts}");
        // What is kept is what cleaning all of it would have kept.
        assert_eq!(cleaned, Value::String(start));
    }

    #[test]
    fn deeply_nested_data_is_cleaned_only_up_to_a_limit() {
        // Nested about as deeply as a parsed answer can be.
        let mut chain = json!("a");
        for _ in 0..100 {
            chain = json!([chain]);
        }
        let data = Value::Array(vec![chain; 3_000]);
        let (cleaned, texts, _) = counted(|| said("Bearer made-up~opaque~0001").clean_json(data));
        assert!(texts <= DATA_VALUES_MAX / 100, "{texts}");
        assert_eq!(cleaned.as_str().unwrap().chars().count(), SAID_MAX);
    }

    #[test]
    fn many_small_fields_are_cleaned_only_up_to_a_limit() {
        let fields = (0..20_000).map(|i| (format!("{i:05}"), json!(0)));
        let data = Value::Object(fields.collect());
        let (_, texts, _) = counted(|| said("Bearer made-up~opaque~0001").clean_json(data));
        assert!(texts <= DATA_VALUES_MAX, "{texts}");
    }

    #[test]
    fn long_strings_and_keys_are_cleaned_only_up_to_a_limit() {
        let text = "y".repeat(1_000);
        let fields = (0..500).map(|i| (format!("{i:03}{text}"), json!(text.clone())));
        let data = Value::Object(fields.collect());
        let (_, _, bytes) = counted(|| said("Bearer made-up~opaque~0001").clean_json(data));
        assert!(bytes <= CLEAN_BYTES_MAX, "{bytes}");

        let huge = "y".repeat(CLEAN_BYTES_MAX + 1);
        let said = said("Bearer made-up~opaque~0001");
        let (cleaned, texts, _) = counted(|| (said.clean(&huge), said.clean_json(json!(huge))));
        assert_eq!(texts, 0);
        assert_eq!(cleaned, (LEFT_OUT.to_string(), json!(LEFT_OUT)));
    }

    #[test]
    fn a_text_too_long_to_clean_leaves_the_rest_of_the_data() {
        let data = json!({"a": "y".repeat(CLEAN_BYTES_MAX), "b": "kept"});
        let cleaned = said("Bearer made-up~opaque~0001").clean_json(data);
        assert_eq!(cleaned, json!({"a": LEFT_OUT, "b": "kept"}));
    }

    #[test]
    fn no_credential_shows_before_across_or_after_a_limit() {
        // One of no known format, as the request carried it, and one known by
        // its format alone. Both are made up.
        let known = format!("wfr_{}", "a1B2".repeat(10));
        let said = said("Bearer made-up~opaque~0001");
        // Read before the cut, which would hide most of what is kept.
        let walked = |data: Value| {
            let mut room = Room {
                values: DATA_VALUES_MAX,
                bytes: CLEAN_BYTES_MAX,
            };
            said.redact_json(data, &mut room)
                .unwrap_or_default()
                .to_string()
        };
        for token in [TOKEN, known.as_str()] {
            let part = &token[..8];
            let around = |limit: usize| {
                [
                    limit - token.len() - 1,
                    limit - token.len(),
                    limit - token.len() / 2,
                    limit,
                    limit + 1,
                ]
            };
            // In one text, at the cut and at the most that is cleaned.
            for before in around(SAID_MAX).into_iter().chain(around(CLEAN_BYTES_MAX)) {
                let text = format!("{} {token}", "x".repeat(before - 1));
                for cleaned in [
                    said.redact(&text),
                    said.clean(&text),
                    walked(json!(text)),
                    walked(json!({ text.as_str(): 1 })),
                ] {
                    assert!(!cleaned.contains(part), "{before}");
                }
            }
            // After another string has used most of the bytes.
            for before in around(CLEAN_BYTES_MAX) {
                let data = json!(["x".repeat(before), token, { token: token }]);
                assert!(!walked(data).contains(part), "{before}");
            }
            // At the most values that are cleaned.
            for before in DATA_VALUES_MAX - 4..=DATA_VALUES_MAX + 1 {
                let mut items = vec![json!(0); before];
                items.extend([json!(token), json!({ token: token })]);
                assert!(!walked(Value::Array(items)).contains(part), "{before}");
            }
        }
    }
}
