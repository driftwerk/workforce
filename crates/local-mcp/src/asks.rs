//! Whether local-mcp asks a person, through the client, before a call a
//! connector's tool holds for them. Off unless they turn it on with
//! `workforce-local-mcp config asks`, which stores the hub policy's own
//! patterns: `@connector_write` for every connector, or
//! `@connector_write:<name>` for one.

use std::collections::BTreeSet;
use std::fmt;

use eyre::Result;
use tracing::warn;
use workforce_common::settings::SecretStore;
use workforce_policy::rules::{connector_writes, CONNECTOR_WRITE_PATTERN};

use crate::paths;
use crate::secret_store::LocalSecretStore;

/// The command that stops the asks.
pub const OFF: &str = "workforce-local-mcp config asks --off";

/// The connectors whose held calls are asked about: none by default.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Asks(Vec<String>);

impl Asks {
    /// Asks about every connector's held calls.
    pub fn every() -> Self {
        Self(vec![CONNECTOR_WRITE_PATTERN.to_string()])
    }

    /// Asks about only `connectors`' held calls.
    pub fn only<'a>(connectors: impl IntoIterator<Item = &'a str>) -> Self {
        Self(
            connectors
                .into_iter()
                .map(|name| format!("{CONNECTOR_WRITE_PATTERN}:{name}"))
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect(),
        )
    }

    /// The setting in `store`. One that can't be read was still turned on,
    /// so it asks about every connector.
    pub fn load(store: &dyn SecretStore) -> Self {
        store.get(paths::ASKS).map_or_else(Self::default, |raw| {
            serde_json::from_str(&raw).map(Self).unwrap_or_else(|e| {
                warn!(error = %e, "the asks setting is unreadable, so every connector's held calls are asked about; run `workforce-local-mcp config asks` to rewrite it");
                Self::every()
            })
        })
    }

    /// Writes the setting to `store`, removing it when off.
    pub fn save(&self, store: &LocalSecretStore) -> Result<()> {
        if self.0.is_empty() {
            store.delete(paths::ASKS).map(drop)
        } else {
            store.set_string_list(paths::ASKS, &self.0)
        }
    }

    /// Whether a held call of `tool` is asked about.
    pub fn covers(&self, tool: &str) -> bool {
        self.connectors().any(|connector| {
            connector.is_none_or(|name| workforce_core::connector::prefix(tool) == name)
        })
    }

    fn connectors(&self) -> impl Iterator<Item = Option<&str>> {
        self.0
            .iter()
            .filter_map(|pattern| connector_writes(pattern))
    }
}

impl fmt::Display for Asks {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let connectors: Option<Vec<&str>> = self.connectors().collect();
        match connectors {
            None => f.write_str("on for every connector"),
            Some(names) if names.is_empty() => f.write_str("off"),
            Some(names) => write!(f, "on for {}", names.join(", ")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::tests::MapStore;

    fn stored(value: &str) -> Asks {
        Asks::load(&MapStore::with(&[(paths::ASKS, value)]))
    }

    #[test]
    fn nothing_is_asked_about_unless_turned_on() {
        let asks = Asks::load(&MapStore::new());
        assert_eq!(asks, Asks::default());
        assert!(!asks.covers("linear.issue_delete"));
        assert_eq!(asks.to_string(), "off");
    }

    #[test]
    fn every_connector_or_only_the_named_ones_are_asked_about() {
        let every = stored(r#"["@connector_write"]"#);
        assert_eq!(every, Asks::every());
        assert!(every.covers("linear.issue_delete"));
        assert!(every.covers("xero.invoice_void"));
        assert_eq!(every.to_string(), "on for every connector");

        let only = Asks::only(["xero", "linear", "xero"]);
        assert_eq!(
            stored(r#"["@connector_write:linear","@connector_write:xero"]"#),
            only
        );
        assert!(only.covers("linear.issue_delete"));
        assert!(only.covers("xero.invoice_void"));
        assert!(!only.covers("postmark.email_send"));
        assert_eq!(only.to_string(), "on for linear, xero");
    }

    #[test]
    fn a_setting_that_cant_be_read_asks_about_every_connector() {
        assert_eq!(stored("not json"), Asks::every());
    }

    #[test]
    fn patterns_other_than_connector_writes_ask_about_nothing() {
        let asks = stored(r#"["*","linear.*"]"#);
        assert!(!asks.covers("linear.issue_delete"));
        assert_eq!(asks.to_string(), "off");
    }
}
