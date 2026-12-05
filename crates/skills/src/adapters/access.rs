//! Cloudflare Access service tokens (`CF-Access-Client-Id` /
//! `CF-Access-Client-Secret`), sent beside a connector's own key to a site
//! behind Cloudflare Access.

use eyre::{eyre, Result};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use workforce_common::settings::SecretStore;

use crate::adapters::auth::{companion_for, resolve_credential};

pub const ACCESS_ID_HEADER: &str = "cf-access-client-id";
pub const ACCESS_SECRET_HEADER: &str = "cf-access-client-secret";

/// A Cloudflare Access service token.
#[derive(Clone)]
pub struct AccessToken {
    pub(crate) id: HeaderValue,
    pub(crate) secret: HeaderValue,
}

impl AccessToken {
    pub fn headers(self) -> [(HeaderName, HeaderValue); 2] {
        [
            (HeaderName::from_static(ACCESS_ID_HEADER), self.id),
            (HeaderName::from_static(ACCESS_SECRET_HEADER), self.secret),
        ]
    }
}

/// What a connection's Cloudflare Access settings amount to.
pub enum AccessPair {
    Unset,
    Token(AccessToken),
    /// Only one of the two is set; names the one that isn't.
    Missing(&'static str),
    /// The secret is kept with another site than the one a request goes to.
    Unpaired,
}

/// The Cloudflare Access headers for a service token's two settings: both,
/// or none when either is unset.
pub fn access_headers(id: Option<&str>, secret: Option<&str>) -> Result<HeaderMap> {
    Ok(match access_pair(id, secret)? {
        AccessPair::Token(token) => token.headers().into_iter().collect(),
        AccessPair::Unset | AccessPair::Missing(_) | AccessPair::Unpaired => HeaderMap::new(),
    })
}

/// The Cloudflare Access pair from its two settings, blank counting as unset.
pub fn access_pair(id: Option<&str>, secret: Option<&str>) -> Result<AccessPair> {
    fn present(value: Option<&str>) -> Option<&str> {
        value.map(str::trim).filter(|v| !v.is_empty())
    }
    match (present(id), present(secret)) {
        (Some(id), Some(secret)) => {
            let id = HeaderValue::from_str(id)
                .map_err(|_| eyre!("Invalid Cloudflare Access client id"))?;
            let mut secret = HeaderValue::from_str(secret)
                .map_err(|_| eyre!("Invalid Cloudflare Access client secret"))?;
            secret.set_sensitive(true);
            Ok(AccessPair::Token(AccessToken { id, secret }))
        }
        (None, None) => Ok(AccessPair::Unset),
        (Some(_), None) => Ok(AccessPair::Missing("access_client_secret")),
        (None, Some(_)) => Ok(AccessPair::Missing("access_client_id")),
    }
}

/// The caller's Cloudflare Access pair from the vault, for a request to
/// `sent_to`. The secret is the credential, so its id and its `site_url`
/// are read beside it ([`companion_for`]), falling back to `loader_site`;
/// it is a [`AccessPair::Token`] only when that site, through `normalise`,
/// is `sent_to`, so a shared secret never reaches a site one person chose
/// for their own key. `paths` gives a field's workspace and flat forms.
pub fn vault_pair(
    store: &dyn SecretStore,
    paths: impl Fn(&str) -> (String, String),
    sent_to: &str,
    loader_site: Option<&str>,
    normalise: impl Fn(&str) -> String,
) -> Result<AccessPair> {
    let (id_ws, id_flat) = paths("access_client_id");
    let (secret_ws, secret_flat) = paths("access_client_secret");
    let Some(secret) = resolve_credential(store, &secret_ws, &secret_flat) else {
        let id = resolve_credential(store, &id_ws, &id_flat);
        return access_pair(id.as_ref().map(|r| r.value.as_str()), None);
    };
    let id = companion_for(store, &secret, &id_ws, &id_flat);
    let (site_ws, site_flat) = paths("site_url");
    let paired_site = companion_for(store, &secret, &site_ws, &site_flat)
        .map(|site| normalise(&site))
        .or_else(|| loader_site.map(str::to_string));
    Ok(match access_pair(id.as_deref(), Some(&secret.value))? {
        AccessPair::Token(_) if paired_site.as_deref() != Some(sent_to) => AccessPair::Unpaired,
        pair => pair,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::auth::field_paths;
    use crate::adapters::test_support::{InMem, LayeredInMem};

    const ACCESS_ID: &str = "test-client-id.access";
    const ACCESS_SECRET: &str = "not-a-real-access-secret";

    #[test]
    fn blank_access_values_count_as_unset() {
        assert!(matches!(
            access_pair(None, None).unwrap(),
            AccessPair::Unset
        ));
        assert!(matches!(
            access_pair(Some("  "), Some("")).unwrap(),
            AccessPair::Unset
        ));
        assert!(matches!(
            access_pair(Some(ACCESS_ID), Some(" ")).unwrap(),
            AccessPair::Missing("access_client_secret")
        ));
        assert!(matches!(
            access_pair(Some(""), Some(ACCESS_SECRET)).unwrap(),
            AccessPair::Missing("access_client_id")
        ));
        let AccessPair::Token(token) = access_pair(
            Some(" test-client-id.access "),
            Some(" not-a-real-access-secret\n"),
        )
        .unwrap() else {
            panic!("a trimmed pair is a token");
        };
        assert_eq!(token.id, ACCESS_ID);
        assert_eq!(token.secret, ACCESS_SECRET);
    }

    #[test]
    fn access_headers_are_both_or_none() {
        let headers = access_headers(Some(ACCESS_ID), Some(ACCESS_SECRET)).unwrap();
        assert_eq!(headers.get(ACCESS_ID_HEADER).unwrap(), ACCESS_ID);
        assert!(headers.get(ACCESS_SECRET_HEADER).unwrap().is_sensitive());
        assert!(access_headers(Some(ACCESS_ID), None).unwrap().is_empty());
        assert!(access_headers(None, None).unwrap().is_empty());
    }

    #[test]
    fn an_invalid_access_value_errors_without_echoing_it() {
        let err = access_pair(Some(ACCESS_ID), Some("not-a-real\nsecret"))
            .err()
            .expect("a newline is not a header value")
            .to_string();
        assert_eq!(err, "Invalid Cloudflare Access client secret");
        let err = access_pair(Some("bad\u{7f}id"), Some(ACCESS_SECRET))
            .err()
            .expect("DEL is not a header value")
            .to_string();
        assert_eq!(err, "Invalid Cloudflare Access client id");
    }

    fn paths(field: &str) -> (String, String) {
        field_paths("example", "instances", "prod", field)
    }

    fn trimmed(site: &str) -> String {
        site.trim_end_matches('/').to_string()
    }

    #[test]
    fn a_vault_pair_is_a_token_only_for_the_site_kept_with_it() {
        let store = LayeredInMem::new(
            &[
                ("skills/example/site_url", "https://shared.example.com/"),
                ("skills/example/access_client_id", ACCESS_ID),
                ("skills/example/access_client_secret", ACCESS_SECRET),
            ],
            &[(
                "skills/example/instances/prod/site_url",
                "https://mine.example.com",
            )],
        );
        let shared = vault_pair(&*store, paths, "https://shared.example.com", None, trimmed);
        assert!(matches!(shared.unwrap(), AccessPair::Token(_)));
        let mine = vault_pair(&*store, paths, "https://mine.example.com", None, trimmed);
        assert!(matches!(mine.unwrap(), AccessPair::Unpaired));
    }

    #[test]
    fn a_vault_pair_without_a_site_beside_it_is_kept_with_the_loaders() {
        let store = InMem::from(&[
            ("skills/example/access_client_id", ACCESS_ID),
            ("skills/example/access_client_secret", ACCESS_SECRET),
        ]);
        let loader = Some("https://loader.example.com");
        assert!(matches!(
            vault_pair(
                &*store,
                paths,
                "https://loader.example.com",
                loader,
                trimmed
            )
            .unwrap(),
            AccessPair::Token(_)
        ));
        assert!(matches!(
            vault_pair(&*store, paths, "https://other.example.com", loader, trimmed).unwrap(),
            AccessPair::Unpaired
        ));
    }

    #[test]
    fn half_a_vault_pair_names_what_is_missing() {
        let id_only = InMem::from(&[("skills/example/access_client_id", ACCESS_ID)]);
        assert!(matches!(
            vault_pair(&*id_only, paths, "https://a.example.com", None, trimmed).unwrap(),
            AccessPair::Missing("access_client_secret")
        ));
        let none = InMem::from(&[]);
        assert!(matches!(
            vault_pair(&*none, paths, "https://a.example.com", None, trimmed).unwrap(),
            AccessPair::Unset
        ));
    }
}
