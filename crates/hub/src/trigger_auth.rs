//! Primitives shared by the webhook receiver and the HTTP trigger handler:
//! vault-secret resolution, constant-time secret comparison, HMAC-SHA256
//! verification, dot-path payload matching and the caller's address for
//! audit lines. Keeping them here means the two trigger paths share one
//! implementation rather than duplicating it.

use std::convert::Infallible;
use std::fmt;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use axum::extract::{ConnectInfo, FromRequestParts};
use axum::http::request::Parts;

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use workforce_common::secret_policy::{shared_key_permitted, WORKFLOW_SHARED_SECRET_PREFIX};
use workforce_common::settings::SecretStore;
use workforce_common::vault_scope::parse_exact_marker_key;
use workforce_orchestrator::workflow::definition::{
    TriggerAuth, TriggerDefinition, WorkflowDefinition,
};
use workforce_skills::adapters::credential_resolver::{try_resolve_vault_refs, VaultRefRejection};

use crate::serve::AgentService;
use crate::trusted_proxy::TrustedProxyConfig;

type HmacSha256 = Hmac<Sha256>;

/// Vault namespace for secrets referenced from workflow trigger definitions.
/// A `[[vault:<key>]]` marker resolves to `workflows/<key>`, mirroring the
/// per-skill prefixes used by skill credential fields.
pub const WORKFLOW_VAULT_PREFIX: &str = "workflows/";

/// The largest webhook delivery or trigger request taken: GitHub's, the
/// largest any sender here makes, is capped at 25 MB.
pub const DELIVERY_BODY_LIMIT: usize = 25 * 1024 * 1024;

/// Vaults that may hold workflow secrets, most-likely first: the shared global
/// vault (where the REST API writes) then the agent vault, de-duplicated. A
/// secret is accepted from whichever vault holds it so operators need not know
/// which backs a given write path.
pub fn trigger_secret_stores(service: &AgentService) -> Vec<Arc<dyn SecretStore>> {
    let mut stores: Vec<Arc<dyn SecretStore>> = Vec::new();
    for vault in [service.global_vault.clone(), service.vault.clone()]
        .into_iter()
        .flatten()
    {
        let store = vault as Arc<dyn SecretStore>;
        if !stores.iter().any(|existing| Arc::ptr_eq(existing, &store)) {
            stores.push(store);
        }
    }
    stores
}

/// Resolve `marker` (a `[[vault:<key>]]` reference) as a workflow owned by
/// `owner` (`None` = system) may read it, and return whether any resolved
/// cleartext satisfies `predicate`. Fails closed: an empty store list, an
/// unresolvable marker, or a failing predicate all yield `false`. The predicate
/// carries the actual comparison so this works for both signature verification
/// and constant-time secret equality.
pub fn any_vault_secret_satisfies(
    stores: &[Arc<dyn SecretStore>],
    owner: Option<&str>,
    marker: &str,
    predicate: impl Fn(&str) -> bool,
) -> bool {
    vault_secrets(stores, owner, marker)
        .iter()
        .any(|secret| predicate(secret))
}

/// The cleartext `marker` resolves to, in each namespace a workflow owned by
/// `owner` may read ([`secret_prefixes`]) and each store that holds it, in
/// that order. An empty value is no secret, since anyone could sign with it or
/// present it, so it is skipped. Empty when nothing it may read resolves it;
/// only then is each distinct rejection audited, since a miss in one store
/// says nothing while another holds the secret.
pub fn vault_secrets(
    stores: &[Arc<dyn SecretStore>],
    owner: Option<&str>,
    marker: &str,
) -> Vec<String> {
    let mut rejections = Vec::new();
    let secrets: Vec<String> = secret_prefixes(owner, marker)
        .iter()
        .flat_map(|prefix| {
            stores
                .iter()
                .map(move |store| try_resolve_vault_refs(marker, store, prefix))
        })
        .filter_map(|result| result.map_err(|rejection| rejections.push(rejection)).ok())
        .filter(|secret| !secret.is_empty())
        .collect();
    if secrets.is_empty() {
        rejections.dedup();
        rejections.iter().for_each(VaultRefRejection::audit);
    }
    secrets
}

/// The vault namespaces a workflow owned by `owner` resolves its trigger
/// secret `marker` under, following the workflow secret rules: a system
/// workflow reads the shared `workflows/`; a member's reads their own
/// `users/{owner}/workflows/`, and the shared one only for a single key
/// inside the operator-curated namespace.
fn secret_prefixes(owner: Option<&str>, marker: &str) -> Vec<String> {
    let curated = owner.map(|_| WORKFLOW_SHARED_SECRET_PREFIX);
    let shared = parse_exact_marker_key(marker)
        .map_or(curated.is_none(), |key| shared_key_permitted(curated, key));
    owner
        .map(|owner| format!("users/{owner}/{WORKFLOW_VAULT_PREFIX}"))
        .into_iter()
        .chain(shared.then(|| WORKFLOW_VAULT_PREFIX.to_string()))
        .collect()
}

/// The vault-backed secret a trigger authenticates its callers with: a
/// webhook's signing secret, an HTTP trigger's bearer token or HMAC secret.
/// Schedules and OIDC triggers carry none.
pub fn trigger_secret_marker(trigger: &TriggerDefinition) -> Option<&str> {
    match trigger {
        TriggerDefinition::Webhook { secret, .. } => secret.as_deref(),
        TriggerDefinition::Http { auth, .. } => match auth {
            TriggerAuth::Bearer { token } => Some(token),
            TriggerAuth::Hmac { secret, .. } => Some(secret),
            TriggerAuth::Oidc(_) => None,
        },
        TriggerDefinition::Schedule { .. } => None,
    }
}

/// A trigger whose secret resolves nowhere its workflow's owner may read, so
/// it authenticates no caller.
#[derive(Debug, PartialEq, Eq)]
pub struct UnreadableTriggerSecret<'a> {
    /// The trigger as an operator finds it in the definition: its position
    /// and what it listens for.
    pub trigger: String,
    pub marker: &'a str,
}

/// The trigger secrets of `def` that resolve nowhere a workflow owned by
/// `owner` may read. Only the owner's own scope is consulted, so the answer
/// never says whether the key exists anywhere else.
pub fn unreadable_trigger_secrets<'a>(
    stores: &[Arc<dyn SecretStore>],
    owner: &str,
    def: &'a WorkflowDefinition,
) -> Vec<UnreadableTriggerSecret<'a>> {
    def.triggers
        .iter()
        .enumerate()
        .filter_map(|(index, trigger)| {
            trigger_secret_marker(trigger)
                .filter(|marker| vault_secrets(stores, Some(owner), marker).is_empty())
                .map(|marker| UnreadableTriggerSecret {
                    trigger: trigger_label(index, trigger),
                    marker,
                })
        })
        .collect()
}

/// `#2 webhook github push`, `#1 http deploy`: a trigger's 1-based position
/// in its definition and what it listens for.
fn trigger_label(index: usize, trigger: &TriggerDefinition) -> String {
    let position = index + 1;
    match trigger {
        TriggerDefinition::Webhook {
            source, event_type, ..
        } => format!("#{position} webhook {source} {event_type}"),
        TriggerDefinition::Http { id, .. } => format!("#{position} http {id}"),
        TriggerDefinition::Schedule { cron, .. } => format!("#{position} schedule {cron}"),
    }
}

/// Where a request came from, for audit lines: the connection peer and, when
/// that peer is a trusted proxy (the gateway's `Arc<TrustedProxyConfig>`,
/// layered on as an extension), the client it forwards for. Unknown when the
/// server was not started with connect info.
#[derive(Debug, Clone, Copy)]
pub struct PeerAddr {
    peer: Option<SocketAddr>,
    client: Option<IpAddr>,
}

impl<S: Send + Sync> FromRequestParts<S> for PeerAddr {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Infallible> {
        let peer = parts
            .extensions
            .get::<ConnectInfo<SocketAddr>>()
            .map(|ConnectInfo(addr)| *addr);
        let client = peer
            .and(parts.extensions.get::<Arc<TrustedProxyConfig>>())
            .map(|trusted| trusted.client_ip(peer, &parts.headers));
        Ok(Self { peer, client })
    }
}

impl fmt::Display for PeerAddr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match (self.client, self.peer) {
            (Some(client), Some(peer)) if client != peer.ip().to_canonical() => {
                write!(f, "{client} via {peer}")
            }
            (_, Some(peer)) => peer.fmt(f),
            (_, None) => f.write_str("unknown"),
        }
    }
}

/// Constant-time equality of two secrets. Both sides are hashed first so the
/// comparison does not end early on a length mismatch and reveal the
/// secret's length.
pub fn secrets_match(presented: &str, expected: &str) -> bool {
    Sha256::digest(presented)
        .ct_eq(&Sha256::digest(expected))
        .into()
}

/// Constant-time check of an `sha256=<hex>` HMAC-SHA256 header over `body`.
pub fn hmac_sha256_header_matches(secret: &str, body: &[u8], sig_header: &str) -> bool {
    sig_header
        .strip_prefix("sha256=")
        .is_some_and(|expected_hex| hmac_sha256_hex_matches(secret, body, expected_hex))
}

/// Constant-time check of a bare-hex HMAC-SHA256 of `body` under `secret`.
pub fn hmac_sha256_hex_matches(secret: &str, body: &[u8], expected_hex: &str) -> bool {
    hex::decode(expected_hex).is_ok_and(|expected| hmac_sha256_matches(secret, body, &expected))
}

/// Constant-time check of a standard-base64 HMAC-SHA256 of `message` under
/// `secret`.
pub fn hmac_sha256_base64_matches(secret: &str, message: &[u8], expected_b64: &str) -> bool {
    BASE64
        .decode(expected_b64)
        .is_ok_and(|expected| hmac_sha256_matches(secret, message, &expected))
}

fn hmac_sha256_matches(secret: &str, message: &[u8], expected: &[u8]) -> bool {
    let mut mac =
        HmacSha256::new_from_slice(secret.as_bytes()).expect("HMAC can take key of any size");
    mac.update(message);
    mac.verify_slice(expected).is_ok()
}

/// Whether every dot-path rule matches against `payload` (AND logic). An empty
/// rule set always matches.
pub fn match_rules_pass(
    payload: &serde_json::Value,
    rules: &std::collections::HashMap<String, String>,
) -> bool {
    rules.iter().all(|(path, expected)| {
        resolve_json_path(payload, path)
            .iter()
            .any(|v| v.as_str() == Some(expected.as_str()))
    })
}

/// Resolve a dot-separated path into the JSON leaf values it addresses.
///
/// Returns all leaves found. If an intermediate value is an array, the path
/// fans out into each element — so `"data.labels.name"` against
/// `{"data":{"labels":[{"name":"bug"},{"name":"feature"}]}}` returns both
/// `"bug"` and `"feature"`.
pub fn resolve_json_path<'a>(
    value: &'a serde_json::Value,
    path: &str,
) -> Vec<&'a serde_json::Value> {
    let mut current = vec![value];
    for segment in path.split('.') {
        let mut next = Vec::new();
        for val in &current {
            match val {
                serde_json::Value::Object(map) => next.extend(map.get(segment)),
                serde_json::Value::Array(arr) => next.extend(
                    arr.iter()
                        .filter_map(|item| item.as_object().and_then(|m| m.get(segment))),
                ),
                _ => {}
            }
        }
        current = next;
        if current.is_empty() {
            break;
        }
    }
    current
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn signature_hex(secret: &str, body: &[u8]) -> String {
        let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).unwrap();
        mac.update(body);
        hex::encode(mac.finalize().into_bytes())
    }

    #[derive(Default)]
    struct MapStore(HashMap<String, String>);

    impl SecretStore for MapStore {
        fn get(&self, path: &str) -> Option<String> {
            self.0.get(path).cloned()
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

    fn store(entries: &[(&str, &str)]) -> Arc<dyn SecretStore> {
        Arc::new(MapStore(
            entries
                .iter()
                .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                .collect(),
        ))
    }

    #[test]
    fn vault_secrets_yields_each_resolving_store_in_order() {
        let stores = [
            store(&[("workflows/hook", "first")]),
            store(&[]),
            store(&[("workflows/hook", "second")]),
        ];
        assert_eq!(
            vault_secrets(&stores, None, "[[vault:hook]]"),
            ["first", "second"]
        );
        assert!(vault_secrets(&stores, None, "[[vault:absent]]").is_empty());
        assert!(vault_secrets(
            &[store(&[("workflows/blank", "")])],
            None,
            "[[vault:blank]]"
        )
        .is_empty());
        assert!(vault_secrets(&[], None, "[[vault:hook]]").is_empty());
        assert!(any_vault_secret_satisfies(
            &stores,
            None,
            "[[vault:hook]]",
            |s| s == "second"
        ));
        assert!(!any_vault_secret_satisfies(
            &stores,
            None,
            "[[vault:hook]]",
            |s| s == "third"
        ));
    }

    #[test]
    fn a_members_marker_resolves_in_their_own_keys_and_the_curated_shared_ones() {
        let stores = [
            store(&[
                ("workflows/github/pr", "operator"),
                ("users/alice/workflows/github/pr", "alice"),
                ("users/bob/workflows/github/bob-only", "bob"),
                ("workflows/workflow_shared/hook", "curated"),
            ]),
            store(&[("users/alice/workflows/github/pr", "alice-agent")]),
        ];
        let resolved = |owner, marker| vault_secrets(&stores, owner, marker);

        assert_eq!(
            resolved(Some("alice"), "[[vault:github/pr]]"),
            ["alice", "alice-agent"]
        );
        assert!(resolved(Some("carol"), "[[vault:github/pr]]").is_empty());
        assert!(resolved(Some("alice"), "[[vault:github/bob-only]]").is_empty());
        assert_eq!(
            resolved(Some("alice"), "[[vault:workflow_shared/hook]]"),
            ["curated"]
        );
        assert_eq!(resolved(None, "[[vault:github/pr]]"), ["operator"]);
        assert_eq!(
            resolved(None, "[[vault:workflow_shared/hook]]"),
            ["curated"]
        );
    }

    #[test]
    fn a_member_cannot_reach_shared_keys_by_splicing_markers() {
        let stores = [store(&[
            ("workflows/workflow_shared/hook", "curated"),
            ("workflows/github/pr", "operator"),
        ])];
        assert!(vault_secrets(
            &stores,
            Some("alice"),
            "[[vault:workflow_shared/hook]][[vault:github/pr]]"
        )
        .is_empty());
        assert!(vault_secrets(&stores, Some("alice"), "[[vault:../github/pr]]").is_empty());
    }

    #[test]
    fn a_secret_held_in_one_scope_logs_no_rejection_for_the_others() {
        let held = || store(&[("users/alice/workflows/crm/app", "alice")]);
        let curated = || store(&[("workflows/workflow_shared/hook", "curated")]);
        let (lines, _logging, _others) = crate::log_testing::Lines::capture();

        for (stores, marker, secret) in [
            ([held(), store(&[])], "[[vault:crm/app]]", "alice"),
            ([store(&[]), held()], "[[vault:crm/app]]", "alice"),
            (
                [store(&[]), curated()],
                "[[vault:workflow_shared/hook]]",
                "curated",
            ),
        ] {
            assert_eq!(vault_secrets(&stores, Some("alice"), marker), [secret]);
            assert!(!any_vault_secret_satisfies(
                &stores,
                Some("alice"),
                marker,
                |_| false
            ));
        }

        assert_eq!(lines.text(), "");
    }

    #[test]
    fn a_blank_value_does_not_hide_the_miss_beside_it() {
        let stores = [store(&[("workflows/hook", "")]), store(&[])];
        let (lines, _logging, _others) = crate::log_testing::Lines::capture();

        assert!(vault_secrets(&stores, None, "[[vault:hook]]").is_empty());
        let missing = lines.at("WARN", "vault marker rejected: entry not found");
        assert_eq!(missing.len(), 1, "{}", lines.text());
    }

    #[test]
    fn a_marker_no_scope_resolves_is_audited_once_per_path() {
        let stores = [store(&[]), store(&[])];
        let (lines, _logging, _others) = crate::log_testing::Lines::capture();

        assert!(vault_secrets(&stores, Some("alice"), "[[vault:workflow_shared/hook]]").is_empty());
        let missing = lines.at("WARN", "vault marker rejected: entry not found");
        assert_eq!(missing.len(), 2, "{missing:#?}");
        assert!(missing[0].contains("path=users/alice/workflows/workflow_shared/hook"));
        assert!(missing[1].contains("path=workflows/workflow_shared/hook"));

        assert!(vault_secrets(&stores, Some("alice"), "[[vault:../hook]]").is_empty());
        assert_eq!(
            lines
                .at("WARN", "vault marker rejected: malformed key")
                .len(),
            1,
            "{}",
            lines.text()
        );
    }

    #[test]
    fn trigger_secret_marker_names_each_vault_backed_secret() {
        let http = |auth| TriggerDefinition::Http {
            id: "deploy".to_string(),
            match_rules: HashMap::new(),
            auth,
            response: Default::default(),
        };
        assert_eq!(
            trigger_secret_marker(&http(TriggerAuth::Bearer {
                token: "[[vault:t]]".to_string()
            })),
            Some("[[vault:t]]")
        );
        assert_eq!(
            trigger_secret_marker(&http(TriggerAuth::Hmac {
                secret: "[[vault:h]]".to_string(),
                max_age_secs: None,
            })),
            Some("[[vault:h]]")
        );
        assert_eq!(
            trigger_secret_marker(&TriggerDefinition::Webhook {
                source: "github".to_string(),
                event_type: "push".to_string(),
                match_rules: HashMap::new(),
                secret: Some("[[vault:w]]".to_string()),
            }),
            Some("[[vault:w]]")
        );
        assert_eq!(
            trigger_secret_marker(&TriggerDefinition::Schedule {
                cron: "0 0 * * *".to_string(),
                tz: None,
                run_as: None,
                payload: serde_json::Value::Null,
            }),
            None
        );
    }

    #[test]
    fn unreadable_trigger_secrets_name_markers_outside_the_owners_scope() {
        let def = WorkflowDefinition::from_toml(
            "[workflow]\nid = \"wf\"\nname = \"wf\"\n\n\
             [[trigger]]\ntype = \"webhook\"\nsource = \"github\"\n\
             event_type = \"push\"\nsecret = \"[[vault:github/pr]]\"\n\n\
             [[trigger]]\ntype = \"http\"\nid = \"deploy\"\n\
             [trigger.auth]\nmode = \"bearer\"\ntoken = \"[[vault:deploy/token]]\"\n\n\
             [[step]]\nid = \"only\"\nname = \"Only\"\ntask = \"noop\"\nexit = true\n",
        )
        .unwrap();
        let stores = [store(&[
            ("workflows/github/pr", "operator"),
            ("users/alice/workflows/deploy/token", "alice"),
        ])];

        let unreadable = |owner| {
            unreadable_trigger_secrets(&stores, owner, &def)
                .into_iter()
                .map(|u| (u.trigger, u.marker))
                .collect::<Vec<_>>()
        };

        assert_eq!(
            unreadable("alice"),
            [("#1 webhook github push".to_string(), "[[vault:github/pr]]")]
        );
        assert_eq!(
            unreadable("bob"),
            [
                ("#1 webhook github push".to_string(), "[[vault:github/pr]]"),
                ("#2 http deploy".to_string(), "[[vault:deploy/token]]"),
            ]
        );
    }

    #[tokio::test]
    async fn peer_addr_reads_connect_info_and_tolerates_its_absence() {
        let addr: SocketAddr = "203.0.113.7:4431".parse().unwrap();
        let mut request = axum::http::Request::new(());
        request.extensions_mut().insert(ConnectInfo(addr));
        let (mut parts, ()) = request.into_parts();
        let peer = PeerAddr::from_request_parts(&mut parts, &()).await.unwrap();
        assert_eq!(peer.to_string(), "203.0.113.7:4431");

        let (mut bare, ()) = axum::http::Request::new(()).into_parts();
        let unknown = PeerAddr::from_request_parts(&mut bare, &()).await.unwrap();
        assert_eq!(unknown.to_string(), "unknown");
    }

    async fn forwarded_peer(peer: &str, trusted: &[&str]) -> String {
        let peer: SocketAddr = peer.parse().unwrap();
        let config = TrustedProxyConfig::from_gateway(&workforce_common::settings::GatewayConfig {
            trusted_proxies: trusted.iter().map(|net| net.parse().unwrap()).collect(),
            ..Default::default()
        })
        .unwrap();
        let mut request = axum::http::Request::builder()
            .header("x-forwarded-for", "198.51.100.4, 10.0.0.9")
            .body(())
            .unwrap();
        request.extensions_mut().insert(ConnectInfo(peer));
        request.extensions_mut().insert(Arc::new(config));
        let (mut parts, ()) = request.into_parts();
        PeerAddr::from_request_parts(&mut parts, &())
            .await
            .unwrap()
            .to_string()
    }

    #[tokio::test]
    async fn peer_addr_names_the_forwarded_client_only_behind_a_trusted_proxy() {
        assert_eq!(
            forwarded_peer("10.0.0.5:443", &["10.0.0.0/8"]).await,
            "198.51.100.4 via 10.0.0.5:443"
        );
        assert_eq!(
            forwarded_peer("203.0.113.7:4431", &["10.0.0.0/8"]).await,
            "203.0.113.7:4431"
        );
        assert_eq!(forwarded_peer("10.0.0.5:443", &[]).await, "10.0.0.5:443");
    }

    #[test]
    fn secrets_match_is_exact() {
        assert!(secrets_match("topsecret", "topsecret"));
        assert!(!secrets_match("topsecret", "topsecre"));
        assert!(!secrets_match("topsecret", "Topsecret"));
        assert!(!secrets_match("", "x"));
        assert!(!secrets_match("x", ""));
    }

    #[test]
    fn hmac_header_matches_valid_and_rejects_invalid() {
        let body = b"the-body";
        let header = format!("sha256={}", signature_hex("sec", body));
        assert!(hmac_sha256_header_matches("sec", body, &header));
        assert!(!hmac_sha256_header_matches("wrong", body, &header));
        // Missing the `sha256=` prefix fails closed.
        assert!(!hmac_sha256_header_matches(
            "sec",
            body,
            &signature_hex("sec", body)
        ));
        // Non-hex fails closed.
        assert!(!hmac_sha256_hex_matches("sec", body, "zzzz"));
    }

    #[test]
    fn hmac_base64_matches_valid_and_rejects_invalid() {
        let message = b"POSThttps://hub.example.com/webhooks/hubspot[]1700000000000";
        let mut mac = HmacSha256::new_from_slice(b"sec").unwrap();
        mac.update(message);
        let expected = BASE64.encode(mac.finalize().into_bytes());
        assert!(hmac_sha256_base64_matches("sec", message, &expected));
        assert!(!hmac_sha256_base64_matches("wrong", message, &expected));
        assert!(!hmac_sha256_base64_matches("sec", b"other", &expected));
        // Non-base64 fails closed.
        assert!(!hmac_sha256_base64_matches("sec", message, "%%%"));
    }

    #[test]
    fn match_rules_simple_and_array_fanout() {
        let payload = serde_json::json!({
            "action": "deploy",
            "data": {"labels": [{"name": "prod"}, {"name": "urgent"}]}
        });
        let mut rules = HashMap::new();
        rules.insert("action".to_string(), "deploy".to_string());
        rules.insert("data.labels.name".to_string(), "urgent".to_string());
        assert!(match_rules_pass(&payload, &rules));

        rules.insert("action".to_string(), "rollback".to_string());
        assert!(!match_rules_pass(&payload, &rules));
    }

    #[test]
    fn empty_rules_always_match() {
        assert!(match_rules_pass(&serde_json::json!({}), &HashMap::new()));
    }

    #[test]
    fn resolve_path_object_and_array_and_missing() {
        let val = serde_json::json!({
            "a": {"b": {"c": "found"}},
            "items": [{"name": "x"}, {"name": "y"}]
        });
        assert_eq!(resolve_json_path(&val, "a.b.c")[0].as_str(), Some("found"));
        let names: Vec<&str> = resolve_json_path(&val, "items.name")
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        assert_eq!(names, vec!["x", "y"]);
        assert!(resolve_json_path(&val, "a.b.missing").is_empty());
    }
}
