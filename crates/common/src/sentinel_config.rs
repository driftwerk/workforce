/// Configuration for the sentinel security system.
///
/// Loaded from the `[sentinel]` section of `workforce.toml`.
/// Used by the trust classification system to identify owner-level users.
#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
pub struct SentinelConfig {
    /// Owner Slack user IDs (e.g. `["U12345"]`).
    #[serde(default)]
    pub owner_slack_ids: Vec<String>,
    /// Owner device IDs for gateway authentication.
    #[serde(default)]
    pub owner_device_ids: Vec<String>,
    /// Gating of Slack senders from outside the bot's home workspace.
    #[serde(default)]
    pub external_users: ExternalUsersConfig,
    /// What an agent asks the person about first, unless its own
    /// `[sentinel]` says ([`crate::sentinel_asks`]).
    #[serde(default)]
    pub asks: crate::sentinel_asks::Asks,
    /// Where an ask from an agent's unattended work opens, unless its own
    /// `[sentinel]` says ([`crate::sentinel_asks`]).
    #[serde(default)]
    pub asks_in: crate::sentinel_asks::AsksIn,
    /// How long an ask of an agent that acts on its own waits for the
    /// person before it is declined.
    #[serde(default = "default_ask_ttl_minutes")]
    pub ask_ttl_minutes: u64,
}

/// Four hours: long enough to be seen across a working morning, short
/// enough that the agent finishes without it the same day.
fn default_ask_ttl_minutes() -> u64 {
    240
}

impl SentinelConfig {
    /// The hub's default `[sentinel]`, as an agent that says nothing runs.
    pub fn sentinel(&self) -> crate::sentinel_asks::Sentinel {
        crate::sentinel_asks::Sentinel {
            asks: self.asks,
            asks_in: self.asks_in,
        }
    }
}

impl Default for SentinelConfig {
    fn default() -> Self {
        Self {
            owner_slack_ids: Vec::new(),
            owner_device_ids: Vec::new(),
            external_users: ExternalUsersConfig::default(),
            asks: crate::sentinel_asks::Asks::default(),
            asks_in: crate::sentinel_asks::AsksIn::default(),
            ask_ttl_minutes: default_ask_ttl_minutes(),
        }
    }
}

/// `[sentinel.external_users]`: how to treat Slack senders from outside the
/// bot's home workspace (Slack Connect / shared-channel users).
#[derive(Debug, Clone, Default, serde::Deserialize, serde::Serialize)]
pub struct ExternalUsersConfig {
    /// Whether to allow Slack senders from outside the bot's home workspace.
    /// `false` (default) blocks them; flip to `true` if cross-org access is ever
    /// wanted. A per-agent `allow_external_users` overrides this.
    #[serde(default)]
    pub allow: bool,
    /// Message sent to a denied external sender. `None` denies silently.
    #[serde(default)]
    pub deny_message: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn external_users_defaults_to_deny() {
        let cfg = SentinelConfig::default();
        assert!(!cfg.external_users.allow);
        assert!(cfg.external_users.deny_message.is_none());
    }

    #[test]
    fn an_ask_on_its_own_waits_four_hours_unless_said() {
        assert_eq!(SentinelConfig::default().ask_ttl_minutes, 240);
        let unsaid: SentinelConfig = toml::from_str("").unwrap();
        assert_eq!(unsaid.ask_ttl_minutes, 240);
        let said: SentinelConfig = toml::from_str("ask_ttl_minutes = 60").unwrap();
        assert_eq!(said.ask_ttl_minutes, 60);
    }

    #[test]
    fn external_users_parses() {
        let toml = r#"
            [external_users]
            allow = true
            deny_message = "Sorry, this assistant is internal-only."
        "#;
        let cfg: SentinelConfig = toml::from_str(toml).unwrap();
        assert!(cfg.external_users.allow);
        assert_eq!(
            cfg.external_users.deny_message.as_deref(),
            Some("Sorry, this assistant is internal-only.")
        );
    }
}
