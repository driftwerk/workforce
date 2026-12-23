//! Shared `[[vault:<key>]]` resolver for credential fields.
//!
//! Unattended flows (scheduled jobs, workflows) don't have a Slack session,
//! so the `[[secret:<name>]]` marker cache used by interactive paths is
//! empty. To let those flows pull a credential into a credential field
//! without exposing it to the LLM, the agent emits a `[[vault:<key>]]`
//! marker which this resolver dereferences against the per-agent vault at
//! call time.
//!
//! Each caller chooses its own `vault_prefix` (e.g. `"browser_creds/"`,
//! `"obscura_creds/"`, `"http/endpoints/<name>/creds/"`) so credentials are
//! scoped to the skill or endpoint that earned them. Missing keys,
//! path-traversal attempts, and malformed markers all fail-closed — the call
//! returns one identical error so the agent gains no oracle for vault
//! membership; specifics go to operator tracing.
//!
//! Suitable only for credential-value fields (passwords, tokens), never for
//! selectors / paths / other metadata.

use std::sync::{Arc, LazyLock};

use eyre::{eyre, Result};
use regex::Regex;
use serde_json::Value;
use tracing::warn;
use workforce_common::settings::SecretStore;

pub const GENERIC_RESOLUTION_ERROR: &str =
    "vault marker resolution failed — see operator logs for details";

static VAULT_MARKER_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\[\[vault:([^\[\]\s]+)\]\]").expect("vault marker regex"));

static SAFE_KEY_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-zA-Z0-9_.\-/]+$").expect("safe key regex"));

/// Why a marker did not resolve. For operator logs only: a caller answers
/// with [`GENERIC_RESOLUTION_ERROR`] whichever it is.
#[derive(Debug, PartialEq, Eq)]
pub enum VaultRefRejection {
    MalformedKey { key: String, vault_prefix: String },
    Reserved,
    NotFound { path: String },
}

impl VaultRefRejection {
    pub fn audit(&self) {
        match self {
            Self::MalformedKey { key, vault_prefix } => warn!(
                target: "sentinel.audit",
                key = %key,
                vault_prefix = %vault_prefix,
                "vault marker rejected: malformed key"
            ),
            Self::Reserved => warn!(
                target: "sentinel.audit",
                "vault marker rejected: a Desk link or a personal key"
            ),
            Self::NotFound { path } => warn!(
                target: "sentinel.audit",
                path = %path,
                "vault marker rejected: entry not found"
            ),
        }
    }
}

/// Resolve every `[[vault:<key>]]` marker in `text` to the cleartext stored
/// at `<vault_prefix><key>` in `store`. Returns the input unchanged when no
/// markers are present. Every failure mode returns the same generic error.
pub fn resolve_vault_refs(
    text: &str,
    store: &Arc<dyn SecretStore>,
    vault_prefix: &str,
) -> Result<String> {
    try_resolve_vault_refs(text, store, vault_prefix).map_err(audited)
}

/// [`resolve_vault_refs`] without the audit line, for a caller that tries
/// several scopes and calls [`VaultRefRejection::audit`] only once all of
/// them have failed.
pub fn try_resolve_vault_refs(
    text: &str,
    store: &Arc<dyn SecretStore>,
    vault_prefix: &str,
) -> Result<String, VaultRefRejection> {
    if !text.contains("[[vault:") {
        return Ok(text.to_string());
    }
    let mut out = text.to_string();
    for caps in VAULT_MARKER_REGEX.captures_iter(text) {
        let whole = caps.get(0).expect("regex match").as_str();
        let key = caps.get(1).expect("regex group").as_str();
        let value = try_lookup_vault_key(key, store, vault_prefix)?;
        out = out.replace(whole, &value);
    }
    Ok(out)
}

/// Every `[[vault:<key>]]` marker in `text`, as (byte range, key).
///
/// For a caller that splices more than one marker grammar in a single pass
/// over the original string — see [`crate::security::credential_refs`].
pub(crate) fn vault_refs_spanned(text: &str) -> Vec<(std::ops::Range<usize>, String)> {
    if !text.contains("[[vault:") {
        return Vec::new();
    }
    VAULT_MARKER_REGEX
        .captures_iter(text)
        .map(|caps| {
            (
                caps.get(0).expect("regex match").range(),
                caps.get(1).expect("regex group").as_str().to_string(),
            )
        })
        .collect()
}

/// Dereference one vault key under `vault_prefix`. Malformed keys and misses
/// share [`GENERIC_RESOLUTION_ERROR`] so the agent gains no membership oracle.
pub(crate) fn lookup_vault_key(
    key: &str,
    store: &Arc<dyn SecretStore>,
    vault_prefix: &str,
) -> Result<String> {
    try_lookup_vault_key(key, store, vault_prefix).map_err(audited)
}

fn try_lookup_vault_key(
    key: &str,
    store: &Arc<dyn SecretStore>,
    vault_prefix: &str,
) -> Result<String, VaultRefRejection> {
    if !is_safe_key(key) {
        return Err(VaultRefRejection::MalformedKey {
            key: key.to_string(),
            vault_prefix: vault_prefix.to_string(),
        });
    }
    let path = format!("{vault_prefix}{key}");
    if workforce_common::vault_scope::is_desk_link(&path)
        || workforce_common::connector_binding::is_personal_secret(&path)
    {
        return Err(VaultRefRejection::Reserved);
    }
    store.get(&path).ok_or(VaultRefRejection::NotFound { path })
}

fn audited(rejection: VaultRefRejection) -> eyre::Report {
    rejection.audit();
    eyre!("{GENERIC_RESOLUTION_ERROR}")
}

/// Whether `text` contains at least one `[[vault:…]]` marker. Lets a caller
/// that forbids vault references (an ad-hoc request to an agent-chosen host)
/// reject them instead of transmitting the marker text verbatim.
pub fn contains_vault_ref(value: &Value) -> bool {
    match value {
        Value::String(s) => s.contains("[[vault:"),
        Value::Array(items) => items.iter().any(contains_vault_ref),
        Value::Object(map) => map.values().any(contains_vault_ref),
        _ => false,
    }
}

/// Resolve every `[[vault:<key>]]` marker in the string leaves of `value`.
///
/// Object keys are copied verbatim: a marker is only ever a credential
/// *value*, never a field name. Substitution is textual, so a leaf of exactly
/// `"[[vault:port]]"` yields the JSON string `"8080"` rather than the number —
/// inferring a type from a secret's contents would make the request shape
/// depend on the secret.
pub fn resolve_vault_refs_in_value(
    value: &Value,
    store: &Arc<dyn SecretStore>,
    vault_prefix: &str,
) -> Result<Value> {
    match value {
        Value::String(s) => resolve_vault_refs(s, store, vault_prefix).map(Value::String),
        Value::Array(items) => items
            .iter()
            .map(|item| resolve_vault_refs_in_value(item, store, vault_prefix))
            .collect::<Result<Vec<_>>>()
            .map(Value::Array),
        Value::Object(map) => map
            .iter()
            .map(|(key, item)| {
                resolve_vault_refs_in_value(item, store, vault_prefix)
                    .map(|resolved| (key.clone(), resolved))
            })
            .collect::<Result<serde_json::Map<_, _>>>()
            .map(Value::Object),
        other => Ok(other.clone()),
    }
}

fn is_safe_key(key: &str) -> bool {
    if key.is_empty()
        || key.starts_with('/')
        || key.starts_with('.')
        || key.ends_with('/')
        || key.contains("..")
        || key.contains("//")
    {
        return false;
    }
    SAFE_KEY_REGEX.is_match(key)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Mutex;

    #[derive(Default)]
    struct StubStore(Mutex<HashMap<String, String>>);

    impl StubStore {
        fn with(entries: &[(&str, &str)]) -> Arc<dyn SecretStore> {
            let store = StubStore::default();
            for (k, v) in entries {
                store
                    .0
                    .lock()
                    .unwrap()
                    .insert((*k).to_string(), (*v).to_string());
            }
            Arc::new(store)
        }
    }

    impl SecretStore for StubStore {
        fn get(&self, path: &str) -> Option<String> {
            self.0.lock().unwrap().get(path).cloned()
        }
        fn set(&self, _: &str, _: &str) -> eyre::Result<()> {
            unreachable!("tests do not write")
        }
        fn delete(&self, _: &str) -> eyre::Result<bool> {
            unreachable!("tests do not delete")
        }
        fn list(&self, _: Option<&str>) -> Vec<String> {
            Vec::new()
        }
    }

    /// A marker never reads the person's bank key, under any prefix it
    /// could be reached by, even where the key is stored.
    #[test]
    fn a_marker_never_reads_a_bank_key() {
        let store = StubStore::with(&[
            ("skills/bank/api_key", "bsk_x"),
            ("skills/bank/workspaces/natwest/api_key", "bsk_y"),
            ("skills/linear/api_key", "lin_z"),
        ]);
        for (marker, prefix) in [
            ("[[vault:api_key]]", "skills/bank/"),
            ("[[vault:workspaces/natwest/api_key]]", "skills/bank/"),
            ("[[vault:bank/api_key]]", "skills/"),
        ] {
            let err = resolve_vault_refs(marker, &store, prefix).unwrap_err();
            assert_eq!(err.to_string(), GENERIC_RESOLUTION_ERROR, "{marker}");
        }
        assert_eq!(
            resolve_vault_refs("[[vault:linear/api_key]]", &store, "skills/").unwrap(),
            "lin_z"
        );
    }

    #[test]
    fn passthrough_when_no_marker() {
        let store = StubStore::with(&[]);
        let out = resolve_vault_refs("ghp_literal_value", &store, "browser_creds/").unwrap();
        assert_eq!(out, "ghp_literal_value");
    }

    #[test]
    fn resolves_single_marker() {
        let store = StubStore::with(&[("browser_creds/staging.pw", "secret123")]);
        let out = resolve_vault_refs("[[vault:staging.pw]]", &store, "browser_creds/").unwrap();
        assert_eq!(out, "secret123");
    }

    #[test]
    fn resolves_multiple_markers_in_one_string() {
        let store = StubStore::with(&[
            ("browser_creds/user", "alice"),
            ("browser_creds/host", "example.com"),
        ]);
        let out =
            resolve_vault_refs("[[vault:user]]@[[vault:host]]", &store, "browser_creds/").unwrap();
        assert_eq!(out, "alice@example.com");
    }

    #[test]
    fn prefix_is_per_skill() {
        let store = StubStore::with(&[
            ("browser_creds/pw", "browser-pw"),
            ("obscura_creds/pw", "obscura-pw"),
        ]);
        let browser_out = resolve_vault_refs("[[vault:pw]]", &store, "browser_creds/").unwrap();
        let obscura_out = resolve_vault_refs("[[vault:pw]]", &store, "obscura_creds/").unwrap();
        assert_eq!(browser_out, "browser-pw");
        assert_eq!(obscura_out, "obscura-pw");
    }

    #[test]
    fn rejects_traversal_with_dotdot() {
        let store = StubStore::with(&[("browser_creds/x", "y")]);
        let err = resolve_vault_refs("[[vault:../skills/admin/key]]", &store, "browser_creds/")
            .expect_err("expected error");
        assert_eq!(format!("{err}"), GENERIC_RESOLUTION_ERROR);
    }

    #[test]
    fn rejects_leading_slash() {
        let store = StubStore::with(&[]);
        let err = resolve_vault_refs("[[vault:/abs]]", &store, "browser_creds/")
            .expect_err("expected error");
        assert_eq!(format!("{err}"), GENERIC_RESOLUTION_ERROR);
    }

    #[test]
    fn rejects_leading_dot() {
        let store = StubStore::with(&[]);
        let err = resolve_vault_refs("[[vault:.hidden]]", &store, "browser_creds/")
            .expect_err("expected error");
        assert_eq!(format!("{err}"), GENERIC_RESOLUTION_ERROR);
    }

    #[test]
    fn rejects_double_slash() {
        let store = StubStore::with(&[]);
        let err = resolve_vault_refs("[[vault:a//b]]", &store, "browser_creds/")
            .expect_err("expected error");
        assert_eq!(format!("{err}"), GENERIC_RESOLUTION_ERROR);
    }

    #[test]
    fn fails_closed_on_missing_key_without_leaking_membership() {
        let store = StubStore::with(&[]);
        let err = resolve_vault_refs("[[vault:nope]]", &store, "browser_creds/")
            .expect_err("expected error");
        let msg = format!("{err}");
        assert_eq!(msg, GENERIC_RESOLUTION_ERROR);
        assert!(!msg.contains("nope"));
        assert!(!msg.contains("browser_creds"));
    }

    #[test]
    fn missing_and_malformed_return_identical_error_messages() {
        let store = StubStore::with(&[]);
        let malformed = format!(
            "{}",
            resolve_vault_refs("[[vault:../x]]", &store, "browser_creds/").expect_err("malformed")
        );
        let missing = format!(
            "{}",
            resolve_vault_refs("[[vault:nope]]", &store, "browser_creds/").expect_err("missing")
        );
        assert_eq!(malformed, missing);
    }

    #[derive(Clone, Default)]
    struct Log(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Log {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn only_the_quiet_resolver_leaves_a_rejection_unaudited() {
        let log = Log::default();
        let writer = log.clone();
        let dispatch = tracing::Dispatch::new(
            tracing_subscriber::fmt()
                .with_writer(move || writer.clone())
                .with_ansi(false)
                .finish(),
        );
        // A second dispatcher keeps another test's thread from caching the
        // audit callsites as uninteresting.
        let _others = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
        let _logging = tracing::dispatcher::set_default(&dispatch);
        let text = || String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
        let store = StubStore::with(&[]);
        let rejected = [
            ("[[vault:nope]]", "browser_creds/", "entry not found"),
            ("[[vault:../x]]", "browser_creds/", "malformed key"),
            (
                "[[vault:api_key]]",
                "skills/bank/",
                "a Desk link or a personal key",
            ),
        ];

        for (marker, prefix, _) in rejected {
            assert!(try_resolve_vault_refs(marker, &store, prefix).is_err());
        }
        assert_eq!(text(), "");

        for (marker, prefix, _) in rejected {
            assert!(resolve_vault_refs(marker, &store, prefix).is_err());
        }
        let logged = text();
        assert_eq!(logged.lines().count(), rejected.len(), "{logged}");
        for (line, (_, _, reason)) in logged.lines().zip(rejected) {
            assert!(line.contains("WARN sentinel.audit"), "{line}");
            assert!(
                line.contains(&format!("vault marker rejected: {reason}")),
                "{line}"
            );
        }
    }

    #[test]
    fn rejects_percent_encoded_traversal() {
        let store = StubStore::with(&[]);
        let err = resolve_vault_refs("[[vault:%2e%2e/x]]", &store, "browser_creds/")
            .expect_err("expected error");
        assert_eq!(format!("{err}"), GENERIC_RESOLUTION_ERROR);
    }

    #[test]
    fn composes_with_already_substituted_secret_markers() {
        let store = StubStore::with(&[("browser_creds/host", "example.com")]);
        let post_chokepoint = "user=alice host=[[vault:host]] pw=secretpw";
        let out = resolve_vault_refs(post_chokepoint, &store, "browser_creds/").unwrap();
        assert_eq!(out, "user=alice host=example.com pw=secretpw");
    }

    #[test]
    fn marker_without_brackets_text_is_unchanged() {
        let store = StubStore::with(&[("browser_creds/x", "y")]);
        let out = resolve_vault_refs("vault:x not a marker", &store, "browser_creds/").unwrap();
        assert_eq!(out, "vault:x not a marker");
    }

    #[test]
    fn safe_key_predicates() {
        for k in ["staging.pw", "a/b/c", "USER-1", "snake_case", "x.y-z_1"] {
            assert!(is_safe_key(k), "should accept: {k}");
        }
        for k in [
            "",
            "../x",
            "/abs",
            ".dot",
            "x/",
            "a//b",
            "with space",
            "with\nnewline",
            "semi;colon",
        ] {
            assert!(!is_safe_key(k), "should reject: {k}");
        }
    }
}
