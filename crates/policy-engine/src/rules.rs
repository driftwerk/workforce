use serde::{Deserialize, Serialize};
use workforce_core::policy::PolicyDecision;

/// A policy rule as defined in configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PolicyRule {
    /// Human-readable name for this rule.
    pub name: String,
    /// Scope at which this rule applies (global, team, role, agent).
    pub scope: PolicyScope,
    /// The tool name pattern to match (supports wildcards: "filesystem.*").
    pub tool: String,
    /// The action to take when this rule matches.
    pub action: RuleAction,
    /// Optional conditions for more granular matching.
    #[serde(default)]
    pub conditions: Vec<RuleCondition>,
    /// Priority (higher = evaluated first). Default: 0.
    #[serde(default)]
    pub priority: i32,
    /// If true, this rule cannot be overridden or removed by agent proposals.
    /// Rules loaded from config at startup are constitutional; proposal-added rules are not.
    #[serde(default)]
    pub constitutional: bool,
}

/// The scope a policy rule applies to.
///
/// In YAML, use either:
/// - `scope: global`
/// - `scope: { team: "backend-dev" }`
/// - `scope: { role: "developer" }`
/// - `scope: { agent: "dev-1" }`
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum PolicyScope {
    Global,
    Team { team: String },
    Role { role: String },
    Agent { agent: String },
}

impl PolicyScope {
    /// Returns the specificity level (higher = more specific).
    /// Used for composition: most specific matching rule wins.
    pub fn specificity(&self) -> u8 {
        match self {
            PolicyScope::Global => 0,
            PolicyScope::Team { .. } => 1,
            PolicyScope::Role { .. } => 2,
            PolicyScope::Agent { .. } => 3,
        }
    }
}

/// Custom deserialiser for PolicyScope.
/// Accepts either the string `"global"` or a map like `{ team: "x" }`.
impl<'de> Deserialize<'de> for PolicyScope {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        use serde::de;

        #[derive(Deserialize)]
        #[serde(rename_all = "snake_case")]
        struct ScopeMap {
            team: Option<String>,
            role: Option<String>,
            agent: Option<String>,
        }

        struct ScopeVisitor;

        impl<'de> de::Visitor<'de> for ScopeVisitor {
            type Value = PolicyScope;

            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("\"global\" or a map with one of: team, role, agent")
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<PolicyScope, E> {
                if value == "global" {
                    Ok(PolicyScope::Global)
                } else {
                    Err(E::custom(format!(
                        "unknown scope string: '{value}', expected 'global'"
                    )))
                }
            }

            fn visit_map<M: de::MapAccess<'de>>(self, map: M) -> Result<PolicyScope, M::Error> {
                let scope_map: ScopeMap =
                    Deserialize::deserialize(de::value::MapAccessDeserializer::new(map))?;
                if let Some(agent) = scope_map.agent {
                    Ok(PolicyScope::Agent { agent })
                } else if let Some(role) = scope_map.role {
                    Ok(PolicyScope::Role { role })
                } else if let Some(team) = scope_map.team {
                    Ok(PolicyScope::Team { team })
                } else {
                    Err(de::Error::custom(
                        "scope map must contain one of: team, role, agent",
                    ))
                }
            }
        }

        deserializer.deserialize_any(ScopeVisitor)
    }
}

/// The action a policy rule prescribes.
///
/// `Ask` and `AlwaysAsk` were added in the User RBAC + Permission
/// Cascade work; before that the runner only knew `Allow` / `Deny` /
/// `RequireApproval`. Both new variants currently emit
/// [`PolicyDecision::RequireApproval`] so the existing approval channel
/// keeps working unchanged — the distinction between them (whether the
/// user is allowed to save Always-Allow at runtime) is enforced by the
/// downstream cascade in `workforce-permissions`, not by the policy
/// engine itself.
///
/// `require_approval` is kept as a serde alias for `ask` so YAML rules
/// shipped before this change continue to deserialise.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleAction {
    Allow,
    Deny,
    #[serde(alias = "require_approval")]
    Ask,
    AlwaysAsk,
}

impl RuleAction {
    pub fn to_decision(&self, rule_name: &str) -> PolicyDecision {
        match self {
            RuleAction::Allow => PolicyDecision::Allow,
            RuleAction::Deny => PolicyDecision::Deny {
                reason: format!("Denied by rule: {rule_name}"),
            },
            RuleAction::Ask => PolicyDecision::RequireApproval {
                reason: format!("Approval required by rule: {rule_name}"),
                allow_save_allow: true,
            },
            RuleAction::AlwaysAsk => PolicyDecision::RequireApproval {
                reason: format!("Approval required (always-ask) by rule: {rule_name}"),
                allow_save_allow: false,
            },
        }
    }

    /// True for states that need a runtime prompt. Both `Ask` and
    /// `AlwaysAsk` qualify; the surface layer (phase 4) uses the
    /// distinction to decide whether to render the "Always Allow"
    /// button.
    pub fn requires_prompt(&self) -> bool {
        matches!(self, Self::Ask | Self::AlwaysAsk)
    }
}

/// A condition within a policy rule for fine-grained matching.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuleCondition {
    /// The parameter path to check (e.g., "path", "recipient.domain").
    pub field: String,
    /// The comparison operator.
    pub operator: ConditionOperator,
    /// The value to compare against.
    pub value: serde_json::Value,
    /// The action if this specific condition matches.
    pub action: RuleAction,
}

/// Comparison operators for rule conditions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConditionOperator {
    /// Exact equality.
    Equals,
    /// Not equal.
    NotEquals,
    /// String starts with.
    StartsWith,
    /// String contains.
    Contains,
    /// Value is in a list.
    In,
    /// Value is not in a list.
    NotIn,
    /// Numeric less than.
    LessThan,
    /// Numeric greater than.
    GreaterThan,
}

/// A collection of policy rules loaded from configuration.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PolicyConfig {
    pub rules: Vec<PolicyRule>,
    /// The hub's fallbacks, which only tighten a catch-all `*` for a call
    /// no rule names: none unless an admin turns one on.
    #[serde(default)]
    pub defaults: Vec<PolicyRule>,
}

impl PolicyConfig {
    /// Load policy rules from a YAML file.
    pub fn from_yaml(yaml: &str) -> eyre::Result<Self> {
        serde_yaml::from_str(yaml).map_err(|e| eyre::eyre!("Failed to parse policy YAML: {}", e))
    }

    /// This config without the rules it can't hold ([`refusal`]), and why
    /// each was left out: the rest of the file still holds.
    pub fn sifted(self) -> (Self, Vec<String>) {
        let mut refused = Vec::new();
        let mut keep = |rules: Vec<PolicyRule>| {
            rules
                .into_iter()
                .filter(|rule| match refusal(rule) {
                    Some(why) => {
                        refused.push(why);
                        false
                    }
                    None => true,
                })
                .collect::<Vec<_>>()
        };
        let sifted = Self {
            rules: keep(self.rules),
            defaults: keep(self.defaults),
        };
        (sifted, refused)
    }

    /// Load policy rules from a YAML file path.
    pub fn from_file(path: &str) -> eyre::Result<Self> {
        let content = std::fs::read_to_string(path)
            .map_err(|e| eyre::eyre!("Failed to read {}: {}", path, e))?;
        Self::from_yaml(&content)
    }
}

/// Check if a tool name matches a pattern (supports trailing wildcard `*`).
pub fn tool_matches(pattern: &str, tool_name: &str) -> bool {
    if pattern == "*" {
        return true;
    }
    if pattern == DESTRUCTIVE_PATTERN {
        return is_destructive(tool_name);
    }
    if let Some(connector) = connector_writes(pattern) {
        return writes_to(connector, tool_name, None);
    }
    if let Some(prefix) = pattern.strip_suffix(".*") {
        tool_name.starts_with(prefix)
            && tool_name.len() > prefix.len()
            && tool_name.as_bytes()[prefix.len()] == b'.'
    } else {
        pattern == tool_name
    }
}

/// Reserved tool pattern that matches any tool [`is_destructive`] classifies as
/// destructive — the target for an org-wide "confirm destructive actions"
/// baseline rule.
pub const DESTRUCTIVE_PATTERN: &str = "@destructive";

/// Reserved tool pattern that matches a call that writes to a connected
/// service ([`workforce_core::connector::writes`]): by name here, and by the
/// call's own word where the policy engine has it. `@connector_write:<name>`
/// narrows it to one connector, such as `@connector_write:freeagent`.
pub const CONNECTOR_WRITE_PATTERN: &str = "@connector_write";

/// The connector a [`CONNECTOR_WRITE_PATTERN`] narrows to: `Some(None)` for
/// every connector, `Some(Some(name))` for one, `None` for any other pattern.
pub fn connector_writes(pattern: &str) -> Option<Option<&str>> {
    pattern
        .strip_prefix(CONNECTOR_WRITE_PATTERN)
        .and_then(|rest| match rest {
            "" => Some(None),
            narrowed => narrowed.strip_prefix(':').map(Some),
        })
}

/// Whether a call of `tool`, which `said` whether it writes when it said,
/// writes to `connector` (any connector when `None`).
pub fn writes_to(connector: Option<&str>, tool: &str, said: Option<bool>) -> bool {
    on_connector(connector, tool) && workforce_core::connector::writes(tool, said)
}

/// Whether `tool` belongs to `connector` (any connector when `None`).
pub fn on_connector(connector: Option<&str>, tool: &str) -> bool {
    connector.is_none_or(|name| workforce_core::connector::prefix(tool) == name)
}

/// Why `rule` can't hold, when it asks about writes to a connector this hub
/// doesn't know: a typo would otherwise quietly never match.
pub fn refusal(rule: &PolicyRule) -> Option<String> {
    connector_writes(&rule.tool)
        .flatten()
        .filter(|name| !workforce_core::connector::is_connector(name))
        .map(|connector| {
            format!(
                "The policy rule “{}” asks about writes to “{connector}”, which isn't a connector \
                 this hub knows, so it was left out. The connectors are: {}.",
                rule.name,
                workforce_core::connector::connectors()
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        })
}

/// Best-effort classifier for destructive tool calls (delete / remove /
/// destroy …) behind [`DESTRUCTIVE_PATTERN`], so one baseline rule can gate
/// destructive actions across built-in, skill, and MCP tools — whose names are
/// the only signal common to all three. Tokenises on `_ . - : /` and matches a
/// token against a curated verb set; fused or camelCase names may slip through
/// and are refined by explicit rules.
pub fn is_destructive(tool_name: &str) -> bool {
    const DESTRUCTIVE_VERBS: &[&str] = &[
        "delete",
        "del",
        "destroy",
        "drop",
        "remove",
        "rm",
        "rmdir",
        "purge",
        "wipe",
        "erase",
        "truncate",
        "terminate",
        "kill",
        "revoke",
        "unlink",
        "deprovision",
        "prune",
        "obliterate",
        "expunge",
        "uninstall",
        "teardown",
        "overwrite",
    ];
    names_a_verb(tool_name, DESTRUCTIVE_VERBS)
}

/// Best-effort classifier, as [`is_destructive`] is, for tool calls that
/// move money: paying, refunding, charging, paying out, transferring.
pub fn is_money(tool_name: &str) -> bool {
    const MONEY_VERBS: &[&str] = &[
        "pay",
        "payment",
        "payments",
        "refund",
        "refunds",
        "charge",
        "charges",
        "payout",
        "payouts",
        "transfer",
        "transfers",
    ];
    names_a_verb(tool_name, MONEY_VERBS)
}

/// Whether a token of `tool_name`, split on `_ . - : /`, is one of `verbs`.
fn names_a_verb(tool_name: &str, verbs: &[&str]) -> bool {
    tool_name
        .split(['_', '.', '-', ':', '/'])
        .any(|token| verbs.iter().any(|verb| token.eq_ignore_ascii_case(verb)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn money_is_known_by_its_verbs() {
        for tool in [
            "xero.payment_create",
            "stripe.payment_create",
            "stripe.refund_create",
            "stripe.charges.create",
            "wise.transfer",
            "stripe.payout_create",
        ] {
            assert!(is_money(tool), "{tool}");
        }
        for tool in [
            "xero.invoice_list",
            "linear.issue_create",
            "stripe.customer_get",
            "payroll.summary",
            "exec.run",
        ] {
            assert!(!is_money(tool), "{tool}");
        }
    }

    #[test]
    fn the_connector_write_pattern_matches_writes_to_a_service_by_name() {
        for tool in [
            "linear.issue_create",
            "slack.post_message",
            "hubspot.deal_update",
        ] {
            assert!(tool_matches(CONNECTOR_WRITE_PATTERN, tool), "{tool}");
        }
        for tool in [
            "linear.issue_get",
            "browser.click",
            "connections.connect",
            "exec.run",
        ] {
            assert!(!tool_matches(CONNECTOR_WRITE_PATTERN, tool), "{tool}");
        }
    }

    #[test]
    fn a_narrowed_connector_write_pattern_matches_that_connectors_writes_alone() {
        let freeagent = format!("{CONNECTOR_WRITE_PATTERN}:freeagent");
        assert!(tool_matches(&freeagent, "freeagent.invoice_create"));
        assert!(!tool_matches(&freeagent, "freeagent.invoice_list"));
        assert!(!tool_matches(&freeagent, "linear.issue_create"));
        assert_eq!(connector_writes(CONNECTOR_WRITE_PATTERN), Some(None));
        assert_eq!(connector_writes(&freeagent), Some(Some("freeagent")));
        assert_eq!(connector_writes("@connector_writes"), None);
        assert_eq!(connector_writes("linear.*"), None);
    }

    #[test]
    fn a_policy_file_reads_its_defaults_and_leaves_out_only_a_rule_naming_an_unknown_connector() {
        let read = PolicyConfig::from_yaml(
            "rules: []\ndefaults:\n  - { name: books, scope: global, tool: \"@connector_write:freeagent\", action: ask }\n",
        )
        .unwrap();
        assert_eq!(read.defaults.len(), 1);
        assert!(PolicyConfig::from_yaml("rules: []\n")
            .unwrap()
            .defaults
            .is_empty());
        for tool in ["@connector_write:freagent", "@connector_write:browser"] {
            let (sifted, refused) = PolicyConfig::from_yaml(&format!(
                "rules:\n  - {{ name: typo, scope: global, tool: \"{tool}\", action: deny }}\n  - {{ name: kept, scope: global, tool: \"*\", action: allow }}\ndefaults:\n  - {{ name: books, scope: global, tool: \"@connector_write:freeagent\", action: ask }}\n  - {{ name: typo-default, scope: global, tool: \"{tool}\", action: ask }}\n"
            ))
            .unwrap()
            .sifted();
            let names =
                |rules: &[PolicyRule]| rules.iter().map(|r| r.name.clone()).collect::<Vec<_>>();
            assert_eq!(names(&sifted.rules), ["kept"]);
            assert_eq!(names(&sifted.defaults), ["books"]);
            let [rule, default] = refused.as_slice() else {
                panic!("both typos are refused: {refused:?}");
            };
            assert!(
                rule.contains("“typo”") && rule.contains("freeagent"),
                "{rule}"
            );
            assert!(default.contains("“typo-default”"), "{default}");
        }
    }

    #[test]
    fn tool_matching_exact() {
        assert!(tool_matches("filesystem.read", "filesystem.read"));
        assert!(!tool_matches("filesystem.read", "filesystem.write"));
    }

    #[test]
    fn tool_matching_wildcard() {
        assert!(tool_matches("filesystem.*", "filesystem.read"));
        assert!(tool_matches("filesystem.*", "filesystem.write"));
        assert!(!tool_matches("filesystem.*", "exec.run"));
        assert!(!tool_matches("filesystem.*", "filesystem")); // Must have something after the dot
    }

    #[test]
    fn tool_matching_global_wildcard() {
        assert!(tool_matches("*", "anything"));
        assert!(tool_matches("*", "filesystem.read"));
    }

    #[test]
    fn destructive_classifier_flags_destructive_verbs() {
        assert!(is_destructive("vault.delete"));
        assert!(is_destructive("aws.s3.purge"));
        assert!(is_destructive("DELETE_ALL")); // case-insensitive
        assert!(is_destructive("jira_delete_issue"));
        assert!(is_destructive("linear_document_delete"));
        assert!(!is_destructive("metabase_card_get"));
        assert!(!is_destructive("memory.recall"));
        // Token equality keeps related-but-safe names out.
        assert!(!is_destructive("undelete"));
        assert!(!is_destructive("dropdown_list"));
    }

    #[test]
    fn destructive_pattern_matches_via_tool_matches() {
        assert!(tool_matches("@destructive", "vault.delete"));
        assert!(tool_matches(
            "@destructive",
            "mcp__workforce-local__linear_document_delete"
        ));
        assert!(!tool_matches("@destructive", "jira_get_issue"));
        // The reserved pattern is not treated as a literal tool name.
        assert!(!tool_matches("@destructive", "@destructive"));
    }

    #[test]
    fn scope_specificity_ordering() {
        assert!(
            PolicyScope::Agent {
                agent: "dev".to_string()
            }
            .specificity()
                > PolicyScope::Global.specificity()
        );
        assert!(
            PolicyScope::Role {
                role: "dev".to_string()
            }
            .specificity()
                > PolicyScope::Team {
                    team: "t".to_string()
                }
                .specificity()
        );
    }

    #[test]
    fn parse_policy_yaml() {
        let yaml = r#"
rules:
  - name: "allow-read"
    scope: global
    tool: "filesystem.read"
    action: allow
  - name: "deny-exec-outside-workspace"
    scope: global
    tool: "exec.*"
    action: deny
    priority: -1
"#;
        let config = PolicyConfig::from_yaml(yaml).expect("parse failed");
        assert_eq!(config.rules.len(), 2);
        assert_eq!(config.rules[0].name, "allow-read");
        assert_eq!(config.rules[0].action, RuleAction::Allow);
        assert_eq!(config.rules[1].tool, "exec.*");
    }

    #[test]
    fn rule_action_to_decision() {
        let allow = RuleAction::Allow.to_decision("test");
        assert!(allow.is_allowed());

        let deny = RuleAction::Deny.to_decision("test");
        assert!(deny.is_denied());

        let ask = RuleAction::Ask.to_decision("test");
        assert!(ask.requires_approval());

        let always_ask = RuleAction::AlwaysAsk.to_decision("test");
        assert!(always_ask.requires_approval());
    }

    #[test]
    fn require_approval_yaml_alias_still_parses() {
        // YAML written before the Ask/AlwaysAsk split shipped used
        // `action: require_approval`. Existing deployments must keep
        // working when this code lands.
        let yaml = r#"
rules:
  - name: legacy-rule
    scope: global
    tool: dangerous.*
    action: require_approval
    priority: 0
"#;
        let config = PolicyConfig::from_yaml(yaml).expect("legacy alias parsed");
        assert_eq!(config.rules[0].action, RuleAction::Ask);
    }

    #[test]
    fn requires_prompt_classification() {
        assert!(!RuleAction::Allow.requires_prompt());
        assert!(!RuleAction::Deny.requires_prompt());
        assert!(RuleAction::Ask.requires_prompt());
        assert!(RuleAction::AlwaysAsk.requires_prompt());
    }
}
